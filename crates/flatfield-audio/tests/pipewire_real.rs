//! Real-device checks of the PipeWire route, with EasyEffects running.
//! They make NO sound: playback is digital silence.
//!
//! Run: `cargo test -p flatfield-audio --test pipewire_real -- --ignored --nocapture --test-threads=1`

use flatfield_audio::pipewire::{self, PwGraph};
use flatfield_audio::{Backend, CpalBackend, Exclusive, PlayRecordRequest, RecordRequest};
use flatfield_dsp::fft;
use std::sync::Arc;
use std::time::Duration;

const UMIK: &str = "UMIK-2";

fn graph() -> PwGraph {
    pipewire::detect().graph().expect("PipeWire is running")
}

fn names(be: &dyn Backend) -> (String, String) {
    let devs = be.devices().unwrap();
    let mic = devs
        .iter()
        .find(|d| d.is_input && d.name.contains(UMIK))
        // Without the UMIK-2 plugged in, the built-in mic proves the route.
        .or_else(|| devs.iter().find(|d| d.is_input))
        .expect("a hardware source listed")
        .name
        .clone();
    println!("mic: {mic}");
    let spk = devs
        .iter()
        .find(|d| d.is_output && d.plain_name(false) == "Built-in speakers")
        .expect("built-in speakers listed")
        .name
        .clone();
    (mic, spk)
}

/// Our streams and what each is linked to, as `pw-dump` shows them.
/// (stream name, media class, linked nodes, volume, channel volumes).
type StreamLinks = (String, String, Vec<String>, Option<f64>, Vec<f64>);

fn our_links() -> Vec<StreamLinks> {
    let g = graph();
    g.streams_of(std::process::id())
        .map(|n| {
            (
                n.name.clone(),
                n.media_class.clone(),
                g.peers(n),
                n.volume,
                n.channel_volumes.clone(),
            )
        })
        .collect()
}

fn pw_link_lines() -> String {
    let out = std::process::Command::new("pw-link")
        .arg("-l")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    // Only the blocks for our own (ALSA plugin) streams.
    let mut keep = String::new();
    let mut on = false;
    for line in text.lines() {
        if !line.starts_with(' ') {
            on = line.contains("alsa_capture.") || line.contains("alsa_playback.");
        }
        if on {
            keep.push_str(line);
            keep.push('\n');
        }
    }
    keep
}

fn assert_easyeffects_running() {
    let g = graph();
    assert!(
        g.nodes.iter().any(|n| n.name == "easyeffects_sink"),
        "EasyEffects must be running for this test"
    );
}

/// A: capture from the UMIK node through PipeWire links straight to the
/// hardware source, never to easyeffects_source.
#[test]
#[ignore = "needs PipeWire, EasyEffects and the owner's UMIK-2"]
fn capture_links_straight_to_umik_node() {
    assert_easyeffects_running();
    let be = Arc::new(CpalBackend::new());
    let (mic, _) = names(be.as_ref());
    let be2 = Arc::clone(&be);
    let mic2 = mic.clone();
    let t = std::thread::spawn(move || be2.record(&mic2, RecordRequest::seconds(2.0, 48_000)));
    std::thread::sleep(Duration::from_millis(1000));
    let links = our_links();
    let pwl = pw_link_lines();
    let cap = t.join().unwrap().unwrap();
    println!("pw-link -l (our streams):\n{pwl}");
    println!("pw-dump links: {links:?}");
    let rms = (cap.samples.iter().map(|s| s * s).sum::<f64>() / cap.samples.len() as f64).sqrt();
    println!(
        "captured {} samples at {} Hz, {:.1} dBFS RMS",
        cap.samples.len(),
        cap.input_sample_rate,
        20.0 * rms.log10()
    );
    let node = pipewire::node_of(&mic).unwrap();
    let ours: Vec<_> = links
        .iter()
        .filter(|l| l.1 == "Stream/Input/Audio")
        .collect();
    assert_eq!(ours.len(), 1, "{links:?}");
    assert_eq!(ours[0].2, vec![node.to_string()], "{links:?}");
    assert_eq!(ours[0].3, Some(1.0), "stream volume must be 100 %");
    assert_eq!(cap.input_sample_rate, 48_000);
    assert!(rms > 0.0 && rms < 0.5, "rms {rms}");
}

