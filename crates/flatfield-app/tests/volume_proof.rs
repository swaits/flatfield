//! Volume proof: judges an EasyEffects "louder" preset against its exact
//! preset from the outside, by running both offline through the installed LSP
//! plugins (the engine EasyEffects hosts) with `tests/support/lsp_host.c`.
//! Nothing is played, no audio device or preset of the owner is touched.
//!
//! Proofs (each able to fail):
//! 1. curve kept: level-matched 1/6-octave long-term average spectrum of the
//!    louder output vs the exact output, max deviation <= 0.1 dB in every band
//!    (bands from 20 Hz, or one octave above the louder preset's high-pass, to
//!    20 kHz, and within 60 dB of the loudest band), at every level;
//! 2. limiter transparency: limiter gain reduction deeper than 0.1 dB on < 1 % of
//!    samples and never deeper than 3 dB, at every level;
//! 3. no added distortion: multitone through the louder chain, power in the gaps
//!    between tones < -60 dB relative to the tones, at every level (the exact
//!    preset is shown beside it: the float EQ's own floor, about -84 dB);
//! 4. loudness: BS.1770 integrated loudness change (output minus input) of both
//!    presets and louder minus exact (reported, no pass bound);
//! 5. convolver louder preset: not hostable here (reported).
//!
//! `proof_on_given_presets` takes FLATFIELD_PROOF_EXACT / FLATFIELD_PROOF_LOUDER
//! and is ignored by default. The sanity tests run on the committed synthetic
//! pair (or the env pair when set) and must see proofs 1 and 2 fail when the
//! louder preset is broken on purpose.

use flatfield_dsp::Complex64;
use flatfield_dsp::fft::{irfft, rfft};
use serde_json::Value;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const RATE: f64 = 48_000.0;
const BLOCK: usize = 32;
/// Two seconds of silence before every signal so parameter ramps settle.
const PREROLL: usize = 96_000;
/// Silence after every signal so the limiter lookahead delay drains.
const TAIL: usize = 12_000;
const LEVELS: [f64; 8] = [-40.0, -36.0, -30.0, -24.0, -18.0, -12.0, -6.0, 0.0];
const CURVE_TOL_DB: f64 = 0.1;
const ACTIVE_GR_DB: f64 = 0.1;
const ACTIVITY_MAX: f64 = 0.01;
const MAX_GR_BOUND_DB: f64 = 3.0;
const DIST_MAX_DB: f64 = -60.0;
const LTAS_N: usize = 65_536;
const MT_PERIOD: usize = 32_768;

const PINK_LEN: usize = 1 << 17;
const SYNTH_EXACT: &str = include_str!("fixtures/volume/synthetic_exact.json");
const SYNTH_LOUDER: &str = include_str!("fixtures/volume/synthetic_louder.json");
const CLIPS: [(&str, &[u8]); 3] = [
    (
        "music: Komiku bass",
        include_bytes!("fixtures/volume/music_komiku_good_bass.wav"),
    ),
    (
        "music: Bauchamp beat",
        include_bytes!("fixtures/volume/music_bauchamp_booty_bass.wav"),
    ),
    (
        "music: Grieg tutti",
        include_bytes!("fixtures/volume/music_grieg_mountain_king.wav"),
    ),
];

// ---------------------------------------------------------------- host

fn tmp_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("volume_proof")
}

/// Builds the C host once; `None` (with the reason printed) when lilv or the
/// LSP plugins are missing on this machine.
fn host() -> Option<&'static Path> {
    static HOST: OnceLock<Option<PathBuf>> = OnceLock::new();
    HOST.get_or_init(|| {
        let flags = Command::new("pkg-config")
            .args(["--cflags", "--libs", "lilv-0"])
            .output();
        let Some(flags) = flags.ok().filter(|o| o.status.success()) else {
            println!("SKIP volume proof: lilv-0 development files not found (pkg-config lilv-0)");
            return None;
        };
        let dir = tmp_dir();
        std::fs::create_dir_all(&dir).expect("tmp dir");
        let bin = dir.join(format!("lsp_host_{}", std::process::id()));
        let src = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/lsp_host.c");
        let flags = String::from_utf8_lossy(&flags.stdout).to_string();
        let st = Command::new("cc")
            .args(["-O2", "-o"])
            .arg(&bin)
            .arg(src)
            .args(flags.split_whitespace())
            .arg("-lm")
            .status()
            .expect("run cc");
        assert!(st.success(), "compiling lsp_host.c failed");
        let probe = Command::new(&bin)
            .args(["list", "http://lsp-plug.in/plugins/lv2/sc_limiter_stereo"])
            .output()
            .expect("run lsp_host");
        if !probe.status.success() {
            println!("SKIP volume proof: LSP LV2 plugins not installed (lsp-plugins-lv2)");
            return None;
        }
        Some(bin)
    })
    .as_deref()
}

// ---------------------------------------------------------------- preset → plugin ports

#[derive(Clone, Debug)]
struct Stage {
    uri: &'static str,
    gain_in: f64,
    gain_out: f64,
    ports: Vec<(String, f64)>,
    meters: Vec<&'static str>,
}

#[derive(Clone, Debug)]
struct Chain {
    stages: Vec<Stage>,
    highpass_hz: Option<f64>,
    convolver: bool,
}

