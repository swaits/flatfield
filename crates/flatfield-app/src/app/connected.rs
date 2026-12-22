//! One value holding the connected audio setup: chosen speakers, microphone,
//! that microphone's calibration, and the level checked with them.
//!
//! A sweep can only be started with a [`ReadyToMeasure`] proof minted by
//! [`Connected::ready_to_measure`]. Changing speakers, microphone, or
//! calibration, unplugging either device, starting a new measurement, or
//! opening a saved session invalidates or detaches the checked level.

use crate::app::{MIN_LEVEL_DBFS, Scenario, level_request_in_bands};
use crate::safe_level::{EAR_LIMIT_SPL, LevelReading, MicTrust, UNCALIBRATED_MARGIN_DB, mic_match};
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{
    DEFAULT_LEVEL_DBFS, DeviceInfo, Instruction, LevelRequest, LevelUpdate, MeasureRequest,
    SinkGain, StopHandle, SweepPreset,
};
use flatfield_cal::{CalStore, Calibration, Orientation, StoredCal, orientation_hint};
use flatfield_session::{CalibrationCopy, CalibrationFile, CalibrationOrientation};

/// Stable identity of an audio device (`DeviceInfo::name`), never a list index.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DeviceId(pub String);

/// Single validity gate for live Level readings (extended by later Level work).
/// Accepts settled readings (`Good` / `BandTooWeak`) with a finite heard SPL, and a
/// `TurnUp` whose reading is already usable (a speaker at full volume that clears the
/// room noise); rejects any other `TurnUp`, `TurnDown`, `RoomTooLoud`, and unheard or
/// missing readings.
#[must_use]
pub fn level_reading_valid(update: &LevelUpdate) -> bool {
    // Only a reading at the measuring level from a sound still playing as asked.
    if !update.digital_dbfs.is_finite() || update.quieter_db != 0.0 || update.ended.is_some() {
        return false;
    }
    update.assessment.as_ref().is_some_and(|a| {
        a.reading_spl.is_some_and(f64::is_finite)
            && match a.instruction {
                Instruction::Good | Instruction::BandTooWeak { .. } => true,
                Instruction::TurnUp { .. } => a.usable,
                Instruction::TurnDown { .. } | Instruction::RoomTooLoud | Instruction::NotHeard => {
                    false
                }
            }
    })
}

/// Why audio cannot start yet for the connected setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotReady {
    OutputVanished(String),
    InputVanished(String),
    BothVanished { output: String, input: String },
    NoOutput,
    NoInput,
    LevelNotChecked,
}

impl NotReady {
    #[must_use]
    pub fn plain_message(&self) -> String {
        match self {
            Self::OutputVanished(n) => {
                format!("{n} was disconnected. Reconnect it, or pick speakers on Connect.")
            }
            Self::InputVanished(n) => {
                format!("{n} was disconnected. Reconnect it, or pick a microphone on Connect.")
            }
            Self::BothVanished { output, input } => format!(
                "{output} and {input} were disconnected. Reconnect them, or pick your speakers \
                 and microphone on Connect."
            ),
            Self::NoOutput => "No speakers are selected. Pick them on the Connect page.".into(),
            Self::NoInput => {
                "No microphone is selected. Plug in your mic or pick one on the Connect page."
                    .into()
            }
            Self::LevelNotChecked => "Check the volume on the Level page before measuring.".into(),
        }
    }
}

const UNKNOWN_MIC: &str = "Unknown microphone. Its frequency correction is used, but not its \
     loudness, so the level stays lower. Check that this file matches it.";
const MIC_MISMATCH: &str =
    "This file is for a different microphone. Only its frequency correction will be used.";

/// Calibration file(s) belonging to the connected microphone.
#[derive(Clone, Debug)]
pub struct MicCalibration {
    pub file_name: String,
    pub cal: Calibration,
    pub stored: Option<StoredCal>,
    serial: Option<String>,
    zero_deg: Option<(String, Calibration)>,
    ninety_deg: Option<(String, Calibration)>,
}

impl MicCalibration {
    fn from_loaded(
        file_name: String,
        cal: Calibration,
        prev: Option<Self>,
        wants_ninety: bool,
    ) -> Self {
        let serial = cal.serial.clone().filter(|s| !s.trim().is_empty());
        let same = serial.is_some()
            && prev.as_ref().and_then(|p| p.serial.as_deref()) == serial.as_deref();
        let (mut zero_deg, mut ninety_deg) = if same {
            prev.map_or((None, None), |p| (p.zero_deg, p.ninety_deg))
        } else {
            (None, None)
        };
        match orientation_hint(&file_name) {
            Orientation::NinetyDeg => ninety_deg = Some((file_name, cal)),
            Orientation::ZeroDeg | Orientation::Unknown => zero_deg = Some((file_name, cal)),
        }
        let chosen = if wants_ninety {
            ninety_deg.as_ref().or(zero_deg.as_ref())
        } else {
            zero_deg.as_ref().or(ninety_deg.as_ref())
        };
        let (active_name, active_cal) = chosen.expect("at least one orientation slot populated");
        Self {
            file_name: active_name.clone(),
            cal: active_cal.clone(),
            stored: None,
            serial,
            zero_deg,
            ninety_deg,
        }
    }

