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

/// Fused 2-stage K-weighting + 400 ms block mean-square power for a single channel,
/// streaming in a single pass with zero full-length allocations when `block == 4 * step`
/// (true at 44.1, 48, 88.2, 96, 176.4, 192 kHz).
pub(crate) fn channel_block_powers(
    ch: &[f64],
    n: usize,
    stages: &[Coeffs; 2],
    fs: f64,
) -> Option<Vec<f64>> {
    let block = (0.4 * fs).round() as usize;
    let step = block / 4;
    if n < block {
        return None;
    }
    let blocks = (n - block) / step + 1;
    let c0 = stages[0];
    let c1 = stages[1];
    let (mut s01, mut s02) = (0.0, 0.0);
    let (mut s11, mut s12) = (0.0, 0.0);
    let inv_block = 1.0 / block as f64;
    if block == 4 * step {
        let n_sub = blocks + 3;
        let mut sub = vec![0.0f64; n_sub];
        for (sb, slot) in sub.iter_mut().enumerate() {
            let start = sb * step;
            let mut sum = 0.0;
            for &x in &ch[start..start + step] {
                let y0 = c0[0] * x + s01;
                s01 = c0[1] * x - c0[3] * y0 + s02;
                s02 = c0[2] * x - c0[4] * y0;
                let y1 = c1[0] * y0 + s11;
                s11 = c1[1] * y0 - c1[3] * y1 + s12;
                s12 = c1[2] * y0 - c1[4] * y1;
                sum += y1 * y1;
            }
            *slot = sum;
        }
        let mut power = vec![0.0f64; blocks];
        for j in 0..blocks {
            power[j] = (sub[j] + sub[j + 1] + sub[j + 2] + sub[j + 3]) * inv_block;
        }
        return Some(power);
    }
    let mut acc = Vec::with_capacity(n + 1);
    acc.push(0.0);
    let mut s = 0.0;
    for &x in &ch[..n] {
        let y0 = c0[0] * x + s01;
        s01 = c0[1] * x - c0[3] * y0 + s02;
        s02 = c0[2] * x - c0[4] * y0;
        let y1 = c1[0] * y0 + s11;
        s11 = c1[1] * y0 - c1[3] * y1 + s12;
        s12 = c1[2] * y0 - c1[4] * y1;
        s += y1 * y1;
        acc.push(s);
    }
    let mut power = vec![0.0f64; blocks];
    for (j, p) in power.iter_mut().enumerate() {
        *p = (acc[j * step + block] - acc[j * step]) * inv_block;
    }
    Some(power)
}

/// Bit-exact 4-channel simultaneous K-weighting + 400 ms block powers (non-FMA AVX2 when
/// available). Falls back to 4 scalar calls when `block != 4 * step`.
pub(crate) fn channel_block_powers_4(
    chs: [&[f64]; 4],
    n: usize,
    stages: &[Coeffs; 2],
    fs: f64,
) -> Option<[Vec<f64>; 4]> {
    let block = (0.4 * fs).round() as usize;
    if n < block {
        return None;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        let step = block / 4;
        if block == 4 * step && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check verified AVX2.
            return Some(unsafe { channel_block_powers_4_avx2(chs, n, stages, block, step) });
        }
    }
    Some([
        channel_block_powers(chs[0], n, stages, fs)?,
        channel_block_powers(chs[1], n, stages, fs)?,
        channel_block_powers(chs[2], n, stages, fs)?,
        channel_block_powers(chs[3], n, stages, fs)?,
    ])
}

