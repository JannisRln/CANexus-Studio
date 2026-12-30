//! Reassembled J1939 messages in the ordinary Trace (DEV-046, REQ-J1939-008).
//!
//! The capture or replay worker feeds the frames of the transport protocol
//! (BAM and RTS/CTS) to one passive Core monitor per route. Each finished
//! transfer is linked to exactly the frames it consisted of. The frames in the
//! Trace history stay unchanged and no row is added: a view looks up the links
//! of a frame while drawing or filtering it.
//!
//! Only the last frame of a complete transfer takes the name and the signals
//! of the message. The earlier frames were stored, and possibly filtered,
//! before the message was known.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use canexus_core::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, Observed, RawEventId},
    protocol_plugin::j1939::{
        route::Route, Error, FrameRole, Header, Incomplete, Interruption, Message, Monitor,
        Outcome, Pgn, Transport,
    },
    SourceId,
};
use canexus_plugin_canopen::observer::{Networks, Recognizer};
use eframe::egui;

use crate::{
    dbc_library::{DbcEntry, DbcMessageRef, DbcSlot},
    j1939_frames,
    trace_format::ViewContext,
    trace_signals::{self, FrameSignals},
};

/// Most frames linked to a transfer; the oldest transfers are dropped first.
/// Needs about 20 MiB when full.
const MAX_LINKED_FRAMES: usize = 262_144;
/// Most source and channel pairs observed at once. Only imported recordings
/// can have more than the eight channels of a capture.
const MAX_ROUTES: usize = 256;
/// Most transfers in progress on one route, one per pair of sender and
/// destination. Further ones are not assigned.
const MAX_ACTIVE: usize = 254;
/// Payload bytes per line in the Inspector.
const LINE_BYTES: usize = 8;

/// Whether `event` belongs to the J1939 transport protocol by its identifier.
fn is_transport(event: &Observed<CanFrame>) -> bool {
    let flags = event.value.flags();
    is_transport_id(event.value.id()) && flags.format == CanFormat::Classic && !flags.remote
}

/// TP.CM (PGN 0xEC00) or TP.DT (PGN 0xEB00) on data page 0.
fn is_transport_id(id: CanId) -> bool {
    id.is_extended() && matches!((id.raw() >> 16) & 0x3FF, 0xEB | 0xEC)
}

/// How a transfer ended.
#[derive(Debug, Eq, PartialEq)]
enum End {
    /// Sequence of the last frame and the whole payload.
    Complete { last: u64, payload: Arc<[u8]> },
    Incomplete {
        received: usize,
        reason: Interruption,
    },
}

/// Finished transfer with its source frames.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Transfer {
    source: SourceId,
    channel: ChannelId,
    pgn: Pgn,
    sender: u8,
    destination: u8,
    length: usize,
    transport: Transport,
    end: End,
    /// Payload of the transfer of the same message before this one, if no
    /// message between them is missing.
    previous: Option<Arc<[u8]>>,
}

/// Source, channel, group, sender and destination of a message.
type Identity = (SourceId, ChannelId, Pgn, u8, u8);

impl Transfer {
    fn complete(source: SourceId, message: Message<'_>) -> Option<Self> {
        Some(Self {
            source,
            channel: message.channel,
            pgn: message.pgn,
            sender: message.source,
            destination: message.destination.unwrap_or(u8::MAX),
            length: message.payload.len(),
            transport: *message.transport?,
            end: End::Complete {
                last: message.last.id.sequence,
                payload: message.payload.into_owned().into(),
            },
            previous: None,
        })
    }

    fn incomplete(source: SourceId, channel: ChannelId, transfer: &Incomplete) -> Self {
        Self {
            source,
            channel,
            pgn: transfer.pgn,
            sender: transfer.source,
            destination: transfer.destination,
            length: transfer.length,
            transport: transfer.transport.clone(),
            end: End::Incomplete {
                received: transfer.received,
                reason: transfer.reason,
            },
            previous: None,
        }
    }

