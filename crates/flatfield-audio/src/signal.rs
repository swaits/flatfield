//! Level-step helpers (SPEC §4 step 4): band-limited pink noise, a level
//! ramp controller, RMS/peak meters, SPL conversion, and noise-floor
//! measurement. All pure and unit-testable without hardware.

use crate::{dbfs_to_linear, linear_to_dbfs, safety::playback_dbfs};
use std::f64::consts::PI;

/// Deterministic PRNG (xorshift64*) so stimulus generation is reproducible.
#[derive(Clone, Debug)]
struct XorShift64Star(u64);

impl XorShift64Star {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in (-1, 1).
    fn next_white(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
    }
}

/// One-pole lowpass / DC-blocking highpass state.
#[derive(Clone, Debug, Default)]
struct OnePole {
    z: f64,
    x_prev: f64,
}

fn lp_coeff(fc: f64, fs: f64) -> f64 {
    let rc = 1.0 / (2.0 * PI * fc);
    let dt = 1.0 / fs;
    dt / (rc + dt)
}

/// Band-limited pink noise generator with a deterministic seed.
///
/// Pink spectrum from Paul Kellett's first-order pink filter bank (a
/// widely published approximation), then band-limited with one-pole
/// highpass/lowpass sections at `low_hz`/`high_hz`. Output is scaled so
/// long-run RMS is roughly 0.25 before the band-limit; callers apply their
/// own gain (always under the output safety ceiling).
#[derive(Clone, Debug)]
pub struct PinkNoise {
    rng: XorShift64Star,
    b: [f64; 7],
    hp: OnePole,
    lp: OnePole,
    hp_a: f64,
    lp_a: f64,
}

impl PinkNoise {
    pub fn new(seed: u64, sample_rate: f64, low_hz: f64, high_hz: f64) -> Self {
        Self {
            rng: XorShift64Star(
                (seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xA076_1D64_78BD_642F) | 1,
            ),
            b: [0.0; 7],
            hp: OnePole::default(),
            lp: OnePole::default(),
            hp_a: lp_coeff(low_hz.max(1.0), sample_rate),
            lp_a: lp_coeff(high_hz.max(low_hz * 2.0), sample_rate),
        }
    }

    /// Default level-check band: 400 Hz–4 kHz at 48 kHz.
    pub fn level_band(seed: u64, sample_rate: f64) -> Self {
        Self::new(seed, sample_rate, 400.0, 4_000.0)
    }

    pub fn next_sample(&mut self) -> f64 {
        let w = self.rng.next_white();
        // Kellett pink filter (coefficients from the published approximation).
        self.b[0] = 0.99765 * self.b[0] + w * 0.0990460;
        self.b[1] = 0.96300 * self.b[1] + w * 0.2965164;
        self.b[2] = 0.57000 * self.b[2] + w * 1.0526913;
        let pink = self.b[0] + self.b[1] + self.b[2] + w * 0.1848;
        let x = pink * 0.12;
        // Highpass: y = a*(y + x - x_prev) with a near 1.
        let a_hp = 1.0 - self.hp_a;
        let hp = a_hp * (self.hp.z + x - self.hp.x_prev);
        self.hp.z = hp;
        self.hp.x_prev = x;
        // Lowpass.
        let lp = self.lp.z + self.lp_a * (hp - self.lp.z);
        self.lp.z = lp;
        // Band-limiting drops energy; compensate so the level is usable.
        lp * 2.5
    }

    pub fn fill(&mut self, buf: &mut [f64]) {
        for s in buf.iter_mut() {
            *s = self.next_sample();
        }
    }

    /// Generate `len` samples into a new vector.
    pub fn generate(&mut self, len: usize) -> Vec<f64> {
        let mut v = vec![0.0; len];
        self.fill(&mut v);
        v
    }
}

/// RMS and peak levels of a capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Meters {
    pub rms_dbfs: f64,
    pub peak_dbfs: f64,
    /// True if any sample reached >= 0.999 full scale.
    pub clipping: bool,
}

/// RMS/peak meters over `samples` (empty input yields the -120 dB floor).
pub fn measure_meters(samples: &[f64]) -> Meters {
    if samples.is_empty() {
        return Meters {
            rms_dbfs: -120.0,
            peak_dbfs: -120.0,
            clipping: false,
        };
    }
    let (mut sq, mut peak) = (0.0f64, 0.0f64);
    for &s in samples {
        if s.is_finite() {
            sq += s * s;
            peak = peak.max(s.abs());
        }
    }
    Meters {
        rms_dbfs: linear_to_dbfs((sq / samples.len() as f64).sqrt()),
        peak_dbfs: linear_to_dbfs(peak),
        clipping: peak >= 0.999,
    }
}

/// Convert a measured RMS level (dBFS) to SPL (dB) given the mic
/// sensitivity expressed as the dBFS reading at 94 dB SPL
/// (e.g. a UMIK "Sens Factor" of -14.2 dB means 94 dB SPL reads -14.2 dBFS).
pub fn spl_from_dbfs(rms_dbfs: f64, sensitivity_dbfs_at_94db_spl: f64) -> f64 {
    94.0 + (rms_dbfs - sensitivity_dbfs_at_94db_spl)
}

