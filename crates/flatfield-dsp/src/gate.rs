//! A laptop's response without the room: its ear-position impulse response time-gated
//! before the first wall reflection (owner 2026-12-05: "laptop room-free, other setups keep
//! the room"; a laptop travels between rooms, its speakers and the desk or lap under them
//! do not).
//!
//! The gate keeps the direct sound and whatever arrives within [`KEEP_S`] of it (the desk
//! or lap reflection: the speakers sit on that surface, so it travels with the laptop) and
//! closes just before the first later reflection that stands out of the direct sound's
//! decay, clamped to [`GATE_MIN_S`]–[`GATE_MAX_S`] (a wall 0.5–0.8 m from the mic). A gate
//! `T` long resolves nothing below about `1/T` (one period fits: the quasi-anechoic method;
//! D'Appolito, *Testing Loudspeakers*, 1998; Struck & Temme, "Simulated Free Field
//! Measurements", JAES 42(6), 1994): [`Gate::lowest_hz`]. Below it the bass comes
//! from the close-mic sweep (Keele, "Low-Frequency Loudspeaker Assessment by Nearfield
//! Sound-Pressure Measurement", JAES 22(3), 1974), or, without one, from the in-room
//! reading as before.

use crate::deconv::Ir;
use crate::onset;
use num_complex::Complex64;
use std::f64::consts::{PI, TAU};

/// Everything within this of the direct sound is kept (the surface under the laptop), s.
pub const KEEP_S: f64 = 0.0025;
/// The shortest and longest gate after the direct sound, s.
pub const GATE_MIN_S: f64 = 0.003;
pub const GATE_MAX_S: f64 = 0.005;
/// A later arrival counts as a reflection when its envelope peak rises this far over the
/// lowest envelope between the direct sound and it, dB, and stands within
/// [`REFLECTION_FLOOR_DB`] of the direct peak.
pub const REFLECTION_RISE_DB: f64 = 3.0;
pub const REFLECTION_FLOOR_DB: f64 = -30.0;
/// The gate's fade in and out (half-Hann), s.
const FADE_S: f64 = 0.0005;
/// Envelope bin, s.
const BIN_S: f64 = 0.000_25;

/// A gate on one IR: from `start` (index, the direct sound less a short lead-in) for
/// `len_s` seconds after the direct sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gate {
    /// The direct sound's arrival, index into the IR.
    pub direct: f64,
    /// Gate length after the direct sound, s.
    pub len_s: f64,
}

impl Gate {
    /// The lowest frequency the gate resolves: one period inside it, Hz.
    #[must_use]
    pub fn lowest_hz(&self) -> f64 {
        1.0 / self.len_s
    }
}

/// Choose the gate from the measured impulse `ir` (see the module docs).
#[must_use]
pub fn choose(ir: &Ir) -> Gate {
    let x = &ir.samples;
    let fs = ir.fs;
    let direct = onset::onset_index(x, onset::DEFAULT_THRESHOLD_DB);
    let bin = ((BIN_S * fs).round() as usize).max(1);
    let at = |t_s: f64| (direct + t_s * fs).round().max(0.0) as usize;
    let env = |from: usize| -> f64 {
        x.get(from..(from + bin).min(x.len()))
            .map_or(0.0, |s| s.iter().fold(0.0f64, |m, v| m.max(v.abs())))
    };
    let peak = env(direct.floor().max(0.0) as usize).max(env(at(-BIN_S)));
    let db = |v: f64| 20.0 * (v.max(1e-300) / peak.max(1e-300)).log10();
    let mut low = f64::INFINITY;
    let mut i = at(KEEP_S * 0.5);
    let mut found = None;
    while i < at(GATE_MAX_S + BIN_S) && i < x.len() {
        let e = db(env(i));
        if i >= at(KEEP_S) && e > low + REFLECTION_RISE_DB && e > REFLECTION_FLOOR_DB {
            found = Some((i as f64 - direct) / fs);
            break;
        }
        low = low.min(e);
        i += bin;
    }
    let len_s = found
        .map_or(GATE_MAX_S, |t| t - BIN_S)
        .clamp(GATE_MIN_S, GATE_MAX_S);
    Gate { direct, len_s }
}

