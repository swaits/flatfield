//! House curves: the shapes a correction can aim at (SPEC §7.1, "Next up: house curves").
//!
//! Each curve is a short, readable table of `(Hz, dB)` points relative to 1 kHz, joined
//! by straight lines on a log-frequency axis and held flat beyond its ends, or a
//! one-line formula. Every table is written from the curve's published description
//! (sources and what each sounds like: `docs/curves.md`), never from another tool's data.
//! The shape is only the starting point: [`crate::target::prepare`] anchors it to the
//! measured mid-band level and adds the person's bass and tilt knobs on top. The target
//! is always the curve as defined (Flat is horizontal); below the speaker's usable low end
//! the correction simply does not chase it.

/// One house curve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HouseCurve {
    /// Harman room with a smaller bass rise, for laptop speakers; the same from 250 Hz up.
    Laptop,
    /// Flat: no tilt, no bass lift.
    Flat,
    /// Harman in-room loudspeaker target (Olive, Welti & McMullin 2013).
    HarmanRoom,
    /// Brüel & Kjær 1974 in-room curve (Møller, B&K application note 17-197).
    Bk1974,
    /// A plain −1 dB per octave straight line through 1 kHz.
    GentleTilt,
    /// Car cabin: large bass rise, gentle treble tilt (SPEC §7.1 `Car`).
    Car,
}

/// `(Hz, dB relative to 1 kHz)`.
type Table = &'static [(f64, f64)];

/// Harman in-room loudspeaker target: a smooth bass rise of about 6 dB below ~200 Hz
/// and a gentle treble fall of about 5 dB from 1 to 20 kHz.
const HARMAN_ROOM: Table = &[
    (20.0, 6.5),
    (50.0, 6.5),
    (63.0, 6.2),
    (100.0, 4.0),
    (200.0, 1.0),
    (500.0, 0.3),
    (1_000.0, 0.0),
    (2_000.0, -0.8),
    (5_000.0, -2.2),
    (10_000.0, -3.5),
    (20_000.0, -5.0),
];

/// Laptop: [`HARMAN_ROOM`] made for laptop speakers. A laptop at arm's length gets no
/// room gain and cannot play deep bass, so Harman's full bass rise would only waste
/// headroom: the rise is halved up to 100 Hz, and from the 200 Hz point up the points
/// are Harman room's own, so the two curves are the same there. Below the speaker's
/// usable low end the correction does not chase it ([`crate::target::prepare`]).
const LAPTOP: Table = &[
    (20.0, 3.25),
    (50.0, 3.25),
    (63.0, 3.1),
    (100.0, 2.0),
    (200.0, 1.0),
    (500.0, 0.3),
    (1_000.0, 0.0),
    (2_000.0, -0.8),
    (5_000.0, -2.2),
    (10_000.0, -3.5),
    (20_000.0, -5.0),
];

/// B&K 1974 (Møller, application note 17-197, Fig. 5, "Optimum curve for HiFi equipment
/// measured in the actual listening room"), read off the figure: a small bass rise of
/// about 2 dB around 63–125 Hz and a gentle, even fall above it, about 3 dB down at
/// 20 kHz (the note: "boost a little at low frequencies and roll off a little at high
/// frequencies", half the roll-off of an average concert hall).
const BK_1974: Table = &[
    (20.0, 1.5),
    (63.0, 2.0),
    (125.0, 1.9),
    (250.0, 1.3),
    (500.0, 0.6),
    (1_000.0, 0.0),
    (2_000.0, -0.6),
    (5_000.0, -1.4),
    (10_000.0, -2.3),
    (20_000.0, -3.0),
];

/// Car: about 9 dB of bass rise below ~60 Hz, gone by 300 Hz, and a gentle treble fall.
const CAR: Table = &[
    (20.0, 9.0),
    (40.0, 8.5),
    (80.0, 6.5),
    (160.0, 2.5),
    (300.0, 0.5),
    (1_000.0, 0.0),
    (5_000.0, -2.0),
    (10_000.0, -3.0),
    (20_000.0, -4.5),
];

