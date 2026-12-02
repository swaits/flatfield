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
    /// The rate the node runs at right now (its negotiated `Format`), if it
    /// is running.
    pub rate: Option<u32>,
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
    /// Graph clock rate (Hz) from the `settings` metadata, if reported.
    /// Streams at another rate would be resampled, so we never assume one.
    pub clock_rate: Option<u32>,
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
                    rate: info["params"]["Format"]
                        .as_array()
                        .and_then(|f| f.first())
                        .and_then(|f| f.get("rate"))
                        .and_then(Value::as_u64)
                        .filter(|&r| r > 0)
                        .map(|r| r as u32),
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
                            g.clock_rate = parse_rate_list(val).first().copied().filter(|&r| r > 0);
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

/// The rate a stream on `node` at `requested` Hz really runs at:
/// `requested` if the graph runs at (or may switch to) it, else the graph
/// clock rate (opening at any other rate would make PipeWire resample
/// silently). The graph rate comes from the `settings` metadata, else from
/// the hardware node's own running format; `None` when neither is known
/// (then nothing is assumed and the run is refused).
#[must_use]
pub fn native_rate(g: &PwGraph, node: &PwNode, requested: u32) -> Option<u32> {
    let base = g.clock_rate.or(node.rate)?;
    Some(
        if requested == base || g.allowed_rates.contains(&requested) {
            requested
        } else {
            base
        },
    )
}

impl PwGraph {
    pub fn node(&self, name: &str) -> Option<&PwNode> {
        self.nodes.iter().find(|n| n.name == name)
    }

    /// The node with this id.
    pub fn node_by_id(&self, id: u64) -> Option<&PwNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    /// The one hardware node named `name`. Node names are not unique in
    /// PipeWire, so any other node may share it; `None` unless exactly one
    /// hardware node has it. Routes are then checked by this node's id.
    pub fn hardware_node(&self, name: &str) -> Option<&PwNode> {
        let mut hw = self
            .nodes
            .iter()
            .filter(|n| n.name == name && n.is_hardware());
        let first = hw.next()?;
        hw.next().is_none().then_some(first)
    }

