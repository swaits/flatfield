//! The whole measurement at one listening spot (SPEC §4 step 5, §5.1): an optional
//! start-delay countdown, then each channel in turn with `repeats` sweeps (re-taking a
//! sweep spoiled by noise, up to a cap), then one sweep with every channel playing at
//! once. All sweeps of one target play back to back in a single stream
//! ([`crate::measure::play_takes`]), so the gap between sweeps is only the
//! decay tail and timing chirps the analysis needs — not a stream reopened
//! per sweep. Live [`SpotEvent`]s go to a channel the caller drains (never
//! blocks; the audio callbacks are not involved).

use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use flatfield_dsp::repeats::{self, CombineConfig, Combined, TakeReport, Verdict};
use flatfield_dsp::sweep::SweepParams;
use flatfield_dsp::timing::{RefParams, StimulusPlan, TimingError};

use crate::backend::CaptureProgress;
use crate::measure::{
    MeasureError, MeasureRequest, MeasureResult, SweepFilter, analyze_batch, batch_tail_samples,
    play_takes,
};
use crate::{
    AudioError, Backend, PlayRecordRequest, dbfs_to_linear, linear_to_dbfs, measure_meters,
};

/// Default sweeps per channel per spot (SPEC §5.1, decision 12).
pub const DEFAULT_REPEATS: usize = 3;
/// Default cap on extra sweeps per channel to replace spoiled ones.
pub const DEFAULT_MAX_RETAKES: usize = 3;

/// One output channel to measure.
#[derive(Clone, Debug)]
pub struct SpotChannel {
    /// Zero-based output channel.
    pub index: usize,
    /// Plain name shown to the person ("Left", "Right").
    pub label: String,
}

/// A short sound played after the countdown to set the sweeps' level from what the mic
/// really hears, for a mic whose distance to the speaker is not known well enough to
/// guess it (the close-mic step). It is the start chirp and a short sweep of the same
/// range, played at `base.level_dbfs`; the sweeps then play at the level that puts their
/// mic peak on `target_peak_dbfs`, within the two limits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelCheck {
    pub target_peak_dbfs: f64,
    /// The sweeps never play louder than this (nor above `base.ceiling_dbfs`).
    pub max_level_dbfs: f64,
    pub min_level_dbfs: f64,
}

/// Length of the level check's sweep, samples (0.68 s at 48 kHz).
pub const LEVEL_CHECK_SWEEP_LEN: usize = 1 << 15;
/// Silence between the level check's chirp and its sweep, seconds.
const LEVEL_CHECK_GAP_S: f64 = 0.1;
/// A level check that clips the mic is played again this much quieter, dB, at most twice.
const LEVEL_CHECK_BACK_OFF_DB: f64 = 10.0;

/// Called with (target label, played output channels, take number, take result).
pub type OnTake = dyn Fn(&str, &[usize], usize, &MeasureResult) + Send + Sync;
/// Called with (target label, per-take verdict reports).
pub type OnVerdicts = dyn Fn(&str, &[TakeReport]) + Send + Sync;

/// Optional hook called inside [`measure_spot`] immediately as each take is recorded
/// (`on_take`) and each time verdicts for a target's takes are updated (`on_verdicts`).
/// Used for crash-safe incremental autosave during a spot run.
#[derive(Clone)]
pub struct TakeObserver {
    pub on_take: Arc<OnTake>,
    pub on_verdicts: Arc<OnVerdicts>,
}

impl std::fmt::Debug for TakeObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TakeObserver")
    }
}

/// Inputs for [`measure_spot`].
#[derive(Clone, Debug)]
pub struct SpotRequest {
    /// Devices, level, ceiling, preset and stop handle; its channel fields are set
    /// per sweep.
    pub base: MeasureRequest,
    pub channels: Vec<SpotChannel>,
    /// Sweeps per channel (3 gives a per-frequency median; 2 a coherent mean).
    pub repeats: usize,
    /// Extra sweeps allowed per channel to replace spoiled ones.
    pub max_retakes: usize,
    /// Add the all-channels-together sweep (ignored with one channel).
    pub together: bool,
    /// Countdown before the first sound, seconds.
    pub start_delay_s: f64,
    /// Short soft beeps when 3, 2 and 1 seconds of the countdown are left.
    pub countdown_beeps: bool,
    /// Optional observer notified as each take and verdict exists (for autosave).
    pub observer: Option<TakeObserver>,
    /// Refine (SPEC §4 step 6b): each channel's sweep played through its correction,
    /// one per entry of `channels`. `None` (the default) plays plain sweeps. The
    /// together sweep plays one stimulus on every channel, so it runs only when every
    /// channel's correction is the same.
    pub sweep_filters: Option<Vec<SweepFilter>>,
    /// Set the sweeps' level from a short check first ([`LevelCheck`]); `None` (the
    /// default) plays them at `base.level_dbfs`.
    pub level_check: Option<LevelCheck>,
    /// Hand back a sweep the microphone clipped (its `clipping` set) instead of
    /// [`MeasureError::Clipped`], so the caller can judge it first.
    pub keep_clipped: bool,
}

