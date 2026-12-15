# Flatfield

*Make your speakers tell the truth.*

Flatfield handles the entire speaker measurement-to-EQ workflow and makes the expert acoustic decisions for you: multi-spot averaging, close-mic bass extension when room noise hides the low end, no boosting into unfixable dips, opposing-speaker L/R balancing, a clip-safe preamp with True Peak limiting, and a steep high-pass below what your speakers can physically play.

It writes ready-to-load correction files for the EQ you already use (EasyEffects, PipeWire, CamillaDSP, Convolver, Equalizer APO, Generic PEQ, and Graphic EQ for Wavelet/Poweramp) along with step-by-step install notes — and never changes your system audio settings itself.

Flatfield records with **any microphone** you have. A calibrated USB measurement mic such as [miniDSP's UMIK-1 / UMIK-2](https://www.minidsp.com/products/acoustic-measurement) gives the best accuracy, but any microphone is better than none.

## Get Flatfield

[Download the desktop preview](https://github.com/swaits/flatfield/releases) for **macOS** or **Windows**, or run `cargo run --release` from source on **Linux**.

- **macOS 13 or later** — Choose Apple Silicon or Intel, unzip and move Flatfield to Applications. Allow microphone access when prompted. These builds are ad hoc signed and [Apple has not notarized them](https://support.apple.com/en-us/102445).
- **Windows x64** — Extract the ZIP and open `Flatfield.exe`. The preview is unsigned, so Windows may show a publisher warning.

Before measuring on Mac or Windows, set both your mic and speakers to **48 kHz** and turn off existing EQ and audio enhancements. Flatfield can't automatically check the full audio path on these platforms.

## Why Flatfield?

[REW (Room EQ Wizard)](https://www.roomeqwizard.com/) is an incredible, deeply capable acoustic toolkit that does far more than speaker calibration. If you want deep manual room acoustics research, REW is the gold standard.

For speaker calibration specifically, though, the workflow is a known sequence of steps that is very manual in REW: capturing sweeps across listening positions, windowing and averaging, avoiding unfixable acoustic dips, verifying speaker compression and distortion, tuning filter banks, dialing in a clip-safe preamp, limiter, and high-pass filter, and exporting formats per app.

Flatfield automates the right steps in the right order and makes the expert choices for you. If what you want is an accurate speaker calibration without becoming an acoustic engineer first, it's a huge simplification — and most people will end up with a better calibration than doing all of those steps by hand in REW.

## Walkthrough

### 1. Pick your setup and target curve

Choose **Laptop** for built-in speakers or **Stereo** for a pair of speakers on a desk or in a room. Count the seats you want to tune and any subwoofers. The controls show how many mic positions you'll need. The layout of the room is up to you.

Leave any subs on with your usual crossover settings. Flatfield measures the combined sound through the left and right outputs. Separate LFE and per-sub adjustment are outside Stereo. **Home theater** lets you preview a speaker or soundbar setup. Multichannel measurement is still in development.

Pick the target curve independently of the setup. Stereo defaults to **Harman room**. Existing sessions still open.

![Stereo setup with one subwoofer, one seat and three mic positions](docs/images/stereo.png)

<details>
<summary>See Laptop setup</summary>

![Laptop setup with the Laptop target selected](docs/images/01-setup.png)

</details>

### 2. Measure across your listening spots

Flatfield guides you through each listening spot (for a laptop: left ear, center of head, and right ear), plays sweeps in rounds, builds the correction live, and automatically stops once every band settles. For Laptop, if low bass is buried in room noise, Flatfield prompts for a quick 2 cm close-mic sweep per speaker and joins it seamlessly onto your ear-position curves.

Stereo keeps the room response. For one listener, place the mic at ear height at the left ear, center of the head, then right ear. For several seats, measure once at head center in each seat, in any order. Every seat gets equal weight.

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

- **Laptop and Stereo** support measurement through export. Stereo has been tested end to end with simulated rooms.
- The Mac and Windows previews still need testing with real audio devices. Multichannel Home theater calibration is in development.

The full design and technical plan live in [SPEC.md](SPEC.md).

## License

MIT. See [LICENSE](LICENSE).
