//! Decode context of an acknowledged dynamic XCP DAQ acquisition, saved
//! with a raw recording, and the replay decoder that reproduces its
//! measurement samples from the recorded frames (DEV-044, DEV-DEC-049).
//!
//! Durable recording stores raw bus traffic only. DAQ packets on CAN are
//! raw frames, but their layout is negotiated per session and cannot be
//! derived from the frames. The live owner therefore captures the exact
//! acknowledged layout, signal bindings and firmware identity when its
//! acquisition starts, and the recorder stores that context next to the run.
//! Each context applies to frames of its route from the original capture
//! sequence of the slave's START response onwards, until a later context of
//! the same route takes over. Recordings keep original sequences (PCAPNG
//! comments, MDF4 provenance companion), so no time mapping is involved.
//!
//! The decoder repeats the live decoding rule exactly: absolute ODT PIDs
//! over all lists of the acquisition (one list per event channel), the
//! optional ECU timestamp on the first ODT of a list, and fields in
//! acknowledged entry order. Unexpected or truncated packets are counted and skipped,
//! never decoded with a guessed layout.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use serde::{Deserialize, Serialize};

use crate::{
    can::{CanFrame, CanId},
    dbc::import::DbcValueEntry,
    event::{ChannelId, EventDirection, Observed},
    measurement::{
        xcp::{daq_observation, XcpAcquisition, XcpBatch, XcpSignalBinding, XcpSignalDescriptor},
        MeasurementObservation, MeasurementReading, XcpDaqOrigin,
    },
    xcp::{
        daq::{self, EcuTimestamp, ResolutionInfo},
        metadata::{Conversion, Points},
        scalar::{Codec, ScalarType, Width},
        ByteOrder,
    },
    SourceId,
};
use canexus_firmware_debug::types::BitSlice;

/// Version of the serialized context.
pub const CONTEXT_VERSION: u32 = 2;
/// Companion file name inside a recording run directory.
pub const CONTEXT_FILE: &str = "xcp-daq-contexts.jsonl";
/// Most contexts kept for one recording.
pub const MAX_CONTEXTS: usize = 256;
/// Most entries over all ODTs of one context.
pub const MAX_ENTRIES: usize = 4096;
/// Largest accepted companion file.
pub const MAX_CONTEXT_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Most decoded samples held per context before they are counted as dropped.
pub const MAX_PENDING_SAMPLES: usize = 4096;
/// Room for the texts of one context, so that [`MAX_CONTEXTS`] fit the file.
const MAX_LABEL_BYTES: usize = 16 * 1024;
const MAX_ODTS: usize = 0xfc;
/// Most DAQ lists of one acquisition.
pub const MAX_LISTS: usize = 8;
const MAX_IDENTITY_HEX: usize = 128;

/// Byte order of a recorded field or timestamp.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextByteOrder {
    /// Least significant byte first.
    Little,
    /// Most significant byte first.
    Big,
}

impl From<ByteOrder> for ContextByteOrder {
    fn from(order: ByteOrder) -> Self {
        match order {
            ByteOrder::LittleEndian => Self::Little,
            ByteOrder::BigEndian => Self::Big,
        }
    }
}

impl From<ContextByteOrder> for ByteOrder {
    fn from(order: ContextByteOrder) -> Self {
        match order {
            ContextByteOrder::Little => Self::LittleEndian,
            ContextByteOrder::Big => Self::BigEndian,
        }
    }
}

/// Target scalar type of a recorded field.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextScalar {
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    F32,
    F64,
    Bool,
}

impl From<ScalarType> for ContextScalar {
    fn from(kind: ScalarType) -> Self {
        match kind {
            ScalarType::Unsigned(Width::One) => Self::U8,
            ScalarType::Unsigned(Width::Two) => Self::U16,
            ScalarType::Unsigned(Width::Four) => Self::U32,
            ScalarType::Unsigned(Width::Eight) => Self::U64,
            ScalarType::Signed(Width::One) => Self::I8,
            ScalarType::Signed(Width::Two) => Self::I16,
            ScalarType::Signed(Width::Four) => Self::I32,
            ScalarType::Signed(Width::Eight) => Self::I64,
            ScalarType::Float32 => Self::F32,
            ScalarType::Float64 => Self::F64,
            ScalarType::Bool => Self::Bool,
        }
    }
}

impl From<ContextScalar> for ScalarType {
    fn from(kind: ContextScalar) -> Self {
        match kind {
            ContextScalar::U8 => Self::Unsigned(Width::One),
            ContextScalar::U16 => Self::Unsigned(Width::Two),
            ContextScalar::U32 => Self::Unsigned(Width::Four),
            ContextScalar::U64 => Self::Unsigned(Width::Eight),
            ContextScalar::I8 => Self::Signed(Width::One),
            ContextScalar::I16 => Self::Signed(Width::Two),
            ContextScalar::I32 => Self::Signed(Width::Four),
            ContextScalar::I64 => Self::Signed(Width::Eight),
            ContextScalar::F32 => Self::Float32,
            ContextScalar::F64 => Self::Float64,
            ContextScalar::Bool => Self::Bool,
        }
    }
}

/// Physical conversion of a recorded field.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContextConversion {
    /// Physical equals raw.
    Identity,
    /// Physical = raw * scale + offset.
    Linear { scale: f64, offset: f64 },
    /// Physical = scale / raw + offset.
    Reciprocal { scale: f64, offset: f64 },
    /// Between the points of this one of [`XcpDaqDecodeContext::tables`].
    Table { table: usize },
}

