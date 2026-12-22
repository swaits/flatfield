//! Fault 50: in the owner's laptop session every centre-spot sweep failed to load on
//! reopen ("capture too short for the plan"). Measured on the real files: the latency
//! there was 0.658 s against 0.629 s at spot 1, so the end timing reference arrived
//! about 400 samples past the 0.6 s the stored file keeps after the plan; the drift
//! could not be measured and the whole take was dropped. Reopening now takes such a
//! sweep's drift from the spot's other takes (same clocks).
//!
//! Here the mic's clock runs +600 ppm fast (past the old 500 ppm end-reference search),
//! two takes keep their end reference and one loses it to a longer latency.

use flatfield_app::SpotMeasurement;
use flatfield_dsp::sim::SimSystem;
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{RefParams, StimulusPlan};
use flatfield_session::{CaptureEntry, SessionCapture, StimulusParams};

const FS: f64 = 48_000.0;
const PRE_ROLL: usize = 12_288;
/// What the owner's files keep after the plan, s.
const KEPT_TAIL_S: f64 = 0.6;

fn take(take: usize, latency_s: f64, drift_ppm: f64) -> SessionCapture {
    let mut sp = SweepParams::laptop(FS);
    sp.amplitude = 0.28;
    let sweep = Sweep::new(sp);
    let mut rp = RefParams::default_at(FS);
    rp.amplitude = 0.28;
    let reference = rp.signal();
    let tail_s = 1.25;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, tail_s);
    let stim = plan.render(&sweep, &reference).remove(0);
    let mut sys = SimSystem::laptop(FS);
    sys.latency_s = latency_s;
    sys.drift_ppm = drift_ppm;
    sys.snr_db = Some(70.0);
    sys.seed = take as u64;
    let kept = plan.len + (KEPT_TAIL_S * FS) as usize;
    let mut y = sys.run(&stim, kept);
    y.truncate(kept);
    let mut samples = vec![0.0f32; PRE_ROLL];
    samples.extend(y.iter().map(|&v| v as f32));
    let mut entry = CaptureEntry::sweep(
        1,
        "Left",
        vec![0],
        take,
        48_000,
        StimulusParams::standard(sp, rp, tail_s, -11.0, -10.0),
    );
    entry.playback_start_sample = PRE_ROLL;
    SessionCapture::new(entry, samples)
}

#[test]
fn sweep_whose_end_reference_was_cut_off_still_loads() {
    // 0.60 s: the end reference is kept whole. 0.66 s: it arrives past the file's end.
    let caps = vec![
        take(1, 0.60, 600.0),
        take(2, 0.60, 600.0),
        take(3, 0.66, 600.0),
    ];
    let m = SpotMeasurement::from_captures(1, &caps, None).expect("the spot loads");
    let dots = &m.targets[0].dots;
    assert_eq!(dots.len(), 3, "every take loads, the cut one too: {dots:?}");

    // The cut take alone, with its siblings' drift, reads the same speaker.
    let whole = SpotMeasurement::from_captures(1, &caps[..2], None).unwrap();
    let a = &m.curves[0].curve;
    let b = &whole.curves[0].curve;
    let worst = a
        .freqs_hz
        .iter()
        .zip(a.uncalibrated_db.iter().zip(&b.uncalibrated_db))
        .filter(|(f, _)| (300.0..=16_000.0).contains(*f))
        .map(|(_, (x, y))| (x - y).abs())
        .fold(0.0f64, f64::max);
    assert!(
        worst < 0.5,
        "3 takes vs the 2 whole ones: {worst:.2} dB apart"
    );
}
