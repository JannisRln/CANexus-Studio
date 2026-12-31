//! Bounded, acknowledged dynamic DAQ configuration for one exclusive ECU.
//!
//! Only the calibration owner can issue configuration commands; the plan
//! contains mapped static scalars, never arbitrary caller-supplied addresses.
//! FREE_DAQ affects all dynamic lists on the ECU. The caller must explicitly
//! reserve the entire DAQ configuration and establish a drained boundary.

use std::collections::{HashMap, HashSet};

use super::{
    can_transport::CanEndpoint,
    daq::{self, Config, Decoder, Entry, ListSpec, Odt, ProcessorInfo, ResolutionInfo},
    metadata::{Conversion, SymbolRef},
    scalar::MappedScalar,
    AddressGranularity, ByteOrder, ConnectionInfo,
};

/// Packets with absolute identification that XCP can tell apart (PID 0x00 to
/// 0xfb). A list has at least one, so this also bounds the lists.
pub const MAX_PACKETS: usize = 0xfc;
/// Entries of one packet that XCP can address.
const MAX_PACKET_ENTRIES: usize = 63;
/// Refusals of an allocation that a smaller one can avoid.
const ERR_OUT_OF_RANGE: u8 = 0x22;
const ERR_MEMORY_OVERFLOW: u8 = 0x30;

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

    /// Time between two events, if the ECU names one.
    #[must_use]
    pub fn period_ns(self) -> Option<u64> {
        // Unit codes 0 to 9 are 1 ns to 1 s in powers of ten.
        (self.cycle != 0 && self.unit <= 9)
            .then(|| u64::from(self.cycle) * 10u64.pow(u32::from(self.unit)))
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
    /// Whether the ECU refused this step because it asks for too much.
    pub(super) const fn too_much(self, code: u8) -> bool {
        matches!(code, ERR_OUT_OF_RANGE | ERR_MEMORY_OVERFLOW)
            && matches!(
                self,
                Self::AllocateLists(_) | Self::AllocateOdts { .. } | Self::AllocateEntries { .. }
            )
    }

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
        && usize::from(spec.list) < MAX_PACKETS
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

/// Largest configuration that an ECU accepts, as far as it is known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Room {
    pub lists: usize,
    pub packets: usize,
}

impl Default for Room {
    fn default() -> Self {
        Self {
            lists: MAX_PACKETS,
            packets: MAX_PACKETS,
        }
    }
}

/// Entries per ODT and their mapped scalars, in ODT order.
type Packed = (Vec<Vec<Entry>>, Vec<Vec<MappedScalar>>);

/// Whether an entry of this size can be measured by DAQ at all.
fn measurable(bytes: usize, capacity: usize, resolution: ResolutionInfo) -> bool {
    bytes <= usize::from(resolution.max_entry_size)
        && bytes.is_multiple_of(usize::from(resolution.daq_granularity))
        && bytes < capacity
}

/// Packs the targets of one list into as few ODTs as possible: the largest
/// first, each into the first ODT with room. Every packet costs bus time and
/// ECU memory. Only the first ODT carries the timestamp and gets a signal
/// that fits next to it. Entries carry their signal ID, so decoding does not
/// depend on the order.
fn pack(
    targets: &[&Target],
    capacity: usize,
    timestamp: usize,
    resolution: ResolutionInfo,
) -> Result<Packed, daq::Error> {
    let size = |target: &Target| target.mapped.codec().kind().bytes();
    for target in targets {
        let valid = super::metadata::Metadata {
            conversion: target.conversion.clone(),
            ..Default::default()
        };
        if 1 + size(target) > capacity {
            return Err(daq::Error::DtoTooLarge);
        }
        if !measurable(size(target), capacity, resolution) || !valid.is_valid() {
            return Err(daq::Error::InvalidEntry);
        }
    }
    let mut order: Vec<&Target> = targets.to_vec();
    order.sort_by_key(|target| std::cmp::Reverse(size(target)));
    let lead = order
        .iter()
        .position(|target| 1 + timestamp + size(target) <= capacity)
        .ok_or(daq::Error::DtoTooLarge)?;
    let lead = order.remove(lead);
    order.insert(0, lead);
    let mut entries: Vec<Vec<Entry>> = vec![Vec::new()];
    let mut mapped: Vec<Vec<MappedScalar>> = vec![Vec::new()];
    let mut used = vec![1 + timestamp];
    // ODTs before this one are full.
    let mut open = 0;
    for target in order {
        let bytes = size(target);
        let odt = (open..used.len())
            .find(|&odt| used[odt] + bytes <= capacity && entries[odt].len() < MAX_PACKET_ENTRIES)
            .unwrap_or_else(|| {
                entries.push(Vec::new());
                mapped.push(Vec::new());
                used.push(1);
                used.len() - 1
            });
        entries[odt].push(Entry {
            signal: target.id,
            codec: target.mapped.codec(),
            conversion: target.conversion.clone(),
        });
        mapped[odt].push(target.mapped);
        used[odt] += bytes;
        while open < used.len()
            && (used[open] == capacity || entries[open].len() == MAX_PACKET_ENTRIES)
        {
            open += 1;
        }
    }
    Ok((entries, mapped))
}

