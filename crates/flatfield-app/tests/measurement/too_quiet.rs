//! Fault 51: room noise read as the speaker. The owner's laptop bass sat at 0–8 dB over a
//! narrow hum near 117 Hz (`docs/findings/2026-12-05-laptop-bass.md`), and the app drew
//! it, solved from it, and read the hum's harmonics-that-aren't as 30–300 % distortion.
//!
//! Here a laptop whose bass falls away like the owner's (−24 dB at 100 Hz) is measured
//! in a room with a 117 Hz hum, at the owner's signal-to-noise. Under 10 dB SNR the
//! response is marked too quiet (not drawn, no low end, no correction), and the
//! distortion reading there is unknown, never a number over the limit.

use flatfield_app::plot::MeasuredCurve;
use flatfield_app::review::build_channel_measurements;
use flatfield_app::{SpeakerCurve, SpotMeasurement};
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::fdw::FdwParams;
use flatfield_dsp::noise::NoisePsd;
use flatfield_dsp::push;
use flatfield_dsp::sim::{Rng, SimSystem};
use flatfield_dsp::smoothing;
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::target::{self, Rules, Target};
use flatfield_dsp::timing::{self, ChannelMeasurement, RefParams, StimulusPlan, TimingConfig};
use std::sync::Arc;

const FS: f64 = 48_000.0;

/// The owner's sweep (50 Hz–20 kHz, 2^18 samples, −11 dBFS) through a laptop with the
/// owner's bass roll-off, in a room with steady noise and a 117 Hz hum of rms `hum`.
fn measure(seed: u64, hum: f64) -> (ChannelMeasurement, Sweep) {
    let mut sp = SweepParams::laptop(FS);
    sp.f1 = 50.0;
    sp.amplitude = 0.28;
    let sweep = Sweep::new(sp);
    let mut rp = RefParams::default_at(FS);
    rp.amplitude = 0.28;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, 1.25);
    let stim = plan.render(&sweep, &rp.signal()).remove(0);
    let mut sys = SimSystem::laptop(FS);
    sys.speaker = Cascade::from_specs(
        &[
            FilterSpec::Highpass { f0: 400.0, q: 0.7 },
            FilterSpec::Lowpass {
                f0: 18_000.0,
                q: 0.7,
            },
        ],
        FS,
    );
    sys.room_modes = Cascade::default();
    sys.snr_db = None;
    sys.latency_s = 0.2;
    let mut y = sys.run(&stim, 48_000);
    let mut rng = Rng::new(seed);
    // A hum that wanders in phase (a fan or mains-locked buzz, a few Hz wide), over
    // rumble (white noise through two one-pole low-passes at 200 Hz: rooms have most of
    // their noise low) and a quiet broadband floor.
    let mut phase = rng.uniform() * std::f64::consts::TAU;
    let a = 1.0 - (-std::f64::consts::TAU * 200.0 / FS).exp();
    let (mut l1, mut l2) = (0.0, 0.0);
    for (i, v) in y.iter_mut().enumerate() {
        phase += 0.002 * rng.gaussian();
        l1 += a * (rng.gaussian() - l1);
        l2 += a * (l1 - l2);
        let t = i as f64 / FS;
        *v += hum * std::f64::consts::SQRT_2 * (std::f64::consts::TAU * 117.0 * t + phase).sin()
            + RUMBLE * l2
            + 1e-4 * rng.gaussian();
    }
    let m = timing::analyze(&y, &plan, &sweep, &rp.signal(), &TimingConfig::default())
        .expect("the sweep is found");
    (m, sweep)
}

fn snr_db(m: &ChannelMeasurement, freqs: &[f64]) -> Vec<f64> {
    let psd = NoisePsd::of_ir_tail(&m.ir).unwrap();
    let noise = psd.through_fdw(freqs, &FdwParams::nearfield());
    let resp = flatfield_dsp::fdw::fdw_response_with_params(
        &m.ir.samples,
        m.ir.fs,
        m.ir.t0,
        freqs,
        &FdwParams::nearfield(),
    );
    let p: Vec<f64> = resp.iter().map(|c| c.norm_sqr()).collect();
    let third = smoothing::fractional_octave(freqs, &p, 3.0);
    third
        .iter()
        .zip(&noise)
        .map(|(a, b)| 10.0 * (a / b).log10())
        .collect()
}

