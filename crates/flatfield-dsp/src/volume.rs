//! The whole playback chain as a pure model, and the search that turns the volume back
//! up safely: equalizer (a magnitude response, taken as minimum phase, which is what an
//! IIR equalizer and the convolver files are) → preamp → optional high-pass (2nd-order
//! Butterworth) → stereo-linked look-ahead limiter (the LSP/EasyEffects "Herm Thin"
//! limiter: input gain as makeup, threshold, attack, release, lookahead; in its "True
//! Peak" oversampling mode, which on the real plugin keeps every test program under
//! 0 dBTP at a −1 dB ceiling where no oversampling let a loud master out at +1.2 dBTP:
//! `tests/limiter_real.rs`).
//!
//! The chain is played, in the model, over fixed test programs ([`programs`]) at program
//! levels from full scale down ([`LEVELS_DB`]). EasyEffects sits before the system volume,
//! so its limiter sees the music's digital level, and music is mastered to full scale:
//! "normal level" here is therefore **0 dBFS peaks**, and every limit below holds at every
//! level up to it. What is measured:
//!
//! - **ΔV**: BS.1770 loudness ([`crate::lufs`]) of the program through chain and speaker,
//!   minus through the speaker alone, per measurement spot (weighted), per speaker and for
//!   the sound (all speakers);
//! - **limiter activity**: share of samples turned down more than 0.1 dB, and the largest
//!   reduction;
//! - **shape change**: the long-term spectrum (1/6 octave over the playable range) against
//!   the same chain without the limiter, level-matched;
//! - **gain modulation**: the part of the limiter's gain that moves within one cycle of
//!   the lowest playable frequency, as signal energy relative to the program. Gain moving
//!   slower than a bass cycle is a level change; faster, it is distortion;
//! - **true peak** (4× oversampled).
//!
//! [`optimize`] picks the makeup and the limiter's time constants under [`Limits`], closest
//! to ΔV = 0 and never above it. A broadband linked limiter scales all frequencies
//! together, so it cannot bend the curve; its risk is distortion while its gain moves, and
//! the real plugin's gain dips and returns within twice the attack time (the release
//! setting does nothing in this mode), inside a bass cycle. So safety comes from the
//! limiter staying idle, not from its time constants: see [`Limits`].

use std::sync::{Arc, Mutex};

use num_complex::Complex64;

use crate::biquad::{Cascade, FilterSpec};
use crate::fft::{irfft, rfft};
use crate::lufs;

/// Program levels simulated: the program's peak, dBFS (covers −40…0 in 6 dB steps).
pub const LEVELS_DB: [f64; 8] = [0.0, -6.0, -12.0, -18.0, -24.0, -30.0, -36.0, -42.0];
/// Samples per test program (5.5 s at 48 kHz).
const N: usize = 1 << 18;
/// A sample counts as limited when the limiter turns it down more than this, dB.
pub const ACTIVE_OVER_DB: f64 = 0.1;

/// The limiter's settings, as EasyEffects/LSP name them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limiter {
    /// Ceiling, dBFS.
    pub threshold_db: f64,
    /// Time over which the gain comes down ahead of a peak, ms (≤ lookahead).
    pub attack_ms: f64,
    /// Time over which the gain comes back after a peak, ms (the engine's longest: 20).
    pub release_ms: f64,
    /// How far the limiter sees ahead, ms.
    pub lookahead_ms: f64,
    /// Input gain: the makeup, dB.
    pub makeup_db: f64,
}

/// An equalizer as what it plays: each speaker's gain (dB, preamp not included) at
/// `freqs_hz` (ascending). Minimum phase is assumed.
#[derive(Clone, Debug, PartialEq)]
pub struct Eq {
    pub freqs_hz: Vec<f64>,
    pub gain_db: Vec<Vec<f64>>,
}

/// The whole chain.
#[derive(Clone, Debug, PartialEq)]
pub struct Chain {
    pub eq: Eq,
    pub preamp_db: f64,
    /// 2nd-order Butterworth high-pass corner, Hz.
    pub high_pass_hz: Option<f64>,
    /// `None`: no limiter (the exact preset).
    pub limiter: Option<Limiter>,
}

/// One measurement spot: its weight and each speaker's measured response there, dB at the
/// speaker's `freqs_hz`.
#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    pub weight: f64,
    pub response_db: Vec<Vec<f64>>,
}

/// The measured speakers ΔV is judged through. Only each response's shape matters.
#[derive(Clone, Debug, PartialEq)]
pub struct Speaker {
    pub freqs_hz: Vec<f64>,
    pub spots: Vec<Spot>,
}

impl Speaker {
    /// A speaker that plays everything alike: ΔV through it is the loudness change of
    /// the signal itself (used when no measurement is at hand).
    pub fn flat(speakers: usize) -> Self {
        Speaker {
            freqs_hz: vec![20.0, 20_000.0],
            spots: vec![Spot {
                weight: 1.0,
                response_db: vec![vec![0.0; 2]; speakers],
            }],
        }
    }
}

