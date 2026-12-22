//! The [`Backend`] trait: synchronized play/record and record-only,
//! abstracted so tests run against [`crate::FakeBackend`] and never open a
//! real output stream.

use crate::listen::ListenStreamRequest;
use crate::safety::DEFAULT_CEILING_DBFS;
use crate::{DeviceInfo, Result, StopHandle};

/// A synchronized play+record request.
#[derive(Clone, Debug)]
pub struct PlayRecordRequest {
    /// Mono stimulus, f64, at `sample_rate`. Played on `output_channel`;
    /// all other output channels are silent.
    pub stimulus: Vec<f64>,
    /// Zero-based output channel index.
    pub output_channel: usize,
    /// Zero-based input channel to capture (default 0).
    pub input_channel: usize,
    /// Requested sample rate for both devices (Hz).
    pub sample_rate: u32,
    /// Samples of capture-only lead-in before the stimulus starts.
    pub pre_roll_samples: usize,
    /// Extra capture samples after the stimulus ends (decay tail).
    pub tail_samples: usize,
    /// Hard output peak ceiling, dBFS (SPEC §11).
    pub ceiling_dbfs: f64,
    /// If false (default), error when either device's negotiated rate
    /// differs from `sample_rate` (or the two differ from each other).
    pub allow_rate_mismatch: bool,
    /// The calibrated loudness of this microphone will be relied on, so its system
    /// volume must be at 100 %: refuse it otherwise. A muted microphone is always
    /// refused, and a volume that moves during a run always spoils the take.
    pub needs_full_mic_volume: bool,
    /// Panic stop: silences playback within one callback period.
    pub stop: StopHandle,
    /// Further output channels that play the same stimulus at the same time
    /// (the all-channels-together sweep). Empty for a single channel.
    pub also_output_channels: Vec<usize>,
    /// Live capture progress, called from the controller thread (never the
    /// audio callback) as captured samples arrive after playback started.
    pub progress: Option<CaptureProgress>,
}

/// Live progress hook for [`PlayRecordRequest::progress`]: called with the
/// number of samples captured since playback started and the peak |sample|
/// of the samples that just arrived.
#[derive(Clone)]
pub struct CaptureProgress(pub std::sync::Arc<dyn Fn(usize, f64) + Send + Sync>);

impl std::fmt::Debug for CaptureProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CaptureProgress")
    }
}

impl PlayRecordRequest {
    pub fn new(stimulus: Vec<f64>, sample_rate: u32) -> Self {
        Self {
            stimulus,
            output_channel: 0,
            input_channel: 0,
            sample_rate,
            pre_roll_samples: (sample_rate / 4) as usize,
            tail_samples: sample_rate as usize,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            allow_rate_mismatch: false,
            needs_full_mic_volume: false,
            stop: StopHandle::new(),
            also_output_channels: Vec::new(),
            progress: None,
        }
    }

    /// Every output channel that plays the stimulus.
    pub fn output_channels(&self) -> Vec<usize> {
        std::iter::once(self.output_channel)
            .chain(self.also_output_channels.iter().copied())
            .collect()
    }

    /// Highest output channel that plays the stimulus.
    pub fn max_output_channel(&self) -> usize {
        self.also_output_channels
            .iter()
            .copied()
            .fold(self.output_channel, usize::max)
    }
}

/// A record-only request (opens no output stream).
#[derive(Clone, Debug)]
pub struct RecordRequest {
    pub input_channel: usize,
    pub sample_rate: u32,
    /// Number of samples to capture.
    pub samples: usize,
    pub allow_rate_mismatch: bool,
    /// The calibrated loudness of this microphone will be relied on, so its system
    /// volume must be at 100 %: refuse it otherwise. A muted microphone is always
    /// refused, and a volume that moves during a run always spoils the take.
    pub needs_full_mic_volume: bool,
    pub stop: StopHandle,
}

impl RecordRequest {
    pub fn seconds(seconds: f64, sample_rate: u32) -> Self {
        Self {
            input_channel: 0,
            sample_rate,
            samples: (seconds * sample_rate as f64) as usize,
            allow_rate_mismatch: false,
            needs_full_mic_volume: false,
            stop: StopHandle::new(),
        }
    }
}

