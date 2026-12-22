//! Level-step guidance loop (SPEC §4 step 4).
//!
//! The app never changes system volume. This loop records the room's noise
//! first, then plays ONE continuous broadband signal, a seamless loop of
//! pink noise ([`level_loop`], about 11 s long so no repetition is audible),
//! at one fixed digital level just under the hard output ceiling, on every
//! channel that will be measured, so the person's own volume control is the
//! only variable. The microphone is analysed continuously with overlapping FFT
//! frames ([`FFT_N`] samples, hop [`HOP`]); the bins are summed into the
//! octave bands, smoothed with a short exponential average, and every frame
//! produces a live reading and an [`Instruction`] from [`LevelJudge`]. The
//! loop honours the [`StopHandle`] and returns the last reading, which is the
//! level setting to return to for Verify.
//!
//! The loop, in plain words:
//! 1. Record the room's noise; a dead input or a room too loud to measure ends here.
//! 2. Play the sound [`START_QUIETER_DB`] under the measuring level and look for it in
//!    the microphone by matching what plays; found, its delay is known.
//! 3. Any band at the ear over the limit for [`HOT_FRAMES`] frames ends it, at any time.
//! 4. Each step is read once its sound has arrived: its measured delay, else the longest.
//! 5. Not found yet: stay at the start until an amplifier's latest wake has passed.
//! 6. Heard over the room noise: under the limit, go to the measuring level; over it,
//!    say turn down, after one step down shows the microphone follows the sound.
//! 7. Not heard: rise as far as the room noise proves is safe.
//! 8. Loud but not our sound: the room is too loud. Our sound, but the microphone does
//!    not follow it: it sets its own level. Turn-down unanswered for 10 s: too loud.
//! 9. At the measuring level the judge guides the person until Stop, silence or a limit.
//!
//! Band levels are reported as the *sine-equivalent* level the Measure sweep
//! will deliver: the sweep puts a full-level sine into one band at a time,
//! while pink noise spreads the same peak over all bands (about 19 dB less
//! per band). The measured band power is divided by the loop's own band power
//! (so the speaker/room/mic transfer is what remains) and re-scaled to a sine
//! at the digital peak level. Room noise is subtracted before and added back
//! after that scaling, so the noise floor keeps its true meaning.

use crate::{AudioError, Backend, LoopStreamRequest, RecordRequest, StopHandle, linear_to_dbfs};
use crate::{dbfs_to_linear, safety::DEFAULT_CEILING_DBFS, spl_from_dbfs};
use flatfield_dsp::fft::{irfft, rfft};
pub use flatfield_dsp::level::{
    BandReading, BandStatus, CORE_BAND_HZ, Instruction, LevelAssessment, LevelJudge, LevelTargets,
    MEASURABLE_DB, band_centers, room_too_loud,
};
use num_complex::Complex64;
use std::f64::consts::{PI, SQRT_2};

/// Fixed digital peak level of the test signal: 1 dB under the -10 dBFS
/// ceiling. Measure uses the same peak level, so the sweep plays as loud, at
/// every frequency, as a sine at this peak.
pub const LEVEL_DIGITAL_DBFS: f64 = -11.0;
/// Nominal UMIK sensitivity when no cal file gives one: -18 dBFS RMS at 94 dB SPL.
pub const NOMINAL_SENSITIVITY_DBFS: f64 = -18.0;
/// Analysis FFT length (samples); frames are Hann-windowed, so the signal
/// needs no period of its own.
pub const FFT_N: usize = 8192;
/// Samples between analysis frames (50 % overlap: about 12 updates/s at 48 kHz).
pub const HOP: usize = 4096;
/// Capture ignored at the start of playback (s): the output ramp-up plus
/// output and input latency.
const WARMUP_S: f64 = 0.25;
/// Exponential smoothing per update of the band powers: steady, but a knob
/// turn is mostly visible within three updates.
const SMOOTH: f64 = 0.45;
/// Default laptop level loop. Stereo also checks the octave centered at 31.5 Hz.
const LOOP_BAND_HZ: (f64, f64) = (35.0, 20_000.0);
/// Length of the test loop (samples): 2^19, about 11 s at 48 kHz. A short
/// loop is heard as a rhythm (8192 samples pulsed at about 6 Hz).
pub const LOOP_N: usize = 1 << 19;
/// Hop for the noise-floor analysis (75 % overlap).
const NOISE_HOP: usize = FFT_N / 4;

// How the test sound starts quiet and stops itself (AUDIO-1, AUDIO-14). Every
// reading is corrected to the measuring level, so each quiet step predicts it.
/// The sound starts this far under the measuring level, dB: a room where the
/// measuring level would read 120 dB starts at 75, under the 79 dB limit of an
/// uncalibrated microphone, so even a late amplifier there is never too loud (N2).
pub const START_QUIETER_DB: f64 = 45.0;
/// The step down that checks a loud sound follows the test sound, dB.
pub const RISE_DB: f64 = 10.0;
/// The most one step rises while our sound is not heard over the room noise, dB.
const MAX_RISE_DB: f64 = 20.0;
/// Kept between the loudest an unheard sound could be one step up and the ear limit, dB.
const RISE_MARGIN_DB: f64 = 3.0;
/// Room noise under this is digital silence, RMS dBFS: no microphone and
/// converter gives less (a 24-bit one's own noise is above -125), so it is
/// muted, blocked or not there, and nothing plays.
pub const SILENT_DBFS: f64 = -140.0;
/// A band is heard when its sound is this far over the room noise, dB: the
/// signal left after taking the noise away is then within 1 dB.
pub const HEARD_DB: f64 = 6.0;
/// The longest a sound may take from the computer to the microphone, s: a
/// Bluetooth speaker. Each step waits this long until our sound's own delay is known.
const DELAY_MAX_S: f64 = 0.6;
/// Added to a step's measured delay, s: the output's buffer and the frame it lands in.
const DELAY_MARGIN_S: f64 = 0.1;
/// An amplifier may wake this late after the sound starts, s (2.2-F2).
const WAKE_S: f64 = 2.5;
/// How often the microphone is searched for our own sound until it is found, s.
const SEARCH_S: f64 = 0.2;
/// Our sound is found when its match stands this many times over the match's
/// spread: noise reaches 5.5 at most over a loop's half-million delays.
const FOUND_RATIO: f64 = 7.0;
/// Frames in a row over the ear limit that end the sound: a door slam or a cough
/// lasts at most three (2.2-F4); a real rise ends it within a third of a second.
const HOT_FRAMES: usize = 4;
/// A sound that drops less than this when the test sound drops [`RISE_DB`] is not
/// following the test sound: the microphone sets its own loudness, dB.
const OURS_DROP_DB: f64 = 6.0;
/// Readings at one step before it may rise to the measuring level: the
/// judge's three-reading median has settled.
const DECIDE_UPDATES: usize = 3;
/// Too loud at a quiet step this long, s, without the reading falling 3 dB: the
/// sound ends instead of asking to turn down for two minutes (N7).
const TURN_DOWN_S: f64 = 10.0;
/// Nothing heard for this long at the measuring level ends the sound, s: a
/// knob turned through its quiet end comes back within it.
pub const UNHEARD_S: f64 = 2.0;
/// The sound ends after this long, s, for a person who walked away (AUDIO-14).
pub const MAX_S: f64 = 120.0;
/// Wall-clock time running this far ahead of the audio ends the sound, s: the
/// computer slept or the stream stalled (AUDIO-14).
pub const GAP_S: f64 = 2.0;

/// Why the test sound ended by itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LevelEnd {
    /// A band at the listening spot went over the ear limit.
    TooLoud,
    /// Nothing heard even at the measuring level.
    NotHeard,
    /// It played for [`MAX_S`].
    TimeLimit,
    /// The computer slept or the sound stalled ([`GAP_S`]).
    Paused,
    /// Other sound in the room, not the test sound, read too loud at a quiet step:
    /// the test sound is not in it (2.2-F5, N7).
    RoomLoud,
    /// The microphone sets its own loudness: the test sound stepped down and the
    /// microphone did not (N7).
    MicAdjusts,
}

fn wall_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Inputs for [`run_level`].
#[derive(Clone, Debug)]
pub struct LevelRequest {
    pub output_device: String,
    pub input_device: String,
    /// Every output channel the noise plays on, at the same level (all the
    /// channels that will be measured, so the level is the real listening
    /// level). Empty plays on `output_channel` alone.
    pub output_channels: Vec<usize>,
    pub output_channel: usize,
    pub input_channel: usize,
    pub sample_rate: u32,
    /// Peak digital level of the test signal (clamped to `ceiling_dbfs`).
    pub digital_dbfs: f64,
    pub ceiling_dbfs: f64,
    pub allow_rate_mismatch: bool,
    /// The calibrated loudness of the microphone is relied on, so its system volume
    /// must be at 100 % (see [`crate::PlayRecordRequest::needs_full_mic_volume`]).
    pub needs_full_mic_volume: bool,
    /// Octave-band centres to read (see [`band_centers`]).
    pub bands: Vec<f64>,
    pub targets: LevelTargets,
    /// Mic sensitivity: dBFS RMS at 94 dB SPL.
    pub sensitivity_dbfs_at_94: f64,
    /// Mic calibration deviation per band (dB, subtracted), same order as `bands`.
    pub cal_db: Vec<f64>,
    /// Silence recorded first for the noise floor (s).
    pub noise_s: f64,
    /// Stop after this many live updates (tests, CLI). `None` = until stopped.
    pub max_updates: Option<usize>,
    pub stop: StopHandle,
    /// Loudest any band may be at the listening spot, sine-equivalent dB SPL
    /// (the app's ear limit, less its margin for an uncalibrated mic).
    pub ear_limit_spl: f64,
    /// Wall clock, s (real time across a sleep; tests replace it).
    pub wall_s: fn() -> f64,
}

