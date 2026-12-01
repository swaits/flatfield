//! Band-limited fractional-delay interpolation and clock-drift resampling with a
//! Kaiser-windowed sinc kernel (Kaiser 1974 window; see `docs/dsp-rationale.md`).
//! Used by the simulator to inject drift and by the timing pipeline to remove it.

use std::f64::consts::PI;
use std::sync::OnceLock;

/// Half-width (taps per side) of the drift resampler's windowed-sinc kernel.
pub const RESAMPLE_HALF_WIDTH: isize = 64;
const KAISER_BETA: f64 = 12.0;

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, q) = (1.0, 1.0, x * x / 4.0);
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// Kaiser window `w(r)` for `r ∈ [0, 1]`, tabulated on `r²` (linear interpolation).
struct KaiserTable(Vec<f64>);

impl KaiserTable {
    const N: usize = 1 << 16;

    fn new() -> Self {
        let norm = bessel_i0(KAISER_BETA);
        KaiserTable(
            (0..=Self::N)
                .map(|i| {
                    let r2 = i as f64 / Self::N as f64;
                    bessel_i0(KAISER_BETA * (1.0 - r2).max(0.0).sqrt()) / norm
                })
                .collect(),
        )
    }

    fn at_r2(&self, r2: f64) -> f64 {
        let p = r2 * Self::N as f64;
        let i = p.floor() as usize;
        if i >= Self::N {
            return self.0[Self::N];
        }
        let fr = p - i as f64;
        self.0[i] * (1.0 - fr) + self.0[i + 1] * fr
    }
}

fn interpolate_with(x: &[f64], t: f64, table: &KaiserTable) -> f64 {
    let base = t.floor() as isize;
    let frac = t - base as f64;
    let hw = RESAMPLE_HALF_WIDTH;
    if frac == 0.0 {
        return if base >= 0 && (base as usize) < x.len() {
            x[base as usize]
        } else {
            0.0
        };
    }
    // sin(π(t − k)) = sin(π·frac) · (−1)^(base − k)
    let s0 = (PI * frac).sin();
    let mut acc = 0.0;
    for k in (base - hw + 1)..=(base + hw) {
        if k < 0 || k as usize >= x.len() {
            continue;
        }
        let d = t - k as f64;
        let r = d / hw as f64;
        let sign = if (base - k) % 2 == 0 { 1.0 } else { -1.0 };
        acc += x[k as usize] * sign * s0 / (PI * d) * table.at_r2(r * r);
    }
    acc
}

/// Band-limited value of `x` at fractional index `t` (Kaiser-windowed sinc, β = 12,
/// 64 taps per side).
pub fn interpolate(x: &[f64], t: f64) -> f64 {
    interpolate_with(x, t, table())
}

/// Simulate a mic clock running `ppm` fast relative to the playback clock: output sample
/// `n` is the input signal at index `n / (1 + ppm·1e-6)`. Output length is
/// `round(len · (1 + ppm·1e-6))`.
pub fn apply_drift(x: &[f64], ppm: f64) -> Vec<f64> {
    let ratio = 1.0 + ppm * 1e-6;
    let out_len = (x.len() as f64 * ratio).round() as usize;
    let table = table();
    (0..out_len)
        .map(|n| interpolate_with(x, n as f64 / ratio, table))
        .collect()
}

fn table() -> &'static KaiserTable {
    static T: OnceLock<KaiserTable> = OnceLock::new();
    T.get_or_init(KaiserTable::new)
}

/// Undo a mic clock running `ppm` fast (the inverse of [`apply_drift`]): output sample `n`
/// is the capture at index `n · (1 + ppm·1e-6)`, i.e. the capture re-timed onto the
/// playback clock. Output length `round(len / (1 + ppm·1e-6))`.
pub fn remove_drift(x: &[f64], ppm: f64) -> Vec<f64> {
    let ratio = 1.0 + ppm * 1e-6;
    let out_len = (x.len() as f64 / ratio).round() as usize;
    let table = table();
    (0..out_len)
        .map(|n| interpolate_with(x, n as f64 * ratio, table))
        .collect()
}
