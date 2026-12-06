# Measure screen UX: facts from the owner's 2026-12-05 session

Session: `2026-12-06 06-28 Laptop.flatfield` (3 spots: left ear, right ear, middle; 6/4/6
rounds; close-mic sweeps of both speakers; UMIK-2 cal). Export:
`~/Documents/Flatfield/2026-12-05 Xplus Netbook/` (written 12-05 23:54). Both read only; all
numbers come from reopening the session through the app's own path (`open_session` → Review's
solve) in throwaway tests that were not committed, on main at `85f8d31`.

## Summary

1. **Review looks flat because of a bug, not because the speaker is flat.** At points too
   quiet to measure (here 20–60 Hz), Review's spot average computes `NaN.max(1e-24)`, which
   gives `1e-24` and so **−240 dB** instead of a gap (`review.rs` `build_speaker_plot`,
   `avg_db`). The chart then fits its y-axis to **−20 … −230 dB**. That squeezes the whole
   corrected range (450 Hz–10 kHz, about 15 dB of detail) into the top ~6 % of the plot. The
   "too quiet" hatching is also missing (`quiet` is empty because the curve has no NaN).
   Screenshot: `now-review-1280.png`. Fix: in `avg_db`, return `NaN` where `quiet_at(i)`. That
   is one line, plus a test with a quiet bass point that checks the y range. The same
   −240 dB flows into `predicted_curve`. It came in with `602de4c` (12-05, "Too quiet to
   measure").
2. **The 4 kHz dip on Measure was actually a 2.3–3.2 kHz desk/head reflection null, and only
   Measure draws it.** Measure draws an in-room reading. Review and the export use the
   room-free one. Numbers are in B.
3. **The export matches Review exactly:** every full-precision file is within 0.008 dB of it.
   This time "with volume back" adds no volume back (0.0 dB makeup) and no high-pass.
4. **Verify is a step that can't be entered.** It came from the first SPEC and the owner never
   asked for it in his own words. Recommendation: remove it from the rail.
5. **The close-mic step still shows the ear-spot diagram.** That diagram shows the mic at the
   middle of the head while the text says to hold it 2 cm from the speaker.
6. **Four different "how far from target" numbers** appear across Measure, Review, the
   summary and the session list, all for the same session.

## A. Export read-back

Every preset file in his folder was read back with `read_back_response_db` and compared with
this build's Review correction for the same curve. The 5 curves were Laptop, Flat, Harman
room, B&K and Gentle tilt.

| Format | Max deviation from Review (worst curve) | File peak |
|---|---|---|
| PipeWire, EasyEffects, Equalizer APO, CamillaDSP, Generic PEQ | **0.008 dB** (Flat, Right ~590 Hz); Laptop 0.005 dB | −0.50 dB (B&K −0.51) |
| Convolver (WAV) | 0.008 dB | −0.50 dB |
| GraphicEQ (fixed bands, by design) | 0.618 dB (Gentle tilt, Left 4995 Hz); Laptop 0.608 dB | −0.52 … −0.59 dB |

- **Spread across the 3 spots** (unweighted RMS from the Laptop curve over the corrected
  range, ordered left ear / right ear / middle):
  - Left: 6.13 / 5.29 / 5.96 before → **4.48 / 3.78 / 4.43 after**, a spread of 0.70 dB.
  - Right: 4.44 / 5.40 / 5.06 → **3.00 / 3.64 / 3.41**, a spread of 0.64 dB.
  - Every spot improves by 1.4–1.8 dB. Flat is the weakest curve (L 4.65–5.42 after) and
    Laptop/Harman the best.
- **Laptop and Harman room solve identically here.** The filters and errors match because
  the two curves differ only below this speaker's 451/471 Hz low end, which is never
  corrected.
- **"With volume back" presets (all 5 curves):** `high_pass_hz: None` and `makeup_db: 0.0`.
  The high-pass is left out because no band at or below the low end was proven to distort or
  stop rising within the 0.76 dB the preset could give back (`high_pass_low_end`). The
  makeup is 0.0 because the preamp is only −0.76 dB and the limiter rule allows no
  makeup. So the preset he likes sounds the same as the exact preset, with a limiter that
  never acts. The name promises more than this export delivers.
- **Max boost: +0.25 dB.** The correction is effectively cut-only:
  - The cuts reach −14.3 dB at 5.1 kHz.
  - Preamp −0.76 dB; Right trim −0.72 dB.
  - Review: "0.8 dB quieter".

## B. The "4 kHz" dip

All values are dB relative to the curve's own 500–2000 Hz mean. The target is −1.0 to
−1.7 dB in this range.

**Left speaker**

| View | 2.5k | 2.85k | 3.15k | 4k | 4.5k | 5k |
|---|---|---|---|---|---|---|
| Measure "Estimate so far", spot 1 (in-room, what the loop drew) | **−18.0** | −7.6 | −2.3 | 4.9 | 8.8 | 9.7 |
| Measure "Estimate", spot 2 | −7.6 | −11.1 | **−12.6** | 1.8 | 7.9 | 8.9 |
| Measure "Estimate", spot 3 | **−16.6** | −10.4 | −3.7 | 4.3 | 8.6 | 9.5 |
| Same recordings, room-free (what Review and the solve use), spot 1 / 2 / 3 at 2.5k | −5.2 / −3.9 / −6.2 | | | | | |
| Review "Before" (room-free spot average) | −4.9 | −6.3 | −6.5 | 4.0 | 9.2 | 12.2 |
| Review "After" | −4.2 | −5.6 | −5.8 | −1.1 | 0.3 | −1.4 |
| Correction filters | +0.7 | +0.7 | +0.6 | −5.0 | −8.9 | −13.6 |

Deepest in-room point vs target, 2–6 kHz, compared with the room-free reading at the same
frequency:

| Speaker | Spot 1 | Spot 2 | Spot 3 |
|---|---|---|---|
| Left in-room | −17.0 dB at 2471 Hz | −11.5 dB at 3112 Hz | −23.5 dB at 2333 Hz |
| Left room-free | −3.3 | −3.1 | −5.8 |
| Right in-room | −13.1 dB at 3203 Hz | −8.8 dB at 2896 Hz | −15.8 dB at 2938 Hz |
| Right room-free | −4.3 | −4.4 | −4.2 |

- **Root cause.** `measure_loop.rs` `run_spot` draws every line as
  `MeasuredCurve::from_ir` (in-room, 6-cycle FDW). At 2.5 kHz that window is 2.4 ms long,
  long enough to take in the desk and head reflections that make a comb null. After a spot
  finishes, `app.rs` swaps that spot's curves for `for_setup` (room-free, gated, with the
  close-mic bass joined), which is what Review, the solve and the export use. Measure and
  Review are therefore drawn from different data.
  - The null moves with the spot, from 2.3 to 3.2 kHz, so it can't be a speaker property.
  - It "got a little better" across rounds because each round's median settled. The
    "Estimate" line is the speaker with the correction divided out, so the correction never
    moves it, by design.
