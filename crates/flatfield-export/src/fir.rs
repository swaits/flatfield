//! Correction filters for convolvers: the correction Review shows as a minimum-phase
//! impulse response, written as 32-bit float WAV files, and read back.
//!
//! The design is the textbook real-cepstrum (homomorphic) method: the exact magnitude of
//! the correction (preamp, filters and level trim, as [`Correction::response_db`] gives it
//! at the correction's own sample rate) is sampled on a dense FFT grid at the file's rate,
//! its log folded onto positive quefrencies, and exponentiated back into a minimum-phase
//! spectrum. A channel's delay is added as a pure time shift, rounded to whole samples. The impulse is then cut to
//! the file's length with a short half-Hann fade at the end.

use std::fs;
use std::path::Path;

use flatfield_dsp::Complex64;
use flatfield_dsp::biquad::Cascade;
use flatfield_dsp::correction::Correction;
use flatfield_dsp::fft::{irfft, rfft};

use crate::ExportError;

/// The last share of the impulse that is faded out (half-Hann), so the cut adds no ripple.
const FADE_SHARE: f64 = 0.25;

/// One channel's minimum-phase correction filter, `taps` samples at `fs_file`, from
/// channel `ch` of `q`, whose magnitude is evaluated at its own rate `fs_correction` (the
/// rate Review's correction is shown at). Above that rate's Nyquist (only for a file at a
/// higher rate), the magnitude holds its value just below it. When `high_pass_hz` is set,
/// the exact minimum-phase 4th-order Butterworth high-pass is cascaded onto the faded EQ
/// impulse at `fs_file` (avoiding any log(0) DC singularity in the real cepstrum and any
/// window-sidelobe floor in the stopband).
pub(crate) fn design(
    q: &Correction,
    ch: usize,
    fs_correction: f64,
    fs_file: f64,
    taps: usize,
    high_pass_hz: Option<f64>,
) -> Vec<f64> {
    let n = (taps * 8).next_power_of_two().max(1 << 17);
    let bins = n / 2 + 1;
    let top = 0.4999 * fs_correction;
    let freqs: Vec<f64> = (0..bins)
        .map(|k| (k as f64 * fs_file / n as f64).min(top))
        .collect();
    let db = q.response_db(ch, fs_correction, &freqs);
    let ln10_20 = std::f64::consts::LN_10 / 20.0;
    // Real cepstrum of the log magnitude (an even, real spectrum).
    let log_mag: Vec<Complex64> = db
        .iter()
        .map(|d| Complex64::new(d * ln10_20, 0.0))
        .collect();
    let cep = irfft(&log_mag, n);
    // Fold onto positive quefrencies: the minimum-phase cepstrum.
    let mut folded = vec![0.0; n];
    folded[0] = cep[0];
    for i in 1..n / 2 {
        folded[i] = 2.0 * cep[i];
    }
    folded[n / 2] = cep[n / 2];
    // A whole number of samples (within half a sample, 10 µs at 48 kHz): a fractional
    // delay would be a sinc reaching before time zero, which the file cannot hold.
    let delay_s = q
        .channels
        .get(ch)
        .map_or(0.0, |c| (c.delay_ms / 1000.0 * fs_file).round() / fs_file);
    let spec: Vec<Complex64> = rfft(&folded, n)
        .into_iter()
        .enumerate()
        .map(|(k, c)| {
            let w = 2.0 * std::f64::consts::PI * k as f64 * fs_file / n as f64;
            (c - Complex64::new(0.0, w * delay_s)).exp()
        })
        .collect();
    let mut h = irfft(&spec, n);
    h.truncate(taps);
    let fade = ((taps as f64 * FADE_SHARE) as usize).max(1);
    for (i, v) in h.iter_mut().skip(taps - fade).enumerate() {
        let x = (i as f64 + 0.5) / fade as f64;
        *v *= 0.5 * (1.0 + (std::f64::consts::PI * x).cos());
    }
    if let Some(f0) = high_pass_hz {
        Cascade::from_specs(&crate::high_pass_specs(f0), fs_file).process(&mut h);
    }
    h
}

