//! Fast, exact-precision biquad frequency-response evaluation and AVX2 kernels.
//!
//! Two families of kernels live here:
//!
//! 1. **Predictor (`Mag2Poly`)**: for any biquad `H(z) = (b0 + b1 z⁻¹ + b2 z⁻²) / (1 + a1 z⁻¹ + a2 z⁻²)`,
//!    with `t = 4 sin²(ω / 2) ∈ [0, 4]` and cancellation-free sums `s0 = c0 + c1 + c2`,
//!    `s1 = c1 + 2 c2`:
//!    `|c0 + c1 e^{-jω} + c2 e^{-2jω}|² = s0² + (s1² - s0·(s1 + 2 c2))·t + (c0·c2)·t²`.
//!    Evaluated 8 frequencies at a time in AVX2+FMA with exact-precision polynomial
//!    `4 sin²(π f / fs)` and `10 log10(r)`.
//! 2. **Bit-exact optimizer kernels (`*_u_exact`, `dot4_exact`)**: 4-wide / 8-wide AVX2
//!    (no FMA, exact IEEE-754 operation order) matching the scalar `u = e^{-jω} - 1`
//!    biquad evaluation and 4-accumulator dot product bit-for-bit (0 ULP), so chaotic
//!    nonlinear LM trajectories stay bit-identical.

use std::f64::consts::{LOG10_2, LOG10_E, PI};

use num_complex::Complex64;

use crate::biquad::Biquad;

const TEN_LOG10_2: f64 = 10.0 * LOG10_2;
const TEN_LOG10_2_HI: f64 = f64::from_bits(0x4008_1518_24c7_5000);
const TEN_LOG10_2_LO: f64 = 9.657_549_718_401_459e-13;
const TWENTY_LOG10_E: f64 = 20.0 * LOG10_E;

/// Exact magnitude-squared polynomial of a normalized biquad in `t = 4 sin²(ω / 2)`:
/// `|H(e^{jω})|² = (c0 + t·(c1 + t·c2)) / (d0 + t·(d1 + t·d2))`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Mag2Poly {
    pub c0: f64,
    pub c1: f64,
    pub c2: f64,
    pub d0: f64,
    pub d1: f64,
    pub d2: f64,
}

impl Mag2Poly {
    #[inline]
    pub(crate) fn from_biquad(b: Biquad) -> Self {
        let sn0 = b.b0 + b.b1 + b.b2;
        let sn1 = b.b1 + 2.0 * b.b2;
        let sd0 = 1.0 + b.a1 + b.a2;
        let sd1 = b.a1 + 2.0 * b.a2;
        Mag2Poly {
            c0: sn0 * sn0,
            c1: sn1 * sn1 - sn0 * (sn1 + 2.0 * b.b2),
            c2: b.b0 * b.b2,
            d0: sd0 * sd0,
            d1: sd1 * sd1 - sd0 * (sd1 + 2.0 * b.a2),
            d2: b.a2,
        }
    }

    #[inline]
    pub(crate) fn eval_pair(self, t: f64) -> (f64, f64) {
        let num = self.c0 + t * (self.c1 + t * self.c2);
        let den = self.d0 + t * (self.d1 + t * self.d2);
        (num, den)
    }
}

/// Scalar `t = 4 sin²(π f / fs)` using the exact degree-20 polynomial on `[0, π/4]`
/// (folded from `[0, π/2]`), falling back to `libm::sin` outside `[0, fs/2]`.
#[inline]
pub(crate) fn four_sin2_scalar(f: f64, fs: f64) -> f64 {
    let x = PI * f / fs;
    if !(0.0..=std::f64::consts::FRAC_PI_2).contains(&x) {
        let s = x.sin();
        return 4.0 * s * s;
    }
    let hi = x > std::f64::consts::FRAC_PI_4;
    let y = if hi {
        std::f64::consts::FRAC_PI_2 - x
    } else {
        x
    };
    let u = y * y;
    let p = u
        * (4.0
            + u * (-4.0 / 3.0
                + u * (8.0 / 45.0
                    + u * (-4.0 / 315.0
                        + u * (8.0 / 14_175.0
                            + u * (-8.0 / 467_775.0
                                + u * (16.0 / 42_567_525.0
                                    + u * (-4.0 / 638_512_875.0
                                        + u * (8.0 / 97_692_469_875.0
                                            + u * (-8.0 / 9_280_784_638_125.0))))))))));
    if hi { 4.0 - p } else { p }
}

/// Scalar `10 * log10(x)` accurate to <= 2 ULP on all normal positive `f64`, falling back
/// to `10.0 * x.log10()` for subnormals, zeros, negatives, or non-finite inputs.
#[inline]
pub(crate) fn ten_log10_scalar(x: f64) -> f64 {
    let bits = x.to_bits();
    if !(0x0010_0000_0000_0000..0x7ff0_0000_0000_0000).contains(&bits) {
        return 10.0 * x.log10();
    }
    let adj = bits.wrapping_add(0x0009_5f61_9980_c433);
    let e_i = (adj >> 52) as i64 - 1023;
    let m = f64::from_bits(bits.wrapping_sub((e_i as u64) << 52));
    let s = (m - 1.0) / (m + 1.0);
    let s2 = s * s;
    let poly = TWENTY_LOG10_E
        + s2 * (TWENTY_LOG10_E / 3.0
            + s2 * (TWENTY_LOG10_E / 5.0
                + s2 * (TWENTY_LOG10_E / 7.0
                    + s2 * (TWENTY_LOG10_E / 9.0
                        + s2 * (TWENTY_LOG10_E / 11.0
                            + s2 * (TWENTY_LOG10_E / 13.0
                                + s2 * (TWENTY_LOG10_E / 15.0
                                    + s2 * (TWENTY_LOG10_E / 17.0
                                        + s2 * (TWENTY_LOG10_E / 19.0)))))))));
    (e_i as f64) * TEN_LOG10_2 + s * poly
}

/// Fast AVX2+FMA complex response of a same-rate `Biquad` cascade given precomputed
/// `z1 = (z1r, z1i) = e^{-jω}` and `z2 = (z2r, z2i) = e^{-2jω}`. Returns `None` if any
/// section has a different sample rate than `fs`.
#[inline]
pub(crate) fn cascade_response_same_fs(
    sections: &[Biquad],
    fs: f64,
    z1r: f64,
    z1i: f64,
    z2r: f64,
    z2i: f64,
) -> Option<Complex64> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if sections.len() >= 4
            && std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("fma")
        {
            // SAFETY: runtime feature check verified AVX2 and FMA.
            return unsafe { avx2::cascade_response_same_fs(sections, fs, z1r, z1i, z2r, z2i) };
        }
    }
    let (mut ar, mut ai) = (1.0, 0.0);
    for chunk in sections.chunks(8) {
        let (mut nr, mut ni) = (1.0, 0.0);
        let (mut dr, mut di) = (1.0, 0.0);
        for s in chunk {
            if s.fs != fs {
                return None;
            }
            let snr = s.b0 + s.b1 * z1r + s.b2 * z2r;
            let sni = s.b1 * z1i + s.b2 * z2i;
            let sdr = 1.0 + s.a1 * z1r + s.a2 * z2r;
            let sdi = s.a1 * z1i + s.a2 * z2i;
            let nnr = nr * snr - ni * sni;
            let nni = nr * sni + ni * snr;
            nr = nnr;
            ni = nni;
            let ndr = dr * sdr - di * sdi;
            let ndi = dr * sdi + di * sdr;
            dr = ndr;
            di = ndi;
        }
        let inv = 1.0 / (dr * dr + di * di);
        let qr = (nr * dr + ni * di) * inv;
        let qi = (ni * dr - nr * di) * inv;
        let nar = ar * qr - ai * qi;
        let nai = ar * qi + ai * qr;
        ar = nar;
        ai = nai;
    }
    Some(Complex64::new(ar, ai))
}

