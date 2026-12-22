//! Listen checks: loudness match, Export IR equivalence, click-free switching,
//! valid-level gates per route, damaged/strange files, CPU < 5%, UI & screenshots.

use egui::{Key, Vec2};
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::app::{Connected, ReadyToMeasure};
use flatfield_app::listen::song::{MAX_SONG_SECS, builtin_music, builtin_noise, decode_song};
use flatfield_app::listen::{
    ListenSource, PreparedListen, apply_correction_stereo, export_correction_for_listen,
    prepare_program,
};
use flatfield_app::safe_level::LevelReading;
use flatfield_app::{FlatfieldApp, RecentSessions, Scenario, Screen};
use flatfield_audio::listen::detect_effects_warning;
use flatfield_audio::pipewire::parse_dump;
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{
    Backend, Exclusive, FakeBackend, ListenControls, ListenMixer, ListenStreamRequest, StopHandle,
    dbfs_to_linear,
};
use flatfield_dsp::biquad::FilterSpec::{HighShelf, LowShelf, Peaking};
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_dsp::lufs;
use flatfield_export::FormatId;
use std::f64::consts::TAU;
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::Ordering};
use std::time::Instant;

fn sample_corr() -> Correction {
    let prof = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Convolver)
        .unwrap();
    let ch = |name: &str, gain_db, delay_ms, lo, mid| ChannelCorrection {
        name: name.into(),
        gain_db,
        delay_ms,
        filters: vec![
            LowShelf {
                f0: lo,
                q: 0.7,
                gain_db: 5.5,
            },
            Peaking {
                f0: mid,
                q: 3.5,
                gain_db: -7.0,
            },
            Peaking {
                f0: 2_000.0,
                q: 2.0,
                gain_db: 3.0,
            },
            HighShelf {
                f0: 8_500.0,
                q: 0.7,
                gain_db: -2.5,
            },
        ],
    };
    let c = Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -6.5,
        shared: vec![],
        channels: vec![
            ch("Left", -0.75, 0.5, 90.0, 320.0),
            ch("Right", 0.0, 0.0, 100.0, 450.0),
        ],
    };
    flatfield_export::quantize_correction(&c, &prof.constraints)
}

fn synth(fs: u32, f: &[f64], amp: f64, bass: f64) -> [Vec<f64>; 2] {
    let (n, r) = (3 * fs as usize, f64::from(fs));
    let mut o = [vec![0.0; n], vec![0.0; n]];
    for i in 0..n {
        let t = i as f64 / r;
        let b = bass * (TAU * f[0] * t).sin() * (0.4 + 0.6 * ((t * 2.0) % 1.0 * -4.0).exp());
        let m: f64 = f[1..]
            .iter()
            .enumerate()
            .map(|(k, &h)| (TAU * h * t).sin() / (k + 1) as f64)
            .sum();
        o[0][i] = amp * (b + 0.45 * m);
        o[1][i] = amp * (b + 0.35 * m + 0.1 * (TAU * f[1] * 1.5 * t).cos());
    }
    o
}

fn mk_mixer(p: &PreparedListen, ctrl: Arc<ListenControls>) -> ListenMixer {
    ListenMixer::new(&ListenStreamRequest {
        dry: Arc::clone(&p.dry),
        wet: Arc::clone(&p.wet),
        sample_rate: p.sample_rate,
        ceiling_dbfs: p.ceiling_dbfs,
        stop: StopHandle::new(),
        controls: ctrl,
    })
}

fn ready_proof() -> ReadyToMeasure {
    let mut c = Connected::new();
    let devs = FakeBackend::delay_gain(0, 1.0).devices().unwrap();
    c.reconcile(&devs, &[], Scenario::Laptop, false);
    c.accept_assumed_reading(LevelReading {
        bands: vec![(1_000.0, 72.0)],
        calibrated: true,
    })
    .unwrap();
    c.ready_to_measure().unwrap()
}