/// The members of a list and its timestamp width. On small DTOs (CAN) a list
/// of only wide values cannot carry the ECU timestamp in its first ODT. Such
/// a list runs without it.
fn list_timestamp(
    members: &[&Target],
    capacity: usize,
    processor: ProcessorInfo,
    resolution: ResolutionInfo,
    requested: bool,
) -> Result<usize, daq::Error> {
    let width = daq::timestamp_width(processor, resolution, requested)?;
    let fits = members
        .iter()
        .any(|member| 1 + width + member.mapped.codec().kind().bytes() <= capacity);
    Ok(if fits { width } else { 0 })
}

/// What an ECU can measure by DAQ, and the signals that must be read in
/// another way.
#[derive(Clone, Debug, Default)]
pub struct Fitted {
    /// Lists numbered from 0; none if the ECU has no room at all.
    pub lists: Vec<ListRequest>,
    /// Signals without a place in a list, in request order.
    pub left: Vec<u64>,
}

// GET_DAQ_EVENT_INFO limits each event independently of the global DAQ pool.
fn reserve_event_list(
    events: &[EventInfo],
    used: &mut HashMap<u16, u8>,
    id: u16,
) -> Option<EventInfo> {
    let event = events.iter().find(|info| info.event == id)?;
    let count = used.entry(id).or_default();
    if !event.supports_daq() || *count >= event.max_lists {
        return None;
    }
    *count += 1;
    Some(*event)
}

