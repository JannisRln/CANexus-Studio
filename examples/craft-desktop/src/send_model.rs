//! Toolkit-independent model of the Send panel rows (DEV-012).
//!
//! Rows hold the text the user typed; validation turns it into a core
//! [`CanFrame`] or an explicit error without panicking on any input
//! (REQ-TX-002). DBC-bound rows compute a live encode preview with range,
//! DLC and round-trip checks (REQ-TX-005) using the core encoder only.

use std::{sync::Arc, time::Duration};

use canexus_core::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameFlags, CanId},
    dbc::{
        import::{DbcMessage, DbcSignal},
        signal::{DbcRawValue, DbcSignalRaw},
    },
    event::ChannelId,
};

use crate::{
    diagnostics::parse_hex_bytes,
    send_engine::{RowId, RowJob, Schedule, MAX_DESKTOP_CHANNELS, VIRTUAL_CHANNELS},
};

/// Maximum rows in the frame list.
pub const MAX_ROWS: usize = 64;
/// Longest payload of a CAN FD frame.
pub const MAX_DATA_BYTES: usize = 64;
/// Longest accepted cyclic period.
pub const MAX_PERIOD_MS: u64 = 3_600_000;
/// Longest accepted initial delay.
pub const MAX_DELAY_MS: u64 = 3_600_000;

/// CAN frame format of a row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameFormat {
    /// Classic CAN.
    Classic,
    /// CAN FD.
    Fd,
}

/// Whether a row sends once or periodically.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendMode {
    /// One frame per Send.
    OneShot,
    /// Periodic frames from Start until Stop.
    Cyclic,
}

/// A row bound to a message of a loaded DBC (REQ-TX-005).
#[derive(Clone, Debug, PartialEq)]
pub struct DbcBinding {
    /// Display label of the DBC the message came from.
    pub source: String,
    /// Message identifier (standard or extended).
    pub can_id: CanId,
    /// Message definition.
    pub message: Arc<DbcMessage>,
    /// Physical value of every signal, aligned with `message.signals`.
    pub values: Vec<(String, f64)>,
    /// Edit raw values instead of physical ones.
    pub raw_entry: bool,
}

impl DbcBinding {
    /// Creates a binding whose values are the physical value of raw zero.
    #[must_use]
    pub fn new(source: String, can_id: CanId, message: Arc<DbcMessage>) -> Self {
        let values = message
            .signals
            .iter()
            .map(|signal| (signal.name.clone(), default_physical(signal)))
            .collect();
        Self {
            source,
            can_id,
            message,
            values,
            raw_entry: false,
        }
    }
}

/// One editable row of the frame list.
#[derive(Clone, Debug, PartialEq)]
pub struct SendRow {
    /// Stable identity used in engine commands.
    pub id: RowId,
    /// Descriptive name.
    pub name: String,
    /// Rows that are not enabled cannot send or start.
    pub enabled: bool,
    /// Virtual channel index.
    pub channel: u32,
    /// Hex identifier text.
    pub id_text: String,
    /// Extended (29-bit) identifier.
    pub extended: bool,
    /// Frame format.
    pub format: FrameFormat,
    /// CAN FD bit-rate switch.
    pub brs: bool,
    /// Hex payload text.
    pub data_text: String,
    /// One-shot or cyclic.
    pub mode: SendMode,
    /// Cyclic period in milliseconds.
    pub period_ms: u64,
    /// Cyclic initial delay in milliseconds.
    pub delay_ms: u64,
    /// Cyclic repetitions; zero means unbounded.
    pub repetitions: u32,
    /// DBC binding, when the payload is encoded from signals.
    pub dbc: Option<DbcBinding>,
}

impl SendRow {
    /// A literal frame row with harmless defaults.
    #[must_use]
    pub fn new_frame(id: RowId) -> Self {
        Self {
            id,
            name: format!("Frame {id}"),
            enabled: true,
            channel: VIRTUAL_CHANNELS[0],
            id_text: "123".into(),
            extended: false,
            format: FrameFormat::Classic,
            brs: false,
            data_text: "00 00".into(),
            mode: SendMode::OneShot,
            period_ms: 100,
            delay_ms: 0,
            repetitions: 0,
            dbc: None,
        }
    }

