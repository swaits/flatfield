//! The EasyEffects engine model against the real engine's measured transfer.
//!
//! `MEASURED` holds the magnitude (dB) of the installed LSP LV2 plugins EasyEffects runs
//! (lsp-plugins-lv2 1.2.37: `para_equalizer_x32_lr`, `filter_stereo`), measured offline by
//! the host in `HOST_C`: ports set the way EasyEffects sets them from the preset JSON,
//! 2 s of silence so ramps settle, then a 2^19-sample impulse response whose DFT is
//! evaluated exactly at each grid frequency. EasyEffects' own `input-gain`/`output-gain`
//! (plain `float` multiplies around the plugin, `src/equalizer.cpp`) scale the impulse.
//! Re-measure and print a fresh table with
//! `cargo test -p flatfield-dsp --test engine_model -- --ignored --nocapture`
//! (needs a C compiler, lilv and lsp-plugins-lv2; plays no sound, touches no device).
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::engine_model::{EasyEffectsPreset, Side, ee_gain};

/// Model vs engine, max |dB| over 20 Hz – 20 kHz: the check.
const CHECK_DB: f64 = 0.05;

/// Cases where the engine's own `float` processing moves the response more than `CHECK_DB`
/// from its coefficients' transfer, so no coefficient model gets closer (textbook reads the
/// same gap): a 20 Hz Q12 bell at 44.1 kHz reads 0.10 dB off at 64-level average, and a
/// single impulse moves 0.17 dB with its amplitude. Held to `ENGINE_NOISE_DB` instead.
const ENGINE_NOISE_CASES: &[&str] = &["bell 20 Hz Q12 -12 @44.1"];
const ENGINE_NOISE_DB: f64 = 0.15;

fn limit(name: &str) -> f64 {
    if ENGINE_NOISE_CASES.contains(&name) {
        ENGINE_NOISE_DB
    } else {
        CHECK_DB
    }
}

/// 1/12-octave grid 20 Hz – 20 kHz plus every band frequency of the case.
fn grid(p: &EasyEffectsPreset) -> Vec<f64> {
    let mut f: Vec<f64> = (0..120)
        .map(|k| 20.0 * 2f64.powf(k as f64 / 12.0))
        .collect();
    f.push(20000.0);
    for s in p.left.iter().chain(&p.right) {
        let (f0, _) = s.f0_q();
        if !f.contains(&f0) && (20.0..=20000.0).contains(&f0) {
            f.push(f0);
        }
    }
    f.extend(p.high_pass_hz.filter(|f0| (20.0..=20000.0).contains(f0)));
    f
}

fn single(spec: FilterSpec) -> EasyEffectsPreset {
    match spec {
        FilterSpec::Highpass { f0, .. } => EasyEffectsPreset {
            high_pass_hz: Some(f0),
            ..Default::default()
        },
        _ => EasyEffectsPreset {
            left: vec![spec],
            right: vec![spec],
            ..Default::default()
        },
    }
}

fn bell(f0: f64, q: f64, gain_db: f64) -> FilterSpec {
    FilterSpec::Peaking { f0, q, gain_db }
}
fn lo(f0: f64, q: f64, gain_db: f64) -> FilterSpec {
    FilterSpec::LowShelf { f0, q, gain_db }
}
fn hi(f0: f64, q: f64, gain_db: f64) -> FilterSpec {
    FilterSpec::HighShelf { f0, q, gain_db }
}
fn hp(f0: f64) -> FilterSpec {
    FilterSpec::Highpass {
        f0,
        q: std::f64::consts::FRAC_1_SQRT_2,
    }
}

/// A full exported-style preset: split channels, preamp, balance and the high-pass.
fn full_preset() -> EasyEffectsPreset {
    EasyEffectsPreset {
        input_gain_db: -7.3121,
        output_gain_db: 0.0,
        balance: 12.5,
        left: vec![
            lo(45.0, 0.7, 5.5),
            bell(62.0, 6.0, -9.8),
            bell(180.0, 2.3, 3.1),
            bell(950.0, 1.1, -2.4),
            bell(3200.0, 4.0, 4.2),
            bell(11800.0, 1.6, -6.0),
            hi(15000.0, 0.8, 3.0),
        ],
        right: vec![
            lo(38.0, 0.6, 4.0),
            bell(77.0, 9.5, -12.0),
            bell(400.0, 0.9, 1.7),
            bell(2500.0, 3.3, -5.1),
            bell(7000.0, 2.0, 2.6),
            hi(9000.0, 0.7, -4.5),
        ],
        high_pass_hz: Some(28.5),
    }
}

/// Every case: name, sample rate, preset.
fn cases() -> Vec<(&'static str, f64, EasyEffectsPreset)> {
    let mut v = vec![
        ("bell 25 Hz Q8 +6", 48000.0, single(bell(25.0, 8.0, 6.0))),
        (
            "bell 1 kHz Q0.7 -8",
            48000.0,
            single(bell(1000.0, 0.7, -8.0)),
        ),
        (
            "bell 12 kHz Q2 +5",
            48000.0,
            single(bell(12000.0, 2.0, 5.0)),
        ),
        (
            "bell 18 kHz Q10 -12",
            48000.0,
            single(bell(18000.0, 10.0, -12.0)),
        ),
        (
            "bell 20 Hz Q12 -12 @44.1",
            44100.0,
            single(bell(20.0, 12.0, -12.0)),
        ),
        (
            "bell 16 kHz Q3 +8 @44.1",
            44100.0,
            single(bell(16000.0, 3.0, 8.0)),
        ),
        (
            "lo-shelf 60 Hz Q0.7 +8",
            48000.0,
            single(lo(60.0, 0.7, 8.0)),
        ),
        (
            "lo-shelf 800 Hz Q0.5 -6",
            48000.0,
            single(lo(800.0, 0.5, -6.0)),
        ),
        (
            "lo-shelf 11 kHz Q1.2 +4",
            48000.0,
            single(lo(11000.0, 1.2, 4.0)),
        ),
        (
            "lo-shelf 120 Hz Q2 -10 @44.1",
            44100.0,
            single(lo(120.0, 2.0, -10.0)),
        ),
        (
            "hi-shelf 100 Hz Q0.7 -5",
            48000.0,
            single(hi(100.0, 0.7, -5.0)),
        ),
        (
            "hi-shelf 3 kHz Q0.7 +6",
            48000.0,
            single(hi(3000.0, 0.7, 6.0)),
        ),
        (
            "hi-shelf 14 kHz Q1 -8",
            48000.0,
            single(hi(14000.0, 1.0, -8.0)),
        ),
        (
            "hi-shelf 17 kHz Q2 +6 @44.1",
            44100.0,
            single(hi(17000.0, 2.0, 6.0)),
        ),
        ("high-pass 25 Hz", 48000.0, single(hp(25.0))),
        ("high-pass 120 Hz", 48000.0, single(hp(120.0))),
        ("high-pass 12 kHz", 48000.0, single(hp(12000.0))),
        ("high-pass 40 Hz @44.1", 44100.0, single(hp(40.0))),
    ];
    v.push(("full preset", 48000.0, full_preset()));
    v.push(("full preset @44.1", 44100.0, full_preset()));
    v
}

