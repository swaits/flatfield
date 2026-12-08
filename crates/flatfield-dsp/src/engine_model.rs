//! What EasyEffects actually plays for one of our presets: the exact filter math of its
//! engine, so a prediction of the corrected output carries no model-vs-engine gap.
//!
//! EasyEffects' Equalizer wraps the LSP Parametric Equalizer x32 (LV2), and its Filter wraps
//! LSP Filter; the exporter (`flatfield-export/src/easyeffects.rs`) writes only:
//!
//! - equalizer bands in mode `APO (DR)`, slope `x1`, types `Bell`, `Lo-shelf`, `Hi-shelf`
//!   ([`FilterSpec::Peaking`], [`FilterSpec::LowShelf`], [`FilterSpec::HighShelf`]);
//! - the equalizer's `input-gain`, `output-gain` (dB) and `balance` (%);
//! - optionally `filter#0`: `High-pass`, mode `BWC (BT)`, slope `x1`, `quality` 0
//!   ([`FilterSpec::Highpass`] with Q = 1/√2, as `high_pass_spec` makes it).
//!
//! Engine facts this module reproduces (upstream sources, 2026-12):
//!
//! - EasyEffects `src/equalizer_macros.hpp` `BIND_BAND_PORT_DB`: a band gain reaches the
//!   plugin as `float(exp(dB / 20 · ln 10))` (double math, then `float`); frequency and Q as
//!   `float`. `src/plugin_base.hpp` / `src/equalizer.cpp`: `input-gain` and `output-gain`
//!   are the same `float` linear factors, multiplied in before and after the plugin.
//! - LSP para_equalizer `update_settings` (`plug/para_equalizer.cpp`): APO mode maps Bell /
//!   Lo-shelf / Hi-shelf to `FLT_DR_APO_PEAKING / LOSHELF / HISHELF` with slope 1; frequency
//!   × pitch shift (exactly 1 at the 0 semitones we write); `balance` scales left by
//!   `(100 − b)·0.01f` and right by `(b + 100)·0.01f`.
//! - lsp-dsp-units `filters/Filter.cpp` `limit`: frequency clamped to `0.49·fs`.
//!   `calc_apo_filter`: the RBJ Audio EQ Cookbook in `float`, `A = sqrtf(gain)`,
//!   `alpha = 0.5f·sin(ω)/max(Q, 0.1)`, normalised by `b0` (LSP names the numerator `a`).
//! - LSP filter `decode_filter` / `decode_slope`: BWC (BT) high-pass `x1` is order 2
//!   (`nSlope` 2), quality passes through (0 → `k = 1`). `calc_bwc_filter`: one analog
//!   section `s² / (1/kf + 2k·cos θ/kf · s + s²)`, `θ = π/4`; `bilinear_transform` prewarps with
//!   `kf = 1 / tanf(πf₀/fs)` and forms the digital section in `double` from the `float`
//!   prototype — a Butterworth high-pass, the same response as the cookbook's at Q = 1/√2.
//! - All sections run in `float` (`dsp::biquad_process_x*`), so the transfer is that of the
//!   `float` coefficients; this module rounds every step to `f32` exactly where LSP does and
//!   evaluates the response of the rounded coefficients in `f64`.
//!
//! Not modelled: `delay#0` (a pure delay: magnitude 1), the "volume back" limiter
//! (level-dependent, not a filter), and EasyEffects' own volume.

use num_complex::Complex64;
use std::f64::consts::FRAC_1_SQRT_2;

use crate::biquad::{Biquad, FilterSpec};

/// A filter the exporter never writes, so the engine's math for it is not modelled here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Unsupported(pub FilterSpec);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EasyEffects export has no band for {:?}", self.0)
    }
}

impl std::error::Error for Unsupported {}

/// LSP's `C_PI`, `C_PI_MUL_2`, `C_PI_DIV_2`: `float` constants.
const PI_F: f32 = std::f32::consts::PI;
const TWO_PI_F: f32 = std::f32::consts::TAU;
const HALF_PI_F: f32 = std::f32::consts::FRAC_PI_2;

