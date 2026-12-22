//! Real hardware backend on cpal (and, under PipeWire, on PipeWire nodes).
//!
//! Routing: when a PipeWire server is running, devices are PipeWire's
//! hardware nodes and each stream opens the ALSA `pipewire` PCM aimed at its
//! node, pinned there (see [`crate::pipewire`]); raw ALSA `hw:`/`front:`
//! devices are never opened then. Only with no sound server do we enumerate
//! and open raw ALSA devices through cpal. On CoreAudio and WASAPI devices
//! open directly by name and direction; there is no graph to check there, so
//! a run only proves the devices are still present at the rate it used.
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
use crate::device::{enumerate_devices, find_device, only_one, pick_config};
use crate::pipewire::{self, GraphSource, PwGraph, Server};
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
/// How long after a stream error the route watch may take to see a device go.
const UNPLUG_SEEN: Duration = Duration::from_secs(1);
const TIMEOUT_SLACK: Duration = Duration::from_secs(10);

/// The longest ring a PipeWire stream may have (frames).
#[cfg(target_os = "linux")]
const PW_RING_FRAMES: usize = crate::alsa_stream::MAX_BUFFER_FRAMES;
#[cfg(not(target_os = "linux"))]
const PW_RING_FRAMES: usize = 0;

/// How often a running stream's route is checked again while it plays.
const RECHECK_EVERY: Duration = Duration::from_secs(2);

/// Callbacks a PipeWire stream thread calls with interleaved `f32`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) enum PwCb {
    Input(InputCb),
    Output(OutputCb, crate::StopHandle),
}
type InputCb = Box<dyn FnMut(&[f32]) + Send>;
type OutputCb = Box<dyn FnMut(&mut [f32]) + Send>;

/// Builds a stream's callback once its real channel count is known.
type MakeCb<'a> = Box<dyn FnOnce(u16) -> PwCb + 'a>;

/// Opens a PipeWire stream on `node` (capture if `input`) at exactly `rate`
/// with at least `channels` channels; returns it and its channel count.
type PwOpen = fn(&str, bool, u32, u16, MakeCb<'_>, Arc<AtomicBool>) -> Result<(Stream, u16)>;

#[cfg(target_os = "linux")]
fn real_pw_open(
    node: &str,
    input: bool,
    rate: u32,
    channels: u16,
    make: MakeCb<'_>,
    errored: Arc<AtomicBool>,
) -> Result<(Stream, u16)> {
    let (pcm, ch) = crate::alsa_stream::open(node, input, rate, channels)?;
    let s = crate::alsa_stream::AlsaStream::new(pcm, ch, make(ch), errored);
    Ok((Stream::Pw(s), ch))
}

#[cfg(not(target_os = "linux"))]
fn real_pw_open(
    node: &str,
    _: bool,
    _: u32,
    _: u16,
    _: MakeCb<'_>,
    _: Arc<AtomicBool>,
) -> Result<(Stream, u16)> {
    Err(AudioError::DeviceNotFound(node.to_string()))
}

/// The real backend. `source` reads the sound server (stubbed in tests);
/// `raw_devices` lists raw ALSA devices for the no-server fallback.
pub struct CpalBackend {
    source: Arc<dyn GraphSource>,
    raw_devices: fn() -> Result<Vec<DeviceInfo>>,
    pw_open: PwOpen,
    recheck_every: Duration,
    note: Mutex<Option<String>>,
    listen_warning: Mutex<Option<String>>,
    checked_mics: Mutex<Vec<String>>,
    /// Run the silent route probe behind the Devices-page note (off for
    /// stubbed backends, which must never open real devices).
    probe: bool,
}

impl CpalBackend {
    pub fn new() -> Self {
        pipewire::prepare_env_once();
        Self {
            probe: true,
            ..Self::with_detection(Arc::new(pipewire::LivePipeWire), enumerate_devices)
        }
    }

    /// A backend with its sound-server source and raw-device listing
    /// replaced (for tests of the routing choice). It never runs the route
    /// probe, so it never shows the effects note.
    pub fn with_detection(
        source: Arc<dyn GraphSource>,
        raw_devices: fn() -> Result<Vec<DeviceInfo>>,
    ) -> Self {
        Self {
            source,
            raw_devices,
            pw_open: real_pw_open,
            recheck_every: RECHECK_EVERY,
            note: Mutex::new(None),
            listen_warning: Mutex::new(None),
            checked_mics: Mutex::default(),
            probe: false,
        }
    }

    /// The same backend with the in-run route watcher's recheck period
    /// replaced. For real-device measurement tests only (comparing a run
    /// with and without the watcher); the app always uses the default.
    #[doc(hidden)]
    #[must_use]
    pub fn with_recheck_every(mut self, every: Duration) -> Self {
        self.recheck_every = every;
        self
    }

    /// The graph to open `names` in, or `None` for raw ALSA (only with no
    /// sound server at all, and only for direct sound-card devices) and for
    /// CoreAudio or WASAPI devices of the right direction. A server that
    /// cannot be read refuses. `names` are `(name, is_capture)`.
    fn graph_for(&self, names: &[(&str, bool)]) -> Result<Option<PwGraph>> {
        let all_pw = names.iter().all(|(n, _)| pipewire::node_of(n).is_some());
        let server = self.source.snapshot();
        if let Some(problem) = self.source.startup_problem(&server) {
            return Err(AudioError::NotDirect(problem));
        }
        match server {
            Server::Graph(g) if all_pw => Ok(Some(g)),
            Server::Graph(_) => Err(AudioError::NotDirect(pipewire::NOT_HARDWARE.into())),
            Server::Unverifiable => Err(AudioError::NotDirect(pipewire::CANNOT_VERIFY.into())),
            Server::None if names.iter().any(|(n, _)| pipewire::node_of(n).is_some()) => Err(
                AudioError::NotDirect("PipeWire stopped. Start the PipeWire and WirePlumber services, then press Try again.".into()),
            ),
            Server::Native => {
                let devices = (self.raw_devices)()?;
                for &(name, input) in names {
                    Self::native_device(&devices, name, input)?;
                }
                Ok(None)
            }
            Server::None if names.iter().all(|(n, _)| crate::device::is_card_pcm(n)) => Ok(None),
            Server::None => Err(AudioError::NotDirect(pipewire::NOT_HARDWARE.into())),
        }
    }
}

impl CpalBackend {
    /// The one CoreAudio or WASAPI device called `name` with this direction.
    fn native_device<'a>(
        devices: &'a [DeviceInfo],
        name: &str,
        input: bool,
    ) -> Result<&'a DeviceInfo> {
        let hits = devices
            .iter()
            .filter(|d| d.name == name && d.has(input))
            .collect();
        only_one(hits, name, input)
    }

    /// Which microphones have a volume PipeWire reports. Level asks on the UI
    /// thread, so the device scan notes it; each stream verifies it again on
    /// opening, before any sound can play.
    fn note_checked_mics(&self, server: &Server) {
        if let Ok(mut names) = self.checked_mics.lock() {
            names.clear();
            if let Server::Graph(g) = server {
                for n in &g.nodes {
                    if n.media_class == "Audio/Source" && n.is_hardware() && n.gain_reported() {
                        names.push(pipewire::device_id(&n.name));
                    }
                }
            }
        }
    }

    /// After a CoreAudio or WASAPI run: each `(name, is_capture, rate)` must
    /// still be there at the rate it was opened at, else the result is
    /// thrown away. Says nothing about the route, which neither reports.
    fn native_unchanged(&self, used: &[(&str, bool, u32)]) -> Result<()> {
        if self.source.snapshot() != Server::Native {
            return Ok(());
        }
        let devices = (self.raw_devices)()?;
        let same = |&(name, input, rate): &(&str, bool, u32)| {
            let now = Self::native_device(&devices, name, input);
            now.is_ok_and(|d| d.default_config(input).map(|c| c.sample_rate) == Some(rate))
        };
        if used.iter().all(same) {
            return Ok(());
        }
        Err(AudioError::NotDirect(pipewire::DEVICE_CHANGED.into()))
    }
}

/// `(hardware node id, is_capture)` of each PipeWire device among
/// `(name, is_capture)`, resolved once at open: the route guard compares
/// node ids, never names.
fn expected(graph: Option<&PwGraph>, names: &[(&str, bool)]) -> Result<Vec<(u64, bool)>> {
    let Some(g) = graph else {
        return Ok(Vec::new());
    };
    names
        .iter()
        .map(|&(n, input)| {
            let node = pipewire::node_of(n).ok_or_else(|| AudioError::DeviceNotFound(n.into()))?;
            pw_node(g, n, node).map(|hw| (hw.id, input))
        })
        .collect()
}

/// A route-guard refusal as the error the person sees: the plain message,
/// then a `Details:` line with the exact cause.
fn refused(r: pipewire::Refusal) -> AudioError {
    AudioError::NotDirect(r.to_user_text())
}

/// The refusal when the route watcher stopped on its own mid-run.
fn watch_stopped() -> String {
    format!(
        "{}\nDetails: route watcher stopped during the run",
        pipewire::CHECK_FAILED
    )
}

/// Watches the route on its own thread while a run plays (never on the
/// audio thread); the controller polls [`Self::failed`] and stops the
/// sound at once on a change. With a live server it keeps one
/// `pw-dump --monitor` open and reads a full snapshot only when our
/// streams, their links or the hardware nodes change (plus once when
/// armed): it never polls the server and never sets any volume during a
/// run. A source that cannot monitor is polled every `every`.
struct RouteWatch {
    stop: Arc<AtomicBool>,
    armed: Arc<AtomicBool>,
    failed: Arc<Mutex<Option<String>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The sound server's dropout counters for our streams and the
    /// hardware nodes (sweeps only).
    xruns: Option<Arc<pipewire::XrunWatch>>,
}

/// The start of every dropout error: a sweep with a dropout is spoiled and
/// the spot engine takes it again.
pub const DROPOUT: &str = "the sound dropped out for a moment (the computer was busy)";

/// How often the heartbeat checks that the monitor still delivers, and
/// how long its echo may take (measured ~8 ms idle).
const HEARTBEAT_EVERY: Duration = Duration::from_millis(2500);
const HEARTBEAT_ECHO: Duration = Duration::from_millis(1500);

