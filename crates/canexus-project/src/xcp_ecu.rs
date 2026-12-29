//! Typed, offline view of discovered ECU objects (`canexus/ecus/*.toml`) for
//! the XCP runtime (REQ-XCP-UX-002/010/011, REQ-GIT-011/012).
//!
//! Interprets the candidate provider fields `[transport]` (`kind =
//! "xcp_can"`), `[identity]` and `[connection]` of the storage contract.
//! `[daq]` holds the dynamic DAQ defaults (event, prescaler, start mode and
//! the read-only address map), the named event channels (`[[daq.events]]`)
//! and the per-signal rates (`[daq.rates]`: qualified signal path to event). The result is
//! configuration only: it never grants TX permission, opens a device or
//! changes the file. A logical transport channel must still be mapped to a
//! physical channel by the local mapping and authorized at runtime. Tables
//! this version does not interpret are
//! reported as uninterpreted and stay offline. Unknown keys inside an
//! interpreted table make the definition invalid rather than guessed.

use std::time::Duration;

use canexus_core::{
    can::{CanFormat, CanId},
    event::ChannelId,
    xcp::{
        can_lifecycle::Timeouts,
        can_transport::{self, CanEndpoint, Config as TransportConfig, TxPadding},
        connection_policy::PolicyConfig,
        identity::BuildIdContract,
        supervised::Preparation,
    },
    SourceId,
};
use toml::{Table, Value};

use crate::{
    discovery::Kind,
    objects::{Catalog, ObjectId},
};

/// Inclusive bounds of transport and connection durations (milliseconds).
pub const MAX_TIMEOUT_MS: u64 = 60_000;
pub const MAX_RETRY_MS: u64 = 600_000;

/// Supported XCP-on-CAN route of one logical ECU.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XcpCanTransport {
    /// Logical project channel; resolved to hardware only by the local map.
    pub channel: String,
    pub master_id: u32,
    pub slave_id: u32,
    pub extended: bool,
    pub timeout_ms: u64,
}

impl XcpCanTransport {
    /// Host queue and response budgets derived from `timeout_ms`.
    pub fn timeouts(&self) -> Timeouts {
        let timeout = Duration::from_millis(self.timeout_ms);
        Timeouts {
            queue: timeout,
            response: timeout,
        }
    }

    /// Classic-CAN XCP route on the physical `channel` the local mapping
    /// resolved for [`Self::channel`]. `master_id` is the request (master
    /// to slave) identifier. Padding is not part of the stored contract and
    /// stays an explicit caller choice. Mapping and TX authorization remain
    /// outside this configuration.
    pub fn endpoint(
        &self,
        source: SourceId,
        channel: ChannelId,
        padding: TxPadding,
    ) -> Result<CanEndpoint, can_transport::Error> {
        let id = |value: u32| {
            if self.extended {
                CanId::extended(value)
            } else {
                u16::try_from(value).ok().and_then(CanId::standard)
            }
        };
        // The parser bounds both identifiers by the format; a hand-built
        // value outside it is reported like an identical pair.
        let (Some(request_id), Some(response_id)) = (id(self.master_id), id(self.slave_id)) else {
            return Err(can_transport::Error::IdenticalIds);
        };
        CanEndpoint::new(TransportConfig {
            source,
            channel,
            request_id,
            response_id,
            format: CanFormat::Classic,
            bit_rate_switch: false,
            max_dlc: 8,
            padding,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionMode {
    Manual,
    Auto,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Detection {
    /// Observe only; never sends a probe automatically.
    Passive,
    Active,
    Hybrid,
}

/// Stored connection preferences; defaults follow the lifecycle contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConnectionSettings {
    pub mode: ConnectionMode,
    pub detection: Detection,
    pub reconnect: bool,
    pub retry_initial_ms: u64,
    pub retry_max_ms: u64,
    pub health_check: bool,
}

impl Default for ConnectionSettings {
    fn default() -> Self {
        Self {
            mode: ConnectionMode::Manual,
            detection: Detection::Passive,
            reconnect: true,
            retry_initial_ms: 1_000,
            retry_max_ms: 10_000,
            health_check: true,
        }
    }
}

impl ConnectionSettings {
    /// Runtime policy. Automatic active attempts need `mode = "auto"` and an
    /// active or hybrid detection; passive detection never probes. The
    /// command budget covers the host's queue plus response timeouts.
    pub fn policy(&self, transport: Option<&XcpCanTransport>) -> PolicyConfig {
        let defaults = PolicyConfig::default();
        let command_timeout = transport.map_or(defaults.command_timeout, |t| {
            Duration::from_millis(t.timeout_ms.saturating_mul(2))
        });
        PolicyConfig {
            auto_connect: self.mode == ConnectionMode::Auto && self.detection != Detection::Passive,
            auto_reconnect: self.reconnect,
            initial_retry: Duration::from_millis(self.retry_initial_ms),
            max_retry: Duration::from_millis(self.retry_max_ms),
            health_check: self.health_check,
            command_timeout,
            ..defaults
        }
    }
}

/// Configured build-identity contract of an ECU (`[identity]`). Unknown
/// identity is never a mismatch, and GET_ID bytes are only interpreted
/// through an explicitly configured contract.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IdentityContract {
    /// No identity check (also when `[identity]` is absent).
    #[default]
    None,
    /// GET_ID of the explicitly configured vendor type (128–255) returns
    /// the build ID of the loaded ELF. The type is never guessed.
    VendorGetIdBuildId { get_id_type: u8 },
    /// The EPK string at `address` (ECU and ELF address, A2L `ADDR_EPK`)
    /// of `length` bytes (1–128) must equal the ELF's read-only bytes.
    /// Read with SHORT_UPLOAD before dynamic DAQ; needs no build ID.
    Epk {
        address: u32,
        extension: u8,
        length: u8,
    },
    /// The same check with the EPK the loaded ELF declares: address and
    /// length are not stored, because they can move with every build.
    EpkFromElf { extension: u8 },
}

impl IdentityContract {
    /// Post-connect preparation implied by the contract: identity is
    /// verified in every generation when a contract is configured. DAQ is
    /// never started from this alone.
    #[must_use]
    pub fn preparation(self) -> Preparation {
        Preparation {
            verify_identity: self.build_id_contract().is_some(),
            ..Preparation::default()
        }
    }

    /// Runtime contract for the calibration owner, if any.
    #[must_use]
    pub fn build_id_contract(self) -> Option<BuildIdContract> {
        match self {
            Self::None | Self::Epk { .. } | Self::EpkFromElf { .. } => None,
            Self::VendorGetIdBuildId { get_id_type } => BuildIdContract::new(get_id_type),
        }
    }
}

/// Most read-only ranges of one ECU (TriCore: DSPRs of several cores, LMU).
pub const MAX_DAQ_RANGES: usize = 64;
/// Most named event channels of one ECU. Bounds the file, far above what an
/// ECU offers.
pub const MAX_DAQ_EVENTS: usize = 256;
/// Most per-signal rates of one ECU. Bounds the file, not a measurement.
pub const MAX_DAQ_RATES: usize = 65_536;
/// Longest event name and signal path.
pub const MAX_DAQ_TEXT: usize = 512;

/// A named ECU event channel offered as a measurement rate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaqEvent {
    pub id: u16,
    /// Display name, e.g. "10 ms"; it does not change the ECU behavior.
    pub name: String,
}

/// When the measurement of an ECU starts. Neither mode stores a TX grant:
/// the first start in an application session is always confirmed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DaqStart {
    /// The user starts DAQ explicitly.
    #[default]
    Manual,
    /// DAQ starts with the measurement and is retried while the ECU does not
    /// answer, once the session's confirmation was given.
    WithMeasurement,
}

/// One read-only ELF range readable on the ECU (byte addressing).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DaqRange {
    pub elf_start: u64,
    pub length: u64,
    pub extension: u8,
    /// ECU address of `elf_start`; `None` means the ECU uses the ELF address.
    pub ecu_start: Option<u32>,
}