/// A continuous looped-playback request with live capture (level setting).
#[derive(Clone, Debug)]
pub struct LoopStreamRequest {
    /// Mono loop, f64, played seamlessly over and over from sample 0.
    pub loop_samples: Vec<f64>,
    pub output_channel: usize,
    /// Every output channel to play on, all at the same level. Empty means
    /// `output_channel` alone.
    pub output_channels: Vec<usize>,
    /// Output underruns so far (the sound card asked for samples we had not
    /// supplied yet). The backend adds to it while the stream runs; keep a
    /// clone to read it.
    pub underruns: std::sync::Arc<std::sync::atomic::AtomicU64>,
    pub input_channel: usize,
    pub sample_rate: u32,
    /// Hard output peak ceiling, dBFS (SPEC §11).
    pub ceiling_dbfs: f64,
    pub allow_rate_mismatch: bool,
    /// The calibrated loudness of this microphone will be relied on, so its system
    /// volume must be at 100 %: refuse it otherwise. A muted microphone is always
    /// refused, and a volume that moves during a run always spoils the take.
    pub needs_full_mic_volume: bool,
    /// Ends the stream (after the safety fade-out).
    pub stop: StopHandle,
    /// Live linear gain on the loop (f64 bits, 0..=1), read by every output
    /// callback, so the level can change while the loop plays.
    pub(crate) gain: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Loop samples handed to the output so far: the next one plays at the gain set
    /// now. The backend adds to it as it plays.
    pub(crate) played: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl LoopStreamRequest {
    /// Play the loop `db` dB under its own level from the next output callback.
    pub fn set_quieter_db(&self, db: f64) {
        let g = crate::dbfs_to_linear(crate::safety::playback_dbfs(-db, 0.0));
        self.gain
            .store(g.to_bits(), std::sync::atomic::Ordering::Relaxed);
    }
    /// Loop samples handed to the output so far (0 if the backend does not count).
    #[must_use]
    pub fn played(&self) -> u64 {
        self.played.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// The live linear gain (at most 1).
    #[must_use]
    pub fn gain(&self) -> f64 {
        f64::from_bits(self.gain.load(std::sync::atomic::Ordering::Relaxed)).clamp(0.0, 1.0)
    }
    /// The channels to play on: `output_channels`, else `output_channel`.
    #[must_use]
    pub fn channels(&self) -> Vec<usize> {
        if self.output_channels.is_empty() {
            vec![self.output_channel]
        } else {
            self.output_channels.clone()
        }
    }

    pub fn new(loop_samples: Vec<f64>, sample_rate: u32) -> Self {
        Self {
            loop_samples,
            output_channel: 0,
            output_channels: Vec::new(),
            underruns: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            input_channel: 0,
            sample_rate,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            allow_rate_mismatch: false,
            needs_full_mic_volume: false,
            stop: StopHandle::new(),
            gain: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1f64.to_bits())),
            played: std::sync::Arc::default(),
        }
    }
}

/// Result of a play/record or record-only run.
#[derive(Clone, Debug)]
pub struct Capture {
    /// Mono capture, f64, including pre-roll and tail.
    pub samples: Vec<f64>,
    /// Actual negotiated input sample rate (Hz).
    pub input_sample_rate: u32,
    /// Actual negotiated output sample rate (Hz); equals the input rate for
    /// record-only runs.
    pub output_sample_rate: u32,
    /// Capture index at which playback of stimulus sample 0 nominally
    /// began. On real hardware the DAC/mic latency adds an unknown offset
    /// on top of this; deconvolution windows must allow pre-arrival
    /// samples (as `flatfield_dsp::deconv::linear_ir` does).
    pub playback_start: usize,
    /// True if the run was ended via the stop handle.
    pub stopped: bool,
}

impl PartialEq for Capture {
    fn eq(&self, other: &Self) -> bool {
        self.samples == other.samples
            && self.input_sample_rate == other.input_sample_rate
            && self.output_sample_rate == other.output_sample_rate
            && self.playback_start == other.playback_start
            && self.stopped == other.stopped
    }
}

