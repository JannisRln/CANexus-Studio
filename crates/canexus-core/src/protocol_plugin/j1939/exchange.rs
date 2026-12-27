//! One request for a parameter group, or for clearing faults, and its answer,
//! without I/O.
//!
//! [`Exchange`] proposes the request and, for an answer of several frames
//! that is directed at the requester, the flow control (CTS), the
//! acknowledgement or the abort of J1939-21. It never answers other nodes or
//! other groups. The host owns authorization, scheduling and the bus: it
//! transmits each proposal and feeds back every captured frame of the channel
//! in capture order, including the echoes of its own frames.
//!
//! Only frames after the echo of the request count as an answer. An ECU that
//! also sends the group on its own cannot be told from one that answers.

use super::{
    control::{interpret, Answer, Control, FaultList},
    request::{Request, RequestEffect, RequestError, GLOBAL_ADDRESS, NULL_ADDRESS},
    Header, Pgn, DM11, DM22, DM3, MAX_PAYLOAD, TP_CM, TP_DT,
};
use crate::{
    can::{CanFormat, CanFrame, CanFrameFlags},
    event::{ChannelId, EventDirection, Observed},
    time::EventTimestamp,
};
use std::time::Duration;

/// Longest wait for the echo of the request, for the first frame of an answer
/// and for the first packet after a CTS. J1939-21 allows an ECU 1250 ms; the
/// rest covers the delivery to this program.
pub const ANSWER_TIMEOUT: Duration = Duration::from_millis(1500);
/// Longest wait for the next packet: 750 ms and the delivery.
pub const PACKET_TIMEOUT: Duration = Duration::from_millis(1000);
/// Most packets asked for with one CTS.
const BLOCK: u8 = 16;
const PACKET_BYTES: usize = 7;

const ABORT_TIMEOUT: u8 = 3;
const ABORT_BAD_SEQUENCE: u8 = 7;

/// Faults that one ECU is told to clear.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Clear {
    /// The whole list: a request for DM11 (active) or DM3 (previous).
    All(FaultList),
    /// One fault: DM22.
    Fault { list: FaultList, spn: u32, fmi: u8 },
}

impl Clear {
    /// The group that carries or triggers the operation.
    #[must_use]
    pub const fn pgn(self) -> Pgn {
        Pgn(match self {
            Self::All(FaultList::Active) => DM11,
            Self::All(FaultList::PreviouslyActive) => DM3,
            Self::Fault { .. } => DM22,
        })
    }

    /// DM22 of `request.source` for one fault; `None` for a whole list.
    fn frame(self, request: &Request) -> Result<Option<CanFrame>, BeginError> {
        let Self::Fault { list, spn, fmi } = self else {
            return Ok(None);
        };
        if spn > 0x7_ffff || fmi > 0x1f {
            return Err(BeginError::InvalidFault);
        }
        let control = match list {
            FaultList::PreviouslyActive => 0x01,
            FaultList::Active => 0x11,
        };
        let [low, middle, high, _] = spn.to_le_bytes();
        let data = [
            control,
            0xff,
            0xff,
            0xff,
            0xff,
            low,
            middle,
            high << 5 | fmi,
        ];
        let id = Header {
            priority: request.priority,
            pgn: self.pgn(),
            source: request.source,
            destination: Some(request.destination),
        }
        .encode();
        Ok(id.and_then(|id| CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &data).ok()))
    }
}

/// Answer of the bus to a request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reply {
    /// The group of the addressed ECU, reassembled if necessary.
    Payload(Vec<u8>),
    /// The ECU acknowledged the request without sending the group. For
    /// [`Clear`] it says that the command was accepted, not that the list is
    /// empty.
    Acknowledged,
    /// Addresses that sent the group after a request to all ECUs, in the
    /// order of their answers. Multi-frame answers count with their start.
    Senders(Vec<u8>),
}

/// Why a request has no usable answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Failure {
    /// No ECU answered in time.
    NoAnswer,
    /// The ECU refused the request.
    Refused(Answer),
    /// The ECU refused to clear the single fault, with this DM22 code.
    ClearRefused(u8),
    /// The multi-frame answer stopped after this many of its bytes.
    Incomplete { received: usize, length: usize },
    /// The ECU aborted its answer with this code.
    Aborted(u8),
    /// Another node sends with the address of the requester.
    AddressConflict,
    /// The request was handed over, but never seen on the bus.
    NotOnBus,
    /// The adapter did not send a frame.
    Send(String),
    /// Ended by the host.
    Cancelled(String),
}