/// Dynamic DAQ defaults of an ECU (`[daq]`). Signals are not stored here:
/// they follow from the plots and value displays that show the ECU.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaqSettings {
    /// ECU event channel; `None` until configured (never guessed).
    pub event: Option<u16>,
    pub prescaler: u8,
    pub start: DaqStart,
    /// The target uses IEEE-754 floats and 0/1 booleans.
    pub ieee754: bool,
    /// Request ECU timestamps in DAQ packets.
    pub timestamp: bool,
    pub ranges: Vec<DaqRange>,
    /// Named event channels, in file order.
    pub events: Vec<DaqEvent>,
    /// Measure the signals that plots and value displays show. This is the
    /// default of the project; without it only measurement lists count.
    pub measure_shown: bool,
    /// Event channel per qualified signal path (`scope::root.member[i]`);
    /// other signals use `event`.
    pub rates: std::collections::BTreeMap<String, u16>,
}

impl DaqSettings {
    /// Event channel of a signal: its rate or the default event.
    #[must_use]
    pub fn event_of(&self, path: &str) -> Option<u16> {
        self.rates.get(path).copied().or(self.event)
    }

    /// Display name of an event channel.
    #[must_use]
    pub fn event_name(&self, id: u16) -> String {
        self.events
            .iter()
            .find(|event| event.id == id)
            .map_or_else(|| format!("Event {id}"), |event| event.name.clone())
    }
}

impl Default for DaqSettings {
    fn default() -> Self {
        Self {
            event: None,
            prescaler: 1,
            start: DaqStart::Manual,
            ieee754: false,
            timestamp: false,
            measure_shown: true,
            ranges: Vec::new(),
            events: Vec::new(),
            rates: std::collections::BTreeMap::new(),
        }
    }
}

/// Typed ECU object. Paths are project-relative expressions as written.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EcuDefinition {
    pub id: String,
    pub name: Option<String>,
    pub elf: Option<String>,
    pub a2l: Option<String>,
    pub transport: Option<XcpCanTransport>,
    pub identity: IdentityContract,
    pub connection: ConnectionSettings,
    pub daq: DaqSettings,
    /// Top-level tables kept offline because this version does not
    /// interpret them, in sorted order.
    pub uninterpreted: Vec<String>,
}

/// Why an ECU object cannot be used by the runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EcuError {
    pub id: String,
    /// Dotted field path, e.g. `transport.master_id`.
    pub field: String,
    pub reason: EcuErrorReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EcuErrorReason {
    Syntax,
    WrongType,
    Missing,
    OutOfRange,
    UnknownField,
    UnsupportedTransport,
    InvalidValue,
}

