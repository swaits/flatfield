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
    pub soft_volumes: Vec<f64>,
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
    /// Per hardware node id: its card's active profile and the active
    /// route (port) behind that node, e.g. "profile 1 output:analog-stereo;
    /// route 2 analog-output-speaker". Plugging in headphones switches the
    /// route; a run must not continue across that.
    pub card_routes: Vec<(u64, String)>,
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
    let mut forced_rate = None;
    let mut clients: Vec<(u64, u32)> = Vec::new();
    // Node id -> (card device id, card.profile.device); card id -> params.
    let mut node_cards: Vec<(u64, u64, Option<u64>)> = Vec::new();
    let mut cards: std::collections::HashMap<u64, &Value> = std::collections::HashMap::new();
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
                if let Some(dev) = s(p, "device.id").and_then(|d| d.parse().ok()) {
                    let pd = s(p, "card.profile.device").and_then(|d| d.parse().ok());
                    node_cards.push((id, dev, pd));
                }
                let mut node = PwNode {
                    id,
                    name,
                    media_class: s(p, "media.class").unwrap_or_default(),
                    device_api: s(p, "device.api"),
                    factory: s(p, "factory.name"),
                    is_virtual: s(p, "node.virtual").as_deref() == Some("true"),
                    card_name: s(p, "api.alsa.card.name").or_else(|| s(p, "alsa.card_name")),
                    alsa_path: s(p, "api.alsa.path"),
                    // A stream's own channel count is in its running
                    // format (ALSA-plugin streams carry no audio.channels); an
                    // idle node's is in its channel volumes (set below).
                    channels: s(p, "audio.channels")
                        .and_then(|c| c.parse().ok())
                        .or_else(|| {
                            info["params"]["Format"]
                                .as_array()
                                .and_then(|f| f.first())
                                .and_then(|f| f.get("channels"))
                                .and_then(Value::as_u64)
                                .and_then(|c| u16::try_from(c).ok())
                                .filter(|&c| c > 0)
                        })
                        .unwrap_or(0),
                    pid: s(p, "application.process.id").and_then(|c| c.parse().ok()),
                    client_id: s(p, "client.id").and_then(|c| c.parse().ok()),
                    volume: None,
                    mute: None,
                    channel_volumes: Vec::new(),
                    soft_volumes: Vec::new(),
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
                            node.mute = Some(m || node.mute == Some(true));
                        }
                        if pr["softMute"] == true {
                            node.mute = Some(true);
                        }
                        for (key, levels) in [
                            ("channelVolumes", &mut node.channel_volumes),
                            ("softVolumes", &mut node.soft_volumes),
                        ] {
                            if let Some(cv) = pr[key].as_array() {
                                *levels = cv.iter().filter_map(Value::as_f64).collect();
                            }
                        }
                    }
                }
                if node.channels == 0 {
                    node.channels = u16::try_from(node.channel_volumes.len())
                        .ok()
                        .filter(|&c| c > 0)
                        .unwrap_or(2);
                }
                g.nodes.push(node);
            }
            "PipeWire:Interface:Device" => {
                cards.insert(id, &o["info"]["params"]);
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
                        ("settings", "clock.force-rate") => {
                            forced_rate = parse_rate_list(val).first().copied().filter(|&r| r > 0);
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
    if let Some(rate) = forced_rate {
        g.clock_rate = Some(rate);
        g.allowed_rates.clear();
    }
    for (node, card, pd) in node_cards {
        let sig = cards.get(&card).map_or_else(
            || "card not reported".to_string(),
            |p| route_signature(p, pd),
        );
        g.card_routes.push((node, sig));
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

/// A card's active profile and the active route of its PCM device `pd`
/// (from the Device's `Profile` and `Route` params), as one string. A
/// route's volume and mute are left out: those are the person's to turn.
fn route_signature(params: &Value, pd: Option<u64>) -> String {
    let profile = params["Profile"]
        .as_array()
        .and_then(|a| a.first())
        .map_or_else(
            || "none".to_string(),
            |p| format!("{} {}", p["index"], p["name"].as_str().unwrap_or("")),
        );
    let route = params["Route"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["device"].as_u64() == pd)
        .map_or_else(
            || "none".to_string(),
            |r| format!("{} {}", r["index"], r["name"].as_str().unwrap_or("")),
        );
    format!("profile {profile}; route {route}")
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
    /// The active card route behind hardware node `id` (see
    /// [`Self::card_routes`]); `None` if the node names no card.
    #[must_use]
    pub fn card_route(&self, id: u64) -> Option<&str> {
        self.card_routes
            .iter()
            .find(|(n, _)| *n == id)
            .map(|(_, r)| r.as_str())
    }

    /// The card routes behind the hardware nodes of `expect`, to compare
    /// at every recheck.
    #[must_use]
    pub fn card_routes_of(&self, expect: &[(u64, bool)]) -> CardRoutes {
        CardRoutes(
            expect
                .iter()
                .map(|(id, _)| (*id, self.card_route(*id).map(str::to_string)))
                .collect(),
            expect
                .iter()
                .filter(|&&(_, capture)| capture)
                .filter_map(|&(id, _)| self.node_by_id(id).cloned())
                .collect(),
        )
    }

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
    /// CoreAudio or WASAPI: devices open directly by name, and there is no
    /// graph, so Flatfield never claims to have checked the route.
    Native,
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

#[cfg(target_os = "linux")]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

#[cfg(target_os = "linux")]
fn find_tool(path: &std::ffi::OsStr, tool: &str) -> Option<std::path::PathBuf> {
    std::env::split_paths(path)
        .map(|dir| dir.join(tool))
        .find(|candidate| is_executable(candidate))
}

#[cfg(target_os = "linux")]
fn missing_tool(present: impl Fn(&str) -> bool) -> Option<String> {
    for (tool, package) in [
        ("pw-dump", "pipewire (pipewire-bin on Debian)"),
        ("pw-cli", "pipewire (pipewire-bin on Debian)"),
        ("pw-top", "pipewire (pipewire-bin on Debian)"),
        ("stdbuf", "coreutils"),
    ] {
        if !present(tool) {
            return Some(format!(
                "Flatfield needs {tool} to check your sound. Install {package}, then press Try again."
            ));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn find_setpriv(path_var: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let fallback = std::path::Path::new("/usr/bin/setpriv");
    path_var
        .and_then(|path| find_tool(path, "setpriv"))
        .or_else(|| is_executable(fallback).then(|| fallback.to_path_buf()))
}

#[cfg(target_os = "linux")]
fn setpriv_path() -> Option<&'static std::path::Path> {
    static PATH: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let found = find_setpriv(std::env::var_os("PATH").as_deref());
        if found.is_none() {
            eprintln!(
                "flatfield-audio: `setpriv` not found; helper processes will not set PR_SET_PDEATHSIG"
            );
        }
        found
    })
    .as_deref()
}

/// Build a [`std::process::Command`] for `program` whose child the kernel
/// SIGKILLs when Flatfield dies, however it dies. Every helper we start goes
/// through this: after a SIGKILL nothing is dropped, and on 2026-12-03 a
/// heartbeat `pw-cli` left behind that way spun at 92 % CPU for 2 h 46 min.
///
/// On Linux we wrap `program` in util-linux `setpriv --pdeathsig KILL --`
/// instead of a fork-time hook so `std` keeps using `posix_spawn` rather
/// than `fork` (avoiding copy-on-write page faults during live audio).
/// `setpriv` sets `PR_SET_PDEATHSIG` and execs `program` in place, so the
/// child keeps the same PID and the setting survives exec. If `setpriv` is
/// missing, `program` is spawned directly (logged once).
///
/// The kernel acts when the **thread** that spawned the child ends, so spawn
/// from a thread that lives as long as the child is needed.
fn helper_command_with(setpriv: Option<&std::path::Path>, program: &str) -> std::process::Command {
    if let Some(setpriv) = setpriv {
        let mut cmd = std::process::Command::new(setpriv);
        cmd.args(["--pdeathsig", "KILL", "--", program]);
        cmd
    } else {
        std::process::Command::new(program)
    }
}

fn helper_command(program: &str) -> std::process::Command {
    #[cfg(target_os = "linux")]
    let setpriv = setpriv_path();
    #[cfg(not(target_os = "linux"))]
    let setpriv: Option<&std::path::Path> = None;
    helper_command_with(setpriv, program)
}

/// Build the command for one idle heartbeat `pw-cli` client.
fn heartbeat_command() -> std::process::Command {
    use std::process::Stdio;
    let mut cmd = helper_command("pw-cli");
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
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
    use std::process::Stdio;
    let mut child = helper_command(program)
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
        return Server::Native;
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
    /// A system prerequisite that prevents this server from being checked.
    fn startup_problem(&self, _server: &Server) -> Option<String> {
        None
    }
    /// Set one of our own streams to 100 % and unmuted (that stream only;
    /// nothing system-wide changes).
    fn set_unity(&self, node: &PwNode);
    /// Watch for changes to `pid`'s streams and the `hw` nodes while a
    /// run plays, or `None` if this source cannot (the route watcher then
    /// polls [`Self::snapshot`]).
    fn monitor(&self, _pid: u32, _hw: &[u64]) -> Option<GraphMonitor> {
        None
    }
    /// Watch the sound server's own dropout (xrun) counters while a sweep
    /// plays, or `None` if this source cannot.
    fn xruns(&self) -> Option<XrunWatch> {
        None
    }
}

/// The live PipeWire server.
pub struct LivePipeWire;

impl GraphSource for LivePipeWire {
    fn snapshot(&self) -> Server {
        detect()
    }
    #[cfg(target_os = "linux")]
    fn startup_problem(&self, server: &Server) -> Option<String> {
        if !matches!(server, Server::Graph(_) | Server::Unverifiable) {
            return None;
        }
        if !socket_present() && pulse_present() {
            return Some("Your sound is using PulseAudio. Install PipeWire with WirePlumber, log out and back in, then press Try again.".into());
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(problem) = missing_tool(|tool| find_tool(&path, tool).is_some()) {
            return Some(problem);
        }
        // No answer in time (a busy computer) is not an old version: go on.
        let old = run_with_timeout("pw-top", &["--help"], TOOL_TIMEOUT)
            .is_some_and(|help| !String::from_utf8_lossy(&help).contains("--batch-mode"));
        if old {
            return Some("Flatfield needs a newer pw-top with batch mode (-b). Update PipeWire and its tools, then press Try again.".into());
        }
        None
    }
    fn set_unity(&self, n: &PwNode) {
        // One 1.0 per channel: the reported list if there is one, else the
        // stream's channel count (a fresh stream reports an empty list).
        let count = if n.channel_volumes.is_empty() {
            usize::from(n.channels.max(1))
        } else {
            n.channel_volumes.len()
        };
        let ch = vec!["1.0"; count].join(", ");
        let props = format!("{{ volume: 1.0, mute: false, channelVolumes: [ {ch} ] }}");
        let _ = run_with_timeout(
            "pw-cli",
            &["set-param", &n.id.to_string(), "Props", &props],
            TOOL_TIMEOUT,
        );
    }
    fn monitor(&self, pid: u32, hw: &[u64]) -> Option<GraphMonitor> {
        Some(GraphMonitor::spawn(pid, hw))
    }
    fn xruns(&self) -> Option<XrunWatch> {
        Some(XrunWatch::spawn())
    }
}

/// The sound server's own dropout counters (pw-top's ERR column: a node
/// that missed its deadline in a cycle), read from one `pw-top -b` per
/// sweep. A dropout on our stream or the chosen hardware node during a
/// sweep corrupts it, and our own stream callbacks never see one that
/// happens inside the server (measured 2026-12-01 under load ~10: 5 on our
/// stream, 1 on the speakers, none seen by our underrun counter).
pub struct XrunWatch {
    state: std::sync::Arc<std::sync::Mutex<XrunState>>,
    child: Option<std::process::Child>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct XrunState {
    /// Each node's last reported count and when it was read.
    last: std::collections::HashMap<u64, (u64, std::time::Instant)>,
    /// Counts when watching began, per watched node.
    base: std::collections::HashMap<u64, u64>,
    /// The first rise seen: (node, from, to).
    rise: Option<(u64, u64, u64)>,
    ended: Option<String>,
}

impl XrunState {
    /// One `pw-top -b` line.
    fn line(&mut self, l: &str, at: std::time::Instant) {
        let f: Vec<&str> = l.split_whitespace().collect();
        let (Some(id), Some(err)) = (
            f.get(1).and_then(|v| v.parse::<u64>().ok()),
            f.get(8).and_then(|v| v.parse::<u64>().ok()),
        ) else {
            return;
        };
        self.last.insert(id, (err, at));
        if let Some(&b) = self.base.get(&id)
            && err > b
            && self.rise.is_none()
        {
            self.rise = Some((id, b, err));
        }
    }
}

/// How long [`XrunWatch::finish`] waits for the counters read after a
/// sweep (pw-top prints once a second).
const XRUN_FINISH: std::time::Duration = std::time::Duration::from_millis(2500);

impl XrunWatch {
    /// Start `stdbuf -oL pw-top -b` (line-buffered, so each table arrives
    /// as printed). One that cannot start reports itself ended. `pw-top` is
    /// killed if the calling thread ends, so call from a thread that
    /// outlives the watch.
    #[must_use]
    pub fn spawn() -> Self {
        use std::process::Stdio;
        let child = helper_command("stdbuf")
            .args(["-oL", "pw-top", "-b"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match child {
            Ok(mut c) => match c.stdout.take() {
                Some(out) => {
                    let mut w = Self::from_reader(out);
                    w.child = Some(c);
                    w
                }
                None => {
                    let _ = c.kill();
                    let _ = c.wait();
                    Self::ended("pw-top gave no output")
                }
            },
            Err(e) => Self::ended(&format!("pw-top did not start: {e}")),
        }
    }

    /// A watch reading `pw-top -b` output from `r`.
    pub fn from_reader(r: impl std::io::Read + Send + 'static) -> Self {
        use std::io::BufRead;
        let state = std::sync::Arc::new(std::sync::Mutex::new(XrunState::default()));
        let st = state.clone();
        let thread = std::thread::Builder::new()
            .name("flatfield-pw-xruns".into())
            .spawn(move || {
                for l in std::io::BufReader::new(r).lines() {
                    let Ok(l) = l else { break };
                    let Ok(mut s) = st.lock() else { return };
                    s.line(&l, std::time::Instant::now());
                }
                if let Ok(mut s) = st.lock() {
                    s.ended = Some("pw-top exited".into());
                }
            });
        match thread {
            Ok(t) => Self {
                state,
                child: None,
                thread: Some(t),
            },
            Err(e) => Self::ended(&format!("xrun thread did not start: {e}")),
        }
    }

    /// A watch that has already ended with `why`.
    #[must_use]
    pub fn ended(why: &str) -> Self {
        let st = XrunState {
            ended: Some(why.into()),
            ..XrunState::default()
        };
        Self {
            state: std::sync::Arc::new(std::sync::Mutex::new(st)),
            child: None,
            thread: None,
        }
    }

    /// Begin counting dropouts on `ids` from their last reported counts (a
    /// node not reported yet, such as a fresh stream, starts at 0).
    pub fn watch(&self, ids: &[u64]) {
        if let Ok(mut s) = self.state.lock() {
            for id in ids {
                let b = s.last.get(id).map_or(0, |v| v.0);
                s.base.insert(*id, b);
            }
        }
    }

    /// `Some(why)` once a watched node's count rose, or the watch ended
    /// (a sweep it cannot vouch for).
    #[must_use]
    pub fn spoiled(&self) -> Option<String> {
        let Ok(s) = self.state.lock() else {
            return Some("xrun watch failed".into());
        };
        if let Some((id, a, b)) = s.rise {
            return Some(format!(
                "sound server dropout on node {id} ({a} -> {b} xruns)"
            ));
        }
        s.ended
            .as_ref()
            .map(|e| format!("cannot watch for dropouts: {e}"))
    }

    /// Require one usable table before the measurement plays anything.
    pub(crate) fn ready(&self) -> bool {
        let deadline = std::time::Instant::now() + XRUN_FINISH;
        loop {
            let Ok(state) = self.state.lock() else {
                return false;
            };
            if state.ended.is_some() || std::time::Instant::now() >= deadline {
                return false;
            }
            if !state.last.is_empty() {
                return true;
            }
            drop(state);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// After a sweep: wait until every watched node has been reported
    /// again (pw-top's next table), then judge. A dropout in the sweep's
    /// last second is seen only then.
    #[must_use]
    pub fn finish(&self) -> Option<String> {
        let t = std::time::Instant::now();
        loop {
            let done = match self.state.lock() {
                Ok(s) => {
                    s.rise.is_some()
                        || s.ended.is_some()
                        || s.base
                            .keys()
                            .all(|id| s.last.get(id).is_some_and(|v| v.1 > t))
                }
                Err(_) => true,
            };
            if done {
                return self.spoiled();
            }
            if t.elapsed() > XRUN_FINISH {
                return Some("cannot watch for dropouts: no xrun counts after the sweep".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

impl Drop for XrunWatch {
    fn drop(&mut self) {
        // Our own child, by handle; its pipe then closes and the reader
        // thread ends.
        if let Some(c) = &mut self.child {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// What a [`GraphMonitor`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// The first list `pw-dump --monitor` printed has been read. On
    /// PipeWire 1.6.9 that list is the whole initial graph (measured: 111
    /// objects in one list, then one list per change), but pw-dump offers
    /// no "initial dump complete" marker, so the route watcher does not
    /// trust this alone: it judges only after the echo of a heartbeat
    /// client started after `Ready` (see [`GraphMonitor::ping`]); the
    /// server announces objects in order, so every object that existed
    /// before that client has been printed by then.
    Ready,
    /// A client of process `pid` appeared or changed (the echo of a
    /// [`GraphMonitor::ping`]; other apps' clients are reported too and
    /// ignored by the watcher).
    Echo(u32),
    /// Something that could change our route or volume changed: our own
    /// streams, a link touching them, a node we do not know, or a hardware
    /// node's properties. Recheck now.
    Relevant,
    /// The monitor stopped or printed something unreadable (the reason):
    /// the run is no longer watched.
    Ended(String),
}

/// One `pw-dump --monitor` connection, kept open for a whole run. It costs
/// the sound server nothing while the graph is still; each change arrives
/// at once. (Polling a full `pw-dump` every few seconds instead made the
/// server miss deadlines and drop audio under load: the pulsing heard
/// during the level step.) It only says *that* something relevant changed;
/// the route guard then reads one full snapshot and decides from that, so
/// a wrong guess here costs one snapshot, never a missed change.
pub struct GraphMonitor {
    rx: std::sync::mpsc::Receiver<Change>,
    child: Option<std::process::Child>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Starts one heartbeat client and returns its process id; `None` for
    /// monitors fed by hand.
    pinger: Option<Pinger>,
}

/// Starts a heartbeat client (see [`GraphMonitor::ping`]).
pub type Pinger = Box<dyn FnMut() -> std::result::Result<u32, String> + Send>;

/// Heartbeat clients started by a live pinger; killed and reaped, by
/// handle, when the monitor drops.
struct PwCliKids(Vec<std::process::Child>);

impl Drop for PwCliKids {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// A live pinger: an idle interactive `pw-cli` (it connects and waits on
/// its input; it changes nothing). Its client appears in the monitor
/// within milliseconds. It stays connected until the next ping ends it (at
/// most one runs): a `pw-cli info 0` that exits at once was sometimes gone
/// before the monitor read its properties, under load, and its echo never
/// came. The client is also killed if the thread that pinged ends, so keep
/// pinging from the thread that watches the monitor.
pub fn live_pinger() -> Pinger {
    let mut kids = PwCliKids(Vec::new());
    Box::new(move || {
        // The previous heartbeat client has done its job: end it, by
        // handle (closing its input alone did not always end it).
        for mut c in kids.0.drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
        let c = heartbeat_command()
            .spawn()
            .map_err(|e| format!("heartbeat pw-cli did not start: {e}"))?;
        let id = c.id();
        kids.0.push(c);
        Ok(id)
    })
}

impl GraphMonitor {
    /// Start `pw-dump --monitor` watching `pid`'s streams and the `hw`
    /// nodes. A monitor that cannot start reports [`Change::Ended`].
    /// `pw-dump` is killed if the calling thread ends, so call from a thread
    /// that outlives the monitor.
    #[must_use]
    pub fn spawn(pid: u32, hw: &[u64]) -> Self {
        use std::process::Stdio;
        let child = helper_command("pw-dump")
            .args(["--monitor", "--no-colors"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        match child {
            Ok(mut c) => match c.stdout.take() {
                Some(out) => {
                    let mut m = Self::from_reader(out, pid, hw);
                    m.child = Some(c);
                    m.pinger = Some(live_pinger());
                    m
                }
                None => {
                    let _ = c.kill();
                    let _ = c.wait();
                    Self::ended("pw-dump --monitor gave no output")
                }
            },
            Err(e) => Self::ended(&format!("pw-dump --monitor did not start: {e}")),
        }
    }

    /// A monitor reading `pw-dump --monitor` output from `r`.
    pub fn from_reader(r: impl std::io::Read + Send + 'static, pid: u32, hw: &[u64]) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let hw = hw.to_vec();
        let thread = std::thread::Builder::new()
            .name("flatfield-pw-monitor".into())
            .spawn(move || {
                let mut seen = Seen::new(pid, hw);
                let r = std::io::BufReader::new(r);
                let mut first = true;
                for v in serde_json::Deserializer::from_reader(r).into_iter::<Value>() {
                    let msg = match v {
                        Ok(Value::Array(objs)) => {
                            let relevant = seen.apply(&objs);
                            for p in std::mem::take(&mut seen.echoes) {
                                if tx.send(Change::Echo(p)).is_err() {
                                    return;
                                }
                            }
                            if std::mem::take(&mut first) {
                                Some(Change::Ready)
                            } else {
                                relevant.then_some(Change::Relevant)
                            }
                        }
                        Ok(_) => Some(Change::Ended("pw-dump --monitor printed a non-list".into())),
                        Err(e) => Some(Change::Ended(format!("pw-dump --monitor unreadable: {e}"))),
                    };
                    let end = matches!(msg, Some(Change::Ended(_)));
                    if let Some(m) = msg
                        && tx.send(m).is_err()
                    {
                        return;
                    }
                    if end {
                        return;
                    }
                }
                let _ = tx.send(Change::Ended("pw-dump --monitor exited".into()));
            });
        let thread = match thread {
            Ok(t) => Some(t),
            Err(e) => return Self::ended(&format!("monitor thread did not start: {e}")),
        };
        Self {
            rx,
            child: None,
            thread,
            pinger: None,
        }
    }

    /// A monitor that has already ended with `why`.
    #[must_use]
    pub fn ended(why: &str) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = tx.send(Change::Ended(why.into()));
        Self::from_channel(rx)
    }

    /// A monitor fed by hand (tests and fakes).
    #[must_use]
    pub fn from_channel(rx: std::sync::mpsc::Receiver<Change>) -> Self {
        Self {
            rx,
            child: None,
            thread: None,
            pinger: None,
        }
    }

    /// This monitor with `pinger` for its heartbeat (tests).
    #[must_use]
    pub fn with_pinger(mut self, pinger: Pinger) -> Self {
        self.pinger = Some(pinger);
        self
    }

    /// Heartbeat: start one short-lived client whose appearance the monitor
    /// must report as [`Change::Echo`] of the returned process id. Proves
    /// the monitor still delivers without any full graph read and without
    /// touching any volume. `Ok(None)` for monitors fed by hand without a
    /// pinger.
    pub fn ping(&mut self) -> std::result::Result<Option<u32>, String> {
        self.pinger.as_mut().map(|p| p()).transpose()
    }

    /// The next change, waiting up to `limit`; `None` if nothing changed.
    /// A monitor that stopped reports [`Change::Ended`].
    #[must_use]
    pub fn next(&self, limit: std::time::Duration) -> Option<Change> {
        use std::sync::mpsc::RecvTimeoutError;
        match self.rx.recv_timeout(limit) {
            Ok(c) => Some(c),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Change::Ended("monitor stopped".into())),
        }
    }
}

impl Drop for GraphMonitor {
    fn drop(&mut self) {
        // Our own child, by handle; its pipe then closes and the reader
        // thread ends.
        if let Some(c) = &mut self.child {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The active card route behind each chosen hardware node at run start
/// (see [`PwGraph::card_routes_of`]).
///
/// The second list holds each chosen microphone's level at that moment (see
/// [`source_level`]), so a volume that moves during a run is told from one that
/// was already low.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CardRoutes(pub Vec<(u64, Option<String>)>, pub Vec<PwNode>);

/// A card's profile and routes without their volumes, to tell a port or
/// profile switch from the person turning the volume.
fn card_layout(params: &Value) -> Option<String> {
    let strip = |k: &str| -> Option<Vec<String>> {
        let a = params.get(k)?.as_array()?;
        Some(
            a.iter()
                .map(|r| {
                    format!(
                        "{} {} {} {}",
                        r["index"],
                        r["device"],
                        r["direction"],
                        r["name"].as_str().unwrap_or("")
                    )
                })
                .collect(),
        )
    };
    let (p, r) = (strip("Profile"), strip("Route"));
    (p.is_some() || r.is_some()).then(|| format!("{p:?} {r:?}"))
}

/// What the monitor has seen so far, to tell a change that could matter
/// from one that cannot.
struct Seen {
    pid: u32,
    hw: Vec<u64>,
    microphones: std::collections::HashSet<u64>,
    /// Ids that matter when they change or go: our streams, our links and
    /// the hardware nodes.
    watched: std::collections::HashSet<u64>,
    /// Ids known not to matter (other apps' nodes and links, clients,
    /// modules and the like).
    ignored: std::collections::HashSet<u64>,
    /// Clients of this process (a node may name its client, not its pid).
    our_clients: std::collections::HashSet<u64>,
    /// This process's own nodes (our streams).
    ours: std::collections::HashSet<u64>,
    /// Cards (Device ids) behind the hardware nodes.
    hw_cards: std::collections::HashSet<u64>,
    /// Each card's last profile and routes, volumes left out.
    layouts: std::collections::HashMap<u64, String>,
    /// Process ids of clients that appeared in the last list (heartbeat
    /// echoes).
    echoes: Vec<u32>,
}

impl Seen {
    fn new(pid: u32, hw: Vec<u64>) -> Self {
        Self {
            pid,
            microphones: Default::default(),
            watched: hw.iter().copied().collect(),
            hw,
            ignored: std::collections::HashSet::new(),
            our_clients: std::collections::HashSet::new(),
            ours: std::collections::HashSet::new(),
            hw_cards: std::collections::HashSet::new(),
            layouts: std::collections::HashMap::new(),
            echoes: Vec::new(),
        }
    }

    /// Record `objs` (one `pw-dump --monitor` list); true if any of them
    /// could change our route or volume.
    fn apply(&mut self, objs: &[Value]) -> bool {
        let mut relevant = false;
        for o in objs {
            relevant |= self.one(o);
        }
        relevant
    }

    fn one(&mut self, o: &Value) -> bool {
        let Some(id) = o.get("id").and_then(Value::as_u64) else {
            return true;
        };
        let info = o.get("info");
        if info.is_none_or(Value::is_null) {
            // Removed: matters unless we know it never did.
            self.ours.remove(&id);
            let watched = self.watched.remove(&id);
            let ignored = self.ignored.remove(&id);
            return watched || !ignored;
        }
        let info = &o["info"];
        let ty = o.get("type").and_then(Value::as_str);
        match ty {
            Some("PipeWire:Interface:Node") => {
                let p = &info["props"];
                let pid = s(p, "application.process.id").and_then(|c| c.parse::<u32>().ok());
                let client = s(p, "client.id").and_then(|c| c.parse::<u64>().ok());
                let ours =
                    pid == Some(self.pid) || client.is_some_and(|c| self.our_clients.contains(&c));
                if self.hw.contains(&id) {
                    if let Some(card) = s(p, "device.id").and_then(|c| c.parse::<u64>().ok()) {
                        self.hw_cards.insert(card);
                    }
                    // Later params-only events can omit the media class.
                    if p["media.class"]
                        .as_str()
                        .is_some_and(|c| c.starts_with("Audio/Source"))
                    {
                        self.microphones.insert(id);
                    }
                    return info["change-mask"].as_array().is_none_or(|m| {
                        m.iter().any(|v| {
                            v == "props" || (v == "params" && self.microphones.contains(&id))
                        })
                    });
                }
                if ours || self.ours.contains(&id) {
                    self.ours.insert(id);
                    self.watched.insert(id);
                    return true;
                }
                if pid.is_some() || client.is_some() {
                    self.ignored.insert(id);
                    return false;
                }
                // A node update without props names no owner: unless we
                // already know it is someone else's, it might be ours.
                !self.ignored.contains(&id)
            }
            Some("PipeWire:Interface:Link") => {
                let ends = [
                    info.get("output-node-id").and_then(Value::as_u64),
                    info.get("input-node-id").and_then(Value::as_u64),
                ];
                if ends
                    .iter()
                    .any(|e| e.is_some_and(|n| self.ours.contains(&n)))
                {
                    self.watched.insert(id);
                    return true;
                }
                if ends.iter().all(Option::is_some) {
                    // A link between nodes that are not ours. If one end
                    // later turns out ours, its own update says so.
                    self.ignored.insert(id);
                    return false;
                }
                self.watched.contains(&id) || !self.ignored.contains(&id)
            }
            Some("PipeWire:Interface:Client") => {
                let pid =
                    s(&info["props"], "application.process.id").and_then(|c| c.parse::<u32>().ok());
                if pid == Some(self.pid) {
                    self.our_clients.insert(id);
                }
                if let Some(p) = pid {
                    self.echoes.push(p);
                }
                self.ignored.insert(id);
                false
            }
            Some("PipeWire:Interface:Port") => {
                let node = s(&info["props"], "node.id").and_then(|c| c.parse::<u64>().ok());
                match node {
                    Some(n) if self.ours.contains(&n) => {
                        self.watched.insert(id);
                        true
                    }
                    Some(_) => {
                        self.ignored.insert(id);
                        false
                    }
                    None => self.watched.contains(&id) || !self.ignored.contains(&id),
                }
            }
            // A card's profile or port switching (headphones plugged in)
            // changes where the hardware node's sound goes without any
            // node or link change: that matters. Its volume (the person's
            // to turn) does not.
            Some("PipeWire:Interface:Device") => {
                let changed = match card_layout(&info["params"]) {
                    Some(l) => self
                        .layouts
                        .insert(id, l.clone())
                        .is_some_and(|old| old != l),
                    None => false,
                };
                let props = info["change-mask"]
                    .as_array()
                    .is_some_and(|m| m.iter().any(|v| v.as_str() == Some("props")));
                self.ignored.insert(id);
                self.hw_cards.contains(&id) && (changed || props)
            }
            // Defaults cannot move our pinned streams; any real move shows
            // up as a link or node change.
            Some(
                "PipeWire:Interface:Metadata"
                | "PipeWire:Interface:Module"
                | "PipeWire:Interface:Factory"
                | "PipeWire:Interface:Core"
                | "PipeWire:Interface:Profiler",
            ) => {
                self.ignored.insert(id);
                false
            }
            // Anything else: recheck.
            _ => !self.ignored.contains(&id),
        }
    }
}

/// Why the route guard refused, with the exact cause (shown as the
/// `Details:` line under the plain message, and matched by tests), so a
/// refusal always says which check failed.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// `pw-dump` failed, timed out or printed no readable graph.
    GraphUnreadable,
    /// No stream of ours of this kind is in the graph.
    StreamMissing { capture: bool },
    /// Our stream is in the graph but has no links yet.
    StreamUnlinked { capture: bool, stream: u64 },
    /// More than one stream of ours of one kind (never opened by us).
    ExtraStreams { capture: bool, count: usize },
    /// Our stream links to a node other than the chosen hardware node.
    WrongPeer {
        capture: bool,
        peer_id: u64,
        peer: String,
    },
    /// The chosen hardware node is no longer a hardware node.
    NotHardware {
        capture: bool,
        id: u64,
        name: String,
    },
    /// The chosen hardware node is not in the graph.
    HardwareGone { capture: bool, id: u64 },
    /// Our stream reports a volume, mute or channel volume other than 100 %
    /// unmuted, even after we set it.
    VolumeNotUnity {
        stream: u64,
        volume: Option<f64>,
        mute: Option<bool>,
        channels: Vec<f64>,
    },
    /// Our stream's volume, mute or per-channel volumes are not reported,
    /// even after we set them: full volume cannot be shown.
    VolumeUnknown {
        stream: u64,
        volume: Option<f64>,
        mute: Option<bool>,
        channels: Vec<f64>,
    },
    /// The card behind a chosen hardware node switched profile or port
    /// (e.g. headphones plugged in) since the run started.
    CardRouteChanged {
        id: u64,
        was: Option<String>,
        now: Option<String>,
    },
    /// The chosen microphone is muted in the person's sound settings.
    SourceMuted { id: u64 },
    /// The microphone gain or mute is missing.
    SourceUnknown { id: u64 },
    /// The chosen microphone's own volume is not at 100 % (`level` is the
    /// linear factor the server reports).
    SourceNotFull { id: u64, level: f64 },
    /// The microphone's mute or volume changed during a run (the inner cause
    /// says how).
    SourceChanged(Box<Refusal>),
    /// The graph could not be read during or at the end of a run.
    UnreadableDuringRun,
    /// The route changed during a run (the inner cause says how).
    RouteChanged(Box<Refusal>),
    /// Our volume changed during a run (the inner cause says how).
    VolumeChanged(Box<Refusal>),
}

impl Refusal {
    /// Still settling right after opening: wait and look again.
    fn is_pending(&self) -> bool {
        matches!(
            self,
            Self::StreamMissing { .. }
                | Self::StreamUnlinked { .. }
                | Self::VolumeNotUnity { .. }
                | Self::VolumeUnknown { .. }
        )
    }

    fn is_volume(&self) -> bool {
        matches!(
            self,
            Self::VolumeNotUnity { .. } | Self::VolumeUnknown { .. }
        )
    }

    /// The plain message for the person (what happened, what to do).
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::GraphUnreadable => CANNOT_VERIFY.into(),
            Self::StreamMissing { .. }
            | Self::StreamUnlinked { .. }
            | Self::ExtraStreams { .. }
            | Self::HardwareGone { .. } => CANNOT_CHECK.into(),
            Self::CardRouteChanged { .. } => ROUTE_CHANGED.into(),
            Self::WrongPeer { capture, peer, .. } => wrong_route(peer, *capture),
            Self::NotHardware { capture, name, .. } => wrong_route(name, *capture),
            Self::VolumeNotUnity { .. } | Self::VolumeUnknown { .. } => CANNOT_SET_VOLUME.into(),
            Self::SourceMuted { .. } => MIC_MUTED.into(),
            Self::SourceUnknown { .. } => "Flatfield couldn't check your microphone's volume. Press Try again.".into(),
            Self::SourceNotFull { level, .. } if *level > 1.0 => "Your microphone's volume is turned up above 100 %. Set it to 100 %, then press Try again.".into(),
            Self::SourceNotFull { .. } => MIC_TURNED_DOWN.into(),
            Self::SourceChanged(_) => MIC_CHANGED.into(),
            Self::UnreadableDuringRun => CHECK_FAILED.into(),
            Self::RouteChanged(_) => ROUTE_CHANGED.into(),
            Self::VolumeChanged(_) => VOLUME_CHANGED.into(),
        }
    }

    /// The plain message with a `Details:` line naming the exact cause.
    #[must_use]
    pub fn to_user_text(&self) -> String {
        format!("{}\nDetails: {self}", self.message())
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let side = |c: &bool| if *c { "capture" } else { "playback" };
        match self {
            Self::GraphUnreadable => f.write_str("sound server graph unreadable (pw-dump)"),
            Self::StreamMissing { capture } => {
                write!(f, "{} stream not in the graph", side(capture))
            }
            Self::StreamUnlinked { capture, stream } => {
                write!(f, "{} stream {stream} has no links", side(capture))
            }
            Self::ExtraStreams { capture, count } => {
                write!(f, "{count} {} streams of ours, expected 1", side(capture))
            }
            Self::WrongPeer {
                capture,
                peer_id,
                peer,
            } => write!(
                f,
                "{} stream linked to node {peer_id} ({peer})",
                side(capture)
            ),
            Self::NotHardware { capture, id, name } => write!(
                f,
                "{} target node {id} ({name}) is not a hardware node",
                side(capture)
            ),
            Self::HardwareGone { capture, id } => {
                write!(f, "{} target node {id} not in the graph", side(capture))
            }
            Self::VolumeNotUnity {
                stream,
                volume,
                mute,
                channels,
            } => write!(
                f,
                "stream {stream} not at 100 %: volume {volume:?}, mute {mute:?}, channel volumes {channels:?}"
            ),
            Self::VolumeUnknown {
                stream,
                volume,
                mute,
                channels,
            } => write!(
                f,
                "stream {stream} volume not reported: volume {volume:?}, mute {mute:?}, channel volumes {channels:?}"
            ),
            Self::CardRouteChanged { id, was, now } => write!(
                f,
                "card behind node {id} switched from {} to {}",
                was.as_deref().unwrap_or("no card"),
                now.as_deref().unwrap_or("no card")
            ),
            Self::SourceUnknown { id } => {
                write!(f, "microphone node {id} did not report its volume or mute")
            }
            Self::SourceMuted { id } => write!(f, "microphone node {id} is muted"),
            Self::SourceNotFull { id, level } => write!(
                f,
                "microphone node {id} is at {level:.3} of full volume (linear)"
            ),
            Self::SourceChanged(r) => write!(f, "microphone changed during the run: {r}"),
            Self::UnreadableDuringRun => {
                f.write_str("sound server graph unreadable during the run")
            }
            Self::RouteChanged(r) => write!(f, "route changed during the run: {r}"),
            Self::VolumeChanged(r) => write!(f, "volume changed during the run: {r}"),
        }
    }
}

/// How our open streams are routed, judged from one graph snapshot.
#[derive(Clone, Debug, PartialEq)]
pub enum Route {
    /// Every stream links only to its chosen hardware node.
    Direct,
    /// A stream (or its links) is not in the graph yet.
    Pending(Refusal),
    /// A stream links somewhere else, or cannot be judged.
    Wrong(Refusal),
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

/// Plain message when our streams could not be confirmed linked straight
/// to the chosen devices within a few seconds of opening.
pub const CANNOT_CHECK: &str = "Flatfield couldn't confirm that your sound goes straight to \
     the speakers and from the microphone, so a measurement could be wrong. Press Try again.";

/// Plain message when our streams' own volume could not be shown at 100 %,
/// unmuted, within a few seconds of opening.
pub const CANNOT_SET_VOLUME: &str = "Flatfield couldn't confirm that its own volume is at \
     100 %, so a measurement could be wrong. Press Try again.";

/// Plain message when the route could not be read during or at the end of
/// a run (not the same as another app moving it).
pub const CHECK_FAILED: &str = "Flatfield couldn't check where its sound went during the \
     measurement, so the result was thrown away. Press Try again; if it keeps happening, \
     restart your computer's sound (or log out and in).";

/// Plain message when the chosen microphone is muted. Flatfield never changes
/// the person's volume, so it says where to turn it up.
pub const MIC_MUTED: &str = "Your microphone is muted in your computer's sound settings, so it \
     can't hear the speakers. Unmute it, then press Try again. Flatfield never changes your \
     volume.";

/// Plain message when the microphone's volume is below full: its readings would \
/// not be the real loudness.
pub const MIC_TURNED_DOWN: &str = "Your microphone's volume is turned down in your computer's \
     sound settings, so the loudness it reads would be wrong. Turn it up to 100 %, then press \
     Try again. Flatfield never changes your volume.";

/// Plain message when the microphone was muted or turned down during a run.
pub const MIC_CHANGED: &str = "Your microphone's volume changed. Unmute it and leave its volume at 100 %, then press Try again.";

/// Plain message when the route changed during a run.
pub const ROUTE_CHANGED: &str = "Another app moved Flatfield's sound during the measurement, \
     so the result was thrown away. Turn EasyEffects or other sound effects off, then press \
     Try again.";

/// Plain message when a CoreAudio or WASAPI device left or changed rate.
pub const DEVICE_CHANGED: &str = "The speakers or microphone changed during the measurement, \
     so the result was thrown away. Check that both are still connected, then press Try again.";

/// Plain message when our stream's volume or mute changed during a run.
pub const VOLUME_CHANGED: &str = "Another app changed Flatfield's volume during the \
     measurement, so the result was thrown away. Leave the volume alone while it measures, \
     then press Try again.";

/// Plain message when the sound system's sample rate is not reported, so
/// the rate a stream would really run at is unknown (never assumed).
pub const RATE_UNKNOWN: &str = "Flatfield can't tell which sample rate your sound system \
     runs at right now, so it won't measure. Press Try again; if it keeps happening, restart \
     your computer's sound (or log out and in).";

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
    for &(hw, capture) in expect {
        let class = if capture {
            "Stream/Input/Audio"
        } else {
            "Stream/Output/Audio"
        };
        let ours: Vec<&PwNode> = g
            .streams_of(pid)
            .filter(|n| n.media_class == class)
            .collect();
        let Some(stream) = ours.first() else {
            return Route::Pending(Refusal::StreamMissing { capture });
        };
        if ours.len() > 1 {
            return Route::Wrong(Refusal::ExtraStreams {
                capture,
                count: ours.len(),
            });
        }
        let peers = g.peer_ids(stream);
        if peers.is_empty() {
            return Route::Pending(Refusal::StreamUnlinked {
                capture,
                stream: stream.id,
            });
        }
        if let Some(&bad) = peers.iter().find(|&&p| p != hw) {
            let peer = g.node_by_id(bad).map_or("unknown", |n| n.name.as_str());
            return Route::Wrong(Refusal::WrongPeer {
                capture,
                peer_id: bad,
                peer: peer.into(),
            });
        }
        match g.node_by_id(hw) {
            Some(n) if n.is_hardware() => {}
            Some(n) => {
                return Route::Wrong(Refusal::NotHardware {
                    capture,
                    id: hw,
                    name: n.name.clone(),
                });
            }
            None => return Route::Wrong(Refusal::HardwareGone { capture, id: hw }),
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
    /// Volume or mute not reported, or no per-channel volumes listed (a
    /// fresh ALSA-plugin stream reports `channelVolumes: []` until they are
    /// set): cannot be verified.
    Unknown,
}

/// Fail-safe: anything not reported is [`Gain::Unknown`], never unity.
#[must_use]
pub fn gain(n: &PwNode) -> Gain {
    let reported_off = n.volume.is_some_and(|v| v != 1.0)
        || n.mute == Some(true)
        || n.channel_volumes
            .iter()
            .chain(&n.soft_volumes)
            .any(|&c| c != 1.0);
    if reported_off {
        return Gain::NotUnity;
    }
    if n.volume.is_some() && n.mute.is_some() && !n.channel_volumes.is_empty() {
        Gain::Unity
    } else {
        Gain::Unknown
    }
}

/// A capture source's own volume, as the person's sound settings leave it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SourceGain {
    /// Unmuted and within half a dB of 100 %.
    Full,
    Muted,
    /// Reported below (or above) 100 %: the linear factor.
    NotFull(f64),
    /// The system did not report enough to verify the gain.
    Unknown,
}

/// A source at a factor within this many dB of 1 counts as full.
const SOURCE_FULL_TOLERANCE_DB: f64 = 0.5;

/// PipeWire can mirror the hardware setting in software. Take the lower
/// channel reading once, then apply the independent node volume.
#[must_use]
pub fn source_level(n: &PwNode) -> Option<f64> {
    let channels = n.channel_volumes.iter().chain(&n.soft_volumes);
    match channels.copied().reduce(f64::min) {
        Some(v) => Some(n.volume.unwrap_or(1.0) * v),
        None => n.volume,
    }
}

/// Whether two linear levels differ by more than [`SOURCE_FULL_TOLERANCE_DB`].
fn levels_differ(a: f64, b: f64) -> bool {
    a <= 0.0 || b <= 0.0 || (20.0 * (a / b).log10()).abs() > SOURCE_FULL_TOLERANCE_DB
}

/// The microphone node's gain: mute, then [`source_level`] against 100 %.
#[must_use]
pub fn source_gain(n: &PwNode) -> SourceGain {
    if n.mute == Some(true) {
        return SourceGain::Muted;
    }
    if !n.gain_reported() {
        return SourceGain::Unknown;
    }
    let level = source_level(n).unwrap();
    if levels_differ(level, 1.0) {
        return SourceGain::NotFull(level);
    }
    // A quiet channel must not hide a boosted one, or cancel a node boost.
    n.volume
        .iter()
        .chain(&n.channel_volumes)
        .chain(&n.soft_volumes)
        .copied()
        .find(|&v| levels_differ(v, 1.0))
        .map_or(SourceGain::Full, SourceGain::NotFull)
}

impl PwNode {
    pub(crate) fn gain_reported(&self) -> bool {
        self.mute.is_some()
            && self.volume.is_some()
            && !self.channel_volumes.is_empty()
            && self.channel_volumes.len() == usize::from(self.channels)
            && (self.soft_volumes.is_empty()
                || self.soft_volumes.len() == self.channel_volumes.len())
    }
}

/// Whether a microphone's volume or mute moved by more than the tolerance: hardware
/// rounds what it reports, and that must not end a run.
fn gain_moved(was: &PwNode, now: &PwNode) -> bool {
    // Software volumes appear when a stream starts, at full: none is all at 100 %.
    let levels = |n: &PwNode| {
        let soft = if n.soft_volumes.is_empty() {
            vec![1.0; n.channel_volumes.len()]
        } else {
            n.soft_volumes.clone()
        };
        let all = n.volume.iter().chain(&n.channel_volumes);
        all.chain(&soft).copied().collect::<Vec<f64>>()
    };
    let (a, b) = (levels(was), levels(now));
    was.mute != now.mute
        || a.len() != b.len()
        || a.iter().zip(&b).any(|(&a, &b)| levels_differ(a, b))
}

/// Reserve this much headroom for an uncalibrated microphone. Any further
/// attenuation could hide a dangerously loud reading.
pub const UNCALIBRATED_MARGIN_DB: f64 = 6.0;

fn source_refusal(
    g: &PwGraph,
    expect: &[(u64, bool)],
    full_mic: bool,
    was: &[PwNode],
) -> Option<Refusal> {
    expect
        .iter()
        .filter(|&&(_, capture)| capture)
        .find_map(|&(id, _)| {
            let n = g.node_by_id(id)?;
            if n.mute == Some(true) {
                return Some(Refusal::SourceMuted { id });
            }
            if let Some(old) = was.iter().find(|w| w.id == id)
                && gain_moved(old, n)
            {
                return Some(match source_level(n) {
                    Some(level) => Refusal::SourceNotFull { id, level },
                    None => Refusal::SourceUnknown { id },
                });
            }
            if let Some(level) = source_level(n)
                && level < crate::dbfs_to_linear(-UNCALIBRATED_MARGIN_DB)
            {
                return Some(Refusal::SourceNotFull { id, level });
            }
            match source_gain(n) {
                SourceGain::Unknown if full_mic => Some(Refusal::SourceUnknown { id }),
                SourceGain::NotFull(level) if full_mic => {
                    Some(Refusal::SourceNotFull { id, level })
                }
                _ => None,
            }
        })
}

/// The refusal for a stream not shown at unity, if any.
fn gain_refusal(n: &PwNode) -> Option<Refusal> {
    let (stream, volume, mute, channels) = (n.id, n.volume, n.mute, n.channel_volumes.clone());
    match gain(n) {
        Gain::Unity => None,
        Gain::NotUnity => Some(Refusal::VolumeNotUnity {
            stream,
            volume,
            mute,
            channels,
        }),
        Gain::Unknown => Some(Refusal::VolumeUnknown {
            stream,
            volume,
            mute,
            channels,
        }),
    }
}

/// How long [`verify_streams`] waits for our streams to show up linked and
/// at full volume.
pub const VERIFY_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Wait (up to [`VERIFY_WAIT`]) until this process's streams are linked,
/// then require each to link straight to its hardware node at 100 %
/// volume, unmuted. A stream not shown at 100 % (including one whose
/// per-channel volumes are not reported yet) is set to 100 % once, then
/// must be reported at 100 %. Refuses with the exact cause if the route is
/// wrong or cannot be shown direct and at full volume in time.
pub fn verify_streams(
    src: &dyn GraphSource,
    expect: &[(u64, bool)],
    full_mic: bool,
) -> std::result::Result<(), Refusal> {
    verify_streams_for(src, std::process::id(), expect, full_mic, VERIFY_WAIT)
}

/// [`verify_streams`] for streams of `pid`, waiting up to `wait`.
pub fn verify_streams_for(
    src: &dyn GraphSource,
    pid: u32,
    expect: &[(u64, bool)],
    full_mic: bool,
    wait: std::time::Duration,
) -> std::result::Result<(), Refusal> {
    let deadline = std::time::Instant::now() + wait;
    let mut set: Vec<u64> = Vec::new();
    loop {
        let Server::Graph(g) = src.snapshot() else {
            return Err(Refusal::GraphUnreadable);
        };
        let last = match check_route(&g, pid, expect) {
            Route::Wrong(r) => return Err(r),
            Route::Pending(r) => r,
            Route::Direct => {
                // The person's own volume: refused, never set.
                if let Some(r) = source_refusal(&g, expect, full_mic, &[]) {
                    return Err(r);
                }
                let mut off = None;
                for n in g.streams_of(pid) {
                    if let Some(r) = gain_refusal(n) {
                        // Set our own stream to 100 % once; it must then
                        // be reported at 100 %.
                        if !set.contains(&n.id) {
                            src.set_unity(n);
                            set.push(n.id);
                        }
                        off.get_or_insert(r);
                    }
                }
                match off {
                    None => return Ok(()),
                    Some(r) => r,
                }
            }
        };
        debug_assert!(last.is_pending());
        if std::time::Instant::now() >= deadline {
            return Err(last);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// One snapshot check during or after a run: the route must still be
/// direct and our streams still at 100 %, unmuted. A graph that cannot be
/// read is [`Refusal::UnreadableDuringRun`], not a route change.
pub fn recheck_streams(
    src: &dyn GraphSource,
    expect: &[(u64, bool)],
    routes: &CardRoutes,
    full_mic: bool,
) -> std::result::Result<Vec<u64>, Refusal> {
    recheck_streams_for(src, std::process::id(), expect, routes, full_mic)
}

/// [`recheck_streams`] for streams of `pid`. Also refuses if the card
/// behind a chosen hardware node switched profile or port since `routes`
/// was read. Returns our stream ids.
pub fn recheck_streams_for(
    src: &dyn GraphSource,
    pid: u32,
    expect: &[(u64, bool)],
    routes: &CardRoutes,
    full_mic: bool,
) -> std::result::Result<Vec<u64>, Refusal> {
    let Server::Graph(g) = src.snapshot() else {
        return Err(Refusal::UnreadableDuringRun);
    };
    match check_route(&g, pid, expect) {
        Route::Direct => {}
        Route::Pending(r) | Route::Wrong(r) => return Err(Refusal::RouteChanged(Box::new(r))),
    }
    for (id, was) in &routes.0 {
        let now = g.card_route(*id).map(str::to_string);
        if now != *was {
            return Err(Refusal::RouteChanged(Box::new(Refusal::CardRouteChanged {
                id: *id,
                was: was.clone(),
                now,
            })));
        }
    }
    if let Some(r) = source_refusal(&g, expect, full_mic, &routes.1) {
        return Err(Refusal::SourceChanged(Box::new(r)));
    }
    if let Some(r) = g.streams_of(pid).find_map(gain_refusal) {
        debug_assert!(r.is_volume());
        return Err(Refusal::VolumeChanged(Box::new(r)));
    }
    Ok(g.streams_of(pid).map(|n| n.id).collect())
}

/// Prepare this process's environment for PipeWire once, before its first
/// PipeWire client starts (device listing or stream).
///
/// - `PIPEWIRE_PROPS`: every stream carries [`STREAM_PROPS`]. Written once and
///   never changed (the target node is passed per stream in the PCM name, not
///   through the environment), so no stream sees a half-set value.
/// - `DISABLE_RTKIT=1`: started from a shell without realtime rights
///   (`RLIMIT_RTPRIO` 0, the usual desktop terminal), PipeWire's client
///   library asks rtkit to make its data thread realtime and first sets the
///   process's `RLIMIT_RTTIME` to 0/0; the kernel then SIGKILLs the whole
///   process at the first scheduler tick that lands on that thread (measured
///   2026-12-03, see docs/findings/2026-12-03-sigkill.md). Our streams run
///   with a half-second ring and need no realtime thread. Where the process
///   does have realtime rights, PipeWire still uses them directly. A value the
///   person set themselves is kept.
pub(crate) fn prepare_env_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let merged = match std::env::var("PIPEWIRE_PROPS") {
            Ok(old) if old.trim_end().ends_with('}') => {
                let t = old.trim_end();
                format!("{} {STREAM_PROPS} }}", &t[..t.len() - 1])
            }
            _ => format!("{{ {STREAM_PROPS} }}"),
        };
        // SAFETY: called once, before any PipeWire client of ours exists and
        // under the backend's device lock; nothing else in this process reads
        // or writes these variables.
        unsafe {
            std::env::set_var("PIPEWIRE_PROPS", merged);
            if std::env::var_os("DISABLE_RTKIT").is_none() {
                std::env::set_var("DISABLE_RTKIT", "1");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = include_str!("../tests/fixtures/pw-dump-easyeffects.json");

    #[cfg(target_os = "linux")]
    #[test]
    fn preflight_names_the_missing_program_and_package() {
        let problem = missing_tool(|tool| tool != "pw-top").unwrap();
        assert!(problem.contains("pw-top") && problem.contains("pipewire-bin on Debian"));
        assert!(missing_tool(|_| true).is_none());
    }

    #[test]
    fn forced_graph_rate_wins_over_the_default_and_allowed_rates() {
        let graph = |value| {
            parse_dump(&format!(
                r#"[{{"type":"PipeWire:Interface:Metadata",
                "props":{{"metadata.name":"settings"}},"metadata":[
                    {{"subject":0,"key":"clock.force-rate","value":{value}}},
                    {{"subject":0,"key":"clock.rate","value":44100}},
                    {{"subject":0,"key":"clock.allowed-rates","value":[44100,96000]}}
                ]}}]"#
            ))
            .unwrap()
        };
        let forced = graph(48_000);
        assert_eq!(forced.clock_rate, Some(48_000));
        assert!(forced.allowed_rates.is_empty());
        let unset = graph(0);
        assert_eq!(unset.clock_rate, Some(44_100));
        assert_eq!(unset.allowed_rates, [44_100, 96_000]);
    }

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
                    "pipewire:NODE=alsa_output.pci-0001_00_1f.3.analog-stereo".into()
                ),
                (
                    true,
                    "Built-in microphone".into(),
                    "pipewire:NODE=alsa_input.pci-0001_00_1f.3.analog-stereo".into()
                ),
                (
                    true,
                    "UMIK-2 measurement microphone".into(),
                    "pipewire:NODE=alsa_input.usb-miniDSP_UMIK-2_8199999-00.analog-stereo".into()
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
            soft_volumes: vec![],
            rate: None,
        });
        g.default_sink = Some("filter-chain-eq".into());
        assert!(
            g.effects_note()
                .unwrap()
                .starts_with("A sound effects layer")
        );
    }

    const SPK: &str = "alsa_output.pci-0001_00_1f.3.analog-stereo";
    const MIC: &str = "alsa_input.usb-miniDSP_UMIK-2_8199999-00.analog-stereo";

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

    /// Live snapshot from this laptop, EasyEffects running: Flatfield's own
    /// silent play_record streams (UMIK-2 capture, built-in speakers),
    /// pinned to their hardware nodes after the guard set them to 100 %:
    /// both sides pass.
    #[test]
    fn recorded_direct_route_passes() {
        let g = parse_dump(include_str!("../tests/fixtures/pw-dump-streams-ours.json")).unwrap();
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
                &[(hw(&g, "alsa_input.pci-0001_00_1f.3.analog-stereo"), true)]
            ),
            Route::Wrong(_)
        ));
        // No stream of ours: not verified (never passes by default).
        assert_eq!(
            check_route(&g, 1, &[(hw(&g, SPK), false)]),
            Route::Pending(Refusal::StreamMissing { capture: false })
        );
    }

    /// Live snapshot with the playback moved onto easyeffects_sink and the
    /// capture on easyeffects_source: both sides refuse, in plain words.
    #[test]
    fn recorded_easyeffects_route_refuses() {
        let g = parse_dump(include_str!("../tests/fixtures/pw-dump-streams-ee.json")).unwrap();
        let out = pid_of(&g, "Stream/Output/Audio");
        let inp = pid_of(&g, "Stream/Input/Audio");
        let Route::Wrong(r) = check_route(&g, out, &[(hw(&g, SPK), false)]) else {
            panic!("playback through EasyEffects must refuse");
        };
        let m = r.message();
        assert_eq!(
            m,
            "Your sound goes through EasyEffects right now, so a measurement would be wrong. \
             Turn EasyEffects off, then press Try again."
        );
        let Route::Wrong(r) = check_route(&g, inp, &[(hw(&g, MIC), true)]) else {
            panic!("capture through EasyEffects must refuse");
        };
        let m = r.message();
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

    /// A UMIK-2 source (id 10) with `props` and `channels` (`None`: not shown), read by
    /// our stream (id 20, pid 4242).
    fn mic_graph(channels: Option<u8>, props: &str) -> PwGraph {
        let ch = channels.map_or(String::new(), |c| format!(r#", "audio.channels": {c}"#));
        parse_dump(&format!(
            r#"[{{"id": 10, "type": "PipeWire:Interface:Node", "info": {{
                "props": {{"node.name": "alsa_input.usb-miniDSP_UMIK-2_8199999-00",
                    "media.class": "Audio/Source", "device.api": "alsa",
                    "factory.name": "api.alsa.pcm.source"{ch}}},
                "params": {{"Props": [{props}]}}}}}},
              {{"id": 20, "type": "PipeWire:Interface:Node", "info": {{
                "props": {{"node.name": "flatfield", "media.class": "Stream/Input/Audio",
                    "application.process.id": 4242}},
                "params": {{"Props": [{{"volume": 1.0, "mute": false, "channelVolumes": [1.0]}}]}}}}}},
              {{"id": 30, "type": "PipeWire:Interface:Link",
                "info": {{"output-node-id": 10, "input-node-id": 20}}}}]"#
        ))
        .unwrap()
    }

    /// C1-F1: an idle mono microphone that reports no channel count is judged by the
    /// volumes it does report.
    #[test]
    fn a_mic_without_a_channel_count_is_judged_by_its_volumes() {
        let g = mic_graph(
            None,
            r#"{"volume": 1.0, "mute": false, "channelVolumes": [1.0]}"#,
        );
        let mic = g.node_by_id(10).unwrap();
        assert_eq!(mic.channels, 1);
        assert_eq!(source_gain(mic), SourceGain::Full);
    }

    /// C1-F2: software volumes that appear at full when the stream starts are no change;
    /// at 10 % they are.
    #[test]
    fn soft_volumes_appearing_at_full_are_not_a_change() {
        let props = |soft: &str| {
            format!(r#"{{"volume": 1.0, "mute": false, "channelVolumes": [1.0, 1.0]{soft}}}"#)
        };
        let expect = [(10, true)];
        let routes = mic_graph(Some(2), &props("")).card_routes_of(&expect);
        let now = |soft| Settable::new(Some(mic_graph(Some(2), &props(soft))), false);
        let full = now(r#", "softVolumes": [1.0, 1.0]"#);
        let r = recheck_streams_for(&full, 4242, &expect, &routes, true);
        assert!(r.is_ok(), "{r:?}");
        let low = now(r#", "softVolumes": [0.1, 0.1]"#);
        assert!(recheck_streams_for(&low, 4242, &expect, &routes, true).is_err());
    }

    /// A fake server showing `graph`; `set_unity` really sets the stream
    /// to 100 % (as `pw-cli set-param` does live) only when `applies`.
    struct Settable {
        graph: std::sync::Mutex<Option<PwGraph>>,
        applies: bool,
        sets: std::sync::atomic::AtomicUsize,
    }

    impl Settable {
        fn new(g: Option<PwGraph>, applies: bool) -> Self {
            Self {
                graph: std::sync::Mutex::new(g),
                applies,
                sets: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn sets(&self) -> usize {
            self.sets.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl GraphSource for Settable {
        fn snapshot(&self) -> Server {
            self.graph
                .lock()
                .unwrap()
                .clone()
                .map_or(Server::Unverifiable, Server::Graph)
        }
        fn set_unity(&self, n: &PwNode) {
            self.sets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.applies
                && let Some(g) = self.graph.lock().unwrap().as_mut()
                && let Some(m) = g.nodes.iter_mut().find(|m| m.id == n.id)
            {
                m.volume = Some(1.0);
                m.mute = Some(false);
                m.channel_volumes = vec![1.0; usize::from(n.channels)];
            }
        }
    }

    const FRESH: &str = include_str!("../tests/fixtures/pw-dump-streams-fresh.json");
    const SHORT: std::time::Duration = std::time::Duration::from_millis(300);

    /// The real cause of the false refusals: live snapshot from this
    /// laptop (EasyEffects running, UMIK-2 capture and a silent playback,
    /// both through the ALSA `pipewire` plugin with our stream props).
    /// Fresh streams report volume 1.0 and unmuted but `channelVolumes: []`,
    /// which the guard could never show at 100 %, so every run waited out
    /// and refused. Now the guard sets them to 100 % once and passes when
    /// the server reports it.
    #[test]
    fn fresh_plugin_streams_are_set_to_unity_then_pass() {
        let g = parse_dump(FRESH).unwrap();
        assert!(g.nodes.iter().any(|n| n.name == "easyeffects_sink"));
        for (class, node, capture) in [
            ("Stream/Output/Audio", SPK, false),
            ("Stream/Input/Audio", MIC, true),
        ] {
            let pid = pid_of(&g, class);
            let s = g.streams_of(pid).next().unwrap();
            // As recorded: positively 100 % and unmuted, no channel list.
            assert_eq!((s.volume, s.mute), (Some(1.0), Some(false)), "{class}");
            assert!(s.channel_volumes.is_empty(), "{class}");
            assert_eq!(s.channels, 2, "{class}: from the running format");
            assert_eq!(gain(s), Gain::Unknown, "{class}");
            let expect = [(hw(&g, node), capture)];
            assert_eq!(check_route(&g, pid, &expect), Route::Direct, "{class}");

            // Set once, reported at 100 %: passes.
            let src = Settable::new(Some(g.clone()), true);
            assert_eq!(
                verify_streams_for(&src, pid, &expect, false, VERIFY_WAIT),
                Ok(())
            );
            assert_eq!(src.sets(), 1, "{class}: set once, not every poll");
            assert!(recheck_streams_for(&src, pid, &expect, &CardRoutes::default(), false).is_ok());

            // The server never reports channel volumes: still refused, and
            // the refusal says exactly why.
            let src = Settable::new(Some(g.clone()), false);
            let r = verify_streams_for(&src, pid, &expect, false, SHORT).unwrap_err();
            assert!(matches!(r, Refusal::VolumeUnknown { .. }), "{r:?}");
            assert_eq!(src.sets(), 1);
            assert_eq!(r.message(), CANNOT_SET_VOLUME);
            assert!(r.to_user_text().contains("Details: stream "), "{r}");
            assert!(
                matches!(
                    recheck_streams_for(&src, pid, &expect, &CardRoutes::default(), false)
                        .map(|_| ()),
                    Err(Refusal::VolumeChanged(_))
                ),
                "{class}"
            );
        }
    }

    #[test]
    fn software_gain_and_mute_are_checked_alongside_hardware() {
        let read = |props: &str| {
            let json = format!(
                r#"[{{"id":10,"type":"PipeWire:Interface:Node","info":{{"props":{{"node.name":"mic","media.class":"Audio/Source"}},"params":{{"Props":[{{"volume":1.0,{props}}}]}}}}}}]"#
            );
            source_gain(&parse_dump(&json).unwrap().nodes[0])
        };
        let muted =
            r#""mute":false,"softMute":true,"channelVolumes":[1,1],"softVolumes":[0.1,0.1]"#;
        assert_eq!(read(muted), SourceGain::Muted);
        for (a, b) in [(0.1, 1.0), (1.0, 0.1), (0.1, 0.1)] {
            let props =
                format!(r#""mute":false,"channelVolumes":[{a},{a}],"softVolumes":[{b},{b}]"#);
            assert_eq!(read(&props), SourceGain::NotFull(0.1));
        }
        assert_eq!(read(r#""channelVolumes":[1,1]"#), SourceGain::Unknown);
        let boost = Refusal::SourceNotFull { id: 10, level: 2.0 };
        assert!(boost.message().contains("turned up"));
    }

    #[test]
    fn microphone_volume_must_be_stable_and_within_the_margin() {
        let g = parse_dump(FRESH).unwrap();
        let pid = pid_of(&g, "Stream/Input/Audio");
        let mic = hw(&g, MIC);
        let expect = [(mic, true)];
        let set_mic = |g: &PwGraph, volume: Option<f64>, ch: Vec<f64>, mute: bool| {
            let mut q = g.clone();
            let n = q.nodes.iter_mut().find(|n| n.id == mic).unwrap();
            (n.volume, n.channel_volumes, n.mute) = (volume, ch, Some(mute));
            // Our own stream already at 100 %, as the start check leaves it.
            for n in q.nodes.iter_mut().filter(|n| n.pid == Some(pid)) {
                n.channel_volumes = vec![1.0; 2];
            }
            q
        };
        let full = vec![1.0; 2];
        let half = vec![0.5; 2];
        let boost = vec![2.0; 2];
        let down = Some(0.5);
        let low = vec![0.125; 2];
        let unity = Some(1.0);
        // (what it is, full_mic, source volume, channels, mute, passes)
        let cases = [
            ("UMIK-2 at 100 %", true, unity, full.clone(), false, true),
            ("UMIK-2 near full", true, unity, vec![0.97; 2], false, true),
            ("UMIK-2 at 0.5", true, unity, half.clone(), false, false),
            ("UMIK-2 at 0.125", true, unity, low.clone(), false, false),
            ("one channel low", true, unity, vec![1.0, 0.5], false, false),
            ("offsetting gains", true, down, boost, false, false),
            ("node volume low", true, down, full.clone(), false, false),
            ("UMIK-2 muted", true, unity, full.clone(), true, false),
            ("UMIK-1 at 0.125", false, unity, low.clone(), false, false),
            ("UMIK-1 at 0.5", false, unity, half, false, false),
            ("UMIK-1 muted", false, unity, low.clone(), true, false),
            ("built-in at 0.125", false, unity, low, false, false),
            ("built-in muted", false, unity, full, true, false),
            ("missing gain", true, None, vec![], false, false),
            ("missing gain", false, None, vec![], false, true),
        ];
        for (what, full_mic, volume, channels, mute, passes) in cases {
            let q = set_mic(&g, volume, channels.clone(), mute);
            let routes = q.card_routes_of(&expect);
            let src = Settable::new(Some(q), true);
            let start = verify_streams_for(&src, pid, &expect, full_mic, SHORT);
            let during = recheck_streams_for(&src, pid, &expect, &routes, full_mic);
            assert_eq!(start.is_ok(), passes, "start: {what}: {start:?}");
            assert_eq!(during.is_ok(), passes, "during: {what}: {during:?}");
            if !passes {
                let text = start.unwrap_err().message();
                assert!(text.contains("microphone"), "{what}: {text}");
                assert!(text.contains("Try again"), "{what}: {text}");
                if volume.is_some() {
                    let advice = if mute { "muted" } else { "100 %" };
                    assert!(text.contains(advice), "{what}: {text}");
                }
                assert_eq!(during.unwrap_err().message(), MIC_CHANGED, "{what}");
            }
            let after = src.snapshot().graph().unwrap();
            let n = after.node_by_id(mic).unwrap();
            assert_eq!(
                (n.volume, &n.channel_volumes, n.mute),
                (volume, &channels, Some(mute)),
                "never changes the person's volume: {what}"
            );
        }
        // Any movement past half a dB, even of just the louder channel; less is rounding.
        for (full_mic, from, to) in [
            (true, 1.0, &[0.5, 1.5][..]),
            (false, 1.0, &[0.5, 1.5]),
            (false, 0.75, &[0.25, 0.9]),
        ] {
            let mic = |a, b| set_mic(&g, unity, vec![a, b], false);
            let routes = mic(from, from).card_routes_of(&expect);
            let check = |a, b| {
                let src = Settable::new(Some(mic(a, b)), true);
                recheck_streams_for(&src, pid, &expect, &routes, full_mic)
            };
            assert!(check(from, from).is_ok());
            assert!(check(0.97 * from, from).is_ok());
            for &v in to {
                assert!(matches!(check(from, v), Err(Refusal::SourceChanged(_))));
                assert!(matches!(check(v, v), Err(Refusal::SourceChanged(_))));
            }
        }
    }

    /// Every refusal path keeps refusing, each with its own cause, and no
    /// message claims the server "didn't answer" when it did.
    #[test]
    fn each_refusal_names_its_cause() {
        let g = parse_dump(FRESH).unwrap();
        let pid = pid_of(&g, "Stream/Input/Audio");
        let mic = hw(&g, MIC);
        let spk = hw(&g, SPK);
        let set = |g: PwGraph| Settable::new(Some(g), true);

        let r = verify_streams_for(
            &Settable::new(None, true),
            pid,
            &[(mic, true)],
            false,
            SHORT,
        );
        assert_eq!(r, Err(Refusal::GraphUnreadable));
        assert_eq!(r.unwrap_err().message(), CANNOT_VERIFY);

        let r = verify_streams_for(&set(g.clone()), 1, &[(mic, true)], false, SHORT);
        assert_eq!(r, Err(Refusal::StreamMissing { capture: true }));

        let mut u = g.clone();
        let sid = u.streams_of(pid).next().unwrap().id;
        u.links
            .retain(|l| l.input_node != sid && l.output_node != sid);
        let r = verify_streams_for(&set(u), pid, &[(mic, true)], false, SHORT);
        assert_eq!(
            r,
            Err(Refusal::StreamUnlinked {
                capture: true,
                stream: sid
            })
        );

        let r = verify_streams_for(&set(g.clone()), pid, &[(spk, true)], false, SHORT);
        assert!(
            matches!(r, Err(Refusal::WrongPeer { capture: true, peer_id, .. }) if peer_id == mic),
            "{r:?}"
        );

        let mut x = g.clone();
        x.nodes.retain(|n| n.id != mic);
        let r = verify_streams_for(&set(x), pid, &[(mic, true)], false, SHORT);
        assert_eq!(
            r,
            Err(Refusal::HardwareGone {
                capture: true,
                id: mic
            })
        );

        let mut d = g.clone();
        let mut twin = d.streams_of(pid).next().unwrap().clone();
        twin.id = 9_999;
        d.nodes.push(twin);
        let r = verify_streams_for(&set(d), pid, &[(mic, true)], false, SHORT);
        assert_eq!(
            r,
            Err(Refusal::ExtraStreams {
                capture: true,
                count: 2
            })
        );

        // A reported volume that does not take is refused as not unity.
        let mut q = g.clone();
        for n in &mut q.nodes {
            if n.id == sid {
                n.channel_volumes = vec![0.5, 0.5];
            }
        }
        let src = Settable::new(Some(q), false);
        let r = verify_streams_for(&src, pid, &[(mic, true)], false, SHORT);
        assert!(matches!(r, Err(Refusal::VolumeNotUnity { .. })), "{r:?}");

        for m in [
            CANNOT_VERIFY,
            CANNOT_CHECK,
            CANNOT_SET_VOLUME,
            CHECK_FAILED,
            ROUTE_CHANGED,
            VOLUME_CHANGED,
        ] {
            assert!(!m.contains("didn't answer"), "{m}");
        }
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
        let base = parse_dump(include_str!("../tests/fixtures/pw-dump-streams-ours.json")).unwrap();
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
            soft_volumes: vec![],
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
        let g = parse_dump(include_str!("../tests/fixtures/pw-dump-streams-ours.json")).unwrap();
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
            name: "alsa_output.pci-0001_00_1f.3.hdmi-stereo-extra2".into(),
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
            soft_volumes: vec![],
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

    /// Runs `lists` (one `pw-dump --monitor` output) through a monitor of
    /// pid 900 with hardware node 59; returns what it reported.
    fn monitored(lists: &str) -> Vec<Change> {
        let m = GraphMonitor::from_reader(std::io::Cursor::new(lists.to_string()), 900, &[59, 60]);
        let mut out = Vec::new();
        while let Some(c) = m.next(std::time::Duration::from_secs(2)) {
            let end = matches!(c, Change::Ended(_));
            if matches!(c, Change::Echo(_)) {
                continue;
            }
            out.push(c);
            if end {
                break;
            }
        }
        out
    }

    const INITIAL: &str = r#"[
      {"id": 49, "type": "PipeWire:Interface:Device", "info": {"change-mask": ["props", "params"], "props": {"device.name": "alsa_card.x"}, "params": {"Profile": [{"index": 1, "name": "output:analog-stereo"}], "Route": [{"index": 2, "direction": "Output", "device": 7, "name": "analog-output-speaker", "props": {"volume": 0.5}}]}}},
      {"id": 60, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Source"}}},
      {"id": 59, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "alsa_output.x", "device.api": "alsa", "device.id": "49", "card.profile.device": "7"}}},
      {"id": 70, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "alsa_playback.ff", "application.process.id": "900"}}},
      {"id": 80, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "music", "application.process.id": "123"}}},
      {"id": 90, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 70, "input-node-id": 59}},
      {"id": 91, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 80, "input-node-id": 59}},
      {"id": 33, "type": "PipeWire:Interface:Client", "info": {"props": {"application.process.id": "555"}}}
    ]"#;

    /// Only changes that could move our streams or change their volume
    /// ask for a recheck; another app's comings and goings, the person
    /// turning the speaker volume, and clients never do. Anything unknown
    /// does (a recheck is cheap; a missed change is not).
    #[test]
    fn monitor_reports_only_changes_that_can_matter() {
        let quiet = [
            // A client (e.g. our own snapshot's pw-dump) comes and goes.
            r#"[{"id": 120, "type": "PipeWire:Interface:Client", "info": {"change-mask": ["props"], "props": {"application.process.id": "777"}}}]
               [{"id": 120, "info": null}]"#,
            // The person turns the speakers' volume (params only).
            r#"[{"id": 59, "type": "PipeWire:Interface:Node", "info": {"change-mask": ["params"], "params": {"Props": [{"volume": 0.4}]}}}]"#,
            // Another app's stream changes, its link goes.
            r#"[{"id": 80, "type": "PipeWire:Interface:Node", "info": {"change-mask": ["params"], "props": {"application.process.id": "123"}}}]"#,
            r#"[{"id": 91, "info": null}]"#,
            // The person turns the card's own volume (route props only).
            r#"[{"id": 49, "type": "PipeWire:Interface:Device", "info": {"change-mask": ["params"], "params": {"Profile": [{"index": 1, "name": "output:analog-stereo"}], "Route": [{"index": 2, "direction": "Output", "device": 7, "name": "analog-output-speaker", "props": {"volume": 0.2}}]}}}]"#,
            // Another card switches ports.
            r#"[{"id": 48, "type": "PipeWire:Interface:Device", "info": {"change-mask": ["params"], "params": {"Route": [{"index": 0, "device": 1, "name": "a"}]}}}]
               [{"id": 48, "type": "PipeWire:Interface:Device", "info": {"change-mask": ["params"], "params": {"Route": [{"index": 5, "device": 1, "name": "b"}]}}}]"#,
        ];
        let loud = [
            r#"[{"id":60,"type":"PipeWire:Interface:Node","info":{"change-mask":["params"]}}]"#,
            // Our stream's volume.
            r#"[{"id": 70, "type": "PipeWire:Interface:Node", "info": {"change-mask": ["params"], "params": {"Props": [{"volume": 0.5}]}}}]"#,
            // Our link goes; a new link to our stream appears.
            r#"[{"id": 90, "info": null}]"#,
            r#"[{"id": 95, "type": "PipeWire:Interface:Link", "info": {"output-node-id": 70, "input-node-id": 129}}]"#,
            // The hardware node goes, or its properties change.
            r#"[{"id": 59, "info": null}]"#,
            r#"[{"id": 59, "type": "PipeWire:Interface:Node", "info": {"change-mask": ["props"], "props": {}}}]"#,
            // Something never seen goes; an object of an unknown kind.
            r#"[{"id": 4242, "info": null}]"#,
            r#"[{"id": 300, "type": "PipeWire:Interface:Something"}]"#,
            // A new stream of this process.
            r#"[{"id": 71, "type": "PipeWire:Interface:Node", "info": {"props": {"node.name": "x", "application.process.id": "900"}}}]"#,
            // Headphones plugged in: the card behind the speakers switches
            // its route (no node or link changes).
            r#"[{"id": 49, "type": "PipeWire:Interface:Device", "info": {"change-mask": ["params"], "params": {"Profile": [{"index": 1, "name": "output:analog-stereo"}], "Route": [{"index": 3, "direction": "Output", "device": 7, "name": "analog-output-headphones", "props": {"volume": 0.5}}]}}}]"#,
            // Or its profile.
            r#"[{"id": 49, "type": "PipeWire:Interface:Device", "info": {"change-mask": ["params"], "params": {"Profile": [{"index": 4, "name": "output:hdmi-stereo"}], "Route": [{"index": 2, "direction": "Output", "device": 7, "name": "analog-output-speaker", "props": {"volume": 0.5}}]}}}]"#,
        ];
        for q in quiet {
            let got = monitored(&format!("{INITIAL}\n{q}"));
            assert_eq!(
                got,
                vec![
                    Change::Ready,
                    Change::Ended("pw-dump --monitor exited".into())
                ],
                "{q}"
            );
        }
        for l in loud {
            let got = monitored(&format!("{INITIAL}\n{l}"));
            assert_eq!(
                got,
                vec![
                    Change::Ready,
                    Change::Relevant,
                    Change::Ended("pw-dump --monitor exited".into())
                ],
                "{l}"
            );
        }
        // Unreadable output ends the watch.
        let got = monitored(&format!("{INITIAL}\n[{{ broken"));
        assert!(
            matches!(got.last(), Some(Change::Ended(w)) if w.contains("unreadable")),
            "{got:?}"
        );
    }

    /// Heartbeat: every client that appears is echoed with its process
    /// id, so the watcher can prove the monitor still delivers.
    #[test]
    fn monitor_echoes_each_new_client() {
        let lists = format!(
            "{INITIAL}\n{}",
            r#"[{"id": 120, "type": "PipeWire:Interface:Client", "info": {"change-mask": ["props"], "props": {"application.process.id": "4321"}}}]"#
        );
        let m = GraphMonitor::from_reader(std::io::Cursor::new(lists), 900, &[59]);
        let mut got = Vec::new();
        while let Some(c) = m.next(std::time::Duration::from_secs(2)) {
            let end = matches!(c, Change::Ended(_));
            got.push(c);
            if end {
                break;
            }
        }
        assert!(got.contains(&Change::Echo(4321)), "{got:?}");
        assert!(
            got.contains(&Change::Echo(555)),
            "initial clients too: {got:?}"
        );
    }

    /// The recorded graph names the card route behind each hardware node;
    /// a recheck refuses once that route differs from the run's start
    /// (headphones plugged in), and passes while it is unchanged.
    #[test]
    fn recheck_refuses_a_switched_card_route() {
        let g = parse_dump(FRESH).unwrap();
        let spk = hw(&g, SPK);
        assert!(
            g.card_route(spk).is_some_and(|r| r.contains("route ")),
            "{:?}",
            g.card_routes
        );
        let pid = pid_of(&g, "Stream/Output/Audio");
        let expect = [(spk, false)];
        let routes = g.card_routes_of(&expect);
        let src = Settable::new(Some(g.clone()), true);
        let _ = verify_streams_for(&src, pid, &expect, false, VERIFY_WAIT);
        let ok = recheck_streams_for(&src, pid, &expect, &routes, false);
        assert!(ok.is_ok(), "{ok:?}");
        let mut moved = g.clone();
        for r in &mut moved.card_routes {
            if r.0 == spk {
                r.1 = "profile 1 output:analog-stereo; route 3 analog-output-headphones".into();
            }
        }
        let src = Settable::new(Some(moved), true);
        let _ = verify_streams_for(&src, pid, &expect, false, VERIFY_WAIT);
        let r = recheck_streams_for(&src, pid, &expect, &routes, false).unwrap_err();
        assert!(
            matches!(&r, Refusal::RouteChanged(b) if matches!(**b, Refusal::CardRouteChanged { .. })),
            "{r:?}"
        );
        assert_eq!(r.message(), ROUTE_CHANGED);
        assert!(r.to_user_text().contains("headphones"), "{r}");
    }

    /// pw-top lines: a rise in a watched node's ERR count after watching
    /// began spoils the sweep; other nodes' and earlier counts do not; a
    /// watch whose pw-top ended cannot vouch for a sweep.
    #[test]
    fn xrun_rise_on_a_watched_node_spoils_the_sweep() {
        let (r, w) = std::io::pipe().unwrap();
        let x = XrunWatch::from_reader(r);
        // Declared after the watch: the writer closes first, so a failed
        // assertion never leaves the reader waiting.
        let mut w = w;
        use std::io::Write;
        let table = |hw: u64, ours: u64, other: u64| {
            format!(
                "S   ID  QUANT   RATE    WAIT    BUSY   W/Q   B/Q  ERR FORMAT           NAME \n\
                 R   59   1024  48000  16.2us  67.1us  0.00  0.00  {hw}    S32LE 2 48000 alsa_output.x\n\
                 R  140      0  48000 130.6us  42.2us  0.01  0.00  {ours}    F32LE 2 48000  + alsa_playback.flatfield\n\
                 R   83      0  48000 130.6us  42.2us  0.01  0.00  {other}    S16LE 2 48000  + music\n\
                 S   29      0      0    ---     ---   ---   ---     0                  Dummy-Driver\n"
            )
        };
        let settle = || std::thread::sleep(std::time::Duration::from_millis(50));
        w.write_all(table(395, 2, 10).as_bytes()).unwrap();
        settle();
        x.watch(&[59, 140]);
        w.write_all(table(395, 2, 99).as_bytes()).unwrap();
        settle();
        assert_eq!(x.spoiled(), None, "another app's xruns and earlier counts");
        w.write_all(table(395, 3, 99).as_bytes()).unwrap();
        settle();
        let m = x.spoiled().expect("our stream's xrun spoils the sweep");
        assert!(m.contains("node 140 (2 -> 3"), "{m}");
        drop(w);
        // A watch whose pw-top could not start never passes a sweep.
        let gone = XrunWatch::ended("pw-top did not start: not found");
        assert!(gone.spoiled().is_some_and(|m| m.contains("did not start")));
        assert!(gone.finish().is_some());
    }

    /// A sweep's last second is judged from the next counts: `finish`
    /// waits for them, and a watch that gets none fails.
    #[test]
    fn xrun_finish_waits_for_counts_after_the_sweep() {
        let (r, w) = std::io::pipe().unwrap();
        let x = XrunWatch::from_reader(r);
        // Declared after the watch: the writer closes first, so a failed
        // assertion never leaves the reader waiting.
        let mut w = w;
        use std::io::Write;
        w.write_all(b"R 59 1024 48000 1us 1us 0 0 7 S32LE 2 48000 alsa_output.x\n")
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        x.watch(&[59]);
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            w.write_all(b"R 59 1024 48000 1us 1us 0 0 8 S32LE 2 48000 alsa_output.x\n")
                .unwrap();
            w
        });
        let m = x.finish().expect("a rise in the last second is seen");
        assert!(m.contains("7 -> 8"), "{m}");
        drop(t.join().unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn heartbeat_command_wraps_with_setpriv_when_present() {
        use std::ffi::OsStr;
        use std::path::Path;

        let cmd = heartbeat_command();
        let args: Vec<&OsStr> = cmd.get_args().collect();
        if let Some(setpriv) = setpriv_path() {
            assert_eq!(cmd.get_program(), setpriv.as_os_str());
            assert_eq!(
                Path::new(cmd.get_program()).file_name(),
                Some(OsStr::new("setpriv"))
            );
            assert_eq!(
                args,
                [
                    OsStr::new("--pdeathsig"),
                    OsStr::new("KILL"),
                    OsStr::new("--"),
                    OsStr::new("pw-cli"),
                ]
            );
        } else {
            assert_eq!(cmd.get_program(), OsStr::new("pw-cli"));
            assert!(args.is_empty(), "{args:?}");
        }

        // Chaining helper args places them after `-- <program>`.
        let mut monitor = helper_command_with(Some(Path::new("/usr/bin/setpriv")), "pw-dump");
        monitor.args(["--monitor", "--no-colors"]);
        assert_eq!(monitor.get_program(), OsStr::new("/usr/bin/setpriv"));
        let m_args: Vec<&OsStr> = monitor.get_args().collect();
        assert_eq!(
            m_args,
            [
                OsStr::new("--pdeathsig"),
                OsStr::new("KILL"),
                OsStr::new("--"),
                OsStr::new("pw-dump"),
                OsStr::new("--monitor"),
                OsStr::new("--no-colors"),
            ]
        );

        // Missing setpriv falls back to spawning the helper directly.
        let direct = helper_command_with(None, "pw-cli");
        assert_eq!(direct.get_program(), OsStr::new("pw-cli"));
        assert_eq!(direct.get_args().count(), 0);
    }
}
