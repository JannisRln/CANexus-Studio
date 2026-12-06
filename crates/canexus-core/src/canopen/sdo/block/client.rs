//! Block SDO client on an exclusive, caller-authorized default connection.
//!
//! The transport owner must deliver TX confirmations before corresponding
//! RX observations and serialize SDO operations on the connection. The
//! protocol does not contain a transaction ID. No hardware sends occur here.

use super::{
    decode_control, decode_segment, Ack, BlockSize, Control, Error as BlockError, Received,
    Receiver, Sender,
};
use crate::{
    can::CanFrame,
    canopen::{
        sdo::{
            client::{
                Authorization, Completion, Config as TransportConfig, Error as TransportError,
                Poll, Proposal, Request, Token, Update,
            },
            Object, Side,
        },
        Evidence, Heartbeat,
    },
    event::{EventDirection, Observed},
};
use std::time::Duration;

/// Block transfer options and the shared SDO transport limits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// Route, payload bound and deadlines.
    pub transport: TransportConfig,
    /// Requested upload sub-block size; download size is negotiated by the server.
    pub block_size: BlockSize,
    /// Request CRC negotiation.
    pub crc: bool,
    /// Reject a peer that declines CRC.
    pub require_crc: bool,
    /// Maximum total incomplete sub-block retries per operation.
    pub max_retries: u32,
}

/// Failure categories preserve the underlying protocol or transport error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Common SDO lifecycle or authorization failure.
    Transport(TransportError),
    /// Block codec or data-engine error.
    Block(BlockError),
    /// Peer CRC response is inconsistent with requested policy.
    CrcNegotiation,
}

/// Observable state; completed data is exposed only after final confirmation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// One frame can be proposed.
    Ready,
    /// A frame is awaiting actual TX confirmation.
    WaitingConfirmation,
    /// A server frame or sub-block is expected.
    WaitingResponse,
    /// Entire exchange has completed.
    Complete(Completion),
    /// Terminal failure.
    Failed(Error),
}

#[derive(Clone, Copy)]
enum Step {
    Initiate,
    DownloadSegment,
    DownloadEnd,
    UploadStart,
    UploadAck(Ack),
    UploadEndAck(Completion),
}

#[derive(Clone, Copy)]
enum Sent {
    Initiate,
    DownloadSegment(u8),
    DownloadEnd,
    UploadStart,
    UploadAck(Ack),
    UploadEndAck(Completion),
}

#[derive(Clone, Copy)]
enum Await {
    Initiate,
    DownloadAck,
    DownloadEndAck,
    UploadData,
    UploadEnd,
}

#[derive(Clone, Copy)]
enum Phase {
    Ready(Step),
    Confirm { sent: Sent, since: Duration },
    Response { next: Await, since: Duration },
    Complete(Completion),
    Failed(Error),
}

/// A single bounded block SDO operation. Upload mode-switch threshold is zero:
/// the peer must use block mode, and fallback is a separate authorized operation.
pub struct Transfer<'a> {
    config: Config,
    object: Object,
    request: Request<'a>,
    phase: Phase,
    sender: Option<Sender>,
    receiver: Option<Receiver>,
    started: Duration,
    latest: Duration,
    ordinal: u64,
    last_response_sequence: Option<u64>,
    abort_code: Option<u32>,
    abort_proposed: bool,
}

impl From<BlockError> for Error {
    fn from(error: BlockError) -> Self {
        Self::Block(error)
    }
}

