//! Passive SAE J1939-21 Classic CAN analysis, scoped to one capture route.
//!
//! The owner supplies ordered observations, monotonic elapsed time and loss
//! notifications. This module never opens hardware or transmits frames.

pub mod dbc;
pub mod diagnostics;
pub mod live;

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
const TP_CM: u32 = 0xec00;
const TP_DT: u32 = 0xeb00;
const ADDRESS_CLAIM: u32 = 0xee00;
const REQUEST: u32 = 0xea00;
const DM1: u32 = 0xfeca;
const DM2: u32 = 0xfecb;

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

    /// Reports whether the group is manufacturer specific (proprietary A, A2
    /// or B): its content depends on the sending controller.
    pub const fn is_proprietary(self) -> bool {
        matches!(self.0, 0xef00 | 0x1ef00 | 0xff00..=0xffff | 0x1ff00..=0x1ffff)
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
        let bytes = self
            .payload
            .as_ref()
            .try_into()
            .map_err(|_| Error::InvalidPayload)?;
        Ok(Some(u64::from_le_bytes(bytes)))
    }

    /// Decodes the requested canonical PGN; does not issue a request.
    pub fn requested_pgn(&self) -> Result<Option<Pgn>, Error> {
        if self.pgn.raw() != REQUEST {
            return Ok(None);
        }
        let bytes = self.payload.as_ref();
        if bytes.len() != 3 {
            return Err(Error::InvalidPayload);
        }
        read_pgn(bytes).map(Some)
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
        let bytes = self.payload.as_ref();
        let bytes = if self.priority.is_some() && bytes.len() == 8 {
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
        Ok(Some(Dm1 {
            lamps: bytes[0],
            flash: bytes[1],
            records,
        }))
    }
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
        self.records.as_chunks::<4>().0.iter().map(|record| Dtc {
            spn: u32::from(record[0])
                | (u32::from(record[1]) << 8)
                | (u32::from(record[2] & 0xe0) << 11),
            fmi: record[2] & 0x1f,
            occurrence_count: match record[3] & 0x7f {
                127 => None,
                count => Some(count),
            },
        })
    }
}

/// Modern SPN conversion method diagnostic trouble code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Dtc {
    pub spn: u32,
    pub fmi: u8,
    pub occurrence_count: Option<u8>,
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
}

/// Bounded passive monitor; ordinary messages never enter the transfer map.
pub struct Monitor {
    config: Config,
    transfers: BTreeMap<(u8, u8), Transfer>,
    last_time: Duration,
    last_sequence: Option<u64>,
    expired_total: u64,
    claims: [Option<Claim>; 254],
    cannot_claim: Option<Claim>,
    diagnostics: diagnostics::Inventory,
}

