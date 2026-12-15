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

/// CoreAudio or WASAPI: no ALSA names and no PipeWire.
const NATIVE: bool = cfg!(not(target_os = "linux"));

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
    /// The sound card's own description (`/proc/asound/cards`, e.g.
    /// "UMIK-2"), when known. Used by [`DeviceInfo::plain_name`].
    pub card_desc: Option<String>,
}

impl DeviceInfo {
    /// The name a person reads: "UMIK-2 measurement microphone", "Built-in
    /// speakers", "HDMI / DisplayPort output 1". The technical `name` opens
    /// the device and is shown only on request.
    #[must_use]
    pub fn plain_name(&self, input: bool) -> String {
        plain_name(&self.name, self.card_desc.as_deref(), input)
    }

    /// True if the device records (`input`) or plays (not `input`).
    pub(crate) fn has(&self, input: bool) -> bool {
        if input { self.is_input } else { self.is_output }
    }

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

/// Add `configs` to the device's rates and channel count; true if there are
/// any. WASAPI and CoreAudio answer the direction a device does not have
/// with an empty list, not an error.
fn collect_supported(
    configs: impl Iterator<Item = cpal::SupportedStreamConfigRange>,
    rates: &mut Vec<u32>,
    max_ch: &mut u16,
) -> bool {
    let mut any = false;
    for r in configs {
        any = true;
        *max_ch = (*max_ch).max(r.channels());
        for &rate in COMMON_RATES {
            if rate >= r.min_sample_rate().0
                && rate <= r.max_sample_rate().0
                && !rates.contains(&rate)
            {
                rates.push(rate);
            }
        }
    }
    any
}

/// Enumerate all input and output devices on the default host.
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>> {
    crate::pipewire::prepare_env_once();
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

        let has_in = dev
            .supported_input_configs()
            .is_ok_and(|c| collect_supported(c, &mut rates, &mut max_ch));
        let has_out = dev
            .supported_output_configs()
            .is_ok_and(|c| collect_supported(c, &mut rates, &mut max_ch));
        let default_in = dev.default_input_config().ok().map(|c| desc(&c));
        let default_out = dev.default_output_config().ok().map(|c| desc(&c));
        let is_input = has_in || default_in.is_some();
        let is_output = has_out || default_out.is_some();
        rates.sort_unstable();
        out.push(DeviceInfo {
            is_measurement_mic: is_input && is_measurement_mic(&name),
            is_default_input: is_input && def_in.as_ref() == Some(&Some(name.clone())),
            is_default_output: is_output && def_out.as_ref() == Some(&Some(name.clone())),
            name,
            is_input,
            is_output,
            default_input_config: default_in,
            default_output_config: default_out,
            supported_sample_rates: rates,
            max_channels: max_ch,
            card_desc: None,
        });
    }
    if NATIVE {
        // Not ALSA aliases: a headset's speakers and microphone may be two
        // devices with one name, so nothing is merged.
        return Ok(out);
    }
    Ok(collapse_devices(out, &sound_cards()))
}

/// `(card id, description)` of every ALSA card, from `/proc/asound/cards`
/// (empty elsewhere).
fn sound_cards() -> Vec<(String, String)> {
    std::fs::read_to_string("/proc/asound/cards")
        .map(|t| parse_sound_cards(&t))
        .unwrap_or_default()
}

/// Parse `/proc/asound/cards` lines such as
/// ` 2 [UMIK2          ]: USB-Audio - UMIK-2`.
#[must_use]
pub fn parse_sound_cards(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once('[')?;
            let (id, rest) = rest.split_once(']')?;
            let desc = rest.split_once(" - ").map_or(rest, |(_, d)| d).trim();
            Some((id.trim().to_string(), desc.to_string()))
        })
        .collect()
}

