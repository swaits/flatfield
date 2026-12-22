//! Licence-free built-in sounds, streaming WAV/FLAC/MP3 song decoder, and
//! block-based Kaiser windowed-sinc resampler.

use std::f64::consts::{FRAC_1_SQRT_2, PI, SQRT_2, TAU};
use std::fs::File;
use std::path::Path;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Maximum song duration decoded into memory (one minute) to bound RAM use.
pub const MAX_SONG_SECS: usize = 60;

/// Decoded stereo audio ready for loudness matching and playback.
pub struct DecodedSong {
    /// Left and right channels at the target device sample rate.
    pub samples: [Vec<f64>; 2],
    /// Whether the song was longer than [`MAX_SONG_SECS`] and cut at one minute.
    pub truncated: bool,
}

/// Generate a 6-second licence-free stereo synthesized musical passage.
#[must_use]
pub fn builtin_music(sample_rate: u32) -> [Vec<f64>; 2] {
    let rate = f64::from(sample_rate.max(1));
    let frame_count = (6.0 * rate).round() as usize;
    let chords = [
        [65.41, 130.81, 196.0],
        [55.0, 110.0, 164.81],
        [87.31, 174.61, 220.0],
        [98.0, 146.83, 196.0],
    ];
    let melody = [
        523.25, 659.25, 783.99, 659.25, 587.33, 659.25, 523.25, 440.0,
    ];
    let bar_frames = (frame_count / 4).max(1);
    let beat_frames = (frame_count / 8).max(1);
    let mut stereo = [vec![0.0; frame_count], vec![0.0; frame_count]];
    for index in 0..frame_count {
        let time = index as f64 / rate;
        let chord = chords[(index / bar_frames) & 3];
        let bar_time = (index % bar_frames) as f64 / rate;
        let beat_time = (index % beat_frames) as f64 / rate;
        let tone = |hz: f64| (TAU * hz * time).sin();
        let pad_env = (1.0 - (-bar_time / 0.04).exp()) * (-bar_time / 1.8).exp();
        let bass = (0.45 * tone(chord[0]) + 0.22 * tone(2.0 * chord[0])) * pad_env;
        let harmony =
            (0.2 * tone(chord[1]) + 0.16 * tone(chord[2]) + 0.1 * tone(1.5 * chord[2])) * pad_env;
        let note_hz = melody[(index / beat_frames) & 7];
        let lead_env = (1.0 - (-beat_time / 0.01).exp()) * (-beat_time / 0.35).exp();
        let lead = (0.22 * tone(note_hz) + 0.08 * tone(2.0 * note_hz)) * lead_env;
        stereo[0][index] = bass + harmony + 0.65 * lead;
        stereo[1][index] = bass + 0.9 * harmony + 0.35 * lead;
    }
    finish_clip(&mut stereo, rate);
    stereo
}

/// Generate 5 seconds of licence-free decorrelated stereo pink noise.
#[must_use]
pub fn builtin_noise(sample_rate: u32) -> [Vec<f64>; 2] {
    let rate = f64::from(sample_rate.max(1));
    let frame_count = (5.0 * rate).round() as usize;
    let make_channel = |mut seed: u64| -> Vec<f64> {
        let mut poles = [0.0f64; 3];
        (0..frame_count)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let white = (seed >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
                poles[0] = 0.997 * poles[0] + 0.03 * white;
                poles[1] = 0.985 * poles[1] + 0.06 * white;
                poles[2] = 0.950 * poles[2] + 0.12 * white;
                poles[0] + poles[1] + poles[2] + 0.18 * white
            })
            .collect()
    };
    let mut stereo = [
        make_channel(0xA1B2_C3D4_E5F6_0718),
        make_channel(0x9182_7364_5546_3728),
    ];
    finish_clip(&mut stereo, rate);
    stereo
}

fn finish_clip(channels: &mut [Vec<f64>; 2], rate: f64) {
    let peak = channels
        .iter()
        .flatten()
        .fold(0.0f64, |acc, &sample| acc.max(sample.abs()));
    if peak > 1e-12 {
        let scale = 0.707 / peak;
        for sample in channels.iter_mut().flatten() {
            *sample *= scale;
        }
    }
    fade_edges(channels, (0.015 * rate).round() as usize);
}