impl LevelRequest {
    #[must_use]
    pub fn new(output_device: impl Into<String>, input_device: impl Into<String>) -> Self {
        Self {
            output_device: output_device.into(),
            input_device: input_device.into(),
            output_channels: Vec::new(),
            output_channel: 0,
            input_channel: 0,
            sample_rate: 48_000,
            digital_dbfs: LEVEL_DIGITAL_DBFS,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            allow_rate_mismatch: false,
            needs_full_mic_volume: false,
            bands: band_centers(50.0, 20_000.0),
            targets: LevelTargets::nearfield(),
            sensitivity_dbfs_at_94: NOMINAL_SENSITIVITY_DBFS,
            cal_db: Vec::new(),
            noise_s: 0.6,
            max_updates: None,
            stop: StopHandle::new(),
            ear_limit_spl: 79.0,
            wall_s: wall_now,
        }
    }
}

impl LevelRequest {
    /// The request when every number in it is one Level can play by safely; refused
    /// otherwise, since a sensitivity, limit or calibration that is not a number would
    /// read every band as quiet and let the sound rise (C3-F1).
    ///
    /// # Errors
    ///
    /// [`AudioError::Backend`] naming what is wrong.
    pub fn checked(self) -> Result<Self, AudioError> {
        let level = crate::safety::playback_dbfs(self.digital_dbfs, self.ceiling_dbfs);
        let numbers = [
            level,
            self.sensitivity_dbfs_at_94,
            self.ear_limit_spl,
            self.noise_s,
        ];
        let t = &self.targets;
        let ok = numbers.iter().all(|v| v.is_finite())
            && [
                t.target_spl,
                t.max_band_spl,
                t.min_snr_db,
                t.out_of_range_db,
                t.good_enter_db,
                t.good_exit_db,
            ]
            .iter()
            .all(|v| v.is_finite())
            && self.noise_s > 0.0
            && self.bands.iter().all(|f| f.is_finite() && *f > 0.0)
            && self.cal_db.iter().all(|v| v.is_finite());
        if ok {
            Ok(self)
        } else {
            Err(AudioError::Backend(
                "The level check got a number it cannot use. Load the calibration file again."
                    .into(),
            ))
        }
    }
}

/// One live update.
#[derive(Clone, Debug, PartialEq)]
pub struct LevelUpdate {
    pub bands: Vec<f64>,
    /// Room noise per band, dB SPL.
    pub noise_spl: Vec<f64>,
    /// Latest sine-equivalent level per band, dB SPL (`None` until read).
    pub level_spl: Vec<Option<f64>>,
    /// Seconds from the start of the noise recording to the end of the
    /// capture this update was computed from (the sample clock, not wall
    /// time).
    pub t_s: f64,
    /// Decision, once the bands have been read (or immediately for
    /// [`Instruction::RoomTooLoud`] before playing).
    pub assessment: Option<LevelAssessment>,
    /// Digital peak level the readings are for: the measuring level (dBFS).
    pub digital_dbfs: f64,
    /// How far under `digital_dbfs` the sound plays now, dB (0 at the end of
    /// the quiet start); readings are already corrected for it.
    pub quieter_db: f64,
    /// Set on the last update when the sound ended by itself.
    pub ended: Option<LevelEnd>,
}

/// How the loop ended. `last` is the level setting noted for Verify.
#[derive(Clone, Debug, PartialEq)]
pub struct LevelOutcome {
    pub last: LevelUpdate,
    /// Ended by the stop handle.
    pub stopped: bool,
    /// Ended before playing anything because the room is too loud.
    pub room_too_loud: bool,
    /// Raw room-silence recording captured before playback (for session autosave).
    pub noise_capture: crate::Capture,
    /// Output sink volume when Level finished, if reported by the sound server.
    pub output_volume: Option<crate::listen::SinkGain>,
}

/// First and last FFT bin of the octave band around `fc` (inclusive).
fn band_bins(fs: f64, fc: f64, n: usize) -> (usize, usize) {
    let bin = fs / n as f64;
    let lo = ((fc / SQRT_2) / bin).ceil().max(1.0) as usize;
    let hi = ((fc * SQRT_2) / bin).floor().min((n / 2 - 1) as f64) as usize;
    (lo, hi.max(lo))
}

/// The test signal: [`LOOP_N`] samples of band-limited pink noise (power per
/// Hz proportional to 1/f, random but fixed phases), peak-scaled to
/// `digital_dbfs`. It repeats only every ~11 s, which cannot be heard as a
/// rhythm, and the wrap from the last sample to the first is as smooth as
/// any other step, so the loop has no click or gap.
#[must_use]
pub fn level_loop(fs: f64, digital_dbfs: f64) -> Vec<f64> {
    level_loop_for_bands(fs, digital_dbfs, &[])
}

fn level_loop_for_bands(fs: f64, digital_dbfs: f64, bands: &[f64]) -> Vec<f64> {
    // Include the entire bottom octave when requested so that the reading
    // reflects the subwoofer, even with a crossover near the old cutoff.
    let low = if bands.contains(&31.5) {
        31.5 / std::f64::consts::SQRT_2
    } else {
        LOOP_BAND_HZ.0
    };
    let bin = fs / LOOP_N as f64;
    let k_lo = ((low / bin).ceil() as usize).max(1);
    let k_hi = ((LOOP_BAND_HZ.1 / bin).floor() as usize).min(LOOP_N / 2 - 1);
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut spec = vec![Complex64::new(0.0, 0.0); LOOP_N / 2 + 1];
    for (k, slot) in spec.iter_mut().enumerate().take(k_hi + 1).skip(k_lo) {
        let mag = 1.0 / (k as f64).sqrt();
        let phase = 2.0 * PI * next();
        *slot = Complex64::from_polar(mag, phase);
    }
    let mut x = irfft(&spec, LOOP_N);
    let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let g = if peak > 0.0 {
        dbfs_to_linear(crate::safety::playback_dbfs(digital_dbfs, 0.0)) / peak
    } else {
        0.0
    };
    x.iter_mut().for_each(|v| *v *= g);
    x
}

/// Mean-square power per band of the whole loop (exact, unwindowed).
fn loop_band_ms(x: &[f64], fs: f64, bands: &[f64]) -> Vec<f64> {
    let n = x.len();
    let spec = rfft(x, n);
    let n2 = (n * n) as f64;
    bands
        .iter()
        .map(|&fc| {
            let (lo, hi) = band_bins(fs, fc, n);
            2.0 * spec[lo..=hi].iter().map(|c| c.norm_sqr()).sum::<f64>() / n2
        })
        .collect()
}

/// Per-band mean-square of Hann-windowed [`FFT_N`] frames, one FFT per frame.
struct BandAnalyzer {
    bins: Vec<(usize, usize)>,
    win: Vec<f64>,
    w2: f64,
}

impl BandAnalyzer {
    fn new(fs: f64, bands: &[f64]) -> Self {
        let win: Vec<f64> = (0..FFT_N)
            .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / FFT_N as f64).cos())
            .collect();
        let w2 = win.iter().map(|v| v * v).sum();
        Self {
            bins: bands.iter().map(|&fc| band_bins(fs, fc, FFT_N)).collect(),
            win,
            w2,
        }
    }

    /// Mean-square per band of one frame (`FFT_N` samples). A stationary
    /// in-band sine of amplitude `A` reads `A²/2` (Parseval with window power
    /// normalisation).
    fn frame_ms(&self, frame: &[f64]) -> Vec<f64> {
        let buf: Vec<f64> = frame.iter().zip(&self.win).map(|(s, w)| s * w).collect();
        let spec = rfft(&buf, FFT_N);
        self.bins
            .iter()
            .map(|&(lo, hi)| {
                let p: f64 = spec[lo..=hi].iter().map(|c| c.norm_sqr()).sum();
                2.0 * p / (FFT_N as f64 * self.w2)
            })
            .collect()
    }

    /// Steady room noise per band: the median over frames (hop `hop`) of a
    /// silence recording, so a mouse click, a cough or a door during the
    /// recording does not count as the room's noise (a mean let one click
    /// right at the start make a quiet room "too loud"). A floor value if the
    /// recording is shorter than one frame.
    fn noise_ms(&self, x: &[f64], hop: usize) -> Vec<f64> {
        let n = self.bins.len();
        let mut per_band: Vec<Vec<f64>> = vec![Vec::new(); n];
        let mut start = 0;
        while start + FFT_N <= x.len() {
            for (b, m) in per_band
                .iter_mut()
                .zip(self.frame_ms(&x[start..start + FFT_N]))
            {
                b.push(m);
            }
            start += hop;
        }
        per_band
            .into_iter()
            .map(|mut b| {
                if b.is_empty() {
                    return 1e-12;
                }
                b.sort_by(f64::total_cmp);
                b[b.len() / 2].max(1e-14)
            })
            .collect()
    }
}

