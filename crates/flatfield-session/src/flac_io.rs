//! 24-bit signed PCM <-> `f32` conversion and lossless FLAC encoding/decoding.
//!
//! # Precision and rounding rules
//!
//! Signed 24-bit integer PCM spans `[-8_388_608, +8_388_607]` (`[-2^23, 2^23 - 1]`).
//! Dividing any integer `k` in this range by `2^23` (`8_388_608.0`) produces an exact
//! IEEE-754 `f32` in `[-1.0, 1.0)` because `|k| <= 2^23` fits in `f32`'s 24-bit
//! significand and dividing by `2^23` only adjusts the binary exponent.
//!
//! - **Exact 24-bit grid values (`k / 2^23`)**: round-trip bit-exactly (`to_bits()` equal).
//! - **Intermediate `f32` values inside `[-1.0, 1.0)`**: quantized to the nearest integer
//!   `k = (sample as f64 * 2^23).round()` (ties round half away from zero; worst-case
//!   magnitude error `0.5 * 2^-23`, `-144.5 dBFS`).
//! - **Out-of-range values**: `>= +1.0` (including `+1.0` and `+inf`) clamps to
//!   `8_388_607 / 8_388_608`; `< -1.0` (including `-inf`) clamps to `-1.0`.
//! - **`NaN` and `-0.0`**: both decode as `+0.0`.

use std::fs::File;
use std::io::{BufWriter, Cursor, Seek, Write};
use std::path::Path;

use flac_codec::decode::{FlacSampleReader, Metadata, Verified, verify_reader};
use flac_codec::encode::{FlacSampleWriter, Options};

use crate::model::SessionError;

/// Exact 24-bit full-scale denominator (`2^23 = 8,388,608`).
pub const I24_SCALE: f64 = 8_388_608.0;
/// Minimum signed 24-bit PCM sample (`-2^23`).
pub const I24_MIN: i32 = -8_388_608;
/// Maximum signed 24-bit PCM sample (`2^23 - 1`).
pub const I24_MAX: i32 = 8_388_607;

/// Convert one `f32` audio sample to signed 24-bit PCM (`[-8_388_608, 8_388_607]`).
#[must_use]
#[inline]
pub fn f32_to_i24(sample: f32) -> i32 {
    if sample.is_nan() {
        return 0;
    }
    let scaled = (f64::from(sample) * I24_SCALE).round();
    scaled.clamp(f64::from(I24_MIN), f64::from(I24_MAX)) as i32
}

/// Convert one `f64` audio sample to signed 24-bit PCM (`[-8_388_608, 8_388_607]`).
#[must_use]
#[inline]
pub fn f64_to_i24(sample: f64) -> i32 {
    if sample.is_nan() {
        return 0;
    }
    let scaled = (sample * I24_SCALE).round();
    scaled.clamp(f64::from(I24_MIN), f64::from(I24_MAX)) as i32
}

/// Convert one signed 24-bit PCM integer in `[-8_388_608, 8_388_607]` back to `f32` in `[-1.0, 1.0)`.
#[must_use]
#[inline]
pub fn i24_to_f32(pcm: i32) -> f32 {
    let clamped = pcm.clamp(I24_MIN, I24_MAX);
    if clamped == 0 {
        0.0
    } else {
        (f64::from(clamped) / I24_SCALE) as f32
    }
}

/// Encode mono `f32` samples as a 24-bit lossless FLAC stream into `writer`.
pub fn encode_flac_24bit<W: Write + Seek>(
    writer: W,
    sample_rate_hz: u32,
    samples: &[f32],
) -> Result<(), SessionError> {
    if samples.is_empty() {
        return Err(SessionError::Flac(
            "cannot encode an empty audio capture (0 samples)".to_string(),
        ));
    }
    if sample_rate_hz == 0 {
        return Err(SessionError::Flac(
            "sample rate must be positive".to_string(),
        ));
    }

    let pcm: Vec<i32> = samples.iter().copied().map(f32_to_i24).collect();
    let opts = Options::default().no_padding().no_seektable();
    let mut flac =
        FlacSampleWriter::new(writer, opts, sample_rate_hz, 24, 1, Some(pcm.len() as u64))
            .map_err(|e| SessionError::Flac(e.to_string()))?;

    flac.write(&pcm)
        .map_err(|e| SessionError::Flac(e.to_string()))?;
    flac.finalize()
        .map_err(|e| SessionError::Flac(e.to_string()))?;
    Ok(())
}

