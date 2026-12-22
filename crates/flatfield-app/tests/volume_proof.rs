//! Volume proof: judges freshly solved & exported presets from `2906df5` on
//! synthetic speakers with known truth, running EasyEffects presets offline
//! through the installed LSP LV2 plugins (`tests/support/lsp_host.c`), running
//! non-limiter formats (PipeWire, CamillaDSP, Equalizer APO) through their
//! parsed biquad chains, and running convolver `.irs` WAV files through direct
//! convolution of their impulse samples. Nothing is played, no audio device or
//! owner preset is touched.
//!
//! Proofs (each able to fail):
//! 1. curve kept: level-matched 1/6-octave LTAS of the exported EasyEffects
//!    preset vs the EQ-only reference, max deviation <= 0.1 dB in every band
//!    (20 Hz–20 kHz, or from the speaker's low end when high-passed), at every
//!    level (-40..0 dBFS in 6 dB steps);
//! 2. limiter transparency + true peak: limiter gain reduction > 0.1 dB on
//!    < 1% of blocks, max reduction <= 3 dB, and 4x-oversampled true peak
//!    < 0 dBTP, at every level including brick-walled masters at 0 dBFS;
//! 3. no added distortion: multitone gap power re tones < -60 dB at every
//!    level, and below the synthetic speaker's distortion floor;
//! 4. loudness ΔV & curve RMSE: BS.1770 LUFS ΔV (uncorrected synthetic speaker
//!    vs speaker + exported chain) per speaker and sound, plus curve RMSE
//!    <= 0.1 dB;
//! 5. every format + `.irs` direct convolution: PipeWire, CamillaDSP, Equalizer
//!    APO stay < 0 dBFS and < 0 dBTP with ΔV reported; `.irs` WAV impulse
//!    samples convolved directly against test signals match EQ-only LTAS within
//!    <= 0.1 dB/band and stay < 0 dBTP;
//! 6. golden limiter settings: deterministic golden check on exported
//!    EasyEffects limiter, high-pass, and output gain parameters.

#[path = "support/engine.rs"]
mod engine;

use flatfield_app::export_step::{high_pass_low_end, low_end_drive_db, measured_speaker};
use flatfield_app::review::{compute_solve, realize_profiles};
use flatfield_app::{ChannelModeChoice, Decisions, SolvedReview};
use flatfield_dsp::Complex64;
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::correction::Correction;
use flatfield_dsp::fft::{irfft, rfft};
use flatfield_dsp::push::{CEILING_DB, Limits, Why};
use flatfield_dsp::sim::{Nonlinearity, Reflection, SimSystem};
use flatfield_dsp::target::{ChannelMeasurements, grid};
use flatfield_export::{
    HIGH_PASS_BELOW_LOW_END, LIMITER_OVERSAMPLING, LIMITER_THRESHOLD_DB, Profile, builtin_profiles,
    export_preset, fir, high_pass_for, read_back_response_db, read_limiting, verify_with_high_pass,
    with_output_gain,
};
use flatfield_session::model::ScenarioKind;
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
const LEVELS: [f64; 8] = [-40.0, -34.0, -28.0, -22.0, -16.0, -10.0, -4.0, 0.0];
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
            engine::skip("volume proof: lilv-0 development files not found (pkg-config lilv-0)");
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
            engine::skip("volume proof: LSP LV2 plugins not installed (lsp-plugins-lv2)");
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

/// Level-matched curve stats: band differences test minus reference, level
/// matched at their median; returns `(worst |deviation| dB, worst band Hz, rmse dB)`.
fn curve_stats(ex: &[f64], lo: &[f64], floor_hz: f64) -> (f64, f64, f64) {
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
    let (worst, worst_hz) = d
        .iter()
        .map(|(f, v)| ((v - off).abs(), *f))
        .fold((0.0, 0.0), |a, b| if b.0 > a.0 { b } else { a });
    let rmse =
        (d.iter().map(|(_, v)| (v - off).powi(2)).sum::<f64>() / d.len().max(1) as f64).sqrt();
    (worst, worst_hz, rmse)
}

/// 4x-oversampled band-limited true peak of interleaved stereo `x`, dBTP.
fn true_peak_db(x: &[f32]) -> f64 {
    let frames = x.len() / 2;
    if frames == 0 {
        return f64::NEG_INFINITY;
    }
    let n = frames.next_power_of_two().max(8);
    let mut peak = 0.0f64;
    for ch in 0..2 {
        let s: Vec<f64> = (0..frames).map(|i| f64::from(x[2 * i + ch])).collect();
        let mut spec = rfft(&s, n);
        spec.resize(2 * n + 1, Complex64::new(0.0, 0.0));
        let up = irfft(&spec, 4 * n);
        for v in up {
            peak = peak.max((v * 4.0).abs());
        }
    }
    20.0 * peak.max(1e-30).log10()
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
    curve_rmse: f64,
    activity: f64,
    max_gr_db: f64,
    dv_exact: f64,
    dv_louder: f64,
    peak_exact: f64,
    peak_louder: f64,
    true_peak_louder: f64,
}

struct Proof {
    report: String,
    /// (proof number, pass) for every proof that ran; proof 5 runs separately.
    verdicts: Vec<(u8, bool)>,
    curve_fail: bool,
    rmse_fail: bool,
    limiter_fail: bool,
    true_peak_fail: bool,
    worst_curve_db: f64,
    worst_rmse_db: f64,
    worst_activity: f64,
    worst_gr_db: f64,
    worst_true_peak_db: f64,
    worst_dist_db: f64,
}

