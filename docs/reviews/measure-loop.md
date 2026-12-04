# Review: the measure loop (commit 07a9587)

Method: code reading only. No cargo, no tests, no app run (build slots were full).
Every "actual" below is derived from the code; none was observed running.
Line numbers are at 07a9587.

**Verdict: not accepted.** Six blocking defects.

## Acceptance walk

| # | Owner's design | Result | Where |
|---|----------------|--------|-------|
| 1 | Rounds cycle Left, Right, Both | PASS | `measure_loop.rs:325-385`: round 1 through `measure_spot` with `together` (334); later rounds Left, Right, then `play_together` (370-385). Asserted by `tests/measure_loop.rs` `rounds_cycle_left_right_both_and_quiet_spot_stops_at_two`. |
| 2 | From round 2 each sweep plays through the correction so far | PASS | Solve after each round `measure_loop.rs:564-619`, applied at 328-336 and 370-385. Both plays only the shared part (`together_filter`, 154), as SPEC §4 step 5 says. |
| 3 | Stop when each band's median is stable within 0.5 dB, 2 to 6 rounds | **FAIL** (B1) | The rule is sound (`stopping.rs:96-104`, `measure_loop.rs:510-523`; "stable" = standard error of the median <= 0.5 dB, as in SPEC; no off-by-one in 2..6). The take verdicts feeding it are wrong for corrected sweeps. |
| 4 | Refine gone; played correction stored; reopen reproduces; old sessions open | **FAIL** (B4) | Refine step removed: PASS. `played_through` saved and loaded symmetrically (`model.rs:562-575`, `spots.rs:490-497`), applied once live (`measure_loop.rs:360,384`) and once on reopen, clip scale handled correctly on both paths: PASS. Old sessions (`None`): PASS by reading; a test exists. Reproduction after re-measure or Stop: FAIL. |
| 5 | Measure screen: charts fit, real status, honest legend, stable height | **FAIL** (B5, B6; N1) | Legend lists only drawn lines (`measure_loop.rs:820`): PASS. Status card fixed height (`app.rs:3132`), charts take the rest (`app.rs:3263`): PASS by reading. Fit at 1280x720 and 1920x1080: estimated from layout constants as fitting (about 215 px chart height at 720), **not verified**; the only test at those sizes is an ignored screenshot writer with no assertion. Spot, round, speaker, sweep %, mic level: present. Time left: wrong from round 2 (N1). |
| 6 | Spoiled sweep retaken, not fatal; Stop within 100 ms | **FAIL** (B2, B3) | |

## Blocking defects

### B1. Quiet, good corrected sweeps are marked "spoiled by a noise"
`crates/flatfield-dsp/src/repeats.rs:164-189`, fed from `crates/flatfield-app/src/measure_loop.rs:355-406` (and the same on reopen, `spots.rs:490-503`).

`combine` scores noise relative to the IR peak and rejects a take more than 6 dB above its partners. A take played through the correction is quieter by preamp + trim (+ clip scale), and the room's noise is not. `remove` restores the signal level and so raises that noise by the same amount. The raw samples from rounds 2+ therefore score about `-(correction response)` dB worse than the plain round-1 take.

Failing input: steady room noise that dominates the silent parts of the IR, no noise events, and the right-channel gain recorded for the owner's laptop in `docs/findings/2026-12-03-volume-cut.md` (preamp -5.67 dB, trim -3.75 dB, total -9.4 dB). Noise scores: round 1 `N`, later rounds about `N+9`.
- Round 2: take 2 is 9 dB above take 1, so it is Spoiled.
- Round 3: takes 2 and 3 are compared with the lower median of the others (`N`), so both are Spoiled. One take is kept.
- Round 4: the lower median becomes `N+9`, and all flip to Kept.

Expected: all takes kept, spot can stop at 2. Actual: no stop before round 4; the screen claims a noise spoiled rounds 2 and 3; until round 4 the estimate and the solve ignore every corrected sweep.

The tests miss it: the quiet fake is noiseless (its score does not depend on level), and the noisy test only asserts 3..=6 rounds, which this defect also satisfies.
Fix direction: remove the played level from the noise comparison (score the capture as recorded, offset by the played gain), identically live and on reopen. Test with stationary noise and a correction below -6 dB: stops at 2, no spoiled dots.

### B2. A noise on a timing chirp kills the whole spot
`crates/flatfield-app/src/measure_loop.rs:330-331,354` (`repeats = 1`, `max_retakes = 0`, `?`), `measure_loop.rs:271-276,378` (`play_together`), `crates/flatfield-audio/src/spot.rs:483-493`, `measure.rs:610`.

The earlier "a noise spoils only that sweep" fix searches near a neighbouring sweep of the same batch. The loop now sends one sweep per batch, so there is never a neighbour.