    /// A row bound to a DBC message.
    #[must_use]
    pub fn from_dbc(id: RowId, binding: DbcBinding) -> Self {
        let mut row = Self::new_frame(id);
        row.name = binding.message.name.clone();
        row.id_text = format!("{:X}", binding.can_id.raw());
        row.extended = binding.can_id.is_extended();
        // Messages longer than eight bytes only fit CAN FD.
        if binding.message.length > 8 {
            row.format = FrameFormat::Fd;
        }
        row.dbc = Some(binding);
        row
    }

    /// Copy with a new identity, a modified name and the same configuration.
    #[must_use]
    pub fn duplicate(&self, id: RowId) -> Self {
        let mut copy = self.clone();
        copy.id = id;
        copy.name = format!("{} copy", self.name);
        copy
    }

    /// Frame flags implied by the format and BRS selection.
    #[must_use]
    pub fn flags(&self) -> CanFrameFlags {
        match self.format {
            FrameFormat::Classic => CanFrameFlags::CLASSIC,
            FrameFormat::Fd => CanFrameFlags {
                bit_rate_switch: self.brs,
                ..CanFrameFlags::FD
            },
        }
    }

    /// Selects a frame format and drops flags the format cannot carry.
    pub fn set_format(&mut self, format: FrameFormat) {
        self.format = format;
        if format == FrameFormat::Classic {
            self.brs = false;
        }
    }

    /// Parses the identifier text (hex, optional `0x`).
    pub fn parse_id(&self) -> Result<CanId, String> {
        if let Some(binding) = &self.dbc {
            return Ok(binding.can_id);
        }
        let text = self.id_text.trim();
        let digits = text
            .strip_prefix("0x")
            .or_else(|| text.strip_prefix("0X"))
            .unwrap_or(text);
        if digits.is_empty() || digits.len() > 8 {
            return Err("CAN ID must be 1 to 8 hexadecimal digits".into());
        }
        let value = u32::from_str_radix(digits, 16)
            .map_err(|_| format!("\"{text}\" is not a hexadecimal CAN ID"))?;
        if self.extended {
            CanId::extended(value).ok_or_else(|| "Extended CAN ID exceeds 1FFFFFFF".to_owned())
        } else {
            u16::try_from(value)
                .ok()
                .and_then(CanId::standard)
                .ok_or_else(|| "Standard CAN ID exceeds 7FF; enable Extended".to_owned())
        }
    }

    /// Validates the payload text against the frame format and returns the
    /// bytes and the DLC (REQ-TX-002 FD/BRS/DLC consistency).
    pub fn parse_data(&self) -> Result<(Vec<u8>, u8), String> {
        if self.format == FrameFormat::Classic && self.brs {
            return Err("Bit-rate switch requires CAN FD".into());
        }
        let bytes = parse_hex_bytes(&self.data_text).map_err(|error| error.to_string())?;
        if bytes.len() > MAX_DATA_BYTES {
            return Err(format!("Payload exceeds {MAX_DATA_BYTES} bytes"));
        }
        let format = match self.format {
            FrameFormat::Classic => CanFormat::Classic,
            FrameFormat::Fd => CanFormat::Fd,
        };
        let dlc = dlc_for_len(format, bytes.len()).ok_or_else(|| match format {
            CanFormat::Classic => format!("Classic CAN carries 0 to 8 bytes, not {}", bytes.len()),
            CanFormat::Fd => format!(
                "CAN FD has no DLC for {} bytes; use 0-8, 12, 16, 20, 24, 32, 48 or 64",
                bytes.len()
            ),
        })?;
        Ok((bytes, dlc))
    }

    /// Builds the frame this row would send right now.
    pub fn build_frame(&self) -> Result<CanFrame, String> {
        let id = self.parse_id()?;
        if let Some(binding) = &self.dbc {
            if self.format == FrameFormat::Classic && self.brs {
                return Err("Bit-rate switch requires CAN FD".into());
            }
            return preview(binding, self.flags()).frame;
        }
        let (bytes, dlc) = self.parse_data()?;
        CanFrame::new(id, self.flags(), dlc, &bytes).map_err(|error| format!("{error:?}"))
    }

