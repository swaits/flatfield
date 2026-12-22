//! Microphone calibration files: parsing, validation and correction curves.
//!
//! A calibration file describes how a specific microphone's response deviates from
//! flat, as a table of `freq_hz -> dB` rows (optionally with a phase column). The
//! table is interpolated linearly in log-frequency and held constant outside the
//! measured range.

/// One row of a calibration file: a frequency, its magnitude deviation in dB and,
/// when the file carries a phase column, the phase deviation in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CalPoint {
    /// Frequency in Hz. Positive and finite, strictly increasing across a file.
    pub freq_hz: f64,
    /// Magnitude deviation in dB at `freq_hz`.
    pub db: f64,
    /// Phase deviation in degrees at `freq_hz`, when the file provides one.
    pub phase_deg: Option<f64>,
}

impl CalPoint {
    /// Builds a magnitude-only point.
    #[must_use]
    pub fn new(freq_hz: f64, db: f64) -> Self {
        Self {
            freq_hz,
            db,
            phase_deg: None,
        }
    }

    /// Builds a point with a phase column.
    #[must_use]
    pub fn with_phase(freq_hz: f64, db: f64, phase_deg: f64) -> Self {
        Self {
            freq_hz,
            db,
            phase_deg: Some(phase_deg),
        }
    }
}

/// The miniDSP microphone a calibration file belongs to, read from its serial number.
///
/// The serial's first digits are the only reliable sign: UMIK-1 serials start `70` or
/// `71` (7000461, 7076138, 7103946), UMIK-2 serials start `81` (8199999). Whether the
/// header carries an `AGain` field is no sign at all: public UMIK-1 files exist both
/// with it (`Sens Factor =4.758dB, AGain =18dB, SERNO: 7076138`) and without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicModel {
    Umik1,
    Umik2,
}

/// A parsed microphone calibration file.
///
/// `raw_text` is the file exactly as supplied (BOM and CRLF included), so a
/// measurement session can embed a byte-identical copy of what was used.
#[derive(Debug, Clone, PartialEq)]
pub struct Calibration {
    /// Sensitivity in dB, from a `Sens Factor` header field.
    ///
    /// Informational: it converts a relative level into an absolute SPL estimate for
    /// the level step. Correction itself is always relative.
    pub sens_factor_db: Option<f64>,
    /// Analog gain in dB, from an `AGain` header field (some UMIK-2 files).
    pub again_db: Option<f64>,
    /// Microphone serial number, from a `SERNO` header field.
    pub serial: Option<String>,
    /// Calibration rows, ascending in frequency, at least two of them.
    pub points: Vec<CalPoint>,
    /// The input text, unmodified.
    pub raw_text: String,
}

/// Maximum calibration file size accepted before allocating (4 MiB).
pub const MAX_CAL_BYTES: usize = 4 * 1024 * 1024;
/// Maximum frequency rows accepted in one calibration file.
pub const MAX_CAL_POINTS: usize = 65_536;

/// Why a calibration file could not be parsed.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum CalError {
    #[error("calibration file is too large to load")]
    TooLarge,
    #[error("calibration file is not valid UTF-8")]
    Utf8(#[from] std::str::Utf8Error),
    #[error("calibration file contains no data rows")]
    NoDataPoints,
    #[error("calibration file needs at least 2 data rows, found {found}")]
    TooFewPoints { found: usize },
    #[error(
        "line {line}: frequency {freq_hz} Hz is not above the previous {previous_hz} Hz; \
         rows must ascend"
    )]
    NonIncreasing {
        line: usize,
        freq_hz: f64,
        previous_hz: f64,
    },
    #[error("line {line}: {column} is not a finite number")]
    NonFinite { line: usize, column: &'static str },
    #[error("line {line}: frequency {freq_hz} Hz must be positive")]
    NonPositiveFrequency { line: usize, freq_hz: f64 },
    #[error("line {line}: expected 2 or 3 numeric columns, got `{text}`")]
    MalformedRow { line: usize, text: String },
    #[error(
        "line {line}: can't tell how `{text}` is split. Use one separator per row (tabs or \
         spaces, or commas) and a dot for decimals, with every value filled in"
    )]
    AmbiguousRow { line: usize, text: String },
}

