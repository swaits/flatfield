//! A PipeWire stream opened through the ALSA `pipewire` PCM with an explicit
//! target node (`pipewire:NODE=<node>`). cpal can only open the PCMs it
//! enumerates, so these streams run on their own thread: blocking
//! `readi`/`writei` of interleaved `f32`, calling the same callbacks the
//! cpal streams use. Any xrun (dropped or late samples) is reported as a
//! stream error, never hidden.

use crate::{AudioError, Result};
use alsa::pcm::{Access, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

const PERIOD_FRAMES: i64 = 1024;

type InputCb = Box<dyn FnMut(&[f32]) + Send>;
type OutputCb = Box<dyn FnMut(&mut [f32]) + Send>;

enum Cb {
    Input(InputCb),
    Output(OutputCb),
}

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
    crate::pipewire::set_stream_props_once();
    let err = |e: alsa::Error| AudioError::Backend(e.to_string());
    let dir = if input {
        Direction::Capture
    } else {
        Direction::Playback
    };
    let pcm = PCM::new(
        &format!("{}{node}", crate::pipewire::NODE_PREFIX),
        dir,
        false,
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
        hwp.set_buffer_size_near(PERIOD_FRAMES * 4).map_err(err)?;
        pcm.hw_params(&hwp).map_err(err)?;
        let cur = pcm.hw_params_current().map_err(err)?;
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
    pub(crate) fn input(pcm: PCM, channels: u16, cb: InputCb, errored: Arc<AtomicBool>) -> Self {
        Self::new(pcm, channels, Cb::Input(cb), errored)
    }

    pub(crate) fn output(pcm: PCM, channels: u16, cb: OutputCb, errored: Arc<AtomicBool>) -> Self {
        Self::new(pcm, channels, Cb::Output(cb), errored)
    }

    fn new(pcm: PCM, channels: u16, cb: Cb, errored: Arc<AtomicBool>) -> Self {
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
                while run.load(Ordering::Relaxed) {
                    let res = match &mut cb {
                        Cb::Input(f) => io.readi(&mut buf).map(|n| f(&buf[..n * channels])),
                        Cb::Output(f) => {
                            f(&mut buf);
                            io.writei(&buf).map(|_| ())
                        }
                    };
                    if let Err(e) = res {
                        // Samples were lost or late: never hide that.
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
            let _ = t.join();
        }
    }
}