fn db_lin(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// EasyEffects' BIND_LV2_PORT_DB with enforceLowerBound: <= -100 dB is 0.
fn db_lin_floor(db: f64) -> f64 {
    if db <= -100.0 { 0.0 } else { db_lin(db) }
}

fn num(o: &Value, key: &str, default: f64) -> f64 {
    o.get(key).and_then(Value::as_f64).unwrap_or(default)
}

fn flag(o: &Value, key: &str, default: bool) -> f64 {
    f64::from(u8::from(
        o.get(key).and_then(Value::as_bool).unwrap_or(default),
    ))
}

/// Enum keys are stored as labels; EasyEffects sends the label's index (its
/// kcfg list order) to the LV2 port.
fn label(o: &Value, key: &str, labels: &[&str], default: usize) -> f64 {
    let idx = match o.get(key).and_then(Value::as_str) {
        None => default,
        Some(s) => labels
            .iter()
            .position(|l| *l == s)
            .unwrap_or_else(|| panic!("unknown {key} label {s:?}")),
    };
    idx as f64
}

const EQ_MODES: [&str; 7] = ["IIR", "FIR", "FFT", "SPM", "MP FIR", "MP FFT", "MP SPM"];
const DECRAMP: [&str; 6] = ["Off", "x2", "x3", "x4", "x6", "x8"];
const BAND_MODES: [&str; 7] = [
    "RLC (BT)", "RLC (MT)", "BWC (BT)", "BWC (MT)", "LRX (BT)", "LRX (MT)", "APO (DR)",
];
const BAND_TYPES: [&str; 12] = [
    "Off",
    "Bell",
    "Hi-pass",
    "Hi-shelf",
    "Lo-pass",
    "Lo-shelf",
    "Notch",
    "Resonance",
    "Allpass",
    "Bandpass",
    "Ladder-pass",
    "Ladder-rej",
];
const BAND_SLOPES: [&str; 4] = ["x1", "x2", "x3", "x4"];
const FILTER_TYPES: [&str; 11] = [
    "Low-pass",
    "High-pass",
    "Low-shelf",
    "High-shelf",
    "Bell",
    "Band-pass",
    "Notch",
    "Resonance",
    "Ladder-pass",
    "Ladder-rejection",
    "All-pass",
];
const FILTER_SLOPES: [&str; 8] = ["x1", "x2", "x3", "x4", "x6", "x8", "x12", "x16"];
const LIM_MODES: [&str; 12] = [
    "Herm Thin",
    "Herm Wide",
    "Herm Tail",
    "Herm Duck",
    "Exp Thin",
    "Exp Wide",
    "Exp Tail",
    "Exp Duck",
    "Line Thin",
    "Line Wide",
    "Line Tail",
    "Line Duck",
];
const LIM_OVS: [&str; 23] = [
    "None",
    "Half x2/16 bit",
    "Half x2/24 bit",
    "Half x3/16 bit",
    "Half x3/24 bit",
    "Half x4/16 bit",
    "Half x4/24 bit",
    "Half x6/16 bit",
    "Half x6/24 bit",
    "Half x8/16 bit",
    "Half x8/24 bit",
    "Full x2/16 bit",
    "Full x2/24 bit",
    "Full x3/16 bit",
    "Full x3/24 bit",
    "Full x4/16 bit",
    "Full x4/24 bit",
    "Full x6/16 bit",
    "Full x6/24 bit",
    "Full x8/16 bit",
    "Full x8/24 bit",
    "True Peak/16 bit",
    "True Peak/24 bit",
];
const LIM_DITH: [&str; 9] = [
    "None", "7bit", "8bit", "11bit", "12bit", "15bit", "16bit", "23bit", "24bit",
];
const LIM_SC: [&str; 3] = ["Internal", "External", "Link"];

/// The port values EasyEffects 8.3 sets for each plugin (src/equalizer.cpp,
/// filter.cpp, limiter.cpp; defaults from src/contents/kcfg/*.kcfg).
fn chain_from_preset(json: &Value) -> Chain {
    let out = json.get("output").expect("preset has an output section");
    let order = out["plugins_order"].as_array().expect("plugins_order");
    let mut chain = Chain {
        stages: vec![],
        highpass_hz: None,
        convolver: false,
    };
    for name in order {
        let name = name.as_str().expect("plugin name");
        let o = &out[name];
        let kind = name.split('#').next().unwrap_or_default();
        if kind == "convolver" {
            chain.convolver = true;
            continue;
        }
        if o.get("bypass").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let mut p: Vec<(String, f64)> = vec![];
        let mut set = |k: &str, v: f64| p.push((k.to_string(), v));
        let (uri, meters) = match kind {
            "equalizer" => {
                set("mode", label(o, "mode", &EQ_MODES, 0));
                set("bal", num(o, "balance", 0.0));
                set("frqs_l", num(o, "pitch-left", 0.0));
                set("frqs_r", num(o, "pitch-right", 0.0));
                set("decramp", label(o, "decramp", &DECRAMP, 0));
                let split = o.get("split-channels").and_then(Value::as_bool) == Some(true);
                set("clink", f64::from(u8::from(!split)));
                let nb = num(o, "num-bands", 32.0) as usize;
                for (side, ch) in [("l", "left"), ("r", "right")] {
                    // Unified mode copies the left channel's bands to the right.
                    let src = if split { &o[ch] } else { &o["left"] };
                    for n in 0..32 {
                        let b = &src[format!("band{n}")];
                        if n >= nb {
                            set(&format!("ft{side}_{n}"), 0.0);
                            continue;
                        }
                        assert!(b.is_object(), "{name} {ch} band{n} missing");
                        set(&format!("ft{side}_{n}"), label(b, "type", &BAND_TYPES, 1));
                        set(&format!("fm{side}_{n}"), label(b, "mode", &BAND_MODES, 0));
                        set(&format!("s{side}_{n}"), label(b, "slope", &BAND_SLOPES, 0));
                        set(&format!("xs{side}_{n}"), flag(b, "solo", false));
                        set(&format!("xm{side}_{n}"), flag(b, "mute", false));
                        set(&format!("f{side}_{n}"), num(b, "frequency", 22.4));
                        set(&format!("q{side}_{n}"), num(b, "q", 4.36));
                        set(&format!("w{side}_{n}"), num(b, "width", 4.0));
                        set(&format!("g{side}_{n}"), db_lin(num(b, "gain", 0.0)));
                    }
                }
                (
                    "http://lsp-plug.in/plugins/lv2/para_equalizer_x32_lr",
                    vec![],
                )
            }
            "filter" => {
                set("f", num(o, "frequency", 2000.0));
                set("w", num(o, "width", 4.0));
                set("q", num(o, "quality", 0.0));
                set("bal", num(o, "balance", 0.0));
                set("g", db_lin(num(o, "gain", 0.0)));
                let ft = label(o, "type", &FILTER_TYPES, 0);
                set("ft", ft);
                set("fm", label(o, "mode", &BAND_MODES, 0));
                set("mode", label(o, "equal-mode", &EQ_MODES, 0));
                set("s", label(o, "slope", &FILTER_SLOPES, 0));
                set("decramp", label(o, "decramp", &DECRAMP, 0));
                if ft == 1.0 {
                    chain.highpass_hz = Some(num(o, "frequency", 2000.0));
                }
                ("http://lsp-plug.in/plugins/lv2/filter_stereo", vec![])
            }
            "limiter" => {
                set("mode", label(o, "mode", &LIM_MODES, 0));
                set("ovs", label(o, "oversampling", &LIM_OVS, 0));
                set("dith", label(o, "dithering", &LIM_DITH, 0));
                set("lk", num(o, "lookahead", 5.0));
                set("at", num(o, "attack", 5.0));
                set("rt", num(o, "release", 5.0));
                set("boost", flag(o, "gain-boost", true));
                set("slink", num(o, "stereo-link", 100.0));
                set("alr", flag(o, "alr", false));
                set("alr_at", num(o, "alr-attack", 5.0));
                set("alr_rt", num(o, "alr-release", 50.0));
                set("smooth", num(o, "alr-knee-smooth", -5.0));
                set("extsc", label(o, "sidechain-type", &LIM_SC, 0));
                set("th", db_lin(num(o, "threshold", 0.0)));
                set("knee", db_lin(num(o, "alr-knee", 0.0)));
                set("scp", db_lin_floor(num(o, "sidechain-preamp", 0.0)));
                for (port, key) in [
                    ("in2lk", "input-to-link"),
                    ("in2sc", "input-to-sidechain"),
                    ("sc2in", "sidechain-to-input"),
                    ("sc2lk", "sidechain-to-link"),
                    ("lk2sc", "link-to-sidechain"),
                    ("lk2in", "link-to-input"),
                ] {
                    set(port, db_lin_floor(num(o, key, -80.01)));
                }
                (
                    "http://lsp-plug.in/plugins/lv2/sc_limiter_stereo",
                    vec!["grlm_l", "grlm_r"],
                )
            }
            other => panic!("plugin {other} is not part of the louder chain this proof hosts"),
        };
        chain.stages.push(Stage {
            uri,
            gain_in: db_lin(num(o, "input-gain", 0.0)),
            gain_out: db_lin(num(o, "output-gain", 0.0)),
            ports: p,
            meters,
        });
    }
    chain
}

fn has_limiter(c: &Chain) -> bool {
    c.stages.iter().any(|s| !s.meters.is_empty())
}

/// At most FLATFIELD_PROOF_JOBS (default 2) renders run at once across all
/// tests in this binary: the machine is shared.
struct RenderSlot;
static SLOTS: (Mutex<usize>, std::sync::Condvar) = (Mutex::new(0), std::sync::Condvar::new());
fn max_renders() -> usize {
    std::env::var("FLATFIELD_PROOF_JOBS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2)
}
impl RenderSlot {
    fn take() -> Self {
        let mut n = SLOTS.0.lock().unwrap();
        while *n >= max_renders() {
            n = SLOTS.1.wait(n).unwrap();
        }
        *n += 1;
        RenderSlot
    }
}
impl Drop for RenderSlot {
    fn drop(&mut self) {
        *SLOTS.0.lock().unwrap() -= 1;
        SLOTS.1.notify_one();
    }
}

struct RunOut {
    out: Vec<f32>,
    /// Per block: min over channels of the limiter gain (linear), if any.
    gain: Vec<f32>,
    latency: usize,
}

/// Processes interleaved stereo `input` through `chain` in the real plugins.
fn run_chain(host: &Path, chain: &Chain, input: &[f32]) -> RunOut {
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = tmp_dir().join(format!(
        "run_{}_{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("run dir");
    let _slot = RenderSlot::take();
    let mut spec = format!("rate 48000\nblock {BLOCK}\npreroll {PREROLL}\n");
    for s in &chain.stages {
        let _ = writeln!(spec, "stage {}", s.uri);
        let _ = writeln!(spec, "gain_in {:.9}\ngain_out {:.9}", s.gain_in, s.gain_out);
        for (k, v) in &s.ports {
            let _ = writeln!(spec, "port {k} {v:.9}");
        }
        for m in &s.meters {
            let _ = writeln!(spec, "meter {m}");
        }
    }
    let n_meters: usize = chain.stages.iter().map(|s| s.meters.len()).sum();
    let mut padded = input.to_vec();
    // Two TAIL frames of silence (interleaved stereo: 4 * TAIL samples).
    padded.resize(input.len() + 4 * TAIL, 0.0);
    std::fs::write(dir.join("spec"), spec).expect("spec");
    std::fs::write(dir.join("in"), f32_bytes(&padded)).expect("in");
    let res = Command::new(host)
        .arg("run")
        .args(["spec", "in", "out", "meters"].map(|f| dir.join(f)))
        .output()
        .expect("run lsp_host");
    assert!(
        res.status.success(),
        "lsp_host failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let out = bytes_f32(&std::fs::read(dir.join("out")).expect("out"));
    let meters = bytes_f32(&std::fs::read(dir.join("meters")).expect("meters"));
    std::fs::remove_dir_all(&dir).expect("clean run dir");
    let latency = String::from_utf8_lossy(&res.stdout)
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse::<f64>().ok())
        .expect("latency") as usize;
    let gain = if n_meters == 0 {
        vec![]
    } else {
        meters
            .chunks(n_meters)
            .map(|c| c.iter().copied().fold(1.0f32, f32::min))
            .collect()
    };
    RunOut { out, gain, latency }
}

fn f32_bytes(x: &[f32]) -> Vec<u8> {
    x.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn bytes_f32(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes(*c))
        .collect()
}

// ---------------------------------------------------------------- signals

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> f64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn pink_mag(n: usize) -> Vec<f64> {
    (0..=n / 2)
        .map(|k| {
            let f = k as f64 * RATE / n as f64;
            if (20.0..=20_000.0).contains(&f) {
                1.0 / f.sqrt()
            } else {
                0.0
            }
        })
        .collect()
}

fn crest_db(x: &[f64]) -> f64 {
    let rms = (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
    20.0 * (x.iter().fold(0.0f64, |m, v| m.max(v.abs())) / rms).log10()
}

/// Pink noise (exact 1/f magnitude, 20 Hz-20 kHz) shaped toward a crest factor
/// by alternately clipping/expanding and re-imposing the pink magnitude.
fn pink_with_crest(n: usize, target: f64, seed: u64) -> Vec<f64> {
    let mag = pink_mag(n);
    let mut rng = Rng(seed);
    let spec: Vec<Complex64> = mag
        .iter()
        .map(|m| Complex64::from_polar(*m, rng.next() * std::f64::consts::TAU))
        .collect();
    let mut x = irfft(&spec, n);
    let mut best = x.clone();
    for _ in 0..80 {
        let c = crest_db(&x);
        if (c - target).abs() < (crest_db(&best) - target).abs() {
            best.clone_from(&x);
        }
        if (c - target).abs() < 0.1 {
            break;
        }
        let rms = (x.iter().map(|v| v * v).sum::<f64>() / n as f64).sqrt();
        if c > target {
            let a = rms * db_lin(target);
            x.iter_mut().for_each(|v| *v = v.clamp(-a, a));
        } else {
            x.iter_mut()
                .for_each(|v| *v = v.signum() * (v.abs() / rms).powf(1.3) * rms);
        }
        let s = rfft(&x, n);
        let s: Vec<Complex64> = s
            .iter()
            .zip(&mag)
            .map(|(c, m)| {
                if c.norm() > 0.0 {
                    c / c.norm() * m
                } else {
                    Complex64::new(0.0, 0.0)
                }
            })
            .collect();
        x = irfft(&s, n);
    }
    best
}

fn interleave(l: &[f64], r: &[f64]) -> Vec<f32> {
    l.iter()
        .zip(r)
        .flat_map(|(a, b)| [*a as f32, *b as f32])
        .collect()
}

fn pink_signal(crest: f64) -> Vec<f32> {
    let l = pink_with_crest(PINK_LEN, crest, 0x1234_5678 + crest as u64);
    let r = pink_with_crest(PINK_LEN, crest, 0x8765_4321 + crest as u64);
    interleave(&l, &r)
}

/// Kick drum every 0.5 s, a band-limited saw bass line (37-55 Hz roots) and
/// quiet pink noise for the top end.
fn bass_program() -> Vec<f32> {
    let n = PINK_LEN;
    let hiss_l = pink_with_crest(n, 12.0, 77);
    let hiss_r = pink_with_crest(n, 12.0, 78);
    let hrms = (hiss_l.iter().map(|v| v * v).sum::<f64>() / n as f64).sqrt();
    let notes = [41.2, 55.0, 49.0, 36.7];
    let mut mono = vec![0.0; n];
    let mut kphase = 0.0;
    let mut bphase = 0.0;
    for (i, m) in mono.iter_mut().enumerate() {
        let t = i as f64 / RATE;
        let tk = t % 0.5;
        let fk = 45.0 + 75.0 * (-tk / 0.04).exp();
        kphase += std::f64::consts::TAU * fk / RATE;
        let kick = kphase.sin() * (-tk / 0.15).exp();
        let note = notes[(t / 0.68) as usize % notes.len()];
        bphase += std::f64::consts::TAU * note / RATE;
        let tb = t % 0.68;
        let env = (1.0 - (-tb / 0.01).exp()) * (-tb / 0.5).exp();
        let saw: f64 = (1..=8).map(|k| (k as f64 * bphase).sin() / k as f64).sum();
        *m = 0.9 * kick + 0.5 * env * saw;
    }
    let l: Vec<f64> = mono
        .iter()
        .zip(&hiss_l)
        .map(|(m, h)| m + 0.03 * h / hrms)
        .collect();
    let r: Vec<f64> = mono
        .iter()
        .zip(&hiss_r)
        .map(|(m, h)| m + 0.03 * h / hrms)
        .collect();
    interleave(&l, &r)
}

/// 16-bit PCM WAV (any channel count; first two channels) to interleaved stereo.
fn wav_stereo(bytes: &[u8]) -> Vec<f32> {
    let mut pos = 12;
    let mut channels = 0usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body = &bytes[pos + 8..pos + 8 + len];
        if id == b"fmt " {
            channels = u16::from_le_bytes([body[2], body[3]]) as usize;
            let bits = u16::from_le_bytes([body[14], body[15]]);
            assert_eq!(bits, 16, "fixture must be 16-bit PCM");
        } else if id == b"data" {
            let s: Vec<f32> = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
                .collect();
            return s
                .chunks_exact(channels)
                .flat_map(|f| [f[0], f[channels.min(2) - 1]])
                .collect();
        }
        pos += 8 + len + (len & 1);
    }
    panic!("no data chunk")
}

/// Multitone: 24 pink-weighted tones on exact bins of a 32768-sample period
/// (odd bins, 30 Hz-16 kHz, Schroeder phases), five periods long.
fn multitone() -> (Vec<f32>, Vec<usize>) {
    let p = MT_PERIOD;
    let df = RATE / p as f64;
    let mut bins: Vec<usize> = (0..24)
        .map(|k| {
            let f = 30.0 * (16_000.0f64 / 30.0).powf(k as f64 / 23.0);
            ((f / df).round() as usize) | 1
        })
        .collect();
    bins.dedup();
    let kk = bins.len() as f64;
    let mut spec = vec![Complex64::new(0.0, 0.0); p / 2 + 1];
    for (k, b) in bins.iter().enumerate() {
        let k = k as f64;
        let phase = -std::f64::consts::PI * k * (k - 1.0) / kk;
        spec[*b] = Complex64::from_polar(1.0 / (*b as f64).sqrt(), phase);
    }
    let one = irfft(&spec, p);
    let x: Vec<f64> = (0..5 * p).map(|i| one[i % p]).collect();
    (interleave(&x, &x), bins)
}

fn peak(x: &[f32]) -> f64 {
    f64::from(x.iter().fold(0.0f32, |m, v| m.max(v.abs())))
}

fn at_peak(x: &[f32], level_db: f64) -> Vec<f32> {
    let g = (db_lin(level_db) / peak(x)) as f32;
    x.iter().map(|v| v * g).collect()
}

// ---------------------------------------------------------------- analysis

fn band_centers() -> Vec<f64> {
    (-28..=26)
        .map(|k| 1000.0 * 2f64.powf(f64::from(k) / 6.0))
        .collect()
}

/// 1/6-octave long-term average spectrum (Welch, Hann 65536, 50 % overlap),
/// left and right powers summed. One value per `band_centers()` entry.
fn ltas(x: &[f32]) -> Vec<f64> {
    let frames = x.len() / 2;
    let hop = LTAS_N / 2;
    let win: Vec<f64> = (0..LTAS_N)
        .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / LTAS_N as f64).cos())
        .collect();
    let mut psd = vec![0.0; LTAS_N / 2 + 1];
    let segs = frames.saturating_sub(1) / hop + 1;
    for s in 0..segs {
        for ch in 0..2 {
            let seg: Vec<f64> = (0..LTAS_N)
                .map(|i| {
                    let j = s * hop + i;
                    if j < frames {
                        f64::from(x[2 * j + ch]) * win[i]
                    } else {
                        0.0
                    }
                })
                .collect();
            for (p, c) in psd.iter_mut().zip(rfft(&seg, LTAS_N)) {
                *p += c.norm_sqr();
            }
        }
    }
    let df = RATE / LTAS_N as f64;
    band_centers()
        .iter()
        .map(|fc| {
            let lo = fc * 2f64.powf(-1.0 / 12.0);
            let hi = fc * 2f64.powf(1.0 / 12.0);
            psd.iter()
                .enumerate()
                .filter(|(k, _)| (lo..hi).contains(&(*k as f64 * df)))
                .map(|(_, p)| p)
                .sum::<f64>()
                .max(1e-300)
        })
        .collect()
}

/// Level-matched curve change: band differences louder minus exact, level
/// matched at their median (most bands are untouched by a broadband gain);
/// returns (worst |deviation| dB, band Hz).
fn curve_change(ex: &[f64], lo: &[f64], floor_hz: f64) -> (f64, f64) {
    let centers = band_centers();
    let top = ex.iter().copied().fold(0.0, f64::max);
    let d: Vec<(f64, f64)> = centers
        .iter()
        .zip(ex.iter().zip(lo))
        .filter(|(fc, (e, _))| **fc >= floor_hz && **fc <= 20_500.0 && **e >= top * 1e-6)
        .map(|(fc, (e, l))| (*fc, 10.0 * (l / e).log10()))
        .collect();
    let mut sorted: Vec<f64> = d.iter().map(|x| x.1).collect();
    sorted.sort_by(f64::total_cmp);
    let off = sorted[sorted.len() / 2];
    d.iter()
        .map(|(f, v)| ((v - off).abs(), *f))
        .fold((0.0, 0.0), |a, b| if b.0 > a.0 { b } else { a })
}

/// Gaps-between-tones power relative to tone power, dB, from one steady
/// period (the fourth) of a multitone output.
fn distortion_db(out: &[f32], bins: &[usize]) -> f64 {
    let p = MT_PERIOD;
    let df = RATE / p as f64;
    let (mut tone, mut gap) = (0.0, 0.0);
    for ch in 0..2 {
        let x: Vec<f64> = (3 * p..4 * p).map(|i| f64::from(out[2 * i + ch])).collect();
        for (k, c) in rfft(&x, p).iter().enumerate() {
            let f = k as f64 * df;
            if bins.contains(&k) {
                tone += c.norm_sqr();
            } else if (20.0..=20_000.0).contains(&f) {
                gap += c.norm_sqr();
            }
        }
    }
    10.0 * (gap.max(1e-300) / tone).log10()
}

/// ITU-R BS.1770-4 integrated loudness (LUFS) of 48 kHz interleaved stereo.
fn lufs(x: &[f32]) -> f64 {
    let stages = [
        (
            [
                1.535_124_859_586_97,
                -2.691_696_189_406_38,
                1.198_392_810_852_85,
            ],
            [-1.690_659_293_182_41, 0.732_480_774_215_85],
        ),
        (
            [1.0, -2.0, 1.0],
            [-1.990_047_454_833_98, 0.990_072_250_366_21],
        ),
    ];
    let frames = x.len() / 2;
    let mut sq = vec![0.0; frames];
    for ch in 0..2 {
        let mut y: Vec<f64> = (0..frames).map(|i| f64::from(x[2 * i + ch])).collect();
        for (b, a) in stages {
            let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
            for v in y.iter_mut() {
                let o = b[0] * *v + b[1] * x1 + b[2] * x2 - a[0] * y1 - a[1] * y2;
                (x2, x1, y2, y1) = (x1, *v, y1, o);
                *v = o;
            }
        }
        for (s, v) in sq.iter_mut().zip(&y) {
            *s += v * v;
        }
    }
    let (len, step) = (19_200, 4_800);
    let blocks: Vec<f64> = (0..)
        .map(|k| k * step)
        .take_while(|s| s + len <= frames)
        .map(|s| sq[s..s + len].iter().sum::<f64>() / len as f64)
        .collect();
    let loud = |z: f64| -0.691 + 10.0 * z.log10();
    let gated =
        |thr: f64| -> Vec<f64> { blocks.iter().copied().filter(|z| loud(*z) > thr).collect() };
    let abs = gated(-70.0);
    let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
    if abs.is_empty() {
        return f64::NEG_INFINITY;
    }
    let rel = gated(loud(mean(&abs)) - 10.0);
    loud(mean(&rel))
}

// ---------------------------------------------------------------- the proof

struct Signal {
    name: String,
    data: Vec<f32>,
}

fn signals(full: bool) -> Vec<Signal> {
    let mut v = vec![Signal {
        name: "pink, crest 12 dB".into(),
        data: pink_signal(12.0),
    }];
    if full {
        v.insert(
            0,
            Signal {
                name: "pink, crest 6 dB".into(),
                data: pink_signal(6.0),
            },
        );
        v.push(Signal {
            name: "pink, crest 18 dB".into(),
            data: pink_signal(18.0),
        });
        v.push(Signal {
            name: "bass program".into(),
            data: bass_program(),
        });
        for (name, bytes) in CLIPS {
            v.push(Signal {
                name: name.into(),
                data: wav_stereo(bytes),
            });
        }
    }
    v
}

#[derive(Clone, Default)]
struct Cell {
    curve_db: f64,
    curve_hz: f64,
    activity: f64,
    max_gr_db: f64,
    dv_exact: f64,
    dv_louder: f64,
    peak_exact: f64,
    peak_louder: f64,
}

struct Proof {
    report: String,
    /// (proof number, pass) for every proof that ran; proof 5 never runs here.
    verdicts: Vec<(u8, bool)>,
    curve_fail: bool,
    limiter_fail: bool,
}

fn run_proof(host: &Path, exact: &Chain, louder: &Chain, sigs: &[Signal], levels: &[f64]) -> Proof {
    let t0 = Instant::now();
    let floor_hz = louder.highpass_hz.map_or(20.0, |f| (2.0 * f).max(20.0));
    let (mt, bins) = multitone();
    // Jobs: every (signal, level) through both presets; multitone at every level.
    let jobs: Vec<(usize, usize)> = (0..=sigs.len())
        .flat_map(|s| (0..levels.len()).map(move |l| (s, l)))
        .collect();
    let cells = Mutex::new(vec![vec![Cell::default(); levels.len()]; sigs.len()]);
    let dist = Mutex::new(vec![(0.0, 0.0); levels.len()]);
    let next = AtomicUsize::new(0);
    let workers = max_renders();
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| {
                while let Some(&(s, l)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let src = if s == sigs.len() { &mt } else { &sigs[s].data };
                    let input = at_peak(src, levels[l]);
                    let e = run_chain(host, exact, &input);
                    let o = run_chain(host, louder, &input);
                    if s == sigs.len() {
                        dist.lock().unwrap()[l] =
                            (distortion_db(&e.out, &bins), distortion_db(&o.out, &bins));
                        continue;
                    }
                    let n = input.len();
                    let ex = &e.out[2 * e.latency..2 * e.latency + n];
                    let lo = &o.out[2 * o.latency..2 * o.latency + n];
                    // Spectra of the latency-aligned outputs, signal plus its decay.
                    let span = n + 2 * TAIL;
                    let ex_all = &e.out[2 * e.latency..2 * e.latency + span];
                    let lo_all = &o.out[2 * o.latency..2 * o.latency + span];
                    let (curve_db, curve_hz) = curve_change(&ltas(ex_all), &ltas(lo_all), floor_hz);
                    let active = db_lin(-ACTIVE_GR_DB) as f32;
                    let blocks = (n / 2).div_ceil(BLOCK) as f64;
                    let li = lufs(&input);
                    let cell = Cell {
                        curve_db,
                        curve_hz,
                        // Meter blocks that carry the (latency-delayed) signal.
                        activity: o
                            .gain
                            .iter()
                            .skip(o.latency / BLOCK)
                            .take(blocks as usize)
                            .filter(|g| **g < active)
                            .count() as f64
                            / blocks,
                        max_gr_db: -20.0
                            * f64::from(o.gain.iter().copied().fold(1.0f32, f32::min)).log10(),
                        dv_exact: lufs(ex) - li,
                        dv_louder: lufs(lo) - li,
                        peak_exact: 20.0 * peak(&e.out).log10(),
                        peak_louder: 20.0 * peak(&o.out).log10(),
                    };
                    cells.lock().unwrap()[s][l] = cell;
                }
            });
        }
    });
    let cells = cells.into_inner().unwrap();
    let dist = dist.into_inner().unwrap();
    let mut r = String::new();
    let head = |r: &mut String, title: &str| {
        let _ = write!(r, "\n{title}\n{:<22}", "signal \\ peak dBFS");
        for l in levels {
            let _ = write!(r, "{l:>11.0}");
        }
        r.push('\n');
    };
    let table = |r: &mut String, f: &dyn Fn(&Cell) -> String| {
        for (s, row) in sigs.iter().zip(&cells) {
            let _ = write!(r, "{:<22}", s.name);
            for c in row {
                let _ = write!(r, "{:>11}", f(c));
            }
            r.push('\n');
        }
    };
    let curve_fail = cells.iter().flatten().any(|c| c.curve_db > CURVE_TOL_DB);
    head(
        &mut r,
        &format!(
            "PROOF 1 curve kept: worst level-matched 1/6-oct band change, dB (pass <= {CURVE_TOL_DB}; bands {floor_hz:.0} Hz-20 kHz) -> {}",
            if curve_fail { "FAIL" } else { "PASS" }
        ),
    );
    table(&mut r, &|c| format!("{:.3}", c.curve_db));
    head(&mut r, "        ...band of that worst change, Hz");
    table(&mut r, &|c| format!("{:.0}", c.curve_hz));
    let lim = has_limiter(louder);
    let limiter_fail = lim
        && cells
            .iter()
            .flatten()
            .any(|c| c.activity >= ACTIVITY_MAX || c.max_gr_db > MAX_GR_BOUND_DB);
    head(
        &mut r,
        &format!(
            "PROOF 2 limiter transparency: % of samples with gain reduction > {ACTIVE_GR_DB} dB / max reduction dB (pass < {}% and <= {MAX_GR_BOUND_DB} dB) -> {}",
            ACTIVITY_MAX * 100.0,
            if !lim {
                "no limiter in louder preset"
            } else if limiter_fail {
                "FAIL"
            } else {
                "PASS"
            }
        ),
    );
    table(&mut r, &|c| {
        format!("{:.2}/{:.1}", c.activity * 100.0, c.max_gr_db.max(0.0))
    });
    let dist_fail = dist.iter().any(|d| d.1 >= DIST_MAX_DB);
    let _ = write!(
        r,
        "\nPROOF 3 distortion: multitone gap power re tones, dB (pass louder < {DIST_MAX_DB}) -> {}\n{:<22}",
        if dist_fail { "FAIL" } else { "PASS" },
        "peak dBFS"
    );
    for l in levels {
        let _ = write!(r, "{l:>11.0}");
    }
    for (name, pick) in [("exact (engine floor)", 0), ("louder", 1)] {
        let _ = write!(r, "\n{name:<22}");
        for d in &dist {
            let _ = write!(r, "{:>11.1}", if pick == 0 { d.0 } else { d.1 });
        }
    }
    r.push('\n');
    head(
        &mut r,
        "PROOF 4 loudness change, BS.1770 LU, output minus input: exact",
    );
    table(&mut r, &|c| format!("{:+.2}", c.dv_exact));
    head(&mut r, "        louder");
    table(&mut r, &|c| format!("{:+.2}", c.dv_louder));
    head(&mut r, "        louder minus exact (the volume given back)");
    table(&mut r, &|c| format!("{:+.2}", c.dv_louder - c.dv_exact));
    head(
        &mut r,
        "        output peak dBFS: exact (> 0 would clip on a real device)",
    );
    table(&mut r, &|c| format!("{:+.2}", c.peak_exact));
    head(&mut r, "        output peak dBFS: louder");
    table(&mut r, &|c| format!("{:+.2}", c.peak_louder));
    let _ = writeln!(
        r,
        "\nPROOF 5 convolver louder preset: NOT RUN: EasyEffects' convolver is built into EasyEffects (zita-convolver), not an LV2 plugin, so this host cannot run it offline{}",
        if exact.convolver || louder.convolver {
            "; the convolver stage in the given preset was skipped"
        } else {
            ""
        }
    );
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let _ = writeln!(
        r,
        "proof time {:.1} s for {} signals x {} levels x 2 presets (+ multitone), {workers} jobs, load {}",
        t0.elapsed().as_secs_f64(),
        sigs.len(),
        levels.len(),
        load.split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ")
    );
    let mut verdicts = vec![(1, !curve_fail), (3, !dist_fail)];
    if lim {
        verdicts.push((2, !limiter_fail));
    }
    Proof {
        report: r,
        verdicts,
        curve_fail,
        limiter_fail,
    }
}

