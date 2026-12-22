//! Item 2.4 (AUDIO-4): an amplifier turned up after Level stops the Measure run before
//! another sweep plays; real spot moves and left against right do not.
//!
//! The fake: two speakers, each heard at the spot with its own gain, plus an amplifier
//! knob (dB) that the test turns up before a chosen sweep. The Level reading comes from
//! the real Level loop run on the same fake.

use flatfield_app::Decisions;
use flatfield_app::measure_loop::{LoopRequest, LoopView, run_spot};
use flatfield_app::safe_level::{Ceiling, HeldBy, LevelReading};
use flatfield_audio::level::{LevelRequest, run_level};
use flatfield_audio::spot::SpotChannel;
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, MeasureError, MeasureRequest,
    PlayRecordRequest, RecordRequest, Result, VolumeChange,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

struct Room {
    /// Each speaker's gain at the mic (linear).
    gains: Mutex<[f64; 2]>,
    /// The knob: turned up by `.1` dB from sweep number `.0` (0-based) on.
    jump: Mutex<Option<(usize, f64)>>,
    sweeps: AtomicUsize,
}

impl Room {
    fn new(gains: [f64; 2]) -> Arc<Self> {
        Arc::new(Self {
            gains: Mutex::new(gains),
            jump: Mutex::new(None),
            sweeps: AtomicUsize::new(0),
        })
    }
    fn fake(&self, outputs: &[usize], knob_db: f64) -> FakeBackend {
        let g = self.gains.lock().unwrap();
        let sum: f64 = outputs.iter().map(|&c| g[c]).sum();
        // The microphone clips at full scale.
        let gain = sum * 10f64.powf(knob_db / 20.0);
        let mut be = FakeBackend::with_closure(move |played| {
            let mut out = vec![0.0; 240];
            out.extend(played.iter().map(|s| (s * gain).clamp(-1.0, 1.0)));
            out
        });
        be.ambient = (0..48_000)
            .map(|i| 1e-5 * ((i as f64 * 0.731).sin() + (i as f64 * 1.913).sin()))
            .collect();
        be.loop_speedup = 0.0;
        be
    }
}

impl Backend for Room {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(Vec::new())
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        let k = self.sweeps.fetch_add(1, Ordering::SeqCst);
        let knob = self
            .jump
            .lock()
            .unwrap()
            .filter(|(from, _)| k >= *from)
            .map_or(0.0, |j| j.1);
        self.fake(&req.output_channels(), knob)
            .play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.fake(&[0], 0.0).record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.fake(&req.channels(), 0.0)
            .play_loop(o, i, req, on_chunk)
    }
}

/// The Level step on both speakers, as the app runs it (uncalibrated mic).
fn level(room: &Room) -> LevelReading {
    let mut req = LevelRequest::new("out", "in");
    req.output_channels = vec![0, 1];
    req.max_updates = Some(80);
    let out = run_level(room, req, &mut |_| {}).unwrap();
    assert_eq!(
        out.last.quieter_db, 0.0,
        "Level reached the measuring level"
    );
    LevelReading::from_update(&out.last, false)
}

fn measure(room: &Arc<Room>, reading: LevelReading) -> std::result::Result<(), MeasureError> {
    let n = flatfield_dsp::push::centres().len();
    let ceiling = ["Left", "Right"]
        .map(|label| Ceiling {
            label: label.into(),
            db: vec![flatfield_dsp::push::CEILING_DB; n],
            held_by: vec![HeldBy::Hard; n],
            probe: flatfield_dsp::push::Limits::new(),
        })
        .to_vec();
    // Measure plays at the level Level checked (as the app's checked level gives it).
    let mut base = MeasureRequest::new("out", "in");
    base.level_dbfs = flatfield_audio::level::LEVEL_DIGITAL_DBFS;
    let req = LoopRequest {
        base,
        channels: vec![
            SpotChannel {
                index: 0,
                label: "Left".into(),
            },
            SpotChannel {
                index: 1,
                label: "Right".into(),
            },
        ],
        countdown_s: 0.0,
        spot: 0,
        spots: vec![None, None, None],
        weights: vec![1.0, 1.0, 0.5],
        decisions: Decisions::default(),
        cal: None,
        record: None,
        reading: Some(reading),
        ceiling: Some(ceiling),
        room_free: false,
        close_mic: Vec::new(),
    };
    let view = Mutex::new(LoopView::default());
    let (tx, _rx) = mpsc::channel();
    run_spot(&**room, &req, &view, &tx, &egui::Context::default()).map(|_| ())
}