/// B: playback (digital silence) links straight to the built-in hardware
/// sink, never to easyeffects_sink.
#[test]
#[ignore = "needs PipeWire, EasyEffects and the owner's UMIK-2"]
fn silent_playback_links_straight_to_hardware_sink() {
    assert_easyeffects_running();
    let be = Arc::new(CpalBackend::new());
    let (mic, spk) = names(be.as_ref());
    let be2 = Arc::clone(&be);
    let (mic2, spk2) = (mic.clone(), spk.clone());
    let t = std::thread::spawn(move || {
        let mut req = PlayRecordRequest::new(vec![0.0; 48_000], 48_000);
        req.tail_samples = 24_000;
        be2.play_record(&spk2, &mic2, req)
    });
    std::thread::sleep(Duration::from_millis(900));
    let links = our_links();
    let pwl = pw_link_lines();
    let cap = t.join().unwrap().unwrap();
    println!("pw-link -l (our streams):\n{pwl}");
    println!("pw-dump links: {links:?}");
    println!(
        "rates: in {} Hz, out {} Hz",
        cap.input_sample_rate, cap.output_sample_rate
    );
    let sink = pipewire::node_of(&spk).unwrap();
    let out: Vec<_> = links
        .iter()
        .filter(|l| l.1 == "Stream/Output/Audio")
        .collect();
    assert_eq!(out.len(), 1, "{links:?}");
    assert_eq!(out[0].2, vec![sink.to_string()], "{links:?}");
    assert!(!out[0].2.iter().any(|p| p.starts_with("easyeffects")));
    assert_eq!(out[0].3, Some(1.0), "stream volume must be 100 %");
    assert!(out[0].4.iter().all(|&v| v == 1.0), "{links:?}");
    assert_eq!(
        (cap.input_sample_rate, cap.output_sample_rate),
        (48_000, 48_000)
    );
    let peak = cap.samples.iter().fold(0.0f64, |m, s| m.max(s.abs()));
    println!("capture peak {peak:.5} (silence played)");
}

/// C: 20 rounds of capture, silent playback and enumeration, started from
/// three threads at once through the one-at-a-time lock: zero busy or
/// missing-device errors. A sweep spoiled by a sound-server dropout (a busy
/// machine) is reported and counted, not a busy error: the spot engine
/// takes such a sweep again.
#[test]
#[ignore = "needs PipeWire, EasyEffects and the owner's UMIK-2"]
fn twenty_mixed_rounds_never_busy() {
    assert_easyeffects_running();
    let be: Arc<dyn Backend> = Arc::new(Exclusive::new(Arc::new(CpalBackend::new())));
    let (mic, spk) = names(be.as_ref());
    let mut errors = Vec::new();
    for round in 0..20 {
        let hs: Vec<_> = (0..3)
            .map(|k| {
                let (be, mic, spk) = (Arc::clone(&be), mic.clone(), spk.clone());
                std::thread::spawn(move || -> Result<(), String> {
                    match (round + k) % 3 {
                        0 => be
                            .record(&mic, RecordRequest::seconds(0.2, 48_000))
                            .map(|_| ())
                            .map_err(|e| format!("record: {e}")),
                        1 => {
                            let mut req = PlayRecordRequest::new(vec![0.0; 9_600], 48_000);
                            req.pre_roll_samples = 2_400;
                            req.tail_samples = 2_400;
                            be.play_record(&spk, &mic, req)
                                .map(|_| ())
                                .map_err(|e| format!("play_record: {e}"))
                        }
                        _ => be
                            .devices()
                            .map_err(|e| format!("devices: {e}"))
                            .and_then(|d| {
                                if d.iter().any(|x| x.name == mic) {
                                    Ok(())
                                } else {
                                    Err("devices: UMIK missing".into())
                                }
                            }),
                    }
                })
            })
            .collect();
        for h in hs {
            if let Err(e) = h.join().unwrap() {
                errors.push(format!("round {round}: {e}"));
            }
        }
    }
    let (dropouts, errors): (Vec<_>, Vec<_>) = errors
        .into_iter()
        .partition(|e| e.contains(flatfield_audio::cpal_backend::DROPOUT));
    println!("20 rounds x 3 operations, errors: {errors:?}, dropouts: {dropouts:?}");
    assert!(errors.is_empty(), "{errors:?}");
}