    fn from_stored(entry: &StoredCal, wants_ninety: bool) -> Result<Self, String> {
        let path = entry
            .file_for(wants_ninety)
            .ok_or_else(|| "no calibration file in store entry".to_string())?;
        let cal = Calibration::parse_bytes(&std::fs::read(path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let file_name = path
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        Ok(Self {
            file_name,
            serial: Some(entry.serial.clone()),
            cal,
            stored: Some(entry.clone()),
            zero_deg: None,
            ninety_deg: None,
        })
    }

    fn select_orientation(&mut self, wants_ninety: bool) -> Result<bool, String> {
        let before = self.fingerprint();
        if let Some(entry) = self.stored.clone() {
            let next = Self::from_stored(&entry, wants_ninety)?;
            let changed = next.fingerprint() != before;
            if changed {
                *self = next;
            }
            return Ok(changed);
        }
        let chosen = if wants_ninety {
            self.ninety_deg.as_ref().or(self.zero_deg.as_ref())
        } else {
            self.zero_deg.as_ref().or(self.ninety_deg.as_ref())
        };
        if let Some((name, cal)) = chosen {
            self.file_name = name.clone();
            self.cal = cal.clone();
        }
        Ok(self.fingerprint() != before)
    }

    #[must_use]
    pub fn build_copy(&self, mic_model: String, active_ninety: bool) -> CalibrationCopy {
        if let Some(stored) = &self.stored
            && let Ok(copy) = CalibrationCopy::from_stored(stored, active_ninety)
        {
            return copy;
        }
        if self.zero_deg.is_some() || self.ninety_deg.is_some() {
            let to_file = |(n, c): &(String, Calibration)| CalibrationFile {
                original_name: n.clone(),
                raw_text: c.raw_text.clone(),
            };
            return CalibrationCopy {
                mic_model,
                serial: self.serial.clone(),
                active_orientation: if active_ninety {
                    CalibrationOrientation::NinetyDeg
                } else {
                    CalibrationOrientation::ZeroDeg
                },
                zero_deg: self.zero_deg.as_ref().map(to_file),
                ninety_deg: self.ninety_deg.as_ref().map(to_file),
            };
        }
        CalibrationCopy::from_single(mic_model, &self.file_name, &self.cal, active_ninety)
    }

    #[must_use]
    pub fn line(&self) -> String {
        match &self.stored {
            Some(s) => format!("Using calibration for {} #{}", s.model, s.serial),
            None => format!("Using calibration file {}", self.file_name),
        }
    }

    fn fingerprint(&self) -> u64 {
        self.file_name
            .as_bytes()
            .iter()
            .chain(std::iter::once(&0u8))
            .chain(self.cal.raw_text.as_bytes())
            .fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            })
    }
}

#[derive(Clone, Debug, Default)]
struct DeviceSlot {
    id: Option<DeviceId>,
    plain_name: String,
    card_desc: Option<String>,
    present: bool,
    manual: bool,
}

impl DeviceSlot {
    fn present_id(&self) -> Option<&DeviceId> {
        self.present.then_some(self.id.as_ref()).flatten()
    }
    fn vanished_name(&self) -> Option<&str> {
        (self.id.is_some() && !self.present).then_some(self.plain_name.as_str())
    }
    fn set(&mut self, dev: &DeviceInfo, is_input: bool, manual: bool) {
        self.id = Some(DeviceId(dev.name.clone()));
        self.plain_name = dev.plain_name(is_input);
        self.card_desc.clone_from(&dev.card_desc);
        self.present = true;
        self.manual = manual;
    }
    fn select_manual(&mut self, dev: &DeviceInfo, is_input: bool) -> bool {
        let same = self.id.as_ref().is_some_and(|cur| cur.0 == dev.name);
        self.set(dev, is_input, true);
        !same
    }
    fn reconcile<'a>(
        &mut self,
        devs: &[&'a DeviceInfo],
        is_input: bool,
        auto_pick: impl FnOnce() -> Option<&'a DeviceInfo>,
    ) -> (bool, bool) {
        let Some(id) = self.id.as_ref() else {
            if let Some(d) = auto_pick() {
                self.set(d, is_input, false);
            }
            return (false, false);
        };
        if let Some(d) = devs.iter().find(|d| d.name == id.0) {
            let reconnected = !self.present;
            self.set(d, is_input, self.manual);
            (false, reconnected)
        } else {
            let just_vanished = self.present;
            self.present = false;
            (just_vanished, false)
        }
    }
}

#[derive(Clone, Debug)]
struct CheckedLevel {
    output: DeviceId,
    input: DeviceId,
    cal_key: Option<u64>,
    digital_dbfs: f64,
    setting: Option<LevelUpdate>,
    reading: LevelReading,
    output_volume: Option<SinkGain>,
}

/// Proof that speakers and microphone are connected so the Level test sound may play.
#[derive(Clone, Debug)]
pub struct ReadyForLevel {
    output: DeviceId,
    input: DeviceId,
    cal: Option<Calibration>,
    cal_key: Option<u64>,
    trust: MicTrust,
}

