//! The subwoofer: the setup question, the reminder while measuring, and the check
//! that a declared subwoofer was really playing (owner 2026-12-04: "Just need to make
//! sure people include their sub when they measure and don't try to do a sub only and
//! non sub only measurement.").

use crate::plot::PlotPoint;
use crate::spots::SpotMeasurement;
use crate::theme::Tokens;
use egui::RichText;
use flatfield_audio::spot::TOGETHER_LABEL;
use flatfield_dsp::smoothing;
use flatfield_dsp::target::{MID_BAND_HZ, lf_cutoff_hz};

/// The setup question.
pub const QUESTION: &str = "Is there a subwoofer?";
/// What setup states for a home theater, which is not asked.
pub const ASSUMED: &str = "Subwoofer: yes. Flatfield assumes a home theater has one.";
/// Shown on Level and Measure when there is a subwoofer.
pub const REMINDER: &str = "Leave your subwoofer on and at its usual volume. Measure everything \
                            together — never the sub alone or the speakers alone.";

/// With a subwoofer playing, every spot's bass must reach at least this low, Hz. The
/// low end is the solver's own rule (SPEC §7.2: where the smoothed response falls 6 dB
/// below the mid band, skipping narrow dips). Subwoofers play to 40 Hz and below;
/// speakers on a desk or in a car without one usually give up between 60 and 150 Hz.
/// The sweep starts at 50 Hz, so a lower limit could not be told apart from full
/// range; 60 Hz keeps a quarter octave clear of that edge. Speakers that reach 60 Hz
/// on their own can't be told apart from a subwoofer this way.
pub const DEEP_BASS_HZ: f64 = 60.0;
/// A spot whose low end is more than this factor (one octave) above the deepest
/// spot's lost its deep bass: the subwoofer was switched off or changed part way. Less
/// than an octave between spots is ordinary for bass in a room.
pub const SPOT_SPREAD_RATIO: f64 = 2.0;

/// One spot's low end, Hz: from the average power of its speakers' own sweeps (the
/// all-together sweep repeats them), 1/3-octave smoothed, by the solver's rule. `None`
/// without data over the mid band. The bottom of the measured range when the bass
/// never falls away.
#[must_use]
pub fn spot_low_end_hz(m: &SpotMeasurement) -> Option<f64> {
    let speakers: Vec<&[PlotPoint]> = m
        .curves
        .iter()
        .filter(|c| c.label != TOGETHER_LABEL)
        .map(|c| c.curve.points.as_slice())
        .collect();
    let first = speakers.first()?;
    let n = speakers.iter().map(|s| s.len()).min()?;
    let freqs: Vec<f64> = first[..n].iter().map(|p| 10f64.powf(p.x)).collect();
    let power: Vec<f64> = (0..n)
        .map(|i| {
            speakers
                .iter()
                // Too quiet to measure (NaN): not shown to play there.
                .map(|s| {
                    if s[i].y.is_nan() {
                        0.0
                    } else {
                        10f64.powf(s[i].y / 10.0)
                    }
                })
                .sum::<f64>()
                / speakers.len() as f64
        })
        .collect();
    let mid: Vec<f64> = freqs
        .iter()
        .zip(&power)
        .filter(|(f, _)| (MID_BAND_HZ.0..=MID_BAND_HZ.1).contains(*f))
        .map(|(_, p)| 10.0 * p.max(1e-24).log10())
        .collect();
    if mid.is_empty() {
        return None;
    }
    let anchor = mid.iter().sum::<f64>() / mid.len() as f64;
    let third: Vec<f64> = smoothing::fractional_octave(&freqs, &power, 3.0)
        .iter()
        .map(|p| 10.0 * p.max(1e-24).log10())
        .collect();
    Some(lf_cutoff_hz(&freqs, &third, anchor))
}

/// Spots where a declared subwoofer does not seem to have played.
#[derive(Clone, Debug, PartialEq)]
pub struct MissingSub {
    /// Index (0-based) and low end, Hz, of each such spot, in spot order.
    pub spots: Vec<(usize, f64)>,
    /// The spot with the deepest bass, when it does have deep bass: the others lost it.
    pub deepest: Option<(usize, f64)>,
}

/// The check over every measured spot's low end (`None`: not measured).
#[must_use]
pub fn missing_sub(low_ends: &[Option<f64>]) -> Option<MissingSub> {
    let measured: Vec<(usize, f64)> = low_ends
        .iter()
        .enumerate()
        .filter_map(|(i, l)| l.map(|l| (i, l)))
        .collect();
    let deepest = measured
        .iter()
        .copied()
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    let spots: Vec<(usize, f64)> = measured
        .into_iter()
        .filter(|&(_, l)| l > DEEP_BASS_HZ || l > SPOT_SPREAD_RATIO * deepest.1)
        .collect();
    (!spots.is_empty()).then(|| MissingSub {
        deepest: spots.iter().all(|s| s.0 != deepest.0).then_some(deepest),
        spots,
    })
}

impl MissingSub {
    /// The spot to offer measuring again.
    #[must_use]
    pub fn spot(&self) -> usize {
        self.spots[0].0
    }

    /// What was found, in plain words.
    #[must_use]
    pub fn words(&self) -> String {
        let (spot, low) = self.spots[0];
        let n = spot + 1;
        let also = match self.spots.len() - 1 {
            0 => String::new(),
            1 => format!(" (spot {} too)", self.spots[1].0 + 1),
            k => format!(" ({k} more spots too)"),
        };
        match self.deepest {
            Some((d, _)) => format!(
                "Spot {n}{also} has much less deep bass than spot {} (it stops near {low:.0} Hz). \
                 Was the subwoofer off? Measure it again with the sub on, or carry on.",
                d + 1
            ),
            None => format!(
                "Spot {n}{also} has no deep bass (it stops near {low:.0} Hz). Is the subwoofer \
                 on? Measure it again with the sub on, or carry on."
            ),
        }
    }
}

/// "Is there a subwoofer?" with Yes and No; the answer when one was just clicked.
pub fn question(ui: &mut egui::Ui, tokens: &Tokens, answer: Option<bool>) -> Option<bool> {
    let mut clicked = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(QUESTION).strong().color(tokens.text));
        ui.add_space(crate::theme::SPACE_XS);
        for (yes, label) in [(true, "Yes"), (false, "No")] {
            if ui.radio(answer == Some(yes), label).clicked() {
                clicked = Some(yes);
            }
        }
    });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_sub_rule() {
        assert_eq!(missing_sub(&[None, None]), None);
        assert_eq!(missing_sub(&[Some(35.0), Some(58.0)]), None);
        let none = missing_sub(&[Some(120.0), None, Some(110.0)]).expect("no deep bass");
        assert_eq!(none.spots, vec![(0, 120.0), (2, 110.0)]);
        assert_eq!(none.deepest, None);
        let one = missing_sub(&[Some(35.0), Some(120.0)]).expect("sub went off");
        assert_eq!((one.spot(), one.deepest), (1, Some((0, 35.0))));
        // More than an octave above the deepest, though under the limit.
        let octave = missing_sub(&[Some(25.0), Some(55.0)]).expect("an octave apart");
        assert_eq!(octave.spot(), 1);
        assert_eq!(missing_sub(&[Some(28.0), Some(55.0)]), None);
    }
}
