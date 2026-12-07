//! Confirmed-transmission SDO client for one exclusive default connection.
//!
//! The owner supplies a current authorization decision on every action and
//! routes actual TX confirmations and RX observations. No hardware executor,
//! implicit retries, persistent configuration or permission grant is provided.

use super::{decode, Direction, Message, Mode, Object, Side};
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{Evidence, Heartbeat, NodeId},
    event::{ChannelId, EventDirection, Observed},
    SourceId,
};
use std::{borrow::Cow, time::Duration};

/// Connection and unique transaction epoch assigned by the transport owner.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Endpoint {
    /// Capture/transport source.
    pub source: SourceId,
    /// Logical channel within the source.
    pub channel: ChannelId,
    /// Default SDO server.
    pub node: NodeId,
    /// Unique operation generation; never reuse on a live connection.
    pub generation: u64,
}

/// Explicit permissions supplied by the owning transmission service.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Permission {
    /// No active SDO traffic.
    Denied,
    /// Upload requests only (these still transmit CAN frames).
    ReadOnly,
    /// Upload and download requests.
    ReadWrite,
}

/// Current authorization decision, not an independently verified grant.
///
/// The caller is responsible for device capability and heartbeat freshness
/// verification, exclusive ownership, and central revocation/cancellation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Authorization {
    /// Exact permitted connection and transaction generation.
    pub endpoint: Endpoint,
    /// Allowed active operations.
    pub permission: Permission,
    /// Fresh known server state, or None when unknown/stale.
    pub state: Option<Heartbeat>,
}

impl Authorization {
    pub(super) fn allows(self, endpoint: Endpoint, direction: Direction) -> bool {
        self.endpoint == endpoint
            && matches!(
                self.state,
                Some(Heartbeat::Operational | Heartbeat::PreOperational)
            )
            && match direction {
                Direction::Upload => self.permission != Permission::Denied,
                Direction::Download => self.permission == Permission::ReadWrite,
            }
    }
}

/// Bounded operation configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Config {
    /// Unique connection epoch.
    pub endpoint: Endpoint,
    /// Maximum application payload in either direction.
    pub max_payload: usize,
    /// Time allowed for an issued frame to be confirmed.
    pub confirmation_timeout: Duration,
    /// Inactivity deadline following a confirmed frame.
    pub response_timeout: Duration,
    /// Absolute operation lifetime, including scheduler delays.
    pub transfer_timeout: Duration,
}

/// One operation. A download borrows caller-owned immutable bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request<'a> {
    /// Read an Object Dictionary entry.
    Upload,
    /// Write exactly these bytes to an Object Dictionary entry.
    Download(&'a [u8]),
}

impl Request<'_> {
    pub(super) fn direction(self) -> Direction {
        match self {
            Self::Upload => Direction::Upload,
            Self::Download(_) => Direction::Download,
        }
    }
}

/// Typed confirmation token unique within the owning transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Token {
    /// Connection and transaction generation.
    pub endpoint: Endpoint,
    /// Frame ordinal within this transaction.
    pub index: u64,
}

/// A frame proposal; this has not yet been sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Proposal {
    /// Token to include in the actual TX result.
    pub token: Token,
    /// Exact CAN frame to submit to the authorized transport.
    pub frame: CanFrame,
}

/// Completion from a matching server response, not proof of persistence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Completion {
    /// Object addressed by the operation.
    pub object: Object,
    /// Transfer direction.
    pub direction: Direction,
    /// Meaningful length; None only for unknown-size expedited upload.
    pub size: Option<usize>,
    /// Original final response provenance.
    pub response: Evidence<()>,
}

/// Terminal protocol/transport errors and rejected API calls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Invalid capacity, timeout or object index.
    InvalidConfig,
    /// Requested data does not fit configured/wire limits.
    CapacityExceeded,
    /// Buffer reservation failed.
    AllocationFailed,
    /// Authorization revoked, wrong connection, or unknown/stopped server.
    Unauthorized,
    /// Caller clock regressed.
    TimeRegression,
    /// Absolute operation deadline reached.
    TransferTimeout,
    /// TX proposal not confirmed before its deadline.
    ConfirmationTimeout,
    /// Server response not observed before its deadline.
    ResponseTimeout,
    /// No corresponding pending proposal.
    NoPendingFrame,
    /// Confirmation token does not match the proposal.
    WrongConfirmation,
    /// Owning transport reported failure.
    TransmissionFailed,
    /// Capture or transport reported loss.
    CaptureLoss,
    /// Explicit cancellation/disconnect.
    Cancelled,
    /// Server boot-up invalidated the pending operation.
    ServerRestarted,
    /// Duplicate or older response observation.
    StaleResponse,
    /// Malformed server frame.
    Decode(super::DecodeError),
    /// Matching response was invalid for the current phase.
    UnexpectedMessage,
    /// Returned object address differs from requested object.
    ObjectMismatch,
    /// Segment toggle differs from expected value.
    ToggleMismatch,
    /// Declared or expected payload size disagrees with data.
    SizeMismatch,
    /// Unsupported block mode.
    Unsupported(u8),
    /// Matching server abort with original code and response provenance.
    Abort(Evidence<u32>),
    /// Frame construction invariant failed.
    Encode,
}

