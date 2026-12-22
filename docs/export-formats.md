# Correction filters for convolvers: formats and sources

Export writes a **Convolver** folder beside the EQ apps' folders. Per sound it holds the
correction Review shows as a filter file (an impulse response) per sample rate and size,
plus a ready file for each convolver app. Every format below was taken from the vendor's
public documentation (clean room: no source code was read), and every one installable
on Linux is proven by a real engine run (`crates/flatfield-app/tests/export_conv.rs`).

## The filter

- **What it is:** the same correction Review shows (preamp, filters and each speaker's
  level), as a minimum-phase impulse response: its magnitude is the correction's exact
  magnitude, computed at the correction's own rate (48 kHz) and designed by the real
  cepstrum method at each file's rate; the last quarter is faded out (half-Hann). It is
  not more accurate than the EQ presets; it is more portable. Minimum phase adds no
  latency of its own (a linear-phase filter would add half its length).
- **One filter per speaker, one file per sound, rate and size:** a 32-bit float WAV
  (`WAVE_FORMAT_IEEE_FLOAT`, with its `fact` chunk) with one channel per speaker, left
  first. A file never goes above 0 dB (the preamp is in it).
- **Rates:** 48000 Hz and 44100 Hz. Equalizer APO, CamillaDSP and most plugins need the
  file at the rate the audio runs at.
- **Sizes:** standard, 32768 taps (0.68 s at 48 kHz), used by every app file; low CPU
  (`, low CPU` after the rate), 24576 taps, for slow machines. Bigger is closer at the lowest bass but
  costs more CPU; 8192 taps missed 0.05 dB in the deep-bass rooms (0.075 dB at 20 Hz,
  the simulated home theater and stereo room fixtures with the Harman room curve), so it is not offered.
- **Delay:** a speaker's delay (the solver sets none today) is written as whole samples,
  within half a sample (11 µs at 44.1 kHz).
- **EasyEffects' copy:** EasyEffects loads impulses only as `.irs` files from its impulse
  folder (it logged `Kernel '…' not found` for the `.wav`), so the folder also holds
  `<Device> – <Sound> sound – 48 kHz, for EasyEffects.irs`, the same standard 48 kHz file.
- **Names:** `<Device> – <Sound> sound – 48 kHz.wav`, `<Device> – <Sound> sound – 44.1 kHz, low CPU.wav`.

Measured errors against Review's correction, read back from the files (worst over every
case, curve, mode and speaker of `export_conv`: the recorded laptop with every curve and
mode, simulated laptop, stereo with a strong bass mode, stereo room and home theater, and one
speaker; 28 sounds), 2026-12-04:

| Size | Rate | From the speaker's low end | From 20 Hz |
| --- | --- | --- | --- |
| 32768 taps | 48000 Hz | 0.0082 dB | 0.0082 dB |
| 32768 taps | 44100 Hz | 0.0082 dB | 0.0082 dB |
| 24576 taps | 48000 Hz | 0.0082 dB | 0.0082 dB |
| 24576 taps | 44100 Hz | 0.0082 dB | 0.0082 dB |

Save's round-trip check (`verify`) holds every file of the measured target to 0.05 dB from 20 Hz, and
`export_qc` runs the convolver profile through its whole matrix (40 solves) like every
other format.

