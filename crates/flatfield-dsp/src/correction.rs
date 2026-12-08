//! The correction the optimizer produces and every export writes (SPEC §7.5, §7.5.1, §8).
//!
//! This is the shared contract between the optimizer (`flatfield-dsp`) and the
//! serializers (`flatfield-export`). It is plain data: filters as cookbook specs, a
//! preamp, and per-channel level and delay. Signal flow for channel `c`:
//! `preamp_db` → `shared` filters → `channels[c].filters` → `channels[c].gain_db` →
//! `channels[c].delay_ms`.

use crate::biquad::{Biquad, FilterSpec};
use crate::fast_eval::{Mag2Poly, eval_polys_db};

/// How the correction is split between channels (SPEC §7.5.1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChannelMode {
    /// Independent filters per channel; `shared` is empty.
    PerChannel,
    /// One EQ for every channel; all filters are in `shared`, channel filters are empty.
    Global,
    /// Each channel its own filters (`shared` is empty), each fitted to the same house
    /// curve (`link_hz` is kept for saved sessions; nothing is tied above it).
    LinkedHf { link_hz: f64 },
    /// One shared EQ plus small per-channel trims.
    GlobalResidual,
}

/// One channel's own part of the correction.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelCorrection {
    /// Plain channel name as shown to the person ("Left", "Right").
    pub name: String,
    /// Level trim in dB (≤ 0: channels are matched down to the quietest).
    pub gain_db: f64,
    /// Delay in milliseconds (≥ 0).
    pub delay_ms: f64,
    /// Filters for this channel only, applied after `Correction::shared`.
    pub filters: Vec<FilterSpec>,
}

/// A complete correction for one output.
#[derive(Clone, Debug, PartialEq)]
pub struct Correction {
    pub mode: ChannelMode,
    /// Preamp in dB (≤ 0): −(max positive gain of the combined correction) − 0.5 dB (§7.2).
    pub preamp_db: f64,
    /// Filters applied to every channel.
    pub shared: Vec<FilterSpec>,
    pub channels: Vec<ChannelCorrection>,
}

impl Correction {
    /// Every filter channel `ch` passes through, in signal order (shared first).
    pub fn filters_for(&self, ch: usize) -> Vec<FilterSpec> {
        let mut v = self.shared.clone();
        v.extend_from_slice(&self.channels[ch].filters);
        v
    }

    /// Magnitude in dB of channel `ch`'s whole correction (preamp, filters, trim) at each
    /// frequency, evaluated at sample rate `fs`. Delay does not change magnitude.
    pub fn response_db(&self, ch: usize, fs: f64, freqs: &[f64]) -> Vec<f64> {
        let ch_filters = &self.channels[ch].filters;
        let mut polys = Vec::with_capacity(self.shared.len() + ch_filters.len());
        for &s in &self.shared {
            polys.push(Mag2Poly::from_biquad(Biquad::new(s, fs)));
        }
        for &s in ch_filters {
            polys.push(Mag2Poly::from_biquad(Biquad::new(s, fs)));
        }
        let offset = self.preamp_db + self.channels[ch].gain_db;
        eval_polys_db(&polys, freqs, fs, offset)
    }
}

/// What one output (export target) can physically do (SPEC §7.3, §8.1). The optimizer
/// optimizes directly under these; exports load them from their TOML profiles.
#[derive(Clone, Debug, PartialEq)]
pub struct Constraints {
    /// Maximum filters per channel, counting shared filters too.
    pub max_filters: usize,
    /// Whether low/high shelves may be used (peaking filters are always allowed).
    pub shelves: bool,
    pub q_min: f64,
    pub q_max: f64,
    pub gain_min_db: f64,
    pub gain_max_db: f64,
    pub freq_min_hz: f64,
    pub freq_max_hz: f64,
    /// Values are rounded to this many decimals when written (None = full precision).
    pub freq_decimals: Option<u32>,
    pub gain_decimals: Option<u32>,
    pub q_decimals: Option<u32>,
    /// Sample rate the output runs its filters at.
    pub sample_rate: f64,
    /// Whether the output supports per-channel filters, level and delay.
    pub per_channel: bool,
    pub delay: bool,
}