/// Streams captured samples into overlapping frames, skipping the warm-up.
struct FrameStream {
    buf: Vec<f64>,
    /// Stream index of `buf[0]`.
    start: usize,
    /// Stream index where the next frame starts.
    next: usize,
}

impl FrameStream {
    fn new(warmup: usize) -> Self {
        Self {
            buf: Vec::new(),
            start: 0,
            next: warmup,
        }
    }

    /// Add a chunk; calls `f(frame, end_index)` for every frame now complete.
    fn push(&mut self, chunk: &[f64], mut f: impl FnMut(&[f64], usize)) {
        self.buf.extend_from_slice(chunk);
        while self.next + FFT_N <= self.start + self.buf.len() {
            let from = self.next - self.start;
            f(&self.buf[from..from + FFT_N], self.next + FFT_N);
            self.next += HOP;
        }
        let drop_to = self.next.saturating_sub(self.start).min(self.buf.len());
        self.buf.drain(..drop_to);
        self.start += drop_to;
    }
}

/// Run the guidance loop. `on_update` is called after the noise floor and
/// after every analysis frame; it runs on the caller's (worker) thread.
pub fn run_level(
    backend: &dyn Backend,
    req: LevelRequest,
    on_update: &mut dyn FnMut(&LevelUpdate),
) -> Result<LevelOutcome, AudioError> {
    let req = req.checked()?;
    let digital = crate::safety::playback_dbfs(req.digital_dbfs, req.ceiling_dbfs);
    let fs = f64::from(req.sample_rate);
    let n = req.bands.len();
    let limit = req.ear_limit_spl;
    let cal = |i: usize| req.cal_db.get(i).copied().unwrap_or(0.0);
    let to_spl = |ms: f64, i: usize| {
        spl_from_dbfs(
            linear_to_dbfs(ms.max(0.0).sqrt()),
            req.sensitivity_dbfs_at_94,
        ) - cal(i)
    };

    // 1. Noise floor, before anything plays.
    let mut rec = RecordRequest::seconds(req.noise_s, req.sample_rate);
    rec.input_channel = req.input_channel;
    rec.allow_rate_mismatch = req.allow_rate_mismatch;
    rec.needs_full_mic_volume = req.needs_full_mic_volume;
    rec.stop = req.stop.clone();
    let silence = backend.record(&req.input_device, rec)?;
    // The capture clock runs at the rate the microphone really gives (2.2-F7, N11).
    let in_fs = f64::from(silence.input_sample_rate);
    let analyzer = BandAnalyzer::new(in_fs, &req.bands);
    let noise_ms = analyzer.noise_ms(&silence.samples, NOISE_HOP);
    let noise_spl: Vec<f64> = noise_ms
        .iter()
        .enumerate()
        .map(|(i, &m)| to_spl(m, i))
        .collect();

    let mut update = LevelUpdate {
        bands: req.bands.clone(),
        noise_spl: noise_spl.clone(),
        level_spl: vec![None; n],
        t_s: req.noise_s,
        assessment: None,
        digital_dbfs: digital,
        quieter_db: START_QUIETER_DB,
        ended: None,
    };

    if is_digital_silence(&silence.samples) {
        update.assessment = Some(LevelAssessment {
            instruction: Instruction::NotHeard,
            reading_spl: None,
            bands: Vec::new(),
            usable: false,
        });
        update.ended = Some(LevelEnd::NotHeard);
        on_update(&update);
        return Ok(LevelOutcome {
            last: update,
            stopped: false,
            room_too_loud: false,
            noise_capture: silence,
            output_volume: None,
        });
    }
    let noise_pairs: Vec<(f64, f64)> = req.bands.iter().copied().zip(noise_spl.clone()).collect();
    if room_too_loud(&noise_pairs, &req.targets) {
        update.assessment = Some(LevelAssessment {
            instruction: Instruction::RoomTooLoud,
            reading_spl: None,
            bands: Vec::new(),
            usable: false,
        });
        on_update(&update);
        return Ok(LevelOutcome {
            last: update,
            stopped: false,
            room_too_loud: true,
            noise_capture: silence,
            output_volume: None,
        });
    }
    on_update(&update);
    if n == 0 || req.stop.is_stopped() {
        return Ok(LevelOutcome {
            last: update,
            stopped: req.stop.is_stopped(),
            room_too_loud: false,
            noise_capture: silence,
            output_volume: None,
        });
    }

    // 2. One continuous loop; analyse the capture as it arrives.
    let signal = level_loop_for_bands(fs, digital, &req.bands);
    // Scale from "measured band power with this loop" to "band power of a
    // sine at the digital peak level".
    let sine_ms = dbfs_to_linear(digital - 3.010_299_956_639_812).powi(2);
    let to_sine: Vec<f64> = loop_band_ms(&signal, fs, &req.bands)
        .iter()
        .map(|&p| if p > 1e-20 { sine_ms / p } else { 0.0 })
        .collect();
    // The loudest any band can be at the ear while no band is heard over the room
    // noise; one step up adds the step. So an unheard sound rises this far (dB).
    let unheard_spl = (0..n)
        .map(|i| to_spl(noise_ms[i] * 10f64.powf(HEARD_DB / 10.0) * to_sine[i], i))
        .fold(f64::NEG_INFINITY, f64::max);
    let rise = (limit - RISE_MARGIN_DB - unheard_spl).min(MAX_RISE_DB);
    // Our own sound is looked for only when the microphone runs at the loop's rate.
    let mut finder = (in_fs == fs).then(|| Finder::new(&signal));

    let mut judge = LevelJudge::new(req.targets);
    let mut smooth: Option<Vec<f64>> = None;
    let mut frames = FrameStream::new((WARMUP_S * in_fs) as usize);
    let mut updates = 0usize;
    let mut stream_req = LoopStreamRequest::new(signal, req.sample_rate);
    stream_req.output_channel = req.output_channel;
    stream_req.output_channels = req.output_channels.clone();
    stream_req.input_channel = req.input_channel;
    stream_req.ceiling_dbfs = req.ceiling_dbfs;
    stream_req.allow_rate_mismatch = req.allow_rate_mismatch;
    stream_req.needs_full_mic_volume = req.needs_full_mic_volume;
    stream_req.stop = req.stop.clone();
    stream_req.set_quieter_db(START_QUIETER_DB);
    let level = stream_req.clone();

    // The person's Stop ends the stream even when no input arrives; the loop's own
    // end stops it too, and `update.ended` tells the two apart.
    let stop = req.stop.clone();
    let secs = |s: f64| (s * in_fs) as usize;
    // A late amplifier and its delay have been heard by this capture index.
    let woken = secs(WAKE_S + DELAY_MAX_S + SEARCH_S + FFT_N as f64 / in_fs);
    let mut quiet = Step::new(START_QUIETER_DB, 0, 0, None);
    let mut ahead_min = f64::INFINITY;
    let mut captured = 0usize;
    // Frames in a row over the ear limit.
    let mut hot = 0usize;
    // Capture index minus loop index of our own sound, once found.
    let mut lag: Option<usize> = None;
    // A loud step down followed the test sound: the loud sound is ours.
    let mut proven = false;
    // Too loud at a quiet step since (capture index, loudest then).
    let mut loud_since: Option<(usize, f64)> = None;
    let ended = |update: &mut LevelUpdate, why: LevelEnd, stop: &StopHandle| {
        if update.ended.is_none() {
            update.ended = Some(why);
            stop.stop();
        }
    };
    backend.play_loop(
        &req.output_device,
        &req.input_device,
        stream_req,
        &mut |chunk| {
            let at = captured;
            captured += chunk.len();
            if stop.is_stopped() {
                return;
            }
            let ahead = (req.wall_s)() - captured as f64 / in_fs;
            ahead_min = ahead_min.min(ahead);
            if ahead - ahead_min > GAP_S {
                ended(&mut update, LevelEnd::Paused, &stop);
                on_update(&update);
                return;
            }
            if let Some(f) = finder.as_mut().filter(|_| lag.is_none()) {
                lag = f.feed(at, chunk, secs(SEARCH_S));
                if lag.is_some() {
                    // Found now: the step is read afresh from here, all of it our sound.
                    quiet = Step::new(quiet.db, captured, 0, quiet.check);
                    smooth = None;
                    judge = LevelJudge::new(req.targets);
                }
            }
            let now = captured;
            frames.push(chunk, |frame, end| {
                if stop.is_stopped() {
                    return;
                }
                update.t_s = req.noise_s + end as f64 / in_fs;
                if end as f64 / in_fs > MAX_S {
                    ended(&mut update, LevelEnd::TimeLimit, &stop);
                    on_update(&update);
                    return;
                }
                let ms = analyzer.frame_ms(frame);
                // This frame's loudest band at the ear now, unsmoothed, whatever the
                // step: acted on at any time, also while a step settles (N2).
                let at_ear = (0..n)
                    .map(|i| to_spl((ms[i] - noise_ms[i]).max(0.0) * to_sine[i], i))
                    .fold(f64::NEG_INFINITY, f64::max);
                hot = if at_ear > limit { hot + 1 } else { 0 };
                if hot >= HOT_FRAMES {
                    ended(&mut update, LevelEnd::TooLoud, &stop);
                    on_update(&update);
                    return;
                }
                if end - FFT_N < quiet.from + quiet.settle {
                    // Still the last step's sound in this frame.
                    on_update(&update);
                    return;
                }
                let g2 = dbfs_to_linear(-quiet.db).powi(2);
                let sm = match &mut smooth {
                    Some(sm) => {
                        for (s, m) in sm.iter_mut().zip(&ms) {
                            *s += SMOOTH * (m - *s);
                        }
                        sm
                    }
                    none => none.insert(ms),
                };
                for i in 0..n {
                    let sig = (sm[i] - noise_ms[i]).max(0.0) / g2;
                    update.level_spl[i] = Some(to_spl(sig * to_sine[i] + noise_ms[i], i));
                }
                let readings: Vec<BandReading> = (0..n)
                    .map(|k| BandReading {
                        center_hz: req.bands[k],
                        level_spl: update.level_spl[k].unwrap_or(f64::NEG_INFINITY),
                        noise_spl: noise_spl[k],
                    })
                    .collect();
                let a = judge.assess(&readings);
                let snr = (0..n)
                    .map(|i| 10.0 * ((sm[i] - noise_ms[i]).max(1e-30) / noise_ms[i]).log10())
                    .fold(f64::NEG_INFINITY, f64::max);
                let loudest = a
                    .bands
                    .iter()
                    .filter_map(|b| b.signal_spl)
                    .fold(f64::NEG_INFINITY, f64::max);
                quiet.seen += 1;
                quiet.below = if snr < HEARD_DB { quiet.below + 1 } else { 0 };
                let waking = end < woken;
                // Our sound is in the microphone: found, or past any wake when it cannot
                // be looked for (another rate).
                let found = lag.is_some() || (finder.is_none() && !waking);
                let heard = found && snr >= HEARD_DB;
                let too_loud = snr >= HEARD_DB && loudest > limit;
                let decided = quiet.seen >= DECIDE_UPDATES;
                // The turn-down clock restarts when the reading falls, and stops once
                // a reading is under the limit.
                loud_since = match loud_since {
                    _ if quiet.db == 0.0 || (heard && loudest <= limit) => None,
                    Some((_, best)) if too_loud && loudest < best - 3.0 => Some((end, loudest)),
                    None if too_loud => Some((end, loudest)),
                    keep => keep,
                };
                let next = if quiet.db == 0.0 {
                    // Unheard from the step's first reading: from the step's start.
                    let start = if quiet.seen == 1 { quiet.from } else { end };
                    let from = *quiet.unheard_from.get_or_insert(start);
                    let measurable = found && snr >= MEASURABLE_DB;
                    if !measurable && (end - from) as f64 / in_fs >= UNHEARD_S {
                        ended(&mut update, LevelEnd::NotHeard, &stop);
                    } else if measurable {
                        quiet.unheard_from = None;
                    }
                    None
                } else if too_loud && !found {
                    // Loud, and not our sound once any amplifier is awake (2.2-F5, N7).
                    if !waking {
                        ended(&mut update, LevelEnd::RoomLoud, &stop);
                    }
                    None
                } else if too_loud {
                    // Ours and too loud to rise: one step down shows the loud sound
                    // follows the test sound, or that the microphone sets its own level.
                    let mut next = None;
                    match quiet.check {
                        _ if !decided => {}
                        Some(was) if loudest - quiet.db > was - OURS_DROP_DB => {
                            ended(&mut update, LevelEnd::MicAdjusts, &stop);
                        }
                        Some(_) => proven = true,
                        None if !proven => next = Some(quiet.db + RISE_DB),
                        None => {}
                    }
                    // Asked to turn down this long without it getting quieter: it ends.
                    if loud_since.is_some_and(|(t, _)| end - t >= secs(TURN_DOWN_S)) {
                        ended(&mut update, LevelEnd::TooLoud, &stop);
                    }
                    next
                } else if heard {
                    // Heard and under the limit: straight to the measuring level.
                    (decided && loudest.is_finite()).then_some(0.0)
                } else if (found || !waking) && quiet.below >= DECIDE_UPDATES {
                    // Unheard for three readings: one step up is no louder than the noise
                    // bound allows.
                    if rise < 1.0 {
                        ended(&mut update, LevelEnd::NotHeard, &stop);
                        None
                    } else {
                        Some((quiet.db - rise).max(0.0))
                    }
                } else {
                    // Not found while an amplifier may still wake: stay at the start.
                    None
                };
                update.assessment =
                    (quiet.db == 0.0 || (too_loud && found) || update.ended.is_some()).then_some(a);
                update.quieter_db = quiet.db;
                on_update(&update);
                if let Some(db) = next {
                    let delay = arrives_after(lag, level.played(), now, in_fs);
                    let check = (too_loud && db > quiet.db).then_some(loudest - quiet.db);
                    quiet = Step::new(db, now, delay, check);
                    level.set_quieter_db(db);
                    smooth = None;
                    judge = LevelJudge::new(req.targets);
                }
                updates += 1;
                if req.max_updates.is_some_and(|m| updates >= m) {
                    stop.stop();
                }
            });
        },
    )?;
    Ok(LevelOutcome {
        stopped: stop.is_stopped() && update.ended.is_none(),
        last: update,
        room_too_loud: false,
        noise_capture: silence,
        output_volume: backend.output_volume(&req.output_device),
    })
}

