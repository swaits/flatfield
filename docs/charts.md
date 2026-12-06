# Frequency charts

Every frequency chart in Flatfield is drawn by one module, `crates/flatfield-app/src/chart.rs`,
with one API, one fixed set of layers and one fixed painting order. No screen draws a curve
itself. This file is the whole spec: a builder needs no other design decision.

Goal: someone who has never seen an EQ graph can tell from the chart alone, in under ten
seconds, **what the correction does, where it helps, by how much, and where the speaker
can't be helped.**

Previews (recorded session `old_session_2spot`, real solved correction):
`target/chart-previews/{a,b,c}-{1280,420}.png` (1280 dark, 420 light), sources `*.html`,
`chart.js`, `page.js`, data `data.json` made by `prep.py`.

## 1. What exists today (replaced by this spec)

| Where | Shows | How it draws | Problems |
|---|---|---|---|
| `review.rs` `draw_speaker_plot` | per speaker: faint line per spot, spot average ("Measured", grey 2 px), target (dashed 1.5 px), "With correction" (amber 2 px); shaded spans below the low end and above "Correct up to" | `egui_plot`, its own axes, legend row of swatches above, header `±x dB from target (was ±y dB)` | target below the low end follows the speaker (bends the curve); amber covers grey where nothing changes; correction itself never shown; legend away from lines; no words on the axes; y range is absolute dB |
| `measure_loop.rs` `draw_chart` (×3: Left, Right, All together) | latest sweep, estimate so far (white 2.5 px), target (dashed), predicted (amber), measured through correction (blue); readiness strip | hand-painted `Painter`, own grid (100/1k/10k, 10 dB), own y range, key row above all three (`draw_key`) | different colours and widths from Review for the same roles (estimate is white here, grey there); its own axis code |
| `plot.rs` `draw_response_plot(_multi)` | one or more measured curves, shaded below f1 | `egui_plot` | no caller left: dead code |
| `plot.rs` helpers | `MeasuredCurve`, `auto_y_bounds`, tick spacers/formatters | — | shared by the above; axis rules differ per caller |
| `spots.rs`, `export_step.rs` | curve data only (`average_curve`, fits) | — | no chart |

Current Review for reference: `target/chart-previews/current-review-1280.png`;
Measure: `current-measure-1280.png`.

## 2. The model: one chart, fixed layers

```rust
pub struct FrequencyChart<'a> {
    pub id: &'a str,
    pub mini: bool,                  // Measure's small form (else Review)
    pub f_lo: f64,                   // sweep's lower edge (50 Hz laptop); nothing drawn below
    pub low_end: Option<f64>,        // can't-lift region below this Hz
    pub broad_above: Option<f64>,    // above "Correct up to": broad changes only
    pub spread: Option<(&'a [PlotPoint], &'a [PlotPoint])>, // per-spot min, max
    pub lines: Vec<(Line, &'a [PlotPoint])>,  // any order: painted in `Line` order
    pub correction: Option<&'a [PlotPoint]>,  // filters only (no preamp/trim): the lane
    pub header: Option<Header<'a>>,
}
pub enum Line {        // declared in painting order
    Latest,            // Measure only
    Before,            // measured (spot power average, or the spot's estimate)
    Target,            // the house curve, exactly as defined (§4)
    Verified,          // re-measured through the installed correction
    After,             // predicted with the correction: the hero
}
pub struct Header<'a> { title: &'a str, curve: &'a str, before_db: f64, after_db: f64,
                        range: (f64, f64), cut: (f64, f64), lift: Option<(f64, f64)>,
                        cant_help_below: Option<f64> }
impl FrequencyChart<'_> {
    pub fn show(&self, ui: &mut egui::Ui, tokens: &Tokens) -> Response;       // Review
    pub fn paint_in(&self, ui: &egui::Ui, tokens: &Tokens, rect: Rect) -> (Geom, Response);
}
```

