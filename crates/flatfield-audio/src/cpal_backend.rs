//! Real hardware backend on cpal.
//!
//! Threading: the input and output callbacks run on cpal's audio threads.
//! They never allocate or lock — the input callback only pushes `f32`
//! samples into a preallocated SPSC ring and bumps an atomic counter; the
//! output callback only pops from its ring, runs the
//! [`SafetyProcessor`] (ramp-up, ceiling, stop fade) over a preallocated
//! scratch buffer, and writes the selected channel. The calling thread is
//! the controller: it feeds the playback ring and drains the capture ring
//! into a preallocated `Vec<f64>`. The input stream is started before the
//! output stream, and the stimulus is only fed after the pre-roll has been
//! captured, so capture always leads playback. Capture continues past the
//! stimulus end plus the tail.

use crate::backend::{
    Backend, Capture, LoopStreamRequest, PlayRecordRequest, RecordRequest, check_rates,
};
use crate::device::{enumerate_devices, find_device, pick_config};
use crate::safety::SafetyProcessor;
use crate::{AudioError, DeviceInfo, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const INPUT_RING: usize = 1 << 18;
const OUTPUT_RING: usize = 1 << 17;
const SCRATCH: usize = 4096;
const CONTROLLER_POLL: Duration = Duration::from_millis(2);
const TIMEOUT_SLACK: Duration = Duration::from_secs(10);

pub struct CpalBackend;

impl CpalBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for CpalBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn build_input<T>(
    dev: &cpal::Device,
    config: &cpal::StreamConfig,
    mut producer: rtrb::Producer<f32>,
    channel: usize,
    pushed: Arc<AtomicUsize>,
    errored: Arc<AtomicBool>,
    overflowed: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let err = errored.clone();
    dev.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| {
            let mut n = 0usize;
            for frame in data.chunks_exact(channels.max(1)) {
                let s = f32::from_sample(frame[channel.min(channels.saturating_sub(1))]);
                if producer.push(s).is_err() {
                    overflowed.store(true, Ordering::Relaxed);
                } else {
                    n += 1;
                }
            }
            pushed.fetch_add(n, Ordering::Relaxed);
        },
        move |_| err.store(true, Ordering::Relaxed),
        None,
    )
    .map_err(|e| AudioError::Backend(e.to_string()))
}

struct OutputState {
    consumer: rtrb::Consumer<f32>,
    safety: SafetyProcessor,
    scratch: Vec<f32>,
    silent: Arc<AtomicBool>,
}

fn build_output<T>(
    dev: &cpal::Device,
    config: &cpal::StreamConfig,
    mut state: OutputState,
    channel: usize,
    errored: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = config.channels as usize;
    let err = errored.clone();
    dev.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _| {
            let frames = data.len() / channels.max(1);
            let mut done = 0usize;
            while done < frames {
                let n = (frames - done).min(state.scratch.len());
                for slot in state.scratch[..n].iter_mut() {
                    *slot = state.consumer.pop().unwrap_or(0.0);
                }
                // Ceiling, ramp-up and stop fade apply to every sample.
                state.safety.process(&mut state.scratch[..n]);
                for (i, frame) in data[(done * channels)..((done + n) * channels)]
                    .chunks_exact_mut(channels.max(1))
                    .enumerate()
                {
                    for (ch, s) in frame.iter_mut().enumerate() {
                        *s = T::from_sample(if ch == channel { state.scratch[i] } else { 0.0 });
                    }
                }
                done += n;
            }
            if state.safety.is_silent_after_stop() {
                state.silent.store(true, Ordering::Relaxed);
            }
        },
        move |_| err.store(true, Ordering::Relaxed),
        None,
    )
    .map_err(|e| AudioError::Backend(e.to_string()))
}

