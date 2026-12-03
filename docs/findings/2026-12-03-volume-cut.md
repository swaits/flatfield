# The volume cut with the exported correction (2026-12-03)

Session `2026-12-03 16-10 Laptop`, export `2026-12-03 Xplus Netbook`, "Equalizer APO" file.

## Answers

### a) Is there a volume cut? Yes. But EasyEffects is not playing the file as written

| music-like loudness change (K-weighted, on the measured speaker) | Left | Right | both |
|---|---|---|---|
| File played as written (preamp −5.67, right a further −3.75) | −4.5 dB | −8.1 dB | −5.9 dB |
| **What the EasyEffects equalizer on this machine holds** | **−2.6 dB** | **−2.4 dB** | **−2.5 dB** |

The EasyEffects settings file shows a faulty import:

- Input gain is **−3.75 dB**: the right channel's `Preamp:` line. The main −5.67 dB preamp is not there.
- Left and right band tables are **identical**: the 16 shared filters, the 15 left filters and the first right filter. The 32 slots then ran out. The other 15 right filters (cuts to −7.5 dB around 100–320 Hz) are missing.
- The summed boost peaks at **+5.17 dB at 6.7 kHz**, so with −3.75 dB a full-scale tone there comes out **1.42 dB over full scale**. This breaks the "never clip" rule.

So the right speaker is getting the left speaker's EQ, and the setup now in use can clip.
**This export file should not be loaded into the EasyEffects equalizer this way.**

### b) How much level can safely be baked back in?

| rule | Left chain (limits the common gain) | safe? |
|---|---|---|
| Today's file: sine bound + 0.5 dB margin | preamp −5.67 | yes for any steady tone |
| Strict sine bound | −5.17: **+0.5 dB** back | yes for steady tones, no margin |
| Test noise, 12–13 dB crest | would need about −0.5 to −1.3: +4.4 to +5.1 dB | only for such material |
| Heavily limited test noise, 9 dB crest | about −2.5: +3.1 dB | can clip louder masters |
| Very heavily limited, 6 dB crest | about −3.9: +1.7 dB | squares still clip |
| Full-scale square wave (worst of 90 tried) | needs −6.6: **0.9 dB more cut** than today | |
| Any possible signal (sum of absolute impulse response) | needs −9.8: 4.1 dB more cut | theoretical |

**Recommendation:** bake in at most **+0.5 dB** (−5.17), and only if the 0.5 dB margin is given up on purpose. The owner's rule says clipping is far worse than lost volume, so the "realistic" +1.7 to +5.1 dB is not safe to bake in. Get the level back with the system volume instead: about **+4.5 dB** matches the left speaker's old loudness with the file as written (about +2.5 dB with what EasyEffects holds now).

## Method and evidence

**Filters.** RBJ cookbook biquads at 48 kHz from `flatfield.txt` (shared + channel filters), 200 001 log-spaced points over 20 Hz–20 kHz; the peak was also searched to 24 kHz.

| | Left | Right |
|---|---|---|
| preamp total | −5.67 | −9.42 |
| largest boost | +5.17 dB at 6719 Hz | +5.17 dB at 6719 Hz |
| deepest cut | −3.95 dB at 320 Hz | −9.33 dB at 149 Hz |
| other boost peaks | +4.55 at 7.6k, +4.29 at 8.6k, +4.15 at 6.0k, +3.30 at 4.1k, +2.65 at 3.4k | same |
| filters alone, flat pink, 20–20k (pink / K / A) | +0.64 / +1.26 / +1.37 | +0.32 / +1.08 / +1.35 |
| net, flat pink | −5.03 / −4.41 / −4.30 | −9.10 / −8.34 / −8.07 |

**On the measured speaker.** A scratch Python script cut the sweep out of each raw channel capture, took the median power of the takes, applied the 0° mic calibration and weighted the spots 1 / 1 / 0.5. A log sweep has a pink spectrum, so this spectrum is the speaker's output for pink noise. K-weighting is the two published ITU-R BS.1770 biquads. Band 55 Hz–19 kHz; 100 and 200 Hz lower limits give the same result within 0.01 dB.

| file as written, 55–19k | filters alone (pink / K / A) | net (pink / K / A) |
|---|---|---|
| Left | +0.98 / +1.16 / +1.08 | −4.69 / −4.51 / −4.59 |
| Right | +1.08 / +1.34 / +1.19 | −8.34 / −8.08 / −8.23 |

Single spots vary by about ±0.3 dB. Net pink as EasyEffects holds it: L −2.77, R −2.67.

**Where it loses most (net, file as written, third octaves):**

