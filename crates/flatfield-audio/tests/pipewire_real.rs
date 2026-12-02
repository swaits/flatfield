//! Real-device checks of the PipeWire route, with EasyEffects running.
//! They make NO sound: playback is digital silence.
//!
//! Run: `cargo test -p flatfield-audio --test pipewire_real -- --ignored --nocapture --test-threads=1`

use flatfield_audio::pipewire::{self, PwGraph};
use flatfield_audio::{Backend, CpalBackend, Exclusive, PlayRecordRequest, RecordRequest};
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
/// missing-device errors.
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
    println!("20 rounds x 3 operations, errors: {errors:?}");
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
