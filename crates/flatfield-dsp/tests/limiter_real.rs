//! The limiter model in `flatfield_dsp::volume` against the real LSP limiter (the plugin
//! EasyEffects loads), run offline through a small LV2 host: no sound, no device.
//!
//! `cargo test -p flatfield-dsp --test limiter_real -- --ignored --nocapture`
//! (needs a C compiler, lilv and lsp-plugins-lv2).

use std::path::Path;
use std::process::Command;

use flatfield_dsp::volume::{ACTIVE_OVER_DB, Limiter, limiter_gain, programs, shape_change};

const FS: f64 = 48_000.0;
/// The plugin's "True Peak/24 bit" oversampling choice.
const TRUE_PEAK_MODE: u32 = 22;
const URI: &str = "http://lsp-plug.in/plugins/lv2/sc_limiter_stereo";

/// The real plugin's output for `x` (both channels) with EasyEffects' settings for `lim`.
fn real(dir: &Path, x: &[f64], lim: &Limiter) -> Vec<f64> {
    real_with(dir, x, lim, 0)
}

/// [`real`] with the plugin's oversampling choice `ovs` (0 none … 21/22 true peak).
fn real_with(dir: &Path, x: &[f64], lim: &Limiter, ovs: u32) -> Vec<f64> {
    let bytes: Vec<u8> = x
        .iter()
        .flat_map(|v| {
            let b = (*v as f32).to_le_bytes();
            [b, b].concat()
        })
        .collect();
    std::fs::write(dir.join("in.f32"), bytes).unwrap();
    let lin = |db: f64| 10f64.powf(db / 20.0);
    let out = Command::new(dir.join("lsp_run"))
        .arg(URI)
        .arg(format!("{FS}"))
        .arg(dir.join("in.f32"))
        .arg(dir.join("out.f32"))
        .args([
            "mode=0".to_string(), // Herm Thin
            "alr=0".into(),
            "boost=0".into(),
            format!("ovs={ovs}"),
            "dith=0".into(),
            "extsc=0".into(),
            "slink=100".into(),
            "scp=1".into(),
            "g_out=1".into(),
            format!("g_in={:e}", lin(lim.makeup_db)),
            format!("th={:e}", lin(lim.threshold_db)),
            format!("lk={}", lim.lookahead_ms),
            format!("at={}", lim.attack_ms),
            format!("rt={}", lim.release_ms),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let latency: usize = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    let raw = std::fs::read(dir.join("out.f32")).unwrap();
    let left: Vec<f64> = raw
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| f64::from(f32::from_le_bytes([c[0], c[1], c[2], c[3]])))
        .collect();
    left[latency..latency + x.len()].to_vec()
}

/// Builds the host into a fresh temporary folder.
fn build_host(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("flatfield-limiter-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("lsp_run.c"), HOST_C).unwrap();
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "lilv-0"])
        .output()
        .unwrap();
    assert!(flags.status.success(), "pkg-config lilv-0 failed");
    let st = Command::new("cc")
        .args(["-O2", "-o"])
        .arg(dir.join("lsp_run"))
        .arg(dir.join("lsp_run.c"))
        .args(String::from_utf8(flags.stdout).unwrap().split_whitespace())
        .arg("-lm")
        .status()
        .unwrap();
    assert!(st.success(), "host build failed");
    dir
}

