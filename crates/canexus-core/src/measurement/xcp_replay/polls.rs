//! Values that a recorded session read with SHORT_UPLOAD.
//!
//! A recording contains the request and the response of every read, but a
//! request only names an address. The context adds which signal was at that
//! address: a fixed one for normal signals, and every address the pointers of
//! a session led to ([`AddressChange`]). A request that belongs to no signal,
//! such as the read of a pointer, gives no value.

use serde::{Deserialize, Serialize};

use super::{ContextByteOrder, ContextEntry, ContextError};
use crate::{
    can::CanFrame,
    event::Observed,
    measurement::{xcp::poll_observation, MeasurementObservation},
    xcp::daq,
};

const CONNECT: u8 = 0xff;
const DISCONNECT: u8 = 0xfe;
const SHORT_UPLOAD: u8 = 0xf4;
const START_STOP_DAQ_LIST: u8 = 0xde;
const START_STOP_SYNCH: u8 = 0xdd;
const RESPONSE: u8 = 0xff;
const ERROR: u8 = 0xfe;
/// The ECU was busy; the session reads again in the next round.
const ERR_CMD_BUSY: u8 = 0x10;

/// A signal that is read with SHORT_UPLOAD, always or once its pointer
/// changed.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextPoll {
    /// Encoding and conversion.
    pub entry: ContextEntry,
    /// ECU address and extension; `None` for a signal behind a pointer, whose
    /// addresses are in [`super::XcpDaqDecodeContext::changes`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<(u32, u8)>,
}

/// Where a signal behind a pointer is.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextPlace {
    /// A pointer on the way must be read first.
    Unread,
    /// Its pointers lead nowhere, so it has no value.
    Lost,
    /// ECU address and extension.
    At(u32, u8),
}

/// New place of a signal behind a pointer.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(from = "(u64, u64, ContextPlace)", into = "(u64, u64, ContextPlace)")]
pub struct AddressChange {
    /// Original capture sequence of the frame that showed the change.
    pub sequence: u64,
    /// One-based index of the signal, as in [`ContextEntry::signal`].
    pub signal: u64,
    /// Place from the next frame on.
    pub place: ContextPlace,
}

impl From<(u64, u64, ContextPlace)> for AddressChange {
    fn from((sequence, signal, place): (u64, u64, ContextPlace)) -> Self {
        Self {
            sequence,
            signal,
            place,
        }
    }
}

impl From<AddressChange> for (u64, u64, ContextPlace) {
    fn from(change: AddressChange) -> Self {
        (change.sequence, change.signal, change.place)
    }
}

struct Poll {
    entry: daq::Entry,
    fixed: Option<(u32, u8)>,
    /// Places by the sequence that showed them, ascending.
    places: Vec<(u64, ContextPlace)>,
    /// The first sequence whose reads are measurements; `None` while a list
    /// measures it, when only a write reads it back.
    since: Option<u64>,
    /// Number of the request that read it last.
    turn: u64,
}

impl Poll {
    /// Address for a request with this sequence.
    fn address(&self, sequence: u64) -> Option<(u32, u8)> {
        self.since.filter(|&since| sequence > since)?;
        self.fixed.or_else(|| {
            let known = self.places.partition_point(|place| place.0 < sequence);
            match self.places.get(known.checked_sub(1)?)?.1 {
                ContextPlace::At(address, extension) => Some((address, extension)),
                ContextPlace::Unread | ContextPlace::Lost => None,
            }
        })
    }
}

/// Whether this command of the master ends the measurement: it connects anew,
/// disconnects or stops lists. A changed selection starts with a new context.
pub(super) fn ends(command: &[u8]) -> bool {
    matches!(
        command,
        [CONNECT | DISCONNECT, ..] | [START_STOP_DAQ_LIST, 0, ..] | [START_STOP_SYNCH, 0 | 2, ..]
    )
}

/// Follows the reads of one context.
pub(super) struct Polls {
    order: ContextByteOrder,
    signals: Vec<Poll>,
    /// Signals that lost their value while measuring, with the sequence that
    /// showed it, ascending.
    lost: Vec<(u64, u64)>,
    /// Signal of the request that has no response yet.
    outstanding: Option<usize>,
    /// The session ended; reads that follow belong to another one.
    ended: bool,
    turn: u64,
}

