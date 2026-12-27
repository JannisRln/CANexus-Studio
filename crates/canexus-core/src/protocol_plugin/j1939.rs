//! Passive SAE J1939-21 Classic CAN analysis, scoped to one capture route.
//!
//! The owner supplies ordered observations, monotonic elapsed time and loss
//! notifications. This module never opens hardware or transmits frames.

pub mod control;
pub mod dbc;
pub mod diagnostics;
pub mod exchange;
pub mod live;
pub mod network;
pub mod request;
pub mod route;
pub mod sim;

use self::{
    network::{Departure, Sender, Senders},
    request::NULL_ADDRESS,
};
use super::{Input, Manifest, ProtocolPlugin, CONTRACT_VERSION};
use crate::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::EventTimestamp,
    SourceId,
};
use std::{borrow::Cow, collections::BTreeMap, time::Duration};

/// Maximum payload of the J1939-21 transport protocol.
pub const MAX_PAYLOAD: usize = 1785;
/// Maximum supported inter-packet silence for passive BAM reassembly.
pub const BAM_TIMEOUT: Duration = Duration::from_millis(750);
/// Passive deadline while waiting for CTS or end-of-message acknowledgement.
pub const CONTROL_TIMEOUT: Duration = Duration::from_millis(1250);
/// Most source frames recorded for one transfer. A complete transfer has at
/// most 255 data frames, but CTS holds and rewinds have no protocol limit.
pub const MAX_TRANSFER_FRAMES: usize = 1024;
pub(crate) const TP_CM: u32 = 0xec00;
pub(crate) const TP_DT: u32 = 0xeb00;
const ADDRESS_CLAIM: u32 = 0xee00;
const REQUEST: u32 = 0xea00;
const DM1: u32 = 0xfeca;
const DM2: u32 = 0xfecb;
const DM3: u32 = 0xfecc;
const DM11: u32 = 0xfed3;
const DM22: u32 = 0xc300;

/// Canonical 18-bit parameter group number (PDU1 excludes destination).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Pgn(u32);

impl Pgn {
    /// Rejects out-of-range and noncanonical PDU1 values.
    pub const fn new(value: u32) -> Option<Self> {
        if value > 0x3ffff || ((value >> 8) & 0xff < 240 && value & 0xff != 0) {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the canonical numerical PGN.
    pub const fn raw(self) -> u32 {
        self.0
    }

    /// Reports whether the PDU format carries a destination address.
    pub const fn is_pdu1(self) -> bool {
        (self.0 >> 8) & 0xff < 240
    }
}

/// Decoded 29-bit arbitration identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub priority: u8,
    pub pgn: Pgn,
    pub source: u8,
    pub destination: Option<u8>,
}

impl Header {
    /// Decodes an extended ID without treating the PDU1 destination as PGN.
    pub fn decode(id: CanId) -> Option<Self> {
        if !id.is_extended() {
            return None;
        }
        let raw = id.raw();
        let mut pgn = (raw >> 8) & 0x3ffff;
        let destination = if (pgn >> 8) & 0xff < 240 {
            let address = pgn as u8;
            pgn &= !0xff;
            Some(address)
        } else {
            None
        };
        Some(Self {
            priority: (raw >> 26) as u8,
            pgn: Pgn(pgn),
            source: raw as u8,
            destination,
        })
    }

    /// Encodes a header without performing or authorizing transmission.
    pub fn encode(self) -> Option<CanId> {
        if self.priority > 7 || self.pgn.is_pdu1() != self.destination.is_some() {
            return None;
        }
        CanId::extended(
            (u32::from(self.priority) << 26)
                | (self.pgn.raw() << 8)
                | (u32::from(self.destination.unwrap_or(0)) << 8)
                | u32::from(self.source),
        )
    }
}

/// Route and resource limits for one independent passive monitor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    pub source: SourceId,
    pub channel: ChannelId,
    /// Maximum simultaneous transfers, shared by BAM and directed sessions.
    pub max_transfers: usize,
}

/// Built-in, read-only J1939 protocol factory.
pub struct J1939;