/// Apply a short raised-cosine fade-in and fade-out to avoid loop boundary clicks.
pub(crate) fn fade_edges(channels: &mut [Vec<f64>; 2], fade_frames: usize) {
    let len = channels[0].len().min(channels[1].len());
    let count = fade_frames.min(len / 4);
    for index in 0..count {
        let gain = 0.5 - 0.5 * (PI * (index as f64 + 0.5) / count as f64).cos();
        for channel in channels.iter_mut() {
            channel[index] *= gain;
            channel[len - 1 - index] *= gain;
        }
    }
}

/// Decode a WAV, FLAC, or MP3 file into stereo at `target_rate`, streaming in blocks
/// with memory capped at [`MAX_SONG_SECS`]. Equal-rate files pass samples untouched.
pub fn decode_song(path: &Path, target_rate: u32) -> Result<DecodedSong, String> {
    let file = File::open(path).map_err(|err| format!("Couldn't open this song ({err})."))?;
    if file.metadata().map(|meta| meta.len()).unwrap_or(0) == 0 {
        return Err("This song file is empty.".into());
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|_| "Couldn't read this file. Choose a WAV, FLAC, or MP3 file.".to_string())?
        .format;
    let track = format
        .default_track()
        .ok_or("This file has no playable audio track.")?;
    let track_id = track.id;
    let codec_params = track.codec_params.clone();
    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .map_err(|_| "This format isn't supported. Choose a WAV, FLAC, or MP3 file.")?;

    let max_frames = MAX_SONG_SECS.saturating_mul(target_rate.max(1) as usize);
    let mut output = [Vec::new(), Vec::new()];
    let mut sample_buffer: Option<SampleBuffer<f32>> = None;
    let mut resampler: Option<SincResampler> = None;
    let mut block_left = Vec::new();
    let mut block_right = Vec::new();
    let mut truncated = false;
    let mut decode_errors = 0usize;

    while output[0].len() < max_frames {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(SymphoniaError::DecodeError(_)) if decode_errors < 32 => {
                decode_errors += 1;
                continue;
            }
            Err(_) => break,
        };
        let spec = *decoded.spec();
        let channel_count = spec.channels.count();
        if channel_count == 0 || !(8_000..=192_000).contains(&spec.rate) {
            return Err(format!(
                "Unsupported format ({} Hz, {channel_count} channels).",
                spec.rate
            ));
        }
        let buffer =
            sample_buffer.get_or_insert_with(|| SampleBuffer::new(decoded.capacity() as u64, spec));
        if buffer.capacity() < decoded.frames() * channel_count {
            *buffer = SampleBuffer::new(decoded.capacity() as u64, spec);
        }
        buffer.copy_interleaved_ref(decoded);

        if spec.rate == target_rate {
            for frame in buffer.samples().chunks_exact(channel_count) {
                if output[0].len() >= max_frames {
                    truncated = true;
                    break;
                }
                let [left, right] = downmix_stereo(frame);
                output[0].push(left);
                output[1].push(right);
            }
            continue;
        }

        let engine = resampler.get_or_insert_with(|| SincResampler::new(spec.rate, target_rate));
        block_left.clear();
        block_right.clear();
        if channel_count == 2 {
            for frame in buffer.samples().as_chunks::<2>().0 {
                block_left.push(if frame[0].is_finite() { frame[0] } else { 0.0 });
                block_right.push(if frame[1].is_finite() { frame[1] } else { 0.0 });
            }
        } else {
            for frame in buffer.samples().chunks_exact(channel_count) {
                let [left, right] = downmix_stereo(frame);
                block_left.push(left as f32);
                block_right.push(right as f32);
            }
        }
        if engine.push_block(&block_left, &block_right, &mut output, max_frames) {
            truncated = true;
            break;
        }
    }

    if !truncated && let Some(engine) = &mut resampler {
        engine.flush(&mut output, max_frames);
    }
    let min_frames = (0.4 * f64::from(target_rate)).round() as usize;
    if output[0].len() < min_frames {
        return Err("This file is too short or damaged to play.".into());
    }
    Ok(DecodedSong {
        samples: output,
        truncated,
    })
}