impl ContextConversion {
    /// Adds a table to `tables` unless it is there; elements of an array
    /// share one.
    fn of(conversion: &Conversion, tables: &mut Vec<Points>) -> Self {
        match conversion {
            Conversion::Identity {} => Self::Identity,
            &Conversion::Linear { scale, offset } => Self::Linear { scale, offset },
            &Conversion::Reciprocal { scale, offset } => Self::Reciprocal { scale, offset },
            Conversion::Table { points } => Self::Table {
                table: tables
                    .iter()
                    .position(|table| table == points)
                    .unwrap_or_else(|| {
                        tables.push(points.clone());
                        tables.len() - 1
                    }),
            },
        }
    }

    fn conversion(self, tables: &[Points]) -> Option<Conversion> {
        Some(match self {
            Self::Identity => Conversion::Identity {},
            Self::Linear { scale, offset } => Conversion::Linear { scale, offset },
            Self::Reciprocal { scale, offset } => Conversion::Reciprocal { scale, offset },
            Self::Table { table } => Conversion::Table {
                points: tables.get(table)?.clone(),
            },
        })
    }
}

/// One acknowledged ODT entry in exact ECU order.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextEntry {
    /// One-based index into [`XcpDaqDecodeContext::signals`].
    pub signal: u64,
    /// Target scalar type.
    pub scalar: ContextScalar,
    /// Target byte order.
    pub byte_order: ContextByteOrder,
    /// Physical conversion.
    pub conversion: ContextConversion,
    /// Bitfield inside the scalar: lowest bit of the loaded integer, width.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits: Option<(u8, u8)>,
    /// The pointer that leads to this signal changed, so the ECU still sends
    /// the value of an object the signal no longer refers to.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
}

impl ContextEntry {
    fn entry(self, tables: &[Points]) -> Result<daq::Entry, ContextError> {
        let mut codec = Codec::new(self.scalar.into(), self.byte_order.into());
        if let Some((shift, width)) = self.bits {
            codec = BitSlice::new(shift, width)
                .and_then(|bits| codec.with_bits(bits).ok())
                .ok_or(ContextError::Layout)?;
        }
        Ok(daq::Entry {
            signal: self.signal,
            codec,
            conversion: self
                .conversion
                .conversion(tables)
                .ok_or(ContextError::Layout)?,
        })
    }
}

/// Negotiated ECU timestamp on the first ODT of each cycle.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextTimestamp {
    /// Byte order of the ECU connection.
    pub byte_order: ContextByteOrder,
    /// GET_DAQ_RESOLUTION_INFO timestamp mode (size and unit).
    pub timestamp_mode: u8,
    /// GET_DAQ_RESOLUTION_INFO ticks per unit.
    pub timestamp_ticks: u16,
}

impl ContextTimestamp {
    fn width(self) -> usize {
        usize::from(self.timestamp_mode & 7)
    }

    fn resolution(self) -> ResolutionInfo {
        ResolutionInfo {
            daq_granularity: 0,
            max_entry_size: 0,
            stim_granularity: 0,
            max_stim_entry_size: 0,
            timestamp_mode: self.timestamp_mode,
            timestamp_ticks: self.timestamp_ticks,
        }
    }
}

/// Exact logical object and unit of one recorded signal.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextSignal {
    /// Portable logical binding; resolving it grants no ECU access.
    pub binding: XcpSignalBinding,
    /// Physical unit from the provider metadata.
    pub unit: String,
    /// Texts of stored values, strictly ascending by value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<ContextLabel>,
}

/// Text of one stored value.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextLabel {
    pub value: i64,
    pub text: String,
}

/// The texts of `descriptor` if they fit into `left` bytes, else none: values
/// without names are better than a companion file that is too large.
fn context_labels(descriptor: &XcpSignalDescriptor, left: &mut usize) -> Vec<ContextLabel> {
    /// About what a text needs besides itself.
    const OVERHEAD: usize = 32;
    let labels = &descriptor.labels;
    let bytes = labels
        .iter()
        .map(|entry| entry.label.len() + OVERHEAD)
        .sum();
    let Some(rest) = left.checked_sub(bytes) else {
        return Vec::new();
    };
    *left = rest;
    labels
        .iter()
        .map(|entry| ContextLabel {
            value: entry.raw,
            text: entry.label.clone(),
        })
        .collect()
}

/// Everything needed to decode one dynamic DAQ acquisition from raw frames.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct XcpDaqDecodeContext {
    /// Serialized format version ([`CONTEXT_VERSION`]).
    pub version: u32,
    /// Capture source of the route.
    pub source: u64,
    /// Logical CAN channel of the route.
    pub channel: u32,
    /// Master (request) identifier.
    pub master: u32,
    /// Slave (response and DTO) identifier.
    pub slave: u32,
    /// Whether both identifiers are 29-bit.
    pub extended: bool,
    /// Original capture sequence of the slave START response, or of the frame
    /// that showed that a signal has [`ContextEntry::moved`].
    pub from_sequence: u64,
    /// Negotiated ECU timestamp format, present when any list carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<ContextTimestamp>,
    /// Started lists in START order, with disjoint PID ranges.
    pub lists: Vec<ContextList>,
    /// Signals referenced by one-based entry index.
    pub signals: Vec<ContextSignal>,
    /// Conversion tables of the entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tables: Vec<Points>,
    /// Verified firmware build identity as lowercase hex, if checked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_identity: Option<String>,
}

/// One started DAQ list of a context.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextList {
    /// DAQ list number.
    pub list: u16,
    /// ECU event channel.
    pub event: u16,
    /// First absolute ODT PID acknowledged by START.
    pub first_pid: u8,
    /// Whether the first ODT carries the ECU timestamp.
    pub timestamped: bool,
    /// Acknowledged entries per ODT in PID order.
    pub odts: Vec<Vec<ContextEntry>>,
}

