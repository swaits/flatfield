//! When a spot has been measured enough (SPEC §4 step 5): rounds of sweeps go on until
//! every 1/3-octave band inside the correction range is steady.
//!
//! For each band, the rounds give one level each. The spot's estimate is their median,
//! and its uncertainty the standard error of that median, from the median absolute
//! deviation (MAD): `σ = 1.4826 · MAD`, `SE = 1.2533 · σ / √n` (1.4826 makes the MAD a
//! standard deviation for Gaussian noise, 1.2533 = √(π/2) is the median's efficiency
//! loss against the mean). A band is steady when its SE is at most [`STEADY_DB`]. The
//! MAD ignores a single wild round, so one spoiled sweep does not keep a spot going.
//!
//! The spot is done when every band is steady after at least [`MIN_ROUNDS`] rounds, and
//! stops at [`MAX_ROUNDS`] whatever the bands say.

/// A band whose median is known to within this (one standard error) is steady, dB.
pub const STEADY_DB: f64 = 0.5;
/// Fewest rounds per spot (one round cannot show its own spread).
pub const MIN_ROUNDS: usize = 2;
/// Most rounds per spot.
pub const MAX_ROUNDS: usize = 6;

/// 1/3-octave band centres (base-2, around 1 kHz) from `lo` to `hi` Hz.
#[must_use]
pub fn band_centres(lo: f64, hi: f64) -> Vec<f64> {
    (-30..=15)
        .map(|k| 1_000.0 * 2f64.powf(f64::from(k) / 3.0))
        .filter(|&c| c >= lo && c <= hi)
        .collect()
}

/// Mean of `db` (on `freqs`) inside each 1/3-octave band around `centres`.
#[must_use]
pub fn band_levels(freqs: &[f64], db: &[f64], centres: &[f64]) -> Vec<f64> {
    let edge = 2f64.powf(1.0 / 6.0);
    centres
        .iter()
        .map(|&c| {
            let (s, n) = freqs
                .iter()
                .zip(db)
                .filter(|(f, _)| **f >= c / edge && **f < c * edge)
                .fold((0.0, 0usize), |(s, n), (_, v)| (s + v, n + 1));
            if n == 0 { 0.0 } else { s / n as f64 }
        })
        .collect()
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    }
}

/// Standard error of the median of `values` (dB), from their MAD; infinite for fewer
/// than two values.
#[must_use]
pub fn median_error_db(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return f64::INFINITY;
    }
    let mut v = values.to_vec();
    let m = median(&mut v);
    let mut dev: Vec<f64> = values.iter().map(|x| (x - m).abs()).collect();
    let mad = median(&mut dev);
    1.2533 * 1.4826 * mad / (values.len() as f64).sqrt()
}

/// Each band's standard error over the rounds; `rounds[r][b]` is band `b`'s level in
/// round `r`.
#[must_use]
pub fn band_errors(rounds: &[Vec<f64>]) -> Vec<f64> {
    let bands = rounds.first().map_or(0, Vec::len);
    (0..bands)
        .map(|b| {
            let v: Vec<f64> = rounds.iter().filter_map(|r| r.get(b).copied()).collect();
            median_error_db(&v)
        })
        .collect()
}

/// What the spot does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// Measure another round.
    Continue,
    /// Every band is steady.
    Steady,
    /// [`MAX_ROUNDS`] taken and some band is still unsteady.
    GaveUp,
}