macro_rules! build_stream_for_format {
    (input, $fmt:expr, $dev:expr, $cfg:expr, $prod:expr, $ch:expr, $pushed:expr, $err:expr, $over:expr) => {
        match $fmt {
            cpal::SampleFormat::F32 => {
                build_input::<f32>($dev, $cfg, $prod, $ch, $pushed, $err, $over)
            }
            cpal::SampleFormat::I16 => {
                build_input::<i16>($dev, $cfg, $prod, $ch, $pushed, $err, $over)
            }
            cpal::SampleFormat::U16 => {
                build_input::<u16>($dev, $cfg, $prod, $ch, $pushed, $err, $over)
            }
            cpal::SampleFormat::I32 => {
                build_input::<i32>($dev, $cfg, $prod, $ch, $pushed, $err, $over)
            }
            cpal::SampleFormat::F64 => {
                build_input::<f64>($dev, $cfg, $prod, $ch, $pushed, $err, $over)
            }
            f => Err(AudioError::Backend(format!(
                "unsupported input sample format {f:?}"
            ))),
        }
    };
    (output, $fmt:expr, $dev:expr, $cfg:expr, $state:expr, $ch:expr, $err:expr) => {
        match $fmt {
            cpal::SampleFormat::F32 => build_output::<f32>($dev, $cfg, $state, $ch, $err),
            cpal::SampleFormat::I16 => build_output::<i16>($dev, $cfg, $state, $ch, $err),
            cpal::SampleFormat::U16 => build_output::<u16>($dev, $cfg, $state, $ch, $err),
            cpal::SampleFormat::I32 => build_output::<i32>($dev, $cfg, $state, $ch, $err),
            cpal::SampleFormat::F64 => build_output::<f64>($dev, $cfg, $state, $ch, $err),
            f => Err(AudioError::Backend(format!(
                "unsupported output sample format {f:?}"
            ))),
        }
    };
}