/// Capture samples from `now` until a step set now is heard: from where the loop
/// plays now and where our sound was found, else the longest delay there is.
fn arrives_after(lag: Option<usize>, played: u64, now: usize, in_fs: f64) -> usize {
    let secs = |s: f64| (s * in_fs) as usize;
    match lag {
        Some(l) if played > 0 => {
            let d = (played as i64 + l as i64 - now as i64).rem_euclid(LOOP_N as i64);
            (d as usize + secs(DELAY_MARGIN_S)).min(secs(1.0))
        }
        _ => secs(DELAY_MAX_S + DELAY_MARGIN_S),
    }
}

/// Finds our own sound in the microphone: the capture folded onto the loop's
/// length and matched against the loop's phases at every delay. The match is
/// white, so a speaker with no bass is found as surely as one with; room sound,
/// speech or a tone match no delay in particular.
struct Finder {
    fold: Vec<f64>,
    /// Capture held since the last search.
    since: usize,
    phases: Vec<Complex64>,
    forward: std::sync::Arc<dyn realfft::RealToComplex<f64>>,
    inverse: std::sync::Arc<dyn realfft::ComplexToReal<f64>>,
}

impl Finder {
    fn new(signal: &[f64]) -> Self {
        let mut planner = realfft::RealFftPlanner::<f64>::new();
        let phases = rfft(signal, LOOP_N)
            .iter()
            .map(|c| {
                let m = c.norm();
                if m > 1e-12 {
                    c.conj() / m
                } else {
                    Complex64::new(0.0, 0.0)
                }
            })
            .collect();
        Self {
            fold: vec![0.0; LOOP_N],
            since: 0,
            phases,
            forward: planner.plan_fft_forward(LOOP_N),
            inverse: planner.plan_fft_inverse(LOOP_N),
        }
    }

    /// Add capture that starts at capture index `at`; search every `every` samples.
    fn feed(&mut self, at: usize, chunk: &[f64], every: usize) -> Option<usize> {
        for (k, &s) in chunk.iter().enumerate() {
            self.fold[(at + k) % LOOP_N] += s;
        }
        self.since += chunk.len();
        (self.since >= every).then(|| {
            self.since = 0;
            self.find()
        })?
    }

    /// Capture index minus loop index of our sound, when its match stands clear.
    fn find(&self) -> Option<usize> {
        let mut x = self.fold.clone();
        let mut spec = self.forward.make_output_vec();
        self.forward.process(&mut x, &mut spec).ok()?;
        for (c, p) in spec.iter_mut().zip(&self.phases) {
            *c *= p;
        }
        self.inverse.process(&mut spec, &mut x).ok()?;
        let rms = (x.iter().map(|v| v * v).sum::<f64>() / LOOP_N as f64).sqrt();
        let (lag, peak) =
            x.iter().enumerate().fold(
                (0, 0.0f64),
                |m, (i, v)| {
                    if v.abs() > m.1 { (i, v.abs()) } else { m }
                },
            );
        (rms > 0.0 && peak > FOUND_RATIO * rms).then_some(lag)
    }
}