impl From<TransportError> for Error {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl<'a> Transfer<'a> {
    /// Creates an authorized transaction; reserves upload storage up front.
    pub fn new(
        config: Config,
        object: Object,
        request: Request<'a>,
        authorization: Authorization,
        now: Duration,
    ) -> Result<Self, Error> {
        let c = config.transport;
        if object.index == 0
            || c.max_payload == 0
            || u32::try_from(c.max_payload).is_err()
            || c.confirmation_timeout.is_zero()
            || c.response_timeout.is_zero()
            || c.transfer_timeout.is_zero()
            || (config.require_crc && !config.crc)
        {
            return Err(TransportError::InvalidConfig.into());
        }
        if !authorization.allows(c.endpoint, request.direction()) {
            return Err(TransportError::Unauthorized.into());
        }
        let receiver = match request {
            Request::Upload => Some(Receiver::new(c.max_payload)?),
            Request::Download(bytes) => {
                if bytes.len() > c.max_payload {
                    return Err(TransportError::CapacityExceeded.into());
                }
                None
            }
        };
        Ok(Self {
            config,
            object,
            request,
            phase: Phase::Ready(Step::Initiate),
            sender: None,
            receiver,
            started: now,
            latest: now,
            ordinal: 0,
            last_response_sequence: None,
            abort_code: None,
            abort_proposed: false,
        })
    }

    /// Current transaction state.
    #[must_use]
    pub fn status(&self) -> Status {
        match self.phase {
            Phase::Ready(_) => Status::Ready,
            Phase::Confirm { .. } => Status::WaitingConfirmation,
            Phase::Response { .. } => Status::WaitingResponse,
            Phase::Complete(done) => Status::Complete(done),
            Phase::Failed(error) => Status::Failed(error),
        }
    }

    /// Download bytes acknowledged by the server's contiguous-prefix ACKs.
    /// This progress does not prove that the server committed the object.
    #[must_use]
    pub fn acknowledged_bytes(&self) -> usize {
        self.sender.as_ref().map_or(0, Sender::acknowledged_bytes)
    }

    /// Total accepted partial sub-block retries for the selected direction.
    #[must_use]
    pub fn retries(&self) -> u32 {
        self.sender.as_ref().map_or_else(
            || self.receiver.as_ref().map_or(0, Receiver::retries),
            Sender::retries,
        )
    }

    /// Builds one explicit abort proposal after a correlated local protocol error.
    /// This does not transmit the frame or change the terminal failure.
    pub fn propose_abort(&mut self, auth: Authorization) -> Result<Option<Proposal>, Error> {
        if !auth.allows(self.config.transport.endpoint, self.request.direction()) {
            return Err(TransportError::Unauthorized.into());
        }
        let Some(code) = self.abort_code else {
            return Ok(None);
        };
        if self.abort_proposed {
            return Ok(None);
        }
        let frame = Control::Abort(self.object, code)
            .encode(self.config.transport.endpoint.node, Side::Client)?;
        self.abort_proposed = true;
        Ok(Some(Proposal {
            token: Token {
                endpoint: self.config.transport.endpoint,
                index: self.ordinal,
            },
            frame,
        }))
    }

    /// Upload data is visible only after validated End and confirmed EndAck.
    #[must_use]
    pub fn uploaded(&self) -> Option<(Completion, &[u8])> {
        let Phase::Complete(done) = self.phase else {
            return None;
        };
        Some((done, self.receiver.as_ref()?.completed()?))
    }

    fn fail<T>(&mut self, error: Error) -> Result<T, Error> {
        self.phase = Phase::Failed(error);
        if let Some(receiver) = &mut self.receiver {
            receiver.reset();
        }
        Err(error)
    }

    /// Terminates unfinished work; the owner cancels already queued TX.
    pub fn cancel(&mut self) {
        if !matches!(self.phase, Phase::Complete(_) | Phase::Failed(_)) {
            let _ = self.fail::<()>(TransportError::Cancelled.into());
        }
    }

    /// Capture loss is not a negotiated missing segment. Correlation is lost.
    pub fn note_loss(&mut self) {
        if !matches!(self.phase, Phase::Complete(_) | Phase::Failed(_)) {
            let _ = self.fail::<()>(TransportError::CaptureLoss.into());
        }
    }

