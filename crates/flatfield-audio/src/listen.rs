//! Stereo A/B playback: lockstep crossfade, [`SafetyProcessor`], PipeWire & cpal output.

use crate::device::{find_device, pick_config};
use crate::pipewire::{self, GraphSource, PwGraph, Server};
use crate::safety::SafetyProcessor;
use crate::{AudioError, Result, StopHandle};
use cpal::Sample;
use cpal::traits::{DeviceTrait, StreamTrait};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const CROSSFADE_S: f64 = 0.025;

#[derive(Debug)]
pub struct ListenControls {
    pub corrected: AtomicBool,
    pub pos_frames: AtomicUsize,
    pub seek_to: AtomicUsize,
    pub expected_volume: Option<SinkGain>,
    pub buffer_frames: AtomicUsize,
    pub min_fill_frames: AtomicUsize,
    pub xruns: AtomicUsize,
    pub frames_written: AtomicUsize,
}
impl ListenControls {
    #[must_use]
    pub fn new(on: bool) -> Self {
        Self {
            corrected: AtomicBool::new(on),
            pos_frames: AtomicUsize::new(0),
            seek_to: AtomicUsize::new(usize::MAX),
            expected_volume: None,
            buffer_frames: AtomicUsize::new(0),
            min_fill_frames: AtomicUsize::new(usize::MAX),
            xruns: AtomicUsize::new(0),
            frames_written: AtomicUsize::new(0),
        }
    }
    #[must_use]
    pub fn with_expected_volume(mut self, vol: Option<SinkGain>) -> Self {
        self.expected_volume = vol;
        self
    }
}

#[derive(Clone, Debug)]
pub struct ListenStreamRequest {
    pub dry: Arc<[Vec<f32>; 2]>,
    pub wet: Arc<[Vec<f32>; 2]>,
    pub sample_rate: u32,
    pub ceiling_dbfs: f64,
    pub stop: StopHandle,
    pub controls: Arc<ListenControls>,
}

pub struct ListenMixer {
    dry: Arc<[Vec<f32>; 2]>,
    wet: Arc<[Vec<f32>; 2]>,
    len: usize,
    pos: usize,
    fade_t: f32,
    fade_step: f32,
    safety: [SafetyProcessor; 2],
    controls: Arc<ListenControls>,
}
impl ListenMixer {
    #[must_use]
    pub fn new(r: &ListenStreamRequest) -> Self {
        let len = r.dry[0]
            .len()
            .min(r.dry[1].len())
            .min(r.wet[0].len())
            .min(r.wet[1].len());
        let fs = f64::from(r.sample_rate.max(1));
        let (up, dn) = (
            (0.01 * fs).round().max(1.0) as usize,
            (0.005 * fs).round().max(1.0) as usize,
        );
        let mk = |_| SafetyProcessor::with_ramps(r.ceiling_dbfs, r.stop.clone(), up, dn);
        Self {
            dry: Arc::clone(&r.dry),
            wet: Arc::clone(&r.wet),
            len,
            pos: 0,
            fade_t: f32::from(u8::from(r.controls.corrected.load(Ordering::SeqCst))),
            fade_step: 1.0 / (CROSSFADE_S * fs).round().max(1.0) as f32,
            safety: std::array::from_fn(mk),
            controls: Arc::clone(&r.controls),
        }
    }

    pub fn render_interleaved(&mut self, out: &mut [f32], channels: usize) {
        let ch = channels.max(1);
        if self.len == 0 {
            out.fill(0.0);
            return;
        }
        let seek = self.controls.seek_to.swap(usize::MAX, Ordering::SeqCst);
        if seek < self.len {
            self.pos = seek;
        }
        let tgt = f32::from(u8::from(self.controls.corrected.load(Ordering::SeqCst)));
        let (mut bl, mut br) = ([0.0f32; 256], [0.0f32; 256]);
        for chunk in out.chunks_mut(256 * ch) {
            let n = chunk.len() / ch;
            for i in 0..n {
                self.fade_t += (tgt - self.fade_t).clamp(-self.fade_step, self.fade_step);
                let w = 0.5 - 0.5 * (std::f32::consts::PI * self.fade_t).cos();
                let p = self.pos;
                bl[i] = (1.0 - w) * self.dry[0][p] + w * self.wet[0][p];
                br[i] = (1.0 - w) * self.dry[1][p] + w * self.wet[1][p];
                self.pos = (p + 1) % self.len;
            }
            self.safety[0].process(&mut bl[..n]);
            self.safety[1].process(&mut br[..n]);
            for (i, f) in chunk.chunks_exact_mut(ch).enumerate() {
                if ch == 1 {
                    f[0] = 0.5 * (bl[i] + br[i]);
                } else {
                    (f[0], f[1]) = (bl[i], br[i]);
                    f[2..].fill(0.0);
                }
            }
        }
        self.controls.pos_frames.store(self.pos, Ordering::Relaxed);
    }

