//! Integrated loudness after ITU-R BS.1770-4: K-weighting, 400 ms blocks with 75% overlap,
//! the absolute gate at −70 LUFS and the relative gate 10 LU under the ungated level.
//!
//! Convention: samples are full scale at ±1.0 and every channel has weight 1.0 (left,
//! right, centre; no surround weights). A 997/1000 Hz sine peaking at −23 dBFS in **both**
//! of two channels reads −23.0 LUFS (EBU Tech 3341 case 1); in one channel alone it reads
//! −26.0 LUFS.
//!
//! The K-weighting is the standard's two biquads. Its coefficients are given only for
//! 48 kHz; for other rates they are re-derived from the analogue prototypes behind those
//! numbers (a +4 dB high shelf at 1681.97 Hz, Q 0.7072; a high-pass at 38.135 Hz,
//! Q 0.5003), which reproduces the 48 kHz table to 1e-9 (`k_weighting_48k_is_the_table`).

use std::f64::consts::PI;

/// One biquad, `a0 = 1`: `[b0, b1, b2, a1, a2]`.
pub type Coeffs = [f64; 5];

/// The K-weighting's two stages (shelf, then high-pass) at `fs`.
pub fn k_weighting(fs: f64) -> [Coeffs; 2] {
    // Stage 1: the head's high shelf.
    let (f0, gain_db, q) = (
        1_681.974_450_955_533,
        3.999_843_853_973_347,
        0.707_175_236_955_419_6,
    );
    let k = (PI * f0 / fs).tan();
    let vh = 10f64.powf(gain_db / 20.0);
    let vb = vh.powf(0.499_666_774_154_541_6);
    let a0 = 1.0 + k / q + k * k;
    let shelf = [
        (vh + vb * k / q + k * k) / a0,
        2.0 * (k * k - vh) / a0,
        (vh - vb * k / q + k * k) / a0,
        2.0 * (k * k - 1.0) / a0,
        (1.0 - k / q + k * k) / a0,
    ];
    // Stage 2: the RLB high-pass (the standard writes its numerator as 1, −2, 1).
    let (f0, q) = (38.135_470_876_024_44, 0.500_327_037_323_877_3);
    let k = (PI * f0 / fs).tan();
    let a0 = 1.0 + k / q + k * k;
    let high_pass = [
        1.0,
        -2.0,
        1.0,
        2.0 * (k * k - 1.0) / a0,
        (1.0 - k / q + k * k) / a0,
    ];
    [shelf, high_pass]
}

/// The K-weighting's gain at `f`, dB.
pub fn k_weighting_db(fs: f64, f: f64) -> f64 {
    let w = 2.0 * PI * f / fs;
    let z1 = num_complex::Complex64::from_polar(1.0, -w);
    let z2 = z1 * z1;
    k_weighting(fs)
        .iter()
        .map(|c| {
            20.0 * ((c[0] + c[1] * z1 + c[2] * z2) / (1.0 + c[3] * z1 + c[4] * z2))
                .norm()
                .log10()
        })
        .sum()
}

fn filter(c: &Coeffs, x: &mut [f64]) {
    let (mut s1, mut s2) = (0.0, 0.0);
    for v in x.iter_mut() {
        let y = c[0] * *v + s1;
        s1 = c[1] * *v - c[3] * y + s2;
        s2 = c[2] * *v - c[4] * y;
        *v = y;
    }
}