impl Capture {
    /// Capture trimmed so stimulus sample 0 sits at index 0 (nominal).
    pub fn trimmed_to_playback(&self) -> &[f64] {
        if self.playback_start < self.samples.len() {
            &self.samples[self.playback_start..]
        } else {
            &[]
        }
    }
}

/// Audio backend: real hardware ([`crate::CpalBackend`]) or fake
/// ([`crate::FakeBackend`]).
pub trait Backend: Send + Sync {
    fn devices(&self) -> Result<Vec<DeviceInfo>>;

    /// [`Self::devices`] while this backend is playing or recording, or `None`
    /// where listing has to wait for that to end.
    fn devices_beside_sound(&self) -> Option<Result<Vec<DeviceInfo>>> {
        None
    }

    /// Play `req.stimulus` on `output_name` while recording from
    /// `input_name`. Capture starts before playback and runs past the
    /// stimulus end + tail.
    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture>;

    /// Record only. Must not open any output stream.
    fn record(&self, input_name: &str, req: RecordRequest) -> Result<Capture>;

    /// One plain line for the Devices page when an effects layer (e.g.
    /// EasyEffects) sits on the system's default route, from the last
    /// [`Backend::devices`] call. Never blocks.
    fn effects_note(&self) -> Option<String> {
        None
    }
    /// Whether every run on `input_name` checks the microphone's system volume
    /// (unmuted and at 100 %) when asked to ([`RecordRequest::needs_full_mic_volume`]).
    /// Where it cannot, a calibrated loudness must not be trusted.
    fn checks_mic_volume(&self, input_name: &str) -> bool {
        let _ = input_name;
        false
    }

    /// Play `req.loop_samples` as a gapless loop (through the safety
    /// processor) while capturing. `on_chunk` receives each block of captured
    /// mono samples as it arrives, starting with the first sample captured
    /// when playback starts. Runs until `req.stop` is set and the output has
    /// faded to silence, or an error occurs.
    fn play_loop(
        &self,
        output_name: &str,
        input_name: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        let _ = (output_name, input_name, req, on_chunk);
        Err(crate::AudioError::Backend(
            "this backend cannot play a continuous loop".into(),
        ))
    }

    fn play_listen(&self, _: &str, _: ListenStreamRequest) -> Result<()> {
        Err(crate::AudioError::Backend("listen unsupported".into()))
    }
    fn output_volume(&self, output_name: &str) -> Option<crate::listen::SinkGain> {
        let _ = output_name;
        None
    }
    fn listen_effects_warning(&self) -> Option<String> {
        self.effects_note()
    }
}

/// Shared negotiated-rate check used by both backends.
pub(crate) fn check_rates(requested: u32, input: u32, output: u32, allow: bool) -> Result<()> {
    if !allow && (input != requested || output != requested) {
        return Err(crate::AudioError::SampleRateMismatch {
            requested,
            input,
            output,
        });
    }
    Ok(())
}

/// Wraps a backend so that at most one device operation runs at a time:
/// enumeration, record, play-record and play-loop each hold one lock from
/// the first device open to the last handle dropped. ALSA `hw:`/`front:`
/// devices are exclusive, and cpal's enumeration silently skips a device
/// that is busy, so an enumeration running beside a recording (or two
/// recordings) made the mic "not found". Callers that overlap now wait.
pub struct Exclusive {
    lock: std::sync::Mutex<()>,
    inner: std::sync::Arc<dyn Backend>,
}