const TOP_LEVEL: [&str; 9] = [
    "schema_version",
    "id",
    "name",
    "elf",
    "a2l",
    "transport",
    "identity",
    "connection",
    "daq",
];

/// Parses one ECU fragment. The catalog has already validated schema
/// version, identity and resource containment.
pub fn parse_ecu(id: &str, text: &str) -> Result<EcuDefinition, EcuError> {
    let err = |field: &str, reason| EcuError {
        id: id.to_owned(),
        field: field.to_owned(),
        reason,
    };
    let table: Table = text.parse().map_err(|_| err("", EcuErrorReason::Syntax))?;
    let string = |key: &str| -> Result<Option<String>, EcuError> {
        match table.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(err(key, EcuErrorReason::WrongType)),
        }
    };
    let transport = match table.get("transport") {
        None => None,
        Some(Value::Table(t)) => Some(parse_transport(t, &err)?),
        Some(_) => return Err(err("transport", EcuErrorReason::WrongType)),
    };
    let identity = match table.get("identity") {
        None => IdentityContract::None,
        Some(Value::Table(t)) => parse_identity(t, &err)?,
        Some(_) => return Err(err("identity", EcuErrorReason::WrongType)),
    };
    let connection = match table.get("connection") {
        None => ConnectionSettings::default(),
        Some(Value::Table(t)) => parse_connection(t, &err)?,
        Some(_) => return Err(err("connection", EcuErrorReason::WrongType)),
    };
    let daq = match table.get("daq") {
        None => DaqSettings::default(),
        Some(Value::Table(t)) => parse_daq(t, &err)?,
        Some(_) => return Err(err("daq", EcuErrorReason::WrongType)),
    };
    let uninterpreted = table
        .keys()
        .filter(|key| !TOP_LEVEL.contains(&key.as_str()))
        .cloned()
        .collect();
    Ok(EcuDefinition {
        id: id.to_owned(),
        name: string("name")?,
        elf: string("elf")?,
        a2l: string("a2l")?,
        transport,
        identity,
        connection,
        daq,
        uninterpreted,
    })
}

type ErrFn<'a> = &'a dyn Fn(&str, EcuErrorReason) -> EcuError;

fn reject_unknown(
    table: &Table,
    section: &str,
    known: &[&str],
    err: ErrFn,
) -> Result<(), EcuError> {
    match table.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(err(
            &format!("{section}.{key}"),
            EcuErrorReason::UnknownField,
        )),
        None => Ok(()),
    }
}

fn integer(table: &Table, section: &str, key: &str, err: ErrFn) -> Result<Option<u64>, EcuError> {
    let field = format!("{section}.{key}");
    match table.get(key) {
        None => Ok(None),
        Some(Value::Integer(value)) => u64::try_from(*value)
            .map(Some)
            .map_err(|_| err(&field, EcuErrorReason::OutOfRange)),
        Some(_) => Err(err(&field, EcuErrorReason::WrongType)),
    }
}

fn boolean(table: &Table, section: &str, key: &str, err: ErrFn) -> Result<Option<bool>, EcuError> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Boolean(value)) => Ok(Some(*value)),
        Some(_) => Err(err(&format!("{section}.{key}"), EcuErrorReason::WrongType)),
    }
}

fn text<'t>(
    table: &'t Table,
    section: &str,
    key: &str,
    err: ErrFn,
) -> Result<Option<&'t str>, EcuError> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(err(&format!("{section}.{key}"), EcuErrorReason::WrongType)),
    }
}

fn bounded(value: u64, max: u64, field: &str, err: ErrFn) -> Result<u64, EcuError> {
    if (1..=max).contains(&value) {
        Ok(value)
    } else {
        Err(err(field, EcuErrorReason::OutOfRange))
    }
}

fn parse_transport(table: &Table, err: ErrFn) -> Result<XcpCanTransport, EcuError> {
    const S: &str = "transport";
    match text(table, S, "kind", err)? {
        Some("xcp_can") => {}
        Some(_) => return Err(err("transport.kind", EcuErrorReason::UnsupportedTransport)),
        None => return Err(err("transport.kind", EcuErrorReason::Missing)),
    }
    reject_unknown(
        table,
        S,
        &[
            "kind",
            "channel",
            "master_id",
            "slave_id",
            "extended",
            "timeout_ms",
        ],
        err,
    )?;
    let channel = text(table, S, "channel", err)?
        .ok_or_else(|| err("transport.channel", EcuErrorReason::Missing))?;
    let channel_valid = !channel.is_empty()
        && channel.len() <= 64
        && channel
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if !channel_valid {
        return Err(err("transport.channel", EcuErrorReason::InvalidValue));
    }
    let extended = boolean(table, S, "extended", err)?.unwrap_or(false);
    let limit = if extended { 0x1fff_ffff } else { 0x7ff };
    let id = |key: &str| -> Result<u32, EcuError> {
        let field = format!("transport.{key}");
        let value =
            integer(table, S, key, err)?.ok_or_else(|| err(&field, EcuErrorReason::Missing))?;
        if value > limit {
            return Err(err(&field, EcuErrorReason::OutOfRange));
        }
        Ok(value as u32)
    };
    let master_id = id("master_id")?;
    let slave_id = id("slave_id")?;
    if master_id == slave_id {
        return Err(err("transport.slave_id", EcuErrorReason::InvalidValue));
    }
    let timeout_ms = bounded(
        integer(table, S, "timeout_ms", err)?.unwrap_or(1_000),
        MAX_TIMEOUT_MS,
        "transport.timeout_ms",
        err,
    )?;
    Ok(XcpCanTransport {
        channel: channel.to_owned(),
        master_id,
        slave_id,
        extended,
        timeout_ms,
    })
}