fn volume_stop(r: &std::result::Result<(), MeasureError>) -> bool {
    matches!(
        r,
        Err(MeasureError::VolumeChanged(
            VolumeChange::Louder | VolumeChange::TooLoud
        ))
    )
}

/// Level at ~70 dB (uncalibrated); the knob turned up `db` before sweep `at`
/// (round 1: 0 Left, 1 Right, 2 Both; round 2: 3 Left ...). The run stops with the
/// volume sentence, and the sweep that showed it is the last one played.
fn jump_case(gains: [f64; 2], at: usize, db: f64) -> (bool, usize) {
    let room = Room::new(gains);
    let reading = level(&room);
    *room.jump.lock().unwrap() = Some((at, db));
    room.sweeps.store(0, Ordering::SeqCst);
    let r = measure(&room, reading);
    let played = room.sweeps.load(Ordering::SeqCst);
    eprintln!("JUMP gains {gains:?} +{db} dB before sweep {at}: {r:?}, {played} sweeps played");
    (volume_stop(&r), played)
}

#[test]
fn amplifier_up_between_level_and_first_sweep_stops_at_once() {
    for db in [12.0, 20.0] {
        assert_eq!(jump_case([0.02, 0.02], 0, db), (true, 1), "+{db}");
    }
}

#[test]
fn amplifier_up_between_speakers_stops_at_once() {
    for db in [12.0, 20.0] {
        assert_eq!(jump_case([0.02, 0.02], 1, db), (true, 2), "+{db}");
    }
}

#[test]
fn amplifier_up_between_rounds_of_one_speaker_stops_at_once() {
    for db in [12.0, 20.0] {
        // Sweep 3 is Left again, in round 2, compared with Left in round 1.
        assert_eq!(jump_case([0.02, 0.02], 3, db), (true, 4), "+{db}");
    }
}

/// 2.4-F1: a jump big enough to clip the microphone stops on the clipped sweep; it is
/// never played again.
#[test]
fn a_clipping_jump_stops_on_its_first_sweep() {
    for db in [46.0, 60.0] {
        assert_eq!(jump_case([0.02, 0.02], 0, db), (true, 1), "+{db}");
        assert_eq!(jump_case([0.02, 0.02], 3, db), (true, 4), "+{db}");
    }
}

/// The weaker speaker first (Left hears 0.3 of Right at this spot): +20 dB shows on its
/// own sweep; +12 dB is within what one weak speaker legitimately lacks against Level
/// (both played together), so it shows on the stronger speaker's sweep, the next one.
#[test]
fn amplifier_up_before_a_weak_speaker() {
    assert_eq!(jump_case([0.006, 0.02], 0, 20.0), (true, 1));
    assert_eq!(jump_case([0.006, 0.02], 0, 12.0), (true, 2));
}

/// The amplifier turned down 12 dB between rounds: earlier and later takes are not
/// mixed; the run ends with its own sentence before another sweep plays.
#[test]
fn amplifier_down_between_rounds_is_not_mixed() {
    let room = Room::new([0.02, 0.02]);
    let reading = level(&room);
    *room.jump.lock().unwrap() = Some((3, -12.0));
    room.sweeps.store(0, Ordering::SeqCst);
    let r = measure(&room, reading);
    assert!(
        matches!(&r, Err(MeasureError::VolumeChanged(VolumeChange::Quieter))),
        "{r:?}"
    );
    assert_eq!(room.sweeps.load(Ordering::SeqCst), 4);
}

/// A real spot move: Level at a spot where Left dominates, measured where Right does
/// (the mic moved to the other ear), and left against right differing by 10 dB: no stop.
#[test]
fn spot_moves_and_left_against_right_do_not_stop() {
    let room = Room::new([0.03, 0.01]);
    let reading = level(&room);
    *room.gains.lock().unwrap() = [0.01, 0.03];
    let r = measure(&room, reading.clone());
    assert!(r.is_ok(), "{r:?}");
    *room.gains.lock().unwrap() = [0.03, 0.0095];
    let r = measure(&room, reading);
    assert!(r.is_ok(), "{r:?}");
}
