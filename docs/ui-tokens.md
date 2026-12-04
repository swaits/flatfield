# UI Tokens — "Studio graphite"

Chosen direction: **A (Studio graphite) dark** as default, plus a **C-style light** theme with the same layout. Mockups: `docs/ui-mockups/` (see `docs/ui-brief.md` §8 for which parts to take and which to ignore). These tokens are the source of truth for the egui `Visuals`/`Style`; mockups are reference only.

## Color

| Token | Dark | Light | Used for |
|---|---|---|---|
| `bg` | `#171619` | `#FBFAF8` | app background (`panel_fill` of central panel) |
| `surface.rail` | `#1F1E21` | `#F4F2EE` | left step rail |
| `surface.card` | `#1C1B1E` | `#FFFFFF` | cards, plot background |
| `surface.input` | `#232225` | `#FFFFFF` | dropdowns, text fields, unselected segments |
| `border` | `#3A383C` | `#DDD9D2` | 1 px card/input strokes, hairline dividers |
| `text` | `#F4F2EE` | `#17161A` | primary text |
| `text.muted` | `#8C898C` | `#6B6770` | subtitles, labels, axis text (≥ 4.5:1 on `bg`) |
| `accent` | `#F5B52E` | `#E9A320` | primary button fill, selected segment, slider fill, current step marker |
| `accent.on` | `#171619` | `#17161A` | text/icons on accent fills |
| `accent.text` | `#F5B52E` | `#B7790F` | accent-colored text and lines on bg/card (light uses darker amber for contrast) |
| `accent.tint` | `#3E331C` | `#FBEFD3` | current-step row, highlighted/active rows, selected card fill |
| `ok` | `#4ADE80` | `#16A34A` | small status dots and check icons **only** |
| `warn` | `#F5B52E` | `#B7790F` | warning icon + title; warning row uses `accent.tint` |
| `danger` | `#EF4444` | `#DC2626` | **Stop sound button only** |
| `data.measured` | `#A19EA3` | `#7E7A84` | measured curve (Before, 1.6 px) |
| `data.target` | `#F4F2EE` @80% | `#17161A` @78% | target curve, dashed 7/4 |
| `data.predicted` | `= accent` | `= accent.text` | predicted curve, 2 px |
| `data.verified` | `#5AB8F0` | `#2563EB` | verified curve, 2 px |
| `data.band` | `accent` @12% | `accent.text` @10% | tolerance band around target |
| `data.grid` | `#2C2B2F` | `#EEEBE6` | chart grid lines |
| `data.region` | `#FFFFFF` @3.5% | `#000000` @3% | "can't lift" and "broad only" shading |
| `data.hatch` | `text` @10% | `text` @9% | 45° hatch over "can't lift" |
| `data.spread` | `#A19EA3` @22% | `#7E7A84` @20% | band between the spots' lowest and highest curve |
| `data.lane` | `#F5B52E` @28% | `#B7790F` @24% | correction lane fill |
| `data.channel[]` | `#F5B52E`, `#5AB8F0`, `#C084FC`, `#4ADE80`, `#F472B6`, `#A3A3A3` | darker variants | per-channel series (L, R, C, Sub, …); always also labelled |

**Color discipline (hard rules, learned from mockup failures):**
1. Primary action = amber. Never red, never green.
2. Red = Stop only. Green = small status indicators only.
3. One accent per control. Segmented controls: selected = amber, others neutral.
4. Highlights are tints, never saturated fills.

## Type

| Token | Size / weight | Use |
|---|---|---|
| `title` | 28 px semibold | page title |
| `heading` | 18 px semibold | card titles, scenario card titles |
| `body` | 14 px regular | body text, controls |
| `small` | 12 px regular | muted labels, axis ticks, chips |
| `readout.xl` | 96 px monospace light | level meter number |
| `readout` | 18 px monospace | summary strip values |

Fonts: **Inter** (UI) and **JetBrains Mono** (numbers), both OFL-1.1. OFL is a permissive font license, but it is not on the `cargo-deny` code allowlist (§11.5), so add OFL-1.1 for font assets only. Tabular figures for every number that changes live.

## Space, shape, size

- Spacing grid: 4 px base; common steps 8 / 12 / 16 / 24 / 32. Card padding 24. Gutter between cards 16.
- Corner radius: 8 (cards, buttons, inputs), 6 (chips, segments), 999 (status dots, pills).
- Strokes: 1 px borders; 2 px for the selected scenario card and the Home "New measurement" card.
- Shadows: none, except popups/drawers (egui `window_shadow` small, dark-only).
- Rail width: 272 px (collapses to 64 px icons below 1100 px window width).
- Bottom bar height: 72 px. Primary button min width 180, height 44.
- Min hit target 28 px (40 px in a future touch/WASM mode).
- Design size 1280×800; minimum 960×600.

## egui mapping notes

- Build two `egui::Visuals` (dark/light) from these tokens in one `theme.rs`; respect the OS preference with a manual override.
- `widgets.inactive/hovered/active` derive from `surface.input` + `border`; `selection.bg_fill = accent`, `selection.stroke = accent.on`.
- Charts: every frequency chart is `chart.rs` (painted with `egui::Painter`, no `egui_plot`); layers, widths and order in `docs/charts.md`.
- Icons: a permissive icon font (e.g., Lucide, ISC license) rendered as text glyphs.
- Everything must render identically in native and WASM builds.
