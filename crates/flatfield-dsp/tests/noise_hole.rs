//! The hole in "too quiet to measure" (owner's laptop session, 2026-12-06): one point at
//! 32.7 Hz was judged measurable while every point around it was marked, plotted 11 dB
//! under the nearest measured point and 68 dB under the curve's top (Review's y-axis).
//!
//! The cause, measured on that session: `noise::too_quiet` compared the 1/3-octave smoothed
//! response with the noise (10.2 dB over, a pass) but the plot draws the 1/48-octave
//! smoothed response in the bass, which at that point read 7.2 dB over the noise. A narrow
//! dip near the noise floor was drawn as if measured.
//!
//! Here a response 12 dB over a flat noise has a narrow dip (three grid points of a
//! 48-per-octave grid, about 1/16 octave) to 3 dB over: the 1/3-octave average stays above
//! 10 dB, the drawn level does not.

use flatfield_dsp::noise::{self, BORDERLINE_DB, MIN_SNR_DB};
use flatfield_dsp::response::log_grid;
use flatfield_dsp::smoothing;

const NOISE: f64 = 1e-8;

fn db_over_noise(db: f64) -> f64 {
    NOISE * 10f64.powf(db / 10.0)
}

/// Grid, noise, and a response `over_db` over the noise with a dip to `dip_db` over it at
/// the grid points nearest 32.7 Hz (that one and its two neighbours).
fn case(over_db: f64, dip_db: f64) -> (Vec<f64>, Vec<f64>, Vec<f64>, usize) {
    let freqs = log_grid(20.0, 20_000.0, 48);
    let centre = freqs.partition_point(|&f| f < 32.7);
    let power: Vec<f64> = (0..freqs.len())
        .map(|i| {
            if i.abs_diff(centre) <= 1 {
                db_over_noise(dip_db)
            } else {
                db_over_noise(over_db)
            }
        })
        .collect();
    let noise = vec![NOISE; freqs.len()];
    (freqs, power, noise, centre)
}

/// The owner's case: the 1/3-octave average of the response is over the limit, the drawn
/// dip is not. It must be marked.
#[test]
fn a_dip_drawn_under_the_noise_limit_is_too_quiet() {
    let (freqs, power, noise, centre) = case(10.9, 3.0);
    let third = smoothing::fractional_octave(&freqs, &power, 3.0);
    let drawn = smoothing::variable(&freqs, &power);
    let snr = |p: f64| 10.0 * (p / NOISE).log10();
    println!(
        "dip at {:.1} Hz: 1/3 octave {:.1} dB over the noise, drawn {:.1} dB over",
        freqs[centre],
        snr(third[centre]),
        snr(drawn[centre])
    );
    // The setup is the owner's: a pass by 1/3 octave, a fail by what is drawn.
    assert!(
        (MIN_SNR_DB..MIN_SNR_DB + BORDERLINE_DB).contains(&snr(third[centre])),
        "setup: 1/3 octave is a borderline pass"
    );
    assert!(snr(drawn[centre]) < MIN_SNR_DB, "setup: drawn level fails");

    let quiet = noise::too_quiet(&freqs, &power, &noise);
    assert!(
        quiet[centre],
        "{:.1} Hz is drawn {:.1} dB over the noise but is not marked too quiet",
        freqs[centre],
        snr(drawn[centre])
    );
    // The rest of the response, 10.9 dB over, is measured.
    assert!(!quiet[centre - 20], "{:.1} Hz marked", freqs[centre - 20]);
    assert!(!quiet[centre + 20], "{:.1} Hz marked", freqs[centre + 20]);
}

/// Where the 1/3-octave average is a borderline pass, every point whose drawn level is not
/// [`MIN_SNR_DB`] over the noise is marked.
#[test]
fn nothing_is_drawn_unmarked_under_the_limit() {
    for (over, dip) in [(10.9, 3.0), (10.5, 6.0), (10.2, 9.0)] {
        let (freqs, power, noise, _) = case(over, dip);
        let drawn = smoothing::variable(&freqs, &power);
        let quiet = noise::too_quiet(&freqs, &power, &noise);
        for (i, ((&f, &d), &q)) in freqs.iter().zip(&drawn).zip(&quiet).enumerate() {
            let snr = 10.0 * (d / NOISE).log10();
            assert!(
                q || snr >= MIN_SNR_DB,
                "case {over}/{dip}: point {i} ({f:.1} Hz) drawn {snr:.1} dB over the noise, not marked"
            );
        }
    }
}

/// A narrow dip that stays well over the noise is a measurement and is not marked.
#[test]
fn a_dip_that_stays_measured_is_not_marked() {
    let (freqs, power, noise, centre) = case(30.0, 15.0);
    let quiet = noise::too_quiet(&freqs, &power, &noise);
    assert!(
        quiet.iter().all(|&q| !q),
        "a dip to 15 dB over the noise was marked at {:.1} Hz",
        freqs[centre]
    );
}
