"""Phase B: every wizard screen in the chosen direction (A 'Studio graphite' dark + C-style light).

Usage: python3 tools/ming/screens.py   -> writes docs/ui-prompts/screen-<name>-<theme>.json
"""
import json
import pathlib

OUT = pathlib.Path(__file__).resolve().parents[2] / "docs" / "ui-prompts"
OUT.mkdir(parents=True, exist_ok=True)

EGUI_RULES = (
    "Flat desktop application UI screenshot, pixel-crisp, viewed straight on, no device frame, no browser chrome, "
    "no OS title bar, no hands, no perspective. Built only from flat filled rectangles with 8 px rounded corners "
    "and 1 px hairline strokes. Absolutely no gradients, no blur, no glass or frosted transparency, no textures, "
    "no noise, no photos, no 3D, no illustrations, no glow. Icons are simple monochrome line icons. "
    "One clean sans-serif UI typeface (Inter-like); all numbers in a monospace typeface with tabular figures. "
    "Generous, even spacing on an 8 px grid. Render all text exactly as written, spelled exactly, each string once, "
    "and do not invent any other text."
)

COLOR_DISCIPLINE = (
    "STRICT COLOR USAGE: every primary button (the main action at the bottom right) is filled amber, never red, never "
    "green. Red appears ONLY on the 'Stop sound' button and nowhere else. Green appears ONLY as small status dots and "
    "small check icons, never as button fills, row fills or slider fills. Selected options in segmented controls are "
    "filled amber and all unselected options are neutral; never use multiple colors in one control. All slider fills "
    "are amber. Highlighted rows use a subtle dark amber tint, never a bright fill. Everything else is neutral "
    "grays. Check spelling carefully."
)

THEMES = {
    "dark": dict(
        style=(
            "Visual direction 'Studio graphite', dark theme: near-black charcoal app background #171619, navigation rail "
            "#1F1E21, cards #1C1B1E with 1 px borders #3A383C, primary text #F4F2EE, muted text #8C898C, a single warm "
            "amber accent #F5B52E used sparingly for the current step, selected states, the predicted curve and the "
            "primary button (primary button text #171619), current-step background #3E331C, success green #4ADE80, "
            "warning amber #F5B52E, stop red #EF4444, secondary data color cyan #5AB8F0. Restrained, precise, "
            "like a mastering engineer's tool but friendly and uncluttered."
        ),
        colors=["#171619", "#1F1E21", "#1C1B1E", "#3A383C", "#F4F2EE", "#8C898C", "#F5B52E", "#4ADE80", "#EF4444"],
    ),
    "light": dict(
        style=(
            "Visual direction 'Studio graphite', light theme with the clarity of a Swiss-style instrument panel: warm "
            "off-white app background #FBFAF8, navigation rail #F4F2EE, white cards #FFFFFF with 1 px borders #DDD9D2, "
            "primary text #17161A, muted text #6B6770, a single amber accent #E9A320 used sparingly for selected states "
            "and the primary button (primary button text #17161A), with darker amber #B7790F for accent lines and "
            "accent text, current-step background #FBEFD3, success green #16A34A, warning #B7790F, stop red #DC2626, "
            "secondary data color blue #2563EB."
        ),
        colors=["#FBFAF8", "#F4F2EE", "#FFFFFF", "#DDD9D2", "#17161A", "#6B6770", "#E9A320", "#B7790F", "#16A34A"],
    ),
}

STEPS = ["Scenario", "Devices", "Check", "Level", "Measure", "Review", "Export", "Verify"]


def L(desc, coords, rel, colors=None):
    return {"description": desc, "coordinates": coords, "hierarchy_and_relation": rel, "color_specs": colors or []}


def background():
    return L("Application background filling the whole canvas, one flat solid color, no pattern.",
             "cx: 0.500, cy: 0.500, w: 1.000, h: 1.000", "Bottom-most layer behind every other element.")