fn parse_identity(table: &Table, err: ErrFn) -> Result<IdentityContract, EcuError> {
    const S: &str = "identity";
    let kind = text(table, S, "kind", err)?;
    match kind {
        None => Err(err("identity.kind", EcuErrorReason::Missing)),
        Some("none") => {
            reject_unknown(table, S, &["kind"], err)?;
            Ok(IdentityContract::None)
        }
        Some("vendor_get_id_build_id") => {
            reject_unknown(table, S, &["kind", "get_id_type"], err)?;
            let value = integer(table, S, "get_id_type", err)?
                .ok_or_else(|| err("identity.get_id_type", EcuErrorReason::Missing))?;
            // Types below 128 are standard/descriptive and cannot carry this
            // contract.
            match u8::try_from(value) {
                Ok(get_id_type) if get_id_type >= 128 => {
                    Ok(IdentityContract::VendorGetIdBuildId { get_id_type })
                }
                _ => Err(err("identity.get_id_type", EcuErrorReason::OutOfRange)),
            }
        }
        Some("epk") => {
            reject_unknown(table, S, &["kind", "address", "length", "extension"], err)?;
            let extension = integer(table, S, "extension", err)?.unwrap_or(0);
            let extension = u8::try_from(extension)
                .map_err(|_| err("identity.extension", EcuErrorReason::OutOfRange))?;
            let address = integer(table, S, "address", err)?;
            let length = integer(table, S, "length", err)?;
            if address.is_none() && length.is_none() {
                return Ok(IdentityContract::EpkFromElf { extension });
            }
            let address =
                address.ok_or_else(|| err("identity.address", EcuErrorReason::Missing))?;
            let address = u32::try_from(address)
                .map_err(|_| err("identity.address", EcuErrorReason::OutOfRange))?;
            let length = length.ok_or_else(|| err("identity.length", EcuErrorReason::Missing))?;
            let length = u8::try_from(length)
                .ok()
                .filter(|length| (1..=128).contains(length))
                .ok_or_else(|| err("identity.length", EcuErrorReason::OutOfRange))?;
            Ok(IdentityContract::Epk {
                address,
                extension,
                length,
            })
        }
        Some(_) => Err(err("identity.kind", EcuErrorReason::InvalidValue)),
    }
}

fn parse_connection(table: &Table, err: ErrFn) -> Result<ConnectionSettings, EcuError> {
    const S: &str = "connection";
    reject_unknown(
        table,
        S,
        &[
            "mode",
            "detection",
            "reconnect",
            "retry_initial_ms",
            "retry_max_ms",
            "health_check",
        ],
        err,
    )?;
    let defaults = ConnectionSettings::default();
    let mode = match text(table, S, "mode", err)? {
        None | Some("manual") => ConnectionMode::Manual,
        Some("auto") => ConnectionMode::Auto,
        Some(_) => return Err(err("connection.mode", EcuErrorReason::InvalidValue)),
    };
    let detection = match text(table, S, "detection", err)? {
        None | Some("passive") => Detection::Passive,
        Some("active") => Detection::Active,
        Some("hybrid") => Detection::Hybrid,
        Some(_) => return Err(err("connection.detection", EcuErrorReason::InvalidValue)),
    };
    let retry_initial_ms = bounded(
        integer(table, S, "retry_initial_ms", err)?.unwrap_or(defaults.retry_initial_ms),
        MAX_RETRY_MS,
        "connection.retry_initial_ms",
        err,
    )?;
    let retry_max_ms = bounded(
        integer(table, S, "retry_max_ms", err)?.unwrap_or(defaults.retry_max_ms),
        MAX_RETRY_MS,
        "connection.retry_max_ms",
        err,
    )?;
    if retry_initial_ms > retry_max_ms {
        return Err(err(
            "connection.retry_initial_ms",
            EcuErrorReason::InvalidValue,
        ));
    }
    Ok(ConnectionSettings {
        mode,
        detection,
        reconnect: boolean(table, S, "reconnect", err)?.unwrap_or(defaults.reconnect),
        retry_initial_ms,
        retry_max_ms,
        health_check: boolean(table, S, "health_check", err)?.unwrap_or(defaults.health_check),
    })
}

