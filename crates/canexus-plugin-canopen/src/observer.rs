//! CANopen frames for the Trace, through the same contract as every other
//! protocol.
//!
//! CANopen uses ordinary 11-bit identifiers, so an identifier alone says
//! nothing. Frames are named only on a channel that showed CANopen itself: two
//! equal heartbeats of a node in a row, a boot-up followed by a heartbeat, or
//! an SDO request with its answer. Frames before that evidence count too.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
    },
};

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, Observed},
    observer::{Info, Meaning, Name, Observer, Role, Status, Symbol},
    protocol_plugin::ProtocolPlugin,
    time::EventTimestamp,
    SourceId,
};

use crate::{
    canopen::{
        self, emergency_description, error_register_text,
        sdo::{self, Mode, Object, Side},
        Heartbeat, NmtCommand, NmtTarget, NodeId,
    },
    monitor::default_pdo,
    plugin::Canopen,
};

/// Most channels recognized as CANopen in one capture or replay.
const MAX_NETWORKS: usize = 64;
/// Most channels watched for evidence.
const MAX_WATCHED: usize = 256;
/// Most block transfers remembered per node; the oldest are dropped first.
const MAX_BLOCKS: usize = 1024;
/// Most SDO accesses remembered per node; the oldest are dropped first.
const MAX_ACCESSES: usize = 4096;
/// Silence of a node's SDO connection that ends an access.
const BLOCK_TIMEOUT_NS: i128 = 5_000_000_000;

type Network = (SourceId, ChannelId);

/// The SDO connection between the client and one node.
pub type SdoConnection = (SourceId, ChannelId, NodeId);

/// The connection of an SDO frame, by its identifier alone.
#[must_use]
pub fn sdo_connection(event: &Observed<CanFrame>) -> Option<SdoConnection> {
    let (node, _) = sdo::endpoint(&event.value)?;
    Some((event.id.source, event.channel, node))
}

/// Block transfers of one node by the sequence of their first and last frame.
/// Their data frames have no command byte, so they look like other commands.
#[derive(Debug, Default)]
struct Blocks {
    ranges: BTreeMap<u64, u64>,
    /// Up to here transfers were dropped, so nothing is known.
    forgotten: Option<u64>,
}

/// What is known about the bytes of an SDO frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Block {
    Outside,
    Inside,
    Forgotten,
}

impl Blocks {
    fn at(&self, sequence: u64) -> Block {
        if self.forgotten.is_some_and(|last| sequence <= last) {
            return Block::Forgotten;
        }
        let before = self.ranges.range(..=sequence).next_back();
        if before.is_some_and(|(_, end)| sequence <= *end) {
            Block::Inside
        } else {
            Block::Outside
        }
    }

    fn start(&mut self, sequence: u64) {
        self.ranges.insert(sequence, u64::MAX);
        while self.ranges.len() > MAX_BLOCKS {
            if let Some((_, end)) = self.ranges.pop_first() {
                self.forgotten = Some(end);
            }
        }
    }
}

/// CANopen channels of one capture or replay, shared by its worker and views.
#[derive(Clone, Debug)]
pub struct Networks {
    known: Arc<[OnceLock<Network>]>,
    revision: Arc<AtomicU64>,
    blocks: Arc<Mutex<HashMap<(Network, NodeId), Blocks>>>,
    accesses: Arc<Mutex<Accesses>>,
}

/// SDO accesses by the sequence of their first frame, with that of the last.
/// A node answers one access at a time, so all frames between belong to it.
#[derive(Debug, Default)]
struct Accesses {
    ranges: HashMap<SdoConnection, BTreeMap<u64, u64>>,
    /// Accesses added so far.
    added: u64,
}

impl Default for Networks {
    fn default() -> Self {
        Self {
            known: (0..MAX_NETWORKS).map(|_| OnceLock::new()).collect(),
            revision: Arc::default(),
            blocks: Arc::default(),
            accesses: Arc::default(),
        }
    }
}