fn downmix_stereo(frame: &[f32]) -> [f64; 2] {
    let finite = |index: usize| {
        let value = f64::from(frame[index]);
        if value.is_finite() { value } else { 0.0 }
    };
    match frame.len() {
        1 => [finite(0), finite(0)],
        2 => [finite(0), finite(1)],
        6 => {
            let center_lfe = FRAC_1_SQRT_2 * finite(2) + 0.5 * finite(3);
            let scale = 1.0 / (1.5 + SQRT_2);
            [
                (finite(0) + center_lfe + FRAC_1_SQRT_2 * finite(4)) * scale,
                (finite(1) + center_lfe + FRAC_1_SQRT_2 * finite(5)) * scale,
            ]
        }
        count => {
            let mut sum = [0.0; 2];
            for index in 0..count {
                sum[index & 1] += finite(index);
            }
            let scale = 1.0 / (count as f64 * 0.5).sqrt().max(1.0);
            [sum[0] * scale, sum[1] * scale]
        }
    }
}

/// Block-based Kaiser windowed-sinc stereo resampler (>90 dB stopband, <0.01 dB ripple to 0.45 Fs).
struct SincResampler {
    taps: usize,
    half: usize,
    step_num: u64,
    step_den: u64,
    phase_num: u64,
    exact_phases: bool,
    table: Vec<f32>,
    history: [Vec<f32>; 2],
}