    fn check(&mut self, now: Duration, auth: Authorization) -> Result<(), Error> {
        match self.phase {
            Phase::Complete(_) => return Ok(()),
            Phase::Failed(error) => return Err(error),
            _ => {}
        }
        let c = self.config.transport;
        if !auth.allows(c.endpoint, self.request.direction()) {
            return self.fail(TransportError::Unauthorized.into());
        }
        if now < self.latest {
            return self.fail(TransportError::TimeRegression.into());
        }
        self.latest = now;
        if now - self.started >= c.transfer_timeout {
            return self.fail(TransportError::TransferTimeout.into());
        }
        match self.phase {
            Phase::Confirm { since, .. } if now - since >= c.confirmation_timeout => {
                self.fail(TransportError::ConfirmationTimeout.into())
            }
            Phase::Response { next, since } if now - since >= c.response_timeout => {
                if matches!(next, Await::UploadData) {
                    let result = self.prepare_ack();
                    if let Err(error) = result {
                        return self.fail(error);
                    }
                    Ok(())
                } else {
                    self.fail(TransportError::ResponseTimeout.into())
                }
            }
            _ => Ok(()),
        }
    }

    fn sender(&mut self) -> Result<&mut Sender, Error> {
        self.sender.as_mut().ok_or(BlockError::Phase.into())
    }

    fn receiver(&mut self) -> Result<&mut Receiver, Error> {
        self.receiver.as_mut().ok_or(BlockError::Phase.into())
    }

    fn prepare_ack(&mut self) -> Result<(), Error> {
        let size = self.config.block_size;
        let ack = self.receiver()?.prepare_ack(size)?;
        self.phase = Phase::Ready(Step::UploadAck(ack));
        Ok(())
    }

    fn proposal(&mut self, step: Step) -> Result<(CanFrame, Sent), Error> {
        let node = self.config.transport.endpoint.node;
        let (control, sent) = match step {
            Step::Initiate => {
                let control = match self.request {
                    Request::Download(data) => Control::DownloadRequest {
                        object: self.object,
                        size: Some(data.len() as u32),
                        crc: self.config.crc,
                    },
                    Request::Upload => Control::UploadRequest {
                        object: self.object,
                        block_size: self.config.block_size,
                        crc: self.config.crc,
                        threshold: 0,
                    },
                };
                (control, Sent::Initiate)
            }
            Step::DownloadSegment => {
                let Request::Download(data) = self.request else {
                    return Err(BlockError::Phase.into());
                };
                let segment = self.sender()?.propose(data)?.ok_or(BlockError::Phase)?;
                return Ok((
                    segment.encode(node, Side::Client)?,
                    Sent::DownloadSegment(segment.sequence),
                ));
            }
            Step::DownloadEnd => (
                Control::End(self.sender()?.end().ok_or(BlockError::Phase)?),
                Sent::DownloadEnd,
            ),
            Step::UploadStart => (Control::UploadStart, Sent::UploadStart),
            Step::UploadAck(ack) => (Control::Ack(ack), Sent::UploadAck(ack)),
            Step::UploadEndAck(done) => (Control::EndAck, Sent::UploadEndAck(done)),
        };
        Ok((control.encode(node, Side::Client)?, sent))
    }

    /// Proposes at most one frame; also enforces deadlines without traffic.
    pub fn poll(&mut self, now: Duration, auth: Authorization) -> Result<Poll, Error> {
        self.check(now, auth)?;
        match self.phase {
            Phase::Complete(done) => Ok(Poll::Complete(done)),
            Phase::Ready(step) => match self.proposal(step) {
                Ok((frame, sent)) => {
                    self.phase = Phase::Confirm { sent, since: now };
                    Ok(Poll::Frame(Proposal {
                        token: Token {
                            endpoint: self.config.transport.endpoint,
                            index: self.ordinal,
                        },
                        frame,
                    }))
                }
                Err(error) => self.fail(error),
            },
            _ => Ok(Poll::Pending),
        }
    }