    #[must_use]
    pub fn is_silent_after_stop(&self) -> bool {
        self.safety[0].is_silent_after_stop() && self.safety[1].is_silent_after_stop()
    }
}

#[must_use]
pub fn detect_effects_warning(g: &PwGraph) -> Option<String> {
    let pfx = ["easyeffects", "ee_", "flatfield_", "effect_input."];
    let fx = g.nodes.iter().any(|n| {
        pfx.iter().any(|p| n.name.starts_with(p))
            || n.name.contains("filter_chain")
            || n.name.contains("filter-chain")
    });
    let virt = g
        .default_sink
        .as_deref()
        .and_then(|n| g.node(n))
        .is_some_and(|n| !n.is_hardware());
    (fx || virt).then(|| "A sound filter (such as EasyEffects or a filter chain) may already be running. Turn it off while listening so the correction isn't applied twice.".into())
}

pub(crate) fn play_output(s: &dyn GraphSource, out: &str, r: ListenStreamRequest) -> Result<()> {
    if r.dry[0].is_empty() || r.wet[0].is_empty() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if let Some(node) = pipewire::node_of(out) {
        return play_pipewire(s, out, node, r);
    }
    let _ = s;
    play_cpal(out, r)
}

#[cfg(target_os = "linux")]
fn raise_audio_priority(allow_rt: bool) {
    // SAFETY: reads limits and raises only the calling thread's priority; EPERM is ignored.
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, -11);
        let (mut lim, mut rt): (libc::rlimit, libc::rlimit) =
            (std::mem::zeroed(), std::mem::zeroed());
        if allow_rt
            && libc::getrlimit(libc::RLIMIT_RTTIME, &raw mut lim) == 0
            && lim.rlim_cur == libc::RLIM_INFINITY
            && libc::getrlimit(libc::RLIMIT_RTPRIO, &raw mut rt) == 0
            && rt.rlim_cur >= 20
        {
            let p = libc::sched_param { sched_priority: 20 };
            let _ = libc::sched_setscheduler(
                0,
                libc::SCHED_RR | libc::SCHED_RESET_ON_FORK,
                &raw const p,
            );
        }
    }
}

#[cfg(target_os = "linux")]
struct SinkWatch(Option<(std::process::Child, std::thread::JoinHandle<Option<String>>)>);
#[cfg(target_os = "linux")]
impl SinkWatch {
    fn finish(mut self) -> Option<String> {
        let (mut c, th) = self.0.take()?;
        let _ = (c.kill(), c.wait());
        th.join().ok().flatten()
    }
}
#[cfg(target_os = "linux")]
impl Drop for SinkWatch {
    fn drop(&mut self) {
        if let Some((mut c, th)) = self.0.take() {
            let _ = (c.kill(), c.wait(), th.join());
        }
    }
}

