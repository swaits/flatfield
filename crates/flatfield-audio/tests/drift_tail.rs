//! The capture tail leaves room for clock drift: a mic clock running fast records more
//! samples than were played, so over a long run of sweeps the last end timing reference
//! arrives later than the latency alone says (+517 ppm was logged on the owner's laptop).
//! A latency the tail covers with true clocks must still be covered with a fast one.

use flatfield_audio::measure::{MeasureRequest, analyze_batch, play_takes};
use flatfield_audio::{FakeBackend, SweepPreset};
use flatfield_dsp::sim::SimSystem;

const FS: f64 = 48_000.0;
/// The latency the tail is fitted to, s.
const HINT_S: f64 = 0.4;
/// How late past the hint the sound arrives, s: inside what the tail keeps beyond the
/// hint with true clocks (0.1 s margin plus the 50 ms after the last reference).
const LATE_S: f64 = 0.135;
const SWEEPS: usize = 5;

/// Five sweeps in one stream on a mic clock `drift_ppm` fast: what each one measured.
fn run(drift_ppm: f64) -> Vec<Result<f64, String>> {
    let backend = FakeBackend::with_closure(move |played| {
        let mut sys = SimSystem::flat(FS);
        sys.gain = 0.3;
        sys.latency_s = HINT_S + LATE_S;
        sys.drift_ppm = drift_ppm;
        sys.snr_db = Some(70.0);
        sys.run(played, 48_000)
    });
    let mut req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
    req.preset = SweepPreset::Laptop;
    req.tail_latency_s = Some(HINT_S);
    let batch = play_takes(&backend, req.clone(), &[], SWEEPS, None).expect("plays");
    analyze_batch(&batch, &req)
        .into_iter()
        .map(|r| r.map(|m| m.drift_ppm).map_err(|e| e.to_string()))
        .collect()
}

#[test]
fn a_fast_mic_clock_never_ends_the_capture_early() {
    for drift in [0.0, 600.0] {
        let got = run(drift);
        println!("{drift:+} ppm: {got:?}");
        assert_eq!(got.len(), SWEEPS);
        for (k, r) in got.iter().enumerate() {
            let ppm = r
                .as_ref()
                .unwrap_or_else(|e| panic!("{drift:+} ppm, sweep {}: {e}", k + 1));
            assert!(
                (ppm - drift).abs() < 5.0,
                "{drift:+} ppm, sweep {}: measured {ppm:+.1} ppm",
                k + 1
            );
        }
    }
}