/// The app's current prediction: textbook f64 cookbook biquads (`biquad::Cascade`) and the
/// gains in dB, no `float` rounding.
fn textbook_db(p: &EasyEffectsPreset, side: Side, fs: f64, freqs: &[f64]) -> Vec<f64> {
    let mut specs = match side {
        Side::Left => p.left.clone(),
        Side::Right => p.right.clone(),
    };
    specs.extend(p.high_pass_hz.map(hp));
    let c = Cascade::from_specs(&specs, fs);
    let bal = match side {
        Side::Left => 1.0 - p.balance / 100.0,
        Side::Right => 1.0 + p.balance / 100.0,
    };
    freqs
        .iter()
        .map(|&f| {
            20.0 * c.response(f).norm().log10()
                + p.input_gain_db
                + p.output_gain_db
                + 20.0 * bal.log10()
        })
        .collect()
}

/// Below this the real engine's own `float` processing noise sets the reading (the 12 kHz
/// high-pass at 20 Hz reads −115.46 dB measured vs −115.32 dB exact), so a point
/// that far down says nothing about the filter math.
const FLOOR_DB: f64 = -60.0;

/// Max |model − real| (dB) over the points where the real response is above `FLOOR_DB`.
fn max_err(model: &[f64], real: &[f64]) -> f64 {
    assert_eq!(model.len(), real.len());
    model
        .iter()
        .zip(real)
        .filter(|(_, r)| **r > FLOOR_DB)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0, f64::max)
}

fn sides(p: &EasyEffectsPreset) -> &'static [Side] {
    if p.left == p.right && p.balance == 0.0 {
        &[Side::Left]
    } else {
        &[Side::Left, Side::Right]
    }
}

#[test]
fn engine_model_matches_real_easyeffects_engine() {
    let mut worst = 0.0f64;
    println!(
        "{:<30} {:>6}  {:>12}  {:>12}",
        "case", "side", "model max dB", "textbook dB"
    );
    for (name, fs, p) in cases() {
        let measured = MEASURED
            .iter()
            .find(|m| m.0 == name)
            .unwrap_or_else(|| panic!("no measurement for {name}: re-run the ignored live test"));
        let freqs = grid(&p);
        for (i, side) in sides(&p).iter().enumerate() {
            let real = if i == 0 { measured.1 } else { measured.2 };
            let model = p.response_db(*side, fs, &freqs).unwrap();
            let e = max_err(&model, real);
            let t = max_err(&textbook_db(&p, *side, fs, &freqs), real);
            println!(
                "{name:<30} {:>6}  {e:>12.6}  {t:>12.6}",
                format!("{side:?}")
            );
            assert!(
                e < limit(name),
                "{name} {side:?}: model off the real engine by {e} dB"
            );
            if !ENGINE_NOISE_CASES.contains(&name) {
                worst = worst.max(e);
            }
        }
    }
    println!("worst model error outside ENGINE_NOISE_CASES: {worst:.6} dB");
}

/// The model is exactly the exporter's spec mapping: an unsupported filter is refused.
#[test]
fn unexported_filter_is_refused() {
    let p = EasyEffectsPreset {
        left: vec![FilterSpec::Notch { f0: 1000.0, q: 2.0 }],
        ..Default::default()
    };
    assert!(p.response(Side::Left, 48000.0, &[1000.0]).is_err());
    let p = single(FilterSpec::Highpass { f0: 50.0, q: 2.0 });
    assert!(p.sections(Side::Left, 48000.0).is_ok()); // the q of filter#0 is not used: quality 0
}