#[test]
fn offline_loudness_export_ir_switches_and_cpu() {
    let (fs, corr, ready) = (48_000u32, sample_corr(), ready_proof());
    let cap_db = ready.digital_dbfs().min(DEFAULT_CEILING_DBFS);
    let cap_lin = dbfs_to_linear(cap_db);
    let (mut quiet, mut loud) = (builtin_music(fs), builtin_music(fs));
    quiet.iter_mut().flatten().for_each(|v| *v *= 0.05);
    loud.iter_mut()
        .flatten()
        .for_each(|v| *v = (*v * 3.0).clamp(-1.0, 1.0));
    let progs = [
        ("noise", builtin_noise(fs)),
        ("quiet", quiet),
        ("loud", loud),
        (
            "bass_heavy",
            synth(fs, &[55.0, 110.0, 440.0, 1_760.0], 0.9, 1.4),
        ),
        ("song_1", builtin_music(fs)),
        (
            "song_2",
            synth(fs, &[82.4, 329.6, 659.2, 2_637.0], 0.7, 0.5),
        ),
        (
            "song_3",
            synth(fs, &[110.0, 554.4, 1_318.5, 5_274.0], 0.8, 0.3),
        ),
    ];
    let mut max_diff = 0.0f64;
    for (name, prog) in progs {
        let prep = prepare_program(prog, fs, &corr, Some(60.0), &ready).unwrap();
        assert!(
            prep.dry_gain <= 1.0 + 1e-12 && prep.wet_gain <= 1.0 + 1e-12,
            "{name}"
        );
        let render = |on| {
            let n = prep.dry[0].len();
            let mut inter = vec![0.0f32; n * 2];
            mk_mixer(&prep, Arc::new(ListenControls::new(on))).render_interleaved(&mut inter, 2);
            let (mut l, mut r) = (Vec::with_capacity(n), Vec::with_capacity(n));
            for f in inter.as_chunks::<2>().0 {
                l.push(f64::from(f[0]));
                r.push(f64::from(f[1]));
            }
            [l, r]
        };
        let (dry, wet) = (render(false), render(true));
        let ld = lufs::integrated(&[&dry[0], &dry[1]], f64::from(fs)).unwrap();
        let lw = lufs::integrated(&[&wet[0], &wet[1]], f64::from(fs)).unwrap();
        max_diff = max_diff.max((ld - lw).abs());
        let pk = dry
            .iter()
            .chain(&wet)
            .flatten()
            .fold(0.0f64, |m, &x| m.max(x.abs()));
        assert!(
            (ld - lw).abs() <= 0.2 && pk <= cap_lin + 1e-5 && pk <= 1.0,
            "{name}"
        );
        assert!(ld <= cap_db + 0.05 && lw <= cap_db + 0.05, "{name}");
    }
    eprintln!("max loudness diff (7 programs) = {max_diff:.4} LU");

    let prof = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Convolver)
        .unwrap();
    let dir = std::env::temp_dir().join(format!("ff-listen-ir-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let low = [150.0, 150.0];
    let written = flatfield_export::export_preset(&corr, &prof, &dir, None, &low, None).unwrap();
    let (_, ir_ch) = flatfield_export::fir::read_wav(&written[0]).unwrap();
    let m = builtin_music(fs);
    let (n, dry) = (48_000, [m[0][..48_000].to_vec(), m[1][..48_000].to_vec()]);
    let wet = apply_correction_stereo(&dry, &corr, flatfield_export::high_pass_for(&low), fs);
    let fft_n = (n + ir_ch[0].len()).next_power_of_two();
    let mut worst_ir = f64::NEG_INFINITY;
    for ch in 0..2 {
        let a = flatfield_dsp::fft::rfft(&dry[ch], fft_n);
        let b = flatfield_dsp::fft::rfft(&ir_ch[ch], fft_n);
        let p: Vec<_> = a.into_iter().zip(b).map(|(x, y)| x * y).collect();
        let conv = flatfield_dsp::fft::irfft(&p, fft_n);
        let se: f64 = conv[..n].iter().map(|v| v * v).sum();
        let ee: f64 = wet[ch]
            .iter()
            .zip(&conv[..n])
            .map(|(x, y)| (x - y).powi(2))
            .sum();
        let db = 10.0 * (ee / se.max(1e-30)).max(1e-30).log10();
        worst_ir = worst_ir.max(db);
        assert!(db < -80.0, "ch {ch}: {db:.2} dB");
    }
    eprintln!("export IR error = {worst_ir:.2} dB");
    let _ = std::fs::remove_dir_all(&dir);

    let prep = prepare_program(builtin_music(fs), fs, &corr, Some(60.0), &ready).unwrap();
    let step_fn = |c: &Vec<f32>| c.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
    let prog_max = prep
        .dry
        .iter()
        .chain(prep.wet.iter())
        .map(step_fn)
        .fold(0.0f32, f32::max);
    let ctrl = Arc::new(ListenControls::new(false));
    let mut mx = mk_mixer(&prep, Arc::clone(&ctrl));
    let (mut rng, mut prev, mut first, mut worst) =
        (0x1234_5678_9ABCu64, [0.0f32; 2], true, 0.0f32);
    for _ in 0..200 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        ctrl.corrected.fetch_xor(true, Ordering::SeqCst);
        let mut out = vec![0.0f32; (64 + (rng as usize % 2048)) * 2];
        mx.render_interleaved(&mut out, 2);
        for f in out.as_chunks::<2>().0 {
            if !first {
                worst = worst
                    .max((f[0] - prev[0]).abs())
                    .max((f[1] - prev[1]).abs());
            }
            (prev, first) = ([f[0], f[1]], false);
        }
    }
    eprintln!("200 switches: worst step {worst:.6} vs programme max {prog_max:.6}");
    assert!(worst <= prog_max + 1e-4);

    let (mut buf, secs, t0) = (vec![0.0f32; 512], 10.0, Instant::now());
    for i in 0..(secs * f64::from(fs) / 256.0) as usize {
        if i % 200 == 0 {
            ctrl.corrected.fetch_xor(true, Ordering::SeqCst);
        }
        mx.render_interleaved(&mut buf, 2);
    }
    let cpu = t0.elapsed().as_secs_f64() / secs * 100.0;
    eprintln!("Listen mixer CPU = {cpu:.3}% of one core");
    assert!(cpu < 5.0);
}

