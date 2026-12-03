//! The timing reference is found at any real sound-server latency, and never invented.
//!
//! A real laptop session had 0.62–0.66 s of round-trip latency. The search stopped at
//! 0.5 s then and took the strongest peak of the noise before the chirp as the
//! reference, so every impulse window missed the impulse (mid-band read near −60 dB
//! instead of −28 dB). These tests hold the three parts of the fix: the search covers
//! the latency, a capture without the reference is `RefNotFound`, and the capture tail
//! that follows from the search holds the end reference.
use flatfield_dsp::sim::{Rng, SimRig, SimSystem};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig, TimingError};

const FS: f64 = 48_000.0;
const TAIL_S: f64 = 1.25;
/// Acoustic delay of the speaker, s.
const PATH_S: f64 = 2.0e-3;
/// Capture recorded past the stimulus beyond the searched latency, as `flatfield-audio`
/// does (`BATCH_TAIL_MARGIN_S`).
const TAIL_MARGIN_S: f64 = 0.1;

struct Setup {
    sweep: Sweep,
    reference: Vec<f64>,
    plan: StimulusPlan,
    cfg: TimingConfig,
}

fn setup() -> Setup {
    let sweep = Sweep::new(SweepParams::laptop(FS));
    let r = RefParams::default_at(FS);
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &r, TAIL_S);
    Setup {
        reference: r.signal(),
        sweep,
        plan,
        cfg: TimingConfig::default(),
    }
}

/// The capture a measurement records at `os_latency_s`: the stimulus plus the tail that
/// follows from the searched latency.
fn capture(s: &Setup, os_latency_s: f64, seed: u64) -> Vec<f64> {
    let mut sys = SimSystem::flat(FS);
    sys.latency_s = PATH_S;
    let rig = SimRig {
        channels: vec![sys],
        os_latency_s,
        drift_ppm: 0.0,
        snr_db: Some(40.0),
        seed,
    };
    let tail = ((s.cfg.max_latency_s + TAIL_MARGIN_S) * FS).round() as usize;
    rig.run(&s.plan.render(&s.sweep, &s.reference), tail)
}

/// 0.65 s is the latency of the real session; 1.5 s is well past it.
#[test]
fn reference_is_found_at_long_latency() {
    let s = setup();
    for (i, lat) in [0.65, 1.5].into_iter().enumerate() {
        let y = capture(&s, lat, 7 + i as u64);
        let m = timing::analyze(&y, &s.plan, &s.sweep, &s.reference, &s.cfg)
            .unwrap_or_else(|e| panic!("latency {lat} s: {e}"));
        let want0 = s.plan.ref_pos as f64 + (lat + PATH_S) * FS;
        let want1 = want0 + s.plan.ref_spacing() as f64;
        println!(
            "latency {lat} s: a0 {:.2} (true {want0:.2}), a1 {:.2} (true {want1:.2}), drift {:.2} ppm",
            m.ref_arrivals.0, m.ref_arrivals.1, m.drift_ppm
        );
        assert!((m.ref_arrivals.0 - want0).abs() < 1.0, "a0 at {lat} s");
        assert!((m.ref_arrivals.1 - want1).abs() < 1.0, "a1 at {lat} s");
        assert!(m.drift_ppm.abs() < 2.0, "drift at {lat} s: {}", m.drift_ppm);
    }
}

/// At the real session's worst latency the end reference lies wholly inside the capture.
#[test]
fn end_reference_is_not_clipped_at_real_latency() {
    let s = setup();
    let y = capture(&s, 0.66, 3);
    let end = s.plan.end_ref_pos as f64 + (0.66 + PATH_S) * FS + s.plan.ref_len as f64;
    println!("end reference ends at {end:.0}, capture holds {}", y.len());
    assert!(end <= y.len() as f64, "end reference cut off");
    let m = timing::analyze(&y, &s.plan, &s.sweep, &s.reference, &s.cfg).expect("analyze");
    assert!((m.ref_arrivals.1 + s.plan.ref_len as f64 - end).abs() < 1.0);
}

