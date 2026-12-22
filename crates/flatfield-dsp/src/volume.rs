//! The playback chain as a pure model, and the one volume setting it allows: equalizer (a
//! magnitude response, taken as minimum phase, which is what an IIR equalizer and the
//! convolver files are) → output gain → optional high-pass (4th-order Butterworth,
//! 24 dB/octave) →
//! stereo-linked look-ahead limiter (the LSP/EasyEffects "Herm Thin" limiter in its "True
//! Peak" oversampling mode, which on the real plugin keeps every test program under
//! 0 dBTP at a −1 dB ceiling where no oversampling let a loud master out at +1.2 dBTP:
//! `tests/limiter_real.rs`).
//!
//! The chain is played, in the model, over fixed test programs ([`programs`]) at full
//! scale. EasyEffects sits before the system volume, so its limiter sees the music's
//! digital level, and music is mastered to full scale: 0 dBFS peaks are the normal case,
//! and a quieter program only gives the limiter less to do.
//!
//! One knob: the output gain ([`output_gain`]). A broadband linked limiter scales all
//! frequencies together, so it cannot bend the curve; its risk is distortion while its
//! gain moves. So it must stay all but idle: the gain is the largest at which, on every
//! program, the limiter turns down fewer than 1% of samples and none by more than 3 dB.
//! What that costs in loudness is ΔV: BS.1770 loudness ([`crate::lufs`]) of the program
//! through chain and speaker, minus through the speaker alone, per measurement spot
//! (weighted). A chain with no limiter gets the same gain or, if lower, the gain that
//! keeps every program's true peak (4× oversampled), and a full-scale tone at the
//! equalizer's largest gain, under 0 dBTP.

use std::sync::{Arc, Mutex};

use num_complex::Complex64;

use crate::biquad::{Cascade, FilterSpec};
use crate::lufs;

/// Samples per test program (2.7 s at 48 kHz).
const N: usize = 1 << 17;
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
    /// Input gain, dB.
    pub makeup_db: f64,
}

