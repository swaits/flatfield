# Ears first: spot weights for the laptop solve (session 2026-12-02 20-52 Laptop)

The owner, 2026-12-02: "I would want to prioritize the correction at the standard listener
positions before correcting for the unlikely ones. For a laptop that is at the left and
right ear positions and that's it really."

The laptop measures 8 spots: at each ear, and 10 cm forward, 10 cm back and 10 cm out to the
side of it. Until now every spot counted the same in the correction solve, so each ear spot
held only a quarter of its ear's weight. The six nearby spots stand in for small head
movement, not for other listeners.

**Decision: each nearby spot now weighs 0.25 against 1 at the ear** (`NEAR_WEIGHT` in
`crates/flatfield-app/src/spots.rs`). Each ear spot now outweighs its three nearby spots
together (57% of its ear's weight). On this session that gave the best result measured at the
ears, and every spot still improved.

## How it was measured

- The optimizer input was rebuilt from a copy of the saved session exactly as Review builds it
  (`spots::tests::dump_session_for_analysis`, `#[ignore]`). Each weighting was solved with
  the app's defaults (Nearfield target, correct up to 10 kHz, 6 dB boost cap, Linked mode,
  PipeWire limits) and the realized filters were scored. The study is
  `optimize::tests::session_analysis::session_spot_weights` (`#[ignore]`).
- **Score:** the RMS error from the target, per spot and per speaker (16 spot/speaker
  pairs), from the speaker's bass limit to 10 kHz, with no frequency weighting. Every
  correction is scored against all 8 spots weighted equally, so all rows use the same
  yardstick. Each spot's own average level error is removed before scoring ("level-free"):
  a broadband level is set by the volume knob, not by the correction. Without that removal
  the scores are 0.05–0.25 dB higher and lead to the same choice.
