# Flatfield — Product & Technical Spec (DRAFT v0.3)

> **Flatfield**: named after flat-field correction, the way cameras and telescopes calibrate a sensor against a known reference. Brand: `docs/brand.md`.
>
> A native, opinionated speaker/room measurement and correction tool. Rust + egui.
> Think "REW, but only the 1% of it that 99% of people need, with the right DSP decisions already made."

Status: **draft, spec phase**. Decisions so far are logged in §13.

---

## 1. Goals

1. **Easy.** A guided wizard takes a non-expert from "plugged in a UMIK" to "corrected speakers" in ~10 minutes, with no DSP vocabulary required.
2. **Correct by default.** The app makes the decisions an expert would: spatial averaging, frequency-dependent windowing, boost limits, no null-filling, clip-safe preamp, per-channel delay and level alignment, and minimum-phase correction plus timing correction within a user-chosen latency budget (§7.4.1).
3. **Portable output.** One measurement session exports to many DSP hosts (Equalizer APO, CamillaDSP, PipeWire, EasyEffects, convolution engines, hardware DSPs) with each target's constraints respected *during* optimization, not by rounding afterward.
4. **Native.** Single binary, fast startup, no JVM. **Linux first**, then Windows, then macOS. Code is cross-platform from day one; the order only sets testing and polish priority.
5. **Export only.** The app never modifies system audio configuration. It writes files and clear instructions; the user installs them.

## 2. Non-goals (explicitly out of scope)

Everything REW does that isn't on the critical path to "measure → correct → export → verify":

- RTA, signal generator, SPL meter (beyond the level-check step), oscilloscope
- Room simulator, room-mode calculator, RT60/decay reports (may *display* a waterfall later; never a priority)
- Driver/crossover design for active speakers, impedance/T-S measurement
- MLS, stepped-sine, dual-channel/transfer-function measurement
- Headphone EQ (AutoEQ already solves this)
- Inverting reflections or room timing errors (Dirac-style full room inversion). Timing correction is limited to the speaker's own, position-stable errors (§7.4.1).
- Installing or loading configs into the OS audio stack (export only; see Goal 5)
- Arbitrary manual filter editing UI. There is an "Advanced" drawer, but it's knobs on the *algorithm*, not a filter editor.

## 3. Users & scenarios

The first wizard screen picks a scenario. Each scenario is a bundle of defaults (sweep range, positions, windowing, correction range, target curve, boost limits, latency budget). **Listed in build priority order. The MVP is Laptop.**

| # | Scenario | Example | Positions | Correction range | Default target | Default latency |
|---|---|---|---|---|---|---|
| 1 | **Laptop** *(MVP)* | Built-in laptop speakers | 3: at your **left ear**, your **right ear**, and the centre of your head | ~LF cutoff → 16 kHz | Laptop curve (Harman in-room, smaller bass rise) | 0 ms |
| 2 | **Desktop** | Computer speakers / monitors on a desk | 8–12: grid around each ear | ~LF cutoff → 16 kHz | Flat, slight HF tilt | Medium |
| 3 | **Desktop gaming / audio workstation** | Gaming setup, DAW nearfield monitoring | 8–12: grid around each ear | as Desktop | Flat | 0 ms (latency-critical) |
| 4 | **Stereo room** | Bookshelf/floorstanding pair in a living room | 5–9 around listening seat | 20 Hz → ~500 Hz full; gentle broadband above | Room curve (bass shelf + tilt) | Max |
| 5 | **Home theater** | 5.1 / 7.1 / 5.1.4, per channel + sub(s) | Several around **every seat** (seats can be weighted, main seat highest) | Per channel, as Stereo room | Room curve; channel level/delay match; full sub integration (§7.7) | Medium |
| 6 | **Car / van** | Head unit, stock or aftermarket | Several around each chosen seat's head (driver only, or driver + passengers, weighted) | Whatever the head unit exposes | Car curve (big LF rise from cabin gain, gentle HF tilt) | 0 ms |

### 3.1 Laptop scenario (MVP)
- Laptop speakers are tiny drivers in a fixed, known geometry: the speakers and the screen don't move relative to each other. Measure at the user's normal head position with the lid at its usual angle.
- Low-frequency extension is poor and distortion rises fast, so the **distortion guard** (§7.2) and the **never boost below natural roll-off** rule matter most here. The sweep starts at a safe level and frequency.
- Many laptops ship with a vendor DSP layer (Windows "enhancements", Dolby/Waves etc.), and on Linux often none at all. The system check (§4) detects what it can and tells the user what state they're measuring in.
- Fan noise: the noise-floor check runs before measuring, with a hint to close heavy apps.
- **Too quiet to measure**: any point under 10 dB over the room's noise is not drawn (a hatched "Too quiet to measure" band), not corrected, and sets no low end; distortion there is unknown (docs/dsp-rationale.md).
- **Room-free**: a laptop's curves are time-gated before the first wall reflection (desk kept); every other setup keeps the room. When the ears' bass is too quiet, Measure ends with one close-mic sweep per speaker ("Hold the mic about 2 cm in front of the left speaker", then the right), joined below the gate, level-matched. The mic at each spot points at the middle between the two speakers (usually the front edge or keyboard), at ear height.
- **Laptop model profiles**: a correction is largely a property of the laptop model. Exports can include the model ID (e.g., DMI product name on Linux) so profiles can be shared later. Nice to have; not in MVP.

### 3.2 Desktop gaming / audio workstation
Latency-critical: defaults to the **0 ms latency budget** (minimum-phase only, no FIR pre-delay). The UI shows the added latency of any chosen correction, and the user can raise the budget per export.

### 3.3 Car / van scenario
Cars are the hardest acoustic space (tiny cabin, glass reflections, off-center seating where the driver is much closer to the left speakers) and often have the weakest controls. Car specifics:
- **Cabin gain**: the cabin naturally lifts bass below ~60–80 Hz. The target accounts for it rather than "correcting" it away. Vans have a larger cabin, so less gain and lower in frequency; the target is adjusted for that.
- **Asymmetry**: per-side level/delay matters most. Use time alignment and balance/fader where the head unit has them; otherwise report the imbalance.
- **Practical measurement**: engine off (or idle, with a noise-floor check), laptop-powered, mic on a headrest-height stand. The wizard includes a short "car setup" diagram.
- **Controls range** from a 3-band "Bass / Mid / Treble" knob to full DSP head units (per-speaker PEQ, time alignment in cm/ms, crossovers). All go through the same profile system. Weak head units use knob characterization (§7.6).

## 4. User flow (wizard)

The app shows a **visible path**, not a classic wizard: the steps are listed in a left rail with checkmarks, one screen per step with one thing to do and one primary "Next: …" button. Back always works, finished steps can be reopened, and nothing is locked once done. Stop is visible whenever sound can play. Steps not built yet (today: Verify) are listed, marked "Not built yet", and cannot be entered.

1. **Scenario** — pick one (§3). Channel layout for home theater.
2. **Connect** — speakers and mic picked automatically (UMIK detected by name; plain device names); **calibration file supplied by the user** (drag-drop or file picker). No automatic download. Flatfield **remembers the calibration per mic**: the loaded file (0° and 90°) is copied into its own data store (`$XDG_DATA_HOME/flatfield/calibrations/<model>/<cal serial>/`), keyed by mic model + calibration serial (the file's `SERNO:`; the UMIK-2's USB serial is a shared "00000", so it is not used). When that mic model is plugged in again the stored calibration loads by itself and the screen says "Using calibration for UMIK-2 #8107550 · Change"; with several stored for one model, the last used loads. 0° vs 90° cal chosen automatically by scenario (90° when the mic points at the ceiling for room/HT; 0° for nearfield pointed at the speaker).
3. **System check** — warn on detectable problems:
   - Output sample rate ≠ input sample rate, or OS resampling in the path
   - Existing EQ/effects active (EasyEffects running, APO config non-empty, PipeWire filter-chain loaded, Windows "enhancements") → "bypass it, or you'll correct a correction"
   - Channel identification: play a short burst per channel, user confirms "heard it from Front Left" (catches swapped wiring)
