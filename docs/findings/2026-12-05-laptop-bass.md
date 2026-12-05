# Laptop bass: where it goes (2026-12-05)

Owner report: with the correction on, the laptop has less bass than without it, and maybe more bass than we detect.

Inputs: the session `2026-12-03 16-10 Laptop` (a scratch copy), the exports `2026-12-04 Xplus Netbook v2` and `v3`, and the
preset EasyEffects has installed and last loaded (`~/.local/share/easyeffects/output/Flatfield – Laptop.json`; all read-only).
Code at 398770a. Nothing was played or recorded, and no audio setting was changed.

## Short answer

- **What he plays is not either "with volume back" preset.** EasyEffects last loaded `Flatfield – Laptop`, which is the
  31-band correction (it differs from v3's exact preset by at most 1.07 dB), then his own **Loudness** (ISO 226-2023,
  volume +4), then a limiter (threshold −1 dB, threshold boost on). **There is no high-pass in it.** v2 has no
  "volume back" preset and no high-pass at all. Its second preset is "one EQ for both speakers".
- **The correction removes about 1 dB of bass balance, not "all of it".** Below 450 Hz the equalizer is within ±1.3 dB of
  flat. Bass (80–300 Hz) relative to presence (1–4 kHz) drops by **1.6 dB on the left and 0.4 dB on the right**, almost
  all from boosts of +3 to +5 dB at 2–3.3 kHz on the left, plus −1.0 dB at 300 Hz and −0.65 dB at 400 Hz.
- **The v3 "with volume back" preset would remove 5 dB more** (high-pass at 170.8 Hz: −9.8 dB at 100 Hz, −4.2 dB at
  150 Hz, −1.8 dB at 200 Hz). The owner's installed chain is temporary; he will switch to the exported preset we bless, so this is the
  chain that matters, and its high-pass is the largest measured bass cut.
- **The stored bass below about 160 Hz is noise, and so is the "distortion" there.** Signal-to-noise is 0–3 dB at
  50–125 Hz, 6–8 dB at 160 Hz, 10–13 dB at 200 Hz and 18–20 dB at 250 Hz. The distortion reading below 200 Hz equals
  what pure noise reads. The noise is a narrow hum near 117 Hz in the room (the session's own noise capture). The real
  speaker output below 160 Hz is *at or below* what we stored, not above it. **The measurement does not hide bass.**
- **The low end we detect is right for this mic position.** The measured −6 dB point is 457 Hz (L) and 471 Hz (R), and
  the −10 dB point is 390 and 402 Hz, from data with 30–45 dB signal-to-noise. The app's low end is 444 and 457 Hz.

The measured, named causes add up to **about 1–2 dB** less bass with the correction on. That matches "a little more
bass" without it, but not "zero bass". The rest is not measured. Candidates: the Loudness plugin's own curve (the docs do
not define it), and how loud he listens.

## 1. What each preset does to the bass

Bass balance means mean level from 80 to 300 Hz minus mean level from 1 to 4 kHz, on a 48-points-per-octave grid. "Δ
balance" is corrected minus uncorrected, which is the chain's own balance. "At-ear vs curve" is the measured response
plus the chain, minus the Laptop curve's balance (+2.29 dB). Uncorrected, the speaker sits −26.4 dB (L) and −27.8 dB (R)
under the curve's balance. The chain is equalizer + high-pass + preamp + limiter input gain. The limiter's limiting is
ignored. The Laptop curve is shown; the other curves differ by 0.5 dB or less.

| Preset (Laptop curve) | Δ balance L / R | from EQ | from high-pass | level 1–4 kHz L / R | at-ear vs curve L / R |
|---|---|---|---|---|---|
| v2 exact | −1.5 / −0.3 | all | none | −5.0 / −7.5 dB | −27.9 / −28.1 |
| v2 one EQ for both | −0.4 / −0.4 | all | none | −3.6 / −3.6 dB | −26.8 / −28.2 |
| v3 exact | −1.4 / −0.2 | all | none | −5.2 / −7.6 dB | −27.8 / −28.0 |
| v3 with volume back | **−6.4 / −5.2** | −1.4 / −0.2 | **−5.0** (170.8 Hz) | +1.2 / −1.2 dB | −32.8 / −33.0 |
| **installed (what he plays)** | **−1.6 / −0.4** | all | none | −6.5 / −7.7 dB preamp, then Loudness +4 and limiter +1 | ≈ −28 |

The installed equalizer, point by point:

| Hz | 100 | 150 | 200 | 300 | 400 | 500 | 700 | 1k | 2k | 3k | 5k |
|---|---|---|---|---|---|---|---|---|---|---|---|
| EQ L, dB | 0.0 | 0.0 | 0.0 | −1.04 | −0.65 | +0.26 | −1.30 | −0.57 | +3.27 | +5.28 | −10.45 |
| EQ R, dB | 0.0 | 0.0 | 0.0 | −1.04 | −0.65 | +0.25 | −1.30 | −0.57 | +2.47 | +0.67 | −7.19 |
| measured L vs 0.5–2 kHz | −26.7 | −31.4 | −25.0 | −16.5 | −9.3 | −3.5 | +0.9 | +2.0 | −4.2 | −6.7 | +10.2 |

