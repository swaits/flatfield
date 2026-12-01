//! Device enumeration via cpal. Cross-platform: on Linux cpal uses ALSA
//! (PipeWire exposes ALSA devices), on macOS CoreAudio, on Windows WASAPI.

use crate::{AudioError, Result};
use cpal::traits::{DeviceTrait, HostTrait};

/// A negotiated/default stream configuration, in plain data.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamConfigDesc {
    pub channels: u16,
    pub sample_rate: u32,
    pub sample_format: String,
}

/// One enumerated audio device.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub name: String,
    pub is_input: bool,
    pub is_output: bool,
    pub is_default_input: bool,
    pub is_default_output: bool,
    /// True for an input whose name contains "UMIK" (case-insensitive):
    /// flagged as a measurement microphone (SPEC §4 step 2).
    pub is_measurement_mic: bool,
    /// Default input config, if this is an input device.
    pub default_input_config: Option<StreamConfigDesc>,
    /// Default output config, if this is an output device.
    pub default_output_config: Option<StreamConfigDesc>,
    /// Union of supported sample rates (from the supported-config ranges,
    /// expanded over the common rates).
    pub supported_sample_rates: Vec<u32>,
    /// Maximum channel count across supported configs.
    pub max_channels: u16,
}

impl DeviceInfo {
    /// The default config relevant to direction, for display.
    pub fn default_config(&self, input: bool) -> Option<&StreamConfigDesc> {
        if input {
            self.default_input_config.as_ref()
        } else {
            self.default_output_config.as_ref()
        }
    }
}

/// UMIK detection: name contains `UMIK`, case-insensitive.
pub fn is_measurement_mic(name: &str) -> bool {
    name.to_ascii_lowercase().contains("umik")
}

const COMMON_RATES: &[u32] = &[
    8_000, 11_025, 16_000, 22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
    384_000,
];

fn desc(c: &cpal::SupportedStreamConfig) -> StreamConfigDesc {
    StreamConfigDesc {
        channels: c.channels(),
        sample_rate: c.sample_rate().0,
        sample_format: format!("{:?}", c.sample_format()),
    }
}

fn collect_supported(
    configs: cpal::SupportedInputConfigs,
    rates: &mut Vec<u32>,
    max_ch: &mut u16,
) -> Vec<cpal::SupportedStreamConfigRange> {
    let mut out = Vec::new();
    for r in configs {
        *max_ch = (*max_ch).max(r.channels());
        for &rate in COMMON_RATES {
            if rate >= r.min_sample_rate().0
                && rate <= r.max_sample_rate().0
                && !rates.contains(&rate)
            {
                rates.push(rate);
            }
        }
        out.push(r);
    }
    out
}

/// Enumerate all input and output devices on the default host.
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>> {
    let host = cpal::default_host();
    let def_in = host.default_input_device().map(|d| d.name().ok());
    let def_out = host.default_output_device().map(|d| d.name().ok());
    let mut out: Vec<DeviceInfo> = Vec::new();

    let devs = host
        .devices()
        .map_err(|e| AudioError::Backend(e.to_string()))?;
    for dev in devs {
        let name = dev.name().unwrap_or_else(|_| "<unknown>".to_string());
        let mut rates: Vec<u32> = Vec::new();
        let mut max_ch: u16 = 0;

        let in_configs = dev.supported_input_configs().ok().map(|c| {
            collect_supported(c, &mut rates, &mut max_ch);
        });
        let mut out_configs_count = 0usize;
        if let Ok(cfgs) = dev.supported_output_configs() {
            for r in cfgs {
                out_configs_count += 1;
                max_ch = max_ch.max(r.channels());
                for &rate in COMMON_RATES {
                    if rate >= r.min_sample_rate().0
                        && rate <= r.max_sample_rate().0
                        && !rates.contains(&rate)
                    {
                        rates.push(rate);
                    }
                }
            }
        }
        let default_in = dev.default_input_config().ok().map(|c| desc(&c));
        let default_out = dev.default_output_config().ok().map(|c| desc(&c));
        let is_input = in_configs.is_some() || default_in.is_some();
        let is_output = out_configs_count > 0 || default_out.is_some();
        rates.sort_unstable();
        out.push(DeviceInfo {
            is_measurement_mic: is_input && is_measurement_mic(&name),
            is_default_input: def_in.as_ref() == Some(&Some(name.clone())),
            is_default_output: def_out.as_ref() == Some(&Some(name.clone())),
            name,
            is_input,
            is_output,
            default_input_config: default_in,
            default_output_config: default_out,
            supported_sample_rates: rates,
            max_channels: max_ch,
        });
    }
    Ok(out)
}

