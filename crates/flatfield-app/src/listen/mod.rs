//! Listening to the corrected sound on Review, matched in ITU-R BS.1770 loudness
//! and capped to the level checked on Level.

mod panel;

use crate::app::ReadyToMeasure;
use crate::export_step::{high_pass_gate, measured_speaker, written_low_ends};
use crate::review::SolvedReview;
use crate::safe_level::{EAR_LIMIT_SPL, UNCALIBRATED_MARGIN_DB};
use crate::worker::Worker;
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{AudioError, ListenControls, StopHandle, dbfs_to_linear, linear_to_dbfs};
use flatfield_dsp::biquad::{Biquad, Cascade};
use flatfield_dsp::correction::Correction;
use flatfield_dsp::lufs;
use flatfield_export::FormatId;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, atomic::Ordering};

pub mod audio {
    use std::f64::consts::{FRAC_1_SQRT_2, PI, SQRT_2, TAU};
    use std::fs::File;
    use std::path::Path;
    use symphonia::core::errors::Error as SymError;
    use symphonia::core::{audio::SampleBuffer, io::MediaSourceStream, probe::Hint};

    pub const MAX_SONG_SECS: usize = 60;

    #[must_use]
    pub fn builtin_music(fs: u32) -> [Vec<f64>; 2] {
        let rate = f64::from(fs.max(1));
        let n = (6.0 * rate).round() as usize;
        let ch = [
            [65.41, 130.81, 196.0],
            [55.0, 110.0, 164.81],
            [87.31, 174.61, 220.0],
            [98.0, 146.83, 196.0],
        ];
        let mel = [
            523.25, 659.25, 783.99, 659.25, 587.33, 659.25, 523.25, 440.0,
        ];
        let (bar, beat, mut out) = ((n / 4).max(1), (n / 8).max(1), [vec![0.0; n], vec![0.0; n]]);
        for i in 0..n {
            let (t, c) = (i as f64 / rate, ch[(i / bar) & 3]);
            let (bt, mt) = ((i % bar) as f64 / rate, (i % beat) as f64 / rate);
            let s = |f: f64| (TAU * f * t).sin();
            let pad = (1.0 - (-bt / 0.04).exp()) * (-bt / 1.8).exp();
            let b = (0.45 * s(c[0]) + 0.22 * s(2.0 * c[0])) * pad;
            let k = (0.2 * s(c[1]) + 0.16 * s(c[2]) + 0.1 * s(1.5 * c[2])) * pad;
            let mf = mel[(i / beat) & 7];
            let ld = (0.22 * s(mf) + 0.08 * s(2.0 * mf))
                * (1.0 - (-mt / 0.01).exp())
                * (-mt / 0.35).exp();
            (out[0][i], out[1][i]) = (b + k + 0.65 * ld, b + 0.9 * k + 0.35 * ld);
        }
        finish_clip(&mut out, rate);
        out
    }