/// The level loop's output path on the real device with the route watcher
/// running (a recheck every 2 s): 30 s of DIGITAL SILENCE on both speaker
/// channels, no sound. Zero output underruns, and capture keeps flowing.
#[test]
#[ignore = "needs PipeWire, EasyEffects and the owner's UMIK-2"]
fn level_loop_thirty_seconds_silent_has_no_underruns() {
    assert_easyeffects_running();
    let be = CpalBackend::new();
    let (mic, spk) = names(&be);
    // The same length as the real level loop, but silent.
    let mut req = flatfield_audio::LoopStreamRequest::new(vec![0.0; 1 << 19], 48_000);
    req.output_channels = vec![0, 1];
    let underruns = Arc::clone(&req.underruns);
    let stop = req.stop.clone();
    let t = std::thread::spawn({
        let stop = stop.clone();
        move || {
            std::thread::sleep(Duration::from_secs(30));
            stop.stop();
        }
    });
    let mut captured = 0usize;
    let mut longest_gap = Duration::ZERO;
    let mut last = std::time::Instant::now();
    be.play_loop(&spk, &mic, req, &mut |chunk| {
        // The first chunk's gap is the stream start-up and route
        // verification, not the running loop.
        if captured > 0 {
            longest_gap = longest_gap.max(last.elapsed());
        }
        captured += chunk.len();
        last = std::time::Instant::now();
    })
    .unwrap();
    t.join().unwrap();
    let n = underruns.load(std::sync::atomic::Ordering::Relaxed);
    println!(
        "30 s silent level loop on both channels: {n} underruns, {captured} samples captured, \
         longest gap between capture chunks {longest_gap:?}"
    );
    assert_eq!(n, 0, "output underruns");
    assert!(captured > 30 * 48_000 * 9 / 10, "{captured}");
    assert!(longest_gap < Duration::from_millis(500), "{longest_gap:?}");
}