/// EasyEffects' dB → linear (`util::db_to_linear` in `double`, stored as `float`).
pub fn ee_gain(db: f64) -> f32 {
    ((db / 20.0) * std::f64::consts::LN_10).exp() as f32
}

/// The frequency LSP designs at: `float`, clamped to `0.49·fs` (`Filter::limit`).
fn lsp_freq(f0: f64, fs: f64) -> f32 {
    let sr = fs as u32 as f32;
    (f0 as f32).clamp(0.0, 0.49 * sr)
}

/// LSP `calc_apo_filter` for one APO (DR) band: the coefficients the engine runs.
fn apo(spec: FilterSpec, fs: f64) -> Result<Biquad, Unsupported> {
    let (f0, q, gain_db) = match spec {
        FilterSpec::Peaking { f0, q, gain_db }
        | FilterSpec::LowShelf { f0, q, gain_db }
        | FilterSpec::HighShelf { f0, q, gain_db } => (f0, q, gain_db),
        _ => return Err(Unsupported(spec)),
    };
    let sr = fs as u32 as f32;
    let omega = TWO_PI_F * lsp_freq(f0, fs) / sr;
    let cs = omega.sin();
    let cc = omega.cos();
    let q = (q as f32).max(0.1);
    let alpha = 0.5f32 * cs / q;
    let a = ee_gain(gain_db).sqrt();
    // LSP names the numerator `a` and the denominator `b`; here: num (n*), den (d*).
    let (n0, n1, n2, d0, d1, d2) = match spec {
        FilterSpec::Peaking { .. } => {
            let n1 = -2.0f32 * cc;
            (
                1.0 + alpha * a,
                n1,
                1.0 - alpha * a,
                1.0 + alpha / a,
                n1,
                1.0 - alpha / a,
            )
        }
        FilterSpec::LowShelf { .. } => {
            let beta = 2.0f32 * alpha * a.sqrt();
            (
                a * ((a + 1.0) - (a - 1.0) * cc + beta),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cc),
                a * ((a + 1.0) - (a - 1.0) * cc - beta),
                (a + 1.0) + (a - 1.0) * cc + beta,
                -2.0 * ((a - 1.0) + (a + 1.0) * cc),
                (a + 1.0) + (a - 1.0) * cc - beta,
            )
        }
        _ => {
            // Hi-shelf: LSP writes `2.0 * alpha * sqrtf(A)`, a `double` product.
            let beta = (2.0 * f64::from(alpha) * f64::from(a.sqrt())) as f32;
            (
                a * ((a + 1.0) + (a - 1.0) * cc + beta),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cc),
                a * ((a + 1.0) + (a - 1.0) * cc - beta),
                (a + 1.0) - (a - 1.0) * cc + beta,
                2.0 * ((a - 1.0) - (a + 1.0) * cc),
                (a + 1.0) - (a - 1.0) * cc - beta,
            )
        }
    };
    let r = 1.0f32 / d0;
    Ok(Biquad {
        b0: f64::from(n0 * r),
        b1: f64::from(n1 * r),
        b2: f64::from(n2 * r),
        a1: f64::from(d1 * r),
        a2: f64::from(d2 * r),
        fs,
    })
}

/// LSP Filter `BWC (BT)` high-pass, slope `x1`, quality 0 (order-2 Butterworth): the
/// `calc_bwc_filter` prototype through `Filter::bilinear_transform`.
fn bwc_highpass(f0: f64, fs: f64) -> Biquad {
    let sr = fs as u32 as f32;
    let f = lsp_freq(f0, fs);
    let k = 1.0f32; // 1 / (1 + quality), quality 0
    let theta = HALF_PI_F / 2.0;
    let tsin = theta.sin();
    let tcos = (1.0f32 - tsin * tsin).sqrt();
    let kf = tsin * tsin + k * k * tcos * tcos;
    // Analog section t(s)/b(s): t = [0, 0, gain 1], b = [1/kf, 2k·cos/kf, 1].
    let t = [0.0f32, 0.0, 1.0];
    let b = [1.0f32 / kf, 2.0 * k * tcos / kf, 1.0];
    let kw = f64::from(1.0f32 / (f * PI_F / sr).tan());
    let kw2 = kw * kw;
    let tt = [f64::from(t[0]), f64::from(t[1]) * kw, f64::from(t[2]) * kw2];
    let bb = [f64::from(b[0]), f64::from(b[1]) * kw, f64::from(b[2]) * kw2];
    let n = 1.0 / (bb[0] + bb[1] + bb[2]);
    let r = |v: f64| f64::from(v as f32);
    Biquad {
        b0: r((tt[0] + tt[1] + tt[2]) * n),
        b1: r(2.0 * (tt[0] - tt[2]) * n),
        b2: r((tt[0] - tt[1] + tt[2]) * n),
        // LSP stores the denominator negated; Biquad keeps it as written: 1 + a1 z⁻¹ + a2 z⁻².
        a1: -r(2.0 * (bb[2] - bb[0]) * n),
        a2: -r((bb[1] - bb[2] - bb[0]) * n),
        fs,
    }
}