#[test]
#[ignore = "needs cc, lilv and lsp-plugins-lv2; run with --ignored"]
fn model_matches_the_real_lsp_limiter() {
    let dir = build_host("real");
    let p = programs(FS);
    let active = 10f64.powf(-ACTIVE_OVER_DB / 20.0);
    let mut worst = (0.0f64, 0.0f64, 0.0f64);
    println!(
        "program                   makeup  at/rt ms | limited % real / model | max GR dB real / model | shape dB real / model | gain rms diff dB"
    );
    for program in &p.programs {
        // Drive each program so its top peaks go 0.5, 2 and 6 dB over the ceiling.
        for (over, attack, release) in [
            (0.5, 5.0, 20.0),
            (2.0, 5.0, 20.0),
            (6.0, 5.0, 20.0),
            (2.0, 1.0, 5.0),
            (2.0, 2.5, 10.0),
            (0.5, 1.0, 10.0),
        ] {
            let lim = Limiter {
                threshold_db: -1.0,
                attack_ms: attack,
                release_ms: release,
                lookahead_ms: attack,
                makeup_db: over - 1.0,
            };
            let x = &program.samples;
            let scale = 10f64.powf(lim.makeup_db / 20.0);
            let y = real(&dir, x, &lim);
            let side: Vec<f64> = x.iter().map(|v| v.abs()).collect();
            let model = limiter_gain(&side, scale, &lim, FS).expect("limited");
            // The real gain where the input is loud enough to read it.
            let floor = 0.05;
            let pairs: Vec<(f64, f64)> = (0..x.len())
                .filter(|&i| x[i].abs() > floor)
                .map(|i| (y[i] / (x[i] * scale), model[i]))
                .collect();
            let share = |f: &dyn Fn(&(f64, f64)) -> f64| {
                100.0 * pairs.iter().filter(|p| f(p) < active).count() as f64 / pairs.len() as f64
            };
            let (share_real, share_model) = (share(&|p| p.0), share(&|p| p.1));
            let gr = |f: &dyn Fn(&(f64, f64)) -> f64| {
                -20.0 * pairs.iter().map(f).fold(1.0f64, f64::min).log10()
            };
            let (gr_real, gr_model) = (gr(&|p| p.0), gr(&|p| p.1));
            let dry: Vec<f64> = x.iter().map(|v| v * scale).collect();
            let wet: Vec<f64> = x.iter().zip(&model).map(|(v, g)| v * g * scale).collect();
            let (shape_real, shape_model) = (
                shape_change(&y, &dry, FS, (40.0, 20_000.0)),
                shape_change(&wet, &dry, FS, (40.0, 20_000.0)),
            );
            let diff = (pairs
                .iter()
                .map(|(a, b)| (20.0 * (a / b).log10()).powi(2))
                .sum::<f64>()
                / pairs.len() as f64)
                .sqrt();
            println!(
                "{:<25} {:>+5.1}  {attack:>3}/{release:<4} | {share_real:>8.3} / {share_model:<8.3} | {gr_real:>7.3} / {gr_model:<7.3} | {shape_real:>6.3} / {shape_model:<6.3} | {diff:.4}",
                program.name, lim.makeup_db
            );
            // Where the search works (the limiter mostly idle) the model must be the plugin;
            // where the limiter is busy it may only err towards more reduction.
            if share_real < 5.0 {
                worst.0 = worst
                    .0
                    .max((share_real - share_model).abs() / share_real.max(0.05));
                worst.1 = worst.1.max((gr_real - gr_model).abs());
                worst.2 = worst.2.max((shape_real - shape_model).abs());
            }
            assert!(
                gr_model > gr_real - 0.1,
                "model reduces less than the plugin"
            );
        }
    }
    println!(
        "limiter under 5% busy, worst: limited share off by {:.0}% of the real, max GR by {:.3} dB, shape by {:.3} dB",
        100.0 * worst.0,
        worst.1,
        worst.2
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        worst.0 < 0.15 && worst.1 < 1.0 && worst.2 < 0.25,
        "{worst:?}"
    );
}

