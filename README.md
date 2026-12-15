# Flatfield

*Make your speakers tell the truth.*

Flatfield handles the entire speaker measurement-to-EQ workflow and makes the expert acoustic decisions for you: multi-spot averaging, close-mic bass extension when room noise hides the low end, no boosting into unfixable dips, opposing-speaker L/R balancing, a clip-safe preamp with True Peak limiting, and a steep high-pass below what your speakers can physically play.

It writes ready-to-load correction files for the EQ you already use (EasyEffects, PipeWire, CamillaDSP, Convolver, Equalizer APO, Generic PEQ, and Graphic EQ for Wavelet/Poweramp) along with step-by-step install notes — and never changes your system audio settings itself.

Flatfield records with **any microphone** you have. A calibrated USB measurement mic such as [miniDSP's UMIK-1 / UMIK-2](https://www.minidsp.com/products/acoustic-measurement) gives the best accuracy, but any microphone is better than none.

Native Rust + egui.

## Why Flatfield?

[REW (Room EQ Wizard)](https://www.roomeqwizard.com/) is an incredible, deeply capable acoustic toolkit that does far more than speaker calibration. If you want deep manual room acoustics research, REW is the gold standard.

For speaker calibration specifically, though, the workflow is a known sequence of steps that is very manual in REW: capturing sweeps across listening positions, windowing and averaging, avoiding unfixable acoustic dips, verifying speaker compression and distortion, tuning filter banks, dialing in a clip-safe preamp, limiter, and high-pass filter, and exporting formats per app.

Flatfield automates the right steps in the right order and makes the expert choices for you. If what you want is an accurate speaker calibration without becoming an acoustic engineer first, it's a huge simplification — and most people will end up with a better calibration than doing all of those steps by hand in REW.

## Walkthrough

### 1. Pick your setup and target curve

Choose **Laptop** for built-in laptop speakers or **Stereo** for desk monitors or room speakers. Stereo supports 2.0 and 2.1 with the subwoofer playing as part of the left/right system. Leave the subwoofer on during measurement. Separate LFE management is outside Stereo. **Home theater** is listed as a setup choice and multichannel calibration is still pending.

Pick the target curve independently of the setup. Stereo defaults to **Harman room**. Existing sessions still open.

![Setup screen showing Laptop and Laptop target curve selected](docs/images/01-setup.png)

### 2. Measure across your listening spots

Flatfield guides you through each listening spot (for a laptop: left ear, center of head, and right ear), plays sweeps in rounds, builds the correction live, and automatically stops once every band settles. For Laptop, if low bass is buried in room noise, Flatfield prompts for a quick 2 cm close-mic sweep per speaker and joins it seamlessly onto your ear-position curves.

For Stereo, choose 1–8 seats. For one seat, measure at left, center, and right at ear height. For multiple seats, use exactly one mic position at ear height per seat, with equal weight for every seat. Stereo measurements retain the room response.

![Measure screen showing the 3-spot laptop diagram and live Spotlight speaker chart](docs/images/02-measure.png)

### 3. Review the solved result

See Before, Target, and After curves on one shared playable-range chart alongside the exact filter correction strip, with non-playable extremes dimmed and excluded from scoring.

![Review screen showing the measured target curve and Left speaker Spotlight chart](docs/images/03-review.png)

### 4. Export for every EQ app at once

Save a single folder containing ready-to-use files for EasyEffects, PipeWire, CamillaDSP, Convolver (`.wav`/`.irs`), Equalizer APO, Generic PEQ, and Graphic EQ — complete with a self-contained `index.html` and `README.md` install guide.

![Export screen ready to save all formats](docs/images/04-export.png)

## What's under the hood

- **Closed-loop empirical tuning:** iteratively plays your actual correction through the speakers and re-measures across listening positions until each band converges to its measured repeatability floor — catching real speaker compression and distortion instead of guessing.
- **Automatic close-mic bass extension:** when room noise hides the low end, Flatfield guides a quick 2 cm close-mic bass sweep per speaker and joins it cleanly onto your ear-position measurements.
- **Room-free laptop measurement & position-dependent dip protection:** strips room reflections on portable setups, averages across spots, and never wastes headroom boosting into narrow acoustic nulls that EQ can't fix.
- **Opposing-speaker pair balancing:** matches symmetric pairs (L/R, Surround L/R, Rear L/R) to their common 1/3-octave achievable envelope and shared playable edges so the stereo image stays centered without copying narrow single-ear dips.
- **Multi-start optimization + per-engine filter math:** fits to the ideal achievable curve (greedy placement + bounded Levenberg–Marquardt + seeded CMA-ES), then realizes filters for each target engine's actual arithmetic (including `f32` IIR stability limits below 40 Hz for EasyEffects and PipeWire).
- **Clip-safe volume & steep sub-bass protection:** optimizes output gain per correction with a True Peak (`< 0 dBTP`) limiter (`< 1%` activity, `<= 3 dB` max reduction) and BS.1770 loudness tracking, plus a 24 dB/oct Butterworth high-pass below what band-limited speakers can physically play (never cutting subwoofers or full-range speakers).
- **One-click export for every EQ you already use:** exports only the single empirically measured curve to EasyEffects, PipeWire, CamillaDSP, Convolver (`.wav`/`.irs`), Equalizer APO, Generic PEQ, and Wavelet/Poweramp Graphic EQ — with a self-contained `index.html` / `README.md` install guide.

## Status

- **Working today on Linux:** build and run from source with `cargo run --release`.
- **Laptop calibration** is working end-to-end.
- **Next up:** physical verification of Stereo setups, multichannel Home theater calibration, and Windows and macOS support.

The full design and technical plan live in [SPEC.md](SPEC.md).

## License

MIT. See [LICENSE](LICENSE).
