//! A PipeWire stream opened through the ALSA `pipewire` PCM with an explicit
//! target node (`pipewire:NODE=<node>`). cpal can only open the PCMs it
//! enumerates, so these streams run on their own thread: nonblocking
//! `readi`/`writei` of interleaved `f32`, calling the same callbacks the
//! cpal streams use. Any xrun (dropped or late samples) is reported as a
//! stream error, never hidden.
//!
//! Playback queues half a second to ride out a busy computer. Stop drops
//! that queue at once: the thread waits for room at most 4 ms at a time, so
//! it sees Stop without finishing a whole transfer. The cut is not
//! faded; the sound server reads ahead, and no fade written after a drop
//! lines up with what was last heard (measured 2026-12-21).

use crate::{AudioError, Result};
use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Period (frames per transfer). Measurement needs no low latency; a long
/// period also asks the sound server for a long cycle (`node.latency`).
const PERIOD_FRAMES: i64 = 2048;
/// Periods in the ring: 24576 frames, 512 ms at 48 kHz. A busy computer
/// (load ~10 from parallel builds) starved the old 85 ms ring and dropped
/// audio mid-sweep; half a second rides that out. The extra latency costs
/// nothing: the timing-reference chirps cancel it, Stop drops it, and a
/// run waits [`MAX_BUFFER_FRAMES`] longer so the tail is never cut.
const BUFFER_PERIODS: i64 = 12;
/// The largest ring we accept (a larger grant would outlast the extra wait
/// a run allows for it).
pub(crate) const MAX_BUFFER_FRAMES: usize = (PERIOD_FRAMES * BUFFER_PERIODS) as usize;

use crate::cpal_backend::PwCb as Cb;

/// An opened (prepared, not yet started) PipeWire stream.
pub(crate) struct AlsaStream {
    pending: Option<(PCM, Cb)>,
    channels: usize,
    period: usize,
    run: Arc<AtomicBool>,
    errored: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Open `node` for capture (`input`) or playback at exactly `rate`,
/// interleaved `f32` (PipeWire's own format: no conversion), with at least
/// `channels` channels. Returns the PCM and its channel count.
pub(crate) fn open(node: &str, input: bool, rate: u32, channels: u16) -> Result<(PCM, u16)> {
    crate::pipewire::prepare_env_once();
    let err = |e: alsa::Error| AudioError::Backend(e.to_string());
    let dir = if input {
        Direction::Capture
    } else {
        Direction::Playback
    };
    let pcm = PCM::new(
        &format!("{}{node}", crate::pipewire::NODE_PREFIX),
        dir,
        true,
    )
    .map_err(err)?;
    let got_ch = {
        let hwp = HwParams::any(&pcm).map_err(err)?;
        hwp.set_access(Access::RWInterleaved).map_err(err)?;
        hwp.set_format(Format::float()).map_err(err)?;
        hwp.set_channels(u32::from(channels.max(1))).map_err(err)?;
        hwp.set_rate(rate, ValueOr::Nearest).map_err(err)?;
        hwp.set_period_size_near(PERIOD_FRAMES, ValueOr::Nearest)
            .map_err(err)?;
        hwp.set_buffer_size_near(PERIOD_FRAMES * BUFFER_PERIODS)
            .map_err(err)?;
        pcm.hw_params(&hwp).map_err(err)?;
        let cur = pcm.hw_params_current().map_err(err)?;
        let buffer = cur.get_buffer_size().map_err(err)?;
        if buffer as usize > MAX_BUFFER_FRAMES || buffer < PERIOD_FRAMES * 2 {
            return Err(AudioError::Backend(format!(
                "sound server gave a {buffer}-frame buffer (want {MAX_BUFFER_FRAMES})"
            )));
        }
        let got = cur.get_rate().map_err(err)?;
        if got != rate {
            return Err(AudioError::SampleRateMismatch {
                requested: rate,
                input: got,
                output: got,
            });
        }
        cur.get_channels().map_err(err)? as u16
    };
    Ok((pcm, got_ch))
}

impl AlsaStream {
    pub(crate) fn new(pcm: PCM, channels: u16, cb: Cb, errored: Arc<AtomicBool>) -> Self {
        let period = pcm
            .hw_params_current()
            .and_then(|h| h.get_period_size())
            .unwrap_or(PERIOD_FRAMES) as usize;
        Self {
            pending: Some((pcm, cb)),
            channels: channels.max(1) as usize,
            period: period.max(1),
            run: Arc::new(AtomicBool::new(true)),
            errored,
            thread: None,
        }
    }

    /// Start the stream thread.
    pub(crate) fn play(&mut self) -> Result<()> {
        let Some((pcm, mut cb)) = self.pending.take() else {
            return Ok(());
        };
        let run = Arc::clone(&self.run);
        let errored = Arc::clone(&self.errored);
        let mut buf = vec![0.0f32; self.period * self.channels];
        let channels = self.channels;
        let handle = std::thread::Builder::new()
            .name("flatfield-pw".into())
            .spawn(move || {
                let Ok(io) = pcm.io_f32() else {
                    errored.store(true, Ordering::Relaxed);
                    return;
                };
                if matches!(cb, Cb::Input(_)) && pcm.start().is_err() {
                    errored.store(true, Ordering::Relaxed);
                    return;
                }
                while run.load(Ordering::Relaxed) {
                    if matches!(&cb, Cb::Output(_, stop) if stop.is_stopped()) {
                        // Leave now; the drop below discards what is queued.
                        break;
                    }
                    let res = match pcm.wait(Some(4)) {
                        Ok(false) => continue,
                        Err(e) => Err(e),
                        Ok(true) => match &mut cb {
                            Cb::Input(f) => io.readi(&mut buf).map(|n| f(&buf[..n * channels])),
                            Cb::Output(f, _) => {
                                f(&mut buf);
                                io.writei(&buf).map(|n| {
                                    if n * channels != buf.len() {
                                        errored.store(true, Ordering::Relaxed);
                                    }
                                })
                            }
                        },
                    };
                    if let Err(e) = res {
                        // Samples were lost or late: never hide that, and
                        // keep the stream (and its node) alive as before.
                        errored.store(true, Ordering::Relaxed);
                        if pcm.try_recover(e, true).is_err() {
                            break;
                        }
                    }
                }
                let _ = pcm.drop();
            })
            .map_err(|e| AudioError::Backend(e.to_string()))?;
        self.thread = Some(handle);
        Ok(())
    }
}

impl Drop for AlsaStream {
    fn drop(&mut self) {
        self.run.store(false, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            // A frozen server must not hold the caller: give up after a second.
            let end = Instant::now() + Duration::from_secs(1);
            while !t.is_finished() {
                if Instant::now() >= end {
                    self.errored.store(true, Ordering::Relaxed);
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let _ = t.join();
        }
    }
}