- Painted with `egui::Painter` directly (no `egui_plot`): the lane alignment, hatch, line
  casing and direct labels need it, and Measure already paints this way. One code path.
- Values are dB; the chart turns them into screen polylines once per data change (cache keyed
  by the data and the size), never per frame.
- `MeasuredCurve` stays as the data type; `review.rs`, `measure_loop.rs` and `plot.rs` lose
  their drawing code. Size budget: `chart.rs` ≤ 700 lines with tests; the app's line count
  must drop.
- A separate Verify screen, when built, adds its own hero rule; nothing for it exists yet.

## 3. Painting order (painter's algorithm)

Context first, the answer last. Fixed priorities; insertion order never matters.

| Prio | Layer | Why here |
|---|---|---|
| 10 | card background | |
| 20 | `CantLift` hatch, `BroadOnly` shade | context; under everything |
| 30 | grid, zero line (lane) | |
| 40 | `Spread` band | how much spots differ: context for Before |
| 50 | `MissBefore` fill | (B only) |
| 55 | `LatestSweep` | live context (Measure) |
| 60 | `Before` | what the speaker does now |
| 70 | `MissAfter` fill | (B only) above Before so the leftover reads |
| 80 | `Target` | the reference, over the data it judges |
| 90 | `After` (Review, Measure) / `Verified` (Verify): the **hero**, with a 3 px card-coloured casing | the answer is never hidden |
| 85 | `After` on Verify (demoted, no casing) | the prediction is context there |
| 100 | region labels, direct labels, lane extreme labels | text over lines |
| 110 | hover crosshair and readout | |

The hero is drawn only from `CantLift.below_hz` upward: below it nothing is lifted, so
`Before` stands for both (any small cut there shows in the lane).

## 4. Target: the curve is the curve

`Target` is the house curve's own shape plus the Bass/Treble knobs, anchored to the
mid-band (500 Hz–2 kHz) level, over the whole axis. It never follows the speaker's roll-off:
Flat is a horizontal line. What the speaker can't play is the `CantLift` hatch with its
label, never a bent target. (The solver's internal `reg.target_db`, which follows the speaker
below the low end, is not a chart series.)

## 5. Colours, widths, dashes

Roles are told apart by weight, dash and label as well as colour (colour-blind safe: grey /
white-dashed / amber / blue lie on the luminance and blue–yellow axes).

| Role | Dark | Light | Width / style |
|---|---|---|---|
| grid | `#2C2B2F` | `#EEEBE6` | 1 px |
| zero line (lane) | `border` | `border` | 1 px |
| `CantLift` | `#FFFFFF` 3.5% + 45° hatch `text` 10%, 7 px pitch, 2.5 px stroke | `#000000` 3% + hatch `text` 9% | — |
| `BroadOnly` | `#FFFFFF` 3.5% | `#000000` 3% | — |
| `Spread` | `#A19EA3` 22% | `#7E7A84` 20% | fill |
| `LatestSweep` | `#A19EA3` 60% | `#7E7A84` 60% | 1 px |
| `Before` | `#A19EA3` | `#7E7A84` | 1.6 px solid (1.2 px with Miss fills) |
| `Target` | `#F4F2EE` 80% | `#17161A` 78% | 1.6 px, dash 7/4 |
| `After` (hero) | `#F5B52E` | `#B7790F` | 2.6 px, round joins, casing 5.6 px in `surface.card` |
| `Verified` (hero on Verify) | `#5AB8F0` | `#2563EB` | 2.6 px with casing |
| `MissBefore` | `#A19EA3` 20% | `#7E7A84` 18% | fill |
| `MissAfter` | `#F5B52E` 30% | `#B7790F` 26% | fill |
| lane fill / line | `#F5B52E` 28% / accent 1.6 px | `#B7790F` 24% / `#B7790F` 1.6 px | |