#[cfg(target_os = "linux")]
fn play_pipewire(
    src: &dyn GraphSource,
    out: &str,
    node: &str,
    r: ListenStreamRequest,
) -> Result<()> {
    use alsa::pcm::{Access, Format, HwParams, PCM};
    use alsa::{Direction, ValueOr};
    let Server::Graph(g) = src.snapshot() else {
        return Err(AudioError::DeviceNotFound(out.into()));
    };
    let hw = g
        .hardware_node(node)
        .ok_or_else(|| AudioError::DeviceNotFound(out.into()))?
        .clone();
    let rate = pipewire::native_rate(&g, &hw, r.sample_rate)
        .ok_or_else(|| AudioError::NotDirect(pipewire::RATE_UNKNOWN.into()))?;
    if rate != r.sample_rate {
        return Err(AudioError::SampleRateMismatch {
            requested: r.sample_rate,
            input: rate,
            output: rate,
        });
    }
    let cur_gain = SinkGain::from_node(&hw);
    if let Some(expected) = &r.controls.expected_volume
        && cur_gain.moved_from(expected)
    {
        return Err(AudioError::Backend(
            "The volume changed since Level, so check it on the Level page before listening."
                .into(),
        ));
    }
    let baseline = r.controls.expected_volume.clone().unwrap_or(cur_gain);
    let node_name = node.to_string();
    std::thread::Builder::new()
        .name("flatfield-listen".into())
        .spawn(move || {
            raise_audio_priority(false);
            let watch = SinkWatch(spawn_sink_watch(hw.id, baseline, r.stop.clone()));
            raise_audio_priority(true);
            if r.stop.is_stopped() {
                return watch
                    .finish()
                    .map_or(Ok(()), |m| Err(AudioError::Backend(m)));
            }
            pipewire::prepare_env_once();
            let open = || -> std::result::Result<(PCM, u32, usize, usize, usize), alsa::Error> {
                let pcm = PCM::new(
                    &format!("{}{node_name}", pipewire::NODE_PREFIX),
                    Direction::Playback,
                    true,
                )?;
                let (got, ch, per, bsz) = {
                    let h = HwParams::any(&pcm)?;
                    h.set_access(Access::RWInterleaved)?;
                    h.set_format(Format::float())?;
                    h.set_channels(u32::from(hw.channels.max(2)))?;
                    h.set_rate(rate, ValueOr::Nearest)?;
                    h.set_period_size_near(2048, ValueOr::Nearest)?;
                    h.set_buffer_size_near(24576)?;
                    pcm.hw_params(&h)?;
                    let c = pcm.hw_params_current()?;
                    (
                        c.get_rate()?,
                        c.get_channels()? as usize,
                        c.get_period_size()?.max(1) as usize,
                        c.get_buffer_size()?.max(1) as usize,
                    )
                };
                Ok((pcm, got, ch, per, bsz))
            };
            let (pcm, got, ch, per, bsz) =
                open().map_err(|e| AudioError::Backend(e.to_string()))?;
            if got != rate {
                return Err(AudioError::SampleRateMismatch {
                    requested: rate,
                    input: got,
                    output: got,
                });
            }
            r.controls.buffer_frames.store(bsz, Ordering::Relaxed);
            let io = pcm
                .io_f32()
                .map_err(|e| AudioError::Backend(e.to_string()))?;
            let (mut mx, mut buf, mut lost, mut last_w, mut primed) = (
                ListenMixer::new(&r),
                vec![0.0f32; per * ch],
                false,
                Instant::now(),
                false,
            );
            let stall_limit = if watch.0.is_some() {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(120)
            };
            let note_err = |pcm: &PCM, e: alsa::Error| -> bool {
                if e.errno() == 32 || matches!(pcm.state(), alsa::pcm::State::XRun) {
                    r.controls.xruns.fetch_add(1, Ordering::Relaxed);
                    r.controls.min_fill_frames.store(0, Ordering::Relaxed);
                }
                pcm.try_recover(e, true).is_ok()
            };
            while !r.stop.is_stopped() && !lost {
                match pcm.avail_update() {
                    Ok(avail) => {
                        let avail = avail.max(0) as usize;
                        if primed || avail < per {
                            primed = true;
                            r.controls
                                .min_fill_frames
                                .fetch_min(bsz.saturating_sub(avail), Ordering::Relaxed);
                        }
                        if avail >= per {
                            mx.render_interleaved(&mut buf, ch);
                            let mut w = 0;
                            while w < per && !r.stop.is_stopped() && !lost {
                                match io.writei(&buf[w * ch..]) {
                                    Ok(n) if n > 0 => {
                                        w += n;
                                        r.controls.frames_written.fetch_add(n, Ordering::Relaxed);
                                        last_w = Instant::now();
                                    }
                                    Ok(_) => {
                                        let _ = pcm.wait(Some(2));
                                    }
                                    Err(e)
                                        if std::io::Error::from_raw_os_error(e.errno()).kind()
                                            == std::io::ErrorKind::WouldBlock =>
                                    {
                                        let _ = pcm.wait(Some(2));
                                    }
                                    Err(e) if note_err(&pcm, e) => {}
                                    Err(_) => lost = true,
                                }
                            }
                            continue;
                        }
                    }
                    Err(e) if note_err(&pcm, e) => continue,
                    Err(_) => {
                        lost = true;
                        break;
                    }
                }
                match pcm.wait(Some(2)) {
                    Ok(false) if last_w.elapsed() > stall_limit => lost = true,
                    Ok(false) | Ok(true) => {}
                    Err(e) if note_err(&pcm, e) => {}
                    Err(_) => lost = true,
                }
            }
            let _ = pcm.drop();
            drop(io);
            drop(pcm);
            if let Some(msg) = watch.finish() {
                return Err(AudioError::Backend(msg));
            }
            if lost {
                return Err(AudioError::Backend(
                    "Your speakers were disconnected.".into(),
                ));
            }
            Ok(())
        })
        .map_err(|e| AudioError::Backend(e.to_string()))?
        .join()
        .map_err(|_| AudioError::Backend("listen thread panicked".into()))?
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SinkGain {
    pub volume: Option<f64>,
    pub mute: Option<bool>,
    pub channel_volumes: Vec<f64>,
}

impl SinkGain {
    #[must_use]
    pub fn from_node(n: &pipewire::PwNode) -> Self {
        Self {
            volume: n.volume,
            mute: n.mute,
            channel_volumes: n.channel_volumes.clone(),
        }
    }

    #[cfg(target_os = "linux")]
    fn from_props(props: &serde_json::Value) -> Option<Self> {
        let (mut out, mut any) = (Self::default(), false);
        for e in props.as_array()? {
            if let Some(v) = e.get("volume").and_then(serde_json::Value::as_f64) {
                (out.volume, any) = (Some(v), true);
            }
            if let Some(m) = e.get("mute").and_then(serde_json::Value::as_bool) {
                (out.mute, any) = (Some(m || out.mute == Some(true)), true);
            }
            if e.get("softMute") == Some(&serde_json::Value::Bool(true)) {
                (out.mute, any) = (Some(true), true);
            }
            if let Some(cv) = e
                .get("channelVolumes")
                .and_then(serde_json::Value::as_array)
            {
                (out.channel_volumes, any) = (
                    cv.iter().filter_map(serde_json::Value::as_f64).collect(),
                    true,
                );
            }
        }
        any.then_some(out)
    }

    #[must_use]
    pub fn moved_from(&self, base: &Self) -> bool {
        (self.mute.is_some() && base.mute.is_some() && self.mute != base.mute)
            || matches!((self.volume, base.volume), (Some(a), Some(b)) if (a - b).abs() > 1e-3)
            || (!self.channel_volumes.is_empty()
                && !base.channel_volumes.is_empty()
                && (self.channel_volumes.len() != base.channel_volumes.len()
                    || self
                        .channel_volumes
                        .iter()
                        .zip(&base.channel_volumes)
                        .any(|(x, y)| (x - y).abs() > 1e-3)))
    }
}

#[cfg(target_os = "linux")]
fn spawn_sink_watch(
    id: u64,
    initial: SinkGain,
    stop: StopHandle,
) -> Option<(std::process::Child, std::thread::JoinHandle<Option<String>>)> {
    use std::process::{Command, Stdio};
    let sp = std::path::Path::new("/usr/bin/setpriv").is_file();
    let id_str = id.to_string();
    let mut cmd = if sp {
        let mut c = Command::new("/usr/bin/setpriv");
        c.args(["--pdeathsig", "KILL", "pw-dump", "--monitor", "--no-colors"]);
        c.arg(&id_str);
        c
    } else {
        let mut c = Command::new("pw-dump");
        c.args(["--monitor", "--no-colors"]);
        c.arg(&id_str);
        c
    };
    let mut c = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let out = c.stdout.take()?;
    let (rdy_tx, rdy_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let stop_for_wait = stop.clone();
    let th = std::thread::Builder::new()
        .name("flatfield-listen-watch".into())
        .spawn(move || {
            raise_audio_priority(true);
            let mut base = initial;
        let mut first = true;
        let it = serde_json::Deserializer::from_reader(std::io::BufReader::new(out))
            .into_iter::<serde_json::Value>();
        for val in it.flatten() {
            for o in val.as_array().into_iter().flatten() {
                if o.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
                    continue;
                }
                let info = o.get("info");
                if info.is_none_or(serde_json::Value::is_null) {
                    stop.stop();
                    return Some("Your speakers were disconnected.".into());
                }
                if let Some(cur) = info
                    .and_then(|i| i["params"].get("Props"))
                    .and_then(SinkGain::from_props)
                {
                    if cur.moved_from(&base) {
                        stop.stop();
                        return Some("Playback stopped because the volume changed. Check the volume on the Level page before listening again.".into());
                    }
                    if base.volume.is_none() {
                        base.volume = cur.volume;
                    }
                    if base.mute.is_none() {
                        base.mute = cur.mute;
                    }
                    if base.channel_volumes.is_empty() {
                        base.channel_volumes = cur.channel_volumes;
                    }
                }
            }
            if first {
                let _ = rdy_tx.try_send(());
                first = false;
            }
        }
        None
    })
    .ok()?;
    let deadline = Instant::now() + Duration::from_millis(2_000);
    while !stop_for_wait.is_stopped() && Instant::now() < deadline {
        match rdy_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    Some((c, th))
}

fn play_cpal(out: &str, req: ListenStreamRequest) -> Result<()> {
    pipewire::prepare_env_once();
    let dev = find_device(&cpal::default_host(), out, false)?;
    let (sup, got) = pick_config(&dev, false, req.sample_rate, 2)?;
    if got != req.sample_rate {
        return Err(AudioError::SampleRateMismatch {
            requested: req.sample_rate,
            input: got,
            output: got,
        });
    }
    let (cfg, mx) = (
        cpal::StreamConfig::from(sup.clone()),
        ListenMixer::new(&req),
    );
    let (sil, err) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (s, e) = (Arc::clone(&sil), Arc::clone(&err));
    macro_rules! open {
        ($T:ty) => {{
            let (ch, mut tmp, mut m) = (cfg.channels as usize, Vec::new(), mx);
            dev.build_output_stream::<$T, _, _>(
                &cfg,
                move |d: &mut [$T], _| {
                    tmp.resize(d.len(), 0.0);
                    m.render_interleaved(&mut tmp, ch);
                    for (dst, &src) in d.iter_mut().zip(&tmp) {
                        *dst = <$T>::from_sample(src);
                    }
                    if m.is_silent_after_stop() {
                        s.store(true, Ordering::Relaxed);
                    }
                },
                move |_| e.store(true, Ordering::Relaxed),
                None,
            )
            .map_err(|x| AudioError::Backend(x.to_string()))
        }};
    }
    let stream = match sup.sample_format() {
        cpal::SampleFormat::F32 => open!(f32),
        cpal::SampleFormat::I16 => open!(i16),
        cpal::SampleFormat::I32 => open!(i32),
        f => Err(AudioError::Backend(format!("unsupported format {f:?}"))),
    }?;
    stream
        .play()
        .map_err(|x| AudioError::Backend(x.to_string()))?;
    let mut stop_at = None;
    let res = loop {
        if err.load(Ordering::Relaxed) {
            break Err(AudioError::Backend("audio stream error".into()));
        }
        let mut t =
            || stop_at.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(30);
        if req.stop.is_stopped() && (sil.load(Ordering::Relaxed) || t()) {
            break Ok(());
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let _ = stream.pause();
    res
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    struct StaticGraph(PwGraph);
    impl GraphSource for StaticGraph {
        fn snapshot(&self) -> Server {
            Server::Graph(self.0.clone())
        }
        fn set_unity(&self, _: &pipewire::PwNode) {}
    }

    #[test]
    fn volume_changed_before_first_play_refuses_without_opening_stream() {
        let g = pipewire::parse_dump(r#"[{"id":7,"type":"PipeWire:Interface:Node","info":{"props":{"node.name":"spk","media.class":"Audio/Sink","device.api":"alsa","factory.name":"api.alsa.pcm.sink"},"params":{"Format":[{"channels":2,"rate":48000}],"Props":[{"volume":1.0,"mute":false,"channelVolumes":[0.5,0.5]}]}}}]"#).unwrap();
        let controls = Arc::new(
            ListenControls::new(true).with_expected_volume(Some(SinkGain {
                volume: Some(1.0),
                mute: Some(false),
                channel_volumes: vec![1.0, 1.0],
            })),
        );
        let buf = Arc::new([vec![0.1f32; 480], vec![0.1f32; 480]]);
        let req = ListenStreamRequest {
            dry: Arc::clone(&buf),
            wet: buf,
            sample_rate: 48_000,
            ceiling_dbfs: -10.0,
            stop: StopHandle::new(),
            controls: Arc::clone(&controls),
        };
        let err = play_output(&StaticGraph(g), &pipewire::device_id("spk"), req).unwrap_err();
        assert!(matches!(&err, AudioError::Backend(m) if m.to_lowercase().contains("volume")));
        assert_eq!(controls.frames_written.load(Ordering::Relaxed), 0);
    }
}