/// `(prefix, card id, DEV)` of an ALSA name such as `front:CARD=UMIK2,DEV=0`.
fn alsa_parts(name: &str) -> (&str, Option<&str>, Option<&str>) {
    let (prefix, args) = name.split_once(':').unwrap_or((name, ""));
    let mut card = None;
    let mut dev = None;
    for kv in args.split(',') {
        if let Some(v) = kv.strip_prefix("CARD=") {
            card = Some(v);
        } else if let Some(v) = kv.strip_prefix("DEV=") {
            dev = Some(v);
        }
    }
    (prefix, card, dev)
}

/// Plain label for a device name; see [`DeviceInfo::plain_name`].
#[must_use]
pub fn plain_name(name: &str, card_desc: Option<&str>, input: bool) -> String {
    // A PipeWire hardware node carries its plain label in `card_desc`
    // (see `pipewire::PwGraph::devices`).
    if let Some(node) = crate::pipewire::node_of(name) {
        return card_desc.unwrap_or(node).to_string();
    }
    let (prefix, card, dev) = alsa_parts(name);
    let Some(card) = card else {
        return if matches!(prefix, "default" | "pipewire" | "pulse" | "sysdefault") {
            if input {
                "System default microphone"
            } else {
                "System default output"
            }
            .to_string()
        } else {
            name.to_string()
        };
    };
    let desc = card_desc.unwrap_or(card);
    let both = format!("{card} {desc}").to_ascii_lowercase();
    if prefix == "hdmi" {
        let n = dev.and_then(|d| d.parse::<u32>().ok()).unwrap_or(0) + 1;
        return format!("HDMI / DisplayPort output {n}");
    }
    if both.contains("umik") {
        let model = if both.contains("umik-2") || both.contains("umik2") {
            "UMIK-2"
        } else if both.contains("umik-1") || both.contains("umik1") {
            "UMIK-1"
        } else {
            "UMIK"
        };
        return format!("{model} measurement microphone");
    }
    let built_in = card == "PCH"
        || desc.eq_ignore_ascii_case("HD-Audio Generic")
        || both.contains("hda intel")
        || both.contains("hda-intel")
        || both.contains("sof-")
        || both.contains("built-in");
    match (built_in, input) {
        (true, false) => "Built-in speakers".to_string(),
        (true, true) => "Built-in microphone".to_string(),
        (false, true) if both.contains("camera") || both.contains("webcam") => {
            "Webcam microphone".to_string()
        }
        (false, true) => format!("{desc} microphone"),
        (false, false) => desc.to_string(),
    }
}

/// One entry per physical device: the ALSA aliases of a card (`sysdefault`,
/// `front`, `hw`, `plughw`, `surround*`, `iec958`, ...) collapse into the one
/// that opens the card directly (`front:` first, then `hw:`). HDMI outputs
/// stay one per port. `default` stays (as "System default"); `pipewire`,
/// `pulse` and card-less `sysdefault` are the same route and are dropped.
#[must_use]
pub fn collapse_devices(devs: Vec<DeviceInfo>, cards: &[(String, String)]) -> Vec<DeviceInfo> {
    fn rank(prefix: &str) -> Option<u8> {
        match prefix {
            "front" | "hdmi" => Some(0),
            "hw" => Some(1),
            "plughw" => Some(2),
            "sysdefault" => Some(3),
            _ => None,
        }
    }
    let mut kept: Vec<(String, u8, DeviceInfo)> = Vec::new();
    for mut d in devs {
        let (prefix, card, dev) = alsa_parts(&d.name);
        let (key, r) = match card {
            None if matches!(prefix, "pipewire" | "pulse" | "sysdefault") => continue,
            None => (d.name.clone(), 0),
            Some(card) => {
                let Some(r) = rank(prefix) else { continue };
                d.card_desc = cards
                    .iter()
                    .find(|(id, _)| id == card)
                    .map(|(_, desc)| desc.clone());
                if prefix == "hdmi" {
                    (format!("{card}/hdmi/{}", dev.unwrap_or("0")), r)
                } else {
                    (card.to_string(), r)
                }
            }
        };
        match kept.iter_mut().find(|(k, _, _)| *k == key) {
            Some(slot) if r < slot.1 => {
                d.is_input |= slot.2.is_input;
                d.is_output |= slot.2.is_output;
                d.is_measurement_mic |= slot.2.is_measurement_mic;
                slot.1 = r;
                slot.2 = d;
            }
            Some(slot) => {
                slot.2.is_input |= d.is_input;
                slot.2.is_output |= d.is_output;
                slot.2.is_measurement_mic |= d.is_measurement_mic;
            }
            None => kept.push((key, r, d)),
        }
    }
    kept.into_iter().map(|(_, _, d)| d).collect()
}

