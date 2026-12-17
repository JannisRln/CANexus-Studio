//! Predefined XCP DAQ lists and bounded absolute-ODT decoding over CAN/CAN FD.
//!
//! The target's actual predefined layout must be supplied by a trusted
//! resource owner. Neither ELF nor an observed PID proves a DAQ layout.
//! Commands use the existing single-CTO session and CAN scheduler. No STIM,
//! dynamic allocation, seed/key, implicit start, or timestamp correlation.

use super::ByteOrderCodec;
use crate::{can::CanFrame, event::Observed};

use super::{
    can_host::{Notice, Outcome},
    can_transport::{self, CanEndpoint},
    metadata::{Conversion, ConversionError, Metadata},
    scalar::{Codec, CodecError, RawValue},
    AddressGranularity, ByteOrder, ConnectionInfo, State, UnsolicitedKind,
};

/// DAQ bit in CONNECT resource and GET_STATUS protection flags.
pub const RESOURCE: u8 = 0x04;
const PID_COUNT: usize = 0xfc;

/// Explicit expectations for an already predefined acquisition list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ListSpec {
    pub list: u16,
    pub event: u16,
    pub prescaler: u8,
    pub timestamp: bool,
}

/// Supported DAQ CTOs. Start never changes the target's list configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Control {
    ProcessorInfo,
    ResolutionInfo,
    EventInfo(u16),
    /// Acknowledgement identity only; direct submission is refused.
    Configure(super::dynamic_daq::Step),
    ListMode(u16),
    StartList(ListSpec),
    StopList(u16),
}

impl Control {
    pub(super) fn request(self, order: ByteOrder) -> ([u8; 8], usize) {
        let (opcode, mode, list) = match self {
            Self::ProcessorInfo => return ([0xda, 0, 0, 0, 0, 0, 0, 0], 1),
            Self::ResolutionInfo => return ([0xd9, 0, 0, 0, 0, 0, 0, 0], 1),
            Self::EventInfo(event) => (0xd7, 0, event),
            Self::Configure(step) => return step.request(order),
            Self::ListMode(list) => (0xdf, 0, list),
            Self::StartList(spec) => (0xde, 1, spec.list),
            Self::StopList(list) => (0xde, 0, list),
        };
        let number = match order {
            ByteOrder::LittleEndian => list.to_le_bytes(),
            ByteOrder::BigEndian => list.to_be_bytes(),
        };
        ([opcode, mode, number[0], number[1], 0, 0, 0, 0], 4)
    }

    pub(super) const fn response_len(self) -> usize {
        match self {
            Self::ProcessorInfo | Self::ResolutionInfo | Self::ListMode(_) => 8,
            Self::EventInfo(_) => 7,
            Self::Configure(_) => 1,
            Self::StartList(_) | Self::StopList(_) => 2,
        }
    }

    // The session has already checked the complete response length.
    pub(super) fn reply(self, packet: &[u8], order: ByteOrder) -> Reply {
        let word = |offset: usize| order.decode_u16([packet[offset], packet[offset + 1]]);
        match self {
            Self::ProcessorInfo => Reply::Processor(ProcessorInfo {
                properties: packet[1],
                max_daq: word(2),
                max_event_channel: word(4),
                min_daq: packet[6],
                key_byte: packet[7],
            }),
            Self::ResolutionInfo => Reply::Resolution(ResolutionInfo {
                daq_granularity: packet[1],
                max_entry_size: packet[2],
                stim_granularity: packet[3],
                max_stim_entry_size: packet[4],
                timestamp_mode: packet[5],
                timestamp_ticks: word(6),
            }),
            Self::EventInfo(event) => Reply::Event(super::dynamic_daq::EventInfo {
                event,
                properties: packet[1],
                max_lists: packet[2],
                name_len: packet[3],
                cycle: packet[4],
                unit: packet[5],
                priority: packet[6],
            }),
            Self::Configure(step) => Reply::Configured(step),
            Self::ListMode(list) => Reply::Mode(ListMode {
                list,
                flags: packet[1],
                event: word(4),
                prescaler: packet[6],
                priority: packet[7],
            }),
            Self::StartList(spec) => Reply::Started {
                spec,
                first_pid: packet[1],
            },
            Self::StopList(list) => Reply::Stopped { list },
        }
    }
}