| band | Left | Right | share of K loudness before (L) |
|---|---|---|---|
| 315 Hz | −9.0 | −12.0 | 0 % |
| 630–1000 Hz | −6.8 to −7.9 | −10.7 to −11.6 | 7 % |
| 125–200 Hz | −5.7 to −6.3 | −14.1 to −17.1 | 0 % |
| 4 kHz | −2.7 | −6.5 | 17 % |
| 5 kHz | −5.4 | −9.0 | **57 %** |
| 6.3–8 kHz | −1.5 to −1.8 | −5.3 to −5.6 | 6 % |

Most of the speaker's loudness is its own 5 kHz peak, which gets almost no boost and so takes the whole preamp.

**EasyEffects public docs.** The maintainer calls APO import "just a minimal support for basic APO preset features" ([issue 3783](https://github.com/wwmm/easyeffects/issues/3783), 2025). In 2020 they said channel settings would be ignored, and a contributor noted that preamp corresponds to the Input slider ([issue 588](https://github.com/wwmm/easyeffects/issues/588)). A [2022 forum guide](https://www.audiosciencereview.com/forum/index.php?threads/guide-how-to-use-equalizer-apo-peq-presets-in-linux.35570/) shows importing a file with a `Preamp:` line. No page read says what happens with two `Preamp:` lines or with `Channel:` sections. The behaviour above is read from this machine's `~/.config/easyeffects/db/equalizerrc` (read only; no source code read). "Last preamp wins" and "channels are concatenated" are inferred from that one result.

**How the app computes the preamp** (`crates/flatfield-dsp/src/optimize.rs`, `preamp_db`): minus the largest positive gain over all channels (filters plus channel trim, DC to Nyquist, local maxima refined), minus `PREAMP_MARGIN_DB` = 0.5. That is 0.5 dB stricter than the sine bound, and not a bound for arbitrary signals.

**Headroom simulation.** 2^18 samples at 48 kHz, input peak at 0 dBFS, pink and −4.5 dB/octave noise hard-clipped to the stated crest factor, then filtered. Left chain, preamp needed for no sample over full scale: natural pink −1.3; 12 dB crest −1.1 / −0.5 (pink / bass-heavy); 9 dB −2.5 / −1.8; 6 dB −3.9 / −2.3. At −3.0, 6 dB-crest pink clips 0.034 % of samples. The right chain needs 2.4 to 5 dB less, but raising it alone would shift the balance. Square waves: left +6.61 dB over full scale before preamp, right +2.89 dB.

## Options

| option | level gained | cost / risk |
|---|---|---|
| Keep the strict preamp, turn the system volume up about 4.5 dB (about 19 % more on a cubic volume slider) | all of it | Volume after the EQ adds no clipping inside the EQ. Up to 100 % it is normally attenuation only. Above 100 % software boost can clip, and the amplifier or speaker can distort when driven louder. Little room if the volume is already near maximum. |
| Drop the 0.5 dB margin | +0.5 | no margin for rounding or inter-sample peaks |
| Cap the summed boost at +4 dB | +1.2 | up to 1.2 dB short over 5.9–8.8 kHz |
| Cap at +3 dB | +2.2 | up to 2.2 dB short over 3.9–9.0 kHz |
| Cap at +2 dB | +3.2 | up to 3.2 dB short over 2.8–9.2 kHz |
| Strict preamp, then make-up gain into a look-ahead limiter (a separate EasyEffects effect; the APO file has none) | whatever make-up is set; +3 to +4 dB is a guess | the limiter works on loud material; this is limiting, not clean gain; not tested |

Capping the boosts means re-solving; the figures are the plain shortfall, not a new solve.

## Follow-ups

1. Give an EasyEffects-safe export: the preset export was refused for this session (32 filters on the right, limit 30), which pushed the owner to the lossy APO import. Warn in the README not to import the APO file into EasyEffects when it has `Channel:` sections.
2. **Check the right channel's −3.75 dB trim.** In this analysis the right speaker is only about 1 dB louder than the left from 500 Hz to 2 kHz (R−L +0.9 dB by energy), and about equal over 200 Hz–19 kHz (−0.2 dB). The analysis used simpler windowing than the app, so this is a flag, not a finding.

## Not verified

- The app's own curves (frequency-dependent window, smoothing) were not reproduced: building the GUI probe did not finish on the loaded machine. The Python analysis includes more room reflections and averages spot power without the app's per-spot level normalising.
- Nothing was played; no listening, loopback or clipping measurement. EasyEffects' running state may differ from its saved file (saved 09:23).
- Filter types, Q and mode in the EasyEffects bands were not compared; only frequencies and gains. The computed "as held" response assumes they match the APO file.
- What EasyEffects' `filter#0` plugin, which sits before the equalizer, does to level was not examined.
- Test signals are synthetic, not real music; inter-sample (true) peaks were not computed.
- Whether anything after EasyEffects clips or limits at high volume.
