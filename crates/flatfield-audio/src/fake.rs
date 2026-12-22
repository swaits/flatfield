//! Fake in-memory backend for tests: the (safety-processed) stimulus is
//! looped back through a caller closure modelling speaker+room+mic
//! (e.g. a delay + gain). Never touches real audio hardware.

use crate::backend::{
    Backend, Capture, LoopStreamRequest, PlayRecordRequest, RecordRequest, check_rates,
};
use crate::safety::SafetyProcessor;
use crate::{DeviceInfo, Result};

/// Render chunk size, modelling a callback period.
const CHUNK: usize = 256;
/// Block size of the fake continuous loop (about 43 ms at 48 kHz).
const LOOP_BLOCK: usize = 2048;

type Loopback = Box<dyn Fn(&[f64]) -> Vec<f64> + Send + Sync>;

/// A [`Backend`] that runs entirely in memory.
pub struct FakeBackend {
    loopback: Loopback,
    input_rate: Option<u32>,
    output_rate: Option<u32>,
    /// If set, the (simulated) user hits stop after this many played
    /// samples — the request's own [`crate::StopHandle`] is triggered.
    pub stop_after_samples: Option<usize>,
    /// Samples returned by record-only runs (ambient noise model).
    pub ambient: Vec<f64>,
    /// How much faster than real time [`Backend::play_loop`] runs (0 = as
    /// fast as possible). Keeps GUI tests quick without spinning a core.
    pub loop_speedup: f64,
    /// Peak sample level (linear) that reached each output channel in the
    /// last [`Backend::play_loop`], as `(channel, peak)`.
    pub loop_peaks: std::sync::Mutex<Vec<(usize, f64)>>,
    /// Wall-clock pause between the 1/20 s progress reports of
    /// [`Backend::play_record`], so progress arrives continuously like a real
    /// run instead of all at the end (default 1 ms, about 50x real time; use
    /// `Duration::from_millis(50)` for real time, zero for none).
    pub progress_pace: std::time::Duration,
    /// The answer to [`Backend::checks_mic_volume`]: true models PipeWire, which
    /// checks the microphone's volume; false models raw ALSA, which cannot.
    pub checks_mic_volume: bool,
    /// Optional simulated output volume returned by [`Backend::output_volume`].
    pub output_volume: std::sync::Mutex<Option<crate::listen::SinkGain>>,
}

impl FakeBackend {
    /// Identity loopback with a pure delay and gain: models latency and a
    /// flat speaker/mic chain.
    pub fn delay_gain(delay_samples: usize, gain: f64) -> Self {
        Self::with_closure(move |played| {
            let mut out = vec![0.0; played.len() + delay_samples];
            for (i, &s) in played.iter().enumerate() {
                out[i + delay_samples] = s * gain;
            }
            out
        })
    }

    /// Loopback through an arbitrary closure. The closure receives the
    /// exact samples that would reach the DAC (after ramp-up, ceiling and
    /// stop fade) and returns what the mic "hears".
    pub fn with_closure<F>(f: F) -> Self
    where
        F: Fn(&[f64]) -> Vec<f64> + Send + Sync + 'static,
    {
        Self {
            loopback: Box::new(f),
            input_rate: None,
            output_rate: None,
            stop_after_samples: None,
            ambient: Vec::new(),
            loop_speedup: 10.0,
            loop_peaks: std::sync::Mutex::new(Vec::new()),
            progress_pace: std::time::Duration::from_millis(1),
            checks_mic_volume: true,
            output_volume: std::sync::Mutex::new(None),
        }
    }

    /// Force negotiated rates (to test the mismatch error path).
    pub fn with_rates(mut self, input: u32, output: u32) -> Self {
        self.input_rate = Some(input);
        self.output_rate = Some(output);
        self
    }
}

impl Backend for FakeBackend {
    fn checks_mic_volume(&self, _input_name: &str) -> bool {
        self.checks_mic_volume
    }
    fn output_volume(&self, _output_name: &str) -> Option<crate::listen::SinkGain> {
        self.output_volume.lock().ok().and_then(|v| v.clone())
    }

