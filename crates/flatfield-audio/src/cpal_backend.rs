//! Real hardware backend on cpal (and, under PipeWire, on PipeWire nodes).
//!
//! Routing: when a PipeWire server is running, devices are PipeWire's
//! hardware nodes and each stream opens the ALSA `pipewire` PCM aimed at its
//! node, pinned there (see [`crate::pipewire`]); raw ALSA `hw:`/`front:`
//! devices are never opened then. Only with no sound server do we enumerate
//! and open raw ALSA devices through cpal.
//!
//! Threading: the input and output callbacks run on audio threads. They
//! never allocate or lock — the input callback only pushes `f32` samples
//! into a preallocated SPSC ring and bumps an atomic counter; the output
//! callback only pops from its ring, runs the [`SafetyProcessor`] (ramp-up,
//! ceiling, stop fade) over a preallocated scratch buffer, and writes the
//! selected channel. The calling thread is the controller: it feeds the
//! playback ring and drains the capture ring into a preallocated
//! `Vec<f64>`. The input stream is started before the output stream, and
//! the stimulus is only fed after the pre-roll has been captured, so capture
//! always leads playback. Capture continues past the stimulus end plus the
//! tail.

use crate::backend::{
    Backend, Capture, LoopStreamRequest, PlayRecordRequest, RecordRequest, check_rates,
};
use crate::device::{enumerate_devices, find_device, pick_config};
use crate::pipewire::{self, PwGraph};
use crate::safety::SafetyProcessor;
use crate::{AudioError, DeviceInfo, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const INPUT_RING: usize = 1 << 18;
const OUTPUT_RING: usize = 1 << 17;
const SCRATCH: usize = 4096;
const CONTROLLER_POLL: Duration = Duration::from_millis(2);
const TIMEOUT_SLACK: Duration = Duration::from_secs(10);

/// The real backend. `detect` finds a running PipeWire server (stubbed in
/// tests); `raw_devices` lists raw ALSA devices for the no-server fallback.
pub struct CpalBackend {
    detect: fn() -> Option<PwGraph>,
    raw_devices: fn() -> Result<Vec<DeviceInfo>>,
    note: Mutex<Option<String>>,
    /// Run the silent route probe behind the Devices-page note (off for
    /// stubbed backends, which must never open real devices).
    probe: bool,
}

impl CpalBackend {
    pub fn new() -> Self {
        Self {
            probe: true,
            ..Self::with_detection(pipewire::detect, enumerate_devices)
        }
    }

    /// A backend with its sound-server detection and raw-device listing
    /// replaced (for tests of the routing choice). It never runs the route
    /// probe, so it never shows the effects note.
    pub fn with_detection(
        detect: fn() -> Option<PwGraph>,
        raw_devices: fn() -> Result<Vec<DeviceInfo>>,
    ) -> Self {
        Self {
            detect,
            raw_devices,
            note: Mutex::new(None),
            probe: false,
        }
    }

    /// The graph, if any of `names` is a PipeWire node.
    fn graph_for(&self, names: &[&str]) -> Result<Option<PwGraph>> {
        if !names.iter().any(|n| pipewire::node_of(n).is_some()) {
            return Ok(None);
        }
        (self.detect)()
            .map(Some)
            .ok_or_else(|| AudioError::Backend("the PipeWire sound server is not running".into()))
    }
}

impl Default for CpalBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn input_cb<T>(
    channels: usize,
    channel: usize,
    mut producer: rtrb::Producer<f32>,
    pushed: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
) -> impl FnMut(&[T]) + Send + 'static
where
    T: Sample,
    f32: FromSample<T>,
{
    move |data: &[T]| {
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
    }
}

struct OutputState {
    consumer: rtrb::Consumer<f32>,
    safety: SafetyProcessor,
    scratch: Vec<f32>,
    silent: Arc<AtomicBool>,
}

fn output_cb<T>(
    channels: usize,
    channel: usize,
    mut state: OutputState,
) -> impl FnMut(&mut [T]) + Send + 'static
where
    T: Sample + FromSample<f32>,
{
    move |data: &mut [T]| {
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
    }
}

fn build_input<T>(
    dev: &cpal::Device,
    config: &cpal::StreamConfig,
    io: InputIo,
    errored: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut cb = input_cb::<T>(
        config.channels as usize,
        io.channel,
        io.producer,
        io.pushed,
        io.overflowed,
    );
    dev.build_input_stream::<T, _, _>(
        config,
        move |data: &[T], _| cb(data),
        move |_| errored.store(true, Ordering::Relaxed),
        None,
    )
    .map_err(|e| AudioError::Backend(e.to_string()))
}

fn build_output<T>(
    dev: &cpal::Device,
    config: &cpal::StreamConfig,
    state: OutputState,
    channel: usize,
    errored: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let mut cb = output_cb::<T>(config.channels as usize, channel, state);
    dev.build_output_stream::<T, _, _>(
        config,
        move |data: &mut [T], _| cb(data),
        move |_| errored.store(true, Ordering::Relaxed),
        None,
    )
    .map_err(|e| AudioError::Backend(e.to_string()))
}

/// What an input stream feeds.
struct InputIo {
    producer: rtrb::Producer<f32>,
    channel: usize,
    pushed: Arc<AtomicUsize>,
    overflowed: Arc<AtomicBool>,
}

/// A started-or-ready stream of either kind.
enum Stream {
    Cpal(cpal::Stream),
    #[cfg(target_os = "linux")]
    Pw(crate::alsa_stream::AlsaStream),
}

impl Stream {
    fn play(&mut self) -> Result<()> {
        match self {
            Self::Cpal(s) => s.play().map_err(|e| AudioError::Backend(e.to_string())),
            #[cfg(target_os = "linux")]
            Self::Pw(s) => s.play(),
        }
    }
    fn is_pw(&self) -> bool {
        !matches!(self, Self::Cpal(_))
    }
    fn stop(self) {
        if let Self::Cpal(s) = &self {
            let _ = s.pause();
        }
        drop(self);
    }
}

/// An opened stream, its real rate and channel count.
struct Opened {
    stream: Stream,
    rate: u32,
    channels: u16,
}

#[cfg(target_os = "linux")]
fn pw_node<'a>(g: &'a PwGraph, name: &str, node: &str) -> Result<&'a pipewire::PwNode> {
    g.node(node)
        .filter(|n| n.is_hardware())
        .ok_or_else(|| AudioError::DeviceNotFound(name.to_string()))
}