/// Externally visible transaction state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    /// A frame may be proposed.
    Ready,
    /// Waiting for an actual transmission result.
    WaitingConfirmation,
    /// Waiting for the matching server response.
    WaitingResponse,
    /// The matching final server response was received.
    Complete(Completion),
    /// Terminal failure.
    Failed(Error),
}

/// Scheduler result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Poll {
    /// Exactly one new proposal.
    Frame(Proposal),
    /// No new frame is due.
    Pending,
    /// Transfer completed.
    Complete(Completion),
}

/// Response processing result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Update {
    /// Unrelated, early or stale-generation traffic.
    Ignored,
    /// Valid intermediate response.
    Progress,
    /// Matching final response.
    Complete(Completion),
}

#[derive(Clone, Copy)]
enum Step {
    Initiate,
    UploadSegment(bool),
    DownloadSegment(bool),
}

#[derive(Clone, Copy)]
enum Await {
    UploadInit,
    DownloadInit {
        expedited: bool,
    },
    UploadSegment {
        toggle: bool,
    },
    DownloadSegment {
        toggle: bool,
        count: usize,
        last: bool,
    },
}

#[derive(Clone, Copy)]
enum Phase {
    Ready(Step),
    Confirm { next: Await, since: Duration },
    Response { next: Await, since: Duration },
    Complete(Completion),
    Failed(Error),
}

fn addressed(command: u8, object: Object) -> [u8; 8] {
    let [low, high] = object.index.to_le_bytes();
    [command, low, high, object.subindex, 0, 0, 0, 0]
}

fn frame(node: NodeId, data: &[u8; 8]) -> Result<CanFrame, Error> {
    let id = CanId::standard(0x600 + u16::from(node.get())).ok_or(Error::Encode)?;
    CanFrame::new(id, CanFrameFlags::CLASSIC, 8, data).map_err(|_| Error::Encode)
}

enum StoredRequest<'a> {
    Upload,
    Download(Cow<'a, [u8]>),
}

impl StoredRequest<'_> {
    fn view(&self) -> Request<'_> {
        match self {
            Self::Upload => Request::Upload,
            Self::Download(bytes) => Request::Download(bytes.as_ref()),
        }
    }
}

/// Single bounded SDO operation. Create a new exclusive connection epoch for
/// another operation; there is no SDO transaction ID on the wire.
///
/// The caller must guarantee no old responses can be delivered into a new
/// transaction, and cancel queued hardware work separately on revocation.
/// Confirmations describe actual successful transmission, not enqueue time.
pub struct Transfer<'a> {
    config: Config,
    object: Object,
    request: StoredRequest<'a>,
    phase: Phase,
    started: Duration,
    latest: Duration,
    ordinal: u64,
    acknowledged: usize,
    upload: Vec<u8>,
    indicated: Option<usize>,
    last_response_sequence: Option<u64>,
    abort_code: Option<u32>,
    abort_proposed: bool,
}

impl<'a> Transfer<'a> {
    /// Starts a transaction only with matching explicit authorization.
    pub fn new(
        config: Config,
        object: Object,
        request: Request<'a>,
        authorization: Authorization,
        now: Duration,
    ) -> Result<Self, Error> {
        let stored = match request {
            Request::Upload => StoredRequest::Upload,
            Request::Download(bytes) => StoredRequest::Download(Cow::Borrowed(bytes)),
        };
        Self::from_storage(config, object, stored, authorization, now)
    }

    fn validate(
        config: Config,
        object: Object,
        request: Request<'_>,
        authorization: Authorization,
    ) -> Result<(), Error> {
        if config.max_payload == 0
            || u32::try_from(config.max_payload).is_err()
            || config.confirmation_timeout.is_zero()
            || config.response_timeout.is_zero()
            || config.transfer_timeout.is_zero()
            || object.index == 0
        {
            return Err(Error::InvalidConfig);
        }
        if !authorization.allows(config.endpoint, request.direction()) {
            return Err(Error::Unauthorized);
        }
        if matches!(request, Request::Download(bytes) if bytes.len() > config.max_payload || u32::try_from(bytes.len()).is_err())
        {
            return Err(Error::CapacityExceeded);
        }
        Ok(())
    }