    fn devices_beside_sound(&self) -> Option<Result<Vec<DeviceInfo>>> {
        Some(self.devices())
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(vec![
            DeviceInfo {
                name: "Fake Output".into(),
                is_input: false,
                is_output: true,
                is_default_input: false,
                is_default_output: true,
                is_measurement_mic: false,
                default_input_config: None,
                default_output_config: Some(crate::StreamConfigDesc {
                    channels: 2,
                    sample_rate: 48_000,
                    sample_format: "F32".into(),
                }),
                supported_sample_rates: vec![44_100, 48_000],
                max_channels: 2,
                card_desc: None,
            },
            DeviceInfo {
                name: "Fake UMIK-2".into(),
                is_input: true,
                is_output: false,
                is_default_input: true,
                is_default_output: false,
                is_measurement_mic: true,
                default_input_config: Some(crate::StreamConfigDesc {
                    channels: 1,
                    sample_rate: 48_000,
                    sample_format: "F32".into(),
                }),
                default_output_config: None,
                supported_sample_rates: vec![44_100, 48_000],
                max_channels: 1,
                card_desc: None,
            },
        ])
    }

    fn play_record(
        &self,
        _output_name: &str,
        _input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture> {
        let in_rate = self.input_rate.unwrap_or(req.sample_rate);
        let out_rate = self.output_rate.unwrap_or(req.sample_rate);
        check_rates(req.sample_rate, in_rate, out_rate, req.allow_rate_mismatch)?;
        if req.max_output_channel() >= 2 {
            return Err(crate::AudioError::ChannelOutOfRange {
                channel: req.max_output_channel(),
                channels: 2,
            });
        }

        // Render playback in chunks through the safety processor, exactly
        // as the real callback path does.
        let mut safety = SafetyProcessor::new(req.ceiling_dbfs, req.stop.clone());
        let mut played: Vec<f64> = Vec::with_capacity(req.stimulus.len());
        let mut stopped = false;
        let mut idx = 0;
        while idx < req.stimulus.len() {
            if let Some(at) = self.stop_after_samples
                && idx >= at
            {
                req.stop.stop();
            }
            let end = (idx + CHUNK).min(req.stimulus.len());
            let mut chunk: Vec<f32> = req.stimulus[idx..end].iter().map(|&s| s as f32).collect();
            safety.process(&mut chunk);
            played.extend(chunk.iter().map(|&s| s as f64));
            idx = end;
            if safety.is_silent_after_stop() {
                stopped = true;
                break;
            }
        }
        if req.stop.is_stopped() {
            stopped = true;
        }

        let heard = (self.loopback)(&played);
        let total = req.pre_roll_samples + req.stimulus.len() + req.tail_samples;
        let mut samples = vec![0.0f64; total];
        for (i, &s) in heard.iter().enumerate() {
            let at = req.pre_roll_samples + i;
            if at < total {
                samples[at] += s;
            }
        }
        // Ambient noise under everything, if modelled.
        for (i, s) in samples.iter_mut().enumerate() {
            if !self.ambient.is_empty() {
                *s += self.ambient[i % self.ambient.len()];
            }
        }
        // Live progress as a real run would report it: every 1/20 s of audio
        // after playback starts (the mic hears every channel in one capture).
        if let Some(p) = &req.progress {
            let step = (req.sample_rate as usize / 20).max(1);
            let after = &samples[req.pre_roll_samples.min(total)..];
            let mut at = 0;
            while at < after.len() {
                let end = (at + step).min(after.len());
                let peak = after[at..end].iter().fold(0.0f64, |m, v| m.max(v.abs()));
                (p.0)(end, peak);
                at = end;
                if req.stop.is_stopped() {
                    // Stopped mid-run: real hardware silences within a
                    // callback period and the stream ends there. Mark the
                    // capture stopped (the render-loop check above has already
                    // passed) and stop reporting; grinding through the rest
                    // of the buffer at CPU speed stretched stop latency to
                    // seconds under SCHED_IDLE test runs.
                    stopped = true;
                    break;
                }
                if !self.progress_pace.is_zero() {
                    std::thread::sleep(self.progress_pace);
                }
            }
        }
        Ok(Capture {
            samples,
            input_sample_rate: in_rate,
            output_sample_rate: out_rate,
            playback_start: req.pre_roll_samples,
            stopped,
        })
    }

    fn play_loop(
        &self,
        _output_name: &str,
        _input_name: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        let in_rate = self.input_rate.unwrap_or(req.sample_rate);
        let out_rate = self.output_rate.unwrap_or(req.sample_rate);
        check_rates(req.sample_rate, in_rate, out_rate, req.allow_rate_mismatch)?;
        let channels = req.channels();
        if let Some(&bad) = channels.iter().find(|&&c| c >= 2) {
            return Err(crate::AudioError::ChannelOutOfRange {
                channel: bad,
                channels: 2,
            });
        }
        if let Ok(mut p) = self.loop_peaks.lock() {
            *p = channels.iter().map(|&c| (c, 0.0)).collect();
        }
        if req.loop_samples.is_empty() {
            return Ok(());
        }
        let mut safety = SafetyProcessor::new(req.ceiling_dbfs, req.stop.clone());
        // Mic signal still ringing from earlier blocks (loopback latency).
        let mut carry: Vec<f64> = Vec::new();
        let mut pos = 0usize;
        let mut captured = 0usize;
        loop {
            if let Some(at) = self.stop_after_samples
                && captured >= at
            {
                req.stop.stop();
            }
            let mut chunk: Vec<f32> = (0..LOOP_BLOCK)
                .map(|k| (req.loop_samples[(pos + k) % req.loop_samples.len()] * req.gain()) as f32)
                .collect();
            pos = (pos + LOOP_BLOCK) % req.loop_samples.len();
            req.played
                .fetch_add(LOOP_BLOCK as u64, std::sync::atomic::Ordering::Relaxed);
            safety.process(&mut chunk);
            let played: Vec<f64> = chunk.iter().map(|&s| f64::from(s)).collect();
            // The same samples go to every channel that plays.
            let peak = played.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            if let Ok(mut p) = self.loop_peaks.lock() {
                for (_, v) in p.iter_mut() {
                    *v = v.max(peak);
                }
            }
            let heard = (self.loopback)(&played);
            if carry.len() < heard.len() {
                carry.resize(heard.len(), 0.0);
            }
            for (c, h) in carry.iter_mut().zip(&heard) {
                *c += h;
            }
            let mut block: Vec<f64> = carry.drain(..LOOP_BLOCK.min(carry.len())).collect();
            block.resize(LOOP_BLOCK, 0.0);
            if !self.ambient.is_empty() {
                for (k, s) in block.iter_mut().enumerate() {
                    *s += self.ambient[(captured + k) % self.ambient.len()];
                }
            }
            captured += LOOP_BLOCK;
            on_chunk(&block);
            if safety.is_silent_after_stop() {
                return Ok(());
            }
            if self.loop_speedup > 0.0 {
                std::thread::sleep(std::time::Duration::from_secs_f64(
                    LOOP_BLOCK as f64 / f64::from(req.sample_rate) / self.loop_speedup,
                ));
            }
        }
    }

    fn play_listen(&self, out: &str, req: crate::listen::ListenStreamRequest) -> Result<()> {
        crate::listen::check_expected_volume(
            self.output_volume(out).as_ref(),
            req.controls.expected_volume.as_ref(),
        )?;
        let mut m = crate::listen::ListenMixer::new(&req);
        let (mut buf, mut n, mut pk) = (vec![0.0f32; CHUNK * 2], 0, [0.0f64; 2]);
        while !m.is_silent_after_stop() {
            if self.stop_after_samples.is_some_and(|at| n >= at) {
                req.stop.stop();
            }
            m.render_interleaved(&mut buf, 2);
            for f in buf.as_chunks::<2>().0 {
                pk = [
                    pk[0].max(f64::from(f[0]).abs()),
                    pk[1].max(f64::from(f[1]).abs()),
                ];
            }
            n += CHUNK;
            if self.loop_speedup > 0.0 {
                let s = CHUNK as f64 / f64::from(req.sample_rate) / self.loop_speedup;
                std::thread::sleep(std::time::Duration::from_secs_f64(s));
            }
        }
        if let Ok(mut p) = self.loop_peaks.lock() {
            *p = vec![(0, pk[0]), (1, pk[1])];
        }
        Ok(())
    }

    fn record(&self, _input_name: &str, req: RecordRequest) -> Result<Capture> {
        let rate = self.input_rate.unwrap_or(req.sample_rate);
        check_rates(req.sample_rate, rate, rate, req.allow_rate_mismatch)?;
        let samples: Vec<f64> = (0..req.samples)
            .map(|i| {
                if self.ambient.is_empty() {
                    0.0
                } else {
                    self.ambient[i % self.ambient.len()]
                }
            })
            .collect();
        Ok(Capture {
            samples,
            input_sample_rate: rate,
            output_sample_rate: rate,
            playback_start: 0,
            stopped: req.stop.is_stopped(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal::measure_meters;

    #[test]
    fn progress_arrives_continuously_not_at_the_end() {
        use std::sync::{Arc, Mutex};
        use std::time::Instant;
        let b = FakeBackend::delay_gain(0, 1.0);
        let seen: Arc<Mutex<Vec<(usize, Instant)>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let mut req = PlayRecordRequest::new(tone(0.1, 48_000), 48_000);
        req.progress = Some(crate::CaptureProgress(Arc::new(move |pos, _| {
            sink.lock().unwrap().push((pos, Instant::now()));
        })));
        b.play_record("o", "i", req).unwrap();
        let v = seen.lock().unwrap();
        assert!(v.len() >= 20, "{} reports", v.len());
        let span = v.last().unwrap().1 - v.first().unwrap().1;
        assert!(span.as_millis() >= 15, "all reports within {span:?}");
    }

    fn tone(amp: f64, n: usize) -> Vec<f64> {
        (0..n)
            .map(|i| amp * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 48_000.0).sin())
            .collect()
    }

    #[test]
    fn loopback_delay_and_gain() {
        let be = FakeBackend::delay_gain(480, 0.5);
        let mut req = PlayRecordRequest::new(tone(0.1, 4800), 48_000);
        req.ceiling_dbfs = 0.0; // don't let the ceiling change the tone
        let cap = be.play_record("o", "i", req.clone()).unwrap();
        assert_eq!(cap.input_sample_rate, 48_000);
        assert_eq!(cap.playback_start, req.pre_roll_samples);
        // Pre-roll + delay region is silent; signal present after delay.
        let start = cap.playback_start + 480;
        assert!(cap.samples[..cap.playback_start].iter().all(|s| *s == 0.0));
        let seg = &cap.samples[start + 1000..start + 3000];
        let m = measure_meters(seg);
        // 0.1 amp * 0.5 gain sine -> peak -26 dBFS (after ramp-up settles).
        assert!((m.peak_dbfs - (-26.0)).abs() < 0.5, "{}", m.peak_dbfs);
    }

    #[test]
    fn ceiling_enforced_on_fake_backend() {
        let be = FakeBackend::delay_gain(0, 1.0);
        let req = PlayRecordRequest::new(tone(1.0, 48_000), 48_000); // 0 dBFS tone
        let cap = be.play_record("o", "i", req).unwrap();
        let m = measure_meters(cap.trimmed_to_playback());
        assert!(
            m.peak_dbfs <= crate::safety::DEFAULT_CEILING_DBFS + 0.01,
            "peak {}",
            m.peak_dbfs
        );
    }

    #[test]
    fn stop_fades_and_ends_run_on_fake_backend() {
        let mut be = FakeBackend::delay_gain(0, 1.0);
        be.stop_after_samples = Some(2_000);
        let mut req = PlayRecordRequest::new(tone(0.1, 48_000), 48_000);
        req.ceiling_dbfs = 0.0;
        let cap = be.play_record("o", "i", req).unwrap();
        assert!(cap.stopped);
        let played = cap.trimmed_to_playback();
        // Well past stop + fade (240 samples) + one chunk, output is silent.
        assert!(played[4_000..].iter().all(|s| *s == 0.0));
        // But it was audible before the stop.
        assert!(played[..2_000].iter().any(|s| s.abs() > 0.01));
    }

    #[test]
    fn ramp_up_from_silence_on_fake_backend() {
        let be = FakeBackend::delay_gain(0, 1.0);
        let mut stim = vec![0.0; 4800];
        stim.iter_mut().for_each(|s| *s = 0.1);
        let mut req = PlayRecordRequest::new(stim, 48_000);
        req.ceiling_dbfs = 0.0;
        let cap = be.play_record("o", "i", req).unwrap();
        let p = cap.trimmed_to_playback();
        assert!(p[0].abs() < 1e-6);
        assert!(p[479] < 0.1 && p[479] > 0.09, "{}", p[479]);
        assert!((p[1000] - 0.1).abs() < 1e-6);
    }

    #[test]
    fn rate_mismatch_errors_unless_allowed() {
        let be = FakeBackend::delay_gain(0, 1.0).with_rates(44_100, 48_000);
        let req = PlayRecordRequest::new(tone(0.1, 100), 48_000);
        assert!(matches!(
            be.play_record("o", "i", req),
            Err(crate::AudioError::SampleRateMismatch { .. })
        ));
        let mut req = PlayRecordRequest::new(tone(0.1, 100), 48_000);
        req.allow_rate_mismatch = true;
        let cap = be.play_record("o", "i", req).unwrap();
        assert_eq!(cap.input_sample_rate, 44_100);
        assert_eq!(cap.output_sample_rate, 48_000);
    }

    #[test]
    fn fake_devices_flag_umik() {
        let be = FakeBackend::delay_gain(0, 1.0);
        let devs = be.devices().unwrap();
        assert!(devs.iter().any(|d| d.is_measurement_mic));
    }
}