/// GET_DAQ_PROCESSOR_INFO, retaining raw capability fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcessorInfo {
    pub properties: u8,
    pub max_daq: u16,
    pub max_event_channel: u16,
    pub min_daq: u8,
    pub key_byte: u8,
}

impl ProcessorInfo {
    /// This initial profile only accepts absolute ODT identification and
    /// already predefined lists (number below MIN_DAQ).
    #[must_use]
    pub fn supports(self, spec: ListSpec) -> bool {
        self.key_byte & 0xc0 == 0
            && self.properties & 0xc0 != 0xc0
            && u16::from(self.min_daq) <= self.max_daq
            && spec.list < u16::from(self.min_daq)
            && (self.max_event_channel == 0 || spec.event < self.max_event_channel)
            && spec.prescaler != 0
            && (spec.prescaler == 1 || self.properties & 2 != 0)
            && (!spec.timestamp || self.properties & 0x10 != 0)
    }

    pub(super) const fn max_pid(self) -> u8 {
        if self.properties & 0x40 != 0 {
            0x7b
        } else {
            0xfb
        }
    }
}

/// GET_DAQ_RESOLUTION_INFO, with ECU clock metadata kept in wire units.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResolutionInfo {
    pub daq_granularity: u8,
    pub max_entry_size: u8,
    pub stim_granularity: u8,
    pub max_stim_entry_size: u8,
    pub timestamp_mode: u8,
    pub timestamp_ticks: u16,
}

/// GET_DAQ_LIST_MODE, scoped to the requested list.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ListMode {
    pub list: u16,
    pub flags: u8,
    pub event: u16,
    pub prescaler: u8,
    pub priority: u8,
}

impl ListMode {
    /// Refuses selected, running, STIM and PID-off lists.
    #[must_use]
    pub fn matches(self, spec: ListSpec) -> bool {
        self.list == spec.list
            && self.flags & 0x63 == 0
            && self.event == spec.event
            && self.prescaler == spec.prescaler
            && (self.flags & 0x10 != 0) == spec.timestamp
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reply {
    Processor(ProcessorInfo),
    Resolution(ResolutionInfo),
    Event(super::dynamic_daq::EventInfo),
    Configured(super::dynamic_daq::Step),
    Mode(ListMode),
    Started { spec: ListSpec, first_pid: u8 },
    Stopped { list: u16 },
}

/// One scalar entry in exact ECU ODT order. Identity is session-local, not
/// an ELF address; the owner maps it to a stable logical measurement object.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Entry {
    pub signal: u64,
    pub codec: Codec,
    pub conversion: Conversion,
}

impl Entry {
    /// Decodes one scalar using the exact acknowledged layout and metadata.
    /// A failed conversion retains the original raw representation.
    #[must_use]
    pub fn decode_sample(&self, bytes: &[u8]) -> Sample {
        let raw = self.codec.decode(bytes);
        let physical = raw
            .and_then(|value| self.codec.exact_number(value))
            .map_err(ValueError::Codec)
            .and_then(|value| {
                Metadata {
                    conversion: self.conversion,
                    ..Metadata::default()
                }
                .physical(value)
                .map_err(ValueError::Conversion)
            });
        Sample {
            signal: self.signal,
            raw,
            physical,
        }
    }
}

/// A dense ODT with no implicit alignment, bitfields, or packed-mode entries.
#[derive(Clone, Copy, Debug)]
pub struct Odt<'a> {
    pub entries: &'a [Entry],
}

#[derive(Clone, Copy, Debug)]
pub struct ListLayout<'a> {
    pub spec: ListSpec,
    pub odts: &'a [Odt<'a>],
}

