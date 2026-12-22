# Export QC: how exports are proven before they ship

Flatfield's exports must just work on the person's machine, so every check here runs at
build time, in `cargo test`, never at runtime. The harness is one file:
`crates/flatfield-app/tests/export_qc.rs`.

## What goes in

- **A synthetic legacy session.** `crates/flatfield-app/tests/fixtures/export_qc/old_session_2spot.channels.txt`
  holds each speaker's calibrated curve at each spot of
  `tests/fixtures/old_session_2spot.flatfield`, taken through the app's own session
  opening and analysis (`regenerate_fixture`, which also checks the curves give the same
  level anchors as the app's own solve). It is run through every house curve its
  scenario offers.
- **Simulated sessions**, including legacy scenario fixtures (laptop, desktop, desktop workstation,
  stereo room, home theater, car, van), each with a different level difference between
  the speakers (−1.25 dB like the real laptop, up to 4 dB for a car), plus one single
  speaker and one 5.1 layout (the app measures two speakers today; the exporters already
  take more). The fixtures exercise exports and session compatibility. They do not
  represent physical verification or the choices for a new setup.
- **Every channel mode**: bass separate / treble shared, each speaker separately, one
  correction for both.
- **Every format**: PipeWire, EasyEffects, Equalizer APO, CamillaDSP, generic PEQ,
  GraphicEQ, saved through `export_named` exactly as Export's Save does, each format from
  its own realization (`realize_profiles`).
- **The one-EQ files** ("one EQ for both speakers", for players with a single EQ), in
  every case with two or more speakers and every mode but "each speaker separately":
  saved through `export_one_eq` beside the per-speaker files, as Save does, from
  `realize_one_eq`. EasyEffects gets none: its preset is a full EQ per speaker.
- **EasyEffects' preset with its high-pass and limiter** (one preset per curve, no
  second file): saved through `export_preset` at the sound's output gain
  (`with_output_gain`) with each speaker's measured low end (the solver's
  `lf_cutoff_hz`), as Save does.