impl ReadyForLevel {
    #[must_use]
    pub fn level_request(&self, bands: Vec<f64>, output_channels: Vec<usize>) -> LevelRequest {
        let mut req = level_request_in_bands(
            self.output.0.clone(),
            self.input.0.clone(),
            0,
            self.cal.as_ref(),
            bands,
            self.trust,
        );
        req.output_channels = output_channels;
        req
    }
}

/// Proof that output, microphone, calibration, and a valid checked level all exist,
/// are currently connected, and agree. Only [`Connected::ready_to_measure`] mints one.
#[derive(Clone, Debug)]
pub struct ReadyToMeasure {
    output: DeviceId,
    input: DeviceId,
    cal: Option<Calibration>,
    digital_dbfs: f64,
    reading: LevelReading,
    output_volume: Option<SinkGain>,
}

impl ReadyToMeasure {
    #[must_use]
    pub fn output_name(&self) -> &str {
        &self.output.0
    }
    #[must_use]
    pub fn calibration(&self) -> Option<&Calibration> {
        self.cal.as_ref()
    }
    #[must_use]
    pub fn digital_dbfs(&self) -> f64 {
        self.digital_dbfs
    }
    #[must_use]
    pub fn reading(&self) -> &LevelReading {
        &self.reading
    }
    #[must_use]
    pub fn output_volume(&self) -> Option<&SinkGain> {
        self.output_volume.as_ref()
    }
    #[must_use]
    pub fn measure_request(&self, preset: SweepPreset, stop: StopHandle) -> MeasureRequest {
        let mut req = MeasureRequest::new(self.output.0.clone(), self.input.0.clone());
        req.level_dbfs = self
            .digital_dbfs
            .clamp(MIN_LEVEL_DBFS, DEFAULT_CEILING_DBFS);
        req.ceiling_dbfs = DEFAULT_CEILING_DBFS;
        req.needs_full_mic_volume = self.reading.calibrated;
        req.preset = preset;
        req.stop = stop;
        req
    }
    #[must_use]
    pub fn close_mic_request(&self, quieter_db: f64, stop: StopHandle) -> MeasureRequest {
        let mut req = self.measure_request(SweepPreset::CloseMic, stop);
        req.level_dbfs = if quieter_db.is_finite() {
            (self.digital_dbfs - quieter_db).max(MIN_LEVEL_DBFS)
        } else {
            f64::NEG_INFINITY
        };
        req
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileOutcome {
    pub vanished_message: Option<String>,
    pub any_vanished: bool,
    pub just_vanished: bool,
    pub reconnected: bool,
    pub level_invalidated: bool,
    pub input_changed: bool,
}

/// One value holding the chosen speakers, microphone, that microphone's
/// calibration, and the level checked with them.
#[derive(Clone, Debug, Default)]
pub struct Connected {
    output: DeviceSlot,
    input: DeviceSlot,
    calibration: Option<MicCalibration>,
    cal_owner: Option<DeviceId>,
    checked_level: Option<CheckedLevel>,
    /// The sound system checks this microphone's volume, so its calibrated
    /// loudness can be trusted ([`flatfield_audio::Backend::checks_mic_volume`]).
    mic_volume_checked: bool,
}

impl Connected {
    /// Note whether the sound system checks the current microphone's volume.
    pub fn set_mic_volume_checked(&mut self, checked: bool) {
        self.mic_volume_checked = checked;
    }
    /// The calibration whose loudness is trusted: only where the mic's volume is checked.
    #[must_use]
    pub fn trusted(&self) -> bool {
        self.mic_trust().is_calibrated()
    }
    /// The one decision on the microphone's loudness (N3).
    fn mic_trust(&self) -> MicTrust {
        MicTrust::decide(
            self.calibration(),
            &self.mic_names(),
            self.mic_volume_checked,
        )
    }
    /// The microphone's own description: its name, then its card's.
    fn mic_names(&self) -> Vec<&str> {
        self.input_name()
            .into_iter()
            .chain(
                self.input
                    .card_desc
                    .as_deref()
                    .filter(|_| self.input_name().is_some()),
            )
            .collect()
    }
    fn mic_match(&self, cal: &Calibration) -> Option<bool> {
        self.mic_names().iter().find_map(|n| mic_match(cal, n))
    }
    fn mic_warning(&self, cal: &Calibration) -> Option<String> {
        match self.mic_match(cal) {
            Some(true) => {
                let other = self
                    .mic_names()
                    .iter()
                    .find_map(|n| crate::safe_level::other_serial(cal, n))?;
                Some(format!(
                    "This file is for microphone {}, this one is {other}. Check that it matches.",
                    cal.serial.as_deref().unwrap_or_default().trim()
                ))
            }
            Some(false) => Some(MIC_MISMATCH.into()),
            None => Some(UNKNOWN_MIC.into()),
        }
    }
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn output_name(&self) -> Option<&str> {
        self.output.present_id().map(|id| id.0.as_str())
    }
    #[must_use]
    pub fn input_name(&self) -> Option<&str> {
        self.input.present_id().map(|id| id.0.as_str())
    }
    #[must_use]
    pub fn vanished_message(&self) -> Option<String> {
        match (self.output.vanished_name(), self.input.vanished_name()) {
            (Some(o), Some(i)) => Some(
                NotReady::BothVanished {
                    output: o.into(),
                    input: i.into(),
                }
                .plain_message(),
            ),
            (Some(o), None) => Some(NotReady::OutputVanished(o.into()).plain_message()),
            (None, Some(i)) => Some(NotReady::InputVanished(i.into()).plain_message()),
            (None, None) => None,
        }
    }
    #[must_use]
    pub fn mic_calibration(&self) -> Option<&MicCalibration> {
        let cur = self.input.present_id()?;
        (self.cal_owner.as_ref() == Some(cur))
            .then_some(self.calibration.as_ref())
            .flatten()
    }
    #[must_use]
    pub fn calibration(&self) -> Option<&Calibration> {
        self.mic_calibration().map(|c| &c.cal)
    }
    #[must_use]
    pub fn calibration_line(&self) -> Option<String> {
        let mic = self.mic_calibration()?;
        self.mic_warning(&mic.cal).or_else(|| Some(mic.line()))
    }
    fn current_cal_key(&self) -> Option<u64> {
        self.mic_calibration().map(MicCalibration::fingerprint)
    }
    fn active_checked_level(&self) -> Option<&CheckedLevel> {
        let (out, inp) = (self.output.present_id()?, self.input.present_id()?);
        let c = self.checked_level.as_ref()?;
        (c.output == *out && c.input == *inp && c.cal_key == self.current_cal_key()).then_some(c)
    }
    #[must_use]
    pub fn has_valid_level(&self) -> bool {
        self.active_checked_level().is_some()
    }
    #[must_use]
    pub fn level_setting(&self) -> Option<&LevelUpdate> {
        self.active_checked_level().and_then(|c| c.setting.as_ref())
    }
    #[must_use]
    pub fn level_dbfs(&self) -> f64 {
        self.active_checked_level()
            .map_or(DEFAULT_LEVEL_DBFS, |c| c.digital_dbfs)
    }
    fn require_devices(&self) -> Result<(DeviceId, DeviceId), NotReady> {
        match (self.output.vanished_name(), self.input.vanished_name()) {
            (Some(o), Some(i)) => {
                return Err(NotReady::BothVanished {
                    output: o.into(),
                    input: i.into(),
                });
            }
            (Some(o), None) => return Err(NotReady::OutputVanished(o.into())),
            (None, Some(i)) => return Err(NotReady::InputVanished(i.into())),
            (None, None) => {}
        }
        let output = self
            .output
            .present_id()
            .cloned()
            .ok_or(NotReady::NoOutput)?;
        let input = self.input.present_id().cloned().ok_or(NotReady::NoInput)?;
        Ok((output, input))
    }
    pub fn ready_for_level(&self) -> Result<ReadyForLevel, NotReady> {
        let (output, input) = self.require_devices()?;
        Ok(ReadyForLevel {
            output,
            input,
            cal: self.calibration().cloned(),
            cal_key: self.current_cal_key(),
            trust: self.mic_trust(),
        })
    }
    /// Whether what `heard` was played on is still the chosen, connected pair and
    /// calibration.
    pub(crate) fn still_selected(&self, heard: &ReadyForLevel) -> bool {
        self.require_devices()
            .is_ok_and(|(out, inp)| out == heard.output && inp == heard.input)
            && self.current_cal_key() == heard.cal_key
    }
    pub fn ready_to_measure(&self) -> Result<ReadyToMeasure, NotReady> {
        let (output, input) = self.require_devices()?;
        let checked = self
            .active_checked_level()
            .ok_or(NotReady::LevelNotChecked)?;
        Ok(ReadyToMeasure {
            output,
            input,
            cal: self.calibration().cloned(),
            digital_dbfs: checked.digital_dbfs,
            reading: checked.reading.clone(),
            output_volume: checked.output_volume.clone(),
        })
    }
    pub fn clear_level(&mut self) {
        self.checked_level = None;
    }
    pub fn record_level(&mut self, update: LevelUpdate) -> Result<(), NotReady> {
        let (output, input) = self.require_devices()?;
        if !level_reading_valid(&update) {
            return Err(NotReady::LevelNotChecked);
        }
        let reading = LevelReading::from_update(&update, self.trusted());
        let digital_dbfs = update
            .digital_dbfs
            .clamp(MIN_LEVEL_DBFS, DEFAULT_CEILING_DBFS);
        self.checked_level = Some(CheckedLevel {
            output,
            input,
            cal_key: self.current_cal_key(),
            digital_dbfs,
            setting: Some(update),
            reading,
            output_volume: None,
        });
        Ok(())
    }
    pub fn accept_assumed_reading(&mut self, reading: LevelReading) -> Result<(), NotReady> {
        let (output, input) = self.require_devices()?;
        let limit = EAR_LIMIT_SPL
            - if reading.calibrated {
                0.0
            } else {
                UNCALIBRATED_MARGIN_DB
            };
        let ok = !reading.bands.is_empty()
            && reading
                .bands
                .iter()
                .all(|(_, spl)| spl.is_finite() && *spl <= limit + 1e-9);
        if !ok {
            return Err(NotReady::LevelNotChecked);
        }
        let digital_dbfs = self
            .active_checked_level()
            .map_or(DEFAULT_LEVEL_DBFS, |c| c.digital_dbfs);
        self.checked_level = Some(CheckedLevel {
            output,
            input,
            cal_key: self.current_cal_key(),
            digital_dbfs,
            setting: None,
            reading,
            output_volume: None,
        });
        Ok(())
    }
    pub fn set_checked_output_volume(&mut self, output_volume: Option<SinkGain>) {
        if self.active_checked_level().is_some()
            && let Some(c) = &mut self.checked_level
        {
            c.output_volume = output_volume;
        }
    }
    pub fn set_checked_level_dbfs(&mut self, dbfs: f64) {
        if !dbfs.is_finite() {
            self.clear_level();
        } else if self.active_checked_level().is_some()
            && let Some(c) = &mut self.checked_level
        {
            c.digital_dbfs = dbfs.clamp(MIN_LEVEL_DBFS, DEFAULT_CEILING_DBFS);
        }
    }
    pub fn clear_all_devices(&mut self) {
        self.output.present = false;
        self.input.present = false;
    }
    pub fn select_output(&mut self, dev: &DeviceInfo) -> bool {
        let changed = self.output.select_manual(dev, false);
        if changed {
            self.checked_level = None;
        }
        changed
    }
    pub fn select_input(&mut self, dev: &DeviceInfo) -> bool {
        let changed = self.input.select_manual(dev, true);
        if changed {
            self.calibration = None;
            self.cal_owner = None;
            self.checked_level = None;
        }
        changed
    }
    pub fn on_scenario_changed(
        &mut self,
        scenario: Scenario,
        devices: &[DeviceInfo],
        wants_ninety: bool,
    ) -> (bool, Option<String>) {
        let mut changed = false;
        if !self.output.manual && self.output.vanished_name().is_none() {
            let outputs: Vec<&DeviceInfo> = devices.iter().filter(|d| d.is_output).collect();
            let prev = self.output.present_id().cloned();
            match auto_pick_output(&outputs, scenario) {
                Some(d) => self.output.set(d, false, false),
                None => self.output = DeviceSlot::default(),
            }
            if self.output.present_id() != prev.as_ref() {
                self.checked_level = None;
                changed = true;
            }
        }
        let err = match self.apply_orientation(wants_ninety) {
            Ok(c) => {
                changed |= c;
                None
            }
            Err(e) => Some(e),
        };
        (changed, err)
    }
    pub fn apply_orientation(&mut self, wants_ninety: bool) -> Result<bool, String> {
        let Some(cur) = self.input.present_id().cloned() else {
            return Ok(false);
        };
        if self.cal_owner.as_ref() != Some(&cur) {
            return Ok(false);
        }
        let Some(cal) = self.calibration.as_mut() else {
            return Ok(false);
        };
        let changed = cal.select_orientation(wants_ninety)?;
        if changed {
            self.checked_level = None;
        }
        Ok(changed)
    }
    pub fn load_calibration(
        &mut self,
        file_name: &str,
        bytes: &[u8],
        store: Option<&CalStore>,
        mic_model: Option<&str>,
        wants_ninety: bool,
    ) -> Result<Option<String>, String> {
        let cal = Calibration::parse_bytes(bytes)
            .map_err(|err| format!("Couldn't load calibration file ({file_name}): {err}"))?;
        let cur_in = self.input.present_id().cloned().ok_or_else(|| {
            "Connect a microphone before loading its calibration file.".to_string()
        })?;
        let prev = (self.cal_owner.as_ref() == Some(&cur_in))
            .then(|| self.calibration.take())
            .flatten();
        let mut warning = self.mic_warning(&cal);
        let store = store.filter(|_| self.mic_match(&cal) != Some(false));
        let loaded = if let (Some(store), Some(model)) = (store, mic_model) {
            match store.save(model, file_name, &cal) {
                Ok(entry) => {
                    MicCalibration::from_stored(&entry, wants_ninety).unwrap_or_else(|e| {
                        warning = Some(format!(
                            "Couldn't read the stored calibration for {} #{} ({e}).",
                            entry.model, entry.serial
                        ));
                        MicCalibration::from_loaded(file_name.into(), cal, prev, wants_ninety)
                    })
                }
                Err(e) => {
                    warning = Some(format!(
                        "Couldn't keep a copy of the calibration file ({e}). It is in use for \
                         now; load it again next time."
                    ));
                    MicCalibration::from_loaded(file_name.into(), cal, prev, wants_ninety)
                }
            }
        } else {
            MicCalibration::from_loaded(file_name.into(), cal, prev, wants_ninety)
        };
        self.calibration = Some(loaded);
        self.cal_owner = Some(cur_in);
        self.checked_level = None;
        Ok(warning)
    }
    pub fn use_stored(
        &mut self,
        entry: &StoredCal,
        store: Option<&CalStore>,
        wants_ninety: bool,
    ) -> Result<(), String> {
        let Some(cur_in) = self.input.present_id().cloned() else {
            return Ok(());
        };
        let loaded = MicCalibration::from_stored(entry, wants_ninety).map_err(|err| {
            format!(
                "Couldn't read the stored calibration for {} #{} ({err}). Load the file again.",
                entry.model, entry.serial
            )
        })?;
        if let Some(store) = store {
            let _ = store.touch(entry);
        }
        let changed = self.current_cal_key() != Some(loaded.fingerprint());
        self.calibration = Some(loaded);
        self.cal_owner = Some(cur_in);
        if changed {
            self.checked_level = None;
        }
        Ok(())
    }
    pub fn clear_calibration(&mut self) {
        if self.calibration.is_some() {
            self.calibration = None;
            self.cal_owner = None;
            self.checked_level = None;
        }
    }
    pub fn load_stored_for_connected_mic(
        &mut self,
        store: Option<&CalStore>,
        mic_model: Option<&str>,
        wants_ninety: bool,
    ) -> (Vec<StoredCal>, Option<String>) {
        let (Some(store), Some(model)) = (store, mic_model) else {
            return (Vec::new(), None);
        };
        let entries = store.find(model);
        let already = self
            .mic_calibration()
            .and_then(|c| c.stored.as_ref())
            .is_some_and(|s| s.model == model);
        let err = if !already && self.mic_calibration().is_none() {
            entries
                .first()
                .and_then(|e| self.use_stored(e, Some(store), wants_ninety).err())
        } else if already {
            self.apply_orientation(wants_ninety).err()
        } else {
            None
        };
        (entries, err)
    }
    pub fn reconcile(
        &mut self,
        devices: &[DeviceInfo],
        old_inputs: &[String],
        scenario: Scenario,
        is_playing: bool,
    ) -> ReconcileOutcome {
        let outputs: Vec<&DeviceInfo> = devices.iter().filter(|d| d.is_output).collect();
        let inputs: Vec<&DeviceInfo> = devices.iter().filter(|d| d.is_input).collect();
        let had_valid = self.has_valid_level();
        let prev_in = self.input.present_id().cloned();
        let (out_v, out_r) = self
            .output
            .reconcile(&outputs, false, || auto_pick_output(&outputs, scenario));
        let (in_v, in_r) = self
            .input
            .reconcile(&inputs, true, || auto_pick_input(&inputs));
        let in_is_umik = self
            .input
            .present_id()
            .and_then(|id| inputs.iter().find(|d| d.name == id.0))
            .is_some_and(|d| d.is_measurement_mic);
        if !is_playing
            && !in_is_umik
            && self.input.vanished_name().is_none()
            && !self.input.manual
            && let Some(umik) = inputs
                .iter()
                .find(|d| d.is_measurement_mic && !old_inputs.iter().any(|n| n == &d.name))
        {
            self.input.set(umik, true, false);
            self.calibration = None;
            self.cal_owner = None;
            self.checked_level = None;
        }
        let vanished_message = self.vanished_message();
        ReconcileOutcome {
            any_vanished: vanished_message.is_some(),
            vanished_message,
            just_vanished: out_v || in_v,
            reconnected: out_r || in_r,
            level_invalidated: had_valid && !self.has_valid_level(),
            input_changed: self.input.present_id() != prev_in.as_ref(),
        }
    }
}

fn auto_pick_output<'a>(outputs: &[&'a DeviceInfo], scenario: Scenario) -> Option<&'a DeviceInfo> {
    if scenario == Scenario::Laptop {
        return outputs
            .iter()
            .find(|d| d.plain_name(false) == "Built-in speakers")
            .or_else(|| outputs.iter().find(|d| d.is_default_output))
            .or_else(|| outputs.first())
            .copied();
    }
    if let Some(def) = outputs.iter().find(|d| d.is_default_output) {
        return Some(*def);
    }
    if outputs.len() == 1 {
        return Some(outputs[0]);
    }
    let non_builtin: Vec<&DeviceInfo> = outputs
        .iter()
        .copied()
        .filter(|d| d.plain_name(false) != "Built-in speakers")
        .collect();
    match non_builtin.len() {
        1 => Some(non_builtin[0]),
        0 => outputs.first().copied(),
        _ => None,
    }
}