fn parse_daq(table: &Table, err: ErrFn) -> Result<DaqSettings, EcuError> {
    const S: &str = "daq";
    reject_unknown(
        table,
        S,
        &[
            "event",
            "prescaler",
            "start",
            "ieee754",
            "timestamp",
            "measure_shown",
            "ranges",
            "events",
            "rates",
        ],
        err,
    )?;
    let event = integer(table, S, "event", err)?
        .map(|event| u16::try_from(event).map_err(|_| err("daq.event", EcuErrorReason::OutOfRange)))
        .transpose()?;
    let prescaler = integer(table, S, "prescaler", err)?.unwrap_or(1);
    let prescaler = u8::try_from(bounded(prescaler, 255, "daq.prescaler", err)?)
        .map_err(|_| err("daq.prescaler", EcuErrorReason::OutOfRange))?;
    let start = match text(table, S, "start", err)? {
        None | Some("manual") => DaqStart::Manual,
        Some("with_measurement") => DaqStart::WithMeasurement,
        Some(_) => return Err(err("daq.start", EcuErrorReason::InvalidValue)),
    };
    let ranges = match table.get("ranges") {
        None => Vec::new(),
        Some(Value::Array(items)) if items.len() <= MAX_DAQ_RANGES => items
            .iter()
            .map(|item| match item {
                Value::Table(range) => parse_range(range, err),
                _ => Err(err("daq.ranges", EcuErrorReason::WrongType)),
            })
            .collect::<Result<_, _>>()?,
        Some(Value::Array(_)) => return Err(err("daq.ranges", EcuErrorReason::OutOfRange)),
        Some(_) => return Err(err("daq.ranges", EcuErrorReason::WrongType)),
    };
    let events = match table.get("events") {
        None => Vec::new(),
        Some(Value::Array(items)) if items.len() <= MAX_DAQ_EVENTS => {
            let mut events: Vec<DaqEvent> = Vec::with_capacity(items.len());
            for item in items {
                let Value::Table(entry) = item else {
                    return Err(err("daq.events", EcuErrorReason::WrongType));
                };
                let event = parse_event(entry, err)?;
                if events.iter().any(|other| other.id == event.id) {
                    return Err(err("daq.events.id", EcuErrorReason::InvalidValue));
                }
                events.push(event);
            }
            events
        }
        Some(Value::Array(_)) => return Err(err("daq.events", EcuErrorReason::OutOfRange)),
        Some(_) => return Err(err("daq.events", EcuErrorReason::WrongType)),
    };
    let rates = match table.get("rates") {
        None => std::collections::BTreeMap::new(),
        Some(Value::Table(rates)) if rates.len() <= MAX_DAQ_RATES => rates
            .iter()
            .map(|(path, value)| {
                if path.trim().is_empty()
                    || path.len() > MAX_DAQ_TEXT
                    || path.chars().any(char::is_control)
                {
                    return Err(err("daq.rates", EcuErrorReason::InvalidValue));
                }
                match value {
                    Value::Integer(event) => u16::try_from(*event)
                        .map(|event| (path.clone(), event))
                        .map_err(|_| err("daq.rates", EcuErrorReason::OutOfRange)),
                    _ => Err(err("daq.rates", EcuErrorReason::WrongType)),
                }
            })
            .collect::<Result<_, _>>()?,
        Some(Value::Table(_)) => return Err(err("daq.rates", EcuErrorReason::OutOfRange)),
        Some(_) => return Err(err("daq.rates", EcuErrorReason::WrongType)),
    };
    Ok(DaqSettings {
        event,
        prescaler,
        start,
        ieee754: boolean(table, S, "ieee754", err)?.unwrap_or(false),
        timestamp: boolean(table, S, "timestamp", err)?.unwrap_or(false),
        measure_shown: boolean(table, S, "measure_shown", err)?.unwrap_or(true),
        ranges,
        events,
        rates,
    })
}

fn parse_event(table: &Table, err: ErrFn) -> Result<DaqEvent, EcuError> {
    const S: &str = "daq.events";
    reject_unknown(table, S, &["id", "name"], err)?;
    let id = integer(table, S, "id", err)?
        .ok_or_else(|| err("daq.events.id", EcuErrorReason::Missing))?;
    let id = u16::try_from(id).map_err(|_| err("daq.events.id", EcuErrorReason::OutOfRange))?;
    let name = text(table, S, "name", err)?
        .ok_or_else(|| err("daq.events.name", EcuErrorReason::Missing))?;
    if name.trim().is_empty() || name.len() > MAX_DAQ_TEXT || name.chars().any(char::is_control) {
        return Err(err("daq.events.name", EcuErrorReason::InvalidValue));
    }
    Ok(DaqEvent {
        id,
        name: name.to_owned(),
    })
}

fn parse_range(table: &Table, err: ErrFn) -> Result<DaqRange, EcuError> {
    const S: &str = "daq.ranges";
    reject_unknown(
        table,
        S,
        &["elf_start", "length", "extension", "ecu_start"],
        err,
    )?;
    let elf_start = integer(table, S, "elf_start", err)?
        .ok_or_else(|| err("daq.ranges.elf_start", EcuErrorReason::Missing))?;
    let length = integer(table, S, "length", err)?
        .filter(|length| *length > 0)
        .ok_or_else(|| err("daq.ranges.length", EcuErrorReason::Missing))?;
    if elf_start.checked_add(length).is_none() {
        return Err(err("daq.ranges.length", EcuErrorReason::OutOfRange));
    }
    let extension = u8::try_from(integer(table, S, "extension", err)?.unwrap_or(0))
        .map_err(|_| err("daq.ranges.extension", EcuErrorReason::OutOfRange))?;
    let ecu_start = integer(table, S, "ecu_start", err)?
        .map(|start| {
            u32::try_from(start)
                .map_err(|_| err("daq.ranges.ecu_start", EcuErrorReason::OutOfRange))
        })
        .transpose()?;
    if ecu_start.is_none() && u32::try_from(elf_start).is_err() {
        return Err(err("daq.ranges.ecu_start", EcuErrorReason::Missing));
    }
    Ok(DaqRange {
        elf_start,
        length,
        extension,
        ecu_start,
    })
}

