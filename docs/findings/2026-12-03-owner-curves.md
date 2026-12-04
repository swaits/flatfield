# The owner's old curve files (~/Sync/Audio), checked against our six curves

2026-12-03. Read-only survey of `/home/swaits/Sync/Audio` (55 files, 90 MB). Nothing there was
changed. No source code of REW, CamillaDSP, Equalizer APO, EasyEffects or AutoEQ was opened;
only data files.

## Summary

- **17 curve files.** 7 are small hand-typed 1/3-octave tables (round numbers, no source named), 8 are
  four curves digitised from published graphs (each one is a sparse CSV plus a dense REW import
  of the same CSV, dated Oct 2020, from `D:\Downloads`), and 2 are a UMIK-2 microphone calibration.
- **One file is useful.** `Speaker Targets/CSV/Harman target.csv` is a digitised Harman in-room
  target. It agrees with the reviewer's reading of Olive/Welti/McMullin (AES 8994) and with the
  `HATS.csv` in-room measurement in the bass, and all three say **our Harman room curve has
  too little bass at 63 Hz (+4.7 vs about +6 to +7) and too much at 200 Hz (+1.8 vs about +0.7 to
  +1.0)**. Fix those two points by our own reading of the published figure. Do not copy the file's
  data.
- **The hand-typed "Harman" files are not Harman.** None matches a published Harman curve. The
  two "Harman laptop" files have no published source, because Harman never published a laptop
  curve, and the two files disagree with each other.
- **Add no new curve.** The rtings and "Toole" curves add nothing a person can't already get from
  Harman room, B&K or Gentle tilt. The headphone curves don't apply to Flatfield.
- **The UMIK-2 calibration files** (`8107550.txt`, `8107550_90deg.txt`) are good real-world test
  data for the calibration import and cache. This is not a house-curve question.

## Values (dB relative to 1 kHz; log-frequency interpolation)

`*` means the file stops short of that frequency, so the value shown is the file's last point
held flat (20.1 to 20.6 Hz at the bottom, 18.9 to 20.0 kHz at the top). "raw 1k" is the file's own
value at 1 kHz before normalising.