/// Bit-exact 2-channel simultaneous K-weighting + 400 ms block powers (non-FMA SSE2 when
/// available). Falls back to 2 scalar calls when `block != 4 * step`.
pub(crate) fn channel_block_powers_2(
    chs: [&[f64]; 2],
    n: usize,
    stages: &[Coeffs; 2],
    fs: f64,
) -> Option<[Vec<f64>; 2]> {
    let block = (0.4 * fs).round() as usize;
    if n < block {
        return None;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        let step = block / 4;
        if block == 4 * step && std::arch::is_x86_feature_detected!("sse2") {
            // SAFETY: runtime feature check verified SSE2.
            return Some(unsafe { channel_block_powers_2_sse2(chs, n, stages, block, step) });
        }
    }
    Some([
        channel_block_powers(chs[0], n, stages, fs)?,
        channel_block_powers(chs[1], n, stages, fs)?,
    ])
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn channel_block_powers_4_avx2(
    chs: [&[f64]; 4],
    n: usize,
    stages: &[Coeffs; 2],
    block: usize,
    step: usize,
) -> [Vec<f64>; 4] {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let blocks = (n - block) / step + 1;
    let n_sub = blocks + 3;
    let inv_block = 1.0 / block as f64;
    let c0 = stages[0];
    let c1 = stages[1];
    let b00 = _mm256_set1_pd(c0[0]);
    let b01 = _mm256_set1_pd(c0[1]);
    let b02 = _mm256_set1_pd(c0[2]);
    let a01 = _mm256_set1_pd(c0[3]);
    let a02 = _mm256_set1_pd(c0[4]);
    let b10 = _mm256_set1_pd(c1[0]);
    let b11 = _mm256_set1_pd(c1[1]);
    let b12 = _mm256_set1_pd(c1[2]);
    let a11 = _mm256_set1_pd(c1[3]);
    let a12 = _mm256_set1_pd(c1[4]);

    let (mut s01, mut s02) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let (mut s11, mut s12) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let mut sub = [
        vec![0.0f64; n_sub],
        vec![0.0f64; n_sub],
        vec![0.0f64; n_sub],
        vec![0.0f64; n_sub],
    ];
    let p0 = chs[0].as_ptr();
    let p1 = chs[1].as_ptr();
    let p2 = chs[2].as_ptr();
    let p3 = chs[3].as_ptr();

    macro_rules! step_sample {
        ($x:expr, $sum:expr) => {{
            let x = $x;
            let y0 = _mm256_add_pd(_mm256_mul_pd(b00, x), s01);
            s01 = _mm256_add_pd(
                _mm256_sub_pd(_mm256_mul_pd(b01, x), _mm256_mul_pd(a01, y0)),
                s02,
            );
            s02 = _mm256_sub_pd(_mm256_mul_pd(b02, x), _mm256_mul_pd(a02, y0));
            let y1 = _mm256_add_pd(_mm256_mul_pd(b10, y0), s11);
            s11 = _mm256_add_pd(
                _mm256_sub_pd(_mm256_mul_pd(b11, y0), _mm256_mul_pd(a11, y1)),
                s12,
            );
            s12 = _mm256_sub_pd(_mm256_mul_pd(b12, y0), _mm256_mul_pd(a12, y1));
            $sum = _mm256_add_pd($sum, _mm256_mul_pd(y1, y1));
        }};
    }

    for sb in 0..n_sub {
        let start = sb * step;
        let end = start + step;
        let mut sum = _mm256_setzero_pd();
        let mut i = start;
        while i + 4 <= end {
            // 4×4 transpose: load 4 samples from each of 4 channels into 4 channel-vectors.
            let r0 = unsafe { _mm256_loadu_pd(p0.add(i)) };
            let r1 = unsafe { _mm256_loadu_pd(p1.add(i)) };
            let r2 = unsafe { _mm256_loadu_pd(p2.add(i)) };
            let r3 = unsafe { _mm256_loadu_pd(p3.add(i)) };
            let t0 = _mm256_unpacklo_pd(r0, r1);
            let t1 = _mm256_unpackhi_pd(r0, r1);
            let t2 = _mm256_unpacklo_pd(r2, r3);
            let t3 = _mm256_unpackhi_pd(r2, r3);
            step_sample!(_mm256_permute2f128_pd::<0x20>(t0, t2), sum);
            step_sample!(_mm256_permute2f128_pd::<0x20>(t1, t3), sum);
            step_sample!(_mm256_permute2f128_pd::<0x31>(t0, t2), sum);
            step_sample!(_mm256_permute2f128_pd::<0x31>(t1, t3), sum);
            i += 4;
        }
        while i < end {
            let x = unsafe { _mm256_set_pd(*p3.add(i), *p2.add(i), *p1.add(i), *p0.add(i)) };
            step_sample!(x, sum);
            i += 1;
        }
        let mut lanes = [0.0f64; 4];
        unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), sum) };
        for (sub_c, &lane) in sub.iter_mut().zip(&lanes) {
            sub_c[sb] = lane;
        }
    }
    let mut out = [
        vec![0.0f64; blocks],
        vec![0.0f64; blocks],
        vec![0.0f64; blocks],
        vec![0.0f64; blocks],
    ];
    for c in 0..4 {
        let s = &sub[c];
        let o = &mut out[c];
        for j in 0..blocks {
            o[j] = (s[j] + s[j + 1] + s[j + 2] + s[j + 3]) * inv_block;
        }
    }
    out
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "sse2")]
unsafe fn channel_block_powers_2_sse2(
    chs: [&[f64]; 2],
    n: usize,
    stages: &[Coeffs; 2],
    block: usize,
    step: usize,
) -> [Vec<f64>; 2] {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let blocks = (n - block) / step + 1;
    let n_sub = blocks + 3;
    let inv_block = 1.0 / block as f64;
    let c0 = stages[0];
    let c1 = stages[1];
    let b00 = _mm_set1_pd(c0[0]);
    let b01 = _mm_set1_pd(c0[1]);
    let b02 = _mm_set1_pd(c0[2]);
    let a01 = _mm_set1_pd(c0[3]);
    let a02 = _mm_set1_pd(c0[4]);
    let b10 = _mm_set1_pd(c1[0]);
    let b11 = _mm_set1_pd(c1[1]);
    let b12 = _mm_set1_pd(c1[2]);
    let a11 = _mm_set1_pd(c1[3]);
    let a12 = _mm_set1_pd(c1[4]);

    let (mut s01, mut s02) = (_mm_setzero_pd(), _mm_setzero_pd());
    let (mut s11, mut s12) = (_mm_setzero_pd(), _mm_setzero_pd());
    let mut sub = [vec![0.0f64; n_sub], vec![0.0f64; n_sub]];
    let p0 = chs[0].as_ptr();
    let p1 = chs[1].as_ptr();

    macro_rules! step_sample {
        ($x:expr, $sum:expr) => {{
            let x = $x;
            let y0 = _mm_add_pd(_mm_mul_pd(b00, x), s01);
            s01 = _mm_add_pd(_mm_sub_pd(_mm_mul_pd(b01, x), _mm_mul_pd(a01, y0)), s02);
            s02 = _mm_sub_pd(_mm_mul_pd(b02, x), _mm_mul_pd(a02, y0));
            let y1 = _mm_add_pd(_mm_mul_pd(b10, y0), s11);
            s11 = _mm_add_pd(_mm_sub_pd(_mm_mul_pd(b11, y0), _mm_mul_pd(a11, y1)), s12);
            s12 = _mm_sub_pd(_mm_mul_pd(b12, y0), _mm_mul_pd(a12, y1));
            $sum = _mm_add_pd($sum, _mm_mul_pd(y1, y1));
        }};
    }

    for sb in 0..n_sub {
        let start = sb * step;
        let end = start + step;
        let mut sum = _mm_setzero_pd();
        let mut i = start;
        while i + 2 <= end {
            let r0 = unsafe { _mm_loadu_pd(p0.add(i)) };
            let r1 = unsafe { _mm_loadu_pd(p1.add(i)) };
            step_sample!(_mm_unpacklo_pd(r0, r1), sum);
            step_sample!(_mm_unpackhi_pd(r0, r1), sum);
            i += 2;
        }
        while i < end {
            let x = unsafe { _mm_set_pd(*p1.add(i), *p0.add(i)) };
            step_sample!(x, sum);
            i += 1;
        }
        let mut lanes = [0.0f64; 2];
        unsafe { _mm_storeu_pd(lanes.as_mut_ptr(), sum) };
        sub[0][sb] = lanes[0];
        sub[1][sb] = lanes[1];
    }
    let mut out = [vec![0.0f64; blocks], vec![0.0f64; blocks]];
    for c in 0..2 {
        let s = &sub[c];
        let o = &mut out[c];
        for j in 0..blocks {
            o[j] = (s[j] + s[j + 1] + s[j + 2] + s[j + 3]) * inv_block;
        }
    }
    out
}