impl SpotRequest {
    #[must_use]
    pub fn new(base: MeasureRequest, channels: Vec<SpotChannel>) -> Self {
        Self {
            base,
            channels,
            repeats: DEFAULT_REPEATS,
            max_retakes: DEFAULT_MAX_RETAKES,
            together: true,
            start_delay_s: 0.0,
            countdown_beeps: true,
            observer: None,
            sweep_filters: None,
            level_check: None,
            keep_clipped: false,
        }
    }

    fn has_together(&self) -> bool {
        self.together && self.channels.len() > 1 && self.together_filter().is_some()
    }

    /// The correction for channel `i` (`None` for plain sweeps).
    fn filter_for(&self, i: usize) -> Option<SweepFilter> {
        self.sweep_filters.as_ref().and_then(|f| f.get(i).cloned())
    }

    /// The together sweep's correction: `Some(None)` for plain sweeps, `Some(f)` when
    /// every channel shares `f`, `None` when they differ (no together sweep).
    fn together_filter(&self) -> Option<Option<SweepFilter>> {
        match &self.sweep_filters {
            None => Some(None),
            Some(f) => {
                let first = f.first()?;
                f.iter().all(|x| x == first).then(|| Some(first.clone()))
            }
        }
    }
}

/// What is happening right now.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// Sent first: sweeps planned (channels × repeats, plus the together sweep) and the
    /// estimated time for the whole spot.
    Plan {
        sweeps: usize,
        total_s: f64,
    },
    StartDelay {
        remaining_s: f64,
    },
    /// The timing chirp before or after a sweep (and the silence around it).
    TimingChirp,
    Sweep {
        freq_hz: f64,
        /// 0..1 through this sweep.
        progress: f64,
        elapsed_s: f64,
        remaining_s: f64,
    },
    Analyzing,
    /// Verdicts for every sweep of the current channel so far.
    Verdicts(Vec<TakeReport>),
    /// Another sweep is being added for the current channel; `reason` is plain words.
    Retake {
        reason: String,
    },
    Done,
}

/// One live progress event.
#[derive(Clone, Debug, PartialEq)]
pub struct SpotEvent {
    /// Channel label, or "All together".
    pub target: String,
    /// 1-based sweep number for this target, and how many are planned for it.
    pub repeat: usize,
    pub of: usize,
    pub phase: Phase,
    /// Peak input level of the latest captured block, dBFS.
    pub input_peak_dbfs: Option<f64>,
    /// 0..1 for the whole spot.
    pub overall: f64,
    /// Estimated seconds left for the whole spot.
    pub total_remaining_s: f64,
}

/// One channel's (or the together sweep's) result.
#[derive(Clone, Debug)]
pub struct TargetResult {
    pub label: String,
    pub combined: Combined,
    /// Every sweep, kept or not, with its raw capture (for session autosave).
    pub takes: Vec<MeasureResult>,
}

/// Everything measured at the spot.
#[derive(Clone, Debug)]
pub struct SpotResult {
    pub channels: Vec<TargetResult>,
    pub together: Option<TargetResult>,
}

/// Label used for the all-channels-together sweep.
pub const TOGETHER_LABEL: &str = "All together";

/// Shared bookkeeping for progress and time estimates.
struct Clock {
    take_s: f64,
    planned: usize,
    done: usize,
    delay_left_s: f64,
}

impl Clock {
    fn remaining(&self, in_take_s: f64) -> f64 {
        self.delay_left_s
            + (self.planned.saturating_sub(self.done) as f64 * self.take_s - in_take_s).max(0.0)
    }
    fn overall(&self, in_take_s: f64) -> f64 {
        let total = self.planned as f64 * self.take_s;
        if total <= 0.0 {
            return 1.0;
        }
        ((self.done as f64 * self.take_s + in_take_s) / total).clamp(0.0, 1.0)
    }
}

/// Latency the capture tail covers on a spot's first stream, before any sweep has
/// measured it, seconds: well above the 0.62–0.66 s measured through PipeWire on a
/// laptop. A longer latency loses only that stream's last sweep, which is taken again
/// with a tail fitted to what the other sweeps measured (or the whole search window).
pub const FIRST_TAIL_LATENCY_S: f64 = 0.9;

/// Once a sweep has measured the latency, later streams' tails cover it plus this
/// (seconds; the capture tail adds its own 0.1 s): streams of one device pair moved
/// by 0.04 s on that laptop.
pub const TAIL_LATENCY_MARGIN_S: f64 = 0.15;

/// Length of a countdown beep.
const BEEP_S: f64 = 0.12;
/// Beeps are this far below the sweep level.
const BEEP_BELOW_SWEEP_DB: f64 = 6.0;

/// A short soft 1 kHz beep (raised-cosine envelope) on the first speaker, never
/// louder than the sweep and under the same hard ceiling.
fn beep_request(base: &MeasureRequest) -> PlayRecordRequest {
    let fs = f64::from(base.sample_rate);
    let amp = crate::dbfs_to_linear(
        crate::safety::playback_dbfs(base.level_dbfs, base.ceiling_dbfs) - BEEP_BELOW_SWEEP_DB,
    );
    let n = (BEEP_S * fs) as usize;
    let stimulus: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / fs;
            let env = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos());
            amp * env * (2.0 * std::f64::consts::PI * 1000.0 * t).sin()
        })
        .collect();
    let mut r = PlayRecordRequest::new(stimulus, base.sample_rate);
    r.output_channel = base.output_channel;
    r.input_channel = base.input_channel;
    r.ceiling_dbfs = base.ceiling_dbfs;
    r.allow_rate_mismatch = base.allow_rate_mismatch;
    r.needs_full_mic_volume = base.needs_full_mic_volume;
    r.stop = base.stop.clone();
    r.pre_roll_samples = 0;
    r.tail_samples = 0;
    r
}

