//! Frequency-response analysis for display and `egui_plot` rendering.
//!
//! Computes FDW (`FdwParams::nearfield()`), variable smoothing, and applies
//! optional microphone calibration (`Calibration::apply_db`), then caches the
//! log-frequency `PlotPoint` series so each UI frame draws with zero DSP work.

use crate::theme::Tokens;
use egui::{Color32, FontId, RichText, Stroke};
use egui_plot::{
    AxisHints, GridInput, GridMark, HoverPosition, Line, Plot, PlotPoint, PlotPoints, Span,
};
use flatfield_cal::Calibration;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::fdw::{FdwParams, fdw_response_with_params};
use flatfield_dsp::response::log_grid;
use flatfield_dsp::smoothing;
use std::ops::RangeInclusive;

const MAJOR_TICKS_HZ: &[f64] = &[
    20.0, 50.0, 100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0, 20_000.0,
];
const MINOR_TICKS_HZ: &[f64] = &[
    30.0, 40.0, 60.0, 70.0, 80.0, 90.0, 300.0, 400.0, 600.0, 700.0, 800.0, 900.0, 3_000.0, 4_000.0,
    6_000.0, 7_000.0, 8_000.0, 9_000.0,
];

/// Cached frequency-response curve ready for zero-allocation per-frame plotting.
#[derive(Clone, Debug)]
pub struct MeasuredCurve {
    pub freqs_hz: Vec<f64>,
    pub uncalibrated_db: Vec<f64>,
    pub points: Vec<PlotPoint>,
    pub y_min: f64,
    pub y_max: f64,
    pub calibrated: bool,
    /// Lowest valid frequency (the sweep's f1). Nothing is drawn below it.
    pub f_lo: f64,
}

/// Lower sweep edge of the laptop/nearfield preset (SPEC §5.1).
pub const NEARFIELD_F1_HZ: f64 = 50.0;

impl MeasuredCurve {
    /// Compute the nearfield-windowed, variable-smoothed response from `ir`,
    /// optionally applying `cal` via [`Calibration::apply_db`].
    ///
    /// Call on a worker thread; `apply_calibration` is sub-millisecond and can
    /// update the cached curve on the UI thread when a cal file is loaded/cleared.
    #[must_use]
    pub fn from_ir(ir: &Ir, cal: Option<&Calibration>) -> Self {
        Self::from_ir_band(ir, cal, NEARFIELD_F1_HZ)
    }

    /// As [`Self::from_ir`], with the sweep's lower edge `f_lo`: the curve and
    /// its y-range only cover `f_lo..20 kHz`, where there is valid data.
    #[must_use]
    pub fn from_ir_band(ir: &Ir, cal: Option<&Calibration>, f_lo: f64) -> Self {
        let freqs_hz = log_grid(20.0, 20_000.0, 48);
        let resp = fdw_response_with_params(
            &ir.samples,
            ir.fs,
            ir.t0,
            &freqs_hz,
            &FdwParams::nearfield(),
        );
        let power: Vec<f64> = resp.iter().map(|c| c.norm_sqr()).collect();
        let smoothed = smoothing::variable(&freqs_hz, &power);
        let uncalibrated_db: Vec<f64> = smoothed
            .iter()
            .map(|&p| 10.0 * p.max(1e-24).log10())
            .collect();

        let mut curve = Self {
            freqs_hz,
            uncalibrated_db,
            points: Vec::new(),
            y_min: -30.0,
            y_max: 10.0,
            calibrated: false,
            f_lo,
        };
        curve.apply_calibration(cal);
        curve
    }

    /// Re-apply (or clear) microphone calibration on the cached smoothed curve.
    pub fn apply_calibration(&mut self, cal: Option<&Calibration>) {
        self.calibrated = cal.is_some();
        self.points.clear();
        self.points.reserve(self.freqs_hz.len());

        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for (&f, &raw) in self.freqs_hz.iter().zip(&self.uncalibrated_db) {
            let db = match cal {
                Some(c) => c.apply_db(f, raw),
                None => raw,
            };
            if f >= self.f_lo {
                self.points.push(PlotPoint::new(f.log10(), db));
                lo = lo.min(db);
                hi = hi.max(db);
            }
        }
        let (y_min, y_max) = auto_y_bounds(lo, hi);
        self.y_min = y_min;
        self.y_max = y_max;
    }
}

/// Fit the y-axis to the curve: 5 dB padding, rounded out to 5 dB, at least 30 dB span.
pub(crate) fn auto_y_bounds(lo: f64, hi: f64) -> (f64, f64) {
    if !lo.is_finite() || !hi.is_finite() {
        return (-30.0, 10.0);
    }
    let mut y_min = ((lo - 5.0) / 5.0).floor() * 5.0;
    let mut y_max = ((hi + 5.0) / 5.0).ceil() * 5.0;
    let span = y_max - y_min;
    if span < 30.0 {
        let pad = ((30.0 - span) * 0.5 / 5.0).ceil() * 5.0;
        y_min -= pad;
        y_max += pad;
    }
    (y_min, y_max)
}