impl HouseCurve {
    /// Every curve, in the order Review and the README show them (after the default).
    pub const ALL: [Self; 6] = [
        Self::Laptop,
        Self::Flat,
        Self::HarmanRoom,
        Self::Bk1974,
        Self::GentleTilt,
        Self::Car,
    ];

    /// Plain name for buttons, file names and the README.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Laptop => "Laptop",
            Self::Flat => "Flat",
            Self::HarmanRoom => "Harman room",
            Self::Bk1974 => "B&K",
            Self::GentleTilt => "Gentle tilt",
            Self::Car => "Car",
        }
    }

    /// The same name, safe in a file name on every system (no `&`, no spaces).
    #[must_use]
    pub const fn file_stem(self) -> &'static str {
        match self {
            Self::Laptop => "Laptop",
            Self::Flat => "Flat",
            Self::HarmanRoom => "Harman-room",
            Self::Bk1974 => "BK-1974",
            Self::GentleTilt => "Gentle-tilt",
            Self::Car => "Car",
        }
    }

    /// One plain line: what it sounds like.
    #[must_use]
    pub const fn sounds_like(self) -> &'static str {
        match self {
            Self::Laptop => {
                "Harman's preferred sound with a smaller bass lift, made for laptop speakers"
            }
            Self::Flat => "neutral and exact; can sound a little thin and bright in a room",
            Self::HarmanRoom => {
                "full, warm bass and smooth treble; the curve most listeners preferred in \
                 Harman's blind tests"
            }
            Self::Bk1974 => {
                "a touch of extra bass and gently softened treble; a classic from 1974 listening tests"
            }
            Self::GentleTilt => {
                "evenly a bit darker from bottom to top; relaxed for long listening"
            }
            Self::Car => "strong bass and soft treble, made for a car cabin",
        }
    }

    /// Shape in dB relative to 1 kHz at `f` Hz.
    #[must_use]
    pub fn shape_db(self, f: f64) -> f64 {
        match self {
            Self::Flat => 0.0,
            Self::GentleTilt => -(f / 1_000.0).log2(),
            Self::Laptop => interp(LAPTOP, f),
            Self::HarmanRoom => interp(HARMAN_ROOM, f),
            Self::Bk1974 => interp(BK_1974, f),
            Self::Car => interp(CAR, f),
        }
    }
}