def rail(current):
    i = STEPS.index(current) if current else -1
    rows = []
    for n, st in enumerate(STEPS):
        if n < i:
            state = "completed: small circle-check icon, normal text"
        elif n == i:
            state = "CURRENT: amber circle marker, bold amber text, subtle dark amber rounded highlight behind the row"
        else:
            state = "future: hollow gray circle, dimmed gray text"
        rows.append(f'row {n + 1} "{st}" ({state})')
    return L(
        "Left navigation rail, a full-height flat vertical panel slightly different in tone from the background, separated "
        "by a 1 px hairline on its right edge. At the top, a small speaker line icon followed by the app name "
        "\"Speaker Profiler\" in semibold sans-serif. Below it EXACTLY eight rows, evenly spaced, each label appearing "
        "exactly once and in exactly this order: " + "; ".join(rows) + ". No other rows, no icons other than the "
        "circle markers, no duplicates.",
        "cx: 0.085, cy: 0.500, w: 0.170, h: 1.000", "Fixed panel flush with the canvas left edge, top and bottom.")


def header(title, subtitle, stop=False, advanced=False):
    right = ""
    if stop:
        right = (" On the far right of the header, a prominent red-outlined button with a filled red square stop icon "
                 "labelled \"Stop sound\", indicating audio is currently playing.")
    elif advanced:
        right = " On the far right of the header, a small outlined button with a sliders line icon labelled \"Advanced\"."
    return L(f"Page header. Large title \"{title}\" in 28 px semibold sans-serif, with a one-line muted subtitle beneath "
             f"it: \"{subtitle}\".{right}",
             "cx: 0.585, cy: 0.075, w: 0.790, h: 0.090",
             "Top of the main content area to the right of the navigation rail.")


def bottom(primary, back=True, status="UMIK-2 · 48 kHz"):
    b = "On the left a secondary outlined button \"Back\". " if back else ""
    return L(f"Bottom action bar separated from content by a hairline. {b}In the middle a small green status dot and "
             f"muted text \"{status}\". On the right a prominent filled accent primary button \"{primary}\" with a right "
             f"arrow icon.",
             "cx: 0.585, cy: 0.955, w: 0.830, h: 0.070", "Bottom of the main content area, right of the navigation rail.")


PLOT_RULES = ("The graph has a fine grid, a logarithmic frequency x-axis with tick labels \"20\", \"50\", \"100\", \"200\", "
              "\"500\", \"1k\", \"2k\", \"5k\", \"10k\", \"20k\" each appearing once in increasing order left to right, the "
              "axis title \"Frequency (Hz)\", and a decibel y-axis with tick labels \"+10\", \"0\", \"−10\", \"−20\" each "
              "appearing once from top to bottom, and the axis title \"dB\".")


def scenario():
    cards = [
        ("Laptop", "Built-in laptop speakers", "laptop", True),
        ("Desktop", "Speakers or monitors on a desk", "desktop monitor with two small speakers", False),
        ("Gaming / Workstation", "Zero-latency correction for games and production", "headset-free desk with keyboard", False),
        ("Stereo room", "A pair of speakers in a living room", "two floorstanding speakers", False),
        ("Home theater", "Surround systems, every channel and subwoofer", "TV with surround speakers", False),
        ("Car / van", "Your head unit, measured from the driver's seat", "car side outline", False),
    ]
    layers = [background(), rail("Scenario"),
              header("What are you tuning?", "Pick one. You can change it later.")]
    for n, (t, d, icon, sel) in enumerate(cards):
        col, row = n % 3, n // 3
        cx = 0.330 + col * 0.255
        cy = 0.330 + row * 0.330
        state = ("Selected: 2 px amber accent border, accent-tinted fill and a small filled accent checkmark badge in "
                 "its top-right corner." if sel else "Unselected: 1 px neutral border.")
        layers.append(L(f"Scenario card in row {row + 1}, column {col + 1}: a large flat rounded card with a simple "
                        f"monochrome line icon of a {icon} at the top left, the title \"{t}\" in 18 px semibold, and the "
                        f"one-line muted description \"{d}\". {state}",
                        f"cx: {cx:.3f}, cy: {cy:.3f}, w: 0.235, h: 0.290",
                        "One of six equal cards in a 3 by 2 grid with equal gutters in the main content area."))
    layers.append(bottom("Continue", back=False, status="No microphone yet"))
    return layers