/// Why a context cannot be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextError {
    /// Unknown serialized version.
    Version,
    /// Route identifiers are malformed or identical.
    Route,
    /// Empty or oversized layout, or an entry references a missing signal.
    Layout,
    /// A signal binding does not resolve to its declared route.
    Signal,
    /// Invalid timestamp configuration.
    Timestamp,
    /// Invalid build identity text.
    Identity,
}

/// Live acquisition facts from which a context is captured.
pub struct LiveDaq<'a> {
    pub source: SourceId,
    pub channel: ChannelId,
    pub master: CanId,
    pub slave: CanId,
    pub from_sequence: u64,
    pub lists: &'a [LiveList<'a>],
    pub byte_order: ByteOrder,
    pub resolution: Option<ResolutionInfo>,
    pub descriptors: &'a [XcpSignalDescriptor],
    /// Signals whose pointer changed since the lists were configured.
    pub moved: &'a [u64],
    pub build_identity: Option<&'a [u8]>,
}

/// One started list of a live acquisition.
pub struct LiveList<'a> {
    pub spec: daq::ListSpec,
    pub first_pid: u8,
    pub entries: &'a [Vec<daq::Entry>],
}

fn context_odts(
    entries: &[Vec<daq::Entry>],
    moved: &[u64],
    tables: &mut Vec<Points>,
) -> Vec<Vec<ContextEntry>> {
    entries
        .iter()
        .map(|odt| {
            odt.iter()
                .map(|entry| ContextEntry {
                    signal: entry.signal,
                    scalar: entry.codec.kind().into(),
                    byte_order: entry.codec.order().into(),
                    conversion: ContextConversion::of(&entry.conversion, tables),
                    bits: entry.codec.bits().map(|bits| (bits.shift(), bits.width())),
                    moved: moved.contains(&entry.signal),
                })
                .collect()
        })
        .collect()
}

impl XcpDaqDecodeContext {
    /// Captures the exact acknowledged layout of a running acquisition.
    pub fn capture(live: &LiveDaq<'_>) -> Result<Self, ContextError> {
        let mut labels_left = MAX_LABEL_BYTES;
        let mut tables = Vec::new();
        let context = Self {
            version: CONTEXT_VERSION,
            source: live.source.get(),
            channel: live.channel.get(),
            master: live.master.raw(),
            slave: live.slave.raw(),
            extended: live.master.is_extended(),
            from_sequence: live.from_sequence,
            timestamp: if live.lists.iter().any(|list| list.spec.timestamp) {
                let resolution = live.resolution.ok_or(ContextError::Timestamp)?;
                Some(ContextTimestamp {
                    byte_order: live.byte_order.into(),
                    timestamp_mode: resolution.timestamp_mode,
                    timestamp_ticks: resolution.timestamp_ticks,
                })
            } else {
                None
            },
            lists: live
                .lists
                .iter()
                .map(|list| ContextList {
                    list: list.spec.list,
                    event: list.spec.event,
                    first_pid: list.first_pid,
                    timestamped: list.spec.timestamp,
                    odts: context_odts(list.entries, live.moved, &mut tables),
                })
                .collect(),
            signals: live
                .descriptors
                .iter()
                .map(|descriptor| ContextSignal {
                    binding: descriptor.key.binding(),
                    unit: descriptor.unit.clone(),
                    labels: context_labels(descriptor, &mut labels_left),
                })
                .collect(),
            tables,
            build_identity: live
                .build_identity
                .map(|bytes| bytes.iter().map(|byte| format!("{byte:02x}")).collect()),
        };
        context.prepare().map(|_| context)
    }

    fn route(&self) -> Result<(CanId, CanId), ContextError> {
        let id = |raw: u32| {
            if self.extended {
                CanId::extended(raw)
            } else {
                CanId::standard(u16::try_from(raw).ok()?)
            }
        };
        let master = id(self.master).ok_or(ContextError::Route)?;
        let slave = id(self.slave).ok_or(ContextError::Route)?;
        if master == slave {
            return Err(ContextError::Route);
        }
        Ok((master, slave))
    }