impl Calibration {
    /// Parses a calibration file from text.
    ///
    /// Accepts miniDSP UMIK-1/UMIK-2 files (a quoted header such as
    /// `"Sens Factor =-1.378dB, AGain =18dB, SERNO: 7103946"` followed by rows) and
    /// generic headerless files. Rows may be whitespace-, tab- or comma-separated and
    /// carry `freq dB` or `freq dB phase`. A UTF-8 BOM, CRLF line endings, blank
    /// lines and lines starting with `*`, `#` or `;` are ignored.
    ///
    /// Unknown header keys are ignored; known keys whose value cannot be read are
    /// left empty rather than rejected, because they are informational.
    pub fn parse(text: &str) -> Result<Self, CalError> {
        if text.len() > MAX_CAL_BYTES {
            return Err(CalError::TooLarge);
        }
        // The BOM must not be fed to the line parser, but `raw_text` keeps it.
        let body = text.strip_prefix('\u{feff}').unwrap_or(text);

        let mut cal = Self {
            sens_factor_db: None,
            again_db: None,
            serial: None,
            points: Vec::new(),
            raw_text: text.to_owned(),
        };

        for (index, raw_line) in body.lines().enumerate() {
            let line_no = index + 1;
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with(['*', '#', ';']) {
                continue;
            }

            if let Some(rest) = line.strip_prefix('"') {
                let header = rest.split('"').next().unwrap_or(rest);
                cal.parse_header(header);
                continue;
            }

            let point = parse_row(line, line_no)?;
            if let Some(previous) = cal.points.last()
                && point.freq_hz <= previous.freq_hz
            {
                return Err(CalError::NonIncreasing {
                    line: line_no,
                    freq_hz: point.freq_hz,
                    previous_hz: previous.freq_hz,
                });
            }
            if cal.points.len() >= MAX_CAL_POINTS {
                return Err(CalError::TooLarge);
            }
            cal.points.push(point);
        }

        match cal.points.len() {
            0 => Err(CalError::NoDataPoints),
            1 => Err(CalError::TooFewPoints { found: 1 }),
            _ => Ok(cal),
        }
    }

    /// Parses a calibration file from raw bytes, rejecting non-UTF-8 or oversized input.
    pub fn parse_bytes(bytes: &[u8]) -> Result<Self, CalError> {
        if bytes.len() > MAX_CAL_BYTES {
            return Err(CalError::TooLarge);
        }
        Self::parse(std::str::from_utf8(bytes)?)
    }

    /// The correction in dB to subtract from a measurement at `freq_hz`.
    ///
    /// A positive value means the microphone reported too much level at that
    /// frequency, so the corrected measurement is *lower*: apply with
    /// [`apply_db`](Self::apply_db), which subtracts. Interpolation is linear in
    /// log-frequency; outside the file's range the end values are held (no
    /// extrapolation).
    ///
    /// A non-finite or non-positive `freq_hz` yields the first point's value.
    #[must_use]
    pub fn correction_db(&self, freq_hz: f64) -> f64 {
        interp_log_linear(&self.points, freq_hz, |point| point.db)
    }

    /// The phase correction in degrees to subtract at `freq_hz`.
    ///
    /// `None` when the file carries no phase column. Rows without a phase column are
    /// skipped, so a partially phased file interpolates across the rows that have one.
    #[must_use]
    pub fn correction_phase_deg(&self, freq_hz: f64) -> Option<f64> {
        let phased: Vec<CalPoint> = self
            .points
            .iter()
            .copied()
            .filter(|point| point.phase_deg.is_some())
            .collect();
        if phased.is_empty() {
            return None;
        }
        Some(interp_log_linear(&phased, freq_hz, |point| {
            point.phase_deg.unwrap_or_default()
        }))
    }

    /// The microphone model, from the serial number's first digits; `None` when the file
    /// has no recognisable serial.
    #[must_use]
    pub fn model(&self) -> Option<MicModel> {
        let serial = self.serial.as_deref()?.trim();
        if serial.starts_with("70") || serial.starts_with("71") {
            Some(MicModel::Umik1)
        } else if serial.starts_with("81") {
            Some(MicModel::Umik2)
        } else {
            None
        }
    }