Amber means "what Flatfield does": the After line and the Correction lane only. Add these as
`data.grid`, `data.hatch`, `data.miss_before`, `data.miss_after`, `data.lane` tokens in
`theme.rs` and `docs/ui-tokens.md`; `data.measured` dark moves from `#8C898C` to `#A19EA3`
(visible on `surface.card` next to amber); `data.target` alpha 60% → 80%.

## 6. Axes

- **X**: log frequency from `f_lo` (the sweep's lower edge) to 20 kHz. Ticks by plot width:
  < 300 px `100, 1k, 10k`; < 520 px `100 200 500 1k 2k 5k 10k`; else
  `50 100 200 500 1k 2k 5k 10k 20k` (20 added when `f_lo` = 20). Mono 11–12 px, `text.muted`.
- **Band words** under the ticks on Review and Verify: `bass` (to 250 Hz), `mids`
  (250 Hz–4 kHz), `treble` (4 kHz up), each over a 2 px `border` bar spanning its range.
- **Y**: dB relative to the speaker's mid-band level (0 = its normal loudness). Range covers
  every drawn series from `f_lo` to 20 kHz, padded 2 dB, rounded out to 5 dB, at least 20 dB
  span. Grid step: the smallest of 3/5/10 dB that leaves ≥ 24 px between labels. Labels are
  signed integers with a true minus (`+5`, `0`, `−10`); none within 6 px of the plot's top or
  bottom edge.
- **Correction lane** (§7 A, C): symmetric ±M, M = max(6, ⌈max |correction| / 3⌉·3); labels
  at ±M/2 and 0; height 25% of the response panel, at least 56 px; 8 px gap above; shares the
  x mapping exactly (same left and right edges). Labelled `boost ↑` top-left and `cut ↓`
  bottom-left; the largest boost and largest cut inside the corrected range are labelled in
  place (`+5.8 dB`, right of the point).

## 7. Directions (they differ only in layer set and layout)

**A · Overlay + correction lane (recommended).** One response panel (Spread, Before, Target,
After) with the Correction lane under it on the same frequency axis. Direct labels at the
right end ("After correction" bold amber, "Target · Laptop", "Before"), de-collided by at
least one line height. Reads as: grey is now, dashed is the goal, amber is after, the lane is
the EQ itself.

**B · One chart, shaded miss.** One taller panel; `MissBefore` (grey) and `MissAfter` (amber)
fill the gap to the target from the low end up; no lane. The shrinking area is the story; the
EQ amounts come only from the header chips and hover.

**C · Now / Correction / After strip.** Three aligned rows sharing x: Now (Before + grey miss
vs Target), Correction (lane), After (After + amber miss vs Target), rows 1 and 3 on one y
range; a 170 px left column holds each row's name and number ("3.5 dB off", "−5.9 to +5.8 dB",
"1.4 dB off"); on a phone the name sits above each row.

Why A: it keeps Before, Target and After on one scale (compare at a glance), shows the EQ
itself in the lane, fits Review's 2:1 card at 1280 and a 420 px phone, and its Mini form is the
same picture. C reads best as a story but triples the height and repeats the target; B hides
the correction amounts. To swap, change the layout and the layer set only; tokens, axes,
order, header and interaction stay as written.

## 8. Header (Review, Verify)

- Title `Left speaker` (heading 18 px semibold); under it, muted 12 px:
  `Target: Laptop curve · average miss from 95 Hz to 10 kHz`.
- Right (wide) or under the title (phone): `4.0 dB → 1.6 dB`, mono 26 px (22 phone), before in
  `text.muted`, after in `accent.text` semibold, units at 70% size.
- Chips (12 px, wrap by whole chip): `Cuts −5.9 dB at 900 Hz`, `Lifts +6.0 dB at 420 Hz`
  (tinted `accent.tint`), `Can't help  bass below 95 Hz` (outlined, `border`). Omit Lifts when
  there is no boost.