/// Each guard call: start and end (s since `t0`) and what it was.
type GuardLog = Arc<std::sync::Mutex<Vec<(f64, f64, &'static str)>>>;

/// Every call the route guard makes to the sound server, timed.
struct LoggedPipeWire {
    t0: std::time::Instant,
    log: GuardLog,
}

impl pipewire::GraphSource for LoggedPipeWire {
    fn snapshot(&self) -> pipewire::Server {
        let a = self.t0.elapsed().as_secs_f64();
        let s = pipewire::LivePipeWire.snapshot();
        let b = self.t0.elapsed().as_secs_f64();
        self.log.lock().unwrap().push((a, b, "snapshot"));
        s
    }
    fn set_unity(&self, n: &pipewire::PwNode) {
        let a = self.t0.elapsed().as_secs_f64();
        pipewire::LivePipeWire.set_unity(n);
        let b = self.t0.elapsed().as_secs_f64();
        self.log.lock().unwrap().push((a, b, "set_unity"));
    }
    fn monitor(&self, pid: u32, hw: &[u64]) -> Option<pipewire::GraphMonitor> {
        // FLATFIELD_POLL=1: the old way, a full snapshot every period.
        if std::env::var_os("FLATFIELD_POLL").is_some() {
            return None;
        }
        let (log, t0) = (Arc::clone(&self.log), self.t0);
        let mut live = pipewire::live_pinger();
        // Every heartbeat is logged like a guard call, so the gain around
        // it is measured too.
        pipewire::LivePipeWire.monitor(pid, hw).map(|m| {
            m.with_pinger(Box::new(move || {
                let a = t0.elapsed().as_secs_f64();
                let r = live();
                log.lock()
                    .unwrap()
                    .push((a, t0.elapsed().as_secs_f64(), "ping"));
                r
            }))
        })
    }
    fn xruns(&self) -> Option<pipewire::XrunWatch> {
        pipewire::LivePipeWire.xruns()
    }
}

/// Amplitude (dB) and frequency of the strongest component of `env`
/// (dB per window, `hop` s apart) between `lo` and `hi` Hz.
fn modulation_peak(env: &[f64], hop: f64, lo: f64, hi: f64) -> (f64, f64) {
    let mean = env.iter().sum::<f64>() / env.len() as f64;
    let mut best = (0.0, 0.0);
    let mut f = lo;
    while f <= hi {
        let (mut re, mut im) = (0.0, 0.0);
        for (i, v) in env.iter().enumerate() {
            let ph = 2.0 * std::f64::consts::PI * f * i as f64 * hop;
            re += (v - mean) * ph.cos();
            im += (v - mean) * ph.sin();
        }
        // Peak amplitude of a sinusoid in the envelope, in dB.
        let a = 2.0 * (re * re + im * im).sqrt() / env.len() as f64;
        if a > best.0 {
            best = (a, f);
        }
        f += 0.005;
    }
    best
}

fn db(s: &[f64]) -> f64 {
    10.0 * (s.iter().map(|v| v * v).sum::<f64>() / s.len() as f64 + 1e-30).log10()
}

/// Measures the level loop's real output with the route watcher running,
/// INAUDIBLY: pink noise at -80 dBFS on the built-in speakers for 30 s,
/// read back digitally from the hardware sink's monitor. Reports the
/// envelope's modulation near 0.5 Hz (the pulsing heard every ~2 s), every
/// dropout in the monitor signal, sound-server xruns (pw-top ERR), and the
/// time of every route-guard call. `pw-mon` runs alongside as a heavy
/// listener (like a desktop's sound widgets), which is what made polling
/// drop audio. `FLATFIELD_POLL=1` uses the old polling watcher, and
/// `FLATFIELD_RECHECK_SECS` sets its period (3600 compares with the watcher
/// off).
#[test]
#[ignore = "needs PipeWire, EasyEffects and the owner's UMIK-2"]
fn level_loop_output_does_not_pulse() {
    use std::process::{Command, Stdio};
    assert_easyeffects_running();
    let src = Arc::new(LoggedPipeWire {
        t0: std::time::Instant::now(),
        log: Arc::new(std::sync::Mutex::new(Vec::new())),
    });
    let mut be = CpalBackend::with_detection(src.clone(), flatfield_audio::enumerate_devices);
    if let Ok(s) = std::env::var("FLATFIELD_RECHECK_SECS") {
        be = be.with_recheck_every(Duration::from_secs_f64(s.parse().unwrap()));
    }
    let (mic, spk) = names(&be);
    let sink = pipewire::node_of(&spk).unwrap().to_string();
    let dir = std::env::temp_dir().join(format!("flatfield-pulse-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let raw = dir.join("monitor.f32");
    let top = std::fs::File::create(dir.join("pw-top.txt")).unwrap();
    let mon = std::fs::File::create(dir.join("pw-mon.txt")).unwrap();
    // Every change the server announces (volumes, routes, links) while
    // the loop plays: read-only.
    let mon_at = src.t0.elapsed().as_secs_f64();
    let mut pwmon = Command::new("pw-mon")
        .arg("-N")
        .stdout(mon)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let top_at = src.t0.elapsed().as_secs_f64();
    let mut pwtop = Command::new("pw-top")
        .arg("-b")
        .stdout(top)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let rec_at = src.t0.elapsed().as_secs_f64();
    let mut rec = Command::new("pw-record")
        .args([
            "--raw",
            "--format",
            "f32",
            "--rate",
            "48000",
            "--channels",
            "2",
        ])
        .args([
            "-P",
            "{ stream.capture.sink=true node.name=flatfield-monitor-probe }",
        ])
        .args(["--target", &sink])
        .arg(&raw)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let lp = flatfield_audio::level::level_loop(48_000.0, -80.0);
    let mut req = flatfield_audio::LoopStreamRequest::new(lp.clone(), 48_000);
    req.output_channels = vec![0, 1];
    let underruns = Arc::clone(&req.underruns);
    let stop = req.stop.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(33));
        stop.stop();
    });
    let played = be.play_loop(&spk, &mic, req, &mut |_| {});
    t.join().unwrap();
    std::thread::sleep(Duration::from_millis(1000));
    // Our own children, by handle (exact PID).
    let _ = rec.kill();
    let _ = rec.wait();
    let _ = pwtop.kill();
    let _ = pwtop.wait();
    let _ = pwmon.kill();
    let _ = pwmon.wait();
    played.unwrap();

    let log = src.log.lock().unwrap().clone();
    let bytes = std::fs::read(&raw).unwrap();
    // Left channel of interleaved stereo f32.
    let x: Vec<f64> = bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| f64::from(f32::from_le_bytes([c[0], c[1], c[2], c[3]])))
        .collect();
    let fs = 48_000.0;
    // The noise: from its onset (first 20 ms window above -110 dBFS) plus
    // 1 s of ramp-up, for 30 s.
    let w = 960usize;
    let onset = (0..x.len() / w)
        .find(|&i| db(&x[i * w..(i + 1) * w]) > -110.0)
        .expect("noise reached the monitor")
        * w;
    let a = onset + fs as usize;
    let b = (a + 30 * fs as usize).min(x.len());
    let seg = &x[a..b];
    let env: Vec<f64> = seg.chunks_exact(w).map(db).collect();
    // The played loop, aligned to the monitor by circular cross-correlation
    // (the loop repeats), so the noise's own level changes cancel: `gain`
    // is the monitor level over the played level per 20 ms, flat unless
    // something between our samples and the sink changes the level.
    let n = lp.len();
    assert!(seg.len() >= n, "monitor shorter than one loop");
    let (ms, ls) = (fft::rfft(&seg[..n], n), fft::rfft(&lp, n));
    let prod: Vec<_> = ms.iter().zip(&ls).map(|(m, l)| m * l.conj()).collect();
    let c = fft::irfft(&prod, n);
    let lag = (0..n).max_by(|&i, &j| c[i].total_cmp(&c[j])).unwrap();
    let reference: Vec<f64> = (0..seg.len()).map(|i| lp[(i + n - lag) % n]).collect();
    let gain: Vec<f64> = seg
        .chunks_exact(w)
        .zip(reference.chunks_exact(w))
        .map(|(m, r)| db(m) - db(r))
        .collect();
    let gmean = gain.iter().sum::<f64>() / gain.len() as f64;
    let (gmin, gmax) = gain
        .iter()
        .fold((f64::MAX, f64::MIN), |(a, b), &g| (a.min(g), b.max(g)));
    let (depth, f) = modulation_peak(&gain, w as f64 / fs, 0.3, 0.8);
    let (depth_hi, f_hi) = modulation_peak(&gain, w as f64 / fs, 0.8, 8.0);
    let median = {
        let mut e = env.clone();
        e.sort_by(f64::total_cmp);
        e[e.len() / 2]
    };
    // Dropouts: 5 ms windows 20 dB under the median 20 ms level, or a run
    // of 32+ exact zeros.
    let seg_t0 = rec_at + a as f64 / fs;
    let drops: Vec<String> = seg
        .as_chunks::<240>()
        .0
        .iter()
        .enumerate()
        .filter(|(_, c)| db(c.as_slice()) < median - 20.0)
        .map(|(i, _)| format!("{:.2}", seg_t0 + i as f64 * 0.005))
        .collect();
    let mut zeros = 0usize;
    let mut zero_runs = Vec::new();
    for (i, v) in seg.iter().enumerate() {
        if *v == 0.0 {
            zeros += 1;
            if zeros == 32 {
                zero_runs.push(format!("{:.2}", seg_t0 + i as f64 / fs));
            }
        } else {
            zeros = 0;
        }
    }
    // Monitor time 0 is about when pw-record started: times below are on
    // the guard's clock, aligned to within the capture start-up latency.
    println!(
        "monitor: onset at t={:.2} s, analysed {:.1} s",
        rec_at + onset as f64 / fs,
        seg.len() as f64 / fs
    );
    println!(
        "monitor level {median:.1} dB per 20 ms (median); monitor/played gain per 20 ms: \
         mean {gmean:.4} dB, min {gmin:.4}, max {gmax:.4}; gain modulation peak 0.3-0.8 Hz: \
         {depth:.4} dB at {f:.3} Hz; 0.8-8 Hz: {depth_hi:.4} dB at {f_hi:.3} Hz (loop lag {lag})"
    );
    println!(
        "dropouts (5 ms windows >20 dB down): {} at {drops:?}",
        drops.len()
    );
    println!(
        "zero runs (>=32 samples): {} at {zero_runs:?}",
        zero_runs.len()
    );
    let in_seg: Vec<_> = log
        .iter()
        .filter(|e| e.0 >= seg_t0 && e.0 < seg_t0 + 30.0)
        .collect();
    println!(
        "guard calls in the analysed 30 s: {} ({} set_unity); all: {:?}",
        in_seg.len(),
        in_seg.iter().filter(|e| e.2 == "set_unity").count(),
        log.iter()
            .map(|e| format!("{} {:.2}-{:.2}", e.2, e.0, e.1))
            .collect::<Vec<_>>()
    );
    // Gain around each guard call: mean dB vs the mean per 20 ms offset.
    let mut fold = vec![(0.0, 0usize); 50];
    for e in &in_seg {
        let i0 = ((e.0 - seg_t0) * fs / w as f64) as i64 - 10;
        for (k, slot) in fold.iter_mut().enumerate() {
            let j = i0 + k as i64;
            if j >= 0 && (j as usize) < gain.len() {
                slot.0 += gain[j as usize] - gmean;
                slot.1 += 1;
            }
        }
    }
    println!(
        "gain around guard calls (-200..+800 ms, dB vs mean): {:?}",
        fold.iter()
            .map(|(s, n)| format!("{:.2}", s / (*n).max(1) as f64))
            .collect::<Vec<_>>()
    );
    // pw-top prints one table a second; keep the tables inside the
    // analysed 30 s (tick k is about `top_at + k` s).
    let top = std::fs::read_to_string(dir.join("pw-top.txt")).unwrap();
    let errs = |name: &str| -> Vec<u64> {
        let mut tick = 0usize;
        let mut out = Vec::new();
        for l in top.lines() {
            if l.starts_with("S   ID") {
                tick += 1;
            }
            let t = top_at + tick as f64;
            if t >= seg_t0
                && t < seg_t0 + 30.0
                && l.starts_with('R')
                && l.contains(name)
                && let Some(e) = l.split_whitespace().nth(8).and_then(|e| e.parse().ok())
            {
                out.push(e);
            }
        }
        out
    };
    let mon = std::fs::read_to_string(dir.join("pw-mon.txt")).unwrap();
    println!(
        "pw-mon (started t={mon_at:.2}): {} lines, {} 'changed' events, {} mentioning volume",
        mon.lines().count(),
        mon.lines()
            .filter(|l| l.trim_start().starts_with("changed"))
            .count(),
        mon.lines().filter(|l| l.contains("olume")).count()
    );
    let hw_err = errs(&sink);
    let ours_err = errs("alsa_playback");
    let rise =
        |v: &[u64]| v.iter().max().copied().unwrap_or(0) - v.iter().min().copied().unwrap_or(0);
    println!(
        "pw-top ERR rise: hardware sink {} over {} samples, our stream {} over {} samples; \
         underruns {}",
        rise(&hw_err),
        hw_err.len(),
        rise(&ours_err),
        ours_err.len(),
        underruns.load(std::sync::atomic::Ordering::Relaxed)
    );
    println!("files in {}", dir.display());
    assert!(depth < 0.1, "0.5 Hz modulation {depth:.4} dB");
    assert!(gmax - gmin < 0.1, "gain moved {:.4} dB", gmax - gmin);
    assert!(drops.is_empty() && zero_runs.is_empty(), "monitor dropouts");
    assert_eq!(rise(&hw_err) + rise(&ours_err), 0, "xruns");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Run with tests/private-pipewire.sh and this test executable. Only these