def devices():
    return [
        background(), rail("Devices"),
        header("Connect your gear", "Choose where sound plays and which microphone listens."),
        L("Card titled \"Output\": a dropdown showing \"Built-in Audio · Speakers\" and to its right two small pill "
          "chips \"L\" and \"R\" representing the channel map, plus a small text button \"Play test\".",
          "cx: 0.585, cy: 0.225, w: 0.790, h: 0.150", "First of three stacked full-width cards."),
        L("Card titled \"Microphone\": a dropdown showing \"UMIK-2\" with a green status dot and the small green text "
          "\"Detected\" next to it, and below a muted one-line note \"Using 0° calibration · point the mic at the screen\".",
          "cx: 0.585, cy: 0.420, w: 0.790, h: 0.170", "Second stacked card."),
        L("Card titled \"Calibration file\" in its loaded state: a file row with a document line icon, the monospace "
          "filename \"8102345_0deg.txt\", a small outlined \"Replace\" button, and a monospace readout "
          "\"Sensitivity −1.378 dB\". To the right, a small flat line plot of the microphone calibration curve, nearly "
          "flat with a slight rise at the far right, with no axis labels. Below the file row, a small accent text link "
          "\"Where do I get this file?\".",
          "cx: 0.585, cy: 0.680, w: 0.790, h: 0.290", "Third stacked card."),
        bottom("Continue"),
    ]


def check():
    return [
        background(), rail("Check"),
        header("Quick system check", "We look for anything that would make the measurement wrong.", stop=True),
        L("Checklist card with four rows separated by hairlines. Row 1: green checkmark status dot, text "
          "\"Sample rates match\", muted monospace value \"48 kHz in and out\" on the right. Row 2: green checkmark, "
          "text \"No resampling detected\". Row 3: amber warning triangle, text \"Another EQ is active\", and below it "
          "muted text \"EasyEffects is running. Turn it off while measuring, or you'll correct a correction.\" with a "
          "small text button \"How to fix\" on the right. Row 4, highlighted as the active row with an accent-tinted "
          "background: a small animated-looking speaker icon, text \"Channel check\", a muted line \"Playing on: Left\", "
          "and three buttons in a row: \"Heard it on the left\" (filled accent), \"Heard it on the right\" (outlined), "
          "\"Didn't hear it\" (outlined).",
          "cx: 0.585, cy: 0.470, w: 0.790, h: 0.640", "Single full-width card below the header."),
        bottom("Continue"),
    ]


def level():
    return [
        background(), rail("Level"),
        header("Set the volume", "Turn your volume up slowly until the meter sits in the green zone.", stop=True),
        L("Large level meter card. A very large monospace readout \"70.4\" with a small unit label \"dB SPL\" beside it. "
          "Below, a wide horizontal segmented bar meter made of many small flat rectangular segments: segments filled "
          "up to about 70 percent, a clearly marked green target zone between about 62 and 74 percent of the width with "
          "a small label \"Target 68–72\", red segments at the far right end. Scale labels under the meter \"40\", \"60\", "
          "\"80\", \"100\".",
          "cx: 0.585, cy: 0.380, w: 0.790, h: 0.420", "Main card below the header, full content width."),
        L("Row of three small readout tiles with equal widths. Tile 1: muted label \"Noise floor\", monospace value "
          "\"31.2 dB\". Tile 2: muted label \"Signal to noise\", monospace value \"39 dB\" with a green dot and green "
          "text \"Good\". Tile 3: muted label \"Test tone\", an outlined button \"Pause tone\".",
          "cx: 0.585, cy: 0.720, w: 0.790, h: 0.150", "Below the meter card, spanning the same width."),
        bottom("Volume is set"),
    ]


def measure():
    return [
        background(), rail("Measure"),
        header("Measure position 3 of 5", "Small moves around your head let us ignore reflections that only exist at one spot."),
        L("Position diagram card, a top-down schematic drawn only with thin lines and simple shapes: near the top a wide "
          "flat rounded rectangle outline representing a laptop seen from above, labelled \"Laptop\". Below it, a large "
          "circle outline representing the listener's head, labelled \"You\". Five small numbered circles around the head "
          "position: \"1\" at the center, \"2\" to the left, \"3\" to the right, \"4\" toward the laptop, \"5\" behind. "
          "Circles 1 and 2 are filled muted with tiny checkmarks, circle 3 is filled amber accent with a thin accent ring "
          "around it, circles 4 and 5 are hollow outlines. Below the diagram a one-line instruction: "
          "\"Place the mic about 15 cm to the right of your head, at ear height.\"",
          "cx: 0.440, cy: 0.500, w: 0.500, h: 0.700", "Left part of the main content area below the header."),
        L("Status card. At the top, muted label \"Progress\" and a slim horizontal progress bar 40 percent filled with "
          "accent, with monospace text \"2 of 5 positions\". Middle: a small flat line plot titled \"Last sweep\" showing a "
          "single gray frequency response line with no axis labels. Bottom: three small pill chips each with a green "
          "check icon: \"No clipping\", \"Low noise\", \"Consistent\", and an outlined button \"Retake position 2\".",
          "cx: 0.840, cy: 0.500, w: 0.250, h: 0.700", "Right column of the main content area, equal height with the diagram card."),
        bottom("Measure position 3"),
    ]