impl ProtocolPlugin for J1939 {
    const MANIFEST: Manifest = Manifest {
        id: "org.canexus.j1939",
        version: [0, 1, 0],
        contract_version: CONTRACT_VERSION,
        input: Input::CanObservation,
        request_planning: false,
        project_folders: &[],
    };
    type Config = Config;
    type Instance = Monitor;
    type Error = Error;

    fn create(config: Config) -> Result<Monitor, Error> {
        Monitor::new(config)
    }
}

/// Explicit failures; no malformed or incomplete transfer is published.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidLimit,
    NonMonotonicTime,
    StaleObservation,
    InvalidSource,
    InvalidTransport,
    UnsupportedTransport,
    TransferLimit,
    /// A new announcement ended the running transfer and started its own.
    ReplacedTransfer,
    UnexpectedPacket,
    InvalidSequence,
    InvalidPayload,
    UnsupportedConversion,
    InvalidControl,
    Aborted(u8),
}

/// Original observation identity and timestamp; no clock conversion is implied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Provenance {
    pub id: RawEventId,
    pub timestamp: EventTimestamp,
    pub direction: EventDirection,
}

impl From<&Observed<CanFrame>> for Provenance {
    fn from(event: &Observed<CanFrame>) -> Self {
        Self {
            id: event.id,
            timestamp: event.timestamp,
            direction: event.direction,
        }
    }
}

/// What a source frame contributed to a transport transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameRole {
    /// Connection management: announcement, CTS, acknowledgement or abort.
    Control,
    /// Its bytes are part of the payload.
    Data,
    /// Its bytes were requested again by the receiver and replaced.
    Superseded,
    /// It broke the transfer and contributed nothing.
    Rejected,
}

/// Source frame of a transfer on the route of its monitor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransferFrame {
    pub sequence: u64,
    pub role: FrameRole,
}

/// Source frames of one transfer in observation order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Transport {
    /// RTS/CTS between two addresses instead of a broadcast (BAM).
    pub directed: bool,
    /// At most [`MAX_TRANSFER_FRAMES`].
    pub frames: Vec<TransferFrame>,
    /// Further frames that were not recorded.
    pub omitted: usize,
}

impl Transport {
    fn record(&mut self, event: &Observed<CanFrame>, role: FrameRole) {
        if self.frames.len() < MAX_TRANSFER_FRAMES {
            self.frames.push(TransferFrame {
                sequence: event.id.sequence,
                role,
            });
        } else {
            self.omitted += 1;
        }
    }

    /// Marks the data frames after the first `kept` packets as replaced.
    fn supersede(&mut self, kept: usize) {
        self.frames
            .iter_mut()
            .filter(|frame| frame.role == FrameRole::Data)
            .skip(kept)
            .for_each(|frame| frame.role = FrameRole::Superseded);
    }
}

/// Why a transfer ended without a message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Interruption {
    /// The next frame did not arrive in time.
    Timeout,
    /// Capture loss may have hidden frames of the transfer.
    CaptureLoss,
    /// Abort, replacement or protocol violation.
    Fault(Error),
}

/// Transfer that ended without a message. Its bytes are not published.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Incomplete {
    pub pgn: Pgn,
    pub source: u8,
    /// Destination address; 255 for a broadcast.
    pub destination: u8,
    /// Announced payload length.
    pub length: usize,
    /// Payload bytes received in order before the end.
    pub received: usize,
    pub transport: Transport,
    pub reason: Interruption,
}

/// Decoded single-frame or fully reassembled parameter group.
/// Single-frame payloads borrow the input, without heap allocation.
#[derive(Debug, Eq, PartialEq)]
pub struct Message<'a> {
    pub pgn: Pgn,
    pub source: u8,
    pub destination: Option<u8>,
    /// Unknown for transport messages: the original PG priority is not carried by TP.CM.
    pub priority: Option<u8>,
    pub channel: ChannelId,
    pub first: Provenance,
    pub last: Provenance,
    pub payload: Cow<'a, [u8]>,
    /// Source frames of a reassembled message; `None` for a single frame.
    pub transport: Option<Box<Transport>>,
}