    /// The mic's sensitivity: RMS dBFS at 94 dB SPL, 1 kHz, when the app can trust it.
    ///
    /// UMIK-2: `Sens Factor` is the sensitivity itself at the gain the file states
    /// (miniDSP's UMIK-2 brief gives -31.9 dBFS at 0 dB gain, about -14 dBFS at 18 dB).
    ///
    /// UMIK-1 and anything unrecognised: `None`, so the level step takes the
    /// uncalibrated path with its stricter margin (frequency correction is unaffected).
    /// The old formula (-18 dBFS plus `Sens Factor`) is not established. Published
    /// UMIK-1 headers differ in `AGain`, in range (-23 to +17 dB) and in what the
    /// figure means, and the public statements disagree with it by about 12 dB:
    /// - REW's author: "the sens factor figure is the rms input level from the mic in
    ///   dBFS when driven by a 94 dB calibrator with the mic input volume set to
    ///   maximum ... the actual OS input volume gain/attenuation needs to be accounted
    ///   for" <https://www.avnirvana.com/threads/umik-1-sensitivity.10637/>
    /// - REW's author: the figure "is the dBFS input reading for 100 dB SPL with the
    ///   input volume set to 100%, which is 24 dB of digital gain", so full scale is
    ///   124 dB minus `Sens Factor`, 12 dB above this app's old reading; reported at
    ///   <https://github.com/danielfcollier/py-umik-base-app/issues/43> (secondhand, with
    ///   the HTS forum source named there; REW's change history, 20 April 2022, notes
    ///   a different volume curve for USB-C units: <https://www.roomeqwizard.com/changehistory.html>)
    /// - miniDSP gives a reference sensitivity per gain for the UMIK-2 only
    ///   (<https://www.minidsp.com/images/documents/miniDSP%20UMIK-2-User%20Manual.pdf>, p. 24)
    ///   and says the 18 dB analog gain has no relation to `Sens Factor`.
    ///
    /// Revisit when a real UMIK-1 and a calibrator confirm a figure.
    #[must_use]
    pub fn sensitivity_dbfs_at_94(&self) -> Option<f64> {
        match self.model()? {
            // Reject implausible headers without losing the frequency curve.
            MicModel::Umik2 => self.sens_factor_db.filter(|db| (-60.0..=-1.0).contains(db)),
            MicModel::Umik1 => None,
        }
    }

    /// Applies this calibration to a measured level: `measured_db - correction_db(f)`.
    ///
    /// This is the sign convention of [`correction_db`](Self::correction_db): the
    /// table records the microphone's own deviation, so it is subtracted.
    #[must_use]
    pub fn apply_db(&self, freq_hz: f64, measured_db: f64) -> f64 {
        measured_db - self.correction_db(freq_hz)
    }

    /// Reads `Key = value` / `Key: value` pairs out of a quoted header line.
    ///
    /// Unknown keys and unreadable values are ignored on purpose: headers vary
    /// between vendors and firmware versions.
    fn parse_header(&mut self, header: &str) {
        for field in header.split(',') {
            let pair = field.split_once('=').or_else(|| field.split_once(':'));
            let Some((key, value)) = pair else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "sens factor" | "sens_factor" | "sensfactor" => {
                    if let Some(db) = parse_db_value(value) {
                        self.sens_factor_db = Some(db);
                    }
                }
                "again" | "a gain" | "again_db" => {
                    if let Some(db) = parse_db_value(value) {
                        self.again_db = Some(db);
                    }
                }
                "serno" | "serial" | "serial number" | "s/n" if !value.is_empty() => {
                    self.serial = Some(value.to_owned());
                }
                _ => {}
            }
        }
    }
}

/// Parses one data row: `freq dB` or `freq dB phase`, separated by whitespace or by
/// commas but never both, with a dot for decimals. A comma next to a space inside a
/// field (`20 -1,25`) or an empty field (`20,,5`) is a line error, never a guess.
fn parse_row(line: &str, line_no: usize) -> Result<CalPoint, CalError> {
    let ambiguous = || CalError::AmbiguousRow {
        line: line_no,
        text: line.to_owned(),
    };
    let fields: Vec<&str> = if line.contains(',') {
        let mut fields: Vec<&str> = line.split(',').map(str::trim).collect();
        while fields.len() > 2 && fields.last().is_some_and(|f| f.is_empty()) {
            fields.pop();
        }
        if fields
            .iter()
            .any(|f| f.is_empty() || f.contains(char::is_whitespace))
        {
            return Err(ambiguous());
        }
        fields
    } else {
        line.split_whitespace().collect()
    };
    if fields.len() < 2 || fields.len() > 3 {
        return Err(CalError::MalformedRow {
            line: line_no,
            text: line.to_owned(),
        });
    }

    let freq_hz = parse_number(fields[0], line_no, "frequency")?;
    let db = parse_number(fields[1], line_no, "dB")?;
    let phase_deg = fields
        .get(2)
        .map(|field| parse_number(field, line_no, "phase"))
        .transpose()?;

    if freq_hz <= 0.0 {
        return Err(CalError::NonPositiveFrequency {
            line: line_no,
            freq_hz,
        });
    }

    Ok(CalPoint {
        freq_hz,
        db,
        phase_deg,
    })
}

