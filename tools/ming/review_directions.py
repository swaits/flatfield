"""Phase A: four visual directions for the Review screen (docs/ui-brief.md §5.6, §7).

Layout and every string are fixed; only the visual style varies per direction.
Writes one structured JSON prompt per direction into docs/ui-prompts/.
"""
import json
import pathlib

OUT = pathlib.Path(__file__).resolve().parents[2] / "docs" / "ui-prompts"
OUT.mkdir(parents=True, exist_ok=True)

EGUI_RULES = (
    "Flat desktop application UI screenshot, pixel-crisp, viewed straight on, no device frame, no browser chrome, "
    "no OS title bar, no hands, no perspective. Built only from flat filled rectangles with small rounded corners "
    "and 1 px hairline strokes. Absolutely no gradients, no blur, no glass or frosted transparency, no textures, "
    "no noise, no photos, no 3D, no illustrations, no glow. Icons are simple monochrome line icons. "
    "One clean sans-serif UI typeface; all numbers in a monospace typeface with tabular figures. "
    "Generous, even spacing on an 8 px grid. Render all text exactly as written and do not invent any other text."
)

DIRECTIONS = {
    "a-studio-graphite": (
        "Direction: 'Studio graphite'. Dark charcoal near-black surfaces in two or three close steps, "
        "a single warm amber accent used sparingly, thin precise lines, the restrained confidence of a "
        "mastering engineer's tool, but friendly and uncluttered."
    ),
    "b-calm-consumer": (
        "Direction: 'Calm consumer'. Deep slate-blue dark theme, a soft teal accent, slightly larger corner radii, "
        "airy and reassuring like a premium consumer audio app, with only a hint of pro-audio precision in the graph and numbers."
    ),
    "c-light-instrument": (
        "Direction: 'Light instrument'. Light theme on warm off-white, crisp near-black text and hairlines, "
        "one saturated blue accent, the clarity of a Swiss-style scientific instrument panel."
    ),
    "d-designer-choice": (
        "Direction: designer's choice. Choose an original, tasteful palette for a modern premium audio brand "
        "that feels simple for consumers with subtle professional audio tooling cues. Dark theme."
    ),
}


def layer(desc, coords, rel, colors=None):
    return {
        "description": desc,
        "coordinates": coords,
        "hierarchy_and_relation": rel,
        "color_specs": colors or [],
    }