impl Message<'_> {
    /// Decodes a global Address Claimed/Cannot Claim NAME as a raw 64-bit value.
    pub fn address_claim(&self) -> Result<Option<u64>, Error> {
        if self.pgn.raw() != ADDRESS_CLAIM {
            return Ok(None);
        }
        if self.destination != Some(255) {
            return Err(Error::InvalidPayload);
        }
        name_bytes(&self.payload).map(|name| Some(name.0))
    }

    /// Decodes the requested canonical PGN; does not issue a request.
    pub fn requested_pgn(&self) -> Result<Option<Pgn>, Error> {
        if self.pgn.raw() != REQUEST {
            return Ok(None);
        }
        request_pgn(&self.payload).map(Some)
    }

    /// Decodes DM1 lamp bytes and modern-format DTC records.
    /// Legacy SPN conversion is explicitly unsupported.
    pub fn dm1(&self) -> Result<Option<Dm1<'_>>, Error> {
        self.diagnostic_list(DM1)
    }

    /// Decodes DM2 previously active DTCs using the same modern record format.
    /// The lamp bytes are preserved as reported, not interpreted as live state.
    pub fn dm2(&self) -> Result<Option<Dm1<'_>>, Error> {
        self.diagnostic_list(DM2)
    }

    fn diagnostic_list(&self, pgn: u32) -> Result<Option<Dm1<'_>>, Error> {
        if self.pgn.raw() != pgn {
            return Ok(None);
        }
        diagnostic_list(&self.payload, self.priority.is_some()).map(Some)
    }
}

/// Decodes lamps and DTC records. A `single` frame fills its unused bytes.
fn diagnostic_list(bytes: &[u8], single: bool) -> Result<Dm1<'_>, Error> {
    let bytes = if single && bytes.len() == 8 {
        if bytes[6..] != [0xff, 0xff] {
            return Err(Error::InvalidPayload);
        }
        &bytes[..6]
    } else {
        bytes
    };
    if bytes.len() < 6 || !(bytes.len() - 2).is_multiple_of(4) {
        return Err(Error::InvalidPayload);
    }
    let mut records = &bytes[2..];
    if records == [0, 0, 0, 0] {
        records = &[];
    }
    for record in records.as_chunks::<4>().0 {
        if record[3] & 0x80 != 0 {
            return Err(Error::UnsupportedConversion);
        }
    }
    Ok(Dm1 {
        lamps: bytes[0],
        flash: bytes[1],
        records,
    })
}

/// Raw lamp and flash encodings, with allocation-free DTC iteration.
#[derive(Debug, Eq, PartialEq)]
pub struct Dm1<'a> {
    pub lamps: u8,
    pub flash: u8,
    records: &'a [u8],
}

impl Dm1<'_> {
    /// Iterates modern-format DTCs. An occurrence value of 127 is unavailable.
    pub fn dtcs(&self) -> impl Iterator<Item = Dtc> + '_ {
        self.records
            .as_chunks::<4>()
            .0
            .iter()
            .map(|record| Dtc::decode(*record))
    }
}

/// Modern SPN conversion method diagnostic trouble code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Dtc {
    pub spn: u32,
    pub fmi: u8,
    pub occurrence_count: Option<u8>,
}

impl Dtc {
    const fn decode(record: [u8; 4]) -> Self {
        Self {
            spn: record[0] as u32 | ((record[1] as u32) << 8) | (((record[2] & 0xe0) as u32) << 11),
            fmi: record[2] & 0x1f,
            occurrence_count: match record[3] & 0x7f {
                127 => None,
                count => Some(count),
            },
        }
    }
}

/// Outcome of an observed frame.
#[derive(Debug, Eq, PartialEq)]
pub enum Outcome<'a> {
    Ignored,
    Pending,
    Message(Message<'a>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Bam,
    AwaitCts,
    Receiving { remaining: u8 },
    AwaitAck,
}

/// J1939-81 NAME, preserving all 64 bits for arbitration and inspection.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Name(pub u64);

impl Name {
    /// Extracts the 21-bit identity number.
    pub const fn identity_number(self) -> u32 {
        (self.0 & 0x1f_ffff) as u32
    }

    /// Extracts the 11-bit manufacturer code.
    pub const fn manufacturer_code(self) -> u16 {
        ((self.0 >> 21) & 0x7ff) as u16
    }

