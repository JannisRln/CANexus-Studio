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

/// Maximum scalar measurements over all lists of one configuration.
pub const MAX_SIGNALS: usize = 128;
/// Maximum dynamic lists of one configuration (one per event and rate).
pub const MAX_LISTS: usize = 8;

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
    AllocateLists(u16),
    AllocateOdts {
        list: u16,
        count: u8,
    },
    AllocateEntries {
        list: u16,
        odt: u8,
        count: u8,
    },
    SetPointer {
        list: u16,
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
            Self::AllocateLists(count) => {
                let count = word(count);
                ([0xd5, 0, count[0], count[1], 0, 0, 0, 0], 4)
            }
            Self::AllocateOdts { list, count } => {
                let list = word(list);
                ([0xd4, 0, list[0], list[1], count, 0, 0, 0], 5)
            }
            Self::AllocateEntries { list, odt, count } => {
                let list = word(list);
                ([0xd3, 0, list[0], list[1], odt, count, 0, 0], 6)
            }
            Self::SetPointer { list, odt, entry } => {
                let list = word(list);
                ([0xe2, 0, list[0], list[1], odt, entry, 0, 0], 6)
            }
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
                let list = word(spec.list);
                (
                    [
                        0xe0,
                        if spec.timestamp { 0x10 } else { 0 },
                        list[0],
                        list[1],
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

/// Whether the processor can allocate this dynamic absolute-PID list.
/// Resolution, event, identity and authorization are checked separately.
#[must_use]
pub fn supports(processor: ProcessorInfo, spec: ListSpec) -> bool {
    processor.properties & 1 != 0
        && processor.properties & 0xc0 != 0xc0
        // Restrict to default optimization, unrestricted extension and absolute PID.
        && processor.key_byte == 0
        && processor.min_daq == 0
        // MAX_DAQ is not a reliable bound for dynamic allocation on every
        // ECU; ALLOC_DAQ refuses a count the ECU cannot provide.
        && usize::from(spec.list) < MAX_LISTS
        && spec.event < processor.max_event_channel
        && spec.prescaler != 0
        && (spec.prescaler == 1 || processor.properties & 2 != 0)
        && (!spec.timestamp || processor.properties & 0x10 != 0)
}

#[derive(Clone, Debug)]
pub(super) struct Target {
    pub id: u64,
    pub mapped: MappedScalar,
    pub conversion: Conversion,
}

/// One acknowledged list: its mode, event facts and ODT entries.
#[derive(Clone, Debug)]
pub struct ListPlan {
    pub spec: ListSpec,
    pub event: EventInfo,
    pub(super) entries: Vec<Vec<Entry>>,
}

impl ListPlan {
    #[must_use]
    pub fn odts(&self) -> Vec<Odt<'_>> {
        self.entries.iter().map(|entries| Odt { entries }).collect()
    }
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
    pub(super) lists: Vec<ListPlan>,
}

impl Layout {
    /// The lists in list-number order.
    #[must_use]
    pub fn lists(&self) -> &[ListPlan] {
        &self.lists
    }

    /// Build a decoder for this exact acknowledged layout. The caller owns
    /// the short-lived ODT and list descriptors and must fence this snapshot
    /// on all host failures, stop, capture loss and artifact revocation.
    pub fn decoder<'a>(
        &'a self,
        lists: &'a [daq::ListLayout<'a>],
    ) -> Result<Decoder<'a>, daq::Error> {
        if lists.len() != self.lists.len()
            || !lists.iter().zip(&self.lists).all(|(layout, plan)| {
                layout.spec == plan.spec
                    && layout.odts.len() == plan.entries.len()
                    && layout
                        .odts
                        .iter()
                        .zip(&plan.entries)
                        .all(|(odt, expected)| odt.entries == expected.as_slice())
            })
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

/// Signals of one requested list. List numbers must be 0, 1, … in order.
#[derive(Clone, Debug)]
pub struct ListRequest {
    pub spec: ListSpec,
    /// Target IDs measured in this list.
    pub signals: Vec<u64>,
}

/// Private plan. Every step must be positively acknowledged before advancing.
#[derive(Debug)]
pub(super) struct Transaction {
    pub owner: Option<std::sync::Arc<()>>,
    pub connection: ConnectionInfo,
    pub processor: ProcessorInfo,
    pub resolution: ResolutionInfo,
    pub lists: Vec<ListPlan>,
    steps: Vec<Step>,
    next: usize,
    /// Lists that were started at least once; their layout is fixed.
    pub started: Vec<bool>,
    pub running: Vec<bool>,
}

/// Packs the targets of one list into ODTs. Only the first ODT carries the
/// timestamp: pack first a signal that fits next to it; the others keep
/// their order. Entries carry their signal ID, so decoding does not depend
/// on this order.
/// Entries per ODT and their mapped scalars, in ODT order.
type Packed = (Vec<Vec<Entry>>, Vec<Vec<MappedScalar>>);

fn pack(
    targets: &[&Target],
    capacity: usize,
    timestamp: usize,
    resolution: ResolutionInfo,
) -> Result<Packed, daq::Error> {
    let mut entries: Vec<Vec<Entry>> = vec![Vec::new()];
    let mut mapped: Vec<Vec<MappedScalar>> = vec![Vec::new()];
    let mut used = 1 + timestamp;
    let lead = targets
        .iter()
        .position(|target| used + target.mapped.codec().kind().bytes() <= capacity)
        .unwrap_or(0);
    let order = std::iter::once(lead).chain((0..targets.len()).filter(|&i| i != lead));
    for target in order.map(|i| targets[i]) {
        let codec = target.mapped.codec();
        let bytes = codec.kind().bytes();
        if bytes > usize::from(resolution.max_entry_size)
            || !bytes.is_multiple_of(usize::from(resolution.daq_granularity))
            || !(super::metadata::Metadata {
                conversion: target.conversion.clone(),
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
            conversion: target.conversion.clone(),
        });
        mapped.last_mut().unwrap().push(target.mapped);
        used += bytes;
    }
    Ok((entries, mapped))
}

impl Transaction {
    /// Plans one dynamic list per request. `events` holds the
    /// GET_DAQ_EVENT_INFO facts of every requested event.
    pub fn new(
        connection: ConnectionInfo,
        processor: ProcessorInfo,
        resolution: ResolutionInfo,
        events: &[EventInfo],
        requests: &[ListRequest],
        targets: &[Target],
    ) -> Result<Self, daq::Error> {
        if connection.resources & daq::RESOURCE == 0
            || connection.granularity != AddressGranularity::Byte
            || !matches!(resolution.daq_granularity, 1 | 2 | 4 | 8)
            || resolution.max_entry_size == 0
            || requests.is_empty()
            || requests.len() > MAX_LISTS
        {
            return Err(daq::Error::UnsupportedProfile);
        }
        if targets.is_empty() || targets.len() > MAX_SIGNALS {
            return Err(daq::Error::InvalidLayout);
        }
        if targets
            .iter()
            .enumerate()
            .any(|(i, target)| targets[..i].iter().any(|other| other.id == target.id))
        {
            return Err(daq::Error::InvalidEntry);
        }
        let mut assigned = Vec::with_capacity(targets.len());
        let capacity = usize::from(connection.max_dto);
        let mut lists = Vec::with_capacity(requests.len());
        let mut mapped_lists = Vec::with_capacity(requests.len());
        for (index, request) in requests.iter().enumerate() {
            let spec = request.spec;
            let event = events
                .iter()
                .find(|event| event.event == spec.event)
                .copied()
                .ok_or(daq::Error::UnsupportedProfile)?;
            if usize::from(spec.list) != index
                || !supports(processor, spec)
                || !event.supports_daq()
            {
                return Err(daq::Error::UnsupportedProfile);
            }
            let members = request
                .signals
                .iter()
                .map(|id| targets.iter().find(|target| target.id == *id))
                .collect::<Option<Vec<_>>>()
                .ok_or(daq::Error::InvalidEntry)?;
            if members.is_empty() {
                return Err(daq::Error::InvalidLayout);
            }
            for member in &members {
                if assigned.contains(&member.id) {
                    return Err(daq::Error::InvalidEntry);
                }
                assigned.push(member.id);
            }
            let mut spec = spec;
            let mut timestamp = daq::timestamp_width(processor, resolution, spec.timestamp)?;
            // On small DTOs (CAN) a list of only wide values cannot carry
            // the ECU timestamp in its first ODT. Such a list runs without
            // it; the layout reports the actual spec.
            if timestamp != 0
                && !members
                    .iter()
                    .any(|member| 1 + timestamp + member.mapped.codec().kind().bytes() <= capacity)
            {
                spec.timestamp = false;
                timestamp = 0;
            }
            let (entries, mapped) = pack(&members, capacity, timestamp, resolution)?;
            lists.push(ListPlan {
                spec,
                event,
                entries,
            });
            mapped_lists.push(mapped);
        }
        // Every target is measured exactly once.
        if assigned.len() != targets.len() {
            return Err(daq::Error::InvalidEntry);
        }
        let odts: usize = lists.iter().map(|list| list.entries.len()).sum();
        if odts > usize::from(processor.max_pid()) + 1 {
            return Err(daq::Error::InvalidLayout);
        }
        let mut steps = vec![Step::Free, Step::AllocateLists(lists.len() as u16)];
        for list in &lists {
            steps.push(Step::AllocateOdts {
                list: list.spec.list,
                count: list.entries.len() as u8,
            });
        }
        for list in &lists {
            for (odt, group) in list.entries.iter().enumerate() {
                steps.push(Step::AllocateEntries {
                    list: list.spec.list,
                    odt: odt as u8,
                    count: group.len() as u8,
                });
            }
        }
        for (list, mapped) in lists.iter().zip(&mapped_lists) {
            for (odt, group) in mapped.iter().enumerate() {
                for (entry, target) in group.iter().enumerate() {
                    steps.push(Step::SetPointer {
                        list: list.spec.list,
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
        }
        for list in &lists {
            steps.push(Step::SetMode(list.spec));
        }
        let count = lists.len();
        Ok(Self {
            connection,
            processor,
            resolution,
            lists,
            steps,
            owner: None,
            next: 0,
            started: vec![false; count],
            running: vec![false; count],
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

    /// The planned list with this number.
    pub fn list(&self, number: u16) -> Option<(usize, &ListPlan)> {
        self.lists
            .iter()
            .enumerate()
            .find(|(_, list)| list.spec.list == number)
    }

    pub fn any_running(&self) -> bool {
        self.running.iter().any(|running| *running)
    }

    pub fn layout(&self, endpoint: u64, route: CanEndpoint) -> Option<Layout> {
        if self.pending_step().is_some() || self.started.iter().any(|started| *started) {
            return None;
        }
        Some(Layout {
            endpoint,
            route,
            connection: self.connection,
            processor: self.processor,
            resolution: self.resolution,
            lists: self.lists.clone(),
        })
    }
}