#[derive(Clone, Copy, Debug)]
pub struct Config<'a> {
    pub endpoint: u64,
    pub route: CanEndpoint,
    pub connection: ConnectionInfo,
    pub processor: ProcessorInfo,
    pub resolution: ResolutionInfo,
    pub lists: &'a [ListLayout<'a>],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    UnsupportedProfile,
    InvalidLayout,
    DuplicateList,
    InvalidEntry,
    InvalidTimestamp,
    DtoTooLarge,
    UnknownList(u16),
    UnexpectedStart(u16),
    ConflictingPid(u8),
    UnknownPid(u8),
    TruncatedDto { expected: usize, actual: usize },
    Overload,
    RecoveryRequired,
    Framing(can_transport::Error),
}

/// Raw, potentially wrapping ECU timestamp; not a host-clock time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EcuTimestamp {
    pub counter: u32,
    pub width: u8,
    pub unit_code: u8,
    pub timestamp_ticks: u16,
}

impl EcuTimestamp {
    /// Decodes exactly the negotiated timestamp bytes. No host-clock
    /// conversion or wrap reconstruction is implied.
    #[must_use]
    pub fn decode(bytes: &[u8], order: ByteOrder, resolution: ResolutionInfo) -> Option<Self> {
        let width = usize::from(resolution.timestamp_mode & 7);
        if !matches!(width, 1 | 2 | 4)
            || bytes.len() != width
            || resolution.timestamp_ticks == 0
            || resolution.timestamp_mode >> 4 > 12
        {
            return None;
        }
        let mut raw = [0; 4];
        let counter = match order {
            ByteOrder::LittleEndian => {
                raw[..width].copy_from_slice(bytes);
                u32::from_le_bytes(raw)
            }
            ByteOrder::BigEndian => {
                raw[4 - width..].copy_from_slice(bytes);
                u32::from_be_bytes(raw)
            }
        };
        Some(Self {
            counter,
            width: width as u8,
            unit_code: resolution.timestamp_mode >> 4,
            timestamp_ticks: resolution.timestamp_ticks,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueError {
    Codec(CodecError),
    Conversion(ConversionError),
}

/// Raw values retain exact integer/IEEE bits; invalid physical conversion
/// does not erase the raw value. A malformed scalar remains an explicit error.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub signal: u64,
    pub raw: Result<RawValue, CodecError>,
    pub physical: Result<f64, ValueError>,
}

/// Borrowed decoded packet; retains original CAN observation and ECU clock
/// independently. Only the first ODT has a timestamp in this profile.
/// No cross-ODT cycle assembly or clock synchronization is implied.
#[derive(Debug)]
pub struct Dto<'a> {
    pub list: u16,
    pub odt: usize,
    pub event: u16,
    pub ecu_timestamp: Option<EcuTimestamp>,
    pub frame: &'a Observed<CanFrame>,
    entries: &'a [Entry],
    data: &'a [u8],
}

impl Dto<'_> {
    /// Allocation-free, typed iteration over the validated data extent.
    pub fn samples(&self) -> impl Iterator<Item = Sample> + '_ {
        self.entries.iter().scan(self.data, |remaining, entry| {
            let (bytes, rest) = remaining.split_at(entry.codec.kind().bytes());
            *remaining = rest;
            Some(entry.decode_sample(bytes))
        })
    }
}

/// Session-scoped decoder with fixed PID lookup and no packet allocations.
/// The owner passes every host notice in order and invalidates on capture
/// gaps, artifact change, host failure, stop/disposal or context replacement.
/// A stopped PID is never reused in this decoder; drain the old transport
/// boundary before constructing a new one.
pub struct Decoder<'a> {
    config: Config<'a>,
    table: [Option<(usize, usize)>; PID_COUNT],
    started: [bool; PID_COUNT],
    running: [bool; PID_COUNT],
    active: usize,
    failed: bool,
}

impl<'a> Decoder<'a> {
    /// Validate every ODT against the negotiated CAN DTO and ECU entry limits.
    pub fn new(config: Config<'a>) -> Result<Self, Error> {
        Self::new_checked(config, false)
    }

    pub(super) fn new_dynamic(config: Config<'a>) -> Result<Self, Error> {
        Self::new_checked(config, true)
    }