Failing input: a door slam in the Right speaker's start-chirp window in round 4, louder than the chirp. `analyze_batch` returns `RefNotFound` (or `CaptureTooShort`), `measure_spot` returns it (`spot.rs:493`; only a first `CaptureTooShort` with a fitted tail is retried), `run_spot` returns `Err`.
Expected: that sweep is taken again. Actual: error banner, spot not measured, three good rounds discarded; "Try again" starts from round 1 (and leaves stale takes, B4). The Both sweep from round 2 has no retry for any timing error at all.

### B3. Stop does nothing while the correction is being solved
`crates/flatfield-app/src/measure_loop.rs:560-586`, `crates/flatfield-app/src/app.rs:1897-1908`.

Stop is checked before the solve, then the loop thread blocks in `.join()`. The UI ends early only during the countdown.

Failing input: press "Stop sound" (or Esc) while the status reads "Solving the correction: 2 speakers across 1 spot…". Expected: halted within 100 ms. Actual: the app stays "Measuring…" until the solve ends (3-5 s on the owner's netbook, per the project rule). The combining stage (388-505) and sweep analysis have no check either. `stop_halts_within_100_ms` (`tests/measure_flow.rs:489`) covers only countdown and mid-sweep.

### B4. Reopening does not reproduce the result: old takes survive
`crates/flatfield-app/src/app.rs:1721-1767` (take number = round), `crates/flatfield-session/src/archive.rs:928` (replace by file name only), `crates/flatfield-app/src/spots.rs:431-503` (combines every take of the spot). Nothing removes a spot's earlier captures when it is measured again.

Failing inputs:
- Spot 1 takes 5 rounds. "Measure this spot again" is steady after 2. Save, reopen. Expected: the median of the 2 new rounds. Actual: new takes 1-2 are mixed with old takes 3-5 (possibly from a badly held mic, the reason for redoing it).
- An older session with 3 plain takes per speaker, re-measured and steady after 2: old take 3 stays in.
- Stop in round 2 of a re-measure: the app keeps the old measurement, the file holds a mix, reopen shows the mix.
- Stop (or B2) during a first measurement: the app shows the spot unmeasured; after reopen it shows as measured from the partial rounds.

Expected fix: a new run of a spot replaces that spot's captures as a whole, and only a finished run counts (without losing the previous one on Stop).

### B5. Notes say "speaker speaker"
`crates/flatfield-app/src/measure_loop.rs:413-418` and `475-478` format `"{} speaker, …"` with `speaker_name(label)`, which already ends in "speaker" (`spots.rs:197-201`).

Failing input: any spoiled round or mismatch on Left. Expected: "Left speaker, round 2: …". Actual: "Left speaker speaker, round 2: …"; for Both, "All speakers together speaker, around …". Combined with B1, this appears on ordinary runs.

### B6. A measured spot in a reopened session shows empty charts
`crates/flatfield-app/src/app.rs:953` (`loop_views.clear()`), `app.rs:3123-3127` (default view), `measure_loop.rs` `draw_chart` (`steady == None`).

Failing input: open any saved session, click Measure. Expected: the spot's curves. Actual: heading says measured, every chart says "Waiting for the first sweep", no legend. Also applies to every old session.

## Non-blocking notes

- N1. Time left omits the Both sweep from round 2: `measure_spot` plans only Left and Right (`measure_loop.rs:334`), so "about N s left in this round" is about one sweep short, and `play_together` sends `total_remaining_s: 0.0` (`measure_loop.rs:267-268`). Part of design item 5; fix with the blockers.
- N2. The target line pairs the new estimate with the previous solve's deviation (`measure_loop.rs:525-528`, `set_targets` 624-652): drawn target = true target + (new estimate - previous estimate). At the final round no later solve corrects it. Store the target itself from the solve.
- N3. The mismatch note is computed from the latest take even if that take is spoiled (`measure_loop.rs:453-486`), so a noise can be reported as the speaker distorting or rattling.
- N4. The Both chart never gets a target (`set_targets` zips with the per-speaker regions only).
- N5. Round 1 has one take, so a noise inside its sweep cannot be detected until round 2; the first correction, which round 2 plays, is built on it.
- N6. A dropout in the Both sweep is retried silently (`measure_loop.rs:278-282`); that sweep also uses the full latency search tail instead of the fitted one, adding wait every round.
- N7. A panic in the solve is reported as "Measurement stopped." (`measure_loop.rs:586`).
- N8. The spoiled note says "another round is measured" even on round 6, when none follows.
- N9. Wording: the screen card says "Both" (`app.rs:3096`) while charts and status say "All speakers together". The mismatch note ("does not behave linearly there…") is long jargon cut to one line, readable only on hover. "dBFS" and "correction: N filters" mean little to a regular person.
- N10. While analysing, the status line reads "timing chirp" (sweep with no frequency).
- N11. `CURRENT_SCHEMA_VERSION` stays 1: an older build would open a new session, ignore `played_through` and give wrong curves without saying so.
- N12. Below 1100 px wide the three stacked charts have a 450 px minimum (`app.rs:3267`) and scroll, against SPEC's "always fitting the window".

No divide-by-zero or NaN path found for silent captures: they end as a missing timing reference (an error, see B2), and `noise_db` guards a zero peak.