/// Room noise without any chirp: white, and with most of its energy low as real rooms
/// have. The strongest correlation peak of noise is not a reference.
#[test]
fn noise_only_capture_is_ref_not_found() {
    let s = setup();
    let len = s.plan.len + ((s.cfg.max_latency_s + TAIL_MARGIN_S) * FS).round() as usize;
    for seed in 1..=4u64 {
        let mut rng = Rng::new(seed);
        let white: Vec<f64> = (0..len).map(|_| 1e-3 * rng.gaussian()).collect();
        let mut low = 0.0;
        let rumble: Vec<f64> = white
            .iter()
            .map(|w| {
                low += 0.02 * (30.0 * w - low);
                low + 0.1 * w
            })
            .collect();
        for (name, y) in [("white", &white), ("rumble", &rumble)] {
            let got = timing::analyze(y, &s.plan, &s.sweep, &s.reference, &s.cfg);
            println!(
                "{name} noise, seed {seed}: {:?}",
                got.as_ref().map(|m| m.ref_arrivals)
            );
            assert_eq!(got.err(), Some(TimingError::RefNotFound), "{name} {seed}");
        }
    }
}

/// A capture that stops before the end reference arrived cannot give a drift estimate:
/// it is too short, not a measurement.
#[test]
fn capture_without_the_end_reference_is_too_short() {
    let s = setup();
    let mut y = capture(&s, 0.66, 5);
    // The tail an older build recorded: 0.6 s past the stimulus.
    y.truncate(s.plan.len + (0.6 * FS) as usize);
    let got = timing::analyze(&y, &s.plan, &s.sweep, &s.reference, &s.cfg);
    assert_eq!(got.err(), Some(TimingError::CaptureTooShort));
}

/// Prints the evidence the acceptance threshold was set from, for raw recordings in
/// `FLATFIELD_REF_PROBE_DIR` (`*.f64`, mono little-endian, as recorded: sweeps with
/// 12 288 samples before playback starts, `noise*.f64` with no stimulus).
#[test]
#[ignore = "needs raw recordings (FLATFIELD_REF_PROBE_DIR)"]
fn report_reference_prominence_of_recordings() {
    let dir = std::env::var("FLATFIELD_REF_PROBE_DIR").expect("set FLATFIELD_REF_PROBE_DIR");
    let s = setup();
    let search = (s.cfg.max_latency_s * FS) as usize;
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "f64"))
        .collect();
    paths.sort();
    for path in paths {
        let all: Vec<f64> = std::fs::read(&path)
            .expect("read recording")
            .as_chunks::<8>()
            .0
            .iter()
            .map(|b| f64::from_le_bytes(*b))
            .collect();
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        if name.starts_with("noise") {
            if let Some(p) = timing::ref_peak(&all, &s.reference, 0, all.len()) {
                println!("{name}: noise only, prominence {:.1} dB", p.prominence_db);
            }
            continue;
        }
        let x = &all[12_288.min(all.len())..];
        let Some(p) = timing::ref_peak(x, &s.reference, s.plan.ref_pos, s.plan.ref_pos + search)
        else {
            continue;
        };
        let before = timing::ref_peak(x, &s.reference, s.plan.ref_pos, p.at as usize - 1_000);
        let e1 = p.at as usize + s.plan.ref_spacing();
        let end = timing::ref_peak(x, &s.reference, e1 - 183, e1 + 183);
        println!(
            "{name}: latency {:.4} s, reference prominence {:.1} dB, noise before it {} dB, end/start peak {}",
            (p.at - s.plan.ref_pos as f64) / FS,
            p.prominence_db,
            before.map_or("-".into(), |n| format!("{:.1}", n.prominence_db)),
            end.map_or("cut off".into(), |e| format!("{:.3}", e.peak / p.peak)),
        );
    }
}