    fn advance(&mut self, sent: Sent, now: Duration) -> Result<Phase, Error> {
        let next = match sent {
            Sent::Initiate => Await::Initiate,
            Sent::DownloadSegment(sequence) => {
                let sender = self.sender()?;
                sender.confirm(sequence)?;
                if !sender.waiting_ack() {
                    return Ok(Phase::Ready(Step::DownloadSegment));
                }
                Await::DownloadAck
            }
            Sent::DownloadEnd => Await::DownloadEndAck,
            Sent::UploadStart => Await::UploadData,
            Sent::UploadAck(ack) => {
                let receiver = self.receiver()?;
                receiver.confirm_ack(ack)?;
                if receiver.waiting_end() {
                    Await::UploadEnd
                } else {
                    Await::UploadData
                }
            }
            Sent::UploadEndAck(done) => return Ok(Phase::Complete(done)),
        };
        Ok(Phase::Response { next, since: now })
    }

    /// Consumes actual TX confirmation, not an enqueue acknowledgement.
    pub fn confirm(
        &mut self,
        token: Token,
        sent: bool,
        now: Duration,
        auth: Authorization,
    ) -> Result<(), Error> {
        self.check(now, auth)?;
        let Phase::Confirm { sent: step, .. } = self.phase else {
            return Err(TransportError::NoPendingFrame.into());
        };
        if token.endpoint != self.config.transport.endpoint || token.index != self.ordinal {
            return Err(TransportError::WrongConfirmation.into());
        }
        if !sent {
            return self.fail(TransportError::TransmissionFailed.into());
        }
        self.ordinal += 1;
        match self.advance(step, now) {
            Ok(phase) => {
                self.phase = phase;
                Ok(())
            }
            Err(error) => self.fail(error),
        }
    }

    fn validate_crc(&self, crc: bool) -> Result<(), Error> {
        if (crc && !self.config.crc) || (!crc && self.config.require_crc) {
            return Err(Error::CrcNegotiation);
        }
        Ok(())
    }

    fn object_matches(&self, object: Object) -> Result<(), Error> {
        if self.object != object {
            return Err(TransportError::ObjectMismatch.into());
        }
        Ok(())
    }

    fn completion(
        &self,
        observation: &Observed<CanFrame>,
        now: Duration,
        len: usize,
    ) -> Completion {
        Completion {
            object: self.object,
            direction: self.request.direction(),
            size: Some(len),
            response: Evidence::new(observation, now, ()),
        }
    }

    fn process(
        &mut self,
        next: Await,
        observation: &Observed<CanFrame>,
        now: Duration,
    ) -> Result<Update, Error> {
        let frame = &observation.value;
        if matches!(next, Await::UploadData) && frame.data().first() != Some(&0x80) {
            let (_, _, segment) = decode_segment(frame)?.ok_or(BlockError::Phase)?;
            if self.receiver()?.push(segment)? == Received::Boundary {
                self.prepare_ack()?;
            } else {
                self.phase = Phase::Response { next, since: now };
            }
            return Ok(Update::Progress);
        }
        let (_, _, control) = decode_control(frame)?.ok_or(BlockError::Phase)?;
        if let Control::Abort(object, code) = control {
            self.object_matches(object)?;
            return Err(TransportError::Abort(Evidence::new(observation, now, code)).into());
        }
        let step = match (next, self.request, control) {
            (
                Await::Initiate,
                Request::Download(data),
                Control::DownloadResponse {
                    object,
                    block_size,
                    crc,
                },
            ) => {
                self.object_matches(object)?;
                self.validate_crc(crc)?;
                self.sender = Some(Sender::new(
                    data,
                    self.config.transport.max_payload,
                    block_size,
                    crc,
                    self.config.max_retries,
                )?);
                Step::DownloadSegment
            }
            (Await::Initiate, Request::Upload, Control::UploadResponse { object, size, crc }) => {
                self.object_matches(object)?;
                self.validate_crc(crc)?;
                let config = self.config;
                self.receiver()?
                    .start(config.block_size, size, crc, config.max_retries)?;
                Step::UploadStart
            }
            (Await::DownloadAck, Request::Download(_), Control::Ack(ack)) => {
                let sender = self.sender()?;
                sender.acknowledge(ack)?;
                if sender.end().is_some() {
                    Step::DownloadEnd
                } else {
                    Step::DownloadSegment
                }
            }
            (Await::DownloadEndAck, Request::Download(data), Control::EndAck) => {
                let done = self.completion(observation, now, data.len());
                self.phase = Phase::Complete(done);
                return Ok(Update::Complete(done));
            }
            (Await::UploadEnd, Request::Upload, Control::End(end)) => {
                let receiver = self.receiver()?;
                receiver.finish(end)?;
                let len = receiver.completed().ok_or(BlockError::Phase)?.len();
                Step::UploadEndAck(self.completion(observation, now, len))
            }
            _ => return Err(TransportError::UnexpectedMessage.into()),
        };
        self.phase = Phase::Ready(step);
        Ok(Update::Progress)
    }