    fn new_checked(config: Config<'a>, dynamic: bool) -> Result<Self, Error> {
        let resolution = config.resolution;
        if config.connection.resources & RESOURCE == 0
            || config.connection.granularity != AddressGranularity::Byte
            || config.connection.max_dto == 0
            || config.connection.max_dto > config.route.limits().max_dto
            || config.processor.key_byte & 0xc0 != 0
            || config.processor.properties & 0xc0 == 0xc0
            || !matches!(resolution.daq_granularity, 1 | 2 | 4 | 8)
            || resolution.max_entry_size == 0
        {
            return Err(Error::UnsupportedProfile);
        }
        let max_pids = usize::from(config.processor.max_pid()) + 1;
        if config.lists.is_empty() || config.lists.len() > max_pids {
            return Err(Error::InvalidLayout);
        }
        let mut odt_count = 0;
        for (index, list) in config.lists.iter().enumerate() {
            let supported = if dynamic {
                super::dynamic_daq::supports(config.processor, list.spec)
            } else {
                config.processor.supports(list.spec)
            };
            if !supported || list.odts.is_empty() {
                return Err(Error::InvalidLayout);
            }
            if config.lists[..index]
                .iter()
                .any(|other| other.spec.list == list.spec.list)
            {
                return Err(Error::DuplicateList);
            }
            if list.odts.len() > max_pids - odt_count {
                return Err(Error::InvalidLayout);
            }
            odt_count += list.odts.len();
            let timestamp = timestamp_width(config.processor, resolution, list.spec.timestamp)?;
            for (odt_index, odt) in list.odts.iter().enumerate() {
                if odt.entries.is_empty() || odt.entries.len() > 63 {
                    return Err(Error::InvalidLayout);
                }
                let mut len = 1 + if odt_index == 0 { timestamp } else { 0 };
                for entry in odt.entries {
                    let bytes = entry.codec.kind().bytes();
                    if bytes > usize::from(resolution.max_entry_size)
                        || !bytes.is_multiple_of(usize::from(resolution.daq_granularity))
                        || !(Metadata {
                            conversion: entry.conversion,
                            ..Metadata::default()
                        })
                        .is_valid()
                    {
                        return Err(Error::InvalidEntry);
                    }
                    len += bytes;
                }
                if len > usize::from(config.connection.max_dto) {
                    return Err(Error::DtoTooLarge);
                }
            }
        }
        Ok(Self {
            config,
            table: [None; PID_COUNT],
            started: [false; PID_COUNT],
            running: [false; PID_COUNT],
            active: 0,
            failed: false,
        })
    }

    /// Permanently withdraw all sample eligibility after a loss or stale binding.
    pub fn invalidate(&mut self) {
        self.failed = true;
        self.running.fill(false);
        self.active = 0;
    }

    #[must_use]
    pub const fn recovery_required(&self) -> bool {
        self.failed
    }

    fn fail<T>(&mut self, error: Error) -> Result<T, Error> {
        self.invalidate();
        Err(error)
    }

    fn activate(&mut self, spec: ListSpec, first_pid: u8) -> Result<(), Error> {
        let Some(index) = self
            .config
            .lists
            .iter()
            .position(|list| list.spec.list == spec.list)
        else {
            return self.fail(Error::UnknownList(spec.list));
        };
        let list = self.config.lists[index];
        if list.spec != spec || self.started[index] {
            return self.fail(Error::UnexpectedStart(spec.list));
        }
        let first = usize::from(first_pid);
        let end = first + list.odts.len();
        if end > usize::from(self.config.processor.max_pid()) + 1 {
            return self.fail(Error::ConflictingPid(first_pid));
        }
        if let Some(pid) = (first..end).find(|&pid| self.table[pid].is_some()) {
            return self.fail(Error::ConflictingPid(pid as u8));
        }
        for (odt, slot) in self.table[first..end].iter_mut().enumerate() {
            *slot = Some((index, odt));
        }
        self.started[index] = true;
        self.running[index] = true;
        self.active += 1;
        Ok(())
    }