pub(crate) fn format_freq_tick(mark: GridMark, _range: &RangeInclusive<f64>) -> String {
    let f = 10.0_f64.powf(mark.value);
    for &major in MAJOR_TICKS_HZ {
        if (f - major).abs() / major < 0.015 {
            return if major >= 1_000.0 {
                format!("{}k", (major / 1_000.0).round() as u32)
            } else {
                format!("{}", major.round() as u32)
            };
        }
    }
    String::new()
}

pub(crate) fn log_x_spacer(_input: GridInput) -> Vec<GridMark> {
    let mut marks = Vec::with_capacity(MAJOR_TICKS_HZ.len() + MINOR_TICKS_HZ.len());
    for &f in MAJOR_TICKS_HZ {
        marks.push(GridMark {
            value: f.log10(),
            step_size: 1.0,
        });
    }
    for &f in MINOR_TICKS_HZ {
        marks.push(GridMark {
            value: f.log10(),
            step_size: 0.1,
        });
    }
    marks
}

pub(crate) fn format_db_tick(mark: GridMark, _range: &RangeInclusive<f64>) -> String {
    if mark.step_size >= 10.0 {
        format!("{:.0}", mark.value)
    } else {
        String::new()
    }
}

/// Y labels closer than this fraction of the axis span to the top or bottom
/// edge are not drawn (see [`db_y_spacer`]).
const EDGE_LABEL_FRACTION: f64 = 0.06;

pub(crate) fn db_y_spacer(input: GridInput) -> Vec<GridMark> {
    let span = (input.bounds.1 - input.bounds.0).abs();
    let major = if span > 55.0 {
        20.0
    } else if span <= 25.0 {
        5.0
    } else {
        10.0
    };
    let minor = if span > 55.0 { 10.0 } else { 5.0 };
    let edge = span * EDGE_LABEL_FRACTION;
    let lo = (input.bounds.0 / minor).floor() as i64;
    let hi = (input.bounds.1 / minor).ceil() as i64;
    let mut marks = Vec::new();
    for k in lo..=hi {
        let val = k as f64 * minor;
        let is_major = (val % major).abs() < 1e-6;
        // A label on the very top or bottom edge sticks out of the plot by
        // half its height and runs into the card title above and the x-axis
        // numbers below: the edge lines get a grid line but no label.
        let on_edge = (val - input.bounds.0).abs() < edge || (input.bounds.1 - val).abs() < edge;
        marks.push(GridMark {
            value: val,
            step_size: if on_edge {
                1.0
            } else if is_major {
                major
            } else {
                minor
            },
        });
    }
    marks
}

/// One labelled line on a response plot.
pub struct Series<'a> {
    pub name: &'a str,
    pub curve: &'a MeasuredCurve,
    pub color: Color32,
}

/// Render the frequency-response `egui_plot` card content.
pub fn draw_response_plot(ui: &mut egui::Ui, tokens: &Tokens, curve: &MeasuredCurve, height: f32) {
    draw_response_plot_multi(
        ui,
        tokens,
        &[Series {
            name: "Measured",
            curve,
            color: tokens.data_measured,
        }],
        height,
    );
}