impl SincResampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        const HALF_LOW: f64 = 44.0;
        const BETA: f64 = 8.4;
        const INTERP_PHASES: usize = 512;

        let scale = (f64::from(dst_rate) / f64::from(src_rate)).min(1.0);
        let cutoff = 0.475 * scale;
        let half = (HALF_LOW / scale).ceil() as usize;
        let taps = 2 * half;
        let divisor = gcd(u64::from(src_rate), u64::from(dst_rate));
        let step_num = u64::from(src_rate) / divisor;
        let step_den = u64::from(dst_rate) / divisor;
        let exact_phases = step_den <= 1024;
        let phase_count = if exact_phases {
            step_den as usize
        } else {
            INTERP_PHASES + 1
        };
        let i0_beta = bessel_i0(BETA);
        let mut table = vec![0.0f32; phase_count * taps];
        for phase in 0..phase_count {
            let frac = if exact_phases {
                phase as f64 / step_den as f64
            } else {
                phase as f64 / INTERP_PHASES as f64
            };
            let row = &mut table[phase * taps..(phase + 1) * taps];
            let mut sum = 0.0f64;
            for (tap, slot) in row.iter_mut().enumerate() {
                let offset = (tap as f64 + 1.0 - half as f64) - frac;
                let norm = offset / half as f64;
                let window = if norm.abs() < 1.0 {
                    bessel_i0(BETA * (1.0 - norm * norm).sqrt()) / i0_beta
                } else {
                    0.0
                };
                let sinc = if offset.abs() < 1e-12 {
                    2.0 * cutoff
                } else {
                    (TAU * cutoff * offset).sin() / (PI * offset)
                };
                let weight = sinc * window;
                *slot = weight as f32;
                sum += weight;
            }
            let inv = (1.0 / sum) as f32;
            for slot in row.iter_mut() {
                *slot *= inv;
            }
        }
        let lead = half - 1;
        Self {
            taps,
            half,
            step_num,
            step_den,
            phase_num: 0,
            exact_phases,
            table,
            history: [vec![0.0; lead], vec![0.0; lead]],
        }
    }

    fn push_block(
        &mut self,
        left: &[f32],
        right: &[f32],
        output: &mut [Vec<f64>; 2],
        max_frames: usize,
    ) -> bool {
        self.history[0].extend_from_slice(left);
        self.history[1].extend_from_slice(right);
        self.emit(output, max_frames)
    }

    fn flush(&mut self, output: &mut [Vec<f64>; 2], max_frames: usize) {
        self.history[0].resize(self.history[0].len() + self.half, 0.0);
        self.history[1].resize(self.history[1].len() + self.half, 0.0);
        self.emit(output, max_frames);
    }

    fn emit(&mut self, output: &mut [Vec<f64>; 2], max_frames: usize) -> bool {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            // SAFETY: AVX2 and FMA support was just checked above.
            return unsafe { self.emit_avx2(output, max_frames) };
        }
        self.emit_core(output, max_frames)
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[target_feature(enable = "avx2", enable = "fma")]
    unsafe fn emit_avx2(&mut self, output: &mut [Vec<f64>; 2], max_frames: usize) -> bool {
        self.emit_core(output, max_frames)
    }

    #[inline(always)]
    fn emit_core(&mut self, output: &mut [Vec<f64>; 2], max_frames: usize) -> bool {
        let mut cursor = 0usize;
        let available = self.history[0].len();
        let taps = self.taps;
        while cursor + taps <= available {
            if output[0].len() >= max_frames {
                return true;
            }
            let left_slice = &self.history[0][cursor..cursor + taps];
            let right_slice = &self.history[1][cursor..cursor + taps];
            if self.exact_phases {
                let row = self.phase_num as usize * taps;
                let kernel = &self.table[row..row + taps];
                let (left_val, right_val) = dot_pair_core(left_slice, right_slice, kernel);
                output[0].push(left_val);
                output[1].push(right_val);
            } else {
                let scaled = (self.phase_num as f64 / self.step_den as f64) * 512.0;
                let index = (scaled.floor() as usize).min(511);
                let alpha = scaled - index as f64;
                let row_a = &self.table[index * taps..(index + 1) * taps];
                let row_b = &self.table[(index + 1) * taps..(index + 2) * taps];
                let (left_a, right_a) = dot_pair_core(left_slice, right_slice, row_a);
                let (left_b, right_b) = dot_pair_core(left_slice, right_slice, row_b);
                output[0].push(left_a * (1.0 - alpha) + left_b * alpha);
                output[1].push(right_a * (1.0 - alpha) + right_b * alpha);
            }
            let next = self.phase_num + self.step_num;
            cursor += (next / self.step_den) as usize;
            self.phase_num = next % self.step_den;
        }
        let drain = cursor.min(available);
        self.history[0].drain(..drain);
        self.history[1].drain(..drain);
        false
    }
}

#[inline(always)]
fn dot_pair_core(left: &[f32], right: &[f32], weights: &[f32]) -> (f64, f64) {
    let mut acc_left = [0.0f32; 8];
    let mut acc_right = [0.0f32; 8];
    let (left_chunks, left_tail) = left.as_chunks::<8>();
    let (right_chunks, right_tail) = right.as_chunks::<8>();
    let (weight_chunks, weight_tail) = weights.as_chunks::<8>();
    for ((l_chunk, r_chunk), w_chunk) in left_chunks.iter().zip(right_chunks).zip(weight_chunks) {
        for lane in 0..8 {
            acc_left[lane] = l_chunk[lane].mul_add(w_chunk[lane], acc_left[lane]);
            acc_right[lane] = r_chunk[lane].mul_add(w_chunk[lane], acc_right[lane]);
        }
    }
    let mut sum_left: f32 = acc_left.iter().sum();
    let mut sum_right: f32 = acc_right.iter().sum();
    for ((&l_sample, &r_sample), &weight) in left_tail.iter().zip(right_tail).zip(weight_tail) {
        sum_left += l_sample * weight;
        sum_right += r_sample * weight;
    }
    (f64::from(sum_left), f64::from(sum_right))
}

fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half_x_sq = 0.25 * x * x;
    for k in 1..30 {
        let kf = f64::from(k);
        term *= half_x_sq / (kf * kf);
        sum += term;
        if term < 1e-16 * sum {
            break;
        }
    }
    sum
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let rem = a % b;
        a = b;
        b = rem;
    }
    a.max(1)
}