- Numbers: the solve's per-speaker unweighted RMS distance from the target, after vs before,
  over the corrected range (low end to Correct up to), on the 48/oct grid. Hz shown to two
  significant figures (450, 910, 4.1k); dB to one decimal.

## 9. Labels in the plot

- `CantLift`: `Can't be lifted below 450 Hz` + `speaker too weak here` when the region is
  ≥ 150 px wide; `Can't lift` from 70 px; nothing narrower. Top-left of the region, muted.
- `BroadOnly`: `Broad only above 10k` (≥ 110 px), `Broad only` (≥ 46 px), top-right.
- Direct labels at the right end when the plot keeps a ≥ 110 px right gutter; otherwise a key
  row above the plot (line samples + names; `Miss` swatch in B).

## 10. Interaction

- Hover (mouse) or press-and-hold (touch) inside any panel: a vertical crosshair through all
  panels at the nearest grid frequency, a dot on the hero line, and a readout card: the
  frequency, then `Before −6.5 dB vs target`, `After −0.7 dB vs target`,
  `Correction +5.8 dB` (only rows for drawn layers; Verify adds `Measured`). The card sits
  right of the crosshair, flips left near the edge, stays inside the plot; on a phone it is
  pinned above the plot instead of floating.
- Keyboard: with the chart focused, ←/→ move the crosshair by 1/6 octave; Esc clears it.
- No zoom, pan or series toggles.

## 11. Widths

| Card width | Changes |
|---|---|
| ≥ 900 px (1280 window) | header numbers right; direct labels; region detail line; all ticks; lane 78 px; response 236 px |
| 600–900 px | as above with key row instead of direct labels when the gutter would push the plot under 480 px |
| < 600 px (420 phone) | numbers under the title; chips wrap; key row; short region labels; ticks `100…10k`; response 200 px; lane 64 px; readout pinned |

The chart's height depends on the width alone, so nothing below moves as data arrives.

## 12. Screens

| Screen | Form | Layers | Header | Lane |
|---|---|---|---|---|
| Review, one card per speaker | Review | CantLift, BroadOnly, Spread, Before, Target, After | yes | yes (A, C) |
| Measure, one card per speaker (no "All together") | Review (the same `review::speaker_chart`, from the loop's latest solve, `LoopView::solve`) | as Review | as Review | yes |
| Verify (when built) | Verify | CantLift, BroadOnly, Before, Target, After (demoted), Verified (hero) | `Predicted 1.4 · measured 1.6 dB` | no |
| Connect, calibration preview (if added) | Mini | Before (the cal curve) | none | no |

Mini: 10 px tick labels, `100 1k 10k` ticks, no band words, no region text, no direct labels
(the shared key row above the charts, `measure_loop::draw_key`, stays and uses these same
styles). Measure's readiness strip stays a footer drawn by `measure_loop.rs` under the chart,
on the chart's x mapping (`FrequencyChart::x_of`).

## 13. Done checks for the builder

1. Painting order: layers inserted in reverse priority paint in §3 order (unit test on the
   shape list).
2. Target is the curve: with Flat, every Target point has the same y; with Laptop, Target
   equals the curve table anchored at the mid level, also below the low end.
3. Hero not drawn below `CantLift.below_hz`; Before is.
4. Y range contains every drawn value from `f_lo` up; no label within 6 px of an edge.
5. Lane and response panel share left/right edges to the pixel.
6. Header numbers equal the solve's values for the recorded session (on
   `old_session_2spot` with the Laptop curve today: 4.0 → 1.6 dB; the test reads them from
   the solve, so a better solver or curve does not break it).
7. Offscreen kittest renders of Review at 1280×720 and 420×860, dark and light, Measure at
   1280: no text rect overlaps another or leaves its card; one look by a reviewer.