/// Every sample the same, or quieter than any real converter ([`SILENT_DBFS`]).
fn is_digital_silence(x: &[f64]) -> bool {
    let Some(&first) = x.first() else {
        return true;
    };
    let ms = x.iter().map(|v| (v - first) * (v - first)).sum::<f64>() / x.len() as f64;
    ms.sqrt() < dbfs_to_linear(SILENT_DBFS)
}

/// One step of the quiet start: `db` under the measuring level from capture
/// index `from`, read once `settle` more samples have passed.
struct Step {
    db: f64,
    from: usize,
    settle: usize,
    seen: usize,
    /// Readings in a row not heard over the room noise.
    below: usize,
    unheard_from: Option<usize>,
    /// Stepped down to check the loud sound follows the test sound: its level at
    /// the ear one step louder, dB.
    check: Option<f64>,
}

impl Step {
    fn new(db: f64, from: usize, settle: usize, check: Option<f64>) -> Self {
        Self {
            db,
            from,
            settle,
            seen: 0,
            below: 0,
            unheard_from: None,
            check,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeBackend;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A request for a simulated room: its audio runs ahead of real time, so no wall
    /// clock (a busy test machine must not read as a pause; one test sets its own).
    fn sim_req(o: &str, i: &str) -> LevelRequest {
        let mut r = LevelRequest::new(o, i);
        r.wall_s = || 0.0;
        r
    }

    /// Deterministic white noise at linear RMS `rms`.
    fn white(len: usize, rms: f64) -> Vec<f64> {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                ((s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * rms * 3f64.sqrt()
            })
            .collect()
    }

    fn knob_backend(gain: Arc<AtomicU64>, plays: Arc<AtomicUsize>, noise_rms: f64) -> FakeBackend {
        let mut be = FakeBackend::with_closure(move |played| {
            plays.fetch_add(1, Ordering::SeqCst);
            let g = f64::from_bits(gain.load(Ordering::SeqCst));
            let mut out = vec![0.0; played.len() + 240]; // 5 ms latency
            for (k, &s) in played.iter().enumerate() {
                out[k + 240] = s * g;
            }
            out
        });
        be.ambient = white(48_000, noise_rms);
        be.loop_speedup = 0.0;
        be
    }

    /// A room where the measuring level reads `room_db`, heard `delay_s` late and only
    /// from `wake_s` after the sound starts: the loudest it played at the ear, dB, how
    /// long over `limit`, s, and how Level ended (with the steps it took).
    fn late_room(room_db: f64, delay_s: f64, wake_s: f64, limit: f64) -> (f64, f64, LevelOutcome) {
        let mut reached = None;
        let r = late_room_at(room_db, delay_s, wake_s, limit, &mut reached);
        (r.0, r.1, r.2)
    }

    fn late_room_at(
        room_db: f64,
        delay_s: f64,
        wake_s: f64,
        limit: f64,
        reached: &mut Option<f64>,
    ) -> (f64, f64, LevelOutcome) {
        let g = 10f64.powf((room_db - 98.0) / 20.0);
        let lp = level_loop(48_000.0, LEVEL_DIGITAL_DBFS);
        let loop_rms = (lp.iter().map(|v| v * v).sum::<f64>() / lp.len() as f64).sqrt();
        let (delay, wake) = ((delay_s * 48e3) as usize, (wake_s * 48e3) as usize);
        let at = Arc::new(Mutex::new((0usize, f64::NEG_INFINITY, 0usize)));
        let seen = Arc::clone(&at);
        let mut be = FakeBackend::with_closure(move |played| {
            let mut st = seen.lock().unwrap();
            let start = st.0;
            st.0 += played.len();
            let mut out = vec![0.0; played.len() + delay];
            for (k, &x) in played.iter().enumerate().filter(|(k, _)| start + k >= wake) {
                out[k + delay] = x * g;
            }
            let woke: Vec<f64> = played
                .iter()
                .skip(wake.saturating_sub(start))
                .copied()
                .collect();
            if !woke.is_empty() {
                let rms = (woke.iter().map(|v| v * v).sum::<f64>() / woke.len() as f64).sqrt();
                let spl = 98.0 + 20.0 * (g * rms / loop_rms).log10();
                st.1 = st.1.max(spl);
                st.2 += if spl > limit { woke.len() } else { 0 };
            }
            out
        });
        be.ambient = white(48_000, 1e-4);
        be.loop_speedup = 0.0;
        let mut req = sim_req("o", "i");
        req.ear_limit_spl = limit;
        req.max_updates = Some(150);
        let out = run_level(&be, req, &mut |u| {
            if u.quieter_db == 0.0 && reached.is_none() {
                *reached = Some(u.t_s);
            }
        })
        .unwrap();
        let st = *at.lock().unwrap();
        (st.1, st.2 as f64 / 48e3, out)
    }

    /// 2.2-F1, F2, N2: a Bluetooth speaker heard up to 0.6 s late, an amplifier that
    /// wakes up to 2.5 s after the sound starts, or both, in rooms from 86 to 120 dB:
    /// never over the ear limit for more than half a second (a 120 dB room with a
    /// 0.9 s wake played 90 dB for 1.6 s).
    #[test]
    fn a_late_speaker_or_amplifier_never_plays_over_the_ear_limit() {
        let mut worst = (0.0, String::new());
        for room in [86.0, 92.0, 100.0, 110.0, 115.0, 120.0] {
            for limit in [79.0, 85.0] {
                for wake in [0.0, 0.9, 1.5, 2.0, 2.5] {
                    for delay in [0.005, 0.3, 0.6] {
                        let (peak, over, out) = late_room(room, delay, wake, limit);
                        let case = format!(
                            "{room} dB, limit {limit}, wake {wake}, delay {delay}: \
                             {peak:.1} dB for {over:.2} s, {:?}",
                            out.last.ended
                        );
                        assert!(over <= 0.5, "{case}");
                        if over >= worst.0 {
                            worst = (over, case);
                        }
                    }
                }
            }
        }
        eprintln!("LEVEL-SIM longest over the limit: {}", worst.1);
    }

    /// A normal room still reaches the measuring level quickly: 3.15 s (2.3 s before
    /// the late speaker rules).
    #[test]
    fn a_normal_room_settles_within_a_second_of_before() {
        let mut reached = None;
        late_room_at(70.0, 0.005, 0.0, 85.0, &mut reached);
        eprintln!("normal room at the measuring level after {reached:?} s");
        assert!(reached.is_some_and(|t| t <= 2.3 + 1.0), "{reached:?}");
    }

    /// C3-F1: a sensitivity, limit, calibration or timing that is not a number is
    /// refused before anything plays, in a room where the measuring level reads 120 dB.
    #[test]
    fn a_request_with_a_number_that_is_not_one_plays_nothing() {
        let plays = Arc::new(AtomicUsize::new(0));
        let gain = Arc::new(AtomicU64::new(10f64.powf(22.0 / 20.0).to_bits()));
        let be = knob_backend(gain, Arc::clone(&plays), 1e-4);
        let cases: [fn(&mut LevelRequest); 10] = [
            |r| r.targets.max_band_spl = f64::NAN,
            |r| r.targets.target_spl = f64::INFINITY,
            |r| r.sensitivity_dbfs_at_94 = f64::NAN,
            |r| r.sensitivity_dbfs_at_94 = f64::INFINITY,
            |r| r.ear_limit_spl = f64::INFINITY,
            |r| r.ear_limit_spl = f64::NAN,
            |r| r.cal_db = vec![f64::NAN; r.bands.len()],
            |r| r.cal_db = vec![f64::INFINITY; r.bands.len()],
            |r| r.bands[0] = f64::NAN,
            |r| r.noise_s = f64::NAN,
        ];
        for (i, bad) in cases.iter().enumerate() {
            let mut req = sim_req("o", "i");
            req.ear_limit_spl = 85.0;
            req.max_updates = Some(30);
            bad(&mut req);
            let r = run_level(&be, req, &mut |u| assert!(u.quieter_db > 0.0, "case {i}"));
            assert!(r.is_err(), "case {i}: {r:?}");
        }
        assert_eq!(plays.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn loop_is_pink_peak_limited_and_continuous_at_the_wrap() {
        let fs = 48_000.0;
        let x = level_loop(fs, -11.0);
        assert_eq!(x.len(), LOOP_N);
        let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((linear_to_dbfs(peak) + 11.0).abs() < 0.01);
        // The step across the wrap (last -> first) is no bigger than the
        // largest step inside the loop: no click at the seam.
        let interior = x
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f64::max);
        let seam = (x[0] - x[LOOP_N - 1]).abs();
        assert!(seam <= interior, "seam {seam} > interior {interior}");
        let ms = loop_band_ms(&x, fs, &band_centers(50.0, 20_000.0));
        // Pink: equal power per octave band (within 1.5 dB; edge bins differ).
        let db: Vec<f64> = ms.iter().map(|m| 10.0 * m.log10()).collect();
        let (lo, hi) = db
            .iter()
            .fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(*v), h.max(*v)));
        assert!(hi - lo < 3.0, "octave bands spread {lo}..{hi}: {db:?}");
    }

    #[test]
    fn stereo_level_checks_the_sub_octave_at_the_same_peak() {
        let fs = 48_000.0;
        let bands = band_centers(20.0, 20_000.0);
        let signal = level_loop_for_bands(fs, -15.0, &bands);
        let peak = signal.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((linear_to_dbfs(peak) + 15.0).abs() < 0.01);
        let powers = loop_band_ms(&signal, fs, &bands);
        assert!((10.0 * (powers[0] / powers[1]).log10()).abs() < 0.1);
        assert_eq!(
            level_loop_for_bands(fs, -15.0, &bands[1..]),
            level_loop(fs, -15.0)
        );
    }

    /// The old 8192-sample loop repeated every 170 ms and was heard as a
    /// pulsing. Circular autocorrelation of the loop (it repeats seamlessly):
    /// nothing at any lag between 100 ms and 2 s, and no repeat shorter than
    /// 5 s at all.
    #[test]
    fn loop_has_no_repetition_under_two_seconds() {
        let fs = 48_000.0;
        let x = level_loop(fs, -11.0);
        assert!(x.len() as f64 / fs >= 5.0);
        let spec = rfft(&x, x.len());
        let power: Vec<Complex64> = spec
            .iter()
            .map(|c| Complex64::new(c.norm_sqr(), 0.0))
            .collect();
        let ac = irfft(&power, x.len());
        let r0 = ac[0];
        let from = (0.1 * fs) as usize;
        let to = (2.0 * fs) as usize;
        let worst = ac[from..to]
            .iter()
            .fold(0.0f64, |m, v| m.max((v / r0).abs()));
        assert!(worst < 0.15, "autocorrelation {worst} at a lag of 0.1..2 s");
        // The old loop, for contrast, repeats exactly.
        let old: Vec<f64> = x[..FFT_N].to_vec();
        let both: Vec<f64> = old.iter().chain(&old).copied().collect();
        let n = both.len();
        let sp = rfft(&both, n);
        let pw: Vec<Complex64> = sp
            .iter()
            .map(|c| Complex64::new(c.norm_sqr(), 0.0))
            .collect();
        let a = irfft(&pw, n);
        assert!(a[FFT_N] / a[0] > 0.4, "the check can see a repeat");
    }

    /// The person turns their knob mid-run (the fake's gain changes): the
    /// instruction goes TurnUp -> Good.
    #[test]
    fn fake_knob_turn_goes_turn_up_then_good() {
        let gain = Arc::new(AtomicU64::new(0.01f64.to_bits())); // ~58 dB SPL per band
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(Arc::clone(&gain), Arc::clone(&plays), 1e-4);
        let mut req = sim_req("o", "i");
        req.max_updates = Some(400);
        let stop = req.stop.clone();
        let mut seen: Vec<Instruction> = Vec::new();
        let out = run_level(&be, req, &mut |u| {
            if let Some(a) = &u.assessment {
                let first = seen.is_empty();
                seen.push(a.instruction.clone());
                if first {
                    // 98 + 20·log10(g) dB SPL per band; 70 dB needs g ≈ 0.04.
                    gain.store(0.04f64.to_bits(), Ordering::SeqCst);
                }
                if a.instruction == Instruction::Good {
                    stop.stop();
                }
            }
        })
        .unwrap();
        assert!(
            matches!(seen.first(), Some(Instruction::TurnUp { by_db }) if (*by_db - 12.0).abs() < 1.5),
            "{:?}",
            seen.first()
        );
        assert_eq!(seen.last(), Some(&Instruction::Good));
        assert!(out.stopped);
        let reading = out.last.assessment.unwrap().reading_spl.unwrap();
        assert!((reading - 70.0).abs() < 1.5, "{reading}");
        assert_eq!(out.last.digital_dbfs, LEVEL_DIGITAL_DBFS);
    }

    /// Timing on the sample clock: first reading within 1.5 s of the start of
    /// the noise recording, at least 8 readings per second, none more than
    /// 125 ms apart.
    #[test]
    fn readings_start_fast_and_arrive_at_least_eight_per_second() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(gain, plays, 1e-4);
        let mut req = sim_req("o", "i");
        req.max_updates = Some(60);
        let mut times: Vec<f64> = Vec::new();
        run_level(&be, req, &mut |u| {
            if u.level_spl.iter().all(Option::is_some) {
                times.push(u.t_s);
            }
        })
        .unwrap();
        assert!(times.len() >= 60, "{}", times.len());
        assert!(times[0] <= 1.5, "first reading at {} s", times[0]);
        let span = times.last().unwrap() - times[0];
        let rate = (times.len() - 1) as f64 / span;
        assert!(rate >= 8.0, "{rate} readings/s");
        let worst = times.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
        assert!(worst <= 0.125, "largest gap {worst} s");
    }