impl Exclusive {
    /// Serialize every device operation of `inner`.
    pub fn new(inner: std::sync::Arc<dyn Backend>) -> Self {
        Self {
            lock: std::sync::Mutex::new(()),
            inner,
        }
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        // A panic inside one operation must not block every later one.
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Backend for Exclusive {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        // A level sound holds the lock for minutes: a backend that can list
        // beside it does, so an unplugged device is noticed while it plays.
        if let Ok(_g) = self.lock.try_lock() {
            return self.inner.devices();
        }
        self.inner.devices_beside_sound().unwrap_or_else(|| {
            let _g = self.guard();
            self.inner.devices()
        })
    }

    fn effects_note(&self) -> Option<String> {
        // Reads a cached value: no device lock, so a frame never waits.
        self.inner.effects_note()
    }
    fn checks_mic_volume(&self, input_name: &str) -> bool {
        self.inner.checks_mic_volume(input_name)
    }

    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture> {
        let _g = self.guard();
        self.inner.play_record(output_name, input_name, req)
    }

    fn record(&self, input_name: &str, req: RecordRequest) -> Result<Capture> {
        let _g = self.guard();
        self.inner.record(input_name, req)
    }

    fn play_loop(
        &self,
        output_name: &str,
        input_name: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        let _g = self.guard();
        self.inner.play_loop(output_name, input_name, req, on_chunk)
    }

    fn play_listen(&self, o: &str, r: ListenStreamRequest) -> Result<()> {
        let _g = self.guard();
        self.inner.play_listen(o, r)
    }
    fn output_volume(&self, output_name: &str) -> Option<crate::listen::SinkGain> {
        self.inner.output_volume(output_name)
    }
    fn listen_effects_warning(&self) -> Option<String> {
        self.inner.listen_effects_warning()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeBackend;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Counts device operations in flight; each holds its "device" for a
    /// few milliseconds, as a real open does.
    struct Counting {
        inner: FakeBackend,
        now: AtomicUsize,
        max: AtomicUsize,
    }

    impl Counting {
        fn new() -> Self {
            Self {
                inner: FakeBackend::delay_gain(10, 0.5),
                now: AtomicUsize::new(0),
                max: AtomicUsize::new(0),
            }
        }
        fn run<T>(&self, f: impl FnOnce() -> T) -> T {
            let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.max.fetch_max(n, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(3));
            let r = f();
            self.now.fetch_sub(1, Ordering::SeqCst);
            r
        }
    }

    impl Backend for Counting {
        fn devices(&self) -> Result<Vec<DeviceInfo>> {
            self.run(|| self.inner.devices())
        }
        fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
            self.run(|| self.inner.play_record(o, i, req))
        }
        fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
            self.run(|| self.inner.record(i, req))
        }
        fn play_loop(
            &self,
            o: &str,
            i: &str,
            req: LoopStreamRequest,
            on_chunk: &mut dyn FnMut(&[f64]),
        ) -> Result<()> {
            self.run(|| self.inner.play_loop(o, i, req, on_chunk))
        }
    }

    fn hammer(be: &Arc<dyn Backend>) {
        let handles: Vec<_> = (0..4)
            .map(|t| {
                let be = Arc::clone(be);
                std::thread::spawn(move || {
                    for k in 0..20 {
                        match (t + k) % 4 {
                            0 => {
                                be.devices().unwrap();
                            }
                            1 => {
                                be.record("i", RecordRequest::seconds(0.01, 48_000))
                                    .unwrap();
                            }
                            2 => {
                                let req = PlayRecordRequest::new(vec![0.1; 480], 48_000);
                                be.play_record("o", "i", req).unwrap();
                            }
                            _ => {
                                let req = LoopStreamRequest::new(vec![0.1; 480], 48_000);
                                let stop = req.stop.clone();
                                be.play_loop("o", "i", req, &mut |_| stop.stop()).unwrap();
                            }
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    }

    /// Enumeration, noise capture, measurement and the level loop started
    /// from four threads at once never hold a device at the same time.
    #[test]
    fn exclusive_never_overlaps_device_operations() {
        let counting = Arc::new(Counting::new());
        let be: Arc<dyn Backend> = Arc::new(Exclusive::new(counting.clone()));
        hammer(&be);
        assert_eq!(
            counting.max.load(Ordering::SeqCst),
            1,
            "operations overlapped"
        );
        // The same load without the wrapper does overlap: the check can fail.
        let raw = Arc::new(Counting::new());
        let raw_dyn: Arc<dyn Backend> = raw.clone();
        hammer(&raw_dyn);
        assert!(raw.max.load(Ordering::SeqCst) > 1);
    }
}