/// Why no exchange was started.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BeginError {
    /// The group is not known to be harmless to request.
    NotReadOnly(Pgn),
    /// The null address cannot receive an answer.
    NoAddress,
    /// Not the SPN and FMI of a fault.
    InvalidFault,
    Request(RequestError),
}

/// Result of a finished exchange.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Report {
    pub channel: ChannelId,
    pub request: Request,
    pub clear: Option<Clear>,
    pub result: Result<Reply, Failure>,
    /// Capture time of the last frame of the answer or refusal.
    pub at: Option<EventTimestamp>,
}

/// Running multi-frame answer.
struct Reception {
    /// Directed at the requester (RTS) instead of a broadcast (BAM).
    directed: bool,
    length: usize,
    packets: u8,
    /// Most packets that the ECU sends after one CTS.
    max_block: u8,
    /// Last packet of the running block.
    block_end: u8,
    next: u8,
    data: Vec<u8>,
}

/// A running request. See the module documentation.
pub struct Exchange {
    channel: ChannelId,
    request: Request,
    clear: Option<Clear>,
    request_frame: CanFrame,
    /// Next frame to transmit.
    proposal: Option<CanFrame>,
    /// The request was seen on the bus.
    sent: bool,
    deadline: Option<Duration>,
    reception: Option<Reception>,
    senders: Vec<u8>,
    at: Option<EventTimestamp>,
    /// Known result; the exchange ends when the last proposal is transmitted.
    result: Option<Result<Reply, Failure>>,
}

impl Exchange {
    /// Prepares the request. Sends nothing.
    ///
    /// # Errors
    ///
    /// The group may change something in the ECU, or an address is not usable.
    pub fn begin(channel: ChannelId, request: Request) -> Result<Self, BeginError> {
        if request.pgn.request_effect() != RequestEffect::ReadOnly {
            return Err(BeginError::NotReadOnly(request.pgn));
        }
        if request.source == NULL_ADDRESS {
            return Err(BeginError::NoAddress);
        }
        let frame = request.frame().map_err(BeginError::Request)?;
        Ok(Self::new(channel, request, None, frame))
    }

    /// Prepares the command to clear faults of one ECU. Sends nothing.
    /// Asking the user is up to the host. Never use it for a repeated job.
    ///
    /// # Errors
    ///
    /// `request` is not for [`Clear::pgn`], goes to all ECUs or has an address
    /// that is not usable, or the fault does not exist.
    pub fn begin_clear(
        channel: ChannelId,
        request: Request,
        clear: Clear,
    ) -> Result<Self, BeginError> {
        if request.pgn != clear.pgn() {
            return Err(BeginError::NotReadOnly(request.pgn));
        }
        if request.destination == GLOBAL_ADDRESS {
            return Err(BeginError::Request(RequestError::Destination(
                GLOBAL_ADDRESS,
            )));
        }
        let frame = request.frame().map_err(BeginError::Request)?;
        let frame = clear.frame(&request)?.unwrap_or(frame);
        Ok(Self::new(channel, request, Some(clear), frame))
    }

    fn new(channel: ChannelId, request: Request, clear: Option<Clear>, frame: CanFrame) -> Self {
        Self {
            channel,
            request,
            clear,
            request_frame: frame,
            proposal: Some(frame),
            sent: false,
            deadline: None,
            reception: None,
            senders: Vec::new(),
            at: None,
            result: None,
        }
    }

    #[must_use]
    pub const fn channel(&self) -> ChannelId {
        self.channel
    }

    /// The result, once nothing is left to transmit.
    #[must_use]
    pub fn report(&self) -> Option<Report> {
        let result = self.result.clone().filter(|_| self.proposal.is_none())?;
        Some(Report {
            channel: self.channel,
            request: self.request,
            clear: self.clear,
            result,
            at: self.at,
        })
    }

    fn global(&self) -> bool {
        self.request.destination == GLOBAL_ADDRESS
    }