    /// Hardware sinks and sources as devices, with the same plain labels the
    /// raw ALSA list gave.
    #[must_use]
    pub fn devices(&self) -> Vec<DeviceInfo> {
        let mut rates: Vec<u32> = self.allowed_rates.clone();
        if let Some(r) = self.clock_rate
            && !rates.contains(&r)
        {
            rates.push(r);
        }
        rates.sort_unstable();
        self.nodes
            .iter()
            .filter(|n| n.is_hardware())
            .map(|n| {
                let input = n.is_source();
                let cfg = StreamConfigDesc {
                    channels: n.channels,
                    sample_rate: self.clock_rate.or(n.rate).unwrap_or(0),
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

    /// Ids of the nodes `node` is linked to (either direction).
    pub fn peer_ids(&self, node: &PwNode) -> Vec<u64> {
        let mut out: Vec<u64> = self
            .links
            .iter()
            .filter_map(|l| {
                if l.output_node == node.id {
                    Some(l.input_node)
                } else if l.input_node == node.id {
                    Some(l.output_node)
                } else {
                    None
                }
            })
            .collect();
        out.sort_unstable();
        out.dedup();
        out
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

/// True when a PulseAudio server may be running (its socket exists, or a
/// server address is set): its routes cannot be checked, so no raw fallback.
fn pulse_present() -> bool {
    std::env::var_os("PULSE_SERVER").is_some_and(|v| !v.is_empty())
        || std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .is_some_and(|d| d.join("pulse").join("native").exists())
}

/// How long `pw-dump` (or `pw-cli`) may take before the server counts as
/// not answering.
pub const TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1500);

/// What sound server this user runs.
#[derive(Clone, Debug, PartialEq)]
pub enum Server {
    /// No sound server at all: raw ALSA card devices are opened directly.
    None,
    /// A sound server is there but its graph could not be read (`pw-dump`
    /// missing, failed, timed out, unreadable or empty, or PulseAudio
    /// without PipeWire). Nothing is listed and nothing is measured.
    Unverifiable,
    /// The live PipeWire graph.
    Graph(PwGraph),
}

impl Server {
    /// The graph, if there is one.
    #[must_use]
    pub fn graph(self) -> Option<PwGraph> {
        match self {
            Self::Graph(g) => Some(g),
            _ => None,
        }
    }
}

/// Run `program args`, killing it at `limit`. Its stdout on success, else
/// `None` (not found, failed, or timed out).
#[must_use]
pub fn run_with_timeout(
    program: &str,
    args: &[&str],
    limit: std::time::Duration,
) -> Option<Vec<u8>> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    // Read on a helper thread so a large dump never fills the pipe and
    // stalls the child while we wait.
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        out.read_to_end(&mut buf).map(|_| buf)
    });
    let deadline = std::time::Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let buf = reader.join().ok()?.ok()?;
                return status.success().then_some(buf);
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// The sound server as seen through `program args` (normally `pw-dump`),
/// given whether a PipeWire socket and a PulseAudio server exist.
#[must_use]
pub fn detect_with(
    pw_socket: bool,
    pulse: bool,
    program: &str,
    args: &[&str],
    limit: std::time::Duration,
) -> Server {
    if !pw_socket {
        return if pulse {
            Server::Unverifiable
        } else {
            Server::None
        };
    }
    let Some(out) = run_with_timeout(program, args, limit) else {
        return Server::Unverifiable;
    };
    match parse_dump(&String::from_utf8_lossy(&out)) {
        Ok(g) if !g.nodes.is_empty() => Server::Graph(g),
        _ => Server::Unverifiable,
    }
}

/// The live sound server. Raw ALSA is used only for [`Server::None`].
#[must_use]
pub fn detect() -> Server {
    if !cfg!(target_os = "linux") {
        return Server::None;
    }
    detect_with(
        socket_present(),
        pulse_present(),
        "pw-dump",
        &["--no-colors"],
        TOOL_TIMEOUT,
    )
}

/// Where the route guard reads the graph and resets our stream volumes.
/// The live server in the app; a fake in tests.
pub trait GraphSource: Send + Sync {
    /// One snapshot of the sound server.
    fn snapshot(&self) -> Server;
    /// Set one of our own streams to 100 % and unmuted (that stream only;
    /// nothing system-wide changes).
    fn set_unity(&self, node: &PwNode);
}

/// The live PipeWire server.
pub struct LivePipeWire;

impl GraphSource for LivePipeWire {
    fn snapshot(&self) -> Server {
        detect()
    }
    fn set_unity(&self, n: &PwNode) {
        let ch = vec!["1.0"; n.channel_volumes.len().max(1)].join(", ");
        let props = format!("{{ volume: 1.0, mute: false, channelVolumes: [ {ch} ] }}");
        let _ = run_with_timeout(
            "pw-cli",
            &["set-param", &n.id.to_string(), "Props", &props],
            TOOL_TIMEOUT,
        );
    }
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

/// Plain message when the sound server is there but cannot be read, so
/// nothing is listed or measured.
pub const CANNOT_VERIFY: &str = "Flatfield can't check where its sound goes right now, so it \
     won't measure. Press Try again; if it keeps happening, restart your computer's sound (or \
     log out and in).";

/// Plain message when our streams could not be confirmed straight and at
/// full volume within a few seconds of opening.
pub const CANNOT_CHECK: &str = "Flatfield couldn't check that your sound goes straight to the \
     speakers and from the microphone (the sound server didn't answer), so a measurement \
     could be wrong. Press Try again.";

/// Plain message when the route could not be read during or at the end of
/// a run (not the same as another app moving it).
pub const CHECK_FAILED: &str = "Flatfield couldn't check where its sound went during the \
     measurement, so the result was thrown away. Press Try again; if it keeps happening, \
     restart your computer's sound (or log out and in).";

/// Plain message when the route changed during a run.
pub const ROUTE_CHANGED: &str = "Another app moved Flatfield's sound during the measurement, \
     so the result was thrown away. Turn EasyEffects or other sound effects off, then press \
     Try again.";

/// Plain message when our stream's volume or mute changed during a run.
pub const VOLUME_CHANGED: &str = "Another app changed Flatfield's volume during the \
     measurement, so the result was thrown away. Leave the volume alone while it measures, \
     then press Try again.";

/// Plain message when a device is not a sound card Flatfield can open
/// directly (a system default, a mixer or another plugin).
pub const NOT_HARDWARE: &str = "Flatfield only measures straight to and from a sound card, \
     and this device isn't one. Pick another device on the Devices page.";

/// Check that each of `pid`'s streams links only, and directly, to its
/// expected hardware node. `expect` holds `(hardware node id, is_capture)`:
/// one capture stream and/or one playback stream (device access is
/// one-at-a-time, so this process never has more). Peers are compared by
/// node id: node names are not unique.
#[must_use]
pub fn check_route(g: &PwGraph, pid: u32, expect: &[(u64, bool)]) -> Route {
    for &(hw, input) in expect {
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
        let peers = g.peer_ids(stream);
        if peers.is_empty() {
            return Route::Pending;
        }
        if let Some(&bad) = peers.iter().find(|&&p| p != hw) {
            let name = g.node_by_id(bad).map_or("unknown", |n| n.name.as_str());
            return Route::Wrong(wrong_route(name, input));
        }
        match g.node_by_id(hw) {
            Some(n) if n.is_hardware() => {}
            Some(n) => return Route::Wrong(wrong_route(&n.name, input)),
            None => return Route::Wrong(CANNOT_CHECK.into()),
        }
    }
    Route::Direct
}

/// A stream's gain as `pw-dump` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gain {
    /// 100 %, unmuted, every channel at 100 %.
    Unity,
    /// Reported, and not unity.
    NotUnity,
    /// Volume, mute or channel volumes not reported: cannot be verified.
    Unknown,
}

/// Fail-safe: anything not reported is [`Gain::Unknown`], never unity.
#[must_use]
pub fn gain(n: &PwNode) -> Gain {
    match (n.volume, n.mute) {
        (Some(v), Some(m)) if !n.channel_volumes.is_empty() => {
            if v == 1.0 && !m && n.channel_volumes.iter().all(|&c| c == 1.0) {
                Gain::Unity
            } else {
                Gain::NotUnity
            }
        }
        _ => Gain::Unknown,
    }
}

/// How long [`verify_streams`] waits for our streams to show up linked and
/// at full volume.
pub const VERIFY_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Wait (up to [`VERIFY_WAIT`]) until this process's streams are linked,
/// then require each to link straight to its hardware node at 100 %
/// volume, unmuted. Refuses (with the plain message) if the route is wrong
/// or cannot be checked.
pub fn verify_streams(
    src: &dyn GraphSource,
    expect: &[(u64, bool)],
) -> std::result::Result<(), String> {
    let pid = std::process::id();
    let deadline = std::time::Instant::now() + VERIFY_WAIT;
    while std::time::Instant::now() < deadline {
        let Server::Graph(g) = src.snapshot() else {
            return Err(CANNOT_VERIFY.into());
        };
        match check_route(&g, pid, expect) {
            Route::Wrong(msg) => return Err(msg),
            Route::Pending => {}
            Route::Direct => {
                let mut all = true;
                for n in g.streams_of(pid) {
                    match gain(n) {
                        Gain::Unity => {}
                        Gain::NotUnity => {
                            src.set_unity(n);
                            all = false;
                        }
                        Gain::Unknown => all = false,
                    }
                }
                if all {
                    return Ok(());
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Err(CANNOT_CHECK.into())
}

/// One snapshot check during or after a run: the route must still be
/// direct and our streams still at 100 %, unmuted. A graph that cannot be
/// read is [`CHECK_FAILED`], not [`ROUTE_CHANGED`].
pub fn recheck_streams(
    src: &dyn GraphSource,
    expect: &[(u64, bool)],
) -> std::result::Result<(), String> {
    let Server::Graph(g) = src.snapshot() else {
        return Err(CHECK_FAILED.into());
    };
    let pid = std::process::id();
    if check_route(&g, pid, expect) != Route::Direct {
        return Err(ROUTE_CHANGED.into());
    }
    if g.streams_of(pid).any(|n| gain(n) != Gain::Unity) {
        return Err(VOLUME_CHANGED.into());
    }
    Ok(())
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
        assert_eq!(g.clock_rate, Some(48_000));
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
            rate: None,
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

    /// The id of the one hardware node named `name`.
    fn hw(g: &PwGraph, name: &str) -> u64 {
        g.hardware_node(name).expect(name).id
    }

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
        assert_eq!(check_route(&g, out, &[(hw(&g, SPK), false)]), Route::Direct);
        assert_eq!(check_route(&g, inp, &[(hw(&g, MIC), true)]), Route::Direct);
        // Expecting a different node than the one linked is refused.
        assert!(matches!(
            check_route(
                &g,
                inp,
                &[(hw(&g, "alsa_input.pci-0000_00_1f.3.analog-stereo"), true)]
            ),
            Route::Wrong(_)
        ));
        // No stream of ours: not verified (never passes by default).
        assert_eq!(check_route(&g, 1, &[(hw(&g, SPK), false)]), Route::Pending);
    }

    /// Live snapshot with the playback moved onto easyeffects_sink and the
    /// capture on easyeffects_source: both sides refuse, in plain words.
    #[test]
    fn recorded_easyeffects_route_refuses() {
        let g = parse_dump(include_str!("../tests/fixtures/pw-dump-streams-ee.json")).unwrap();
        let out = pid_of(&g, "Stream/Output/Audio");
        let inp = pid_of(&g, "Stream/Input/Audio");
        let Route::Wrong(m) = check_route(&g, out, &[(hw(&g, SPK), false)]) else {
            panic!("playback through EasyEffects must refuse");
        };
        assert_eq!(
            m,
            "Your sound goes through EasyEffects right now, so a measurement would be wrong. \
             Turn EasyEffects off, then press Try again."
        );
        let Route::Wrong(m) = check_route(&g, inp, &[(hw(&g, MIC), true)]) else {
            panic!("capture through EasyEffects must refuse");
        };
        assert!(
            m.starts_with("Your microphone goes through EasyEffects"),
            "{m}"
        );
        // Even if the effects node itself were asked for, it is not hardware.
        let ee = g.node("easyeffects_source").unwrap().id;
        assert!(matches!(
            check_route(&g, inp, &[(ee, true)]),
            Route::Wrong(_)
        ));
    }

    #[test]
    fn native_rate_never_resamples() {
        let g = parse_dump(DUMP).unwrap();
        let spk = g.hardware_node(SPK).unwrap();
        assert_eq!(native_rate(&g, spk, 48_000), Some(48_000));
        assert_eq!(native_rate(&g, spk, 44_100), Some(48_000));
    }

    /// Item 8: no `clock.rate` in the settings metadata: the rate is never
    /// assumed. A suspended hardware node (no running format) gives no rate,
    /// so the run is refused; a running one gives its own rate.
    #[test]
    fn missing_clock_rate_is_never_assumed() {
        let mut all: Vec<Value> = serde_json::from_str(DUMP).unwrap();
        for o in &mut all {
            if let Some(m) = o.get_mut("metadata").and_then(Value::as_array_mut) {
                m.retain(|e| !e["key"].as_str().unwrap_or("").starts_with("clock."));
            }
        }
        let text = serde_json::to_string(&all).unwrap();
        let g = parse_dump(&text).unwrap();
        assert_eq!(g.clock_rate, None);
        let spk = g.hardware_node(SPK).unwrap();
        assert_eq!(native_rate(&g, spk, 48_000), None);
        assert_eq!(native_rate(&g, spk, 44_100), None);
        // The node's running format names its real rate: 44.1 kHz requests
        // are refused by the rate check, never resampled.
        for o in &mut all {
            if o["info"]["props"]["node.name"] == SPK {
                o["info"]["params"]["Format"] = serde_json::json!([{ "rate": 44_100 }]);
            }
        }
        let g = parse_dump(&serde_json::to_string(&all).unwrap()).unwrap();
        let spk = g.hardware_node(SPK).unwrap();
        assert_eq!(native_rate(&g, spk, 48_000), Some(44_100));
        assert_eq!(native_rate(&g, spk, 44_100), Some(44_100));
    }

    /// Item 5: node names are not unique. A virtual node carrying the
    /// hardware sink's exact name, listed before or after the real one, is
    /// never taken for it: links are compared by node id.
    #[test]
    fn duplicate_node_name_is_never_trusted() {
        let base = parse_dump(include_str!(
            "../tests/fixtures/pw-dump-streams-direct.json"
        ))
        .unwrap();
        let out = pid_of(&base, "Stream/Output/Audio");
        let real = hw(&base, SPK);
        let stream = base
            .nodes
            .iter()
            .find(|n| n.media_class == "Stream/Output/Audio")
            .unwrap()
            .id;
        let fake = PwNode {
            id: 5000,
            name: SPK.into(),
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
            rate: None,
        };
        for first in [true, false] {
            let mut g = base.clone();
            if first {
                g.nodes.insert(0, fake.clone());
            } else {
                g.nodes.push(fake.clone());
            }
            // The id resolved at open is the real hardware sink's.
            assert_eq!(hw(&g, SPK), real, "first={first}");
            // Linked to the real sink: direct.
            assert_eq!(
                check_route(&g, out, &[(real, false)]),
                Route::Direct,
                "first={first}"
            );
            // Linked to the same-named virtual node instead: refused.
            for l in &mut g.links {
                if l.output_node == stream {
                    l.input_node = 5000;
                }
            }
            assert!(
                matches!(check_route(&g, out, &[(real, false)]), Route::Wrong(_)),
                "first={first}"
            );
        }
    }

    /// Item 6: a stream whose volume, mute or channel volumes are not
    /// reported is never taken to be at full volume.
    #[test]
    fn missing_props_are_not_unity() {
        let g = parse_dump(include_str!(
            "../tests/fixtures/pw-dump-streams-direct.json"
        ))
        .unwrap();
        let n = g
            .nodes
            .iter()
            .find(|n| n.media_class == "Stream/Output/Audio")
            .unwrap()
            .clone();
        assert_eq!(gain(&n), Gain::Unity);
        let mut m = n.clone();
        m.volume = None;
        assert_eq!(gain(&m), Gain::Unknown);
        let mut m = n.clone();
        m.mute = None;
        assert_eq!(gain(&m), Gain::Unknown);
        let mut m = n.clone();
        m.channel_volumes.clear();
        assert_eq!(gain(&m), Gain::Unknown);
        let mut m = n.clone();
        m.mute = Some(true);
        assert_eq!(gain(&m), Gain::NotUnity);
        let mut m = n;
        m.channel_volumes[1] = 0.5;
        assert_eq!(gain(&m), Gain::NotUnity);
    }

    /// Item 1/3: a sound server that is there but cannot be read is never
    /// "no sound server" (which would list raw ALSA devices), and a hung
    /// `pw-dump` is killed at the time limit.
    #[test]
    fn unreadable_server_is_not_no_server() {
        let t = std::time::Duration::from_millis(1500);
        assert_eq!(detect_with(false, false, "true", &[], t), Server::None);
        // PulseAudio without PipeWire: routes cannot be checked.
        assert_eq!(
            detect_with(false, true, "true", &[], t),
            Server::Unverifiable
        );
        // pw-dump missing, failing, or printing nothing / an empty graph.
        for (prog, args) in [
            ("flatfield-no-such-pw-dump", &[][..]),
            ("false", &[][..]),
            ("true", &[][..]),
            ("echo", &["[]"][..]),
            ("echo", &["not json"][..]),
        ] {
            assert_eq!(
                detect_with(true, false, prog, args, t),
                Server::Unverifiable,
                "{prog} {args:?}"
            );
        }
    }

    #[test]
    fn hung_pw_dump_times_out() {
        let t0 = std::time::Instant::now();
        let got = detect_with(
            true,
            false,
            "sleep",
            &["10"],
            std::time::Duration::from_millis(1500),
        );
        let took = t0.elapsed();
        assert_eq!(got, Server::Unverifiable);
        assert!(took < std::time::Duration::from_secs(3), "{took:?}");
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
            rate: None,
        };
        let g = PwGraph {
            nodes: vec![n],
            clock_rate: Some(48_000),
            ..PwGraph::default()
        };
        assert_eq!(
            g.devices()[0].plain_name(false),
            "HDMI / DisplayPort output 3"
        );
    }
}
