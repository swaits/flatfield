//! Private PipeWire null-sink stop-latency and continuity tests for Listen (idle and CPU-loaded).

#[cfg(target_os = "linux")]
mod pw_test_helpers {
    use flatfield_audio::pipewire::{self, GraphSource, LivePipeWire, Server};
    use std::process::{Child, Command, Stdio};

    pub struct NullSink;
    impl GraphSource for NullSink {
        fn snapshot(&self) -> Server {
            let mut g = pipewire::detect().graph().expect("private PipeWire graph");
            for n in &mut g.nodes {
                if n.name.starts_with("qc_null_sink") {
                    n.device_api = Some("alsa".into());
                    n.factory = Some("api.alsa.test".into());
                    n.is_virtual = false;
                }
            }
            Server::Graph(g)
        }
        fn set_unity(&self, n: &pipewire::PwNode) {
            LivePipeWire.set_unity(n)
        }
        fn monitor(&self, p: u32, h: &[u64]) -> Option<pipewire::GraphMonitor> {
            LivePipeWire.monitor(p, h)
        }
        fn xruns(&self) -> Option<pipewire::XrunWatch> {
            LivePipeWire.xruns()
        }
    }

    pub fn spawn_raw_recorder(sink: &str, latency_samples: u32) -> Child {
        let lat = latency_samples.to_string();
        let args = [
            "--raw",
            "--target",
            sink,
            "--latency",
            &lat,
            "-P",
            "stream.capture.sink=true",
            "-P",
            "node.dont-reconnect=true",
            "--rate",
            "48000",
            "--channels",
            "2",
            "--format",
            "f32",
            "-",
        ];
        let mut cmd = if std::path::Path::new("/usr/bin/stdbuf").is_file() {
            let mut c = Command::new("/usr/bin/stdbuf");
            c.args(["-o0", "pw-record"]).args(args);
            c
        } else {
            let mut c = Command::new("pw-record");
            c.args(args);
            c
        };
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pw-record")
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires private PipeWire server"]
fn listen_stop_under_100ms_idle_and_loaded() {
    use flatfield_audio::pipewire::{self, device_id};
    use flatfield_audio::{
        AudioError, Backend, CpalBackend, ListenControls, ListenStreamRequest, StopHandle,
    };
    use pw_test_helpers::{NullSink, spawn_raw_recorder};
    use std::io::Read as _;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    assert_eq!(std::env::var("PIPEWIRE_REMOTE").unwrap(), "flatfield-qc");
    assert!(
        std::env::var("PIPEWIRE_RUNTIME_DIR")
            .unwrap()
            .starts_with("/tmp/")
    );

    let rate = 48_000u32;
    let tone: Vec<f32> = (0..rate as usize)
        .map(|i| 0.25 * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin())
        .collect();
    let silence = vec![0.0f32; rate as usize];
    let dry = Arc::new([tone.clone(), tone.clone()]);
    let silent_dry = Arc::new([silence.clone(), silence]);
    let be = Arc::new(CpalBackend::with_detection(Arc::new(NullSink), || {
        panic!("no hw")
    }));
    let pw = |a: &[&str]| {
        Command::new("pw-cli")
            .args(a)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
    };
    let node_id = |s: &str| pipewire::detect().graph().unwrap().node(s).unwrap().id;
    // Keep one already-connected interactive pw-cli so triggers don't pay fork+exec
    // latency inside the stop-latency stopwatch on a heavily loaded host.
    let mut pw_cli = Command::new("pw-cli")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn interactive pw-cli");
    let pw_in = Arc::new(Mutex::new(pw_cli.stdin.take().unwrap()));
    // Wait briefly so interactive pw-cli completes its initial handshake before timing.
    std::thread::sleep(Duration::from_millis(80));
    let pw_send = |line: String| {
        use std::io::Write as _;
        let mut stdin = pw_in.lock().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    };

    // Measure the recorder + 512-byte pipe delay directly:
    // 1) pipe burst interval between consecutive blocking reads (recorder buffering cadence),
    // 2) step-response delay from flipping corrected false->true (silence->tone) to the first
    //    non-zero 512-byte read arriving from pw-record (conservative upper bound).
    let rec_delay_ms = {
        let mut rec = spawn_raw_recorder("qc_null_sink", 256);
        let mut out = rec.stdout.take().unwrap();
        let first_heard = Arc::new(Mutex::new(None::<Instant>));
        let first_read = Arc::new(AtomicBool::new(false));
        let bursts = Arc::new(Mutex::new(Vec::<f64>::new()));
        let (fh_r, fr_r, br_r) = (
            Arc::clone(&first_heard),
            Arc::clone(&first_read),
            Arc::clone(&bursts),
        );
        let reader = std::thread::spawn(move || {
            let mut b = [0u8; 512];
            let mut prev_burst = None::<Instant>;
            while let Ok(n) = out.read(&mut b) {
                if n == 0 {
                    break;
                }
                let now = Instant::now();
                if let Some(prev) = prev_burst {
                    let dt = now.duration_since(prev).as_secs_f64() * 1000.0;
                    if dt > 0.5 {
                        br_r.lock().unwrap().push(dt);
                    }
                }
                prev_burst = Some(now);
                fr_r.store(true, Ordering::SeqCst);
                if b[..n]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|&c| f32::from_le_bytes(c).abs() > 1e-4)
                {
                    let mut g = fh_r.lock().unwrap();
                    if g.is_none() {
                        *g = Some(now);
                    }
                }
            }
        });
        let stop = StopHandle::new();
        let controls = Arc::new(ListenControls::new(false));
        let req = ListenStreamRequest {
            dry: Arc::clone(&silent_dry),
            wet: Arc::clone(&dry),
            sample_rate: rate,
            ceiling_dbfs: -10.0,
            stop: stop.clone(),
            controls: Arc::clone(&controls),
        };
        let (be2, dev) = (Arc::clone(&be), device_id("qc_null_sink"));
        let player = std::thread::spawn(move || be2.play_listen(&dev, req));
        let t0 = Instant::now();
        while !first_read.load(Ordering::SeqCst) || controls.pos_frames.load(Ordering::Relaxed) == 0
        {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "recorder delay calibration: playback or pw-record did not start"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(120));
        assert!(
            first_heard.lock().unwrap().is_none(),
            "recorder delay calibration saw non-zero bytes during silence (header or leakage)"
        );
        let t_step = Instant::now();
        controls.corrected.store(true, Ordering::SeqCst);
        let t_wait = Instant::now();
        let heard = loop {
            if let Some(t) = *first_heard.lock().unwrap() {
                break t;
            }
            assert!(
                t_wait.elapsed() < Duration::from_secs(5),
                "recorder delay calibration: never heard step tone"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        stop.stop();
        let res = player.join().unwrap();
        assert!(res.is_ok(), "calibration play_listen failed: {res:?}");
        let _ = (rec.kill(), rec.wait(), reader.join());
        let step_ms = heard.duration_since(t_step).as_secs_f64() * 1000.0;
        let all_bs = bursts.lock().unwrap().clone();
        let mut bs = if all_bs.len() > 4 {
            all_bs[2..].to_vec()
        } else {
            all_bs
        };
        bs.sort_by(f64::total_cmp);
        let med_burst = bs.get(bs.len() / 2).copied().unwrap_or(0.0);
        let p95_burst = bs.get((bs.len() * 95) / 100).copied().unwrap_or(med_burst);
        eprintln!(
            "measured recorder+pipe delay (512-byte reads): pipe_burst_median={med_burst:.1} ms, pipe_burst_p95={p95_burst:.1} ms, step_end_to_end={step_ms:.1} ms (adding pipe_burst_median={med_burst:.1} ms)"
        );
        med_burst.max(5.3)
    };

    #[derive(Clone, Copy)]
    enum Expected {
        Stopped,
        VolumeChanged,
        DeviceGone,
    }

    let signed_ms = |a: Instant, b: Instant| -> f64 {
        if a >= b {
            a.duration_since(b).as_secs_f64() * 1000.0
        } else {
            -(b.duration_since(a).as_secs_f64() * 1000.0)
        }
    };

    let measure = |label: &str, sink: &str, expected: Expected, act: &dyn Fn(u64, &StopHandle)| {
        let sid = node_id(sink);
        let mut rec = spawn_raw_recorder(sink, 256);
        let mut out = rec.stdout.take().unwrap();
        let last_s = Arc::new(Mutex::new(None::<Instant>));
        let saw = Arc::new(AtomicBool::new(false));
        let (ls_r, saw_r) = (Arc::clone(&last_s), Arc::clone(&saw));
        let reader = std::thread::spawn(move || {
            let mut b = [0u8; 512];
            while let Ok(n) = out.read(&mut b) {
                if n == 0 {
                    break;
                }
                if b[..n]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|&c| f32::from_le_bytes(c).abs() > 1e-4)
                {
                    *ls_r.lock().unwrap() = Some(Instant::now());
                    saw_r.store(true, Ordering::SeqCst);
                }
            }
        });
        let (stop, be2, dev) = (StopHandle::new(), Arc::clone(&be), device_id(sink));
        let player_done = Arc::new(AtomicBool::new(false));
        let pd_r = Arc::clone(&player_done);
        let controls = Arc::new(ListenControls::new(true));
        let req = ListenStreamRequest {
            dry: Arc::clone(&dry),
            wet: Arc::clone(&dry),
            sample_rate: rate,
            ceiling_dbfs: -10.0,
            stop: stop.clone(),
            controls: Arc::clone(&controls),
        };
        let player = std::thread::spawn(move || {
            let res = be2.play_listen(&dev, req);
            pd_r.store(true, Ordering::SeqCst);
            res
        });
        let t0 = Instant::now();
        while controls.pos_frames.load(Ordering::Relaxed) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(5),
                "{label}: play_listen never started writing"
            );
            assert!(
                !player_done.load(Ordering::SeqCst),
                "{label}: play_listen ended before writing"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        saw.store(false, Ordering::SeqCst);
        while !saw.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(5), "{label}: no sound");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(120));
        let t_act = Instant::now();
        let last_before = *last_s.lock().unwrap();
        let ended_early = player_done.load(Ordering::SeqCst);
        let age_before_ms = last_before
            .map(|t| signed_ms(t_act, t))
            .unwrap_or(f64::INFINITY);
        act(sid, &stop);
        let t_flag = {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !stop.is_stopped() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            signed_ms(Instant::now(), t_act)
        };
        let res = player.join().unwrap();
        let t_ret = signed_ms(Instant::now(), t_act);
        std::thread::sleep(Duration::from_millis(150));
        let _ = (rec.kill(), rec.wait(), reader.join());
        let last = last_s.lock().unwrap().expect("sound");
        let raw_ms = signed_ms(last, t_act);
        let total_ms = raw_ms + rec_delay_ms;
        eprintln!(
            "{label}: raw={raw_ms:+.1} ms + rec_delay={rec_delay_ms:.1} ms = {total_ms:.1} ms (age_before={age_before_ms:.1} ms, stop_flag={t_flag:.1} ms, player_ret={t_ret:.1} ms, ended_early={ended_early}, result={res:?})"
        );
        assert!(
            !ended_early,
            "{label}: play_listen ended BEFORE trigger (result={res:?}, age_before={age_before_ms:.1} ms)"
        );
        assert!(
            age_before_ms <= 50.0,
            "{label}: no sound heard in 50 ms before trigger (age_before={age_before_ms:.1} ms, raw={raw_ms:+.1} ms, result={res:?})"
        );
        match expected {
            Expected::Stopped => {
                assert!(res.is_ok(), "{label}: expected Ok(()), got {res:?}");
            }
            Expected::VolumeChanged => {
                assert!(
                    matches!(&res, Err(AudioError::Backend(msg)) if msg.to_lowercase().contains("volume")),
                    "{label}: expected volume-change error, got {res:?}"
                );
            }
            Expected::DeviceGone => {
                assert!(
                    matches!(&res, Err(AudioError::Backend(msg)) if msg.to_lowercase().contains("disconnected")),
                    "{label}: expected disconnected error, got {res:?}"
                );
            }
        }
        assert!(
            total_ms < 100.0,
            "{label}: {total_ms:.1} ms (raw {raw_ms:+.1} + rec {rec_delay_ms:.1}) >= 100 ms"
        );
    };