fn parse_number(field: &str, line_no: usize, column: &'static str) -> Result<f64, CalError> {
    let value = field.parse::<f64>().map_err(|_| CalError::MalformedRow {
        line: line_no,
        text: field.to_owned(),
    })?;
    if !value.is_finite() {
        return Err(CalError::NonFinite {
            line: line_no,
            column,
        });
    }
    Ok(value)
}

/// Reads a header value such as `-1.378dB` or `18`, dropping a trailing `dB`.
fn parse_db_value(value: &str) -> Option<f64> {
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    let number = if lower.ends_with("db") {
        value[..value.len() - 2].trim()
    } else {
        value
    };
    number.parse::<f64>().ok().filter(|db| db.is_finite())
}

/// Linear interpolation in log-frequency between the surrounding rows, clamped
/// (held, not extrapolated) outside the table.
///
/// `points` must be non-empty and ascending in frequency.
fn interp_log_linear(points: &[CalPoint], freq_hz: f64, value: impl Fn(&CalPoint) -> f64) -> f64 {
    debug_assert!(!points.is_empty(), "calibration has no points");
    let first = &points[0];
    let last = &points[points.len() - 1];

    // NaN has no place on the curve; it clamps to the first row like anything below.
    if freq_hz.is_nan() || freq_hz <= first.freq_hz {
        return value(first);
    }
    if freq_hz >= last.freq_hz {
        return value(last);
    }

    // Number of rows with freq <= freq_hz; in 1..points.len()-1 here.
    let upper = points.partition_point(|point| point.freq_hz <= freq_hz);
    let lower = upper - 1;
    let a = &points[lower];
    let b = &points[upper];
    let t = (freq_hz.ln() - a.freq_hz.ln()) / (b.freq_hz.ln() - a.freq_hz.ln());
    value(a) + (value(b) - value(a)) * t
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Small handwritten fixtures (miniDSP-style and generic), never downloaded.
    const UMIK1: &str = "\
\"Sens Factor =-1.378dB, SERNO: 7103946\"
20\t0.02
100\t0.15
1000\t0.00
20000\t-1.20
";

    fn cal(text: &str) -> Calibration {
        Calibration::parse(text).expect("fixture must parse")
    }

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-12, "{a} != {b}");
    }

    #[test]
    fn parses_umik1_header_and_rows() {
        let c = cal(UMIK1);
        close(c.sens_factor_db.unwrap(), -1.378);
        assert_eq!(c.again_db, None);
        assert_eq!(c.serial.as_deref(), Some("7103946"));
        assert_eq!(c.points.len(), 4);
        close(c.points[1].freq_hz, 100.0);
        close(c.points[1].db, 0.15);
        assert_eq!(c.points[1].phase_deg, None);
    }

    #[test]
    fn parses_umik2_again_header() {
        let text = "\"Sens Factor =-1.378dB, AGain =18dB, SERNO: 7103946\"\n\
                    20 0.0\n\
                    20000 -1.0\n";
        let c = cal(text);
        close(c.again_db.unwrap(), 18.0);
        close(c.sens_factor_db.unwrap(), -1.378);
        assert_eq!(c.serial.as_deref(), Some("7103946"));
    }

    /// UMIK-2: Sens Factor is the sensitivity itself. UMIK-1 and files with no serial:
    /// absolute level is unknown.
    #[test]
    fn sensitivity_follows_the_umik_model() {
        let umik2 = cal("\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 0\n20000 0\n");
        assert_eq!(umik2.model(), Some(MicModel::Umik2));
        assert_eq!(
            umik2.sensitivity_dbfs_at_94().unwrap().to_bits(),
            (-10.75f64).to_bits()
        );
        let umik1 = cal("\"Sens Factor =-1.378dB, SERNO: 7103946\"\n20 0\n20000 0\n");
        assert_eq!(umik1.model(), Some(MicModel::Umik1));
        assert_eq!(umik1.sensitivity_dbfs_at_94(), None);
        for bad in [40.0, 0.0, -100.0] {
            let c = cal(&format!(
                "\"Sens Factor ={bad}dB, AGain =18dB, SERNO: 8199999\"\n20 0\n20000 0\n"
            ));
            assert_eq!(c.sensitivity_dbfs_at_94(), None);
        }
        let generic = cal("20 0\n20000 0\n");
        assert_eq!(generic.sensitivity_dbfs_at_94(), None);
    }

    /// Every public UMIK-1 header found, with and without `AGain`, reads the same: no
    /// absolute level. (Headers from avnirvana.com threads 9763 and 10637, the Impala
    /// manual and other forum posts; an `x` in a serial stands for a hidden digit.)
    #[test]
    fn every_public_umik1_header_reads_the_same_level() {
        let headers = [
            "Sens Factor =4.758dB, AGain =18dB, SERNO: 7076138",
            "Sens Factor =-0.141dB, AGain =18dB, SERNO: 7076138",
            "Sens Factor =-23.07dB, SERNO: 7000461",
            "Sens Factor =17.2699dB, SERNO: 7006808",
            "Sens Factor =-0.015585dB, SERNO: 7037",
            "Sens Factor =4.25dB, SERNO: 7037",
            "Sens Factor =-0.667dB, SERNO: 7103946",
            "Sens Factor =-0.837dB, AGain =18dB, SERNO: 7123456",
        ];
        for header in headers {
            let c = cal(&format!("\"{header}\"\n20 0\n20000 0\n"));
            assert_eq!(c.model(), Some(MicModel::Umik1), "{header}");
            assert_eq!(c.sensitivity_dbfs_at_94(), None, "{header}");
        }
        // A UMIK-2 header is still read as one, with or without the gain field's help.
        let c = cal("\"Sens Factor =-10.58dB, AGain =18dB, SERNO: 8104xxx\"\n20 0\n20000 0\n");
        assert_eq!(c.sensitivity_dbfs_at_94(), Some(-10.58));
    }

    /// DSP-19: a row that can be read two ways is refused with its line number, never
    /// turned into a different correction.
    #[test]
    fn ambiguous_rows_are_refused_with_the_line() {
        for (text, line) in [
            ("20 0.0\n1000 1,75\n", 2),    // decimal comma beside a space
            ("20 -1,25\n1000 0.0\n", 1),   // read as -1 dB and 25 degrees before
            ("20,,5\n1000,,7\n", 1),       // missing magnitudes
            ("20,0.5\n1000,,7\n", 2),      // missing magnitude
            ("20\t-1,25\n1000\t0.0\n", 1), // decimal comma in a tab file
        ] {
            let err = Calibration::parse(text).unwrap_err();
            assert!(
                matches!(err, CalError::AmbiguousRow { line: l, .. } if l == line),
                "{text:?} -> {err:?}"
            );
            assert!(
                err.to_string().starts_with(&format!("line {line}:")),
                "{err}"
            );
        }
    }

    /// Real miniDSP files and ordinary CSV keep loading.
    #[test]
    fn plain_csv_and_trailing_commas_still_load() {
        let c = cal("20, -1.25, 10\n1000,1.75,\n20000 , 0.5\n");
        assert_eq!(c.points.len(), 3);
        close(c.points[0].db, -1.25);
        assert_eq!(c.points[1].phase_deg, None);
    }

    #[test]
    fn tolerates_bom_crlf_blank_lines_and_comments() {
        let text = "\u{feff}\"Sens Factor =-1.378dB, SERNO: 7103946\"\r\n\
                    * miniDSP comment\r\n\
                    \r\n\
                    # hash comment\r\n\
                    ; semicolon comment\r\n\
                    20\t0.0\r\n\
                    1000\t0.5\r\n";
        let c = cal(text);
        assert_eq!(c.points.len(), 2);
        assert_eq!(c.serial.as_deref(), Some("7103946"));
        assert_eq!(c.raw_text.as_bytes(), text.as_bytes());
    }

    #[test]
    fn parses_three_columns_with_phase() {
        let text = "\"Sens Factor =-1.0dB\"\n\
                    20 0.0 -2.5\n\
                    1000 0.5 1.5\n";
        let c = cal(text);
        assert_eq!(c.points[0].phase_deg, Some(-2.5));
        assert_eq!(c.points[1].phase_deg, Some(1.5));
    }

    #[test]
    fn parses_whitespace_tabs_and_csv_rows() {
        let text = "\"Sens Factor =0.0dB\"\n\
                    20,0.0\n\
                    200 , -0.5 , 3.5\n\
                    2000\t0.25\n";
        let c = cal(text);
        assert_eq!(c.points.len(), 3);
        close(c.points[1].db, -0.5);
        assert_eq!(c.points[1].phase_deg, Some(3.5));
    }

    #[test]
    fn parses_generic_headerless_file() {
        let c = cal("20 0.0\n20000 1.0\n");
        assert_eq!(c.sens_factor_db, None);
        assert_eq!(c.again_db, None);
        assert_eq!(c.serial, None);
        assert_eq!(c.points.len(), 2);
    }

    #[test]
    fn ignores_unknown_header_keys_and_reads_known_ones() {
        let c =
            cal("\"Vendor = ACME, Sens Factor =+0.5dB, Firmware: 3, SERNO: 42\"\n20 0\n20000 0\n");
        close(c.sens_factor_db.unwrap(), 0.5);
        assert_eq!(c.serial.as_deref(), Some("42"));
        assert_eq!(c.again_db, None);
    }

    #[test]
    fn unreadable_header_value_is_left_empty() {
        // Informational fields must not make an otherwise good file unusable.
        let c = cal("\"Sens Factor = n/a, SERNO: 7\"\n20 0\n20000 0\n");
        assert_eq!(c.sens_factor_db, None);
        assert_eq!(c.serial.as_deref(), Some("7"));
    }

    #[test]
    fn interpolation_is_exact_at_points() {
        let c = cal(UMIK1);
        close(c.correction_db(20.0), 0.02);
        close(c.correction_db(100.0), 0.15);
        close(c.correction_db(1000.0), 0.0);
        close(c.correction_db(20000.0), -1.20);
    }

    #[test]
    fn interpolation_is_linear_in_log_frequency() {
        let c = cal("10 0.0\n1000 6.0\n");
        // log10(100) is halfway between log10(10) and log10(1000).
        close(c.correction_db(100.0), 3.0);
        // log10(10 * sqrt(10)) is a quarter of the way.
        close(c.correction_db(10.0 * 10f64.sqrt()), 1.5);
    }

    #[test]
    fn clamps_outside_the_measured_range() {
        let c = cal("50 1.0\n1000 2.0\n");
        close(c.correction_db(1.0), 1.0);
        close(c.correction_db(0.0), 1.0);
        close(c.correction_db(40000.0), 2.0);
    }

    #[test]
    fn phase_interpolates_and_is_absent_without_a_phase_column() {
        let c = cal("100 0.0 0.0\n10000 0.0 90.0\n");
        close(c.correction_phase_deg(1000.0).unwrap(), 45.0);
        close(c.correction_phase_deg(100.0).unwrap(), 0.0);
        // Clamped like magnitude.
        close(c.correction_phase_deg(10.0).unwrap(), 0.0);

        let magnitude_only = cal("20 0.0\n20000 0.0\n");
        assert_eq!(magnitude_only.correction_phase_deg(1000.0), None);
    }

    #[test]
    fn phase_interpolation_skips_rows_without_phase() {
        let c = cal("100 0.0 0.0\n500 0.0\n10000 0.0 90.0\n");
        close(c.correction_phase_deg(1000.0).unwrap(), 45.0);
    }

    #[test]
    fn apply_db_subtracts_the_correction() {
        // Positive correction: the mic reads high, so the corrected level drops.
        let c = cal("100 6.0\n1000 6.0\n");
        close(c.apply_db(200.0, 80.0), 74.0);
        // Negative correction: the mic reads low, so the corrected level rises.
        let c = cal("100 -3.0\n1000 -3.0\n");
        close(c.apply_db(500.0, 80.0), 83.0);
    }

    #[test]
    fn error_no_data_rows() {
        let err = Calibration::parse("\"Sens Factor =0.0dB\"\n* nothing here\n").unwrap_err();
        assert_eq!(err, CalError::NoDataPoints);
        assert_eq!(err.to_string(), "calibration file contains no data rows");
        assert_eq!(Calibration::parse("").unwrap_err(), CalError::NoDataPoints);
    }

    #[test]
    fn error_fewer_than_two_points() {
        let err = Calibration::parse("1000 0.0\n").unwrap_err();
        assert_eq!(err, CalError::TooFewPoints { found: 1 });
        assert!(err.to_string().contains("at least 2 data rows"));
    }

    #[test]
    fn error_non_increasing_frequencies() {
        let err = Calibration::parse("100 0.0\n100 0.5\n").unwrap_err();
        assert_eq!(
            err,
            CalError::NonIncreasing {
                line: 2,
                freq_hz: 100.0,
                previous_hz: 100.0
            }
        );
        let err = Calibration::parse("1000 0.0\n20 0.0\n").unwrap_err();
        assert!(matches!(err, CalError::NonIncreasing { line: 2, .. }));
        assert!(err.to_string().contains("must ascend"));
    }

    #[test]
    fn error_nan_and_infinite_values() {
        assert_eq!(
            Calibration::parse("20 0.0\nNaN 0.0\n").unwrap_err(),
            CalError::NonFinite {
                line: 2,
                column: "frequency"
            }
        );
        assert_eq!(
            Calibration::parse("20 NaN\n100 0.0\n").unwrap_err(),
            CalError::NonFinite {
                line: 1,
                column: "dB"
            }
        );
        assert_eq!(
            Calibration::parse("20 0.0 0.0\n100 0.0 inf\n").unwrap_err(),
            CalError::NonFinite {
                line: 2,
                column: "phase"
            }
        );
    }

    #[test]
    fn error_non_positive_frequency() {
        assert_eq!(
            Calibration::parse("0 0.0\n100 0.0\n").unwrap_err(),
            CalError::NonPositiveFrequency {
                line: 1,
                freq_hz: 0.0
            }
        );
        assert!(matches!(
            Calibration::parse("-20 0.0\n100 0.0\n").unwrap_err(),
            CalError::NonPositiveFrequency { .. }
        ));
    }

    #[test]
    fn error_malformed_rows() {
        assert_eq!(
            Calibration::parse("20 0.0 0.0 0.0\n100 0.0\n").unwrap_err(),
            CalError::MalformedRow {
                line: 1,
                text: "20 0.0 0.0 0.0".to_owned()
            }
        );
        assert!(matches!(
            Calibration::parse("20 abc\n100 0.0\n").unwrap_err(),
            CalError::MalformedRow { line: 1, .. }
        ));
        assert!(matches!(
            Calibration::parse("20 0.0\n100\n").unwrap_err(),
            CalError::MalformedRow { line: 2, .. }
        ));
    }

    #[test]
    fn raw_text_round_trip_is_byte_identical() {
        let text =
            "\u{feff}\"Sens Factor =-1.378dB, SERNO: 7103946\"\r\n20\t0.0\r\n20000\t-1.0\r\n";
        let c = cal(text);
        assert_eq!(c.raw_text.as_bytes(), text.as_bytes());
        assert_eq!(c.raw_text, text);
    }

    #[test]
    fn parse_bytes_accepts_utf8_and_rejects_other_encodings() {
        let c = Calibration::parse_bytes(UMIK1.as_bytes()).unwrap();
        assert_eq!(c.points.len(), 4);
        assert!(matches!(
            Calibration::parse_bytes(&[0x80, 0xff]),
            Err(CalError::Utf8(_))
        ));
    }

    #[test]
    fn non_finite_or_non_positive_frequency_clamps_to_first_point() {
        let c = cal(UMIK1);
        close(c.correction_db(f64::NAN), 0.02);
        close(c.correction_db(-5.0), 0.02);
        close(c.correction_db(0.0), 0.02);
        let phased = cal("20 0.5 -10\n20000 -1 20\n");
        close(phased.correction_phase_deg(f64::NAN).unwrap(), -10.0);
    }

    #[test]
    fn huge_calibration_file_is_rejected() {
        let mut big = String::with_capacity(5 * 1024 * 1024);
        for i in 1..=300_000 {
            big.push_str(&format!("{i} 0.0\n"));
        }
        assert!(Calibration::parse(&big).is_err());
        assert!(Calibration::parse_bytes(big.as_bytes()).is_err());
    }
}