- **Which view is right.** Room-free (Review's data) is the honest view of what a laptop
  user hears wherever the laptop sits. The −13 to −23 dB nulls belong to this desk.
- **What remains real.** Room-free, there is still a broad shortfall of about 4–7 dB from
  2.5 to 3.2 kHz. The correction does not fill it: Review lists it as
  "2.5 kHz–3.2 kHz: 3.7 dB short — gets no louder above +1.0 dB".
- **What the correction does fix.** It cuts the +9 to +13 dB peak at 4.5–5 kHz to within
  ~1.5 dB of target. This is the region the owner's "4 kHz" most likely mixed up with the dip.
- **Second effect (not verified).** While a spot is being measured, the loop also *solves*
  and learns boost limits from the in-room curve of that spot. Earlier spots use room-free
  curves. The "+1.0 dB, gets no louder" limit at 2.5–3.2 kHz was learned on in-room data
  sitting in a −13 to −23 dB null, where the signal is near the room noise. That limit may be
  an artefact of the null. I did not measure whether that region responds to a boost
  room-free.
- **Fix to propose.** For a laptop, the loop should use `for_setup` curves for its charts,
  its numbers, its solve and its boost tests, the same data Review uses.

## C. What the Measure screen shows today

Screenshot (fake audio, same layout): `now-close-mic-step-1280.png`. "Needed" means it is
needed to answer "is it getting closer to the target?".

| Element | Meaning | Needed? |
|---|---|---|
| Key row: "Latest sweep" (thin grey) | Last round's raw sweep, correction divided out | No |
| "Estimate so far" (grey) | Median of all rounds, correction divided out: the speaker **without** correction | No (it never moves toward the target, which is why it confuses) |
| "Target" (dashed) | House curve, level-matched to this spot | **Yes** |
| "Predicted with correction" (amber) | Estimate × the correction the next round plays | Partly (shows the plan, not the result) |
| "Measured with correction" (blue) | Last round re-recorded through the correction | **Yes**: the only line that is the actual result. It disappears after each solve, until the next round |
| "Band steady" cells / readiness strip under each chart | Each 1/3-octave band's round-to-round agreement ≤ STEADY_DB | No (it's the stop rule) |
| Title note "3.6 → 2.3 dB off" | Per-round weighted RMS from target, in-room, measured | **Yes** (but it must be the same number Review shows) |
| Hatched "can't lift" region, shaded "broad only" region | Below the low end / above "Correct up to" | Useful, but unlabelled on the mini chart |
| Absolute dB y-axis (−12 … −33) | Mic level, not distance from target | No |
| Three charts: Left, Right, "All speakers together" | Together plays only the shared correction (none for this laptop), so it shows only an estimate | Together: No |
| Status line "2 rounds done · 16 of 16 bands steady · correction: 62 adjustments" | Loop internals | Rounds: yes; the rest: no |
| Note "As close to the curve as these speakers go: no band can come more than 0.5 dB closer." | Why the loop stopped | **Yes** |
| Mic meter, sweep progress | Live status (owner asked 12-01) | Yes |
| Spot diagram | Where to hold the mic | Yes for spots, wrong for close-mic (E) |