/// Fast vectorized `out[i] = ((src[i] - offset) * scale).exp()` (AVX2+FMA when available).
pub(crate) fn exp_offset_scaled(src: &[f64], offset: f64, scale: f64) -> Vec<f64> {
    let mut out = vec![0.0; src.len()];
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            // SAFETY: runtime feature check verified AVX2 and FMA.
            unsafe {
                avx2::exp_offset_scaled(src, offset, scale, &mut out);
            }
            return out;
        }
    }
    for (o, &v) in out.iter_mut().zip(src) {
        *o = ((v - offset) * scale).exp();
    }
    out
}

/// Fast vectorized `z.exp()` over a slice of `Complex64` (AVX2+FMA when available).
pub(crate) fn complex_exp_slice(src: &[Complex64]) -> Vec<Complex64> {
    let mut out = vec![Complex64::new(0.0, 0.0); src.len()];
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            // SAFETY: runtime feature check verified AVX2 and FMA.
            unsafe {
                avx2::complex_exp_slice(src, &mut out);
            }
            return out;
        }
    }
    for (o, &z) in out.iter_mut().zip(src) {
        *o = z.exp();
    }
    out
}

/// Evaluate `10 * log10(prod_k |H_k(f)|²) + offset_db` for every `f` in `freqs` at `fs`.
/// Sections are grouped in batches of 8 so intermediate products never underflow.
pub(crate) fn eval_polys_db(
    polys: &[Mag2Poly],
    freqs: &[f64],
    fs: f64,
    offset_db: f64,
) -> Vec<f64> {
    let mut out = vec![offset_db; freqs.len()];
    if polys.is_empty() || freqs.is_empty() {
        return out;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            // SAFETY: runtime feature check verified AVX2 and FMA.
            unsafe {
                avx2::eval_polys_db(polys, freqs, fs, offset_db, &mut out);
            }
            return out;
        }
    }
    eval_polys_db_scalar(polys, freqs, fs, offset_db, &mut out);
    out
}

/// Bit-exact 4-column tiled weighted Gram matrix + gradient accumulation:
/// `grad[p] += dot4(J[p], gv)` and `a[p, m] += dot4(J[p] * hv, J[m])` for all `p <= m`
/// in `cols`. 0-ULP identical to scalar `dot4`, vectorized with non-FMA AVX2.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gram_weighted_exact(
    jac: &[f64],
    cols: &[usize],
    hv: &[f64],
    gv: &[f64],
    hj: &mut [f64],
    n: usize,
    a: &mut [f64],
    grad: &mut [f64],
    stride: usize,
) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check verified AVX2.
            unsafe {
                avx2::gram_weighted_exact(jac, cols, hv, gv, hj, n, a, grad, stride);
            }
            return;
        }
    }
    for (q, &p) in cols.iter().enumerate() {
        let jp = &jac[p * n..(p + 1) * n];
        grad[p] += dot4_exact(jp, gv);
        for i in 0..n {
            hj[i] = jp[i] * hv[i];
        }
        for &m in &cols[q..] {
            let v = dot4_exact(hj, &jac[m * n..(m + 1) * n]);
            a[p * stride + m] += v;
            if m != p {
                a[m * stride + p] += v;
            }
        }
    }
}

/// Bit-exact `cr[i] += dbk[i] + jk[i] * dk_val` (non-FMA AVX2 when available).
#[inline]
pub(crate) fn add_scaled_curve_exact(cr: &mut [f64], dbk: &[f64], jk: &[f64], dk_val: f64) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check verified AVX2.
            unsafe {
                avx2::add_scaled_curve_exact(cr, dbk, jk, dk_val);
            }
            return;
        }
    }
    for i in 0..cr.len() {
        cr[i] += dbk[i] + jk[i] * dk_val;
    }
}

/// Bit-exact `g[i] *= 1.0 - k * c[i]` (non-FMA AVX2 when available).
#[inline]
pub(crate) fn mul_one_minus_k_exact(g: &mut [f64], c: &[f64], k: f64) {
    debug_assert_eq!(g.len(), c.len());
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check verified AVX2.
            unsafe {
                avx2::mul_one_minus_k_exact(g, c, k);
            }
            return;
        }
    }
    for (gj, &cj) in g.iter_mut().zip(c) {
        *gj *= 1.0 - k * cj;
    }
}

/// Bit-exact 4-accumulator dot product: 0-ULP identical to scalar `dot4`, vectorized with
/// non-FMA AVX2 when available.
#[inline]
pub(crate) fn dot4_exact(a: &[f64], b: &[f64]) -> f64 {
    debug_assert_eq!(a.len(), b.len());
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check verified AVX2.
            return unsafe { avx2::dot4_exact(a, b) };
        }
    }
    let mut acc = [0.0; 4];
    let ((ca, ra), (cb, rb)) = (a.as_chunks::<4>(), b.as_chunks::<4>());
    let tail: f64 = ra.iter().zip(rb).map(|(x, y)| x * y).sum();
    for (x, y) in ca.iter().zip(cb) {
        for k in 0..4 {
            acc[k] += x[k] * y[k];
        }
    }
    acc.iter().sum::<f64>() + tail
}

/// Bit-exact region cost over SoA `u = [u.re, u.im, u².re, u².im]` and `[b, v, lo, hi]`:
/// 0-ULP identical to the scalar `Evaluator::cost` loop, vectorized 8 points at a time
/// with non-FMA AVX2.
#[allow(clippy::too_many_arguments)]
pub(crate) fn region_cost_u_exact(
    total: &mut f64,
    coefs: &[[f64; 6]],
    u0: &[f64],
    u1: &[f64],
    u2: &[f64],
    u3: &[f64],
    b: &[f64],
    v: &[f64],
    lo: &[f64],
    hi: &[f64],
    pen: f64,
) {
    let n = u0.len();
    debug_assert_eq!(u1.len(), n);
    debug_assert_eq!(u2.len(), n);
    debug_assert_eq!(u3.len(), n);
    debug_assert_eq!(b.len(), n);
    debug_assert_eq!(v.len(), n);
    debug_assert_eq!(lo.len(), n);
    debug_assert_eq!(hi.len(), n);
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check verified AVX2.
            unsafe {
                avx2::region_cost_u_exact(total, coefs, u0, u1, u2, u3, b, v, lo, hi, pen);
            }
            return;
        }
    }
    region_cost_u_exact_scalar(total, coefs, u0, u1, u2, u3, b, v, lo, hi, pen);
}

/// Bit-exact `|H(u)|²` for one section over SoA `u0..u3`: 0-ULP identical to scalar
/// `filt_mag2`, vectorized 4 points at a time with non-FMA AVX2.
pub(crate) fn filter_mag2_u_exact(
    c: [f64; 6],
    u0: &[f64],
    u1: &[f64],
    u2: &[f64],
    u3: &[f64],
    out: &mut [f64],
) {
    let n = u0.len();
    debug_assert_eq!(u1.len(), n);
    debug_assert_eq!(u2.len(), n);
    debug_assert_eq!(u3.len(), n);
    debug_assert_eq!(out.len(), n);
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime feature check verified AVX2.
            unsafe {
                avx2::filter_mag2_u_exact(c, u0, u1, u2, u3, out);
            }
            return;
        }
    }
    for i in 0..n {
        let nr = c[0] + c[1] * u0[i] + c[2] * u2[i];
        let ni = c[1] * u1[i] + c[2] * u3[i];
        let dr = c[3] + c[4] * u0[i] + c[5] * u2[i];
        let di = c[4] * u1[i] + c[5] * u3[i];
        out[i] = (nr * nr + ni * ni) / (dr * dr + di * di);
    }
}

/// Bit-exact `10 * log10(|H(u)|²)` for one section over SoA `u0..u3`.
pub(crate) fn filter_db_u_exact(
    c: [f64; 6],
    u0: &[f64],
    u1: &[f64],
    u2: &[f64],
    u3: &[f64],
    out: &mut [f64],
) {
    filter_mag2_u_exact(c, u0, u1, u2, u3, out);
    for o in out.iter_mut() {
        *o = 10.0 * o.log10();
    }
}