    fn prepare(&self) -> Result<Prepared, ContextError> {
        if self.version != CONTEXT_VERSION {
            return Err(ContextError::Version);
        }
        let (master, slave) = self.route()?;
        let entries: usize = self
            .lists
            .iter()
            .flat_map(|list| &list.odts)
            .map(Vec::len)
            .sum();
        let overlapping = self.lists.iter().enumerate().any(|(i, list)| {
            let end = usize::from(list.first_pid) + list.odts.len();
            self.lists[..i].iter().any(|other| {
                other.list == list.list
                    || (usize::from(list.first_pid)
                        < usize::from(other.first_pid) + other.odts.len()
                        && usize::from(other.first_pid) < end)
            })
        });
        if self.lists.is_empty()
            || self.lists.len() > MAX_LISTS
            || overlapping
            || self.lists.iter().any(|list| {
                list.odts.is_empty()
                    || list.odts.iter().any(Vec::is_empty)
                    || usize::from(list.first_pid) + list.odts.len() > MAX_ODTS
            })
            || entries > MAX_ENTRIES
            || self.signals.is_empty()
            || self.signals.len() > MAX_ENTRIES
            || self.tables.len() > MAX_ENTRIES
            || self
                .lists
                .iter()
                .flat_map(|list| list.odts.iter().flatten())
                .any(|entry| {
                    entry.signal == 0
                        || usize::try_from(entry.signal).map_or(true, |s| s > self.signals.len())
                })
        {
            return Err(ContextError::Layout);
        }
        if self.lists.iter().any(|list| list.timestamped) != self.timestamp.is_some() {
            return Err(ContextError::Timestamp);
        }
        let mut descriptors = Vec::with_capacity(self.signals.len());
        for signal in &self.signals {
            let key = signal.binding.resolve().ok_or(ContextError::Signal)?;
            if key.channel().get() != self.channel
                || key.request_id() != master
                || key.response_id() != slave
            {
                return Err(ContextError::Signal);
            }
            if !signal.labels.is_sorted_by(|a, b| a.value < b.value) {
                return Err(ContextError::Signal);
            }
            descriptors.push(XcpSignalDescriptor {
                key,
                unit: signal.unit.clone(),
                labels: signal
                    .labels
                    .iter()
                    .map(|label| DbcValueEntry {
                        raw: label.value,
                        label: label.text.clone(),
                    })
                    .collect(),
            });
        }
        if let Some(timestamp) = self.timestamp {
            if !matches!(timestamp.width(), 1 | 2 | 4)
                || timestamp.timestamp_ticks == 0
                || timestamp.timestamp_mode >> 4 > 12
            {
                return Err(ContextError::Timestamp);
            }
        }
        if let Some(identity) = &self.build_identity {
            if identity.is_empty()
                || identity.len() > MAX_IDENTITY_HEX
                || identity.len() % 2 != 0
                || !identity
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Err(ContextError::Identity);
            }
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Ok(Prepared {
            source: SourceId::new(self.source),
            channel: ChannelId::new(self.channel),
            slave,
            from_sequence: self.from_sequence,
            timestamp: self.timestamp,
            lists: self
                .lists
                .iter()
                .map(|list| {
                    Ok(PreparedList {
                        list: list.list,
                        event: list.event,
                        first_pid: list.first_pid,
                        timestamped: list.timestamped,
                        odts: list
                            .odts
                            .iter()
                            .map(|odt| {
                                odt.iter()
                                    .map(|entry| Ok((entry.entry(&self.tables)?, entry.moved)))
                                    .collect()
                            })
                            .collect::<Result<_, _>>()?,
                    })
                })
                .collect::<Result<_, _>>()?,
            acquisition: Arc::new(XcpAcquisition::new(
                NEXT.fetch_add(1, Ordering::Relaxed),
                descriptors.into(),
            )),
            pending: Vec::new(),
            timeline: Vec::new(),
            dropped: 0,
            published: false,
        })
    }
}

struct Prepared {
    source: SourceId,
    channel: ChannelId,
    slave: CanId,
    from_sequence: u64,
    timestamp: Option<ContextTimestamp>,
    lists: Vec<PreparedList>,
    acquisition: Arc<XcpAcquisition>,
    pending: Vec<(usize, MeasurementObservation)>,
    timeline: Vec<u64>,
    dropped: u64,
    published: bool,
}

struct PreparedList {
    list: u16,
    event: u16,
    first_pid: u8,
    timestamped: bool,
    odts: Vec<Vec<(daq::Entry, bool)>>,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        self.acquisition.retire();
    }
}

impl Prepared {
    fn matches(&self, frame: &Observed<CanFrame>) -> bool {
        frame.id.source == self.source
            && frame.channel == self.channel
            && frame.value.id() == self.slave
            && frame.id.sequence >= self.from_sequence
    }

    /// Mirrors the live dynamic decoder. Returns false for a rejected packet.
    fn decode(&mut self, frame: &Observed<CanFrame>, timeline_ns: u64) -> bool {
        let bytes = frame.value.data();
        let Some((list, odt)) = self.lists.iter().find_map(|list| {
            let odt = usize::from(bytes[0].checked_sub(list.first_pid)?);
            (odt < list.odts.len()).then_some((list, odt))
        }) else {
            return false;
        };
        let group = &list.odts[odt];
        let first = odt == 0;
        let ecu_timestamp = match self.timestamp {
            Some(timestamp) if first && list.timestamped => {
                let width = timestamp.width();
                let Some(raw) = bytes.get(1..1 + width) else {
                    return false;
                };
                let Some(decoded) =
                    EcuTimestamp::decode(raw, timestamp.byte_order.into(), timestamp.resolution())
                else {
                    return false;
                };
                Some(decoded)
            }
            _ => None,
        };
        let mut offset = 1 + ecu_timestamp.map_or(0, |time| usize::from(time.width));
        let mut decoded = Vec::with_capacity(group.len());
        for (entry, moved) in group {
            let end = offset + entry.codec.kind().bytes();
            let Some(field) = bytes.get(offset..end) else {
                return false;
            };
            let index = (entry.signal - 1) as usize;
            let Some(mut observation) = daq_observation(
                frame,
                XcpDaqOrigin {
                    list: list.list,
                    odt,
                    event: list.event,
                    signal: entry.signal,
                    ecu_timestamp,
                },
                entry.decode_sample(field),
            ) else {
                return false;
            };
            if *moved {
                observation.reading = MeasurementReading::Invalid;
            }
            decoded.push((index, observation));
            offset = end;
        }
        for sample in decoded {
            if self.pending.len() == MAX_PENDING_SAMPLES {
                self.dropped = self.dropped.saturating_add(1);
            } else {
                self.pending.push(sample);
                self.timeline.push(timeline_ns);
            }
        }
        true
    }

    fn take(&mut self, announce: bool) -> Option<(XcpBatch, Vec<u64>)> {
        if !(announce && !self.published) && self.pending.is_empty() && self.dropped == 0 {
            return None;
        }
        self.acquisition.activate();
        self.published = true;
        Some((
            XcpBatch {
                acquisition: Arc::clone(&self.acquisition),
                samples: std::mem::take(&mut self.pending),
                dropped: std::mem::take(&mut self.dropped),
            },
            std::mem::take(&mut self.timeline),
        ))
    }
}