4. **Level** — guided, with the person turning the real volume control. The app never changes system volume; the person uses whatever controls the level in their setup (system volume on a laptop, the dials on powered speakers and sub, the AVR or head-unit volume).
   - **Noise floor first**: record silence, per band. If the room is too loud for a usable result at a safe level, say so in plain words before playing anything.
   - **Digital level**: the app plays its test signal at a fixed, safe digital level just below the hard output ceiling, so the person's volume control is the only variable.
   - **Live guidance**: the app plays one continuous, seamlessly looped broadband test signal (periodic pink noise) and shows one big live reading, updated about ten times a second, and a plain instruction ("Turn it up a little", "Good, leave it there", "Too loud, turn it down"), with a target window. Stop is always reachable.
   - **Smart about frequency**: loudness differs by frequency (driver physics, crossovers, a sub vs the mains, a tiny laptop with no bass). The same signal is analysed continuously in roughly octave bands across the scenario's sweep range, each read through the cal file and expressed as the level the sweep will reach in that band. The level is judged on the bands the speaker actually produces (bands far below the loudest are treated as outside its range, not as "too quiet"): the **loudest** band must stay under the scenario's maximum (protects drivers and keeps distortion low), and the **quietest in-range** band must clear the noise floor by enough for a clean sweep. If both can't be met, the app says which limit wins and why.
   - Targets: ~75 dB SPL for rooms, ~70 dB at head for nearfield, as starting points per scenario. The chosen setting is noted so the person can return to it for Verify.