    /// Validates the timing fields.
    pub fn schedule(&self) -> Result<Schedule, String> {
        match self.mode {
            SendMode::OneShot => Ok(Schedule::OneShot),
            SendMode::Cyclic => {
                if !(1..=MAX_PERIOD_MS).contains(&self.period_ms) {
                    return Err(format!("Period must be 1 to {MAX_PERIOD_MS} ms"));
                }
                if self.delay_ms > MAX_DELAY_MS {
                    return Err(format!("Initial delay must not exceed {MAX_DELAY_MS} ms"));
                }
                Ok(Schedule::Cyclic {
                    initial_delay: Duration::from_millis(self.delay_ms),
                    period: Duration::from_millis(self.period_ms),
                    repetitions: (self.repetitions > 0).then_some(self.repetitions),
                })
            }
        }
    }

    /// Builds the engine job for this row, or the first validation error.
    pub fn build_job(&self) -> Result<RowJob, String> {
        if !self.enabled {
            return Err("Row is disabled".into());
        }
        if self.channel >= MAX_DESKTOP_CHANNELS {
            return Err(format!("CAN {} is not a desktop channel", self.channel + 1));
        }
        let channel = ChannelId::new(self.channel);
        let schedule = self.schedule()?;
        if let Some(binding) = &self.dbc {
            let result = preview(binding, self.flags());
            result.frame?;
            return Ok(RowJob::Dbc {
                channel,
                id: binding.can_id,
                flags: self.flags(),
                message: Arc::clone(&binding.message),
                values: active_values(&binding.message, &binding.values),
                schedule,
            });
        }
        Ok(RowJob::Frame {
            channel,
            frame: self.build_frame()?,
            schedule,
        })
    }
}

/// DLC that encodes exactly `len` payload bytes in `format`.
#[must_use]
pub fn dlc_for_len(format: CanFormat, len: usize) -> Option<u8> {
    (0..=15u8).find(|&dlc| payload_len_from_dlc(format, dlc).map(usize::from) == Some(len))
}

/// Physical value of raw zero, the neutral default of a signal.
#[must_use]
pub fn default_physical(signal: &DbcSignal) -> f64 {
    signal.conversion.convert_float(0.0)
}

/// Raw value that selects dependents when `physical` is encoded.
fn selector(signal: &DbcSignal, physical: f64) -> Option<u64> {
    match signal.layout.physical_to_raw(signal.conversion, physical) {
        Ok(DbcSignalRaw::Integer(DbcRawValue::Unsigned(value))) => Some(value),
        Ok(DbcSignalRaw::Integer(DbcRawValue::Signed(value))) => u64::try_from(value).ok(),
        _ => None,
    }
}

/// Whether each signal is active for the current multiplexor selections.
#[must_use]
pub fn active_flags(message: &DbcMessage, values: &[(String, f64)]) -> Vec<bool> {
    let count = message.signals.len();
    let selectors: Vec<Option<u64>> = (0..count)
        .map(|index| {
            values
                .get(index)
                .and_then(|(_, physical)| selector(&message.signals[index], *physical))
        })
        .collect();
    (0..count)
        .map(|start| {
            let mut current = start;
            // The chain is acyclic; the bound is defensive.
            for _ in 0..=count {
                let Some(condition) = &message.signals[current].multiplex else {
                    return true;
                };
                let selected = selectors.get(condition.multiplexor).copied().flatten();
                let hit = selected.is_some_and(|value| {
                    condition
                        .ranges
                        .iter()
                        .any(|&(low, high)| low <= value && value <= high)
                });
                if !hit {
                    return false;
                }
                current = condition.multiplexor;
            }
            false
        })
        .collect()
}

/// Whether a signal can be encoded (a zero factor cannot be inverted).
fn invertible(signal: &DbcSignal) -> bool {
    signal.conversion.to_raw_float(1.0).is_ok()
}

/// Physical values passed to the encoder: active, invertible signals only.
#[must_use]
pub fn active_values(message: &DbcMessage, values: &[(String, f64)]) -> Vec<(String, f64)> {
    let active = active_flags(message, values);
    values
        .iter()
        .enumerate()
        .filter(|(index, _)| {
            active.get(*index).copied().unwrap_or(false) && invertible(&message.signals[*index])
        })
        .map(|(_, value)| value.clone())
        .collect()
}

