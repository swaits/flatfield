use std::sync::mpsc;

use flatfield_audio::spot::{SpotChannel, SpotRequest, measure_spot};
use flatfield_audio::{FakeBackend, MeasureError, MeasureRequest, measure};
use flatfield_dsp::sweep::Sweep;
use flatfield_dsp::timing::{RefParams, StimulusPlan, TimingError};

#[test]
fn clipped_take_is_refused_in_measure_spot() {
    let mut inner = FakeBackend::delay_gain(192, 50.0);
    inner.progress_pace = std::time::Duration::ZERO;
    let req = SpotRequest::new(
        MeasureRequest::new("Fake Output", "Fake UMIK-1"),
        vec![SpotChannel {
            index: 0,
            label: "Left".into(),
        }],
    );
    let (tx, _rx) = mpsc::channel();
    let err = measure_spot(&inner, &req, &tx).unwrap_err();
    assert!(
        matches!(err, MeasureError::Clipped),
        "expected Clipped, got {err:?}"
    );
}

#[test]
fn silent_sweep_body_and_nan_return_no_sound() {
    let fs = 48_000.0;
    let req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
    let sw = Sweep::new(req.preset.params(fs, 1.0));
    let rp = RefParams::default_at(fs);
    let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, req.tail_s);
    let sweep_start = plan.sweep_pos;
    let sweep_end = sweep_start + sw.signal.len();

    let mut be_silent = FakeBackend::with_closure(move |played| {
        let mut out = played.to_vec();
        if out.len() >= sweep_end {
            out[sweep_start..sweep_end].fill(0.0);
        }
        out.extend(std::iter::repeat_n(0.0, 24_000));
        out
    });
    be_silent.progress_pace = std::time::Duration::ZERO;
    let err = measure(&be_silent, req.clone()).unwrap_err();
    assert!(
        matches!(err, MeasureError::Timing(TimingError::NoSound)),
        "expected NoSound for silent sweep, got {err:?}"
    );
    assert!(err.plain_message().contains("No sound heard"));

    let mut be_nan = FakeBackend::with_closure(move |played| {
        let mut out = played.to_vec();
        if out.len() > sweep_start + 100 {
            out[sweep_start + 100] = f64::NAN;
        }
        out
    });
    be_nan.progress_pace = std::time::Duration::ZERO;
    let err_nan = measure(&be_nan, req).unwrap_err();
    assert!(
        matches!(err_nan, MeasureError::Timing(TimingError::NoSound)),
        "expected NoSound for NaN, got {err_nan:?}"
    );
}