8. `draw_speaker_plot`, `draw_response_plot*` and `measure_loop::draw_chart`'s painting are
   gone; `grep -n "egui_plot" crates/flatfield-app/src` finds nothing (drop the dependency).

## 14. As built (2026-12-04)

- `chart.rs` is the only code that draws frequency data: Review (`review::speaker_chart`,
  id `review:<speaker>`) and Measure's live charts (`measure_loop::draw_chart`, Mini, id
  `measure:<speaker>`). `plot.rs` keeps only the data (`MeasuredCurve`, `PlotPoint`);
  `egui_plot` is gone. `chart::painted(ctx, id)` returns the layer names in the order a
  chart last painted them (kittests use it).
- Lines take `&[PlotPoint]` (x = log10 Hz, y = dB) rather than a shared `freqs` slice:
  Measure's curves and the solver's lines sit on different grids.
- The painted shapes are built once per change of data, size, scale or theme (an Fx-style
  hash of every point) and replayed each frame, translated to where the chart sits; only the
  hover readout is drawn per frame.
- Not built: `MissBefore`/`MissAfter` (direction B only) and the Verify screen's form
  (§3's priority 85 and §12's row).
- The solve thread lays each speaker's new header text out before it hands the solve over
  (`Header::prewarm`), and at most one chart is rebuilt per frame, so the frame a solve
  lands on stays well inside its budget.
- Header chips wrap by whole chip; no chip or card passes the window's edge at 360 px.
- `chart.rs` is still over the 700-line budget.
- Header numbers on `old_session_2spot`, Laptop, today's solve: 4.0 dB → 1.6 dB (both
  speakers; 3.95 → 1.61 unrounded, over 95 Hz to 10 kHz), as printed by
  `cargo test -p flatfield-app --test chart_screens review_chart -- --nocapture`. The
  previews' 3.5 → 1.4 dB is older: the low end was then 450 Hz and the Laptop curve
  differed.
- Measure's targets are the curve as defined over the whole axis, at the spot's level (the
  offset averaged over the in-range 500 Hz–2 kHz points).

## 15. Notes from the previews

- The previews show `old_session_2spot`'s low end at 450 Hz, where the scan then stopped at
  a narrow dip near 400 Hz; `target::low_end_hz` no longer takes a narrow dip for the
  speaker's limit, and the low end is now 95 Hz.
- The fixture's two spots (and its Left and Right) are identical to 0.01 dB, so the Spread
  band draws nothing in the previews; it is specified, not yet seen with real spread.
- Preview correction values are the realized correction sampled every 1/6 octave
  (`old_session_2spot.expected.txt`) and interpolated; the app uses the exact filter response.

## 16. Measure shows Review's chart (2026-12-06, owner's option C)

- Measure draws `review::speaker_chart` for each speaker from the loop's latest solve
  (`LoopView::solve`), id `measure:<speaker>`: the same layers, axes, key, lane and header
  as Review. It updates after every round's solve; the last one is the solve Review shows.
  Side by side at ≥ 1100 px, stacked (the page scrolls) below.
- Every card has one fixed height per width: the tallest header the chart can have (all
  three chips), measured once per width by an invisible layout pass
  (`measure_loop::card_height`). Before the first solve the card says "The chart appears
  after the first round." So nothing moves or grows as rounds land.
- The Mini form's Measure uses (the key row, readiness strip, latest sweep, estimate,
  predicted and measured-through lines, the "All together" chart) are gone from Measure.
- One number everywhere: the header reads `3.9 dB from your target · was 5.6`
  (`chart::miss_words`), each speaker's `miss_after_db` / `miss_before_db`. The loop's
  per-round errors are these numbers from each round's solve for every setup (no separate
  in-room `off_curve` number on screen). Review's summary ("Across your 3 spots: …") and
  the session list ("· 2.5 dB from your target") show the session's number,
  `review::session_miss` (RMS of the speakers' numbers), written to the session whenever
  Review's solve changes it.
