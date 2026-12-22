//! Listening to the corrected sound on Review, matched in ITU-R BS.1770 loudness
//! and capped to the level checked on Level.

mod panel;
pub mod song;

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

/// Sound source played by the Listen panel on Review.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ListenSource {
    /// Built-in synthesized musical passage.
    #[default]
    Music,
    /// Built-in shaped pink noise.
    Noise,
    /// User-chosen WAV, FLAC, or MP3 file.
    Song {
        /// File name displayed on the source chip.
        name: String,
        /// Full path to the chosen audio file.
        path: PathBuf,
    },
}

/// Loudness-matched dry and corrected stereo buffers ready for playback.
#[derive(Clone, Debug)]
pub struct PreparedListen {
    /// Uncorrected stereo audio (attenuated only if louder than `wet` or above safe cap).
    pub dry: Arc<[Vec<f32>; 2]>,
    /// Corrected stereo audio (attenuated only if louder than `dry` or above safe cap).
    pub wet: Arc<[Vec<f32>; 2]>,
    /// Device sample rate these buffers were prepared for.
    pub sample_rate: u32,
    /// Hard digital peak ceiling matching the checked Level.
    pub ceiling_dbfs: f64,
    /// Linear gain applied to the dry path (never above 1.0).
    pub dry_gain: f64,
    /// Linear gain applied to the corrected path (never above 1.0).
    pub wet_gain: f64,
    /// Whether the source song was longer than one minute and truncated.
    pub truncated: bool,
}

/// Exact correction and optional high-pass that Export writes for `solved`
/// (PipeWire/Convolver profile).
#[must_use]
pub fn export_correction_for_listen(
    solved: &SolvedReview,
    has_subwoofer: bool,
) -> (Correction, Option<f64>) {
    let profile = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|profile| profile.format == FormatId::Convolver)
        .expect("convolver profile");
    let speaker = measured_speaker(&solved.freqs, &solved.regions);
    let gates = (!has_subwoofer).then(|| {
        solved
            .regions
            .iter()
            .map(|region| {
                high_pass_gate(
                    &solved.freqs,
                    region,
                    &solved.decisions.limits_for(&region.name),
                )
            })
            .collect::<Vec<_>>()
    });
    let low_ends = written_low_ends(gates.as_ref(), &solved.primary.correction, speaker.as_ref());
    let gained = flatfield_export::with_output_gain(
        &solved.primary.correction,
        &profile,
        &low_ends,
        speaker.as_ref(),
    );
    (
        flatfield_export::quantize_correction(&gained, &profile.constraints),
        flatfield_export::high_pass_for(&low_ends),
    )
}

/// Filter stereo `dry` through `correction` and optional `high_pass_hz` at `sample_rate`,
/// reusing `flatfield_dsp::biquad::Cascade` identically to Export.
#[must_use]
pub fn apply_correction_stereo(
    dry: &[Vec<f64>; 2],
    correction: &Correction,
    high_pass_hz: Option<f64>,
    sample_rate: u32,
) -> [Vec<f64>; 2] {
    let rate = f64::from(sample_rate.max(1));
    let channel_count = correction.channels.len();
    std::array::from_fn(|channel| {
        let mut filtered = dry[channel].clone();
        if channel_count == 0 {
            return filtered;
        }
        let corr_idx = channel.min(channel_count - 1);
        let mut specs = correction.filters_for(corr_idx);
        if let Some(cutoff) = high_pass_hz {
            specs.extend(flatfield_export::high_pass_specs(cutoff));
        }
        let biquads = specs
            .into_iter()
            .filter_map(|spec| Biquad::try_new(spec, rate).ok())
            .collect();
        Cascade::new(biquads).process(&mut filtered);
        let gain = dbfs_to_linear(correction.preamp_db + correction.channels[corr_idx].gain_db);
        for sample in &mut filtered {
            *sample *= gain;
        }
        let delay_frames = (correction.channels[corr_idx].delay_ms / 1000.0 * rate)
            .round()
            .max(0.0) as usize;
        if delay_frames > 0 && delay_frames < filtered.len() {
            filtered.rotate_right(delay_frames);
            filtered[..delay_frames].fill(0.0);
        } else if delay_frames >= filtered.len() {
            filtered.fill(0.0);
        }
        filtered
    })
}

