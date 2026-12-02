//! Refine through the real measuring path on a fake, linear laptop: the sweeps played
//! through the exact correction measure as predicted, and refining leaves the
//! correction alone (SPEC §4 step 6b).

use flatfield_app::SpotMeasurement;
use flatfield_app::refine_step::{channel_curves, channel_irs, default_input, sweep_filters};
use flatfield_audio::spot::{SpotChannel, SpotRequest, TOGETHER_LABEL, measure_spot};
use flatfield_audio::{FakeBackend, MeasureRequest};
use flatfield_dsp::refine::{behaviour_line, refine_pass, result_line};
use flatfield_dsp::sim::SimSystem;
use std::sync::atomic::{AtomicU64, Ordering};

fn channels() -> Vec<SpotChannel> {
    ["Left", "Right"]
        .iter()
        .enumerate()
        .map(|(index, l)| SpotChannel {
            index,
            label: (*l).into(),
        })
        .collect()
}

#[test]
fn linear_speaker_through_the_real_path_matches_and_stays() {
    let seed = AtomicU64::new(0);
    let be = FakeBackend::with_closure(move |played| {
        let mut sys = SimSystem::laptop(48_000.0);
        sys.seed = seed.fetch_add(1, Ordering::SeqCst) + 1;
        sys.run(played, 48_000)
    });
    let labels: Vec<String> = ["Left", "Right", TOGETHER_LABEL]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let spot = |filters: Option<Vec<flatfield_audio::SweepFilter>>| {
        let mut req = SpotRequest::new(
            MeasureRequest::new("Fake Output", "Fake UMIK-1"),
            channels(),
        );
        req.sweep_filters = filters;
        let (tx, _rx) = std::sync::mpsc::channel();
        let r = measure_spot(&be, &req, &tx).expect("spot");
        SpotMeasurement::from_result(&r, None)
    };
    let plain: Vec<SpotMeasurement> = (0..2).map(|_| spot(None)).collect();
    let plain_refs: Vec<&SpotMeasurement> = plain.iter().collect();
    let measured = channel_curves(&plain_refs, &labels, None);
    let irs = channel_irs(&plain_refs, &measured).expect("every spot keeps its IRs");
    let input = default_input(measured, irs);
    assert_eq!(input.measured.len(), 2);
    let corr = input.solve();
    let filters = sweep_filters(&corr, &channels());
    let got: Vec<SpotMeasurement> = (0..2).map(|_| spot(Some(filters.clone()))).collect();
    let got_refs: Vec<&SpotMeasurement> = got.iter().collect();
    assert!(
        got.iter()
            .all(|m| m.curves.iter().all(|c| c.label != TOGETHER_LABEL)),
        "linked-HF corrections differ per channel: no together sweep"
    );
    let corrected: Vec<Vec<Vec<f64>>> = channel_curves(&got_refs, &labels, None)
        .into_iter()
        .map(|c| c.positions)
        .collect();
    let r = refine_pass(&input, &corr, &corrected, 1);
    eprintln!(
        "changed {}, max change {:.4} dB, measured ±{:.3} expected ±{:.3}",
        r.changed, r.max_change_db, r.measured_error_db, r.expected_error_db
    );
    for ch in &r.channels {
        eprintln!(
            "{} (mismatch {:.3} dB, worst {:.2} dB at {:.0} Hz) {}",
            result_line(ch),
            ch.mismatch_db,
            ch.worst_db,
            ch.worst_hz,
            behaviour_line(ch, r.changed)
        );
        assert!(ch.matched(), "{}: mismatch {} dB", ch.name, ch.mismatch_db);
    }
    assert!(r.max_change_db < 0.05, "changed by {} dB", r.max_change_db);
    assert!(!r.another_pass);
}