impl Networks {
    /// Changes when a further channel is recognized.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub(crate) fn contains(&self, network: Network) -> bool {
        self.known
            .iter()
            .map_while(OnceLock::get)
            .any(|known| *known == network)
    }

    fn add(&self, network: Network) {
        if !self.contains(network) && self.known.iter().any(|slot| slot.set(network).is_ok()) {
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    fn accesses(&self) -> MutexGuard<'_, Accesses> {
        self.accesses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Changes when a further SDO access is known, also on a channel that is
    /// not recognized.
    #[must_use]
    pub fn sdo_revision(&self) -> u64 {
        self.accesses().added
    }

    /// The accesses on each SDO connection of the recognized channels: the
    /// sequences of the first and the last frame, in ascending order.
    #[must_use]
    pub fn sdo_accesses(&self) -> Vec<(SdoConnection, Vec<(u64, u64)>)> {
        let accesses = self.accesses();
        accesses
            .ranges
            .iter()
            .filter(|((source, channel, _), _)| self.contains((*source, *channel)))
            .map(|(connection, ranges)| {
                let ranges = ranges.iter().map(|(&first, &last)| (first, last));
                (*connection, ranges.collect())
            })
            .collect()
    }

    /// Notes that the access from `first` on goes at least up to `last`.
    fn extend_access(&self, connection: SdoConnection, first: u64, last: u64) {
        let mut accesses = self.accesses();
        let ranges = accesses.ranges.entry(connection).or_default();
        // A replay loop sees the same frames again.
        let known = ranges.len();
        let end = ranges.entry(first).or_insert(last);
        *end = last.max(*end);
        let new = ranges.len() > known;
        if ranges.len() > MAX_ACCESSES {
            ranges.pop_first();
        }
        accesses.added = accesses.added.wrapping_add(new.into());
    }

    fn blocks(&self) -> MutexGuard<'_, HashMap<(Network, NodeId), Blocks>> {
        self.blocks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn block(&self, network: Network, node: NodeId, sequence: u64) -> Block {
        self.blocks()
            .get(&(network, node))
            .map_or(Block::Outside, |blocks| blocks.at(sequence))
    }
}

/// A block transfer in progress.
#[derive(Clone, Copy, Debug)]
struct Running {
    start: u64,
    last: u64,
    time: EventTimestamp,
    /// Endpoint that receives the data and is the one to confirm its end.
    receiver: Side,
}

/// Evidence on one channel.
#[derive(Debug, Default)]
struct Watch {
    heartbeats: HashMap<NodeId, Heartbeat>,
    /// Object of the last request to each node.
    requests: HashMap<NodeId, Object>,
    running: HashMap<NodeId, Running>,
    /// First frame of the last SDO access to each node and the time of its
    /// latest one.
    accesses: HashMap<NodeId, (u64, EventTimestamp)>,
}

impl Watch {
    /// Assigns an SDO frame to the access that it starts or continues.
    fn follow_access(
        &mut self,
        networks: &Networks,
        (node, side): (NodeId, Side),
        event: &Observed<CanFrame>,
    ) {
        let now = event.timestamp;
        // The data frames of a block have no command.
        let in_block = self
            .running
            .get(&node)
            .is_some_and(|running| !silent(running.time, now));
        let starts = side == Side::Client
            && !in_block
            && match event.value.data()[0] {
                0x20..=0x5f => true,
                command => block_receiver(side, command).is_some(),
            };
        let first = match self.accesses.get(&node) {
            _ if starts => event.id.sequence,
            Some((first, before)) if !silent(*before, now) => *first,
            _ => {
                self.accesses.remove(&node);
                return;
            }
        };
        self.accesses.insert(node, (first, now));
        let connection = (event.id.source, event.channel, node);
        networks.extend_access(connection, first, event.id.sequence);
    }
}

/// Finds CANopen channels and block transfers in the ordered frames of one
/// capture or replay. Call it before views can see the frames.
#[derive(Debug, Default)]
pub struct Recognizer {
    watched: HashMap<Network, Watch>,
}

impl Recognizer {
    /// Consumes ordered frames and reports to `networks`.
    pub fn observe(&mut self, networks: &Networks, events: &[Observed<CanFrame>]) {
        for event in events {
            let id = event.value.id();
            if !id.is_extended()
                && matches!(id.raw(), 0x581..=0x5ff | 0x601..=0x67f | 0x701..=0x77f)
            {
                self.observe_one(networks, event);
            }
        }
    }

    /// Frames are missing here or the position jumped: nothing continues.
    pub fn interrupt(&mut self, networks: &Networks) {
        for (network, watch) in &mut self.watched {
            for (node, running) in watch.running.drain() {
                end(networks, (*network, node), running.start, running.last);
            }
            watch.heartbeats.clear();
            watch.requests.clear();
            watch.accesses.clear();
        }
    }

    fn observe_one(&mut self, networks: &Networks, event: &Observed<CanFrame>) {
        let network = (event.id.source, event.channel);
        if !self.watched.contains_key(&network) && self.watched.len() >= MAX_WATCHED {
            return;
        }
        let watch = self.watched.entry(network).or_default();
        if let Ok(Some(canopen::Message::Heartbeat(node, state))) = canopen::decode(&event.value) {
            let before = watch.heartbeats.insert(node, state);
            if state != Heartbeat::BootUp
                && before.is_some_and(|before| before == state || before == Heartbeat::BootUp)
            {
                networks.add(network);
            }
            return;
        }
        let Some((node, side)) = sdo::endpoint(&event.value) else {
            return;
        };
        if event.value.data_len() != 8 {
            return;
        }
        watch.follow_access(networks, (node, side), event);
        let command = event.value.data()[0];
        let sequence = event.id.sequence;
        if let Some(running) = watch.running.get_mut(&node) {
            if silent(running.time, event.timestamp) {
                end(networks, (network, node), running.start, running.last);
                watch.running.remove(&node);
            } else {
                running.last = sequence;
                running.time = event.timestamp;
                // A data frame counts from 1, so 0x80 is always an abort.
                if command == 0x80 || (command == 0xa1 && side == running.receiver) {
                    end(networks, (network, node), running.start, sequence);
                    watch.running.remove(&node);
                }
                return;
            }
        }
        if let Some(receiver) = block_receiver(side, command) {
            watch.requests.remove(&node);
            watch.running.insert(
                node,
                Running {
                    start: sequence,
                    last: sequence,
                    time: event.timestamp,
                    receiver,
                },
            );
            let mut blocks = networks.blocks();
            blocks.entry((network, node)).or_default().start(sequence);
            return;
        }
        let Ok(Some(frame)) = sdo::decode(&event.value) else {
            return;
        };
        match (side, frame.message) {
            (
                Side::Client,
                sdo::Message::UploadRequest(object) | sdo::Message::DownloadRequest(object, _),
            ) => {
                watch.requests.insert(node, object);
            }
            (
                Side::Server,
                sdo::Message::UploadResponse(object, _)
                | sdo::Message::DownloadResponse(object)
                | sdo::Message::Abort(object, _),
            ) if watch.requests.remove(&node) == Some(object) => networks.add(network),
            _ => {}
        }
    }
}

fn end(networks: &Networks, key: (Network, NodeId), start: u64, last: u64) {
    if let Some(end) = networks
        .blocks()
        .get_mut(&key)
        .and_then(|blocks| blocks.ranges.get_mut(&start))
    {
        *end = last;
    }
}

/// Whether a block transfer cannot continue after this pause.
pub(crate) fn silent(before: EventTimestamp, now: EventTimestamp) -> bool {
    let resolution = now.resolution;
    now.delta_ticks(before).is_none_or(|ticks| {
        let ns = ticks.saturating_mul(i128::from(resolution.numerator_ns()))
            / i128::from(resolution.denominator());
        !(0..=BLOCK_TIMEOUT_NS).contains(&ns)
    })
}

/// Whether a client starts a block transfer with this command, and who will
/// receive the data.
pub(crate) fn block_receiver(side: Side, command: u8) -> Option<Side> {
    match (side, command & 0xe3) {
        (Side::Client, 0xc0 | 0xc2) => Some(Side::Server),
        (Side::Client, 0xa0) => Some(Side::Client),
        _ => None,
    }
}

/// Describes CANopen frames on the usual identifiers of the predefined
/// connection set.
pub struct CanopenObserver<'a>(pub Option<&'a Networks>);