fn load_preset(path: &str) -> Value {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

/// The env pair when set, else the committed synthetic pair.
fn sanity_pair() -> (Value, Value) {
    match (
        std::env::var("FLATFIELD_PROOF_EXACT"),
        std::env::var("FLATFIELD_PROOF_LOUDER"),
    ) {
        (Ok(e), Ok(l)) => (load_preset(&e), load_preset(&l)),
        _ => (
            serde_json::from_str(SYNTH_EXACT).unwrap(),
            serde_json::from_str(SYNTH_LOUDER).unwrap(),
        ),
    }
}

// ---------------------------------------------------------------- tests

#[test]
#[ignore = "full proof: set FLATFIELD_PROOF_EXACT and FLATFIELD_PROOF_LOUDER to EasyEffects preset paths, run with --ignored --nocapture"]
fn proof_on_given_presets() {
    let (Ok(e), Ok(l)) = (
        std::env::var("FLATFIELD_PROOF_EXACT"),
        std::env::var("FLATFIELD_PROOF_LOUDER"),
    ) else {
        panic!("set FLATFIELD_PROOF_EXACT and FLATFIELD_PROOF_LOUDER to the two preset paths");
    };
    let Some(host) = host() else { return };
    let exact = chain_from_preset(&load_preset(&e));
    let louder = chain_from_preset(&load_preset(&l));
    let t = Instant::now();
    let sigs = signals(true);
    println!("signals built in {:.1} s", t.elapsed().as_secs_f64());
    for s in sigs.iter().filter(|s| s.name.starts_with("pink")) {
        let l: Vec<f64> = s.data.iter().step_by(2).map(|v| f64::from(*v)).collect();
        println!("{}: measured crest {:.2} dB", s.name, crest_db(&l));
    }
    let p = run_proof(host, &exact, &louder, &sigs, &LEVELS);
    println!("exact:  {e}\nlouder: {l}\n{}", p.report);
    if let Some(path) = std::env::var_os("FLATFIELD_PROOF_REPORT") {
        std::fs::write(path, &p.report).expect("write report");
    }
    let failed: Vec<u8> = p.verdicts.iter().filter(|v| !v.1).map(|v| v.0).collect();
    assert!(
        failed.is_empty(),
        "proofs failed: {failed:?} (tables above)"
    );
}

#[test]
fn loudness_meter_reads_1k_sine_and_matches_ffmpeg() {
    // EBU Tech 3341 case 1: 1 kHz sine, -23 dBFS peak in both channels = -23.0 LUFS.
    let s: Vec<f64> = (0..20 * 48_000)
        .map(|i| db_lin(-23.0) * (std::f64::consts::TAU * 1000.0 * i as f64 / RATE).sin())
        .collect();
    let v = lufs(&interleave(&s, &s));
    assert!(
        (v + 23.0).abs() < 0.05,
        "1 kHz -23 dBFS sine read {v:.3} LUFS"
    );
    // ffmpeg ebur128 on the fixture clips (integrated): -15.2, -19.7, -11.2 LUFS.
    for ((name, bytes), want) in CLIPS.iter().zip([-15.2, -19.7, -11.2]) {
        let got = lufs(&wav_stereo(bytes));
        assert!(
            (got - want).abs() < 0.2,
            "{name}: {got:.2} LUFS, ffmpeg {want}"
        );
    }
}

#[test]
fn proof_passes_on_the_unbroken_pair_at_low_level() {
    let Some(host) = host() else { return };
    let (e, l) = sanity_pair();
    let p = run_proof(
        host,
        &chain_from_preset(&e),
        &chain_from_preset(&l),
        &signals(false),
        &[-40.0],
    );
    println!("{}", p.report);
    assert!(
        !p.curve_fail,
        "control: unbroken louder preset must keep the curve at -40 dBFS"
    );
    assert!(!p.limiter_fail, "control: limiter must idle at -40 dBFS");
}

#[test]
fn proof_1_fails_when_one_eq_band_moves_1_db() {
    let Some(host) = host() else { return };
    let (e, mut l) = sanity_pair();
    let eq = l["output"]
        .as_object_mut()
        .unwrap()
        .iter_mut()
        .find(|(k, _)| k.starts_with("equalizer"))
        .expect("louder preset has an equalizer")
        .1;
    // Pick an active band in the middle of the left channel and lift it 1 dB.
    let n = eq["num-bands"].as_u64().unwrap() as usize / 2;
    for ch in ["left", "right"] {
        let g = &mut eq[ch][format!("band{n}")]["gain"];
        *g = (g.as_f64().unwrap() + 1.0).into();
    }
    let p = run_proof(
        host,
        &chain_from_preset(&e),
        &chain_from_preset(&l),
        &signals(false),
        &[-40.0],
    );
    println!("{}", p.report);
    assert!(p.curve_fail, "proof 1 must fail when an EQ band moves 1 dB");
}

#[test]
fn proof_2_fails_when_limiter_threshold_is_minus_20() {
    let Some(host) = host() else { return };
    let (e, mut l) = sanity_pair();
    let lim = l["output"]
        .as_object_mut()
        .unwrap()
        .iter_mut()
        .find(|(k, _)| k.starts_with("limiter"))
        .expect("louder preset has a limiter")
        .1;
    lim["threshold"] = (-20.0).into();
    let p = run_proof(
        host,
        &chain_from_preset(&e),
        &chain_from_preset(&l),
        &signals(false),
        &[-12.0],
    );
    println!("{}", p.report);
    assert!(
        p.limiter_fail,
        "proof 2 must fail with the limiter threshold at -20 dB"
    );
}
