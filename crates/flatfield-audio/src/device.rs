//! Device enumeration via cpal. Cross-platform: on Linux cpal uses ALSA
//! (PipeWire exposes ALSA devices), on macOS CoreAudio, on Windows WASAPI.

use crate::{AudioError, Result};
use cpal::traits::{DeviceTrait, HostTrait};

/// Silence libasound's default stderr handler while cpal probes virtual
/// PCMs. cpal enumerates by opening many PCMs, and libasound prints lines
/// like `ALSA lib pcm_dmix.c:1000:(snd_pcm_dmix_open) [error.pcm] unable to
/// open slave` for each one. We install a no-op handler once; our own error
/// reporting is unaffected.
#[cfg(target_os = "linux")]
mod alsa_quiet {
    use std::os::raw::{c_char, c_int};
    use std::sync::Once;

    type ErrorHandler = Option<
        unsafe extern "C" fn(
            file: *const c_char,
            line: c_int,
            function: *const c_char,
            err: c_int,
            fmt: *const c_char,
            ...
        ),
    >;

    unsafe extern "C" {
        fn snd_lib_error_set_handler(handler: ErrorHandler) -> c_int;
    }

    unsafe extern "C" fn noop(
        _file: *const c_char,
        _line: c_int,
        _function: *const c_char,
        _err: c_int,
        _fmt: *const c_char,
        _: ...
    ) {
    }

    pub(crate) fn silence() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| unsafe {
            snd_lib_error_set_handler(Some(noop));
        });
    }
}

#[cfg(not(target_os = "linux"))]
mod alsa_quiet {
    pub(crate) fn silence() {}
}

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
    alsa_quiet::silence();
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

/// Resolve a device `query` to its full name, in the requested direction,
/// so callers can print which device was chosen and pass the unambiguous
/// exact name on to the backend.
pub fn resolve_device_name(query: &str, input: bool) -> Result<String> {
    alsa_quiet::silence();
    let host = cpal::default_host();
    let names = collect_device_names(&host)?;
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    resolve_device(&refs, query, input).map(|name| name.to_string())
}

/// Find a device by exact name, else unique case-insensitive substring,
/// else (when several substring matches) the direct-hardware device among
/// them. Preferring `front:CARD=` / `hw:` style names over `sysdefault` and
/// other plugin names matters because plugin PCMs report virtual rates while
/// the direct-hardware PCM reports the card's real rates.
pub(crate) fn find_device(host: &cpal::Host, name: &str, input: bool) -> Result<cpal::Device> {
    let ql = name.to_ascii_lowercase();
    let mut candidates: Vec<String> = Vec::new();
    // First pass: an exact match returns immediately; otherwise collect the
    // names of the substring matches. Each device handle is dropped as we go
    // rather than retained, because several PCMs share one physical device
    // (e.g. `sysdefault:CARD=X` and `front:CARD=X`); holding one open blocks
    // opening its sibling (EBUSY) and drops it from the enumeration.
    for dev in host
        .devices()
        .map_err(|e| AudioError::Backend(e.to_string()))?
    {
        let Ok(n) = dev.name() else { continue };
        if n == name {
            return Ok(dev);
        }
        if n.to_ascii_lowercase().contains(&ql) {
            candidates.push(n);
        }
    }
    // No exact match: resolve among the substring candidates.
    let refs: Vec<&str> = candidates.iter().map(String::as_str).collect();
    let chosen = resolve_device(&refs, name, input)?;
    // Second pass: return the chosen device by its now-exact name.
    for dev in host
        .devices()
        .map_err(|e| AudioError::Backend(e.to_string()))?
    {
        if let Ok(n) = dev.name()
            && n == chosen
        {
            return Ok(dev);
        }
    }
    // `chosen` came from the first pass's enumeration, so this is unreachable.
    Err(AudioError::DeviceNotFound(name.to_string()))
}

/// Enumerate device names, dropping each device handle immediately so no PCM
/// stays open while its sibling is probed (see [`find_device`]).
fn collect_device_names(host: &cpal::Host) -> Result<Vec<String>> {
    host.devices()
        .map_err(|e| AudioError::Backend(e.to_string()))
        .map(|iter| iter.filter_map(|d| d.name().ok()).collect())
}

/// A device name that addresses a card PCM directly (`hw:`, `plughw:`,
/// `front:`) and so reports the card's real supported rates, as opposed to
/// a plugin or routing layer (`sysdefault`, `default`, `pipewire`,
/// `surround*`, `hdmi`).
fn is_direct_hardware(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("hw:") || n.starts_with("plughw:") || n.starts_with("front:")
}

/// Resolve `query` against candidate device `names`, returning the chosen
/// name or an [`AudioError`] that lists the still-ambiguous candidates.
fn resolve_device<'a>(
    names: &[&'a str],
    query: &str,
    input: bool,
) -> std::result::Result<&'a str, AudioError> {
    match resolve(names, query) {
        Ok(name) => Ok(name),
        Err(candidates) if candidates.is_empty() => {
            Err(AudioError::DeviceNotFound(query.to_string()))
        }
        Err(candidates) => Err(ambiguous_error(query, &candidates, input)),
    }
}