    /// Consume an original CanHost notice. No DTO can activate a list:
    /// only a matching positive START_STOP_DAQ_LIST reply installs its PIDs.
    /// Pre-ACK or post-stop DTOs never produce measurements.
    pub fn receive<'b>(&'b mut self, notice: &'b Notice) -> Result<Option<Dto<'b>>, Error> {
        if notice.endpoint != self.config.endpoint {
            return Ok(None);
        }
        if self.failed {
            return Err(Error::RecoveryRequired);
        }
        let packet = match self
            .config
            .route
            .receive(&notice.frame, State::Connected(self.config.connection))
        {
            Ok(Some(packet)) => packet,
            Ok(None) => return Ok(None),
            Err(error) => return self.fail(Error::Framing(error)),
        };
        match notice.outcome {
            Outcome::Daq(Reply::Started { spec, first_pid }) => {
                self.activate(spec, first_pid)?;
                return Ok(None);
            }
            Outcome::Daq(Reply::Stopped { list }) => {
                if let Some(index) = self
                    .config
                    .lists
                    .iter()
                    .position(|layout| layout.spec.list == list)
                {
                    if self.running[index] {
                        self.running[index] = false;
                        self.active -= 1;
                    }
                    self.started[index] = true;
                }
                return Ok(None);
            }
            Outcome::Daq(Reply::Configured(_)) | Outcome::Connected(_) | Outcome::Disconnected => {
                return self.fail(Error::RecoveryRequired);
            }
            Outcome::Rejected { code: 0, .. } => {
                return self.fail(Error::RecoveryRequired);
            }
            Outcome::Unsolicited(UnsolicitedKind::Event) => match packet.get(1) {
                Some(0x06) => return self.fail(Error::Overload),
                Some(0x01 | 0x07) => return self.fail(Error::RecoveryRequired),
                _ => return Ok(None),
            },
            Outcome::Unsolicited(UnsolicitedKind::Data) => {}
            _ => return Ok(None),
        }
        if self.active == 0 {
            return Ok(None);
        }
        let pid = packet[0];
        if pid > 0xfb {
            return self.fail(Error::UnknownPid(pid));
        }
        if self.config.processor.properties & 0x40 != 0 && pid & 0x80 != 0 {
            return self.fail(Error::Overload);
        }
        let Some((list_index, odt_index)) = self.table[usize::from(pid)] else {
            // Other lists can be starting asynchronously. Do not assign a
            // sample to a guessed PID; the caller can record this diagnostic.
            return Err(Error::UnknownPid(pid));
        };
        if !self.running[list_index] {
            return Ok(None);
        }
        let layout = self.config.lists[list_index];
        let entries = layout.odts[odt_index].entries;
        let width = if odt_index == 0 {
            timestamp_width(
                self.config.processor,
                self.config.resolution,
                layout.spec.timestamp,
            )?
        } else {
            0
        };
        let end = 1
            + width
            + entries
                .iter()
                .map(|entry| entry.codec.kind().bytes())
                .sum::<usize>();
        if packet.len() < end {
            return self.fail(Error::TruncatedDto {
                expected: end,
                actual: packet.len(),
            });
        }
        let ecu_timestamp = if width == 0 {
            None
        } else {
            let Some(timestamp) = EcuTimestamp::decode(
                &packet[1..1 + width],
                self.config.connection.byte_order,
                self.config.resolution,
            ) else {
                return self.fail(Error::InvalidTimestamp);
            };
            Some(timestamp)
        };
        Ok(Some(Dto {
            list: layout.spec.list,
            odt: odt_index,
            event: layout.spec.event,
            ecu_timestamp,
            frame: &notice.frame,
            entries,
            data: &packet[1 + width..end],
        }))
    }
}

pub(super) fn timestamp_width(
    processor: ProcessorInfo,
    resolution: ResolutionInfo,
    enabled: bool,
) -> Result<usize, Error> {
    if !enabled {
        if processor.properties & 0x10 != 0 && resolution.timestamp_mode & 8 != 0 {
            return Err(Error::InvalidTimestamp);
        }
        return Ok(0);
    }
    let width = resolution.timestamp_mode & 7;
    if processor.properties & 0x10 == 0
        || !matches!(width, 1 | 2 | 4)
        || resolution.timestamp_mode >> 4 > 12
        || resolution.timestamp_ticks == 0
    {
        return Err(Error::InvalidTimestamp);
    }
    Ok(usize::from(width))
}