/// Reduces `requests` to what fits into `room`. The slowest lists give up
/// their signals first, because reading them one by one costs them least.
pub(super) fn fit(
    connection: ConnectionInfo,
    processor: ProcessorInfo,
    resolution: ResolutionInfo,
    events: &[EventInfo],
    requests: &[ListRequest],
    targets: &[Target],
    room: Room,
) -> Result<Fitted, daq::Error> {
    let capacity = usize::from(connection.max_dto);
    if !matches!(resolution.daq_granularity, 1 | 2 | 4 | 8) {
        return Err(daq::Error::UnsupportedProfile);
    }
    let targets: HashMap<u64, &Target> = targets.iter().map(|t| (t.id, t)).collect();
    // Allocate fastest first, then rebuild the result in request order.
    // Unknown periods rank last. Cycle and prescaler are both at most 255.
    let mut ranked: Vec<_> = requests.iter().collect();
    ranked.sort_by_cached_key(|request| {
        let spec = request.spec;
        events
            .iter()
            .find(|info| info.event == spec.event)
            .and_then(|info| info.period_ns())
            .map(|period| period * u64::from(spec.prescaler))
            .unwrap_or(u64::MAX)
    });
    let mut packets_left = room.packets.min(usize::from(processor.max_pid()) + 1);
    let mut lists_left = room.lists;
    let mut kept = HashSet::new();
    let mut used = HashMap::new();
    for request in ranked {
        if lists_left == 0 || packets_left == 0 {
            break;
        }
        let members: Vec<&Target> = request
            .signals
            .iter()
            .filter_map(|id| targets.get(id).copied())
            .filter(|target| measurable(target.mapped.codec().kind().bytes(), capacity, resolution))
            .collect();
        // Only nonempty lists consume a slot. Keep request order on ties.
        if members.is_empty() || reserve_event_list(events, &mut used, request.spec.event).is_none()
        {
            continue;
        }
        let timestamp = list_timestamp(
            &members,
            capacity,
            processor,
            resolution,
            request.spec.timestamp,
        )?;
        let (entries, _) = pack(&members, capacity, timestamp, resolution)?;
        // A partially fitting list retains its first packets.
        let count = packets_left.min(entries.len());
        kept.extend(
            entries
                .iter()
                .take(count)
                .flatten()
                .map(|entry| entry.signal),
        );
        packets_left -= count;
        lists_left -= 1;
    }
    let mut fitted = Fitted::default();
    for request in requests {
        let (signals, left): (Vec<u64>, Vec<u64>) =
            request.signals.iter().partition(|id| kept.contains(id));
        fitted.left.extend(left);
        if !signals.is_empty() {
            let mut spec = request.spec;
            spec.list = fitted.lists.len() as u16;
            fitted.lists.push(ListRequest { spec, signals });
        }
    }
    Ok(fitted)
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
            || requests.len() > MAX_PACKETS
        {
            return Err(daq::Error::UnsupportedProfile);
        }
        if targets.is_empty() || targets.len() > MAX_PACKETS * MAX_PACKET_ENTRIES {
            return Err(daq::Error::InvalidLayout);
        }
        let by_id: HashMap<u64, &Target> = targets.iter().map(|t| (t.id, t)).collect();
        if by_id.len() != targets.len() {
            return Err(daq::Error::InvalidEntry);
        }
        let mut assigned = HashSet::with_capacity(targets.len());
        let capacity = usize::from(connection.max_dto);
        let mut lists = Vec::with_capacity(requests.len());
        let mut mapped_lists = Vec::with_capacity(requests.len());
        let mut used = HashMap::new();
        for (index, request) in requests.iter().enumerate() {
            let spec = request.spec;
            let event = reserve_event_list(events, &mut used, spec.event)
                .ok_or(daq::Error::UnsupportedProfile)?;
            if usize::from(spec.list) != index || !supports(processor, spec) {
                return Err(daq::Error::UnsupportedProfile);
            }
            let members = request
                .signals
                .iter()
                .map(|id| by_id.get(id).copied())
                .collect::<Option<Vec<_>>>()
                .ok_or(daq::Error::InvalidEntry)?;
            if members.is_empty() {
                return Err(daq::Error::InvalidLayout);
            }
            if !members.iter().all(|member| assigned.insert(member.id)) {
                return Err(daq::Error::InvalidEntry);
            }
            let mut spec = spec;
            let timestamp =
                list_timestamp(&members, capacity, processor, resolution, spec.timestamp)?;
            // The layout reports the actual spec.
            spec.timestamp = timestamp != 0;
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

    /// Room of an ECU that refused the pending step as too large. Always
    /// smaller than this plan, so that repeated attempts end.
    pub fn room_left(&self, known: Room) -> Room {
        let before = |list: u16| -> usize {
            let lists = &self.lists[..usize::from(list).min(self.lists.len())];
            lists.iter().map(|list| list.entries.len()).sum()
        };
        match self.pending_step() {
            Some(Step::AllocateLists(count)) => Room {
                lists: usize::from(count).saturating_sub(1),
                ..known
            },
            Some(Step::AllocateOdts { list, count }) => Room {
                packets: before(list) + usize::from(count) / 2,
                ..known
            },
            Some(Step::AllocateEntries { list, odt, .. }) => Room {
                packets: before(list) + usize::from(odt),
                ..known
            },
            _ => known,
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xcp::scalar::{Codec, ElementMap, ScalarType, Width};

    const CONNECTION: ConnectionInfo = ConnectionInfo {
        resources: daq::RESOURCE,
        byte_order: ByteOrder::LittleEndian,
        granularity: AddressGranularity::Byte,
        max_cto: 8,
        max_dto: 8,
        communication_mode: 0,
        protocol_major: 1,
        transport_major: 1,
    };
    const PROCESSOR: ProcessorInfo = ProcessorInfo {
        properties: 0x13,
        max_daq: 0,
        max_event_channel: 8,
        min_daq: 0,
        key_byte: 0,
    };
    const RESOLUTION: ResolutionInfo = ResolutionInfo {
        daq_granularity: 1,
        max_entry_size: 4,
        stim_granularity: 1,
        max_stim_entry_size: 0,
        timestamp_mode: 0x34,
        timestamp_ticks: 1,
    };

    fn target(id: u64, width: Width) -> Target {
        let map = ElementMap::new(0x2000, 0x1_0000, 0, 0x2000, AddressGranularity::Byte).unwrap();
        let codec = Codec::new(ScalarType::Unsigned(width), ByteOrder::LittleEndian);
        Target {
            id,
            mapped: map.map(0x2000 + id * 8, codec).unwrap(),
            conversion: Conversion::default(),
        }
    }

    fn event(event: u16, cycle: u8) -> EventInfo {
        EventInfo {
            event,
            properties: 4,
            max_lists: 1,
            name_len: 0,
            cycle,
            unit: 6,
            priority: 0,
        }
    }

    fn list(event: u16, signals: std::ops::RangeInclusive<u64>) -> ListRequest {
        ListRequest {
            spec: ListSpec {
                list: event,
                event,
                prescaler: 1,
                timestamp: false,
            },
            signals: signals.collect(),
        }
    }

    fn fitted(lists: &[ListRequest], targets: &[Target], room: Room) -> Fitted {
        let events = [event(0, 1), event(1, 100), event(2, 10)];
        fit(
            CONNECTION, PROCESSOR, RESOLUTION, &events, lists, targets, room,
        )
        .unwrap()
    }

    #[test]
    fn packets_are_filled_before_a_new_one_is_used() {
        // 4 + 2 + 1 bytes fill a packet of Classic CAN, whatever their order.
        let widths = [Width::One, Width::Four, Width::Two];
        let targets: Vec<_> = (0..30)
            .map(|id| target(id + 1, widths[id as usize % 3]))
            .collect();
        let members: Vec<_> = targets.iter().collect();
        let (entries, _) = pack(&members, 8, 0, RESOLUTION).unwrap();
        assert_eq!(entries.len(), 10);
        // The timestamp of the first packet leaves room for a small signal.
        let (entries, _) = pack(&members, 8, 4, RESOLUTION).unwrap();
        assert_eq!(entries[0][0].codec.kind().bytes(), 2);
        assert_eq!(entries.iter().map(Vec::len).sum::<usize>(), 30);
        for (odt, entries) in entries.iter().enumerate() {
            let bytes: usize = entries.iter().map(|e| e.codec.kind().bytes()).sum();
            assert!(1 + bytes + if odt == 0 { 4 } else { 0 } <= 8);
        }
    }

    #[test]
    fn a_thousand_signals_use_every_packet_and_the_slowest_give_way() {
        let targets: Vec<_> = (1..=1000).map(|id| target(id, Width::Four)).collect();
        let lists = [list(0, 1..=100), list(1, 101..=900), list(2, 901..=1000)];
        let all = fitted(&lists, &targets, Room::default());
        let sizes: Vec<_> = all.lists.iter().map(|list| list.signals.len()).collect();
        // 252 packets: both fast lists are complete.
        assert_eq!(sizes, [100, 52, 100]);
        assert_eq!(all.left, (153..=900).collect::<Vec<_>>());

        // The slow list goes first, then part of the 10 ms list.
        let small = Room {
            lists: 8,
            packets: 120,
        };
        let some = fitted(&lists, &targets, small);
        let specs: Vec<_> = some
            .lists
            .iter()
            .map(|list| (list.spec.list, list.spec.event, list.signals.len()))
            .collect();
        assert_eq!(specs, [(0, 0, 100), (1, 2, 20)]);
        assert_eq!(some.left.len(), 880);

        let one = Room {
            lists: 1,
            packets: 252,
        };
        assert_eq!(fitted(&lists, &targets, one).lists.len(), 1);
        let none = Room {
            lists: 8,
            packets: 0,
        };
        let nothing = fitted(&lists, &targets, none);
        assert!(nothing.lists.is_empty());
        assert_eq!(nothing.left.len(), 1000);
    }

    #[test]
    fn signals_that_daq_cannot_carry_are_left_out_alone() {
        // Entries of at most 4 bytes; the third signal has 8.
        let targets = [
            target(1, Width::Four),
            target(2, Width::One),
            target(3, Width::Eight),
        ];
        let result = fitted(&[list(0, 1..=3)], &targets, Room::default());
        assert_eq!(result.lists[0].signals, [1, 2]);
        assert_eq!(result.left, [3]);
    }

    #[test]
    fn effective_period_decides_list_and_packet_pressure() {
        let targets: Vec<_> = (1..=4).map(|id| target(id, Width::Four)).collect();
        let mut lists = [list(0, 1..=2), list(2, 3..=4)];
        lists[0].spec.prescaler = 20; // 1 ms every 20 cycles is slower than 10 ms.
        let one = fitted(
            &lists,
            &targets,
            Room {
                lists: 1,
                packets: 4,
            },
        );
        assert_eq!(one.left, [1, 2]);
        assert_eq!(one.lists[0].spec.event, 2);
        assert_eq!(one.lists[0].spec.list, 0);
        let partial = fitted(
            &lists,
            &targets,
            Room {
                lists: 2,
                packets: 3,
            },
        );
        assert_eq!(partial.left, [2]);
        assert_eq!(partial.lists[0].signals, [1]);
        assert_eq!(partial.lists[0].spec.prescaler, 20);
        assert_eq!(partial.lists[1].signals, [3, 4]);

        // Same effective rate, different event periods. Request order wins.
        lists[0].spec.prescaler = 10;
        lists.reverse();
        assert_eq!(
            fitted(
                &lists,
                &targets,
                Room {
                    lists: 1,
                    packets: 4
                }
            )
            .left,
            [1, 2]
        );
    }

    #[test]
    fn effective_period_decides_event_slots_but_unknown_periods_stay_last() {
        let targets: Vec<_> = (1..=3).map(|id| target(id, Width::Four)).collect();
        let mut lists = [list(0, 1..=1), list(0, 2..=2), list(1, 3..=3)];
        lists[0].spec.prescaler = 3;
        assert_eq!(fitted(&lists, &targets, Room::default()).left, [1]);
        let events = [event(0, 0), event(1, 100)];
        lists[2].spec.prescaler = u8::MAX;
        let result = fit(
            CONNECTION,
            PROCESSOR,
            RESOLUTION,
            &events,
            &lists,
            &targets,
            Room {
                lists: 1,
                packets: 3,
            },
        )
        .unwrap();
        assert_eq!(result.left, [1, 2]);
    }

    #[test]
    fn event_capacity_is_independent_and_checked_before_free_daq() {
        let targets: Vec<_> = (1..=3).map(|id| target(id, Width::Four)).collect();
        let mut lists = [list(0, 1..=1), list(1, 2..=2), list(2, 3..=3)];
        lists[1].spec.event = 0;
        lists[2].spec.event = 1;
        let mut events = [event(0, 1), event(1, 100)];
        assert!(matches!(
            Transaction::new(CONNECTION, PROCESSOR, RESOLUTION, &events, &lists, &targets),
            Err(daq::Error::UnsupportedProfile)
        ));
        let result = fitted(
            &lists,
            &targets,
            Room {
                lists: 2,
                packets: 2,
            },
        );
        assert_eq!(result.left, [2]);
        assert_eq!(result.lists.len(), 2);
        assert_eq!(result.lists[1].spec.list, 1);
        assert_eq!(result.lists[1].spec.event, 1);
        assert_eq!(result.lists[1].signals, [3]);
        events[0].max_lists = 2;
        Transaction::new(CONNECTION, PROCESSOR, RESOLUTION, &events, &lists, &targets).unwrap();
    }

    #[test]
    fn empty_lists_do_not_reserve_event_slots() {
        let targets = [
            target(1, Width::Eight),
            target(2, Width::One),
            target(3, Width::One),
        ];
        let lists = [list(0, 1..=1), list(0, 2..=2), list(7, 3..=3)];
        let result = fitted(&lists, &targets, Room::default());
        assert_eq!(result.left, [1, 3]);
        assert_eq!(result.lists.len(), 1);
        assert_eq!(result.lists[0].signals, [2]);
    }

    #[test]
    fn a_refused_allocation_always_leaves_less_room() {
        let targets: Vec<_> = (1..=60).map(|id| target(id, Width::Four)).collect();
        let lists = [list(0, 1..=20), list(1, 21..=60)];
        let events = [event(0, 1), event(1, 100)];
        let mut plan =
            Transaction::new(CONNECTION, PROCESSOR, RESOLUTION, &events, &lists, &targets).unwrap();
        let mut found = Vec::new();
        while let Some(step) = plan.pending_step() {
            if step.too_much(ERR_MEMORY_OVERFLOW) {
                let room = plan.room_left(Room::default());
                assert!(room.lists < 2 || room.packets < 60);
                found.push(room.packets);
            }
            assert!(
                !step.too_much(0x20),
                "an unknown command is no lack of memory"
            );
            assert!(plan.acknowledge(step));
        }
        // ALLOC_DAQ, both ALLOC_ODT, then one ALLOC_ODT_ENTRY per packet.
        assert_eq!(found[..4], [252, 10, 40, 0]);
        assert_eq!(found[62], 59);
        assert!(!Step::Free.too_much(ERR_MEMORY_OVERFLOW));
    }
}
