//! Private PipeWire null-sink stop-latency tests for Listen (idle and CPU-loaded).

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires private PipeWire server"]
fn listen_stop_under_100ms_idle_and_loaded() {
    use flatfield_audio::pipewire::{self, GraphSource, LivePipeWire, Server, device_id};
    use flatfield_audio::{Backend, CpalBackend, ListenControls, ListenStreamRequest, StopHandle};
    use std::io::Read as _;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    assert_eq!(std::env::var("PIPEWIRE_REMOTE").unwrap(), "flatfield-qc");
    assert!(
        std::env::var("PIPEWIRE_RUNTIME_DIR")
            .unwrap()
            .starts_with("/tmp/")
    );
    struct NullSink;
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
    let rate = 48_000u32;
    let tone: Vec<f32> = (0..rate as usize)
        .map(|i| 0.25 * (std::f32::consts::TAU * 440.0 * i as f32 / rate as f32).sin())
        .collect();
    let dry = Arc::new([tone.clone(), tone]);
    let be = Arc::new(CpalBackend::with_detection(Arc::new(NullSink), || {
        panic!("no hw")
    }));
    let pw = |a: &[&str]| Command::new("pw-cli").args(a).status().unwrap();
    let node_id = |s: &str| pipewire::detect().graph().unwrap().node(s).unwrap().id;
    let measure = |label: &str, sink: &str, act: &dyn Fn(u64, &StopHandle)| {
        let sid = node_id(sink);
        let a = [
            "--target",
            sink,
            "-P",
            "stream.capture.sink=true",
            "--rate",
            "48000",
            "--channels",
            "2",
            "--format",
            "f32",
            "-",
        ];
        let mut cmd = Command::new("pw-record");
        cmd.args(a).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut rec = cmd.spawn().unwrap();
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
        let req = ListenStreamRequest {
            dry: Arc::clone(&dry),
            wet: Arc::clone(&dry),
            sample_rate: rate,
            ceiling_dbfs: -10.0,
            stop: stop.clone(),
            controls: Arc::new(ListenControls::new(true)),
        };
        let player = std::thread::spawn(move || be2.play_listen(&dev, req));
        let t0 = Instant::now();
        while !saw.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(5), "{label}: no sound");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(120));
        let t_act = Instant::now();
        act(sid, &stop);
        let _ = player.join().unwrap();
        std::thread::sleep(Duration::from_millis(150));
        let _ = (rec.kill(), rec.wait(), reader.join());
        let last = last_s.lock().unwrap().expect("sound");
        let ms = last.saturating_duration_since(t_act).as_secs_f64() * 1000.0;
        eprintln!("{label}: last sound {ms:.1} ms after trigger (floor <100 ms, reach <60 ms)");
        assert!(ms < 100.0, "{label}: {ms:.1} ms >= 100 ms");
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
        measure(&format!("stop ({tag})"), "qc_null_sink", &|_, s| s.stop());
        let id_s = node_id("qc_null_sink").to_string();
        assert!(pw(&["set-param", &id_s, "Props", "{ channelVolumes: [ 1, 1 ] }"]).success());
        measure(
            &format!("volume_change ({tag})"),
            "qc_null_sink",
            &|id, _| {
                assert!(
                    pw(&[
                        "set-param",
                        &id.to_string(),
                        "Props",
                        "{ channelVolumes: [ 0.5, 0.5 ] }"
                    ])
                    .success()
                );
            },
        );
        assert!(pw(&["set-param", &id_s, "Props", "{ channelVolumes: [ 1, 1 ] }"]).success());
        let drop_s = format!("qc_null_sink_drop_{tag}");
        measure(&format!("dropped_device ({tag})"), &drop_s, &|id, _| {
            let _ = pw(&["destroy", &id.to_string()]);
        });
        burn.store(false, Ordering::Relaxed);
        for b in bs {
            let _ = b.join();
        }
    }
}