fn auto_pick_input<'a>(inputs: &[&'a DeviceInfo]) -> Option<&'a DeviceInfo> {
    inputs
        .iter()
        .find(|d| d.is_measurement_mic)
        .or_else(|| inputs.iter().find(|d| d.is_default_input))
        .or_else(|| inputs.first())
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flatfield_audio::StreamConfigDesc;
    use flatfield_dsp::level::LevelAssessment;

    fn make_dev(
        name: &str,
        desc: &str,
        input: bool,
        output: bool,
        default_out: bool,
        umik: bool,
    ) -> DeviceInfo {
        DeviceInfo {
            name: name.into(),
            is_input: input,
            is_output: output,
            is_default_input: false,
            is_default_output: default_out,
            is_measurement_mic: umik,
            default_input_config: input.then(|| StreamConfigDesc {
                channels: 2,
                sample_rate: 48_000,
                sample_format: "I32".into(),
            }),
            default_output_config: output.then(|| StreamConfigDesc {
                channels: 2,
                sample_rate: 48_000,
                sample_format: "F32".into(),
            }),
            supported_sample_rates: vec![48_000],
            max_channels: 2,
            card_desc: Some(desc.into()),
        }
    }

    fn update_with(instruction: Instruction, reading_spl: Option<f64>) -> LevelUpdate {
        LevelUpdate {
            bands: vec![1_000.0],
            noise_spl: vec![30.0],
            level_spl: vec![reading_spl],
            t_s: 2.0,
            assessment: Some(LevelAssessment {
                instruction,
                reading_spl,
                bands: Vec::new(),
                usable: true,
            }),
            digital_dbfs: -11.0,
            quieter_db: 0.0,
            ended: None,
        }
    }

    #[test]
    fn level_reading_valid_accepts_usable_and_rejects_too_loud_or_unheard() {
        let mut invalid = update_with(Instruction::Good, Some(70.0));
        assert!(level_reading_valid(&invalid));
        invalid.digital_dbfs = f64::INFINITY;
        assert!(!level_reading_valid(&invalid));
        assert!(level_reading_valid(&update_with(
            Instruction::BandTooWeak {
                band_hz: 63.0,
                loudest_hz: 1_000.0,
            },
            Some(70.0),
        )));
        // At full volume and short of the target, but clear of the noise: may continue.
        let mut quiet = update_with(Instruction::TurnUp { by_db: 5.0 }, Some(60.0));
        assert!(level_reading_valid(&quiet));
        if let Some(a) = &mut quiet.assessment {
            a.usable = false;
        }
        assert!(!level_reading_valid(&quiet));
        assert!(!level_reading_valid(&update_with(
            Instruction::TurnDown { by_db: 30.0 },
            Some(100.0),
        )));
        assert!(!level_reading_valid(&update_with(
            Instruction::RoomTooLoud,
            None,
        )));
        assert!(!level_reading_valid(&update_with(Instruction::Good, None)));
        let mut no_assess = update_with(Instruction::Good, Some(70.0));
        no_assess.assessment = None;
        assert!(!level_reading_valid(&no_assess));
    }

    #[test]
    fn stereo_virtual_default_ambiguous_leaves_output_empty() {
        let devs = vec![
            make_dev(
                "front:CARD=PCH,DEV=0",
                "HDA Intel PCH",
                false,
                true,
                false,
                false,
            ),
            make_dev("USB DAC", "USB DAC", false, true, false, false),
            make_dev("HDMI", "HDMI", false, true, false, false),
        ];
        let mut c = Connected::new();
        c.reconcile(&devs, &[], Scenario::Stereo, false);
        assert_eq!(c.output_name(), None);
        assert_eq!(c.ready_to_measure().unwrap_err(), NotReady::NoOutput);
    }

    #[test]
    fn reconnect_at_different_list_position_keeps_level() {
        let dac = make_dev("dac-1", "Hi-fi DAC", false, true, true, false);
        let hdmi = make_dev("hdmi-1", "HDMI", false, true, false, false);
        let umik = make_dev("umik-1", "UMIK-2", true, false, false, true);
        let cam = make_dev("cam-1", "Webcam", true, false, false, false);

        let mut c = Connected::new();
        c.reconcile(
            &[dac.clone(), hdmi.clone(), umik.clone(), cam.clone()],
            &[],
            Scenario::Stereo,
            false,
        );
        c.record_level(update_with(Instruction::Good, Some(70.0)))
            .unwrap();
        assert!(c.ready_to_measure().is_ok());

        let r = c.reconcile(&[hdmi.clone(), cam.clone()], &[], Scenario::Stereo, false);
        assert!(r.just_vanished);
        assert_eq!(c.output_name(), None);
        assert_eq!(c.input_name(), None);
        assert!(c.ready_to_measure().is_err());

        let r2 = c.reconcile(&[hdmi, cam, dac, umik], &[], Scenario::Stereo, false);
        assert!(r2.reconnected);
        assert_eq!(c.output_name(), Some("dac-1"));
        assert_eq!(c.input_name(), Some("umik-1"));
        let ready = c.ready_to_measure().unwrap();
        let close = ready.close_mic_request(f64::NEG_INFINITY, StopHandle::new());
        assert!(!close.level_dbfs.is_finite());
    }

    #[test]
    fn mismatched_calibration_keeps_only_frequency_correction() {
        let mut c = Connected::new();
        let name = "pipewire:NODE=alsa_input.usb-miniDSP_UMIK-1_7103946-00.analog-stereo";
        let mic = |id, desc| make_dev(id, desc, true, false, false, true);
        c.select_input(&mic(name, "UMIK-1"));
        c.set_mic_volume_checked(true);
        let file = b"\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 2\n20000 2\n";
        let root = std::env::temp_dir().join(format!("flatfield-mismatch-{}", std::process::id()));
        let store = CalStore::at(&root);
        let warning = c
            .load_calibration("mic.txt", file, Some(&store), Some("UMIK-1"), false)
            .unwrap();
        assert!(!root.exists());
        assert!(warning.unwrap().contains("microphone"));
        assert!(!c.trusted());
        let mut check = |desc| {
            c.select_input(&mic("opaque", desc));
            let warning = c
                .load_calibration("mic.txt", file, None, None, false)
                .unwrap();
            (c.trusted(), warning.is_some())
        };
        assert_eq!(check("UMIK-1"), (false, true));
        assert_eq!(check("Umik-2  Gain: 18dB"), (true, false));
        // C2-F1: an unknown microphone keeps only the frequency correction, and says so.
        assert_eq!(check("USB"), (false, true));
        for input in [name, "front:CARD=UMIK1,DEV=0"] {
            let req = crate::level_request("o".into(), input.into(), 0, c.calibration());
            assert!(!req.needs_full_mic_volume);
            assert_eq!(req.ear_limit_spl, EAR_LIMIT_SPL - UNCALIBRATED_MARGIN_DB);
            let nominal = flatfield_audio::NOMINAL_SENSITIVITY_DBFS;
            assert_eq!(req.sensitivity_dbfs_at_94, nominal);
            assert!(req.cal_db.iter().all(|&db| db == 2.0));
        }
    }

    /// N3: a UMIK-2 named only by its card is trusted once, and the Level request
    /// carries that same answer (it read -18 dBFS and 79 dB while Measure was told
    /// -10.75 and 85); "UMIK-200" is no UMIK-2, and a serial named only by the card is
    /// checked too.
    #[test]
    fn one_decision_on_the_microphone_travels_with_the_level_request() {
        let mut c = Connected::new();
        c.select_output(&make_dev("o", "DAC", false, true, true, false));
        let file = b"\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 0\n20000 0\n";
        let mic = |desc| {
            make_dev(
                "pipewire:NODE=alsa_input.usb-2752_0011-00",
                desc,
                true,
                false,
                false,
                true,
            )
        };
        c.set_mic_volume_checked(true);
        c.select_input(&mic("Umik-2  Gain: 18dB"));
        c.load_calibration("mic.txt", file, None, None, false)
            .unwrap();
        let req = c
            .ready_for_level()
            .unwrap()
            .level_request(vec![1_000.0], vec![0]);
        assert!(c.trusted());
        assert_eq!(req.sensitivity_dbfs_at_94, -10.75);
        assert!(req.needs_full_mic_volume);
        assert_eq!(req.ear_limit_spl, EAR_LIMIT_SPL);
        c.select_input(&mic("UMIK-200"));
        c.load_calibration("mic.txt", file, None, None, false)
            .unwrap();
        let req = c
            .ready_for_level()
            .unwrap()
            .level_request(vec![1_000.0], vec![0]);
        assert!(!c.trusted());
        assert_eq!(req.ear_limit_spl, EAR_LIMIT_SPL - UNCALIBRATED_MARGIN_DB);
        c.select_input(&mic("Umik-2 8100001"));
        let warning = c
            .load_calibration("mic.txt", file, None, None, false)
            .unwrap();
        assert!(warning.is_some_and(|w| w.contains("8100001")));
    }

    #[test]
    fn orientation_selected_immediately_for_both_load_orders_and_setup_switch() {
        let cal = |serial: &str, db: f64| {
            format!(
                "\"Sens Factor =-14.0dB, AGain =18dB, SERNO: {serial}\"\n\
                 20.0\t0.0\n16000.0\t{db:.2}\n"
            )
        };
        let dac = make_dev("dac-1", "Hi-fi DAC", false, true, true, false);
        let umik = make_dev("umik-1", "UMIK-2", true, false, false, true);
        let devs = vec![dac, umik];

        // Serial containing "90" (7000900) + both load orders, without disk store.
        for serial in ["7101234", "7000900"] {
            let f0 = format!("{serial}.txt");
            let f90 = format!("{serial}_90deg.txt");
            let c0 = cal(serial, 2.0);
            let c90 = cal(serial, -4.0);
            for (first, second) in [((&f0, &c0), (&f90, &c90)), ((&f90, &c90), (&f0, &c0))] {
                let mut c = Connected::new();
                c.reconcile(&devs, &[], Scenario::Laptop, false);
                c.load_calibration(first.0, first.1.as_bytes(), None, Some("UMIK-2"), false)
                    .unwrap();
                c.load_calibration(second.0, second.1.as_bytes(), None, Some("UMIK-2"), false)
                    .unwrap();
                // Laptop wants 0° (+2 dB at 16 kHz) immediately regardless of load order.
                assert!(
                    (c.calibration().unwrap().correction_db(16_000.0) - 2.0).abs() < 1e-6,
                    "serial {serial} order ({}, {})",
                    first.0,
                    second.0
                );
                // Switching to HomeTheater (wants 90°) immediately selects -4 dB and clears level.
                c.record_level(update_with(Instruction::Good, Some(70.0)))
                    .unwrap();
                let (changed, err) = c.on_scenario_changed(Scenario::HomeTheater, &devs, true);
                assert!(changed && err.is_none());
                assert!((c.calibration().unwrap().correction_db(16_000.0) + 4.0).abs() < 1e-6);
                assert!(
                    !c.has_valid_level(),
                    "orientation switch clears checked level"
                );
            }
        }
    }
}