/// Measure the real engine now (compiles `HOST_C`), compare, and print a fresh `MEASURED`.
#[test]
#[ignore = "needs cc, lilv and lsp-plugins-lv2; run with --ignored"]
fn live_real_engine() {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let dir = std::env::temp_dir().join(format!("flatfield-engine-model-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lsp_ir.c"), HOST_C).unwrap();
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "lilv-0"])
        .output()
        .unwrap();
    assert!(flags.status.success(), "pkg-config lilv-0 failed");
    let flags = String::from_utf8(flags.stdout).unwrap();
    let st = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(dir.join("lsp_ir"))
        .arg(dir.join("lsp_ir.c"))
        .args(flags.split_whitespace())
        .arg("-lm")
        .status()
        .unwrap();
    assert!(st.success(), "host build failed");
    // The engine runs in `float`: one impulse reads its roundoff too, and the reading moves
    // with the impulse's amplitude (20 Hz Q12 bell at 44.1 kHz: up to 0.17 dB at 22 Hz;
    // power-of-two amplitudes read identically), so average 64 amplitudes in [0.5, 1).
    let amps: Vec<f64> = (1..=64)
        .map(|k| 0.5 + 0.5 * (k as f64 * 0.618_034).fract())
        .collect();
    let run = |uri: &str, fs: f64, pre: f64, ports: &[String], freqs: &[f64]| -> [Vec<f64>; 2] {
        let text: String = freqs.iter().map(|f| format!("{f:e}\n")).collect();
        let children: Vec<_> = amps
            .iter()
            .map(|a| {
                let mut child = Command::new(dir.join("lsp_ir"))
                    .arg(uri)
                    .arg(format!("{fs}"))
                    .arg(format!("{:e}", pre * a))
                    .args(ports)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(text.as_bytes())
                    .unwrap();
                (a, child)
            })
            .collect();
        let mut sum = [vec![0.0; freqs.len()], vec![0.0; freqs.len()]];
        for (a, child) in children {
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "host run failed");
            for (i, line) in String::from_utf8(out.stdout).unwrap().lines().enumerate() {
                let v: Vec<f64> = line
                    .split_whitespace()
                    .map(|x| x.parse().unwrap())
                    .collect();
                for c in 0..2 {
                    sum[c][i] += (v[c + 1] - 20.0 * a.log10()) / amps.len() as f64;
                }
            }
        }
        sum
    };
    let mut worst = 0.0f64;
    let mut table =
        String::from("#[rustfmt::skip]\nconst MEASURED: &[(&str, &[f64], &[f64])] = &[\n");
    for (name, fs, p) in cases() {
        let freqs = grid(&p);
        let mut ports = vec![
            "enabled=1".to_string(),
            "mode=0".into(),
            format!("bal={}", p.balance as f32),
        ];
        for (c, bands) in [('l', &p.left), ('r', &p.right)] {
            for (i, s) in bands.iter().enumerate() {
                let (code, f0, q, g) = match *s {
                    FilterSpec::Peaking { f0, q, gain_db } => (1, f0, q, gain_db),
                    FilterSpec::HighShelf { f0, q, gain_db } => (3, f0, q, gain_db),
                    FilterSpec::LowShelf { f0, q, gain_db } => (5, f0, q, gain_db),
                    other => panic!("not an equalizer band: {other:?}"),
                };
                ports.extend([
                    format!("ft{c}_{i}={code}"),
                    format!("fm{c}_{i}=6"),
                    format!("s{c}_{i}=0"),
                    format!("f{c}_{i}={}", f0 as f32),
                    format!("q{c}_{i}={}", q as f32),
                    format!("g{c}_{i}={}", ee_gain(g)),
                ]);
            }
        }
        let pre = f64::from(ee_gain(p.input_gain_db)) * f64::from(ee_gain(p.output_gain_db));
        let mut real = run(
            "http://lsp-plug.in/plugins/lv2/para_equalizer_x32_lr",
            fs,
            pre,
            &ports,
            &freqs,
        );
        if let Some(f0) = p.high_pass_hz {
            let hp_ports = ["enabled=1", "mode=0", "ft=1", "fm=2", "s=0", "q=0", "g=1"]
                .map(String::from)
                .into_iter()
                .chain([format!("f={}", f0 as f32)])
                .collect::<Vec<_>>();
            let h = run(
                "http://lsp-plug.in/plugins/lv2/filter_stereo",
                fs,
                1.0,
                &hp_ports,
                &freqs,
            );
            for c in 0..2 {
                for (x, y) in real[c].iter_mut().zip(&h[c]) {
                    *x += y;
                }
            }
        }
        let two = sides(&p).len() == 2;
        let fmt = |v: &[f64]| {
            v.iter()
                .map(|x| format!("{x:.5}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        table += &format!(
            "    ({name:?}, &[{}], &[{}]),\n",
            fmt(&real[0]),
            if two { fmt(&real[1]) } else { String::new() }
        );
        for (i, side) in sides(&p).iter().enumerate() {
            let model = p.response_db(*side, fs, &freqs).unwrap();
            let e = max_err(&model, &real[i]);
            let t = max_err(&textbook_db(&p, *side, fs, &freqs), &real[i]);
            println!("live {name:<30} {side:?}: model {e:.6} dB, textbook {t:.6} dB");
            assert!(e < limit(name), "{name} {side:?}: {e} dB");
            if !ENGINE_NOISE_CASES.contains(&name) {
                worst = worst.max(e);
            }
        }
    }
    table += "];\n";
    std::fs::remove_dir_all(&dir).unwrap();
    println!("{table}");
    assert!(worst < CHECK_DB, "worst model error {worst} dB");
}

/// Offline LV2 host: runs one plugin on an impulse, prints the transfer at stdin freqs.
const HOST_C: &str = r##"// Offline LV2 host: run one LSP plugin on an impulse and print its measured transfer.
// usage: lsp_ir PLUGIN_URI RATE PRE_GAIN_LINEAR [symbol=value ...]
// stdout: one line per frequency f (Hz) on stdin: "f dB_left dB_right"
#include <lilv/lilv.h>
#include <lv2/atom/atom.h>
#include <lv2/options/options.h>
#include <lv2/urid/urid.h>
#include <lv2/buf-size/buf-size.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static char *uris[1024];
static int n_uris = 0;
static LV2_URID map_uri(LV2_URID_Map_Handle h, const char *uri) {
    (void)h;
    for (int i = 0; i < n_uris; ++i)
        if (!strcmp(uris[i], uri)) return i + 1;
    uris[n_uris] = strdup(uri);
    return ++n_uris;
}
static const char *unmap_uri(LV2_URID_Unmap_Handle h, LV2_URID u) {
    (void)h;
    return (u >= 1 && (int)u <= n_uris) ? uris[u - 1] : NULL;
}

#define BLOCK 1024
#define WARM (BLOCK * 96)       /* ~2 s of silence so parameter ramps and bypass fades settle */
#define IRLEN (1 << 19)         /* ~11 s of impulse response */

int main(int argc, char **argv) {
    if (argc < 4) { fprintf(stderr, "usage\n"); return 2; }
    const char *uri = argv[1];
    double rate = atof(argv[2]);
    float pre = (float)atof(argv[3]);

    LilvWorld *world = lilv_world_new();
    lilv_world_load_all(world);
    LilvNode *puri = lilv_new_uri(world, uri);
    const LilvPlugin *p = lilv_plugins_get_by_uri(lilv_world_get_all_plugins(world), puri);
    if (!p) { fprintf(stderr, "plugin not found\n"); return 1; }

    LV2_URID_Map map = {NULL, map_uri};
    LV2_URID_Unmap unmap = {NULL, unmap_uri};
    int32_t blk = BLOCK, seq = 4096;
    float fsr = (float)rate;
    LV2_Options_Option opts[] = {
        {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, LV2_BUF_SIZE__minBlockLength), sizeof(int32_t), map_uri(NULL, LV2_ATOM__Int), &blk},
        {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, LV2_BUF_SIZE__maxBlockLength), sizeof(int32_t), map_uri(NULL, LV2_ATOM__Int), &blk},
        {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, LV2_BUF_SIZE__sequenceSize), sizeof(int32_t), map_uri(NULL, LV2_ATOM__Int), &seq},
        {LV2_OPTIONS_INSTANCE, 0, map_uri(NULL, "http://lv2plug.in/ns/ext/parameters#sampleRate"), sizeof(float), map_uri(NULL, LV2_ATOM__Float), &fsr},
        {LV2_OPTIONS_INSTANCE, 0, 0, 0, 0, NULL}};
    LV2_Feature fmap = {LV2_URID__map, &map}, funmap = {LV2_URID__unmap, &unmap},
                fopt = {LV2_OPTIONS__options, opts}, fbb = {LV2_BUF_SIZE__boundedBlockLength, NULL};
    const LV2_Feature *features[] = {&fmap, &funmap, &fopt, &fbb, NULL};

    LilvInstance *inst = lilv_plugin_instantiate(p, rate, features);
    if (!inst) { fprintf(stderr, "instantiate failed\n"); return 1; }

    uint32_t np = lilv_plugin_get_num_ports(p);
    float *ctl = calloc(np, sizeof(float));
    float *mins = calloc(np, sizeof(float)), *maxs = calloc(np, sizeof(float)), *defs = calloc(np, sizeof(float));
    lilv_plugin_get_port_ranges_float(p, mins, maxs, defs);
    LilvNode *audio = lilv_new_uri(world, LV2_CORE__AudioPort), *control = lilv_new_uri(world, LV2_CORE__ControlPort),
             *atom = lilv_new_uri(world, LV2_ATOM__AtomPort), *input = lilv_new_uri(world, LV2_CORE__InputPort);
    static float inb[2][BLOCK], outb[2][BLOCK];
    int ain = 0, aout = 0;
    uint8_t *atoms[16]; int na = 0; int atom_is_in[16];
    for (uint32_t i = 0; i < np; ++i) {
        const LilvPort *port = lilv_plugin_get_port_by_index(p, i);
        int is_in = lilv_port_is_a(p, port, input);
        if (lilv_port_is_a(p, port, control)) {
            ctl[i] = isnan(defs[i]) ? 0.0f : defs[i];
            const char *sym = lilv_node_as_string(lilv_port_get_symbol(p, port));
            for (int a = 4; a < argc; ++a) {
                size_t l = strlen(sym);
                if (!strncmp(argv[a], sym, l) && argv[a][l] == '=') ctl[i] = (float)atof(argv[a] + l + 1);
            }
            lilv_instance_connect_port(inst, i, &ctl[i]);
        } else if (lilv_port_is_a(p, port, audio)) {
            lilv_instance_connect_port(inst, i, is_in ? inb[ain++ & 1] : outb[aout++ & 1]);
        } else if (lilv_port_is_a(p, port, atom)) {
            uint8_t *b = calloc(1, 65536);
            atoms[na] = b; atom_is_in[na] = is_in; na++;
            lilv_instance_connect_port(inst, i, b);
        } else {
            lilv_instance_connect_port(inst, i, NULL);
        }
    }
    for (int a = 4; a < argc; ++a) {
        int found = 0;
        for (uint32_t i = 0; i < np; ++i) {
            const char *sym = lilv_node_as_string(lilv_port_get_symbol(p, lilv_plugin_get_port_by_index(p, i)));
            size_t l = strlen(sym);
            if (!strncmp(argv[a], sym, l) && argv[a][l] == '=') found = 1;
        }
        if (!found) { fprintf(stderr, "unknown port %s\n", argv[a]); return 1; }
    }
    lilv_instance_activate(inst);

    double *ir[2] = {calloc(IRLEN, sizeof(double)), calloc(IRLEN, sizeof(double))};
    long total = WARM + IRLEN;
    for (long pos = 0; pos < total; pos += BLOCK) {
        for (int a = 0; a < na; ++a) {
            LV2_Atom_Sequence *s = (LV2_Atom_Sequence *)atoms[a];
            if (atom_is_in[a]) { s->atom.size = sizeof(LV2_Atom_Sequence_Body); s->atom.type = map_uri(NULL, LV2_ATOM__Sequence); }
            else { s->atom.size = 65536 - sizeof(LV2_Atom); s->atom.type = map_uri(NULL, LV2_ATOM__Chunk); }
        }
        for (int c = 0; c < 2; ++c) {
            memset(inb[c], 0, sizeof(inb[c]));
            if (pos == WARM) inb[c][0] = pre; /* EasyEffects multiplies its input-gain in before the plugin */
        }
        lilv_instance_run(inst, BLOCK);
        if (pos >= WARM)
            for (int c = 0; c < 2; ++c)
                for (int k = 0; k < BLOCK; ++k) ir[c][pos - WARM + k] = outb[c][k];
    }
    double tail = 0;
    for (int c = 0; c < 2; ++c) for (long k = IRLEN - 4096; k < IRLEN; ++k) tail = fmax(tail, fabs(ir[c][k]));
    fprintf(stderr, "tail peak %.3e\n", tail);

    double f;
    while (scanf("%lf", &f) == 1) {
        printf("%.6f", f);
        for (int c = 0; c < 2; ++c) {
            double re = 0, im = 0, w = 2 * M_PI * f / rate;
            double cr = cos(w), ci = -sin(w), zr = 1, zi = 0;
            for (long k = 0; k < IRLEN; ++k) {
                re += ir[c][k] * zr; im += ir[c][k] * zi;
                double t = zr * cr - zi * ci; zi = zr * ci + zi * cr; zr = t;
                if ((k & 4095) == 4095) { double m = hypot(zr, zi); zr /= m; zi /= m; }
            }
            printf(" %.6f", 10 * log10(re * re + im * im));
        }
        printf("\n");
    }
    lilv_instance_deactivate(inst);
    lilv_instance_free(inst);
    return 0;
}
"##;