    /// Ends the exchange without transmitting anything else.
    fn end(&mut self, failure: Failure) {
        self.proposal = None;
        self.result.get_or_insert(Err(failure));
    }

    /// Ends the exchange. The host withdraws a frame it has not sent yet.
    pub fn cancel(&mut self, reason: &str) {
        self.end(Failure::Cancelled(reason.to_owned()));
    }

    /// The adapter did not send the proposed frame. A complete answer stays
    /// valid if only its acknowledgement failed.
    pub fn send_failed(&mut self, reason: &str) {
        self.end(Failure::Send(reason.to_owned()));
    }

    /// Connection management frame to the answering ECU.
    fn control(&self, data: [u8; 5]) -> Option<CanFrame> {
        let id = Header {
            priority: 7,
            pgn: Pgn(TP_CM),
            source: self.request.source,
            destination: Some(self.request.destination),
        }
        .encode()?;
        let mut bytes = [0; 8];
        bytes[..5].copy_from_slice(&data);
        bytes[5..].copy_from_slice(&self.request.payload());
        CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &bytes).ok()
    }

    /// Ends a running answer and tells the ECU if it was directed at us.
    fn interrupt(&mut self, reason: u8) {
        let Some(reception) = self.reception.take() else {
            return;
        };
        if reception.directed {
            self.proposal = self.control([0xff, reason, 0xff, 0xff, 0xff]);
        }
        self.result = Some(Err(Failure::Incomplete {
            received: reception.data.len(),
            length: reception.length,
        }));
    }

    /// Checks the deadline and proposes the next frame, if one is due. The
    /// host calls it again only after that frame was sent or
    /// [failed](Self::send_failed).
    pub fn poll(&mut self, now: Duration) -> Option<CanFrame> {
        if self.result.is_none() {
            match self.deadline {
                None => self.deadline = Some(now + ANSWER_TIMEOUT),
                Some(deadline) if now >= deadline => {
                    if self.reception.is_some() {
                        self.proposal = None;
                        self.interrupt(ABORT_TIMEOUT);
                    } else if !self.sent {
                        self.end(Failure::NotOnBus);
                    } else if self.senders.is_empty() {
                        self.end(Failure::NoAnswer);
                    } else {
                        self.result = Some(Ok(Reply::Senders(std::mem::take(&mut self.senders))));
                    }
                }
                Some(_) => {}
            }
        }
        self.proposal.take()
    }

    /// Takes one captured frame in capture order.
    pub fn observe(&mut self, event: &Observed<CanFrame>, now: Duration) {
        let flags = event.value.flags();
        if self.result.is_some()
            || event.channel != self.channel
            || flags.format != CanFormat::Classic
            || flags.remote
        {
            return;
        }
        if event.direction == EventDirection::Tx {
            if !self.sent && self.deadline.is_some() && event.value == self.request_frame {
                self.sent = true;
                self.deadline = Some(now + ANSWER_TIMEOUT);
            }
            return;
        }
        // The extended data page is not J1939 on Classic CAN.
        let Some(header) =
            Header::decode(event.value.id()).filter(|header| header.pgn.raw() & 0x2_0000 == 0)
        else {
            return;
        };
        if header.source == self.request.source {
            self.at = Some(event.timestamp);
            self.end(Failure::AddressConflict);
            return;
        }
        if !self.sent || header.source >= NULL_ADDRESS {
            return;
        }
        if self.global() {
            self.collect(header, event);
        } else if header.source == self.request.destination
            && header
                .destination
                .is_none_or(|address| address == self.request.source || address == GLOBAL_ADDRESS)
        {
            self.answer(header, event, now);
        }
    }

    /// Notes who answers a request to all ECUs.
    fn collect(&mut self, header: Header, event: &Observed<CanFrame>) {
        let announced = matches!(
            interpret(header.pgn, header.source, event.value.data(), false),
            Some(Ok(Control::Announcement { directed: false, pgn, .. })) if pgn == self.request.pgn
        );
        if (header.pgn == self.request.pgn || announced) && !self.senders.contains(&header.source) {
            self.senders.push(header.source);
            self.at = Some(event.timestamp);
        }
    }

    /// Handles a frame of the addressed ECU to the requester or to all.
    fn answer(&mut self, header: Header, event: &Observed<CanFrame>, now: Duration) {
        let data = event.value.data();
        let to_us = header.destination == Some(self.request.source);
        if header.pgn == self.request.pgn && self.clear.is_none() {
            self.at = Some(event.timestamp);
            self.result = Some(Ok(Reply::Payload(data.to_vec())));
            return;
        }
        if header.pgn.raw() == TP_DT {
            self.packet(to_us, event, now);
            return;
        }
        let Some(Ok(control)) = interpret(header.pgn, header.source, data, false) else {
            return;
        };
        match control {
            Control::Acknowledgement {
                answer,
                pgn,
                requester,
            } if pgn == self.request.pgn
                && requester.is_none_or(|address| address == self.request.source) =>
            {
                self.at = Some(event.timestamp);
                self.result = Some(match answer {
                    Answer::Positive => Ok(Reply::Acknowledged),
                    refusal => Err(Failure::Refused(refusal)),
                });
            }
            Control::ClearFaultAnswer {
                list,
                fault,
                reason,
            } if to_us
                && self.clear
                    == Some(Clear::Fault {
                        list,
                        spn: fault.spn,
                        fmi: fault.fmi,
                    }) =>
            {
                self.at = Some(event.timestamp);
                self.result = Some(match reason {
                    None => Ok(Reply::Acknowledged),
                    Some(code) => Err(Failure::ClearRefused(code)),
                });
            }
            Control::Announcement {
                directed,
                pgn,
                length,
                packets,
            } if pgn == self.request.pgn && directed == to_us && self.clear.is_none() => {
                let length = usize::from(length);
                if !(9..=MAX_PAYLOAD).contains(&length)
                    || usize::from(packets) != length.div_ceil(PACKET_BYTES)
                {
                    return;
                }
                self.reception = Some(Reception {
                    directed,
                    length,
                    packets,
                    max_block: if directed { data[4].max(1) } else { packets },
                    block_end: if directed { 0 } else { packets },
                    next: 1,
                    data: Vec::with_capacity(length),
                });
                self.deadline = Some(now + PACKET_TIMEOUT);
                self.clear_to_send(now);
            }
            Control::Abort { pgn, reason } if pgn == self.request.pgn && to_us => {
                self.at = Some(event.timestamp);
                self.end(Failure::Aborted(reason));
            }
            _ => {}
        }
    }

    /// Asks for the next block of a directed answer.
    fn clear_to_send(&mut self, now: Duration) {
        let Some(reception) = self.reception.as_mut().filter(|r| r.directed) else {
            return;
        };
        let block = (reception.packets - reception.next + 1)
            .min(reception.max_block)
            .min(BLOCK);
        let next = reception.next;
        reception.block_end = next + (block - 1);
        self.proposal = self.control([0x11, block, next, 0xff, 0xff]);
        self.deadline = Some(now + ANSWER_TIMEOUT);
    }

    fn packet(&mut self, to_us: bool, event: &Observed<CanFrame>, now: Duration) {
        let Some(reception) = self.reception.as_mut().filter(|r| r.directed == to_us) else {
            return;
        };
        let [number, bytes @ ..] = event.value.data() else {
            return;
        };
        if *number != reception.next || *number > reception.block_end || bytes.len() != PACKET_BYTES
        {
            self.interrupt(ABORT_BAD_SEQUENCE);
            return;
        }
        let missing = reception.length - reception.data.len();
        reception
            .data
            .extend_from_slice(&bytes[..missing.min(PACKET_BYTES)]);
        self.deadline = Some(now + PACKET_TIMEOUT);
        self.at = Some(event.timestamp);
        if reception.data.len() < reception.length {
            reception.next += 1;
            if *number == reception.block_end {
                self.clear_to_send(now);
            }
            return;
        }
        let [low, high] = (reception.length as u16).to_le_bytes();
        let (directed, packets) = (reception.directed, reception.packets);
        self.result = self
            .reception
            .take()
            .map(|reception| Ok(Reply::Payload(reception.data)));
        if directed {
            self.proposal = self.control([0x13, low, high, packets, 0xff]);
        }
    }
}