/// Straight lines between the table's points on a log-frequency axis; flat beyond its ends.
fn interp(t: Table, f: f64) -> f64 {
    let (f0, d0) = t[0];
    if f <= f0 {
        return d0;
    }
    for w in t.windows(2) {
        let ((fa, da), (fb, db)) = (w[0], w[1]);
        if f <= fb {
            let x = (f / fa).ln() / (fb / fa).ln();
            return da + x * (db - da);
        }
    }
    t[t.len() - 1].1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn every_curve_is_zero_at_1_khz() {
        for c in HouseCurve::ALL {
            assert!(close(c.shape_db(1_000.0), 0.0), "{c:?}");
        }
    }

    #[test]
    fn flat_is_flat() {
        for f in [20.0, 100.0, 1_000.0, 20_000.0] {
            assert!(close(HouseCurve::Flat.shape_db(f), 0.0));
        }
    }

    /// −1 dB per octave: 500 Hz +1, 2 kHz −1, 8 kHz −3, 125 Hz +3.
    #[test]
    fn gentle_tilt_is_minus_one_db_per_octave() {
        let c = HouseCurve::GentleTilt;
        assert!(close(c.shape_db(500.0), 1.0));
        assert!(close(c.shape_db(2_000.0), -1.0));
        assert!(close(c.shape_db(8_000.0), -3.0));
        assert!(close(c.shape_db(125.0), 3.0));
    }

    /// Harman in-room: about +6 dB at 20 Hz, a rise below ~200 Hz, about −5 dB at 20 kHz,
    /// and in between log-linear: 3.16 kHz is half-way (in octaves) between 2 and 5 kHz.
    #[test]
    fn harman_room_shape() {
        let c = HouseCurve::HarmanRoom;
        assert!(close(c.shape_db(20.0), 6.5));
        // A bass shelf, not a slope: flat below ~50 Hz, mostly gone by 200 Hz.
        assert!(close(c.shape_db(50.0), 6.5));
        assert!(close(c.shape_db(100.0), 4.0));
        assert!(close(c.shape_db(200.0), 1.0));
        assert!(close(c.shape_db(20_000.0), -5.0));
        let mid = (2_000f64 * 5_000.0).sqrt();
        assert!(close(c.shape_db(mid), -1.5), "{}", c.shape_db(mid));
        // Bass rise is mostly below 200 Hz: more than 4 dB from 200 Hz down to 20 Hz.
        assert!(c.shape_db(20.0) - c.shape_db(200.0) > 4.0);
    }

    /// B&K 1974 Fig. 5: +2 dB at 63 Hz, −3 dB at 20 kHz, and between 2 and 5 kHz the
    /// log-linear mid-point 3.16 kHz is −1.0 dB; the fall above 1 kHz never exceeds
    /// 1 dB per octave ("roll off a little").
    #[test]
    fn bk_1974_shape() {
        let c = HouseCurve::Bk1974;
        assert!(close(c.shape_db(63.0), 2.0));
        assert!(close(c.shape_db(20_000.0), -3.0));
        let mid = (2_000f64 * 5_000.0).sqrt();
        assert!(close(c.shape_db(mid), -1.0), "{}", c.shape_db(mid));
        let mut f = 1_000.0;
        while f < 20_000.0 {
            assert!(c.shape_db(f) - c.shape_db(2.0 * f.min(10_000.0)) <= 1.0 + 1e-9);
            f *= 2.0;
        }
    }

    /// Laptop: Harman room itself from 250 Hz up; below that its bass rise is smaller,
    /// exactly half of Harman's up to 100 Hz, then falling steadily into Harman's by
    /// 250 Hz.
    #[test]
    fn laptop_is_harman_room_with_half_the_bass_rise() {
        let (laptop, harman) = (HouseCurve::Laptop, HouseCurve::HarmanRoom);
        // Identical from 250 Hz past the top of the table, in half-hertz steps.
        for i in 500..=48_000 {
            let f = f64::from(i) * 0.5;
            let (l, h) = (laptop.shape_db(f), harman.shape_db(f));
            assert!(close(l, h), "{f} Hz: Laptop {l}, Harman room {h}");
        }
        for (f, db) in [(20.0, 3.25), (50.0, 3.25), (63.0, 3.1), (100.0, 2.0)] {
            assert!(close(laptop.shape_db(f), db), "{f} Hz");
            assert!(
                close(laptop.shape_db(f), 0.5 * harman.shape_db(f)),
                "{f} Hz"
            );
        }
        // The join: always falling, never above Harman room nor under half of it.
        let mut last = laptop.shape_db(100.0);
        for i in 201..=500 {
            let f = f64::from(i) * 0.5;
            let (l, h) = (laptop.shape_db(f), harman.shape_db(f));
            assert!(l < last, "{f} Hz: {l} does not fall from {last}");
            assert!(
                l <= h + 1e-9 && l >= 0.5 * h - 1e-9,
                "{f} Hz: {l} against {h}"
            );
            last = l;
        }
    }

    /// Car: about +9 dB at 20 Hz, +6.5 dB at 80 Hz, nearly flat by 300 Hz, −4.5 at 20 kHz.
    #[test]
    fn car_shape() {
        let c = HouseCurve::Car;
        assert!(close(c.shape_db(20.0), 9.0));
        assert!(close(c.shape_db(80.0), 6.5));
        assert!(close(c.shape_db(300.0), 0.5));
        assert!(close(c.shape_db(20_000.0), -4.5));
    }

    #[test]
    fn beyond_the_ends_is_held_flat() {
        assert!(close(HouseCurve::Car.shape_db(10.0), 9.0));
        assert!(close(HouseCurve::Car.shape_db(24_000.0), -4.5));
    }
}