impl Polls {
    /// `since` gives from when on a signal is read, if at all.
    pub(super) fn new(
        order: ContextByteOrder,
        start: u64,
        since: impl Fn(u64) -> Option<u64>,
        polls: Vec<(daq::Entry, Option<(u32, u8)>)>,
        changes: &[AddressChange],
    ) -> Result<Self, ContextError> {
        let mut signals: Vec<Poll> = polls
            .into_iter()
            .map(|(entry, fixed)| Poll {
                since: since(entry.signal),
                entry,
                fixed,
                places: Vec::new(),
                turn: 0,
            })
            .collect();
        if !changes.is_sorted_by_key(|change| change.sequence) {
            return Err(ContextError::Layout);
        }
        let mut lost = Vec::new();
        for change in changes {
            signals
                .iter_mut()
                .find(|poll| poll.entry.signal == change.signal && poll.fixed.is_none())
                .ok_or(ContextError::Layout)?
                .places
                .push((change.sequence, change.place));
            if change.place == ContextPlace::Lost && change.sequence > start {
                lost.push((change.sequence, change.signal));
            }
        }
        Ok(Self {
            order,
            signals,
            lost,
            outstanding: None,
            ended: false,
            turn: 0,
        })
    }

    /// Forgets the open request, because frames may be missing here.
    pub(super) fn interrupt(&mut self) {
        self.outstanding = None;
    }

    /// Continues at another position of the recording.
    pub(super) fn restart(&mut self) {
        self.interrupt();
        self.ended = false;
    }

    /// Takes a request of the master.
    pub(super) fn request(&mut self, sequence: u64, bytes: &[u8]) {
        self.outstanding = None;
        match *bytes {
            [CONNECT | DISCONNECT, ..] => self.ended = true,
            [SHORT_UPLOAD, elements, _, extension, a, b, c, d, ..] if !self.ended => {
                let address = match self.order {
                    ContextByteOrder::Little => u32::from_le_bytes([a, b, c, d]),
                    ContextByteOrder::Big => u32::from_be_bytes([a, b, c, d]),
                };
                // Signals at the same address are read in turn.
                self.outstanding = self
                    .signals
                    .iter()
                    .enumerate()
                    .filter(|(_, poll)| {
                        poll.entry.codec.kind().bytes() == usize::from(elements)
                            && poll.address(sequence) == Some((address, extension))
                    })
                    .min_by_key(|(_, poll)| poll.turn)
                    .map(|(index, _)| index);
                if let Some(index) = self.outstanding {
                    self.turn += 1;
                    self.signals[index].turn = self.turn;
                }
            }
            _ => {}
        }
    }

    /// Takes a response or error of the slave and gives the values it shows.
    /// `sequence` is the one from the capture, like in [`Self::request`].
    /// `false` if the response does not fit its request.
    pub(super) fn response(
        &mut self,
        frame: &Observed<CanFrame>,
        sequence: u64,
        mut value: impl FnMut(u64, MeasurementObservation),
    ) -> bool {
        let mut observed = |signal, sample| {
            if let Some(observation) = poll_observation(frame, signal, sample) {
                value(signal, observation);
            }
        };
        let bytes = frame.value.data();
        // Service and event packets do not answer a request.
        if !matches!(bytes, [RESPONSE | ERROR, ..]) {
            return true;
        }
        let mut fits = true;
        if let Some(index) = self.outstanding.take() {
            let entry = &self.signals[index].entry;
            match bytes {
                [ERROR, ERR_CMD_BUSY, ..] => {}
                [RESPONSE, data @ ..] => match data.get(..entry.codec.kind().bytes()) {
                    Some(field) => observed(entry.signal, Some(entry.decode_sample(field))),
                    None => fits = false,
                },
                _ => observed(entry.signal, None),
            }
        }
        let first = self.lost.partition_point(|lost| lost.0 < sequence);
        for &(_, signal) in self.lost[first..]
            .iter()
            .take_while(|lost| lost.0 == sequence)
        {
            observed(signal, None);
        }
        fits
    }
}