/// Find a device by exact name, else unique case-insensitive substring,
/// among devices usable in the requested direction.
pub(crate) fn find_device(host: &cpal::Host, name: &str, input: bool) -> Result<cpal::Device> {
    let iter = if input {
        host.input_devices()
    } else {
        host.output_devices()
    }
    .map_err(|e| AudioError::Backend(e.to_string()))?;
    match find_in(iter, name) {
        Ok(dev) => Ok(dev),
        Err(AudioError::DeviceNotFound(_)) => {
            // Some hosts list devices in `devices()` that the directional
            // iterators miss; fall back so a listed name stays usable.
            // Config/stream building will reject a wrong-direction device.
            let all = host
                .devices()
                .map_err(|e| AudioError::Backend(e.to_string()))?;
            find_in(all, name)
        }
        Err(e) => Err(e),
    }
}

fn find_in<I: Iterator<Item = cpal::Device>>(iter: I, name: &str) -> Result<cpal::Device> {
    let mut substring: Vec<cpal::Device> = Vec::new();
    for dev in iter {
        if let Ok(n) = dev.name() {
            if n == name {
                return Ok(dev);
            }
            if n.to_ascii_lowercase().contains(&name.to_ascii_lowercase()) {
                substring.push(dev);
            }
        }
    }
    match substring.len() {
        1 => Ok(substring.into_iter().next().unwrap()),
        0 => Err(AudioError::DeviceNotFound(name.to_string())),
        _ => Err(AudioError::AmbiguousDevice(name.to_string())),
    }
}

/// Pick a supported config: prefer F32 with at least `min_channels`, at
/// `requested` rate if any config range includes it (returns that config
/// pinned at the requested rate), else the device default config.
/// Returns `(config, negotiated_rate)`.
pub(crate) fn pick_config(
    dev: &cpal::Device,
    input: bool,
    requested: u32,
    min_channels: u16,
) -> Result<(cpal::SupportedStreamConfig, u32)> {
    let mut ranges: Vec<cpal::SupportedStreamConfigRange> = if input {
        dev.supported_input_configs()
            .map_err(|e| AudioError::Backend(e.to_string()))?
            .collect()
    } else {
        dev.supported_output_configs()
            .map_err(|e| AudioError::Backend(e.to_string()))?
            .collect()
    };
    // Prefer F32, then more channels.
    ranges.sort_by_key(|r| {
        (
            std::cmp::Reverse(r.sample_format() == cpal::SampleFormat::F32),
            std::cmp::Reverse(r.channels()),
        )
    });
    for r in &ranges {
        if r.channels() >= min_channels
            && requested >= r.min_sample_rate().0
            && requested <= r.max_sample_rate().0
            && let Some(cfg) = r.try_with_sample_rate(cpal::SampleRate(requested))
        {
            return Ok((cfg, requested));
        }
    }
    let default = if input {
        dev.default_input_config()
    } else {
        dev.default_output_config()
    }
    .map_err(|e| AudioError::Backend(e.to_string()))?;
    let rate = default.sample_rate().0;
    Ok((default, rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn umik_detection() {
        assert!(is_measurement_mic("UMIK-1  USB Audio"));
        assert!(is_measurement_mic("miniDSP umik-2"));
        assert!(!is_measurement_mic("Built-in Microphone"));
    }
}