impl<'a> Observer<'a> for CanopenObserver<'_> {
    fn info(&self) -> Info<'a> {
        Info {
            id: Canopen::MANIFEST.id,
            title: "CANopen",
            description: "NMT, heartbeat, EMCY, SDO and PDO on their usual IDs, on channels where \
                          CANopen was recognized.",
        }
    }

    fn observe(&self, event: &Observed<CanFrame>) -> Option<Meaning<'a>> {
        self.message(event).map(meaning)
    }

    fn detail(&self, event: &Observed<CanFrame>) -> Option<String> {
        match self.message(event)? {
            Message::Network(canopen::Message::Emergency(_, emergency)) => Some(format!(
                "0x{:04X} {} · error register 0x{:02X}: {}",
                emergency.code,
                emergency_description(emergency.code),
                emergency.register,
                error_register_text(emergency.register)
            )),
            Message::Sdo(frame) => match frame.message {
                sdo::Message::Abort(_, code) => Some(format!(
                    "0x{code:08X} {}",
                    sdo::abort_description(code).unwrap_or("Unknown abort code")
                )),
                sdo::Message::UploadResponse(_, mode) | sdo::Message::DownloadRequest(_, mode) => {
                    transferred(mode)
                }
                _ => None,
            },
            _ => None,
        }
    }
}