| File | raw 1k | 20 | 63 | 100 | 200 | 500 | 1k | 2k | 5k | 10k | 20k |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `Speaker Targets/CSV/Harman target.csv` (and `TXT/Harman Target.txt`) | -0.9 | +7.1* | +6.7 | +4.2 | +0.7 | +0.3 | 0 | -0.5 | -1.2 | -1.7 | -2.1* |
| `Speaker Targets/CSV/HATS.csv` (and `TXT/Harman Audio Test System Target.txt`) | 84.3 dB SPL | +4.5* | +6.8 | +3.2 | +0.7 | +0.2 | 0 | -0.8 | -3.0 | -4.2 | -5.0* |
| `Speaker Targets/CSV/rtings Target.csv` (and `TXT/rtings Target.txt`) | 79.7 dB SPL | +6.3* | +5.2 | +3.9 | +1.2 | +0.2 | 0 | -0.7 | -1.9 | -2.6 | -3.5* |
| `Speaker Targets/CSV/Toole.csv` (and `TXT/Dr Olive Toole Target.txt`) | +0.8 | +2.8* | +2.6 | +2.3 | +1.6 | +0.7 | 0 | -0.6 | -0.7 | -1.1 | -1.1* |
| `Harman Curve.csv` | 0 | +6.0 | +3.5 | +2.5 | +1.0 | 0 | 0 | 0 | -0.5 | -3.0 | -8.0 |
| `harman_curve.txt` | 0 | +9.2 | +9.2 | +6.0 | 0 | 0 | 0 | 0 | -1.0 | -4.0 | -6.0 |
| `Harman - Laptop.csv` | -2.0 | +2.0 | +2.0 | +3.0 | +3.0 | +1.0 | 0 | -2.0 | -3.0 | -3.0 | -3.0 |
| `harman_laptop_curve.txt` | +1.0 | -3.0 | -0.3 | +1.0 | +2.0 | +2.0 | 0 | -1.0 | -2.0 | -8.0 | -9.5 |
| `Harman Curve - OE Headphones.csv` | 0 | +5.0 | +7.2 | +7.0 | +4.5 | +1.5 | 0 | -1.0 | -3.0 | -5.0 | -12.0 |
| `Harman Curve - IE Headphones.csv` | 0 | +6.0 | +8.3 | +8.2 | +6.0 | +2.0 | 0 | 0 | -2.5 | -4.0 | -11.0 |
| `Harman - In-Ear.csv` | 0 | +10.0 | +7.0 | +5.0 | +2.0 | 0 | 0 | +2.0 | +1.0 | -2.0 | -5.0 |
| `UMIK-2 Calibration/8107550.txt` (mic, 0°) | 0.0 | -1.1 | -0.5 | -0.5 | -0.4 | -0.4 | 0 | +0.2 | +0.1 | -0.1 | -1.4 |
| `UMIK-2 Calibration/8107550_90deg.txt` (mic, 90°) | 0.0 | -1.1 | -0.5 | -0.5 | -0.4 | -0.4 | 0 | -0.1 | -1.6 | -4.4 | -10.9 |
| **Ours: Flat** | | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |
| **Ours: Gentle tilt** | | +5.6 | +4.0 | +3.3 | +2.3 | +1.0 | 0 | -1.0 | -2.3 | -3.3 | -4.3 |
| **Ours: Laptop** | | +3.0 | +2.6 | +2.5 | +1.5 | +0.4 | 0 | -0.5 | -1.4 | -2.1 | -3.0 |
| **Ours: Harman room** | | +6.0 | +4.7 | +3.8 | +1.8 | +0.5 | 0 | -0.8 | -2.2 | -3.5 | -5.0 |
| **Ours: B&K 1974** | | +1.5 | +2.0 | +1.9 | +1.5 | +0.6 | 0 | -0.6 | -1.4 | -2.3 | -3.0 |
| **Ours: Car** | | +9.0 | +7.2 | +5.2 | +1.8 | +0.3 | 0 | -0.9 | -2.0 | -3.0 | -4.5 |
| Published Harman in-room (reviewer's reading, `curves-review:docs/reviews/house-curves.md` §4) | | ~+6.5 | ~+5.3 | ~+3.5 | ~+1.0 | ~+0.1 | 0 | ~-0.6 | ~-2.0 | ~-2.3 to -3.0 | ~-2.4 to -4.0 |

The reviewer's table gives Car as +4.9 at 100 Hz and +1.7 at 200 Hz. The code
(`curves-2:crates/flatfield-dsp/src/curves.rs`) actually gives +5.2 and +1.8, which is what the
table above shows. The reviewer's 63 Hz values for Laptop and Harman room are also off by less than 0.1 dB.

## File by file

### Digitised from published graphs: `Speaker Targets/` (4 curves × 2 formats)

Each CSV has unevenly spaced points (82 to 248 of them), which is the mark of a graph digitiser.
Each TXT is the same CSV imported into REW V5.19 and re-exported at 0.25 Hz steps (header:
`Source: D:\Downloads\<name>.csv`, Oct 1 to 3, 2020). The TXT files contain no new information. The
source graphs are not named in the files, so the identifications below come from the shapes.

- **Harman target.csv: a Harman in-room loudspeaker target. Valid in shape.** It has a bass shelf of about
  +6 to +7 dB below about 80 Hz, a knee at 100 to 200 Hz, a nearly flat midrange and a gentle treble fall
  of about 2 dB at 19 kHz. This matches the reviewer's reading of AES 8994 (a +6.6 dB low shelf
  around 105 Hz and a treble fall of about 2.4 dB) to within about 1 dB everywhere. It looks like a
  digitisation of the target figure in Olive/Welti/McMullin 2013 or of Olive's slides that reproduce
  it. *Provenance:* a third-party digitisation of a copyrighted figure. Use it only as a
  cross-check. Don't ship its points.
- **HATS.csv: a measurement, not a target.** The values are absolute SPL (about 84 dB at 1 kHz).
  It falls off below 35 Hz (+4.5 dB at 20 Hz against +6.8 dB at 63 Hz), which is a real speaker's
  low-end roll-off, and it has small ripples. It has no 2 to 4 kHz ear-canal peak, so despite the name
  it is a room-microphone curve, not an eardrum curve. It is most likely the measured in-room response of
  Harman's reference system, which is what the target was drawn from. It is useful as evidence that a real
  "preferred" in-room response falls about 5 dB by 20 kHz. That supports our darker Harman
  treble over the shelf-only reading.