/// Integrated loudness (LUFS) from pre-summed per-block mean-square powers.
pub(crate) fn integrated_from_powers(power: &[f64]) -> Option<f64> {
    let lufs = |p: f64| -0.691 + 10.0 * p.log10();
    let mean = |gate: f64| {
        let mut sum = 0.0;
        let mut cnt = 0usize;
        for &p in power {
            if p > 0.0 && lufs(p) > gate {
                sum += p;
                cnt += 1;
            }
        }
        (cnt > 0).then(|| sum / cnt as f64)
    };
    let ungated = mean(-70.0)?;
    mean((lufs(ungated) - 10.0).max(-70.0)).map(lufs)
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
    let blocks = (n - block) / step + 1;
    let mut power = vec![0.0f64; blocks];
    let stages = k_weighting(fs);
    for ch in channels {
        let p = channel_block_powers(ch, n, &stages, fs)?;
        for (dst, src) in power.iter_mut().zip(&p) {
            *dst += *src;
        }
    }
    integrated_from_powers(&power)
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

    #[test]
    fn quarter_rate_11025_hz_matches_sine_level() {
        let fs = 11_025.0;
        let x = sine(fs, 1_000.0, -23.0, 2.0);
        let got = stereo(&x, fs);
        assert!((got + 23.0).abs() < 0.2, "11.025 kHz LUFS: {got:.3}");
    }
}