fn read_pgn(bytes: &[u8]) -> Result<Pgn, Error> {
    Pgn::new(u32::from(bytes[0]) | (u32::from(bytes[1]) << 8) | (u32::from(bytes[2]) << 16))
        .ok_or(Error::InvalidPayload)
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
            last_time: Duration::ZERO,
            last_sequence: None,
            expired_total: 0,
            claims: [None; 254],
            cannot_claim: None,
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

    /// Returns bounded, last-observed diagnostic evidence for this route.
    pub fn diagnostics(&self) -> &diagnostics::Inventory {
        &self.diagnostics
    }

    fn observe_claim(&mut self, source: u8, name: Name, event: &Observed<CanFrame>) {
        // A NAME observed at a new address invalidates its old association.
        for (address, entry) in self.claims.iter_mut().enumerate() {
            if address != usize::from(source) && entry.is_some_and(|claim| claim.name == name) {
                *entry = None;
                self.diagnostics.invalidate_address(address as u8);
            }
        }
        let mut claim = Claim {
            name,
            observation: event.into(),
            contested: false,
            uncertain: false,
        };
        if source == 254 {
            self.cannot_claim = Some(claim);
            return;
        }
        let slot = &mut self.claims[usize::from(source)];
        if let Some(previous) = slot {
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

    /// Cumulative expired transfers, including expiration during observation.
    pub fn expired_total(&self) -> u64 {
        self.expired_total
    }

    /// Advances elapsed time and returns the number of expired transfers.
    pub fn expire(&mut self, now: Duration) -> Result<usize, Error> {
        if now < self.last_time {
            return Err(Error::NonMonotonicTime);
        }
        self.last_time = now;
        let before = self.transfers.len();
        self.transfers.retain(|_, transfer| {
            let timeout = match transfer.phase {
                Phase::Bam | Phase::Receiving { .. } => BAM_TIMEOUT,
                Phase::AwaitCts | Phase::AwaitAck => CONTROL_TIMEOUT,
            };
            now - transfer.last_time < timeout
        });
        let expired = before - self.transfers.len();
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
        let discarded = self.transfers.len();
        self.transfers.clear();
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
        if event.id.source != self.config.source || event.channel != self.config.channel {
            return Ok(Outcome::Ignored);
        }
        if self
            .last_sequence
            .is_some_and(|last| event.id.sequence <= last)
        {
            return Err(Error::StaleObservation);
        }
        self.expire(now)?;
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
            self.transfers.remove(&forward);
            self.transfers.remove(&reverse);
            return Err(Error::InvalidTransport);
        }
        let command = data[0];
        let key = match command {
            0x11 | 0x13 => reverse,
            _ => forward,
        };
        let pgn = read_pgn(&data[5..]).inspect_err(|_| {
            self.transfers.remove(&key);
        })?;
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
                    self.transfers.remove(&key);
                    return Err(Error::InvalidControl);
                }
                if count != 0 {
                    // An explicit CTS rewind replaces the previously buffered
                    // suffix. Never bridge a gap or concatenate stale bytes.
                    let offset = usize::from(start - 1) * 7;
                    transfer.payload.truncate(offset);
                    transfer.next = start;
                    transfer.phase = Phase::Receiving { remaining: count };
                }
                transfer.last_time = now;
                Ok(Outcome::Pending)
            }
            0x13 => {
                let transfer = self.transfers.remove(&key).ok_or(Error::UnexpectedPacket)?;
                if transfer.pgn != pgn
                    || transfer.phase != Phase::AwaitAck
                    || usize::from(u16::from_le_bytes([data[1], data[2]])) != transfer.length
                    || usize::from(data[3]) != transfer.length.div_ceil(7)
                    || data[4] != 0xff
                {
                    return Err(Error::InvalidControl);
                }
                Ok(Self::complete(event, key, transfer))
            }
            0xff => {
                // An abort may originate at either endpoint. In the ambiguous
                // bidirectional case discard both matching sessions.
                let mut found = false;
                for pair in [forward, reverse] {
                    if self
                        .transfers
                        .get(&pair)
                        .is_some_and(|transfer| transfer.pgn == pgn && pair.1 != 255)
                    {
                        self.transfers.remove(&pair);
                        found = true;
                    }
                }
                if found {
                    Err(Error::Aborted(data[1]))
                } else {
                    Err(Error::UnexpectedPacket)
                }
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
                self.transfers.remove(&key);
                return Err(Error::InvalidTransport);
            }
        };
        if !(9..=MAX_PAYLOAD).contains(&length)
            || usize::from(data[3]) != length.div_ceil(7)
            || matches!(pgn.raw(), TP_CM | TP_DT | ADDRESS_CLAIM | REQUEST)
            || pgn.raw() & 0x20000 != 0
        {
            self.transfers.remove(&key);
            return Err(Error::InvalidTransport);
        }
        if self.transfers.remove(&key).is_some() {
            return Err(Error::ReplacedTransfer);
        }
        if self.transfers.len() >= self.config.max_transfers {
            return Err(Error::TransferLimit);
        }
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
            },
        );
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
            self.transfers.remove(&key);
            return Err(Error::InvalidSequence);
        }
        let remaining = transfer.length - transfer.payload.len();
        let count = remaining.min(7);
        if data[1 + count..].iter().any(|&byte| byte != 0xff) {
            self.transfers.remove(&key);
            return Err(Error::InvalidPayload);
        }
        transfer.payload.extend_from_slice(&data[1..1 + count]);
        transfer.next += 1;
        transfer.last_time = now;
        let done = transfer.payload.len() == transfer.length;
        match transfer.phase {
            Phase::Bam if done => {
                let transfer = self.transfers.remove(&key).expect("active transfer");
                return Ok(Self::complete(event, key, transfer));
            }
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

    fn complete(event: &Observed<CanFrame>, key: (u8, u8), transfer: Transfer) -> Outcome<'static> {
        Outcome::Message(Message {
            pgn: transfer.pgn,
            source: key.0,
            destination: (key.1 != 255 || transfer.pgn.is_pdu1()).then_some(key.1),
            priority: None,
            channel: event.channel,
            first: transfer.first,
            last: event.into(),
            payload: Cow::Owned(transfer.payload),
        })
    }
}
