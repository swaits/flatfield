//! The words and rows the Measure page shows about the loop.

use super::*;

/// "150 Hz", "2.5 kHz".
#[must_use]
pub fn hz_words(f: f64) -> String {
    if f >= 1_000.0 {
        let k = f / 1_000.0;
        if k >= 10.0 {
            format!("{k:.0} kHz")
        } else {
            format!("{k:.1} kHz")
        }
    } else {
        format!("{f:.0} Hz")
    }
}

/// The live status line: what is happening now, in real terms. `status` is the live
/// sweep status (`None` before the first event).
#[must_use]
pub fn status_line(
    view: &LoopView,
    status: Option<&crate::spots::SpotStatus>,
    spot: &str,
) -> String {
    let round = view.rounds + 1;
    let sweep = status.filter(|s| s.countdown_s.is_none() && !s.target.is_empty());
    match &view.work {
        // Measuring with no sweep or sum going on: just starting, or just done.
        Work::Idle if view.rounds == 0 => format!("{spot} · getting ready"),
        Work::Idle => format!("{spot} · finishing"),
        Work::Sweeping => match sweep {
            Some(s) if s.analyzing => format!(
                "{spot} · round {round} · {} · analysing the sweep",
                speaker_name(&s.target)
            ),
            Some(s) => match s.freq_hz {
                Some(hz) => format!(
                    "{spot} · round {round} · {} · sweep {}",
                    speaker_name(&s.target),
                    hz_words(hz)
                ),
                None => format!(
                    "{spot} · round {round} · {} · timing chirp",
                    speaker_name(&s.target)
                ),
            },
            None => format!("{spot} · round {round} · starting"),
        },
        Work::Combining { rounds } => format!(
            "Separating harmonics and combining {rounds} round{} per speaker…",
            if *rounds == 1 { "" } else { "s" }
        ),
        Work::Solving { speakers, spots } => format!(
            "Solving the correction: {speakers} speaker{} across {spots} spot{}…",
            if *speakers == 1 { "" } else { "s" },
            if *spots == 1 { "" } else { "s" }
        ),
    }
}

/// A speaker played `d` dB off what was predicted around `hz`. Short enough to
/// read whole in the note's lines on a phone-width window.
#[must_use]
pub fn mismatch_note(speaker: &str, hz: f64, d: f64) -> String {
    format!(
        "{speaker}, around {}: {:.1} dB {} than predicted. It may strain or rattle \
         there, so Flatfield uses how it really plays.",
        hz_words(hz),
        d.abs(),
        if d < 0.0 { "quieter" } else { "louder" }
    )
}

/// The rounds ran out with the bands at `unsteady` (Hz, rising) still moving:
/// named when few, counted with their range when many.
#[must_use]
pub fn gave_up_note(rounds: usize, unsteady: &[f64]) -> String {
    let which = match unsteady {
        [first, .., last] if unsteady.len() > 3 => format!(
            "{} bands from {} to {}",
            unsteady.len(),
            hz_words(*first),
            hz_words(*last)
        ),
        few => few
            .iter()
            .map(|&f| hz_words(f))
            .collect::<Vec<_>>()
            .join(", "),
    };
    format!(
        "Stopped after {rounds} rounds: {which} still varied over {STEADY_DB} dB (noise, \
         or the mic moved), so less certain there."
    )
}

/// The longest headline [`status_line`] makes.
pub const LONGEST_HEADLINE: &str =
    "Spot 8 of 8 · round 8 · All speakers together · analysing the sweep";

/// The longest progress line [`progress_wordings`] starts from.
pub const LONGEST_PROGRESS: &str = "Sweep 100% · 10 s left in this sweep · about 5 min 59 s left in \
     this round · 7 rounds done · 22 of 22 bands settled · 31 bands still getting closer";