    /// Sequences of the linked frames. The last frame of a complete transfer
    /// is linked even when the frame list was full before.
    fn sequences(&self) -> impl Iterator<Item = u64> + '_ {
        let last = match &self.end {
            End::Complete { last, .. } if self.transport.omitted > 0 => Some(*last),
            _ => None,
        };
        let frames = self.transport.frames.iter().map(|frame| frame.sequence);
        frames.chain(last)
    }

    /// The linked frames.
    pub(crate) fn frames(&self) -> impl Iterator<Item = (RawEventId, ChannelId)> + '_ {
        let source = self.source;
        self.sequences()
            .map(move |sequence| (RawEventId { source, sequence }, self.channel))
    }

    /// The payload when `event` is the last frame of the complete transfer.
    pub(crate) fn completed_by(&self, event: &Observed<CanFrame>) -> Option<&[u8]> {
        match &self.end {
            End::Complete { last, payload } if *last == event.id.sequence => Some(payload),
            _ => None,
        }
    }

    /// The whole payload of a complete transfer.
    pub(crate) fn payload(&self) -> Option<&[u8]> {
        match &self.end {
            End::Complete { payload, .. } => Some(payload),
            End::Incomplete { .. } => None,
        }
    }

    fn identity(&self) -> Identity {
        (
            self.source,
            self.channel,
            self.pgn,
            self.sender,
            self.destination,
        )
    }

    /// Whether both transfers carry the same message between the same nodes.
    pub(crate) fn same_message(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }

    /// The payload of the same message before this one.
    pub(crate) fn previous(&self) -> Option<&[u8]> {
        self.previous.as_deref()
    }

    /// The bytes of the data packet `event` that differ from the same place in
    /// the message before, one bit per byte of the frame. `None` if there is
    /// nothing to compare with.
    pub(crate) fn changed_bytes(&self, event: &Observed<CanFrame>) -> Option<u64> {
        const PACKET_BYTES: usize = 7;
        if (event.value.id().raw() >> 16) & 0xFF != 0xEB {
            return None;
        }
        let (number, data) = event.value.data().split_first()?;
        let start = usize::from(*number).checked_sub(1)? * PACKET_BYTES;
        let (before, length) = (self.previous()?, self.payload()?.len());
        let changed = (start..length)
            .zip(data)
            .filter(|&(place, byte)| before.get(place) != Some(byte))
            // The packet number is the first byte of the frame.
            .fold(0, |changed, (place, _)| changed | 2 << (place - start));
        Some(changed)
    }

    /// The DBC message of the transferred group, by the same rule as for a
    /// single frame ([`trace_signals::find_message`]).
    pub(crate) fn message<'a>(
        &self,
        slots: &'a [DbcSlot],
    ) -> Option<(&'a DbcSlot, &'a DbcMessageRef)> {
        slots
            .iter()
            .filter(|slot| slot.enabled && slot.scope.applies_to(self.channel))
            .find_map(|slot| self.message_in(&slot.entry).map(|message| (slot, message)))
    }

    /// The definition of the transferred group in one DBC.
    pub(crate) fn message_in<'a>(&self, entry: &'a DbcEntry) -> Option<&'a DbcMessageRef> {
        entry.group_match(self.pgn, self.sender).message()
    }

    /// Identifier that stands for the message in a signal binding: that of
    /// `definition` with the sender and destination of this transfer.
    pub(crate) fn can_id(&self, definition: &DbcMessageRef) -> Option<CanId> {
        Header {
            priority: Header::decode(definition.can_id)?.priority,
            pgn: self.pgn,
            source: self.sender,
            destination: self.pgn.is_pdu1().then_some(self.destination),
        }
        .encode()
    }

    pub(crate) fn pgn(&self) -> Pgn {
        self.pgn
    }

    pub(crate) fn channel(&self) -> ChannelId {
        self.channel
    }

    pub(crate) fn sender(&self) -> u8 {
        self.sender
    }

    /// Address of the receiver; 255 for a broadcast.
    pub(crate) fn destination(&self) -> u8 {
        self.destination
    }

    /// One line on the transfer that `event` belongs to.
    pub(crate) fn note(&self, slots: &[DbcSlot], event: &Observed<CanFrame>) -> String {
        let sender = self.sender;
        let group = j1939_frames::group_text(slots, self.channel, self.pgn, sender);
        match &self.end {
            End::Complete { last, .. } if *last == event.id.sequence => format!(
                "{group} from 0x{sender:02X}, {} bytes, complete",
                self.length
            ),
            End::Complete { last, .. } => {
                format!("Part of {group} from 0x{sender:02X}, complete in frame {last}")
            }
            End::Incomplete { received, reason } => format!(
                "Incomplete {group} from 0x{sender:02X}, {received} of {} bytes: {}",
                self.length,
                self.reason_text(*reason, *received)
            ),
        }
    }

    fn reason_text(&self, reason: Interruption, received: usize) -> String {
        match reason {
            Interruption::Timeout if received == self.length => "not acknowledged in time".into(),
            Interruption::Timeout => "the next frame did not arrive in time".into(),
            Interruption::CaptureLoss => "frames were lost during capture".into(),
            Interruption::Fault(Error::Aborted(code)) => format!("aborted with reason {code}"),
            Interruption::Fault(Error::ReplacedTransfer) => {
                "the sender announced another transfer".into()
            }
            Interruption::Fault(Error::InvalidSequence) => "packet missing or out of order".into(),
            Interruption::Fault(_) => "invalid transport frame".into(),
        }
    }
}