/// Decide after `rounds` rounds, given every band's standard error (all speakers).
#[must_use]
pub fn next(rounds: usize, errors: &[f64]) -> Next {
    let steady = errors.iter().all(|&e| e <= STEADY_DB);
    if rounds >= MIN_ROUNDS && steady {
        Next::Steady
    } else if rounds >= MAX_ROUNDS {
        Next::GaveUp
    } else {
        Next::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim::Rng;

    /// Run rounds of `bands` band levels until the rule stops; returns the rounds taken.
    fn run(mut round: impl FnMut(usize) -> Vec<f64>) -> (usize, Next) {
        let mut rounds = Vec::new();
        loop {
            rounds.push(round(rounds.len()));
            match next(rounds.len(), &band_errors(&rounds)) {
                Next::Continue => {}
                n => return (rounds.len(), n),
            }
        }
    }

    #[test]
    fn worked_numbers() {
        // Two rounds 1.2 dB apart: MAD 0.6, σ 0.890, SE 1.2533·0.890/√2 = 0.788 dB.
        assert!((median_error_db(&[0.0, 1.2]) - 0.788).abs() < 1e-3);
        // A third round at 0.3: median 0.3, deviations 0.3, 0.9, 0 → MAD 0.3,
        // SE 1.2533·0.445/√3 = 0.322 dB.
        assert!((median_error_db(&[0.0, 1.2, 0.3]) - 0.322).abs() < 1e-3);
        // Two rounds agree to 0.2 dB: SE 0.131 dB, steady.
        assert!((median_error_db(&[0.0, 0.2]) - 0.131).abs() < 1e-3);
        assert_eq!(median_error_db(&[1.0]), f64::INFINITY);
    }

    #[test]
    fn quiet_spot_stops_after_two_rounds() {
        let mut rng = Rng::new(1);
        // 18 bands, each round within ±0.05 dB (σ 0.05): SE ≈ 0.08 dB at two rounds.
        let (n, how) = run(|_| (0..18).map(|_| 0.05 * rng.gaussian()).collect());
        assert_eq!((n, how), (2, Next::Steady));
    }

    #[test]
    fn noisy_spot_takes_more_rounds_never_more_than_six() {
        // Deterministic: band 0 reads 0, 1.2, 0.3: SE 0.788 after 2, 0.322 after 3.
        let seq = [0.0, 1.2, 0.3, 0.9, 0.5, 0.6];
        let (n, how) = run(|r| vec![seq[r], 0.0]);
        assert_eq!((n, how), (3, Next::Steady));
        // Gaussian, σ 1 dB per band and round: needs more than two, stops by six.
        let mut rng = Rng::new(7);
        let (n, _) = run(|_| (0..18).map(|_| rng.gaussian()).collect());
        assert!((3..=MAX_ROUNDS).contains(&n), "{n}");
        // A band that never settles (spread over ±6 dB, MAD 3 dB at every count, SE
        // 3.9 dB after two rounds down to 2.28 dB after six) gives up at six. (Rounds
        // that repeat exactly would not do: two equal rounds out of three have MAD 0.)
        let wild = [3.0, -3.0, 0.0, 6.0, -6.0, 1.5];
        assert!((median_error_db(&wild) - 2.276).abs() < 1e-3);
        let (n, how) = run(|r| vec![wild[r]]);
        assert_eq!((n, how), (MAX_ROUNDS, Next::GaveUp));
    }

    #[test]
    fn one_spoiled_round_does_not_stall() {
        // Round 2 is 9 dB off (a door slam): SE after 2 is 5.9 dB, after 3 the MAD is
        // 0.1 → SE 1.2533·0.148/√3 = 0.107 dB, steady.
        let seq = [0.0, 9.0, 0.1];
        let (n, how) = run(|r| vec![seq[r]; 18]);
        assert_eq!((n, how), (3, Next::Steady));
    }

    #[test]
    fn bands_cover_the_range() {
        let c = band_centres(50.0, 16_000.0);
        // 62.5 Hz (49.6 Hz is just below 50) up to 16 kHz: 25 bands.
        assert!((c[0] - 62.5).abs() < 1e-9, "{}", c[0]);
        assert!((c.last().unwrap() - 16_000.0).abs() < 1e-6);
        assert_eq!(c.len(), 25);
        let freqs: Vec<f64> = (0..200).map(|i| 20.0 * 1.04f64.powi(i)).collect();
        let lv = band_levels(&freqs, &vec![2.0; 200], &c);
        assert!(lv.iter().all(|v| (v - 2.0).abs() < 1e-12));
    }
}
