//! Owner 2026-12-05: a laptop's response is room-free (it travels between rooms; its
//! speakers and the desk under them do not); every other setup keeps the room (their room
//! bass is what needs fixing).
//!
//! One simulated laptop on a desk, measured at the ear in two rooms whose walls stand at
//! different distances, plus a close-mic sweep of the same speaker: the laptop's curves
//! (time-gated before the first wall, close-mic below) agree within 1 dB from the
//! close-mic crossover up. The in-room readings of the same two rooms do not.

use flatfield_app::plot::MeasuredCurve;
use flatfield_app::{SpeakerCurve, SpotMeasurement, join_close_mic};
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::sim::{Reflection, Rng, SimSystem};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};
use flatfield_session::ScenarioKind;
use std::sync::Arc;

const FS: f64 = 48_000.0;

/// The laptop's ear-position IR in a room with walls at `walls` (s, gain), the desk
/// reflection at 0.3 ms always; `gain` sets how loud the mic hears it.
fn measure(walls: &[(f64, f64)], gain: f64, seed: u64) -> Ir {
    let mut sp = SweepParams::laptop(FS);
    sp.amplitude = 0.28;
    let sweep = Sweep::new(sp);
    let mut rp = RefParams::default_at(FS);
    rp.amplitude = 0.28;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, 1.25);
    let stim = plan.render(&sweep, &rp.signal()).remove(0);
    let mut sys = SimSystem::laptop(FS);
    sys.room_modes = flatfield_dsp::biquad::Cascade::default();
    sys.snr_db = None;
    sys.gain = gain;
    sys.reflections = std::iter::once((0.0003, 0.5))
        .chain(walls.iter().copied())
        .map(|(delay_s, gain)| Reflection { delay_s, gain })
        .collect();
    let mut y = sys.run(&stim, 48_000);
    let mut rng = Rng::new(seed);
    for v in &mut y {
        *v += 1e-5 * rng.gaussian();
    }
    timing::analyze(&y, &plan, &sweep, &rp.signal(), &TimingConfig::default())
        .expect("sweep found")
        .ir
}

fn spot(ir: Ir, label: &str) -> SpotMeasurement {
    SpotMeasurement {
        curves: vec![SpeakerCurve {
            label: label.into(),
            curve: MeasuredCurve::from_ir_band(&ir, None, 20.0),
            ir: Some(Arc::new(ir)),
        }],
        targets: Vec::new(),
    }
}

/// Worst difference, dB, from `from` Hz to 16 kHz, after matching the 500 Hz–2 kHz levels.
fn apart(a: &MeasuredCurve, b: &MeasuredCurve, from: f64) -> (f64, f64) {
    let mid = |c: &MeasuredCurve| {
        let v: Vec<f64> = c
            .freqs_hz
            .iter()
            .zip(&c.uncalibrated_db)
            .filter(|(f, _)| (500.0..=2_000.0).contains(*f))
            .map(|(_, d)| *d)
            .collect();
        v.iter().sum::<f64>() / v.len() as f64
    };
    let (ma, mb) = (mid(a), mid(b));
    a.freqs_hz
        .iter()
        .zip(a.uncalibrated_db.iter().zip(&b.uncalibrated_db))
        .filter(|(f, _)| (from..=16_000.0).contains(*f))
        .map(|(&f, (x, y))| ((x - ma - (y - mb)).abs(), f))
        .fold((0.0, 0.0), |m, v| if v.0 > m.0 { v } else { m })
}

#[test]
fn one_laptop_in_two_rooms_reads_the_same() {
    // Room A: walls 0.75 m and 1.4 m further than the direct path; room B: 1.2 m and 2.6 m.
    let room_a = [(0.0042, 0.45), (0.0081, 0.35)];
    let room_b = [(0.0068, 0.5), (0.0150, 0.3)];
    // The close-mic sweep: the same speaker 2 cm away, ~28 dB louder, no walls to speak
    // of (they are 28 dB further down too).
    let near = measure(&[(0.0042, 0.02)], 0.5 * 25.0, 9);
    let close = vec![SpeakerCurve {
        label: "Left".into(),
        curve: MeasuredCurve::from_ir_band(&near, None, 20.0),
        ir: Some(Arc::new(near)),
    }];
    let a = spot(measure(&room_a, 0.5, 1), "Left");
    let b = spot(measure(&room_b, 0.5, 2), "Left");

    // A saved Stereo room keeps the original short ungated reading.
    let legacy = a
        .clone()
        .for_scenario(ScenarioKind::StereoRoom, &close, None);
    assert_eq!(
        legacy.curves[0].curve.uncalibrated_db,
        a.curves[0].curve.uncalibrated_db
    );

    // Stereo keeps the room with the 15-cycle room FDW (never time-gated).
    let kept_a = a.clone().for_scenario(ScenarioKind::Stereo, &close, None);
    let kept_b = b.clone().for_scenario(ScenarioKind::Stereo, &close, None);
    let want_room_a = MeasuredCurve::from_ir_room(a.curves[0].ir.as_ref().unwrap(), None, 20.0);
    assert_eq!(
        kept_a.curves[0].curve.uncalibrated_db,
        want_room_a.uncalibrated_db
    );
    assert!(kept_a.curves[0].curve.room_free_from_hz.is_none());

    let in_room = apart(&kept_a.curves[0].curve, &kept_b.curves[0].curve, 200.0);
    let fa = a.clone().for_scenario(ScenarioKind::Laptop, &close, None);
    let fb = b.clone().for_scenario(ScenarioKind::Laptop, &close, None);
    let gated_a = MeasuredCurve::from_ir_room_free(a.curves[0].ir.as_ref().unwrap(), None, 20.0);
    let gated_b = MeasuredCurve::from_ir_room_free(b.curves[0].ir.as_ref().unwrap(), None, 20.0);
    let fc_a = join_close_mic(&gated_a, &close[0].curve, None).unwrap().1;
    let fc_b = join_close_mic(&gated_b, &close[0].curve, None).unwrap().1;
    let from = fc_a.max(fc_b);
    let room_free = apart(&fa.curves[0].curve, &fb.curves[0].curve, from);
    println!(
        "gates from {:.0} / {:.0} Hz; crossovers {fc_a:.0} / {fc_b:.0} Hz; in-room apart {:.2} dB at {:.0} Hz; room-free apart {:.2} dB at {:.0} Hz",
        gated_a.room_free_from_hz.unwrap(),
        gated_b.room_free_from_hz.unwrap(),
        in_room.0,
        in_room.1,
        room_free.0,
        room_free.1
    );
    assert!(in_room.0 > 1.0, "the rooms must differ in-room");
    assert!(
        room_free.0 <= 1.0,
        "room-free curves {:.2} dB apart",
        room_free.0
    );
}
