# UI Design Brief

Source of truth for UI requirements. Image-model prompts are generated from this file (see `docs/ui-prompts/`). The mockups are visual references; the implementation follows this brief.

## 1. Personality

**Simple consumer app with hints of pro audio tooling.**

- Consumer part: one obvious next action per screen, plain language, generous spacing, friendly empty states, no jargon on the main path.
- Pro-audio part, used sparingly as *texture*, never as clutter:
  - Precise measurement graphs: thin lines, log-frequency grid, dB scale.
  - Tabular/monospace numerals for readouts (`−3.2 dB`, `1.14 ms`, `74.8 dB SPL`).
  - A real level meter (segmented or bar) with a clear target zone.
  - Small status LEDs (dot indicators) for device/QA status.
  - Subtle hairline dividers, a dark default theme like studio software.
- Not: skeuomorphic knobs, brushed metal, rack-unit chrome, VU-meter needles, neon gamer styling, glassmorphism.

## 2. Hard technical constraints (egui)

Everything in a mockup must be buildable with egui + egui_plot. The image model must be told these explicitly:

- Flat filled rectangles with optional rounded corners (0–12 px) and 1 px strokes. Simple drop shadows on floating panels only.
- **No** gradients, blur, backdrop transparency, glass effects, textures, noise, photos, 3D, or illustrations. Icons are simple monochrome line icons (they will come from an icon font).
- Standard widgets only: buttons (filled / outlined / text), toggle switches, checkboxes, radio buttons, sliders with value readout, dropdowns, segmented selectors, text fields, progress bars, collapsible sections, tabs (segmented row), tooltips, modal dialogs, side panels, toasts.
- Plots: line series, filled area (e.g., a tolerance band), grid, axis labels, legend, vertical marker lines, shaded frequency ranges. Log-frequency x-axis 20 Hz–20 kHz, dB y-axis.
- Simple diagrams are drawn with lines, circles, and rectangles (e.g., mic-position diagram, top-down room or desk layout).
- One UI typeface (clean sans-serif, e.g. Inter) plus one monospace for numbers. About 4 text sizes: 12, 14, 18, 28 px.
- Window: designed at 1280×800, must work down to 960×600. Must also work in a browser (WASM) later, so no OS-specific chrome in the design.
- Dark theme is the default; a light theme must also exist (same layout, swapped tokens).

## 3. Global layout