/// An equalizer as what it plays: each speaker's gain (dB, preamp not included) at
/// `freqs_hz` (ascending). Minimum phase is assumed.
#[derive(Clone, Debug, PartialEq)]
pub struct Eq {
    pub freqs_hz: Vec<f64>,
    pub gain_db: Vec<Vec<f64>>,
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

/// The FFT plans this module uses, made once per length ([`crate::fft`] plans anew on
/// every call, which costs more than the transform at these lengths).
fn plans() -> std::sync::MutexGuard<'static, realfft::RealFftPlanner<f64>> {
    static PLANS: std::sync::OnceLock<Mutex<realfft::RealFftPlanner<f64>>> =
        std::sync::OnceLock::new();
    PLANS
        .get_or_init(|| Mutex::new(realfft::RealFftPlanner::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// [`crate::fft::rfft`] with a kept plan.
fn rfft(x: &[f64], n: usize) -> Vec<Complex64> {
    let plan = plans().plan_fft_forward(n);
    let mut input = vec![0.0; n];
    let m = x.len().min(n);
    input[..m].copy_from_slice(&x[..m]);
    let mut out = plan.make_output_vec();
    plan.process(&mut input, &mut out)
        .expect("rfft: buffer sizes are set by the plan");
    out
}

/// [`crate::fft::irfft`] with a kept plan.
fn irfft(spec: &[Complex64], n: usize) -> Vec<f64> {
    let plan = plans().plan_fft_inverse(n);
    let mut input = spec.to_vec();
    input[0].im = 0.0;
    input[n / 2].im = 0.0;
    let mut out = plan.make_output_vec();
    plan.process(&mut input, &mut out)
        .expect("irfft: buffer sizes are set by the plan");
    let scale = 1.0 / n as f64;
    out.iter_mut().for_each(|v| *v *= scale);
    out
}

fn lin(db: f64) -> f64 {
    (db * (std::f64::consts::LN_10 / 20.0)).exp()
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

/// Pink noise (exact `1/f` power over 20 Hz..20 kHz, random phases) shaped toward
/// `target_db` crest factor by alternating soft/hard amplitude shaping and spectral
/// projection. Peak 1.0.
fn shaped_pink_with_crest(n: usize, target_db: f64, fs: f64, seed: u64) -> Vec<f64> {
    let mag: Vec<f64> = (0..=n / 2)
        .map(|k| {
            let f = k as f64 * fs / n as f64;
            if (20.0..=20_000.0).contains(&f) {
                1.0 / f.sqrt()
            } else {
                0.0
            }
        })
        .collect();
    let mut state = seed;
    let spec: Vec<Complex64> = mag
        .iter()
        .map(|m| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let phase = ((state >> 11) as f64 / (1u64 << 53) as f64) * std::f64::consts::TAU;
            Complex64::from_polar(*m, phase)
        })
        .collect();
    let mut x = irfft(&spec, n);
    let mut best = x.clone();
    let mut best_err = (crest_db(&best) - target_db).abs();
    for _ in 0..80 {
        let c = crest_db(&x);
        let err = (c - target_db).abs();
        if err < best_err {
            best_err = err;
            best.clone_from(&x);
        }
        if err < 0.1 {
            break;
        }
        let rms = (x.iter().map(|v| v * v).sum::<f64>() / n as f64).sqrt();
        if c > target_db {
            let a = rms * lin(target_db);
            x.iter_mut().for_each(|v| *v = v.clamp(-a, a));
        } else {
            x.iter_mut()
                .for_each(|v| *v = v.signum() * (v.abs() / rms).powf(1.3) * rms);
        }
        let s = rfft(&x, n);
        let proj: Vec<Complex64> = s
            .iter()
            .zip(&mag)
            .map(|(c, m)| {
                let norm = c.norm();
                if norm > 0.0 {
                    c / norm * m
                } else {
                    Complex64::new(0.0, 0.0)
                }
            })
            .collect();
        x = irfft(&proj, n);
    }
    normalize(&mut best);
    best
}

/// The test programs at `fs` (built once per rate): pink noise at crest factors of 6, 12
/// and 18 dB, a bass-heavy programme, and two additional independent spectrally-shaped
/// 6 dB-crest pink-noise realizations so gain calibration does not overfit a single seed.
/// Deterministic.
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
        (
            "pink noise, crest 6 dB (shaped A)",
            shaped_pink_with_crest(N, 6.0, fs, 0x243F_6A88_85A3_08D3),
        ),
        (
            "pink noise, crest 6 dB (shaped B)",
            shaped_pink_with_crest(N, 6.0, fs, 0x1319_8A2E_0370_7344),
        ),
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

/// Cached `ln(k)` for FFT bin indices `k = 0..=N/2` so `at_bins` never calls `ln` per bin.
fn ln_bins() -> &'static [f64] {
    static LN_K: std::sync::OnceLock<Vec<f64>> = std::sync::OnceLock::new();
    LN_K.get_or_init(|| (0..=N / 2).map(|k| (k as f64).ln()).collect())
}

/// `db` (at `freqs`, ascending) at each of the FFT's bins: straight lines over log
/// frequency, the end values held beyond the ends.
fn at_bins(freqs: &[f64], db: &[f64], fs: f64) -> Vec<f64> {
    let m = freqs.len();
    let total = N / 2 + 1;
    let mut out = vec![0.0; total];
    if m <= 1 {
        out.fill(db[0]);
        return out;
    }
    let df = fs / N as f64;
    let inv_df = N as f64 / fs;
    let ln_df = df.ln();
    let ln_k = ln_bins();
    let k_start = ((freqs[0] * inv_df).floor() as usize + 1).min(total);
    out[..k_start].fill(db[0]);
    let mut k = k_start;
    for j in 0..m - 1 {
        let f_hi = freqs[j + 1];
        let k_end = ((f_hi * inv_df).ceil() as usize).min(total);
        if k >= k_end {
            continue;
        }
        let ln_f0 = freqs[j].ln();
        let inv_dln = 1.0 / (f_hi.ln() - ln_f0);
        let d0 = db[j];
        let dd = db[j + 1] - d0;
        let base = ln_df - ln_f0;
        let ln_slice = &ln_k[k..k_end];
        let out_slice = &mut out[k..k_end];
        for (o, &lk) in out_slice.iter_mut().zip(ln_slice) {
            let t = ((lk + base) * inv_dln).clamp(0.0, 1.0);
            *o = d0 + t * dd;
        }
        k = k_end;
        if k >= total {
            break;
        }
    }
    if k < total {
        out[k..].fill(db[db.len() - 1]);
    }
    out
}

/// The minimum-phase response with magnitude `db_bins` (folded real cepstrum).
fn min_phase(db_bins: &[f64]) -> Vec<Complex64> {
    let scale = std::f64::consts::LN_10 / 20.0;
    let ln: Vec<Complex64> = db_bins
        .iter()
        .map(|d| Complex64::new(d * scale, 0.0))
        .collect();
    let mut c = irfft(&ln, N);
    for v in &mut c[1..N / 2] {
        *v *= 2.0;
    }
    c[N / 2 + 1..].fill(0.0);
    let spec = rfft(&c, N);
    crate::fast_eval::complex_exp_slice(&spec)
}

/// One program at full scale through the chain's linear part (equalizer, high-pass) at
/// an output gain of 0 dB: each speaker's signal, and the limiter's side-chain (the
/// largest of them, sample by sample, true peaks included).
struct Linear {
    channels: Vec<Vec<f64>>,
    side: Vec<f64>,
    peak: f64,
}

/// 4th-order Butterworth (24 dB/octave) high-pass biquad Q values:
/// `1 / (2·cos(π/8))` and `1 / (2·cos(3π/8))`.
pub const HIGH_PASS_Q: [f64; 2] = [0.541_196_100_146_197, 1.306_562_964_876_376_6];

/// Two cascaded 2nd-order high-pass sections forming a 4th-order (24 dB/octave)
/// Butterworth high-pass at `f0` Hz (−3.01 dB at `f0`, maximally flat passband).
pub fn high_pass_specs(f0: f64) -> [FilterSpec; 2] {
    [
        FilterSpec::Highpass {
            f0,
            q: HIGH_PASS_Q[0],
        },
        FilterSpec::Highpass {
            f0,
            q: HIGH_PASS_Q[1],
        },
    ]
}

fn linear(p: &Programs, eq: &Eq, high_pass_hz: Option<f64>) -> Vec<Linear> {
    let responses: Vec<Vec<Complex64>> = eq
        .gain_db
        .iter()
        .map(|g| min_phase(&at_bins(&eq.freqs_hz, g, p.fs)))
        .collect();
    let hp = high_pass_hz.map(|f0| Cascade::from_specs(&high_pass_specs(f0), p.fs));
    let one = |program: &Program| {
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
            // Boundary samples i = 0 and i = N - 1; middle loop is bounds-check-free.
            side[0] = up[0..3].iter().fold(side[0], |a, v| a.max(v.abs()));
            for (i, slot) in side.iter_mut().enumerate().take(N - 1).skip(1) {
                let base = 4 * i - 2;
                let w = &up[base..base + 5];
                let m = w[0]
                    .abs()
                    .max(w[1].abs())
                    .max(w[2].abs())
                    .max(w[3].abs())
                    .max(w[4].abs());
                if m > *slot {
                    *slot = m;
                }
            }
            let last_start = 4 * (N - 1) - 2;
            side[N - 1] = up[last_start..4 * N]
                .iter()
                .fold(side[N - 1], |a, v| a.max(v.abs()));
        }
        let peak = side.iter().fold(0.0f64, |a, v| a.max(*v));
        Linear {
            channels,
            side,
            peak,
        }
    };
    // One thread per program: they share nothing.
    std::thread::scope(|scope| {
        let one = &one;
        let handles: Vec<_> = p
            .programs
            .iter()
            .map(|program| scope.spawn(move || one(program)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("a test program's chain"))
            .collect()
    })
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
    // Only indices where `side[i] > thr` can ever exceed `thr` (since `g[i] <= 1`).
    let mut over: Vec<usize> = Vec::new();
    for (i, &s) in side.iter().enumerate() {
        if s > thr {
            over.push(i);
        }
    }
    if over.is_empty() {
        return None;
    }
    let mut g = vec![1.0f64; n];
    let attack = ((lim.attack_ms.min(lim.lookahead_ms) * 1e-3 * fs).round() as usize).max(1);
    // Measured on the real plugin (tests/limiter_real.rs): in "Herm Thin" the gain comes
    // back over the attack time, mirrored around the peak; the release setting changes
    // nothing (1 to 20 ms tried), nor does a lookahead longer than the attack.
    let release = attack;
    let smooth = |t: f64| t * t * (3.0 - 2.0 * t);
    // Forward-ordered attack table so both attack and release loops walk forward in AVX2.
    let att_curve_fwd: Vec<f64> = (0..=attack)
        .map(|j| smooth(1.0 - (attack - j) as f64 / attack as f64))
        .collect();
    let rel_curve: Vec<f64> = (0..release.saturating_sub(1))
        .map(|d| 1.0 - smooth((d + 1) as f64 / release as f64))
        .collect();
    let thr_tol = thr * (1.0 + 1e-9);
    let mut active = over.clone();
    let mut next_active = Vec::with_capacity(active.len());
    for _pass in 0..32 {
        let mut any = false;
        next_active.clear();
        for &i in &active {
            let v = side[i] * g[i];
            if v <= thr_tol {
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
                next_active.push(i);
                continue;
            }
            let k = 1.0 - thr / v;
            let lo = i.saturating_sub(attack);
            let len_att = i - lo + 1;
            crate::fast_eval::mul_one_minus_k_exact(
                &mut g[lo..=i],
                &att_curve_fwd[attack + 1 - len_att..],
                k,
            );
            let hi = (i + release).min(n);
            let len_rel = hi.saturating_sub(i + 1);
            if len_rel > 0 {
                crate::fast_eval::mul_one_minus_k_exact(
                    &mut g[i + 1..hi],
                    &rel_curve[..len_rel],
                    k,
                );
            }
            any = true;
        }
        if !any {
            break;
        }
        std::mem::swap(&mut active, &mut next_active);
    }
    // Whatever 32 passes left over (never seen): the ceiling holds regardless.
    // For indices with `side[i] <= thr`, `thr / side[i] >= 1.0 >= g[i]`, so only `over`
    // can ever be clamped.
    for &i in &over {
        g[i] = g[i].min(thr / side[i].max(1e-30));
    }
    Some(g)
}

/// True peak of `x` (4× oversampled, band-limited; `x` is one test program long), linear.
pub fn true_peak(x: &[f64]) -> f64 {
    oversampled(x).iter().fold(0.0f64, |a, v| a.max(v.abs()))
}

/// `x` at four times its rate (band-limited interpolation).
fn oversampled(x: &[f64]) -> Vec<f64> {
    let mut spec = rfft(x, N);
    // Fold `4.0 / (4 * N) = 1.0 / N` into the input spectrum to skip a 524k post-scale pass.
    let scale = 1.0 / N as f64;
    for v in &mut spec {
        *v *= scale;
    }
    spec[0].im = 0.0;
    spec[N / 2].im = 0.0;
    spec.resize(2 * N + 1, Complex64::new(0.0, 0.0));
    let plan = plans().plan_fft_inverse(4 * N);
    let mut up = plan.make_output_vec();
    plan.process(&mut spec, &mut up)
        .expect("irfft: buffer sizes are set by the plan");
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
    let db_to_ln = std::f64::consts::LN_10 / 20.0;
    speaker
        .spots
        .iter()
        .map(|spot| {
            let gains = (0..speakers)
                .map(|ch| {
                    let r = &spot.response_db[ch.min(spot.response_db.len() - 1)];
                    // Only the shape matters: take the level out, so the gate sees programme level.
                    let mean = r.iter().sum::<f64>() / r.len() as f64;
                    let bins = at_bins(&speaker.freqs_hz, r, fs);
                    crate::fast_eval::exp_offset_scaled(&bins, mean, db_to_ln)
                })
                .collect();
            (spot.weight, gains)
        })
        .collect()
}

/// Precomputed uncorrected speaker loudness per spot: `(all-speakers LUFS, per-speaker LUFS)`.
struct BeforeLoudness {
    spots: Vec<(f64, Vec<f64>)>,
    weight: f64,
}

/// Reusable workspace for batched spot loudness evaluation (4 channels filtered simultaneously
/// in AVX2 K-weighting, with `1 / N` folded into the spectrum before `irfft`).
struct LoudnessScratch {
    in_buf: Vec<Complex64>,
    out_bufs: [Vec<f64>; 4],
    fft_scratch: Vec<Complex64>,
}

impl LoudnessScratch {
    fn new(inv_plan: &Arc<dyn realfft::ComplexToReal<f64>>) -> Self {
        LoudnessScratch {
            in_buf: Vec::with_capacity(N / 2 + 1),
            out_bufs: [
                inv_plan.make_output_vec(),
                inv_plan.make_output_vec(),
                inv_plan.make_output_vec(),
                inv_plan.make_output_vec(),
            ],
            fft_scratch: inv_plan.make_scratch_vec(),
        }
    }
}

fn spots_loudness(
    specs: &[&[Complex64]],
    spots: &[(f64, Vec<Vec<f64>>)],
    scale: f64,
    stages: &[lufs::Coeffs; 2],
    fs: f64,
    inv_plan: &Arc<dyn realfft::ComplexToReal<f64>>,
    ws: &mut LoudnessScratch,
) -> Vec<(f64, Vec<f64>)> {
    let sc = scale / N as f64;
    let total_ch: usize = spots.iter().map(|(_, g)| g.len()).sum();
    let mut flat: Vec<(usize, usize, &[f64])> = Vec::with_capacity(total_ch);
    for (s_idx, (_, gains)) in spots.iter().enumerate() {
        for (ch, g) in gains.iter().enumerate() {
            flat.push((s_idx, ch, g.as_slice()));
        }
    }
    let mut sum_powers: Vec<Vec<f64>> = vec![Vec::new(); spots.len()];
    let mut per_ch: Vec<Vec<f64>> = spots.iter().map(|(_, g)| vec![-70.0; g.len()]).collect();

    let run_irfft = |spec: &[Complex64],
                     g: &[f64],
                     dst: &mut Vec<f64>,
                     in_buf: &mut Vec<Complex64>,
                     fft_scratch: &mut Vec<Complex64>| {
        in_buf.clear();
        in_buf.extend(spec.iter().zip(g).map(|(x, &gi)| x * (gi * sc)));
        in_buf[0].im = 0.0;
        in_buf[N / 2].im = 0.0;
        inv_plan
            .process_with_scratch(in_buf, dst, fft_scratch)
            .expect("irfft: buffer sizes are set by the plan");
    };

    let mut record = |s_idx: usize, ch: usize, p: Vec<f64>| {
        per_ch[s_idx][ch] = lufs::integrated_from_powers(&p).unwrap_or(-70.0);
        if sum_powers[s_idx].is_empty() {
            sum_powers[s_idx] = p;
        } else {
            for (dst, src) in sum_powers[s_idx].iter_mut().zip(&p) {
                *dst += *src;
            }
        }
    };

    let mut idx = 0;
    while idx + 4 <= flat.len() {
        for lane in 0..4 {
            let (_, ch, g) = flat[idx + lane];
            let spec = specs[ch.min(specs.len() - 1)];
            run_irfft(
                spec,
                g,
                &mut ws.out_bufs[lane],
                &mut ws.in_buf,
                &mut ws.fft_scratch,
            );
        }
        let chs = [
            ws.out_bufs[0].as_slice(),
            ws.out_bufs[1].as_slice(),
            ws.out_bufs[2].as_slice(),
            ws.out_bufs[3].as_slice(),
        ];
        if let Some(powers) = lufs::channel_block_powers_4(chs, N, stages, fs) {
            for (lane, p) in powers.into_iter().enumerate() {
                let (s_idx, ch, _) = flat[idx + lane];
                record(s_idx, ch, p);
            }
        }
        idx += 4;
    }
    while idx + 2 <= flat.len() {
        for lane in 0..2 {
            let (_, ch, g) = flat[idx + lane];
            let spec = specs[ch.min(specs.len() - 1)];
            run_irfft(
                spec,
                g,
                &mut ws.out_bufs[lane],
                &mut ws.in_buf,
                &mut ws.fft_scratch,
            );
        }
        let chs = [ws.out_bufs[0].as_slice(), ws.out_bufs[1].as_slice()];
        if let Some(powers) = lufs::channel_block_powers_2(chs, N, stages, fs) {
            for (lane, p) in powers.into_iter().enumerate() {
                let (s_idx, ch, _) = flat[idx + lane];
                record(s_idx, ch, p);
            }
        }
        idx += 2;
    }
    while idx < flat.len() {
        let (s_idx, ch, g) = flat[idx];
        let spec = specs[ch.min(specs.len() - 1)];
        run_irfft(
            spec,
            g,
            &mut ws.out_bufs[0],
            &mut ws.in_buf,
            &mut ws.fft_scratch,
        );
        if let Some(p) = lufs::channel_block_powers(&ws.out_bufs[0], N, stages, fs) {
            record(s_idx, ch, p);
        }
        idx += 1;
    }

    sum_powers
        .into_iter()
        .zip(per_ch)
        .map(|(sp, pc)| {
            let sound = if sp.is_empty() {
                -70.0
            } else {
                lufs::integrated_from_powers(&sp).unwrap_or(-70.0)
            };
            (sound, pc)
        })
        .collect()
}

fn before_loudness(
    program: &Program,
    level: f64,
    spots: &[(f64, Vec<Vec<f64>>)],
    stages: &[lufs::Coeffs; 2],
    fs: f64,
    inv_plan: &Arc<dyn realfft::ComplexToReal<f64>>,
    ws: &mut LoudnessScratch,
) -> BeforeLoudness {
    let spec = [&program.spectrum[..]];
    let weight: f64 = spots.iter().map(|(w, _)| *w).sum();
    let out = spots_loudness(&spec, spots, level, stages, fs, inv_plan, ws);
    BeforeLoudness { spots: out, weight }
}

/// ΔV of `out` (each speaker's signal after the chain) against `before` through `spots`.
fn delta_v_against(
    before: &BeforeLoudness,
    out: &[Vec<f64>],
    spots: &[(f64, Vec<Vec<f64>>)],
    stages: &[lufs::Coeffs; 2],
    fs: f64,
    inv_plan: &Arc<dyn realfft::ComplexToReal<f64>>,
    ws: &mut LoudnessScratch,
) -> DeltaV {
    let out_specs: Vec<Vec<Complex64>> = out.iter().map(|y| rfft(y, N)).collect();
    let spec_refs: Vec<&[Complex64]> = out_specs.iter().map(Vec::as_slice).collect();
    let after = spots_loudness(&spec_refs, spots, 1.0, stages, fs, inv_plan, ws);
    let mut sound = 0.0;
    let mut per_speaker = vec![0.0; out.len()];
    for (((w, _), (a_sound, a_ch)), (b_sound, b_ch)) in spots.iter().zip(&after).zip(&before.spots)
    {
        sound += w * (a_sound - b_sound);
        for ch in 0..per_speaker.len() {
            per_speaker[ch] += w * (a_ch[ch] - b_ch[ch]);
        }
    }
    DeltaV {
        sound_lu: sound / before.weight,
        per_speaker_lu: per_speaker.iter().map(|d| d / before.weight).collect(),
    }
}

fn shifted(d: &DeltaV, by: f64) -> DeltaV {
    DeltaV {
        sound_lu: d.sound_lu + by,
        per_speaker_lu: d.per_speaker_lu.iter().map(|v| v + by).collect(),
    }
}

// ------------------------------------------------------------------ the output gain

/// The limiter's attack (and lookahead), ms: fixed, not searched. On the real plugin
/// (`tests/limiter_real.rs`) the gain dips and is back within twice the attack whatever the
/// release says, so the attack is the only time constant there is; 5 ms is the longest
/// tried there, the gentlest gain slope, and the whole dip (10 ms) still ends inside one
/// cycle of any bass under 100 Hz. Shorter attacks only steepen the slope: with the
/// limiter held under 1% of samples they buy no loudness worth their distortion.
pub const ATTACK_MS: f64 = 5.0;
/// The limiter's release setting, ms: twice the lookahead, the most LSP's limiter runs
/// (it silently holds a longer one to that), so the file says what plays; inert in
/// "Herm Thin" anyway.
pub const RELEASE_MS: f64 = 2.0 * ATTACK_MS;
/// The output gain is found to this step, dB.
pub const STEP_DB: f64 = 0.05;
/// The rule: on every test program at full scale the limiter turns down fewer than this
/// share of samples (by more than [`ACTIVE_OVER_DB`]) — held to 0.4% internally across
/// multiple independent 6 dB-crest pink-noise realizations so independent stereo signals
/// through the real LSP limiter stay comfortably under 1%…
pub const MAX_ACTIVE_SHARE: f64 = 0.004;
/// …and never by more than this, dB.
pub const MAX_REDUCTION_DB: f64 = 3.0;
/// Without a limiter the true peak stays this far under 0 dBTP, dB: room for a format's
/// rounding of the filters it is given.
pub const UNLIMITED_MARGIN_DB: f64 = 0.1;

/// What the limiter does on one test program at full scale, at one output gain.
#[derive(Clone, Debug, PartialEq)]
pub struct Work {
    pub signal: &'static str,
    /// True peak going into the limiter, dBTP.
    pub input_peak_db: f64,
    /// Share of samples turned down more than [`ACTIVE_OVER_DB`].
    pub active_share: f64,
    /// Largest gain reduction, dB.
    pub max_reduction_db: f64,
}

impl Work {
    /// Whether this program keeps the rule ([`MAX_ACTIVE_SHARE`], [`MAX_REDUCTION_DB`]).
    pub fn within_rule(&self) -> bool {
        self.active_share < MAX_ACTIVE_SHARE && self.max_reduction_db <= MAX_REDUCTION_DB
    }
}

/// One test program at full scale at the chosen output gains.
#[derive(Clone, Debug, PartialEq)]
pub struct ProgramResult {
    /// The limiter's work at [`OutputGain::limited_db`].
    pub work: Work,
    /// True peak after the limiter, dBTP.
    pub true_peak_db: f64,
    /// ΔV with the limiter at [`OutputGain::limited_db`].
    pub delta_v: DeltaV,
    /// True peak with no limiter at [`OutputGain::unlimited_db`], dBTP.
    pub unlimited_true_peak_db: f64,
    /// ΔV with no limiter at [`OutputGain::unlimited_db`].
    pub unlimited_delta_v: DeltaV,
}

/// The one volume setting of a sound: the gain after the equalizer (its preamp).
#[derive(Clone, Debug, PartialEq)]
pub struct OutputGain {
    /// For a chain that ends in the limiter: the largest gain (to [`STEP_DB`]) at which
    /// every test program keeps the rule.
    pub limited_db: f64,
    /// For a chain with no limiter: the largest gain that also keeps every program's true
    /// peak, and a full-scale tone at the equalizer's largest gain, [`UNLIMITED_MARGIN_DB`]
    /// under 0 dBTP (never above `limited_db`).
    pub unlimited_db: f64,
    /// The program that stops `limited_db` from going higher.
    pub limited_by: &'static str,
    pub programs: Vec<ProgramResult>,
    /// ΔV averaged over the programs, with the limiter and without.
    pub delta_v: DeltaV,
    pub unlimited_delta_v: DeltaV,
}

fn limiter_at(threshold_db: f64, gain_db: f64) -> Limiter {
    Limiter {
        threshold_db,
        attack_ms: ATTACK_MS,
        release_ms: RELEASE_MS,
        lookahead_ms: ATTACK_MS,
        makeup_db: gain_db,
    }
}

/// The limiter's gain and work on one equalized program at `gain_db`.
fn work_of(
    name: &'static str,
    l: &Linear,
    gain_db: f64,
    threshold_db: f64,
    fs: f64,
) -> (Work, Option<Vec<f64>>) {
    let gain = limiter_gain(
        &l.side,
        lin(gain_db),
        &limiter_at(threshold_db, gain_db),
        fs,
    );
    let (active_share, max_reduction_db) = gain.as_ref().map_or((0.0, 0.0), |g| {
        let active = lin(-ACTIVE_OVER_DB);
        (
            g.iter().filter(|g| **g < active).count() as f64 / g.len() as f64,
            -db(g.iter().fold(1.0f64, |a, g| a.min(*g))),
        )
    });
    let work = Work {
        signal: name,
        input_peak_db: db(l.peak) + gain_db,
        active_share,
        max_reduction_db,
    };
    (work, gain)
}

/// Whether the program keeps the rule at `gain_db`. The two cheap bounds first: a peak
/// more than [`MAX_REDUCTION_DB`] over the ceiling is turned down at least that much, and
/// every sample more than [`ACTIVE_OVER_DB`] over the ceiling is an active one.
fn keeps_rule(l: &Linear, gain_db: f64, threshold_db: f64, fs: f64) -> bool {
    if db(l.peak) + gain_db - threshold_db > MAX_REDUCTION_DB {
        return false;
    }
    let over = lin(threshold_db + ACTIVE_OVER_DB - gain_db);
    let n_over = l.side.iter().filter(|s| **s > over).count();
    if n_over as f64 >= MAX_ACTIVE_SHARE * l.side.len() as f64 {
        return false;
    }
    work_of("", l, gain_db, threshold_db, fs).0.within_rule()
}

/// What the limiter does on every test program at full scale with the equalizer `eq`,
/// `high_pass_hz` and the output gain `gain_db` in front of it.
pub fn work(
    eq: &Eq,
    high_pass_hz: Option<f64>,
    gain_db: f64,
    threshold_db: f64,
    fs: f64,
) -> Vec<Work> {
    let programs = programs(fs);
    linear(&programs, eq, high_pass_hz)
        .iter()
        .zip(&programs.programs)
        .map(|(l, p)| work_of(p.name, l, gain_db, threshold_db, fs).0)
        .collect()
}

fn mean(of: &[&DeltaV]) -> DeltaV {
    let n = of.len().max(1) as f64;
    DeltaV {
        sound_lu: of.iter().map(|d| d.sound_lu).sum::<f64>() / n,
        per_speaker_lu: (0..of.first().map_or(0, |d| d.per_speaker_lu.len()))
            .map(|ch| of.iter().map(|d| d.per_speaker_lu[ch]).sum::<f64>() / n)
            .collect(),
    }
}

fn key(eq: &Eq, high_pass_hz: Option<f64>, speaker: &Speaker, threshold_db: f64, fs: f64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut put = |v: &[f64]| {
        v.len().hash(&mut h);
        v.iter().for_each(|x| x.to_bits().hash(&mut h));
    };
    put(&eq.freqs_hz);
    eq.gain_db.iter().for_each(|g| put(g));
    put(&[high_pass_hz.unwrap_or(-1.0), threshold_db, fs]);
    put(&speaker.freqs_hz);
    for spot in &speaker.spots {
        put(&[spot.weight]);
        spot.response_db.iter().for_each(|r| put(r));
    }
    h.finish()
}

/// The output gain for the equalizer `eq` (and `high_pass_hz`, when the speakers have
/// one) in front of a limiter with its ceiling at `threshold_db`, with loudness judged
/// through `speaker`, at `fs`.
///
/// One knob, one rule: [`OutputGain::limited_db`] is the largest gain at which every test
/// program at full scale keeps the limiter under [`MAX_ACTIVE_SHARE`] of samples and
/// [`MAX_REDUCTION_DB`]. The limiter's work only grows with the gain, so the gain is
/// bisected (to [`STEP_DB`]) between "limiter idle on every program" and 3 dB above the
/// loudest peak reaching the ceiling, where the rule is surely broken. Computed once per
/// sound: the answer is kept, and asking again for the same inputs returns it.
pub fn output_gain(
    eq: &Eq,
    high_pass_hz: Option<f64>,
    speaker: &Speaker,
    threshold_db: f64,
    fs: f64,
) -> Arc<OutputGain> {
    static CACHE: Mutex<Vec<(u64, Arc<OutputGain>)>> = Mutex::new(Vec::new());
    let key = key(eq, high_pass_hz, speaker, threshold_db, fs);
    let cached =
        |c: &Vec<(u64, Arc<OutputGain>)>| c.iter().find(|e| e.0 == key).map(|e| e.1.clone());
    if let Some(hit) = cached(&CACHE.lock().unwrap_or_else(|e| e.into_inner())) {
        return hit;
    }
    let programs = programs(fs);
    let linear = linear(&programs, eq, high_pass_hz);
    let loudest = linear.iter().fold(0.0f64, |a, l| a.max(l.peak));
    // In steps of STEP_DB: at `idle` no program reaches the ceiling.
    let step = |k: i64| k as f64 * STEP_DB;
    let idle = ((threshold_db - db(loudest)) / STEP_DB).floor() as i64;
    let (mut lo, mut hi) = (idle, idle + (MAX_REDUCTION_DB / STEP_DB).ceil() as i64 + 2);
    let mut limited_by = "";
    while hi - lo > 1 {
        let mid = (lo + hi) / 2;
        match linear
            .iter()
            .position(|l| !keeps_rule(l, step(mid), threshold_db, fs))
        {
            None => lo = mid,
            Some(i) => {
                hi = mid;
                limited_by = programs.programs[i].name;
            }
        }
    }
    if limited_by.is_empty() {
        // Never failed below the top of the bracket: the loudest program's peak stops it.
        limited_by = linear
            .iter()
            .zip(&programs.programs)
            .find(|(l, _)| l.peak == loudest)
            .map_or("", |(_, p)| p.name);
    }
    let limited_db = step(lo);
    // With no limiter nothing may reach full scale: not a test program's true peak, and
    // not a full-scale tone at the equalizer's largest gain either.
    let largest_gain = eq
        .gain_db
        .iter()
        .flatten()
        .fold(f64::NEG_INFINITY, |a, g| a.max(*g));
    let peak_room = -UNLIMITED_MARGIN_DB - db(loudest).max(largest_gain);
    let unlimited_db = step(((peak_room / STEP_DB).floor() as i64).min(lo));

    let spots = spot_gains(speaker, eq.gain_db.len(), fs);
    let stages = lufs::k_weighting(fs);
    let inv_plan = plans().plan_fft_inverse(N);
    let results: Vec<ProgramResult> = std::thread::scope(|scope| {
        let handles: Vec<_> = programs
            .programs
            .iter()
            .zip(&linear)
            .map(|(p, l)| {
                let spots = &spots;
                let inv_plan = &inv_plan;
                scope.spawn(move || {
                    let mut ws = LoudnessScratch::new(inv_plan);
                    let before = before_loudness(p, 1.0, spots, &stages, fs, inv_plan, &mut ws);
                    let idle_dv = delta_v_against(
                        &before,
                        &l.channels,
                        spots,
                        &stages,
                        fs,
                        inv_plan,
                        &mut ws,
                    );
                    let (work, gain) = work_of(p.name, l, limited_db, threshold_db, fs);
                    let (true_peak_db, dv) = match gain {
                        None => (db(l.peak) + limited_db, shifted(&idle_dv, limited_db)),
                        Some(gain) => {
                            let scale = lin(limited_db);
                            let out: Vec<Vec<f64>> = l
                                .channels
                                .iter()
                                .map(|c| c.iter().zip(&gain).map(|(x, g)| x * g * scale).collect())
                                .collect();
                            (
                                db(out.iter().fold(0.0f64, |a, y| a.max(true_peak(y)))),
                                delta_v_against(
                                    &before, &out, spots, &stages, fs, inv_plan, &mut ws,
                                ),
                            )
                        }
                    };
                    ProgramResult {
                        work,
                        true_peak_db,
                        delta_v: dv,
                        unlimited_true_peak_db: db(l.peak) + unlimited_db,
                        unlimited_delta_v: shifted(&idle_dv, unlimited_db),
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("a test program's evaluation"))
            .collect()
    });
    let answer = Arc::new(OutputGain {
        limited_db,
        unlimited_db,
        limited_by,
        delta_v: mean(&results.iter().map(|r| &r.delta_v).collect::<Vec<_>>()),
        unlimited_delta_v: mean(
            &results
                .iter()
                .map(|r| &r.unlimited_delta_v)
                .collect::<Vec<_>>(),
        ),
        programs: results,
    });
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = cached(&cache) {
        return hit;
    }
    if cache.len() >= 256 {
        cache.clear();
    }
    cache.push((key, answer.clone()));
    answer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_have_their_crest_factors() {
        let p = programs(48_000.0);
        assert_eq!(p.programs.len(), 6);
        for (program, want) in p.programs.iter().zip([6.0, 12.0, 18.0]) {
            let got = crest_db(&program.samples);
            assert!((got - want).abs() < 0.05, "{}: {got:.2} dB", program.name);
        }
        for program in &p.programs[4..] {
            let got = crest_db(&program.samples);
            assert!((got - 6.0).abs() < 0.15, "{}: {got:.2} dB", program.name);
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

    #[test]
    fn shape_change_ignores_broadband_level_offset() {
        let a: Vec<f64> = (0..N)
            .map(|i| (i as f64 * 0.041).sin() + 0.5 * (i as f64 * 0.31).sin())
            .collect();
        let b: Vec<f64> = a.iter().map(|v| v * 2.0).collect();
        let diff = shape_change(&a, &b, 48_000.0, (40.0, 18_000.0));
        assert!(
            diff < 1e-6,
            "broadband gain altered spectral shape: {diff} dB"
        );
    }
}