type FrameKey = (RawEventId, ChannelId);

/// Whether a monitor decodes `event`: transport frames, address claims, DM1
/// and DM2. Of all other frames only the sender matters.
fn needs_decoding(event: &Observed<CanFrame>) -> bool {
    let flags = event.value.flags();
    flags.format == CanFormat::Classic
        && !flags.remote
        && Header::decode(event.value.id()).is_some_and(|header| {
            matches!(header.pgn.raw(), 0xEB00 | 0xEC00 | 0xEE00 | 0xFECA | 0xFECB)
        })
}

#[derive(Debug, Default)]
struct Links {
    frames: HashMap<FrameKey, Arc<Transfer>>,
    /// Oldest first.
    order: VecDeque<Arc<Transfer>>,
    /// The last frame and the payload that came last for each message of
    /// `order`.
    latest: HashMap<Identity, (u64, Arc<[u8]>)>,
    linked: usize,
    /// Transfers added so far.
    added: u64,
}

/// Finished transfers and J1939 nodes of one capture or replay, shared by its
/// worker and views.
#[derive(Clone, Debug, Default)]
pub(crate) struct TransferLog {
    j1939: Arc<Mutex<Links>>,
    nodes: Nodes,
    pub(crate) uds: crate::uds_capture::Completions,
    /// The channels that carry CANopen.
    pub(crate) canopen: Networks,
    /// Answers of XCP ECUs to CONNECT.
    pub(crate) xcp: crate::xcp_commands::Connections,
    /// What the observers of plugins say about the frames.
    pub(crate) external: crate::external_observers::Externals,
}

impl TransferLog {
    /// Changes when frames that are already stored may get other names.
    pub(crate) fn names_revision(&self) -> u64 {
        self.external
            .revision()
            .wrapping_add(self.canopen.revision())
    }

    fn links(&self) -> MutexGuard<'_, Links> {
        self.j1939.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The finished transfer that `event` belongs to, if it is still linked.
    pub(crate) fn get(&self, event: &Observed<CanFrame>) -> Option<Arc<Transfer>> {
        // Keeps the lock out of the path of all other frames.
        if !is_transport(event) {
            return None;
        }
        self.links().frames.get(&(event.id, event.channel)).cloned()
    }

    /// All finished transfers that are still linked, oldest first.
    pub(crate) fn transfers(&self) -> Vec<Arc<Transfer>> {
        self.links().order.iter().cloned().collect()
    }

    /// Changes when frames that are already stored turn out to belong
    /// together.
    pub(crate) fn relations_revision(&self) -> u64 {
        [
            self.uds.published(),
            self.canopen.revision(),
            self.canopen.sdo_revision(),
            self.xcp.answered(),
        ]
        .into_iter()
        .fold(self.links().added, u64::wrapping_add)
    }

    /// The next transfers have no known transfer before them.
    fn interrupt(&self) {
        self.links().latest.clear();
    }