/// Match ITU-R BS.1770 loudness (turning only the louder side down) and cap both peak
/// and integrated loudness to the checked Level proof `ready`.
pub fn prepare_program(
    mut dry: [Vec<f64>; 2],
    sample_rate: u32,
    correction: &Correction,
    high_pass_hz: Option<f64>,
    ready: &ReadyToMeasure,
) -> Result<PreparedListen, String> {
    let base_cap =
        flatfield_audio::safety::playback_dbfs(ready.digital_dbfs(), DEFAULT_CEILING_DBFS);
    if !base_cap.is_finite() {
        return Err("Check the volume on the Level page before listening.".into());
    }
    let margin = if ready.reading().calibrated {
        0.0
    } else {
        UNCALIBRATED_MARGIN_DB
    };
    let loudest_spl = ready
        .reading()
        .bands
        .iter()
        .map(|band| band.1)
        .filter(|spl| spl.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    let cap_dbfs = base_cap
        + if loudest_spl.is_finite() {
            (EAR_LIMIT_SPL - margin - loudest_spl).min(0.0)
        } else {
            0.0
        };
    for sample in dry.iter_mut().flatten() {
        if !sample.is_finite() {
            *sample = 0.0;
        }
    }
    let peak_of = |stereo: &[Vec<f64>; 2]| {
        stereo
            .iter()
            .flatten()
            .fold(0.0f64, |acc, &sample| acc.max(sample.abs()))
    };
    let raw_peak = peak_of(&dry);
    if raw_peak > 1.0 {
        for sample in dry.iter_mut().flatten() {
            *sample /= raw_peak;
        }
    }
    let wet = apply_correction_stereo(&dry, correction, high_pass_hz, sample_rate);
    let rate = f64::from(sample_rate);
    let dry_lufs =
        lufs::integrated(&[&dry[0], &dry[1]], rate).ok_or("This audio has no audible sound.")?;
    let wet_lufs = lufs::integrated(&[&wet[0], &wet[1]], rate)
        .ok_or("The corrected audio has no audible sound.")?;
    let matched_lufs = dry_lufs.min(wet_lufs);
    let match_dry_db = matched_lufs - dry_lufs;
    let match_wet_db = matched_lufs - wet_lufs;
    let matched_peak = (peak_of(&dry) * dbfs_to_linear(match_dry_db))
        .max(peak_of(&wet) * dbfs_to_linear(match_wet_db));
    let common_db = 0.0f64
        .min(cap_dbfs - linear_to_dbfs(matched_peak))
        .min(cap_dbfs - matched_lufs);
    let dry_gain = dbfs_to_linear(match_dry_db + common_db);
    let wet_gain = dbfs_to_linear(match_wet_db + common_db);
    let edge_fade = (0.005 * rate).round() as usize;
    let pack = |mut stereo: [Vec<f64>; 2], gain: f64| -> Arc<[Vec<f32>; 2]> {
        for sample in stereo.iter_mut().flatten() {
            *sample *= gain;
        }
        song::fade_edges(&mut stereo, edge_fade);
        let [left, right] = stereo;
        Arc::new([
            left.into_iter().map(|sample| sample as f32).collect(),
            right.into_iter().map(|sample| sample as f32).collect(),
        ])
    };
    Ok(PreparedListen {
        dry: pack(dry, dry_gain),
        wet: pack(wet, wet_gain),
        sample_rate,
        ceiling_dbfs: cap_dbfs,
        dry_gain,
        wet_gain,
        truncated: false,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CacheKey {
    generation: u64,
    source: ListenSource,
    sample_rate: u32,
    digital_dbfs_bits: u64,
    has_subwoofer: bool,
}

#[derive(Default)]
enum Mode {
    #[default]
    Idle,
    Preparing(Worker<Result<(CacheKey, PreparedListen), String>>),
    Playing {
        stop: StopHandle,
        controls: Arc<ListenControls>,
        total_frames: usize,
        sample_rate: u32,
        done: Worker<Result<(), AudioError>>,
    },
}

/// Playback, preparation, and file-picker state for the Review Listen panel.
#[derive(Default)]
pub struct ListenState {
    source: ListenSource,
    corrected: bool,
    pub(crate) error: Option<String>,
    note: Option<String>,
    mode: Mode,
    pub(crate) cached: Option<(CacheKey, PreparedListen)>,
    pending_pick: Option<Pin<Box<dyn Future<Output = Option<PathBuf>>>>>,
    want_play: bool,
}

impl ListenState {
    /// Create a fresh Listen state defaulting to "With correction" selected.
    #[must_use]
    pub fn new() -> Self {
        Self {
            corrected: true,
            ..Self::default()
        }
    }

    /// Whether Listen audio is currently playing.
    #[must_use]
    pub fn is_playing(&self) -> bool {
        matches!(self.mode, Mode::Playing { .. })
    }

    /// Whether the "With correction" path is selected.
    #[must_use]
    pub fn is_corrected(&self) -> bool {
        self.corrected
    }

    /// Plain-language status note shown on the panel (e.g. one-minute truncation notice).
    #[must_use]
    pub fn note(&self) -> Option<&str> {
        self.note.as_deref()
    }

    /// Stop playback and cancel any background audio preparation.
    pub fn stop(&mut self) {
        self.want_play = false;
        if matches!(self.mode, Mode::Preparing(_)) {
            self.mode = Mode::Idle;
        }
        self.stop_now();
    }

    /// Signal the active audio thread to stop immediately.
    pub fn stop_now(&self) {
        if let Mode::Playing { stop, .. } = &self.mode {
            stop.stop();
        }
    }

    /// Stop playback and wait up to `deadline` for the audio thread to exit cleanly.
    pub fn stop_and_wait(&mut self, deadline: Option<std::time::Instant>) {
        self.stop();
        if let Mode::Playing { done, .. } = std::mem::take(&mut self.mode) {
            done.wait(deadline);
        }
    }

    /// Switch between uncorrected (`false`) and corrected (`true`) sound.
    pub fn set_corrected(&mut self, corrected: bool) {
        self.corrected = corrected;
        if let Mode::Playing { controls, .. } = &self.mode {
            controls.corrected.store(corrected, Ordering::SeqCst);
        }
    }

    /// Choose the sound source; restarts automatically if already playing.
    pub fn set_source(&mut self, source: ListenSource) {
        if self.source != source {
            let was_playing = self.is_playing();
            self.stop();
            self.source = source;
            self.error = None;
            self.note = None;
            self.want_play = was_playing;
        }
    }
}