fn wav_bytes(rate: u32, ch: u16, bits: u16, float: bool, frames: usize) -> Vec<u8> {
    let bps = (bits / 8) as usize;
    let dl = frames * usize::from(ch) * bps;
    let mut b = Vec::with_capacity(44 + dl);
    let tag: u16 = if float { 3 } else { 1 };
    let (br, ba) = (rate * u32::from(ch) * bps as u32, ch * bps as u16);
    let hdr: [&[u8]; 12] = [
        b"RIFF",
        &((36 + dl) as u32).to_le_bytes(),
        b"WAVEfmt ",
        &16u32.to_le_bytes(),
        &tag.to_le_bytes(),
        &ch.to_le_bytes(),
        &rate.to_le_bytes(),
        &br.to_le_bytes(),
        &ba.to_le_bytes(),
        &bits.to_le_bytes(),
        b"data",
        &(dl as u32).to_le_bytes(),
    ];
    for s in hdr {
        b.extend_from_slice(s);
    }
    for i in 0..frames {
        let s = 0.3 * (TAU * 440.0 * i as f64 / f64::from(rate)).sin();
        for _ in 0..ch {
            match (float, bits) {
                (true, 32) => b.extend_from_slice(&(s as f32).to_le_bytes()),
                (false, 8) => b.push((s * 127.0 + 128.0).round() as u8),
                (false, 16) => b.extend_from_slice(&((s * 32_767.0) as i16).to_le_bytes()),
                (false, 24) => b.extend_from_slice(&((s * 8_388_607.0) as i32).to_le_bytes()[..3]),
                _ => unreachable!(),
            }
        }
    }
    b
}