fn round_to(x: f64, decimals: Option<u32>) -> f64 {
    match decimals {
        Some(d) => {
            let m = 10f64.powi(d as i32);
            (x * m).round() / m
        }
        None => x,
    }
}

impl Constraints {
    /// The filter exactly as this output will store it: clamped to the allowed ranges,
    /// then rounded to the output's decimals. Both the optimizer (when realizing) and the
    /// exports (when writing and round-trip checking) use this one function.
    pub fn quantize(&self, spec: FilterSpec) -> FilterSpec {
        let f = |x: f64| {
            round_to(
                x.clamp(self.freq_min_hz, self.freq_max_hz),
                self.freq_decimals,
            )
        };
        let q = |x: f64| round_to(x.clamp(self.q_min, self.q_max), self.q_decimals);
        let g = |x: f64| {
            round_to(
                x.clamp(self.gain_min_db, self.gain_max_db),
                self.gain_decimals,
            )
        };
        match spec {
            FilterSpec::Peaking { f0, q: qq, gain_db } => FilterSpec::Peaking {
                f0: f(f0),
                q: q(qq),
                gain_db: g(gain_db),
            },
            FilterSpec::LowShelf { f0, q: qq, gain_db } => FilterSpec::LowShelf {
                f0: f(f0),
                q: q(qq),
                gain_db: g(gain_db),
            },
            FilterSpec::HighShelf { f0, q: qq, gain_db } => FilterSpec::HighShelf {
                f0: f(f0),
                q: q(qq),
                gain_db: g(gain_db),
            },
            FilterSpec::Lowpass { f0, q: qq } => FilterSpec::Lowpass {
                f0: f(f0),
                q: q(qq),
            },
            FilterSpec::Highpass { f0, q: qq } => FilterSpec::Highpass {
                f0: f(f0),
                q: q(qq),
            },
            FilterSpec::Allpass { f0, q: qq } => FilterSpec::Allpass {
                f0: f(f0),
                q: q(qq),
            },
            FilterSpec::Bandpass { f0, q: qq } => FilterSpec::Bandpass {
                f0: f(f0),
                q: q(qq),
            },
            FilterSpec::Notch { f0, q: qq } => FilterSpec::Notch {
                f0: f(f0),
                q: q(qq),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_includes_preamp_trim_and_filters() {
        let c = Correction {
            mode: ChannelMode::PerChannel,
            preamp_db: -3.5,
            shared: vec![],
            channels: vec![ChannelCorrection {
                name: "Left".into(),
                gain_db: -1.0,
                delay_ms: 0.0,
                filters: vec![FilterSpec::Peaking {
                    f0: 1000.0,
                    q: 2.0,
                    gain_db: 3.0,
                }],
            }],
        };
        let r = c.response_db(0, 48_000.0, &[1000.0, 20.0]);
        assert!((r[0] - (-1.5)).abs() < 1e-9, "{}", r[0]);
        assert!((r[1] - (-4.5)).abs() < 1e-2, "{}", r[1]);
    }

    #[test]
    fn quantize_clamps_then_rounds() {
        let c = Constraints {
            max_filters: 10,
            shelves: true,
            q_min: 0.5,
            q_max: 10.0,
            gain_min_db: -15.0,
            gain_max_db: 6.0,
            freq_min_hz: 20.0,
            freq_max_hz: 20_000.0,
            freq_decimals: Some(0),
            gain_decimals: Some(1),
            q_decimals: Some(2),
            sample_rate: 48_000.0,
            per_channel: true,
            delay: true,
        };
        let out = c.quantize(FilterSpec::Peaking {
            f0: 1234.56,
            q: 12.0,
            gain_db: 7.77,
        });
        assert_eq!(
            out,
            FilterSpec::Peaking {
                f0: 1235.0,
                q: 10.0,
                gain_db: 6.0
            }
        );
        let out = c.quantize(FilterSpec::Peaking {
            f0: 10.0,
            q: 1.234,
            gain_db: -3.26,
        });
        assert_eq!(
            out,
            FilterSpec::Peaking {
                f0: 20.0,
                q: 1.23,
                gain_db: -3.3
            }
        );
    }
}