/// The section EasyEffects runs for one exported filter at `fs`.
pub fn engine_section(spec: FilterSpec, fs: f64) -> Result<Biquad, Unsupported> {
    match spec {
        FilterSpec::Highpass { f0, q } if (q - FRAC_1_SQRT_2).abs() < 1e-9 => {
            Ok(bwc_highpass(f0, fs))
        }
        _ => apo(spec, fs),
    }
}

/// Channel of the stereo preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// An EasyEffects preset as its JSON states it: `equalizer#0` (`input-gain`, `output-gain`,
/// `balance`, `left`/`right` bands; with `split-channels` false both sides hold the same
/// bands) and the optional `filter#0` high-pass frequency.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EasyEffectsPreset {
    pub input_gain_db: f64,
    pub output_gain_db: f64,
    pub balance: f64,
    pub left: Vec<FilterSpec>,
    pub right: Vec<FilterSpec>,
    pub high_pass_hz: Option<f64>,
}

impl EasyEffectsPreset {
    /// The broadband factor one side gets: input gain × balance × output gain, in `float`.
    pub fn gain(&self, side: Side) -> f64 {
        let b = self.balance as f32;
        let bal = match side {
            Side::Left => (100.0f32 - b) * 0.01,
            Side::Right => (b + 100.0f32) * 0.01,
        };
        f64::from(ee_gain(self.input_gain_db))
            * f64::from(bal)
            * f64::from(ee_gain(self.output_gain_db))
    }

    /// Every section one side plays, in order (equalizer bands, then the high-pass).
    pub fn sections(&self, side: Side, fs: f64) -> Result<Vec<Biquad>, Unsupported> {
        let bands = match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        };
        let mut out = bands
            .iter()
            .map(|s| engine_section(*s, fs))
            .collect::<Result<Vec<_>, _>>()?;
        out.extend(self.high_pass_hz.map(|f| bwc_highpass(f, fs)));
        Ok(out)
    }

    /// Complex response of one side at each frequency in `freqs` (Hz), sample rate `fs`.
    pub fn response(
        &self,
        side: Side,
        fs: f64,
        freqs: &[f64],
    ) -> Result<Vec<Complex64>, Unsupported> {
        let sections = self.sections(side, fs)?;
        let g = self.gain(side);
        let cascade = crate::biquad::Cascade::new(sections);
        Ok(freqs.iter().map(|&f| cascade.response(f) * g).collect())
    }

    /// Magnitude response of one side in dB at each frequency in `freqs`.
    pub fn response_db(&self, side: Side, fs: f64, freqs: &[f64]) -> Result<Vec<f64>, Unsupported> {
        let bands = match side {
            Side::Left => &self.left,
            Side::Right => &self.right,
        };
        let mut polys = Vec::with_capacity(bands.len() + usize::from(self.high_pass_hz.is_some()));
        for &s in bands {
            polys.push(crate::fast_eval::Mag2Poly::from_biquad(engine_section(
                s, fs,
            )?));
        }
        if let Some(f) = self.high_pass_hz {
            polys.push(crate::fast_eval::Mag2Poly::from_biquad(bwc_highpass(f, fs)));
        }
        let g_db = 20.0 * self.gain(side).log10();
        Ok(crate::fast_eval::eval_polys_db(&polys, freqs, fs, g_db))
    }
}