#[test]
fn resampler_passband_flat_and_stopband_under_80db() {
    let dir = std::env::temp_dir().join(format!("ff-listen-rs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let write_f32_wav = |name: &str, rate: u32, samples: &[f32]| -> PathBuf {
        let p = dir.join(name);
        let dl = samples.len() * 4;
        let mut b = Vec::with_capacity(44 + dl);
        for s in [
            b"RIFF".as_slice(),
            &((36 + dl) as u32).to_le_bytes(),
            b"WAVEfmt ",
            &16u32.to_le_bytes(),
            &3u16.to_le_bytes(),
            &1u16.to_le_bytes(),
            &rate.to_le_bytes(),
            &(rate * 4).to_le_bytes(),
            &4u16.to_le_bytes(),
            &32u16.to_le_bytes(),
            b"data",
            &(dl as u32).to_le_bytes(),
        ] {
            b.extend_from_slice(s);
        }
        for &v in samples {
            b.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&p, b).unwrap();
        p
    };

    // Equal rates: samples pass untouched.
    let eq_in: Vec<f32> = (0..24_000)
        .map(|i| (0.4 * (TAU * 1_234.5 * i as f64 / 48_000.0).sin()) as f32)
        .collect();
    let eq_path = write_f32_wav("eq.wav", 48_000, &eq_in);
    let eq_out = decode_song(&eq_path, 48_000).unwrap();
    assert_eq!(eq_out.samples[0].len(), eq_in.len());
    for (i, (&src, &dst)) in eq_in.iter().zip(&eq_out.samples[0]).enumerate() {
        assert_eq!(dst, f64::from(src), "equal-rate sample {i} modified");
    }

    // 4-term Blackman-Harris window (sidelobes < -92 dB) for spectrum analysis.
    let n_fft = 16_384usize;
    let bh: Vec<f64> = (0..n_fft)
        .map(|i| {
            let x = TAU * i as f64 / n_fft as f64;
            0.35875 - 0.48829 * x.cos() + 0.14128 * (2.0 * x).cos() - 0.01168 * (3.0 * x).cos()
        })
        .collect();
    let bh_sum: f64 = bh.iter().sum();

    let pairs = [
        (44_100u32, 48_000u32),
        (48_000, 44_100),
        (96_000, 48_000),
        (192_000, 44_100),
        (8_000, 48_000),
    ];
    let (mut worst_gain_db, mut worst_spur_db) = (0.0f64, f64::NEG_INFINITY);
    for (src_fs, dst_fs) in pairs {
        let f_low = f64::from(src_fs.min(dst_fs));
        let n_in = (0.7 * f64::from(src_fs)).round() as usize;
        for frac in [0.10, 0.30, 0.45] {
            let bin = (frac * f_low * n_fft as f64 / f64::from(dst_fs)).round() as usize;
            let freq = bin as f64 * f64::from(dst_fs) / n_fft as f64;
            let amp = 0.5f64;
            let sig: Vec<f32> = (0..n_in)
                .map(|i| {
                    let t = i as f64 / f64::from(src_fs);
                    let mut v = amp * (TAU * freq * t).sin();
                    // Add an out-of-band tone above dst Nyquist when downsampling.
                    if src_fs > dst_fs && frac < 0.2 {
                        let alias_hz = 0.65 * f64::from(dst_fs);
                        if alias_hz < 0.48 * f64::from(src_fs) {
                            v += amp * (TAU * alias_hz * t).sin();
                        }
                    }
                    v as f32
                })
                .collect();
            let path = write_f32_wav(&format!("t_{src_fs}_{dst_fs}_{bin}.wav"), src_fs, &sig);
            let [out, _] = decode_song(&path, dst_fs).unwrap().samples;
            let start = (out.len() - n_fft) / 2;
            let win: Vec<f64> = out[start..start + n_fft]
                .iter()
                .zip(&bh)
                .map(|(&x, &w)| x * w)
                .collect();
            let spec = flatfield_dsp::fft::rfft(&win, n_fft);
            let mag = |k: usize| 2.0 * spec[k].norm() / bh_sum;
            let tone_amp = mag(bin);
            let err_db = 20.0 * (tone_amp / amp).max(1e-12).log10();
            let mut worst_spur = 0.0f64;
            for k in 1..spec.len() {
                if k.abs_diff(bin) > 6 {
                    worst_spur = worst_spur.max(mag(k));
                }
            }
            let spur_db = 20.0 * (worst_spur / tone_amp.max(1e-12)).max(1e-12).log10();
            worst_gain_db = worst_gain_db.max(err_db.abs());
            worst_spur_db = worst_spur_db.max(spur_db);
            assert!(
                err_db.abs() <= 0.1,
                "{src_fs}->{dst_fs} at {freq:.1} Hz ({frac}*f_low): gain {err_db:+.3} dB (>0.1 dB)"
            );
            assert!(
                spur_db < -80.0,
                "{src_fs}->{dst_fs} at {freq:.1} Hz ({frac}*f_low): spurious {spur_db:.1} dB (>=-80 dB)"
            );
        }
    }
    eprintln!(
        "Kaiser resampler (5 rate pairs): max gain error {worst_gain_db:.4} dB (<=0.1 dB), worst spurious {worst_spur_db:.1} dB (<-80 dB)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn damaged_and_strange_song_files_bounded_memory() {
    let dir = std::env::temp_dir().join(format!("ff-listen-files-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (fs, max_f) = (48_000u32, MAX_SONG_SECS * 48_000);
    let ok = [
        ("u8_8k.wav", 8_000, 1, 8, false),
        ("s24_44k.wav", 44_100, 2, 24, false),
        ("f32_51_96k.wav", 96_000, 6, 32, true),
        ("s16_192k.wav", 192_000, 2, 16, false),
    ];
    for (n, r, ch, bits, fl) in ok {
        let p = dir.join(n);
        std::fs::write(&p, wav_bytes(r, ch, bits, fl, r as usize)).unwrap();
        let d = decode_song(&p, fs).unwrap_or_else(|e| panic!("{n}: {e}"));
        assert!(d.samples[0].len() >= 40_000 && d.samples[0].len() <= max_f);
    }
    let full = wav_bytes(48_000, 2, 16, false, 48_000);
    let bad = [
        ("zero.wav", &[][..], true),
        ("cut_short.wav", &full[..60], true),
        ("cut_mid.wav", &full[..full.len() / 2], false),
        ("bad.mp3", b"not audio", true),
    ];
    for (n, bytes, err) in bad {
        let p = dir.join(n);
        std::fs::write(&p, bytes).unwrap();
        if err {
            assert!(decode_song(&p, fs).is_err(), "{n}");
        } else {
            let _ = decode_song(&p, fs);
        }
    }
    let (src, flac_p, mp3_p) = (dir.join("src.wav"), dir.join("t.flac"), dir.join("t.mp3"));
    std::fs::write(&src, &full).unwrap();
    let flac_ok = std::process::Command::new("flac")
        .args(["-s", "-f", "-o"])
        .arg(&flac_p)
        .arg(&src)
        .status()
        .is_ok_and(|s| s.success());
    if flac_ok {
        assert!(decode_song(&flac_p, fs).unwrap().samples[0].len() >= 40_000);
    }
    let mp3_ok = std::process::Command::new("lame")
        .arg("--silent")
        .arg(&src)
        .arg(&mp3_p)
        .status()
        .is_ok_and(|s| s.success());
    if mp3_ok {
        assert!(decode_song(&mp3_p, fs).unwrap().samples[0].len() >= 40_000);
    }
    let two_h = dir.join("two_hours.wav");
    {
        use std::io::Write as _;
        let (mut f, n2h) = (std::fs::File::create(&two_h).unwrap(), 8_000usize * 7_200);
        let mut h = wav_bytes(8_000, 1, 8, false, 0);
        h[4..8].copy_from_slice(&((36 + n2h) as u32).to_le_bytes());
        h[40..44].copy_from_slice(&(n2h as u32).to_le_bytes());
        f.write_all(&h).unwrap();
        let blk: Vec<u8> = (0..8_000)
            .map(|i| (0.3 * (TAU * 440.0 * i as f64 / 8_000.0).sin() * 127.0 + 128.0) as u8)
            .collect();
        for _ in 0..7_200 {
            f.write_all(&blk).unwrap();
        }
    }
    let d = decode_song(&two_h, fs).unwrap();
    assert!(d.truncated && d.samples[0].len() == max_f);
    let _ = std::fs::remove_dir_all(&dir);
}

fn step_until(h: &mut Harness<'_, FlatfieldApp>, what: &str, cond: impl Fn(&FlatfieldApp) -> bool) {
    let t0 = Instant::now();
    while t0.elapsed().as_secs() < 60 {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!(
        "timeout {what}: {:?} {:?}",
        h.state().screen(),
        h.state().error_message()
    );
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .scroll_to_me();
    h.run_steps(2);
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap()
        .click_accesskit();
    h.run_steps(2);
}

fn open_review(
    size: Vec2,
    wgpu: bool,
) -> (Harness<'static, FlatfieldApp>, Arc<FakeBackend>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ff-lui-{}-{}", size.x as u32, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fake = Arc::new(FakeBackend::delay_gain(0, 1.0));
    let be: Arc<dyn Backend> = Arc::new(Exclusive::new(Arc::clone(&fake) as Arc<dyn Backend>));
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let b = Harness::builder().with_size(size).with_render_cursor(false);
    let mut h = if wgpu { b.wgpu() } else { b }.build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, be, true);
        a.set_session_store(Some(sessions), Some(recents));
        a.set_countdown_s(0.0);
        a
    });
    step_until(&mut h, "devices", |s| !s.devices_loading());
    let path = dir.join("s.flatfield");
    let fix =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    std::fs::copy(fix, &path).unwrap();
    h.state_mut().open_session(&path);
    h.step();
    step_until(&mut h, "review solved", |s| {
        !s.is_solving() && s.solved_review().is_some()
    });
    h.run_steps(2);
    (h, fake, dir)
}

#[test]
fn valid_level_gates_per_route_and_ui_switch_stop() {
    let g = parse_dump(r#"[{"id":1,"type":"PipeWire:Interface:Node","info":{"props":{"node.name":"easyeffects_sink","media.class":"Audio/Sink"}}}]"#).unwrap();
    assert!(detect_effects_warning(&g).is_some_and(|w| w.contains("EasyEffects")));
    let mut conn = Connected::new();
    assert!(conn.ready_to_measure().is_err());
    let devs = FakeBackend::delay_gain(0, 1.0).devices().unwrap();
    conn.reconcile(&devs, &[], Scenario::Laptop, false);
    assert!(conn.ready_to_measure().is_err());
    let lr = LevelReading {
        bands: vec![(1_000.0, 72.0)],
        calibrated: true,
    };
    conn.accept_assumed_reading(lr.clone()).unwrap();
    assert!(conn.ready_to_measure().is_ok());
    conn.reconcile(&[], &[], Scenario::Laptop, false);
    assert!(conn.ready_to_measure().is_err());

    let (mut h, fake, dir) = open_review(Vec2::new(1280.0, 900.0), false);
    assert!(
        h.query_by_label_contains("Check the volume on the Level page before listening")
            .is_some()
    );
    assert!(h.query_by_label("With correction").is_none());
    h.key_press(Key::Space);
    h.state_mut()
        .listen_state_mut()
        .set_source(ListenSource::Noise);
    h.run_steps(3);
    assert!(fake.loop_peaks.lock().unwrap().is_empty() && !h.state().is_playing());

    h.state_mut().assume_level_reading(lr);
    h.run_steps(2);
    click(&mut h, "With correction");
    step_until(&mut h, "play", |s| s.listen_state().is_playing());
    assert!(h.state().listen_state().is_corrected() && h.state().is_playing());
    h.key_press(Key::Space);
    h.run_steps(2);
    assert!(!h.state().listen_state().is_corrected());
    h.key_press(Key::Space);
    h.run_steps(2);
    assert!(h.state().listen_state().is_corrected());
    h.state_mut().set_screen(Screen::Export);
    step_until(&mut h, "stop on leave", |s| !s.listen_state().is_playing());
    assert!(!fake.loop_peaks.lock().unwrap().is_empty());
    h.state_mut().set_screen(Screen::Review);
    h.run_steps(2);
    click(&mut h, "Without correction");
    step_until(&mut h, "play 2", |s| s.listen_state().is_playing());
    // Only one Stop button (the header's "Stop sound") — never a duplicate inside the panel.
    assert!(h.query_by_label("Stop").is_none());
    click(&mut h, "Stop sound");
    step_until(&mut h, "stop btn", |s| !s.listen_state().is_playing());
    // Song longer than 60 s shows "Playing the first minute".
    let long_wav = dir.join("long.wav");
    {
        use std::io::Write as _;
        let (mut f, n65) = (std::fs::File::create(&long_wav).unwrap(), 8_000usize * 65);
        let mut hdr = wav_bytes(8_000, 1, 8, false, 0);
        hdr[4..8].copy_from_slice(&((36 + n65) as u32).to_le_bytes());
        hdr[40..44].copy_from_slice(&(n65 as u32).to_le_bytes());
        f.write_all(&hdr).unwrap();
        let sec: Vec<u8> = (0..8_000)
            .map(|i| (0.3 * (TAU * 440.0 * i as f64 / 8_000.0).sin() * 127.0 + 128.0) as u8)
            .collect();
        for _ in 0..65 {
            f.write_all(&sec).unwrap();
        }
    }
    h.state_mut()
        .listen_state_mut()
        .set_source(ListenSource::Song {
            name: "long.wav".into(),
            path: long_wav,
        });
    click(&mut h, "With correction");
    step_until(&mut h, "play long", |s| s.listen_state().is_playing());
    assert!(
        h.query_by_label_contains("Playing the first minute")
            .is_some()
    );
    h.key_press(Key::Escape);
    step_until(&mut h, "stop esc", |s| !s.listen_state().is_playing());
    let solved = h.state().solved_review().unwrap();
    assert_eq!(
        export_correction_for_listen(solved, false).0.channels.len(),
        solved.primary.correction.channels.len()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "writes offscreen panel screenshots into audit/listen/"]
fn render_listen_panel_screenshots() {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../audit/listen");
    std::fs::create_dir_all(&out).unwrap();
    let lr = LevelReading {
        bands: vec![(1_000.0, 72.0)],
        calibrated: true,
    };
    let cases = [
        (1280.0, 800.0, "panel-1280.png"),
        (960.0, 760.0, "panel-960.png"),
        (390.0, 844.0, "panel-390.png"),
    ];
    for (w, hp, name) in cases {
        let (mut h, _, dir) = open_review(Vec2::new(w, hp), true);
        h.state_mut().assume_level_reading(lr.clone());
        h.run_steps(2);
        click(&mut h, "With correction");
        step_until(&mut h, "shot play", |s| s.listen_state().is_playing());
        h.get_all_by_label("With correction")
            .find(|n| n.accesskit_node().role() == egui::Role::Button)
            .unwrap()
            .scroll_to_me();
        h.run_steps(4);
        h.render().expect("render").save(out.join(name)).unwrap();
        h.state_mut().listen_state_mut().stop();
        step_until(&mut h, "shot stop", |s| !s.listen_state().is_playing());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
#[ignore = "benchmarks 60 s 192 kHz stereo decode + resample in release mode"]
fn decode_60s_192khz_stereo_under_2s_release() {
    use std::io::Write as _;
    let dir = std::env::temp_dir().join(format!("ff-listen-perf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("60s_192k_stereo.wav");
    {
        let frames = 192_000usize * 60;
        let dl = frames * 2 * 2;
        let mut f = std::fs::File::create(&wav).unwrap();
        let mut hdr = wav_bytes(192_000, 2, 16, false, 0);
        hdr[4..8].copy_from_slice(&((36 + dl) as u32).to_le_bytes());
        hdr[40..44].copy_from_slice(&(dl as u32).to_le_bytes());
        f.write_all(&hdr).unwrap();
        let sec = wav_bytes(192_000, 2, 16, false, 192_000);
        for _ in 0..60 {
            f.write_all(&sec[44..]).unwrap();
        }
    }
    let t0 = Instant::now();
    let decoded = decode_song(&wav, 44_100).unwrap();
    let elapsed = t0.elapsed().as_secs_f64();
    eprintln!(
        "60 s 192 kHz stereo -> 44.1 kHz decoded+resampled in {elapsed:.3} s ({} frames)",
        decoded.samples[0].len()
    );
    assert!(decoded.samples[0].len() >= 44_100 * 59);
    assert!(elapsed < 2.0, "took {elapsed:.3} s (>= 2.0 s)");
    let _ = std::fs::remove_dir_all(&dir);
}
