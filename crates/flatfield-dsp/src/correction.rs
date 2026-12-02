//! The correction the optimizer produces and every export writes (SPEC §7.5, §7.5.1, §8).
//!
//! This is the shared contract between the optimizer (`flatfield-dsp`) and the
//! serializers (`flatfield-export`). It is plain data: filters as cookbook specs, a
//! preamp, and per-channel level and delay. Signal flow for channel `c`:
//! `preamp_db` → `shared` filters → `channels[c].filters` → `channels[c].gain_db` →
//! `channels[c].delay_ms`.

use crate::biquad::{Cascade, FilterSpec};
use crate::response::db;

/// How the correction is split between channels (SPEC §7.5.1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ChannelMode {
    /// Independent filters per channel; `shared` is empty.
    PerChannel,
    /// One EQ for every channel; all filters are in `shared`, channel filters are empty.
    Global,
    /// Per-channel filters below `link_hz`, identical (`shared`) filters above it.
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
        let cascade = Cascade::from_specs(&self.filters_for(ch), fs);
        let offset = self.preamp_db + self.channels[ch].gain_db;
        freqs
            .iter()
            .map(|&f| db(cascade.response(f)) + offset)
            .collect()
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
}