The four "distance from target" numbers for this one session:

| Where | Number | What it is |
|---|---|---|
| Measure titles | in-room, weighted, mid-level matched (`off_curve`) | per round |
| Session list `error_db` | **4.6 dB** | last spot, RMS over speakers |
| Review chart headers | **5.6 → 3.9** (L), **4.8 → 2.9** (R) | room-free spot average, unweighted |
| Review summary | **"Within ±3.0 dB … (was ±5.2 dB)"** | a different statistic again |

Every confusing element named, with its fix (the reach; 11 named):

1. Review y-axis at −230 dB. Fix: the NaN → −240 bug (Summary 1).
2. Measure draws in-room, Review draws room-free. Fix: one data source.
3. "Estimate" never approaches the target. Fix: drop it from Measure, or label it "speaker
   alone".
4. The result line ("Measured with correction") blinks out after each solve. Fix: keep the
   latest measured result drawn until it is replaced.
5. Five lines plus a key. Fix: two lines (option A).
6. Absolute dB axis. Fix: dB relative to the target, or no axis at all (option B).
7. Readiness strip. Fix: drop it; say "Round n · still improving / done" in words.
8. "All speakers together" chart. Fix: drop it for laptops.
9. "62 adjustments", "16 of 16 bands steady". Fix: drop them.
10. Four different error numbers. Fix: one definition, shown on Measure, Review and the
    session list.
11. The close-mic step shows the ear diagram (E), and the rail shows Verify (D).

## D. Verify

- **What it does.** Nothing. `NOT_BUILT = ["Verify"]` (`app.rs:124`) lists it greyed in the
  rail with "Not built yet". It can never be entered. Export's status bar says "Verify isn't
  built yet."