5. **Measure** — the correction builds as it measures (owner, 2026-12-03). For each position, the app runs the whole sequence by itself once started, in **rounds**: Left sweep, Right sweep, then one **Both** sweep (every channel playing the same sweep at once, with the same timing reference); single-channel setups skip Both. Round 1 plays the plain sweep. After each round the app solves the correction again from everything measured so far (Review's own solve, off the UI thread), and from round 2 on every sweep is **played through that correction** (its exact quantized filters and preamp): each speaker through its own correction, Both through the part every speaker shares (one stimulus plays on every output, so Both cannot carry two different corrections yet). Each capture has the exact correction it was played through divided out (the filters are minimum phase, so the inverse is exact), giving a plain sample of the speaker as it behaves under the correction; the spot's estimate is the per-frequency median of all samples of that speaker at that spot. The capture through the correction is also the measured result: where it differs from the prediction by more than 1.5 dB in a 1/3-octave band, the app says so in plain words (the speaker compresses, distorts or rattles there), and since the samples are the speaker as it really plays, the next solve already takes it into account; there is no second correction layer.
   - **When a spot is done**: per 1/3-octave band inside the correction range, the standard error of the median over the rounds (from the median absolute deviation: 1.2533 × 1.4826 × MAD / √n) must be at most 0.5 dB in every band, for every speaker; at least 2 rounds, at most 6. A round spoiled by a noise is flagged, left out of the median and the stop rule, and another round is measured. Noise is judged at the level each sweep played: a sweep played through a quieter correction, with that correction divided back out, has the room's steady noise raised by as much, so its noise score is compared after taking off the level it played at (preamp, trim and the correction's mean gain over the scored band); a quiet room never reads as a noise. A noise that hides a sweep's timing chirp (or its end) spoils that sweep only: it is taken again, up to 2 times; after that the spot ends with the rounds already complete (in round 1, with a plain error). At 6 rounds without every band steady, the spot stops and the app names the bands that stayed unsteady and why that is acceptable (the median is robust; those bands are less certain).
   - **Start delay**: after pressing Measure, a countdown (default 3 s for laptop/desktop, 10 s for rooms, home theater and car; adjustable 0–60 s) with a visible timer and a short beep each second for the last 3 s, so the person can step away from the mic or out of the room. Stop stays reachable throughout. Guided one spot at a time with a drawing: "Spot 3 of 3 — mic where the middle of your head is, facing the screen". Laptop spots: 3 — at your left ear, at your right ear, and where the middle of your head is, facing the screen. The ears are the standard listener positions and weigh most in the solve (1.0 each, 0.5 for the centre, which guards against narrow one-point peaks); the owner chose three spots on 2026-12-02 over the earlier eight-spot grid around each ear, informed by the weighting study in docs/findings/2026-12-02-spot-weights.md.
   - **Live view**: one chart per speaker (Left, Right, Both; side by side in a wide window, stacked in a narrow one, always fitting the window), each on a log frequency axis: the latest sweep (thin, faint), the estimate so far (bold), the target (dashed), the prediction with the correction (accent) and, from round 2, the measurement through the correction; a strip under the curves fills in each 1/3-octave band once it is steady. A status line with a spinner names the real work as it happens ("Spot 2 of 3 · round 3 · Right speaker · sweep 7.4 kHz", "Separating harmonics and combining 3 rounds per speaker…", "Solving the correction: 2 speakers across 3 spots…") and how close the spot is ("14 of 18 bands steady"). Nothing on the screen changes height as data arrives. The time left counts every sweep still to come in the round, Both included; the target line is the one the last solve set. Stop works at any moment within 100 ms, also while the correction is being solved (the solve's result is then dropped). After a spot: "Next spot" or "Measure this spot again". A run of a spot counts only once it finishes: it then replaces that spot's recordings in the session as a whole, so takes from an earlier run never mix with it; a stopped or failed run leaves the earlier measurement (or none) as it was. A reopened session's measured spots show their stored curves on this screen. Live QA per sweep: clipping, SNR, a sweep spoiled by noise (re-measured by the next round).
6. **Review** — one graph per channel: measured (spatially averaged), target, predicted corrected. Four user-facing knobs only:
   - Target curve preset + bass level (±dB) + tilt
   - Max boost (default 6 dB nearfield / 3 dB rooms)
   - Correction upper limit (Hz)
   - Latency budget (0 ms / Medium ~20 ms / Max), shown with the actual added latency
   - "Advanced" drawer exposes smoothing, window, filter counts, FIR length, pre-ringing limit.
7. **Export** — always every format at once (owner 2026-12-02). The person gives the result a name (default "<date> <scenario>"); one "Save all formats" writes one subfolder per target (§8) plus one `README.md` at the top: what was measured, the summary result, and per target what it is for, how close it gets to the ideal, its files, the full step-by-step instructions, the round-trip check and any refusal in plain words. Channel mode is chosen in Review (§7.5.1). The app never installs anything itself.
8. **Verify** — after the user installs the export, re-measure 1–3 positions with correction active; overlay before/after/predicted. This is the "it actually worked" moment, and it also catches installation mistakes. If the measured result doesn't match the prediction, the app says so and points at the likely cause (correction not active, applied twice, wrong channel mapping, wrong sample rate).

Sessions save to disk (raw captures included), so users can re-analyze and re-export without re-measuring (§5.5). The app opens on a **Home** screen: "New measurement" plus a list of recent sessions. Opening a session jumps straight to Review, with the measurement steps marked complete.

## 5.5 Session files (save, reopen, re-export)

**Why it matters:** measuring is the expensive part. It takes a quiet room, mic placement, and 10–100+ sweeps. Exporting is cheap and can always be redone from a measurement. So the measurement is the asset worth keeping. Reasons to reopen one:
- Export to a target you didn't pick the first time (new DSP, new computer, a new device profile someone contributed).
- Change the target curve, boost cap or latency budget.
- **Re-analyze with a newer, better app version.** This is why we keep the *raw* recordings, not only the derived curves: future algorithms get the original data.
- Compare over time (moved the speakers, added a rug), or re-verify months later.
- Reproduce a bug report exactly.

**Format:** one file per session (`.flatfield`), a zip container holding:
- `manifest.json`: schema version (2 since recordings may be played through a correction, `played_through`, which a version-1 reader would ignore; version-1 files still open), app version, scenario, channel layout, devices (names and actual sample rates), timing-reference and drift data, positions, timestamps, user notes.
- `captures/`: every raw mic recording exactly as captured, before any processing, as lossless FLAC (24-bit is far beyond any measurement mic's real dynamic range), one file per channel × position × take. Stimulus parameters are stored, not the stimulus audio, since it regenerates bit-exactly.
- `calibration/`: a **copy of the mic cal file** used, so the session doesn't break if the original file is lost or the mic is re-calibrated.
- `decisions.json`: target, knobs, channel mode, latency budget, and Advanced settings.
- `exports/`: a record of each export (target, profile version, exact emitted parameters/FIR hashes, analysis-engine version). Re-exporting an old result reproduces it exactly, even after the algorithms improve. "Re-analyze with the current engine" is an explicit, separate action that shows the difference.
- `verify/`: verify-step recordings, kept as a history (before → after → months later).
- Derived data (IRs, averages, filters) is a **cache**, never the source of truth. It's rebuilt on open, and can optionally be stored to speed up opening big home-theater sessions.

**Robustness:**
- **Autosave during measurement:** each capture is written as soon as it is recorded. A crash or a closed laptop lid halfway through 40 sweeps resumes where it stopped instead of starting over.
- Schema-versioned. Newer apps open older sessions. Older apps refuse newer sessions with a clear message, never a half-load.

**Size:** a laptop session (5 positions × 2 channels) is about 10–25 MB. A large home theater session (7.1.4 × 9 positions) can reach a few hundred MB. Captures are trimmed to sweep + decay tail to keep this down.

**Privacy:** noise-floor and capture recordings are real microphone audio and could pick up a conversation in the room. A **"Share for support"** export writes a copy without the noise-floor recordings, with device names and any laptop model ID optional. The UI says what's inside before sharing.

## 5. Measurement engine

### 5.1 Stimulus
- **Exponential (log) sine sweep** (Farina). Default 48 kHz, 2^18–2^20 samples (≈5–22 s), with fade-in/out.
- Sweep band: **10 Hz–20 kHz for every setup** (owner 2026-12-04), played 6 dB/octave quieter below 40 Hz to spare small drivers over-excursion; the measurement decides where each speaker stops. Nothing is corrected below 20 Hz, nor below where a saved session's sweep started. Sub 10–300 Hz.
- Deconvolution via precomputed inverse filter (time-reversed, amplitude-compensated sweep), FFT convolution. Yields the linear IR plus separated harmonic IRs → THD vs frequency for free.
- **3 sweeps per channel per position** (adjustable), aligned to a common onset to a fraction of a sample, then combined by the **median at each frequency** (magnitude median, phase from the sweep holding it; 2 sweeps: coherent mean). Each sweep gets a noise score from the parts of its impulse response that should be silent; a sweep spoiled by a noise (door, dog, cough) is left out and re-taken automatically, up to 3 extra sweeps per channel, so the median is never taken over two or more spoiled sweeps. Each sweep's verdict (kept, or left out and why) is shown.

### 5.2 Timing and clock domains
The mic (USB) and the playback DAC run on **different clocks**. No shared loopback exists. Consequences and mitigations:
- **Acoustic timing reference**: before each sweep, play a short HF chirp from a fixed reference channel. Inter-channel delay = arrival difference, independent of OS latency. Required for delay alignment and for timing correction (§7.4.1).
- **Drift**: estimate ppm drift from timing-ref spacing across a measurement; if > ~10 ppm, resample the capture (rubato) before deconvolution. Magnitude is robust to small drift; phase/delay estimates are not.
- **Onset detection**: arrival time from IR onset (threshold relative to peak, with sub-sample interpolation), not the raw peak.

### 5.3 Calibration
- Parse miniDSP UMIK-1/UMIK-2 cal files: header `Sens Factor` line + `freq dB [phase]` rows. Also accept generic two/three-column cal files.
- Apply mic cal (magnitude; phase if present) to every measurement.
- Sensitivity → absolute SPL for the level step (informational; correction is relative). UMIK-2 files (header has `AGain`): `Sens Factor` is the mic's level in dBFS at 94 dB SPL at that gain (miniDSP brief: −31.9 dBFS at 0 dB gain, so ≈ −14 at 18 dB). UMIK-1 files: `Sens Factor` is the offset from the nominal −18 dBFS at 94 dB SPL.
- The Level step's room-noise check shows its number and limit ("Room noise 38 dB — fine (limit 46 dB)"): the loudest octave band from 250 Hz to 4 kHz, against the loudest allowed band level minus the 30 dB margin.
- Optional: soundcard/DAC cal file (rarely needed).

### 5.4 Audio I/O
- `cpal` for device enumeration and streams (ALSA/PipeWire/JACK on Linux, CoreAudio, WASAPI).
- Prefer exclusive / bypass modes where the backend supports it (WASAPI exclusive, JACK/PipeWire native at 48 kHz).
- Playback and capture in separate threads with lock-free ring buffers; capture starts before playback and runs past sweep end + max expected decay.
- Verify the *actual* negotiated sample rate on both devices.

## 6. Analysis

1. **IR → windowed responses**
   - **Frequency-dependent window (FDW)**, default ~15 cycles for rooms (approximates perceived response, ignores late reflections at HF), ~6 cycles nearfield.
   - Below Schroeder (~200–300 Hz, estimated or default), use a long window → steady-state response, which is what bass correction must target.
2. **Spatial averaging** — power (RMS) average of magnitude across positions, after level normalization. Track per-frequency **variance across positions**; high variance = position-dependent (nulls, local reflections) → de-weight in the optimizer. This is the key to never chasing a null. Phase/group delay is also compared across positions to find where timing is stable (input to §7.4.1).
3. **Smoothing** — variable/psychoacoustic: ~1/48 oct in the bass rising to ~1/6 oct at HF for the optimizer's view; display smoothing separately selectable.
4. **Derived values per channel**: LF −6 dB point (natural extension), distance (from onset), level (band-limited RMS 500 Hz–2 kHz, or 40–120 Hz for subs), THD vs frequency at the measured level, excess group delay vs frequency.

### 6.5 Reflections & room diagnostics
EQ cannot remove reflections: a reflection is a delayed copy of the sound, and the comb filtering it causes changes from one seat to the next. Correcting it at one point makes it worse everywhere else. So the app handles reflections in three layers:

1. **Don't miscorrect them (always on).** FDW and spatial averaging separate position-dependent comb filtering from the speaker's real tonal balance. The optimizer gives near-zero weight to anything that varies across positions.
2. **Correct what is correctable.** Below Schroeder, room modes behave as minimum-phase at a given seat. Cutting a modal peak with PEQ/FIR flattens the response *and* shortens its ringing. Done by default. Multiple subwoofers (§7.7) are the real fix for bass modes across many seats.
3. **Diagnose and advise on what isn't** (the "Room report" panel):
   - **Energy-time curve (ETC)**: detect early reflections in the first ~20 ms, with level relative to direct sound, and delay → extra path length.
   - **Reflection source guess**: match the path-length difference to the likely surface using scenario geometry the user can optionally enter (desk, side wall, ceiling, front wall). Example: "−6 dB reflection at 1.1 ms (38 cm extra path): probably your desk. Raise or tilt the monitors, or move them to the desk's front edge."
   - **SBIR** (speaker-boundary interference): spot the characteristic low-mid null from the front/rear wall distance and suggest a placement change in cm.
   - **Modal decay**: highlight bass frequencies with long ringing and show the before/after decay of the correction.
   - Advice only. The app never pretends EQ fixed a reflection.

## 7. Correction ("the right DSP, by default")

### 7.1 Targets
- Built-in: `Flat`, `Nearfield` (flat, optional gentle HF tilt), `Room` (low shelf +X dB below ~120 Hz, −~1 dB/octave tilt above 1 kHz; X default ~4 dB), `Car` (large LF rise, gentle HF tilt; van variant).
- User adjusts bass level and tilt only; custom target import (freq/dB text) in Advanced.
- Target is auto-anchored to the measured mid-band level so correction is mostly cuts.

### 7.2 Rules (non-negotiable defaults)
- **Never boost below the speaker's low end**: the −6 dB point of the response with the boost each band proved clean in the Measure loop (with nothing measured, of the plain response). The target stays the curve as defined; below the cutoff the solver stops correcting (its pull toward the target blends in over half an octave above the cutoff), and charts show that region as beyond what the speaker can play. The low end is the top of the first stretch, scanning down from 500 Hz, where the 1/3-octave smoothed level is more than the drop below the mid-band level; a stretch narrower than half an octave with the speaker playing again for at least half an octave below it is a dip inside the range, not its end.
- **Boost limit, measured** (owner 2026-12-04): each band's limit is found in the Measure loop, each boost tested at the volume its "with volume back" preset plays it (the sweep louder by the correction's preamp cut), never past the session's **safe ceiling** (owner 2026-12-05: "Allow louder but we need to have a safety mechanism in there so we don't blow up somebody's speaker system or hurt their ears"; docs/dsp-rationale.md, "Safe ceiling"): per speaker and 1/3-octave band, the lowest of 12 dB, the digital room up to 10 dB under full scale, 85 dB SPL at the listening spot from the Level step's reading (6 dB more held back without a calibration file), and a stepped probe before the first spot (the plain sweep 3 dB louder each step, each band held from the first sign of distortion or compression). The Level page says in one sentence how much louder measuring may play. The probe's findings start each band's search (first try 6 dB, +3 dB steps, halving after a failure to 1 dB, never past the ceiling) and kept only where the response rose by most of the boost and distortion stayed under 10 % (≤100 Hz) to 3 % (≥400 Hz) THD; a band never measured keeps 6 dB. Review's Maximum boost (default 12 dB) turns every band down, and Review shows the loudness cost beside the accuracy gain. Cuts allowed to ~−15 dB.
- **No null-filling**: narrow dips that vary between spots, and high-variance regions, get near-zero weight. Dips every spot shows at about the same depth (spots within 2 dB of each other: full weight; 4 dB or more apart: protected as above; smooth between) are the speaker's own and are corrected within the boost cap.
- **Distortion guard**: a boost that makes THD exceed the limit above (and rise 3 dB over the speaker's own) is rolled back (laptops!).
- **Correction range**: full correction below the upper limit; above it only broad (low-Q) tonal balance, if any.
- **Clip safety**: preamp = −(max positive gain of the combined correction) − 0.5 dB margin. Always emitted.
- **Channel matching**: level trims to match the quietest channel (or a reference); delays to align arrival at the main position.

### 7.3 PEQ optimizer
- **Objective = the whole listening region, not one averaged curve.** Error = weighted sum over every measured position (and seat weight) of the squared dB error between that position's smoothed response × correction and the target, on a log grid (48 pts/octave), with §7.2 limits as hard constraints. Positions are never collapsed into one average before optimizing. A dip that moves between positions cannot be fixed at all of them, so the joint optimum leaves it alone by itself; variance weighting (§6) stays only as a safeguard.
- Algorithm: greedy initialization (place a filter at the largest region-wide deviation, repeat) → joint refinement of all (f, gain, Q) by bounded Levenberg–Marquardt → **multi-start** (several initializations, keep the best) so it does not stop in a poor local minimum → prune filters that contribute < ~0.25 dB, then re-refine.
- **Constraint-aware**: the export target's *profile* (§8) supplies max filter count, allowed filter types, Q range, gain range, frequency quantization, sample rate. Optimize directly under those constraints; when exporting to several targets with different constraints, optimize once per distinct profile.

### 7.4 FIR design (for convolution targets)
- Magnitude = target / measured (smoothed, regularized: same boost cap, LF cutoff rule, variance weighting), interpolated to a linear grid.
- **Minimum-phase** base via real cepstrum (homomorphic), windowed to length.
- Default 16k–65k taps @48 kHz (LF resolution); emitted at every common rate (44.1/48/88.2/96/176.4/192 kHz) since convolvers require a matching rate.
- Delay and level trims baked in or exported separately per the target's convention.
- **Any tap count, with honest physics.** FIR frequency resolution ≈ sample rate / taps: 512 taps at 48 kHz resolves only ~94 Hz, so it is useless for bass. For short-FIR hardware the designer automatically goes **hybrid**: PEQ biquads for the bass, plus a short FIR for the mids and highs, all within the device's tap and biquad budget. The UI shows the predicted result at that tap count so the tradeoff is visible.

### 7.4.1 Timing (excess-phase) correction with latency budgets
Minimum-phase EQ fixes loudness errors and the timing errors tied to them. It cannot fix **excess-phase** errors: bass arriving late because of the box's roll-off, woofer and tweeter out of step around the crossover, and reflections. Timing correction adds an FIR stage that delays the early-arriving frequencies so everything arrives together.

- **What gets corrected:** only the speaker's **own** excess phase (crossover region, LF roll-off group delay), and only in frequency bands where the multi-position measurements show the timing is **consistent across positions** (§6 item 2). Reflection-caused timing is never inverted; it changes every few centimetres.
- **Latency budget** (user-selected per export, default per scenario):
  - **0 ms** — minimum-phase only. Gaming, DAW monitoring, laptops by default, anything with lip-sync concerns.
  - **Medium (~20 ms)** — corrects crossover timing and most bass group delay.
  - **Max** — also corrects deep-bass group delay (can be 100+ ms). Music listening only.
  - The exact added latency is shown and written into the instruction sheet; for home theater, it is flagged as needing an AV-sync offset.
- **Pre-ringing control:** the correction is limited so any pre-ringing stays below audibility thresholds (time–frequency limited, stronger limit at low frequencies), and residual pre-ringing is shown in the Advanced view.
- **Targets:** FIR-capable targets only. PEQ-only targets get minimum-phase correction; where a host supports all-pass biquads, a limited all-pass approximation of the crossover correction is offered.
- **Verification:** the verify step checks the step response / group delay, not just magnitude, when timing correction is active.

### 7.5 One correction, many representations
**Perfection pipeline, for every output type:** (1) solve the **ideal** correction per channel: unconstrained, high resolution, optimized over all positions (§7.3); this is the best any device could do for that room and those seats. (2) For each output, **initialize** its parameters from the ideal (fit the ideal with that output's filter shapes, band centers, tap count). (3) **Re-optimize those parameters directly against the per-position measurements**, under the output's exact constraints and quantization (filter count, fixed band centers and their real overlapping shapes, gain steps, Q limits, coefficient format, tap count). Sampling the ideal is only the starting point; the final values are the best that output can physically do. (4) Round-trip check the emitted values (§8.1) and report the remaining error vs the ideal and vs the target. The optimizer first solves for an ideal correction per channel, then *realizes* it in whatever form the target accepts. Each realization is evaluated against the ideal and reported with an error figure, e.g. "10-band PEQ: ±0.8 dB from ideal; 31-band graphic: ±1.4 dB; 65k FIR: ±0.1 dB". Realizations:
- Parametric EQ (any filter count, Q range, gain step, frequency grid)
- Fixed-band graphic EQ (ISO 1/3-octave 31-band, 1/1-octave 10-band, arbitrary band sets): band gains are solved jointly with each band's real filter shape and overlap, not just sampled from the curve
- Shelf/tilt-only (for devices with just bass/treble/tilt controls)
- Biquad coefficients (float, or fixed-point such as SigmaDSP 5.23 / 8.24, with the vendor's sign and normalization)
- FIR (any length, rate, format, latency budget), and hybrid PEQ+FIR
- **Unknown tone controls** (see 7.6)

### 7.5.1 Channel modes: per-channel, global, or both
Every export can be produced in any of these modes. The user can tick several and get them all in one export:

| Mode | What it is | When it's right |
|---|---|---|
| **Per-channel** | Independent correction for each channel (EQ + level + delay) | Home theater; any DSP host with per-channel filters |
| **Global** | One EQ applied to all channels, solved against the level-matched average of all channels (each channel weighted equally) | Devices/apps with a single EQ: phone EQ apps, Bluetooth speakers, most head units and TVs, Wavelet |
| **Linked-HF** *(default for stereo)* | Independent below a link frequency (~500 Hz, near Schroeder), identical above it | Stereo pairs. Room modes differ per channel, so fix them independently. Above the link point, mismatched L/R EQ shifts the stereo image, and real L/R speaker differences are small there anyway. Where the two channels' boost limits differ (one channel's spots agree, the other's disagree), the channels are untied there: each reaches its own limit, and a dip that varies between one channel's spots stays unfilled on that channel only |
| **Global + residual** | One shared EQ plus small per-channel trims | Hosts with a master EQ and a limited per-channel filter budget (some AVRs, miniDSP input+output PEQ). Puts most of the filter budget where it's shared |

- Level trims and delays are always per-channel when the target supports them. Otherwise they're dropped and reported ("this device can't apply delay; L/R arrive 0.4 ms apart").
- Every mode shows its predicted per-channel result, so the cost of "global" is visible (e.g., "global EQ leaves the left channel ±2.1 dB from target vs ±0.9 dB per-channel").
- File layout per target follows its convention: one APO `config.txt` with `Channel:` sections, or one CamillaDSP config with per-channel pipelines. Standalone outputs get one file per channel, named by channel (`FL.wav`, `FR.wav`, `C_peq.txt` …) plus `ALL.*` for the global version.

### 7.6 Knob characterization (for controls with unknown behavior)
Many devices (car head units, TVs, soundbars, cheap AVRs, powered speakers) have controls like "Bass / Mid / Treble, −7…+7" with no published center frequency, Q, or dB per step. Instead of guessing, the app **measures the controls**:
1. Measure with all controls at 0 (baseline).
2. For each control, the wizard says "set Bass to +7", then measures again. The difference from baseline is that control's actual filter shape at full scale. Optionally measure the mid-scale step too, to check whether the steps are linear in dB.
3. Fit a model per control (shelf/peak, frequency, Q, dB per step). Save it as a reusable **device profile** so the next person with the same head unit can skip characterization. Profiles can be shared and upstreamed.
4. Solve for the best **integer step setting** of each control (a small discrete search, done exhaustively since the space is tiny) to minimize weighted error against the target.
5. Output a plain-language sheet: "Bass +2, Mid −1, Treble +3, Balance L1", plus the predicted result and an honest error figure. A 3-band control can only do so much, and the app says so.

### 7.7 Subwoofers & bass management (full, in the Home theater milestone)
- **Per-sub correction**: level, delay, EQ like any channel, with the sub sweep band (§5.1).
- **Sub-to-mains integration**: measure each main alone, the sub alone, and (where possible) both together at every position. Choose crossover frequency/slope (if the host owns the crossover), sub **delay and polarity** to maximize the summed response through the crossover region and minimize its variance across positions. Verify by measuring the sum.
- **When the AVR owns bass management**: measure through the AVR's own crossover and output recommended AVR settings (sub distance/delay, level trim, crossover choice) as a manual-entry sheet, plus EQ for whatever DSP sits before or after it.
- **Multiple subs**: optimize per-sub delay, gain and EQ jointly to minimize seat-to-seat bass variation, then apply a shared EQ to the combined result. Built from the published literature on multi-sub optimization (see §11.5), not from existing tools.
- **LFE channel**: level and headroom handling per the host's convention (+10 dB in-band gain where applicable).

## 8. Export targets

Each target = **constraint profile** + **serializer** + **instruction sheet**.

| Target | Platform | Payload | When |
|---|---|---|---|
| PipeWire filter-chain | Linux | `.conf` using `bq_*`/`param_eq` builtins or `convolver`, per-channel delay/gain | MVP |
| EasyEffects | Linux | preset JSON (EQ + convolver IR) | MVP |
| Equalizer APO / Peace | Windows | `config.txt` (Preamp, `Filter n: ON PK Fc … Gain … Q …`, `Channel:`, `Delay:`, optional `Convolution:`) | MVP |
| CamillaDSP | Linux/mac/RPi | YAML (Biquad Peaking/Shelf, Conv Wav, Delay, Gain) | MVP |
| Generic PEQ text | any | REW-compatible filter text (portable to many tools) | MVP |
| GraphicEQ | Wavelet, Poweramp, APO | AutoEQ `GraphicEQ:` line | MVP |
| FIR WAV | Roon, JRiver, HQPlayer, BruteFIR, any convolver | 32-bit float WAV per channel per rate (+ Roon `.cfg` zip) | After MVP (FIR milestone) |
| DAW monitoring (any IR loader / convolution plugin) | production | FIR WAV at session rate; PEQ preset where a plugin format is documented | Workstation milestone |
| macOS: CamillaDSP + virtual audio device | macOS | CamillaDSP config + setup instructions for a free virtual device (e.g., BlackHole) | macOS milestone |
| macOS: third-party EQ apps | macOS | each app's documented import format (PEQ or GraphicEQ) | macOS milestone |
| miniDSP (2x4 HD, Flex, SHD) | hardware | biquad coefficient text (note miniDSP's negated a1/a2 convention) | Hardware milestone |
| SigmaDSP / ADAU-based boards, DIY DSP amps | hardware | fixed-point biquad coefficients in vendor format | Hardware milestone |
| Short-FIR hardware DSPs | hardware | hybrid PEQ + FIR within the tap budget | Hardware milestone |
| Monoprice HTP-1, other AVRs w/ manual PEQ | hardware | JSON where supported; else printable manual-entry sheet under that AVR's constraints | Home theater milestone |
| Closed ecosystems (Dirac, Audyssey, ARC, YPAO, Trinnov, Genelec GLM, Sonarworks) | — | **Cannot import external profiles.** Supported only via (a) their manual PEQ, if they expose one, using a manual-entry sheet, or (b) putting our DSP before them in the chain (HTPC, miniDSP, CamillaDSP box) | sheet only |

Instruction sheet = step-by-step "copy file X to Y, restart Z, then come back and run Verify", plus the predicted curve image and the added latency.

### 8.1 "Works with anything" — extensibility model
The goal is that *any* software or hardware that accepts a correction profile is supported, including ones we never shipped a writer for. So targets are **data, not code**:

- **Constraint profile** (TOML): max filters per channel, allowed types (PK/LS/HS/LP/HP/AP), Q range, gain range & step, frequency quantization (continuous, integer Hz, or a fixed list such as 1/3-octave ISO centers for graphic EQs), coefficient sample rate(s), biquad sign/normalization convention, FIR length/rate/bit-depth, whether delay/gain/preamp are supported and their units/resolution, global vs per-channel EQ.
- **Serializer**: built-in writers for the formats above, plus a **template writer** (e.g., `minijinja`) so a new text format is a TOML profile + template file, no recompile. Users can drop profiles into a config dir; good ones get upstreamed.
- **Universal fallbacks**, always available for anything unlisted: (a) generic PEQ list under a user-entered constraint set, (b) raw biquad coefficients at any sample rate, (c) GraphicEQ at arbitrary bands, (d) FIR WAV/CSV/text at any rate/length, (e) a printable manual-entry sheet for hardware with knob/menu-only EQ.
- Every export is **round-trip checked**: the emitted parameters (after quantization to the target's resolution) are re-evaluated by our own biquad/FIR math, and the predicted curve shown is what *that device* will actually do, not the idealized optimizer output.

## 8.5 Accuracy bar

"As correct as possible" is defined by testable criteria, not vibes. A release must meet all of these:

| Quantity | Requirement | How verified |
|---|---|---|
| Magnitude response (synthetic loopback, known system) | ±0.1 dB, 20 Hz–20 kHz | §10 synthetic harness |
| Optimizer recovers a known optimum (synthetic system that N in-range PK filters can exactly flatten; and a fixed-band graphic EQ case with a brute-force reference) | within 0.05 dB of the known optimum, every seed | synthetic |
| Magnitude vs REW on same mic/speaker/position | ±0.5 dB, 50 Hz–16 kHz (smoothed 1/12 oct) | hardware cross-check |
| Inter-channel delay | ±0.05 ms (±1.7 cm) with drift up to 100 ppm | synthetic + loopback cable |
| Channel level match | ±0.1 dB | synthetic |
| Biquad coefficients | match RBJ cookbook to 1e-9 at all supported rates | unit tests |
| Exported vs predicted response | ±0.05 dB after target quantization | round-trip check (§8.1) |
| Timing correction (synthetic speaker with known crossover/LF group delay) | residual excess group delay within budget-dependent tolerance; pre-ringing below set limit | synthetic harness |
| Verify step: corrected vs target (spatial avg, within correction range, excluding de-weighted regions) | ≤ ±1 dB nearfield, ≤ ±1.5 dB rooms | real-world acceptance |

Principles behind the defaults (why minimum-phase base, why spatial averaging, why no null-filling, why only position-stable timing is corrected) are written into `docs/dsp-rationale.md` with references, so every default is defensible. Precision: all DSP in `f64`; `f32` only at the audio device boundary and in emitted WAVs.

## 9. Architecture

Cargo workspace:

```
crates/
  flatfield-dsp      pure DSP, no I/O: sweeps, deconvolution, windows, smoothing,
                     FFT, min-phase, excess-phase/timing correction, biquads,
                     PEQ optimizer, FIR design, sub integration. Fully unit-testable.
  flatfield-audio    cpal device enumeration, synchronized play/record, level ramp,
                     timing reference, drift estimation.
  flatfield-cal      mic cal file parsing.
  flatfield-export   constraint profiles + serializers for every target in §8.
  flatfield-session  session model and the `.flatfield` file format (§5.5).
  flatfield-app      egui/eframe wizard UI, egui_plot graphs. Binary: `flatfield`.
  flatfield-cli      headless measure/analyze/export (scripting, CI, debugging).
```

Candidate crates (all permissively licensed, checked by `cargo-deny`): `eframe`/`egui`/`egui_plot`, `cpal`, `realfft`/`rustfft`, `rubato`, `hound`, `serde` + `toml`/`serde_json`/`serde_yaml`, `minijinja`, `argmin` or hand-rolled LM, `thiserror`/`anyhow`.

Performance: every milestone includes profiling and optimizing its hot paths with **gungraun** (deterministic, Valgrind-based instruction counts), not wall-clock benchmarks. Benchmarks live in `crates/*/benches/`, and CI fails on a large instruction-count regression against the stored baseline.

Threading: audio callbacks never allocate or lock; the UI thread never blocks on DSP (analysis runs on a worker, results posted back).

Audio routing on Linux (notes):

- **PipeWire running** (its socket exists and `pw-dump` answers): devices are PipeWire's hardware nodes only (`Audio/Sink`/`Audio/Source`, `device.api = alsa`, ALSA factory, not virtual, not `easyeffects*`/`ee_*`), labelled as before ("Built-in speakers", "UMIK-2 measurement microphone"); the technical id `pipewire:NODE=<node.name>` shows on hover only. Raw ALSA `hw:`/`front:` devices are never opened then (PipeWire holds the cards, so those opens fail "busy" at random).
- **Sound server present but unreadable** (PipeWire socket exists but `pw-dump` is missing, fails, prints nothing usable, or takes over 1.5 s and is killed; or a PulseAudio server without PipeWire): no device is listed and nothing is measured. The Devices page says "Flatfield can't check where its sound goes right now, so it won't measure. Press Try again; if it keeps happening, restart your computer's sound (or log out and in)." with Try again. This state is never treated as "no sound server".
- Each stream opens the ALSA `pipewire` PCM with `NODE=<node>` (the target travels in the PCM name, per stream, no environment race) as interleaved `f32` at the graph's own rate (`clock.rate`/`clock.allowed-rates`, else the hardware node's running format; if neither is known the run is refused, never assumed; any other request reports the real rate and fails the rate check rather than resample). Every stream carries `node.dont-move=true node.dont-reconnect=true state.restore-props=false state.restore-target=false resample.disable=true channelmix.disable=true`, set once in `PIPEWIRE_PROPS` before the first stream and never changed. Without `node.dont-move`, EasyEffects moves a new playback stream onto `easyeffects_sink` even when it targets the hardware sink (observed 2026-12-01).
- **Route guard**: after every stream opens and before anything but silence plays, `pw-dump` must show each of our streams (by process id) linked only, and directly, to its chosen hardware node, at 100 % stream volume (reset per stream if not; nothing system-wide changes). The chosen hardware node is resolved to its node id when the stream opens (node names are not unique; exactly one hardware node must carry the name), and every link's peer must be that id. Volume, mute and channel volumes must all be reported at 100 %: a stream whose `Props` are missing is never taken as 100 %. A fresh ALSA-plugin stream reports `volume 1.0, mute false, channelVolumes []`, so the guard sets each of our streams to 100 % once (`pw-cli set-param <id> Props`, one 1.0 per channel of its running format) and passes only when `pw-dump` then reports every channel at 1.0. Each refusal carries its exact cause (stream missing, unlinked, extra streams, wrong peer, target not hardware or gone, volume not 100 % or not reported, graph unreadable) as a `Details:` line under the plain message. A route through EasyEffects or any other node, or a graph that cannot be read within ~3 s, refuses the run with a plain message ("Your sound goes through EasyEffects right now, so a measurement would be wrong. Turn EasyEffects off, then press Try again."). While a run plays, a watcher thread (never the audio thread) keeps one `pw-dump --monitor` open, started before any sound so its first full read never lands while the signal plays. It sets no volume during a run. When the monitor reports a change to our streams, a link touching them, a new stream of ours, a hardware node's properties or removal, or anything it cannot classify, the watcher reads one full `pw-dump` and stops the sound at once if the route or our volume changed; it also checks once when the run starts. Other apps' nodes and links, clients (including our own `pw-dump`), devices, metadata, and the person turning the speakers' own volume do not trigger a read. A monitor that cannot start, ends, or prints something unreadable fails the run. (Measured 2026-12-01: polling a full `pw-dump` every 2 s, with a heavy listener such as `pw-mon` on the server, made the server miss deadlines. The level noise read back from the speaker sink's monitor showed 17 dropouts in 30 s, about 15 dB deep, each 0.3–0.5 s after a slow snapshot, plus 59 xruns that our own underrun counter never saw. This was the pulsing heard every ~2 s. With the monitor: no read during the run, 0 dropouts, 0 xruns, and gain flat to 0.0000 dB.) Route and volume are checked once more, in full, at the end of every run. Moved → "Another app moved Flatfield's sound ..."; volume changed → "Another app changed Flatfield's volume ..."; graph unreadable then → "Flatfield couldn't check where its sound went during the measurement ..." (never reported as moved). Every case discards the result. Every `pw-dump`/`pw-cli` call is killed after 1.5 s.
- **Monitor readiness and heartbeat**: pw-dump offers no "initial dump complete" marker. On PipeWire 1.6.9 the first list `pw-dump --monitor` prints is the whole graph (measured: 111 objects in one list, then one list per change), but the watcher does not rely on that: after the first list it starts a heartbeat client (an idle interactive `pw-cli`, which connects and changes nothing) and judges only once the monitor has printed that client (matched by its process id). The server announces objects in order, so everything that existed before has been printed by then. While the run plays, a new heartbeat client starts every 2.5 s and must appear in the monitor within 1.5 s, or the run stops at once ("route monitor ended: monitor stopped delivering"); the previous one is closed. No full graph read and no volume is involved. (A `pw-cli info 0` that exits at once was sometimes gone before the monitor read its properties under load, so its echo never came: measured 2026-12-01, a 30 s silent loop failed at ~9 s.) Measured cost, -80 dBFS pink noise read back from the speaker sink's monitor for 30 s with 10 heartbeats, under 8 busy loops at nice 10 plus other builds (load 17–23), 3 runs: gain flat to 0.0000 dB, 0.5 Hz modulation 0.0000 dB, 0 dropouts, 0 xruns.
- **Card port or profile switch**: plugging in headphones switches the built-in card's active route (Device `Route` param, e.g. `analog-output-speaker` → `analog-output-headphones`) with no node or link change. The graph records, per hardware node, its card's active profile and the route of its PCM device (`device.id`, `card.profile.device`); the route's volume is left out (the person's to turn). The monitor treats a profile or route change on a card behind a chosen node as relevant (a card volume change is not), and every recheck refuses if the route behind a chosen node differs from the run's start ("route changed during the run: card behind node N switched from … to …"), so the sound stops and the result is discarded.
- **Buffers**: our PipeWire streams use 2048-frame periods and a 24576-frame ring (512 ms at 48 kHz; was 1024 × 4, 85 ms). The period raises our `node.latency`, so the graph runs a 2048 quantum (42.7 ms) while we play (pw-top). The extra latency is cancelled by the timing-reference chirps; a sweep's capture runs one ring length longer so the tail is never cut.
- **Dropouts spoil the sweep**: during every play-and-record the watcher also runs one `stdbuf -oL pw-top -b` and counts the sound server's own xruns (ERR) on our streams and the chosen hardware nodes from the moment the run is armed; after the sweep it waits for the next count (≤ 2.5 s). A rise, an xrun reported by our own stream, or a pw-top that cannot start or ends, fails that sweep with "the sound dropped out for a moment (the computer was busy)"; the spot engine takes that sweep again (up to 5 times per target, then the error stands). Our own underrun counter never sees a server-side dropout. Measured 2026-12-01 under 8 busy loops at nice 10 plus other builds (load 17–23), pulse test, 3 runs each: before (85 ms ring) 2 of 3 runs had dropouts (6 and 3 windows of 5 ms, hardware sink +1 and our stream +3 xruns each); after, 0 of 3. One earlier run after the change, at load ~10 from other builds, still had one 35 ms dropout (hardware sink +1, our stream +2): the server's own data thread and ours run without realtime priority here (`ps`: `TS`, the server at nice 0, our test at nice 10), so a busy machine can still delay a cycle past the 42.7 ms quantum. Such a sweep is now caught and taken again rather than kept.
- The Devices page says "EasyEffects is on — Flatfield measures around it, so your effects don't change the result." only when EasyEffects (or a filter on the default route) is present and a short silent play-and-record during device listing passed the route guard.
- **No sound server** (no PipeWire socket and no PulseAudio server): raw ALSA via cpal, and only a sound card's own devices (`front:`, `hw:`, `hdmi:`); never `default`/`sysdefault` or a mixing/plugin PCM (`pulse`, `pipewire`, `jack`, `dmix`, `dsnoop`, `plug*`), which are neither listed nor opened by name. A raw device name while PipeWire runs is refused. All device operations stay one at a time.

## 10. Testing strategy

- **Synthetic loopback**: a simulated "speaker + room + mic" (known biquads, crossover and LF group delay, comb reflections, modes, noise, clock drift, latency) driven through the real pipeline. Assert recovered response, delay (± <0.1 ms), level (± 0.1 dB), timing correction, and that correction converges to target within tolerance.
- **Golden files** for every exporter, plus parse-back tests where a parser exists (e.g., CamillaDSP config validation, PipeWire config syntax).
- **Biquad math** verified against RBJ cookbook reference values at multiple sample rates.
- **Hardware smoke test**: physical loopback cable (DAC → interface) for timing/drift; real UMIK on a known speaker vs a REW measurement for cross-validation (±0.5 dB, 50 Hz–16 kHz).

## 11. Safety

- Output level ceiling enforced in software for every stimulus; ramp-up from silence; panic/stop button always visible (and Esc).
- Sweep band defaults per scenario protect small drivers and tweeters; sub sweeps band-limited.
- Exports always include a clip-safe preamp.
- Exports state their added latency, so nobody gets surprise lip-sync or monitoring delay.

## 11.5 Provenance & clean-room policy

We should be able to show where every algorithm and line of code came from. Rules:

1. **Allowed sources of ideas:** published papers, textbooks, standards, and permissively licensed (MIT/Apache-2.0/BSD/ISC/zlib/CC0/public domain) code. Algorithms are cited in `docs/dsp-rationale.md` (Farina ESS; RBJ Audio EQ Cookbook; Hatziantoniou & Mourjopoulos smoothing; FDW literature; Toole/Olive; Oppenheim & Schafer for cepstral min-phase; published work on excess-phase correction and pre-ringing; Welti/Devantier and later papers on multi-sub optimization).
2. **Never read the source of copyleft (GPL/LGPL/AGPL/MPL) or proprietary projects** for implementation ideas. That includes CamillaDSP (GPL-3), Equalizer APO (GPL-2), EasyEffects (GPL-3) and DRC-FIR (GPL).
3. **REW is proprietary freeware**, not open source. Its EULA forbids reverse engineering, decompiling and derivative works. We will not decompile it, inspect its jar, copy its UI, help text or screenshots, or use its help pages as a design source. The same applies to other proprietary tools (e.g., multi-sub optimizers, Dirac, Audyssey).
4. **Interoperability is fine and explicit.** We write config/file formats that other programs read (APO `config.txt`, CamillaDSP YAML, PipeWire conf, REW-style filter text, miniDSP biquad text, UMIK cal files). We learn these formats from each project's **public user documentation and example config files**, never from their source code. We do not link any of their code.
5. **Black-box comparison is fine.** Running REW (or any tool) normally, as its license allows, and comparing its measurement results against ours is ordinary use. It is our validation method (§8.5). We compare numbers, not implementations.
6. **Dependencies:** permissive licenses only, enforced in CI with `cargo-deny` (allowlist: MIT, Apache-2.0, BSD-2/3, ISC, Zlib, Unicode-3.0, CC0).
7. **No automated downloads** from vendor sites (calibration files are user-supplied; §4).
8. **AI-assisted code** follows the same rules: prompts never paste copyleft/proprietary source, and generated code is reviewed like any other contribution.
9. **Project license: MIT.**

## 12. Milestones (in scenario priority order)

1. **M0 — DSP core**: sweep, deconvolution, IR, FDW, smoothing, synthetic-loopback test harness. CLI only.
2. **M1 — Real measurement**: cpal I/O (Linux first), UMIK cal, level step, timing reference, drift handling, single-channel measure → plot in egui.
3. **M2 — Laptop MVP**: full wizard for the Laptop scenario (stereo L/R), multi-position spatial averaging, PEQ optimizer with all §7.2 rules, channel modes, MVP exports (PipeWire, EasyEffects, APO, CamillaDSP, generic PEQ, GraphicEQ), instruction sheets, verify step. **Ships when the §8.5 bars it touches are met.**
4. **M3 — Desktop + FIR**: Desktop scenario, minimum-phase FIR, FIR WAV/convolver exports, hybrid PEQ+FIR.
5. **M4 — Gaming / audio workstation + timing correction**: latency budgets, excess-phase correction (§7.4.1), pre-ringing control, DAW IR export, latency reporting.
6. **M5 — Stereo room**: room scenario and target, Room report (ETC, reflection guesses, SBIR, modal decay).
7. **M6 — Home theater**: multichannel, delay/level alignment, full subwoofer integration and multi-sub (§7.7), AVR manual-entry sheets, HTP-1.
8. **M7 — Platforms & hardware**: Windows and macOS polish (macOS exports: CamillaDSP + virtual device, third-party EQ apps), hardware DSP exports (miniDSP, SigmaDSP, short-FIR), packaging (AppImage/Flatpak/AUR, .msi, .dmg).
9. **M8 — Car / van + knob characterization**: car and van scenarios and targets, characterize-the-controls flow, shared device-profile library.

## 13. Decisions log

| # | Question | Decision |
|---|---|---|
| 1 | Platform priority | **Linux first**, then Windows, then macOS. Cross-platform code from day one. |
| 2 | macOS export path | **Both**: CamillaDSP + virtual audio device, and third-party Mac EQ apps via their documented import formats. |
| 3 | Apply or export | **Export only.** The app never installs or loads configs; it writes files + instructions, then verifies. |
| 4 | Subwoofers | **Full sub integration** (sub-to-mains alignment, multi-sub), delivered in the Home theater milestone. |
| 5 | Scenario priority | Laptop (MVP) → Desktop → Desktop gaming/audio workstation → Stereo room → Home theater → Car/van. |
| 6 | Mixed-phase / timing correction | **Yes, with latency budgets** (0 ms / Medium / Max). Speaker's own position-stable timing only, never reflections; pre-ringing capped. Built right after the MVP (M4). |
| 7 | Calibration file | **User supplies it**; app links to miniDSP's cal page. No automated download. |
| 8 | Boost cap | **6 dB nearfield / 3 dB rooms**, adjustable; superseded 2026-12-04 by per-band limits measured in the Measure loop (12 dB ceiling), turned down in Review. |
| 9 | License | **MIT.** |
| 10 | Name | **Flatfield** (2026-12-01). Binary `flatfield`, crates `flatfield-*`, session files `.flatfield`, repos `swaits/flatfield`. |
| 11 | Setting the level | **Guided manual volume** (2026-12-01): the person turns their own volume control while the app guides by live per-band readings; the app never changes system volume. Level is judged per frequency band (loudest band capped, quietest in-range band must clear the noise). |
| 12 | Positions, repeats, optimizer goal | **Perfection over the listening region** (2026-12-01): laptop/desktop measure a grid around each ear; rooms several positions; home theater every seat; car each chosen seat. 3 sweeps per channel per position by default, combined by the per-frequency median (amended 2026-12-01). The optimizer minimizes error across all positions jointly (no pre-averaging), multi-start; each output type is re-optimized under its own exact constraints starting from the ideal, never just sampled from it. |
| 13 | Sweep sequence | **Automatic per position** (2026-12-01): each channel in turn, then all channels together; start-delay countdown (default 10 s for rooms/HT/car, 3 s nearfield, amended 2026-12-01). |
| 14 | Empirical refinement | **Yes** (2026-12-01): play sweeps pre-filtered through the exact exported correction, measure, re-optimize; stop at <0.1 dB gain or 3 passes. No installation needed. Folded into Measure (owner, 2026-12-03): from round 2 every sweep plays through the correction solved so far; Refine is no longer a separate step. Optimizes toward the house curve (owner, 2026-12-04): each round pushes every band still short of the curve toward its measured limit (docs/dsp-rationale.md, "Measure loop: pushing toward the curve"), shows its measured error vs the curve, and the spot stops when bands are steady and none can come more than 0.5 dB closer (8 rounds at most). |

### Next up: house curves (owner, 2026-12-02; scheduled after the current laptop round)
- **What.** Offer several target (house) curves instead of one: Flat, Harman in-room loudspeaker, the Laptop curve below, and a handful of other popular ones (for example the B&K 1974 house curve and a plain −1 dB/octave tilt). Each curve is built from its published description (papers, public docs), never from another tool's data files (§11.5).
- **Delivery: export all** (owner leans this way). Solve once per curve, in the background, and write every curve into the one export folder, each preset named by its curve. The README says what each one sounds like and which one to start with.
- **Default by scenario** (owner: "Default by room type. Pick what makes sense"): Laptop and Desktop use the Laptop curve. Stereo room and Home theater use Harman in-room. Car uses the Car curve. Flat is always included.
- **Laptop curve** (owner, 2026-12-04: "I really wanted the 'Laptop' curve to be a modified Harman curve. Just take Harman, and make it more suitable for laptops."). It is Harman in-room, exactly, from 250 Hz up. Below that, Harman's bass rise is halved (+3.25 dB at 20–50 Hz, +3.1 at 63 Hz, +2 at 100 Hz), joining Harman's own points from 200 Hz up. A laptop at arm's length gets no room gain and can't play deep bass, so Harman's full bass rise only wastes headroom. Below the speaker's usable low end the curve stays as defined, but the solver does not correct there (no boost below the low end), so it never asks for bass the speaker can't make. Most laptops can't play 100 Hz, and many can't reach 250 Hz. The low end is found from the measurement (where the in-room response falls below the mid-band level by more than the boost cap), not from a fixed number. Any bass lift is limited to the range the speaker can already play, and stays inside the §7.2 boost cap.
- **Distortion guard.** The sweeps already measure harmonic distortion: an exponential sweep separates the harmonics in time (Farina's method). Where distortion at the measured level rises above a set limit, no boost is allowed. This lowers the risk of distortion. It cannot guarantee none: playback louder than the measurement level can still distort. The README says so.
- **Review.** A row of curve buttons, with the scenario's default selected. Picking a curve shows that curve's target and its predicted result on the same graphs. All curves are solved in the background, so switching is instant.
- **Measure plays through the curve selected at the time.** What the sweeps through the correction learn is where the real speaker and room differ from the prediction. That belongs to the speaker, not to the curve, so it carries over to every curve's solve. No need to measure again per curve.
- **To settle when building.** How curves combine with the existing bass-level and tilt knobs (§7.1).

### Later scenario: headphones (owner, 2026-12-02; not scheduled)
- With a head-and-torso or ear-simulator rig that has a calibrated microphone in each ear, the same pipeline calibrates headphones. Reseating the headphones plays the part of the measurement spots. The median of several reseats handles fit variation, and the Harman over-ear and in-ear targets apply.
- Needs: per-ear calibration files for the rig, a reseat prompt in place of the spot diagram, a target set for headphones, and leak checks (a poor seal shows as missing bass across reseats).

### Ideas to critique later (not scheduled)
- **Hear the difference (owner, 2026-12-02).** After Measure, let the person play short audio samples (several kinds of music, spoken voice, whatever shows it best) and switch between without and with the correction, to really hear what it does. Questions to settle before building: sample licensing (we must own or freely license every clip); A/B at matched loudness (the corrected version is quieter by the preamp, and louder always sounds "better", so level-match or the comparison misleads); instant switching without a gap; which correction is played (the refined one for the chosen output); routing exactly as Measure (straight to the hardware, around EasyEffects); and where it lives (Review, or after Refine).

### Still open
- Nothing blocking. Trademark search for "Flatfield" in audio/software classes before any commercial use.