/// Live result for one signal of a bound message.
#[derive(Clone, Debug, PartialEq)]
pub struct SignalPreview {
    /// Index within the message.
    pub index: usize,
    /// Selected by the current multiplexor values.
    pub active: bool,
    /// Raw value text as encoded, when the value is representable.
    pub raw: Option<String>,
    /// Value-table label of the raw value.
    pub label: Option<String>,
    /// Outside the declared physical range (informational in the DBC).
    pub range_warning: Option<String>,
    /// The value cannot be encoded.
    pub error: Option<String>,
}

/// Live encode preview of a bound row (REQ-TX-005).
#[derive(Clone, Debug)]
pub struct DbcPreview {
    /// Per signal, in message order.
    pub signals: Vec<SignalPreview>,
    /// Frame the core encoder produces, or why it cannot.
    pub frame: Result<CanFrame, String>,
    /// Decoding the encoded frame did not reproduce a signal value
    /// (overlap, endianness or width problem of the definition).
    pub round_trip: Vec<String>,
}

/// Encodes a binding with the core encoder and checks the result.
#[must_use]
pub fn preview(binding: &DbcBinding, flags: CanFrameFlags) -> DbcPreview {
    let message = &binding.message;
    let active = active_flags(message, &binding.values);
    let mut signals = Vec::with_capacity(message.signals.len());
    for (index, signal) in message.signals.iter().enumerate() {
        let physical = binding
            .values
            .get(index)
            .map_or_else(|| default_physical(signal), |(_, value)| *value);
        let mut entry = SignalPreview {
            index,
            active: active[index],
            raw: None,
            label: None,
            range_warning: None,
            error: None,
        };
        if entry.active {
            match signal.layout.physical_to_raw(signal.conversion, physical) {
                Ok(raw) => {
                    entry.raw = Some(match raw {
                        DbcSignalRaw::Integer(DbcRawValue::Unsigned(value)) => value.to_string(),
                        DbcSignalRaw::Integer(DbcRawValue::Signed(value)) => value.to_string(),
                        DbcSignalRaw::Float(value) => value.to_string(),
                    });
                    entry.label = signal.label(raw).map(str::to_owned);
                }
                Err(error) => {
                    entry.error = Some(format!("Cannot encode {physical}: {error:?}"));
                }
            }
            if signal.minimum < signal.maximum
                && (physical < signal.minimum || physical > signal.maximum)
            {
                entry.range_warning = Some(format!(
                    "Outside declared range [{}, {}]",
                    signal.minimum, signal.maximum
                ));
            }
        }
        signals.push(entry);
    }
    let values = active_values(message, &binding.values);
    let refs: Vec<(&str, f64)> = values.iter().map(|(n, v)| (n.as_str(), *v)).collect();
    let frame = message
        .encode_frame(binding.can_id, flags, &refs)
        .map_err(|error| format!("{error:?}"));
    let mut round_trip = Vec::new();
    if let Ok(frame) = &frame {
        match message.decode(frame) {
            Ok(decoded) => {
                for item in decoded {
                    let Some((_, wanted)) = values.iter().find(|(n, _)| *n == item.signal.name)
                    else {
                        continue;
                    };
                    let expected = expected_physical(item.signal, *wanted);
                    if expected.is_some_and(|e| (e - item.physical).abs() > 1e-9 * e.abs().max(1.0))
                    {
                        round_trip.push(format!(
                            "{} decodes as {} instead of {}; check overlap and byte order",
                            item.signal.name,
                            item.physical,
                            expected.unwrap_or_default()
                        ));
                    }
                }
            }
            Err(error) => round_trip.push(format!("Decoding the preview failed: {error:?}")),
        }
    }
    DbcPreview {
        signals,
        frame,
        round_trip,
    }
}