    /// The noise plays on every requested channel, at the same level.
    #[test]
    fn noise_plays_on_every_measured_channel_at_equal_level() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let be = knob_backend(gain, Arc::new(AtomicUsize::new(0)), 1e-4);
        let mut req = sim_req("o", "i");
        req.output_channels = vec![0, 1];
        // Past the quiet start, at the measuring level.
        req.max_updates = Some(40);
        run_level(&be, req, &mut |_| {}).unwrap();
        let peaks = be.loop_peaks.lock().unwrap().clone();
        let chans: Vec<usize> = peaks.iter().map(|p| p.0).collect();
        assert_eq!(chans, vec![0, 1]);
        assert!(peaks[0].1 > 0.1, "{peaks:?}");
        assert_eq!(peaks[0].1, peaks[1].1, "levels differ: {peaks:?}");
    }

    #[test]
    fn loud_room_stops_before_playing_anything() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        // White noise at -40 dBFS RMS: ~62 dB SPL broadband, ~50+ per octave.
        let be = knob_backend(gain, Arc::clone(&plays), 0.01);
        let mut req = sim_req("o", "i");
        req.max_updates = Some(5);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        assert!(out.room_too_loud);
        assert_eq!(plays.load(Ordering::SeqCst), 0);
        assert_eq!(
            out.last.assessment.unwrap().instruction,
            Instruction::RoomTooLoud
        );
    }

    /// A mouse click (a short loud burst) at the start of the noise
    /// recording does not make a quiet room "too loud".
    #[test]
    fn click_at_start_of_noise_recording_is_ignored() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        let mut be = knob_backend(gain, plays, 1e-4);
        for (i, s) in be.ambient.iter_mut().take(2_400).enumerate() {
            *s += 0.3 * (i as f64 * 0.37).sin() * (-(i as f64) / 600.0).exp();
        }
        let mut req = sim_req("o", "i");
        req.max_updates = Some(1);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        assert!(!out.room_too_loud, "{:?}", out.last.noise_spl);
    }

    #[test]
    fn stop_handle_ends_loop() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(gain, plays, 1e-4);
        let req = sim_req("o", "i");
        let stop = req.stop.clone();
        let mut count = 0;
        let out = run_level(&be, req, &mut |u| {
            if u.level_spl[0].is_some() {
                count += 1;
                if count == 3 {
                    stop.stop();
                }
            }
        })
        .unwrap();
        assert!(out.stopped);
        assert_eq!(count, 3, "no updates after stop");
    }

    /// Per-band logic survives the new signal: a speaker with no bass (first
    /// difference: -40 dB at 63 Hz, rising with frequency) has its low bands
    /// out of range, the loudest band is marked, and the loudest band is
    /// what the judge protects.
    #[test]
    fn weak_bass_is_out_of_range_and_loudest_band_is_marked() {
        let prev = Mutex::new(0.0f64);
        let mut be = FakeBackend::with_closure(move |played| {
            let mut p = prev.lock().unwrap();
            let out: Vec<f64> = played
                .iter()
                .map(|&s| {
                    let y = (s - *p) * 0.05;
                    *p = s;
                    y
                })
                .collect();
            out
        });
        be.ambient = white(48_000, 1e-4);
        be.loop_speedup = 0.0;
        let mut req = sim_req("o", "i");
        req.max_updates = Some(24);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        let a = out.last.assessment.unwrap();
        assert!(
            !a.bands[0].in_range,
            "63 Hz should be out of range: {:?}",
            a.bands[0]
        );
        assert!(a.bands.iter().filter(|b| b.loudest).count() == 1);
        assert!(a.bands.iter().skip(5).all(|b| b.in_range));
    }

    /// What one simulated Level run did: the loudest sound at the ear and how long
    /// it was over the ear limit (from what was really played), how it ended.
    #[derive(Debug)]
    struct Sim {
        loudest_spl: f64,
        over_s: f64,
        out: LevelOutcome,
        /// Sample-clock time of the first settled reading at the measuring level, s.
        settled_s: Option<f64>,
        /// An update while the sound played asked for more volume with nothing
        /// heard (no band over the room noise, so no reading).
        turn_up_on_silence: bool,
    }

    /// A room where the measuring level reads `room_db` per band (sine-equivalent),
    /// with the person's knob moved by `knob(update) -> Some(dB change)`.
    fn simulate(
        room_db: f64,
        mic: f64,
        ear_limit: f64,
        ambient: f64,
        mut knob: impl FnMut(&LevelUpdate) -> Option<f64>,
        tweak: impl FnOnce(&mut LevelRequest),
    ) -> Sim {
        // 98 + 20·log10(g) dB SPL per band at the measuring level (nominal mic).
        let g = if room_db.is_finite() {
            10f64.powf((room_db - 98.0) / 20.0)
        } else {
            0.0
        };
        let gain = Arc::new(AtomicU64::new(g.to_bits()));
        let heard = Arc::new(Mutex::new((f64::NEG_INFINITY, 0usize)));
        let (gn, hn) = (Arc::clone(&gain), Arc::clone(&heard));
        let lp = level_loop(48_000.0, LEVEL_DIGITAL_DBFS);
        let loop_rms = (lp.iter().map(|v| v * v).sum::<f64>() / lp.len() as f64).sqrt();
        let mut be = FakeBackend::with_closure(move |played| {
            let g = f64::from_bits(gn.load(Ordering::SeqCst));
            let rms = (played.iter().map(|v| v * v).sum::<f64>() / played.len() as f64).sqrt();
            // At the ear: the room's level, moved by the knob and the played level.
            let at_ear = 98.0 + 20.0 * g.log10() + 20.0 * (rms / loop_rms).log10();
            if let Ok(mut h) = hn.lock() {
                h.0 = h.0.max(at_ear);
                if at_ear > ear_limit {
                    h.1 += played.len();
                }
            }
            let mut out = vec![0.0; played.len() + 240];
            for (k, &s) in played.iter().enumerate() {
                out[k + 240] = s * g * mic;
            }
            out
        });
        be.ambient = white(48_000, ambient);
        be.loop_speedup = 0.0;
        let mut req = sim_req("o", "i");
        req.ear_limit_spl = ear_limit;
        tweak(&mut req);
        let stop = req.stop.clone();
        let mut settled_s = None;
        let mut turn_up_on_silence = false;
        let out = run_level(&be, req, &mut |u| {
            if let Some(a) = &u.assessment {
                turn_up_on_silence |= u.ended.is_none()
                    && a.reading_spl.is_none()
                    && matches!(a.instruction, Instruction::TurnUp { .. });
                if settled_s.is_none()
                    && u.quieter_db == 0.0
                    && (a.instruction.is_settled() || a.usable)
                {
                    settled_s = Some(u.t_s);
                }
            }
            if let Some(db) = knob(u) {
                let g = f64::from_bits(gain.load(Ordering::SeqCst)) * 10f64.powf(db / 20.0);
                gain.store(g.to_bits(), Ordering::SeqCst);
            }
            if u.t_s > 400.0 {
                stop.stop();
            }
        })
        .unwrap();
        let h = *heard.lock().unwrap();
        Sim {
            loudest_spl: h.0,
            over_s: h.1 as f64 / 48_000.0,
            out,
            settled_s,
            turn_up_on_silence,
        }
    }

    fn never(_: &LevelUpdate) -> Option<f64> {
        None
    }

    fn ended(s: &Sim) -> Option<LevelEnd> {
        s.out.last.ended
    }

    /// Check 1 (AUDIO-1/3): rooms where the measuring level would read 100, 110 and
    /// 120 dB: the sound starts 40 dB down, never rises, says turn it down, and ends by
    /// itself; nothing stays over the ear limit for a second.
    #[test]
    fn loud_rooms_start_quiet_never_rise_and_end() {
        for (limit, name) in [(85.0, "calibrated"), (79.0, "uncalibrated")] {
            for room in [100.0, 110.0, 120.0] {
                let s = simulate(room, 1.0, limit, 1e-4, never, |_| {});
                eprintln!(
                    "LEVEL-SIM {name} room {room}: loudest {:.1} dB, over the limit {:.2} s, ended {:?} at {:.1} s",
                    s.loudest_spl,
                    s.over_s,
                    ended(&s),
                    s.out.last.t_s
                );
                assert!(s.over_s < 1.0, "{name} {room}: {s:?}");
                // Block-by-block level of noise: within 3 dB of its mean.
                assert!(s.loudest_spl <= room - START_QUIETER_DB + 3.0, "{s:?}");
                assert!(ended(&s).is_some(), "{name} {room} kept playing");
                assert!(s.out.last.quieter_db > 0.0, "rose to the measuring level");
                assert!(s.settled_s.is_none());
            }
        }
    }

    /// Check 2 (AUDIO-1): a silent or muted mic (zeros) and a wrong input (its own
    /// faint hiss, no speaker): ends by itself within seconds, never asks for more.
    #[test]
    fn silence_ends_by_itself_without_asking_for_more() {
        for (ambient, name) in [(0.0, "muted"), (1e-5, "wrong input")] {
            let s = simulate(f64::NEG_INFINITY, 1.0, 85.0, ambient, never, |_| {});
            eprintln!(
                "LEVEL-SIM {name}: ended {:?} at {:.1} s",
                ended(&s),
                s.out.last.t_s
            );
            assert_eq!(ended(&s), Some(LevelEnd::NotHeard), "{name}");
            // Nothing rises over the start until a 2.5 s wake and a 0.6 s Bluetooth delay
            // have passed (N2: rising to -30 before that played 90 dB in a 120 dB room).
            assert!(s.out.last.t_s < 9.0, "{name}: {}", s.out.last.t_s);
            assert!(
                !s.turn_up_on_silence,
                "{name} asked for more volume on silence"
            );
        }
    }

    /// A mic that hears none of the speaker, in rooms where the measuring level reads
    /// 100, 110 and 120 dB: digital silence plays nothing at all; a wrong input (its
    /// own hiss) rises blind, and how long that stays over the limit is reported.
    #[test]
    fn deaf_mic_in_loud_rooms() {
        for room in [100.0, 110.0, 120.0] {
            for (ambient, name) in [(0.0, "silent mic"), (1e-5, "wrong input")] {
                let s = simulate(room, 0.0, 85.0, ambient, never, |_| {});
                eprintln!(
                    "LEVEL-SIM {name} room {room}: loudest {:.1} dB, over the limit {:.2} s, ended {:?} at {:.1} s",
                    s.loudest_spl,
                    s.over_s,
                    ended(&s),
                    s.out.last.t_s
                );
                assert_eq!(ended(&s), Some(LevelEnd::NotHeard), "{name} {room}");
                assert!(!s.turn_up_on_silence);
                if ambient == 0.0 {
                    assert_eq!(s.loudest_spl, f64::NEG_INFINITY, "a silent mic played");
                }
            }
        }
    }

    #[test]
    fn digital_silence_is_every_sample_equal_or_under_any_converter() {
        assert!(is_digital_silence(&[0.0; 4800]));
        assert!(is_digital_silence(&[0.25; 4800]), "a stuck DC value");
        assert!(is_digital_silence(&white(4800, 1e-8)));
        assert!(
            !is_digital_silence(&white(4800, 1e-6)),
            "a real quiet input"
        );
    }

    /// Check 3: a just-usable quiet speaker and a normal one both reach a reading that
    /// opens Next at the measuring level.
    #[test]
    fn quiet_and_normal_speakers_settle() {
        for (room, name) in [(60.0, "quiet"), (70.0, "normal")] {
            let s = simulate(room, 1.0, 85.0, 1e-4, never, |r| r.max_updates = Some(80));
            let a = s.out.last.assessment.clone().unwrap();
            eprintln!(
                "LEVEL-SIM {name} speaker: settled at {:?} s, {:?}, loudest {:.1}",
                s.settled_s, a.instruction, s.loudest_spl
            );
            assert!(a.usable, "{name}: {a:?}");
            assert!(s.settled_s.is_some(), "{name} never opened Next");
            assert_eq!(s.out.last.quieter_db, 0.0);
            assert!(!s.turn_up_on_silence);
            assert!(s.over_s == 0.0);
        }
    }

    /// Check 4 (AUDIO-14): a person who walked away: the sound ends at the time limit.
    /// The computer sleeps: the wall clock jumps ahead of the audio, and it ends.
    #[test]
    fn walked_away_and_sleep_end_the_sound() {
        let s = simulate(70.0, 1.0, 85.0, 1e-4, never, |_| {});
        assert_eq!(ended(&s), Some(LevelEnd::TimeLimit));
        assert!(
            (s.out.last.t_s - req_noise() - MAX_S).abs() < 0.5,
            "{}",
            s.out.last.t_s
        );
        static WALL: AtomicU64 = AtomicU64::new(0);
        fn wall() -> f64 {
            // 1 ms of wall time per chunk; jumps 30 s after the 100th chunk.
            let n = WALL.fetch_add(1, Ordering::SeqCst);
            n as f64 * 0.001 + if n > 100 { 30.0 } else { 0.0 }
        }
        let s = simulate(70.0, 1.0, 85.0, 1e-4, never, |r| r.wall_s = wall);
        assert_eq!(ended(&s), Some(LevelEnd::Paused), "{:?}", s.out.last.t_s);
    }

    /// A 70 dB room (ear limit 79) where, `t` s into the sound, the speaker's gain
    /// is `at(t).0` times and `at(t).1` is added at the mic.
    fn changing_room(at: impl Fn(f64) -> (f64, f64) + Send + Sync + 'static) -> LevelOutcome {
        let g = 10f64.powf((70.0 - 98.0) / 20.0);
        let pos = AtomicUsize::new(0);
        let mut be = FakeBackend::with_closure(move |played| {
            let start = pos.fetch_add(played.len(), Ordering::SeqCst);
            let mut out = vec![0.0; played.len() + 240];
            for (k, &x) in played.iter().enumerate() {
                let (gain, extra) = at((start + k) as f64 / 48e3);
                out[k + 240] += x * g * gain + extra;
            }
            out
        });
        be.ambient = white(48_000, 1e-4);
        be.loop_speedup = 0.0;
        let mut req = sim_req("o", "i");
        req.ear_limit_spl = 79.0;
        req.max_updates = Some(120);
        run_level(&be, req, &mut |_| {}).unwrap()
    }

    /// A 1 kHz tone at `spl` dB SPL (nominal mic) at time `t`.
    fn tone(spl: f64, t: f64) -> f64 {
        dbfs_to_linear(spl - 94.0 + NOMINAL_SENSITIVITY_DBFS) * SQRT_2 * (2.0 * PI * 1e3 * t).sin()
    }

    /// 2.2-F4: one 60 ms door slam (88 dB) does not end Level; the test sound turned
    /// up 20 dB at the same moment does, within half a second.
    #[test]
    fn a_door_slam_does_not_end_level_and_a_real_rise_does() {
        let slam = changing_room(|t| {
            (
                1.0,
                if (4.0..4.06).contains(&t) {
                    tone(88.0, t)
                } else {
                    0.0
                },
            )
        });
        assert_eq!(slam.last.ended, None, "{}", slam.last.t_s);
        assert_eq!(slam.last.quieter_db, 0.0);
        let up = changing_room(|t| (if t >= 4.0 { 10.0 } else { 1.0 }, 0.0));
        assert_eq!(up.last.ended, Some(LevelEnd::TooLoud));
        // t_s counts the noise floor (0.6 s) before the sound.
        assert!(up.last.t_s - req_noise() < 4.5, "{}", up.last.t_s);
    }

    /// 2.2-F5: speech in the room (48 dB) with the speakers off reads 88 dB at the
    /// quiet start; it does not get quieter with the test sound, so Level says the
    /// room is too loud within seconds instead of "turn it down" for two minutes.
    #[test]
    fn other_sound_at_a_quiet_step_is_the_room() {
        let speech = changing_room(|t| (0.0, tone(48.0, t)));
        assert_eq!(speech.last.ended, Some(LevelEnd::RoomLoud));
        assert!(speech.last.t_s < 6.0, "{}", speech.last.t_s);
        // A really loud speaker (110 dB) is the test sound: it keeps saying turn down.
        let loud = changing_room(|_| (10f64.powf(40.0 / 20.0), 0.0));
        assert_ne!(loud.last.ended, Some(LevelEnd::RoomLoud));
        assert!(loud.last.quieter_db > 0.0);
    }

    /// N7: speech with a pause and the speakers off, and microphones that set their
    /// own level (AGC capped at 12, 18 and 24 dB, and one that holds its output
    /// level), in a 70 dB room: each ends within 15 s with the message that fits,
    /// never two minutes of "turn it down".
    #[test]
    fn room_sound_and_a_microphone_that_sets_its_level_end_within_15_s() {
        let pos = AtomicUsize::new(0);
        let mut speech = FakeBackend::with_closure(move |played| {
            let p = pos.fetch_add(played.len(), Ordering::SeqCst);
            (0..played.len())
                .map(|k| {
                    let t = (p + k) as f64 / 48e3;
                    let on = !(1.2..2.2).contains(&t);
                    if on {
                        9e-4 * (2.0 * PI * 500.0 * t).sin()
                    } else {
                        0.0
                    }
                })
                .collect()
        });
        speech.ambient = white(48_000, 1e-4);
        speech.loop_speedup = 0.0;
        let mut req = sim_req("o", "i");
        req.ear_limit_spl = 79.0;
        let out = run_level(&speech, req, &mut |_| {}).unwrap();
        eprintln!(
            "LEVEL-SIM speech: {:?} at {:.1} s",
            out.last.ended, out.last.t_s
        );
        assert_eq!(out.last.ended, Some(LevelEnd::RoomLoud));
        assert!(out.last.t_s < 15.0, "{}", out.last.t_s);
        for (target, cap_db) in [(0.015, 12.0), (0.015, 18.0), (0.015, 24.0), (0.002, 60.0)] {
            let g = 10f64.powf((70.0 - 98.0) / 20.0);
            let cap = 10f64.powf(cap_db / 20.0);
            let mut agc = FakeBackend::with_closure(move |played| {
                let rms =
                    (played.iter().map(|v| v * v).sum::<f64>() / played.len() as f64).sqrt() * g;
                let gain = if rms > 1e-9 {
                    (target / rms).clamp(1.0, cap)
                } else {
                    cap
                };
                played.iter().map(|&s| s * g * gain).collect()
            });
            agc.ambient = white(48_000, 1e-4);
            agc.loop_speedup = 0.0;
            let mut req = sim_req("o", "i");
            req.ear_limit_spl = 79.0;
            let out = run_level(&agc, req, &mut |_| {}).unwrap();
            let end = out.last.ended;
            eprintln!(
                "LEVEL-SIM AGC {cap_db} dB: {end:?} at {:.1} s",
                out.last.t_s
            );
            assert!(out.last.t_s < 15.0, "{cap_db}: {end:?} {}", out.last.t_s);
            let want = if cap_db > 30.0 {
                LevelEnd::MicAdjusts
            } else {
                LevelEnd::TooLoud
            };
            assert_eq!(end, Some(want), "{cap_db}");
        }
    }

    /// 2.2-F7: a microphone at 44.1 kHz for a 48 kHz request, its audio arriving in
    /// real time, is not a pause.
    #[test]
    fn a_44_1_khz_stream_is_not_a_pause() {
        static CHUNKS: AtomicU64 = AtomicU64::new(0);
        fn wall() -> f64 {
            CHUNKS.fetch_add(1, Ordering::SeqCst) as f64 * 2048.0 / 44_100.0
        }
        let mut be = FakeBackend::delay_gain(240, 0.01).with_rates(44_100, 44_100);
        be.ambient = white(48_000, 1e-4);
        be.loop_speedup = 0.0;
        let mut req = sim_req("o", "i");
        req.allow_rate_mismatch = true;
        req.wall_s = wall;
        req.max_updates = Some(400);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        assert_ne!(out.last.ended, Some(LevelEnd::Paused), "{}", out.last.t_s);
    }

    /// Input stalls (no audio arrives) while the sound plays: Stop still ends it.
    #[test]
    fn stop_ends_the_sound_even_when_no_input_arrives() {
        struct Stalled(FakeBackend);
        impl Backend for Stalled {
            fn devices(&self) -> crate::Result<Vec<crate::DeviceInfo>> {
                self.0.devices()
            }
            fn play_record(
                &self,
                o: &str,
                i: &str,
                req: crate::PlayRecordRequest,
            ) -> crate::Result<crate::Capture> {
                self.0.play_record(o, i, req)
            }
            fn record(&self, i: &str, req: RecordRequest) -> crate::Result<crate::Capture> {
                self.0.record(i, req)
            }
            fn play_loop(
                &self,
                _: &str,
                _: &str,
                req: LoopStreamRequest,
                _: &mut dyn FnMut(&[f64]),
            ) -> crate::Result<()> {
                while !req.stop.is_stopped() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Ok(())
            }
        }
        let mut be = FakeBackend::delay_gain(0, 0.1);
        be.ambient = white(48_000, 1e-4);
        let req = sim_req("o", "i");
        let stop = req.stop.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(run_level(&Stalled(be), req, &mut |_| {}).map(|o| o.stopped));
        });
        std::thread::sleep(std::time::Duration::from_millis(200));
        stop.stop();
        let out = rx.recv_timeout(std::time::Duration::from_secs(10));
        assert!(matches!(out, Ok(Ok(true))), "{out:?}");
    }

    fn req_noise() -> f64 {
        sim_req("o", "i").noise_s
    }

    /// The amplifier turned up 20 dB while the sound plays at the measuring level:
    /// the sound ends within a second of going over the limit.
    #[test]
    fn knob_up_past_the_limit_ends_within_a_second() {
        for jump in [12.0, 20.0] {
            let mut done = false;
            let s = simulate(
                76.0,
                1.0,
                85.0,
                1e-4,
                |u| {
                    (u.quieter_db == 0.0 && u.t_s > 3.0 && !std::mem::replace(&mut done, true))
                        .then_some(jump)
                },
                |_| {},
            );
            eprintln!(
                "LEVEL-SIM knob +{jump} at the measuring level: loudest {:.1}, over {:.2} s, ended {:?}",
                s.loudest_spl,
                s.over_s,
                ended(&s)
            );
            assert_eq!(ended(&s), Some(LevelEnd::TooLoud));
            assert!(s.over_s < 1.0, "{s:?}");
        }
    }
}