- **Where it came from.** The first SPEC (`ef69473`, 2026-12-01, "Initial commit: spec, brand,
  UI brief and mockups"): SPEC step 8 "re-measure 1–3 positions with correction active …
  catches installation mistakes", the M2 ship list and the §8.5 acceptance row.
- **His own words.** No quote from the owner asks for it. The only mention in the rules
  (`.sisi/rules.md`, 2026-12-02) is an agent's reading attached to his Export/Refine quotes:
  "Verify is only the after-install check". His quotes there are about putting every format in
  one folder and doing refine before export.
- **Does the job still exist?** The Measure loop now plays sweeps through the exact correction
  before export. What Verify would add is only "is the installed preset actually active and
  on the right device".
- **Recommendation: remove it from the rail and the Export status text now.** A step that can
  never be entered breaks his rule "Nothing about ANY of this app should be confusing".
  - Keep the idea in SPEC as a later item.
  - If it's ever built, make it one button on Export after Save, not a step: "Check it's
    working — one sweep at one spot through the installed preset; tells you if it's not
    active, applied twice or on the wrong output".

## E. Close-mic bass step diagram

- **What it shows now** (`now-close-mic-step-1280.png`): the same top-down ear-spot drawing as
  the three spots. The head circle has L and R ear spots, both ticked, and the mic icon at the
  middle of the head. Labels "Screen", "Keyboard", "forward".
- **What the card says:** "Hold the mic about 2 cm in front of the left speaker, pointing at
  it, and keep still." So the picture contradicts the instruction: the mic is drawn at the
  head, and no speaker is drawn at all.
- **What a laptop user needs instead:**
  1. **Where the speaker is.** Laptop speakers sit in different places: grilles beside or
     above the keyboard, slots under the front edge firing down, or side grilles. The app
     can't know which. The most useful aid is to **play a quiet steady noise from that one
     speaker** until they press Measure, so they can find it by ear and put the mic where it
     is loudest. The drawing should be a laptop seen from the front and above, with the
     left/right speaker zone highlighted and the three common grille places marked
     "usually here".
  2. **Distance: about 2 cm, roughly a finger's width**, from the grille's centre, mic tip
     pointing straight at it. For a down-firing slot: at the front edge, angled into the slot
     with the laptop on its usual surface, never lifted, because the desk is part of how that
     speaker plays its bass. 2 cm is the app's own figure (`CLOSE_MIC_MAX_HZ` reasoning: driver
     ≈ 1–2 cm, so ka ≈ 0.1–0.2 up to 1 kHz).
  3. **Which side.** Highlight only the left or the right speaker, and draw the mic at it, not
     at the head.
  4. **Keep still for ~30 s.** The text already says this.

## F. Simpler Measure graph: three options

All three use the app's own `FrequencyChart`, tokens and fonts, with his real **Review** data
(room-free). Each is shown at 1280 (dark) and 420 (light). The lines are Review's final
prediction standing in for a live round.

| | Option | Shows | Images |
|---|---|---|---|
| A | **Two lines and one number** | Per speaker: "3.9 dB from your target, was 5.6", one chart with only "Your speaker now" and "Target ± 3 dB" (band), and the can't-lift region labelled | `a-two-lines-1280.png`, `a-two-lines-420.png` |
| B | **Numbers first, no frequency chart** | Per speaker: the big number, a was → now meter (0–8 dB, near-target zone tinted), and one row per spot ("Left ear 6.1 → 4.5 dB"). "Where it still misses, and why, is on Review." | `b-numbers-1280.png`, `b-numbers-420.png` |
| C | **Review's chart, live** | Exactly Review's chart (Before/Target/After, header, correction lane), Left and Right only. Measure and Review can't disagree, but it's the busiest. It also shows the −240 dB bug (y to −220) | `c-review-chart-1280.png`, `c-review-chart-420.png` |

**Recommendation: A.** It meets his 2026-12-04 objective ("seeing the error against my house
curve both numerically and visually … seeing that error shrink"), with two lines instead of
five. Any option only works after two other fixes:

- The Measure data comes from `for_setup` (B above).
- Its number is the one Review shows (C's list item 10).

A also needs the "broad only" region above "Correct up to". The mockup leaves it out, and
there the line falls ~25 dB above 10 kHz, which reads as alarming.

## Not done

- No code changed in the app. The −240 dB bug and the in-room/room-free split are named with
  fixes, but not fixed.
- Whether the 2.5–3.2 kHz region accepts a boost on room-free data was not measured.
- No live Measure loop was replayed with his recordings. The Measure-view numbers are his
  combined recordings run through the same `from_ir` call the loop uses.
- The per-round "dB off" history is not stored in the session, so B's meter shows before →
  after only.