/// The progress line, fullest wording first: the sweep playing now, the rounds
/// done, the bands settled, the bands still getting closer. Shorter wordings drop
/// the band counts, then say the times in fewer words.
#[must_use]
pub fn progress_wordings(view: &LoopView, sweep: &str) -> Vec<String> {
    let mut facts = Vec::new();
    if view.rounds > 0 {
        facts.push(format!(
            "{} round{} done",
            view.rounds,
            if view.rounds == 1 { "" } else { "s" }
        ));
    }
    let steady = view.steady_line();
    if !steady.is_empty() {
        facts.push(steady);
    }
    if view.pushing > 0 {
        facts.push(format!(
            "{} band{} still getting closer",
            view.pushing,
            if view.pushing == 1 { "" } else { "s" }
        ));
    }
    let short = sweep
        .replace(" left in this sweep", " left")
        .replace(" left in this round", " left in round");
    let join = |first: &str, rest: &[String]| {
        std::iter::once(first)
            .chain(rest.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    // Narrow screens drop the band counts before the sweep's own time left.
    let rounds: Vec<String> = facts.iter().take(1).cloned().collect();
    vec![
        join(sweep, &facts),
        join(&short, &facts),
        join(&short, &facts[..facts.len().min(2)]),
        join(&short, &rounds),
    ]
}

/// Lines to hold for a status text `width` wide: one where even its `longest`
/// wording fits on one, else two. It depends on the width alone, so nothing below
/// moves as the words change.
#[must_use]
pub fn status_rows(ui: &egui::Ui, style: &egui::TextStyle, longest: &str, width: f32) -> usize {
    let text = ui.painter().layout_no_wrap(
        longest.to_string(),
        style.resolve(ui.style()),
        Color32::WHITE,
    );
    if text.size().x <= width { 1 } else { 2 }
}

/// Paint in `slot` the first of `wordings` (fullest first) that reads whole in
/// `rows` wrapped lines; the fullest wording shows on hover.
pub fn status_text(
    ui: &mut egui::Ui,
    slot: Rect,
    wordings: &[String],
    style: &egui::TextStyle,
    color: Color32,
    rows: usize,
) {
    let font = style.resolve(ui.style());
    let lay = |text: &String| {
        let mut job =
            egui::text::LayoutJob::simple(text.clone(), font.clone(), color, slot.width());
        job.wrap.max_rows = rows;
        ui.painter().layout_job(job)
    };
    let mut shown = (String::new(), lay(&String::new()));
    for w in wordings {
        shown = (w.clone(), lay(w));
        if !shown.1.elided {
            break;
        }
    }
    let (text, galley) = shown;
    let spare = (slot.height() - rows as f32 * ui.text_style_height(style)).max(0.0);
    ui.painter()
        .galley(slot.min + vec2(0.0, spare / 2.0), galley, color);
    let resp = ui.interact(
        slot,
        ui.scope_id().with(("status_text", style)),
        Sense::hover(),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text.clone()));
    if let Some(full) = wordings.first().filter(|f| **f != text) {
        resp.on_hover_text(full);
    }
}

/// The progress row under the status line: how far the sweep playing now is,
/// `(fraction, words, mic peak dBFS)`. "42% · 5 s left in this sweep · about 14 s
/// left in this round".
#[must_use]
pub fn sweep_progress_row(
    status: Option<&crate::spots::SpotStatus>,
    measuring: bool,
) -> (f64, String, Option<f64>) {
    let Some(s) = status.filter(|_| measuring) else {
        return (0.0, "No sweep playing".to_string(), None);
    };
    if s.countdown_s.is_some() {
        return (
            0.0,
            "Sweep starts after the countdown".to_string(),
            s.mic_peak_dbfs,
        );
    }
    match s.sweep_left_s {
        Some(left) if s.freq_hz.is_some() => {
            let mut words = format!(
                "Sweep {:.0}% · {} left in this sweep",
                (s.sweep_progress * 100.0).clamp(0.0, 100.0),
                seconds_words(left)
            );
            if s.spot_left_s > left + 0.5 {
                words.push_str(&format!(
                    " · about {} left in this round",
                    seconds_words(s.spot_left_s)
                ));
            }
            (s.sweep_progress.clamp(0.0, 1.0), words, s.mic_peak_dbfs)
        }
        _ if s.target.is_empty() => (0.0, "Getting ready…".to_string(), s.mic_peak_dbfs),
        _ => (0.0, "Between sweeps".to_string(), s.mic_peak_dbfs),
    }
}

/// "5 s", "1 min 10 s".
#[must_use]
pub fn seconds_words(s: f64) -> String {
    let s = s.max(0.0).ceil() as u64;
    if s >= 60 {
        format!("{} min {} s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

/// How loud the mic hears the sound, in plain words: "quiet", "good", "too loud".
#[must_use]
pub fn mic_words(peak_dbfs: Option<f64>) -> &'static str {
    match peak_dbfs {
        None => "—",
        Some(db) if db > -6.0 => "too loud",
        Some(db) if db < -50.0 => "quiet",
        Some(_) => "good",
    }
}

/// A small mic level meter: "Mic", a bar (silence to the loudest the mic takes) and
/// a plain word. Warns in colour near the top (close to distorting).
pub fn mic_meter(ui: &mut egui::Ui, tokens: &Tokens, peak_dbfs: Option<f64>, width: f32) {
    let words = mic_words(peak_dbfs).to_string();
    ui.allocate_ui_with_layout(
        vec2(width, 20.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.add_sized(
                vec2(56.0, 16.0),
                egui::Label::new(
                    RichText::new(words)
                        .text_style(egui::TextStyle::Small)
                        .color(tokens.text_muted),
                ),
            );
            let bar_w = (width - 56.0 - 30.0 - 16.0).max(20.0);
            let (rect, _) = ui.allocate_exact_size(vec2(bar_w, 8.0), Sense::hover());
            ui.painter().rect_filled(rect, 3.0, tokens.surface_input);
            if let Some(db) = peak_dbfs {
                let frac = ((db + 60.0) / 60.0).clamp(0.0, 1.0) as f32;
                let fill = Rect::from_min_size(rect.min, vec2(rect.width() * frac, rect.height()));
                let color = if db > -6.0 { tokens.warn } else { tokens.ok };
                ui.painter().rect_filled(fill, 3.0, color);
            }
            ui.label(
                RichText::new("Mic")
                    .text_style(egui::TextStyle::Small)
                    .color(tokens.text_muted),
            );
        },
    );
}