- **rtings Target.csv: rtings.com's in-room speaker target (shape inferred).** It is Harman-like, with
  slightly less bass (+5.2 dB at 63 Hz) and -3.5 dB at 20 kHz. That is within about 1.5 dB of our Harman room
  everywhere, so it is not a distinct choice for a user. *Licence:* rtings' proprietary
  published data. Don't ship it or use its name.
- **Toole.csv ("Dr Olive Toole Target"): unverified, probably not a target.** The total tilt is only about 4 dB
  from 20 Hz to 19 kHz, with no treble fall above 2 kHz (about -0.6 to -1.1 dB). Toole's book
  describes the steady-state in-room curve of well-liked, flat-on-axis speakers as a steady
  downward tilt across the band, several dB more than this. This file may be one particular curve
  from a Toole figure, such as a single speaker or a predicted curve. It is not a general target. It sits
  close to our B&K below 1 kHz and flatter than B&K above it.

### Hand-typed 1/3-octave tables (top folder)

These have round values on the ISO 1/3-octave centres (one uses 1/2-octave-ish points), no
header and no source. None matches a published curve.

- **Harman Curve.csv: not Harman.** It is a straight ramp of 0.5 dB per third-octave from 315 Hz down to
  +6 dB at 20 Hz, so it has no shelf and only +3.5 dB at 63 Hz against about +6. It is flat to 4 kHz, then plunges to -8 dB
  at 20 kHz, which is 3 to 6 dB darker than any published reading.
- **harman_curve.txt: not Harman.** It has a +9.2 dB shelf below 63 Hz (about 3 dB more than published),
  exactly 0 dB from 200 Hz to 3.15 kHz, and -6 dB at 20 kHz.
- **Harman - Laptop.csv and harman_laptop_curve.txt: no published source.** Harman has not
  published a laptop target. The two files disagree. The first gives +2 to +3 dB of bass and a -3 dB treble
  shelf from 5 kHz. The second has a +2 dB hump at 200 to 500 Hz, a falling low end, and -8 to -9.5 dB above
  10 kHz. The first file is not normalised (it reads -2 dB at 1 kHz). Our Laptop curve is close to the first file
  above 1 kHz and gentler in the 100 to 250 Hz range. These files show that the owner wanted a laptop curve before,
  which supports keeping ours. They give no reason to change it.
- **Harman Curve - OE/IE Headphones.csv and Harman - In-Ear.csv: headphone curves that don't apply.**
  The published Harman over-ear (2018) and in-ear (2019) targets rise by roughly +8 to +10 dB
  around 3 kHz (ear gain). The OE/IE files instead dip -2.5 to -5.5 dB there. That fits a
  "Harman minus diffuse-field" compensation curve, not the eardrum target. *Harman - In-Ear.csv*
  has only a +2.5 dB rise, which is far too little for an eardrum target. All three are headphone
  curves, and Flatfield corrects speakers, so they are out of scope.

### Microphone calibration

- **UMIK-2 Calibration/8107550.txt and 8107550_90deg.txt** are the miniDSP calibration for the owner's
  UMIK-2, serial 8107550. The header is `"Sens Factor =-10.73dB, AGain =18dB, SERNO: 8107550"` and each
  file has 615 points from 10 Hz to 20 kHz. The 0° file is within ±0.5 dB from 63 Hz to 10 kHz. The 90° file
  (for a mic pointing at the ceiling) falls to -10.9 dB at 20 kHz. Both are valid mic
  corrections, not targets. They are the owner's own device data, so they are a good real-world
  fixture for the calibration import and the "remember the calibration by mic serial" rule in
  `.sisi/rules.md`.

### Correction filters (not curves; can't recover a target from them)

- `FW13-Flat/Harman/HarmanLaptop-48k.wav` are stereo float impulse responses, the owner's old
  Framework 13 corrections. Subtracting the Flat filter's magnitude from the Harman and HarmanLaptop
  filters should leave the target difference. Instead the two channels disagree by up to 12 dB
  (for example HarmanLaptop minus Flat at 200 Hz is -4.4 dB on the left and +7.6 dB on the right). The filters are
  dominated by per-channel correction and boost limits, so they don't show which curve was used.
