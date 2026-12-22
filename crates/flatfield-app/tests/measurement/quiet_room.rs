//! Owner's acceptance test: a real quiet-room recording from his UMIK-2
//! (serial 8107550) with its own calibration file must NOT be judged "too
//! loud", and must read as a quiet room in dB SPL.

use flatfield_app::level_request;
use flatfield_audio::{FakeBackend, run_level};
use flatfield_cal::Calibration;

const CAL: &str = include_str!("../fixtures/umik2_8107550.txt");
const ROOM_WAV: &[u8] = include_bytes!("../fixtures/quiet_room_umik2_48k.wav");

/// Samples of a mono 32-bit float WAV (the fixture's own format).
fn wav_f32(bytes: &[u8]) -> Vec<f64> {
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let len = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        if id == b"data" {
            return bytes[at + 8..at + 8 + len]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f64::from(f32::from_le_bytes(*c)))
                .collect();
        }
        at += 8 + len;
    }
    panic!("no data chunk");
}

#[test]
fn quiet_room_on_umik2_with_its_cal_file_is_not_too_loud() {
    let cal = Calibration::parse(CAL).unwrap();
    let room = wav_f32(ROOM_WAV);
    assert_eq!(room.len(), 96_000);
    let mut be = FakeBackend::with_closure(|played| vec![0.0; played.len()]);
    be.ambient = room;
    be.loop_speedup = 0.0;
    let mut req = level_request("o".into(), "i".into(), 0, Some(&cal));
    req.max_updates = Some(1);
    let out = run_level(&be, req, &mut |_| {}).unwrap();
    let noise: Vec<(f64, f64)> = out
        .last
        .bands
        .iter()
        .copied()
        .zip(out.last.noise_spl.iter().copied())
        .collect();
    eprintln!("room noise per octave band (Hz, dB SPL): {noise:.1?}");
    assert!(
        !out.room_too_loud,
        "quiet room judged too loud: {noise:.1?}"
    );
    // A quiet room: every octave band between 5 and 45 dB SPL (the mic's own
    // noise sets the floor near 10 dB in the top octave).
    for &(fc, n) in &noise {
        assert!(
            (5.0..=45.0).contains(&n),
            "{fc} Hz band reads {n:.1} dB SPL"
        );
    }
}