    #[must_use]
    pub fn builtin_noise(fs: u32) -> [Vec<f64>; 2] {
        let rate = f64::from(fs.max(1));
        let n = (5.0 * rate).round() as usize;
        let pink = |mut s: u64| -> Vec<f64> {
            let mut b = [0.0f64; 3];
            (0..n)
                .map(|_| {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    let w = (s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
                    b = [
                        0.997 * b[0] + 0.03 * w,
                        0.985 * b[1] + 0.06 * w,
                        0.95 * b[2] + 0.12 * w,
                    ];
                    b[0] + b[1] + b[2] + 0.18 * w
                })
                .collect()
        };
        let mut out = [pink(0xA1B2_C3D4_E5F6_0718), pink(0x9182_7364_5546_3728)];
        finish_clip(&mut out, rate);
        out
    }

    fn finish_clip(ch: &mut [Vec<f64>; 2], rate: f64) {
        let pk = ch.iter().flatten().fold(0.0f64, |m, &x| m.max(x.abs()));
        if pk > 1e-12 {
            ch.iter_mut().flatten().for_each(|s| *s *= 0.707 / pk);
        }
        fade_edges(ch, (0.015 * rate).round() as usize);
    }

    pub(crate) fn fade_edges(ch: &mut [Vec<f64>; 2], fade: usize) {
        let n = ch[0].len().min(ch[1].len());
        let f = fade.min(n / 4);
        for i in 0..f {
            let w = 0.5 - 0.5 * (PI * (i as f64 + 0.5) / f as f64).cos();
            for c in ch.iter_mut() {
                (c[i], c[n - 1 - i]) = (c[i] * w, c[n - 1 - i] * w);
            }
        }
    }

    pub struct DecodedSong {
        pub samples: [Vec<f64>; 2],
        pub truncated: bool,
    }

    pub fn decode_song(path: &Path, target_fs: u32) -> Result<DecodedSong, String> {
        let file = File::open(path).map_err(|e| format!("Couldn't open this song ({e})."))?;
        if file.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            return Err("This song file is empty.".into());
        }
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let mut fmt = symphonia::default::get_probe()
            .format(&hint, mss, &Default::default(), &Default::default())
            .map_err(|_| "Couldn't read this file. Choose a WAV, FLAC, or MP3 file.".to_string())?
            .format;
        let tr = fmt
            .default_track()
            .ok_or("This file has no playable audio track.")?;
        let (tid, params) = (tr.id, tr.codec_params.clone());
        let mut dec = symphonia::default::get_codecs()
            .make(&params, &Default::default())
            .map_err(|_| "This format isn't supported. Choose a WAV, FLAC, or MP3 file.")?;
        let max_out = MAX_SONG_SECS.saturating_mul(target_fs.max(1) as usize);
        let (mut out, mut sb, mut trunc, mut errs) = (
            [Vec::new(), Vec::new()],
            None::<SampleBuffer<f32>>,
            false,
            0usize,
        );
        let (mut phase, mut prev, mut lp, mut lp_a, mut step) = (0.0, [0.0; 2], [0.0; 2], 1.0, 0.0);
        while out[0].len() < max_out {
            let pkt = match fmt.next_packet() {
                Ok(p) => p,
                Err(SymError::ResetRequired) => {
                    dec.reset();
                    continue;
                }
                Err(_) => break,
            };
            if pkt.track_id() != tid {
                continue;
            }
            let audio = match dec.decode(&pkt) {
                Ok(d) => d,
                Err(SymError::DecodeError(_)) if errs < 32 => {
                    errs += 1;
                    continue;
                }
                Err(_) => break,
            };
            let (spec, ch) = (*audio.spec(), audio.spec().channels.count());
            if ch == 0 || !(8_000..=192_000).contains(&spec.rate) {
                return Err(format!("Unsupported format ({} Hz, {ch} ch).", spec.rate));
            }
            if step == 0.0 {
                step = f64::from(spec.rate) / f64::from(target_fs.max(1));
                if spec.rate > target_fs {
                    lp_a =
                        (0.44 * f64::from(target_fs) / f64::from(spec.rate) * TAU).clamp(0.05, 1.0);
                }
            }
            let buf = sb.get_or_insert_with(|| SampleBuffer::new(audio.capacity() as u64, spec));
            if buf.capacity() < audio.frames() * ch {
                *buf = SampleBuffer::new(audio.capacity() as u64, spec);
            }
            buf.copy_interleaved_ref(audio);
            for f in buf.samples().chunks_exact(ch) {
                let g = |i| {
                    let v = f64::from(f[i]);
                    if v.is_finite() { v } else { 0.0 }
                };
                let [l, r] = match ch {
                    1 => [g(0), g(0)],
                    2 => [g(0), g(1)],
                    6 => {
                        let (c, s) = (FRAC_1_SQRT_2 * g(2) + 0.5 * g(3), 1.0 / (1.5 + SQRT_2));
                        [
                            (g(0) + c + FRAC_1_SQRT_2 * g(4)) * s,
                            (g(1) + c + FRAC_1_SQRT_2 * g(5)) * s,
                        ]
                    }
                    n => {
                        let mut lr = [0.0; 2];
                        for i in 0..n {
                            lr[i & 1] += g(i);
                        }
                        let s = 1.0 / (n as f64 * 0.5).sqrt().max(1.0);
                        [lr[0] * s, lr[1] * s]
                    }
                };
                lp = [lp[0] + lp_a * (l - lp[0]), lp[1] + lp_a * (r - lp[1])];
                while phase < 1.0 && out[0].len() < max_out {
                    out[0].push(prev[0] + (lp[0] - prev[0]) * phase);
                    out[1].push(prev[1] + (lp[1] - prev[1]) * phase);
                    phase += step;
                }
                (phase, prev) = (phase - 1.0, lp);
                if out[0].len() >= max_out {
                    trunc = true;
                    break;
                }
            }
        }
        if out[0].len() < (0.4 * f64::from(target_fs)).round() as usize {
            return Err("This file is too short or damaged to play.".into());
        }
        Ok(DecodedSong {
            samples: out,
            truncated: trunc,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ListenSource {
    #[default]
    Music,
    Noise,
    Song {
        name: String,
        path: PathBuf,
    },
}

#[derive(Clone, Debug)]
pub struct PreparedListen {
    pub dry: Arc<[Vec<f32>; 2]>,
    pub wet: Arc<[Vec<f32>; 2]>,
    pub sample_rate: u32,
    pub ceiling_dbfs: f64,
    pub dry_gain: f64,
    pub wet_gain: f64,
    pub truncated: bool,
}

#[must_use]
pub fn export_correction_for_listen(s: &SolvedReview, has_sub: bool) -> (Correction, Option<f64>) {
    let prof = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Convolver)
        .expect("convolver");
    let spk = measured_speaker(&s.freqs, &s.regions);
    let gates = (!has_sub).then(|| {
        s.regions
            .iter()
            .map(|r| high_pass_gate(&s.freqs, r, &s.decisions.limits_for(&r.name)))
            .collect::<Vec<_>>()
    });
    let low = written_low_ends(gates.as_ref(), &s.primary.correction, spk.as_ref());
    let g = flatfield_export::with_output_gain(&s.primary.correction, &prof, &low, spk.as_ref());
    (
        flatfield_export::quantize_correction(&g, &prof.constraints),
        flatfield_export::high_pass_for(&low),
    )
}

#[must_use]
pub fn apply_correction_stereo(
    dry: &[Vec<f64>; 2],
    corr: &Correction,
    hp: Option<f64>,
    fs: u32,
) -> [Vec<f64>; 2] {
    let (rate, n_ch) = (f64::from(fs.max(1)), corr.channels.len());
    std::array::from_fn(|ch| {
        let mut y = dry[ch].clone();
        if n_ch == 0 {
            return y;
        }
        let c = ch.min(n_ch - 1);
        let mut specs = corr.filters_for(c);
        if let Some(f0) = hp {
            specs.extend(flatfield_export::high_pass_specs(f0));
        }
        Cascade::new(
            specs
                .into_iter()
                .filter_map(|s| Biquad::try_new(s, rate).ok())
                .collect(),
        )
        .process(&mut y);
        let g = dbfs_to_linear(corr.preamp_db + corr.channels[c].gain_db);
        y.iter_mut().for_each(|v| *v *= g);
        let d = (corr.channels[c].delay_ms / 1000.0 * rate).round().max(0.0) as usize;
        if d > 0 && d < y.len() {
            y.rotate_right(d);
            y[..d].fill(0.0);
        } else if d >= y.len() {
            y.fill(0.0);
        }
        y
    })
}

pub fn prepare_program(
    mut dry: [Vec<f64>; 2],
    fs: u32,
    corr: &Correction,
    hp: Option<f64>,
    ready: &ReadyToMeasure,
) -> Result<PreparedListen, String> {
    let base = flatfield_audio::safety::playback_dbfs(ready.digital_dbfs(), DEFAULT_CEILING_DBFS);
    if !base.is_finite() {
        return Err("Check the volume on the Level page before listening.".into());
    }
    let margin = if ready.reading().calibrated {
        0.0
    } else {
        UNCALIBRATED_MARGIN_DB
    };
    let hi = ready
        .reading()
        .bands
        .iter()
        .map(|b| b.1)
        .filter(|v| v.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let cap = base
        + if hi.is_finite() {
            (EAR_LIMIT_SPL - margin - hi).min(0.0)
        } else {
            0.0
        };
    dry.iter_mut().flatten().for_each(|v| {
        if !v.is_finite() {
            *v = 0.0;
        }
    });
    let pk = |ch: &[Vec<f64>; 2]| ch.iter().flatten().fold(0.0f64, |m, &x| m.max(x.abs()));
    let raw_pk = pk(&dry);
    if raw_pk > 1.0 {
        dry.iter_mut().flatten().for_each(|v| *v /= raw_pk);
    }
    let wet = apply_correction_stereo(&dry, corr, hp, fs);
    let rate = f64::from(fs);
    let ld =
        lufs::integrated(&[&dry[0], &dry[1]], rate).ok_or("This audio has no audible sound.")?;
    let lw = lufs::integrated(&[&wet[0], &wet[1]], rate)
        .ok_or("The corrected audio has no audible sound.")?;
    let tgt = ld.min(lw);
    let (md, mw) = (tgt - ld, tgt - lw);
    let pk_both = (pk(&dry) * dbfs_to_linear(md)).max(pk(&wet) * dbfs_to_linear(mw));
    let common = 0.0f64.min(cap - linear_to_dbfs(pk_both)).min(cap - tgt);
    let (dry_gain, wet_gain) = (dbfs_to_linear(md + common), dbfs_to_linear(mw + common));
    let fade = (0.005 * rate).round() as usize;
    let pack = |mut buf: [Vec<f64>; 2], g: f64| -> Arc<[Vec<f32>; 2]> {
        buf.iter_mut().flatten().for_each(|v| *v *= g);
        audio::fade_edges(&mut buf, fade);
        let [l, r] = buf;
        let to32 = |v: Vec<f64>| v.into_iter().map(|x| x as f32).collect();
        Arc::new([to32(l), to32(r)])
    };
    Ok(PreparedListen {
        dry: pack(dry, dry_gain),
        wet: pack(wet, wet_gain),
        sample_rate: fs,
        ceiling_dbfs: cap,
        dry_gain,
        wet_gain,
        truncated: false,
    })
}

type CacheKey = (u64, ListenSource, u32, u64, bool);

#[derive(Default)]
enum Mode {
    #[default]
    Idle,
    Preparing(Worker<Result<(CacheKey, PreparedListen), String>>),
    Playing {
        stop: StopHandle,
        ctrl: Arc<ListenControls>,
        total: usize,
        rate: u32,
        done: Worker<Result<(), AudioError>>,
    },
}

#[derive(Default)]
pub struct ListenState {
    source: ListenSource,
    corrected: bool,
    error: Option<String>,
    note: Option<String>,
    mode: Mode,
    cached: Option<(CacheKey, PreparedListen)>,
    pending_pick: Option<Pin<Box<dyn Future<Output = Option<PathBuf>>>>>,
    want_play: bool,
}
impl ListenState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            corrected: true,
            ..Self::default()
        }
    }
    #[must_use]
    pub fn is_playing(&self) -> bool {
        matches!(self.mode, Mode::Playing { .. })
    }
    #[must_use]
    pub fn is_corrected(&self) -> bool {
        self.corrected
    }
    pub fn stop(&mut self) {
        self.want_play = false;
        if matches!(self.mode, Mode::Preparing(_)) {
            self.mode = Mode::Idle;
        }
        self.stop_now();
    }
    pub fn stop_now(&self) {
        if let Mode::Playing { stop, .. } = &self.mode {
            stop.stop();
        }
    }
    pub fn stop_and_wait(&mut self, deadline: Option<std::time::Instant>) {
        self.stop();
        if let Mode::Playing { done, .. } = std::mem::take(&mut self.mode) {
            done.wait(deadline);
        }
    }
    pub fn set_corrected(&mut self, on: bool) {
        self.corrected = on;
        if let Mode::Playing { ctrl, .. } = &self.mode {
            ctrl.corrected.store(on, Ordering::SeqCst);
        }
    }
    pub fn set_source(&mut self, source: ListenSource) {
        if self.source != source {
            let was = self.is_playing();
            self.stop();
            (self.source, self.error, self.note, self.want_play) = (source, None, None, was);
        }
    }
}