/// The level check's sound at `level_dbfs` on `channel`, captured over the whole latency
/// window so none of it can be missed (a missed end would read quieter than it is).
fn level_check_request(
    base: &MeasureRequest,
    channel: usize,
    level_dbfs: f64,
) -> PlayRecordRequest {
    let fs = f64::from(base.sample_rate);
    let amp = dbfs_to_linear(crate::safety::playback_dbfs(level_dbfs, base.ceiling_dbfs));
    let mut params = base.preset.params(fs, amp);
    params.len = LEVEL_CHECK_SWEEP_LEN;
    let mut chirp = RefParams::default_at(fs);
    chirp.amplitude = amp;
    let mut stimulus = vec![0.0; (flatfield_dsp::timing::LEAD_S * fs) as usize];
    stimulus.extend(chirp.signal());
    stimulus.resize(stimulus.len() + (LEVEL_CHECK_GAP_S * fs) as usize, 0.0);
    stimulus.extend_from_slice(&flatfield_dsp::sweep::Sweep::new(params).signal);
    let mut r = PlayRecordRequest::new(stimulus, base.sample_rate);
    r.output_channel = channel;
    r.input_channel = base.input_channel;
    r.ceiling_dbfs = base.ceiling_dbfs;
    r.allow_rate_mismatch = base.allow_rate_mismatch;
    r.needs_full_mic_volume = base.needs_full_mic_volume;
    r.stop = base.stop.clone();
    let mut whole = base.clone();
    whole.tail_latency_s = None;
    r.tail_samples = batch_tail_samples(&whole);
    r
}

/// The level to sweep at, from [`LevelCheck`]'s sound on `channel`.
fn check_level(
    backend: &dyn Backend,
    base: &MeasureRequest,
    channel: usize,
    c: LevelCheck,
) -> Result<f64, MeasureError> {
    let mut level = base.playback_level()?;
    for _ in 0..3 {
        let cap = backend.play_record(
            &base.output_device,
            &base.input_device,
            level_check_request(base, channel, level),
        )?;
        if cap.stopped {
            return Err(MeasureError::Stopped);
        }
        let heard = measure_meters(&cap.samples);
        if !heard.clipping {
            let next = (level + c.target_peak_dbfs - heard.peak_dbfs)
                .clamp(c.min_level_dbfs, c.max_level_dbfs);
            return Ok(crate::safety::playback_dbfs(next, base.ceiling_dbfs));
        }
        level = (level - LEVEL_CHECK_BACK_OFF_DB).max(c.min_level_dbfs);
    }
    Err(MeasureError::Audio(AudioError::Backend(
        "the microphone clipped even after turning the sound down; hold it a little further away"
            .to_string(),
    )))
}