fn open_input(
    graph: Option<&PwGraph>,
    name: &str,
    rate: u32,
    io: InputIo,
    errored: Arc<AtomicBool>,
) -> Result<Opened> {
    if let Some(node) = pipewire::node_of(name) {
        #[cfg(target_os = "linux")]
        if let Some(g) = graph {
            let n = pw_node(g, name, node)?;
            let rate = pipewire::native_rate(g, rate);
            let (pcm, ch) = crate::alsa_stream::open(node, true, rate, n.channels)?;
            let cb = input_cb::<f32>(
                ch as usize,
                io.channel,
                io.producer,
                io.pushed,
                io.overflowed,
            );
            let s = crate::alsa_stream::AlsaStream::input(pcm, ch, Box::new(cb), errored);
            return Ok(Opened {
                stream: Stream::Pw(s),
                rate,
                channels: ch,
            });
        }
        let _ = (graph, node);
        return Err(AudioError::DeviceNotFound(name.to_string()));
    }
    let host = cpal::default_host();
    let dev = find_retry(&host, name, true)?;
    let (sup, got) = pick_config(&dev, true, rate, 1)?;
    let cfg: cpal::StreamConfig = sup.clone().into();
    let stream = match sup.sample_format() {
        cpal::SampleFormat::F32 => build_input::<f32>(&dev, &cfg, io, errored),
        cpal::SampleFormat::I16 => build_input::<i16>(&dev, &cfg, io, errored),
        cpal::SampleFormat::U16 => build_input::<u16>(&dev, &cfg, io, errored),
        cpal::SampleFormat::I32 => build_input::<i32>(&dev, &cfg, io, errored),
        cpal::SampleFormat::F64 => build_input::<f64>(&dev, &cfg, io, errored),
        f => Err(AudioError::Backend(format!(
            "unsupported input sample format {f:?}"
        ))),
    }?;
    Ok(Opened {
        stream: Stream::Cpal(stream),
        rate: got,
        channels: sup.channels(),
    })
}

