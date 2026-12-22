# Flatfield

*Make your speakers tell the truth.*

Flatfield measures your speakers at your listening positions, balances the left and right speakers, and tunes their sound toward a target curve. It avoids boosting narrow dips that change with mic position. On a laptop, it can also measure bass up close when room noise hides it at ear height.

It writes ready-to-load correction files for the EQ you already use (EasyEffects, PipeWire, CamillaDSP, Convolver, Equalizer APO, Generic PEQ, and Graphic EQ for Wavelet/Poweramp) along with step-by-step install notes — and never changes your system audio settings itself.

Use a **microphone you can move** to each listening position. A calibrated USB measurement mic such as [miniDSP's UMIK-1 / UMIK-2](https://www.minidsp.com/products/acoustic-measurement) gives the best accuracy. Other external mics give a rough estimate. A laptop's built-in mic stays beside its speakers, so it can't measure what reaches your ears.

## Get Flatfield

[Download the desktop preview](https://github.com/swaits/flatfield/releases) for **macOS** or **Windows**, or build from source on **Linux**.

- **Linux** — Install Rust with Cargo, a C compiler, pkg-config and the ALSA development headers (`libasound2-dev` on Ubuntu). Run `cargo run --release --bin flatfield` from the repository root. For measurement, use PipeWire with its ALSA plugin and command-line tools (`pw-dump`, `pw-cli` and `pw-top`).
- **macOS 13 or later** — Choose Apple Silicon or Intel, unzip and move Flatfield to Applications. Allow microphone access when prompted. These builds are ad hoc signed and [Apple has not notarized them](https://support.apple.com/en-us/102445).
- **Windows x64** — Extract the ZIP and open `Flatfield.exe`. The preview is unsigned, so Windows may show a publisher warning.

Before measuring on Mac or Windows, set both your mic and speakers to **48 kHz** and turn off existing EQ and audio enhancements. Flatfield can't automatically check the full audio path on these platforms.

## Why Flatfield?

[REW (Room EQ Wizard)](https://www.roomeqwizard.com/) offers detailed tools for exploring room acoustics. Flatfield focuses on one guided task. Choose a target, move the mic when prompted, then save the correction for your EQ. Flatfield combines the measurements, tests the correction through your speakers, and prepares the files for each app.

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

Flatfield guides you through each listening spot, plays sweeps in rounds, and updates the correction as it goes. Each spot stops when the result settles or after eight rounds, even if some bands are still changing. For Laptop, measure at the left ear, right ear and then the center of the head. If low bass is buried in room noise, Flatfield asks for one more sweep about 2 cm from each speaker and combines it with the ear-position measurements.

Stereo keeps the room response. For one listener, place the mic at ear height at the left ear, center of the head, then right ear. For several seats, measure once at head center in each seat, in any order. Every seat gets equal weight.

![Measure screen showing the 3-spot laptop diagram and live Spotlight speaker chart](docs/images/02-measure.png)

### 3. Review the solved result

Compare the measured Before curve, the Target and the predicted After curve on one chart. The strip below shows the correction. Frequencies outside the playable range are dimmed and excluded from scoring.

![Review screen showing the measured target curve and Left speaker Spotlight chart](docs/images/03-review.png)

### 4. Export for every EQ app at once

Save a single folder containing ready-to-use files for EasyEffects, PipeWire, CamillaDSP, Convolver (`.wav`/`.irs`), Equalizer APO, Generic PEQ, and Graphic EQ — complete with a self-contained `index.html` and `README.md` install guide.

![Export screen ready to save all formats](docs/images/04-export.png)

## What's under the hood

- **Repeated measurements** — Flatfield plays the correction through your speakers and measures again, checking for compression and distortion at the levels it tests. Speakers can still distort at higher listening volumes. Turn the volume down if you hear distortion.
- **Close-mic bass measurement for Laptop** — A short sweep near each speaker fills in bass that room noise hides at your ears.
- **Room reflections** — Laptop reduces the influence of room reflections so the correction travels with the computer. Stereo keeps the room response. Both use multiple measurements to avoid boosting narrow dips that move with the mic.
- **Left/right balancing** — Flatfield matches the two speakers over the range both can play, using 1/3-octave smoothing to keep narrow dips at one ear from affecting both speakers.
- **Filter fitting** — Flatfield uses greedy placement, bounded Levenberg–Marquardt optimization and seeded CMA-ES to fit the filters. It accounts for each EQ's arithmetic, including `f32` IIR stability limits below 40 Hz for EasyEffects and PipeWire.
- **Volume and bass protection** — A preamp leaves room for boosts. Flatfield uses BS.1770 loudness estimates to set gain for EasyEffects presets, which also include a true-peak limiter. For speakers with limited bass, a 24 dB/octave Butterworth high-pass filter reduces energy below their measured range.
- **One export** — One Save writes every format for the target you measured, along with installation instructions in `index.html` and `README.md`.

## Status

- **Laptop and Stereo** support measurement through export. Stereo has been tested end to end with simulated rooms.
- The Mac and Windows previews still need testing with real audio devices. Multichannel Home theater calibration is in development.

The full design and technical plan live in [SPEC.md](SPEC.md).

## License

MIT. See [LICENSE](LICENSE).