/// Render several curves on one log-frequency plot; the y range covers all.
pub fn draw_response_plot_multi(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    series: &[Series<'_>],
    height: f32,
) {
    let y_min = series
        .iter()
        .map(|s| s.curve.y_min)
        .fold(f64::INFINITY, f64::min);
    let y_max = series
        .iter()
        .map(|s| s.curve.y_max)
        .fold(f64::NEG_INFINITY, f64::max);
    let (y_min, y_max) = if y_min.is_finite() && y_max.is_finite() {
        (y_min, y_max)
    } else {
        (-30.0, 10.0)
    };
    let f_lo = series.first().map_or(20.0, |s| s.curve.f_lo);
    let x_lo = 20.0_f64.log10();
    let x_hi = 20_000.0_f64.log10();

    let x_axis = AxisHints::new_x()
        .label(
            RichText::new("Frequency (Hz)")
                .size(12.0)
                .color(tokens.text_muted),
        )
        .formatter(format_freq_tick)
        .tick_label_color(tokens.text_muted)
        .tick_label_font(FontId::proportional(12.0))
        .label_spacing(8.0..=16.0);
    let y_axis = AxisHints::new_y()
        .label(RichText::new("dB").size(12.0).color(tokens.text_muted))
        .formatter(format_db_tick)
        .tick_label_color(tokens.text_muted)
        .tick_label_font(FontId::proportional(12.0))
        .label_spacing(8.0..=14.0);

    // Ensure plot frame & grid lines match Studio Graphite hairlines.
    ui.scope(|ui| {
        let visuals = ui.visuals_mut();
        visuals.extreme_bg_color = tokens.surface_card;
        // `egui_plot` derives grid-line color from `visuals.text_color()`.
        let grid_alpha = if tokens.dark_mode { 200 } else { 255 };
        visuals.override_text_color = Some(Color32::from_rgba_unmultiplied(
            tokens.border.r(),
            tokens.border.g(),
            tokens.border.b(),
            grid_alpha,
        ));
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, tokens.border);

        Plot::new("flatfield_measured_plot")
            .height(height)
            .show_background(false)
            .show_grid(true)
            .x_grid_spacer(log_x_spacer)
            .y_grid_spacer(db_y_spacer)
            .custom_x_axes(vec![x_axis])
            .custom_y_axes(vec![y_axis])
            .allow_scroll(false)
            .allow_drag(false)
            .allow_zoom(false)
            .allow_boxed_zoom(false)
            .allow_double_click_reset(false)
            .label_formatter(|pos| {
                let value = match pos {
                    HoverPosition::NearDataPoint { position, .. }
                    | HoverPosition::Elsewhere { position } => position,
                };
                let freq = 10.0_f64.powf(value.x);
                if freq >= 1_000.0 {
                    Some(format!("{:.2} kHz\n{:+.1} dB", freq / 1_000.0, value.y))
                } else {
                    Some(format!("{:.0} Hz\n{:+.1} dB", freq, value.y))
                }
            })
            .show(ui, |plot_ui| {
                plot_ui.set_plot_bounds_x(x_lo..=x_hi);
                plot_ui.set_plot_bounds_y(y_min..=y_max);
                if f_lo > 20.0 {
                    plot_ui.span(
                        Span::new("", x_lo..=f_lo.log10())
                            .fill(tokens.data_excluded)
                            .border_width(0.0),
                    );
                }
                for s in series {
                    plot_ui.line(
                        Line::new(s.name, PlotPoints::Borrowed(&s.curve.points))
                            .color(s.color)
                            .width(2.0),
                    );
                }
            });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use flatfield_cal::Calibration;
    use flatfield_dsp::deconv::Ir;

    #[test]
    fn curve_applies_calibration_and_covers_f1_to_20k() {
        let mut h = vec![0.0; 48_000];
        h[4800] = 1.0;
        let ir = Ir {
            samples: h,
            fs: 48_000.0,
            t0: 4800.0,
        };
        let mut curve = MeasuredCurve::from_ir(&ir, None);
        assert!(!curve.calibrated);
        // Nothing is drawn below the sweep's f1.
        let first = 10.0_f64.powf(curve.points.first().unwrap().x);
        assert!((50.0..52.0).contains(&first), "{first}");
        assert!((10.0_f64.powf(curve.points.last().unwrap().x) - 20_000.0).abs() < 1e-3);

        let y_uncal_1k = curve
            .points
            .iter()
            .min_by(|a, b| {
                (10.0_f64.powf(a.x) - 1_000.0)
                    .abs()
                    .total_cmp(&(10.0_f64.powf(b.x) - 1_000.0).abs())
            })
            .unwrap()
            .y;

        let cal = Calibration::parse("20 3.0\n20000 3.0\n").unwrap();
        curve.apply_calibration(Some(&cal));
        assert!(curve.calibrated);
        let y_cal_1k = curve
            .points
            .iter()
            .min_by(|a, b| {
                (10.0_f64.powf(a.x) - 1_000.0)
                    .abs()
                    .total_cmp(&(10.0_f64.powf(b.x) - 1_000.0).abs())
            })
            .unwrap()
            .y;
        assert!(((y_uncal_1k - 3.0) - y_cal_1k).abs() < 1e-9);
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::{GridInput, auto_y_bounds, db_y_spacer};

    /// No y label sits on the top or bottom edge of the plot, where it
    /// would overlap the card title or the x-axis numbers.
    #[test]
    fn no_y_label_on_the_plot_edges() {
        for (lo, hi) in [(-80.0, 0.0), (-50.0, 10.0), (-35.0, 5.0), (-90.0, 10.0)] {
            let marks = db_y_spacer(GridInput {
                bounds: (lo, hi),
                base_step_size: 1.0,
            });
            let span = hi - lo;
            for m in marks.iter().filter(|m| m.step_size >= 10.0) {
                assert!(
                    m.value - lo > span * 0.05 && hi - m.value > span * 0.05,
                    "label {} on the edge of {lo}..{hi}",
                    m.value
                );
            }
            assert!(marks.iter().any(|m| m.step_size >= 10.0), "{lo}..{hi}");
        }
    }

    #[test]
    fn y_axis_fits_curve_with_padding_and_min_span() {
        // A 12 dB-wide curve gets the 30 dB minimum span around it.
        let (lo, hi) = auto_y_bounds(-10.0, 2.0);
        assert!(hi - lo >= 30.0 && lo <= -15.0 && hi >= 7.0, "{lo} {hi}");
        assert!(hi - lo <= 40.0, "{lo} {hi}");
        // A wide curve is padded by 5 dB, not squashed into -80..+20.
        let (lo, hi) = auto_y_bounds(-42.0, 3.0);
        assert_eq!((lo, hi), (-50.0, 10.0));
    }
}