Real engines, isolated as in `docs/export-qc.md` (private runtime, config and bus; never
the person's session), playing the simulated laptop's "each speaker separately" files
(left and right differ by up to 6 dB), against Review's correction:

| Engine | File | Within |
| --- | --- | --- |
| EasyEffects 8.3.0 (Convolver) | exact preset + `.irs` | 0.0053 dB |
| EasyEffects 8.3.0 | the preset with its high-pass and limiter (against the correction plus its high-pass) | 0.0077 dB |
| PipeWire 1.6.9 (filter-chain `convolver`) | `.conf` + both rates' files | 0.0065 dB |
| CamillaDSP 4.1.3 (`Conv`, `Wav`) | `.yml` (`camilladsp --check` as written, then run WAV to WAV) | 0.0053 dB |

Not engine-tested (no engine on Linux here): Equalizer APO (Windows only) and DAW
plugins; their files are checked against the cited docs and by the read-back above.

## Apps

| App | File | How it loads the filter | Source |
| --- | --- | --- | --- |
| EasyEffects (Convolver) | `<Device> – <Sound> sound – convolver.json` | `convolver#0` with `kernel-name` (the `.irs` file's name without the extension, from EasyEffects 8's impulse folder `~/.local/share/easyeffects/irs`), `autogain` off, wet 0 dB, dry −100 dB, `ir-width` 100. Only stereo impulses ("For now EasyEffects supports only stereo impulse files"), so only for exactly two speakers. | <https://wwmm.github.io/easyeffects/plugins/convolver.html>, <https://wwmm.github.io/easyeffects/database/plugins_properties.html>, <https://github.com/wwmm/easyeffects/wiki/Impulse-Responses>; folder and key names proven by the engine run |
| Equalizer APO (Windows) | `<Device> – <Sound> sound – convolver, for Equalizer APO.txt` | `If: sampleRate == 48000` / `ElseIf: sampleRate == 44100` with `Convolution: <file>`; "The sample rate of the file must match the sample rate of the device", so a device at 88.2, 96 or 192 kHz loads nothing: the guide sends those to the plain Equalizer APO file, which works at any rate (no further WAVs are written). The file name is relative to the config file; a multi-channel file goes round-robin onto the selected channels. | <https://sourceforge.net/p/equalizerapo/wiki/Configuration%20reference/> |
| PipeWire (filter-chain) | `<Device> – <Sound> sound – convolver, for PipeWire.conf` | One builtin `convolver` per speaker, `channel = <i>` of the file, `filename = [ 48 kHz file, 44.1 kHz file ]`: "The file with the closest samplerate match with the graph samplerate will be used", resampled otherwise (`resample_quality`). Files in `~/.local/share/flatfield/convolver/` (written as full paths). | <https://docs.pipewire.org/page_module_filter_chain.html> |
| CamillaDSP | `<Device> – <Sound> sound – convolver, for CamillaDSP.yml` | One `Conv` filter per speaker, `type: Wav`, `channel: <i>`; "The sample rate of the file is ignored", so the file is the 48 kHz one (the `$samplerate$` token would write "48000", which the file names do not carry); for 44.1 kHz the guide says to change `samplerate` and the file name. The ALSA `format:` is left out (optional; its spelling differs between CamillaDSP 3 and 4). | <https://github.com/HEnquist/camilladsp#configuration> (README, filters: Conv) |
| Convolution plugins in music apps (DAW) and players | the `.wav` files | Load the file for the project's rate as a stereo impulse, fully wet, no normalizing; on the monitor output, never the master bus. LSP Impulse Responses Stereo loads a file per channel and picks the file's channel per input. | <https://lsp-plug.in/?page=manuals&section=impulse_responses_stereo> |

### Volume back

One preset per sound and app. Every file is written at the sound's one output gain
(`flatfield_export::with_output_gain`): the largest at which, on every test program at
full scale, a limiter at −1 dB (true-peak mode, 5 ms attack) would turn down fewer than
1% of samples and none by more than 3 dB. An app with a built-in limiter gets that
limiter in the same preset, with the high-pass rule (the lowest measured low end ÷ 2.2,
none at or below 50 Hz, only where the measurement shows the speaker needs it). An app
without one is written at the same gain or, if lower, the gain that keeps every test
program's true peak, and a full-scale tone at the largest boost, 0.1 dB under full scale.

- **EasyEffects:** yes, the same `filter#0` and `limiter#0` as the equalizer preset.
- **CamillaDSP:** no. Its `Limiter` filter is documented with only `clip_limit` and an
  optional `soft_clip` ("soft clipping adds harmonic distortion"): a clipper with no
  lookahead or release, which would clip peaks rather than turn them down. Exact only,
  with the volume-raise note.
- **PipeWire filter-chain, Equalizer APO:** no built-in limiter in their documented
  builtins/commands: exact only, with the volume-raise note.

## SoundSource (Mac)

SoundSource (Rogue Amoeba) imports a text list through its Headphone Equalizer effect, with
**Add Other Profile…**. The source is Rogue Amoeba's page
[Custom profiles for Headphone EQ](https://rogueamoeba.com/support/knowledgebase/?showArticle=SoundSource-Custom-HPEQ):
a `Preamp: <dB> dB` first line, then up to 32 lines
`Filter <n>: ON <HP|LP|PK|LS|HS> Fc <Hz> Hz Gain <dB> dB Q <q>`. Flatfield writes
`crates/flatfield-export/src/soundsource.rs` with 30 fitted filters and a speaker high-pass
of two more, so 32 lines at most; no comment lines, since the page shows none.

SoundSource applies one EQ to the output, so the file is the one-EQ file, "same EQ both
speakers", made from the one correction both speakers share. Left and right levels are not
evened out for this format; the guide says so.

## Not shipped

- **FIR hardware DSPs (miniDSP and others).** Each model wants its own rate (the SPK-4
  manual: designs at 96 kHz; others 48 kHz), tap count and file layout (miniDSP's
  manuals show text coefficient lists; the FIR pages could not be fetched), and those
  could not be confirmed from the vendors' public documentation. Rather than ship a
  guess, the README points those boxes at the EQ files. Sources tried:
  <https://manualshive.com/ru/manual/minidsp/spk-4/1802151?page=33>,
  <https://manualshive.com/ru/manual/minidsp/minisharc/1802118?page=39>.
- **x42 convoLV2, Reaper ReaVerb, Ardour's convolver:** the generic WAV is what they take;
  their own docs were not checked, so no app file is written for them.