/// Resolve `query` against candidate device `names`:
/// 1. an exact (case-sensitive) match always wins;
/// 2. otherwise a unique case-insensitive substring match;
/// 3. if several substring matches, a single direct-hardware name wins;
/// 4. otherwise `Err` with the still-ambiguous names (empty = no match).
fn resolve<'a>(names: &[&'a str], query: &str) -> std::result::Result<&'a str, Vec<&'a str>> {
    if let Some(&n) = names.iter().find(|n| **n == query) {
        return Ok(n);
    }
    let ql = query.to_ascii_lowercase();
    let subs: Vec<&'a str> = names
        .iter()
        .copied()
        .filter(|n| n.to_ascii_lowercase().contains(&ql))
        .collect();
    match subs.len() {
        0 => Err(Vec::new()),
        1 => Ok(subs[0]),
        _ => {
            let hw: Vec<&'a str> = subs
                .iter()
                .copied()
                .filter(|n| is_direct_hardware(n))
                .collect();
            match hw.len() {
                1 => Ok(hw[0]),
                _ => Err(if hw.is_empty() { subs } else { hw }),
            }
        }
    }
}

fn ambiguous_error(query: &str, candidates: &[&str], input: bool) -> AudioError {
    let flag = if input { "--input" } else { "--output" };
    let example = candidates
        .iter()
        .copied()
        .find(|n| is_direct_hardware(n))
        .unwrap_or(candidates[0]);
    AudioError::AmbiguousDevice(format!(
        "{query}: matches {} devices ({list}); choose one exactly, e.g. {flag} \"{example}\"",
        candidates.len(),
        list = candidates.join(", ")
    ))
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

    /// The owner's exact `flatfield-cli devices` output names (Linux/PipeWire).
    const OWNER_DEVICES: &[&str] = &[
        "sysdefault",
        "pipewire",
        "default",
        "sysdefault:CARD=HyUXGAB201Camer",
        "front:CARD=HyUXGAB201Camer,DEV=0",
        "sysdefault:CARD=PCH",
        "front:CARD=PCH,DEV=0",
        "surround40:CARD=PCH,DEV=0",
        "surround51:CARD=PCH,DEV=0",
        "surround71:CARD=PCH,DEV=0",
        "hdmi:CARD=PCH,DEV=0",
        "hdmi:CARD=PCH,DEV=1",
        "hdmi:CARD=PCH,DEV=2",
        "hdmi:CARD=PCH,DEV=3",
        "sysdefault:CARD=UMIK2",
        "front:CARD=UMIK2,DEV=0",
    ];

    #[test]
    fn umik_detection() {
        assert!(is_measurement_mic("UMIK-1  USB Audio"));
        assert!(is_measurement_mic("miniDSP umik-2"));
        assert!(!is_measurement_mic("Built-in Microphone"));
    }

    #[test]
    fn umik_resolves_to_one_hardware_device() {
        // Two names contain "umik": the plugin PCM and the direct-hardware
        // PCM. The direct-hardware one wins, deterministically.
        assert_eq!(
            resolve(OWNER_DEVICES, "UMIK").unwrap(),
            "front:CARD=UMIK2,DEV=0"
        );
        // Matching is case-insensitive for substrings.
        assert_eq!(
            resolve(OWNER_DEVICES, "umik").unwrap(),
            "front:CARD=UMIK2,DEV=0"
        );
    }

    #[test]
    fn exact_match_wins_over_hardware_preference() {
        // "sysdefault" is a plugin name, but an exact match always wins.
        assert_eq!(resolve(OWNER_DEVICES, "sysdefault").unwrap(), "sysdefault");
        assert_eq!(
            resolve(OWNER_DEVICES, "sysdefault:CARD=UMIK2").unwrap(),
            "sysdefault:CARD=UMIK2"
        );
    }

    #[test]
    fn substring_prefers_direct_hardware() {
        // The camera has a plugin and a hardware PCM too; the hardware one
        // wins.
        assert_eq!(
            resolve(OWNER_DEVICES, "HyUXGAB201Camer").unwrap(),
            "front:CARD=HyUXGAB201Camer,DEV=0"
        );
    }

    #[test]
    fn no_match_returns_empty_candidates() {
        assert_eq!(resolve(OWNER_DEVICES, "NoSuchThing"), Err(Vec::new()));
    }

    #[test]
    fn multiple_hardware_devices_stay_ambiguous() {
        let names = ["hw:CARD=X,DEV=0", "hw:CARD=X,DEV=1"];
        let err = resolve(&names, "X").unwrap_err();
        assert_eq!(err, vec!["hw:CARD=X,DEV=0", "hw:CARD=X,DEV=1"]);
    }

    #[test]
    fn ambiguity_error_lists_candidates_and_hint() {
        let names = ["front:CARD=UMIK2,DEV=0", "front:CARD=UMIK2,DEV=1"];
        let msg = ambiguous_error("UMIK", &names, true).to_string();
        assert!(msg.contains("front:CARD=UMIK2,DEV=0"), "{msg}");
        assert!(msg.contains("front:CARD=UMIK2,DEV=1"), "{msg}");
        assert!(msg.contains("--input"), "{msg}");
        assert!(msg.contains("choose one exactly"), "{msg}");
    }
}