fn open_output(
    graph: Option<&PwGraph>,
    name: &str,
    rate: u32,
    channel: usize,
    state: OutputState,
    errored: Arc<AtomicBool>,
) -> Result<Opened> {
    let min_ch = (channel + 1).min(u16::MAX as usize) as u16;
    if let Some(node) = pipewire::node_of(name) {
        #[cfg(target_os = "linux")]
        if let Some(g) = graph {
            let n = pw_node(g, name, node)?;
            let rate = pipewire::native_rate(g, rate);
            let (pcm, ch) = crate::alsa_stream::open(node, false, rate, n.channels.max(min_ch))?;
            let cb = output_cb::<f32>(ch as usize, channel, state);
            let s = crate::alsa_stream::AlsaStream::output(pcm, ch, Box::new(cb), errored);
            return Ok(Opened {
                stream: Stream::Pw(s),
                rate,
                channels: ch,
            });
        }
        let _ = (graph, node);
        return Err(AudioError::DeviceNotFound(name.to_string()));
    }
    let host = cpal::default_host();
    let dev = find_retry(&host, name, false)?;
    let (sup, got) = pick_config(&dev, false, rate, min_ch)?;
    let cfg: cpal::StreamConfig = sup.clone().into();
    let stream = match sup.sample_format() {
        cpal::SampleFormat::F32 => build_output::<f32>(&dev, &cfg, state, channel, errored),
        cpal::SampleFormat::I16 => build_output::<i16>(&dev, &cfg, state, channel, errored),
        cpal::SampleFormat::U16 => build_output::<u16>(&dev, &cfg, state, channel, errored),
        cpal::SampleFormat::I32 => build_output::<i32>(&dev, &cfg, state, channel, errored),
        cpal::SampleFormat::F64 => build_output::<f64>(&dev, &cfg, state, channel, errored),
        f => Err(AudioError::Backend(format!(
            "unsupported output sample format {f:?}"
        ))),
    }?;
    Ok(Opened {
        stream: Stream::Cpal(stream),
        rate: got,
        channels: sup.channels(),
    })
}