    /// Extracts the ECU instance.
    pub const fn ecu_instance(self) -> u8 {
        ((self.0 >> 32) & 7) as u8
    }

    /// Extracts the function instance.
    pub const fn function_instance(self) -> u8 {
        ((self.0 >> 35) & 31) as u8
    }

    /// Extracts the function identifier.
    pub const fn function(self) -> u8 {
        (self.0 >> 40) as u8
    }

    /// Extracts the vehicle system identifier, excluding the reserved bit.
    pub const fn vehicle_system(self) -> u8 {
        ((self.0 >> 49) & 127) as u8
    }

    /// Extracts the vehicle system instance.
    pub const fn vehicle_system_instance(self) -> u8 {
        ((self.0 >> 56) & 15) as u8
    }

    /// Extracts the industry group.
    pub const fn industry_group(self) -> u8 {
        ((self.0 >> 60) & 7) as u8
    }

    /// Reports whether the ECU is arbitrary-address capable.
    pub const fn arbitrary_address_capable(self) -> bool {
        self.0 >> 63 != 0
    }
}

/// Evidence of a claim, not proof that the ECU is still present.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Claim {
    pub name: Name,
    pub observation: Provenance,
    /// Another NAME was observed at this address since the last loss.
    pub contested: bool,
    /// Capture loss may have hidden a claim or departure.
    pub uncertain: bool,
    /// Address that the same NAME had claimed before.
    pub moved_from: Option<u8>,
}

struct Transfer {
    pgn: Pgn,
    phase: Phase,
    max_block: u8,
    first: Provenance,
    last_time: Duration,
    length: usize,
    next: u16,
    payload: Vec<u8>,
    transport: Transport,
}

impl Transfer {
    fn interrupted(self, key: (u8, u8), reason: Interruption) -> Incomplete {
        Incomplete {
            pgn: self.pgn,
            source: key.0,
            destination: key.1,
            length: self.length,
            received: self.payload.len(),
            transport: self.transport,
            reason,
        }
    }
}

/// Bounded passive monitor; ordinary messages never enter the transfer map.
pub struct Monitor {
    config: Config,
    transfers: BTreeMap<(u8, u8), Transfer>,
    interrupted: Vec<Incomplete>,
    last_time: Duration,
    last_sequence: Option<u64>,
    expired_total: u64,
    claims: [Option<Claim>; 254],
    cannot_claim: Option<Claim>,
    departures: BTreeMap<u8, Departure>,
    senders: Senders,
    diagnostics: diagnostics::Inventory,
}

fn read_pgn(bytes: &[u8]) -> Result<Pgn, Error> {
    Pgn::new(u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16))
        .ok_or(Error::InvalidPayload)
}

/// Decodes the payload of a request, which has exactly three bytes.
fn request_pgn(bytes: &[u8]) -> Result<Pgn, Error> {
    if bytes.len() != 3 {
        return Err(Error::InvalidPayload);
    }
    read_pgn(bytes)
}

/// Decodes a NAME, which has exactly eight bytes.
fn name_bytes(bytes: &[u8]) -> Result<Name, Error> {
    let bytes = bytes.try_into().map_err(|_| Error::InvalidPayload)?;
    Ok(Name(u64::from_le_bytes(bytes)))
}

impl Monitor {
    /// Limits combined active transport state to 254 concurrent sessions.
    pub fn new(config: Config) -> Result<Self, Error> {
        if !(1..=254).contains(&config.max_transfers) {
            return Err(Error::InvalidLimit);
        }
        Ok(Self {
            config,
            transfers: BTreeMap::new(),
            interrupted: Vec::new(),
            last_time: Duration::ZERO,
            last_sequence: None,
            expired_total: 0,
            claims: [None; 254],
            cannot_claim: None,
            departures: BTreeMap::new(),
            senders: Senders::default(),
            diagnostics: diagnostics::Inventory::default(),
        })
    }

    /// Returns the last observed claim at a legal address, including uncertainty.
    pub fn claim(&self, address: u8) -> Option<Claim> {
        self.claims.get(usize::from(address)).copied().flatten()
    }