    fn from_storage(
        config: Config,
        object: Object,
        request: StoredRequest<'a>,
        authorization: Authorization,
        now: Duration,
    ) -> Result<Self, Error> {
        Self::validate(config, object, request.view(), authorization)?;
        let mut upload = Vec::new();
        if matches!(request, StoredRequest::Upload) {
            upload
                .try_reserve_exact(config.max_payload)
                .map_err(|_| Error::AllocationFailed)?;
        }
        Ok(Self {
            config,
            object,
            request,
            phase: Phase::Ready(Step::Initiate),
            started: now,
            latest: now,
            ordinal: 0,
            acknowledged: 0,
            upload,
            indicated: None,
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

    /// Only bytes acknowledged by the server, not proposed or merely sent.
    #[must_use]
    pub const fn acknowledged_bytes(&self) -> usize {
        self.acknowledged
    }

    /// Builds one explicit abort proposal after a correlated local protocol error.
    /// The caller still decides whether to submit it to a transport.
    pub fn propose_abort(&mut self, auth: Authorization) -> Result<Option<Proposal>, Error> {
        if !auth.allows(self.config.endpoint, self.request.view().direction()) {
            return Err(Error::Unauthorized);
        }
        let Some(code) = self.abort_code else {
            return Ok(None);
        };
        if self.abort_proposed {
            return Ok(None);
        }
        let mut data = addressed(0x80, self.object);
        data[4..8].copy_from_slice(&code.to_le_bytes());
        let frame = frame(self.config.endpoint.node, &data)?;
        self.abort_proposed = true;
        Ok(Some(Proposal {
            token: Token {
                endpoint: self.config.endpoint,
                index: self.ordinal,
            },
            frame,
        }))
    }

    /// Returns reconstructed upload bytes only after final success.
    #[must_use]
    pub fn uploaded(&self) -> Option<(Completion, &[u8])> {
        match (self.phase, self.request.view()) {
            (Phase::Complete(done), Request::Upload) => Some((done, self.upload.as_slice())),
            _ => None,
        }
    }

    fn fail<T>(&mut self, error: Error) -> Result<T, Error> {
        self.phase = Phase::Failed(error);
        self.upload.clear();
        Err(error)
    }

    /// Stops future proposals. The owner must cancel queued hardware work.
    pub fn cancel(&mut self) {
        if !matches!(self.phase, Phase::Complete(_) | Phase::Failed(_)) {
            let _ = self.fail::<()>(Error::Cancelled);
        }
    }

    /// Invalidates an in-flight transaction after a reported capture gap.
    pub fn note_loss(&mut self) {
        if !matches!(self.phase, Phase::Complete(_) | Phase::Failed(_)) {
            let _ = self.fail::<()>(Error::CaptureLoss);
        }
    }

    fn check(&mut self, now: Duration, auth: Authorization) -> Result<(), Error> {
        match self.phase {
            Phase::Complete(_) => return Ok(()),
            Phase::Failed(error) => return Err(error),
            _ => {}
        }
        if !auth.allows(self.config.endpoint, self.request.view().direction()) {
            return self.fail(Error::Unauthorized);
        }
        if now < self.latest {
            return self.fail(Error::TimeRegression);
        }
        self.latest = now;
        if now - self.started >= self.config.transfer_timeout {
            return self.fail(Error::TransferTimeout);
        }
        match self.phase {
            Phase::Confirm { since, .. } if now - since >= self.config.confirmation_timeout => {
                self.fail(Error::ConfirmationTimeout)
            }
            Phase::Response { since, .. } if now - since >= self.config.response_timeout => {
                self.fail(Error::ResponseTimeout)
            }
            _ => Ok(()),
        }
    }

    fn proposal(&self, step: Step) -> Result<([u8; 8], Await), Error> {
        match (step, self.request.view()) {
            (Step::Initiate, Request::Upload) => {
                Ok((addressed(0x40, self.object), Await::UploadInit))
            }
            (Step::Initiate, Request::Download(bytes)) if (1..=4).contains(&bytes.len()) => {
                let mut data = addressed(0x23 | ((4 - bytes.len()) as u8) << 2, self.object);
                data[4..4 + bytes.len()].copy_from_slice(bytes);
                Ok((data, Await::DownloadInit { expedited: true }))
            }
            (Step::Initiate, Request::Download(bytes)) => {
                let mut data = addressed(0x21, self.object);
                data[4..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
                Ok((data, Await::DownloadInit { expedited: false }))
            }
            (Step::UploadSegment(toggle), Request::Upload) => {
                let mut data = [0; 8];
                data[0] = 0x60 | (u8::from(toggle) << 4);
                Ok((data, Await::UploadSegment { toggle }))
            }
            (Step::DownloadSegment(toggle), Request::Download(bytes)) => {
                let remaining = &bytes[self.acknowledged..];
                let count = remaining.len().min(7);
                let last = remaining.len() <= 7;
                let mut data = [0; 8];
                data[0] = (u8::from(toggle) << 4) | (((7 - count) as u8) << 1) | u8::from(last);
                data[1..1 + count].copy_from_slice(&remaining[..count]);
                Ok((
                    data,
                    Await::DownloadSegment {
                        toggle,
                        count,
                        last,
                    },
                ))
            }
            _ => Err(Error::UnexpectedMessage),
        }
    }

    /// Proposes at most one frame; poll also enforces idle deadlines and
    /// revocation even when no response is received.
    pub fn poll(&mut self, now: Duration, auth: Authorization) -> Result<Poll, Error> {
        self.check(now, auth)?;
        match self.phase {
            Phase::Complete(done) => Ok(Poll::Complete(done)),
            Phase::Ready(step) => {
                let (data, next) = match self.proposal(step) {
                    Ok(value) => value,
                    Err(error) => return self.fail(error),
                };
                let frame = match frame(self.config.endpoint.node, &data) {
                    Ok(frame) => frame,
                    Err(error) => return self.fail(error),
                };
                self.phase = Phase::Confirm { next, since: now };
                Ok(Poll::Frame(Proposal {
                    token: Token {
                        endpoint: self.config.endpoint,
                        index: self.ordinal,
                    },
                    frame,
                }))
            }
            _ => Ok(Poll::Pending),
        }
    }

    /// Consumes the actual transport result, never an enqueue notification.
    /// A wrong or duplicate token does not advance this operation.
    pub fn confirm(
        &mut self,
        token: Token,
        sent: bool,
        now: Duration,
        auth: Authorization,
    ) -> Result<(), Error> {
        self.check(now, auth)?;
        let Phase::Confirm { next, .. } = self.phase else {
            return Err(Error::NoPendingFrame);
        };
        if token.endpoint != self.config.endpoint || token.index != self.ordinal {
            return Err(Error::WrongConfirmation);
        }
        if !sent {
            return self.fail(Error::TransmissionFailed);
        }
        self.ordinal += 1;
        self.phase = Phase::Response { next, since: now };
        Ok(())
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.len() > self.config.max_payload - self.upload.len() {
            return Err(Error::CapacityExceeded);
        }
        self.upload.extend_from_slice(bytes);
        Ok(())
    }

    fn object_matches(&self, object: Object) -> Result<(), Error> {
        if self.object != object {
            Err(Error::ObjectMismatch)
        } else {
            Ok(())
        }
    }

    fn finish(
        &mut self,
        observation: &Observed<CanFrame>,
        now: Duration,
        size: Option<usize>,
    ) -> Update {
        let done = Completion {
            object: self.object,
            direction: self.request.view().direction(),
            size,
            response: Evidence::new(observation, now, ()),
        };
        self.phase = Phase::Complete(done);
        Update::Complete(done)
    }

    fn process(
        &mut self,
        next: Await,
        message: Message,
        observation: &Observed<CanFrame>,
        now: Duration,
    ) -> Result<Update, Error> {
        if let Message::Abort(object, code) = message {
            self.object_matches(object)?;
            return Err(Error::Abort(Evidence::new(observation, now, code)));
        }
        if let Message::Unsupported(command) = message {
            return Err(Error::Unsupported(command));
        }
        let step = match (next, message) {
            (Await::UploadInit, Message::UploadResponse(object, mode)) => {
                self.object_matches(object)?;
                match mode {
                    Mode::Expedited { bytes, size } => {
                        let size = size.map(usize::from);
                        self.append(&bytes[..size.unwrap_or(4)])?;
                        self.acknowledged = self.upload.len();
                        return Ok(self.finish(observation, now, size));
                    }
                    Mode::Segmented(size) => {
                        self.indicated = size.map(|size| size as usize);
                        if self
                            .indicated
                            .is_some_and(|size| size > self.config.max_payload)
                        {
                            return Err(Error::CapacityExceeded);
                        }
                        Step::UploadSegment(false)
                    }
                }
            }
            (Await::DownloadInit { expedited }, Message::DownloadResponse(object)) => {
                self.object_matches(object)?;
                if expedited {
                    let Request::Download(bytes) = self.request.view() else {
                        return Err(Error::UnexpectedMessage);
                    };
                    self.acknowledged = bytes.len();
                    return Ok(self.finish(observation, now, Some(bytes.len())));
                }
                Step::DownloadSegment(false)
            }
            (
                Await::UploadSegment { toggle },
                Message::Segment {
                    toggle: actual,
                    last,
                    bytes,
                    size,
                },
            ) => {
                if actual != toggle {
                    return Err(Error::ToggleMismatch);
                }
                if size == 0 && !last {
                    return Err(Error::SizeMismatch);
                }
                self.append(&bytes[..usize::from(size)])?;
                if self.indicated.is_some_and(|size| {
                    self.upload.len() > size || (last && self.upload.len() != size)
                }) {
                    return Err(Error::SizeMismatch);
                }
                self.acknowledged = self.upload.len();
                if last {
                    return Ok(self.finish(observation, now, Some(self.upload.len())));
                }
                Step::UploadSegment(!toggle)
            }
            (
                Await::DownloadSegment {
                    toggle,
                    count,
                    last,
                },
                Message::DownloadSegmentResponse(actual),
            ) => {
                if actual != toggle {
                    return Err(Error::ToggleMismatch);
                }
                self.acknowledged += count;
                if last {
                    return Ok(self.finish(observation, now, Some(self.acknowledged)));
                }
                Step::DownloadSegment(!toggle)
            }
            _ => return Err(Error::UnexpectedMessage),
        };
        self.phase = Phase::Ready(step);
        Ok(Update::Progress)
    }

    /// Consumes an RX observation for the explicitly routed operation epoch.
    ///
    /// Early replies before TX confirmation do not advance state. The owner
    /// must deliver actual TX/RX completion in transport order. A valid
    /// matching server boot-up terminates an unfinished operation.
    pub fn on_rx(
        &mut self,
        generation: u64,
        observation: &Observed<CanFrame>,
        now: Duration,
        auth: Authorization,
    ) -> Result<Update, Error> {
        let endpoint = self.config.endpoint;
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
            return self.fail(Error::ServerRestarted);
        }
        let Phase::Response { next, .. } = self.phase else {
            return Ok(Update::Ignored);
        };
        if super::endpoint(&observation.value) != Some((endpoint.node, Side::Server)) {
            return Ok(Update::Ignored);
        }
        if self
            .last_response_sequence
            .is_some_and(|seq| observation.id.sequence <= seq)
        {
            return Err(Error::StaleResponse);
        }
        self.last_response_sequence = Some(observation.id.sequence);
        let message = match decode(&observation.value) {
            Ok(Some(frame)) => frame.message,
            Ok(None) => return Ok(Update::Ignored),
            Err(error) => return self.fail(Error::Decode(error)),
        };
        match self.process(next, message, observation, now) {
            Ok(update) => Ok(update),
            Err(error) => {
                if !matches!(error, Error::Abort(_) | Error::ObjectMismatch) {
                    self.abort_code = match error {
                        Error::ToggleMismatch => Some(0x0503_0000),
                        Error::SizeMismatch => Some(0x0607_0010),
                        Error::CapacityExceeded => Some(0x0607_0012),
                        Error::UnexpectedMessage | Error::Unsupported(_) => Some(0x0504_0001),
                        _ => None,
                    };
                }
                self.fail(error)
            }
        }
    }
}

impl Transfer<'static> {
    /// Copies a bounded download payload into immutable operation-owned storage.
    /// The caller can release or modify its input as soon as this returns.
    /// Uploads reserve their bounded result storage as in the borrowed API.
    pub fn new_owned(
        config: Config,
        object: Object,
        request: Request<'_>,
        authorization: Authorization,
        now: Duration,
    ) -> Result<Self, Error> {
        Self::validate(config, object, request, authorization)?;
        let stored = match request {
            Request::Upload => StoredRequest::Upload,
            Request::Download(bytes) => {
                let mut owned = Vec::new();
                owned
                    .try_reserve_exact(bytes.len())
                    .map_err(|_| Error::AllocationFailed)?;
                owned.extend_from_slice(bytes);
                StoredRequest::Download(Cow::Owned(owned))
            }
        };
        Self::from_storage(config, object, stored, authorization, now)
    }
}