/// What the level ramp should do next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RampDecision {
    /// Keep ramping: play next at this output level (dBFS peak).
    Continue { next_dbfs: f64 },
    /// Target SPL reached at this output level.
    Reached { dbfs: f64 },
    /// Cannot go louder: the safety ceiling was hit below target SPL.
    CeilingReached { dbfs: f64 },
}

/// Level ramp controller (SPEC §4 step 4): starts very quiet and steps the
/// playback level up (by at most `max_step_db` at a time) until the measured
/// SPL reaches a target, never above the output ceiling.
///
/// The controller is a pure state machine: the caller plays pink noise at
/// [`Self::current_dbfs`], measures the capture RMS, and feeds it to
/// [`Self::update`].
#[derive(Clone, Debug)]
pub struct LevelRamp {
    current_dbfs: f64,
    ceiling_dbfs: f64,
    target_spl_db: f64,
    max_step_db: f64,
}

impl LevelRamp {
    /// Defaults: start at -60 dBFS, at most +6 dB per step.
    pub fn new(target_spl_db: f64, ceiling_dbfs: f64) -> Self {
        let mut ceiling_dbfs = playback_dbfs(0.0, ceiling_dbfs);
        if !target_spl_db.is_finite() {
            ceiling_dbfs = f64::NEG_INFINITY;
        }
        Self {
            current_dbfs: playback_dbfs(-60.0, ceiling_dbfs),
            ceiling_dbfs,
            target_spl_db,
            max_step_db: 6.0,
        }
    }

    pub fn with_start(mut self, start_dbfs: f64) -> Self {
        self.current_dbfs = playback_dbfs(start_dbfs, self.ceiling_dbfs);
        self
    }

    /// Output level (dBFS peak) to play now.
    pub fn current_dbfs(&self) -> f64 {
        self.current_dbfs
    }

    /// Linear playback gain for the current level.
    pub fn current_gain(&self) -> f64 {
        dbfs_to_linear(self.current_dbfs)
    }

    /// Feed the measured capture RMS (dBFS) from playing at the current
    /// level, plus the mic sensitivity (dBFS at 94 dB SPL). Returns the
    /// next step.
    pub fn update(
        &mut self,
        measured_rms_dbfs: f64,
        sensitivity_dbfs_at_94db_spl: f64,
    ) -> RampDecision {
        let spl = spl_from_dbfs(measured_rms_dbfs, sensitivity_dbfs_at_94db_spl);
        if !spl.is_finite() {
            self.current_dbfs = f64::NEG_INFINITY;
        }
        let dbfs = self.current_dbfs;
        if dbfs.is_finite() && spl >= self.target_spl_db {
            return RampDecision::Reached { dbfs };
        }
        if !dbfs.is_finite() || dbfs >= self.ceiling_dbfs {
            return RampDecision::CeilingReached { dbfs };
        }
        // Step toward the needed increase, capped for hearing safety.
        let need = (self.target_spl_db - spl).clamp(0.5, self.max_step_db);
        self.current_dbfs = playback_dbfs(self.current_dbfs + need, self.ceiling_dbfs);
        RampDecision::Continue {
            next_dbfs: self.current_dbfs,
        }
    }
}

/// Noise-floor result: overall levels plus octave-band RMS levels.
#[derive(Clone, Debug)]
pub struct NoiseFloor {
    pub overall_rms_dbfs: f64,
    pub peak_dbfs: f64,
    /// `(center_hz, rms_dbfs)` per octave band, 63 Hz–16 kHz.
    pub octave_bands: Vec<(f64, f64)>,
}