/// Replay counters. Rejected packets are never decoded with a guessed layout.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReplayCounters {
    /// DTO packets decoded into samples.
    pub decoded_packets: u64,
    /// DTO packets on a context route that did not match its layout.
    pub rejected_packets: u64,
}

/// Reproduces dynamic DAQ measurement samples from recorded raw frames.
pub struct XcpReplayDecoder {
    contexts: Vec<Prepared>,
    counters: ReplayCounters,
}

impl XcpReplayDecoder {
    /// Validates every context. Contexts are applied in `from_sequence` order.
    pub fn new(mut contexts: Vec<XcpDaqDecodeContext>) -> Result<Self, ContextError> {
        if contexts.len() > MAX_CONTEXTS {
            return Err(ContextError::Layout);
        }
        contexts.sort_by_key(|context| context.from_sequence);
        Ok(Self {
            contexts: contexts
                .iter()
                .map(XcpDaqDecodeContext::prepare)
                .collect::<Result<_, _>>()?,
            counters: ReplayCounters::default(),
        })
    }

    /// Whether any context was loaded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.contexts.is_empty()
    }

    /// Offers one replayed frame with its recording-relative timeline time.
    /// Non-DTO frames, transmit echoes and frames before any context of
    /// their route are ignored.
    pub fn offer(&mut self, frame: &Observed<CanFrame>, timeline_ns: u64) {
        let bytes = frame.value.data();
        if frame.direction != EventDirection::Rx || bytes.is_empty() || bytes[0] > 0xfb {
            return;
        }
        let Some(context) = self
            .contexts
            .iter_mut()
            .rev()
            .find(|context| context.matches(frame))
        else {
            return;
        };
        if context.decode(frame, timeline_ns) {
            self.counters.decoded_packets += 1;
        } else {
            self.counters.rejected_packets += 1;
        }
    }

    /// Drains decoded samples, one batch per context with news, each with
    /// the timeline time of every sample. The first call also announces the
    /// earliest context's catalog so its objects can be bound before
    /// playback. The measurement store keeps one XCP acquisition at a time,
    /// as in a live session; a later context replaces it when its samples
    /// arrive.
    pub fn take_batches(&mut self) -> Vec<(XcpBatch, Vec<u64>)> {
        let announce = !self.contexts.iter().any(|context| context.published);
        self.contexts
            .iter_mut()
            .enumerate()
            .filter_map(|(index, context)| context.take(announce && index == 0))
            .collect()
    }

    /// Discards pending samples, for example after a seek.
    pub fn clear(&mut self) {
        for context in &mut self.contexts {
            context.pending.clear();
            context.timeline.clear();
            context.dropped = 0;
        }
    }

    /// Decoded and rejected packet counters.
    #[must_use]
    pub fn counters(&self) -> ReplayCounters {
        self.counters
    }
}