/// Write mono `f32` samples as a 24-bit lossless FLAC file at `path`, durably.
///
/// The stream is written to `<path>.tmp`, flushed and `fsync`ed, then atomically
/// renamed over `path`. A crash mid-write therefore leaves only the `.tmp` file
/// behind and never truncates a capture that was already complete.
pub fn write_flac_file_sync(
    path: &Path,
    sample_rate_hz: u32,
    samples: &[f32],
) -> Result<(), SessionError> {
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp_os);
    let result = (|| -> Result<(), SessionError> {
        let file = File::create(&tmp)?;
        let mut writer = BufWriter::new(file);
        encode_flac_24bit(&mut writer, sample_rate_hz, samples)?;
        writer.flush()?;
        let file = writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Decode and integrity-check (frame CRC-8/CRC-16, finalized STREAMINFO MD5 presence,
/// and exact sample count) a 24-bit mono FLAC byte slice.
pub fn decode_flac_24bit(bytes: &[u8]) -> Result<(u32, Vec<f32>), SessionError> {
    if bytes.is_empty() {
        return Err(SessionError::Flac("empty FLAC stream".to_string()));
    }

    let mut reader =
        FlacSampleReader::new(Cursor::new(bytes)).map_err(|e| SessionError::Flac(e.to_string()))?;

    if reader.channel_count() != 1 {
        return Err(SessionError::Flac(format!(
            "expected mono FLAC capture, found {} channels",
            reader.channel_count()
        )));
    }
    if reader.bits_per_sample() != 24 {
        return Err(SessionError::Flac(format!(
            "expected 24-bit FLAC capture, found {}-bit",
            reader.bits_per_sample()
        )));
    }

    // `Encoder::finalize` writes the non-zero MD5 into STREAMINFO only after every frame
    // has been flushed; an unfinalized stream has `md5() == None`.
    if reader.md5().is_none() {
        return Err(SessionError::Flac(
            "FLAC stream was not finalized (missing MD5 digest)".to_string(),
        ));
    }

    let total_samples = reader.total_samples().ok_or_else(|| {
        SessionError::Flac("FLAC stream header is missing total sample count".to_string())
    })?;
    let sample_rate = reader.sample_rate();

    let cap = usize::try_from(total_samples)
        .map_err(|_| SessionError::Flac("FLAC sample count exceeds addressable memory".into()))?;
    let mut pcm = Vec::with_capacity(cap);
    reader
        .read_to_end(&mut pcm)
        .map_err(|e| SessionError::Flac(e.to_string()))?;

    if pcm.len() as u64 != total_samples {
        return Err(SessionError::Flac(format!(
            "truncated FLAC stream: decoded {} of {} samples",
            pcm.len(),
            total_samples
        )));
    }

    match verify_reader(Cursor::new(bytes)).map_err(|e| SessionError::Flac(e.to_string()))? {
        Verified::MD5Match => {}
        Verified::MD5Mismatch => {
            return Err(SessionError::Flac(
                "FLAC stream MD5 checksum mismatch".to_string(),
            ));
        }
        Verified::NoMD5 => {
            return Err(SessionError::Flac(
                "FLAC stream was not finalized (missing MD5 digest)".to_string(),
            ));
        }
    }

    let samples = pcm.into_iter().map(i24_to_f32).collect();
    Ok((sample_rate, samples))
}