/// Whether the impulse response `h` (at `fs`) carries a high-pass filter: its DC gain
/// sits more than 60 dB below its 1 kHz level (a pure EQ without a high-pass has finite
/// DC gain within its shelf limits; a high-pass zeros DC).
#[must_use]
pub fn has_high_pass(h: &[f64], fs: f64) -> bool {
    let dc_db = 20.0 * h.iter().sum::<f64>().abs().max(1e-30).log10();
    let mid_db = response_db(h, fs, &[1_000.0])[0];
    dc_db < mid_db - 60.0
}

/// Magnitude in dB of the impulse `h` (at `fs`) at each of `freqs`, evaluated exactly
/// (a direct sum, not an FFT bin).
pub fn response_db(h: &[f64], fs: f64, freqs: &[f64]) -> Vec<f64> {
    freqs
        .iter()
        .map(|&f| {
            // Goertzel: exact DTFT magnitude at f.
            let w = 2.0 * std::f64::consts::PI * f / fs;
            let coeff = 2.0 * w.cos();
            let (mut s1, mut s2) = (0.0f64, 0.0f64);
            for &x in h {
                let s0 = x + coeff * s1 - s2;
                s2 = s1;
                s1 = s0;
            }
            let re = s1 - s2 * w.cos();
            let im = s2 * w.sin();
            10.0 * (re * re + im * im).max(1e-300).log10()
        })
        .collect()
}