    /// Routes a real RX observation for the selected connection generation.
    /// Early responses before TX confirmation do not advance the transfer.
    pub fn on_rx(
        &mut self,
        generation: u64,
        observation: &Observed<CanFrame>,
        now: Duration,
        auth: Authorization,
    ) -> Result<Update, Error> {
        let endpoint = self.config.transport.endpoint;
        if generation != endpoint.generation
            || observation.id.source != endpoint.source
            || observation.channel != endpoint.channel
            || observation.direction != EventDirection::Rx
        {
            return Ok(Update::Ignored);
        }
        self.check(now, auth)?;
        if matches!(self.phase, Phase::Complete(_)) {
            return Ok(Update::Ignored);
        }
        if matches!(
            crate::canopen::decode(&observation.value),
            Ok(Some(crate::canopen::Message::Heartbeat(node, Heartbeat::BootUp)))
                if node == endpoint.node
        ) {
            return self.fail(TransportError::ServerRestarted.into());
        }
        if super::super::endpoint(&observation.value) != Some((endpoint.node, Side::Server)) {
            return Ok(Update::Ignored);
        }
        let Phase::Response { next, .. } = self.phase else {
            // Once initiation has actually been sent, an addressed abort
            // also terminates a burst while a later segment is being proposed.
            if self.ordinal > 0 && observation.value.data().first() == Some(&0x80) {
                if let Ok(Some((_, _, Control::Abort(object, code)))) =
                    decode_control(&observation.value)
                {
                    if object == self.object {
                        if self
                            .last_response_sequence
                            .is_some_and(|seq| observation.id.sequence <= seq)
                        {
                            return Err(TransportError::StaleResponse.into());
                        }
                        return self.fail(
                            TransportError::Abort(Evidence::new(observation, now, code)).into(),
                        );
                    }
                }
            }
            return Ok(Update::Ignored);
        };
        if self
            .last_response_sequence
            .is_some_and(|seq| observation.id.sequence <= seq)
        {
            return Err(TransportError::StaleResponse.into());
        }
        self.last_response_sequence = Some(observation.id.sequence);
        match self.process(next, observation, now) {
            Ok(update) => Ok(update),
            Err(error) => {
                if !matches!(
                    error,
                    Error::Transport(TransportError::Abort(_))
                        | Error::Transport(TransportError::ObjectMismatch)
                ) {
                    self.abort_code = match error {
                        Error::Transport(TransportError::ToggleMismatch) => Some(0x0503_0000),
                        Error::Transport(TransportError::SizeMismatch) => Some(0x0607_0010),
                        Error::Transport(TransportError::CapacityExceeded) => Some(0x0607_0012),
                        Error::Block(BlockError::Crc { .. } | BlockError::UnexpectedCrc) => {
                            Some(0x0504_0004)
                        }
                        Error::Block(BlockError::Size) => Some(0x0607_0010),
                        Error::Block(BlockError::Capacity) => Some(0x0607_0012),
                        Error::Block(
                            BlockError::Length(_)
                            | BlockError::Command(_)
                            | BlockError::InvalidBlockSize(_)
                            | BlockError::Sequence(_)
                            | BlockError::Padding(_)
                            | BlockError::Phase,
                        ) => Some(0x0504_0001),
                        Error::Transport(
                            TransportError::UnexpectedMessage | TransportError::Unsupported(_),
                        ) => Some(0x0504_0001),
                        _ => None,
                    };
                }
                self.fail(error)
            }
        }
    }
}