/// RBJ bandpass (constant 0 dB peak gain) biquad, from the RBJ Audio EQ
/// Cookbook formulas. Used only for octave-band noise analysis.
struct Bandpass {
    b0: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

impl Bandpass {
    fn new(fc: f64, fs: f64) -> Self {
        let q = 1.0f64; // ~1.4-octave bandwidth
        let w0 = 2.0 * PI * fc / fs;
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: alpha / a0,
            b2: -alpha / a0,
            a1: -2.0 * w0.cos() / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn step(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b2 * self.x2 - self.a1 * self.y1 - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

/// Measure the noise floor of a silence capture: overall RMS/peak (dBFS)
/// plus per-octave-band RMS levels. The first 10% of samples are skipped
/// per band so filter transients settle.
pub fn noise_floor(samples: &[f64], sample_rate: f64) -> NoiseFloor {
    let m = measure_meters(samples);
    let centers = [
        63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
    ];
    let skip = samples.len() / 10;
    let bands = centers
        .iter()
        .filter(|&&fc| fc < sample_rate * 0.45)
        .map(|&fc| {
            // Two cascaded sections for steeper skirts.
            let mut bp1 = Bandpass::new(fc, sample_rate);
            let mut bp2 = Bandpass::new(fc, sample_rate);
            let (mut sq, mut n) = (0.0f64, 0usize);
            for (i, &s) in samples.iter().enumerate() {
                let y = bp2.step(bp1.step(s));
                if i >= skip {
                    sq += y * y;
                    n += 1;
                }
            }
            let rms = if n > 0 { (sq / n as f64).sqrt() } else { 0.0 };
            (fc, linear_to_dbfs(rms))
        })
        .collect();
    NoiseFloor {
        overall_rms_dbfs: m.rms_dbfs,
        peak_dbfs: m.peak_dbfs,
        octave_bands: bands,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pink_noise_is_deterministic() {
        let mut a = PinkNoise::level_band(42, 48_000.0);
        let mut b = PinkNoise::level_band(42, 48_000.0);
        let (va, vb) = (a.generate(4096), b.generate(4096));
        assert!(va.iter().zip(&vb).all(|(x, y)| x.to_bits() == y.to_bits()));
        let mut c = PinkNoise::level_band(43, 48_000.0);
        assert_ne!(va, c.generate(4096));
    }

    #[test]
    fn pink_noise_level_is_usable_and_bounded() {
        let mut p = PinkNoise::level_band(7, 48_000.0);
        let v = p.generate(48_000);
        let m = measure_meters(&v);
        assert!(m.rms_dbfs > -40.0 && m.rms_dbfs < 0.0, "rms {}", m.rms_dbfs);
        assert!(m.peak_dbfs < 6.0, "peak {}", m.peak_dbfs);
    }

    #[test]
    fn meters_known_sine() {
        let v: Vec<f64> = (0..48_000)
            .map(|n| 0.5 * (2.0 * PI * 1000.0 * n as f64 / 48_000.0).sin())
            .collect();
        let m = measure_meters(&v);
        assert!((m.rms_dbfs - (-9.03)).abs() < 0.05, "{}", m.rms_dbfs);
        assert!((m.peak_dbfs - (-6.02)).abs() < 0.05, "{}", m.peak_dbfs);
        assert!(!m.clipping);
        assert_eq!(measure_meters(&[]).rms_dbfs, -120.0);
    }

    #[test]
    fn spl_conversion() {
        // Sens Factor -14.2 dB: 94 dB SPL reads -14.2 dBFS.
        assert!((spl_from_dbfs(-14.2, -14.2) - 94.0).abs() < 1e-12);
        assert!((spl_from_dbfs(-24.2, -14.2) - 84.0).abs() < 1e-12);
    }

    #[test]
    fn ramp_reaches_target_below_ceiling() {
        // Simulated room: SPL = output_dbfs + 110 (so -35 dBFS -> 75 dB SPL).
        let sens = -14.0;
        let mut ramp = LevelRamp::new(75.0, -10.0);
        let mut steps = 0;
        loop {
            steps += 1;
            assert!(steps < 50);
            assert!(ramp.current_dbfs() <= -10.0);
            let spl = ramp.current_dbfs() + 110.0;
            let rms_dbfs = sens + (spl - 94.0);
            match ramp.update(rms_dbfs, sens) {
                RampDecision::Continue { .. } => {}
                RampDecision::Reached { dbfs } => {
                    assert!((-36.0..=-10.0).contains(&dbfs));
                    break;
                }
                RampDecision::CeilingReached { .. } => panic!("unexpected ceiling"),
            }
        }
    }

    #[test]
    fn ramp_stops_at_ceiling() {
        // Very quiet room: target unreachable.
        let sens = -14.0;
        let mut ramp = LevelRamp::new(100.0, -10.0);
        let mut steps = 0;
        loop {
            steps += 1;
            assert!(steps < 100);
            assert!(ramp.current_dbfs() <= -10.0 + 1e-12);
            let spl = ramp.current_dbfs() + 60.0;
            match ramp.update(sens + (spl - 94.0), sens) {
                RampDecision::Continue { next_dbfs } => assert!(next_dbfs <= -10.0),
                RampDecision::CeilingReached { dbfs } => {
                    assert_eq!(dbfs, -10.0);
                    break;
                }
                RampDecision::Reached { .. } => panic!("unexpected reach"),
            }
        }
    }

    #[test]
    fn noise_floor_of_tone_sits_in_its_band() {
        let v: Vec<f64> = (0..48_000)
            .map(|n| 0.1 * (2.0 * PI * 1000.0 * n as f64 / 48_000.0).sin())
            .collect();
        let nf = noise_floor(&v, 48_000.0);
        let band_1k = nf
            .octave_bands
            .iter()
            .find(|(f, _)| *f == 1_000.0)
            .unwrap()
            .1;
        let band_8k = nf
            .octave_bands
            .iter()
            .find(|(f, _)| *f == 8_000.0)
            .unwrap()
            .1;
        assert!(band_1k > band_8k + 20.0, "1k {band_1k} 8k {band_8k}");
        assert_eq!(noise_floor(&[0.0; 100], 48_000.0).overall_rms_dbfs, -120.0);
    }
}