    fn add(&self, mut transfer: Transfer, limit: usize) {
        let key = |transfer: &Transfer, sequence| {
            let source = transfer.source;
            (RawEventId { source, sequence }, transfer.channel)
        };
        let mut links = self.links();
        let identity = transfer.identity();
        transfer.previous = match &transfer.end {
            End::Complete { last, payload } => {
                let latest = links.latest.insert(identity, (*last, Arc::clone(payload)));
                // A replay can start again with earlier frames.
                latest.filter(|(before, _)| before < last)
            }
            // A message is missing here.
            End::Incomplete { .. } => {
                links.latest.remove(&identity);
                None
            }
        }
        .map(|(_, payload)| payload);
        let transfer = Arc::new(transfer);
        for sequence in transfer.sequences() {
            let key = key(&transfer, sequence);
            links.frames.insert(key, Arc::clone(&transfer));
            links.linked += 1;
        }
        links.order.push_back(transfer);
        links.added = links.added.wrapping_add(1);
        while links.linked > limit {
            let Some(oldest) = links.order.pop_front() else {
                break;
            };
            let identity = oldest.identity();
            if let (Some((_, latest)), End::Complete { payload, .. }) =
                (links.latest.get(&identity), &oldest.end)
            {
                if Arc::ptr_eq(latest, payload) {
                    links.latest.remove(&identity);
                }
            }
            for sequence in oldest.sequences() {
                let key = key(&oldest, sequence);
                links.linked -= 1;
                // A replay loop may have linked the frame again since.
                if links
                    .frames
                    .get(&key)
                    .is_some_and(|found| Arc::ptr_eq(found, &oldest))
                {
                    links.frames.remove(&key);
                }
            }
        }
    }
}

/// The monitors of all routes. The worker writes them once per batch; a view
/// copies the few values it draws.
#[derive(Clone, Default)]
struct Nodes(Arc<Mutex<Vec<Route>>>);

impl std::fmt::Debug for Nodes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nodes").finish_non_exhaustive()
    }
}

impl Nodes {
    fn lock(&self) -> MutexGuard<'_, Vec<Route>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl TransferLog {
    /// Channels with J1939 identifiers, in ascending order.
    pub(crate) fn j1939_channels(&self) -> Vec<ChannelId> {
        let mut channels: Vec<_> = self
            .nodes
            .lock()
            .iter()
            .filter(|route| route.monitor.senders().next().is_some())
            .map(|route| route.channel())
            .collect();
        channels.sort_unstable_by_key(|channel| channel.get());
        channels.dedup();
        channels
    }

    /// Reads the J1939 evidence of `channel`, if it has any. Keep `read`
    /// short, because the capture worker waits for it.
    pub(crate) fn with_nodes<T>(
        &self,
        channel: ChannelId,
        read: impl FnOnce(&Monitor) -> T,
    ) -> Option<T> {
        let routes = self.nodes.lock();
        let route = routes.iter().find(|route| route.channel() == channel)?;
        Some(read(&route.monitor))
    }
}

/// Observes a frame and links the transfers that ended with it.
fn observe_route(route: &mut Route, event: &Observed<CanFrame>, log: &TransferLog) {
    let source = route.source();
    let message = match route.observe(event) {
        Ok(Outcome::Message(message)) => Transfer::complete(source, message),
        _ => None,
    };
    log_interrupted(route, log);
    if let Some(transfer) = message {
        log.add(transfer, MAX_LINKED_FRAMES);
    }
}

fn log_interrupted(route: &Route, log: &TransferLog) {
    for transfer in route.monitor.interrupted() {
        let transfer = Transfer::incomplete(route.source(), route.channel(), transfer);
        log.add(transfer, MAX_LINKED_FRAMES);
    }
}

/// Finds the transfers in the frames of one capture or replay. Runs without a
/// DBC, so one that is loaded later also applies to earlier frames.
#[derive(Default)]
pub(crate) struct TransferCollector {
    log: TransferLog,
    canopen: Recognizer,
    xcp: crate::xcp_commands::Collector,
    /// A route had an unfinished transfer after the last call.
    pending: bool,
    loss: u64,
}

impl TransferCollector {
    pub(crate) fn log(&self) -> &TransferLog {
        &self.log
    }

    /// Consumes ordered frames. Call it before views can see them, because a
    /// running filter evaluates each frame only once.
    pub(crate) fn observe(&mut self, events: &[Observed<CanFrame>]) {
        self.log.external.push(events);
        self.canopen.observe(&self.log.canopen, events);
        self.xcp.observe(&self.log.xcp, events);
        // 11-bit identifiers alone take the lock only while a transfer waits.
        if !self.pending && !events.iter().any(|event| event.value.id().is_extended()) {
            return;
        }
        let mut routes = self.log.nodes.lock();
        for event in events.iter().filter(|event| event.value.id().is_extended()) {
            let index = routes.iter().position(|route| route.matches(event));
            let route = match index {
                Some(index) => &mut routes[index],
                None if routes.len() < MAX_ROUTES => {
                    routes.push(Route::new(event, MAX_ACTIVE));
                    routes.last_mut().expect("just added")
                }
                None => continue,
            };
            if needs_decoding(event) {
                observe_route(route, event, &self.log);
            } else {
                route.monitor.note_traffic(event);
            }
        }
        for route in routes.iter_mut() {
            if route.monitor.pending() == 0 {
                continue;
            }
            if let Some(event) = events.iter().rev().find(|event| route.matches(event)) {
                if route.expire(event.timestamp) {
                    log_interrupted(route, &self.log);
                }
            }
        }
        self.pending = routes.iter().any(|route| route.monitor.pending() != 0);
    }