def review():
    return [
        background(), rail("Review"),
        header("Review your correction", "Laptop speakers · averaged over 5 positions", advanced=True),
        L("Main frequency-response plot card: a flat rounded rectangle containing a measurement graph. Above the graph, "
          "a small segmented control with three options \"Left\", \"Right\", \"Both\" where \"Both\" is selected, and a "
          "legend on the right with three entries: a thick muted gray line \"Measured\", a dashed neutral line "
          "\"Target\", and a solid accent line \"Predicted\". " + PLOT_RULES + " Plotted data: the gray measured curve "
          "rises from very low at the left, has a broad bump around 300 Hz, a dip near 3 kHz and jagged peaks above "
          "5 kHz; the dashed target is a nearly flat horizontal line just below 0 dB; the solid accent predicted curve is "
          "clearly visible and follows the dashed target closely from 150 Hz to 20 kHz, smooth, staying within 1 dB of "
          "it. The region left of 150 Hz is lightly shaded with the small label \"Below speaker range · not corrected\".",
          "cx: 0.445, cy: 0.465, w: 0.510, h: 0.650", "Below the header, left part of the main content area."),
        L("Controls column card with exactly four control groups stacked vertically, hairline dividers between groups. "
          "Group 1: label \"Target\", a full-width dropdown showing \"Nearfield\", then a slider row: label \"Bass\" left, "
          "monospace value \"+2.0 dB\" right, slider track beneath; then a slider row: label \"Tilt\" left, value "
          "\"−0.5 dB/oct\" right, slider beneath. Group 2: slider row label \"Max boost\" left, value \"6 dB\" right, "
          "slider beneath. Group 3: slider row label \"Correct up to\" left, value \"16 kHz\" right, slider beneath. "
          "Group 4: label \"Latency\", a three-option segmented control \"0 ms\", \"Medium\", \"Full\" with \"0 ms\" "
          "selected, and a small muted note \"Best for games and calls\".",
          "cx: 0.850, cy: 0.465, w: 0.240, h: 0.650", "Right column, top-aligned and equal in height with the plot card."),
        L("Summary readout strip, a slim flat rounded rectangle with four evenly spaced readouts, each a small muted label "
          "above a monospace value: \"Deviation\" with \"±4.8 → ±0.9 dB\", \"Filters\" with \"8 of 10\", \"Preamp\" with "
          "\"−5.6 dB\", \"Delay\" with \"L 0.00 · R 0.12 ms\".",
          "cx: 0.585, cy: 0.850, w: 0.790, h: 0.080", "Below the plot card and controls column, spanning both."),
        bottom("Continue to Export"),
    ]


def export():
    rows = [
        ("Linux", [("PipeWire", "10 PEQ · per-channel", "±0.9 dB", True),
                   ("EasyEffects", "PEQ + convolver", "±0.4 dB", True)]),
        ("Windows", [("Equalizer APO", "Unlimited PEQ · per-channel", "±0.9 dB", False)]),
        ("Universal", [("GraphicEQ", "31-band", "±1.4 dB", False),
                       ("Generic PEQ text", "10 PEQ", "±0.9 dB", True)]),
    ]
    txt = []
    for group, items in rows:
        its = []
        for name, cons, err, on in items:
            its.append(f"a row with a {'checked accent' if on else 'unchecked'} checkbox, name \"{name}\", muted "
                       f"constraint text \"{cons}\", and on the right a small monospace pill badge \"{err}\"")
        txt.append(f"group heading \"{group}\" in small muted uppercase, followed by " + "; ".join(its))
    return [
        background(), rail("Export"),
        header("Export your correction", "Pick where you'll use it. We write the files and show you how to install them."),
        L("Target list card, rows separated by hairlines, in this order: " + ". Then ".join(txt) + ".",
          "cx: 0.440, cy: 0.480, w: 0.500, h: 0.680", "Left part of the main content area below the header."),
        L("Options card with three stacked sections. Section \"Channels\": a segmented control \"Per-channel\", "
          "\"Global\", \"Linked\" with \"Linked\" selected, and a muted note \"Separate bass, shared treble\". Section "
          "\"Latency\": monospace value \"0 ms\". Section \"Save to\": a monospace path field \"~/Speaker Profiles/laptop\" "
          "with a small outlined \"Change\" button.",
          "cx: 0.840, cy: 0.480, w: 0.250, h: 0.680", "Right column, equal height with the target list card."),
        bottom("Export 3 targets"),
    ]


