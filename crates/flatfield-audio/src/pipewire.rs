//! PipeWire routing (SPEC §9 notes). When a PipeWire server is running we
//! never open raw ALSA `hw:`/`front:` devices (PipeWire holds the cards, so
//! those opens fail with "busy" now and then). Instead each stream opens the
//! ALSA `pipewire` PCM with `NODE=<hardware node>`, which links it straight
//! to the real sink or source, and every stream carries
//! `node.dont-move=true` so EasyEffects (or any filter chain) cannot move it
//! onto its own virtual sink. Device lists come from `pw-dump`; only
//! hardware ALSA nodes are offered.

use crate::{AudioError, DeviceInfo, Result, StreamConfigDesc};
use serde_json::Value;

/// Prefix of a device id that opens a PipeWire node.
pub const NODE_PREFIX: &str = "pipewire:NODE=";

/// Stream properties every stream we open carries (read by libpipewire from
/// `PIPEWIRE_PROPS` when the stream is created): never moved by a session
/// manager or an effects app, never reconnected elsewhere, no restored
/// per-app volume or target.
pub const STREAM_PROPS: &str = "node.dont-move=true node.dont-reconnect=true \
     state.restore-props=false state.restore-target=false \
     resample.disable=true channelmix.disable=true";

/// One audio node from `pw-dump`.
#[derive(Clone, Debug, PartialEq)]
pub struct PwNode {
    pub id: u64,
    pub name: String,
    pub media_class: String,
    pub device_api: Option<String>,
    pub factory: Option<String>,
    pub is_virtual: bool,
    /// `api.alsa.card.name`, e.g. "HDA Intel PCH", "UMIK-2".
    pub card_name: Option<String>,
    /// `api.alsa.path`, e.g. "front:1", "hdmi:0,3".
    pub alsa_path: Option<String>,
    pub channels: u16,
    /// `application.process.id` of the owning client (streams only).
    pub pid: Option<u32>,
    /// `client.id`: the client that created the node.
    pub client_id: Option<u64>,
    /// Stream `Props`: volume, mute, per-channel volumes (if reported).
    pub volume: Option<f64>,
    pub mute: Option<bool>,
    pub channel_volumes: Vec<f64>,
}

impl PwNode {
    fn is_sink(&self) -> bool {
        self.media_class == "Audio/Sink"
    }
    fn is_source(&self) -> bool {
        self.media_class == "Audio/Source"
    }
    /// A real sound card endpoint: ALSA-backed sink/source, not virtual, not
    /// an effects or filter node.
    pub fn is_hardware(&self) -> bool {
        (self.is_sink() || self.is_source())
            && self.device_api.as_deref() == Some("alsa")
            && self
                .factory
                .as_deref()
                .is_some_and(|f| f.starts_with("api.alsa."))
            && !self.is_virtual
            && !is_effects_name(&self.name)
    }
}

/// EasyEffects' own nodes (`easyeffects_sink`, `ee_soe_*`, ...).
fn is_effects_name(name: &str) -> bool {
    name.starts_with("easyeffects") || name.starts_with("ee_")
}

/// A directed link between two nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PwLink {
    pub output_node: u64,
    pub input_node: u64,
}

/// The parts of the PipeWire graph Flatfield uses.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PwGraph {
    pub nodes: Vec<PwNode>,
    pub links: Vec<PwLink>,
    pub default_sink: Option<String>,
    pub default_source: Option<String>,
    /// Graph clock rate (Hz); streams at another rate are resampled.
    pub clock_rate: u32,
    /// Rates the graph may switch to (empty = unknown).
    pub allowed_rates: Vec<u32>,
}

fn s(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn parse_rate_list(v: &Value) -> Vec<u32> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|x| x.as_u64())
            .map(|x| x as u32)
            .collect(),
        Value::String(t) => t
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|x| x.parse().ok())
            .collect(),
        Value::Number(n) => n.as_u64().map(|x| vec![x as u32]).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Parse `pw-dump` JSON output.