- **Noise:** the optimizer can settle on a different fit when its input moves even
  slightly. So each case was solved four times: on the session, and on three copies with
  every value moved by up to ±0.02 dB, far less than a mic placement repeats to. The tables
  give the mean of the four solves, with the range in brackets. The ranges show the
  optimizer's own noise: about ±0.1 dB at the ears, ±0.15 dB over all spots, and up to ±0.5 dB
  at the worst spot. (This noise also explains why the earlier laptop findings showed 6.14 dB
  for 8 equal spots, where today's run gives 6.17, range 6.03–6.34.)
- **"Close"** to the best ear result: within 0.1 dB at the ears, the noise above.
  **"Clearly worse"** for a nearby spot: its error more than 0.5 dB above its uncorrected
  error.

## The weighting

Uncorrected: ears 7.95 dB, all 8 spots 8.15 dB, worst spot 11.06 dB.

| nearby weight (ear spot's share) | at the ears        | all 8 spots        | worst spot         | spot that improved least |
|----------------------------------|-------------------:|-------------------:|-------------------:|-------------------------:|
| 1.0 (25%, before)                | 6.22 (6.18–6.28)   | **6.17** (6.03–6.34) | 8.51 (8.21–8.74) | −0.44 dB                 |
| 0.5 (40%)                        | 6.08 (5.99–6.16)   | **6.11** (6.03–6.17) | **8.18** (7.94–8.49) | −0.53 dB             |
| **0.25 (57%), chosen**           | **6.02** (5.97–6.06) | 6.31 (6.18–6.37) | 8.54 (8.10–9.04)   | −0.77 dB                 |
| 0.1 (77%)                        | **5.99** (5.93–6.04) | 6.33 (6.25–6.45) | 8.57 (8.34–8.98)   | −0.82 dB                 |
| 0.05 (87%)                       | 6.08 (5.95–6.39)   | 6.54 (6.37–6.91)   | 8.87 (8.66–9.38)   | −0.72 dB                 |
| 0 (ears only)                    | 6.16 (6.05–6.42)   | 6.63 (6.50–6.97)   | 9.22 (8.85–10.14)  | −0.70 dB                 |

"Spot that improved least" is the smallest improvement of any of the 16 spot/speaker pairs
(negative = better than uncorrected). Every weighting improved every spot, so none was
"clearly worse" anywhere.

What the data say:

1. **Solving at the ears alone is not best for the ears.** It scores 6.16 dB at the ears.
   Weights 0.1–0.25 give 5.99–6.02 dB at those same ears. One measurement per ear holds
   dips and peaks that move 10 cm away. A correction aimed at them is partly wrong even at
   the ear: the mic never sits exactly where the ear will be, and the optimizer minimizes its
   own frequency-weighted error, not the plain one scored here. A small weight on the
   nearby spots steers it to what all spots share.
2. **Ears best: 0.1 to 0.25.** Both are within 0.03 dB of each other, inside the noise.
   At 0.05 and below every column gets worse, by up to 0.7 dB at the worst spot. At 0.5 and
   above the ears lose about 0.1 dB or more, and the other spots gain (all 8: 6.11 at 0.5).
3. **Chosen: 0.25.** It has the best ear score measured (within noise), and the ear spot
   still outweighs its three nearby spots together. It also sits further from the
   steep side (0.05) than 0.1 does, which matters for a laptop that is not this one. The cost
   against the old equal weights: about 0.15 dB more error averaged over all 8 spots (6.31
   vs 6.17), and no change at the worst spot (within the noise). Against the ears-only
   optimum (6.16): 0.14 dB better at the ears.

## How many spots, under the chosen weights

The same scoring, with the correction solved from a subset of spots (at-ear spots weight 1,
nearby spots 0.25):

| solved from                               | at the ears        | all 8 spots        | worst spot         | measuring time |
|-------------------------------------------|-------------------:|-------------------:|-------------------:|---------------:|
| no correction                             | 7.95               | 8.15               | 11.06              |                |
| 2 spots: both ears                        | 6.16 (6.05–6.42)   | 6.63 (6.50–6.97)   | 9.22 (8.85–10.14)  | 25%            |
| 4 spots: + 10 cm forward                  | 6.03 (5.94–6.19)   | 6.46 (6.37–6.63)   | 8.98 (8.73–9.46)   | 50%            |
| 6 spots: + 10 cm back                     | 6.00 (5.92–6.11)   | 6.30 (6.20–6.44)   | 8.55 (8.35–8.90)   | 75%            |
| 8 spots: + 10 cm out to the side          | 6.02 (5.97–6.06)   | 6.31 (6.18–6.37)   | 8.54 (8.10–9.04)   | 100%           |

**Recommendation: 4 spots for the laptop default** (at each ear and 10 cm forward of it).
At the ears it matches 8 spots (6.03 vs 6.02 dB) in half the measuring time.

What is lost, compared with 8 spots: about 0.15 dB of error averaged around the head (6.46 vs
6.31) and about 0.4 dB at the worst spot (8.98 vs 8.54). Both are at the edge of the
optimizer's own noise. The worst spot is the right speaker heard 10 cm out to the side of the
left ear: a head shifted sideways, which the 4-spot set does not measure.

If the owner wants every head position covered as well as 8 spots cover it, 6 spots (adding
10 cm back) matches 8 spots in every column, with a quarter less measuring time. 2 spots (ears
only) is not recommended: 0.14 dB worse at the ears themselves, 0.3 dB worse around the head
and 0.7 dB worse at the worst spot. Only one ordering of spots was tried (forward before back
before out), so "4 spots" means "at the ear + forward" as measured here.

The spot count in the code is unchanged (still 8); this is a recommendation.

## The change

- `spots.rs`: each `Spot` has a `weight` (1 at the ear, `NEAR_WEIGHT` = 0.25 at 10 cm).
  `spot_weight`/`measured_weights` give the weights of the measured spots, with missing
  spots left out.
- The solve uses them: Review's `build_channel_measurements` (`review.rs`), Refine's
  re-solve input (`app.rs`, after `channel_curves`), and the session manifest's spot weight
  (`app.rs`). All three were `1.0` before.
- Test `spots::tests::ear_spots_dominate_the_solve`. It checks that each ear spot holds over
  half of its ear's weight, and that Review's solve input carries every measured spot's
  weight, with a missing spot left out. It failed on the old weights ("Left ear spot holds 25%
  of its ear's weight") and passes on the new.