/// Resolve a device `query` to its full name, in the requested direction,
/// so callers can print which device was chosen and pass the unambiguous
/// exact name on to the backend.
pub fn resolve_device_name(query: &str, input: bool) -> Result<String> {
    // Under PipeWire, resolve among its hardware nodes (by id or plain
    // label) and never probe raw ALSA devices.
    let server = crate::pipewire::detect();
    if server == crate::pipewire::Server::Unverifiable {
        return Err(AudioError::NotDirect(crate::pipewire::CANNOT_VERIFY.into()));
    }
    if server == crate::pipewire::Server::Native {
        return select_native(&enumerate_devices()?, query, input);
    }
    if let Some(g) = server.graph() {
        let devs: Vec<DeviceInfo> = g
            .devices()
            .into_iter()
            .filter(|d| if input { d.is_input } else { d.is_output })
            .collect();
        if let Some(d) = devs.iter().find(|d| d.name == query) {
            return Ok(d.name.clone());
        }
        let ql = query.to_ascii_lowercase();
        let hits: Vec<&str> = devs
            .iter()
            .filter(|d| {
                d.name.to_ascii_lowercase().contains(&ql)
                    || d.plain_name(input).to_ascii_lowercase().contains(&ql)
            })
            .map(|d| d.name.as_str())
            .collect();
        return match hits.len() {
            0 => Err(AudioError::DeviceNotFound(query.to_string())),
            1 => Ok(hits[0].to_string()),
            _ => Err(ambiguous_error(query, &hits, input)),
        };
    }
    crate::pipewire::prepare_env_once();
    alsa_quiet::silence();
    let host = cpal::default_host();
    let names = collect_device_names(&host)?;
    // Only a sound card's own PCMs: never `default` or a plugin PCM.
    let refs: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|n| is_card_pcm(n))
        .collect();
    resolve_device(&refs, query, input).map(|name| name.to_string())
}

/// The CoreAudio or WASAPI device `query` names in this direction.
fn select_native(devs: &[DeviceInfo], query: &str, input: bool) -> Result<String> {
    let devs = devs.iter().filter(|d| d.has(input));
    let mut names: Vec<&str> = devs.map(|d| d.name.as_str()).collect();
    let name = resolve_device(&names, query, input)?;
    names.retain(|n| *n == name);
    only_one(names, name, input).map(str::to_string)
}

/// The one device called `name`. Two with one name cannot be told apart, so
/// neither is opened.
pub(crate) fn only_one<T>(mut hits: Vec<T>, name: &str, input: bool) -> Result<T> {
    match (hits.pop(), hits.is_empty()) {
        (None, _) => Err(AudioError::DeviceNotFound(name.to_string())),
        (Some(d), true) => Ok(d),
        (Some(_), false) => Err(AudioError::AmbiguousDevice(format!(
            "more than one {} is called \"{name}\"; unplug or rename the others",
            if input { "microphone" } else { "output" }
        ))),
    }
}