- `FW3-Left-Filter-Flat.txt` holds 28 biquads (REW/miniDSP coefficient style) that make a flat-target
  correction for one channel. It is EQ, not a curve.
- REW measurement sessions: `Framework13 … Jul 25 2025.mdat`, `Minibook X … Feb 25 / Mar 11 2025.mdat`,
  `PreSonus Monitors … Feb 25 / Mar 10 2025.mdat`. These are REW's own serialised format. The only target
  fields found in them are REW's built-in target settings, with no house-curve file referenced. Reading
  them further would mean decoding a proprietary format, so they were left alone. REW can export them as
  text if we want them as real-session fixtures.

### Everything else (not curves)

AutoEQ-style headphone impulse responses (`* minimum phase 48000 Hz.wav`, for AirPods Pro 1/2, DT 770,
HD600, Koss KPH40, Moondrop May, Truthear Zero Blue 2), AutoEQ-style `ParametricEq.txt` for three
Moondrop IEMs, ViPER `.vdc` filter files (`Butterworth`, `FrontRearContrast`, `mh750`), crossfeed and
HRTF IRs (`CorredHRTF_*`, `SwapChannels.wav`), a reverb IR (`Church.wav`), Minibook X and PreSonus
correction IRs, and a notification sound (`ding-short-fast.ogg`).

## How they compare to our six

- **Harman room:** Above 500 Hz ours sits between the target file (-2.1 dB at 19 kHz) and the
  measured in-room file (-5.0 dB at 20 kHz), and it matches the measured one at 20 kHz. That is defensible, and
  `docs/curves.md` already calls it an approximation. **Below 200 Hz ours is the wrong shape.** It is a
  ramp, where the published curve and both digitised files are a shelf: +6 to +7 dB from 20 to 63 Hz that is mostly gone by 200 Hz.
  At 63 Hz ours is 1.5 to 2 dB short. At 200 Hz ours is about 1 dB high.
- **B&K 1974:** No B&K file exists in the folder. The Toole file is the nearest shape, but it is
  unverified, so it is not evidence. No change.
- **Laptop:** No published reference exists. The owner's two old laptop files disagree. No change.
- **Flat, Gentle tilt, Car:** No relevant file. No change.

## Recommendations

1. **Correct Harman room in the bass** by our own reading of the published figure (Olive/Welti/
   McMullin 2013), cross-checked against `Harman target.csv`, without copying its points. Suggested
   table points: 20 Hz +6.5, 50 Hz +6.5, 63 Hz +6.2, 100 Hz +4.0, 200 Hz +1.0, 500 Hz +0.3, with
   everything at 1 kHz and above unchanged. The existing test `harman_room_shape` (more than 4 dB between
   20 and 200 Hz, +3.8 at 100 Hz) would need its 100 Hz value updated. Why a regular person cares: the "full,
   warm bass" the description promises lives at 40 to 80 Hz. Ours puts some of it at 150 to 250 Hz instead,
   which reads as boomy or muddy rather than full.
2. **Keep Harman room's treble at -5 dB at 20 kHz.** A real preferred in-room measurement (`HATS.csv`)
   lands exactly there. The shelf-only reading (-2.4 dB) is the other defensible choice. If we
   change anything, add one line to `docs/curves.md` saying ours follows the measured in-room
   fall, not the listening-test shelf.
3. **Add no new curve.** rtings is Harman room with less bass. Toole (this file) is
   unverified and close to B&K. The headphone curves don't apply. The owner's old "Harman" and
   "Harman laptop" tables are hand-typed and don't match any published curve.
4. **Licence:** None of these files can be shipped as data. The digitised curves are copies of
   third-party graphs (AES/Harman, rtings), and the hand-typed ones have unknown sources. Our curves stay
   "written from published descriptions" as `curves.rs` already says.
5. **Side use:** Copy the UMIK-2 calibration files into the calibration import's tests as real-world
   fixtures (0° and 90°, serial in the header). They are the owner's own device data, so there is no licence issue.