/// A recognized frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Message {
    Network(canopen::Message),
    Sync,
    Time,
    /// Node and slot, alternating TPDO and RPDO.
    Pdo(u8, usize),
    Sdo(sdo::Frame),
    /// Part of a block transfer.
    SdoBlock(NodeId),
}

impl CanopenObserver<'_> {
    fn message(&self, event: &Observed<CanFrame>) -> Option<Message> {
        let networks = self.0?;
        let frame = &event.value;
        let flags = frame.flags();
        if frame.id().is_extended() || flags.format != CanFormat::Classic || flags.remote {
            return None;
        }
        let network = (event.id.source, event.channel);
        // CANopen assigns nothing above 0x77F.
        if frame.id().raw() > 0x77f || !networks.contains(network) {
            return None;
        }
        let raw = frame.id().raw();
        match raw {
            0x080 if frame.data_len() <= 1 => Some(Message::Sync),
            0x100 if frame.data_len() == 6 => Some(Message::Time),
            0x581..=0x67f => {
                let (node, _) = sdo::endpoint(frame)?;
                let block = networks.block(network, node, event.id.sequence);
                match sdo::decode(frame) {
                    // Always an abort, see `Recognizer`.
                    Ok(Some(
                        abort @ sdo::Frame {
                            message: sdo::Message::Abort(..),
                            ..
                        },
                    )) => Some(Message::Sdo(abort)),
                    Ok(Some(frame)) if block == Block::Outside => Some(Message::Sdo(frame)),
                    Err(_) if block == Block::Outside => None,
                    _ => Some(Message::SdoBlock(node)),
                }
            }
            _ => default_pdo(raw)
                .map(|(node, slot)| Message::Pdo(node as u8 + 1, slot))
                .or_else(|| canopen::decode(frame).ok().flatten().map(Message::Network)),
        }
    }
}

fn meaning<'a>(message: Message) -> Meaning<'a> {
    let (name, role, status, symbol) = match message {
        Message::Network(message) => network_meaning(message),
        Message::Sync => (
            Name::new("SYNC"),
            Role::Control,
            Status::Neutral,
            Some(Symbol::Clock),
        ),
        Message::Time => (
            Name::new("TIME"),
            Role::Control,
            Status::Neutral,
            Some(Symbol::Clock),
        ),
        Message::Pdo(node, slot) => {
            let kind = if slot % 2 == 0 { "TPDO" } else { "RPDO" };
            let name = Name::format(format_args!("Node {node} {kind}{}", slot / 2 + 1));
            (name, Role::Data, Status::Neutral, None)
        }
        Message::Sdo(frame) => sdo_meaning(frame),
        Message::SdoBlock(node) => {
            let name = Name::format(format_args!("Node {} SDO block transfer", node.get()));
            (name, Role::Transport, Status::Neutral, None)
        }
    };
    Meaning {
        name,
        role,
        status,
        symbol,
    }
}