/// How long the monitor may take to read the graph the first time.
const MONITOR_READY: Duration = Duration::from_secs(5);

impl RouteWatch {
    /// Start watching (before the sound starts); judging begins at
    /// [`Self::arm`].
    fn start(
        src: Arc<dyn GraphSource>,
        expect: &[(u64, bool)],
        routes: &pipewire::CardRoutes,
        every: Duration,
        sweep: bool,
        full_mic: bool,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let armed = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(Mutex::new(None));
        let xruns = (sweep && !expect.is_empty())
            .then(|| src.xruns())
            .flatten()
            .map(Arc::new);
        let thread = (!expect.is_empty()).then(|| {
            let hw: Vec<u64> = expect.iter().map(|e| e.0).collect();
            let monitor = src.monitor(std::process::id(), &hw);
            let (stop, armed, failed, expect, routes, xr) = (
                stop.clone(),
                armed.clone(),
                failed.clone(),
                expect.to_vec(),
                routes.clone(),
                xruns.clone(),
            );
            std::thread::spawn(move || {
                let mut first = true;
                let check = || {
                    let ours = pipewire::recheck_streams(&*src, &expect, &routes, full_mic)
                        .map_err(|r| r.to_user_text())?;
                    // The first check names our streams: count their
                    // dropouts (and the hardware nodes') from here on.
                    if std::mem::take(&mut first)
                        && let Some(x) = &xr
                    {
                        x.watch(&[ours, hw.clone()].concat());
                    }
                    Ok(())
                };
                let outcome = match monitor {
                    Some(mut m) => watch_monitor(&mut m, &stop, &armed, check),
                    None => watch_poll(every, &stop, &armed, check),
                };
                if let Err(m) = outcome
                    && let Ok(mut f) = failed.lock()
                {
                    *f = Some(m);
                }
            })
        });
        Self {
            stop,
            armed,
            failed,
            thread,
            xruns,
        }
    }

    /// A cancelled run has no result to certify. Let an in-flight graph
    /// read and the monitor processes finish off the stop path.
    fn cancel(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.take();
    }

    /// A sound-server dropout seen so far in this sweep, as an error.
    fn dropout(&self) -> Option<AudioError> {
        let x = self.xruns.as_ref()?;
        x.spoiled().map(Self::xrun_error)
    }

    /// After a sweep: wait for the server's counters read after it.
    fn finish(&self) -> Option<AudioError> {
        let x = self.xruns.as_ref()?;
        x.finish().map(Self::xrun_error)
    }

    fn xrun_error(reason: String) -> AudioError {
        if reason.starts_with("sound server dropout") {
            AudioError::Backend(format!("{DROPOUT}: {reason}"))
        } else {
            Self::monitor_unavailable()
        }
    }

    fn monitor_unavailable() -> AudioError {
        AudioError::NotDirect("Flatfield couldn't check for dropouts with pw-top. Check that PipeWire is running with its profiler enabled, then press Try again.".into())
    }

    /// The route was verified and the run starts now: begin judging.
    fn arm(&self) {
        self.armed.store(true, Ordering::Relaxed);
    }

    /// The refusal, if the route changed, or if the watcher itself stopped
    /// (exited or panicked) before being told to: an unwatched run never
    /// counts as checked.
    fn failed(&self) -> Option<String> {
        let f = match self.failed.lock() {
            Ok(f) => f.clone(),
            Err(_) => Some(watch_stopped()),
        };
        f.or_else(|| {
            let died = !self.stop.load(Ordering::Relaxed)
                && self
                    .thread
                    .as_ref()
                    .is_some_and(std::thread::JoinHandle::is_finished);
            died.then(watch_stopped)
        })
    }
}

/// The refusal when the monitor ended mid-run.
fn monitor_ended(why: &str) -> String {
    format!(
        "{}\nDetails: route monitor ended: {why}",
        pipewire::CHECK_FAILED
    )
}

/// Judge on every relevant change the monitor reports. `Ok` once told to
/// stop; `Err` with the refusal otherwise. Every [`HEARTBEAT_EVERY`] it
/// starts a heartbeat client whose echo must come back within
/// [`HEARTBEAT_ECHO`], so a monitor that stays alive but stops delivering
/// stops the run at once instead of at the end-of-run check.
fn watch_monitor(
    m: &mut pipewire::GraphMonitor,
    stop: &AtomicBool,
    armed: &AtomicBool,
    mut check: impl FnMut() -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    use pipewire::Change;
    let t0 = Instant::now();
    let tick = Duration::from_millis(10);
    // Ready = the first list was read and the echo of a heartbeat started
    // after it came back: everything before it has been printed.
    let mut listed = false;
    let mut ready = false;
    let mut pending: Option<(u32, Instant)> = None;
    while !(ready && armed.load(Ordering::Relaxed)) {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        match m.next(tick) {
            Some(Change::Ready) => {
                listed = true;
                match m.ping().map_err(|e| monitor_ended(&e))? {
                    Some(p) => pending = Some((p, Instant::now())),
                    None => ready = true,
                }
            }
            Some(Change::Echo(p)) if listed && pending.is_some_and(|q| q.0 == p) => {
                pending = None;
                ready = true;
            }
            Some(Change::Ended(why)) => return Err(monitor_ended(&why)),
            Some(Change::Relevant | Change::Echo(_)) | None => {}
        }
        if !ready && t0.elapsed() > MONITOR_READY {
            return Err(monitor_ended("no first read in time"));
        }
    }
    // One full check now covers every change before the monitor's first
    // read; from here on each change is reported.
    check()?;
    let mut next_ping = Instant::now() + HEARTBEAT_EVERY;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if let Some((_, at)) = pending
            && at.elapsed() > HEARTBEAT_ECHO
        {
            return Err(monitor_ended(
                "monitor stopped delivering (no heartbeat echo)",
            ));
        }
        if pending.is_none() && Instant::now() >= next_ping {
            if let Some(p) = m.ping().map_err(|e| monitor_ended(&e))? {
                pending = Some((p, Instant::now()));
            }
            next_ping = Instant::now() + HEARTBEAT_EVERY;
        }
        let mut echo = |c: &Change| {
            if let Change::Echo(p) = c
                && pending.is_some_and(|q| q.0 == *p)
            {
                pending = None;
            }
        };
        match m.next(tick) {
            Some(Change::Relevant) => {
                // Take every change already queued, then check once.
                loop {
                    match m.next(Duration::ZERO) {
                        Some(Change::Ended(why)) => return Err(monitor_ended(&why)),
                        Some(c) => echo(&c),
                        None => break,
                    }
                }
                check()?;
            }
            Some(Change::Ended(why)) => return Err(monitor_ended(&why)),
            Some(c) => echo(&c),
            None => {}
        }
    }
}

/// Without a monitor: a full check every `every` once armed.
fn watch_poll(
    every: Duration,
    stop: &AtomicBool,
    armed: &AtomicBool,
    mut check: impl FnMut() -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    loop {
        let wake = Instant::now() + every;
        while Instant::now() < wake || !armed.load(Ordering::Relaxed) {
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        check()?;
    }
}

impl Drop for RouteWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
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
    rendered: Arc<AtomicUsize>,
    scratch: Vec<f32>,
    silent: Arc<AtomicBool>,
    /// Callbacks that found the ring empty while the run was live.
    underruns: Arc<std::sync::atomic::AtomicU64>,
    /// True once at least one sample has been popped (startup pre-fill doesn't count).
    primed: bool,
    /// Set once the capture loop finishes so teardown drain doesn't count.
    done: Arc<AtomicBool>,
    stop: crate::StopHandle,
    /// Live linear gain (f64 bits) for a loop and the loop samples played so far;
    /// `None` plays as given.
    gain: Option<(
        Arc<std::sync::atomic::AtomicU64>,
        Arc<std::sync::atomic::AtomicU64>,
    )>,
}