- **Left rail: the steps** (What you're tuning → Connect → Level → Measure → Review → Export → Verify; the system check runs inside Connect). Steps not built yet are listed as "Not built yet" and cannot be entered. Current step highlighted, completed steps checked, future steps dimmed but visible. Collapses to icons at narrow widths.
- **Main content area**: one task per step.
- **Bottom bar**: Back (secondary) on the left; primary Next/Continue on the right; status text in the middle (e.g., "UMIK-2 connected · 48 kHz").
- **Stop button**: whenever any sound is playing, a prominent **Stop** button is visible in the same place on every screen (top-right). Esc also stops.
- **Advanced**: a right-side drawer, closed by default, toggled by a small "Advanced" button. Never required.

## 4. Graph conventions (all screens)

- X: log frequency, 20 Hz–20 kHz, labelled 20, 50, 100, 200, 500, 1k, 2k, 5k, 10k, 20k.
- Y: dB, auto-ranged to the data, typically a 30–40 dB span with gridlines every 5 or 10 dB.
- Series roles, consistent everywhere:
  - **Measured**: neutral or muted color, thicker line.
  - **Target**: dashed line.
  - **Predicted (after correction)**: primary accent color.
  - **Verified (re-measured)**: secondary accent.
  - Per-channel colors (L, R, C, sub, …) from a color-blind-safe palette, also distinguished by legend labels, never by color alone.
- De-weighted regions (where the app won't correct, e.g. below the speaker's natural roll-off) shown as a lightly shaded band with a short label.
- Tolerance band around the target (e.g., ±1 dB) as a faint filled area.

## 5. Screens

0. **Home** — the launch screen, shown outside the wizard (no step rail highlight). A large "New measurement" primary card, and a list of recent sessions: name, scenario icon, date, channels, last export targets, and actions "Open" (jumps to Review) and "Export again". Drag-and-drop a session file anywhere to open it.
1. **Setup** — three cards in a grid for Laptop, Stereo, and Home theater. Each has a simple line icon, title, and one-line description. Laptop is pre-selected. Stereo covers desk monitors and room stereo, with a seat count from 1 to 8. Choose the target curve independently. Stereo defaults to Harman room. Home theater multichannel calibration is still pending.
2. **Devices & calibration** — three stacked sections: Output device (dropdown + channel map), Microphone (dropdown with green "UMIK-2 detected" LED), Calibration file (drop zone + "Get my calibration file" link, then a small sensitivity readout and a mini cal-curve plot once loaded).
3. **System check** — a checklist with status LEDs: sample rates match, no OS resampling, no existing EQ active, channel identification ("Playing Left… did you hear it from the left?" with Yes / No buttons). Warnings in plain language with a "How to fix" expander.
4. **Level** — a big horizontal level meter (dB SPL readout in large monospace) with a target zone; a single "Start test tone" button; a noise-floor readout and an SNR status LED. Hint text: "Turn your volume up slowly until the meter is in the green zone."
5. **Measure** — left: a top-down position diagram (head/seat with numbered dots and the current dot highlighted). Right: progress (position 3 of 5, channel L/R), live mini plot of the latest sweep, QA chips (Clipping ✓, Noise ✓, Consistent ✓) and a "Retake" button. Big "Measure position 3" primary button. For Stereo, show left, centre, and right at ear height for one seat, or one ear-height position per seat for multiple seats.
6. **Review** — the hero screen. Large plot (measured / target / predicted, per-channel tabs or overlay toggle). The target is locked to the measurement. "Change target & re-measure" returns to Setup. The right column shows Max boost (slider), Correct up to (frequency slider), Latency (segmented: 0 ms / Medium / Max, showing the actual ms). Below the plot: a small summary row of monospace readouts (deviation before → after, filters used, preamp, delay/level per channel).
7. **Export** — a list of target cards with checkboxes grouped by platform (Linux, Windows, macOS, Hardware, Universal), each showing a constraint summary ("10 PEQ · per-channel") and a predicted-error badge ("±0.8 dB"). Channel-mode selector (Per-channel / Global / Linked-HF / Global + residual). An "Export to folder…" primary button. After export: instruction steps for each target, numbered, with copyable paths.
8. **Verify** — plot overlaying Before / Predicted / Verified. A big plain-language verdict ("Matches prediction within 0.6 dB ✓") or a diagnosis card ("Correction doesn't seem to be active. Check: …").

Secondary surfaces: **Room report** panel (energy-time plot with reflection markers and plain-language findings), **Advanced drawer** (smoothing, window, filter count, FIR length, pre-ringing limit), **Session** menu (open / save / recent).

## 6. Accessibility

- WCAG AA text contrast in both themes.
- Plot series distinguishable without color (dash patterns, labels).
- Every control has a visible text label; focus rings visible for keyboard use.
- Minimum hit target 28 px (desktop app), 40 px in a future touch/WASM mode.

## 7. Process with the image model

The model is good at color, spacing and composition, and weak at following requirements and at rendering text. So:

1. Every prompt restates the relevant constraints from §2 explicitly and lists exactly what is on the screen.
2. **Phase A — directions**: generate 3–4 distinct visual directions for the Review screen only (the hardest screen). Pick one.
3. **Phase B — screens**: generate every screen in §5 in the chosen direction, dark and light.
4. **Phase C — translate**: extract palette, spacing scale, corner radii and type scale from the chosen mockups into `docs/ui-tokens.md` and an egui `Visuals`/`Style` theme. Text in mockups is treated as placeholder; real copy comes from this brief.
5. Mockups that violate §2 (gradients, glass, illustrations) are discarded, not adapted.

## 8. Mockup outcome (final; no further image generation)

Image generation stopped once the pattern was set. The design is extracted from the existing mockups into `docs/ui-tokens.md`. Home has no mockup; build it from §5 item 0 using the same patterns.

**Take from the mockups (the pattern):**
- `review-a-studio-graphite-s7.webp`: the canonical layout. Rail, header with a right-side action, plot card with a 2:1 width ratio against the controls column, summary strip, bottom bar.
- `screen-scenario-dark.webp`: the selectable-card grid. Selected = amber border + amber tint + check badge.
- `screen-level-dark.webp`: the huge monospace readout with a small unit; segmented meter; three-tile readout row.
- `screen-measure-dark.webp`: the line-only position diagram (circles, numbered dots, accent ring on current).
- `screen-check-dark.webp`: checklist rows with status icons; the warning row as a tinted row with an outlined "How to fix" button; the **Stop sound** button (red outline, top-right of the header).
- `screen-export-dark.webp`: grouped target list with checkbox, name, constraint subtitle, right-aligned monospace error badge.
- `screen-verify-dark.webp`: verdict banner (big status circle, bold sentence, muted line) above the plot.
- `review-c-light-instrument-s7.webp` and `screen-*-light.webp`: light theme reference.

**Ignore (model errors, not design):** all plot data and axis labels (real plots come from egui_plot), scrambled or duplicated step names in the rail, typos, and **every use of red or green other than the Stop button and small status dots**. The model repeatedly made primary buttons red or green, filled the channel-check row bright green, and put several colors in one segmented control. The color-discipline rules in `docs/ui-tokens.md` override the images.