/// The gated response at `freqs`: the IR from [`FADE_S`] before the direct sound to the
/// gate's end, both ends faded with half-Hann windows, phase referenced to `ir.t0`.
#[must_use]
pub fn response(ir: &Ir, gate: &Gate, freqs: &[f64]) -> Vec<Complex64> {
    let fs = ir.fs;
    let (lo, hi) = bounds(ir, gate);
    freqs
        .iter()
        .map(|&f| {
            let mut sum = Complex64::new(0.0, 0.0);
            for (i, &v) in ir.samples.iter().enumerate().take(hi + 1).skip(lo) {
                let w = weight(i as f64, gate, fs);
                let t = (i as f64 - ir.t0) / fs;
                sum += v * w * Complex64::from_polar(1.0, -TAU * f * t);
            }
            sum
        })
        .collect()
}

/// Sum of the gate's squared weights: what noise of unit variance per sample adds to the
/// gated response's power ([`crate::noise`]).
#[must_use]
pub fn energy(ir: &Ir, gate: &Gate) -> f64 {
    let (lo, hi) = bounds(ir, gate);
    (lo..=hi)
        .map(|i| weight(i as f64, gate, ir.fs).powi(2))
        .sum()
}

fn bounds(ir: &Ir, gate: &Gate) -> (usize, usize) {
    let fs = ir.fs;
    let lo = (gate.direct - FADE_S * fs).floor().max(0.0) as usize;
    let hi =
        ((gate.direct + gate.len_s * fs).ceil() as usize).min(ir.samples.len().saturating_sub(1));
    (lo, hi)
}

fn weight(i: f64, gate: &Gate, fs: f64) -> f64 {
    let t = (i - gate.direct) / fs;
    if t < -FADE_S || t > gate.len_s {
        0.0
    } else if t < 0.0 {
        0.5 * (1.0 + (PI * t / FADE_S).cos())
    } else if t > gate.len_s - FADE_S {
        0.5 * (1.0 + (PI * (t - (gate.len_s - FADE_S)) / FADE_S).cos())
    } else {
        1.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ir_with(refl: &[(f64, f64)]) -> Ir {
        let fs = 48_000.0;
        let mut x = vec![0.0; 9_600];
        let d = 2_400usize;
        // A small speaker's direct sound: a short decaying ring.
        for k in 0..96 {
            x[d + k] += (-(k as f64) / 12.0).exp() * (TAU * 1_000.0 * k as f64 / fs).cos();
        }
        for &(t, g) in refl {
            let i = d + (t * fs) as usize;
            for k in 0..96 {
                x[i + k] += g * (-(k as f64) / 12.0).exp() * (TAU * 1_000.0 * k as f64 / fs).cos();
            }
        }
        Ir {
            samples: x,
            fs,
            t0: d as f64,
        }
    }

    #[test]
    fn gate_closes_before_the_first_wall_and_keeps_the_desk() {
        // Desk at 0.3 ms (kept), wall at 4.2 ms.
        let g = choose(&ir_with(&[(0.0003, 0.6), (0.0042, 0.3)]));
        println!("gate {:.2} ms", g.len_s * 1e3);
        assert!(g.len_s < 0.0042 && g.len_s >= GATE_MIN_S, "{g:?}");
        // No wall within 5 ms: the longest gate.
        let g = choose(&ir_with(&[(0.0003, 0.6), (0.009, 0.3)]));
        assert!((g.len_s - GATE_MAX_S).abs() < 1e-9, "{g:?}");
        assert!((g.lowest_hz() - 200.0).abs() < 1e-6);
    }

    #[test]
    fn negligible_echo_below_floor_keeps_max_gate() {
        let quiet = choose(&ir_with(&[(0.0003, 0.6), (0.0034, 0.01)]));
        assert!((quiet.len_s - GATE_MAX_S).abs() < 1e-9, "{quiet:?}");
        assert!((quiet.lowest_hz() - 200.0).abs() < 1e-6);
        let wall = choose(&ir_with(&[(0.0003, 0.6), (0.0034, 0.06)]));
        assert!(wall.len_s < 0.0034, "{wall:?}");
    }
}