/// Real-engine magnitudes (dB) on `grid`, mean of 64 impulse amplitudes (see `live_real_engine`).
#[rustfmt::skip]
const MEASURED: &[(&str, &[f64], &[f64])] = &[
    ("bell 25 Hz Q8 +6", &[0.55762,0.88301,1.62107,3.56349,5.96637,2.89145,1.19807,0.59314,0.33816,0.21238,0.14286,0.10100,0.07414,0.05608,0.04343,0.03429,0.02753,0.02240,0.01843,0.01530,0.01283,0.01082,0.00918,0.00785,0.00674,0.00581,0.00502,0.00436,0.00380,0.00332,0.00290,0.00254,0.00223,0.00196,0.00173,0.00153,0.00135,0.00119,0.00106,0.00093,0.00083,0.00073,0.00065,0.00058,0.00051,0.00046,0.00040,0.00036,0.00032,0.00028,0.00025,0.00022,0.00020,0.00018,0.00016,0.00014,0.00013,0.00011,0.00010,0.00009,0.00008,0.00007,0.00006,0.00006,0.00005,0.00004,0.00004,0.00004,0.00003,0.00003,0.00002,0.00002,0.00002,0.00002,0.00002,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,5.99690], &[]),
    ("bell 1 kHz Q0.7 -8", &[-0.00747,-0.00838,-0.00941,-0.01056,-0.01185,-0.01330,-0.01493,-0.01676,-0.01881,-0.02111,-0.02369,-0.02659,-0.02984,-0.03349,-0.03758,-0.04218,-0.04733,-0.05311,-0.05959,-0.06687,-0.07502,-0.08417,-0.09443,-0.10593,-0.11883,-0.13328,-0.14948,-0.16762,-0.18795,-0.21073,-0.23622,-0.26476,-0.29670,-0.33242,-0.37236,-0.41700,-0.46687,-0.52255,-0.58467,-0.65393,-0.73111,-0.81702,-0.91258,-1.01875,-1.13658,-1.26720,-1.41179,-1.57161,-1.74797,-1.94221,-2.15571,-2.38984,-2.64592,-2.92514,-3.22853,-3.55681,-3.91021,-4.28829,-4.68960,-5.11126,-5.54841,-5.99358,-6.43591,-6.86058,-7.24863,-7.57775,-7.82455,-7.96829,-7.99547,-7.90332,-7.70058,-7.40512,-7.03962,-6.62731,-6.18890,-5.74121,-5.29691,-4.86499,-4.45148,-4.06010,-3.69294,-3.35088,-3.03398,-2.74171,-2.47320,-2.22732,-2.00279,-1.79826,-1.61237,-1.44374,-1.29104,-1.15299,-1.02836,-0.91600,-0.81482,-0.72381,-0.64203,-0.56861,-0.50275,-0.44373,-0.39086,-0.34354,-0.30123,-0.26340,-0.22962,-0.19947,-0.17258,-0.14861,-0.12728,-0.10831,-0.09146,-0.07653,-0.06332,-0.05168,-0.04145,-0.03252,-0.02479,-0.01816,-0.01258,-0.00801,-0.00578,-7.99999], &[]),
    ("bell 12 kHz Q2 +5", &[0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00002,0.00002,0.00002,0.00002,0.00003,0.00003,0.00003,0.00004,0.00004,0.00005,0.00005,0.00006,0.00006,0.00007,0.00008,0.00009,0.00010,0.00011,0.00013,0.00014,0.00016,0.00018,0.00020,0.00023,0.00026,0.00029,0.00033,0.00037,0.00041,0.00046,0.00052,0.00058,0.00065,0.00073,0.00082,0.00092,0.00103,0.00116,0.00130,0.00146,0.00164,0.00184,0.00207,0.00233,0.00261,0.00293,0.00330,0.00370,0.00416,0.00467,0.00525,0.00590,0.00663,0.00745,0.00838,0.00942,0.01060,0.01192,0.01342,0.01511,0.01701,0.01917,0.02160,0.02436,0.02749,0.03104,0.03508,0.03967,0.04491,0.05090,0.05776,0.06563,0.07470,0.08519,0.09734,0.11150,0.12807,0.14758,0.17069,0.19826,0.23144,0.27176,0.32129,0.38293,0.46080,0.56087,0.69207,0.86798,1.10983,1.45104,1.94305,2.65505,3.62824,4.65637,4.95484,4.05599,2.78797,1.79428,1.13683,0.71763,0.44853,0.27275,0.15647,0.10740,5.00000], &[]),
    ("bell 18 kHz Q10 -12", &[-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00002,-0.00002,-0.00002,-0.00002,-0.00002,-0.00003,-0.00003,-0.00003,-0.00004,-0.00004,-0.00005,-0.00005,-0.00006,-0.00007,-0.00008,-0.00009,-0.00010,-0.00011,-0.00012,-0.00014,-0.00016,-0.00017,-0.00020,-0.00022,-0.00025,-0.00028,-0.00031,-0.00035,-0.00040,-0.00044,-0.00050,-0.00056,-0.00063,-0.00071,-0.00080,-0.00090,-0.00102,-0.00115,-0.00130,-0.00146,-0.00165,-0.00187,-0.00212,-0.00240,-0.00272,-0.00309,-0.00351,-0.00400,-0.00457,-0.00524,-0.00601,-0.00693,-0.00801,-0.00930,-0.01087,-0.01277,-0.01512,-0.01808,-0.02187,-0.02684,-0.03357,-0.04303,-0.05706,-0.07941,-0.11896,-0.20146,-0.43249,-1.68733,-6.40607,-0.49900,-0.19536,-12.00002], &[]),
    ("bell 20 Hz Q12 -12 @44.1", &[-11.89250,-4.26083,-1.63987,-0.81610,-0.47689,-0.30872,-0.21419,-0.15610,-0.11799,-0.09172,-0.07287,-0.05890,-0.04830,-0.04007,-0.03357,-0.02835,-0.02410,-0.02062,-0.01774,-0.01532,-0.01329,-0.01155,-0.01007,-0.00881,-0.00772,-0.00678,-0.00596,-0.00525,-0.00463,-0.00409,-0.00361,-0.00320,-0.00283,-0.00251,-0.00222,-0.00197,-0.00175,-0.00155,-0.00138,-0.00123,-0.00109,-0.00097,-0.00086,-0.00077,-0.00068,-0.00061,-0.00054,-0.00048,-0.00043,-0.00038,-0.00034,-0.00030,-0.00027,-0.00024,-0.00021,-0.00019,-0.00017,-0.00015,-0.00013,-0.00012,-0.00011,-0.00009,-0.00008,-0.00007,-0.00007,-0.00006,-0.00005,-0.00005,-0.00004,-0.00004,-0.00003,-0.00003,-0.00003,-0.00002,-0.00002,-0.00002,-0.00002,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000], &[]),
    ("bell 16 kHz Q3 +8 @44.1", &[0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00002,0.00002,0.00002,0.00002,0.00002,0.00003,0.00003,0.00004,0.00004,0.00004,0.00005,0.00006,0.00006,0.00007,0.00008,0.00009,0.00010,0.00011,0.00013,0.00014,0.00016,0.00018,0.00020,0.00022,0.00025,0.00028,0.00032,0.00036,0.00040,0.00045,0.00050,0.00057,0.00064,0.00071,0.00080,0.00090,0.00101,0.00114,0.00128,0.00143,0.00161,0.00181,0.00203,0.00228,0.00257,0.00289,0.00325,0.00365,0.00411,0.00462,0.00520,0.00586,0.00660,0.00743,0.00838,0.00945,0.01067,0.01205,0.01363,0.01542,0.01747,0.01981,0.02250,0.02559,0.02916,0.03330,0.03811,0.04374,0.05036,0.05820,0.06756,0.07883,0.09254,0.10946,0.13063,0.15763,0.19286,0.24014,0.30590,0.40172,0.55020,0.80055,1.27612,2.34596,5.21891,7.30264,2.51822,0.80834,0.26592,0.12692,8.00000], &[]),
    ("lo-shelf 60 Hz Q0.7 +8", &[7.88609,7.85492,7.81649,7.76920,7.71113,7.64005,7.55341,7.44835,7.32175,7.17037,6.99104,6.78087,6.53762,6.26000,5.94811,5.60367,5.23019,4.83304,4.41915,3.99666,3.57434,3.16097,2.76466,2.39231,2.04922,1.73886,1.46290,1.22135,1.01290,0.83525,0.68548,0.56040,0.45675,0.37141,0.30151,0.24451,0.19817,0.16060,0.13019,0.10561,0.08576,0.06973,0.05678,0.04632,0.03787,0.03102,0.02548,0.02098,0.01732,0.01435,0.01192,0.00993,0.00830,0.00696,0.00586,0.00495,0.00419,0.00356,0.00303,0.00259,0.00222,0.00191,0.00165,0.00143,0.00124,0.00107,0.00093,0.00082,0.00071,0.00062,0.00055,0.00048,0.00042,0.00037,0.00033,0.00029,0.00026,0.00023,0.00020,0.00018,0.00016,0.00014,0.00012,0.00011,0.00010,0.00009,0.00008,0.00007,0.00006,0.00005,0.00005,0.00004,0.00004,0.00003,0.00003,0.00003,0.00002,0.00002,0.00002,0.00002,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,3.98837], &[]),
    ("lo-shelf 800 Hz Q0.5 -6", &[-5.99595,-5.99549,-5.99496,-5.99437,-5.99371,-5.99297,-5.99214,-5.99121,-5.99016,-5.98899,-5.98767,-5.98620,-5.98454,-5.98268,-5.98059,-5.97825,-5.97563,-5.97269,-5.96939,-5.96569,-5.96154,-5.95690,-5.95169,-5.94586,-5.93932,-5.93201,-5.92382,-5.91466,-5.90441,-5.89294,-5.88013,-5.86582,-5.84984,-5.83201,-5.81213,-5.78999,-5.76533,-5.73792,-5.70747,-5.67369,-5.63625,-5.59484,-5.54910,-5.49866,-5.44316,-5.38223,-5.31548,-5.24256,-5.16313,-5.07685,-4.98347,-4.88276,-4.77456,-4.65881,-4.53553,-4.40483,-4.26698,-4.12234,-3.97140,-3.81480,-3.65327,-3.48769,-3.31900,-3.14823,-2.97647,-2.80483,-2.63440,-2.46627,-2.30145,-2.14088,-1.98540,-1.83572,-1.69244,-1.55605,-1.42688,-1.30514,-1.19096,-1.08432,-0.98515,-0.89326,-0.80843,-0.73037,-0.65876,-0.59325,-0.53348,-0.47906,-0.42963,-0.38482,-0.34426,-0.30762,-0.27456,-0.24477,-0.21796,-0.19385,-0.17221,-0.15278,-0.13537,-0.11976,-0.10579,-0.09329,-0.08212,-0.07213,-0.06320,-0.05524,-0.04813,-0.04179,-0.03614,-0.03111,-0.02664,-0.02266,-0.01913,-0.01600,-0.01324,-0.01080,-0.00866,-0.00680,-0.00518,-0.00379,-0.00263,-0.00167,-0.00121,-3.00000], &[]),
    ("lo-shelf 11 kHz Q1.2 +4", &[4.00001,4.00001,4.00001,4.00001,4.00001,4.00001,4.00001,4.00001,4.00001,4.00002,4.00002,4.00002,4.00002,4.00003,4.00003,4.00003,4.00004,4.00004,4.00005,4.00005,4.00006,4.00007,4.00007,4.00008,4.00009,4.00011,4.00012,4.00013,4.00015,4.00017,4.00019,4.00021,4.00024,4.00027,4.00030,4.00033,4.00038,4.00042,4.00047,4.00053,4.00060,4.00067,4.00075,4.00084,4.00095,4.00106,4.00119,4.00134,4.00150,4.00169,4.00189,4.00213,4.00239,4.00268,4.00301,4.00337,4.00379,4.00425,4.00477,4.00536,4.00601,4.00675,4.00758,4.00851,4.00955,4.01072,4.01203,4.01351,4.01517,4.01703,4.01912,4.02146,4.02410,4.02706,4.03038,4.03411,4.03830,4.04301,4.04830,4.05424,4.06092,4.06842,4.07684,4.08631,4.09694,4.10889,4.12230,4.13737,4.15427,4.17323,4.19448,4.21826,4.24482,4.27440,4.30721,4.34339,4.38295,4.42562,4.47071,4.51676,4.56104,4.59869,4.62136,4.61519,4.55798,4.41645,4.14593,3.69846,3.04588,2.21526,1.31100,0.48823,-0.12178,-0.47526,-0.61246,-0.60749,-0.52684,-0.41572,-0.30072,-0.19628,-0.14293,2.00000], &[]),
    ("lo-shelf 120 Hz Q2 -10 @44.1", &[-10.25848,-10.29123,-10.32817,-10.36987,-10.41695,-10.47017,-10.53035,-10.59847,-10.67564,-10.76315,-10.86247,-10.97530,-11.10360,-11.24959,-11.41580,-11.60500,-11.82016,-12.06420,-12.33952,-12.64695,-12.98373,-13.33955,-13.68939,-13.98191,-14.12564,-13.98649,-13.42379,-12.36858,-10.87330,-9.06953,-7.09082,-5.03695,-2.98185,-0.99893,0.81334,2.32239,3.39536,3.97570,4.12824,3.99249,3.70371,3.35500,2.99894,2.66130,2.35277,2.07632,1.83120,1.61505,1.42498,1.25799,1.11132,0.98243,0.86907,0.76930,0.68139,0.60387,0.53545,0.47499,0.42154,0.37425,0.33237,0.29527,0.26238,0.23321,0.20732,0.18434,0.16393,0.14580,0.12969,0.11536,0.10263,0.09130,0.08123,0.07227,0.06430,0.05720,0.05089,0.04527,0.04026,0.03581,0.03184,0.02831,0.02517,0.02237,0.01988,0.01766,0.01568,0.01392,0.01235,0.01095,0.00971,0.00860,0.00761,0.00673,0.00595,0.00525,0.00463,0.00408,0.00359,0.00315,0.00276,0.00241,0.00210,0.00182,0.00158,0.00136,0.00117,0.00100,0.00084,0.00071,0.00059,0.00049,0.00039,0.00031,0.00024,0.00018,0.00013,0.00009,0.00005,0.00003,0.00001,-4.99657], &[]),
    ("hi-shelf 100 Hz Q0.7 -5", &[-0.02005,-0.02268,-0.02592,-0.02994,-0.03490,-0.04105,-0.04868,-0.05814,-0.06987,-0.08443,-0.10248,-0.12483,-0.15247,-0.18659,-0.22858,-0.28006,-0.34289,-0.41914,-0.51102,-0.62079,-0.75057,-0.90219,-1.07686,-1.27489,-1.49541,-1.73621,-1.99359,-2.26259,-2.53722,-2.81101,-3.07758,-3.33115,-3.56708,-3.78205,-3.97420,-4.14300,-4.28902,-4.41364,-4.51879,-4.60664,-4.67945,-4.73939,-4.78848,-4.82850,-4.86102,-4.88739,-4.90872,-4.92597,-4.93989,-4.95113,-4.96021,-4.96754,-4.97347,-4.97827,-4.98215,-4.98530,-4.98787,-4.98995,-4.99165,-4.99305,-4.99419,-4.99513,-4.99590,-4.99654,-4.99707,-4.99751,-4.99788,-4.99819,-4.99845,-4.99866,-4.99885,-4.99900,-4.99914,-4.99925,-4.99935,-4.99943,-4.99950,-4.99957,-4.99962,-4.99967,-4.99971,-4.99974,-4.99977,-4.99980,-4.99982,-4.99984,-4.99986,-4.99988,-4.99989,-4.99991,-4.99992,-4.99993,-4.99993,-4.99994,-4.99995,-4.99996,-4.99996,-4.99997,-4.99997,-4.99997,-4.99998,-4.99998,-4.99998,-4.99998,-4.99999,-4.99999,-4.99999,-4.99999,-4.99999,-4.99999,-4.99999,-5.00000,-5.00000,-5.00000,-5.00000,-5.00000,-5.00000,-5.00000,-5.00000,-5.00000,-5.00000,-2.49953], &[]),
    ("hi-shelf 3 kHz Q0.7 +6", &[0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00002,0.00002,0.00002,0.00002,0.00002,0.00002,0.00003,0.00003,0.00003,0.00004,0.00004,0.00005,0.00005,0.00006,0.00007,0.00007,0.00008,0.00009,0.00010,0.00012,0.00013,0.00015,0.00017,0.00019,0.00021,0.00024,0.00027,0.00031,0.00035,0.00040,0.00045,0.00052,0.00059,0.00068,0.00078,0.00089,0.00103,0.00119,0.00138,0.00160,0.00187,0.00218,0.00256,0.00301,0.00355,0.00421,0.00500,0.00596,0.00712,0.00855,0.01029,0.01242,0.01504,0.01826,0.02223,0.02714,0.03320,0.04071,0.05001,0.06154,0.07585,0.09359,0.11557,0.14281,0.17649,0.21807,0.26925,0.33202,0.40866,0.50168,0.61380,0.74775,0.90615,1.09120,1.30434,1.54595,1.81495,2.10862,2.42248,2.75047,3.08533,3.41916,3.74410,4.05303,4.34013,4.60123,4.83393,5.03751,5.21265,5.36112,5.48533,5.58808,5.67226,5.74063,5.79577,5.83996,5.87518,5.90312,5.92517,5.94250,5.95607,5.96665,5.97486,5.98120,5.98607,5.98980,5.99262,5.99475,5.99634,5.99751,5.99837,5.99898,5.99941,5.99959,3.00000], &[]),
    ("hi-shelf 14 kHz Q1 -8", &[0.00000,0.00000,0.00000,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00001,0.00002,0.00002,0.00002,0.00002,0.00003,0.00003,0.00003,0.00004,0.00004,0.00005,0.00005,0.00006,0.00007,0.00007,0.00008,0.00009,0.00011,0.00012,0.00013,0.00015,0.00017,0.00019,0.00021,0.00024,0.00027,0.00030,0.00034,0.00038,0.00042,0.00048,0.00053,0.00060,0.00067,0.00076,0.00085,0.00095,0.00107,0.00120,0.00135,0.00151,0.00170,0.00191,0.00214,0.00240,0.00270,0.00303,0.00340,0.00381,0.00428,0.00480,0.00539,0.00605,0.00679,0.00763,0.00856,0.00961,0.01078,0.01211,0.01359,0.01525,0.01712,0.01922,0.02157,0.02421,0.02718,0.03050,0.03424,0.03843,0.04313,0.04841,0.05433,0.06097,0.06843,0.07679,0.08616,0.09667,0.10844,0.12163,0.13640,0.15290,0.17135,0.19191,0.21481,0.24022,0.26832,0.29924,0.33300,0.36948,0.40827,0.44854,0.48870,0.52597,0.55564,0.56987,0.55588,0.49324,0.35045,0.08155,-0.37402,-1.08250,-2.09183,-3.39413,-4.88930,-6.37168,-7.57434,-8.30223,-8.56082,-8.51333,-8.41619,-4.00000], &[]),
    ("hi-shelf 17 kHz Q2 +6 @44.1", &[-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00002,-0.00002,-0.00002,-0.00002,-0.00003,-0.00003,-0.00003,-0.00004,-0.00004,-0.00005,-0.00005,-0.00006,-0.00007,-0.00008,-0.00009,-0.00010,-0.00011,-0.00012,-0.00014,-0.00016,-0.00017,-0.00020,-0.00022,-0.00025,-0.00028,-0.00031,-0.00035,-0.00039,-0.00044,-0.00050,-0.00056,-0.00062,-0.00070,-0.00079,-0.00088,-0.00099,-0.00111,-0.00125,-0.00140,-0.00158,-0.00177,-0.00199,-0.00223,-0.00251,-0.00281,-0.00316,-0.00355,-0.00398,-0.00447,-0.00502,-0.00564,-0.00634,-0.00712,-0.00800,-0.00899,-0.01010,-0.01135,-0.01276,-0.01434,-0.01613,-0.01814,-0.02040,-0.02296,-0.02584,-0.02910,-0.03278,-0.03694,-0.04165,-0.04699,-0.05305,-0.05993,-0.06775,-0.07668,-0.08687,-0.09853,-0.11191,-0.12731,-0.14509,-0.16569,-0.18967,-0.21772,-0.25071,-0.28977,-0.33637,-0.39245,-0.46064,-0.54456,-0.64931,-0.78224,-0.95424,-1.18163,-1.48884,-1.90833,-2.45196,-2.86481,-1.36493,4.58919,8.85450,7.68291,6.89819,2.99999], &[]),
    ("high-pass 25 Hz", &[-5.35265,-4.66959,-4.03843,-3.46233,-2.94318,-2.48144,-2.07606,-1.72462,-1.42356,-1.16845,-0.95442,-0.77640,-0.62944,-0.50890,-0.41056,-0.33068,-0.26603,-0.21385,-0.17183,-0.13805,-0.11093,-0.08918,-0.07173,-0.05775,-0.04653,-0.03753,-0.03032,-0.02453,-0.01989,-0.01615,-0.01314,-0.01072,-0.00876,-0.00718,-0.00590,-0.00487,-0.00403,-0.00334,-0.00278,-0.00232,-0.00195,-0.00164,-0.00138,-0.00117,-0.00099,-0.00084,-0.00072,-0.00062,-0.00053,-0.00046,-0.00039,-0.00034,-0.00030,-0.00026,-0.00023,-0.00020,-0.00017,-0.00015,-0.00013,-0.00012,-0.00010,-0.00009,-0.00008,-0.00007,-0.00006,-0.00006,-0.00005,-0.00004,-0.00004,-0.00003,-0.00003,-0.00003,-0.00002,-0.00002,-0.00002,-0.00002,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-3.01084], &[]),
    ("high-pass 120 Hz", &[-31.12803,-30.12543,-29.12305,-28.12097,-27.11925,-26.11798,-25.11729,-24.11732,-23.11825,-22.12031,-21.12380,-20.12908,-19.13660,-18.14693,-17.16077,-16.17901,-15.20273,-14.23326,-13.27225,-12.32167,-11.38393,-10.46186,-9.55882,-8.67864,-7.82567,-7.00467,-6.22068,-5.47880,-4.78395,-4.14046,-3.55178,-3.02013,-2.54631,-2.12956,-1.76773,-1.45740,-1.19426,-0.97342,-0.78976,-0.63824,-0.51410,-0.41296,-0.33098,-0.26478,-0.21151,-0.16875,-0.13450,-0.10713,-0.08527,-0.06784,-0.05395,-0.04290,-0.03410,-0.02710,-0.02154,-0.01712,-0.01360,-0.01081,-0.00859,-0.00683,-0.00543,-0.00431,-0.00343,-0.00273,-0.00217,-0.00173,-0.00137,-0.00109,-0.00087,-0.00069,-0.00055,-0.00044,-0.00035,-0.00028,-0.00022,-0.00018,-0.00014,-0.00012,-0.00009,-0.00007,-0.00006,-0.00005,-0.00004,-0.00003,-0.00003,-0.00002,-0.00002,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00001,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-0.00000,-3.01032], &[]),
    ("high-pass 12 kHz", &[-115.36418,-114.35613,-113.34860,-112.34152,-111.33485,-110.32854,-109.32255,-108.31684,-107.31138,-106.30614,-105.30110,-104.29624,-103.29153,-102.28697,-101.28252,-100.27819,-99.27395,-98.26980,-97.26573,-96.26172,-95.25777,-94.25388,-93.25004,-92.24624,-91.24247,-90.23874,-89.23503,-88.23135,-87.22769,-86.22405,-85.22042,-84.21681,-83.21321,-82.20962,-81.20603,-80.20245,-79.19886,-78.19528,-77.19170,-76.18811,-75.18452,-74.18092,-73.17731,-72.17368,-71.17004,-70.16639,-69.16271,-68.15901,-67.15528,-66.15152,-65.14772,-64.14388,-63.13999,-62.13606,-61.13206,-60.12800,-59.12386,-58.11963,-57.11532,-56.11089,-55.10635,-54.10167,-53.09684,-52.09183,-51.08664,-50.08124,-49.07559,-48.06968,-47.06346,-46.05691,-45.04997,-44.04261,-43.03478,-42.02640,-41.01743,-40.00779,-38.99740,-37.98616,-36.97399,-35.96076,-34.94635,-33.93063,-32.91345,-31.89462,-30.87398,-29.85130,-28.82636,-27.79892,-26.76871,-25.73542,-24.69875,-23.65837,-22.61392,-21.56504,-20.51139,-19.45261,-18.38842,-17.31857,-16.24296,-15.16167,-14.07505,-12.98390,-11.88957,-10.79426,-9.70132,-8.61560,-7.54395,-6.49563,-5.48266,-4.51981,-3.62407,-2.81318,-2.10325,-1.50589,-1.02566,-0.65892,-0.39450,-0.21608,-0.10498,-0.04282,-0.02233,-3.01030], &[]),
    ("high-pass 40 Hz @44.1", &[-12.30741,-11.36971,-10.44773,-9.54480,-8.66479,-7.81204,-6.99133,-6.20770,-5.46627,-4.77195,-4.12907,-3.54108,-3.01019,-2.53715,-2.12123,-1.76021,-1.45068,-1.18829,-0.96816,-0.78515,-0.63421,-0.51059,-0.40991,-0.32833,-0.26248,-0.20950,-0.16700,-0.13298,-0.10580,-0.08411,-0.06683,-0.05308,-0.04213,-0.03343,-0.02652,-0.02102,-0.01667,-0.01321,-0.01046,-0.00828,-0.00656,-0.00519,-0.00411,-0.00325,-0.00256,-0.00202,-0.00160,-0.00126,-0.00099,-0.00078,-0.00061,-0.00048,-0.00038,-0.00029,-0.00023,-0.00018,-0.00014,-0.00011,-0.00008,-0.00006,-0.00005,-0.00004,-0.00003,-0.00002,-0.00002,-0.00001,-0.00001,-0.00001,-0.00000,-0.00000,-0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,0.00000,-3.01019], &[]),
    ("full preset", &[-10.29865,-9.57195,-8.90042,-8.29162,-7.75282,-7.29064,-6.91057,-6.61660,-6.41098,-6.29420,-6.26531,-6.32274,-6.46596,-6.69864,-7.03488,-7.51262,-8.22484,-9.39741,-11.57060,-15.51194,-16.31183,-12.50469,-10.39219,-9.40150,-8.90659,-8.63515,-8.46825,-8.34953,-8.24920,-8.14896,-8.03491,-7.89363,-7.70944,-7.46267,-7.13033,-6.69502,-6.17616,-5.69155,-5.47351,-5.67299,-6.15844,-6.69401,-7.15182,-7.50724,-7.77613,-7.98117,-8.14154,-8.27142,-8.38100,-8.47758,-8.56658,-8.65222,-8.73792,-8.82665,-8.92116,-9.02406,-9.13795,-9.26531,-9.40841,-9.56895,-9.74744,-9.94225,-10.14830,-10.35557,-10.54829,-10.70574,-10.80613,-10.83301,-10.78158,-10.66070,-10.48918,-10.28900,-10.07943,-9.87422,-9.68136,-9.50421,-9.34288,-9.19530,-9.05785,-8.92543,-8.79108,-8.64462,-8.46995,-8.23943,-7.90238,-7.36431,-6.47539,-5.22901,-4.61920,-5.56847,-6.74903,-7.51651,-7.97248,-8.25670,-8.45001,-8.59542,-8.71672,-8.82831,-8.93998,-9.05957,-9.19452,-9.35301,-9.54510,-9.78406,-10.08800,-10.48180,-10.99823,-11.67416,-12.52690,-13.47155,-14.14796,-13.95648,-12.80313,-11.26901,-9.79998,-8.52632,-7.47085,-6.65517,-6.09177,-5.75333,-5.63501,-7.05053,-17.14291,-5.47340,-10.83401,-4.60160,-14.19647,-8.99921,-6.33450,-9.19700,-8.72607,-8.05842,-9.42789,-10.86407,-6.86691], &[-9.96323,-9.25572,-8.59980,-8.00104,-7.46431,-6.99336,-6.59042,-6.25592,-5.98838,-5.78447,-5.63935,-5.54706,-5.50118,-5.49543,-5.52446,-5.58469,-5.67564,-5.80220,-5.97963,-6.24580,-6.69613,-7.59930,-9.84019,-16.09944,-13.38116,-8.91697,-7.38662,-6.76343,-6.46360,-6.29886,-6.19733,-6.12746,-6.07374,-6.02779,-5.98470,-5.94130,-5.89539,-5.84530,-5.78968,-5.72734,-5.65725,-5.57859,-5.49076,-5.39362,-5.28767,-5.17435,-5.05645,-4.93836,-4.82628,-4.72791,-4.65167,-4.60527,-4.59403,-4.61952,-4.67913,-4.76678,-4.87449,-4.99396,-5.11792,-5.24074,-5.35856,-5.46909,-5.57126,-5.66489,-5.75038,-5.82851,-5.90030,-5.96690,-6.02962,-6.08988,-6.14929,-6.20978,-6.27372,-6.34424,-6.42566,-6.52424,-6.64949,-6.81643,-7.04966,-7.39039,-7.90692,-8.69956,-9.83635,-11.00199,-11.13328,-10.05470,-8.85738,-7.99599,-7.43159,-7.05882,-6.80179,-6.61364,-6.46531,-6.33738,-6.21493,-6.08421,-5.93039,-5.73674,-5.48820,-5.18743,-4.89518,-4.77324,-5.00640,-5.58687,-6.31873,-7.03703,-7.68073,-8.24428,-8.73580,-9.16221,-9.52737,-9.83382,-10.08458,-10.28408,-10.43814,-10.55347,-10.63707,-10.69557,-10.73494,-10.76023,-10.77025,-5.52625,-6.47713,-5.78737,-5.95643,-7.49539,-9.67388,-10.51254,-5.53973,-17.79239,-4.59339,-11.26735,-4.82097,-7.53711,-6.54252]),
    ("full preset @44.1", &[-10.28492,-9.56054,-8.89126,-8.28450,-7.74741,-7.28648,-6.90708,-6.61311,-6.40676,-6.28850,-6.25741,-6.31194,-6.45157,-6.67992,-7.01091,-7.48203,-8.18526,-9.34432,-11.49552,-15.42540,-16.37785,-12.57199,-10.43520,-9.43052,-8.92728,-8.65046,-8.47987,-8.35847,-8.25614,-8.15437,-8.03912,-7.89688,-7.71192,-7.46453,-7.13170,-6.69608,-6.17710,-5.69265,-5.47501,-5.67483,-6.16040,-6.69590,-7.15353,-7.50874,-7.77742,-7.98227,-8.14247,-8.27220,-8.38162,-8.47806,-8.56695,-8.65246,-8.73805,-8.82668,-8.92108,-9.02388,-9.13766,-9.26491,-9.40792,-9.56836,-9.74676,-9.94150,-10.14749,-10.35474,-10.54745,-10.70489,-10.80523,-10.83200,-10.78037,-10.65921,-10.48735,-10.28681,-10.07687,-9.87130,-9.67809,-9.50061,-9.33897,-9.19108,-9.05332,-8.92064,-8.78608,-8.63950,-8.46489,-8.23471,-7.89843,-7.36140,-6.47232,-5.21981,-4.60295,-5.55864,-6.74107,-7.50477,-7.95552,-8.23433,-8.42213,-8.56173,-8.67671,-8.78120,-8.88479,-8.99503,-9.11904,-9.26468,-9.44166,-9.66301,-9.94699,-10.31964,-10.81753,-11.48721,-12.36659,-13.39892,-14.20136,-14.01632,-12.71356,-11.04439,-9.49625,-8.16096,-7.06178,-6.26222,-5.78744,-5.56692,-5.51067,-7.02633,-17.13998,-5.47491,-10.83302,-4.58541,-14.27809,-8.65725,-6.32333,-9.22275,-8.72622,-8.05410,-9.33358,-10.68712,-6.86347], &[-9.94825,-9.24343,-8.59024,-7.99416,-7.45996,-6.99126,-6.59019,-6.25709,-5.99039,-5.78675,-5.64134,-5.54824,-5.50108,-5.49365,-5.52064,-5.57850,-5.66671,-5.79004,-5.96344,-6.22409,-6.66574,-7.55235,-9.75286,-15.94571,-13.51960,-8.97769,-7.41948,-6.78454,-6.47854,-6.31006,-6.20605,-6.13442,-6.07940,-6.03246,-5.98859,-5.94457,-5.89816,-5.84767,-5.79171,-5.72909,-5.65878,-5.57991,-5.49192,-5.39465,-5.28857,-5.17514,-5.05714,-4.93898,-4.82682,-4.72838,-4.65208,-4.60563,-4.59435,-4.61981,-4.67940,-4.76705,-4.87474,-4.99422,-5.11818,-5.24099,-5.35881,-5.46933,-5.57150,-5.66512,-5.75059,-5.82870,-5.90046,-5.96704,-6.02971,-6.08991,-6.14926,-6.20965,-6.27347,-6.34382,-6.42501,-6.52329,-6.64811,-6.81446,-7.04687,-7.38650,-7.90175,-8.69344,-9.83130,-11.00147,-11.13348,-10.04922,-8.84890,-7.98754,-7.42420,-7.05260,-6.79657,-6.60925,-6.46163,-6.33440,-6.21270,-6.08286,-5.92991,-5.73661,-5.48637,-5.17899,-4.87313,-4.73745,-4.97378,-5.57629,-6.33283,-7.07024,-7.72909,-8.30642,-8.81084,-9.24822,-9.62081,-9.92998,-10.17837,-10.37090,-10.51451,-10.61735,-10.68779,-10.73367,-10.76180,-10.77777,-10.78328,-5.52234,-6.45090,-5.78940,-5.95657,-7.48784,-9.76919,-10.58145,-5.54079,-17.79233,-4.59372,-11.26844,-4.78366,-7.58211,-6.54251]),
];