/// [`find_device`], retried for up to 2 s while the device is missing:
/// cpal's enumeration skips a device that another process (e.g. the sound
/// server releasing it) holds for a moment, and that is not "unplugged".
fn find_retry(host: &cpal::Host, name: &str, input: bool) -> Result<cpal::Device> {
    let mut tries = 0;
    loop {
        match find_device(host, name, input) {
            Err(AudioError::DeviceNotFound(_)) if tries < 8 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

fn drain(consumer: &mut rtrb::Consumer<f32>, out: &mut Vec<f64>) {
    while let Ok(s) = consumer.pop() {
        out.push(s as f64);
    }
}

impl Backend for CpalBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        enumerate_devices()
    }

    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture> {
        let host = cpal::default_host();
        let in_dev = find_retry(&host, input_name, true)?;
        let out_dev = find_retry(&host, output_name, false)?;

        let (in_sup, in_rate) = pick_config(&in_dev, true, req.sample_rate, 1)?;
        let (out_sup, out_rate) = pick_config(
            &out_dev,
            false,
            req.sample_rate,
            (req.output_channel + 1).min(u16::MAX as usize) as u16,
        )?;
        // Refuse to make any sound at all on a rate mismatch.
        check_rates(req.sample_rate, in_rate, out_rate, req.allow_rate_mismatch)?;
        if req.output_channel >= out_sup.channels() as usize {
            return Err(AudioError::ChannelOutOfRange {
                channel: req.output_channel,
                channels: out_sup.channels() as usize,
            });
        }

        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        let (mut out_prod, out_cons) = rtrb::RingBuffer::<f32>::new(OUTPUT_RING);
        let pushed = Arc::new(AtomicUsize::new(0));
        let errored = Arc::new(AtomicBool::new(false));
        let overflowed = Arc::new(AtomicBool::new(false));
        let silent = Arc::new(AtomicBool::new(false));

        let in_cfg: cpal::StreamConfig = in_sup.clone().into();
        let in_stream = build_stream_for_format!(
            input,
            in_sup.sample_format(),
            &in_dev,
            &in_cfg,
            in_prod,
            req.input_channel,
            pushed.clone(),
            errored.clone(),
            overflowed.clone()
        )?;
        let out_state = OutputState {
            consumer: out_cons,
            safety: SafetyProcessor::new(req.ceiling_dbfs, req.stop.clone()),
            scratch: vec![0.0; SCRATCH],
            silent: silent.clone(),
        };
        let out_cfg: cpal::StreamConfig = out_sup.clone().into();
        let out_stream = build_stream_for_format!(
            output,
            out_sup.sample_format(),
            &out_dev,
            &out_cfg,
            out_state,
            req.output_channel,
            errored.clone()
        )?;

        // Capture starts before playback.
        in_stream
            .play()
            .map_err(|e| AudioError::Backend(e.to_string()))?;
        out_stream
            .play()
            .map_err(|e| AudioError::Backend(e.to_string()))?;

        let in_scale = in_rate as f64 / req.sample_rate as f64;
        let cross = in_rate as f64 / out_rate as f64;
        let pre_roll_in = (req.pre_roll_samples as f64 * in_scale) as usize;
        let after_start = ((req.stimulus.len() + req.tail_samples) as f64 * cross) as usize;
        let capacity = pre_roll_in + after_start + in_rate as usize;
        let mut samples: Vec<f64> = Vec::with_capacity(capacity);
        let deadline = Instant::now()
            + Duration::from_secs_f64(
                (req.pre_roll_samples + req.stimulus.len() + req.tail_samples) as f64
                    / req.sample_rate as f64,
            )
            + TIMEOUT_SLACK;

        let mut fed = 0usize;
        let mut playback_start: Option<usize> = None;
        let mut stopped = false;
        let result = 'run: loop {
            if errored.load(Ordering::Relaxed) {
                break Err(AudioError::Backend("audio stream reported an error".into()));
            }
            if Instant::now() > deadline {
                break Err(AudioError::Backend(
                    "timed out waiting for audio devices".into(),
                ));
            }
            drain(&mut in_cons, &mut samples);
            if req.stop.is_stopped() {
                stopped = true;
                if silent.load(Ordering::Relaxed) {
                    break Ok(());
                }
                std::thread::sleep(CONTROLLER_POLL);
                continue;
            }
            if playback_start.is_none() && samples.len() >= pre_roll_in {
                playback_start = Some(samples.len());
            }
            if let Some(start) = playback_start {
                while fed < req.stimulus.len() && out_prod.push(req.stimulus[fed] as f32).is_ok() {
                    fed += 1;
                }
                if fed >= req.stimulus.len() {
                    let target = start + after_start;
                    if samples.len() >= target {
                        break Ok(());
                    }
                }
            }
            std::thread::sleep(CONTROLLER_POLL);
            continue 'run;
        };
        let _ = out_stream.pause();
        let _ = in_stream.pause();
        drop(out_stream);
        drop(in_stream);
        result?;
        if overflowed.load(Ordering::Relaxed) {
            return Err(AudioError::Backend(
                "capture ring buffer overflowed (samples dropped)".into(),
            ));
        }
        Ok(Capture {
            samples,
            input_sample_rate: in_rate,
            output_sample_rate: out_rate,
            playback_start: playback_start.unwrap_or(0),
            stopped,
        })
    }

    fn play_loop(
        &self,
        output_name: &str,
        input_name: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        let host = cpal::default_host();
        let in_dev = find_retry(&host, input_name, true)?;
        let out_dev = find_retry(&host, output_name, false)?;
        let (in_sup, in_rate) = pick_config(&in_dev, true, req.sample_rate, 1)?;
        let (out_sup, out_rate) = pick_config(
            &out_dev,
            false,
            req.sample_rate,
            (req.output_channel + 1).min(u16::MAX as usize) as u16,
        )?;
        check_rates(req.sample_rate, in_rate, out_rate, req.allow_rate_mismatch)?;
        if req.output_channel >= out_sup.channels() as usize {
            return Err(AudioError::ChannelOutOfRange {
                channel: req.output_channel,
                channels: out_sup.channels() as usize,
            });
        }
        if req.loop_samples.is_empty() {
            return Ok(());
        }

        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        let (mut out_prod, out_cons) = rtrb::RingBuffer::<f32>::new(OUTPUT_RING);
        let pushed = Arc::new(AtomicUsize::new(0));
        let errored = Arc::new(AtomicBool::new(false));
        let overflowed = Arc::new(AtomicBool::new(false));
        let silent = Arc::new(AtomicBool::new(false));
        let in_cfg: cpal::StreamConfig = in_sup.clone().into();
        let in_stream = build_stream_for_format!(
            input,
            in_sup.sample_format(),
            &in_dev,
            &in_cfg,
            in_prod,
            req.input_channel,
            pushed.clone(),
            errored.clone(),
            overflowed.clone()
        )?;
        let out_state = OutputState {
            consumer: out_cons,
            safety: SafetyProcessor::new(req.ceiling_dbfs, req.stop.clone()),
            scratch: vec![0.0; SCRATCH],
            silent: silent.clone(),
        };
        let out_cfg: cpal::StreamConfig = out_sup.clone().into();
        let out_stream = build_stream_for_format!(
            output,
            out_sup.sample_format(),
            &out_dev,
            &out_cfg,
            out_state,
            req.output_channel,
            errored.clone()
        )?;
        // Prime the ring so the first callback never underruns, then start
        // capture and playback together.
        let loop_f32: Vec<f32> = req.loop_samples.iter().map(|&s| s as f32).collect();
        let mut at = 0usize;
        while out_prod.push(loop_f32[at]).is_ok() {
            at = (at + 1) % loop_f32.len();
        }
        in_stream
            .play()
            .map_err(|e| AudioError::Backend(e.to_string()))?;
        out_stream
            .play()
            .map_err(|e| AudioError::Backend(e.to_string()))?;

        let mut chunk: Vec<f64> = Vec::with_capacity(8192);
        let result = loop {
            if errored.load(Ordering::Relaxed) {
                break Err(AudioError::Backend("audio stream reported an error".into()));
            }
            chunk.clear();
            drain(&mut in_cons, &mut chunk);
            if !chunk.is_empty() {
                on_chunk(&chunk);
            }
            if req.stop.is_stopped() {
                if silent.load(Ordering::Relaxed) {
                    break Ok(());
                }
            } else {
                // Keep the loop topped up: gapless as long as we refill
                // faster than the output drains.
                while out_prod.push(loop_f32[at]).is_ok() {
                    at = (at + 1) % loop_f32.len();
                }
            }
            std::thread::sleep(CONTROLLER_POLL);
        };
        let _ = out_stream.pause();
        let _ = in_stream.pause();
        drop(out_stream);
        drop(in_stream);
        result?;
        if overflowed.load(Ordering::Relaxed) {
            return Err(AudioError::Backend(
                "capture ring buffer overflowed (samples dropped)".into(),
            ));
        }
        Ok(())
    }

    fn record(&self, input_name: &str, req: RecordRequest) -> Result<Capture> {
        let host = cpal::default_host();
        let in_dev = find_retry(&host, input_name, true)?;
        let (in_sup, in_rate) = pick_config(&in_dev, true, req.sample_rate, 1)?;
        check_rates(req.sample_rate, in_rate, in_rate, req.allow_rate_mismatch)?;

        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        let pushed = Arc::new(AtomicUsize::new(0));
        let errored = Arc::new(AtomicBool::new(false));
        let overflowed = Arc::new(AtomicBool::new(false));
        let in_cfg: cpal::StreamConfig = in_sup.clone().into();
        // No output stream is opened by this path.
        let in_stream = build_stream_for_format!(
            input,
            in_sup.sample_format(),
            &in_dev,
            &in_cfg,
            in_prod,
            req.input_channel,
            pushed.clone(),
            errored.clone(),
            overflowed.clone()
        )?;
        in_stream
            .play()
            .map_err(|e| AudioError::Backend(e.to_string()))?;

        let target = (req.samples as f64 * in_rate as f64 / req.sample_rate as f64) as usize;
        let mut samples: Vec<f64> = Vec::with_capacity(target + in_rate as usize);
        let deadline = Instant::now()
            + Duration::from_secs_f64(req.samples as f64 / req.sample_rate as f64)
            + TIMEOUT_SLACK;
        let mut stopped = false;
        let result = loop {
            if errored.load(Ordering::Relaxed) {
                break Err(AudioError::Backend("audio stream reported an error".into()));
            }
            if Instant::now() > deadline {
                break Err(AudioError::Backend(
                    "timed out waiting for input device".into(),
                ));
            }
            drain(&mut in_cons, &mut samples);
            if samples.len() >= target {
                break Ok(());
            }
            if req.stop.is_stopped() {
                stopped = true;
                break Ok(());
            }
            std::thread::sleep(CONTROLLER_POLL);
        };
        let _ = in_stream.pause();
        drop(in_stream);
        result?;
        if overflowed.load(Ordering::Relaxed) {
            return Err(AudioError::Backend(
                "capture ring buffer overflowed (samples dropped)".into(),
            ));
        }
        samples.truncate(target);
        Ok(Capture {
            samples,
            input_sample_rate: in_rate,
            output_sample_rate: in_rate,
            playback_start: 0,
            stopped,
        })
    }
}
