# House curves

A house curve is the overall tonal shape a correction aims at. Flatfield solves every
curve offered for the scenario in the background after the main solve, so Review switches
between them instantly and Export writes one file (or preset) per curve into every app's
folder. Code: `crates/flatfield-dsp/src/curves.rs` (tables), `target.rs` (how a curve
becomes a target).

## How a curve becomes a target

1. **Shape.** Each curve is a short table of `(Hz, dB relative to 1 kHz)` points joined by
   straight lines on a log-frequency axis (held flat beyond its ends), or a one-line
   formula.
2. **Knobs on top.** The Bass (shelf below 120 Hz) and Treble tilt (slope above 1 kHz)
   knobs in Advanced settings add to whichever curve is picked; both start at 0. (Before
   house curves the default tilt was −0.5 dB/octave; that tilt now lives inside the
   curves.)
3. **Anchoring.** The target is anchored to the measured mid-band level (500 Hz–2 kHz), so
   the correction is mostly cuts.
4. **Low end.** The target is always the curve as defined; it is never bent to the
   speaker. Below the speaker's usable low end the solver stops correcting (no boost is
   allowed there, §7.2), its pull toward the target blends in over half an octave above
   it, and the charts mark that region as beyond what the speaker can play. The low end is
   the first stretch below the drop scanning down from 500 Hz; a dip under half an octave
   wide with the speaker playing again for at least half an octave below it is not the
   low end. For every curve the low end is
   the natural −6 dB point; for the **Laptop** curve it is where the in-room response falls
   below the mid-band level by more than the boost cap, capped at the natural −6 dB point
   (6 dB by default), so the Laptop curve never asks for bass the speaker cannot make.
5. **Limits.** The boost cap, cut floor, no-null-filling and preamp (no clipping) rules
   apply to every curve unchanged.

## The curves

| Curve | Shape (dB vs 1 kHz) | Sounds like | Source |
|---|---|---|---|
| **Laptop** | Harman room with a smaller bass lift: +3.25 from 20 to 50 Hz, +3.1 at 63 Hz, +2 at 100 Hz (exactly half of Harman room's up to 100 Hz); from 200 Hz up the same points as Harman room: +1 at 200 Hz, +0.3 at 500 Hz, 0 at 1 kHz, −2.2 at 5 kHz, −5 at 20 kHz; not corrected below the speaker's low end | Harman's preferred sound with a smaller bass lift, made for laptop speakers | Flatfield's own adaptation of Harman room (SPEC "Laptop curve"): a laptop at arm's length gets no room gain and can't play deep bass, so Harman's full bass rise only wastes headroom |
| **Flat** | 0 everywhere | neutral and exact; can sound a little thin and bright in a room | — |
| **Harman room** | bass shelf: +6.5 from 20 to 50 Hz, +6.2 at 63 Hz, +4 at 100 Hz, +1 at 200 Hz, +0.3 at 500 Hz, 0 at 1 kHz, −2.2 at 5 kHz, −5 at 20 kHz | full, warm bass and smooth treble; the shape most listeners preferred in Harman's blind tests | S. Olive, T. Welti, E. McMullin, "Listener Preferences for In-Room Loudspeaker and Headphone Target Responses", AES 135th Convention, paper 8994 (2013): preferred in-room target is a smooth downward slope with a bass rise below ~200 Hz. Values approximate the published description; they are not traced from any data file |
| **B&K** | +1.5 at 20 Hz, +2 at 63 Hz, +1.3 at 250 Hz, 0 at 1 kHz, −1.4 at 5 kHz, −3 at 20 kHz | a touch of extra bass and gently softened treble; a classic from 1974 listening tests | H. Møller, "Relevant loudspeaker tests in studios, in Hi-Fi dealers' demo rooms, in the home etc., using 1/3 octave, pink-weighted, random noise", Brüel & Kjær application note 17-197 (AES 47th Convention, 1974), Fig. 5 "Optimum curve for HiFi equipment measured in the actual listening room": "the curve should boost a little at low frequencies and roll off a little at high frequencies", at half the high-frequency roll-off of an average concert hall. Values read off that figure |
| **Gentle tilt** | −1 dB per octave through 1 kHz (+3 at 125 Hz, −3 at 8 kHz) | evenly a bit darker from bottom to top; relaxed for long listening | the common plain-slope house curve |
| **Car** | +9 at 20 Hz, +6.5 at 80 Hz, +2.5 at 160 Hz, +0.5 at 300 Hz, 0 at 1 kHz, −2 at 5 kHz, −4.5 at 20 kHz | strong bass and soft treble, made for a car cabin | SPEC §7.1 `Car` (large LF rise, gentle HF tilt) |

The Harman room treble follows the measured in-room fall of a well-behaved speaker
(−5 dB at 20 kHz), not a separate treble shelf.

Harman's headphone targets belong to the later headphone scenario and are not offered.

## Which curves each scenario offers

The scenario's default is listed first and marked "recommended" on Review and in the README.

| Scenario | Curves (default first) |
|---|---|
| Laptop, Desktop | Laptop, Flat, Harman room, B&K, Gentle tilt |
| Desktop workstation | Flat, Laptop, Harman room, B&K, Gentle tilt |
| Stereo room, Home theater | Harman room, Flat, B&K, Gentle tilt |
| Car, Van | Car, Flat, Harman room, B&K, Gentle tilt |

## Export

Each app's subfolder holds one file per curve, named by the curve: EasyEffects presets
`Flatfield – Laptop.json`, `Flatfield – Flat.json`, …; PipeWire `flatfield-eq-Laptop.conf`
(each its own output device, "Flatfield Speaker Correction – Laptop"); Equalizer APO
`flatfield-Laptop.txt`; CamillaDSP `camilladsp-Laptop.yml`; generic PEQ and GraphicEQ
files prefixed `Laptop_`. Every file gets its own round-trip check. Switching curves is
just loading another preset or file.

## Not yet

- **Distortion guard** (SPEC): the DSP crate can separate harmonics from a sweep
  (`deconv::harmonic_irs`, `thd_vs_freq`), but the measurement step does not run it or keep
  its result, so no curve uses it yet.
- **Refine across curves**: Refine runs through the curve selected in Review; carrying its
  adjustment over to the other curves' exports is not built yet.