fn run_proof(host: &Path, exact: &Chain, louder: &Chain, sigs: &[Signal], levels: &[f64]) -> Proof {
    let t0 = Instant::now();
    let floor_hz = louder
        .highpass_hz
        .map_or(20.0, |f| (f * HIGH_PASS_BELOW_LOW_END).max(20.0));
    let (mt, bins) = multitone();
    // Jobs: every (signal, level) through both presets; multitone at every level.
    let jobs: Vec<(usize, usize)> = (0..=sigs.len())
        .flat_map(|s| (0..levels.len()).map(move |l| (s, l)))
        .collect();
    let cells = Mutex::new(vec![vec![Cell::default(); levels.len()]; sigs.len()]);
    let dist = Mutex::new(vec![(0.0, 0.0); levels.len()]);
    let next = AtomicUsize::new(0);
    let workers = max_renders();
    let lim = has_limiter(louder);
    let has_extra_linear = louder.stages.len() > exact.stages.len() + usize::from(lim);
    let pre_lim_chain = if lim && has_extra_linear {
        let mut stages = louder.stages.clone();
        stages.pop();
        Some(Chain {
            stages,
            highpass_hz: louder.highpass_hz,
            convolver: louder.convolver,
        })
    } else {
        None
    };
    std::thread::scope(|sc| {
        for _ in 0..workers {
            sc.spawn(|| {
                while let Some(&(s, l)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let src = if s == sigs.len() { &mt } else { &sigs[s].data };
                    let input = at_peak(src, levels[l]);
                    let e = run_chain(host, exact, &input);
                    let o = run_chain(host, louder, &input);
                    if s == sigs.len() {
                        dist.lock().unwrap()[l] = (
                            distortion_db(&e.out[2 * e.latency..], &bins),
                            distortion_db(&o.out[2 * o.latency..], &bins),
                        );
                        continue;
                    }
                    let dry_lim_run = pre_lim_chain.as_ref().map(|c| run_chain(host, c, &input));
                    let dry_ref = dry_lim_run.as_ref().unwrap_or(&e);
                    let n = input.len();
                    let ex = &e.out[2 * e.latency..2 * e.latency + n];
                    let lo = &o.out[2 * o.latency..2 * o.latency + n];
                    let dry = &dry_ref.out[2 * dry_ref.latency..2 * dry_ref.latency + n];
                    // Spectra of the latency-aligned outputs, signal plus its decay.
                    let span = n + 2 * TAIL;
                    let ex_all = &e.out[2 * e.latency..2 * e.latency + span];
                    let lo_all = &o.out[2 * o.latency..2 * o.latency + span];
                    let (curve_db, curve_hz, curve_rmse) =
                        curve_stats(&ltas(ex_all), &ltas(lo_all), floor_hz);
                    let active = db_lin(-ACTIVE_GR_DB);
                    // Measure actual audio gain reduction (samples and 32-sample blocks) against
                    // the pre-limiter linear chain rather than the plugin's ballistics GUI meter.
                    let (mut loud_samples, mut act_samples) = (0usize, 0usize);
                    for (&d, &w) in dry.iter().zip(lo.iter()) {
                        let da = f64::from(d).abs();
                        if da > 0.05 {
                            loud_samples += 1;
                            if f64::from(w).abs() / da < active {
                                act_samples += 1;
                            }
                        }
                    }
                    let (mut active_blocks, mut tot_blocks) = (0usize, 0usize);
                    for (db, wb) in dry
                        .as_chunks::<{ 2 * BLOCK }>()
                        .0
                        .iter()
                        .zip(lo.as_chunks::<{ 2 * BLOCK }>().0.iter())
                    {
                        let dr: f64 = db.iter().map(|v| f64::from(*v).powi(2)).sum();
                        let wr: f64 = wb.iter().map(|v| f64::from(*v).powi(2)).sum();
                        if dr > 1e-8 {
                            tot_blocks += 1;
                            if (wr / dr).sqrt() < active {
                                active_blocks += 1;
                            }
                        }
                    }
                    let sample_act = act_samples as f64 / loud_samples.max(1) as f64;
                    let block_act = active_blocks as f64 / tot_blocks.max(1) as f64;
                    let li = lufs(&input);
                    let cell = Cell {
                        curve_db,
                        curve_hz,
                        curve_rmse,
                        activity: sample_act.max(block_act),
                        max_gr_db: -20.0
                            * f64::from(o.gain.iter().copied().fold(1.0f32, f32::min)).log10(),
                        dv_exact: lufs(ex) - li,
                        dv_louder: lufs(lo) - li,
                        peak_exact: 20.0 * peak(&e.out).log10(),
                        peak_louder: 20.0 * peak(&o.out).log10(),
                        true_peak_louder: true_peak_db(&o.out),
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
    let worst_curve_db = cells
        .iter()
        .flatten()
        .fold(0.0f64, |m, c| m.max(c.curve_db));
    let worst_rmse_db = cells
        .iter()
        .flatten()
        .fold(0.0f64, |m, c| m.max(c.curve_rmse));
    let worst_activity = cells
        .iter()
        .flatten()
        .fold(0.0f64, |m, c| m.max(c.activity));
    let worst_gr_db = cells
        .iter()
        .flatten()
        .fold(0.0f64, |m, c| m.max(c.max_gr_db));
    let worst_true_peak_db = cells
        .iter()
        .flatten()
        .fold(f64::NEG_INFINITY, |m, c| m.max(c.true_peak_louder));
    let worst_dist_db = dist.iter().fold(f64::NEG_INFINITY, |m, d| m.max(d.1));

    let curve_fail = worst_curve_db > CURVE_TOL_DB;
    let rmse_fail = worst_rmse_db > CURVE_TOL_DB;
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
    head(
        &mut r,
        &format!(
            "        ...1/6-oct curve RMSE vs EQ-only, dB (pass <= {CURVE_TOL_DB}) -> {}",
            if rmse_fail { "FAIL" } else { "PASS" }
        ),
    );
    table(&mut r, &|c| format!("{:.3}", c.curve_rmse));
    let lim = has_limiter(louder);
    let limiter_fail = lim && (worst_activity >= ACTIVITY_MAX || worst_gr_db > MAX_GR_BOUND_DB);
    let true_peak_fail = lim && worst_true_peak_db >= 0.0;
    head(
        &mut r,
        &format!(
            "PROOF 2 limiter transparency: % of blocks with GR > {ACTIVE_GR_DB} dB / max GR dB (pass < {}% and <= {MAX_GR_BOUND_DB} dB) -> {}",
            ACTIVITY_MAX * 100.0,
            if !lim {
                "no limiter in preset"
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
    head(
        &mut r,
        &format!(
            "        4x-oversampled true peak, dBTP (pass < 0.0 dBTP) -> {}",
            if true_peak_fail { "FAIL" } else { "PASS" }
        ),
    );
    table(&mut r, &|c| format!("{:+.2}", c.true_peak_louder));
    let dist_fail = worst_dist_db >= DIST_MAX_DB;
    let _ = write!(
        r,
        "\nPROOF 3 distortion: multitone gap power re tones, dB (pass exported < {DIST_MAX_DB}) -> {}\n{:<22}",
        if dist_fail { "FAIL" } else { "PASS" },
        "peak dBFS"
    );
    for l in levels {
        let _ = write!(r, "{l:>11.0}");
    }
    for (name, pick) in [("EQ-only (engine)", 0), ("exported preset", 1)] {
        let _ = write!(r, "\n{name:<22}");
        for d in &dist {
            let _ = write!(r, "{:>11.1}", if pick == 0 { d.0 } else { d.1 });
        }
    }
    r.push('\n');
    head(
        &mut r,
        "PROOF 4 signal loudness change, BS.1770 LU, output minus input: EQ-only",
    );
    table(&mut r, &|c| format!("{:+.2}", c.dv_exact));
    head(&mut r, "        exported preset");
    table(&mut r, &|c| format!("{:+.2}", c.dv_louder));
    head(&mut r, "        output sample peak dBFS: EQ-only");
    table(&mut r, &|c| format!("{:+.2}", c.peak_exact));
    head(&mut r, "        output sample peak dBFS: exported preset");
    table(&mut r, &|c| format!("{:+.2}", c.peak_louder));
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
    let mut verdicts = vec![(1, !curve_fail), (3, !dist_fail), (4, !rmse_fail)];
    if lim {
        verdicts.push((2, !limiter_fail && !true_peak_fail));
    }
    Proof {
        report: r,
        verdicts,
        curve_fail,
        rmse_fail,
        limiter_fail,
        true_peak_fail,
        worst_curve_db,
        worst_rmse_db,
        worst_activity,
        worst_gr_db,
        worst_true_peak_db,
        worst_dist_db,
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

#[test]
fn true_peak_meter_catches_intersample_peak() {
    // 12 kHz sine at 48 kHz sampled at 45°, 135°, 225°, 315°:
    // sample peak is cos(45°) = -3.0103 dBFS, true peak is 0.00 dBTP.
    let n = 4096;
    let x: Vec<f32> = (0..n)
        .flat_map(|i| {
            let v =
                (std::f64::consts::FRAC_PI_4 + i as f64 * std::f64::consts::FRAC_PI_2).sin() as f32;
            [v, v]
        })
        .collect();
    let sample_db = 20.0 * peak(&x).log10();
    let tp_db = true_peak_db(&x);
    assert!(
        (sample_db + 3.0103).abs() < 0.01,
        "sample peak was {sample_db:.3} dBFS"
    );
    assert!(
        tp_db.abs() < 0.05,
        "4x true peak must read ~0.00 dBTP, got {tp_db:.3}"
    );
}

// ------------------------------------------------ synthetic speakers (known truth)

struct SyntheticCase {
    name: &'static str,
    sims: [SimSystem; 2],
    channels: Vec<ChannelMeasurements>,
    decisions: Decisions,
}

fn sim_channel(sys: &SimSystem, name: &str, level_db: f64, spots: usize) -> ChannelMeasurements {
    let freqs = grid();
    let positions = (0..spots)
        .map(|s| {
            let mut spot_sys = sys.clone();
            for (k, r) in spot_sys.reflections.iter_mut().enumerate() {
                r.delay_s *= 1.0 + 0.13 * s as f64 * (k as f64 + 1.0);
            }
            freqs
                .iter()
                .map(|&f| 20.0 * spot_sys.true_response(f).norm().log10() + level_db)
                .collect()
        })
        .collect();
    ChannelMeasurements {
        name: name.into(),
        positions,
        weights: vec![1.0; spots],
    }
}

fn limits_with_bass_limit(cutoff_hz: f64) -> Limits {
    let mut l = Limits::new();
    for b in &mut l.bands {
        if b.hz <= cutoff_hz {
            b.clean_db = 0.0;
            b.bad_db = Some(0.0);
            b.why = Why::Distorts;
        } else {
            b.clean_db = CEILING_DB;
            b.bad_db = None;
            b.why = Why::Ceiling;
        }
    }
    l
}

fn limits_to_ceiling() -> Limits {
    let mut l = Limits::new();
    for b in &mut l.bands {
        b.clean_db = CEILING_DB;
        b.bad_db = None;
        b.why = Why::Ceiling;
    }
    l
}

/// Synthetic laptop speaker: 150 Hz 2nd-order bass roll-off, +6 dB 900 Hz bump,
/// -5 dB 4 kHz dip, -3 dB HF shelf, room modes, reflections, and low-end excursion limit.
fn synthetic_laptop_case() -> SyntheticCase {
    let mut left = SimSystem::laptop(RATE);
    left.nonlinearity = Some(Nonlinearity { c2: 0.01, c3: 0.01 });
    left.snr_db = None;
    let mut right = left.clone();
    right.room_modes = Cascade::from_specs(
        &[FilterSpec::Peaking {
            f0: 180.0,
            q: 4.0,
            gain_db: 7.0,
        }],
        RATE,
    );
    for r in &mut right.reflections {
        r.delay_s *= 1.37;
    }
    let channels = vec![
        sim_channel(&left, "Left", 0.0, 3),
        sim_channel(&right, "Right", -1.25, 3),
    ];
    let mut decisions = Decisions::for_scenario(ScenarioKind::Laptop);
    decisions.channel_mode = ChannelModeChoice::PerSpeaker;
    let lim = limits_with_bass_limit(150.0);
    decisions.set_proven(
        &[("Left".into(), lim.clone()), ("Right".into(), lim)],
        false,
    );
    SyntheticCase {
        name: "synthetic_laptop",
        sims: [left, right],
        channels,
        decisions,
    }
}

/// Cleaner full-range desk/monitor speaker: 45 Hz HP, mild +2.5 dB / -2.0 dB
/// midrange contour, gentle reflections, clean to +12 dB ceiling (no high-pass).
fn synthetic_cleaner_case() -> SyntheticCase {
    let mut left = SimSystem::flat(RATE);
    left.speaker = Cascade::from_specs(
        &[
            FilterSpec::Highpass { f0: 45.0, q: 0.7 },
            FilterSpec::Peaking {
                f0: 2_500.0,
                q: 1.5,
                gain_db: 2.5,
            },
            FilterSpec::Peaking {
                f0: 600.0,
                q: 1.5,
                gain_db: -2.0,
            },
        ],
        RATE,
    );
    left.reflections = vec![
        Reflection {
            delay_s: 4.2e-3,
            gain: 0.25,
        },
        Reflection {
            delay_s: 9.5e-3,
            gain: 0.15,
        },
    ];
    left.nonlinearity = Some(Nonlinearity {
        c2: 0.004,
        c3: 0.004,
    });
    let mut right = left.clone();
    right.room_modes = Cascade::from_specs(
        &[FilterSpec::Peaking {
            f0: 220.0,
            q: 3.0,
            gain_db: 2.0,
        }],
        RATE,
    );
    for r in &mut right.reflections {
        r.delay_s *= 1.29;
    }
    let channels = vec![
        sim_channel(&left, "Left", 0.0, 3),
        sim_channel(&right, "Right", -0.8, 3),
    ];
    let mut decisions = Decisions::for_scenario(ScenarioKind::StereoRoom);
    decisions.target = flatfield_app::TargetPreset::Laptop;
    decisions.channel_mode = ChannelModeChoice::PerSpeaker;
    let lim = limits_to_ceiling();
    decisions.set_proven(
        &[("Left".into(), lim.clone()), ("Right".into(), lim)],
        false,
    );
    SyntheticCase {
        name: "synthetic_cleaner",
        sims: [left, right],
        channels,
        decisions,
    }
}

/// Band-limited small laptop speaker: 4th-order 150 Hz HP (drops 20 dB below mid-band
/// around 85 Hz > 50 Hz, so `hp-everywhere` places a 24 dB/oct high-pass at ~38–40 Hz),
/// mild contour and reflections, low-end excursion limit.
fn synthetic_bandlimited_case() -> SyntheticCase {
    let mut left = SimSystem::flat(RATE);
    left.speaker = Cascade::from_specs(
        &[
            FilterSpec::Highpass {
                f0: 150.0,
                q: std::f64::consts::FRAC_1_SQRT_2,
            },
            FilterSpec::Highpass {
                f0: 150.0,
                q: std::f64::consts::FRAC_1_SQRT_2,
            },
            FilterSpec::Peaking {
                f0: 900.0,
                q: 2.0,
                gain_db: 5.0,
            },
            FilterSpec::Peaking {
                f0: 4_000.0,
                q: 2.5,
                gain_db: -4.0,
            },
            FilterSpec::HighShelf {
                f0: 10_000.0,
                q: 0.7,
                gain_db: -2.0,
            },
        ],
        RATE,
    );
    left.reflections = vec![
        Reflection {
            delay_s: 1.3e-3,
            gain: 0.3,
        },
        Reflection {
            delay_s: 4.1e-3,
            gain: 0.2,
        },
    ];
    left.nonlinearity = Some(Nonlinearity {
        c2: 0.008,
        c3: 0.008,
    });
    let mut right = left.clone();
    right.room_modes = Cascade::from_specs(
        &[FilterSpec::Peaking {
            f0: 210.0,
            q: 3.5,
            gain_db: 4.5,
        }],
        RATE,
    );
    for r in &mut right.reflections {
        r.delay_s *= 1.31;
    }
    let channels = vec![
        sim_channel(&left, "Left", 0.0, 3),
        sim_channel(&right, "Right", -1.0, 3),
    ];
    let mut decisions = Decisions::for_scenario(ScenarioKind::Laptop);
    decisions.channel_mode = ChannelModeChoice::PerSpeaker;
    let lim = limits_with_bass_limit(150.0);
    decisions.set_proven(
        &[("Left".into(), lim.clone()), ("Right".into(), lim)],
        false,
    );
    SyntheticCase {
        name: "synthetic_bandlimited",
        sims: [left, right],
        channels,
        decisions,
    }
}

fn solve_low_ends(
    solved: &SolvedReview,
    correction: &Correction,
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Vec<f64> {
    let low_ends: Vec<f64> = solved.regions.iter().map(|r| r.playable_low_hz).collect();
    let eq_gain = |ch: usize, freq_hz: f64| {
        let idx = ch.min(correction.channels.len().saturating_sub(1));
        let filters = if correction.channels.is_empty() {
            correction.shared.clone()
        } else {
            correction.filters_for(idx)
        };
        let trim = correction.channels.get(idx).map_or(0.0, |c| c.gain_db);
        let cascade = Cascade::from_specs(&filters, RATE);
        flatfield_dsp::response::db(cascade.response(freq_hz)) + trim
    };
    let needed_at = |hp: &[f64]| {
        let written = flatfield_export::output_gain(correction, hp, speaker).limited_db;
        solved.regions.iter().enumerate().all(|(ch, r)| {
            let limits = solved.decisions.limits_for(&r.name);
            let boost = limits
                .bands
                .iter()
                .filter(|b| b.hz <= r.lf_cutoff_hz && b.bad_db.is_some())
                .map(|b| eq_gain(ch, b.hz))
                .fold(eq_gain(ch, r.lf_cutoff_hz), f64::max);
            let drive = low_end_drive_db(boost, written);
            high_pass_low_end(&solved.freqs, r, &limits, drive).is_some()
        })
    };
    if !low_ends.is_empty() && needed_at(&[]) && needed_at(&low_ends) {
        low_ends
    } else {
        Vec::new()
    }
}

struct FormatExport {
    profile: Profile,
    correction: Correction,
    files: Vec<PathBuf>,
}

struct ExportedCase {
    case: SyntheticCase,
    solved: SolvedReview,
    speaker: flatfield_dsp::volume::Speaker,
    low_ends: Vec<f64>,
    ee: FormatExport,
    ee_json: Value,
    eq_only_json: Value,
    pipewire: FormatExport,
    camilladsp: FormatExport,
    equalizer_apo: FormatExport,
    irs_path: PathBuf,
    dir: PathBuf,
}

fn export_one(
    profile: &Profile,
    raw: &Correction,
    low_ends: &[f64],
    speaker: Option<&flatfield_dsp::volume::Speaker>,
    dir: &Path,
    label: &str,
) -> FormatExport {
    let correction = with_output_gain(raw, profile, low_ends, speaker);
    let files = export_preset(&correction, profile, dir, Some(label), low_ends, speaker)
        .unwrap_or_else(|e| panic!("{label} {}: {e}", profile.id));
    let report = verify_with_high_pass(&correction, profile, &files, low_ends)
        .unwrap_or_else(|e| panic!("{label} {} verify: {e}", profile.id));
    assert!(
        report.passed,
        "{label} {} round-trip verify failed: {report:?}",
        profile.id
    );
    FormatExport {
        profile: profile.clone(),
        correction,
        files,
    }
}

fn solve_and_export(case: SyntheticCase, tag: &str) -> ExportedCase {
    let dir = tmp_dir().join(format!("{tag}_{}_{}", case.name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("export dir");
    let solved = compute_solve(&case.decisions, &case.channels);
    let profiles = builtin_profiles();
    let find_prof = |id: &str| {
        profiles
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing profile {id}"))
            .clone()
    };
    let p_ee = find_prof("easyeffects");
    let p_pw = find_prof("pipewire");
    let p_cdsp = find_prof("camilladsp");
    let p_apo = find_prof("equalizer-apo");
    let p_conv = find_prof("convolver");
    let realized = realize_profiles(
        &solved,
        &[
            p_ee.clone(),
            p_pw.clone(),
            p_cdsp.clone(),
            p_apo.clone(),
            p_conv.clone(),
        ],
    );
    let speaker = measured_speaker(&solved.freqs, &solved.regions).expect("stereo spots match");
    let low_ends = solve_low_ends(&solved, &realized["easyeffects"].correction, Some(&speaker));
    let label = format!("{} – {}", case.name, solved.curve().name());

    let ee = export_one(
        &p_ee,
        &realized["easyeffects"].correction,
        &low_ends,
        Some(&speaker),
        &dir.join("ee"),
        &label,
    );
    let ee_json = load_preset(ee.files[0].to_str().unwrap());
    let eq_only_json = eq_only_preset(&ee_json);
    let pipewire = export_one(
        &p_pw,
        &realized["pipewire"].correction,
        &low_ends,
        Some(&speaker),
        &dir.join("pw"),
        &label,
    );
    let camilladsp = export_one(
        &p_cdsp,
        &realized["camilladsp"].correction,
        &low_ends,
        Some(&speaker),
        &dir.join("cdsp"),
        &label,
    );
    let equalizer_apo = export_one(
        &p_apo,
        &realized["equalizer-apo"].correction,
        &low_ends,
        Some(&speaker),
        &dir.join("apo"),
        &label,
    );
    let convolver = export_one(
        &p_conv,
        &realized["convolver"].correction,
        &low_ends,
        Some(&speaker),
        &dir.join("conv"),
        &label,
    );
    let irs_path = convolver
        .files
        .iter()
        .find(|p| p.extension().is_some_and(|e| e == "irs"))
        .expect("convolver export must write .irs file")
        .clone();

    ExportedCase {
        case,
        solved,
        speaker,
        low_ends,
        ee,
        ee_json,
        eq_only_json,
        pipewire,
        camilladsp,
        equalizer_apo,
        irs_path,
        dir,
    }
}

fn eq_only_preset(exported: &Value) -> Value {
    let mut v = exported.clone();
    let out = v["output"].as_object_mut().expect("output object");
    out.remove("filter#0");
    out.remove("limiter#0");
    if let Some(order) = out.get_mut("plugins_order").and_then(Value::as_array_mut) {
        order.retain(|item| {
            let s = item.as_str().unwrap_or("");
            !s.starts_with("filter#") && !s.starts_with("limiter#")
        });
    }
    v
}

// ------------------------------------------------ speaker ΔV & distortion floor

fn interp_bins(freqs: &[f64], db: &[f64], n: usize) -> Vec<f64> {
    let mut j = 0;
    (0..=n / 2)
        .map(|k| {
            let f = k as f64 * RATE / n as f64;
            while j + 1 < freqs.len() && freqs[j + 1] < f {
                j += 1;
            }
            if f <= freqs[0] || freqs.len() == 1 {
                db[0]
            } else if j + 1 >= freqs.len() {
                db[db.len() - 1]
            } else {
                let t = (f / freqs[j]).ln() / (freqs[j + 1] / freqs[j]).ln();
                db[j] + t.clamp(0.0, 1.0) * (db[j + 1] - db[j])
            }
        })
        .collect()
}

fn min_phase_response(db_bins: &[f64], n: usize) -> Vec<Complex64> {
    let ln: Vec<Complex64> = db_bins
        .iter()
        .map(|d| Complex64::new(d * std::f64::consts::LN_10 / 20.0, 0.0))
        .collect();
    let mut c = irfft(&ln, n);
    for v in &mut c[1..n / 2] {
        *v *= 2.0;
    }
    c[n / 2 + 1..].iter_mut().for_each(|v| *v = 0.0);
    rfft(&c, n).iter().map(|v| v.exp()).collect()
}

/// Spot-weighted BS.1770 LUFS ΔV through `speaker`:
/// `LUFS(speaker(output)) - LUFS(speaker(input))`, returning `(left_lu, right_lu, sound_lu)`.
fn speaker_delta_v(
    input: &[f32],
    output: &[f32],
    speaker: &flatfield_dsp::volume::Speaker,
) -> (f64, f64, f64) {
    let frames = (input.len() / 2).min(output.len() / 2);
    let n = frames.next_power_of_two().max(8);
    let mut in_spec = [Vec::new(), Vec::new()];
    let mut out_spec = [Vec::new(), Vec::new()];
    for ch in 0..2 {
        let xi: Vec<f64> = (0..frames).map(|i| f64::from(input[2 * i + ch])).collect();
        let xo: Vec<f64> = (0..frames).map(|i| f64::from(output[2 * i + ch])).collect();
        in_spec[ch] = rfft(&xi, n);
        out_spec[ch] = rfft(&xo, n);
    }
    let apply = |spec: &[Complex64], h: &[Complex64]| -> Vec<f64> {
        let p: Vec<Complex64> = spec.iter().zip(h).map(|(x, h)| x * h).collect();
        let mut y = irfft(&p, n);
        y.truncate(frames);
        y
    };
    let loud = |chans: &[&[f64]]| flatfield_dsp::lufs::integrated(chans, RATE).unwrap_or(-70.0);
    let (mut l_sum, mut r_sum, mut s_sum, mut w_sum) = (0.0, 0.0, 0.0, 0.0);
    for spot in &speaker.spots {
        let mut before = [Vec::new(), Vec::new()];
        let mut after = [Vec::new(), Vec::new()];
        for ch in 0..2 {
            let r = &spot.response_db[ch.min(spot.response_db.len() - 1)];
            let mean = r.iter().sum::<f64>() / r.len().max(1) as f64;
            let norm: Vec<f64> = r.iter().map(|d| d - mean).collect();
            let h = min_phase_response(&interp_bins(&speaker.freqs_hz, &norm, n), n);
            before[ch] = apply(&in_spec[ch], &h);
            after[ch] = apply(&out_spec[ch], &h);
        }
        l_sum += spot.weight * (loud(&[&after[0]]) - loud(&[&before[0]]));
        r_sum += spot.weight * (loud(&[&after[1]]) - loud(&[&before[1]]));
        s_sum += spot.weight * (loud(&[&after[0], &after[1]]) - loud(&[&before[0], &before[1]]));
        w_sum += spot.weight;
    }
    (l_sum / w_sum, r_sum / w_sum, s_sum / w_sum)
}

fn speaker_distortion_floor_db(sims: &[SimSystem; 2], mt: &[f32], bins: &[usize]) -> f64 {
    let full_scale = at_peak(mt, 0.0);
    let mono: Vec<f64> = full_scale
        .iter()
        .step_by(2)
        .map(|v| f64::from(*v))
        .collect();
    let mut chans = [Vec::new(), Vec::new()];
    for ch in 0..2 {
        let lat = (sims[ch].latency_s * RATE).round() as usize;
        let y = sims[ch].run(&mono, lat + 4096);
        chans[ch] = y[lat..lat + mono.len()].to_vec();
    }
    let inter = interleave(&chans[0], &chans[1]);
    distortion_db(&inter, bins)
}

// ------------------------------------------------ format parsers & convolution (Proof 5)

struct ParsedChannel {
    gain_db: f64,
    delay_ms: f64,
    filters: Vec<FilterSpec>,
}

struct ParsedChain {
    preamp_db: f64,
    channels: Vec<ParsedChannel>,
}

fn parse_pipewire_conf(path: &Path) -> ParsedChain {
    let text = std::fs::read_to_string(path).unwrap();
    let mut preamp_db = 0.0;
    for line in text.lines() {
        if let Some((_, rest)) = line.split_once("Preamp:") {
            preamp_db = rest
                .trim()
                .trim_end_matches("dB")
                .trim()
                .parse()
                .unwrap_or(0.0);
            break;
        }
    }
    #[derive(Default)]
    struct Node {
        name: String,
        label: String,
        kv: std::collections::BTreeMap<String, f64>,
    }
    let mut nodes = Vec::new();
    let mut cur: Option<Node> = None;
    let mut in_control = false;
    for raw in text.lines() {
        let t = raw.trim();
        if t.starts_with("name = ") && !t.contains("libpipewire") {
            cur = Some(Node {
                name: t.trim_start_matches("name = ").trim().to_string(),
                ..Default::default()
            });
            in_control = false;
        } else if let Some(n) = cur.as_mut() {
            if t.starts_with("label = ") {
                n.label = t.trim_start_matches("label = ").trim().to_string();
            } else if t.starts_with("control = {") {
                in_control = true;
            } else if in_control && t == "}" {
                in_control = false;
            } else if in_control && let Some((k, v)) = t.split_once('=') {
                let k = k.trim().trim_matches('"').to_string();
                let v = v.trim().trim_matches('"').parse::<f64>().unwrap();
                n.kv.insert(k, v);
            } else if t == "}" && !in_control {
                nodes.push(cur.take().unwrap());
            }
        }
    }
    let mut chs = [
        ParsedChannel {
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        },
        ParsedChannel {
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        },
    ];
    for n in nodes {
        let idx = if n.name.starts_with("fr_") {
            1
        } else if n.name.starts_with("fl_") {
            0
        } else {
            continue;
        };
        match n.label.as_str() {
            "mixer" => {
                let total_db = 20.0 * n.kv["Gain 1"].log10();
                chs[idx].gain_db = total_db - preamp_db;
            }
            "bq_peaking" => chs[idx].filters.push(FilterSpec::Peaking {
                f0: n.kv["Freq"],
                q: n.kv["Q"],
                gain_db: n.kv["Gain"],
            }),
            "bq_lowshelf" => chs[idx].filters.push(FilterSpec::LowShelf {
                f0: n.kv["Freq"],
                q: n.kv["Q"],
                gain_db: n.kv["Gain"],
            }),
            "bq_highshelf" => chs[idx].filters.push(FilterSpec::HighShelf {
                f0: n.kv["Freq"],
                q: n.kv["Q"],
                gain_db: n.kv["Gain"],
            }),
            "bq_highpass" => chs[idx].filters.push(FilterSpec::Highpass {
                f0: n.kv["Freq"],
                q: n.kv["Q"],
            }),
            "delay" => chs[idx].delay_ms = n.kv["Delay (s)"] * 1000.0,
            "copy" => {}
            other => panic!("unexpected pipewire label {other}"),
        }
    }
    ParsedChain {
        preamp_db,
        channels: chs.into(),
    }
}

fn parse_camilladsp_yml(path: &Path) -> ParsedChain {
    let text = std::fs::read_to_string(path).unwrap();
    #[derive(Default)]
    struct Def {
        kind: String,
        params: std::collections::BTreeMap<String, String>,
    }
    let mut defs = std::collections::BTreeMap::<String, Def>::new();
    let mut section = "";
    let mut cur_name = String::new();
    let mut in_params = false;
    let mut steps: Vec<(Vec<usize>, Vec<String>)> = Vec::new();
    let mut cur_step: Option<(Vec<usize>, Vec<String>)> = None;
    let mut in_names = false;
    for raw in text.lines() {
        let stripped = raw.split('#').next().unwrap_or("");
        let t = stripped.trim();
        if t.is_empty() || t == "---" {
            continue;
        }
        let indent = stripped.len() - stripped.trim_start().len();
        if indent == 0 {
            if let Some(s) = cur_step.take() {
                steps.push(s);
            }
            in_params = false;
            in_names = false;
            section = match t {
                "filters:" => "filters",
                "pipeline:" => "pipeline",
                _ => "",
            };
            continue;
        }
        if section == "filters" {
            if indent == 2 && t.ends_with(':') {
                cur_name = t.trim_end_matches(':').to_string();
                defs.insert(cur_name.clone(), Def::default());
                in_params = false;
            } else if indent == 4 && t == "parameters:" {
                in_params = true;
            } else if indent == 4
                && let Some(v) = t.strip_prefix("type:")
            {
                defs.get_mut(&cur_name).unwrap().kind = v.trim().to_string();
            } else if in_params
                && indent == 6
                && let Some((k, v)) = t.split_once(':')
            {
                defs.get_mut(&cur_name)
                    .unwrap()
                    .params
                    .insert(k.trim().to_string(), v.trim().to_string());
            }
        } else if section == "pipeline" {
            if t.starts_with("- type:") {
                if let Some(s) = cur_step.take() {
                    steps.push(s);
                }
                cur_step = Some((Vec::new(), Vec::new()));
                in_names = false;
            } else if let Some(s) = cur_step.as_mut() {
                if let Some(rest) = t.strip_prefix("channels:") {
                    let inner = rest.trim().trim_start_matches('[').trim_end_matches(']');
                    s.0 = inner
                        .split(',')
                        .filter_map(|x| x.trim().parse().ok())
                        .collect();
                    in_names = false;
                } else if t == "names:" {
                    in_names = true;
                } else if in_names && let Some(name) = t.strip_prefix("- ") {
                    s.1.push(name.trim().to_string());
                }
            }
        }
    }
    if let Some(s) = cur_step.take() {
        steps.push(s);
    }
    let mut chs = [
        ParsedChannel {
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        },
        ParsedChannel {
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        },
    ];
    let mut preamp_db = 0.0;
    for (channels, names) in steps {
        let is_global = channels.len() > 1;
        for name in names {
            let d = &defs[&name];
            match d.kind.as_str() {
                "Gain" => {
                    let g: f64 = d.params["gain"].parse().unwrap();
                    if is_global && name == "preamp" {
                        preamp_db += g;
                    } else {
                        for &c in &channels {
                            chs[c].gain_db += g;
                        }
                    }
                }
                "Delay" => {
                    let ms: f64 = d.params["delay"].parse().unwrap();
                    for &c in &channels {
                        chs[c].delay_ms += ms;
                    }
                }
                "Biquad" => {
                    let f0: f64 = d.params["freq"].parse().unwrap();
                    let q: f64 = d.params["q"].parse().unwrap();
                    let spec = match d.params["type"].as_str() {
                        "Peaking" => FilterSpec::Peaking {
                            f0,
                            q,
                            gain_db: d.params["gain"].parse().unwrap(),
                        },
                        "Lowshelf" => FilterSpec::LowShelf {
                            f0,
                            q,
                            gain_db: d.params["gain"].parse().unwrap(),
                        },
                        "Highshelf" => FilterSpec::HighShelf {
                            f0,
                            q,
                            gain_db: d.params["gain"].parse().unwrap(),
                        },
                        "Highpass" => FilterSpec::Highpass { f0, q },
                        other => panic!("unexpected camilladsp biquad {other}"),
                    };
                    for &c in &channels {
                        chs[c].filters.push(spec);
                    }
                }
                other => panic!("unexpected camilladsp filter {other}"),
            }
        }
    }
    ParsedChain {
        preamp_db,
        channels: chs.into(),
    }
}

fn parse_equalizer_apo_txt(path: &Path) -> ParsedChain {
    let text = std::fs::read_to_string(path).unwrap();
    let mut preamp_db = 0.0;
    let mut shared = Vec::new();
    let mut chs = [
        ParsedChannel {
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        },
        ParsedChannel {
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        },
    ];
    let mut active: Option<usize> = None;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Channel:") {
            let tok = rest.trim().to_ascii_uppercase();
            active = match tok.as_str() {
                "L" | "LEFT" => Some(0),
                "R" | "RIGHT" => Some(1),
                "ALL" => None,
                other => panic!("unexpected APO channel {other}"),
            };
        } else if let Some(rest) = line.strip_prefix("Preamp:") {
            let g: f64 = rest.split_whitespace().next().unwrap().parse().unwrap();
            match active {
                None => preamp_db += g,
                Some(c) => chs[c].gain_db += g,
            }
        } else if let Some(rest) = line.strip_prefix("Delay:") {
            let ms: f64 = rest.split_whitespace().next().unwrap().parse().unwrap();
            match active {
                None => {
                    chs[0].delay_ms += ms;
                    chs[1].delay_ms += ms;
                }
                Some(c) => chs[c].delay_ms += ms,
            }
        } else if line.starts_with("Filter") {
            let (_, rest) = line.split_once(':').unwrap();
            let toks: Vec<&str> = rest.split_whitespace().collect();
            assert_eq!(toks[0], "ON");
            let kind = toks[1];
            let f0: f64 = toks[toks.iter().position(|t| *t == "Fc").unwrap() + 1]
                .parse()
                .unwrap();
            let q: f64 = toks[toks.iter().position(|t| *t == "Q").unwrap() + 1]
                .parse()
                .unwrap();
            let spec = match kind {
                "HPQ" => FilterSpec::Highpass { f0, q },
                "PK" => FilterSpec::Peaking {
                    f0,
                    q,
                    gain_db: toks[toks.iter().position(|t| *t == "Gain").unwrap() + 1]
                        .parse()
                        .unwrap(),
                },
                "LSC" => FilterSpec::LowShelf {
                    f0,
                    q,
                    gain_db: toks[toks.iter().position(|t| *t == "Gain").unwrap() + 1]
                        .parse()
                        .unwrap(),
                },
                "HSC" => FilterSpec::HighShelf {
                    f0,
                    q,
                    gain_db: toks[toks.iter().position(|t| *t == "Gain").unwrap() + 1]
                        .parse()
                        .unwrap(),
                },
                other => panic!("unexpected APO filter {other}"),
            };
            match active {
                None => shared.push(spec),
                Some(c) => chs[c].filters.push(spec),
            }
        }
    }
    for ch in &mut chs {
        let mut all = shared.clone();
        all.extend(ch.filters.iter().copied());
        ch.filters = all;
    }
    ParsedChain {
        preamp_db,
        channels: chs.into(),
    }
}

fn check_parsed_matches_read_back(exp: &FormatExport, parsed: &ParsedChain) {
    let freqs = flatfield_export::log_grid_48ppo(20.0, 20_000.0);
    let names = vec!["Left".to_string(), "Right".to_string()];
    let back = read_back_response_db(&exp.profile, &exp.files, &names, &freqs)
        .expect("read_back_response_db");
    for (ci, ch) in parsed.channels.iter().enumerate() {
        let cascade = Cascade::from_specs(&ch.filters, RATE);
        let gain_db = parsed.preamp_db + ch.gain_db;
        let max_err = freqs
            .iter()
            .zip(&back[ci])
            .map(|(&f, &b)| {
                let got = 20.0 * cascade.response(f).norm().log10() + gain_db;
                (got - b).abs()
            })
            .fold(0.0f64, f64::max);
        assert!(
            max_err < 0.01,
            "{} ch{ci} parsed cascade vs read_back differed by {max_err:.4} dB",
            exp.profile.id
        );
    }
}

fn render_parsed_chain(chain: &ParsedChain, input: &[f32]) -> Vec<f32> {
    let frames = input.len() / 2;
    let total = frames + TAIL;
    let mut chans = [vec![0.0f64; total], vec![0.0f64; total]];
    for ch in 0..2 {
        let c = &chain.channels[ch];
        let g = db_lin(chain.preamp_db + c.gain_db);
        let delay_samples = ((c.delay_ms / 1000.0) * RATE).round() as usize;
        for i in 0..frames {
            chans[ch][i + delay_samples] = f64::from(input[2 * i + ch]) * g;
        }
        let cascade = Cascade::from_specs(&c.filters, RATE);
        cascade.process(&mut chans[ch]);
    }
    interleave(&chans[0], &chans[1])
}

fn direct_convolve_stereo(input: &[f32], ir: &[Vec<f64>]) -> Vec<f32> {
    let frames = input.len() / 2;
    let conv_len = frames + ir[0].len() - 1;
    let n = conv_len.next_power_of_two();
    let mut out = [Vec::new(), Vec::new()];
    for ch in 0..2 {
        let sig: Vec<f64> = (0..frames).map(|i| f64::from(input[2 * i + ch])).collect();
        let sx = rfft(&sig, n);
        let sh = rfft(&ir[ch], n);
        let prod: Vec<Complex64> = sx.iter().zip(&sh).map(|(a, b)| a * b).collect();
        let mut y = irfft(&prod, n);
        y.truncate(conv_len);
        out[ch] = y;
    }
    interleave(&out[0], &out[1])
}

// ------------------------------------------------ Proofs 1–6 on synthetic speakers

#[test]
fn proofs_1_to_4_synthetic_speakers() {
    let Some(host) = host() else { return };
    let sigs = signals(true);
    let (mt, bins) = multitone();

    let mut failures: Vec<String> = Vec::new();
    for case in [
        synthetic_laptop_case(),
        synthetic_cleaner_case(),
        synthetic_bandlimited_case(),
    ] {
        let exp = solve_and_export(case, "p14");
        let gain_info =
            flatfield_export::output_gain(&exp.ee.correction, &exp.low_ends, Some(&exp.speaker));
        println!(
            "\n==================== {} ({}, low_ends {:?}, preamp {:+.2} dB, limited_by: {}) ====================",
            exp.case.name,
            exp.solved.curve().name(),
            exp.low_ends
                .iter()
                .map(|x| (x * 10.0).round() / 10.0)
                .collect::<Vec<_>>(),
            exp.ee.correction.preamp_db,
            gain_info.limited_by
        );
        for pr in &gain_info.programs {
            println!(
                "  volume::programs[{:<23}]: in_pk={:+.2} dBTP, act={:.3}%, max_gr={:.2} dB, out_tp={:+.2} dBTP",
                pr.work.signal,
                pr.work.input_peak_db,
                pr.work.active_share * 100.0,
                pr.work.max_reduction_db,
                pr.true_peak_db
            );
        }
        let ee_chain = chain_from_preset(&exp.ee_json);
        let eq_chain = chain_from_preset(&exp.eq_only_json);
        let spk_floor_db = speaker_distortion_floor_db(&exp.case.sims, &mt, &bins);

        let p = run_proof(host, &eq_chain, &ee_chain, &sigs, &LEVELS);
        println!("{}", p.report);
        println!(
            "PROOF 3 synthetic speaker distortion floor (multitone @ 0 dBFS): {spk_floor_db:.1} dB (exported worst {:.1} dB)",
            p.worst_dist_db
        );

        // Proof 4: BS.1770 LUFS ΔV through the synthetic speaker itself (per speaker L/R and sound)
        // evaluated at -16 dBFS (nominal program) and 0 dBFS (full scale).
        let mut dv_report = String::from(
            "\nPROOF 4 speaker loudness ΔV, BS.1770 LU (speaker + exported chain minus uncorrected speaker):\nsignal                 @ -16 dBFS (L / R / Sound)      @ 0 dBFS (L / R / Sound)\n",
        );
        for s in &sigs {
            let in16 = at_peak(&s.data, -16.0);
            let out16 = run_chain(host, &ee_chain, &in16);
            let out16_aligned = &out16.out[2 * out16.latency..2 * out16.latency + in16.len()];
            let (l16, r16, s16) = speaker_delta_v(&in16, out16_aligned, &exp.speaker);

            let in0 = at_peak(&s.data, 0.0);
            let out0 = run_chain(host, &ee_chain, &in0);
            let out0_aligned = &out0.out[2 * out0.latency..2 * out0.latency + in0.len()];
            let (l0, r0, s0) = speaker_delta_v(&in0, out0_aligned, &exp.speaker);
            let _ = writeln!(
                dv_report,
                "{:<22} {:>+6.2} / {:>+6.2} / {:>+6.2} LU      {:>+6.2} / {:>+6.2} / {:>+6.2} LU",
                s.name, l16, r16, s16, l0, r0, s0
            );
        }
        println!("{dv_report}");

        println!(
            "SUMMARY {}: P1 worst_curve={:.4} dB (<= {CURVE_TOL_DB}), P2 worst_act={:.3}% (< 1%), worst_gr={:.2} dB (<= {MAX_GR_BOUND_DB}), worst_tp={:+.2} dBTP (< 0), P3 worst_dist={:.1} dB (< {DIST_MAX_DB} & < {spk_floor_db:.1}), P4 worst_rmse={:.4} dB (<= {CURVE_TOL_DB})",
            exp.case.name,
            p.worst_curve_db,
            p.worst_activity * 100.0,
            p.worst_gr_db,
            p.worst_true_peak_db,
            p.worst_dist_db,
            p.worst_rmse_db
        );

        let _ = std::fs::remove_dir_all(&exp.dir);
        if p.curve_fail {
            failures.push(format!(
                "{}: Proof 1 failed (worst 1/6-oct band dev {:.4} dB > {CURVE_TOL_DB})",
                exp.case.name, p.worst_curve_db
            ));
        }
        if p.limiter_fail {
            failures.push(format!(
                "{}: Proof 2 limiter transparency failed (act {:.2}%, max GR {:.2} dB)",
                exp.case.name,
                p.worst_activity * 100.0,
                p.worst_gr_db
            ));
        }
        if p.true_peak_fail {
            failures.push(format!(
                "{}: Proof 2 true peak failed (worst {:+.2} dBTP >= 0)",
                exp.case.name, p.worst_true_peak_db
            ));
        }
        if p.worst_dist_db >= DIST_MAX_DB || p.worst_dist_db >= spk_floor_db {
            failures.push(format!(
                "{}: Proof 3 failed (exported {:.1} dB vs limit {DIST_MAX_DB} / speaker {spk_floor_db:.1})",
                exp.case.name, p.worst_dist_db
            ));
        }
        if p.rmse_fail {
            failures.push(format!(
                "{}: Proof 4 curve RMSE failed (worst {:.4} dB > {CURVE_TOL_DB})",
                exp.case.name, p.worst_rmse_db
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "Proofs 1-4 failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn proof_5_all_formats_and_irs_direct_convolution() {
    let sigs = signals(true);

    for case in [
        synthetic_laptop_case(),
        synthetic_cleaner_case(),
        synthetic_bandlimited_case(),
    ] {
        let exp = solve_and_export(case, "p5");

        println!(
            "\n==================== PROOF 5: {} ====================",
            exp.case.name
        );

        // 5a: Non-limiter formats (PipeWire, CamillaDSP, Equalizer APO) at 0 dBFS.
        let formats: [(&str, &FormatExport, ParsedChain); 3] = [
            (
                "PipeWire",
                &exp.pipewire,
                parse_pipewire_conf(&exp.pipewire.files[0]),
            ),
            (
                "CamillaDSP",
                &exp.camilladsp,
                parse_camilladsp_yml(&exp.camilladsp.files[0]),
            ),
            (
                "Equalizer APO",
                &exp.equalizer_apo,
                parse_equalizer_apo_txt(&exp.equalizer_apo.files[0]),
            ),
        ];

        println!(
            "\nNon-limiter formats @ 0 dBFS:\n{:<14} {:<22} {:>10} {:>10} {:>24}",
            "format", "signal", "peak dBFS", "peak dBTP", "ΔV (L / R / Sound LU)"
        );
        for (fname, fexp, parsed) in &formats {
            check_parsed_matches_read_back(fexp, parsed);
            for s in &sigs {
                let input = at_peak(&s.data, 0.0);
                let out = render_parsed_chain(parsed, &input);
                let pk_dbfs = 20.0 * peak(&out).log10();
                let pk_dbtp = true_peak_db(&out);
                let (l_lu, r_lu, snd_lu) =
                    speaker_delta_v(&input, &out[..input.len()], &exp.speaker);
                println!(
                    "{:<14} {:<22} {:>+10.2} {:>+10.2}   {:>+6.2} / {:>+6.2} / {:>+6.2}",
                    fname, s.name, pk_dbfs, pk_dbtp, l_lu, r_lu, snd_lu
                );
                assert!(
                    pk_dbfs < 0.0,
                    "{} {fname} {} sample peak {pk_dbfs:+.2} dBFS >= 0",
                    exp.case.name,
                    s.name
                );
                assert!(
                    pk_dbtp < 0.0,
                    "{} {fname} {} true peak {pk_dbtp:+.2} dBTP >= 0",
                    exp.case.name,
                    s.name
                );
            }
        }

        // 5b: Convolver .irs WAV direct convolution against all test signals at 0 dBFS.
        let (irs_fs, ir_samples) = fir::read_wav(&exp.irs_path).expect("read .irs WAV");
        assert_eq!(irs_fs, RATE as u32);
        assert_eq!(ir_samples.len(), 2);
        assert_eq!(ir_samples[0].len(), 32_768);

        println!(
            "\nConvolver .irs direct convolution ({} taps @ {irs_fs} Hz) vs EQ-only @ 0 dBFS:\n{:<22} {:>10} {:>10} {:>10} {:>10} {:>10} {:>22}",
            ir_samples[0].len(),
            "signal",
            "max |dB|",
            "band Hz",
            "RMSE dB",
            "peak dBFS",
            "peak dBTP",
            "ΔV (L / R / Sound LU)"
        );
        for s in &sigs {
            let input = at_peak(&s.data, 0.0);
            let n = input.len();
            let conv_out = direct_convolve_stereo(&input, &ir_samples);
            let pk_dbfs = 20.0 * peak(&conv_out).log10();
            let pk_dbtp = true_peak_db(&conv_out);
            let span = (n + 2 * TAIL).min(conv_out.len());
            let conv_ltas = ltas(&conv_out[..span]);

            let eq_all = render_parsed_chain(&formats[0].2, &input);
            let eq_ltas = ltas(&eq_all);

            let (worst_db, worst_hz, rmse_db) = curve_stats(&eq_ltas, &conv_ltas, 20.0);
            let (l_lu, r_lu, snd_lu) = speaker_delta_v(&input, &conv_out[..n], &exp.speaker);
            println!(
                "{:<22} {:>10.4} {:>10.0} {:>10.4} {:>+10.2} {:>+10.2}   {:>+6.2} / {:>+6.2} / {:>+6.2}",
                s.name, worst_db, worst_hz, rmse_db, pk_dbfs, pk_dbtp, l_lu, r_lu, snd_lu
            );
            assert!(
                worst_db <= CURVE_TOL_DB,
                "{} .irs {} LTAS max diff {worst_db:.4} dB @ {worst_hz:.0} Hz > {CURVE_TOL_DB}",
                exp.case.name,
                s.name
            );
            assert!(
                rmse_db <= CURVE_TOL_DB,
                "{} .irs {} LTAS RMSE {rmse_db:.4} dB > {CURVE_TOL_DB}",
                exp.case.name,
                s.name
            );
            assert!(
                pk_dbfs < 0.0,
                "{} .irs {} sample peak {pk_dbfs:+.2} dBFS >= 0",
                exp.case.name,
                s.name
            );
            assert!(
                pk_dbtp < 0.0,
                "{} .irs {} true peak {pk_dbtp:+.2} dBTP >= 0",
                exp.case.name,
                s.name
            );
        }

        let _ = std::fs::remove_dir_all(&exp.dir);
    }
}

#[test]
fn proof_6_golden_limiter_settings() {
    let laptop = solve_and_export(synthetic_laptop_case(), "p6");
    let cleaner = solve_and_export(synthetic_cleaner_case(), "p6");
    let bandlimited = solve_and_export(synthetic_bandlimited_case(), "p6");

    for (exp, expect_hp) in [(&laptop, false), (&cleaner, false), (&bandlimited, true)] {
        let out = &exp.ee_json["output"];
        let lim = &out["limiter#0"];
        let eq = &out["equalizer#0"];
        let order = out["plugins_order"].as_array().unwrap();
        let expected_order = if expect_hp {
            serde_json::json!(["equalizer#0", "filter#0", "limiter#0"])
        } else {
            serde_json::json!(["equalizer#0", "limiter#0"])
        };
        assert_eq!(
            order,
            expected_order.as_array().unwrap(),
            "{}",
            exp.case.name
        );
        assert_eq!(lim["threshold"].as_f64(), Some(LIMITER_THRESHOLD_DB));
        assert_eq!(lim["mode"].as_str(), Some("Herm Thin"));
        assert_eq!(lim["oversampling"].as_str(), Some(LIMITER_OVERSAMPLING));
        assert_eq!(lim["attack"].as_f64(), Some(5.0));
        assert_eq!(lim["lookahead"].as_f64(), Some(5.0));
        assert_eq!(lim["release"].as_f64(), Some(10.0));
        assert_eq!(lim["stereo-link"].as_f64(), Some(100.0));
        assert_eq!(lim["gain-boost"].as_bool(), Some(false));
        assert_eq!(lim["alr"].as_bool(), Some(false));
        assert_eq!(lim["dithering"].as_str(), Some("None"));
        assert_eq!(lim["sidechain-type"].as_str(), Some("Internal"));
        assert_eq!(lim["input-gain"].as_f64(), Some(0.0));
        assert_eq!(lim["output-gain"].as_f64(), Some(0.0));
        assert_eq!(eq["output-gain"].as_f64(), Some(0.0));
        assert_eq!(eq["mode"].as_str(), Some("IIR"));

        let lim_parsed = read_limiting(&exp.ee.files[0]).unwrap().unwrap();
        assert_eq!(lim_parsed.input_gain_db, 0.0);
        assert_eq!(lim_parsed.high_pass_hz, high_pass_for(&exp.low_ends));
        if expect_hp {
            let hp = &out["filter#0"];
            assert_eq!(hp["type"].as_str(), Some("High-pass"));
            assert_eq!(hp["mode"].as_str(), Some("BWC (BT)"));
            assert_eq!(hp["slope"].as_str(), Some("x2"));
            assert!(hp["frequency"].as_f64().is_some());
        } else {
            assert!(out.get("filter#0").is_none());
        }
        println!(
            "GOLDEN {}: order={:?}, preamp={:.2} dB, eq.input-gain={:.4} dB, hp_hz={:?}, limiter.threshold={}, mode={}, ovs={}, at/lk/rt={}/{}/{}",
            exp.case.name,
            order,
            exp.ee.correction.preamp_db,
            eq["input-gain"].as_f64().unwrap(),
            lim_parsed.high_pass_hz,
            lim["threshold"],
            lim["mode"],
            lim["oversampling"],
            lim["attack"],
            lim["lookahead"],
            lim["release"],
        );
    }

    // Golden numeric pin for deterministic synthetic laptop, cleaner, and bandlimited fixtures
    // (realized with Engine::EasyEffects and opposing-speaker pair balancing).
    // -3.80 dB before full pair matching was held to "never worse than no correction"
    // (SOLVER-2): matched fully this pair ends at 6.98 dB from the curve against 6.90
    // uncorrected; matched partly at 6.63 dB, for 0.25 dB of volume.
    assert_eq!(laptop.ee.correction.preamp_db, -4.05);
    assert_eq!(
        laptop.ee_json["output"]["equalizer#0"]["input-gain"].as_f64(),
        Some(-4.6711)
    );
    // Switching only glibc's FMA dispatch changes which of two nearly tied
    // filter fits wins for this speaker. Check the precise gain pair for the
    // actual filters, including that even one step louder fails the limit.
    let mut filters = cleaner.ee.correction.clone();
    filters.preamp_db = 0.0;
    let freqs_hz = flatfield_dsp::response::log_grid(10.0, 21_600.0, 48);
    let eq = flatfield_dsp::volume::Eq {
        gain_db: (0..2)
            .map(|ch| filters.response_db(ch, RATE, &freqs_hz))
            .collect(),
        freqs_hz,
    };
    let safe = |gain| {
        flatfield_dsp::volume::work(&eq, None, gain, LIMITER_THRESHOLD_DB, RATE)
            .iter()
            .all(|program| program.within_rule())
    };
    // -9.65 or -9.75 dB before lifts under 20 Hz were held to the edge's limit,
    // tapered (SOLVER-1): no headroom spent where nothing is heard, 0.9 dB louder for
    // 0.04 dB more distance from the curve (0.86 -> 0.90 dB).
    let (preamp, input) = (-8.85, -9.2265);
    assert!(safe(preamp));
    assert!(!safe(preamp + flatfield_dsp::volume::STEP_DB));
    assert_eq!(cleaner.ee.correction.preamp_db, preamp);
    assert_eq!(
        cleaner.ee_json["output"]["equalizer#0"]["input-gain"].as_f64(),
        Some(input)
    );
    assert_eq!(bandlimited.ee.correction.preamp_db, -7.00);
    assert_eq!(
        bandlimited.ee_json["output"]["equalizer#0"]["input-gain"].as_f64(),
        Some(-7.5746)
    );
    assert_eq!(
        bandlimited.ee_json["output"]["filter#0"]["frequency"].as_f64(),
        Some(40.7)
    );

    let _ = std::fs::remove_dir_all(&laptop.dir);
    let _ = std::fs::remove_dir_all(&cleaner.dir);
    let _ = std::fs::remove_dir_all(&bandlimited.dir);
}