By default each simulated scenario runs its default curve and the recording runs all of
its curves (with the car's Car curve, every curve is covered). `FLATFIELD_QC_FULL=1` runs
every scenario through every curve it offers.

## What is checked

| Test | Fails when |
| --- | --- |
| `a_every_format_saves` | a format refuses a case it should hold, saves one it cannot (EasyEffects with more than two speakers), goes over its filter limit, or its own round-trip check fails; also every stereo correction padded to its profile's full filter count with the speakers 1.25 dB apart must save (EasyEffects: all 32 bands are filters, the level goes into `balance`) |
| `b_nothing_above_0_db` | any read-back response rises above 0 dB anywhere from 1 Hz to Nyquist |
| `c_trims_match_measured_levels` | the level difference the files apply between speakers is more than 0.1 dB from the measured mid-band level difference (500 Hz–2 kHz, position weighted) |
| `d_every_format_reads_back_the_correction` | a format's files read back more than 0.1 dB from its solved correction (20 Hz–20 kHz), or two formats with the same limits (PipeWire, Equalizer APO, CamillaDSP) hold responses more than 0.1 dB apart; GraphicEQ is held to 0.1 dB at its own points by its round-trip check and to 1.5 dB between them (the players' linear-dB interpolation across a high-Q filter); it also prints how far each format's own fit sits from Review's |
| `e_each_channel_keeps_its_own_filters` | a speaker's file or section holds another speaker's correction (the class of the per-channel split being lost) |
| `f_same_limits_keep_the_fine_tuned_correction` | after Refine fine-tunes the correction Review shows, a format with exactly PipeWire's limits (EasyEffects, Equalizer APO, CamillaDSP) gets a fresh correction instead of the fine-tuned one (one export holding two corrections) |
| `g_full_formats_hold_reviews_correction` | a PipeWire, EasyEffects, Equalizer APO or CamillaDSP file reads back more than 0.05 dB (20 Hz–20 kHz) from the correction Review shows, or two of them for the same case are more than 0.05 dB apart (on `main` before EasyEffects moved its level into `balance`: 292 failures, all EasyEffects, worst 2.056 dB) |
| `h_one_eq_files` | an EasyEffects folder holds a one-EQ file; a case with two or more speakers lacks its one-EQ file (every other format), or the file is not named as agreed beside the per-speaker file (the same name with " (one EQ for both speakers)" before the extension; generic PEQ and GraphicEQ: `<Curve>_ALL_…`); it fails its round-trip check or does not read back; a format that holds the whole bank is more than 0.05 dB from Review's "One correction for both speakers" made into one EQ (the others: from their own one-EQ fit; GraphicEQ by its round-trip check); it rises above 0 dB, gives the speakers different EQ, or does not lower every speaker's weighted error against no correction (on the recorded session the unweighted error too) |
| `j_easyeffects_presets` | an EasyEffects case writes anything but its one preset "<Curve>.json" (limiter last, input gain 0), or another format writes a limiter preset; its equalizer (what it plays less the makeup and the high-pass) is more than 0.05 dB (20 Hz–20 kHz) from Review's correction; its high-pass is missing for a speaker whose low end is above 50 Hz, present for one at or below, at or above the lowest low end, or cuts more than 0.1 dB anywhere from the low end up; its makeup is below 0 or above the preamp's cut |
| `i_generic_list_meets_its_quality_bar` | the generic PEQ list (32 filters per speaker) misses the realization quality bar on the 8-spot laptop where 20 filters did (within 0.3 dB of the ideal correction's error), or on any case, curve and mode of the matrix is more than 0.05 dB further from the target than Review's correction |
| `pipewire_engine` | a private PipeWire with every curve's exported `.conf` installed at once does not load them, or plays the test signal more than 0.1 dB away from the file |
| `easyeffects_engine` | EasyEffects (service mode, offscreen, private D-Bus and runtime) refuses the exported preset, plays it more than 0.1 dB away from the file, or more than 0.05 dB away from the correction Review shows |
| `easyeffects_limiter` | EasyEffects refuses the preset, or plays it (below the limiter's threshold) more than 0.1 dB away from the file's equalizer, high-pass and makeup, or its limiter turns down more than 2% of the 10 ms blocks of full-scale pink noise or of a music-like beat; it prints, per curve, the level won back against the exact preset and the limiter's share of blocks and largest reduction (`FLATFIELD_QC_FULL=1`: every curve of every case) |
| `easyeffects_limiter_settings` | a key the preset writes is not read back from the engine's own saved settings (three runs: the preset; another value for every key; that, then the preset), a saved number differs from the written one, a full-scale or +6 dBFS signal leaves the engine with a sample above −1 dBFS (+0.02) or a true peak above −0.2 dBTP, or the same preset with its limiter bypassed shows fewer than two of those signals reaching over |
| `easyeffects_limiter_keys` (ignored; about 7 minutes) | a limiter key changed alone does not change the engine's output as that key should (release from 5 ms up is only printed: it makes no difference to the probe) |
| `easyeffects_level_trim` | EasyEffects' equalizer `balance` (which carries the left/right level; its law is undocumented) plays a level more than 0.02 dB from what the writer assumes (left × (1 − b/100), right × (1 + b/100)), at 0.5 dB on the left, 6 dB on the right and 12 dB on the left, each in two runs of the engine with a restart between |
| `camilladsp_engine` | `camilladsp --check` refuses the exported file as is, or a WAV-to-WAV run of it (only the devices swapped) is more than 0.1 dB away |

The engine tests play a 2–4 s multisine (74 tones on exact bins, 30 Hz–16 kHz) through
the simulated laptop's "each speaker separately" export for its recommended curve (left
and right differ by up to 5 dB, in shape and level); PipeWire has the Flat curve's file
installed beside it. A dropout is caught because two consecutive analysis windows must
agree within 0.01 dB (one retry).

Measured on 2026-12-03 (Intel N305, loaded): PipeWire 1.6.9 within 0.023 dB, EasyEffects
8.3.0 within 0.042 dB, CamillaDSP 4.1.3 within 0.0000 dB of the files. On 2026-12-04:
EasyEffects within 0.024 dB of its file and 0.030 dB of Review's correction; its `balance`
within 0.0000 dB of the law at every level, both runs (−0.5, −6, −12 dB; earlier probes
at balance ±10 and ±50 gave 20·log10 of 0.9/1.1 and 0.5/1.5 to 0.0001 dB); trims within
0.005 dB of the measured level difference; every PEQ format reads back within 0.001 dB;
GraphicEQ at most 1.22 dB between its points. Each check was shown failing once by a
deliberate break (EasyEffects at 31 bands, PipeWire preamp +1 dB, CamillaDSP trim ×3,
generic PEQ dropping a filter, APO copying the left speaker's filters, the reader taking
gains 5% high against the engines).

PipeWire, EasyEffects, Equalizer APO and CamillaDSP hold the one correction Review shows
(test `g`: within 0.007 dB on the default matrix; 0.005 dB on the owner's session).
The other formats are fitted on their own, so they can differ from what Review shows:
test `d` prints how far. The generic PEQ list has 32 filters per speaker, as the other
parametric formats; at 20 it fell short of the quality bar (1.256 dB against 1.036
allowed on the 8-spot laptop), which test `i` now holds it to.

The engines also play the one-EQ files: PipeWire with a curve's one-EQ `.conf` installed
beside its per-speaker one (a second output device, named with the suffix), CamillaDSP
running the one-EQ file.

`save_time` (ignored; run it on its own) times what the one-EQ files cost the person on
the recorded session with every curve: Export's fitting and Save's writing and checking,
without and with them, the median of three alternating runs each.

EasyEffects carries the left/right level difference in its equalizer's `balance`, which
costs no band: its `input-gain` and `output-gain` act on both channels. A difference
beyond the 12 dB `easyeffects_level_trim` proves is refused (pick PipeWire instead). An
EasyEffects session that loads several presets must not wait for its filters to link
after the first: it unlinks them whenever nothing plays, so the harness waits for its log
line "Successfully loaded the preset" instead.

Runtime: the matrix (40 solves, 240 file sets) takes about 60 s on this laptop, the three
engines about 25 s together, and `easyeffects_level_trim` about 60 s beside them (two engine starts, six presets); all run in the normal `cargo test`.

Measured on 2026-12-04 (EasyEffects 8.3.0, lsp-plugins 1.2.35): all 595 keys of the
volume-back preset read back; sample peak −1.0000 dBFS on signals reaching +10 dBFS without
the limiter; true peak at most −0.24 dBTP (pink noise plus a 1 kHz sine; the limiter runs
without oversampling, hence the 0.8 dB allowance). EasyEffects holds at most 20 ms of
release (30 ms was written before), and 5, 10, 20 and 30 ms played the same.

## Convolver files

The correction filters for convolvers (formats, sizes, sources and measured errors in
`docs/export-formats.md`) have their own harness, `crates/flatfield-app/tests/export_conv.rs`:
every filter file per sound, size and rate must read back within 0.05 dB of Review's
correction from each speaker's low end to 20 kHz; every app file must name a filter file
beside it; and EasyEffects (Convolver, its one preset), PipeWire's
filter-chain convolver and CamillaDSP's `Conv` must play the files within 0.1 dB of
Review's correction. The convolver profile also runs through this matrix like every
other format.

```sh
CAMILLADSP_BIN=<path> cargo test -p flatfield-app --test export_conv -- --nocapture
```

## Isolation

The engine tests never touch the person's running audio: PipeWire and WirePlumber run
with their own runtime, config, state and socket name (`flatfield-qc`), no realtime
module and no hardware monitors, recording from a null sink; its folder is a short
`/tmp/ffqc-<pid>-<engine>` because a socket path must fit 108 bytes. EasyEffects runs
under `dbus-run-session` with a minimal bus config that starts no services (the standard
session bus starts desktop portals, which mount a FUSE folder and outlive the test), its
own `XDG_*` dirs and `TMPDIR`, and `QT_QPA_PLATFORM=offscreen`, so no window opens.
EasyEffects 8.3 (Qt 6) puts its control socket in `$XDG_RUNTIME_DIR` (not `$TMPDIR` as
the findings note says), so the private runtime dir is what keeps `easyeffects -l` away
from the person's own EasyEffects. Every process and everything it started is killed by
exact PID when the test ends, even on failure, and the folder removed. Exported files are
written under the build folder (`CARGO_TARGET_TMPDIR`).

## Running

```sh
cargo test -p flatfield-app --test export_qc            # the matrix and the engines
FLATFIELD_QC_FULL=1 cargo test -p flatfield-app --test export_qc
FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> \
  cargo test -p flatfield-app --test export_qc -- --ignored owner_session_export_qc --nocapture
cargo test -p flatfield-app --test export_qc -- --ignored regenerate_fixture
cargo test -p flatfield-app --test export_qc -- --ignored save_time --nocapture
cargo test -p flatfield-app --test export_qc -- --ignored easyeffects_limiter_keys --nocapture
FLATFIELD_QC_FULL=1 FLATFIELD_QC_ENGINES=3 \
  cargo test -p flatfield-app --test export_qc easyeffects_limiter -- --exact --nocapture
FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> \
  cargo test -p flatfield-app --test owner_session -- --ignored owner_session_export --nocapture
```

An engine test whose program is missing prints `SKIP <test>: not installed: ...` and
passes. PipeWire and EasyEffects come with the desktop; CamillaDSP is a single binary
(`camilladsp` v4 in `PATH`, or `CAMILLADSP_BIN=<path>`), from its GitHub releases.

## Windows-only formats

Equalizer APO and GraphicEQ have no engine on Linux (the APO is a Windows audio driver;
GraphicEQ players are Android apps and Equalizer APO). They are covered by the read-back
checks above: their files are parsed back and must equal the solved correction, keep each
speaker's own section, stay under 0 dB and carry the right trims. A real-engine check for
both would be Equalizer APO's offline `Benchmark.exe -i in.wav -o out.wav` on a Windows CI
runner; it is not set up. Generic PEQ text has no engine anywhere (it is an interchange
format), so read-back is its check too.

See `docs/findings/2026-12-03-export-qc.md` for how each engine was found to run headless.