type Parts<'a> = (Name<'a>, Role, Status, Option<Symbol>);

fn network_meaning<'a>(message: canopen::Message) -> Parts<'a> {
    match message {
        canopen::Message::Heartbeat(node, state) => {
            let state = match state {
                Heartbeat::BootUp => "boot-up",
                Heartbeat::Stopped => "heartbeat Stopped",
                Heartbeat::Operational => "heartbeat Operational",
                Heartbeat::PreOperational => "heartbeat Pre-operational",
            };
            let name = Name::format(format_args!("Node {} {state}", node.get()));
            (name, Role::Control, Status::Neutral, Some(Symbol::Pulse))
        }
        canopen::Message::Nmt(target, command) => {
            let command = match command {
                NmtCommand::Start => "Start",
                NmtCommand::Stop => "Stop",
                NmtCommand::EnterPreOperational => "Enter pre-operational",
                NmtCommand::ResetNode => "Reset node",
                NmtCommand::ResetCommunication => "Reset communication",
            };
            let name = match target {
                NmtTarget::All => Name::format(format_args!("NMT {command} (all nodes)")),
                NmtTarget::Node(node) => {
                    Name::format(format_args!("NMT {command} (node {})", node.get()))
                }
            };
            (name, Role::Control, Status::Neutral, Some(Symbol::Power))
        }
        canopen::Message::Emergency(node, emergency) => {
            let node = node.get();
            // Codes 0x00xx report that an error is gone.
            if emergency.code < 0x100 {
                let name = Name::format(format_args!("Node {node} EMCY error reset"));
                (name, Role::Control, Status::Good, None)
            } else {
                let name = Name::format(format_args!("Node {node} EMCY {:04X}", emergency.code));
                (name, Role::Control, Status::Bad, None)
            }
        }
    }
}

fn sdo_meaning<'a>(frame: sdo::Frame) -> Parts<'a> {
    let node = frame.node.get();
    let named = |what: &str, object: Object, end: &str| {
        Name::format(format_args!(
            "Node {node} SDO {what} {:04X}:{:02X}{end}",
            object.index, object.subindex
        ))
    };
    let (name, role, status) = match frame.message {
        sdo::Message::UploadRequest(object) => (
            named("read", object, " request"),
            Role::Request,
            Status::Neutral,
        ),
        sdo::Message::DownloadRequest(object, _) => (
            named("write", object, " request"),
            Role::Request,
            Status::Neutral,
        ),
        sdo::Message::UploadResponse(object, _) => (
            named("read", object, " response"),
            Role::Response,
            Status::Good,
        ),
        sdo::Message::DownloadResponse(object) => (
            named("write", object, " response"),
            Role::Response,
            Status::Good,
        ),
        sdo::Message::Abort(object, _) => {
            // The client can abort too.
            let role = match frame.side {
                Side::Server => Role::Response,
                Side::Client => Role::Control,
            };
            (named("abort", object, ""), role, Status::Bad)
        }
        sdo::Message::UploadSegmentRequest(_)
        | sdo::Message::DownloadSegmentResponse(_)
        | sdo::Message::Segment { .. }
        | sdo::Message::Unsupported(_) => (
            Name::format(format_args!("Node {node} SDO segment")),
            Role::Transport,
            Status::Neutral,
        ),
    };
    (name, role, status, None)
}