/// Find a device by exact name, else unique case-insensitive substring,
/// else (when several substring matches) the direct-hardware device among
/// them. Preferring `front:CARD=` / `hw:` style names over `sysdefault` and
/// other plugin names matters because plugin PCMs report virtual rates while
/// the direct-hardware PCM reports the card's real rates.
pub(crate) fn find_device(host: &cpal::Host, name: &str, input: bool) -> Result<cpal::Device> {
    if NATIVE {
        let hits = host
            .devices()
            .map_err(|e| AudioError::Backend(e.to_string()))?
            .filter(|d| d.name().is_ok_and(|n| n == name))
            .filter(|d| default_config(d, input).is_ok())
            .collect();
        return only_one(hits, name, input);
    }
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

/// A raw ALSA device Flatfield may open with no sound server running: a
/// sound card's own PCM (`front:`, `hw:`, `hdmi:`). Never the system
/// `default`/`sysdefault`, nor a mixing or plugin PCM (`pulse`,
/// `pipewire`, `jack`, `dmix`, `dsnoop`, `plug*`, ...), whose route
/// cannot be checked.
#[must_use]
pub fn is_card_pcm(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("front:") || n.starts_with("hw:") || n.starts_with("hdmi:")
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

fn default_config(dev: &cpal::Device, input: bool) -> Result<cpal::SupportedStreamConfig> {
    if input {
        dev.default_input_config()
    } else {
        dev.default_output_config()
    }
    .map_err(|e| AudioError::Backend(e.to_string()))
}

/// cpal switches a CoreAudio input to the rate asked for, but leaves an
/// output at its `own` rate and lets the system resample without saying so.
fn would_resample(input: bool, own: u32, requested: u32) -> bool {
    !input && own != requested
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
    if NATIVE
        && would_resample(
            input,
            default_config(dev, input)?.sample_rate().0,
            requested,
        )
    {
        ranges.clear();
    }
    for r in &ranges {
        if r.channels() >= min_channels
            && requested >= r.min_sample_rate().0
            && requested <= r.max_sample_rate().0
            && let Some(cfg) = r.try_with_sample_rate(cpal::SampleRate(requested))
        {
            return Ok((cfg, requested));
        }
    }
    let default = default_config(dev, input)?;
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

    /// This laptop's `/proc/asound/cards`.
    const OWNER_CARDS: &str = " 0 [HyUXGAB201Camer]: USB-Audio - Hy-UXGA(B201)-Camera\n\
        \x20                     HYGD-230224-H Hy-UXGA(B201)-Camera at usb-0000:00:14.0-5, high speed\n\
        \x201 [PCH            ]: HDA-Intel - HDA Intel PCH\n\
        \x20                     HDA Intel PCH at 0x6001130000 irq 151\n\
        \x202 [UMIK2          ]: USB-Audio - UMIK-2\n\
        \x20                     miniDSP UMIK-2 at usb-0000:00:14.0-1.1, high speed\n";

    fn info(name: &str) -> DeviceInfo {
        let (prefix, card, _) = alsa_parts(name);
        let input = prefix != "hdmi" && !prefix.starts_with("surround");
        DeviceInfo {
            name: name.to_string(),
            is_input: input,
            is_output: card != Some("UMIK2") && card != Some("HyUXGAB201Camer"),
            is_default_input: name == "default",
            is_default_output: name == "default",
            is_measurement_mic: input && is_measurement_mic(name),
            default_input_config: None,
            default_output_config: None,
            supported_sample_rates: vec![48_000],
            max_channels: 2,
            card_desc: None,
        }
    }

    /// The owner's real device list collapses to one plain entry per
    /// physical device, with the direct-hardware id kept for opening.
    #[test]
    fn owner_devices_collapse_to_plain_names() {
        let cards = parse_sound_cards(OWNER_CARDS);
        assert_eq!(cards.len(), 3, "{cards:?}");
        let devs = collapse_devices(OWNER_DEVICES.iter().map(|n| info(n)).collect(), &cards);
        let outs: Vec<(String, String)> = devs
            .iter()
            .filter(|d| d.is_output)
            .map(|d| (d.plain_name(false), d.name.clone()))
            .collect();
        let ins: Vec<(String, String)> = devs
            .iter()
            .filter(|d| d.is_input)
            .map(|d| (d.plain_name(true), d.name.clone()))
            .collect();
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            outs,
            vec![
                pair("System default output", "default"),
                pair("Built-in speakers", "front:CARD=PCH,DEV=0"),
                pair("HDMI / DisplayPort output 1", "hdmi:CARD=PCH,DEV=0"),
                pair("HDMI / DisplayPort output 2", "hdmi:CARD=PCH,DEV=1"),
                pair("HDMI / DisplayPort output 3", "hdmi:CARD=PCH,DEV=2"),
                pair("HDMI / DisplayPort output 4", "hdmi:CARD=PCH,DEV=3"),
            ]
        );
        assert_eq!(
            ins,
            vec![
                pair("System default microphone", "default"),
                pair("Webcam microphone", "front:CARD=HyUXGAB201Camer,DEV=0"),
                pair("Built-in microphone", "front:CARD=PCH,DEV=0"),
                pair("UMIK-2 measurement microphone", "front:CARD=UMIK2,DEV=0"),
            ]
        );
        let umik = devs.iter().find(|d| d.is_measurement_mic).unwrap();
        assert_eq!(umik.name, "front:CARD=UMIK2,DEV=0");
    }

    #[test]
    fn plain_names_for_other_cards() {
        // The analog codec and an HDMI controller can both identify as HD-Audio
        // Generic. Only the analog route is the laptop's built-in pair.
        assert_eq!(
            plain_name(
                "front:CARD=Generic_1,DEV=0",
                Some("HD-Audio Generic"),
                false
            ),
            "Built-in speakers"
        );
        assert_eq!(
            plain_name("hdmi:CARD=Generic,DEV=0", Some("HD-Audio Generic"), false),
            "HDMI / DisplayPort output 1"
        );
        assert_eq!(
            plain_name("hw:CARD=U192k,DEV=0", Some("UMC204HD 192k"), false),
            "UMC204HD 192k"
        );
        assert_eq!(
            plain_name("front:CARD=Device,DEV=0", Some("USB Audio Device"), true),
            "USB Audio Device microphone"
        );
        assert_eq!(
            plain_name("front:CARD=sofhdadsp,DEV=0", Some("sof-hda-dsp"), false),
            "Built-in speakers"
        );
        assert_eq!(
            plain_name("hw:CARD=U18dB,DEV=0", Some("UMIK-1"), true),
            "UMIK-1 measurement microphone"
        );
    }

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

    /// WASAPI speakers answer "input configs?" with an empty list: that is
    /// no microphone. A fixed-rate output is never opened at another rate.
    #[test]
    fn direction_and_rate_come_from_real_configs() {
        let (mut rates, mut ch) = (Vec::new(), 0);
        assert!(!collect_supported(std::iter::empty(), &mut rates, &mut ch));
        let (lo, hi) = (cpal::SampleRate(44_100), cpal::SampleRate(48_000));
        let size = cpal::SupportedBufferSize::Unknown;
        let r = cpal::SupportedStreamConfigRange::new(2, lo, hi, size, cpal::SampleFormat::F32);
        assert!(collect_supported([r].into_iter(), &mut rates, &mut ch));
        assert_eq!((rates, ch), (vec![44_100, 48_000], 2));
        assert!(would_resample(false, 44_100, 48_000));
        assert!(!would_resample(false, 48_000, 48_000) && !would_resample(true, 44_100, 48_000));
    }

    #[test]
    fn native_names_resolve_by_direction_and_refuse_twins() {
        let dev = |(name, input)| DeviceInfo {
            is_input: input,
            is_output: !input,
            ..info(name)
        };
        let umik = "Umik-1  Gain: 18dB";
        let names = [("Pods", false), ("Pods", true), (umik, true)];
        let devs = [names, [("Twin", false), ("Twin", false), ("Amp", false)]];
        let devs = devs.concat().into_iter().map(dev).collect::<Vec<_>>();
        assert_eq!(select_native(&devs, "Pods", true).unwrap(), "Pods");
        assert_eq!(select_native(&devs, "umik", true).unwrap(), umik);
        for (q, input) in [("umik", false), ("Amp", true), ("x", false)] {
            let err = select_native(&devs, q, input).unwrap_err();
            assert_eq!(err, AudioError::DeviceNotFound(q.into()));
        }
        for q in ["Twin", "twi", "p"] {
            let err = select_native(&devs, q, false).unwrap_err();
            assert!(matches!(err, AudioError::AmbiguousDevice(_)), "{q}: {err}");
        }
    }
}