/// Physical value the signal represents after rounding to its raw grid.
fn expected_physical(signal: &DbcSignal, physical: f64) -> Option<f64> {
    let raw = signal
        .layout
        .physical_to_raw(signal.conversion, physical)
        .ok()?;
    Some(match raw {
        DbcSignalRaw::Integer(DbcRawValue::Unsigned(value)) => {
            signal.conversion.convert_float(value as f64)
        }
        DbcSignalRaw::Integer(DbcRawValue::Signed(value)) => {
            signal.conversion.convert_float(value as f64)
        }
        DbcSignalRaw::Float(value) => signal.conversion.convert_float(value),
    })
}

/// Converts a raw entry to the physical value of a signal.
#[must_use]
pub fn raw_to_physical(signal: &DbcSignal, raw: f64) -> f64 {
    signal.conversion.convert_float(raw)
}

/// Raw entry value for the physical value of a signal, if representable.
#[must_use]
pub fn physical_to_raw_f64(signal: &DbcSignal, physical: f64) -> Option<f64> {
    signal
        .conversion
        .to_raw_float(physical)
        .ok()
        .map(f64::round)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbc_library::DbcLibrary;
    use crate::dbc_library::{import_text, DEMO_DBC};

    fn demo_binding(name: &str) -> DbcBinding {
        let entry = import_text(
            DbcLibrary::default().allocate_id(),
            "demo".into(),
            None,
            DEMO_DBC,
            false,
        )
        .unwrap();
        let message = entry
            .messages
            .iter()
            .find(|m| m.message.name == name)
            .unwrap();
        DbcBinding::new("demo".into(), message.can_id, Arc::clone(&message.message))
    }

    fn set(binding: &mut DbcBinding, name: &str, value: f64) {
        binding
            .values
            .iter_mut()
            .find(|(n, _)| n == name)
            .unwrap()
            .1 = value;
    }

    #[test]
    fn literal_rows_validate_id_data_and_format() {
        let mut row = SendRow::new_frame(1);
        row.id_text = "7FF".into();
        row.data_text = "DE AD be ef".into();
        let frame = row.build_frame().unwrap();
        assert_eq!(frame.id().raw(), 0x7ff);
        assert_eq!(frame.data(), &[0xde, 0xad, 0xbe, 0xef]);
        assert_eq!(frame.dlc(), 4);
        row.id_text = "800".into();
        assert!(row.build_frame().unwrap_err().contains("Extended"));
        row.extended = true;
        assert_eq!(row.build_frame().unwrap().id().raw(), 0x800);
        row.id_text = "2000_0000".into();
        assert!(row.parse_id().is_err());
        row.id_text = "20000000".into();
        assert!(row.parse_id().is_err());
    }

    #[test]
    fn invalid_hex_and_lengths_are_rejected_without_panicking() {
        let mut row = SendRow::new_frame(1);
        for text in ["xyz", "1", "0x", "12 3", "ÄÖ", "12,,GG"] {
            row.data_text = text.into();
            assert!(row.parse_data().is_err(), "{text}");
        }
        row.data_text = "00 ".repeat(9);
        assert!(row.parse_data().unwrap_err().contains("0 to 8"));
        row.data_text = "00 ".repeat(65);
        row.set_format(FrameFormat::Fd);
        assert!(row.parse_data().is_err());
        row.data_text = String::new();
        assert_eq!(row.parse_data().unwrap(), (vec![], 0));
    }

    #[test]
    fn fd_brs_and_dlc_consistency() {
        let mut row = SendRow::new_frame(1);
        row.brs = true;
        assert!(row.build_frame().unwrap_err().contains("CAN FD"));
        row.set_format(FrameFormat::Fd);
        row.brs = true;
        row.data_text = "00 ".repeat(9);
        assert!(row.build_frame().unwrap_err().contains("no DLC"));
        row.data_text = "AA ".repeat(12);
        let frame = row.build_frame().unwrap();
        assert_eq!(frame.dlc(), 9);
        assert!(frame.flags().bit_rate_switch);
        row.set_format(FrameFormat::Classic);
        assert!(!row.brs);
        assert!(row.build_frame().is_err());
    }

    #[test]
    fn schedule_validates_period_delay_and_repetitions() {
        let mut row = SendRow::new_frame(1);
        row.mode = SendMode::Cyclic;
        row.period_ms = 0;
        assert!(row.schedule().is_err());
        row.period_ms = 10;
        row.delay_ms = 5;
        row.repetitions = 3;
        assert_eq!(
            row.schedule().unwrap(),
            Schedule::Cyclic {
                initial_delay: Duration::from_millis(5),
                period: Duration::from_millis(10),
                repetitions: Some(3)
            }
        );
        row.repetitions = 0;
        assert!(matches!(
            row.schedule().unwrap(),
            Schedule::Cyclic {
                repetitions: None,
                ..
            }
        ));
        row.enabled = false;
        assert!(row.build_job().is_err());
        row.enabled = true;
        row.channel = MAX_DESKTOP_CHANNELS;
        assert!(row
            .build_job()
            .unwrap_err()
            .contains("not a desktop channel"));
    }

    #[test]
    fn dbc_preview_matches_the_core_encoder_and_checks_range() {
        let mut binding = demo_binding("EngineStatus");
        set(&mut binding, "Throttle", 50.0);
        set(&mut binding, "DriveMode", 52.0);
        let row = SendRow::from_dbc(1, binding.clone());
        let result = preview(&binding, row.flags());
        let direct = binding
            .message
            .encode_frame(
                binding.can_id,
                CanFrameFlags::CLASSIC,
                &[("Throttle", 50.0), ("DriveMode", 52.0)],
            )
            .unwrap();
        assert_eq!(result.frame.unwrap(), direct);
        assert_eq!(direct.data(), &[100, 52]);
        assert_eq!(row.build_frame().unwrap(), direct);
        assert!(result.round_trip.is_empty());
        assert_eq!(result.signals[0].raw.as_deref(), Some("100"));
        assert_eq!(result.signals[1].label.as_deref(), Some("Sport"));
        // Out of declared range is a warning, unrepresentable is an error.
        let mut brake = demo_binding("BrakeStatus");
        set(&mut brake, "BrakePressure", 250.0);
        let warned = preview(&brake, CanFrameFlags::CLASSIC);
        assert!(warned.signals[0].range_warning.is_some());
        assert!(warned.frame.is_ok());
        set(&mut binding, "Throttle", 500.0);
        let failed = preview(&binding, CanFrameFlags::CLASSIC);
        assert!(failed.signals[0].error.is_some());
        assert!(failed.frame.is_err());
        set(&mut binding, "Throttle", f64::NAN);
        assert!(preview(&binding, CanFrameFlags::CLASSIC).frame.is_err());
    }

    #[test]
    fn multiplexor_selection_decides_the_active_signals() {
        let mut binding = demo_binding("FdSensorBlock");
        let names = |binding: &DbcBinding| -> Vec<String> {
            active_values(&binding.message, &binding.values)
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(
            names(&binding),
            ["FdMuxSel", "FdWord", "FdCounter", "FdFlag", "FdTriangle"]
        );
        set(&mut binding, "FdMuxSel", 165.0);
        set(&mut binding, "FdTemp", 25.0);
        assert_eq!(
            names(&binding),
            [
                "FdMuxSel",
                "FdTemp",
                "FdWord",
                "FdCounter",
                "FdFlag",
                "FdTriangle"
            ]
        );
        let flags = CanFrameFlags::FD;
        let frame = preview(&binding, flags).frame.unwrap();
        assert_eq!(frame.data_len(), 64);
        assert_eq!(&frame.data()[..2], &[165, 65]);
        set(&mut binding, "FdMuxSel", 3.0);
        assert_eq!(
            names(&binding),
            [
                "FdMuxSel",
                "FdOther",
                "FdWord",
                "FdCounter",
                "FdFlag",
                "FdTriangle"
            ]
        );
        // A Classic frame cannot carry a 64 byte message.
        let classic = preview(&binding, CanFrameFlags::CLASSIC).frame;
        assert!(classic.is_err());
        let row = SendRow::from_dbc(1, binding);
        assert_eq!(row.format, FrameFormat::Fd);
    }

    #[test]
    fn raw_and_physical_conversions_are_inverse() {
        let binding = demo_binding("EngineStatus");
        let throttle = &binding.message.signals[0];
        assert_eq!(raw_to_physical(throttle, 100.0), 50.0);
        assert_eq!(physical_to_raw_f64(throttle, 50.0), Some(100.0));
    }
}