/// Value of an expedited transfer, or the length that will follow.
fn transferred(mode: Mode) -> Option<String> {
    match mode {
        Mode::Expedited { bytes, size } => {
            let size = usize::from(size.unwrap_or(4)).min(4);
            let hex: Vec<_> = bytes[..size]
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect();
            Some(format!("Data {}", hex.join(" ")))
        }
        Mode::Segmented(size) => size.map(|size| format!("{size} bytes follow")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{EventDirection, RawEventId},
        time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
    };

    /// Frames 10 ms apart, numbered by their position.
    fn frames(frames: &[(u16, &[u8])]) -> Vec<Observed<CanFrame>> {
        frames
            .iter()
            .zip(0..)
            .map(|((id, data), sequence)| at(sequence, sequence * 10, *id, data))
            .collect()
    }

    fn at(sequence: u64, ms: u64, id: u16, data: &[u8]) -> Observed<CanFrame> {
        let id = CanId::standard(id).unwrap();
        let flags = CanFrameFlags::CLASSIC;
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(1),
            timestamp: EventTimestamp::new(
                ms,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(id, flags, data.len() as u8, data).unwrap(),
        }
    }

    fn recognized(events: &[Observed<CanFrame>]) -> Networks {
        let networks = Networks::default();
        Recognizer::default().observe(&networks, events);
        networks
    }

    /// Name and status of each frame, or nothing.
    fn names(events: &[Observed<CanFrame>]) -> Vec<Option<(String, Status)>> {
        let networks = recognized(events);
        let observer = CanopenObserver(Some(&networks));
        let look = |event| {
            let meaning = observer.observe(event)?;
            Some((meaning.name.to_string(), meaning.status))
        };
        events.iter().map(look).collect()
    }

    const READ: (u16, &[u8]) = (0x605, &[0x40, 0x18, 0x10, 1, 0, 0, 0, 0]);
    const ANSWER: (u16, &[u8]) = (0x585, &[0x43, 0x18, 0x10, 1, 0x4f, 1, 0, 0]);
    const OPERATIONAL: (u16, &[u8]) = (0x705, &[5]);

    #[test]
    fn an_sdo_access_has_all_its_frames() {
        let mut events = frames(&[
            // An answer without its request.
            ANSWER,
            READ,
            ANSWER,
            // Another node in between has its own connection.
            (0x606, &[0x40, 0, 0x10, 0, 0, 0, 0, 0]),
            // Read in segments.
            (0x605, &[0x40, 8, 0x10, 0, 0, 0, 0, 0]),
            (0x586, &[0x43, 0, 0x10, 0, 0, 0, 0, 0]),
            (0x585, &[0x41, 8, 0x10, 0, 9, 0, 0, 0]),
            (0x605, &[0x60, 0, 0, 0, 0, 0, 0, 0]),
            (0x585, &[0, 1, 2, 3, 4, 5, 6, 7]),
            // Block download; the first data frame looks like a request.
            (0x605, &[0xc2, 0, 0x20, 1, 9, 0, 0, 0]),
            (0x585, &[0xa0, 0, 0x20, 1, 0x7f, 0, 0, 0]),
            (0x605, &[0x40, 1, 2, 3, 4, 5, 6, 7]),
            (0x585, &[0xa2, 1, 0x7f, 0, 0, 0, 0, 0]),
            (0x605, &[0xd5, 0, 0, 0, 0, 0, 0, 0]),
            (0x585, &[0xa1, 0, 0, 0, 0, 0, 0, 0]),
            READ,
        ]);
        // Long after the request nothing belongs to it.
        events.push(at(16, 60_000, ANSWER.0, ANSWER.1));
        let networks = recognized(&events);
        let mut accesses = networks.sdo_accesses();
        accesses.sort_unstable_by_key(|((_, _, node), _)| node.get());
        let ranges: Vec<_> = accesses.into_iter().map(|(_, ranges)| ranges).collect();
        let five = vec![(1, 2), (4, 8), (9, 14), (15, 15)];
        assert_eq!(ranges, [five.clone(), vec![(3, 5)]]);
        assert_eq!(networks.sdo_revision(), 5);

        // The same frames again, and a gap in the middle of an access.
        let mut recognizer = Recognizer::default();
        recognizer.observe(&networks, &events[..5]);
        recognizer.interrupt(&networks);
        recognizer.observe(&networks, &events[6..8]);
        let of_five = |networks: &Networks| {
            let mut accesses = networks.sdo_accesses().into_iter();
            accesses
                .find(|((_, _, node), _)| node.get() == 5)
                .unwrap()
                .1
        };
        assert_eq!(of_five(&networks), five);
        // Without evidence of CANopen the frames can be anything.
        let alone = recognized(&frames(&[READ]));
        assert!(alone.sdo_accesses().is_empty() && alone.sdo_revision() == 1);
    }

    #[test]
    fn an_sdo_answer_is_good_and_an_abort_is_bad() {
        let events = frames(&[
            READ,
            ANSWER,
            (0x605, &[0x2b, 0x17, 0x10, 0, 0xe8, 3, 0, 0]),
            (0x585, &[0x60, 0x17, 0x10, 0, 0, 0, 0, 0]),
            (0x605, &[0x40, 0, 0x20, 0, 0, 0, 0, 0]),
            (0x585, &[0x80, 0, 0x20, 0, 0, 0, 2, 6]),
        ]);
        let expected = [
            ("Node 5 SDO read 1018:01 request", Status::Neutral),
            ("Node 5 SDO read 1018:01 response", Status::Good),
            ("Node 5 SDO write 1017:00 request", Status::Neutral),
            ("Node 5 SDO write 1017:00 response", Status::Good),
            ("Node 5 SDO read 2000:00 request", Status::Neutral),
            ("Node 5 SDO abort 2000:00", Status::Bad),
        ];
        let expected = expected.map(|(name, status)| Some((name.to_owned(), status)));
        assert_eq!(names(&events), expected);

        let networks = recognized(&events);
        let observer = CanopenObserver(Some(&networks));
        let details: Vec<_> = events.iter().map(|event| observer.detail(event)).collect();
        assert_eq!(details[0], None);
        assert_eq!(details[1].as_deref(), Some("Data 4F 01 00 00"));
        assert_eq!(details[2].as_deref(), Some("Data E8 03"));
        assert_eq!(
            details[5].as_deref(),
            Some("0x06020000 Object does not exist")
        );
    }

    #[test]
    fn frames_are_named_only_with_evidence_of_canopen() {
        let pdo: (u16, &[u8]) = (0x185, &[1, 2]);
        for unproven in [
            // An ordinary message with a counter or a constant zero.
            vec![pdo, (0x705, &[4]), (0x705, &[5])],
            vec![pdo, (0x705, &[0]), (0x705, &[0]), (0x705, &[0])],
            vec![pdo, OPERATIONAL],
            // An answer to another object, and one without a request.
            vec![pdo, READ, (0x585, &[0x43, 0x18, 0x10, 2, 0, 0, 0, 0])],
            vec![pdo, ANSWER],
        ] {
            assert!(
                names(&frames(&unproven)).iter().all(Option::is_none),
                "{unproven:?}"
            );
        }
        for proven in [
            vec![pdo, OPERATIONAL, OPERATIONAL],
            vec![pdo, (0x705, &[0]), (0x705, &[127])],
            vec![pdo, READ, ANSWER],
        ] {
            let names = names(&frames(&proven));
            assert_eq!(
                names[0].as_ref().unwrap().0,
                "Node 5 TPDO1",
                "earlier frames too"
            );
        }
    }

    #[test]
    fn evidence_counts_for_its_channel_only() {
        let events = frames(&[READ, ANSWER]);
        let networks = recognized(&events);
        assert_eq!(networks.revision(), 1);
        let mut other = events[1];
        other.channel = ChannelId::new(2);
        let observer = CanopenObserver(Some(&networks));
        assert!(observer.observe(&other).is_none());
        assert!(CanopenObserver(None).observe(&events[1]).is_none());
    }

    #[test]
    fn network_messages_have_names() {
        let events = frames(&[
            OPERATIONAL,
            OPERATIONAL,
            (0x000, &[1, 0]),
            (0x000, &[129, 5]),
            (0x080, &[]),
            (0x100, &[0; 6]),
            (0x085, &[0x30, 0x81, 0x11, 0, 0, 0, 0, 0]),
            (0x085, &[0; 8]),
            (0x505, &[1]),
            // Not CANopen: a free ID, wrong lengths.
            (0x7ff, &[1]),
            (0x100, &[1]),
            (0x605, &[0x40, 0x18, 0x10]),
        ]);
        let expected = [
            Some(("Node 5 heartbeat Operational", Status::Neutral)),
            Some(("Node 5 heartbeat Operational", Status::Neutral)),
            Some(("NMT Start (all nodes)", Status::Neutral)),
            Some(("NMT Reset node (node 5)", Status::Neutral)),
            Some(("SYNC", Status::Neutral)),
            Some(("TIME", Status::Neutral)),
            Some(("Node 5 EMCY 8130", Status::Bad)),
            Some(("Node 5 EMCY error reset", Status::Good)),
            Some(("Node 5 RPDO4", Status::Neutral)),
            None,
            None,
            None,
        ];
        let expected = expected.map(|found| found.map(|(name, status)| (name.to_owned(), status)));
        assert_eq!(names(&events), expected);
        let networks = recognized(&events);
        assert_eq!(
            CanopenObserver(Some(&networks)).detail(&events[6]).as_deref(),
            Some("0x8130 Life guard or heartbeat error · error register 0x11: generic, communication")
        );
    }

    /// Data frames of a block start with a counter, which looks like a command.
    #[test]
    fn block_data_is_not_taken_for_an_answer() {
        let events = frames(&[
            READ,
            ANSWER,
            // Block download of the client; its data counts 0x40 and 0x41.
            (0x605, &[0xc2, 0, 0x1f, 1, 9, 0, 0, 0]),
            (0x585, &[0xa0, 0, 0x1f, 1, 127, 0, 0, 0]),
            (0x605, &[0x40, 0, 0x20, 0, 0, 0, 0, 0]),
            (0x605, &[0xa1, 1, 2, 3, 4, 5, 6, 7]),
            (0x585, &[0xa1, 0, 0, 0, 0, 0, 0, 0]),
            READ,
            ANSWER,
            // Block upload, ended by an abort.
            (0x605, &[0xa4, 0, 0x1f, 1, 127, 0, 0, 0]),
            (0x585, &[0x60, 0, 0x20, 0, 0, 0, 0, 0]),
            (0x605, &[0x80, 0, 0x1f, 1, 0, 0, 4, 5]),
            READ,
        ]);
        let names: Vec<_> = names(&events)
            .into_iter()
            .map(|found| found.map(|(name, _)| name))
            .collect();
        let block = Some("Node 5 SDO block transfer".to_owned());
        assert!(names[2..=6].iter().all(|name| *name == block), "{names:?}");
        assert_eq!(
            names[8].as_deref(),
            Some("Node 5 SDO read 1018:01 response")
        );
        assert!(names[9..=10].iter().all(|name| *name == block), "{names:?}");
        assert_eq!(names[11].as_deref(), Some("Node 5 SDO abort 1F00:01"));
        assert_eq!(
            names[12].as_deref(),
            Some("Node 5 SDO read 1018:01 request")
        );
    }

    #[test]
    fn an_abandoned_block_transfer_ends_after_silence_or_a_gap() {
        let start = at(0, 0, 0x605, &[0xc2, 0, 0x1f, 1, 9, 0, 0, 0]);
        let request = |sequence, ms| at(sequence, ms, READ.0, READ.1);
        let answer = |sequence, ms| at(sequence, ms, ANSWER.0, ANSWER.1);
        let status = |networks: &Networks, event| {
            CanopenObserver(Some(networks))
                .observe(event)
                .map(|meaning| meaning.status)
        };

        let networks = Networks::default();
        let mut recognizer = Recognizer::default();
        let late = [start, request(1, 6000), answer(2, 6010)];
        recognizer.observe(&networks, &late);
        assert_eq!(status(&networks, &late[2]), Some(Status::Good));

        let networks = Networks::default();
        let mut recognizer = Recognizer::default();
        recognizer.observe(&networks, &[start]);
        recognizer.interrupt(&networks);
        let soon = [request(1, 10), answer(2, 20)];
        recognizer.observe(&networks, &soon);
        assert_eq!(status(&networks, &soon[1]), Some(Status::Good));
    }

    #[test]
    fn old_block_transfers_are_forgotten_without_guessing() {
        let mut blocks = Blocks::default();
        for start in 0..=MAX_BLOCKS as u64 {
            blocks.start(start * 10);
            blocks.ranges.insert(start * 10, start * 10 + 5);
        }
        assert_eq!(blocks.ranges.len(), MAX_BLOCKS);
        assert_eq!(blocks.at(3), Block::Forgotten);
        assert_eq!(blocks.at(7), Block::Outside);
        assert_eq!(blocks.at(12), Block::Inside);
    }
}