Which element removes bass:
- **High-pass corner:** none in what he plays, so 0 dB. In v3 "with volume back" it costs −5.0 dB of balance, the
  largest cut. The corner is 444 Hz ÷ 2.6 = 170.8 Hz, so the v3 export still used the 444/457 Hz low end, not ~95 Hz.
- **Preamp with no lift below the low end:** this is a level change, not a tilt. The preamp is −6.5 dB (L) and −7.7 dB
  (R). Loudness volume +4 and limiter threshold boost +1 dB win some back: the EasyEffects docs say threshold boost adds
  |threshold|, and they do not say whether Loudness's volume is broadband. If he does not turn the volume up, the bass
  effect of playing 7 dB quieter is a model, not a measurement. ISO 226:2003, with the measured levels at the ear and
  1 kHz at 70 dB SPL, puts the loss at 200–400 Hz **0.5–0.8 phon larger** than at 1 kHz. At 100–160 Hz the loss is
  0–1.3 phon *smaller*, because those sounds sit just 14–22 dB over the threshold of hearing. So that effect is about
  +0.5 dB, not a big loss.
- **Cuts at 150–450 Hz:** −1.0 dB at 300 Hz and −0.65 dB at 400 Hz; the mean over 150–450 Hz is −0.5 dB.
- **Presence boosts (the main tilt):** the left channel's +3 to +5 dB at 2–3.3 kHz raises the 1–4 kHz mean by 1.5 dB.
  That makes the bass sound smaller even though the bass itself is not cut.

## 2. Is the stored bass real?

The method uses each sweep's full deconvolution (1/3-octave band power, an 8192-sample window from 256 samples before the
arrival). Noise is taken from the same capture, windowed the same way, 2 s and 0.6 s after the arrival; the two agree
within about 2 dB, so room decay does not inflate the noise. A harmonic is compared with that noise at the harmonic's own
frequency. "THD noise reads" is the distortion a capture holding nothing but that noise would report. The table gives the
median over each spot's takes, averaged over spots 1 and 2.

| Hz | SNR L / R | 2nd harmonic over noise L / R | THD measured L / R | THD noise reads L / R | verdict |
|---|---|---|---|---|---|
| 50 | 1.5 / 0.6 | −0.5 / 0.4 | 136 / 125 % | 131 / 127 % | noise |
| 63 | 1.1 / 1.1 | 0.0 / −1.9 | 338 / 339 % | 318 / 387 % | noise |
| 80 | 1.8 / −0.6 | 1.2 / −1.2 | 146 / 171 % | 132 / 190 % | noise |
| 100 | 0.7 / 2.2 | 0.5 / 2.3 | 56 / 61 % | 55 / 46 % | noise |
| 125 | 2.5 / 0.4 | −1.3 / 3.3 | 29 / 47 % | 32 / 34 % | noise |
| 160 | 7.9 / 5.5 | −0.1 / −1.1 | 17 / 19 % | 18 / 19 % | level is mostly noise; THD is noise |
| 200 | 13.1 / 12.9 | 1.1 / 1.1 | 13 / 15 % | 12 / 15 % | level real (±0.3 dB); THD is noise |
| 250 | 19.5 / 19.4 | 5.1 / 3.4 | 10.5 / 10.8 % | 7.3 / 8.7 % | level real; THD half noise (≈ 7.5 % real) |
| 315 | 29.7 / 30.2 | 11.1 / 7.3 | 11.4 / 9.7 % | 4.8 / 5.5 % | real distortion, ≈ 10 / 8 % |
| 400 | 37.7 / 37.1 | 12.9 / 12.8 | 6.9 / 8.1 % | 2.1 / 2.6 % | real, ≈ 6.6 / 7.7 % (limit there: 3 %) |
| 500 | 42.7 / 42.8 | 14.5 / 13.2 | 5.1 / 4.6 % | 1.3 / 1.5 % | real, ≈ 4.9 / 4.3 % |
| 1000 | 46.9 / 45.3 | 12.8 / 10.4 | 1.9 / 2.5 % | 0.5 / 1.0 % | real, ≈ 1.8 / 2.3 % |

- **"Already distorts below 1 kHz" is half right.** At 315–630 Hz there is real second-harmonic distortion, 12–17 dB above
  the noise and over the 3–4 % limit. Below 200 Hz the "harmonics" sit at the noise level and the same reading comes from
  noise alone, so that is not distortion. `push::band_thd` has no noise gate. Below the low end nothing is boosted anyway,
  so this does not cost bass today. It would wrongly forbid boost on a speaker whose bass is quiet but clean.
