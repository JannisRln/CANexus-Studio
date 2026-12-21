//! Bounded, acknowledged dynamic DAQ configuration for one exclusive ECU.
//!
//! Only the calibration owner can issue configuration commands; the plan
//! contains mapped static scalars, never arbitrary caller-supplied addresses.
//! FREE_DAQ affects all dynamic lists on the ECU. The caller must explicitly
//! reserve the entire DAQ configuration and establish a drained boundary.

use super::{
    can_transport::CanEndpoint,
    daq::{self, Config, Decoder, Entry, ListSpec, Odt, ProcessorInfo, ResolutionInfo},
    metadata::{Conversion, SymbolRef},
    scalar::MappedScalar,
    AddressGranularity, ByteOrder, ConnectionInfo,
};

/// Maximum scalar measurements in the initial single-list profile.
pub const MAX_SIGNALS: usize = 128;

/// Logical measurement selection. IDs must be unique within the list.
#[derive(Clone, Copy, Debug)]
pub struct Signal<'a> {
    pub id: u64,
    pub symbol: &'a SymbolRef,
}

/// GET_DAQ_EVENT_INFO facts. Time cycle zero means nonperiodic or unknown;
/// the name length is retained, but this profile does not upload the name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EventInfo {
    pub event: u16,
    pub properties: u8,
    pub max_lists: u8,
    pub name_len: u8,
    pub cycle: u8,
    pub unit: u8,
    pub priority: u8,
}

impl EventInfo {
    #[must_use]
    pub const fn supports_daq(self) -> bool {
        self.properties & 4 != 0 && self.max_lists != 0
    }
}

/// Exact command identity for diagnostics and response correlation.
/// The public DAQ control entry point refuses direct configuration steps.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    Free,
    AllocateList,
    AllocateOdts(u8),
    AllocateEntries {
        odt: u8,
        count: u8,
    },
    SetPointer {
        odt: u8,
        entry: u8,
    },
    Write {
        size: u8,
        extension: u8,
        address: u32,
    },
    SetMode(ListSpec),
}

impl Step {
    pub(super) fn request(self, order: ByteOrder) -> ([u8; 8], usize) {
        let word = |value: u16| match order {
            ByteOrder::LittleEndian => value.to_le_bytes(),
            ByteOrder::BigEndian => value.to_be_bytes(),
        };
        match self {
            Self::Free => ([0xd6, 0, 0, 0, 0, 0, 0, 0], 1),
            Self::AllocateList => {
                let count = word(1);
                ([0xd5, 0, count[0], count[1], 0, 0, 0, 0], 4)
            }
            Self::AllocateOdts(count) => ([0xd4, 0, 0, 0, count, 0, 0, 0], 5),
            Self::AllocateEntries { odt, count } => ([0xd3, 0, 0, 0, odt, count, 0, 0], 6),
            Self::SetPointer { odt, entry } => ([0xe2, 0, 0, 0, odt, entry, 0, 0], 6),
            Self::Write {
                size,
                extension,
                address,
            } => {
                let address = match order {
                    ByteOrder::LittleEndian => address.to_le_bytes(),
                    ByteOrder::BigEndian => address.to_be_bytes(),
                };
                (
                    [
                        0xe1, 0xff, size, extension, address[0], address[1], address[2], address[3],
                    ],
                    8,
                )
            }
            Self::SetMode(spec) => {
                let event = word(spec.event);
                (
                    [
                        0xe0,
                        if spec.timestamp { 0x10 } else { 0 },
                        0,
                        0,
                        event[0],
                        event[1],
                        spec.prescaler,
                        0,
                    ],
                    8,
                )
            }
        }
    }
}

/// Whether the processor can allocate this single-list absolute PID profile.
/// Resolution, event, identity and authorization are checked separately.
#[must_use]
pub fn supports(processor: ProcessorInfo, spec: ListSpec) -> bool {
    processor.properties & 1 != 0
        && processor.properties & 0xc0 != 0xc0
        // Restrict to default optimization, unrestricted extension and absolute PID.
        && processor.key_byte == 0
        && processor.min_daq == 0
        && spec.list == 0
        && spec.event < processor.max_event_channel
        && spec.prescaler != 0
        && (spec.prescaler == 1 || processor.properties & 2 != 0)
        && (!spec.timestamp || processor.properties & 0x10 != 0)
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Target {
    pub id: u64,
    pub mapped: MappedScalar,
    pub conversion: Conversion,
}

/// Owned description of an acknowledged configuration, independent of the
/// UI and usable while the host continues routing DTOs. Addresses and
/// configuration commands are not exposed by this description.
#[derive(Clone, Debug)]
pub struct Layout {
    pub(super) endpoint: u64,
    pub(super) route: CanEndpoint,
    pub(super) connection: ConnectionInfo,
    pub(super) processor: ProcessorInfo,
    pub(super) resolution: ResolutionInfo,
    pub(super) event: EventInfo,
    pub(super) spec: ListSpec,
    pub(super) entries: Vec<Vec<Entry>>,
}

impl Layout {
    #[must_use]
    pub const fn spec(&self) -> ListSpec {
        self.spec
    }

    #[must_use]
    pub const fn event(&self) -> EventInfo {
        self.event
    }

    #[must_use]
    pub fn odts(&self) -> Vec<Odt<'_>> {
        self.entries.iter().map(|entries| Odt { entries }).collect()
    }

    /// Build a decoder for this exact acknowledged layout. The caller owns
    /// the short-lived ODT and list descriptors and must fence this snapshot
    /// on all host failures, stop, capture loss and artifact revocation.
    pub fn decoder<'a>(
        &'a self,
        lists: &'a [daq::ListLayout<'a>],
    ) -> Result<Decoder<'a>, daq::Error> {
        if lists.len() != 1
            || lists[0].spec != self.spec
            || lists[0].odts.len() != self.entries.len()
            || !lists[0]
                .odts
                .iter()
                .zip(&self.entries)
                .all(|(odt, expected)| odt.entries == expected.as_slice())
        {
            return Err(daq::Error::InvalidLayout);
        }
        Decoder::new_dynamic(Config {
            endpoint: self.endpoint,
            route: self.route,
            connection: self.connection,
            processor: self.processor,
            resolution: self.resolution,
            lists,
        })
    }
}