/// All discovered ECU objects in identity order; each parses independently,
/// so one invalid file never hides the others.
pub fn ecu_definitions(catalog: &Catalog) -> Vec<Result<EcuDefinition, EcuError>> {
    catalog
        .files()
        .iter()
        .filter(|(ObjectId(kind, _), _)| *kind == Kind::Ecus)
        .map(|(ObjectId(_, id), fragment)| parse_ecu(id, &fragment.text))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
schema_version = 1
id = "motor"
name = "Motor ECU"
elf = "build/motor.elf"
[transport]
kind = "xcp_can"
channel = "can1"
master_id = 1792
slave_id = 1793
extended = false
timeout_ms = 250
[identity]
kind = "vendor_get_id_build_id"
get_id_type = 200
[connection]
mode = "auto"
detection = "hybrid"
reconnect = true
retry_initial_ms = 500
retry_max_ms = 8000
health_check = false
[daq]
event = 2
prescaler = 4
start = "with_measurement"
ieee754 = true
timestamp = true
[[daq.events]]
id = 2
name = "10 ms"
[[daq.events]]
id = 5
name = "100 ms"
[daq.rates]
"engine.speed" = 5
[[daq.ranges]]
elf_start = 0x70000000
length = 0x18000
[[daq.ranges]]
elf_start = 0xB0000000
length = 256
extension = 1
ecu_start = 0x60000000
[future]
mode = "automatic"
"#;

    fn reason(text: &str) -> (String, EcuErrorReason) {
        let error = parse_ecu("motor", text).unwrap_err();
        (error.field, error.reason)
    }

    fn with(transport: &str, connection: &str) -> String {
        format!("schema_version = 1\nid = \"motor\"\n[transport]\n{transport}\n[connection]\n{connection}\n")
    }

    const ROUTE: &str = "kind = \"xcp_can\"\nchannel = \"can1\"\nmaster_id = 1792\nslave_id = 1793";

    #[test]
    fn full_candidate_fragment_maps_to_runtime_policy() {
        let ecu = parse_ecu("motor", FULL).unwrap();
        assert_eq!(ecu.name.as_deref(), Some("Motor ECU"));
        assert_eq!(ecu.elf.as_deref(), Some("build/motor.elf"));
        let transport = ecu.transport.clone().unwrap();
        assert_eq!(
            transport,
            XcpCanTransport {
                channel: "can1".into(),
                master_id: 0x700,
                slave_id: 0x701,
                extended: false,
                timeout_ms: 250,
            }
        );
        assert_eq!(transport.timeouts().response, Duration::from_millis(250));
        assert_eq!(ecu.uninterpreted, ["future"]);
        assert_eq!(
            ecu.daq,
            DaqSettings {
                event: Some(2),
                prescaler: 4,
                start: DaqStart::WithMeasurement,
                ieee754: true,
                timestamp: true,
                measure_shown: true,
                ranges: vec![
                    DaqRange {
                        elf_start: 0x7000_0000,
                        length: 0x18000,
                        extension: 0,
                        ecu_start: None,
                    },
                    DaqRange {
                        elf_start: 0xB000_0000,
                        length: 256,
                        extension: 1,
                        ecu_start: Some(0x6000_0000),
                    },
                ],
                events: vec![
                    DaqEvent {
                        id: 2,
                        name: "10 ms".into(),
                    },
                    DaqEvent {
                        id: 5,
                        name: "100 ms".into(),
                    },
                ],
                rates: [("engine.speed".to_owned(), 5)].into(),
            }
        );
        assert_eq!(ecu.daq.event_of("engine.speed"), Some(5));
        assert_eq!(ecu.daq.event_of("other"), Some(2));
        assert_eq!(ecu.daq.event_name(5), "100 ms");
        assert_eq!(ecu.daq.event_name(9), "Event 9");
        assert_eq!(
            ecu.identity,
            IdentityContract::VendorGetIdBuildId { get_id_type: 200 }
        );
        assert_eq!(ecu.identity.build_id_contract(), BuildIdContract::new(200));
        assert!(ecu.identity.preparation().verify_identity);
        assert_eq!(ecu.identity.preparation().start_daq, None);
        assert!(!IdentityContract::None.preparation().verify_identity);
        let route = transport
            .endpoint(
                SourceId::new(1),
                ChannelId::new(3),
                TxPadding::Fixed { byte: 0 },
            )
            .unwrap();
        assert_eq!(route.config().request_id, CanId::standard(0x700).unwrap());
        assert_eq!(route.config().response_id, CanId::standard(0x701).unwrap());
        assert_eq!(route.config().channel, ChannelId::new(3));
        let extended = XcpCanTransport {
            extended: true,
            master_id: 0x1800_0001,
            ..transport.clone()
        };
        let route = extended
            .endpoint(
                SourceId::new(1),
                ChannelId::new(3),
                TxPadding::Minimal { byte: 0 },
            )
            .unwrap();
        assert_eq!(
            route.config().request_id,
            CanId::extended(0x1800_0001).unwrap()
        );
        let invalid = XcpCanTransport {
            master_id: 0x800,
            ..transport.clone()
        };
        assert!(invalid
            .endpoint(
                SourceId::new(1),
                ChannelId::new(3),
                TxPadding::Minimal { byte: 0 }
            )
            .is_err());
        let policy = ecu.connection.policy(ecu.transport.as_ref());
        assert!(policy.auto_connect);
        assert!(policy.auto_reconnect);
        assert!(!policy.health_check);
        assert_eq!(policy.initial_retry, Duration::from_millis(500));
        assert_eq!(policy.max_retry, Duration::from_millis(8_000));
        assert_eq!(policy.command_timeout, Duration::from_millis(500));
        assert_eq!(policy.validate(), Ok(()));
    }

    #[test]
    fn baseline_fragment_without_extensions_is_manual_and_offline() {
        let ecu = parse_ecu(
            "motor",
            "schema_version = 1\nid = \"motor\"\nname = \"Motor ECU\"\nelf = \"build/motor.elf\"\n",
        )
        .unwrap();
        assert_eq!(ecu.transport, None);
        assert_eq!(ecu.connection, ConnectionSettings::default());
        let policy = ecu.connection.policy(None);
        assert!(!policy.auto_connect);
        assert_eq!(policy, PolicyConfig::default());
    }

    #[test]
    fn identity_validation() {
        let identity =
            |body: &str| format!("schema_version = 1\nid = \"motor\"\n[identity]\n{body}\n");
        assert_eq!(
            parse_ecu("motor", &identity("kind = \"none\""))
                .unwrap()
                .identity,
            IdentityContract::None
        );
        let epk = parse_ecu(
            "motor",
            &identity("kind = \"epk\"\naddress = 0x80000014\nlength = 32"),
        )
        .unwrap()
        .identity;
        assert_eq!(
            epk,
            IdentityContract::Epk {
                address: 0x8000_0014,
                extension: 0,
                length: 32
            }
        );
        assert_eq!(epk.build_id_contract(), None);
        for (body, extension) in [("", 0), ("\nextension = 2", 2)] {
            let from_elf = parse_ecu("motor", &identity(&format!("kind = \"epk\"{body}"))).unwrap();
            assert_eq!(
                from_elf.identity,
                IdentityContract::EpkFromElf { extension }
            );
        }
        for (body, field, expected) in [
            (
                "kind = \"epk\"\naddress = 1",
                "identity.length",
                EcuErrorReason::Missing,
            ),
            (
                "kind = \"epk\"\nlength = 4",
                "identity.address",
                EcuErrorReason::Missing,
            ),
            (
                "kind = \"epk\"\naddress = 1\nlength = 129",
                "identity.length",
                EcuErrorReason::OutOfRange,
            ),
            (
                "kind = \"epk\"\naddress = 0x100000000\nlength = 4",
                "identity.address",
                EcuErrorReason::OutOfRange,
            ),
            ("", "identity.kind", EcuErrorReason::Missing),
            (
                "kind = \"vendor_get_id_build_id\"",
                "identity.get_id_type",
                EcuErrorReason::Missing,
            ),
            (
                "kind = \"vendor_get_id_build_id\"\nget_id_type = 1",
                "identity.get_id_type",
                EcuErrorReason::OutOfRange,
            ),
            (
                "kind = \"vendor_get_id_build_id\"\nget_id_type = 256",
                "identity.get_id_type",
                EcuErrorReason::OutOfRange,
            ),
            (
                "kind = \"vendor_get_id_build_id\"\nget_id_type = 200\nbytes = 8",
                "identity.bytes",
                EcuErrorReason::UnknownField,
            ),
            (
                "kind = \"none\"\nget_id_type = 200",
                "identity.get_id_type",
                EcuErrorReason::UnknownField,
            ),
            (
                "kind = \"serial\"",
                "identity.kind",
                EcuErrorReason::InvalidValue,
            ),
        ] {
            assert_eq!(reason(&identity(body)), (field.into(), expected), "{body}");
        }
        assert_eq!(
            reason("schema_version = 1\nid = \"motor\"\nidentity = \"x\"\n"),
            ("identity".into(), EcuErrorReason::WrongType)
        );
    }

    #[test]
    fn auto_with_passive_detection_never_probes() {
        let ecu = parse_ecu("motor", &with(ROUTE, "mode = \"auto\"")).unwrap();
        assert_eq!(ecu.connection.detection, Detection::Passive);
        assert!(!ecu.connection.policy(ecu.transport.as_ref()).auto_connect);
    }

    #[test]
    fn transport_validation() {
        let base = "channel = \"can1\"\nmaster_id = 1792\nslave_id = 1793";
        assert_eq!(
            reason(&with(base, "")),
            ("transport.kind".into(), EcuErrorReason::Missing)
        );
        assert_eq!(
            reason(&with(&format!("kind = \"xcp_eth\"\n{base}"), "")),
            (
                "transport.kind".into(),
                EcuErrorReason::UnsupportedTransport
            )
        );
        assert_eq!(
            reason(&with(&format!("{ROUTE}\nadapter_serial = \"x\""), "")),
            (
                "transport.adapter_serial".into(),
                EcuErrorReason::UnknownField
            )
        );
        assert_eq!(
            reason(&with(
                "kind = \"xcp_can\"\nchannel = \"can1\"\nmaster_id = 2048\nslave_id = 1",
                ""
            )),
            ("transport.master_id".into(), EcuErrorReason::OutOfRange)
        );
        assert!(parse_ecu(
            "motor",
            &with(
                "kind = \"xcp_can\"\nchannel = \"can1\"\nmaster_id = 2048\nslave_id = 1\nextended = true",
                ""
            )
        )
        .is_ok());
        assert_eq!(
            reason(&with(
                "kind = \"xcp_can\"\nchannel = \"can1\"\nmaster_id = 5\nslave_id = 5",
                ""
            )),
            ("transport.slave_id".into(), EcuErrorReason::InvalidValue)
        );
        assert_eq!(
            reason(&with(
                "kind = \"xcp_can\"\nchannel = \"c a n\"\nmaster_id = 1\nslave_id = 2",
                ""
            )),
            ("transport.channel".into(), EcuErrorReason::InvalidValue)
        );
        assert_eq!(
            reason(&with(&format!("{ROUTE}\ntimeout_ms = 0"), "")),
            ("transport.timeout_ms".into(), EcuErrorReason::OutOfRange)
        );
        assert_eq!(
            reason(&with(&format!("{ROUTE}\nmaster_id = -1"), "")).1,
            EcuErrorReason::Syntax,
            "duplicate key is a TOML error"
        );
        assert_eq!(
            reason(&with(
                "kind = \"xcp_can\"\nchannel = \"can1\"\nmaster_id = -1\nslave_id = 2",
                ""
            )),
            ("transport.master_id".into(), EcuErrorReason::OutOfRange)
        );
        assert_eq!(
            reason("schema_version = 1\nid = \"motor\"\ntransport = 3\n"),
            ("transport".into(), EcuErrorReason::WrongType)
        );
    }

    #[test]
    fn connection_validation() {
        assert_eq!(
            reason(&with(ROUTE, "mode = \"always\"")),
            ("connection.mode".into(), EcuErrorReason::InvalidValue)
        );
        assert_eq!(
            reason(&with(ROUTE, "detection = \"ping\"")),
            ("connection.detection".into(), EcuErrorReason::InvalidValue)
        );
        assert_eq!(
            reason(&with(
                ROUTE,
                "retry_initial_ms = 20000\nretry_max_ms = 10000"
            )),
            (
                "connection.retry_initial_ms".into(),
                EcuErrorReason::InvalidValue
            )
        );
        assert_eq!(
            reason(&with(ROUTE, "retry_max_ms = 0")),
            ("connection.retry_max_ms".into(), EcuErrorReason::OutOfRange)
        );
        assert_eq!(
            reason(&with(ROUTE, "reconnect = \"yes\"")),
            ("connection.reconnect".into(), EcuErrorReason::WrongType)
        );
        assert_eq!(
            reason(&with(ROUTE, "grant_tx = true")),
            ("connection.grant_tx".into(), EcuErrorReason::UnknownField),
            "no stored authorization field"
        );
    }

    #[test]
    fn daq_defaults_are_manual_without_event_and_invalid_values_are_rejected() {
        let base = "schema_version = 1\nid = \"motor\"\n";
        let ecu = parse_ecu("motor", base).unwrap();
        assert_eq!(ecu.daq, DaqSettings::default());
        assert_eq!(ecu.daq.start, DaqStart::Manual);
        for (daq, field) in [
            ("[daq]\nevent = 70000", "daq.event"),
            ("[daq]\nprescaler = 0", "daq.prescaler"),
            ("[daq]\nstart = \"always\"", "daq.start"),
            ("[daq]\nmode = \"automatic\"", "daq.mode"),
            (
                "[[daq.events]]\nid = 1\nname = \"a\"\n[[daq.events]]\nid = 1\nname = \"b\"",
                "daq.events.id",
            ),
            ("[[daq.events]]\nid = 1\nname = \" \"", "daq.events.name"),
            ("[[daq.events]]\nname = \"a\"", "daq.events.id"),
            ("[daq.rates]\n\"speed\" = 70000", "daq.rates"),
            ("[daq.rates]\n\"speed\" = \"fast\"", "daq.rates"),
            (
                "[[daq.ranges]]\nelf_start = 0\nlength = 0",
                "daq.ranges.length",
            ),
            (
                "[[daq.ranges]]\nelf_start = 0x100000000\nlength = 4",
                "daq.ranges.ecu_start",
            ),
            (
                "[[daq.ranges]]\nelf_start = 0\nlength = 4\nextension = 256",
                "daq.ranges.extension",
            ),
        ] {
            let error = parse_ecu("motor", &format!("{base}{daq}\n")).unwrap_err();
            assert_eq!(error.field, field, "{daq}");
        }
        let many = "[[daq.ranges]]\nelf_start = 0\nlength = 4\n".repeat(MAX_DAQ_RANGES + 1);
        assert_eq!(
            parse_ecu("motor", &format!("{base}{many}"))
                .unwrap_err()
                .field,
            "daq.ranges"
        );
    }
}