/// Measure every channel at one spot, then all together. Events go to `events` (send
/// errors are ignored, so a dropped receiver never stops a measurement). Stop via
/// `req.base.stop` ends it with [`MeasureError::Stopped`].
pub fn measure_spot(
    backend: &dyn Backend,
    req: &SpotRequest,
    events: &Sender<SpotEvent>,
) -> Result<SpotResult, MeasureError> {
    req.base.playback_level()?;
    if let Some(c) = req.level_check
        && (![c.target_peak_dbfs, c.min_level_dbfs, c.max_level_dbfs]
            .into_iter()
            .all(f64::is_finite)
            || c.min_level_dbfs > c.max_level_dbfs)
    {
        return Err(AudioError::Backend("Invalid level check settings.".into()).into());
    }
    let delay = Duration::try_from_secs_f64(req.start_delay_s)
        .map_err(|_| AudioError::Backend("Invalid start delay.".into()))?;
    let fs = req.base.sample_rate as f64;
    let sweep_params: SweepParams = req.base.preset.params(fs, 1.0);
    let sweep_len = sweep_params.len;
    let ref_params = RefParams::default_at(fs);
    // Timeline of one take, in samples from playback start (the plan only needs
    // lengths, so a silent placeholder sweep would do; the real one is cheap enough).
    let plan = StimulusPlan::new(
        1,
        0,
        0,
        &flatfield_dsp::sweep::Sweep::new(sweep_params),
        &ref_params,
        req.base.tail_s,
    );
    let defaults = PlayRecordRequest::new(Vec::new(), req.base.sample_rate);
    let repeats = req.repeats.max(1);
    // One stream per target now carries all its sweeps back to back, so a
    // sweep's clock share is its own audio span plus its slice of the stream's
    // lead-in and capture tail.
    let stream_len = plan.len + (repeats - 1) * plan.ref_spacing();
    let first_tail = {
        let mut r = req.base.clone();
        r.tail_latency_s = Some(FIRST_TAIL_LATENCY_S);
        batch_tail_samples(&r)
    };
    let take_s =
        (defaults.pre_roll_samples + stream_len + first_tail) as f64 / (repeats as f64 * fs);
    let targets = req.channels.len() + usize::from(req.has_together());
    let clock = Arc::new(std::sync::Mutex::new(Clock {
        take_s,
        planned: targets * repeats,
        done: 0,
        delay_left_s: req.start_delay_s,
    }));

    let send = |target: &str, repeat: usize, of: usize, phase: Phase, peak: Option<f64>| {
        let c = clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = events.send(SpotEvent {
            target: target.to_string(),
            repeat,
            of,
            phase,
            input_peak_dbfs: peak,
            overall: c.overall(0.0),
            total_remaining_s: c.remaining(0.0),
        });
    };
    {
        let c = clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let total_s = c.remaining(0.0);
        let sweeps = c.planned;
        drop(c);
        send("", 0, 0, Phase::Plan { sweeps, total_s }, None);
    }

    // Start delay: a visible countdown, Stop checked every 20 ms.
    let first = req.channels.first().map_or("", |c| c.label.as_str());
    let mut beeped = [false; 3];
    let delay_end = Instant::now()
        .checked_add(delay)
        .ok_or_else(|| AudioError::Backend("Start delay is too long.".into()))?;
    loop {
        if req.base.stop.is_stopped() {
            return Err(MeasureError::Stopped);
        }
        let left = delay_end
            .saturating_duration_since(Instant::now())
            .as_secs_f64();
        clock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delay_left_s = left;
        if left <= 0.0 {
            break;
        }
        if req.countdown_beeps {
            for (i, flag) in beeped.iter_mut().enumerate() {
                let mark = 3.0 - i as f64;
                // Only on time: a beep this late would sound like the next one.
                if !*flag && left <= mark && left > mark - 0.4 && req.start_delay_s > mark {
                    *flag = true;
                    // Same backend (and so the same verified output path and
                    // ceiling) as the sweeps. A beep that cannot play is skipped.
                    let _ = backend.play_record(
                        &req.base.output_device,
                        &req.base.input_device,
                        beep_request(&req.base),
                    );
                }
            }
        }
        send(
            first,
            1,
            repeats,
            Phase::StartDelay { remaining_s: left },
            None,
        );
        // 20 ms steps: Stop ends the countdown well within 100 ms.
        std::thread::sleep(Duration::from_secs_f64(left.min(0.02)));
    }

    let level_dbfs = match (req.level_check, req.channels.first()) {
        (Some(c), Some(ch)) => {
            // Sweep 0: the check before the first one.
            send(&ch.label, 0, repeats, Phase::TimingChirp, None);
            check_level(backend, &req.base, ch.index, c)?
        }
        _ => req.base.level_dbfs,
    };

    // Largest latency any sweep of this spot measured, and whether the next stream
    // must cover the whole search window (a guessed tail just missed an end reference).
    let known_latency = std::cell::Cell::new(None::<f64>);
    let whole_window = std::cell::Cell::new(false);

    let run_target = |label: &str,
                      primary: usize,
                      also: &[usize],
                      filter: Option<SweepFilter>|
     -> Result<TargetResult, MeasureError> {
        let mut takes: Vec<MeasureResult> = Vec::new();
        let mut planned = repeats;
        let mut retakes = 0;
        let mut dropouts = 0;
        // Set by a dropout in a long stream: from then on one sweep per stream,
        // so a machine that cannot hold a long stream still gets through.
        let mut one_at_a_time = false;
        let cfg = CombineConfig {
            want: repeats,
            ..CombineConfig::default()
        };
        loop {
            while takes.len() < planned {
                let first_k = takes.len() + 1;
                let n = if one_at_a_time {
                    1
                } else {
                    planned - takes.len()
                };
                let progress = {
                    let clock = Arc::clone(&clock);
                    let events = events.clone();
                    let label = label.to_string();
                    // Sweep k of this batch starts at sweep_pos + k * spacing; its
                    // chirp and gap begin at ref_pos + k * spacing.
                    let (ref_pos, sweep_pos, spacing) =
                        (plan.ref_pos, plan.sweep_pos, plan.ref_spacing());
                    let p = sweep_params;
                    CaptureProgress(Arc::new(move |pos: usize, peak: f64| {
                        let rel = pos.saturating_sub(ref_pos);
                        let k = (rel / spacing).min(n - 1);
                        let start = sweep_pos + k * spacing;
                        let phase = if pos >= start && pos < start + sweep_len {
                            let m = pos - start;
                            Phase::Sweep {
                                freq_hz: p.freq_at(m as f64),
                                progress: m as f64 / sweep_len as f64,
                                elapsed_s: m as f64 / fs,
                                remaining_s: (sweep_len - m) as f64 / fs,
                            }
                        } else {
                            Phase::TimingChirp
                        };
                        let c = clock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let in_take = (pos as f64 / fs).min(n as f64 * c.take_s);
                        let _ = events.send(SpotEvent {
                            target: label.clone(),
                            repeat: first_k + k,
                            of: planned,
                            phase,
                            input_peak_dbfs: Some(linear_to_dbfs(peak)),
                            overall: c.overall(in_take),
                            total_remaining_s: c.remaining(in_take),
                        });
                    }))
                };
                send(label, first_k, planned, Phase::TimingChirp, None);
                let mut r = req.base.clone();
                r.level_dbfs = level_dbfs;
                r.output_channel = primary;
                r.ref_channel = primary;
                r.sweep_filter.clone_from(&filter);
                r.tail_latency_s = if whole_window.replace(false) {
                    None
                } else {
                    Some(
                        known_latency
                            .get()
                            .map_or(FIRST_TAIL_LATENCY_S, |l| l + TAIL_LATENCY_MARGIN_S),
                    )
                };
                let batch = match play_takes(backend, r.clone(), also, n, Some(progress)) {
                    // A dropout spoils the sweep, never the spot: take
                    // it again (capped, so a machine that is always too
                    // busy ends with the error).
                    Err(MeasureError::Audio(crate::AudioError::Backend(m)))
                        if is_dropout(&m) && (n > 1 || dropouts < MAX_DROPOUT_RETAKES) =>
                    {
                        if n > 1 {
                            one_at_a_time = true;
                        } else {
                            dropouts += 1;
                        }
                        send(
                            label,
                            first_k,
                            planned,
                            Phase::Retake {
                                reason: DROPOUT_RETAKE.into(),
                            },
                            None,
                        );
                        continue;
                    }
                    res => res?,
                };
                // The sweeps are recorded; nothing plays while they are analysed.
                clock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .done += n;
                send(label, first_k + n - 1, planned, Phase::Analyzing, None);
                for (i, res) in analyze_batch(&batch, &r).into_iter().enumerate() {
                    // In order, so the sweeps before a failed one are saved.
                    let res = match res {
                        // The latency outgrew a fitted tail: the last end reference
                        // was not recorded. Take this sweep and the rest again over
                        // the whole search window.
                        Err(MeasureError::Timing(TimingError::CaptureTooShort))
                            if r.tail_latency_s.is_some() =>
                        {
                            whole_window.set(true);
                            clock
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .planned += n - i;
                            break;
                        }
                        res => res?,
                    };
                    if res.clipping && !req.keep_clipped {
                        return Err(MeasureError::Clipped);
                    }
                    known_latency.set(Some(
                        known_latency
                            .get()
                            .map_or(res.latency_s, |l| l.max(res.latency_s)),
                    ));
                    if let Some(obs) = &req.observer {
                        let mut played = Vec::with_capacity(1 + also.len());
                        played.push(primary);
                        played.extend_from_slice(also);
                        (obs.on_take)(label, &played, first_k + i, &res);
                    }
                    takes.push(res);
                }
            }
            let irs: Vec<_> = takes.iter().map(|t| t.ir.clone()).collect();
            let combined = repeats::combine(&irs, &cfg);
            if let Some(obs) = &req.observer {
                (obs.on_verdicts)(label, &combined.takes);
            }
            send(
                label,
                takes.len(),
                planned,
                Phase::Verdicts(combined.takes.clone()),
                None,
            );
            if !combined.need_retake || retakes >= req.max_retakes {
                return Ok(TargetResult {
                    label: label.to_string(),
                    combined,
                    takes,
                });
            }
            retakes += 1;
            planned += 1;
            clock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .planned += 1;
            send(
                label,
                takes.len(),
                planned,
                Phase::Retake {
                    reason: retake_reason(&combined.takes),
                },
                None,
            );
        }
    };

    let mut channels = Vec::with_capacity(req.channels.len());
    for (i, ch) in req.channels.iter().enumerate() {
        channels.push(run_target(&ch.label, ch.index, &[], req.filter_for(i))?);
    }
    let together = if let (true, Some(filter)) = (req.has_together(), req.together_filter()) {
        let rest: Vec<usize> = req.channels[1..].iter().map(|c| c.index).collect();
        Some(run_target(
            TOGETHER_LABEL,
            req.channels[0].index,
            &rest,
            filter,
        )?)
    } else {
        None
    };
    send("", 0, 0, Phase::Done, None);
    Ok(SpotResult { channels, together })
}