/// Appends one context to the companion file of a recording run directory
/// and syncs it. Refuses to grow beyond what [`load_contexts`] takes.
pub fn append_context(run_dir: &Path, context: &XcpDaqDecodeContext) -> io::Result<()> {
    let path = run_dir.join(CONTEXT_FILE);
    let (existing, size) = match fs::read(&path) {
        Ok(bytes) => (
            bytes.iter().filter(|&&byte| byte == b'\n').count(),
            bytes.len(),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (0, 0),
        Err(error) => return Err(error),
    };
    if existing >= MAX_CONTEXTS {
        return Err(io::Error::other(
            "too many XCP DAQ contexts in one recording",
        ));
    }
    let mut line = serde_json::to_vec(context).map_err(io::Error::other)?;
    line.push(b'\n');
    if (size + line.len()) as u64 > MAX_CONTEXT_FILE_BYTES {
        // Otherwise the earlier ones could not be read any more either.
        return Err(io::Error::other(
            "the XCP DAQ contexts of one recording are too large",
        ));
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(&line)?;
    file.sync_data()
}

/// Loads the contexts of a recording run directory. A missing companion is
/// an empty list; a malformed or oversized one is an error, never ignored.
pub fn load_contexts(run_dir: &Path) -> io::Result<Vec<XcpDaqDecodeContext>> {
    let path = run_dir.join(CONTEXT_FILE);
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if metadata.len() > MAX_CONTEXT_FILE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "XCP DAQ context companion is too large",
        ));
    }
    let text = fs::read_to_string(path)?;
    let mut contexts = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        if contexts.len() == MAX_CONTEXTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many XCP DAQ contexts",
            ));
        }
        let context: XcpDaqDecodeContext = serde_json::from_str(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        context
            .prepare()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid XCP DAQ context"))?;
        contexts.push(context);
    }
    Ok(contexts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        can::CanFrameFlags,
        event::RawEventId,
        measurement::MeasurementScalar,
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
    };

    fn binding(root: &str) -> XcpSignalBinding {
        serde_json::from_value(serde_json::json!({
            "artifact": "firmware", "ecu": "ecu1", "channel": 1,
            "master": 0x600, "slave": 0x601, "extended": false,
            "root": root, "unit": "main.c", "scope": []
        }))
        .unwrap()
    }

    fn context(from_sequence: u64, timestamp: bool) -> XcpDaqDecodeContext {
        XcpDaqDecodeContext {
            version: CONTEXT_VERSION,
            source: 1,
            channel: 1,
            master: 0x600,
            slave: 0x601,
            extended: false,
            from_sequence,
            timestamp: timestamp.then_some(ContextTimestamp {
                byte_order: ContextByteOrder::Little,
                timestamp_mode: 0x62, // 2 bytes, unit code 6
                timestamp_ticks: 1,
            }),
            lists: vec![ContextList {
                list: 0,
                event: 2,
                first_pid: 4,
                timestamped: timestamp,
                odts: vec![
                    vec![ContextEntry {
                        signal: 1,
                        scalar: ContextScalar::U16,
                        byte_order: ContextByteOrder::Little,
                        conversion: ContextConversion::Linear {
                            scale: 0.5,
                            offset: 10.0,
                        },
                        bits: None,
                        moved: false,
                    }],
                    vec![ContextEntry {
                        signal: 2,
                        scalar: ContextScalar::I8,
                        byte_order: ContextByteOrder::Little,
                        conversion: ContextConversion::Identity,
                        bits: None,
                        moved: false,
                    }],
                ],
            }],
            signals: vec![
                ContextSignal {
                    binding: binding("speed"),
                    unit: "rpm".into(),
                    labels: Vec::new(),
                },
                ContextSignal {
                    binding: binding("temp"),
                    unit: "degC".into(),
                    labels: [(-1, "Sensor fault"), (0, "Cold")]
                        .map(|(value, text)| ContextLabel {
                            value,
                            text: text.into(),
                        })
                        .into(),
                },
            ],
            tables: Vec::new(),
            build_identity: Some("0a1b".into()),
        }
    }

    fn frame(sequence: u64, id: u16, data: &[u8], direction: EventDirection) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(1),
            timestamp: EventTimestamp::new(
                sequence * 1000,
                ClockDomainId::new(3),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                u8::try_from(data.len()).unwrap(),
                data,
            )
            .unwrap(),
        }
    }

    fn physical(batch: &XcpBatch, index: usize) -> MeasurementReading {
        batch.samples[index].1.reading
    }

    #[test]
    fn replay_reproduces_samples_with_original_clock_and_provenance() {
        let mut decoder = XcpReplayDecoder::new(vec![context(10, true)]).unwrap();
        let first = decoder.take_batches();
        assert_eq!(first.len(), 1);
        assert!(first[0].0.samples.is_empty());
        assert_eq!(first[0].0.acquisition.descriptors().len(), 2);
        // Before the START response sequence: ignored.
        decoder.offer(
            &frame(9, 0x601, &[4, 0x10, 0, 20, 0], EventDirection::Rx),
            0,
        );
        // START response, transmit echo, foreign route: ignored.
        decoder.offer(&frame(10, 0x601, &[0xff, 4], EventDirection::Rx), 0);
        decoder.offer(&frame(11, 0x601, &[4, 0, 0, 20, 0], EventDirection::Tx), 0);
        decoder.offer(&frame(12, 0x602, &[4, 0, 0, 20, 0], EventDirection::Rx), 0);
        // First ODT: PID 4, 2-byte timestamp 0x0010, u16 raw 20.
        decoder.offer(
            &frame(13, 0x601, &[4, 0x10, 0, 20, 0], EventDirection::Rx),
            130,
        );
        // Second ODT: PID 5, i8 raw -3.
        decoder.offer(&frame(14, 0x601, &[5, 0xfd], EventDirection::Rx), 140);
        let batches = decoder.take_batches();
        assert_eq!(batches.len(), 1);
        let (batch, timeline) = &batches[0];
        assert_eq!(timeline, &[130, 140]);
        assert_eq!(batch.samples.len(), 2);
        assert_eq!(batch.samples[0].0, 0);
        assert_eq!(
            physical(batch, 0),
            MeasurementReading::Valid {
                raw: Some(MeasurementScalar::Unsigned(20)),
                physical: MeasurementScalar::Float(20.0),
            }
        );
        assert_eq!(batch.samples[1].0, 1);
        assert_eq!(
            physical(batch, 1).raw(),
            Some(MeasurementScalar::Signed(-3))
        );
        let observation = batch.samples[0].1;
        assert_eq!(observation.timestamp.ticks, 13_000);
        assert_eq!(observation.timestamp.origin, TimestampOrigin::Hardware);
        let crate::measurement::SampleProvenance::XcpDaq {
            event_id, origin, ..
        } = observation.provenance
        else {
            panic!("DAQ provenance");
        };
        assert_eq!(event_id.sequence, 13);
        assert_eq!(origin.ecu_timestamp.map(|t| t.counter), Some(0x10));
        assert_eq!(
            decoder.counters(),
            ReplayCounters {
                decoded_packets: 2,
                rejected_packets: 0,
            }
        );
    }

    #[test]
    fn a_bitfield_is_replayed_from_its_bits() {
        let mut c = context(0, false);
        c.lists[0].odts[1][0].bits = Some((3, 4));
        let stored: XcpDaqDecodeContext =
            serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(stored, c);
        let mut decoder = XcpReplayDecoder::new(vec![stored]).unwrap();
        decoder.take_batches();
        // The bits around the field are set and do not count.
        decoder.offer(&frame(1, 0x601, &[5, 0b1101_0111], EventDirection::Rx), 1);
        let batches = decoder.take_batches();
        assert_eq!(
            physical(&batches[0].0, 0).raw(),
            Some(MeasurementScalar::Signed(-6))
        );
        // A field outside its integer is no layout.
        c.lists[0].odts[1][0].bits = Some((6, 3));
        assert_eq!(
            XcpReplayDecoder::new(vec![c]).err(),
            Some(ContextError::Layout)
        );
    }

    #[test]
    fn lists_on_separate_events_decode_by_pid_range() {
        let mut c = context(0, true);
        c.lists.push(ContextList {
            list: 1,
            event: 7,
            first_pid: 6,
            timestamped: false,
            odts: vec![vec![ContextEntry {
                signal: 2,
                scalar: ContextScalar::I8,
                byte_order: ContextByteOrder::Little,
                conversion: ContextConversion::Identity,
                bits: None,
                moved: false,
            }]],
        });
        c.lists[0].odts.pop();
        let mut decoder = XcpReplayDecoder::new(vec![c]).unwrap();
        decoder.take_batches();
        decoder.offer(
            &frame(1, 0x601, &[4, 0x10, 0, 40, 0], EventDirection::Rx),
            0,
        );
        // List 1 has no timestamp: its first ODT starts with the field.
        decoder.offer(&frame(2, 0x601, &[6, 0xfe], EventDirection::Rx), 0);
        decoder.offer(&frame(3, 0x601, &[5, 1], EventDirection::Rx), 0); // no list
        let batches = decoder.take_batches();
        let origins: Vec<_> = batches
            .iter()
            .flat_map(|(batch, _)| batch.samples.iter())
            .map(|(index, observation)| match observation.provenance {
                crate::measurement::SampleProvenance::XcpDaq { origin, .. } => (
                    *index,
                    origin.list,
                    origin.event,
                    origin.ecu_timestamp.is_some(),
                ),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(origins, [(0, 0, 2, true), (1, 1, 7, false)]);
        assert_eq!(decoder.counters().rejected_packets, 1);
    }

    #[test]
    fn unexpected_and_truncated_packets_are_counted_not_guessed() {
        let mut decoder = XcpReplayDecoder::new(vec![context(0, false)]).unwrap();
        decoder.take_batches();
        decoder.offer(&frame(1, 0x601, &[3, 1, 2], EventDirection::Rx), 0); // PID below first
        decoder.offer(&frame(2, 0x601, &[6, 1, 2], EventDirection::Rx), 0); // PID beyond layout
        decoder.offer(&frame(3, 0x601, &[4, 1], EventDirection::Rx), 0); // truncated u16
        assert!(decoder.take_batches().is_empty());
        assert_eq!(decoder.counters().rejected_packets, 3);
    }

    #[test]
    fn later_context_takes_over_its_route_from_its_sequence() {
        let mut second = context(100, false);
        second.lists[0].odts[0][0].conversion = ContextConversion::Identity;
        let mut decoder = XcpReplayDecoder::new(vec![second, context(0, false)]).unwrap();
        // Only the earliest catalog is announced before playback.
        let catalogs = decoder.take_batches();
        assert_eq!(catalogs.len(), 1);
        decoder.offer(&frame(50, 0x601, &[4, 40, 0], EventDirection::Rx), 0);
        decoder.offer(&frame(150, 0x601, &[4, 40, 0], EventDirection::Rx), 0);
        let batches = decoder.take_batches();
        let values: Vec<_> = batches
            .iter()
            .flat_map(|(batch, _)| batch.samples.iter())
            .map(|(_, observation)| match observation.reading {
                MeasurementReading::Valid { physical, .. } => physical.as_f64(),
                other => panic!("{other:?}"),
            })
            .collect();
        // Contexts are ordered by sequence: the linear layout, then identity.
        assert_eq!(values, [30.0, 40.0]);
    }

    #[test]
    fn a_reciprocal_is_recorded() {
        let mut recorded = context(0, false);
        recorded.lists[0].odts[0][0].conversion = ContextConversion::Reciprocal {
            scale: 1200.0,
            offset: 1.0,
        };
        let line = serde_json::to_string(&recorded).unwrap();
        let mut decoder =
            XcpReplayDecoder::new(vec![serde_json::from_str(&line).unwrap()]).unwrap();
        decoder.take_batches();
        for raw in [40, 0, 40] {
            decoder.offer(&frame(50, 0x601, &[4, raw, 0], EventDirection::Rx), 0);
        }
        let batches = decoder.take_batches();
        let values: Vec<_> = batches
            .iter()
            .flat_map(|(batch, _)| batch.samples.iter())
            .map(|(_, observation)| observation.reading.physical().map(|value| value.as_f64()))
            .collect();
        // 0 has no value; the next one has.
        assert_eq!(values, [Some(31.0), None, Some(31.0)]);
    }

    #[test]
    fn a_companion_stays_small_enough_to_be_read() {
        let dir = std::env::temp_dir().join(format!("canexus-contexts-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        append_context(&dir, &context(0, false)).unwrap();
        let path = dir.join(CONTEXT_FILE);
        // Empty lines are no contexts.
        let mut text = fs::read(&path).unwrap();
        text.resize(MAX_CONTEXT_FILE_BYTES as usize - 100, b' ');
        text.push(b'\n');
        fs::write(&path, &text).unwrap();
        assert!(append_context(&dir, &context(1, false)).is_err());
        assert_eq!(load_contexts(&dir).unwrap().len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_table_is_recorded_once() {
        let points = |end| Points::try_from(vec![[10.0, 0.0], [50.0, end]]).unwrap();
        let mut tables = Vec::new();
        let mut add = |points| {
            let conversion = Conversion::Table { points };
            let context = ContextConversion::of(&conversion, &mut tables);
            assert_eq!(context.conversion(&tables), Some(conversion));
            context
        };
        let table = add(points(80.0));
        assert_eq!(table, ContextConversion::Table { table: 0 });
        assert_eq!(add(points(90.0)), ContextConversion::Table { table: 1 });
        assert_eq!(add(points(80.0)), table);
        let mut recorded = context(0, false);
        recorded.lists[0].odts[0][0].conversion = table;
        assert_eq!(
            XcpReplayDecoder::new(vec![recorded.clone()]).err(),
            Some(ContextError::Layout),
            "the table is missing"
        );
        recorded.tables = tables;
        let line = serde_json::to_string(&recorded).unwrap();
        let mut decoder =
            XcpReplayDecoder::new(vec![serde_json::from_str(&line).unwrap()]).unwrap();
        decoder.take_batches();
        for raw in [20, 51, 50] {
            decoder.offer(&frame(50, 0x601, &[4, raw, 0], EventDirection::Rx), 0);
        }
        let batches = decoder.take_batches();
        let values: Vec<_> = batches
            .iter()
            .flat_map(|(batch, _)| batch.samples.iter())
            .map(|(_, observation)| observation.reading.physical().map(|value| value.as_f64()))
            .collect();
        // Outside the table is no value.
        assert_eq!(values, [Some(20.0), None, Some(80.0)]);
    }

    #[test]
    fn texts_of_values_are_recorded_if_they_fit() {
        let mut context = context(0, false);
        let descriptor = |context: &XcpDaqDecodeContext| {
            context.prepare().unwrap().acquisition.descriptors()[1].clone()
        };
        let known = descriptor(&context);
        assert_eq!(known.labels[0].raw, -1);
        assert_eq!(known.labels[1].label, "Cold");
        let mut left = MAX_LABEL_BYTES;
        assert_eq!(context_labels(&known, &mut left), context.signals[1].labels);
        assert!(left < MAX_LABEL_BYTES);
        let mut left = 10;
        assert!(context_labels(&known, &mut left).is_empty());
        assert_eq!(left, 10);
        // A recording without texts stays readable, a mixed up one is not used.
        context.signals[1].labels.clear();
        assert!(!serde_json::to_string(&context).unwrap().contains("labels"));
        assert!(descriptor(&context).labels.is_empty());
        let twice = |value| ContextLabel {
            value,
            text: "x".into(),
        };
        context.signals[1].labels = vec![twice(1), twice(1)];
        assert!(matches!(context.prepare(), Err(ContextError::Signal)));
    }

    #[test]
    fn a_moved_signal_has_no_value_while_the_others_continue() {
        let mut moved = context(100, false);
        moved.lists[0].odts[0][0].moved = true;
        let line = serde_json::to_string(&moved).unwrap();
        assert_eq!(line.matches("moved").count(), 1);
        let mut decoder = XcpReplayDecoder::new(vec![context(0, false), moved]).unwrap();
        decoder.take_batches();
        for (sequence, data) in [(50, &[4, 40, 0][..]), (150, &[4, 40, 0]), (151, &[5, 7])] {
            decoder.offer(&frame(sequence, 0x601, data, EventDirection::Rx), 0);
        }
        let readings: Vec<_> = decoder
            .take_batches()
            .iter()
            .flat_map(|(batch, _)| batch.samples.clone())
            .map(|(index, observation)| (index, observation.reading.raw()))
            .collect();
        assert_eq!(
            readings,
            [
                (0, Some(MeasurementScalar::Unsigned(40))),
                (0, None),
                (1, Some(MeasurementScalar::Signed(7))),
            ]
        );
        assert_eq!(decoder.counters().rejected_packets, 0);
    }

    type Mutation = fn(&mut XcpDaqDecodeContext);

    #[test]
    fn invalid_contexts_are_refused() {
        let cases: [(Mutation, ContextError); 9] = [
            (|c| c.version = 1, ContextError::Version),
            (|c| c.slave = c.master, ContextError::Route),
            (|c| c.lists[0].odts[0][0].signal = 3, ContextError::Layout),
            (|c| c.lists[0].odts.clear(), ContextError::Layout),
            (|c| c.lists.clear(), ContextError::Layout),
            // A second list whose PIDs overlap the first one.
            (
                |c| {
                    let mut other = c.lists[0].clone();
                    other.list = 1;
                    other.first_pid = 5;
                    c.lists.push(other);
                },
                ContextError::Layout,
            ),
            (|c| c.lists[0].timestamped = true, ContextError::Timestamp),
            (|c| c.channel = 2, ContextError::Signal),
            (
                |c| c.build_identity = Some("XYZ".into()),
                ContextError::Identity,
            ),
        ];
        for (mutate, expected) in cases {
            let mut c = context(0, false);
            mutate(&mut c);
            assert_eq!(XcpReplayDecoder::new(vec![c]).err(), Some(expected));
        }
        let mut c = context(0, true);
        c.timestamp.as_mut().unwrap().timestamp_mode = 0x63;
        assert_eq!(
            XcpReplayDecoder::new(vec![c]).err(),
            Some(ContextError::Timestamp)
        );
    }

    #[test]
    fn companion_file_round_trips_and_rejects_corruption() {
        struct Dir(std::path::PathBuf);
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        impl Dir {
            fn path(&self) -> &Path {
                &self.0
            }
        }
        let dir = Dir(std::env::temp_dir().join(format!(
            "canexus-xcp-replay-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        )));
        let _ = fs::remove_dir_all(dir.path());
        fs::create_dir_all(dir.path()).unwrap();
        assert!(load_contexts(dir.path()).unwrap().is_empty());
        append_context(dir.path(), &context(0, true)).unwrap();
        append_context(dir.path(), &context(7, false)).unwrap();
        assert_eq!(
            load_contexts(dir.path()).unwrap(),
            vec![context(0, true), context(7, false)]
        );
        let path = dir.path().join(CONTEXT_FILE);
        let mut text = fs::read_to_string(&path).unwrap();
        text.push_str("{\"version\":1}\n");
        fs::write(&path, text).unwrap();
        assert_eq!(
            load_contexts(dir.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