fn output_cb<T>(
    channels: usize,
    play: Vec<usize>,
    mut state: OutputState,
) -> impl FnMut(&mut [T]) + Send + 'static
where
    T: Sample + FromSample<f32>,
{
    move |data: &mut [T]| {
        let frames = data.len() / channels.max(1);
        let mut done = 0usize;
        let mut missed = false;
        let gain = state.gain.as_ref().map_or(1.0, |(g, _)| {
            f64::from_bits(g.load(Ordering::Relaxed)).clamp(0.0, 1.0) as f32
        });
        let mut popped = 0u64;
        while done < frames {
            let n = (frames - done).min(state.scratch.len());
            for slot in state.scratch[..n].iter_mut() {
                *slot = match state.consumer.pop() {
                    Ok(v) => {
                        state.primed = true;
                        popped += 1;
                        v
                    }
                    Err(_) => {
                        missed = true;
                        0.0
                    }
                } * gain;
            }
            // Ceiling, ramp-up and stop fade apply to every sample.
            state.safety.process(&mut state.scratch[..n]);
            for (i, frame) in data[(done * channels)..((done + n) * channels)]
                .chunks_exact_mut(channels.max(1))
                .enumerate()
            {
                for (ch, s) in frame.iter_mut().enumerate() {
                    // The same samples, at the same level, on every channel
                    // that plays.
                    *s = T::from_sample(if play.contains(&ch) {
                        state.scratch[i]
                    } else {
                        0.0
                    });
                }
            }
            done += n;
        }
        state.rendered.fetch_add(frames, Ordering::Relaxed);
        if let Some((_, played)) = &state.gain {
            played.fetch_add(popped, Ordering::Relaxed);
        }
        if missed && state.primed && !state.stop.is_stopped() && !state.done.load(Ordering::Relaxed)
        {
            state.underruns.fetch_add(1, Ordering::Relaxed);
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
    play: Vec<usize>,
    errored: Arc<AtomicBool>,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    let mut cb = output_cb::<T>(config.channels as usize, play, state);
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
pub(crate) enum Stream {
    Cpal(cpal::Stream),
    #[cfg(target_os = "linux")]
    Pw(crate::alsa_stream::AlsaStream),
    #[cfg(test)]
    Fake(tests::FakePw),
}

impl Stream {
    fn play(&mut self) -> Result<()> {
        match self {
            Self::Cpal(s) => s.play().map_err(|e| AudioError::Backend(e.to_string())),
            #[cfg(target_os = "linux")]
            Self::Pw(s) => s.play(),
            #[cfg(test)]
            Self::Fake(s) => s.play(),
        }
    }
    fn is_pw(&self) -> bool {
        !matches!(self, Self::Cpal(_))
    }
    fn stop(self) {
        #[cfg_attr(not(target_os = "linux"), allow(irrefutable_let_patterns))]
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
    // Held after the stream closes and the final device check has run.
    #[cfg(target_os = "macos")]
    _input_rate: Option<crate::mac_rate::InputRate>,
}

/// The one hardware node `node` names (by name, resolved to its id).
fn pw_node<'a>(g: &'a PwGraph, name: &str, node: &str) -> Result<&'a pipewire::PwNode> {
    g.hardware_node(node)
        .ok_or_else(|| AudioError::DeviceNotFound(name.to_string()))
}

/// The rate to open a PipeWire stream at; refuses when the graph's rate is
/// not known (it is never assumed).
fn pw_rate(g: &PwGraph, n: &pipewire::PwNode, rate: u32) -> Result<u32> {
    pipewire::native_rate(g, n, rate)
        .ok_or_else(|| AudioError::NotDirect(pipewire::RATE_UNKNOWN.into()))
}

fn open_input(
    pw_open: PwOpen,
    graph: Option<&PwGraph>,
    name: &str,
    rate: u32,
    io: InputIo,
    errored: Arc<AtomicBool>,
) -> Result<Opened> {
    if let Some(node) = pipewire::node_of(name) {
        let Some(g) = graph else {
            return Err(AudioError::DeviceNotFound(name.to_string()));
        };
        let n = pw_node(g, name, node)?;
        let rate = pw_rate(g, n, rate)?;
        let make: MakeCb<'_> = Box::new(move |ch| {
            PwCb::Input(Box::new(input_cb::<f32>(
                ch as usize,
                io.channel,
                io.producer,
                io.pushed,
                io.overflowed,
            )))
        });
        let (stream, ch) = pw_open(node, true, rate, n.channels, make, errored)?;
        return Ok(Opened {
            stream,
            rate,
            channels: ch,
            #[cfg(target_os = "macos")]
            _input_rate: None,
        });
    }
    pipewire::prepare_env_once();
    let host = cpal::default_host();
    let dev = find_retry(&host, name, true)?;
    let (sup, got) = pick_config(&dev, true, rate, 1)?;
    #[cfg(target_os = "macos")]
    let input_rate = crate::mac_rate::InputRate::save(name, got)?;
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
        #[cfg(target_os = "macos")]
        _input_rate: Some(input_rate),
    })
}

fn open_output(
    pw_open: PwOpen,
    graph: Option<&PwGraph>,
    name: &str,
    rate: u32,
    play: &[usize],
    state: OutputState,
    errored: Arc<AtomicBool>,
) -> Result<Opened> {
    let play = play.to_vec();
    let top = play.iter().copied().max().unwrap_or(0);
    let min_ch = (top + 1).min(u16::MAX as usize) as u16;
    if let Some(node) = pipewire::node_of(name) {
        let Some(g) = graph else {
            return Err(AudioError::DeviceNotFound(name.to_string()));
        };
        let n = pw_node(g, name, node)?;
        let rate = pw_rate(g, n, rate)?;
        let stop = state.stop.clone();
        let make: MakeCb<'_> = Box::new(move |ch| {
            PwCb::Output(Box::new(output_cb::<f32>(ch as usize, play, state)), stop)
        });
        let (stream, ch) = pw_open(node, false, rate, n.channels.max(min_ch), make, errored)?;
        return Ok(Opened {
            stream,
            rate,
            channels: ch,
            #[cfg(target_os = "macos")]
            _input_rate: None,
        });
    }
    pipewire::prepare_env_once();
    let host = cpal::default_host();
    let dev = find_retry(&host, name, false)?;
    let (sup, got) = pick_config(&dev, false, rate, min_ch)?;
    let cfg: cpal::StreamConfig = sup.clone().into();
    let stream = match sup.sample_format() {
        cpal::SampleFormat::F32 => build_output::<f32>(&dev, &cfg, state, play, errored),
        cpal::SampleFormat::I16 => build_output::<i16>(&dev, &cfg, state, play, errored),
        cpal::SampleFormat::U16 => build_output::<u16>(&dev, &cfg, state, play, errored),
        cpal::SampleFormat::I32 => build_output::<i32>(&dev, &cfg, state, play, errored),
        cpal::SampleFormat::F64 => build_output::<f64>(&dev, &cfg, state, play, errored),
        f => Err(AudioError::Backend(format!(
            "unsupported output sample format {f:?}"
        ))),
    }?;
    Ok(Opened {
        stream: Stream::Cpal(stream),
        rate: got,
        channels: sup.channels(),
        #[cfg(target_os = "macos")]
        _input_rate: None,
    })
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

/// Fill the output ring's free space from `samples`, handed over in one
/// step. Pushed one by one, a callback landing inside the first fill would
/// play the few samples there, run out, and count a dropout that never was.
fn fill_ring(ring: &mut rtrb::Producer<f32>, samples: impl IntoIterator<Item = f32>) -> usize {
    let free = ring.slots();
    ring.write_chunk_uninit(free)
        .map_or(0, |chunk| chunk.fill_from_iter(samples))
}

fn drain(consumer: &mut rtrb::Consumer<f32>, out: &mut Vec<f64>) {
    while let Ok(s) = consumer.pop() {
        out.push(s as f64);
    }
}

/// Check both callbacks on the controller thread. A working mic says
/// nothing about whether the playback stream is still being serviced.
struct Watchdog {
    last: Instant,
    input: usize,
    output: usize,
}

impl Watchdog {
    fn new() -> Self {
        Self {
            last: Instant::now(),
            input: 0,
            output: 0,
        }
    }

    fn check(&mut self, flags: &Flags, playback: bool) -> Result<()> {
        let input = flags.pushed.load(Ordering::Relaxed);
        let output = flags.rendered.load(Ordering::Relaxed);
        if input != self.input && (!playback || output != self.output) {
            self.input = input;
            self.output = output;
            self.last = Instant::now();
        } else if self.last.elapsed() > Duration::from_secs(1) {
            return Err(AudioError::Backend(
                "the sound system stopped responding".into(),
            ));
        }
        Ok(())
    }
}