/// Integrated loudness of `channels` (equal lengths, full scale ±1.0) at `fs`, LUFS.
/// `None` when nothing passes the absolute gate (silence, or less than one 400 ms block).
pub fn integrated(channels: &[&[f64]], fs: f64) -> Option<f64> {
    let n = channels.iter().map(|c| c.len()).min()?;
    let block = (0.4 * fs).round() as usize;
    let step = block / 4;
    if n < block {
        return None;
    }
    // Per block: the sum over channels of the K-weighted mean square.
    let blocks = (n - block) / step + 1;
    let mut power = vec![0.0f64; blocks];
    let stages = k_weighting(fs);
    for ch in channels {
        let mut y = ch[..n].to_vec();
        stages.iter().for_each(|c| filter(c, &mut y));
        // Running sum of squares, so each block is one subtraction.
        let mut acc = Vec::with_capacity(n + 1);
        acc.push(0.0);
        let mut s = 0.0;
        for v in &y {
            s += v * v;
            acc.push(s);
        }
        for (j, p) in power.iter_mut().enumerate() {
            *p += (acc[j * step + block] - acc[j * step]) / block as f64;
        }
    }
    let lufs = |p: f64| -0.691 + 10.0 * p.log10();
    let mean = |gate: f64| {
        let kept: Vec<f64> = power
            .iter()
            .copied()
            .filter(|&p| p > 0.0 && lufs(p) > gate)
            .collect();
        (!kept.is_empty()).then(|| kept.iter().sum::<f64>() / kept.len() as f64)
    };
    let ungated = mean(-70.0)?;
    mean((lufs(ungated) - 10.0).max(-70.0)).map(lufs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(fs: f64, f: f64, dbfs: f64, seconds: f64) -> Vec<f64> {
        let a = 10f64.powf(dbfs / 20.0);
        (0..(seconds * fs) as usize)
            .map(|i| a * (2.0 * PI * f * i as f64 / fs).sin())
            .collect()
    }

    fn stereo(x: &[f64], fs: f64) -> f64 {
        integrated(&[x, x], fs).expect("a loudness")
    }

    /// The coefficients BS.1770-4 prints for 48 kHz (tables 1 and 2).
    #[test]
    fn k_weighting_48k_is_the_table() {
        let want = [
            [
                1.535_124_859_586_97,
                -2.691_696_189_406_38,
                1.198_392_810_852_85,
                -1.690_659_293_182_41,
                0.732_480_774_215_85,
            ],
            [1.0, -2.0, 1.0, -1.990_047_454_833_98, 0.990_072_250_366_21],
        ];
        for (got, want) in k_weighting(48_000.0).iter().zip(&want) {
            for (g, w) in got.iter().zip(want) {
                assert!((g - w).abs() < 1e-9, "{g} vs {w}");
            }
        }
    }

    /// The weighting is the same curve at 44.1 kHz as at 48 kHz, and it is the standard's:
    /// +0.69 dB at 1 kHz (what the −0.691 offset cancels), about +4 dB at 10 kHz, and the
    /// high-pass's cut in the bass.
    #[test]
    fn k_weighting_curve() {
        for fs in [48_000.0, 44_100.0] {
            for (f, want) in [
                (1_000.0, 0.69),
                (10_000.0, 3.99),
                (100.0, -1.11),
                (40.0, -5.57),
            ] {
                let got = k_weighting_db(fs, f);
                assert!(
                    (got - want).abs() < 0.06,
                    "{fs} Hz, {f} Hz: {got:.3} dB, want {want}"
                );
            }
        }
    }

    /// EBU Tech 3341 case 1 (and the convention): a stereo 1 kHz sine at −23 dBFS reads
    /// −23.0 LUFS at both rates; case 2: at −33 dBFS, −33.0; one channel alone 3.01 lower.
    #[test]
    fn sine_levels() {
        for fs in [48_000.0, 44_100.0] {
            let x = sine(fs, 1_000.0, -23.0, 20.0);
            assert!((stereo(&x, fs) + 23.0).abs() < 0.1, "{}", stereo(&x, fs));
            let quiet = sine(fs, 1_000.0, -33.0, 20.0);
            assert!((stereo(&quiet, fs) + 33.0).abs() < 0.1);
            let mono = integrated(&[&x], fs).unwrap();
            assert!((mono + 26.01).abs() < 0.1, "{mono}");
            // A 10 kHz sine reads the shelf's lift louder.
            let high = stereo(&sine(fs, 10_000.0, -23.0, 20.0), fs);
            assert!((high + 23.0 - 3.3).abs() < 0.1, "{high}");
        }
    }

    /// EBU Tech 3341 cases 3–5: the gates. 3: −36, −23 (60 s), −36 dBFS → −23.0 LUFS
    /// (relative gate). 4: the same between two −72 dBFS parts → −23.0 (absolute gate).
    /// 5: −26 (20 s), −20 (20.1 s), −26 (20 s) → −23.0.
    #[test]
    fn gating() {
        let fs = 48_000.0;
        let seq = |parts: &[(f64, f64)]| -> Vec<f64> {
            parts
                .iter()
                .flat_map(|&(db, s)| sine(fs, 1_000.0, db, s))
                .collect()
        };
        let case3 = seq(&[(-36.0, 10.0), (-23.0, 60.0), (-36.0, 10.0)]);
        let case4 = seq(&[
            (-72.0, 10.0),
            (-36.0, 10.0),
            (-23.0, 60.0),
            (-36.0, 10.0),
            (-72.0, 10.0),
        ]);
        let case5 = seq(&[(-26.0, 20.0), (-20.0, 20.1), (-26.0, 20.0)]);
        for (name, x) in [("3", case3), ("4", case4), ("5", case5)] {
            let got = stereo(&x, fs);
            assert!((got + 23.0).abs() < 0.1, "case {name}: {got:.3} LUFS");
        }
        assert_eq!(
            integrated(&[&vec![0.0; 96_000]], fs),
            None,
            "silence has no loudness"
        );
    }
}