    /// Reports the cumulative capture loss. When it grew, transfers in
    /// progress are not continued.
    pub(crate) fn note_loss(&mut self, total: u64) {
        if total > self.loss {
            self.loss = total;
            self.note_gap();
        }
    }

    /// Frames are missing at this position.
    pub(crate) fn note_gap(&mut self) {
        self.log.interrupt();
        self.log.external.interrupt();
        self.canopen.interrupt(&self.log.canopen);
        self.xcp.interrupt();
        for route in self.log.nodes.lock().iter_mut() {
            if route.note_loss() {
                log_interrupted(route, &self.log);
            }
        }
    }

    /// Forgets transfers in progress and all nodes after a position jump.
    pub(crate) fn restart(&mut self) {
        self.log.interrupt();
        self.log.external.interrupt();
        self.canopen.interrupt(&self.log.canopen);
        self.xcp.interrupt();
        self.log.nodes.lock().clear();
    }
}

/// Whether an enabled DBC of `channel` declares J1939 messages. Without one
/// nothing says that the channel carries J1939 at all.
pub(crate) fn is_j1939_channel(slots: &[DbcSlot], channel: ChannelId) -> bool {
    slots
        .iter()
        .any(|slot| slot.enabled && slot.scope.applies_to(channel) && slot.entry.is_j1939())
}