struct Flags {
    pushed: Arc<AtomicUsize>,
    rendered: Arc<AtomicUsize>,
    errored: Arc<AtomicBool>,
    overflowed: Arc<AtomicBool>,
    silent: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl Flags {
    fn new() -> Self {
        Self {
            pushed: Arc::new(AtomicUsize::new(0)),
            rendered: Arc::new(AtomicUsize::new(0)),
            errored: Arc::new(AtomicBool::new(false)),
            overflowed: Arc::new(AtomicBool::new(false)),
            silent: Arc::new(AtomicBool::new(false)),
            done: Arc::new(AtomicBool::new(false)),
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
        underruns: Arc<std::sync::atomic::AtomicU64>,
        gain: Option<(
            Arc<std::sync::atomic::AtomicU64>,
            Arc<std::sync::atomic::AtomicU64>,
        )>,
    ) -> OutputState {
        OutputState {
            gain,
            consumer,
            underruns,
            primed: false,
            done: self.done.clone(),
            stop: stop.clone(),
            safety: SafetyProcessor::new(ceiling_dbfs, stop),
            rendered: self.rendered.clone(),
            scratch: vec![0.0; SCRATCH],
            silent: self.silent.clone(),
        }
    }
    fn check_overflow(&self) -> Result<()> {
        if self.overflowed.load(Ordering::Relaxed) {
            return Err(AudioError::Backend(format!(
                "{DROPOUT}: capture ring buffer overflowed (samples dropped)"
            )));
        }
        Ok(())
    }
}

impl CpalBackend {
    /// Start `streams` in order (capture first). For PipeWire streams,
    /// before any sound but silence plays: require every stream to link
    /// straight to its chosen hardware node at 100 % volume, else refuse.
    fn start(
        &self,
        streams: &mut [&mut Stream],
        expect: &[(u64, bool)],
        full_mic: bool,
    ) -> Result<()> {
        for s in streams.iter_mut() {
            s.play()?;
        }
        if streams.iter().any(|s| s.is_pw()) {
            pipewire::verify_streams(&*self.source, expect, full_mic).map_err(refused)?;
        }
        Ok(())
    }

    /// After a run, while the streams are still open: the route and our
    /// full volume must not have changed (a router can move a stream
    /// mid-run).
    fn recheck(
        &self,
        expect: &[(u64, bool)],
        routes: &pipewire::CardRoutes,
        used: &[(&str, bool, u32)],
        full_mic: bool,
    ) -> Result<()> {
        if expect.is_empty() {
            return self.native_unchanged(used);
        }
        pipewire::recheck_streams(&*self.source, expect, routes, full_mic)
            .map(|_| ())
            .map_err(refused)
    }

    /// Recheck the route every few seconds while a run plays.
    /// The first of `names` that is no longer the node `expect` found for it.
    fn gone(&self, expect: &[(u64, bool)], names: &[(&str, bool)]) -> Option<String> {
        let g = self.source.snapshot().graph()?;
        names
            .iter()
            .zip(expect)
            .find(|((n, _), (id, _))| {
                pipewire::node_of(n)
                    .and_then(|node| pw_node(&g, n, node).ok())
                    .is_none_or(|hw| hw.id != *id)
            })
            .map(|((n, _), _)| (*n).to_string())
    }

    fn watch(
        &self,
        expect: &[(u64, bool)],
        routes: &pipewire::CardRoutes,
        sweep: bool,
        full_mic: bool,
    ) -> RouteWatch {
        RouteWatch::start(
            self.source.clone(),
            expect,
            routes,
            self.recheck_every,
            sweep,
            full_mic,
        )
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
    /// Only a PipeWire microphone: every run checks its source is unmuted and at
    /// 100 % ([`pipewire::verify_streams`]). Raw ALSA, CoreAudio and WASAPI read
    /// no input volume, so a calibrated loudness is not trusted there.
    fn checks_mic_volume(&self, input_name: &str) -> bool {
        self.checked_mics
            .lock()
            .is_ok_and(|names| names.iter().any(|n| n == input_name))
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let server = self.source.snapshot();
        let problem = self.source.startup_problem(&server);
        self.note_checked_mics(&server);
        let (devs, note) = match (server, problem) {
            (_, Some(problem)) => (Err(AudioError::NotDirect(problem)), None),
            (Server::Graph(g), None) => {
                let devs = g.devices();
                if let Ok(mut w) = self.listen_warning.lock() {
                    *w = crate::listen::detect_effects_warning(&g);
                }
                let note = self.verified_note(&g, &devs);
                (Ok(devs), note)
            }
            // A sound server we cannot read: list nothing, measure nothing.
            (Server::Unverifiable, None) => (
                Err(AudioError::NotDirect(pipewire::CANNOT_VERIFY.into())),
                None,
            ),
            (Server::Native, None) => ((self.raw_devices)(), None),
            // No sound server: direct sound-card devices only, never the
            // system default or a mixing/plugin PCM.
            (Server::None, None) => (
                (self.raw_devices)().map(|d| {
                    d.into_iter()
                        .filter(|d| crate::device::is_card_pcm(&d.name))
                        .collect()
                }),
                None,
            ),
        };
        if let Ok(mut n) = self.note.lock() {
            *n = note;
        }
        devs
    }

    /// PipeWire lists from its graph, opening nothing (so no effects probe
    /// either). Raw sound cards skip a busy device, so those wait.
    fn devices_beside_sound(&self) -> Option<Result<Vec<DeviceInfo>>> {
        // Whatever the server answers, the answer comes now: an error ends the
        // sound (N4). CoreAudio, WASAPI and raw cards wait for the lock; there a
        // device that goes away fails its stream, which ends the sound.
        let server = self.source.snapshot();
        if let Some(problem) = self.source.startup_problem(&server) {
            return Some(Err(AudioError::NotDirect(problem)));
        }
        self.note_checked_mics(&server);
        match server {
            Server::Graph(g) => Some(Ok(g.devices())),
            Server::Unverifiable => {
                Some(Err(AudioError::NotDirect(pipewire::CANNOT_VERIFY.into())))
            }
            Server::Native | Server::None => None,
        }
    }

    fn effects_note(&self) -> Option<String> {
        self.note.lock().ok().and_then(|n| n.clone())
    }

    fn listen_effects_warning(&self) -> Option<String> {
        self.listen_warning
            .lock()
            .ok()
            .and_then(|w| w.clone())
            .or_else(|| self.effects_note())
    }
    fn play_listen(&self, out: &str, req: crate::listen::ListenStreamRequest) -> Result<()> {
        crate::listen::play_output(&*self.source, out, req)
    }

    fn output_volume(&self, output_name: &str) -> Option<crate::listen::SinkGain> {
        let node = pipewire::node_of(output_name)?;
        let Server::Graph(g) = self.source.snapshot() else {
            return None;
        };
        g.hardware_node(node)
            .map(crate::listen::SinkGain::from_node)
    }

    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture> {
        let play_on = req.output_channels();
        let graph = self.graph_for(&[(output_name, false), (input_name, true)])?;
        let expect = expected(graph.as_ref(), &[(input_name, true), (output_name, false)])?;
        let full_mic = req.needs_full_mic_volume;
        let routes = graph
            .as_ref()
            .map(|g| g.card_routes_of(&expect))
            .unwrap_or_default();
        let flags = Flags::new();
        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        let (mut out_prod, out_cons) = rtrb::RingBuffer::<f32>::new(OUTPUT_RING);
        let input = open_input(
            self.pw_open,
            graph.as_ref(),
            input_name,
            req.sample_rate,
            flags.input_io(in_prod, req.input_channel),
            flags.errored.clone(),
        )?;
        let underruns: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let output = open_output(
            self.pw_open,
            graph.as_ref(),
            output_name,
            req.sample_rate,
            &play_on,
            flags.output_state(
                out_cons,
                req.ceiling_dbfs,
                req.stop.clone(),
                underruns.clone(),
                None,
            ),
            flags.errored.clone(),
        )?;
        let (in_rate, out_rate) = (input.rate, output.rate);
        // Refuse to make any sound at all on a rate mismatch.
        check_rates(req.sample_rate, in_rate, out_rate, req.allow_rate_mismatch)?;
        if req.max_output_channel() >= output.channels as usize {
            return Err(AudioError::ChannelOutOfRange {
                channel: req.max_output_channel(),
                channels: output.channels as usize,
            });
        }
        let (mut in_stream, mut out_stream) = (input.stream, output.stream);
        // Capture starts before playback; only silence plays until the
        // route is verified and the pre-roll is captured.
        // The watcher starts before any sound, so its own first read of the
        // graph never lands while the signal plays; it judges once armed.
        let watch = self.watch(&expect, &routes, true, full_mic);
        self.start(&mut [&mut in_stream, &mut out_stream], &expect, full_mic)?;
        // Some graphs report their counters only once streams run. The output
        // ring remains empty until after the monitor has reported a table.
        if watch.xruns.as_ref().is_some_and(|xruns| !xruns.ready()) {
            return Err(RouteWatch::monitor_unavailable());
        }
        watch.arm();

        let in_scale = in_rate as f64 / req.sample_rate as f64;
        let cross = in_rate as f64 / out_rate as f64;
        let pre_roll_in = (req.pre_roll_samples as f64 * in_scale) as usize;
        // A PipeWire stream's long ring delays the sound by up to its
        // length: wait that much longer so the tail is never cut.
        let ring = if out_stream.is_pw() {
            PW_RING_FRAMES
        } else {
            0
        };
        let after_start = ((req.stimulus.len() + req.tail_samples + ring) as f64 * cross) as usize;
        let capacity = pre_roll_in + after_start + in_rate as usize;
        let mut samples: Vec<f64> = Vec::with_capacity(capacity);
        let deadline = Instant::now()
            + Duration::from_secs_f64(
                (req.pre_roll_samples + req.stimulus.len() + req.tail_samples + ring) as f64
                    / req.sample_rate as f64,
            )
            + TIMEOUT_SLACK;

        let mut fed = 0usize;
        let mut reported = 0usize;
        let mut playback_start: Option<usize> = None;
        let mut stopped = false;
        let mut watchdog = Watchdog::new();
        let result = loop {
            if let Some(m) = watch.failed() {
                // Moved or changed: stop the sound now, not at the end.
                break Err(AudioError::NotDirect(m));
            }
            if let Err(e) = watchdog.check(&flags, true) {
                break Err(e);
            }
            if flags.errored.load(Ordering::Relaxed) {
                // An unplugged device fails the stream a moment before the route
                // watch sees it go: a device that went is not a dropout to measure
                // again (N5).
                let until = Instant::now() + UNPLUG_SEEN;
                while watch.failed().is_none() && Instant::now() < until {
                    std::thread::sleep(CONTROLLER_POLL);
                }
                if let Some(m) = watch.failed() {
                    let names = [(input_name, true), (output_name, false)];
                    break Err(self
                        .gone(&expect, &names)
                        .map_or(AudioError::NotDirect(m), AudioError::DeviceNotFound));
                }
                // Samples lost or late in our own stream: this sweep is
                // spoiled.
                break Err(AudioError::Backend(format!(
                    "{DROPOUT}: our audio stream reported an xrun"
                )));
            }
            if let Some(e) = watch.dropout() {
                break Err(e);
            }
            if underruns.load(Ordering::Relaxed) > 0 {
                break Err(AudioError::Backend(format!(
                    "{DROPOUT}: output ring underrun"
                )));
            }
            if Instant::now() > deadline {
                break Err(AudioError::Backend(
                    "timed out waiting for audio devices".into(),
                ));
            }
            drain(&mut in_cons, &mut samples);
            if req.stop.is_stopped() {
                stopped = true;
                if out_stream.is_pw() || flags.silent.load(Ordering::Relaxed) {
                    break Ok(());
                }
                std::thread::sleep(CONTROLLER_POLL);
                continue;
            }
            if playback_start.is_none() && samples.len() >= pre_roll_in {
                playback_start = Some(samples.len());
            }
            if let (Some(start), Some(p)) = (playback_start, &req.progress)
                && samples.len() >= reported + (in_rate as usize / 20).max(1)
            {
                // About 20 reports a second of audio, from this thread only.
                let from = reported.max(start);
                let peak = samples[from..].iter().fold(0.0f64, |m, v| m.max(v.abs()));
                (p.0)(samples.len() - start, peak);
                reported = samples.len();
            }
            if let Some(start) = playback_start {
                // The rest of the sweep, then silence.
                let rest = req.stimulus[fed..].iter().map(|&v| v as f32);
                let pushed = fill_ring(&mut out_prod, rest.chain(std::iter::repeat(0.0)));
                fed = (fed + pushed).min(req.stimulus.len());
                if fed >= req.stimulus.len() && samples.len() >= start + after_start {
                    break Ok(());
                }
            }
            std::thread::sleep(CONTROLLER_POLL);
        };
        if stopped || result.is_err() {
            out_stream.stop();
            in_stream.stop();
            watch.cancel();
            result?;
            samples.clear();
            playback_start = None;
        } else {
            flags.done.store(true, Ordering::Relaxed);
            // Only a completed sweep needs the next dropout counts and
            // a final route check, while both streams are still linked.
            let dropout = watch.finish();
            drop(watch);
            if req.stop.is_stopped() {
                // Stop pressed while waiting for those counts: the stream
                // has already gone, so the run ends as stopped, unjudged.
                out_stream.stop();
                in_stream.stop();
                return Ok(Capture {
                    samples: Vec::new(),
                    input_sample_rate: in_rate,
                    output_sample_rate: out_rate,
                    playback_start: 0,
                    stopped: true,
                });
            }
            let used = [(input_name, true, in_rate), (output_name, false, out_rate)];
            let result =
                dropout.map_or_else(|| self.recheck(&expect, &routes, &used, full_mic), Err);
            out_stream.stop();
            in_stream.stop();
            result?;
            if underruns.load(Ordering::Relaxed) > 0 {
                return Err(AudioError::Backend(format!(
                    "{DROPOUT}: output ring underrun"
                )));
            }
            flags.check_overflow()?;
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
        let play_on = req.channels();
        let graph = self.graph_for(&[(output_name, false), (input_name, true)])?;
        let expect = expected(graph.as_ref(), &[(input_name, true), (output_name, false)])?;
        let full_mic = req.needs_full_mic_volume;
        let routes = graph
            .as_ref()
            .map(|g| g.card_routes_of(&expect))
            .unwrap_or_default();
        let flags = Flags::new();
        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        let (mut out_prod, out_cons) = rtrb::RingBuffer::<f32>::new(OUTPUT_RING);
        let input = open_input(
            self.pw_open,
            graph.as_ref(),
            input_name,
            req.sample_rate,
            flags.input_io(in_prod, req.input_channel),
            flags.errored.clone(),
        )?;
        let output = open_output(
            self.pw_open,
            graph.as_ref(),
            output_name,
            req.sample_rate,
            &play_on,
            flags.output_state(
                out_cons,
                req.ceiling_dbfs,
                req.stop.clone(),
                req.underruns.clone(),
                Some((req.gain.clone(), req.played.clone())),
            ),
            flags.errored.clone(),
        )?;
        check_rates(
            req.sample_rate,
            input.rate,
            output.rate,
            req.allow_rate_mismatch,
        )?;
        if let Some(&bad) = play_on.iter().find(|&&c| c >= output.channels as usize) {
            return Err(AudioError::ChannelOutOfRange {
                channel: bad,
                channels: output.channels as usize,
            });
        }
        if req.loop_samples.is_empty() {
            return Ok(());
        }
        let (mut in_stream, mut out_stream) = (input.stream, output.stream);
        let loop_f32: Vec<f32> = req.loop_samples.iter().map(|&s| s as f32).collect();
        let mut around = loop_f32.iter().copied().cycle();
        let pw = in_stream.is_pw() || out_stream.is_pw();
        if !pw {
            // Prime the ring so the first callback never underruns.
            fill_ring(&mut out_prod, &mut around);
        }
        // PipeWire streams play silence until the route is verified; the
        // loop is fed only afterwards.
        // The watcher starts before any sound, so its own first read of the
        // graph never lands while the signal plays; it judges once armed.
        let watch = self.watch(&expect, &routes, false, full_mic);
        self.start(&mut [&mut in_stream, &mut out_stream], &expect, full_mic)?;
        watch.arm();
        if pw {
            // Fill the ring now (the loop starts here), then count
            // underruns from this point only: the silence before it was
            // never an underrun.
            fill_ring(&mut out_prod, &mut around);
        }
        req.underruns.store(0, Ordering::Relaxed);

        let mut chunk: Vec<f64> = Vec::with_capacity(8192);
        let mut watchdog = Watchdog::new();
        let result = loop {
            if let Some(m) = watch.failed() {
                // Moved or changed: stop the sound now, not at the end.
                break Err(AudioError::NotDirect(m));
            }
            if let Err(e) = watchdog.check(&flags, true) {
                break Err(e);
            }
            if flags.errored.load(Ordering::Relaxed) {
                break Err(AudioError::Backend("audio stream reported an error".into()));
            }
            chunk.clear();
            drain(&mut in_cons, &mut chunk);
            if !chunk.is_empty() {
                on_chunk(&chunk);
            }
            if req.stop.is_stopped() {
                if out_stream.is_pw() || flags.silent.load(Ordering::Relaxed) {
                    break Ok(());
                }
            } else {
                // Keep the loop topped up: gapless as long as we refill
                // faster than the output drains.
                fill_ring(&mut out_prod, &mut around);
            }
            std::thread::sleep(CONTROLLER_POLL);
        };
        // This loop ends only on Stop or a fault. Discard playback
        // before waiting for anything else.
        out_stream.stop();
        in_stream.stop();
        watch.cancel();
        result?;
        flags.check_overflow()
    }

    fn record(&self, input_name: &str, req: RecordRequest) -> Result<Capture> {
        let graph = self.graph_for(&[(input_name, true)])?;
        let expect = expected(graph.as_ref(), &[(input_name, true)])?;
        let full_mic = req.needs_full_mic_volume;
        let routes = graph
            .as_ref()
            .map(|g| g.card_routes_of(&expect))
            .unwrap_or_default();
        let flags = Flags::new();
        let (in_prod, mut in_cons) = rtrb::RingBuffer::<f32>::new(INPUT_RING);
        // No output stream is opened by this path.
        let input = open_input(
            self.pw_open,
            graph.as_ref(),
            input_name,
            req.sample_rate,
            flags.input_io(in_prod, req.input_channel),
            flags.errored.clone(),
        )?;
        let in_rate = input.rate;
        check_rates(req.sample_rate, in_rate, in_rate, req.allow_rate_mismatch)?;
        let mut in_stream = input.stream;
        let watch = self.watch(&expect, &routes, false, full_mic);
        self.start(&mut [&mut in_stream], &expect, full_mic)?;
        watch.arm();

        let target = (req.samples as f64 * in_rate as f64 / req.sample_rate as f64) as usize;
        let mut samples: Vec<f64> = Vec::with_capacity(target + in_rate as usize);
        let deadline = Instant::now()
            + Duration::from_secs_f64(req.samples as f64 / req.sample_rate as f64)
            + TIMEOUT_SLACK;
        let mut stopped = false;
        let mut watchdog = Watchdog::new();
        let result = loop {
            if let Some(m) = watch.failed() {
                break Err(AudioError::NotDirect(m));
            }
            if let Err(e) = watchdog.check(&flags, false) {
                break Err(e);
            }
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
        if stopped || result.is_err() {
            in_stream.stop();
            watch.cancel();
            result?;
        } else {
            drop(watch);
            self.recheck(&expect, &routes, &[(input_name, true, in_rate)], full_mic)?;
            in_stream.stop();
        }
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
pub(crate) mod tests {
    use super::*;
    use crate::pipewire::{PwLink, PwNode};

    /// The level noise reaches every channel in the list at the same level,
    /// and a starved ring is counted as an underrun (only while live).
    #[test]
    fn output_plays_equal_on_all_listed_channels_and_counts_underruns() {
        let (mut prod, cons) = rtrb::RingBuffer::<f32>::new(4096);
        let stop = crate::StopHandle::new();
        let flags = Flags::new();
        let underruns: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let state = flags.output_state(cons, -10.0, stop.clone(), underruns.clone(), None);
        let mut cb = output_cb::<f32>(3, vec![0, 1], state);
        for k in 0..2048 {
            prod.push(0.05 * ((k as f32) * 0.1).sin()).unwrap();
        }
        let mut data = vec![0.0f32; 3 * 1024];
        // Let the ramp-up finish.
        for _ in 0..2 {
            cb(&mut data);
        }
        for i in 0..1024 {
            let f = &data[i * 3..i * 3 + 3];
            assert_eq!(f[0], f[1], "left and right differ");
            assert_eq!(f[2], 0.0, "unlisted channel must be silent");
        }
        assert!((0..1024).any(|i| data[i * 3].abs() > 0.001));
        assert_eq!(underruns.load(Ordering::Relaxed), 0);
        cb(&mut data); // ring now empty
        assert_eq!(underruns.load(Ordering::Relaxed), 1);

        // Pre-fill stall before first sample is pushed never counts as an underrun;
        // overflow reports DROPOUT prefix.
        let (mut prod2, cons2) = rtrb::RingBuffer::<f32>::new(4096);
        let flags2 = Flags::new();
        let u2: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let mut cb2 = output_cb::<f32>(
            1,
            vec![0],
            flags2.output_state(cons2, -10.0, crate::StopHandle::new(), u2.clone(), None),
        );
        let mut mono = vec![0.0f32; 256];
        cb2(&mut mono);
        assert_eq!(u2.load(Ordering::Relaxed), 0, "not primed yet");
        for _ in 0..256 {
            prod2.push(0.01).unwrap();
        }
        cb2(&mut mono);
        assert_eq!(u2.load(Ordering::Relaxed), 0);
        cb2(&mut mono);
        assert_eq!(u2.load(Ordering::Relaxed), 1);

        flags2.overflowed.store(true, Ordering::Relaxed);
        let msg = flags2.check_overflow().unwrap_err().to_string();
        assert!(msg.contains(DROPOUT), "unexpected overflow msg: {msg}");
    }

    /// The card may ask for sound at any moment, also in the middle of a
    /// fill: it sees all of the fill or none of it.
    #[test]
    fn the_card_never_sees_a_half_filled_ring() {
        let (mut prod, mut cons) = rtrb::RingBuffer::<f32>::new(64);
        let sound = (0..).map(|n| {
            assert_eq!(cons.slots(), 0, "sample {n}: a part of the fill is out");
            n as f32
        });
        assert_eq!(fill_ring(&mut prod, sound), 64);
        assert_eq!(fill_ring(&mut prod, std::iter::repeat(9.0)), 0);
        let got: Vec<f32> = std::iter::from_fn(|| cons.pop().ok()).collect();
        assert_eq!(got, (0..64).map(|n| n as f32).collect::<Vec<_>>());
    }

    const DUMP: &str = include_str!("../tests/fixtures/pw-dump-easyeffects.json");

    /// A fake PipeWire stream: a thread that calls the callback in real
    /// time (silence in, sound out to nowhere). Never opens a device.
    pub(crate) struct FakePw {
        pending: Option<PwCb>,
        frames: usize,
        period: Duration,
        run: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakePw {
        pub(crate) fn play(&mut self) -> Result<()> {
            let Some(mut cb) = self.pending.take() else {
                return Ok(());
            };
            let run = self.run.clone();
            let (frames, period) = (self.frames, self.period);
            self.thread = Some(std::thread::spawn(move || {
                let mut buf = vec![0.0f32; frames];
                while run.load(Ordering::Relaxed) {
                    match &mut cb {
                        PwCb::Input(f) => f(&buf),
                        PwCb::Output(f, _) => f(&mut buf),
                    }
                    std::thread::sleep(period);
                }
            }));
            Ok(())
        }
    }

    impl Drop for FakePw {
        fn drop(&mut self) {
            self.run.store(false, Ordering::Relaxed);
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    fn fake_open(
        _node: &str,
        _input: bool,
        rate: u32,
        channels: u16,
        make: MakeCb<'_>,
        _errored: Arc<AtomicBool>,
    ) -> Result<(Stream, u16)> {
        let ch = channels.max(1);
        let cb = make(ch);
        let frames = 480 * ch as usize;
        Ok((
            Stream::Fake(FakePw {
                pending: Some(cb),
                frames,
                period: Duration::from_secs_f64(480.0 / rate as f64),
                run: Arc::new(AtomicBool::new(true)),
                thread: None,
            }),
            ch,
        ))
    }

    const SPK_ID: u64 = 10;
    const MIC_ID: u64 = 20;
    const EE_SINK: u64 = 30;
    const EE_SOURCE: u64 = 31;
    const OUT_STREAM: u64 = 100;
    const IN_STREAM: u64 = 101;
    const SPK: &str = "pipewire:NODE=alsa_output.fake.analog-stereo";
    const MIC: &str = "pipewire:NODE=alsa_input.fake-UMIK-2.analog-stereo";

    fn hw_node(id: u64, name: &str, sink: bool) -> PwNode {
        PwNode {
            id,
            name: name.into(),
            media_class: if sink { "Audio/Sink" } else { "Audio/Source" }.into(),
            device_api: Some("alsa".into()),
            factory: Some(
                if sink {
                    "api.alsa.pcm.sink"
                } else {
                    "api.alsa.pcm.source"
                }
                .into(),
            ),
            is_virtual: false,
            card_name: Some("Fake".into()),
            alsa_path: Some("front:9".into()),
            channels: 2,
            pid: None,
            client_id: None,
            volume: None,
            mute: None,
            channel_volumes: vec![],
            soft_volumes: vec![],
            rate: None,
        }
    }

    fn virtual_node(id: u64, name: &str, sink: bool) -> PwNode {
        PwNode {
            device_api: None,
            factory: Some("support.null-audio-sink".into()),
            is_virtual: true,
            ..hw_node(id, name, sink)
        }
    }

    fn stream(id: u64, input: bool, volume: f64) -> PwNode {
        PwNode {
            id,
            name: "flatfield".into(),
            media_class: if input {
                "Stream/Input/Audio"
            } else {
                "Stream/Output/Audio"
            }
            .into(),
            device_api: None,
            factory: None,
            is_virtual: false,
            card_name: None,
            alsa_path: None,
            channels: 2,
            pid: Some(std::process::id()),
            client_id: None,
            volume: Some(volume),
            mute: Some(false),
            channel_volumes: vec![1.0, 1.0],
            soft_volumes: vec![],
            rate: None,
        }
    }

    /// What the fake server shows.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Shows {
        /// Our streams linked straight to the hardware, at 100 %.
        Direct,
        /// Our streams linked through EasyEffects.
        ThroughEffects,
        /// Direct, but our playback stream turned down to 50 %.
        Quieter,
        /// The server does not answer.
        Unreadable,
    }

    fn graph(shows: Shows) -> PwGraph {
        let direct = shows != Shows::ThroughEffects;
        let vol = if shows == Shows::Quieter { 0.5 } else { 1.0 };
        PwGraph {
            nodes: vec![
                hw_node(SPK_ID, pipewire::node_of(SPK).unwrap(), true),
                hw_node(MIC_ID, pipewire::node_of(MIC).unwrap(), false),
                virtual_node(EE_SINK, "easyeffects_sink", true),
                virtual_node(EE_SOURCE, "easyeffects_source", false),
                stream(OUT_STREAM, false, vol),
                stream(IN_STREAM, true, 1.0),
            ],
            links: vec![
                PwLink {
                    output_node: OUT_STREAM,
                    input_node: if direct { SPK_ID } else { EE_SINK },
                },
                PwLink {
                    output_node: if direct { MIC_ID } else { EE_SOURCE },
                    input_node: IN_STREAM,
                },
            ],
            clock_rate: Some(48_000),
            allowed_rates: vec![48_000],
            ..PwGraph::default()
        }
    }

    /// A fake sound server: shows `before` for the first `switch_after`
    /// snapshots, then `after`. Records any volume reset.
    struct FakeServer {
        before: Shows,
        after: Shows,
        switch_after: usize,
        calls: AtomicUsize,
        resets: AtomicUsize,
    }

    impl FakeServer {
        fn new(before: Shows, after: Shows, switch_after: usize) -> Arc<Self> {
            Arc::new(Self {
                before,
                after,
                switch_after,
                calls: AtomicUsize::new(0),
                resets: AtomicUsize::new(0),
            })
        }
        fn steady(shows: Shows) -> Arc<Self> {
            Self::new(shows, shows, usize::MAX)
        }
    }

    impl GraphSource for FakeServer {
        fn snapshot(&self) -> Server {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            match if n < self.switch_after {
                self.before
            } else {
                self.after
            } {
                Shows::Unreadable => Server::Unverifiable,
                s => Server::Graph(graph(s)),
            }
        }
        fn set_unity(&self, _node: &PwNode) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// A backend on the fake server with fake streams: never touches the
    /// real sound server or a real device.
    fn fake_backend(server: Arc<FakeServer>) -> CpalBackend {
        let mut be = CpalBackend::with_detection(server, raw_never);
        be.pw_open = fake_open;
        be
    }

    fn short_sweep() -> PlayRecordRequest {
        let mut req = PlayRecordRequest::new(vec![0.0; 4_800], 48_000);
        req.pre_roll_samples = 480;
        req.tail_samples = 480;
        req
    }

    /// The plain message of a refusal (its first line; a route-guard
    /// refusal adds a `Details:` line after it).
    fn refusal(err: AudioError) -> String {
        match err {
            AudioError::NotDirect(m) => m.lines().next().unwrap_or("").to_string(),
            other => panic!("expected a plain refusal, got {other:?}"),
        }
    }

    const EE_REFUSAL_MIC: &str = "Your microphone goes through EasyEffects right now, so a measurement \
         would be wrong. Turn EasyEffects off, then press Try again.";

    /// Item 2: pins the route check in `start()`. With the streams going
    /// through EasyEffects every path refuses in plain words before any
    /// sound; with a direct route every path runs.
    #[test]
    fn every_path_refuses_unless_the_route_is_direct() {
        let be = fake_backend(FakeServer::steady(Shows::ThroughEffects));
        let err = be.play_record(SPK, MIC, short_sweep()).unwrap_err();
        assert_eq!(refusal(err), EE_REFUSAL_MIC);
        let err = be
            .record(MIC, RecordRequest::seconds(0.05, 48_000))
            .unwrap_err();
        assert!(refusal(err).starts_with("Your microphone goes through EasyEffects"));
        let mut chunks = 0usize;
        let mut req = LoopStreamRequest::new(vec![0.0; 480], 48_000);
        req.stop = crate::StopHandle::new();
        req.stop.stop();
        let err = be
            .play_loop(SPK, MIC, req, &mut |_| chunks += 1)
            .unwrap_err();
        assert_eq!(refusal(err), EE_REFUSAL_MIC);
        assert_eq!(chunks, 0, "no sound and no meter before the route passed");

        let be = fake_backend(FakeServer::steady(Shows::Direct));
        let cap = be.play_record(SPK, MIC, short_sweep()).unwrap();
        assert!(!cap.samples.is_empty());
        be.record(MIC, RecordRequest::seconds(0.05, 48_000))
            .unwrap();
        let stop = crate::StopHandle::new();
        let mut req = LoopStreamRequest::new(vec![0.0; 480], 48_000);
        req.stop = stop.clone();
        let mut n = 0usize;
        be.play_loop(SPK, MIC, req, &mut |c| {
            n += c.len();
            if n > 4_800 {
                stop.stop();
            }
        })
        .unwrap();
    }

    /// Item 2/7: pins the recheck at the end of a run. A route that changes
    /// before the end throws the result away as moved; a server that stops
    /// answering at the end says so instead (not "moved by another app").
    #[test]
    fn a_route_change_before_the_end_is_thrown_away() {
        // Snapshots: graph_for, verify, then the end recheck.
        let be = fake_backend(FakeServer::new(Shows::Direct, Shows::ThroughEffects, 2));
        let err = be.play_record(SPK, MIC, short_sweep()).unwrap_err();
        assert_eq!(refusal(err), pipewire::ROUTE_CHANGED);
        let be = fake_backend(FakeServer::new(Shows::Direct, Shows::ThroughEffects, 2));
        let err = be
            .record(MIC, RecordRequest::seconds(0.05, 48_000))
            .unwrap_err();
        assert_eq!(refusal(err), pipewire::ROUTE_CHANGED);

        let be = fake_backend(FakeServer::new(Shows::Direct, Shows::Unreadable, 2));
        let err = be.play_record(SPK, MIC, short_sweep()).unwrap_err();
        assert_eq!(refusal(err), pipewire::CHECK_FAILED);

        // Item 4: our volume turned down mid-run is caught too.
        let be = fake_backend(FakeServer::new(Shows::Direct, Shows::Quieter, 2));
        let err = be.play_record(SPK, MIC, short_sweep()).unwrap_err();
        assert_eq!(refusal(err), pipewire::VOLUME_CHANGED);
    }

    #[test]
    fn stop_abandons_the_capture_before_slow_final_checks() {
        // The first two snapshots open and verify. A cancelled run has
        // no result to validate, so it must not need a third snapshot.
        let backend = || fake_backend(FakeServer::new(Shows::Direct, Shows::Unreadable, 2));
        let mut sweep = short_sweep();
        let stop = sweep.stop.clone();
        sweep.progress = Some(crate::CaptureProgress(Arc::new(move |_, _| stop.stop())));
        let cap = backend().play_record(SPK, MIC, sweep).unwrap();
        assert!(cap.stopped && cap.samples.is_empty());
        let level = LoopStreamRequest::new(vec![0.1; 480], 48_000);
        let stop = level.stop.clone();
        backend()
            .play_loop(SPK, MIC, level, &mut |_| stop.stop())
            .unwrap();
    }

    #[test]
    fn missing_output_callbacks_fail_even_if_input_keeps_running() {
        // A later route refusal bounds the test if the watchdog is broken.
        let mut be = fake_backend(FakeServer::new(Shows::Direct, Shows::ThroughEffects, 2));
        be.pw_open = |name, input, rate, channels, make, errors| {
            let make: MakeCb<'_> = if input {
                make
            } else {
                Box::new(|_| PwCb::Input(Box::new(|_| {})))
            };
            fake_open(name, input, rate, channels, make, errors)
        };
        let req = LoopStreamRequest::new(vec![0.1; 480], 48_000);
        let err = be.play_loop(SPK, MIC, req, &mut |_| {}).unwrap_err();
        assert!(
            matches!(&err, AudioError::Backend(m) if m.contains("stopped responding")),
            "{err}"
        );
    }

    /// A graph source whose snapshot panics (the watcher thread dies).
    struct Panics;
    impl GraphSource for Panics {
        fn snapshot(&self) -> Server {
            panic!("watcher source failed (test)")
        }
        fn set_unity(&self, _: &PwNode) {}
    }

    /// N4: a watcher that dies mid-run (panic or exit) fails the run; it
    /// never leaves the run unwatched and passing.
    #[test]
    fn a_dead_watcher_fails_the_run() {
        let w = RouteWatch::start(
            Arc::new(Panics),
            &[(1, true)],
            &Default::default(),
            Duration::from_millis(10),
            false,
            false,
        );
        w.arm();
        let t0 = Instant::now();
        while w.failed().is_none() && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let m = w.failed().expect("a dead watcher must fail the run");
        assert!(m.starts_with(pipewire::CHECK_FAILED), "{m}");
        assert!(
            m.ends_with("Details: route watcher stopped during the run"),
            "{m}"
        );
    }

    /// Item 4: the level loop runs for minutes; a route change while it
    /// plays stops the sound within a recheck period, not at the end.
    #[test]
    fn level_loop_stops_at_once_when_the_route_changes() {
        let mut be = fake_backend(FakeServer::new(Shows::Direct, Shows::ThroughEffects, 3));
        be.recheck_every = Duration::from_millis(100);
        let stop = crate::StopHandle::new();
        let mut req = LoopStreamRequest::new(vec![0.0; 480], 48_000);
        req.stop = stop.clone();
        // Safety net: the person's own stop, far later than a recheck.
        let net = stop.clone();
        let t0 = Instant::now();
        let guard = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(8));
            net.stop();
        });
        let err = be.play_loop(SPK, MIC, req, &mut |_| {}).unwrap_err();
        let took = t0.elapsed();
        assert_eq!(refusal(err), pipewire::ROUTE_CHANGED);
        assert!(took < Duration::from_secs(2), "stopped only after {took:?}");
        assert!(
            !stop.is_stopped(),
            "the loop stopped itself, not the person"
        );
        stop.stop();
        guard.join().unwrap();

        // A long sweep is watched the same way.
        let mut be = fake_backend(FakeServer::new(Shows::Direct, Shows::Quieter, 3));
        be.recheck_every = Duration::from_millis(100);
        let mut req = PlayRecordRequest::new(vec![0.0; 48_000 * 5], 48_000);
        req.pre_roll_samples = 480;
        let t0 = Instant::now();
        let err = be.play_record(SPK, MIC, req).unwrap_err();
        assert_eq!(refusal(err), pipewire::VOLUME_CHANGED);
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
    }

    /// Item 1: a sound server that is there but cannot be read lists no
    /// devices (never the raw ALSA list) and refuses every run, in plain
    /// words, before opening anything.
    #[test]
    fn unreadable_server_lists_nothing_and_refuses() {
        let be = fake_backend(FakeServer::steady(Shows::Unreadable));
        assert_eq!(refusal(be.devices().unwrap_err()), pipewire::CANNOT_VERIFY);
        for (o, i) in [
            (SPK, MIC),
            ("default", "default"),
            ("front:CARD=PCH,DEV=0", "hw:CARD=UMIK2,DEV=0"),
        ] {
            let err = be.play_record(o, i, short_sweep()).unwrap_err();
            assert_eq!(refusal(err), pipewire::CANNOT_VERIFY, "{o} {i}");
            let err = be
                .record(i, RecordRequest::seconds(0.05, 48_000))
                .unwrap_err();
            assert_eq!(refusal(err), pipewire::CANNOT_VERIFY, "{i}");
        }
        // N4: while sound plays the answer comes at once, and it is the refusal
        // (it waited for the sound to end).
        let beside = be.devices_beside_sound().map(|r| r.map_err(refusal).err());
        assert_eq!(beside, Some(Some(pipewire::CANNOT_VERIFY.to_string())));
    }

    #[test]
    fn missing_dropout_monitor_names_pw_top_instead_of_retrying_the_sweep() {
        let watch = RouteWatch {
            stop: Arc::default(),
            armed: Arc::default(),
            failed: Arc::default(),
            thread: None,
            xruns: Some(Arc::new(pipewire::XrunWatch::from_reader(&b""[..]))),
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(err) = watch.dropout() {
                assert!(
                    matches!(err, AudioError::NotDirect(ref message) if message.contains("pw-top")),
                    "{err}"
                );
                break;
            }
            assert!(Instant::now() < deadline, "pw-top exit was missed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn pw() -> Server {
        pipewire::parse_dump(DUMP).map_or(Server::Unverifiable, Server::Graph)
    }
    fn g_has_effects() -> bool {
        pw().graph().unwrap().effects_note().is_some()
    }
    struct Steady(fn() -> Server);
    impl GraphSource for Steady {
        fn snapshot(&self) -> Server {
            (self.0)()
        }
        fn set_unity(&self, _: &PwNode) {}
    }
    fn none() -> Server {
        Server::None
    }
    fn raw_alsa() -> Result<Vec<DeviceInfo>> {
        let mut d = crate::FakeBackend::delay_gain(0, 1.0).devices()?;
        d[0].name = "front:CARD=PCH,DEV=0".into();
        d[1].name = "hw:CARD=UMIK2,DEV=0".into();
        let base = d[0].clone();
        for n in [
            "default",
            "sysdefault",
            "sysdefault:CARD=PCH",
            "pulse",
            "pipewire",
            "jack",
            "dmix:CARD=PCH,DEV=0",
            "dsnoop:CARD=UMIK2,DEV=0",
            "plughw:CARD=PCH,DEV=0",
            "plug:default",
        ] {
            d.push(DeviceInfo {
                name: n.into(),
                ..base.clone()
            });
        }
        Ok(d)
    }
    fn raw_never() -> Result<Vec<DeviceInfo>> {
        panic!("raw ALSA devices must not be listed while a sound server runs")
    }

    /// No sound server: the raw ALSA list is used, but only a sound card's
    /// own devices; never the system default or a plugin. No effects note.
    #[test]
    fn falls_back_to_raw_alsa_without_a_sound_server() {
        let be = CpalBackend::with_detection(Arc::new(Steady(none)), raw_alsa);
        let devs = be.devices().unwrap();
        let names: Vec<&str> = devs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["front:CARD=PCH,DEV=0", "hw:CARD=UMIK2,DEV=0"]);
        assert_eq!(be.effects_note(), None);
        // A PipeWire id cannot be opened without the server.
        let err = be
            .record(
                "pipewire:NODE=alsa_input.x",
                RecordRequest::seconds(0.01, 48_000),
            )
            .unwrap_err();
        let message = refusal(err);
        assert!(message.contains("PipeWire stopped") && message.contains("WirePlumber"));
        // Nor the system default or a plugin, even by name.
        for n in [
            "default",
            "sysdefault:CARD=PCH",
            "pulse",
            "plughw:CARD=PCH,DEV=0",
        ] {
            let err = be
                .record(n, RecordRequest::seconds(0.01, 48_000))
                .unwrap_err();
            assert_eq!(refusal(err), pipewire::NOT_HARDWARE, "{n}");
        }
    }

    /// A headset's speakers and microphone share a name; two outputs do too.
    fn native_devices() -> Result<Vec<DeviceInfo>> {
        let fake = crate::FakeBackend::delay_gain(0, 1.0).devices()?;
        let names = [
            ("Pods", false),
            ("Pods", true),
            ("Umik-1  Gain: 18dB", true),
        ];
        let names = names.into_iter().chain([("Twin", false); 2]);
        Ok(names
            .map(|(name, input)| DeviceInfo {
                name: name.into(),
                ..fake.iter().find(|d| d.has(input)).unwrap().clone()
            })
            .collect())
    }

    /// CoreAudio and WASAPI names are listed and accepted as they are, but
    /// only in the direction the device has and never when two match; one
    /// that left, gained a twin or changed rate by the end spoils the run.
    #[test]
    fn native_devices_open_by_name_and_direction() {
        let be = CpalBackend::with_detection(Arc::new(Steady(|| Server::Native)), native_devices);
        assert_eq!((be.devices().unwrap().len(), be.effects_note()), (5, None));
        let mic = ("Umik-1  Gain: 18dB", true);
        assert_eq!(be.graph_for(&[("Pods", false), mic]).unwrap(), None);
        assert_eq!(be.graph_for(&[("Pods", true)]).unwrap(), None);
        for gone in [(mic.0, false), ("x", true), ("pipewire:NODE=x", true)] {
            let err = be.graph_for(&[mic, gone]).unwrap_err();
            assert_eq!(err, AudioError::DeviceNotFound(gone.0.into()));
        }
        let err = be.graph_for(&[("Twin", false), mic]).unwrap_err();
        assert!(matches!(err, AudioError::AmbiguousDevice(_)), "{err}");

        let ok = ("Pods", false, 48_000);
        be.native_unchanged(&[ok, (mic.0, true, 48_000)]).unwrap();
        for bad in [
            ("Pods", false, 44_100),
            ("x", true, 48_000),
            ("Twin", false, 48_000),
        ] {
            let err = be.native_unchanged(&[ok, bad]).unwrap_err();
            assert_eq!(refusal(err), pipewire::DEVICE_CHANGED, "{bad:?}");
        }
        let be = CpalBackend::with_detection(Arc::new(Steady(none)), raw_never);
        be.native_unchanged(&[("x", true, 48_000)]).unwrap();
    }

    /// Only a PipeWire microphone has its volume checked; a raw ALSA card does not.
    #[test]
    fn only_pipewire_checks_the_mic_volume() {
        let be = CpalBackend::with_detection(Arc::new(Steady(none)), raw_alsa);
        assert!(!be.checks_mic_volume("front:CARD=UMIK2,DEV=0"));
        assert!(!be.checks_mic_volume("hw:CARD=UMIK2,DEV=0"));
        assert!(!be.checks_mic_volume(MIC));
        let be = CpalBackend::with_detection(FakeServer::steady(Shows::Direct), raw_never);
        be.devices().unwrap();
        assert!(!be.checks_mic_volume(MIC));
        let fresh = Steady(|| {
            let dump = include_str!("../tests/fixtures/pw-dump-streams-fresh.json");
            Server::Graph(pipewire::parse_dump(dump).unwrap())
        });
        let be = CpalBackend::with_detection(Arc::new(fresh), raw_never);
        let devices = be.devices().unwrap();
        let mic = devices.iter().find(|d| d.is_measurement_mic).unwrap();
        assert!(be.checks_mic_volume(&mic.name));
    }

    /// PipeWire running: only its hardware nodes are listed, raw ALSA is
    /// never touched, and the EasyEffects note is set.
    #[test]
    fn pipewire_lists_hardware_nodes_only() {
        let be = CpalBackend::with_detection(Arc::new(Steady(pw)), raw_never);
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
        // A raw device name while PipeWire runs is refused, never opened.
        let err = be
            .record("default", RecordRequest::seconds(0.01, 48_000))
            .unwrap_err();
        assert_eq!(refusal(err), pipewire::NOT_HARDWARE);
    }

    /// A server watched through a hand-fed monitor; counts every full read
    /// and every volume set.
    struct Monitored {
        bad: AtomicBool,
        snaps: AtomicUsize,
        sets: AtomicUsize,
        tx: Mutex<Option<std::sync::mpsc::Sender<pipewire::Change>>>,
    }

    impl Monitored {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                bad: AtomicBool::new(false),
                snaps: AtomicUsize::new(0),
                sets: AtomicUsize::new(0),
                tx: Mutex::new(None),
            })
        }
        fn send(&self, c: pipewire::Change) {
            self.tx.lock().unwrap().as_ref().unwrap().send(c).unwrap();
        }
    }

    impl GraphSource for Monitored {
        fn snapshot(&self) -> Server {
            self.snaps.fetch_add(1, Ordering::Relaxed);
            let bad = self.bad.load(Ordering::Relaxed);
            Server::Graph(graph(if bad { Shows::Quieter } else { Shows::Direct }))
        }
        fn set_unity(&self, _: &PwNode) {
            self.sets.fetch_add(1, Ordering::Relaxed);
        }
        fn monitor(&self, _: u32, _: &[u64]) -> Option<pipewire::GraphMonitor> {
            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(pipewire::Change::Ready).unwrap();
            *self.tx.lock().unwrap() = Some(tx);
            Some(pipewire::GraphMonitor::from_channel(rx))
        }
    }

    fn wait_failed(w: &RouteWatch) -> Option<String> {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(2) {
            if let Some(m) = w.failed() {
                return Some(m);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }

    /// The pulsing fix: with a monitor, a still graph is read once (at
    /// arm) and never again, however long the run, and no volume is ever
    /// set during a run; polling every period made the server drop audio.
    #[test]
    fn a_monitored_run_never_polls_or_sets_volume() {
        let src = Monitored::new();
        let w = RouteWatch::start(
            src.clone(),
            &[(SPK_ID, false), (MIC_ID, true)],
            &Default::default(),
            Duration::from_millis(10),
            false,
            false,
        );
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(src.snaps.load(Ordering::Relaxed), 0, "read before arm");
        w.arm();
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(w.failed(), None);
        assert_eq!(src.snaps.load(Ordering::Relaxed), 1, "polled a still graph");
        assert_eq!(src.sets.load(Ordering::Relaxed), 0, "set a volume mid-run");
    }

    /// A change the monitor reports is checked at once; one that changed
    /// our volume stops the run.
    #[test]
    fn a_monitored_change_is_checked_and_stops_the_run() {
        let src = Monitored::new();
        let w = RouteWatch::start(
            src.clone(),
            &[(SPK_ID, false), (MIC_ID, true)],
            &Default::default(),
            Duration::from_secs(3600),
            false,
            false,
        );
        w.arm();
        std::thread::sleep(Duration::from_millis(50));
        src.send(pipewire::Change::Relevant);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(w.failed(), None, "an unchanged route passes");
        assert_eq!(src.snaps.load(Ordering::Relaxed), 2);
        src.bad.store(true, Ordering::Relaxed);
        src.send(pipewire::Change::Relevant);
        let m = wait_failed(&w).expect("a volume change must stop the run");
        assert!(m.starts_with(pipewire::VOLUME_CHANGED), "{m}");
        assert_eq!(src.sets.load(Ordering::Relaxed), 0, "re-applied the volume");
    }

    /// A monitor that ends (exits, unreadable) fails the run: an unwatched
    /// run never passes.
    #[test]
    fn an_ended_monitor_fails_the_run() {
        let src = Monitored::new();
        let w = RouteWatch::start(
            src.clone(),
            &[(SPK_ID, false)],
            &Default::default(),
            Duration::from_secs(3600),
            false,
            false,
        );
        w.arm();
        std::thread::sleep(Duration::from_millis(50));
        src.send(pipewire::Change::Ended("pw-dump --monitor exited".into()));
        let m = wait_failed(&w).expect("an ended monitor must fail the run");
        assert!(m.starts_with(pipewire::CHECK_FAILED), "{m}");
        assert!(m.contains("route monitor ended"), "{m}");
        // One that never reads the graph at all fails too.
        let w = RouteWatch::start(
            Arc::new(NoMonitor),
            &[(SPK_ID, false)],
            &Default::default(),
            Duration::from_secs(3600),
            false,
            false,
        );
        w.arm();
        let m = wait_failed(&w).expect("a monitor that cannot start must fail the run");
        assert!(m.contains("did not start"), "{m}");
    }

    /// A monitor whose heartbeat clients are echoed only while `echo` is
    /// set (and then with the right pid, or a stranger's if `wrong`).
    struct Pinged {
        inner: Arc<Monitored>,
        echo: Arc<AtomicBool>,
        wrong: bool,
        pings: Arc<AtomicUsize>,
    }
    impl GraphSource for Pinged {
        fn snapshot(&self) -> Server {
            self.inner.snapshot()
        }
        fn set_unity(&self, n: &PwNode) {
            self.inner.set_unity(n);
        }
        fn monitor(&self, pid: u32, hw: &[u64]) -> Option<pipewire::GraphMonitor> {
            let m = self.inner.monitor(pid, hw)?;
            let tx = self.inner.tx.lock().unwrap().clone().unwrap();
            let (echo, wrong, pings) = (self.echo.clone(), self.wrong, self.pings.clone());
            Some(m.with_pinger(Box::new(move || {
                let n = 1000 + pings.fetch_add(1, Ordering::Relaxed) as u32;
                if echo.load(Ordering::Relaxed) {
                    let _ = tx.send(pipewire::Change::Echo(if wrong { 7 } else { n }));
                }
                Ok(n)
            })))
        }
    }

    /// F1: a monitor that is alive but silent stops the run within a
    /// heartbeat period plus its echo limit, not at the end-of-run check.
    /// Echoes keep a run going; a stranger's client is not an echo; no
    /// first echo means the watcher never starts judging.
    #[test]
    fn a_silent_monitor_is_caught_by_the_heartbeat() {
        let start = |echo: bool, wrong: bool| {
            let src = Arc::new(Pinged {
                inner: Monitored::new(),
                echo: Arc::new(AtomicBool::new(echo)),
                wrong,
                pings: Arc::default(),
            });
            let w = RouteWatch::start(
                src.clone(),
                &[(SPK_ID, false)],
                &Default::default(),
                Duration::from_secs(3600),
                false,
                false,
            );
            w.arm();
            (src, w)
        };
        // Echoed: two heartbeats later still running.
        let (src, w) = start(true, false);
        std::thread::sleep(HEARTBEAT_EVERY * 2 + Duration::from_millis(300));
        assert_eq!(w.failed(), None);
        assert!(src.pings.load(Ordering::Relaxed) >= 3, "first + 2 beats");
        // Goes silent mid-run: caught within one period + the echo limit.
        src.echo.store(false, Ordering::Relaxed);
        let t = Instant::now();
        let m = loop {
            if let Some(m) = w.failed() {
                break m;
            }
            assert!(t.elapsed() < HEARTBEAT_EVERY + HEARTBEAT_ECHO + Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(m.contains("no heartbeat echo"), "{m}");
        assert!(m.starts_with(pipewire::CHECK_FAILED), "{m}");
        // A stranger's client never counts as our echo: never ready.
        let (_src, w) = start(true, true);
        let t = Instant::now();
        let m = loop {
            if let Some(m) = w.failed() {
                break m;
            }
            assert!(t.elapsed() < MONITOR_READY + Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(m.contains("no first read in time"), "{m}");
    }

    struct NoMonitor;
    impl GraphSource for NoMonitor {
        fn snapshot(&self) -> Server {
            Server::Graph(graph(Shows::Direct))
        }
        fn set_unity(&self, _: &PwNode) {}
        fn monitor(&self, _: u32, _: &[u64]) -> Option<pipewire::GraphMonitor> {
            Some(pipewire::GraphMonitor::ended(
                "pw-dump --monitor did not start: test",
            ))
        }
    }
}