def review_layers():
    return [
        layer(
            "Application background filling the whole canvas, one flat solid color, no pattern.",
            "cx: 0.500, cy: 0.500, w: 1.000, h: 1.000",
            "Bottom-most layer behind every other element.",
        ),
        layer(
            "Left navigation rail, a full-height flat vertical panel slightly different in tone from the background, "
            "separated by a 1 px hairline on its right edge. At the top, a small simple speaker-cone line icon followed by the "
            "app name \"Speaker Profiler\" in semibold sans-serif. Below it, a vertical list of eight wizard steps, evenly spaced, "
            "each a row with a small circular status marker and a label, in this order: \"Scenario\", \"Devices\", \"Check\", "
            "\"Level\", \"Measure\" (these five have a small checkmark in their marker and normal-weight text), then \"Review\" "
            "highlighted as the current step with an accent-colored rounded selection background and bold text, then "
            "\"Export\" and \"Verify\" dimmed as future steps with hollow markers.",
            "cx: 0.085, cy: 0.500, w: 0.170, h: 1.000",
            "Fixed panel flush with the canvas left edge, top and bottom.",
        ),
        layer(
            "Page header. Large title \"Review your correction\" in 28 px semibold sans-serif, with a one-line muted subtitle "
            "beneath it: \"Laptop speakers · averaged over 5 positions\". On the far right of the header, a small outlined "
            "button with a sliders line icon labelled \"Advanced\".",
            "cx: 0.585, cy: 0.075, w: 0.790, h: 0.090",
            "Top of the main content area to the right of the navigation rail; spans the plot card and controls column below it.",
        ),
        layer(
            "Main frequency-response plot card: a flat rounded rectangle containing a measurement graph. Above the graph, "
            "a small segmented control with three options \"Left\", \"Right\", \"Both\" where \"Both\" is selected, and a legend "
            "on the right with three entries: a thick muted gray line \"Measured\", a dashed light line \"Target\", and a solid "
            "accent-colored line \"Predicted\". The graph has a fine grid, a logarithmic frequency x-axis with tick labels "
            "\"20\", \"50\", \"100\", \"200\", \"500\", \"1k\", \"2k\", \"5k\", \"10k\", \"20k\" and the axis title \"Frequency (Hz)\", "
            "and a decibel y-axis with tick labels \"+10\", \"0\", \"−10\", \"−20\" and the axis title \"dB\". Plotted data: "
            "the gray measured curve rises from very low at the left, has a broad bump around 200 to 400 Hz, a dip near 3 kHz "
            "and jagged peaks above 5 kHz; the dashed target is nearly flat with a slight downward tilt; the accent predicted "
            "curve hugs the target closely from 150 Hz upward, with a faint narrow tolerance band around the target. "
            "The region left of 150 Hz is lightly shaded with the small label \"Below speaker range · not corrected\".",
            "cx: 0.445, cy: 0.465, w: 0.510, h: 0.650",
            "Below the header, left part of the main content area; its right edge leaves a gutter before the controls column.",
        ),
        layer(
            "Controls column card: a flat rounded rectangle holding exactly four control groups stacked vertically with "
            "hairline dividers between them. Group 1: label \"Target\", a dropdown showing \"Nearfield\", then a horizontal "
            "slider labelled \"Bass\" with value \"+2.0 dB\" and a horizontal slider labelled \"Tilt\" with value \"−0.5 dB/oct\". "
            "Group 2: a slider labelled \"Max boost\" with value \"6 dB\". Group 3: a slider labelled \"Correct up to\" with value "
            "\"16 kHz\". Group 4: label \"Latency\" with a three-option segmented control \"0 ms\", \"Medium\", \"Full\" where "
            "\"0 ms\" is selected, and a small muted note \"Best for games and calls\". Values are in monospace.",
            "cx: 0.850, cy: 0.465, w: 0.240, h: 0.650",
            "Right side of the main content area, top-aligned and equal in height with the plot card.",
        ),
        layer(
            "Summary readout strip: a slim flat rounded rectangle with four evenly spaced readouts, each a small muted label above "
            "a monospace value: \"Deviation\" with \"±4.8 → ±0.9 dB\", \"Filters\" with \"8 of 10\", \"Preamp\" with \"−5.6 dB\", "
            "\"Delay\" with \"L 0.00 · R 0.12 ms\".",
            "cx: 0.585, cy: 0.850, w: 0.790, h: 0.080",
            "Below the plot card and controls column, spanning both.",
        ),
        layer(
            "Bottom action bar separated from content by a hairline. On the left a secondary outlined button \"Back\". "
            "In the middle a small green status dot and muted text \"UMIK-2 · 48 kHz\". On the right a prominent filled "
            "accent primary button \"Continue to Export\" with a right arrow icon.",
            "cx: 0.585, cy: 0.955, w: 0.830, h: 0.070",
            "Bottom of the main content area, to the right of the navigation rail.",
        ),
    ]


for name, style in DIRECTIONS.items():
    prompt = {
        "canvas_settings": {
            "aspect_ratio": "16:9, 2560 × 1440 px",
            "ambient_lighting": "None; flat screen UI with even, neutral rendering.",
            "image_style": f"{EGUI_RULES} {style}",
        },
        "layers": review_layers(),
    }
    (OUT / f"review-{name}.json").write_text(json.dumps(prompt, indent=2, ensure_ascii=False))
    print(OUT / f"review-{name}.json")