/// two null nodes stand in for hardware. All monitoring and I/O are real.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the isolated PipeWire test server"]
fn private_microphone() {
    use flatfield_audio::{CaptureProgress, LoopStreamRequest};
    use pipewire::{GraphSource, LivePipeWire, Server, device_id};
    use std::time::Instant;
    assert_eq!(std::env::var("PIPEWIRE_REMOTE").unwrap(), "flatfield-qc");
    let runtime = std::env::var("PIPEWIRE_RUNTIME_DIR").unwrap();
    assert!(runtime.starts_with("/tmp/"));
    struct Null;
    impl GraphSource for Null {
        fn snapshot(&self) -> Server {
            let mut g = graph();
            for n in &mut g.nodes {
                match n.name.as_str() {
                    "qc_null_source" => n.media_class = "Audio/Source".into(),
                    "qc_null_sink" => (),
                    _ => continue,
                }
                n.device_api = Some("alsa".into());
                n.factory = Some("api.alsa.test".into());
                n.is_virtual = false;
            }
            Server::Graph(g)
        }
        fn set_unity(&self, n: &pipewire::PwNode) {
            LivePipeWire.set_unity(n)
        }
        fn monitor(&self, pid: u32, hw: &[u64]) -> Option<pipewire::GraphMonitor> {
            LivePipeWire.monitor(pid, hw)
        }
        fn xruns(&self) -> Option<pipewire::XrunWatch> {
            LivePipeWire.xruns()
        }
    }
    let be = CpalBackend::with_detection(Arc::new(Null), || panic!("no hardware"));
    let sink = device_id("qc_null_sink");
    let mic = device_id("qc_null_source");
    let id = graph().node("qc_null_source").unwrap().id;
    let set = move |props: &str| {
        let out = std::process::Command::new("pw-cli")
            .args(["set-param", &id.to_string(), "Props", props])
            .output()
            .unwrap();
        assert!(out.status.success());
    };
    for sweep in [false, true] {
        for (full, change) in [
            (true, ""),
            (true, "{ mute: true }"),
            (true, "{ channelVolumes: [ 0.125, 0.125 ] }"),
            (false, "{ channelVolumes: [ 0.75, 0.75 ] }"),
        ] {
            set("{ mute: false, channelVolumes: [ 1.0, 1.0 ] }");
            let changed = Arc::new(std::sync::OnceLock::new());
            let stamp = changed.clone();
            let trigger = move |samples| {
                if samples >= 48000 && !change.is_empty() && stamp.set(Instant::now()).is_ok() {
                    set(change);
                }
            };
            let wave = vec![0.05; 48000 * 4];
            let result = if sweep {
                let mut req = PlayRecordRequest::new(wave, 48000);
                req.needs_full_mic_volume = full;
                req.progress = Some(CaptureProgress(Arc::new(move |n, _| trigger(n))));
                be.play_record(&sink, &mic, req).map(|_| ())
            } else {
                let mut req = LoopStreamRequest::new(wave, 48000);
                req.needs_full_mic_volume = full;
                let stop = req.stop.clone();
                let mut n = 0;
                be.play_loop(&sink, &mic, req, &mut |chunk| {
                    n += chunk.len();
                    trigger(n);
                    if n >= 48000 * if change.is_empty() { 30 } else { 3 } {
                        stop.stop();
                    }
                })
            };
            if change.is_empty() {
                result.unwrap();
            } else {
                let elapsed = changed
                    .get()
                    .unwrap_or_else(|| panic!("ended before change: {result:?}"))
                    .elapsed();
                eprintln!("sweep={sweep} {change} stopped in {elapsed:?}");
                let error = result.unwrap_err().to_string();
                assert!(error.contains(pipewire::MIC_CHANGED), "{error}");
                assert!(elapsed < Duration::from_millis(500));
            }
        }
    }
}