    for loaded in [false, true] {
        let burn = Arc::new(AtomicBool::new(loaded));
        let bs: Vec<_> = (0..if loaded { 4 } else { 0 })
            .map(|_| {
                let b = Arc::clone(&burn);
                std::thread::spawn(move || {
                    let mut x = 1.0f64;
                    while b.load(Ordering::Relaxed) {
                        x = (x + 1.0).sin().cos();
                    }
                    std::hint::black_box(x);
                })
            })
            .collect();
        let tag = if loaded { "loaded" } else { "idle" };
        measure(
            &format!("stop ({tag})"),
            "qc_null_sink",
            Expected::Stopped,
            &|_, s| s.stop(),
        );
        let id_s = node_id("qc_null_sink").to_string();
        assert!(pw(&["set-param", &id_s, "Props", "{ channelVolumes: [ 1, 1 ] }"]).success());
        measure(
            &format!("volume_change ({tag})"),
            "qc_null_sink",
            Expected::VolumeChanged,
            &|id, _| {
                pw_send(format!(
                    "set-param {id} Props {{ channelVolumes: [ 0.5, 0.5 ] }}"
                ));
            },
        );
        assert!(pw(&["set-param", &id_s, "Props", "{ channelVolumes: [ 1, 1 ] }"]).success());
        let drop_s = format!("qc_null_sink_drop_{tag}");
        measure(
            &format!("dropped_device ({tag})"),
            &drop_s,
            Expected::DeviceGone,
            &|id, _| {
                pw_send(format!("destroy {id}"));
            },
        );
        burn.store(false, Ordering::Relaxed);
        for b in bs {
            let _ = b.join();
        }
    }
    drop(pw_in);
    let _ = (pw_cli.kill(), pw_cli.wait());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires private PipeWire server"]
fn listen_60s_uninterrupted_idle_and_loaded() {
    use flatfield_audio::pipewire::{self, device_id};
    use flatfield_audio::{Backend, CpalBackend, ListenControls, ListenStreamRequest, StopHandle};
    use pw_test_helpers::{NullSink, spawn_raw_recorder};
    use std::io::Read as _;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    assert_eq!(std::env::var("PIPEWIRE_REMOTE").unwrap(), "flatfield-qc");
    assert!(
        std::env::var("PIPEWIRE_RUNTIME_DIR")
            .unwrap()
            .starts_with("/tmp/")
    );

    let rate = 48_000u32;
    let total_secs = 60usize;
    let total_frames = rate as usize * total_secs;
    // Continuous 60 s stereo musical passage: sustained multi-harmonic chord + melody
    // so neither channel drops into silence, with distinct dry vs wet harmonic tilt.
    let mut dry_l = vec![0.0f32; total_frames];
    let mut dry_r = vec![0.0f32; total_frames];
    let mut wet_l = vec![0.0f32; total_frames];
    let mut wet_r = vec![0.0f32; total_frames];
    let chords = [
        [130.81f64, 196.0, 261.63, 329.63],
        [110.0, 164.81, 220.0, 329.63],
        [146.83, 220.0, 293.66, 349.23],
        [196.0, 246.94, 293.66, 392.0],
    ];
    let r_f64 = f64::from(rate);
    for i in 0..total_frames {
        let t = i as f64 / r_f64;
        let ch = chords[(i / (rate as usize * 2)) & 3];
        let base_l = 0.14 * (std::f64::consts::TAU * ch[0] * t).sin()
            + 0.10 * (std::f64::consts::TAU * ch[1] * t + 0.7).sin()
            + 0.08 * (std::f64::consts::TAU * ch[2] * t + 1.3).sin()
            + 0.06 * (std::f64::consts::TAU * ch[3] * t + 2.1).sin();
        let base_r = 0.14 * (std::f64::consts::TAU * ch[0] * t + 0.9).cos()
            + 0.10 * (std::f64::consts::TAU * ch[1] * t + 1.4).sin()
            + 0.08 * (std::f64::consts::TAU * ch[2] * t + 2.0).cos()
            + 0.06 * (std::f64::consts::TAU * ch[3] * t + 0.4).sin();
        dry_l[i] = base_l as f32;
        dry_r[i] = base_r as f32;
        wet_l[i] = (0.85 * base_l + 0.08 * (std::f64::consts::TAU * ch[2] * 2.0 * t).sin()) as f32;
        wet_r[i] =
            (0.85 * base_r + 0.08 * (std::f64::consts::TAU * ch[2] * 2.0 * t + 1.1).cos()) as f32;
    }
    let dry = Arc::new([dry_l, dry_r]);
    let wet = Arc::new([wet_l, wet_r]);
    let be = Arc::new(CpalBackend::with_detection(Arc::new(NullSink), || {
        panic!("no hw")
    }));
    let pw = |a: &[&str]| {
        Command::new("pw-cli")
            .args(a)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
    };
    let other_id = pipewire::detect()
        .graph()
        .unwrap()
        .node("qc_null_sink_other")
        .expect("qc_null_sink_other in private server")
        .id
        .to_string();

    for loaded in [false, true] {
        let tag = if loaded { "loaded" } else { "idle" };
        let burn = Arc::new(AtomicBool::new(loaded));
        let bs: Vec<_> = (0..if loaded { 4 } else { 0 })
            .map(|_| {
                let b = Arc::clone(&burn);
                std::thread::spawn(move || {
                    let mut x = 1.0f64;
                    while b.load(Ordering::Relaxed) {
                        x = (x + 1.0).sin().cos();
                    }
                    std::hint::black_box(x);
                })
            })
            .collect();

        let mut rec = spawn_raw_recorder("qc_null_sink", 2048);
        let mut out = rec.stdout.take().unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let stopping = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Mutex::new((0usize, 0usize))); // (max_gap_frames, audible_frames)
        let (st_r, sp_r, stats_r) = (
            Arc::clone(&started),
            Arc::clone(&stopping),
            Arc::clone(&stats),
        );
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let mut carry = Vec::<u8>::new();
            let mut seen_audio = false;
            let mut cur_gap = 0usize;
            let mut max_gap = 0usize;
            let mut audible = 0usize;
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                carry.extend_from_slice(&buf[..n]);
                let usable = (carry.len() / 8) * 8;
                let track = !sp_r.load(Ordering::SeqCst);
                for frame in carry[..usable].as_chunks::<8>().0 {
                    let l = f32::from_le_bytes(frame[0..4].try_into().unwrap()).abs();
                    let r = f32::from_le_bytes(frame[4..8].try_into().unwrap()).abs();
                    let loud = l > 1e-3 || r > 1e-3;
                    if !seen_audio {
                        if loud {
                            seen_audio = true;
                            st_r.store(true, Ordering::SeqCst);
                            audible += 1;
                        }
                    } else if track {
                        if loud {
                            max_gap = max_gap.max(cur_gap);
                            cur_gap = 0;
                            audible += 1;
                        } else {
                            cur_gap += 1;
                        }
                    }
                }
                carry.drain(..usable);
            }
            *stats_r.lock().unwrap() = (max_gap, audible);
        });

        let stop = StopHandle::new();
        let controls = Arc::new(ListenControls::new(false));
        let player_done = Arc::new(AtomicBool::new(false));
        let (be2, dev, pd_r) = (
            Arc::clone(&be),
            device_id("qc_null_sink"),
            Arc::clone(&player_done),
        );
        let req = ListenStreamRequest {
            dry: Arc::clone(&dry),
            wet: Arc::clone(&wet),
            sample_rate: rate,
            ceiling_dbfs: -10.0,
            stop: stop.clone(),
            controls: Arc::clone(&controls),
        };
        let player = std::thread::spawn(move || {
            let res = be2.play_listen(&dev, req);
            pd_r.store(true, Ordering::SeqCst);
            res
        });

        let t_wait = Instant::now();
        while !started.load(Ordering::SeqCst) {
            assert!(
                t_wait.elapsed() < Duration::from_secs(5),
                "60s ({tag}): no sound started"
            );
            assert!(
                !player_done.load(Ordering::SeqCst),
                "60s ({tag}): play_listen ended before sound started"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        let t_start = Instant::now();
        let mut other_stream: Option<std::process::Child> = None;
        let mut switches = 0usize;
        for sec in 1..=total_secs {
            let target = t_start + Duration::from_secs(sec as u64);
            while Instant::now() < target {
                assert!(
                    !player_done.load(Ordering::SeqCst),
                    "60s ({tag}): play_listen ended early at {:.2} s (switches={switches})",
                    t_start.elapsed().as_secs_f64()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            if sec < total_secs {
                controls.corrected.fetch_xor(true, Ordering::SeqCst);
                switches += 1;
            }
            // Unrelated server activity: start/stop a stream on another sink & change its volume.
            if sec == 10 || sec == 35 {
                assert!(
                    pw(&[
                        "set-param",
                        &other_id,
                        "Props",
                        "{ channelVolumes: [ 0.4, 0.4 ] }"
                    ])
                    .success()
                );
                other_stream = Some(spawn_raw_recorder("qc_null_sink_other", 2048));
            } else if sec == 13 || sec == 38 {
                if let Some(mut child) = other_stream.take() {
                    let _ = (child.kill(), child.wait());
                }
                assert!(
                    pw(&[
                        "set-param",
                        &other_id,
                        "Props",
                        "{ channelVolumes: [ 1, 1 ] }"
                    ])
                    .success()
                );
            }
        }
        if let Some(mut child) = other_stream.take() {
            let _ = (child.kill(), child.wait());
        }
        let ended_early = player_done.load(Ordering::SeqCst);
        let elapsed_s = t_start.elapsed().as_secs_f64();
        stopping.store(true, Ordering::SeqCst);
        stop.stop();
        let res = player.join().unwrap();
        let _ = (rec.kill(), rec.wait(), reader.join());
        burn.store(false, Ordering::Relaxed);
        for b in bs {
            let _ = b.join();
        }

        let (max_gap_frames, audible_frames) = *stats.lock().unwrap();
        let max_gap_ms = max_gap_frames as f64 / f64::from(rate) * 1000.0;
        let audible_secs = audible_frames as f64 / f64::from(rate);
        let (bsz, min_fill, xruns, written) = (
            controls.buffer_frames.load(Ordering::Relaxed),
            controls.min_fill_frames.load(Ordering::Relaxed),
            controls.xruns.load(Ordering::Relaxed),
            controls.frames_written.load(Ordering::Relaxed),
        );
        let min_fill_ms = if min_fill != usize::MAX {
            min_fill as f64 / f64::from(rate) * 1000.0
        } else {
            -1.0
        };
        let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
        eprintln!(
            "60s ({tag}): elapsed={elapsed_s:.2} s, audible={audible_secs:.2} s, switches={switches}, recorder_max_gap={max_gap_ms:.2} ms, buf={bsz} ({:.1} ms), min_fill={min_fill} ({min_fill_ms:.1} ms), xruns={xruns}, written={written}, load={}, ended_early={ended_early}, result={res:?}",
            bsz as f64 / f64::from(rate) * 1000.0,
            load.trim(),
        );
        assert!(!ended_early && res.is_ok(), "60s ({tag}): {res:?}");
        assert!(
            xruns == 0 && min_fill > 0 && min_fill < usize::MAX && written >= total_frames,
            "60s ({tag}): xruns={xruns} min_fill={min_fill} written={written}/{total_frames}"
        );
        assert!(
            max_gap_ms <= 5.0,
            "60s ({tag}): max_gap {max_gap_ms:.2} ms > 5.0 ms"
        );
        assert!(
            audible_secs >= 59.0,
            "60s ({tag}): only {audible_secs:.2} s audible (< 59.0 s)"
        );
    }
}