/// `(node, is_capture)` of each PipeWire device among `(name, is_capture)`.
fn expected<'a>(names: &[(&'a str, bool)]) -> Vec<(&'a str, bool)> {
    names
        .iter()
        .filter_map(|&(n, input)| pipewire::node_of(n).map(|node| (node, input)))
        .collect()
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

struct Flags {
    pushed: Arc<AtomicUsize>,
    errored: Arc<AtomicBool>,
    overflowed: Arc<AtomicBool>,
    silent: Arc<AtomicBool>,
}

impl Flags {
    fn new() -> Self {
        Self {
            pushed: Arc::new(AtomicUsize::new(0)),
            errored: Arc::new(AtomicBool::new(false)),
            overflowed: Arc::new(AtomicBool::new(false)),
            silent: Arc::new(AtomicBool::new(false)),
        }
    }
    fn input_io(&self, producer: rtrb::Producer<f32>, channel: usize) -> InputIo {
        InputIo {
            producer,
            channel,
            pushed: self.pushed.clone(),
            overflowed: self.overflowed.clone(),
        }
    }
    fn output_state(
        &self,
        consumer: rtrb::Consumer<f32>,
        ceiling_dbfs: f64,
        stop: crate::StopHandle,
    ) -> OutputState {
        OutputState {
            consumer,
            safety: SafetyProcessor::new(ceiling_dbfs, stop),
            scratch: vec![0.0; SCRATCH],
            silent: self.silent.clone(),
        }
    }
    fn check_overflow(&self) -> Result<()> {
        if self.overflowed.load(Ordering::Relaxed) {
            return Err(AudioError::Backend(
                "capture ring buffer overflowed (samples dropped)".into(),
            ));
        }
        Ok(())
    }
}

impl CpalBackend {
    /// Start `streams` in order (capture first). For PipeWire streams,
    /// before any sound but silence plays: require every stream to link
    /// straight to its chosen hardware node at 100 % volume, else refuse.
    fn start(&self, streams: &mut [&mut Stream], expect: &[(&str, bool)]) -> Result<()> {
        for s in streams.iter_mut() {
            s.play()?;
        }
        if streams.iter().any(|s| s.is_pw()) {
            pipewire::verify_streams(self.detect, expect).map_err(AudioError::NotDirect)?;
        }
        Ok(())
    }

    /// After a run, while the streams are still open: the route must not
    /// have changed (a router can move a stream mid-run).
    fn recheck(&self, expect: &[(&str, bool)]) -> Result<()> {
        if expect.is_empty() {
            return Ok(());
        }
        pipewire::recheck_streams(self.detect, expect).map_err(AudioError::NotDirect)
    }

    /// With effects on the default route, the Devices-page note is shown
    /// only once a short silent play-and-record has verified that our
    /// streams go around them.
    fn verified_note(&self, g: &PwGraph, devs: &[DeviceInfo]) -> Option<String> {
        if !self.probe {
            return None;
        }
        let note = g.effects_note()?;
        let mic = devs
            .iter()
            .filter(|d| d.is_input)
            .max_by_key(|d| (d.is_measurement_mic, d.is_default_input))?;
        let spk = devs
            .iter()
            .filter(|d| d.is_output)
            .max_by_key(|d| d.is_default_output)?;
        let mut req = PlayRecordRequest::new(vec![0.0; 480], 48_000);
        req.pre_roll_samples = 480;
        req.tail_samples = 480;
        req.allow_rate_mismatch = true;
        self.play_record(&spk.name, &mic.name, req)
            .ok()
            .map(|_| note)
    }
}

impl Backend for CpalBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let (devs, note) = match (self.detect)() {
            Some(g) => {
                let devs = g.devices();
                let note = self.verified_note(&g, &devs);
                (Ok(devs), note)
            }
            None => ((self.raw_devices)(), None),
        };
        if let Ok(mut n) = self.note.lock() {
            *n = note;
        }
        devs
    }

    fn effects_note(&self) -> Option<String> {
        self.note.lock().ok().and_then(|n| n.clone())
    }

    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture> {
        let graph = self.graph_for(&[output_name, input_name])?;
        let flags = Flags::new();
        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        let (mut out_prod, out_cons) = rtrb::RingBuffer::<f32>::new(OUTPUT_RING);
        let input = open_input(
            graph.as_ref(),
            input_name,
            req.sample_rate,
            flags.input_io(in_prod, req.input_channel),
            flags.errored.clone(),
        )?;
        let output = open_output(
            graph.as_ref(),
            output_name,
            req.sample_rate,
            req.output_channel,
            flags.output_state(out_cons, req.ceiling_dbfs, req.stop.clone()),
            flags.errored.clone(),
        )?;
        let (in_rate, out_rate) = (input.rate, output.rate);
        // Refuse to make any sound at all on a rate mismatch.
        check_rates(req.sample_rate, in_rate, out_rate, req.allow_rate_mismatch)?;
        if req.output_channel >= output.channels as usize {
            return Err(AudioError::ChannelOutOfRange {
                channel: req.output_channel,
                channels: output.channels as usize,
            });
        }
        let (mut in_stream, mut out_stream) = (input.stream, output.stream);
        let expect = expected(&[(input_name, true), (output_name, false)]);
        // Capture starts before playback; only silence plays until the
        // route is verified and the pre-roll is captured.
        self.start(&mut [&mut in_stream, &mut out_stream], &expect)?;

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
        let result = loop {
            if flags.errored.load(Ordering::Relaxed) {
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
                if flags.silent.load(Ordering::Relaxed) {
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
                if fed >= req.stimulus.len() && samples.len() >= start + after_start {
                    break Ok(());
                }
            }
            std::thread::sleep(CONTROLLER_POLL);
        };
        let result = result.and_then(|()| self.recheck(&expect));
        out_stream.stop();
        in_stream.stop();
        result?;
        flags.check_overflow()?;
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
        let graph = self.graph_for(&[output_name, input_name])?;
        let flags = Flags::new();
        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        let (mut out_prod, out_cons) = rtrb::RingBuffer::<f32>::new(OUTPUT_RING);
        let input = open_input(
            graph.as_ref(),
            input_name,
            req.sample_rate,
            flags.input_io(in_prod, req.input_channel),
            flags.errored.clone(),
        )?;
        let output = open_output(
            graph.as_ref(),
            output_name,
            req.sample_rate,
            req.output_channel,
            flags.output_state(out_cons, req.ceiling_dbfs, req.stop.clone()),
            flags.errored.clone(),
        )?;
        check_rates(
            req.sample_rate,
            input.rate,
            output.rate,
            req.allow_rate_mismatch,
        )?;
        if req.output_channel >= output.channels as usize {
            return Err(AudioError::ChannelOutOfRange {
                channel: req.output_channel,
                channels: output.channels as usize,
            });
        }
        if req.loop_samples.is_empty() {
            return Ok(());
        }
        let (mut in_stream, mut out_stream) = (input.stream, output.stream);
        let expect = expected(&[(input_name, true), (output_name, false)]);
        let loop_f32: Vec<f32> = req.loop_samples.iter().map(|&s| s as f32).collect();
        let mut at = 0usize;
        let pw = in_stream.is_pw() || out_stream.is_pw();
        if !pw {
            // Prime the ring so the first callback never underruns.
            while out_prod.push(loop_f32[at]).is_ok() {
                at = (at + 1) % loop_f32.len();
            }
        }
        // PipeWire streams play silence until the route is verified; the
        // loop is fed only afterwards.
        self.start(&mut [&mut in_stream, &mut out_stream], &expect)?;

        let mut chunk: Vec<f64> = Vec::with_capacity(8192);
        let result = loop {
            if flags.errored.load(Ordering::Relaxed) {
                break Err(AudioError::Backend("audio stream reported an error".into()));
            }
            chunk.clear();
            drain(&mut in_cons, &mut chunk);
            if !chunk.is_empty() {
                on_chunk(&chunk);
            }
            if req.stop.is_stopped() {
                if flags.silent.load(Ordering::Relaxed) {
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
        let result = result.and_then(|()| self.recheck(&expect));
        out_stream.stop();
        in_stream.stop();
        result?;
        flags.check_overflow()
    }

    fn record(&self, input_name: &str, req: RecordRequest) -> Result<Capture> {
        let graph = self.graph_for(&[input_name])?;
        let flags = Flags::new();
        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        // No output stream is opened by this path.
        let input = open_input(
            graph.as_ref(),
            input_name,
            req.sample_rate,
            flags.input_io(in_prod, req.input_channel),
            flags.errored.clone(),
        )?;
        let in_rate = input.rate;
        check_rates(req.sample_rate, in_rate, in_rate, req.allow_rate_mismatch)?;
        let mut in_stream = input.stream;
        let expect = expected(&[(input_name, true)]);
        self.start(&mut [&mut in_stream], &expect)?;

        let target = (req.samples as f64 * in_rate as f64 / req.sample_rate as f64) as usize;
        let mut samples: Vec<f64> = Vec::with_capacity(target + in_rate as usize);
        let deadline = Instant::now()
            + Duration::from_secs_f64(req.samples as f64 / req.sample_rate as f64)
            + TIMEOUT_SLACK;
        let mut stopped = false;
        let result = loop {
            if flags.errored.load(Ordering::Relaxed) {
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
        let result = result.and_then(|()| self.recheck(&expect));
        in_stream.stop();
        result?;
        flags.check_overflow()?;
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

#[cfg(test)]
mod tests {
    use super::*;

    const DUMP: &str = include_str!("../tests/fixtures/pw-dump-easyeffects.json");

    fn pw() -> Option<PwGraph> {
        pipewire::parse_dump(DUMP).ok()
    }
    fn g_has_effects() -> bool {
        pw().unwrap().effects_note().is_some()
    }
    fn none() -> Option<PwGraph> {
        None
    }
    fn raw_alsa() -> Result<Vec<DeviceInfo>> {
        let mut d = crate::FakeBackend::delay_gain(0, 1.0).devices()?;
        d[0].name = "front:CARD=PCH,DEV=0".into();
        Ok(d)
    }
    fn raw_never() -> Result<Vec<DeviceInfo>> {
        panic!("raw ALSA devices must not be opened while PipeWire runs")
    }

    /// No sound server: the raw ALSA list is used, and there is no effects
    /// note.
    #[test]
    fn falls_back_to_raw_alsa_without_a_sound_server() {
        let be = CpalBackend::with_detection(none, raw_alsa);
        let devs = be.devices().unwrap();
        assert_eq!(devs[0].name, "front:CARD=PCH,DEV=0");
        assert_eq!(be.effects_note(), None);
        // A PipeWire id cannot be opened without the server.
        let err = be
            .record(
                "pipewire:NODE=alsa_input.x",
                RecordRequest::seconds(0.01, 48_000),
            )
            .unwrap_err();
        assert!(matches!(err, AudioError::Backend(_)), "{err:?}");
    }

    /// PipeWire running: only its hardware nodes are listed, raw ALSA is
    /// never touched, and the EasyEffects note is set.
    #[test]
    fn pipewire_lists_hardware_nodes_only() {
        let be = CpalBackend::with_detection(pw, raw_never);
        let devs = be.devices().unwrap();
        assert!(
            devs.iter()
                .all(|d| d.name.starts_with(pipewire::NODE_PREFIX))
        );
        // EasyEffects is in the graph, but nothing verified the bypass, so
        // the note is not shown.
        assert!(g_has_effects());
        assert_eq!(be.effects_note(), None);
        // A node that is not a hardware node is refused before any open.
        let err = be
            .record(
                "pipewire:NODE=easyeffects_source",
                RecordRequest::seconds(0.01, 48_000),
            )
            .unwrap_err();
        assert_eq!(
            err,
            AudioError::DeviceNotFound("pipewire:NODE=easyeffects_source".into())
        );
    }
}