fn eval_polys_db_scalar(
    polys: &[Mag2Poly],
    freqs: &[f64],
    fs: f64,
    offset_db: f64,
    out: &mut [f64],
) {
    for (o, &f) in out.iter_mut().zip(freqs) {
        let ti = four_sin2_scalar(f, fs);
        let mut ratio = 1.0;
        for chunk in polys.chunks(8) {
            let (mut num, mut den) = (1.0, 1.0);
            for p in chunk {
                let (n, d) = p.eval_pair(ti);
                num *= n;
                den *= d;
            }
            ratio *= num / den;
        }
        *o = ten_log10_scalar(ratio) + offset_db;
    }
}

#[allow(clippy::too_many_arguments)]
fn region_cost_u_exact_scalar(
    total: &mut f64,
    coefs: &[[f64; 6]],
    u0: &[f64],
    u1: &[f64],
    u2: &[f64],
    u3: &[f64],
    b: &[f64],
    v: &[f64],
    lo: &[f64],
    hi: &[f64],
    pen: f64,
) {
    let mut tot = *total;
    for i in 0..u0.len() {
        let (mut num, mut den) = (1.0f64, 1.0f64);
        let (a0, a1, a2, a3) = (u0[i], u1[i], u2[i], u3[i]);
        for c in coefs {
            let nr = c[0] + c[1] * a0 + c[2] * a2;
            let ni = c[1] * a1 + c[2] * a3;
            let dr = c[3] + c[4] * a0 + c[5] * a2;
            let di = c[4] * a1 + c[5] * a3;
            num *= nr * nr + ni * ni;
            den *= dr * dr + di * di;
        }
        let c = 10.0 * (num / den).log10();
        let viol = (c - hi[i]).max(0.0) + (c - lo[i]).min(0.0);
        tot += (2.0 * b[i] + v[i] * c) * c + pen * viol * viol;
    }
    *total = tot;
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
mod avx2 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    use num_complex::Complex64;

    use super::{
        Biquad, Mag2Poly, PI, TEN_LOG10_2_HI, TEN_LOG10_2_LO, TWENTY_LOG10_E, four_sin2_scalar,
        ten_log10_scalar,
    };

    #[target_feature(enable = "avx2,fma")]
    #[inline]
    unsafe fn exp_pd(x: __m256d) -> __m256d {
        let lim = _mm256_set1_pd(700.0);
        let neg_lim = _mm256_set1_pd(-700.0);
        let ok = _mm256_and_pd(
            _mm256_cmp_pd::<_CMP_GE_OQ>(x, neg_lim),
            _mm256_cmp_pd::<_CMP_LE_OQ>(x, lim),
        );
        if _mm256_movemask_pd(ok) != 0xF {
            let mut arr = [0.0f64; 4];
            unsafe { _mm256_storeu_pd(arr.as_mut_ptr(), x) };
            for v in &mut arr {
                *v = v.exp();
            }
            return unsafe { _mm256_loadu_pd(arr.as_ptr()) };
        }
        let inv_ln2 = _mm256_set1_pd(std::f64::consts::LOG2_E);
        let k_f = _mm256_round_pd::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(
            _mm256_mul_pd(x, inv_ln2),
        );
        // Cody–Waite split of ln(2): LN2_HI has exact 40-bit mantissa, sum matches ln(2) to 105 bits.
        let ln2_hi = _mm256_set1_pd(f64::from_bits(0x3fe6_2e42_fefa_3000));
        let ln2_lo = _mm256_set1_pd(2.823_529_056_303_157_7e-13);
        let r = _mm256_fnmadd_pd(k_f, ln2_lo, _mm256_fnmadd_pd(k_f, ln2_hi, x));
        let mut p = _mm256_set1_pd(1.0 / 6_227_020_800.0);
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 479_001_600.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 39_916_800.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 3_628_800.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 362_880.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 40_320.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 5_040.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 720.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 120.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 24.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0 / 6.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(0.5));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0));
        p = _mm256_fmadd_pd(p, r, _mm256_set1_pd(1.0));
        // Convert rounded k_f (|k| <= 1010) to 2^k via 64-bit IEEE exponent shift.
        let magic = _mm256_set1_pd(6755399441055744.0); // 1.5 * 2^52
        let k_i32 = _mm256_sub_epi64(
            _mm256_castpd_si256(_mm256_add_pd(k_f, magic)),
            _mm256_castpd_si256(magic),
        );
        let pow2k = _mm256_castsi256_pd(_mm256_slli_epi64::<52>(_mm256_add_epi64(
            k_i32,
            _mm256_set1_epi64x(1023),
        )));
        _mm256_mul_pd(p, pow2k)
    }

    #[target_feature(enable = "avx2,fma")]
    #[inline]
    unsafe fn sincos_pd(x: __m256d) -> (__m256d, __m256d) {
        let lim = _mm256_set1_pd(1.0e6);
        let neg_lim = _mm256_set1_pd(-1.0e6);
        let ok = _mm256_and_pd(
            _mm256_cmp_pd::<_CMP_GE_OQ>(x, neg_lim),
            _mm256_cmp_pd::<_CMP_LE_OQ>(x, lim),
        );
        if _mm256_movemask_pd(ok) != 0xF {
            let mut ax = [0.0f64; 4];
            let mut s = [0.0f64; 4];
            let mut c = [0.0f64; 4];
            unsafe { _mm256_storeu_pd(ax.as_mut_ptr(), x) };
            for j in 0..4 {
                let (sj, cj) = ax[j].sin_cos();
                s[j] = sj;
                c[j] = cj;
            }
            return unsafe { (_mm256_loadu_pd(s.as_ptr()), _mm256_loadu_pd(c.as_ptr())) };
        }
        let inv_pio2 = _mm256_set1_pd(std::f64::consts::FRAC_2_PI);
        let q_f = _mm256_round_pd::<{ _MM_FROUND_TO_NEAREST_INT | _MM_FROUND_NO_EXC }>(
            _mm256_mul_pd(x, inv_pio2),
        );
        let pio2_hi = _mm256_set1_pd(f64::from_bits(0x3ff9_21fb_5440_0000));
        let pio2_mid = _mm256_set1_pd(f64::from_bits(0x3dd0_b461_1a60_0000));
        let pio2_lo = _mm256_set1_pd(2.022_266_248_795_950_6e-21);
        let mut r = _mm256_fnmadd_pd(q_f, pio2_hi, x);
        r = _mm256_fnmadd_pd(q_f, pio2_mid, r);
        r = _mm256_fnmadd_pd(q_f, pio2_lo, r);
        let u = _mm256_mul_pd(r, r);

        let mut sp = _mm256_set1_pd(-1.0 / 1_307_674_368_000.0);
        sp = _mm256_fmadd_pd(sp, u, _mm256_set1_pd(1.0 / 6_227_020_800.0));
        sp = _mm256_fmadd_pd(sp, u, _mm256_set1_pd(-1.0 / 39_916_800.0));
        sp = _mm256_fmadd_pd(sp, u, _mm256_set1_pd(1.0 / 362_880.0));
        sp = _mm256_fmadd_pd(sp, u, _mm256_set1_pd(-1.0 / 5_040.0));
        sp = _mm256_fmadd_pd(sp, u, _mm256_set1_pd(1.0 / 120.0));
        sp = _mm256_fmadd_pd(sp, u, _mm256_set1_pd(-1.0 / 6.0));
        let s_raw = _mm256_fmadd_pd(_mm256_mul_pd(r, u), sp, r);

        let mut cp = _mm256_set1_pd(1.0 / 20_922_789_888_000.0);
        cp = _mm256_fmadd_pd(cp, u, _mm256_set1_pd(-1.0 / 87_178_291_200.0));
        cp = _mm256_fmadd_pd(cp, u, _mm256_set1_pd(1.0 / 479_001_600.0));
        cp = _mm256_fmadd_pd(cp, u, _mm256_set1_pd(-1.0 / 3_628_800.0));
        cp = _mm256_fmadd_pd(cp, u, _mm256_set1_pd(1.0 / 40_320.0));
        cp = _mm256_fmadd_pd(cp, u, _mm256_set1_pd(-1.0 / 720.0));
        cp = _mm256_fmadd_pd(cp, u, _mm256_set1_pd(1.0 / 24.0));
        cp = _mm256_fmadd_pd(cp, u, _mm256_set1_pd(-0.5));
        let c_raw = _mm256_fmadd_pd(u, cp, _mm256_set1_pd(1.0));

        let magic = _mm256_set1_pd(6755399441055744.0);
        let q_i = _mm256_sub_epi64(
            _mm256_castpd_si256(_mm256_add_pd(q_f, magic)),
            _mm256_castpd_si256(magic),
        );
        let swap_mask = _mm256_castsi256_pd(_mm256_slli_epi64::<63>(q_i));
        let sin_sign = _mm256_castsi256_pd(_mm256_slli_epi64::<62>(q_i));
        let cos_sign = _mm256_castsi256_pd(_mm256_slli_epi64::<62>(_mm256_add_epi64(
            q_i,
            _mm256_set1_epi64x(1),
        )));
        let sign_bit = _mm256_set1_pd(-0.0);
        let s_swapped = _mm256_blendv_pd(s_raw, c_raw, swap_mask);
        let c_swapped = _mm256_blendv_pd(c_raw, s_raw, swap_mask);
        let s_out = _mm256_xor_pd(s_swapped, _mm256_and_pd(sin_sign, sign_bit));
        let c_out = _mm256_xor_pd(c_swapped, _mm256_and_pd(cos_sign, sign_bit));
        (s_out, c_out)
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn exp_offset_scaled(src: &[f64], offset: f64, scale: f64, out: &mut [f64]) {
        let n = src.len();
        let voff = _mm256_set1_pd(offset);
        let vsc = _mm256_set1_pd(scale);
        let mut i = 0;
        while i + 4 <= n {
            let v = unsafe { _mm256_loadu_pd(src.as_ptr().add(i)) };
            let x = _mm256_mul_pd(_mm256_sub_pd(v, voff), vsc);
            let e = unsafe { exp_pd(x) };
            unsafe { _mm256_storeu_pd(out.as_mut_ptr().add(i), e) };
            i += 4;
        }
        while i < n {
            out[i] = ((src[i] - offset) * scale).exp();
            i += 1;
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn complex_exp_slice(src: &[Complex64], out: &mut [Complex64]) {
        let n = src.len();
        let mut i = 0;
        while i + 4 <= n {
            // Deinterleave 4 Complex64 -> re[4], im[4].
            let z0 = src[i];
            let z1 = src[i + 1];
            let z2 = src[i + 2];
            let z3 = src[i + 3];
            let re = _mm256_set_pd(z3.re, z2.re, z1.re, z0.re);
            let im = _mm256_set_pd(z3.im, z2.im, z1.im, z0.im);
            let mag = unsafe { exp_pd(re) };
            let (s, c) = unsafe { sincos_pd(im) };
            let ore = _mm256_mul_pd(mag, c);
            let oim = _mm256_mul_pd(mag, s);
            let mut ar = [0.0f64; 4];
            let mut ai = [0.0f64; 4];
            unsafe {
                _mm256_storeu_pd(ar.as_mut_ptr(), ore);
                _mm256_storeu_pd(ai.as_mut_ptr(), oim);
            }
            for j in 0..4 {
                out[i + j] = Complex64::new(ar[j], ai[j]);
            }
            i += 4;
        }
        while i < n {
            out[i] = src[i].exp();
            i += 1;
        }
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn cascade_response_same_fs(
        sections: &[Biquad],
        fs: f64,
        z1r: f64,
        z1i: f64,
        z2r: f64,
        z2i: f64,
    ) -> Option<Complex64> {
        let vz1r = _mm256_set1_pd(z1r);
        let vz1i = _mm256_set1_pd(z1i);
        let vz2r = _mm256_set1_pd(z2r);
        let vz2i = _mm256_set1_pd(z2i);
        let vfs = _mm256_set1_pd(fs);
        let vone = _mm256_set1_pd(1.0);
        let vzero = _mm256_setzero_pd();

        let (mut ar, mut ai) = (1.0f64, 0.0f64);
        let mut idx = 0;
        let n = sections.len();
        while idx + 4 <= n {
            let (mut pnr, mut pni) = (vone, vzero);
            let (mut pdr, mut pdi) = (vone, vzero);
            // Multiply up to 2 groups of 4 sections (8 total) before reducing & dividing.
            let mut batches = 0;
            while batches < 2 && idx + 4 <= n {
                let s0 = &sections[idx];
                let s1 = &sections[idx + 1];
                let s2 = &sections[idx + 2];
                let s3 = &sections[idx + 3];
                let fs_vec = _mm256_set_pd(s3.fs, s2.fs, s1.fs, s0.fs);
                if _mm256_movemask_pd(_mm256_cmp_pd::<_CMP_EQ_OQ>(fs_vec, vfs)) != 0xF {
                    return None;
                }
                let b0 = _mm256_set_pd(s3.b0, s2.b0, s1.b0, s0.b0);
                let b1 = _mm256_set_pd(s3.b1, s2.b1, s1.b1, s0.b1);
                let b2 = _mm256_set_pd(s3.b2, s2.b2, s1.b2, s0.b2);
                let a1 = _mm256_set_pd(s3.a1, s2.a1, s1.a1, s0.a1);
                let a2 = _mm256_set_pd(s3.a2, s2.a2, s1.a2, s0.a2);

                let snr = _mm256_fmadd_pd(b2, vz2r, _mm256_fmadd_pd(b1, vz1r, b0));
                let sni = _mm256_fmadd_pd(b2, vz2i, _mm256_mul_pd(b1, vz1i));
                let sdr = _mm256_fmadd_pd(a2, vz2r, _mm256_fmadd_pd(a1, vz1r, vone));
                let sdi = _mm256_fmadd_pd(a2, vz2i, _mm256_mul_pd(a1, vz1i));

                if batches == 0 {
                    pnr = snr;
                    pni = sni;
                    pdr = sdr;
                    pdi = sdi;
                } else {
                    let nnr = _mm256_fmsub_pd(pnr, snr, _mm256_mul_pd(pni, sni));
                    let nni = _mm256_fmadd_pd(pnr, sni, _mm256_mul_pd(pni, snr));
                    pnr = nnr;
                    pni = nni;
                    let ndr = _mm256_fmsub_pd(pdr, sdr, _mm256_mul_pd(pdi, sdi));
                    let ndi = _mm256_fmadd_pd(pdr, sdi, _mm256_mul_pd(pdi, sdr));
                    pdr = ndr;
                    pdi = ndi;
                }
                idx += 4;
                batches += 1;
            }
            let mut nr_arr = [0.0f64; 4];
            let mut ni_arr = [0.0f64; 4];
            let mut dr_arr = [0.0f64; 4];
            let mut di_arr = [0.0f64; 4];
            unsafe {
                _mm256_storeu_pd(nr_arr.as_mut_ptr(), pnr);
                _mm256_storeu_pd(ni_arr.as_mut_ptr(), pni);
                _mm256_storeu_pd(dr_arr.as_mut_ptr(), pdr);
                _mm256_storeu_pd(di_arr.as_mut_ptr(), pdi);
            }
            // Tree-multiply the 4 complex lanes.
            let nr01 = nr_arr[0] * nr_arr[1] - ni_arr[0] * ni_arr[1];
            let ni01 = nr_arr[0] * ni_arr[1] + ni_arr[0] * nr_arr[1];
            let nr23 = nr_arr[2] * nr_arr[3] - ni_arr[2] * ni_arr[3];
            let ni23 = nr_arr[2] * ni_arr[3] + ni_arr[2] * nr_arr[3];
            let nr = nr01 * nr23 - ni01 * ni23;
            let ni = nr01 * ni23 + ni01 * nr23;

            let dr01 = dr_arr[0] * dr_arr[1] - di_arr[0] * di_arr[1];
            let di01 = dr_arr[0] * di_arr[1] + di_arr[0] * dr_arr[1];
            let dr23 = dr_arr[2] * dr_arr[3] - di_arr[2] * di_arr[3];
            let di23 = dr_arr[2] * di_arr[3] + di_arr[2] * dr_arr[3];
            let dr = dr01 * dr23 - di01 * di23;
            let di = dr01 * di23 + di01 * dr23;

            let inv = 1.0 / (dr * dr + di * di);
            let qr = (nr * dr + ni * di) * inv;
            let qi = (ni * dr - nr * di) * inv;
            let nar = ar * qr - ai * qi;
            let nai = ar * qi + ai * qr;
            ar = nar;
            ai = nai;
        }
        if idx < n {
            let (mut nr, mut ni) = (1.0, 0.0);
            let (mut dr, mut di) = (1.0, 0.0);
            for s in &sections[idx..] {
                if s.fs != fs {
                    return None;
                }
                let snr = s.b0 + s.b1 * z1r + s.b2 * z2r;
                let sni = s.b1 * z1i + s.b2 * z2i;
                let sdr = 1.0 + s.a1 * z1r + s.a2 * z2r;
                let sdi = s.a1 * z1i + s.a2 * z2i;
                let nnr = nr * snr - ni * sni;
                let nni = nr * sni + ni * snr;
                nr = nnr;
                ni = nni;
                let ndr = dr * sdr - di * sdi;
                let ndi = dr * sdi + di * sdr;
                dr = ndr;
                di = ndi;
            }
            let inv = 1.0 / (dr * dr + di * di);
            let qr = (nr * dr + ni * di) * inv;
            let qi = (ni * dr - nr * di) * inv;
            let nar = ar * qr - ai * qi;
            let nai = ar * qi + ai * qr;
            ar = nar;
            ai = nai;
        }
        Some(Complex64::new(ar, ai))
    }

    #[target_feature(enable = "avx2,fma")]
    #[inline]
    unsafe fn four_sin2_pd(f: __m256d, pi_over_fs: __m256d, fs: f64) -> __m256d {
        let x = _mm256_mul_pd(f, pi_over_fs);
        let zero = _mm256_setzero_pd();
        let half_pi = _mm256_set1_pd(std::f64::consts::FRAC_PI_2);
        let qtr_pi = _mm256_set1_pd(std::f64::consts::FRAC_PI_4);
        let in_lo = _mm256_cmp_pd::<_CMP_GE_OQ>(x, zero);
        let in_hi = _mm256_cmp_pd::<_CMP_LE_OQ>(x, half_pi);
        let valid = _mm256_and_pd(in_lo, in_hi);
        if _mm256_movemask_pd(valid) != 0xF {
            let mut arr = [0.0f64; 4];
            unsafe { _mm256_storeu_pd(arr.as_mut_ptr(), f) };
            for v in &mut arr {
                *v = four_sin2_scalar(*v, fs);
            }
            return unsafe { _mm256_loadu_pd(arr.as_ptr()) };
        }
        let hi_mask = _mm256_cmp_pd::<_CMP_GT_OQ>(x, qtr_pi);
        let y = _mm256_blendv_pd(x, _mm256_sub_pd(half_pi, x), hi_mask);
        let u = _mm256_mul_pd(y, y);
        let mut p = _mm256_set1_pd(-8.0 / 9_280_784_638_125.0);
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(8.0 / 97_692_469_875.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(-4.0 / 638_512_875.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(16.0 / 42_567_525.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(-8.0 / 467_775.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(8.0 / 14_175.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(-4.0 / 315.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(8.0 / 45.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(-4.0 / 3.0));
        p = _mm256_fmadd_pd(p, u, _mm256_set1_pd(4.0));
        p = _mm256_mul_pd(p, u);
        let four = _mm256_set1_pd(4.0);
        _mm256_blendv_pd(p, _mm256_sub_pd(four, p), hi_mask)
    }

    #[target_feature(enable = "avx2,fma")]
    #[inline]
    unsafe fn ten_log10_pd(x: __m256d) -> __m256d {
        let lo_norm = _mm256_set1_pd(f64::from_bits(0x0010_0000_0000_0000));
        let hi_norm = _mm256_set1_pd(f64::from_bits(0x7fef_ffff_ffff_ffff));
        let ok = _mm256_and_pd(
            _mm256_cmp_pd::<_CMP_GE_OQ>(x, lo_norm),
            _mm256_cmp_pd::<_CMP_LE_OQ>(x, hi_norm),
        );
        if _mm256_movemask_pd(ok) != 0xF {
            let mut arr = [0.0f64; 4];
            unsafe { _mm256_storeu_pd(arr.as_mut_ptr(), x) };
            for v in &mut arr {
                *v = ten_log10_scalar(*v);
            }
            return unsafe { _mm256_loadu_pd(arr.as_ptr()) };
        }
        let bits = _mm256_castpd_si256(x);
        let adj = _mm256_add_epi64(bits, _mm256_set1_epi64x(0x0009_5f61_9980_c433));
        let exp_biased = _mm256_srli_epi64::<52>(adj);
        let exp_i64 = _mm256_sub_epi64(exp_biased, _mm256_set1_epi64x(1023));
        let m_bits = _mm256_sub_epi64(bits, _mm256_slli_epi64::<52>(exp_i64));
        let m = _mm256_castsi256_pd(m_bits);
        let magic_i = _mm256_set1_epi64x(0x4338_0000_0000_0000u64 as i64);
        let magic_f = _mm256_set1_pd(f64::from_bits(0x4338_0000_0000_0000) + 1023.0);
        let e = _mm256_sub_pd(
            _mm256_castsi256_pd(_mm256_or_si256(exp_biased, magic_i)),
            magic_f,
        );
        let one = _mm256_set1_pd(1.0);
        let s = _mm256_div_pd(_mm256_sub_pd(m, one), _mm256_add_pd(m, one));
        let s2 = _mm256_mul_pd(s, s);
        let mut poly = _mm256_set1_pd(TWENTY_LOG10_E / 19.0);
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 17.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 15.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 13.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 11.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 9.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 7.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 5.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E / 3.0));
        poly = _mm256_fmadd_pd(poly, s2, _mm256_set1_pd(TWENTY_LOG10_E));
        let hi = _mm256_mul_pd(e, _mm256_set1_pd(TEN_LOG10_2_HI));
        let lo = _mm256_fmadd_pd(e, _mm256_set1_pd(TEN_LOG10_2_LO), _mm256_mul_pd(s, poly));
        _mm256_add_pd(hi, lo)
    }

    #[target_feature(enable = "avx2,fma")]
    pub(super) unsafe fn eval_polys_db(
        polys: &[Mag2Poly],
        freqs: &[f64],
        fs: f64,
        offset_db: f64,
        out: &mut [f64],
    ) {
        let n = freqs.len();
        let pi_over_fs = _mm256_set1_pd(PI / fs);
        let off = _mm256_set1_pd(offset_db);
        let one = _mm256_set1_pd(1.0);
        let mut i = 0;
        while i + 8 <= n {
            let t0 =
                unsafe { four_sin2_pd(_mm256_loadu_pd(freqs.as_ptr().add(i)), pi_over_fs, fs) };
            let t1 =
                unsafe { four_sin2_pd(_mm256_loadu_pd(freqs.as_ptr().add(i + 4)), pi_over_fs, fs) };
            let mut r0 = one;
            let mut r1 = one;
            for chunk in polys.chunks(8) {
                let (mut n0, mut d0) = (one, one);
                let (mut n1, mut d1) = (one, one);
                for p in chunk {
                    let c0 = _mm256_set1_pd(p.c0);
                    let c1 = _mm256_set1_pd(p.c1);
                    let c2 = _mm256_set1_pd(p.c2);
                    let k0 = _mm256_set1_pd(p.d0);
                    let k1 = _mm256_set1_pd(p.d1);
                    let k2 = _mm256_set1_pd(p.d2);
                    let num0 = _mm256_fmadd_pd(_mm256_fmadd_pd(c2, t0, c1), t0, c0);
                    let den0 = _mm256_fmadd_pd(_mm256_fmadd_pd(k2, t0, k1), t0, k0);
                    let num1 = _mm256_fmadd_pd(_mm256_fmadd_pd(c2, t1, c1), t1, c0);
                    let den1 = _mm256_fmadd_pd(_mm256_fmadd_pd(k2, t1, k1), t1, k0);
                    n0 = _mm256_mul_pd(n0, num0);
                    d0 = _mm256_mul_pd(d0, den0);
                    n1 = _mm256_mul_pd(n1, num1);
                    d1 = _mm256_mul_pd(d1, den1);
                }
                r0 = _mm256_mul_pd(r0, _mm256_div_pd(n0, d0));
                r1 = _mm256_mul_pd(r1, _mm256_div_pd(n1, d1));
            }
            let db0 = _mm256_add_pd(unsafe { ten_log10_pd(r0) }, off);
            let db1 = _mm256_add_pd(unsafe { ten_log10_pd(r1) }, off);
            unsafe {
                _mm256_storeu_pd(out.as_mut_ptr().add(i), db0);
                _mm256_storeu_pd(out.as_mut_ptr().add(i + 4), db1);
            }
            i += 8;
        }
        while i < n {
            let ti = four_sin2_scalar(freqs[i], fs);
            let mut ratio = 1.0;
            for chunk in polys.chunks(8) {
                let (mut num, mut den) = (1.0, 1.0);
                for p in chunk {
                    let (nn, dd) = p.eval_pair(ti);
                    num *= nn;
                    den *= dd;
                }
                ratio *= num / den;
            }
            out[i] = ten_log10_scalar(ratio) + offset_db;
            i += 1;
        }
    }

    /// 0-ULP bit-exact AVX2 (no FMA) match for scalar 4-accumulator `dot4`.
    #[target_feature(enable = "avx2")]
    #[inline]
    pub(super) unsafe fn dot4_exact(a: &[f64], b: &[f64]) -> f64 {
        let n = a.len();
        let mut acc = _mm256_setzero_pd();
        let mut i = 0;
        while i + 8 <= n {
            let va0 = unsafe { _mm256_loadu_pd(a.as_ptr().add(i)) };
            let vb0 = unsafe { _mm256_loadu_pd(b.as_ptr().add(i)) };
            acc = _mm256_add_pd(acc, _mm256_mul_pd(va0, vb0));
            let va1 = unsafe { _mm256_loadu_pd(a.as_ptr().add(i + 4)) };
            let vb1 = unsafe { _mm256_loadu_pd(b.as_ptr().add(i + 4)) };
            acc = _mm256_add_pd(acc, _mm256_mul_pd(va1, vb1));
            i += 8;
        }
        while i + 4 <= n {
            let va = unsafe { _mm256_loadu_pd(a.as_ptr().add(i)) };
            let vb = unsafe { _mm256_loadu_pd(b.as_ptr().add(i)) };
            acc = _mm256_add_pd(acc, _mm256_mul_pd(va, vb));
            i += 4;
        }
        let mut lanes = [0.0f64; 4];
        unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), acc) };
        let mut tail = 0.0;
        while i < n {
            tail += a[i] * b[i];
            i += 1;
        }
        (((lanes[0] + lanes[1]) + lanes[2]) + lanes[3]) + tail
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn reduce4_exact(acc: __m256d, tail: f64) -> f64 {
        let mut lanes = [0.0f64; 4];
        unsafe { _mm256_storeu_pd(lanes.as_mut_ptr(), acc) };
        (((lanes[0] + lanes[1]) + lanes[2]) + lanes[3]) + tail
    }

    /// 0-ULP bit-exact 4-column tiled AVX2 (no FMA) weighted Gram matrix + gradient.
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn gram_weighted_exact(
        jac: &[f64],
        cols: &[usize],
        hv: &[f64],
        gv: &[f64],
        hj: &mut [f64],
        n: usize,
        a: &mut [f64],
        grad: &mut [f64],
        stride: usize,
    ) {
        let nc = cols.len();
        let hv_ptr = hv.as_ptr();
        let gv_ptr = gv.as_ptr();
        let hj_ptr = hj.as_mut_ptr();
        for q in 0..nc {
            let p = cols[q];
            let jp = &jac[p * n..(p + 1) * n];
            let jp_ptr = jp.as_ptr();
            // Compute grad[p] += dot4(jp, gv) AND hj[i] = jp[i] * hv[i] in ONE pass.
            let mut g_acc = _mm256_setzero_pd();
            let mut i = 0;
            while i + 4 <= n {
                let vj = unsafe { _mm256_loadu_pd(jp_ptr.add(i)) };
                let vg = unsafe { _mm256_loadu_pd(gv_ptr.add(i)) };
                let vh = unsafe { _mm256_loadu_pd(hv_ptr.add(i)) };
                g_acc = _mm256_add_pd(g_acc, _mm256_mul_pd(vj, vg));
                unsafe { _mm256_storeu_pd(hj_ptr.add(i), _mm256_mul_pd(vj, vh)) };
                i += 4;
            }
            let mut g_tail = 0.0;
            while i < n {
                g_tail += jp[i] * gv[i];
                hj[i] = jp[i] * hv[i];
                i += 1;
            }
            grad[p] += unsafe { reduce4_exact(g_acc, g_tail) };

            // Tile 4 columns of J at a time so `hj` is loaded 4x fewer times.
            let mut r = q;
            while r + 4 <= nc {
                let m0 = cols[r];
                let m1 = cols[r + 1];
                let m2 = cols[r + 2];
                let m3 = cols[r + 3];
                let j0 = unsafe { jac.as_ptr().add(m0 * n) };
                let j1 = unsafe { jac.as_ptr().add(m1 * n) };
                let j2 = unsafe { jac.as_ptr().add(m2 * n) };
                let j3 = unsafe { jac.as_ptr().add(m3 * n) };
                let mut acc0 = _mm256_setzero_pd();
                let mut acc1 = _mm256_setzero_pd();
                let mut acc2 = _mm256_setzero_pd();
                let mut acc3 = _mm256_setzero_pd();
                let mut k = 0;
                while k + 4 <= n {
                    let vhj = unsafe { _mm256_loadu_pd(hj_ptr.add(k)) };
                    acc0 = _mm256_add_pd(
                        acc0,
                        _mm256_mul_pd(vhj, unsafe { _mm256_loadu_pd(j0.add(k)) }),
                    );
                    acc1 = _mm256_add_pd(
                        acc1,
                        _mm256_mul_pd(vhj, unsafe { _mm256_loadu_pd(j1.add(k)) }),
                    );
                    acc2 = _mm256_add_pd(
                        acc2,
                        _mm256_mul_pd(vhj, unsafe { _mm256_loadu_pd(j2.add(k)) }),
                    );
                    acc3 = _mm256_add_pd(
                        acc3,
                        _mm256_mul_pd(vhj, unsafe { _mm256_loadu_pd(j3.add(k)) }),
                    );
                    k += 4;
                }
                let (mut t0, mut t1, mut t2, mut t3) = (0.0, 0.0, 0.0, 0.0);
                while k < n {
                    let h = hj[k];
                    t0 += h * unsafe { *j0.add(k) };
                    t1 += h * unsafe { *j1.add(k) };
                    t2 += h * unsafe { *j2.add(k) };
                    t3 += h * unsafe { *j3.add(k) };
                    k += 1;
                }
                for (m, acc, tail) in [
                    (m0, acc0, t0),
                    (m1, acc1, t1),
                    (m2, acc2, t2),
                    (m3, acc3, t3),
                ] {
                    let v = unsafe { reduce4_exact(acc, tail) };
                    a[p * stride + m] += v;
                    if m != p {
                        a[m * stride + p] += v;
                    }
                }
                r += 4;
            }
            while r < nc {
                let m = cols[r];
                let v = unsafe { dot4_exact(hj, &jac[m * n..(m + 1) * n]) };
                a[p * stride + m] += v;
                if m != p {
                    a[m * stride + p] += v;
                }
                r += 1;
            }
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn add_scaled_curve_exact(
        cr: &mut [f64],
        dbk: &[f64],
        jk: &[f64],
        dk_val: f64,
    ) {
        let n = cr.len();
        let vd = _mm256_set1_pd(dk_val);
        let mut i = 0;
        while i + 4 <= n {
            let vc = unsafe { _mm256_loadu_pd(cr.as_ptr().add(i)) };
            let vb = unsafe { _mm256_loadu_pd(dbk.as_ptr().add(i)) };
            let vj = unsafe { _mm256_loadu_pd(jk.as_ptr().add(i)) };
            let term = _mm256_add_pd(vb, _mm256_mul_pd(vj, vd));
            unsafe { _mm256_storeu_pd(cr.as_mut_ptr().add(i), _mm256_add_pd(vc, term)) };
            i += 4;
        }
        while i < n {
            cr[i] += dbk[i] + jk[i] * dk_val;
            i += 1;
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn mul_one_minus_k_exact(g: &mut [f64], c: &[f64], k: f64) {
        let n = g.len();
        let one = _mm256_set1_pd(1.0);
        let vk = _mm256_set1_pd(k);
        let mut i = 0;
        while i + 8 <= n {
            let g0 = unsafe { _mm256_loadu_pd(g.as_ptr().add(i)) };
            let c0 = unsafe { _mm256_loadu_pd(c.as_ptr().add(i)) };
            let g1 = unsafe { _mm256_loadu_pd(g.as_ptr().add(i + 4)) };
            let c1 = unsafe { _mm256_loadu_pd(c.as_ptr().add(i + 4)) };
            let m0 = _mm256_sub_pd(one, _mm256_mul_pd(vk, c0));
            let m1 = _mm256_sub_pd(one, _mm256_mul_pd(vk, c1));
            unsafe {
                _mm256_storeu_pd(g.as_mut_ptr().add(i), _mm256_mul_pd(g0, m0));
                _mm256_storeu_pd(g.as_mut_ptr().add(i + 4), _mm256_mul_pd(g1, m1));
            }
            i += 8;
        }
        while i + 4 <= n {
            let g0 = unsafe { _mm256_loadu_pd(g.as_ptr().add(i)) };
            let c0 = unsafe { _mm256_loadu_pd(c.as_ptr().add(i)) };
            let m0 = _mm256_sub_pd(one, _mm256_mul_pd(vk, c0));
            unsafe { _mm256_storeu_pd(g.as_mut_ptr().add(i), _mm256_mul_pd(g0, m0)) };
            i += 4;
        }
        while i < n {
            g[i] *= 1.0 - k * c[i];
            i += 1;
        }
    }

    /// 0-ULP bit-exact AVX2 (no FMA) evaluation of `Evaluator::cost` over 8 points at a time.
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn region_cost_u_exact(
        total: &mut f64,
        coefs: &[[f64; 6]],
        u0: &[f64],
        u1: &[f64],
        u2: &[f64],
        u3: &[f64],
        b: &[f64],
        v: &[f64],
        lo: &[f64],
        hi: &[f64],
        pen: f64,
    ) {
        let n = u0.len();
        let one = _mm256_set1_pd(1.0);
        let mut tot = *total;
        let mut i = 0;
        while i + 8 <= n {
            let u0a = unsafe { _mm256_loadu_pd(u0.as_ptr().add(i)) };
            let u1a = unsafe { _mm256_loadu_pd(u1.as_ptr().add(i)) };
            let u2a = unsafe { _mm256_loadu_pd(u2.as_ptr().add(i)) };
            let u3a = unsafe { _mm256_loadu_pd(u3.as_ptr().add(i)) };
            let u0b = unsafe { _mm256_loadu_pd(u0.as_ptr().add(i + 4)) };
            let u1b = unsafe { _mm256_loadu_pd(u1.as_ptr().add(i + 4)) };
            let u2b = unsafe { _mm256_loadu_pd(u2.as_ptr().add(i + 4)) };
            let u3b = unsafe { _mm256_loadu_pd(u3.as_ptr().add(i + 4)) };
            let (mut numa, mut dena) = (one, one);
            let (mut numb, mut denb) = (one, one);
            for c in coefs {
                let c0 = _mm256_set1_pd(c[0]);
                let c1 = _mm256_set1_pd(c[1]);
                let c2 = _mm256_set1_pd(c[2]);
                let c3 = _mm256_set1_pd(c[3]);
                let c4 = _mm256_set1_pd(c[4]);
                let c5 = _mm256_set1_pd(c[5]);

                let nra = _mm256_add_pd(
                    _mm256_add_pd(c0, _mm256_mul_pd(c1, u0a)),
                    _mm256_mul_pd(c2, u2a),
                );
                let nia = _mm256_add_pd(_mm256_mul_pd(c1, u1a), _mm256_mul_pd(c2, u3a));
                let dra = _mm256_add_pd(
                    _mm256_add_pd(c3, _mm256_mul_pd(c4, u0a)),
                    _mm256_mul_pd(c5, u2a),
                );
                let dia = _mm256_add_pd(_mm256_mul_pd(c4, u1a), _mm256_mul_pd(c5, u3a));
                numa = _mm256_mul_pd(
                    numa,
                    _mm256_add_pd(_mm256_mul_pd(nra, nra), _mm256_mul_pd(nia, nia)),
                );
                dena = _mm256_mul_pd(
                    dena,
                    _mm256_add_pd(_mm256_mul_pd(dra, dra), _mm256_mul_pd(dia, dia)),
                );

                let nrb = _mm256_add_pd(
                    _mm256_add_pd(c0, _mm256_mul_pd(c1, u0b)),
                    _mm256_mul_pd(c2, u2b),
                );
                let nib = _mm256_add_pd(_mm256_mul_pd(c1, u1b), _mm256_mul_pd(c2, u3b));
                let drb = _mm256_add_pd(
                    _mm256_add_pd(c3, _mm256_mul_pd(c4, u0b)),
                    _mm256_mul_pd(c5, u2b),
                );
                let dib = _mm256_add_pd(_mm256_mul_pd(c4, u1b), _mm256_mul_pd(c5, u3b));
                numb = _mm256_mul_pd(
                    numb,
                    _mm256_add_pd(_mm256_mul_pd(nrb, nrb), _mm256_mul_pd(nib, nib)),
                );
                denb = _mm256_mul_pd(
                    denb,
                    _mm256_add_pd(_mm256_mul_pd(drb, drb), _mm256_mul_pd(dib, dib)),
                );
            }
            let ra = _mm256_div_pd(numa, dena);
            let rb = _mm256_div_pd(numb, denb);
            let mut ratios = [0.0f64; 8];
            unsafe {
                _mm256_storeu_pd(ratios.as_mut_ptr(), ra);
                _mm256_storeu_pd(ratios.as_mut_ptr().add(4), rb);
            }
            for (j, &ratio) in ratios.iter().enumerate() {
                let idx = i + j;
                let c = 10.0 * ratio.log10();
                let viol = (c - hi[idx]).max(0.0) + (c - lo[idx]).min(0.0);
                tot += (2.0 * b[idx] + v[idx] * c) * c + pen * viol * viol;
            }
            i += 8;
        }
        while i < n {
            let (mut num, mut den) = (1.0f64, 1.0f64);
            let (a0, a1, a2, a3) = (u0[i], u1[i], u2[i], u3[i]);
            for c in coefs {
                let nr = c[0] + c[1] * a0 + c[2] * a2;
                let ni = c[1] * a1 + c[2] * a3;
                let dr = c[3] + c[4] * a0 + c[5] * a2;
                let di = c[4] * a1 + c[5] * a3;
                num *= nr * nr + ni * ni;
                den *= dr * dr + di * di;
            }
            let c = 10.0 * (num / den).log10();
            let viol = (c - hi[i]).max(0.0) + (c - lo[i]).min(0.0);
            tot += (2.0 * b[i] + v[i] * c) * c + pen * viol * viol;
            i += 1;
        }
        *total = tot;
    }

    /// 0-ULP bit-exact AVX2 (no FMA) `|H(u)|²` for one section over SoA `u0..u3`.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn filter_mag2_u_exact(
        c: [f64; 6],
        u0: &[f64],
        u1: &[f64],
        u2: &[f64],
        u3: &[f64],
        out: &mut [f64],
    ) {
        let n = u0.len();
        let c0 = _mm256_set1_pd(c[0]);
        let c1 = _mm256_set1_pd(c[1]);
        let c2 = _mm256_set1_pd(c[2]);
        let c3 = _mm256_set1_pd(c[3]);
        let c4 = _mm256_set1_pd(c[4]);
        let c5 = _mm256_set1_pd(c[5]);
        let mut i = 0;
        while i + 4 <= n {
            let a0 = unsafe { _mm256_loadu_pd(u0.as_ptr().add(i)) };
            let a1 = unsafe { _mm256_loadu_pd(u1.as_ptr().add(i)) };
            let a2 = unsafe { _mm256_loadu_pd(u2.as_ptr().add(i)) };
            let a3 = unsafe { _mm256_loadu_pd(u3.as_ptr().add(i)) };
            let nr = _mm256_add_pd(
                _mm256_add_pd(c0, _mm256_mul_pd(c1, a0)),
                _mm256_mul_pd(c2, a2),
            );
            let ni = _mm256_add_pd(_mm256_mul_pd(c1, a1), _mm256_mul_pd(c2, a3));
            let dr = _mm256_add_pd(
                _mm256_add_pd(c3, _mm256_mul_pd(c4, a0)),
                _mm256_mul_pd(c5, a2),
            );
            let di = _mm256_add_pd(_mm256_mul_pd(c4, a1), _mm256_mul_pd(c5, a3));
            let num = _mm256_add_pd(_mm256_mul_pd(nr, nr), _mm256_mul_pd(ni, ni));
            let den = _mm256_add_pd(_mm256_mul_pd(dr, dr), _mm256_mul_pd(di, di));
            unsafe { _mm256_storeu_pd(out.as_mut_ptr().add(i), _mm256_div_pd(num, den)) };
            i += 4;
        }
        while i < n {
            let nr = c[0] + c[1] * u0[i] + c[2] * u2[i];
            let ni = c[1] * u1[i] + c[2] * u3[i];
            let dr = c[3] + c[4] * u0[i] + c[5] * u2[i];
            let di = c[4] * u1[i] + c[5] * u3[i];
            out[i] = (nr * nr + ni * ni) / (dr * dr + di * di);
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biquad::{Cascade, FilterSpec};

    #[test]
    fn fast_sin2_and_log10_match_libm_to_machine_precision() {
        let fs = 48_000.0;
        for k in 0..=2000 {
            let f = (k as f64 / 2000.0) * (0.5 * fs);
            let want = 4.0 * (PI * f / fs).sin().powi(2);
            let got = four_sin2_scalar(f, fs);
            assert!(
                (got - want).abs() <= 1e-14,
                "f={f}: got={got} want={want} diff={}",
                (got - want).abs()
            );
        }
        for exp in -150..=150 {
            for m in [1.0, 1.15, 1.414, 1.732, 1.999] {
                let x = m * 2f64.powi(exp);
                let want = 10.0 * x.log10();
                let got = ten_log10_scalar(x);
                assert!(
                    (got - want).abs() <= 1e-12 * want.abs().max(1.0),
                    "x={x:e}: got={got} want={want}"
                );
            }
        }
        assert!(ten_log10_scalar(0.0).is_infinite() && ten_log10_scalar(0.0).is_sign_negative());
        assert!(ten_log10_scalar(-1.0).is_nan());
        assert!(ten_log10_scalar(f64::NAN).is_nan());
    }

    #[test]
    fn poly_matches_complex_cascade_response() {
        let fs = 48_000.0;
        let specs = [
            FilterSpec::LowShelf {
                f0: 55.0,
                q: 0.707,
                gain_db: 4.5,
            },
            FilterSpec::Peaking {
                f0: 32.0,
                q: 8.5,
                gain_db: -11.0,
            },
            FilterSpec::Peaking {
                f0: 1_200.0,
                q: 2.3,
                gain_db: 6.2,
            },
            FilterSpec::HighShelf {
                f0: 11_000.0,
                q: 0.8,
                gain_db: -3.5,
            },
            FilterSpec::Highpass { f0: 40.0, q: 0.707 },
        ];
        let freqs = crate::response::log_grid(20.0, 20_000.0, 48);
        let cascade = Cascade::from_specs(&specs, fs);
        let polys: Vec<Mag2Poly> = cascade
            .sections
            .iter()
            .map(|&b| Mag2Poly::from_biquad(b))
            .collect();
        let got = eval_polys_db(&polys, &freqs, fs, -3.2);
        for (&f, &g) in freqs.iter().zip(&got) {
            let want = 20.0 * cascade.response(f).norm().log10() - 3.2;
            assert!(
                (g - want).abs() < 1e-9,
                "f={f}: got={g} want={want} diff={}",
                (g - want).abs()
            );
        }
    }

    #[test]
    fn exact_kernels_are_bit_identical_to_scalar() {
        let a: Vec<f64> = (0..483).map(|i| (i as f64 * 0.17).sin()).collect();
        let b: Vec<f64> = (0..483).map(|i| (i as f64 * 0.31).cos()).collect();
        let mut acc = [0.0; 4];
        let ((ca, ra), (cb, rb)) = (a.as_chunks::<4>(), b.as_chunks::<4>());
        let tail: f64 = ra.iter().zip(rb).map(|(x, y)| x * y).sum();
        for (x, y) in ca.iter().zip(cb) {
            for k in 0..4 {
                acc[k] += x[k] * y[k];
            }
        }
        let want = acc.iter().sum::<f64>() + tail;
        assert_eq!(dot4_exact(&a, &b).to_bits(), want.to_bits());
    }

    #[test]
    fn fast_exp_and_complex_exp_match_libm() {
        let xs: Vec<f64> = (-200..=200).map(|k| k as f64 * 0.13).collect();
        let got = exp_offset_scaled(&xs, 1.25, std::f64::consts::LN_10 / 20.0);
        for (&x, &g) in xs.iter().zip(&got) {
            let want = ((x - 1.25) * std::f64::consts::LN_10 / 20.0).exp();
            assert!(
                (g - want).abs() <= 1e-13 * want.abs().max(1.0),
                "x={x}: got={g} want={want}"
            );
        }
        let zs: Vec<Complex64> = (-100..=100)
            .map(|k| Complex64::new(k as f64 * 0.07, k as f64 * 0.43))
            .collect();
        let got_z = complex_exp_slice(&zs);
        for (&z, &g) in zs.iter().zip(&got_z) {
            let want = z.exp();
            assert!(
                (g - want).norm() <= 1e-13 * want.norm().max(1.0),
                "z={z}: got={g} want={want}"
            );
        }
    }
}