- **The noise:** the session's 0.6 s noise capture has a narrow peak near **117 Hz**: 9 dB over its octave's median, and
  57 % of the 88–177 Hz octave's power lies within 8 Hz of it. The session's level step logged 42 dB SPL in the 125 Hz
  octave, against 30.7 at 63 Hz and 35.3 at 250 Hz. The peak fits 120 Hz mains hum or a fan, but the source is not
  identified (the capture is too short to separate them).
- **Takes agree only where the signal is real:** take-to-take spread is 1.1–8.5 dB at 50–125 Hz and 0.0–0.8 dB at 250 Hz
  and up.
- **Mic calibration:** the UMIK-2 file (serial 8107550) covers 10 Hz upward. From 50 to 500 Hz it adds a flat +0.38 to
  +0.50 dB against 1 kHz. It moves the low end by 6 Hz (450.7 → 444.2 Hz).
- **Sweep:** 50 Hz to 20 kHz, 2^18 samples (5.46 s), −11 dBFS, 3 to 5 takes per speaker and spot. The 50 Hz start limits
  nothing: the speaker is lost in the noise up to 160 Hz.
- **Where the response stops** (power average of spots 1 and 2, calibrated, against the 500 Hz–2 kHz mean):

| | −6 dB | −10 dB | −20 dB | app low end |
|---|---|---|---|---|
| Left | 457 Hz | 390 Hz | 261 Hz | 444 Hz |
| Right | 471 Hz | 402 Hz | 276 Hz | 457 Hz |

- **Fault found on the way: spot 3 (centre of head) is missing from the solve.** All 7 of its sweeps fail to load with
  `CaptureTooShort` when the session is reopened (`SpotMeasurement::from_captures` → `timing::analyze`). Their files are as
  long as spot 1's (7.937 s), and their clock drift was logged as +517 ppm against −340 ppm for spot 1. So the drift
  correction may make the capture shorter than the plan, but that cause has **not** been shown. Every correction from this
  session was solved from 2 spots, not 3.

## 3. What a better bass measurement needs, ranked

| # | Change | Expected gain below 200 Hz | Measured reason |
|---|---|---|---|
| 1 | Mic close to each speaker and port for the bass (1–2 cm), spliced to the ear-position curve above ~400 Hz | about +25–28 dB SNR (pressure from 50 cm to 2 cm by inverse distance; not measured here) | at the ear, the speaker is 26–31 dB under its mid level at 100–200 Hz, which puts it at the noise |
| 2 | Find or stop the ~117 Hz noise (fan, hum, appliance) and gate the response: show "below the noise" wherever SNR < 10 dB | up to ~9 dB at 100–160 Hz, where the noise is a narrow peak; gating stops noise being drawn as response | 57 % of the 88–177 Hz noise is within 8 Hz of 117 Hz |
| 3 | Average aligned takes coherently (complex mean of the IRs) instead of a per-frequency median of magnitudes | +4.8 dB for 3 takes, +7 dB for 5 | a magnitude median keeps the noise's level, so it gains no SNR |
| 4 | Longer sweep for the bass (2^20 samples, ≈ 22 s) | +6 dB | SNR in an ESS grows 3 dB per doubling of length |
| 5 | Noise gate in the distortion reading | 0 dB of signal, but no false "distorts" below 200 Hz | the THD readings equal what noise reads (table above) |
| 6 | Laptop on the desk vs on the lap, measured both ways | not measured; a desk is a boundary that can add bass | the stored data cannot tell |

Starting the sweep at 10 Hz instead of 50 Hz costs about 1.0 dB of SNR per octave (11.0 octaves instead of 8.6 in the
same time). It gains nothing here.

## Recommended fix

The owner will use the exported EasyEffects preset we bless (owner 2026-12-05), so the preset that matters is "with
volume back", and its high-pass is the measured bass cut: −5.0 dB of bass balance, −9.8 dB at 100 Hz, −4.2 dB at 150 Hz.
It buys nothing back. The limiter's +6.4 dB returns the level to within 0.1 dB (L) and 1.3 dB (R) of uncorrected, so the
speaker gets the same bass drive it gets with no correction at all, and the correction itself never boosts below the low
end. The corner also comes from a low end measured where the signal is noise below 160 Hz.

**Fix: drop the high-pass from the "with volume back" preset** (keep the equalizer, preamp and limiter). The bass then
matches the uncorrected sound within the equalizer's ±1.3 dB below 450 Hz. Bring a high-pass back only if a clean
close-mic bass measurement shows the speaker needs protection at the extra drive.

Then fix how we measure the bass: add a short **close-mic bass step** (the mic about 2 cm from each speaker, one sweep,
spliced to the ear curve below about 400 Hz), and mark anything less than 10 dB over the noise as "below the noise"
instead of drawing it.