/// Private plan. Every step must be positively acknowledged before advancing.
#[derive(Debug)]
pub(super) struct Transaction {
    pub owner: Option<std::sync::Arc<()>>,
    pub connection: ConnectionInfo,
    pub processor: ProcessorInfo,
    pub resolution: ResolutionInfo,
    pub event: EventInfo,
    pub spec: ListSpec,
    pub entries: Vec<Vec<Entry>>,
    steps: Vec<Step>,
    next: usize,
    pub started: bool,
    pub running: bool,
}

impl Transaction {
    pub fn new(
        connection: ConnectionInfo,
        processor: ProcessorInfo,
        resolution: ResolutionInfo,
        event: EventInfo,
        spec: ListSpec,
        targets: &[Target],
    ) -> Result<Self, daq::Error> {
        if connection.resources & daq::RESOURCE == 0
            || connection.granularity != AddressGranularity::Byte
            || !supports(processor, spec)
            || event.event != spec.event
            || !event.supports_daq()
            || !matches!(resolution.daq_granularity, 1 | 2 | 4 | 8)
            || resolution.max_entry_size == 0
        {
            return Err(daq::Error::UnsupportedProfile);
        }
        if targets.is_empty() || targets.len() > MAX_SIGNALS {
            return Err(daq::Error::InvalidLayout);
        }
        let capacity = usize::from(connection.max_dto);
        let timestamp = daq::timestamp_width(processor, resolution, spec.timestamp)?;
        let mut entries: Vec<Vec<Entry>> = vec![Vec::new()];
        let mut mapped: Vec<Vec<MappedScalar>> = vec![Vec::new()];
        let mut used = 1 + timestamp;
        // Only the first ODT carries the timestamp. Pack first a signal that
        // fits next to it; the others keep their order. Entries carry their
        // signal ID, so decoding does not depend on this order.
        let lead = targets
            .iter()
            .position(|target| used + target.mapped.codec().kind().bytes() <= capacity)
            .unwrap_or(0);
        if targets
            .iter()
            .enumerate()
            .any(|(i, target)| targets[..i].iter().any(|other| other.id == target.id))
        {
            return Err(daq::Error::InvalidEntry);
        }
        let order = std::iter::once(lead).chain((0..targets.len()).filter(|&i| i != lead));
        for target in order.map(|i| &targets[i]) {
            let codec = target.mapped.codec();
            let bytes = codec.kind().bytes();
            if bytes > usize::from(resolution.max_entry_size)
                || !bytes.is_multiple_of(usize::from(resolution.daq_granularity))
                || !(super::metadata::Metadata {
                    conversion: target.conversion,
                    ..Default::default()
                })
                .is_valid()
            {
                return Err(daq::Error::InvalidEntry);
            }
            if used + bytes > capacity || entries.last().unwrap().len() == 63 {
                if entries.last().unwrap().is_empty() || 1 + bytes > capacity {
                    return Err(daq::Error::DtoTooLarge);
                }
                entries.push(Vec::new());
                mapped.push(Vec::new());
                used = 1;
            }
            entries.last_mut().unwrap().push(Entry {
                signal: target.id,
                codec,
                conversion: target.conversion,
            });
            mapped.last_mut().unwrap().push(target.mapped);
            used += bytes;
        }
        if entries.len() > usize::from(processor.max_pid()) + 1 {
            return Err(daq::Error::InvalidLayout);
        }
        let mut steps = vec![
            Step::Free,
            Step::AllocateList,
            Step::AllocateOdts(entries.len() as u8),
        ];
        for (odt, group) in mapped.iter().enumerate() {
            steps.push(Step::AllocateEntries {
                odt: odt as u8,
                count: group.len() as u8,
            });
        }
        for (odt, group) in mapped.iter().enumerate() {
            for (entry, target) in group.iter().enumerate() {
                steps.push(Step::SetPointer {
                    odt: odt as u8,
                    entry: entry as u8,
                });
                steps.push(Step::Write {
                    size: target.codec().kind().bytes() as u8,
                    extension: target.extension(),
                    address: target.address(),
                });
            }
        }
        steps.push(Step::SetMode(spec));
        Ok(Self {
            connection,
            processor,
            resolution,
            event,
            spec,
            entries,
            steps,
            owner: None,
            next: 0,
            started: false,
            running: false,
        })
    }

    pub fn pending_step(&self) -> Option<Step> {
        self.steps.get(self.next).copied()
    }

    pub fn acknowledge(&mut self, step: Step) -> bool {
        if self.pending_step() != Some(step) {
            return false;
        }
        self.next += 1;
        true
    }

    pub fn layout(&self, endpoint: u64, route: CanEndpoint) -> Option<Layout> {
        if self.pending_step().is_some() || self.started {
            return None;
        }
        Some(Layout {
            endpoint,
            route,
            connection: self.connection,
            processor: self.processor,
            resolution: self.resolution,
            event: self.event,
            spec: self.spec,
            entries: self.entries.clone(),
        })
    }
}