/// The transfer to show for `event` on a J1939 channel.
pub(crate) fn shown_transfer(
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> Option<Arc<Transfer>> {
    transfers?
        .get(event)
        .filter(|_| is_j1939_channel(slots, event.channel))
}

/// Whether `event` only transports a part of messages of a J1939 channel, so
/// that its own bytes cannot be compared with those of another frame.
pub(crate) fn transports_message(slots: &[DbcSlot], event: &Observed<CanFrame>) -> bool {
    is_transport(event) && is_j1939_channel(slots, event.channel)
}

/// The transfer that `event` completes; its message gives the frame its name
/// and signals.
pub(crate) fn completed_transfer(
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> Option<Arc<Transfer>> {
    transfers?
        .get(event)
        .filter(|transfer| transfer.completed_by(event).is_some())
}

/// Signals of the message that `event` completes, if a DBC defines it.
pub(crate) fn completed_signals(
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
    limit: usize,
) -> Option<FrameSignals> {
    let transfer = transfers?.get(event)?;
    let payload = transfer.completed_by(event)?;
    match trace_signals::decode_transfer(slots, &transfer, payload, limit) {
        FrameSignals::NoMatch => None,
        decoded => Some(decoded),
    }
}

/// DBC message that names `event`: the reassembled message on the last frame
/// of its transfer, otherwise the message of its own identifier.
pub(crate) fn event_message<'a>(
    slots: &'a [DbcSlot],
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> Option<(&'a DbcSlot, &'a DbcMessageRef)> {
    completed_transfer(transfers, event)
        .and_then(|transfer| transfer.message(slots))
        .or_else(|| trace_signals::find_message(slots, event.channel, event.value.id()))
}

/// Whether `event` shows the signals of the message it completes.
pub(crate) fn shows_message(
    slots: &[DbcSlot],
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> bool {
    transfers
        .and_then(|log| log.get(event))
        .is_some_and(|transfer| {
            transfer.completed_by(event).is_some() && transfer.message(slots).is_some()
        })
}

/// Inspector section of a transport frame on a J1939 channel. Returns the
/// sequence of a source frame that was clicked.
pub(crate) fn inspector_section(
    ui: &mut egui::Ui,
    event: &Observed<CanFrame>,
    view: &ViewContext<'_>,
) -> Option<u64> {
    use canexus_studio::design_system::components as ds;

    let transfers = view.transfers?;
    if !is_transport(event) || !is_j1939_channel(view.dbc, event.channel) {
        return None;
    }
    ui.separator();
    ui.strong("J1939 multi-frame message");
    let Some(transfer) = transfers.get(event) else {
        ui.add(
            egui::Label::new(
                "Not assigned to a finished message: it is still being transferred, its start \
                 was not captured, or it is too old.",
            )
            .wrap(),
        );
        return None;
    };
    ui.add(egui::Label::new(transfer.note(view.dbc, event)).wrap());
    ds::property_grid(ui, "j1939-transfer", |ui| {
        let destination = match transfer.destination {
            u8::MAX => "All".to_owned(),
            address => format!("0x{address:02X}"),
        };
        let transport = if transfer.transport.directed {
            "RTS/CTS"
        } else {
            "BAM"
        };
        for (label, value) in [
            ("PGN", format!("0x{0:04X} ({0})", transfer.pgn.raw())),
            ("Sender", format!("0x{:02X}", transfer.sender)),
            ("Destination", destination),
            ("Transport", transport.to_owned()),
            ("Length", format!("{} bytes", transfer.length)),
            ("Priority", "Not transmitted".to_owned()),
        ] {
            ui.label(label);
            ui.label(value);
            ui.end_row();
        }
    });
    if let End::Complete { payload, .. } = &transfer.end {
        let known = j1939_frames::transferred_section(ui, view.dbc, &transfer, payload);
        if !known || transfer.message(view.dbc).is_some() {
            signals(ui, view.dbc, &transfer, payload);
        }
        ds::tree_branch(ui, "j1939-payload", "Complete payload", |ui| {
            lines(
                ui,
                "payload",
                payload.len().div_ceil(LINE_BYTES),
                |ui, line| {
                    let start = line * LINE_BYTES;
                    let end = payload.len().min(start + LINE_BYTES);
                    ui.monospace(format!(
                        "{start:>4}  {}",
                        view.data_cell(&payload[start..end])
                    ));
                },
            );
        });
    }
    let mut clicked = None;
    let frames = &transfer.transport.frames;
    let title = format!("Source frames ({})", frames.len());
    ds::tree_branch(ui, "j1939-frames", &title, |ui| {
        lines(ui, "frames", frames.len(), |ui, line| {
            let frame = frames[line];
            let role = match frame.role {
                FrameRole::Control => "control",
                FrameRole::Data => "data",
                FrameRole::Superseded => "data, sent again later",
                FrameRole::Rejected => "invalid",
            };
            let text = format!("{} · {role}", frame.sequence);
            if ui
                .selectable_label(frame.sequence == event.id.sequence, text)
                .on_hover_text("Show this frame in Chronological; filters stay unchanged")
                .clicked()
            {
                clicked = Some(frame.sequence);
            }
        });
        if transfer.transport.omitted > 0 {
            ui.label(format!(
                "+{} more frames not listed",
                transfer.transport.omitted
            ));
        }
    });
    clicked
}

/// Reassembled signals as text. They belong to no single CAN identifier, so
/// they cannot be dragged into filters or widgets.
fn signals(ui: &mut egui::Ui, slots: &[DbcSlot], transfer: &Transfer, payload: &[u8]) {
    let limit = trace_signals::MAX_INSPECTOR_SIGNALS;
    let FrameSignals::Matched {
        origin,
        entries,
        truncated,
        ..
    } = trace_signals::decode_transfer(slots, transfer, payload, limit)
    else {
        ui.label("No enabled DBC defines this message for the channel.");
        return;
    };
    ui.label(format!("DBC origin {origin}"));
    if entries.is_empty() {
        ui.label("No active signals");
    }
    for entry in &entries {
        ui.add(egui::Label::new(egui::RichText::new(entry.line()).monospace()).wrap());
    }
    if truncated > 0 {
        ui.label(format!("+{truncated} more signals not shown"));
    }
}

/// Bounded list that draws only its visible lines.
pub(crate) fn lines(
    ui: &mut egui::Ui,
    id: &str,
    count: usize,
    mut draw: impl FnMut(&mut egui::Ui, usize),
) {
    let height = trace_signals::line_height(ui);
    egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(height * 12.0)
        .show_rows(ui, height, count, |ui, visible| {
            for line in visible {
                draw(ui, line);
            }
        });
}

#[cfg(test)]
pub(crate) mod tests;