def verify():
    return [
        background(), rail("Verify"),
        header("Did it work?", "We re-measured with your correction turned on."),
        L("Verdict banner card: a large green circle check icon, the bold text \"Matches the prediction within 0.6 dB\" "
          "and a muted line \"Your correction is active and doing what we expected.\"",
          "cx: 0.585, cy: 0.200, w: 0.790, h: 0.130", "Full-width banner directly below the header."),
        L("Frequency-response plot card. Legend at the top right with three entries: a thick muted gray line \"Before\", "
          "a dashed amber line \"Predicted\", and a solid cyan-blue line \"Verified\". " + PLOT_RULES + " Plotted data: "
          "the gray before curve is uneven with a bump around 300 Hz and jagged peaks above 5 kHz; the dashed amber "
          "predicted curve is nearly flat; the solid cyan-blue verified curve sits almost exactly on the predicted curve "
          "with tiny wiggles.",
          "cx: 0.585, cy: 0.540, w: 0.790, h: 0.500", "Below the verdict banner, full content width."),
        L("Summary readout strip with three evenly spaced readouts, each a small muted label above a monospace value: "
          "\"Before\" with \"±4.8 dB\", \"After\" with \"±1.0 dB\", \"Positions checked\" with \"2\".",
          "cx: 0.585, cy: 0.860, w: 0.790, h: 0.070", "Below the plot card."),
        bottom("Done"),
    ]


def home():
    sessions = [
        ("Laptop speakers", "laptop", "Today · 2 channels", "PipeWire, EasyEffects"),
        ("Desk monitors", "desktop monitor", "Nov 28 · 2 channels", "Equalizer APO"),
        ("Living room", "two floorstanding speakers", "Nov 12 · 2 channels + sub", "CamillaDSP"),
    ]
    rows = "; ".join(
        f'row {n + 1}: a small line icon of a {ic}, name "{nm}" in semibold, muted monospace "{dt}", muted text '
        f'"Exported to {ex}", and on the right two small outlined buttons "Open" and "Export again"'
        for n, (nm, ic, dt, ex) in enumerate(sessions))
    return [
        background(), rail(None),
        header("Speaker Profiler", "Measure your speakers once. Export the correction anywhere."),
        L("Large call-to-action card: a flat rounded card with a 2 px amber border, a large microphone line icon on the "
          "left, the title \"New measurement\" in 18 px semibold, the muted line \"About 10 minutes with a "
          "measurement mic\", and a filled amber button \"Start\" on the right.",
          "cx: 0.585, cy: 0.240, w: 0.790, h: 0.160", "Directly below the header, full content width."),
        L("Recent sessions card titled \"Recent sessions\" with a muted hint on the right \"Drop a session file "
          "anywhere to open it\". Below, three rows separated by hairlines: " + rows + ".",
          "cx: 0.585, cy: 0.610, w: 0.790, h: 0.480", "Below the call-to-action card, full content width."),
        L("Bottom bar separated by a hairline: on the left muted text \"Version 0.1\", in the middle a small gray status "
          "dot and muted text \"No microphone connected\". No primary button.",
          "cx: 0.585, cy: 0.955, w: 0.830, h: 0.070", "Bottom of the main content area."),
    ]


SCREENS = dict(home=home, scenario=scenario, devices=devices, check=check, level=level, measure=measure,
               review=review, export=export, verify=verify)

if __name__ == "__main__":
    for theme, t in THEMES.items():
        for name, fn in SCREENS.items():
            layers = fn()
            layers[0]["color_specs"] = t["colors"]
            p = {"canvas_settings": {"aspect_ratio": "16:9, 2560 × 1440 px",
                                     "ambient_lighting": "None; flat screen UI with even, neutral rendering.",
                                     "image_style": f"{EGUI_RULES} {t['style']} {COLOR_DISCIPLINE}"},
                 "layers": layers}
            (OUT / f"screen-{name}-{theme}.json").write_text(json.dumps(p, indent=2, ensure_ascii=False))
    print("ok")