/// Loudness change against the uncorrected speaker, LU.
#[derive(Clone, Debug, PartialEq)]
pub struct DeltaV {
    /// All speakers playing.
    pub sound_lu: f64,
    /// Each speaker alone.
    pub per_speaker_lu: Vec<f64>,
}

/// One test program at one level through the chain.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub signal: &'static str,
    /// The program's peak, dBFS.
    pub level_db: f64,
    /// Share of samples the limiter turns down more than [`ACTIVE_OVER_DB`].
    pub active_share: f64,
    /// Largest gain reduction, dB.
    pub max_reduction_db: f64,
    /// Largest 1/6-octave change of the long-term spectrum the limiter makes, dB.
    pub shape_change_db: f64,
    /// Gain modulation within a bass cycle, dB relative to the program (−∞ when idle).
    pub modulation_db: f64,
    /// True peak of the output, dBTP.
    pub true_peak_db: f64,
    pub delta_v: DeltaV,
}

/// The hard limits a chain must keep on every program at every level. The limiter's
/// ceiling is a sample peak (−1 dBFS as exported); the true-peak limit is "under 0 dBTP":
/// no inter-sample clipping, with no further margin asked of it (lead decision 12-07).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// Largest share of samples the makeup may add to the limiter's work, beyond what
    /// the equalizer alone already gives it on the same program: 1% (lead rule 12-07).
    pub active_share: f64,
    /// Largest reduction, dB. 3 dB on a lone transient: over a 5 ms attack that is a
    /// gain slope no steeper than a snare's own decay, and the peak it shortens is
    /// masked by the transient itself. More would be heard as ducking.
    pub max_reduction_db: f64,
    /// Largest long-term spectrum change per 1/6-octave band, dB.
    pub shape_change_db: f64,
    /// Largest gain modulation within a bass cycle, dB relative to the program: −40 dB
    /// is 1%, the level at which distortion on music starts to be detectable.
    pub modulation_db: f64,
    /// The output's true peak stays below this, dBTP: never clip.
    pub true_peak_db: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            active_share: 0.01,
            max_reduction_db: 3.0,
            shape_change_db: 0.1,
            modulation_db: -40.0,
            true_peak_db: 0.0,
        }
    }
}

impl Limits {
    /// The first limit `row` breaks, by name.
    pub fn broken(&self, row: &Row) -> Option<&'static str> {
        if row.active_share > self.active_share {
            Some("limiter activity")
        } else if row.max_reduction_db > self.max_reduction_db {
            Some("limiter reduction")
        } else if row.modulation_db > self.modulation_db {
            Some("gain modulation")
        } else if row.shape_change_db > self.shape_change_db {
            Some("shape change")
        } else if row.true_peak_db >= self.true_peak_db {
            Some("true peak")
        } else {
            None
        }
    }

    /// The first limit the makeup breaks in `row`, judged against `base`: the same
    /// program at the same level through the same limiter with no makeup. What the
    /// equalizer alone already drives into the limiter (a loud, already-limited master
    /// does that) is not the makeup's doing: activity, shape change and modulation count
    /// as what the makeup adds, the largest reduction stays bounded outright, and the
    /// true peak must stay under the limit or not rise.
    pub fn broken_against(&self, row: &Row, base: &Row) -> Option<&'static str> {
        if row.active_share - base.active_share > self.active_share {
            Some("limiter activity")
        } else if row.max_reduction_db > self.max_reduction_db.max(base.max_reduction_db) {
            Some("limiter reduction")
        } else if row.modulation_db > self.modulation_db.max(base.modulation_db + 1.0) {
            Some("gain modulation")
        } else if row.shape_change_db - base.shape_change_db > self.shape_change_db {
            Some("shape change")
        } else if row.true_peak_db >= self.true_peak_db.max(base.true_peak_db + 0.05) {
            Some("true peak")
        } else {
            None
        }
    }
}

fn lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

fn db(x: f64) -> f64 {
    20.0 * x.max(1e-30).log10()
}

// ------------------------------------------------------------------------ test programs

/// One test program: mono (every speaker plays it, the hardest case for a linked
/// limiter), peak 1.0.
pub struct Program {
    pub name: &'static str,
    pub samples: Vec<f64>,
    spectrum: Vec<Complex64>,
}

/// The fixed test programs at one sample rate.
pub struct Programs {
    pub fs: f64,
    pub programs: Vec<Program>,
}

fn normalize(x: &mut [f64]) {
    let peak = x.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    x.iter_mut().for_each(|v| *v /= peak.max(1e-30));
}

/// Peak over RMS, dB.
pub fn crest_db(x: &[f64]) -> f64 {
    let peak = x.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let rms = (x.iter().map(|v| v * v).sum::<f64>() / x.len().max(1) as f64).sqrt();
    db(peak / rms.max(1e-30))
}