const RUMBLE: f64 = 0.3;
const HUM: f64 = 1e-2;

#[test]
fn hum_under_quiet_bass_is_marked_too_quiet_and_never_read_as_distortion() {
    let freqs = target::grid();
    let (m, sweep) = measure(3, HUM);
    let snr = snr_db(&m, &freqs);
    let at = |hz: f64| snr[freqs.iter().position(|&f| f >= hz).unwrap()];
    println!(
        "SNR: 63 Hz {:.1}, 100 Hz {:.1}, 125 Hz {:.1}, 160 Hz {:.1}, 200 Hz {:.1}, 250 Hz {:.1}, 1 kHz {:.1}",
        at(63.0),
        at(100.0),
        at(125.0),
        at(160.0),
        at(200.0),
        at(250.0),
        at(1000.0)
    );
    // The owner's measured signal-to-noise: 0–3 dB at 50–125 Hz, 6–8 dB at 160 Hz.
    assert!(
        at(117.0) < 5.0 && at(1000.0) > 30.0,
        "fake off the owner's SNR"
    );

    // Distortion: at 80–125 Hz the "harmonics" are the hum and the floor. The old
    // reading said 30–300 %; now it is unknown (NaN), never over the limit.
    let centres = push::centres();
    let thd = push::band_thd(&m.ir, &m.full, &sweep, &centres);
    for (c, t) in centres.iter().zip(&thd) {
        if (80.0..=125.0).contains(c) {
            println!("THD {c:.0} Hz: {t:.3}");
            assert!(
                t.is_nan() || *t <= push::thd_limit(*c),
                "{c:.0} Hz: noise read as {:.0} % distortion",
                t * 100.0
            );
        }
    }

    // The response: every point under 10 dB SNR is marked, and drawn as nothing.
    let curve = MeasuredCurve::from_ir_band(&m.ir, None, 50.0);
    for (i, &f) in freqs.iter().enumerate() {
        if snr[i] < 9.0 {
            assert!(
                curve.is_quiet(i),
                "{f:.0} Hz at {:.1} dB SNR is drawn",
                snr[i]
            );
        }
        if snr[i] > 11.0 {
            assert!(
                !curve.is_quiet(i),
                "{f:.0} Hz at {:.1} dB SNR is hidden",
                snr[i]
            );
        }
    }
    let drawn_quiet = curve.points.iter().filter(|p| p.y.is_nan()).count();
    assert!(drawn_quiet > 20, "{drawn_quiet} points drawn as too quiet");

    // The solve: no aim, no boost and no cut where it is too quiet; the low end sits
    // above all of it.
    let spot = SpotMeasurement {
        curves: vec![SpeakerCurve {
            label: "Left".into(),
            curve: curve.clone(),
            ir: Some(Arc::new(m.ir.clone())),
        }],
        targets: Vec::new(),
    };
    let ch = build_channel_measurements(&[Some(spot)], &[1.0], None);
    let reg = &target::prepare(&freqs, &ch, &Target::nearfield(), &Rules::nearfield())[0];
    let top_quiet = (0..freqs.len())
        .filter(|&i| curve.is_quiet(i) && freqs[i] < 1_000.0)
        .map(|i| freqs[i])
        .fold(0.0f64, f64::max);
    println!(
        "low end {:.0} Hz, top of the quiet bass {top_quiet:.0} Hz",
        reg.lf_cutoff_hz
    );
    assert!(reg.lf_cutoff_hz >= top_quiet, "low end inside the noise");
    for i in 0..freqs.len() {
        if curve.is_quiet(i) {
            assert_eq!(
                (reg.min_db[i], reg.max_db[i], reg.weight[i]),
                (0.0, 0.0, 0.0)
            );
            assert!(!reg.in_range[i]);
        }
    }
}