/// One peak 3.9 dB over the ceiling through the real plugin: turned down by exactly its
/// overshoot, the gain mirrored around it over the attack time whatever the release and
/// lookahead say.
#[test]
#[ignore = "needs cc, lilv and lsp-plugins-lv2; run with --ignored"]
fn real_limiter_gain_is_mirrored_over_the_attack() {
    let dir = build_host("probe");
    for (attack, release, look) in [
        (5.0, 20.0, 5.0),
        (5.0, 1.0, 5.0),
        (2.0, 20.0, 10.0),
        (1.0, 5.0, 1.0),
    ] {
        let lim = Limiter {
            threshold_db: -1.0,
            attack_ms: attack,
            release_ms: release,
            lookahead_ms: look,
            makeup_db: 0.0,
        };
        let mut x = vec![0.3; 48_000];
        x[24_000] = 1.4;
        let y = real(&dir, &x, &lim);
        let g: Vec<f64> = y
            .iter()
            .zip(&x)
            .map(|(y, x)| 20.0 * (y / x).log10())
            .collect();
        let first = 24_000 - g.iter().position(|v| *v < -0.001).unwrap() as i64;
        let last = g.iter().rposition(|v| *v < -0.001).unwrap() as i64 - 24_000;
        println!(
            "attack {attack} release {release} lookahead {look} ms: {:.3} dB at the peak, reduced from -{first} to +{last} samples",
            g[24_000]
        );
        let want = (attack * 48.0) as i64;
        assert!((g[24_000] + 3.925).abs() < 0.01);
        assert!(
            (first - want).abs() <= 3 && (last - want).abs() <= 3,
            "{first} {last} vs {want}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The real plugin's oversampling modes on every test program driven 2 dB over the
/// ceiling: the true peak that leaves it, and how much the mode changes the sound's
/// long-term spectrum against no oversampling.
#[test]
#[ignore = "needs cc, lilv and lsp-plugins-lv2; run with --ignored"]
fn real_limiter_true_peak_by_oversampling() {
    use flatfield_dsp::volume::true_peak;
    let dir = build_host("tp");
    let p = programs(FS);
    let modes = [
        (0, "None"),
        (16, "Full x4/24 bit"),
        (20, "Full x8/24 bit"),
        (10, "Half x8/24 bit"),
        (22, "True Peak/24 bit"),
    ];
    for threshold_db in [-1.0, -2.0] {
        for (ovs, name) in modes {
            let mut line = format!("threshold {threshold_db} dB, oversampling {name:<17}:");
            for program in &p.programs {
                let lim = Limiter {
                    threshold_db,
                    attack_ms: 5.0,
                    release_ms: 20.0,
                    lookahead_ms: 5.0,
                    makeup_db: 2.0 + threshold_db,
                };
                let y = real_with(&dir, &program.samples, &lim, ovs);
                let plain = real_with(&dir, &program.samples, &lim, 0);
                let sample = y.iter().fold(0.0f64, |a, v| a.max(v.abs()));
                line += &format!(
                    " | {:+.2} dBTP (sample {:+.2}, shape {:.2})",
                    20.0 * true_peak(&y).log10(),
                    20.0 * sample.log10(),
                    shape_change(&y, &plain, FS, (40.0, 20_000.0))
                );
            }
            println!("{line}");
        }
    }
    // The mode the presets use: under 0 dBTP on every program at the −1 dB ceiling, and
    // nothing changed while the limiter is idle (program peaks 12 dB under full scale).
    let active = 10f64.powf(-ACTIVE_OVER_DB / 20.0);
    for program in &p.programs {
        let x = &program.samples;
        let lim = |makeup_db: f64| Limiter {
            threshold_db: -1.0,
            attack_ms: 5.0,
            release_ms: 20.0,
            lookahead_ms: 5.0,
            makeup_db,
        };
        let busy = real_with(&dir, x, &lim(1.0), TRUE_PEAK_MODE);
        let tp = 20.0 * true_peak(&busy).log10();
        let share = |y: &[f64]| {
            let loud: Vec<usize> = (0..x.len()).filter(|&i| x[i].abs() > 0.05).collect();
            let g = 10f64.powf(1.0 / 20.0);
            100.0 * loud.iter().filter(|&&i| y[i] / (x[i] * g) < active).count() as f64
                / loud.len() as f64
        };
        let plain = real_with(&dir, x, &lim(1.0), 0);
        let idle = real_with(&dir, x, &lim(-12.0), TRUE_PEAK_MODE);
        let dry: Vec<f64> = x.iter().map(|v| v * 10f64.powf(-12.0 / 20.0)).collect();
        let off = idle
            .iter()
            .zip(&dry)
            .fold(0.0f64, |a, (y, d)| a.max((y - d).abs()));
        println!(
            "{:<25} true-peak mode: {tp:+.2} dBTP; limited {:.2}% of samples (no oversampling {:.2}%); idle: largest sample difference {:.1} dBFS",
            program.name,
            share(&busy),
            share(&plain),
            20.0 * off.max(1e-12).log10()
        );
        assert!(tp < 0.0, "{}: {tp} dBTP", program.name);
        assert!(
            off < 1e-3,
            "{}: the idle limiter changes the sound",
            program.name
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

const HOST_C: &str = r##"// Offline LV2 host: run one LSP plugin over a stereo float file. Plays no sound.
// usage: lsp_run PLUGIN_URI RATE IN.f32 OUT.f32 [symbol=value ...]
// IN/OUT: raw interleaved stereo float32. stdout: the latency the plugin reports, samples.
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
#define WARM (BLOCK * 96)

int main(int argc, char **argv) {
    if (argc < 5) { fprintf(stderr, "usage\n"); return 2; }
    const char *uri = argv[1];
    double rate = atof(argv[2]);
    const char *in_path = argv[3], *out_path = argv[4];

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
            for (int a = 5; a < argc; ++a) {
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
    for (int a = 5; a < argc; ++a) {
        int found = 0;
        for (uint32_t i = 0; i < np; ++i) {
            const char *sym = lilv_node_as_string(lilv_port_get_symbol(p, lilv_plugin_get_port_by_index(p, i)));
            size_t l = strlen(sym);
            if (!strncmp(argv[a], sym, l) && argv[a][l] == '=') found = 1;
        }
        if (!found) { fprintf(stderr, "unknown port %s\n", argv[a]); return 1; }
    }
    lilv_instance_activate(inst);
    FILE *fi = fopen(in_path, "rb"), *fo = fopen(out_path, "wb");
    if (!fi || !fo) { fprintf(stderr, "files\n"); return 1; }
    static float frame[BLOCK * 2];
    long pos = 0; int tail = 64;
    for (;; pos += BLOCK) {
        for (int a = 0; a < na; ++a) {
            LV2_Atom_Sequence *s = (LV2_Atom_Sequence *)atoms[a];
            if (atom_is_in[a]) { s->atom.size = sizeof(LV2_Atom_Sequence_Body); s->atom.type = map_uri(NULL, LV2_ATOM__Sequence); }
            else { s->atom.size = 65536 - sizeof(LV2_Atom); s->atom.type = map_uri(NULL, LV2_ATOM__Chunk); }
        }
        memset(frame, 0, sizeof(frame));
        if (pos >= WARM) {
            size_t got = fread(frame, 2 * sizeof(float), BLOCK, fi);
            if (got == 0 && --tail < 0) break;
        }
        for (int k = 0; k < BLOCK; ++k) { inb[0][k] = frame[2 * k]; inb[1][k] = frame[2 * k + 1]; }
        lilv_instance_run(inst, BLOCK);
        if (pos >= WARM) {
            for (int k = 0; k < BLOCK; ++k) { frame[2 * k] = outb[0][k]; frame[2 * k + 1] = outb[1][k]; }
            fwrite(frame, 2 * sizeof(float), BLOCK, fo);
        }
    }
    fclose(fo);
    for (uint32_t i = 0; i < np; ++i) {
        const char *sym = lilv_node_as_string(lilv_port_get_symbol(p, lilv_plugin_get_port_by_index(p, i)));
        if (!strcmp(sym, "out_latency")) printf("%d\n", (int)ctl[i]);
    }
    lilv_instance_deactivate(inst);
    lilv_instance_free(inst);
    return 0;
}
"##;