    /// Iterates occupied address slots in stable ascending address order.
    pub fn claims(&self) -> impl Iterator<Item = (u8, Claim)> + '_ {
        self.claims
            .iter()
            .enumerate()
            .filter_map(|(address, claim)| claim.map(|value| (address as u8, value)))
    }

    /// Last observed Cannot Claim (null address), not an unbounded ECU history.
    pub fn last_cannot_claim(&self) -> Option<Claim> {
        self.cannot_claim
    }

    /// The ECU that last gave up `address`, until another one claims it.
    pub fn departure(&self, address: u8) -> Option<Departure> {
        self.departures.get(&address).copied()
    }

    /// Traffic seen with the source address `address`.
    pub fn sender(&self, address: u8) -> Option<Sender> {
        self.senders.get(address)
    }

    /// Every source address with traffic, in ascending order.
    pub fn senders(&self) -> impl Iterator<Item = (u8, Sender)> + '_ {
        self.senders.iter()
    }

    /// Counts a frame that needs no decoding, instead of
    /// [`observe`](Self::observe). It ends no transfer and has no effect on
    /// the order of observations.
    pub fn note_traffic(&mut self, event: &Observed<CanFrame>) {
        let flags = event.value.flags();
        if event.id.source == self.config.source
            && event.channel == self.config.channel
            && flags.format == CanFormat::Classic
            && !flags.remote
        {
            self.senders.observe(event);
        }
    }

    /// Returns bounded, last-observed diagnostic evidence for this route.
    pub fn diagnostics(&self) -> &diagnostics::Inventory {
        &self.diagnostics
    }

    fn observe_claim(&mut self, source: u8, name: Name, event: &Observed<CanFrame>) {
        // A NAME observed at a new address invalidates its old association.
        let mut moved_from = None;
        for (address, entry) in self.claims.iter_mut().enumerate() {
            if address != usize::from(source) && entry.is_some_and(|claim| claim.name == name) {
                *entry = None;
                let address = address as u8;
                self.diagnostics.invalidate_address(address);
                self.departures.insert(
                    address,
                    Departure {
                        name,
                        moved_to: (source != NULL_ADDRESS).then_some(source),
                        observation: event.into(),
                    },
                );
                moved_from = Some(address);
            }
        }
        let mut claim = Claim {
            name,
            observation: event.into(),
            contested: false,
            uncertain: false,
            moved_from,
        };
        if source == 254 {
            self.cannot_claim = Some(claim);
            return;
        }
        self.departures.remove(&source);
        let slot = &mut self.claims[usize::from(source)];
        if let Some(previous) = slot {
            // A repeated claim is not another move.
            if previous.name == name {
                claim.moved_from = previous.moved_from;
            }
            claim.contested = !previous.uncertain && (previous.contested || previous.name != name);
            if previous.name != name {
                self.diagnostics.invalidate_address(source);
            }
        } else {
            // Earlier diagnostics without a known NAME cannot be attributed
            // retroactively to the newly observed claimant.
            self.diagnostics.invalidate_address(source);
        }
        *slot = Some(claim);
    }

    /// Number of currently buffered transfers.
    pub fn pending(&self) -> usize {
        self.transfers.len()
    }

    /// Transfers that the last call of [`observe`](Self::observe),
    /// [`expire`](Self::expire) or [`note_loss_through`](Self::note_loss_through)
    /// ended without a message.
    pub fn interrupted(&self) -> &[Incomplete] {
        &self.interrupted
    }

    /// Ends an active transfer without a message. `event` is given only when
    /// the ending frame belongs to this transfer.
    fn interrupt(
        &mut self,
        key: (u8, u8),
        reason: Interruption,
        event: Option<(&Observed<CanFrame>, FrameRole)>,
    ) -> bool {
        let Some(mut transfer) = self.transfers.remove(&key) else {
            return false;
        };
        if let Some((event, role)) = event {
            transfer.transport.record(event, role);
        }
        self.interrupted.push(transfer.interrupted(key, reason));
        true
    }

    /// Ends the transfer that `event` violated and returns the error.
    fn reject(&mut self, key: (u8, u8), error: Error, event: &Observed<CanFrame>) -> Error {
        self.interrupt(
            key,
            Interruption::Fault(error),
            Some((event, FrameRole::Rejected)),
        );
        error
    }

    /// Cumulative expired transfers, including expiration during observation.
    pub fn expired_total(&self) -> u64 {
        self.expired_total
    }

    /// Advances elapsed time and returns the number of expired transfers.
    pub fn expire(&mut self, now: Duration) -> Result<usize, Error> {
        self.interrupted.clear();
        self.expire_transfers(now)
    }

    fn expire_transfers(&mut self, now: Duration) -> Result<usize, Error> {
        if now < self.last_time {
            return Err(Error::NonMonotonicTime);
        }
        self.last_time = now;
        let expired = self.transfers.extract_if(.., |_, transfer| {
            let timeout = match transfer.phase {
                Phase::Bam | Phase::Receiving { .. } => BAM_TIMEOUT,
                Phase::AwaitCts | Phase::AwaitAck => CONTROL_TIMEOUT,
            };
            now - transfer.last_time >= timeout
        });
        let before = self.interrupted.len();
        self.interrupted.extend(
            expired.map(|(key, transfer)| transfer.interrupted(key, Interruption::Timeout)),
        );
        let expired = self.interrupted.len() - before;
        self.expired_total = self.expired_total.saturating_add(expired as u64);
        if expired != 0 {
            self.diagnostics.invalidate_all();
        }
        Ok(expired)
    }

    /// Discards all partial data after reported capture loss.
    /// Subsequent observations at or before the loss watermark are rejected.
    pub fn note_loss_through(&mut self, sequence: u64) -> usize {
        self.last_sequence = Some(
            self.last_sequence
                .map_or(sequence, |last| last.max(sequence)),
        );
        self.interrupted.clear();
        let discarded = self.transfers.len();
        self.interrupted.extend(
            std::mem::take(&mut self.transfers)
                .into_iter()
                .map(|(key, transfer)| transfer.interrupted(key, Interruption::CaptureLoss)),
        );
        self.diagnostics.invalidate_all();
        for claim in self.claims.iter_mut().flatten() {
            claim.uncertain = true;
        }
        if let Some(claim) = &mut self.cannot_claim {
            claim.uncertain = true;
        }
        discarded
    }

    /// Consumes one ordered CAN observation on the configured route.
    /// Non-J1939 candidates and foreign routes do not publish messages.
    pub fn observe<'a>(
        &mut self,
        event: &'a Observed<CanFrame>,
        now: Duration,
    ) -> Result<Outcome<'a>, Error> {
        self.interrupted.clear();
        if event.id.source != self.config.source || event.channel != self.config.channel {
            return Ok(Outcome::Ignored);
        }
        if self
            .last_sequence
            .is_some_and(|last| event.id.sequence <= last)
        {
            return Err(Error::StaleObservation);
        }
        self.expire_transfers(now)?;
        self.last_sequence = Some(event.id.sequence);
        if event.value.flags().format != CanFormat::Classic || event.value.flags().remote {
            return Ok(Outcome::Ignored);
        }
        let Some(header) = Header::decode(event.value.id()) else {
            return Ok(Outcome::Ignored);
        };
        // The extended data page and J1939-22 are outside this profile.
        if header.pgn.raw() & 0x20000 != 0 {
            return Ok(Outcome::Ignored);
        }
        self.senders.observe(event);
        if header.source == 255 || (header.source == 254 && header.pgn.raw() != ADDRESS_CLAIM) {
            return Err(Error::InvalidSource);
        }
        let outcome = match header.pgn.raw() {
            TP_CM => self.control(event, header, now),
            TP_DT => self.packet(event, header, now),
            ADDRESS_CLAIM => {
                if header.destination != Some(255) {
                    return Err(Error::InvalidPayload);
                }
                let bytes = event
                    .value
                    .data()
                    .try_into()
                    .map_err(|_| Error::InvalidPayload)?;
                self.observe_claim(header.source, Name(u64::from_le_bytes(bytes)), event);
                Ok(Self::single(event, header))
            }
            _ => Ok(Self::single(event, header)),
        };
        match &outcome {
            Ok(Outcome::Message(message)) => {
                let claim = self.claim(message.source);
                self.diagnostics.observe(message, claim, now);
            }
            Err(_) if matches!(header.pgn.raw(), TP_CM | TP_DT) => {
                // A failed transport might have carried a new diagnostic list.
                self.diagnostics.invalidate_all();
            }
            _ => {}
        }
        outcome
    }

    fn single(event: &Observed<CanFrame>, header: Header) -> Outcome<'_> {
        Outcome::Message(Message {
            pgn: header.pgn,
            source: header.source,
            destination: header.destination,
            priority: Some(header.priority),
            channel: event.channel,
            first: event.into(),
            last: event.into(),
            payload: Cow::Borrowed(event.value.data()),
            transport: None,
        })
    }

    fn control<'a>(
        &mut self,
        event: &'a Observed<CanFrame>,
        header: Header,
        now: Duration,
    ) -> Result<Outcome<'a>, Error> {
        let data = event.value.data();
        let destination = header.destination.ok_or(Error::InvalidTransport)?;
        let forward = (header.source, destination);
        let reverse = (destination, header.source);
        if data.len() != 8 {
            // Which of two opposite transfers it belongs to is unknown.
            for key in [forward, reverse] {
                self.interrupt(key, Interruption::Fault(Error::InvalidTransport), None);
            }
            return Err(Error::InvalidTransport);
        }
        let command = data[0];
        let key = match command {
            0x11 | 0x13 => reverse,
            _ => forward,
        };
        let pgn = read_pgn(&data[5..]).map_err(|error| self.reject(key, error, event))?;
        match command {
            0x10 | 0x20 => self.begin(event, key, pgn, now),
            0x11 => {
                let transfer = self
                    .transfers
                    .get_mut(&key)
                    .ok_or(Error::UnexpectedPacket)?;
                let count = data[1];
                let start = u16::from(data[2]);
                let packets = transfer.length.div_ceil(7) as u16;
                let valid_window = if count == 0 {
                    transfer.phase == Phase::AwaitCts && start == transfer.next
                } else {
                    matches!(transfer.phase, Phase::AwaitCts | Phase::AwaitAck)
                        && (1..=packets).contains(&start)
                        && start <= transfer.next
                        && count <= transfer.max_block
                        && u16::from(count) <= packets + 1 - start
                };
                if transfer.pgn != pgn || data[3..5] != [0xff, 0xff] || !valid_window {
                    return Err(self.reject(key, Error::InvalidControl, event));
                }
                if count != 0 {
                    // An explicit CTS rewind replaces the previously buffered
                    // suffix. Never bridge a gap or concatenate stale bytes.
                    let offset = usize::from(start - 1) * 7;
                    transfer.payload.truncate(offset);
                    transfer.transport.supersede(usize::from(start - 1));
                    transfer.next = start;
                    transfer.phase = Phase::Receiving { remaining: count };
                }
                transfer.last_time = now;
                transfer.transport.record(event, FrameRole::Control);
                Ok(Outcome::Pending)
            }
            0x13 => {
                let transfer = self.transfers.get(&key).ok_or(Error::UnexpectedPacket)?;
                if transfer.pgn != pgn
                    || transfer.phase != Phase::AwaitAck
                    || usize::from(u16::from_le_bytes([data[1], data[2]])) != transfer.length
                    || usize::from(data[3]) != transfer.length.div_ceil(7)
                    || data[4] != 0xff
                {
                    return Err(self.reject(key, Error::InvalidControl, event));
                }
                Ok(self.complete(event, key, FrameRole::Control))
            }
            0xff => {
                // An abort may originate at either endpoint. In the ambiguous
                // bidirectional case discard both matching sessions.
                let mut pairs = vec![forward, reverse];
                pairs.retain(|pair| {
                    self.transfers
                        .get(pair)
                        .is_some_and(|transfer| transfer.pgn == pgn && pair.1 != 255)
                });
                if pairs.is_empty() {
                    return Err(Error::UnexpectedPacket);
                }
                let error = Error::Aborted(data[1]);
                // With both directions active, neither owns the abort.
                let own = (pairs.len() == 1).then_some((event, FrameRole::Control));
                for pair in pairs {
                    self.interrupt(pair, Interruption::Fault(error), own);
                }
                Err(error)
            }
            _ => Err(Error::UnsupportedTransport),
        }
    }

    fn begin<'a>(
        &mut self,
        event: &'a Observed<CanFrame>,
        key: (u8, u8),
        pgn: Pgn,
        now: Duration,
    ) -> Result<Outcome<'a>, Error> {
        let data = event.value.data();
        let length = usize::from(u16::from_le_bytes([data[1], data[2]]));
        let phase = match data[0] {
            0x20 if key.1 == 255 && data[4] == 0xff => Phase::Bam,
            0x10 if key.1 < 254 && key.0 != key.1 && data[4] != 0 => Phase::AwaitCts,
            _ => {
                self.interrupt(key, Interruption::Fault(Error::InvalidTransport), None);
                return Err(Error::InvalidTransport);
            }
        };
        if !(9..=MAX_PAYLOAD).contains(&length)
            || usize::from(data[3]) != length.div_ceil(7)
            || matches!(pgn.raw(), TP_CM | TP_DT | ADDRESS_CLAIM | REQUEST)
            || pgn.raw() & 0x20000 != 0
        {
            self.interrupt(key, Interruption::Fault(Error::InvalidTransport), None);
            return Err(Error::InvalidTransport);
        }
        let replaced = self.interrupt(key, Interruption::Fault(Error::ReplacedTransfer), None);
        if self.transfers.len() >= self.config.max_transfers {
            return Err(Error::TransferLimit);
        }
        let mut transport = Transport {
            directed: phase != Phase::Bam,
            ..Transport::default()
        };
        transport.record(event, FrameRole::Control);
        self.transfers.insert(
            key,
            Transfer {
                pgn,
                phase,
                max_block: data[4],
                first: event.into(),
                last_time: now,
                length,
                next: 1,
                payload: Vec::with_capacity(length),
                transport,
            },
        );
        if replaced {
            return Err(Error::ReplacedTransfer);
        }
        Ok(Outcome::Pending)
    }

    fn packet<'a>(
        &mut self,
        event: &'a Observed<CanFrame>,
        header: Header,
        now: Duration,
    ) -> Result<Outcome<'a>, Error> {
        let key = (
            header.source,
            header.destination.ok_or(Error::InvalidTransport)?,
        );
        let data = event.value.data();
        let transfer = self
            .transfers
            .get_mut(&key)
            .ok_or(Error::UnexpectedPacket)?;
        if data.len() != 8
            || u16::from(data[0]) != transfer.next
            || !matches!(transfer.phase, Phase::Bam | Phase::Receiving { .. })
        {
            return Err(self.reject(key, Error::InvalidSequence, event));
        }
        let remaining = transfer.length - transfer.payload.len();
        let count = remaining.min(7);
        if data[1 + count..].iter().any(|&byte| byte != 0xff) {
            return Err(self.reject(key, Error::InvalidPayload, event));
        }
        transfer.payload.extend_from_slice(&data[1..1 + count]);
        transfer.next += 1;
        transfer.last_time = now;
        let done = transfer.payload.len() == transfer.length;
        if done && transfer.phase == Phase::Bam {
            return Ok(self.complete(event, key, FrameRole::Data));
        }
        transfer.transport.record(event, FrameRole::Data);
        match transfer.phase {
            Phase::Receiving { .. } if done => transfer.phase = Phase::AwaitAck,
            Phase::Receiving { remaining: 1 } => transfer.phase = Phase::AwaitCts,
            Phase::Receiving { remaining } => {
                transfer.phase = Phase::Receiving {
                    remaining: remaining - 1,
                };
            }
            _ => {}
        }
        Ok(Outcome::Pending)
    }

    /// Ends an active transfer with `event` as its last frame.
    fn complete(
        &mut self,
        event: &Observed<CanFrame>,
        key: (u8, u8),
        role: FrameRole,
    ) -> Outcome<'static> {
        let mut transfer = self.transfers.remove(&key).expect("active transfer");
        transfer.transport.record(event, role);
        Outcome::Message(Message {
            pgn: transfer.pgn,
            source: key.0,
            destination: (key.1 != 255 || transfer.pgn.is_pdu1()).then_some(key.1),
            priority: None,
            channel: event.channel,
            first: transfer.first,
            last: event.into(),
            payload: Cow::Owned(transfer.payload),
            transport: Some(Box::new(transfer.transport)),
        })
    }
}