/// Single sweeps per target that may be taken again after a dropout.
pub const MAX_DROPOUT_RETAKES: usize = 5;

/// Plain words shown when a dropout spoiled a sweep.
pub const DROPOUT_RETAKE: &str = "The sound dropped out for a moment (the computer was busy); measuring again, one sweep at a time.";

/// True if a backend error says the sound dropped out (the sweep is
/// spoiled, not the measurement).
#[must_use]
pub fn is_dropout(m: &str) -> bool {
    m.starts_with(crate::cpal_backend::DROPOUT)
}

/// Plain words for why another sweep is needed.
pub fn retake_reason(takes: &[TakeReport]) -> String {
    let spoiled: Vec<String> = takes
        .iter()
        .enumerate()
        .filter_map(|(i, t)| match t.verdict {
            Verdict::Spoiled { excess_db } => {
                Some(format!("sweep {} ({excess_db:.0} dB noisier)", i + 1))
            }
            Verdict::Kept => None,
        })
        .collect();
    format!(
        "A noise spoiled {}; measuring once more.",
        spoiled.join(" and ")
    )
}

/// One plain line per sweep verdict, e.g. "sweep 2: re-taken — noise 25 dB above the others".
pub fn verdict_line(i: usize, t: &TakeReport) -> String {
    match t.verdict {
        Verdict::Kept => format!(
            "sweep {}: kept (noise {:.0} dB below peak)",
            i + 1,
            -t.noise_db
        ),
        Verdict::Spoiled { excess_db } => format!(
            "sweep {}: left out, noise {excess_db:.0} dB above the other sweeps",
            i + 1
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeBackend;
    use flatfield_dsp::sim::{Rng, SimSystem};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    fn sim_backend(bark_on: &'static [usize]) -> FakeBackend {
        let n = Arc::new(AtomicUsize::new(0));
        FakeBackend::with_closure(move |played| {
            let k = n.fetch_add(1, Ordering::SeqCst) + 1;
            let mut sys = SimSystem::flat(48_000.0);
            sys.gain = 0.5;
            sys.latency_s = 0.004;
            sys.snr_db = Some(50.0);
            sys.seed = k as u64;
            let mut y = sys.run(played, 48_000);
            if bark_on.contains(&k) {
                let mut rng = Rng::new(99);
                let start = 2 * 48_000;
                for v in &mut y[start..start + 9_600] {
                    *v += 0.15 * rng.gaussian();
                }
            }
            y
        })
    }

    /// A backend whose play-and-record calls listed in `drop_on` (1-based)
    /// report a dropout; the rest go to the simulated system.
    struct Dropping {
        inner: FakeBackend,
        calls: AtomicUsize,
        drop_on: Vec<usize>,
    }
    impl Backend for Dropping {
        fn devices(&self) -> crate::Result<Vec<crate::DeviceInfo>> {
            self.inner.devices()
        }
        fn play_record(
            &self,
            o: &str,
            i: &str,
            req: PlayRecordRequest,
        ) -> crate::Result<crate::Capture> {
            let k = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.drop_on.contains(&k) {
                return Err(crate::AudioError::Backend(format!(
                    "{}: sound server dropout on node 70 (0 -> 1 xruns)",
                    crate::cpal_backend::DROPOUT
                )));
            }
            self.inner.play_record(o, i, req)
        }
        fn record(&self, i: &str, req: crate::RecordRequest) -> crate::Result<crate::Capture> {
            self.inner.record(i, req)
        }
    }

    /// A sweep with a dropout is taken again, with a plain reason, and the
    /// spot still ends with the planned number of good sweeps; a machine
    /// that drops out every time ends with the error after the cap. One
    /// stream first carries all of a speaker's sweeps; a dropout there spoils
    /// them and they are measured again one at a time.
    #[test]
    fn a_dropout_in_a_batch_is_measured_again_one_sweep_at_a_time() {
        let mut req = request();
        req.together = false;
        req.channels.truncate(1);
        let be = Dropping {
            inner: sim_backend(&[]),
            calls: AtomicUsize::new(0),
            drop_on: vec![1],
        };
        let (tx, rx) = mpsc::channel();
        let res = measure_spot(&be, &req, &tx).expect("spot succeeds");
        drop(tx);
        assert_eq!(res.channels[0].takes.len(), 3, "three good sweeps");
        assert_eq!(
            be.calls.load(Ordering::SeqCst),
            4,
            "the batch, then 3 singles"
        );
        let reasons: Vec<String> = rx
            .iter()
            .filter_map(|e| match e.phase {
                Phase::Retake { reason } => Some(reason),
                _ => None,
            })
            .collect();
        assert_eq!(reasons, vec![DROPOUT_RETAKE.to_string()]);

        let always = Dropping {
            inner: sim_backend(&[]),
            calls: AtomicUsize::new(0),
            drop_on: (1..100).collect(),
        };
        let (tx, _rx) = mpsc::channel();
        let err = measure_spot(&always, &req, &tx).unwrap_err();
        assert!(
            matches!(&err, MeasureError::Audio(crate::AudioError::Backend(m)) if is_dropout(m)),
            "{err:?}"
        );
        // The batch, then the first sweep alone until the cap.
        assert_eq!(always.calls.load(Ordering::SeqCst), MAX_DROPOUT_RETAKES + 2);
    }

    fn request() -> SpotRequest {
        let base = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        SpotRequest::new(
            base,
            vec![
                SpotChannel {
                    index: 0,
                    label: "Left".into(),
                },
                SpotChannel {
                    index: 1,
                    label: "Right".into(),
                },
            ],
        )
    }

    #[test]
    fn bad_number_in_delay_or_level_check_never_plays() {
        let be = FakeBackend::with_closure(|_| panic!("played"));
        let mut req = request();
        let tx = mpsc::channel().0;
        for delay in [f64::INFINITY, f64::NAN, -1.0, f64::MAX] {
            req.start_delay_s = delay;
            assert!(measure_spot(&be, &req, &tx).is_err());
        }
        req.start_delay_s = 0.0;
        req.level_check = Some(LevelCheck {
            target_peak_dbfs: f64::NAN,
            max_level_dbfs: -11.0,
            min_level_dbfs: -60.0,
        });
        assert!(measure_spot(&be, &req, &tx).is_err());
    }

    #[test]
    fn spot_runs_channels_then_together_with_live_events() {
        let be = sim_backend(&[]);
        let (tx, rx) = mpsc::channel();
        let res = measure_spot(&be, &request(), &tx).expect("spot succeeds");
        drop(tx);
        let ev: Vec<SpotEvent> = rx.iter().collect();

        assert_eq!(res.channels.len(), 2);
        assert!(res.together.is_some());
        for t in res.channels.iter().chain(res.together.as_ref()) {
            assert_eq!(t.takes.len(), 3, "{}", t.label);
            assert!(!t.combined.need_retake);
        }
        let Phase::Plan { sweeps, total_s } = &ev[0].phase else {
            panic!("first event is the plan: {:?}", ev[0].phase)
        };
        assert_eq!(*sweeps, 9);
        assert!(*total_s > 9.0 * 5.4, "{total_s}");
        assert_eq!(ev.last().unwrap().phase, Phase::Done);

        // Order of targets: Left, Right, All together.
        let mut order: Vec<&str> = Vec::new();
        for e in &ev {
            if !e.target.is_empty() && order.last() != Some(&e.target.as_str()) {
                order.push(&e.target);
            }
        }
        assert_eq!(order, ["Left", "Right", TOGETHER_LABEL]);

        // Within the first sweep: ≥10 events per second of sweep, frequency on the
        // exponential law within 1 %, monotonic, remaining time falling to ~0.
        let p = SweepParams::laptop(48_000.0);
        let first: Vec<(f64, f64, f64)> = ev
            .iter()
            .filter(|e| e.target == "Left" && e.repeat == 1)
            .filter_map(|e| match e.phase {
                Phase::Sweep {
                    freq_hz,
                    elapsed_s,
                    remaining_s,
                    ..
                } => Some((freq_hz, elapsed_s, remaining_s)),
                _ => None,
            })
            .collect();
        let dur = p.len as f64 / p.fs;
        let rate = first.len() as f64 / dur;
        println!(
            "{} sweep events over {dur:.2} s = {rate:.1}/s; last remaining {:.3} s",
            first.len(),
            first.last().unwrap().2
        );
        assert!(rate >= 10.0, "{rate} events/s");
        let mut last_f = 0.0;
        for &(f, t, _) in &first {
            let expect = p.f1 * (p.f2 / p.f1).powf(t / dur);
            assert!((f / expect - 1.0).abs() < 0.01, "{f} vs {expect} at {t}");
            assert!(f > last_f);
            last_f = f;
        }
        assert!(first.windows(2).all(|w| w[1].2 < w[0].2));
        assert!(first.last().unwrap().2 < 0.1);
        assert!(
            ev.iter()
                .all(|e| e.overall <= 1.0 && e.total_remaining_s >= 0.0)
        );
        assert!(ev.iter().any(|e| e.input_peak_dbfs.is_some()));
        let verdicts = ev
            .iter()
            .filter(|e| matches!(e.phase, Phase::Verdicts(_)))
            .count();
        assert_eq!(verdicts, 3);
    }

    #[test]
    fn spoiled_sweep_is_retaken_automatically() {
        // The one batched play of "Left" carries a bark that lands in sweep 1.
        let be = sim_backend(&[1]);
        let mut req = request();
        req.together = false;
        req.channels.truncate(1);
        let (tx, rx) = mpsc::channel();
        let res = measure_spot(&be, &req, &tx).expect("spot succeeds");
        drop(tx);
        let left = &res.channels[0];
        for (i, t) in left.combined.takes.iter().enumerate() {
            println!("{}", verdict_line(i, t));
        }
        assert_eq!(left.takes.len(), 4, "one re-take");
        assert!(matches!(
            left.combined.takes[0].verdict,
            Verdict::Spoiled { .. }
        ));
        // The bark hit one sweep of the batch; the other two were kept.
        assert!(matches!(left.combined.takes[1].verdict, Verdict::Kept));
        assert!(!left.combined.need_retake);
        let retakes: Vec<String> = rx
            .iter()
            .filter_map(|e| match e.phase {
                Phase::Retake { reason } => Some(reason),
                _ => None,
            })
            .collect();
        println!("{retakes:?}");
        assert_eq!(retakes.len(), 1);
        assert!(retakes[0].contains("sweep 1"));
    }

    /// The level check puts the sweep's mic peak on target, never above the limit given,
    /// backs off after a clipped check before any sweep plays, and gives up (no sweep)
    /// when the mic clips however quiet.
    #[test]
    fn level_check_sets_the_sweeps_level_and_never_clips() {
        // (mic gain, expected sweep level, level checks played); the check starts at
        // -30 dBFS, aims the mic peak at -6 and may go up to -11.
        let cases = [
            (1.0, Some(-11.0), 1),
            (5.0, Some(-19.98), 1),
            (100.0, Some(-46.0), 3),
            (10_000.0, None, 3),
        ];
        for (gain, want, checks) in cases {
            let be = Recording {
                inner: FakeBackend::delay_gain(240, gain),
                played: std::sync::Mutex::default(),
            };
            let mut req = request();
            req.channels.truncate(1);
            req.together = false;
            req.repeats = 1;
            req.max_retakes = 0;
            req.base.preset = crate::SweepPreset::CloseMic;
            req.base.level_dbfs = -30.0;
            req.level_check = Some(LevelCheck {
                target_peak_dbfs: -6.0,
                max_level_dbfs: -11.0,
                min_level_dbfs: -60.0,
            });
            let (tx, _rx) = mpsc::channel::<SpotEvent>();
            let res = measure_spot(&be, &req, &tx);
            let played = be.played.lock().unwrap();
            let short = |p: &&(usize, f64)| p.0 < 48_000;
            assert_eq!(played.iter().filter(short).count(), checks, "gain {gain}");
            let Some(want) = want else {
                assert!(res.is_err(), "gain {gain}: clipped however quiet");
                assert_eq!(played.len(), checks, "no sweep after that");
                continue;
            };
            let take = &res.expect("measured").channels[0].takes[0];
            println!(
                "gain {gain}: sweep at {:.2} dBFS, mic peak {:.2} dBFS",
                take.effective_level_dbfs, take.peak_dbfs
            );
            assert!(
                (take.effective_level_dbfs - want).abs() < 0.5,
                "gain {gain}"
            );
            assert!(!take.clipping && take.peak_dbfs < -5.0, "gain {gain}");
            assert_eq!(played.len(), checks + 1, "one sweep");
        }
    }

    #[test]
    fn stop_during_start_delay_returns_stopped() {
        let be = sim_backend(&[]);
        let mut req = request();
        req.start_delay_s = 5.0;
        let stop = req.base.stop.clone();
        let (tx, rx) = mpsc::channel::<SpotEvent>();
        let seen: Arc<std::sync::Mutex<Vec<Phase>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let h = std::thread::spawn(move || {
            // Stop at the first countdown event, then keep collecting until
            // the channel closes, so the test sees everything that ran.
            let mut stopping = false;
            while let Ok(e) = rx.recv() {
                let is_delay = matches!(e.phase, Phase::StartDelay { .. });
                sink.lock().unwrap().push(e.phase);
                if is_delay && !stopping {
                    stopping = true;
                    stop.stop();
                }
            }
        });
        let t = Instant::now();
        let err = measure_spot(&be, &req, &tx).unwrap_err();
        drop(tx);
        h.join().unwrap();
        assert_eq!(err, MeasureError::Stopped);
        // The stop must end the countdown, never wait it out. Wall time is
        // information only: the sweep render before the countdown can stretch
        // to seconds when tests run at SCHED_IDLE on a busy machine (measured
        // 2 s), so promptness is asserted structurally — a handful of
        // countdown ticks (a full 5 s countdown is ~250) and no sound started.
        let seen = seen.lock().unwrap();
        let ticks = seen
            .iter()
            .filter(|p| matches!(p, Phase::StartDelay { .. }))
            .count();
        assert!(ticks > 0 && ticks < 50, "{ticks} countdown ticks");
        assert!(
            seen.iter()
                .all(|p| !matches!(p, Phase::Sweep { .. } | Phase::TimingChirp)),
            "no sweep started after the stop"
        );
        println!("stop honoured after {:?}", t.elapsed());
    }

    #[test]
    fn stop_during_sweeps_returns_stopped() {
        let mut be = sim_backend(&[]);
        be.stop_after_samples = Some(5_000);
        let (tx, _rx) = mpsc::channel::<SpotEvent>();
        let err = measure_spot(&be, &request(), &tx).unwrap_err();
        assert_eq!(err, MeasureError::Stopped);
    }

    /// Records the (length, peak) of each sound played through it.
    struct Recording {
        inner: crate::FakeBackend,
        played: std::sync::Mutex<Vec<(usize, f64)>>,
    }
    impl Backend for Recording {
        fn devices(&self) -> crate::Result<Vec<crate::DeviceInfo>> {
            self.inner.devices()
        }
        fn play_record(
            &self,
            o: &str,
            i: &str,
            req: PlayRecordRequest,
        ) -> crate::Result<crate::Capture> {
            let peak = req.stimulus.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            self.played.lock().unwrap().push((req.stimulus.len(), peak));
            self.inner.play_record(o, i, req)
        }
        fn record(&self, i: &str, req: crate::RecordRequest) -> crate::Result<crate::Capture> {
            self.inner.record(i, req)
        }
    }

    #[test]
    fn countdown_beeps_at_3_2_1_are_short_and_quieter_than_the_sweep() {
        let be = Recording {
            inner: sim_backend(&[]),
            played: std::sync::Mutex::default(),
        };
        let mut req = request();
        req.start_delay_s = 3.2;
        let (tx, _rx) = mpsc::channel::<SpotEvent>();
        measure_spot(&be, &req, &tx).expect("spot succeeds");
        let played = be.played.lock().unwrap();
        let beeps: Vec<_> = played.iter().take(3).collect();
        assert_eq!(beeps.len(), 3);
        let sweep_peak = played[3..].iter().fold(0.0f64, |m, p| m.max(p.1));
        for (len, peak) in beeps {
            assert!(*len < 48_000 / 4, "beep is {len} samples");
            assert!(*peak < sweep_peak, "beep {peak} vs sweep {sweep_peak}");
            assert!(*peak <= crate::dbfs_to_linear(req.base.ceiling_dbfs));
        }
        assert!(played[3].0 > 48_000, "sweeps follow the beeps");
    }
}