pub fn parse_dump(text: &str) -> Result<PwGraph> {
    let all: Value = serde_json::from_str(text)
        .map_err(|e| AudioError::Backend(format!("cannot read the PipeWire graph: {e}")))?;
    let mut g = PwGraph::default();
    let mut clients: Vec<(u64, u32)> = Vec::new();
    for o in all.as_array().into_iter().flatten() {
        let ty = o.get("type").and_then(Value::as_str).unwrap_or("");
        let id = o.get("id").and_then(Value::as_u64).unwrap_or(0);
        match ty {
            "PipeWire:Interface:Node" => {
                let info = &o["info"];
                let p = &info["props"];
                let Some(name) = s(p, "node.name") else {
                    continue;
                };
                let mut node = PwNode {
                    id,
                    name,
                    media_class: s(p, "media.class").unwrap_or_default(),
                    device_api: s(p, "device.api"),
                    factory: s(p, "factory.name"),
                    is_virtual: s(p, "node.virtual").as_deref() == Some("true"),
                    card_name: s(p, "api.alsa.card.name").or_else(|| s(p, "alsa.card_name")),
                    alsa_path: s(p, "api.alsa.path"),
                    channels: s(p, "audio.channels")
                        .and_then(|c| c.parse().ok())
                        .unwrap_or(2),
                    pid: s(p, "application.process.id").and_then(|c| c.parse().ok()),
                    client_id: s(p, "client.id").and_then(|c| c.parse().ok()),
                    volume: None,
                    mute: None,
                    channel_volumes: Vec::new(),
                };
                if let Some(props) = info["params"]["Props"].as_array() {
                    for pr in props {
                        if let Some(v) = pr.get("volume").and_then(Value::as_f64) {
                            node.volume = Some(v);
                        }
                        if let Some(m) = pr.get("mute").and_then(Value::as_bool) {
                            node.mute = Some(m);
                        }
                        if let Some(cv) = pr.get("channelVolumes").and_then(Value::as_array)
                            && !cv.is_empty()
                        {
                            node.channel_volumes = cv.iter().filter_map(Value::as_f64).collect();
                        }
                    }
                }
                g.nodes.push(node);
            }
            "PipeWire:Interface:Client" => {
                if let Some(pid) =
                    s(&o["info"]["props"], "application.process.id").and_then(|c| c.parse().ok())
                {
                    clients.push((id, pid));
                }
            }
            "PipeWire:Interface:Link" => {
                let info = &o["info"];
                if let (Some(out), Some(inp)) = (
                    info.get("output-node-id").and_then(Value::as_u64),
                    info.get("input-node-id").and_then(Value::as_u64),
                ) {
                    g.links.push(PwLink {
                        output_node: out,
                        input_node: inp,
                    });
                }
            }
            "PipeWire:Interface:Metadata" => {
                let mname = o["props"]["metadata.name"].as_str().unwrap_or("");
                for m in o["metadata"].as_array().into_iter().flatten() {
                    if m.get("subject").and_then(Value::as_u64) != Some(0) {
                        continue;
                    }
                    let key = m["key"].as_str().unwrap_or("");
                    let val = &m["value"];
                    let target = || match val {
                        Value::Object(_) => val["name"].as_str().map(str::to_string),
                        Value::String(t) => serde_json::from_str::<Value>(t)
                            .ok()
                            .and_then(|j| j["name"].as_str().map(str::to_string)),
                        _ => None,
                    };
                    match (mname, key) {
                        ("default", "default.audio.sink") => g.default_sink = target(),
                        ("default", "default.audio.source") => g.default_source = target(),
                        ("settings", "clock.rate") => {
                            g.clock_rate = parse_rate_list(val).first().copied().unwrap_or(0);
                        }
                        ("settings", "clock.allowed-rates") => {
                            g.allowed_rates = parse_rate_list(val);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    for n in &mut g.nodes {
        if n.pid.is_none() {
            n.pid = clients
                .iter()
                .find(|(id, _)| Some(*id) == n.client_id)
                .map(|(_, pid)| *pid);
        }
    }
    if g.clock_rate == 0 {
        g.clock_rate = 48_000;
    }
    Ok(g)
}

/// The ALSA-style name of a hardware node's card PCM (`front:CARD=PCH,
/// DEV=0`), used only to give it the same plain label as before.
fn alsa_alias(node: &PwNode) -> String {
    let path = node.alsa_path.as_deref().unwrap_or("");
    let (prefix, rest) = path.split_once(':').unwrap_or(("front", path));
    // HDMI ports are numbered by PipeWire's profile ("hdmi-stereo",
    // "hdmi-stereo-extra1", ...), as the ALSA hint list numbered them.
    let dev = if prefix == "hdmi" {
        node.name
            .rsplit_once("-extra")
            .and_then(|(_, n)| n.parse::<u32>().ok())
            .unwrap_or(0)
            .to_string()
    } else {
        rest.split(',').nth(1).unwrap_or("0").to_string()
    };
    let card = node.card_name.as_deref().unwrap_or(&node.name);
    format!("{prefix}:CARD={card},DEV={dev}")
}

/// The id a node opens under.
#[must_use]
pub fn device_id(node_name: &str) -> String {
    format!("{NODE_PREFIX}{node_name}")
}

/// The node name of a PipeWire device id, if it is one.
#[must_use]
pub fn node_of(device: &str) -> Option<&str> {
    device.strip_prefix(NODE_PREFIX)
}

/// The rate a stream at `requested` Hz really runs at: `requested` if the
/// graph runs at (or may switch to) it, else the graph clock rate (opening
/// at any other rate would make PipeWire resample silently).
#[must_use]
pub fn native_rate(g: &PwGraph, requested: u32) -> u32 {
    if requested == g.clock_rate || g.allowed_rates.contains(&requested) {
        requested
    } else {
        g.clock_rate
    }
}

impl PwGraph {
    pub fn node(&self, name: &str) -> Option<&PwNode> {
        self.nodes.iter().find(|n| n.name == name)
    }

    /// Hardware sinks and sources as devices, with the same plain labels the
    /// raw ALSA list gave.
    #[must_use]
    pub fn devices(&self) -> Vec<DeviceInfo> {
        let mut rates: Vec<u32> = self.allowed_rates.clone();
        if !rates.contains(&self.clock_rate) {
            rates.push(self.clock_rate);
        }
        rates.sort_unstable();
        self.nodes
            .iter()
            .filter(|n| n.is_hardware())
            .map(|n| {
                let input = n.is_source();
                let cfg = StreamConfigDesc {
                    channels: n.channels,
                    sample_rate: self.clock_rate,
                    sample_format: "F32".into(),
                };
                let label_name = alsa_alias(n);
                DeviceInfo {
                    name: device_id(&n.name),
                    is_input: input,
                    is_output: !input,
                    is_default_input: input && self.default_source.as_deref() == Some(&n.name),
                    is_default_output: !input && self.default_sink.as_deref() == Some(&n.name),
                    is_measurement_mic: input
                        && (crate::is_measurement_mic(&n.name)
                            || n.card_name
                                .as_deref()
                                .is_some_and(crate::is_measurement_mic)),
                    default_input_config: input.then(|| cfg.clone()),
                    default_output_config: (!input).then_some(cfg),
                    supported_sample_rates: rates.clone(),
                    max_channels: n.channels,
                    card_desc: Some(crate::device::plain_name(
                        &label_name,
                        n.card_name.as_deref(),
                        input,
                    )),
                }
            })
            .collect()
    }

    /// One plain line when EasyEffects or another filter is on the default
    /// route. The backend shows it only after [`verify_streams`] has seen
    /// our streams link straight to the hardware with the effects running.
    #[must_use]
    pub fn effects_note(&self) -> Option<String> {
        if self.nodes.iter().any(|n| n.name.starts_with("easyeffects")) {
            return Some(
                "EasyEffects is on — Flatfield measures around it, so your effects don't \
                 change the result."
                    .into(),
            );
        }
        let filtered = |d: &Option<String>| {
            d.as_deref()
                .and_then(|name| self.node(name))
                .is_some_and(|n| !n.is_hardware())
        };
        (filtered(&self.default_sink) || filtered(&self.default_source)).then(|| {
            "A sound effects layer is on — Flatfield measures around it, so your effects \
             don't change the result."
                .into()
        })
    }

    /// Our own stream nodes (by process id).
    pub fn streams_of(&self, pid: u32) -> impl Iterator<Item = &PwNode> {
        self.nodes
            .iter()
            .filter(move |n| n.pid == Some(pid) && n.media_class.starts_with("Stream/"))
    }

    /// Names of the nodes `node` is linked to (either direction).
    pub fn peers(&self, node: &PwNode) -> Vec<String> {
        let mut out: Vec<String> = self
            .links
            .iter()
            .filter_map(|l| {
                let other = if l.output_node == node.id {
                    l.input_node
                } else if l.input_node == node.id {
                    l.output_node
                } else {
                    return None;
                };
                self.nodes
                    .iter()
                    .find(|n| n.id == other)
                    .map(|n| n.name.clone())
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }
}

/// True when a PipeWire server socket exists for this user.
fn socket_present() -> bool {
    let dir = std::env::var_os("PIPEWIRE_RUNTIME_DIR")
        .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
        .map(std::path::PathBuf::from);
    let name = std::env::var("PIPEWIRE_REMOTE").unwrap_or_else(|_| "pipewire-0".into());
    dir.is_some_and(|d| d.join(name).exists())
}

/// The live PipeWire graph, or `None` when no PipeWire server is running
/// (or `pw-dump` is not installed): then Flatfield falls back to raw ALSA.
#[must_use]
pub fn detect() -> Option<PwGraph> {
    if !cfg!(target_os = "linux") || !socket_present() {
        return None;
    }
    let out = std::process::Command::new("pw-dump")
        .arg("--no-colors")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_dump(&String::from_utf8_lossy(&out.stdout))
        .ok()
        .filter(|g| !g.nodes.is_empty())
}

/// How our open streams are routed, judged from one graph snapshot.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    /// Every stream links only to its chosen hardware node.
    Direct,
    /// A stream (or its links) is not in the graph yet.
    Pending,
    /// A stream links somewhere else: the plain message says what to do.
    Wrong(String),
}

/// Plain message for a stream whose links go through `peer` instead of
/// straight to the hardware node.
fn wrong_route(peer: &str, input: bool) -> String {
    let what = if input {
        "Your microphone"
    } else {
        "Your sound"
    };
    if is_effects_name(peer) {
        format!(
            "{what} goes through EasyEffects right now, so a measurement would be wrong. \
             Turn EasyEffects off, then press Try again."
        )
    } else {
        format!(
            "{what} goes through another app ({peer}) right now, so a measurement would be \
             wrong. Turn that app's effects off, then press Try again."
        )
    }
}

/// Plain message when the route cannot be checked.
pub const CANNOT_CHECK: &str = "Flatfield couldn't check that your sound goes straight to the \
     speakers and from the microphone (the sound server didn't answer), so a measurement \
     could be wrong. Press Try again.";

/// Plain message when the route changed during a run.
pub const ROUTE_CHANGED: &str = "Another app moved Flatfield's sound during the measurement, \
     so the result was thrown away. Turn EasyEffects or other sound effects off, then press \
     Try again.";

/// Check that each of `pid`'s streams links only, and directly, to its
/// expected hardware node. `expect` holds `(node name, is_capture)`: one
/// capture stream and/or one playback stream (device access is
/// one-at-a-time, so this process never has more).
#[must_use]
pub fn check_route(g: &PwGraph, pid: u32, expect: &[(&str, bool)]) -> Route {
    for &(node, input) in expect {
        let class = if input {
            "Stream/Input/Audio"
        } else {
            "Stream/Output/Audio"
        };
        let ours: Vec<&PwNode> = g
            .streams_of(pid)
            .filter(|n| n.media_class == class)
            .collect();
        let Some(stream) = ours.first() else {
            return Route::Pending;
        };
        if ours.len() > 1 {
            return Route::Wrong(CANNOT_CHECK.into());
        }
        let peers = g.peers(stream);
        if peers.is_empty() {
            return Route::Pending;
        }
        if let Some(bad) = peers.iter().find(|p| p.as_str() != node) {
            return Route::Wrong(wrong_route(bad, input));
        }
        if !g.node(node).is_some_and(PwNode::is_hardware) {
            return Route::Wrong(wrong_route(node, input));
        }
    }
    Route::Direct
}

/// Set one of our streams to 100 % and unmuted (per stream only; nothing
/// system-wide changes). Returns true when it was already so.
fn unity_volume(n: &PwNode) -> bool {
    let unity = n.volume.is_none_or(|v| v == 1.0)
        && n.mute != Some(true)
        && n.channel_volumes.iter().all(|&v| v == 1.0);
    if !unity {
        let ch = vec!["1.0"; n.channel_volumes.len().max(1)].join(", ");
        let _ = std::process::Command::new("pw-cli")
            .args([
                "set-param",
                &n.id.to_string(),
                "Props",
                &format!("{{ volume: 1.0, mute: false, channelVolumes: [ {ch} ] }}"),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    unity
}

/// Wait (up to ~2 s) until this process's streams are linked, then require
/// each to link straight to its hardware node at 100 % volume. Refuses
/// (with the plain message) if the route is wrong or cannot be checked.
pub fn verify_streams(
    detect: fn() -> Option<PwGraph>,
    expect: &[(&str, bool)],
) -> std::result::Result<(), String> {
    let pid = std::process::id();
    for _ in 0..100 {
        let Some(g) = detect() else {
            return Err(CANNOT_CHECK.into());
        };
        match check_route(&g, pid, expect) {
            Route::Wrong(msg) => return Err(msg),
            Route::Pending => {}
            Route::Direct => {
                if g.streams_of(pid).all(unity_volume) {
                    return Ok(());
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err(CANNOT_CHECK.into())
}

/// One snapshot check after a run: the route must still be direct.
pub fn recheck_streams(
    detect: fn() -> Option<PwGraph>,
    expect: &[(&str, bool)],
) -> std::result::Result<(), String> {
    let g = detect().ok_or_else(|| CANNOT_CHECK.to_string())?;
    match check_route(&g, std::process::id(), expect) {
        Route::Direct => Ok(()),
        _ => Err(ROUTE_CHANGED.into()),
    }
}

/// Set `PIPEWIRE_PROPS` for this process once, before the first PipeWire
/// stream opens, so every stream carries [`STREAM_PROPS`]. Written once and
/// never changed (the target node is passed per stream in the PCM name, not
/// through the environment), so there is no window where another stream
/// sees a half-set value.
pub(crate) fn set_stream_props_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let merged = match std::env::var("PIPEWIRE_PROPS") {
            Ok(old) if old.trim_end().ends_with('}') => {
                let t = old.trim_end();
                format!("{} {STREAM_PROPS} }}", &t[..t.len() - 1])
            }
            _ => format!("{{ {STREAM_PROPS} }}"),
        };
        // SAFETY: called once, under the backend's device lock, before any
        // PipeWire stream of ours exists; no other code in this process
        // reads PIPEWIRE_PROPS.
        unsafe { std::env::set_var("PIPEWIRE_PROPS", merged) };
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = include_str!("../tests/fixtures/pw-dump-easyeffects.json");

    #[test]
    fn hardware_nodes_only_with_plain_labels() {
        let g = parse_dump(DUMP).unwrap();
        assert_eq!(g.clock_rate, 48_000);
        assert_eq!(g.allowed_rates, vec![48_000]);
        let devs = g.devices();
        let mut got: Vec<(bool, String, String)> = devs
            .iter()
            .map(|d| (d.is_input, d.plain_name(d.is_input), d.name.clone()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                (
                    false,
                    "Built-in speakers".into(),
                    "pipewire:NODE=alsa_output.pci-0000_00_1f.3.analog-stereo".into()
                ),
                (
                    true,
                    "Built-in microphone".into(),
                    "pipewire:NODE=alsa_input.pci-0000_00_1f.3.analog-stereo".into()
                ),
                (
                    true,
                    "UMIK-2 measurement microphone".into(),
                    "pipewire:NODE=alsa_input.usb-miniDSP_UMIK-2_00000-00.analog-stereo".into()
                ),
            ]
        );
        for d in &devs {
            let all = format!("{} {}", d.name, d.plain_name(d.is_input)).to_lowercase();
            assert!(
                !all.contains("easyeffects") && !all.contains("ee_"),
                "{all}"
            );
        }
        let umik = devs.iter().find(|d| d.is_measurement_mic).unwrap();
        assert!(umik.name.contains("UMIK-2"));
        assert!(devs.iter().any(|d| d.is_default_output));
    }

    #[test]
    fn easyeffects_note_only_when_present() {
        let mut g = parse_dump(DUMP).unwrap();
        assert!(g.effects_note().unwrap().starts_with("EasyEffects is on"));
        g.nodes.retain(|n| !is_effects_name(&n.name));
        assert_eq!(g.effects_note(), None);
        // Another filter as the default output is named generically.
        g.nodes.push(PwNode {
            id: 9999,
            name: "filter-chain-eq".into(),
            media_class: "Audio/Sink".into(),
            device_api: None,
            factory: Some("support.null-audio-sink".into()),
            is_virtual: true,
            card_name: None,
            alsa_path: None,
            channels: 2,
            pid: None,
            client_id: None,
            volume: None,
            mute: None,
            channel_volumes: vec![],
        });
        g.default_sink = Some("filter-chain-eq".into());
        assert!(
            g.effects_note()
                .unwrap()
                .starts_with("A sound effects layer")
        );
    }

    const SPK: &str = "alsa_output.pci-0000_00_1f.3.analog-stereo";
    const MIC: &str = "alsa_input.usb-miniDSP_UMIK-2_00000-00.analog-stereo";

    /// The process id owning the one stream of `class` in a recorded graph.
    fn pid_of(g: &PwGraph, class: &str) -> u32 {
        let s: Vec<_> = g.nodes.iter().filter(|n| n.media_class == class).collect();
        assert_eq!(s.len(), 1, "{class}");
        s[0].pid.expect("stream pid")
    }

    /// Live snapshot from this laptop, EasyEffects running, silent streams
    /// pinned to their hardware nodes: both sides pass.
    #[test]
    fn recorded_direct_route_passes() {
        let g = parse_dump(include_str!(
            "../tests/fixtures/pw-dump-streams-direct.json"
        ))
        .unwrap();
        assert!(g.nodes.iter().any(|n| n.name == "easyeffects_sink"));
        let out = pid_of(&g, "Stream/Output/Audio");
        let inp = pid_of(&g, "Stream/Input/Audio");
        assert_eq!(check_route(&g, out, &[(SPK, false)]), Route::Direct);
        assert_eq!(check_route(&g, inp, &[(MIC, true)]), Route::Direct);
        // Expecting a different node than the one linked is refused.
        assert!(matches!(
            check_route(
                &g,
                inp,
                &[("alsa_input.pci-0000_00_1f.3.analog-stereo", true)]
            ),
            Route::Wrong(_)
        ));
        // No stream of ours: not verified (never passes by default).
        assert_eq!(check_route(&g, 1, &[(SPK, false)]), Route::Pending);
    }

    /// Live snapshot with the playback moved onto easyeffects_sink and the
    /// capture on easyeffects_source: both sides refuse, in plain words.
    #[test]
    fn recorded_easyeffects_route_refuses() {
        let g = parse_dump(include_str!("../tests/fixtures/pw-dump-streams-ee.json")).unwrap();
        let out = pid_of(&g, "Stream/Output/Audio");
        let inp = pid_of(&g, "Stream/Input/Audio");
        let Route::Wrong(m) = check_route(&g, out, &[(SPK, false)]) else {
            panic!("playback through EasyEffects must refuse");
        };
        assert_eq!(
            m,
            "Your sound goes through EasyEffects right now, so a measurement would be wrong. \
             Turn EasyEffects off, then press Try again."
        );
        let Route::Wrong(m) = check_route(&g, inp, &[(MIC, true)]) else {
            panic!("capture through EasyEffects must refuse");
        };
        assert!(
            m.starts_with("Your microphone goes through EasyEffects"),
            "{m}"
        );
        // Even if the effects node itself were asked for, it is not hardware.
        assert!(matches!(
            check_route(&g, inp, &[("easyeffects_source", true)]),
            Route::Wrong(_)
        ));
    }

    #[test]
    fn native_rate_never_resamples() {
        let g = parse_dump(DUMP).unwrap();
        assert_eq!(native_rate(&g, 48_000), 48_000);
        assert_eq!(native_rate(&g, 44_100), 48_000);
    }

    #[test]
    fn hdmi_and_other_cards_keep_labels() {
        let n = PwNode {
            id: 1,
            name: "alsa_output.pci-0000_00_1f.3.hdmi-stereo-extra2".into(),
            media_class: "Audio/Sink".into(),
            device_api: Some("alsa".into()),
            factory: Some("api.alsa.pcm.sink".into()),
            is_virtual: false,
            card_name: Some("HDA Intel PCH".into()),
            alsa_path: Some("hdmi:1,8".into()),
            channels: 2,
            pid: None,
            client_id: None,
            volume: None,
            mute: None,
            channel_volumes: vec![],
        };
        let g = PwGraph {
            nodes: vec![n],
            clock_rate: 48_000,
            ..PwGraph::default()
        };
        assert_eq!(
            g.devices()[0].plain_name(false),
            "HDMI / DisplayPort output 3"
        );
    }
}