/// Pink noise (Paul Kellet's filter over xorshift64 white noise from `seed`).
fn pink(n: usize, seed: u64) -> Vec<f64> {
    let mut state = seed;
    let mut b = [0.0f64; 7];
    (0..n)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let w = (state >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
            b[0] = 0.99886 * b[0] + w * 0.0555179;
            b[1] = 0.99332 * b[1] + w * 0.0750759;
            b[2] = 0.96900 * b[2] + w * 0.1538520;
            b[3] = 0.86650 * b[3] + w * 0.3104856;
            b[4] = 0.55000 * b[4] + w * 0.5329522;
            b[5] = -0.7616 * b[5] - w * 0.0168980;
            let v = b.iter().sum::<f64>() + w * 0.5362;
            b[6] = w * 0.115926;
            v
        })
        .collect()
}

/// `x` brought to a crest factor of `target_db`: clipped when it has more (as a loud
/// master is), put under a beat (a hit every 0.5 s decaying in 120 ms over a floor) when
/// it has less. Peak 1.0.
fn with_crest(x: &[f64], target_db: f64, fs: f64) -> Vec<f64> {
    let mut base = x.to_vec();
    normalize(&mut base);
    let clip = crest_db(&base) > target_db;
    let period = (0.5 * fs) as usize;
    let shaped = |p: f64| -> Vec<f64> {
        let mut y: Vec<f64> = if clip {
            base.iter().map(|v| v.clamp(-p, p)).collect()
        } else {
            base.iter()
                .enumerate()
                .map(|(i, v)| v * (p + (1.0 - p) * (-((i % period) as f64) / (0.12 * fs)).exp()))
                .collect()
        };
        normalize(&mut y);
        y
    };
    // Both shapings raise the crest as `p` rises from 0 to 1... for clipping; the beat's
    // floor lowers it: bisect on the sign that fits.
    let (mut lo, mut hi) = (1e-4, 1.0);
    for _ in 0..40 {
        let mid = 0.5 * (lo + hi);
        if (crest_db(&shaped(mid)) < target_db) == clip {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    shaped(0.5 * (lo + hi))
}

/// A bass-heavy programme: a kick every 0.5 s (a sine falling from 110 to 45 Hz), a bass
/// line (six-harmonic saw at 55, 55, 65.4 and 49 Hz) and quiet pink noise on top.
fn bass_program(n: usize, fs: f64) -> Vec<f64> {
    let noise = pink(n, 0xD1B5_4A32_D192_ED03);
    let noise_peak = noise.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    let period = (0.5 * fs) as usize;
    let notes = [55.0, 55.0, 65.4, 49.0];
    let (mut kick_phase, mut bass_phase) = (0.0f64, 0.0f64);
    let mut y: Vec<f64> = (0..n)
        .map(|i| {
            let t = (i % period) as f64 / fs;
            if i % period == 0 {
                kick_phase = 0.0;
            }
            kick_phase += std::f64::consts::TAU * (45.0 + 65.0 * (-t / 0.03).exp()) / fs;
            bass_phase += std::f64::consts::TAU * notes[(i / period) % notes.len()] / fs;
            let saw: f64 = (1..=6)
                .map(|k| (k as f64 * bass_phase).sin() / k as f64)
                .sum();
            kick_phase.sin() * (-t / 0.15).exp() + 0.35 * saw + 0.15 * noise[i] / noise_peak
        })
        .collect();
    normalize(&mut y);
    y
}

/// The test programs at `fs` (built once per rate): pink noise at crest factors of 6, 12
/// and 18 dB, and a bass-heavy programme. Deterministic.
pub fn programs(fs: f64) -> Arc<Programs> {
    static CACHE: Mutex<Vec<Arc<Programs>>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = cache.iter().find(|p| p.fs == fs) {
        return p.clone();
    }
    let noise = pink(N, 0x9E37_79B9_7F4A_7C15);
    let programs = [
        ("pink noise, crest 6 dB", with_crest(&noise, 6.0, fs)),
        ("pink noise, crest 12 dB", with_crest(&noise, 12.0, fs)),
        ("pink noise, crest 18 dB", with_crest(&noise, 18.0, fs)),
        ("bass-heavy programme", bass_program(N, fs)),
    ]
    .into_iter()
    .map(|(name, samples)| Program {
        name,
        spectrum: rfft(&samples, N),
        samples,
    })
    .collect();
    let p = Arc::new(Programs { fs, programs });
    cache.push(p.clone());
    p
}

// ------------------------------------------------------------------- the linear chain

/// `db` (at `freqs`, ascending) at each of the FFT's bins: straight lines over log
/// frequency, the end values held beyond the ends.
fn at_bins(freqs: &[f64], db: &[f64], fs: f64) -> Vec<f64> {
    let mut j = 0;
    (0..=N / 2)
        .map(|k| {
            let f = k as f64 * fs / N as f64;
            while j + 1 < freqs.len() && freqs[j + 1] < f {
                j += 1;
            }
            if f <= freqs[0] || freqs.len() == 1 {
                db[0]
            } else if j + 1 >= freqs.len() {
                db[db.len() - 1]
            } else {
                let t = (f / freqs[j]).ln() / (freqs[j + 1] / freqs[j]).ln();
                db[j] + t.clamp(0.0, 1.0) * (db[j + 1] - db[j])
            }
        })
        .collect()
}

/// The minimum-phase response with magnitude `db_bins` (folded real cepstrum).
fn min_phase(db_bins: &[f64]) -> Vec<Complex64> {
    let ln: Vec<Complex64> = db_bins
        .iter()
        .map(|d| Complex64::new(d * std::f64::consts::LN_10 / 20.0, 0.0))
        .collect();
    let mut c = irfft(&ln, N);
    for v in &mut c[1..N / 2] {
        *v *= 2.0;
    }
    c[N / 2 + 1..].iter_mut().for_each(|v| *v = 0.0);
    rfft(&c, N).iter().map(|v| v.exp()).collect()
}

/// One program through the chain's linear part (equalizer, preamp, high-pass), at a
/// program level of 0 dBFS and no makeup: each speaker's signal, and the limiter's
/// side-chain (the largest of them, sample by sample).
struct Linear {
    channels: Vec<Vec<f64>>,
    side: Vec<f64>,
    peak: f64,
}

fn linear(p: &Programs, eq: &Eq, preamp_db: f64, high_pass_hz: Option<f64>) -> Vec<Linear> {
    let responses: Vec<Vec<Complex64>> = eq
        .gain_db
        .iter()
        .map(|g| {
            let mut bins = at_bins(&eq.freqs_hz, g, p.fs);
            bins.iter_mut().for_each(|v| *v += preamp_db);
            min_phase(&bins)
        })
        .collect();
    let hp = high_pass_hz.map(|f0| {
        Cascade::from_specs(
            &[FilterSpec::Highpass {
                f0,
                q: std::f64::consts::FRAC_1_SQRT_2,
            }],
            p.fs,
        )
    });
    p.programs
        .iter()
        .map(|program| {
            let channels: Vec<Vec<f64>> = responses
                .iter()
                .map(|h| {
                    let spec: Vec<Complex64> =
                        program.spectrum.iter().zip(h).map(|(x, h)| x * h).collect();
                    let mut y = irfft(&spec, N);
                    if let Some(hp) = &hp {
                        hp.process(&mut y);
                    }
                    y
                })
                .collect();
            // The limiter runs in the plugin's true-peak mode: it sees the peaks between
            // the samples too (4× oversampled, each sample with the half-steps around it).
            let mut side = vec![0.0f64; N];
            for c in &channels {
                let up = oversampled(c);
                for (i, s) in side.iter_mut().enumerate() {
                    let around = (4 * i).saturating_sub(2)..(4 * i + 3).min(4 * N);
                    *s = up[around].iter().fold(*s, |a, v| a.max(v.abs()));
                }
            }
            let peak = side.iter().fold(0.0f64, |a, v| a.max(*v));
            Linear {
                channels,
                side,
                peak,
            }
        })
        .collect()
}

// --------------------------------------------------------------------------- limiter

/// The limiter's gain for the side-chain `side · scale`, or `None` when nothing reaches
/// the threshold. LSP's "Herm Thin": for each peak over the threshold the gain is turned
/// down by exactly the overshoot along a smooth (Hermite) curve over the attack before the
/// peak and back the same way after it; overlapping reductions multiply. Checked against
/// the real plugin offline (`tests/limiter_real.rs`): with the limiter under 5% busy the
/// limited share agrees within 15% of itself; busier, the model reduces more than the plugin. The
/// lookahead only delays the output so that the attack can come first.
pub fn limiter_gain(side: &[f64], scale: f64, lim: &Limiter, fs: f64) -> Option<Vec<f64>> {
    let thr = lin(lim.threshold_db) / scale;
    let n = side.len();
    let mut gain: Option<Vec<f64>> = None;
    let attack = ((lim.attack_ms.min(lim.lookahead_ms) * 1e-3 * fs).round() as usize).max(1);
    // Measured on the real plugin (tests/limiter_real.rs): in "Herm Thin" the gain comes
    // back over the attack time, mirrored around the peak; the release setting changes
    // nothing (1 to 20 ms tried), nor does a lookahead longer than the attack.
    let release = attack;
    let smooth = |t: f64| t * t * (3.0 - 2.0 * t);
    for _pass in 0..32 {
        let mut any = false;
        for i in 0..n {
            if side[i] <= thr {
                continue;
            }
            let g = gain.get_or_insert_with(|| vec![1.0; n]);
            let v = side[i] * g[i];
            if v <= thr * (1.0 + 1e-9) {
                continue;
            }
            let before = if i > 0 { side[i - 1] * g[i - 1] } else { 0.0 };
            let after = if i + 1 < n {
                side[i + 1] * g[i + 1]
            } else {
                0.0
            };
            if v < before || v < after {
                any = true; // a flank: its peak is turned down first, then it is looked at again
                continue;
            }
            let k = 1.0 - thr / v;
            for (d, gj) in g[i.saturating_sub(attack)..=i].iter_mut().rev().enumerate() {
                *gj *= 1.0 - k * smooth(1.0 - d as f64 / attack as f64);
            }
            for (d, gj) in g[i + 1..(i + release).min(n)].iter_mut().enumerate() {
                *gj *= 1.0 - k * (1.0 - smooth((d + 1) as f64 / release as f64));
            }
            any = true;
        }
        if !any {
            break;
        }
    }
    if let Some(g) = &mut gain {
        // Whatever 32 passes left over (never seen): the ceiling holds regardless.
        for (gi, s) in g.iter_mut().zip(side) {
            *gi = gi.min(thr / s.max(1e-30));
        }
    }
    gain
}

/// What the limiter did: (share of samples limited, largest reduction dB, gain
/// modulation within `cycle` samples in dB relative to the program).
fn activity(gain: &[f64], channels: &[Vec<f64>], cycle: usize) -> (f64, f64, f64) {
    let n = gain.len();
    let active = lin(-ACTIVE_OVER_DB);
    let share = gain.iter().filter(|g| **g < active).count() as f64 / n as f64;
    let deepest = gain.iter().fold(1.0f64, |a, g| a.min(*g));
    // The gain averaged over one bass cycle is the slow part; the rest moves inside it.
    let half = (cycle / 2).max(1);
    let mut acc = Vec::with_capacity(n + 1);
    acc.push(0.0);
    let mut s = 0.0;
    for g in gain {
        s += g;
        acc.push(s);
    }
    let (mut fast, mut total) = (0.0, 0.0);
    for i in 0..n {
        let (a, b) = (i.saturating_sub(half), (i + half + 1).min(n));
        let slow = (acc[b] - acc[a]) / (b - a) as f64;
        for c in channels {
            fast += ((gain[i] - slow) * c[i]).powi(2);
            total += (gain[i] * c[i]).powi(2);
        }
    }
    (
        share,
        -db(deepest),
        10.0 * (fast / total.max(1e-300)).max(1e-30).log10(),
    )
}

/// True peak of `x` (4× oversampled, band-limited; `x` is one test program long), linear.
pub fn true_peak(x: &[f64]) -> f64 {
    oversampled(x).iter().fold(0.0f64, |a, v| a.max(v.abs()))
}

/// `x` at four times its rate (band-limited interpolation).
fn oversampled(x: &[f64]) -> Vec<f64> {
    let mut spec = rfft(x, N);
    spec.resize(2 * N + 1, Complex64::new(0.0, 0.0));
    let mut up = irfft(&spec, 4 * N);
    up.iter_mut().for_each(|v| *v *= 4.0);
    up
}

/// Largest level-matched difference between the 1/6-octave spectra of `a` and `b` from
/// `playable.0` to `playable.1`, dB.
pub fn shape_change(a: &[f64], b: &[f64], fs: f64, playable: (f64, f64)) -> f64 {
    let (sa, sb) = (rfft(a, N), rfft(b, N));
    let step = 2f64.powf(1.0 / 6.0);
    let mut diffs = Vec::new();
    let mut f = playable.0;
    while f < playable.1.min(fs / 2.0) {
        let (k0, k1) = (
            (f * N as f64 / fs).ceil() as usize,
            ((f * step * N as f64 / fs).ceil() as usize).min(N / 2),
        );
        if k1 > k0 {
            let power = |s: &[Complex64]| s[k0..k1].iter().map(|v| v.norm_sqr()).sum::<f64>();
            diffs.push(10.0 * (power(&sa).max(1e-300) / power(&sb).max(1e-300)).log10());
        }
        f *= step;
    }
    let mean = diffs.iter().sum::<f64>() / diffs.len().max(1) as f64;
    diffs.iter().fold(0.0f64, |a, d| a.max((d - mean).abs()))
}

// ----------------------------------------------------------------------------- ΔV

/// Each spot's response per speaker at the FFT's bins (linear), with its weight.
fn spot_gains(speaker: &Speaker, speakers: usize, fs: f64) -> Vec<(f64, Vec<Vec<f64>>)> {
    speaker
        .spots
        .iter()
        .map(|spot| {
            let gains = (0..speakers)
                .map(|ch| {
                    let r = &spot.response_db[ch.min(spot.response_db.len() - 1)];
                    // Only the shape matters: take the level out, so the gate sees programme level.
                    let mean = r.iter().sum::<f64>() / r.len() as f64;
                    at_bins(&speaker.freqs_hz, r, fs)
                        .iter()
                        .map(|d| lin(d - mean))
                        .collect()
                })
                .collect();
            (spot.weight, gains)
        })
        .collect()
}

/// ΔV of `out` (each speaker's signal after the chain) against `program` at `level`
/// (linear) played straight, through `spots`.
fn delta_v(
    program: &Program,
    level: f64,
    out: &[Vec<f64>],
    spots: &[(f64, Vec<Vec<f64>>)],
    fs: f64,
) -> DeltaV {
    let through = |spec: &[Complex64], g: &[f64], scale: f64| -> Vec<f64> {
        let s: Vec<Complex64> = spec.iter().zip(g).map(|(x, g)| x * g * scale).collect();
        irfft(&s, N)
    };
    let out_specs: Vec<Vec<Complex64>> = out.iter().map(|y| rfft(y, N)).collect();
    let mut sound = 0.0;
    let mut per_speaker = vec![0.0; out.len()];
    let mut weight = 0.0;
    for (w, gains) in spots {
        let before: Vec<Vec<f64>> = gains
            .iter()
            .map(|g| through(&program.spectrum, g, level))
            .collect();
        let after: Vec<Vec<f64>> = out_specs
            .iter()
            .zip(gains)
            .map(|(s, g)| through(s, g, 1.0))
            .collect();
        let loud = |x: &[&[f64]]| lufs::integrated(x, fs).unwrap_or(-70.0);
        let refs = |x: &[Vec<f64>]| loud(&x.iter().map(Vec::as_slice).collect::<Vec<_>>());
        sound += w * (refs(&after) - refs(&before));
        for (ch, d) in per_speaker.iter_mut().enumerate() {
            *d += w * (loud(&[&after[ch]]) - loud(&[&before[ch]]));
        }
        weight += w;
    }
    DeltaV {
        sound_lu: sound / weight,
        per_speaker_lu: per_speaker.iter().map(|d| d / weight).collect(),
    }
}

fn shifted(d: &DeltaV, by: f64) -> DeltaV {
    DeltaV {
        sound_lu: d.sound_lu + by,
        per_speaker_lu: d.per_speaker_lu.iter().map(|v| v + by).collect(),
    }
}

// ----------------------------------------------------------------------- evaluation

/// The chain's linear part over the test programs, with what does not depend on level
/// or makeup while the limiter is idle.
struct Prepared {
    programs: Arc<Programs>,
    linear: Vec<Linear>,
    spots: Vec<(f64, Vec<Vec<f64>>)>,
    /// Per program, limiter idle and no makeup: ΔV and true peak (linear).
    idle: Vec<(DeltaV, f64)>,
}

fn prepare(
    eq: &Eq,
    preamp_db: f64,
    high_pass_hz: Option<f64>,
    speaker: &Speaker,
    fs: f64,
) -> Prepared {
    let programs = programs(fs);
    let linear = linear(&programs, eq, preamp_db, high_pass_hz);
    let spots = spot_gains(speaker, eq.gain_db.len(), fs);
    let idle = programs
        .programs
        .iter()
        .zip(&linear)
        .map(|(p, l)| {
            let tp = l.peak;
            (delta_v(p, 1.0, &l.channels, &spots, fs), tp)
        })
        .collect();
    Prepared {
        programs,
        linear,
        spots,
        idle,
    }
}

impl Prepared {
    /// Program `i` at `level_db` through `limiter`.
    fn row(&self, i: usize, level_db: f64, limiter: Option<&Limiter>, playable: (f64, f64)) -> Row {
        let (program, l, fs) = (
            &self.programs.programs[i],
            &self.linear[i],
            self.programs.fs,
        );
        let makeup = limiter.map_or(0.0, |m| m.makeup_db);
        let scale = lin(level_db + makeup);
        let (idle_dv, idle_tp) = &self.idle[i];
        let mut row = Row {
            signal: program.name,
            level_db,
            active_share: 0.0,
            max_reduction_db: 0.0,
            shape_change_db: 0.0,
            modulation_db: f64::NEG_INFINITY,
            true_peak_db: db(idle_tp * scale),
            delta_v: shifted(idle_dv, makeup),
        };
        let Some(gain) = limiter.and_then(|m| limiter_gain(&l.side, scale, m, fs)) else {
            return row;
        };
        let cycle = (fs / playable.0).round() as usize;
        (row.active_share, row.max_reduction_db, row.modulation_db) =
            activity(&gain, &l.channels, cycle);
        let out: Vec<Vec<f64>> = l
            .channels
            .iter()
            .map(|c| c.iter().zip(&gain).map(|(x, g)| x * g * scale).collect())
            .collect();
        row.shape_change_db = out
            .iter()
            .zip(&l.channels)
            .fold(0.0f64, |a, (y, x)| a.max(shape_change(y, x, fs, playable)));
        row.true_peak_db = db(out.iter().fold(0.0f64, |a, y| a.max(true_peak(y))));
        row.delta_v = delta_v(program, lin(level_db), &out, &self.spots, fs);
        row
    }

    fn rows(&self, limiter: Option<&Limiter>, playable: (f64, f64)) -> Vec<Row> {
        (0..self.linear.len())
            .flat_map(|i| LEVELS_DB.map(|level| self.row(i, level, limiter, playable)))
            .collect()
    }

    /// Per program at full scale: (share limited, largest reduction, modulation), or
    /// zeros when the limiter is idle.
    fn work(&self, limiter: &Limiter, playable: (f64, f64)) -> Vec<(f64, f64, f64)> {
        let fs = self.programs.fs;
        let scale = lin(limiter.makeup_db);
        self.linear
            .iter()
            .map(|l| match limiter_gain(&l.side, scale, limiter, fs) {
                Some(gain) => activity(&gain, &l.channels, (fs / playable.0).round() as usize),
                None => (0.0, 0.0, f64::NEG_INFINITY),
            })
            .collect()
    }

    /// Whether the cheap limits (activity, reduction, modulation) hold on every program
    /// at full scale, where the limiter works hardest, against `base` (no makeup).
    fn quick_ok(
        &self,
        limiter: &Limiter,
        limits: &Limits,
        playable: (f64, f64),
        base: &[(f64, f64, f64)],
    ) -> bool {
        self.work(limiter, playable).iter().zip(base).all(|(w, b)| {
            w.0 - b.0 <= limits.active_share
                && w.1 <= limits.max_reduction_db.max(b.1)
                && w.2 <= limits.modulation_db.max(b.2 + 1.0)
        })
    }
}

/// Every test program at every level through `chain`, judged through `speaker` over the
/// `playable` range (Hz) at `fs`: 4 programs × [`LEVELS_DB`], in that order.
pub fn evaluate(chain: &Chain, playable: (f64, f64), speaker: &Speaker, fs: f64) -> Vec<Row> {
    prepare(&chain.eq, chain.preamp_db, chain.high_pass_hz, speaker, fs)
        .rows(chain.limiter.as_ref(), playable)
}

/// ΔV of `rows` at full scale, averaged over the programs.
pub fn mean_delta_v(rows: &[Row]) -> DeltaV {
    let top: Vec<&Row> = rows.iter().filter(|r| r.level_db == LEVELS_DB[0]).collect();
    let n = top.len().max(1) as f64;
    DeltaV {
        sound_lu: top.iter().map(|r| r.delta_v.sound_lu).sum::<f64>() / n,
        per_speaker_lu: (0..top.first().map_or(0, |r| r.delta_v.per_speaker_lu.len()))
            .map(|ch| {
                top.iter()
                    .map(|r| r.delta_v.per_speaker_lu[ch])
                    .sum::<f64>()
                    / n
            })
            .collect(),
    }
}

// ------------------------------------------------------------------------ the search

/// What the search may choose from. The threshold is fixed at the ceiling; attack equals
/// lookahead (a shorter attack than the lookahead only steepens the gain's slope).
pub const RELEASES_MS: [f64; 1] = [20.0];
pub const ATTACKS_MS: [f64; 3] = [5.0, 2.5, 1.0];
/// Faster time constants are taken whenever they win back more than this, dB: nothing
/// the limits allow is left unused (owner 2026-12-07); only exact ties go to the gentler.
pub const TIE_DB: f64 = 0.0;

/// What [`optimize`] chose and what it does.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub limiter: Limiter,
    /// The high-pass, kept only if it changes nothing in the playable range by more than
    /// 0.1 dB.
    pub high_pass_hz: Option<f64>,
    /// ΔV at full scale, averaged over the test programs.
    pub delta_v: DeltaV,
    /// What stops ΔV short of 0: "nothing: ΔV is 0", "limiter activity", "limiter
    /// reduction", "gain modulation", "shape change", "true peak", or "makeup limit".
    pub limited_by: &'static str,
    /// Whether the makeup keeps every limit against the no-makeup baseline
    /// ([`Limits::broken_against`]).
    pub within_limits: bool,
    /// The same chain with no makeup: what the equalizer alone gives the limiter to do.
    pub baseline: Vec<Row>,
    /// Every program at every level with the chosen settings.
    pub rows: Vec<Row>,
}

/// A 2nd-order Butterworth high-pass's cut at `f`, dB (≥ 0).
pub fn high_pass_cut_db(corner_hz: f64, f: f64) -> f64 {
    10.0 * (1.0 + (corner_hz / f).powi(4)).log10()
}

/// The makeup and limiter time constants for the equalizer `eq` with `preamp_db`, under
/// `limits`, each judged against the same chain with no makeup
/// ([`Limits::broken_against`]): strictly first no limit broken on any test program at any level, then ΔV
/// (through `speaker`) as close to 0 as that allows and never above it; makeup in 0.1 dB
/// steps from 0 to `max_makeup_db`. Among time constants that allow the same makeup
/// (within [`TIE_DB`]), the longest release, then the longest attack (the gentlest gain
/// moves). `high_pass_hz` is
/// used if it cuts at most 0.1 dB at the bottom of `playable` (Hz). The threshold is
/// `threshold_db`.
#[allow(clippy::too_many_arguments)] // one call site per export; each is a distinct fact
pub fn optimize(
    eq: &Eq,
    preamp_db: f64,
    high_pass_hz: Option<f64>,
    playable: (f64, f64),
    speaker: &Speaker,
    threshold_db: f64,
    max_makeup_db: f64,
    limits: &Limits,
    fs: f64,
) -> Choice {
    let high_pass_hz = high_pass_hz.filter(|hp| high_pass_cut_db(*hp, playable.0) <= 0.1);
    let prepared = prepare(eq, preamp_db, high_pass_hz, speaker, fs);
    let limiter = |release_ms: f64, attack_ms: f64, steps: i64| Limiter {
        threshold_db,
        attack_ms,
        release_ms,
        lookahead_ms: attack_ms,
        makeup_db: steps as f64 / 10.0,
    };
    // Loudness to win back: ΔV with the limiter idle and no makeup.
    let n = prepared.idle.len() as f64;
    let behind = -prepared.idle.iter().map(|(d, _)| d.sound_lu).sum::<f64>() / n;
    let wanted = (behind * 10.0).round() as i64;
    let cap = wanted
        .min((max_makeup_db * 10.0 + 1e-9).floor() as i64)
        .max(0);
    // Up to here the limiter never moves on any program: always within the cheap limits.
    let loudest = prepared.linear.iter().fold(0.0f64, |a, l| a.max(l.peak));
    let idle_steps = (((threshold_db - db(loudest)) * 10.0).floor() as i64).clamp(0, cap);
    let mut found = vec![(RELEASES_MS[0], ATTACKS_MS[0], idle_steps)];
    for release in RELEASES_MS {
        for attack in ATTACKS_MS {
            let base = prepared.work(&limiter(release, attack, 0), playable);
            let ok =
                |s: i64| prepared.quick_ok(&limiter(release, attack, s), limits, playable, &base);
            let (mut lo, mut hi) = (idle_steps, cap + 1);
            if !ok(lo) {
                continue;
            }
            while hi - lo > 1 {
                let mid = (lo + hi) / 2;
                if ok(mid) {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            found.push((release, attack, lo));
        }
    }
    // The largest makeup wins; among time constants within TIE_DB of it the gentlest
    // (listed first).
    let most = found.iter().map(|f| f.2).max().unwrap_or(idle_steps);
    let tie = (TIE_DB * 10.0).round() as i64;
    let mut best = *found
        .iter()
        .find(|f| f.2 + tie >= most)
        .unwrap_or(&found[0]);
    // The full check (shape, true peak, every level); step down while it fails.
    let mut limited_by = if best.2 == wanted {
        "nothing: ΔV is 0"
    } else if best.2 == cap {
        "makeup limit"
    } else {
        "limiter activity"
    };
    let base = prepared.rows(Some(&limiter(best.0, best.1, 0)), playable);
    let judge = |rows: &[Row]| {
        rows.iter()
            .zip(&base)
            .find_map(|(r, b)| limits.broken_against(r, b))
    };
    if best.2 < cap {
        let over = prepared.rows(Some(&limiter(best.0, best.1, best.2 + 1)), playable);
        limited_by = judge(&over).unwrap_or(limited_by);
    }
    loop {
        let chosen = limiter(best.0, best.1, best.2);
        let rows = prepared.rows(Some(&chosen), playable);
        let broken = judge(&rows);
        if let Some(what) = broken
            && best.2 > 0
        {
            limited_by = what;
            best.2 -= 1;
            continue;
        }
        return Choice {
            limiter: chosen,
            high_pass_hz,
            delta_v: mean_delta_v(&rows),
            limited_by: broken.unwrap_or(limited_by),
            within_limits: broken.is_none(),
            rows,
            baseline: base.clone(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_have_their_crest_factors() {
        let p = programs(48_000.0);
        for (program, want) in p.programs.iter().zip([6.0, 12.0, 18.0]) {
            let got = crest_db(&program.samples);
            assert!((got - want).abs() < 0.05, "{}: {got:.2} dB", program.name);
        }
        assert!(p.programs.iter().all(|p| {
            (p.samples.iter().fold(0.0f64, |a, v| a.max(v.abs())) - 1.0).abs() < 1e-12
        }));
    }

    /// The limiter holds the ceiling, turns a lone peak down by its overshoot, and is
    /// back to unity one attack later; under the threshold it does nothing.
    #[test]
    fn limiter_shape() {
        let fs = 48_000.0;
        let lim = Limiter {
            threshold_db: -1.0,
            attack_ms: 5.0,
            release_ms: 20.0,
            lookahead_ms: 5.0,
            makeup_db: 0.0,
        };
        let mut side = vec![0.1; 9_600];
        side[4_800] = 1.0;
        assert!(limiter_gain(&side, 0.5, &lim, fs).is_none());
        let g = limiter_gain(&side, 1.0, &lim, fs).expect("limited");
        assert!((db(g[4_800]) + 1.0).abs() < 1e-6, "{}", db(g[4_800]));
        assert_eq!(g[4_800 - 241], 1.0);
        assert!(g[4_800 - 120] < 1.0 && g[4_800 + 120] < 1.0);
        assert_eq!(g[4_800 + 241], 1.0);
        // A steady tone over the threshold never leaves over the ceiling.
        let tone: Vec<f64> = (0..9_600).map(|i| (i as f64 * 0.13).sin().abs()).collect();
        let g = limiter_gain(&tone, 2.0, &lim, fs).unwrap();
        let top = tone
            .iter()
            .zip(&g)
            .fold(0.0f64, |a, (s, g)| a.max(s * g * 2.0));
        assert!(db(top) <= -1.0 + 1e-6, "{}", db(top));
    }
}