/// Write `channels` (equal lengths) as an interleaved 32-bit float WAV at `fs`
/// (WAVE_FORMAT_IEEE_FLOAT with the `fact` chunk the format asks for).
pub(crate) fn write_wav(path: &Path, channels: &[Vec<f64>], fs: u32) -> Result<(), ExportError> {
    let nch = channels.len() as u16;
    let frames = channels.first().map_or(0, Vec::len);
    let data_len = (frames * channels.len() * 4) as u32;
    let mut b: Vec<u8> = Vec::with_capacity(data_len as usize + 64);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(4 + 26 + 12 + 8 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVE");
    b.extend_from_slice(b"fmt ");
    b.extend_from_slice(&18u32.to_le_bytes());
    b.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    b.extend_from_slice(&nch.to_le_bytes());
    b.extend_from_slice(&fs.to_le_bytes());
    b.extend_from_slice(&(fs * u32::from(nch) * 4).to_le_bytes());
    b.extend_from_slice(&(nch * 4).to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(&0u16.to_le_bytes()); // cbSize
    b.extend_from_slice(b"fact");
    b.extend_from_slice(&4u32.to_le_bytes());
    b.extend_from_slice(&(frames as u32).to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..frames {
        for ch in channels {
            b.extend_from_slice(&(ch[i] as f32).to_le_bytes());
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| ExportError::WriteFailed {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;
    }
    fs::write(path, b).map_err(|e| ExportError::WriteFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })
}

/// Read a 32-bit float WAV written by [`write_wav`]: its rate and each channel's samples.
pub fn read_wav(path: &Path) -> Result<(u32, Vec<Vec<f64>>), ExportError> {
    let bytes = fs::read(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: &str| ExportError::ParseFailed {
        format: "WAV".into(),
        path: path.to_path_buf(),
        reason: reason.into(),
    };
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(err("not a RIFF/WAVE file"));
    }
    let u16_at = |i: usize| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let u32_at =
        |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    let (mut fmt, mut data) = (None, None);
    let mut i = 12;
    while i + 8 <= bytes.len() {
        let len = u32_at(i + 4) as usize;
        let body = i + 8;
        if body + len > bytes.len() {
            return Err(err("chunk runs past the end of the file"));
        }
        match &bytes[i..i + 4] {
            b"fmt " => fmt = Some(body),
            b"data" => data = Some((body, len)),
            _ => {}
        }
        i = body + len + (len & 1);
    }
    let (Some(f), Some((d, len))) = (fmt, data) else {
        return Err(err("missing fmt or data chunk"));
    };
    if u16_at(f) != 3 || u16_at(f + 14) != 32 {
        return Err(err("not 32-bit float"));
    }
    let nch = usize::from(u16_at(f + 2));
    if nch == 0 {
        return Err(err("no channels"));
    }
    let fs = u32_at(f + 4);
    let frames = len / (4 * nch);
    let mut out = vec![Vec::with_capacity(frames); nch];
    for n in 0..frames {
        for (c, ch) in out.iter_mut().enumerate() {
            let p = d + 4 * (n * nch + c);
            let v = f32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]);
            ch.push(f64::from(v));
        }
    }
    Ok((fs, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flatfield_dsp::biquad::FilterSpec;
    use flatfield_dsp::correction::{ChannelCorrection, ChannelMode};

    fn harsh() -> Correction {
        Correction {
            mode: ChannelMode::PerChannel,
            preamp_db: -6.5,
            shared: vec![],
            channels: vec![ChannelCorrection {
                name: "Left".into(),
                gain_db: -1.25,
                delay_ms: 0.0,
                filters: vec![
                    FilterSpec::Peaking {
                        f0: 45.0,
                        q: 6.0,
                        gain_db: -10.0,
                    },
                    FilterSpec::LowShelf {
                        f0: 80.0,
                        q: 0.7,
                        gain_db: 6.0,
                    },
                    FilterSpec::Peaking {
                        f0: 1200.0,
                        q: 4.0,
                        gain_db: 3.0,
                    },
                    FilterSpec::HighShelf {
                        f0: 9000.0,
                        q: 0.7,
                        gain_db: -3.0,
                    },
                    FilterSpec::Peaking {
                        f0: 16000.0,
                        q: 2.0,
                        gain_db: 4.0,
                    },
                ],
            }],
        }
    }

    #[test]
    fn design_reads_back_close() {
        let q = harsh();
        let grid = crate::log_grid_48ppo(20.0, 20_000.0);
        let want = q.response_db(0, 48_000.0, &grid);
        for fs in [48_000.0, 44_100.0] {
            for taps in [4096usize, 8192, 16384, 32768, 65536] {
                let h = design(&q, 0, 48_000.0, fs, taps, None);
                let got = response_db(&h, fs, &grid);
                let worst = |lo: f64| {
                    grid.iter()
                        .zip(want.iter().zip(&got))
                        .filter(|(f, _)| **f >= lo)
                        .map(|(_, (a, b))| (a - b).abs())
                        .fold(0.0f64, f64::max)
                };
                eprintln!(
                    "fs {fs} taps {taps}: from 20 Hz {:.4} dB, from 40 Hz {:.4} dB",
                    worst(20.0),
                    worst(40.0)
                );
            }
        }
        let h = design(&q, 0, 48_000.0, 48_000.0, 65536, None);
        let got = response_db(&h, 48_000.0, &grid);
        let worst = want
            .iter()
            .zip(&got)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f64::max);
        assert!(worst < 0.05, "{worst}");
    }

    #[test]
    fn wav_round_trip() {
        let dir = std::env::temp_dir().join(format!("ff-fir-{}", std::process::id()));
        let p = dir.join("x.wav");
        write_wav(&p, &[vec![0.5, -0.25, 0.125], vec![1.0, 0.0, -1.0]], 44_100).unwrap();
        let (fs, ch) = read_wav(&p).unwrap();
        assert_eq!(fs, 44_100);
        assert_eq!(ch, vec![vec![0.5, -0.25, 0.125], vec![1.0, 0.0, -1.0]]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn design_applies_channel_delay_in_time() {
        let mut q = harsh();
        q.channels[0].delay_ms = 2.5;
        let h = design(&q, 0, 48_000.0, 48_000.0, 4096, None);
        let peak_idx = h
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
            .unwrap()
            .0;
        assert!(
            peak_idx >= 100,
            "expected ~120 sample delay, got peak at {peak_idx}"
        );
        let total_e: f64 = h.iter().map(|v| v * v).sum();
        let pre_e: f64 = h[..60].iter().map(|v| v * v).sum();
        assert!(
            pre_e < 1e-4 * total_e,
            "energy leaked before delay: {pre_e}/{total_e}"
        );
    }

    #[test]
    fn has_high_pass_detects_attenuation_past_60db() {
        let n = 48_000usize;
        let dc_residual = 10f64.powf(-65.0 / 20.0);
        let mut hp = vec![-(1.0 - dc_residual) / n as f64; n];
        hp[0] += 1.0;
        assert!(has_high_pass(&hp, 48_000.0));
        assert!(!has_high_pass(&[1.0, 0.0, 0.0, 0.0], 48_000.0));
    }
}
