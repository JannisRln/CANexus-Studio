//! One active UDS request on a real or simulated CAN route, without I/O.
//!
//! [`ActiveRequest`] joins the UDS [`Client`] with the ISO-TP sender and
//! receiver. It proposes at most one unconfirmed frame at a time. The host
//! owns authorization, scheduling and the bus: it transmits each proposal,
//! confirms it and feeds back every captured frame of the channel, including
//! the echoes of its own frames. Deadlines use the host clock; the reported
//! times come from the capture timestamps.

use crate::{transaction::elapsed, Route};
use canexus_core::{
    can::{CanFrame, CanFrameFlags},
    event::{EventDirection, Observed, RawEventId},
    time::EventTimestamp,
    uds::{
        Authorization, Client, ClientConfig, CodecError, Request, Response, Tick, UdsError,
        DEFAULT_MAX_PAYLOAD,
    },
};
use canexus_plugin_isotp::{
    decode,
    receive::{FlowPoll, ReceiveTransfer, RxConfig, RxError, RxEvent},
    transmit::{Padding, Poll, SendTransfer, Status as SendStatus, TxConfig, TxError, TxLink},
    Addressing, Pci, SeparationTime,
};
use std::{collections::VecDeque, time::Duration};

/// Most transport frames kept in one [`Report`].
pub const REPORT_FRAMES: usize = 256;
/// Fill byte recommended by ISO 15765-2.
const PADDING: Padding = Padding::Eight(0xcc);
/// Network layer timeouts (N_As, N_Bs) and the wait for a consecutive frame
/// (N_Cr) plus the delivery latency of a capture host.
const FLOW_TIMEOUT: Duration = Duration::from_secs(1);
const CONSECUTIVE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Shortest wait for the first own frame to be captured. A busy host can
/// deliver it later than a short response timeout.
const ECHO_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest transfer of one segmented request or response.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
/// P2* of ISO 14229-2; the response timeout is added for host latency.
const P2_STAR: Duration = Duration::from_secs(5);
/// Frames held back while a transmission is not confirmed yet.
const DEFERRED_LIMIT: usize = 64;
/// Own frames whose echo was not captured yet.
const ECHO_LIMIT: usize = 64;
/// Suppressed TesterPresent. Any tester may send it at any time.
const KEEP_ALIVE: [u8; 3] = [0x02, 0x3e, 0x80];

/// CAN format of a request, its flow control and its response.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Format {
    /// Classic CAN with 8 bytes per frame.
    #[default]
    Classic,
    /// CAN FD with up to 64 bytes per frame. Short frames have 8 bytes.
    Fd {
        /// Send the data phase at the data bit rate.
        bit_rate_switch: bool,
    },
}

impl Format {
    /// Whether the channel has to support CAN FD.
    #[must_use]
    pub const fn is_fd(self) -> bool {
        matches!(self, Self::Fd { .. })
    }

    fn flags(self) -> CanFrameFlags {
        match self {
            Self::Classic => CanFrameFlags::CLASSIC,
            Self::Fd { bit_rate_switch } => CanFrameFlags {
                bit_rate_switch,
                ..CanFrameFlags::FD
            },
        }
    }

    /// Longest request that needs only one frame.
    pub(crate) const fn single_capacity(self) -> usize {
        match self {
            Self::Classic => 7,
            Self::Fd { .. } => 62,
        }
    }

    const fn max_dlc(self) -> u8 {
        match self {
            Self::Classic => 8,
            Self::Fd { .. } => 15,
        }
    }
}

fn link(route: Route, format: Format) -> Option<TxLink> {
    TxLink::new(
        route.request,
        Addressing::Normal,
        format.flags(),
        format.max_dlc(),
        PADDING,
    )
    .ok()
}

/// The TesterPresent frame that keeps a session active and has no answer.
#[must_use]
pub fn keep_alive_frame(route: Route, format: Format) -> Option<CanFrame> {
    let mut data = [0xcc; 8];
    data[..3].copy_from_slice(&KEEP_ALIVE);
    CanFrame::new(route.request, format.flags(), 8, &data).ok()
}

/// Whether this is a TesterPresent without an answer.
pub(crate) fn is_keep_alive(frame: &CanFrame) -> bool {
    frame.data().starts_with(&KEEP_ALIVE)
}

/// Whether `seen` is the echo of `own`. The controller sets the error state
/// indicator of an FD frame, not the sender.
fn is_echo(own: &CanFrame, seen: &CanFrame) -> bool {
    let sent = |frame: &CanFrame| CanFrameFlags {
        error_state_indicator: false,
        ..frame.flags()
    };
    own.id() == seen.id() && sent(own) == sent(seen) && own.data() == seen.data()
}

/// Why a request ended without a usable response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Failure {
    /// UDS level: timeout, mismatch or malformed response.
    Uds(UdsError),
    /// ISO-TP level while the request was sent.
    Request(TxError),
    /// ISO-TP level while the response was received.
    Response(RxError),
    /// The host sent the request, but its echo was never captured.
    NotOnBus,
    /// The ECU answered before the segmented request was complete.
    EarlyResponse(Vec<u8>),
    /// Another tester or send job used the request identifier meanwhile.
    OtherSender,
    /// More frames arrived than can wait for a pending confirmation.
    Overflow,
    /// The adapter did not send a frame.
    Send(String),
    /// A request to all ECUs has to fit one frame.
    NotSingleFrame,
    /// Ended by the host.
    Cancelled(String),
}

/// One captured transport frame of the request.
#[derive(Clone, Debug, PartialEq)]
pub struct ReportFrame {
    /// Trace identity.
    pub id: RawEventId,
    /// `Tx` for frames of this tester.
    pub direction: EventDirection,
    /// Bus time since the first request frame, if the clock allows it.
    pub at: Option<Duration>,
    /// The frame.
    pub frame: CanFrame,
}

/// Result of one finished request with its raw bytes and frames.
///
/// `Debug` never shows payloads: they may hold security material.
#[derive(Clone, PartialEq)]
pub struct Report {
    pub route: Route,
    pub request: Request,
    pub request_bytes: Vec<u8>,
    /// Final response, empty without one.
    pub response_bytes: Vec<u8>,
    /// `Ok(None)` for a suppressed positive response.
    pub result: Result<Option<Response>, Failure>,
    /// Number of NRC 0x78 answers.
    pub pending: u8,
    /// Bus time from the end of the request to the first response frame.
    pub first_response: Option<Duration>,
    /// Bus time from the end of the request to the end of the response.
    pub elapsed: Option<Duration>,
    pub frames: Vec<ReportFrame>,
    pub omitted: usize,
}

impl std::fmt::Debug for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Report")
            .field("route", &self.route)
            .field("sid", &self.request.sid())
            .field("request_len", &self.request_bytes.len())
            .field("response_len", &self.response_bytes.len())
            .field("failed", &self.result.is_err())
            .field("pending", &self.pending)
            .field("frames", &self.frames.len())
            .finish_non_exhaustive()
    }
}

/// Visible progress of a running request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Progress {
    /// Request bytes confirmed on the bus.
    Sending { sent: usize, total: usize },
    /// Waiting for a response after this many NRC 0x78.
    Waiting { pending: u8 },
    /// Response bytes received.
    Receiving { received: usize, total: usize },
    /// Waiting for further ECUs after this many have started to answer.
    Collecting { ecus: usize },
}

#[derive(Clone, Copy)]
enum Proposal {
    Data(u32),
    Flow(u32),
}

/// A running request. See the module documentation.
pub struct ActiveRequest {
    route: Route,
    request: Request,
    request_bytes: Vec<u8>,
    client: Client,
    sender: Option<SendTransfer<Vec<u8>>>,
    receiver: ReceiveTransfer<Vec<u8>>,
    rx: RxConfig,
    receiving: Option<(usize, usize)>,
    pending: u8,
    proposal: Option<Proposal>,
    deferred: VecDeque<Observed<CanFrame>>,
    echoes: VecDeque<CanFrame>,
    timeout: Duration,
    /// Deadline for the first echo, once the whole request is handed over.
    echo_deadline: Option<Duration>,
    start: Option<EventTimestamp>,
    request_end: Option<EventTimestamp>,
    first: Option<EventTimestamp>,
    end: Option<EventTimestamp>,
    frames: Vec<ReportFrame>,
    omitted: usize,
    clock: Duration,
    report: Option<Report>,
}

impl ActiveRequest {
    /// Checks the authorization and prepares the first frame. Sends nothing.
    ///
    /// `timeout` is the longest wait for the first response frame. It starts
    /// when the request is known to be on the bus and has to cover P2 of the ECU and the delivery latency of the host. A read of
    /// several DIDs needs `did_lengths` for all but the last one.
    ///
    /// # Errors
    ///
    /// The request is not authorized, cannot be encoded or has no valid route.
    pub fn begin(
        route: Route,
        format: Format,
        request: Request,
        authorization: &Authorization,
        timeout: Duration,
        did_lengths: Vec<(u16, usize)>,
        now: Duration,
    ) -> Result<Self, Failure> {
        if route.request == route.response {
            return Err(Failure::Request(TxError::InvalidConfig));
        }
        Self::prepare(
            route,
            format,
            request,
            authorization,
            timeout,
            did_lengths,
            now,
        )
    }

    /// [`Self::begin`] for any route.
    pub(crate) fn prepare(
        route: Route,
        format: Format,
        request: Request,
        authorization: &Authorization,
        timeout: Duration,
        did_lengths: Vec<(u16, usize)>,
        now: Duration,
    ) -> Result<Self, Failure> {
        let mut client = Client::new(
            ClientConfig {
                p2: timeout,
                p2_star: P2_STAR.saturating_add(timeout),
                confirmation_timeout: TRANSFER_TIMEOUT,
                max_pending: u8::MAX,
                max_payload: DEFAULT_MAX_PAYLOAD,
                did_lengths,
            },
            now,
        )
        .map_err(Failure::Uds)?;
        let bytes = client
            .begin(authorization, request.clone(), now)
            .map_err(Failure::Uds)?
            .bytes;
        let link = link(route, format).ok_or(Failure::Request(TxError::InvalidConfig))?;
        let sender = SendTransfer::new(
            TxConfig {
                link,
                flow_id: route.response,
                flow_addressing: Addressing::Normal,
                max_payload: DEFAULT_MAX_PAYLOAD,
                flow_timeout: FLOW_TIMEOUT,
                confirmation_timeout: FLOW_TIMEOUT,
                max_wait_frames: 32,
            },
            bytes.clone(),
            now,
        )
        .map_err(Failure::Request)?;
        let rx = RxConfig {
            data_id: route.response,
            data_addressing: Addressing::Normal,
            flow_link: link,
            block_size: 0,
            separation_time: SeparationTime::Milliseconds(0),
            flow_timeout: FLOW_TIMEOUT,
            consecutive_timeout: CONSECUTIVE_TIMEOUT,
        };
        Ok(Self {
            receiver: receiver(rx, now).map_err(Failure::Response)?,
            route,
            request,
            request_bytes: bytes,
            client,
            sender: Some(sender),
            rx,
            receiving: None,
            pending: 0,
            proposal: None,
            deferred: VecDeque::new(),
            echoes: VecDeque::new(),
            timeout,
            echo_deadline: None,
            start: None,
            request_end: None,
            first: None,
            end: None,
            frames: Vec::new(),
            omitted: 0,
            clock: now,
            report: None,
        })
    }

    /// Continues with the answer to a request that `echo` has sent already.
    pub(crate) fn already_sent(
        mut self,
        echo: &Observed<CanFrame>,
        now: Duration,
    ) -> Result<Self, Failure> {
        self.sender = None;
        self.client.confirm_sent(now).map_err(Failure::Uds)?;
        self.start = Some(echo.timestamp);
        self.request_end = Some(echo.timestamp);
        self.keep(echo);
        Ok(self)
    }

    /// Whether the first frame of the request was captured.
    pub(crate) fn on_bus(&self) -> bool {
        self.start.is_some()
    }

    /// The route of this request.
    #[must_use]
    pub fn route(&self) -> Route {
        self.route
    }

    /// The result, once the request has ended.
    #[must_use]
    pub fn report(&self) -> Option<&Report> {
        self.report.as_ref()
    }

    /// Takes the result out of a finished request.
    #[must_use]
    pub fn into_report(self) -> Option<Report> {
        self.report
    }

    /// Current progress.
    #[must_use]
    pub fn progress(&self) -> Progress {
        if let Some(sender) = &self.sender {
            Progress::Sending {
                sent: sender.confirmed_bytes(),
                total: self.request_bytes.len(),
            }
        } else if let Some((received, total)) = self.receiving {
            Progress::Receiving { received, total }
        } else {
            Progress::Waiting {
                pending: self.pending,
            }
        }
    }

    fn advance(&mut self, now: Duration) -> Duration {
        self.clock = self.clock.max(now);
        self.clock
    }

    fn finish(&mut self, result: Result<Option<Response>, Failure>, response: Vec<u8>) {
        if self.report.is_some() {
            return;
        }
        self.client.cancel();
        let since = |end: Option<EventTimestamp>| {
            elapsed(self.request_end?, end?).map(Duration::from_nanos)
        };
        self.report = Some(Report {
            route: self.route,
            request: self.request.clone(),
            request_bytes: self.request_bytes.clone(),
            response_bytes: response,
            result,
            pending: self.pending,
            first_response: since(self.first),
            elapsed: since(self.end),
            frames: std::mem::take(&mut self.frames),
            omitted: self.omitted,
        });
    }

    pub(crate) fn fail(&mut self, failure: Failure) {
        // A captured but unusable response stays visible.
        let raw = match &failure {
            Failure::Uds(UdsError::Mismatch { raw, .. } | UdsError::Malformed { raw, .. })
            | Failure::EarlyResponse(raw) => raw.clone(),
            _ => Vec::new(),
        };
        self.finish(Err(failure), raw);
    }

    /// Ends the request. The host withdraws a frame it has not sent yet.
    pub fn cancel(&mut self, reason: &str) {
        self.fail(Failure::Cancelled(reason.to_owned()));
    }

    /// The adapter did not send the proposed frame.
    pub fn send_failed(&mut self, reason: &str) {
        self.fail(Failure::Send(reason.to_owned()));
    }

    /// Checks the deadlines and proposes the next frame, if one is due.
    ///
    /// The host must answer a proposal with [`Self::confirm`] or
    /// [`Self::send_failed`] before the next one is made.
    pub fn poll(&mut self, now: Duration) -> Option<CanFrame> {
        let now = self.advance(now);
        if self.report.is_some() {
            return None;
        }
        let frame = if let Some(sender) = &mut self.sender {
            match sender.poll(now) {
                Ok(Poll::Frame { index, frame }) => Some((Proposal::Data(index), frame)),
                Ok(_) => None,
                Err(error) => {
                    self.fail(Failure::Request(error));
                    return None;
                }
            }
        } else {
            match self.receiver.poll_flow(now) {
                Ok(FlowPoll::Frame { index, frame }) => Some((Proposal::Flow(index), frame)),
                Ok(_) => None,
                Err(error) => {
                    self.fail(Failure::Response(error));
                    return None;
                }
            }
        };
        if let Some((proposal, frame)) = frame {
            self.proposal = Some(proposal);
            if self.echoes.len() >= ECHO_LIMIT {
                self.echoes.pop_front();
            }
            self.echoes.push_back(frame);
            return Some(frame);
        }
        if let Some(deadline) = self.echo_deadline {
            if now >= deadline {
                self.fail(Failure::NotOnBus);
            }
        } else if self.sender.is_none() {
            match self.client.tick(now) {
                Ok(Tick::Done(done)) => self.finish(Ok(done.response), done.response_bytes),
                Ok(_) => {}
                Err(error) => self.fail(Failure::Uds(error)),
            }
        }
        None
    }

    /// The adapter accepted the proposed frame.
    pub fn confirm(&mut self, now: Duration) {
        let now = self.advance(now);
        if self.report.is_some() {
            return;
        }
        match (self.proposal.take(), &mut self.sender) {
            (Some(Proposal::Data(index)), Some(sender)) => {
                if let Err(error) = sender.confirm_sent(index, now) {
                    return self.fail(Failure::Request(error));
                }
                if sender.status() == SendStatus::Complete {
                    self.sender = None;
                    if self.start.is_none() {
                        self.echo_deadline = Some(now + self.timeout.max(ECHO_TIMEOUT));
                    } else if let Err(error) = self.client.confirm_sent(now) {
                        return self.fail(Failure::Uds(error));
                    }
                }
            }
            (Some(Proposal::Flow(index)), None) => {
                if let Err(error) = self.receiver.confirm_flow(index, now) {
                    return self.fail(Failure::Response(error));
                }
            }
            _ => return,
        }
        while let Some(event) = self.deferred.pop_front() {
            self.receive(&event, now);
        }
    }

    /// Feeds one captured frame. Frames of other routes are ignored.
    pub fn observe(&mut self, event: &Observed<CanFrame>, now: Duration) {
        let now = self.advance(now);
        if self.report.is_some() || event.channel != self.route.channel {
            return;
        }
        let id = event.value.id();
        if id == self.route.request {
            if event.direction == EventDirection::Tx {
                if let Some(at) = self
                    .echoes
                    .iter()
                    .position(|own| is_echo(own, &event.value))
                {
                    self.echoes.drain(..=at);
                    self.start.get_or_insert(event.timestamp);
                    if self.first.is_none() {
                        self.request_end = Some(event.timestamp);
                    }
                    self.keep(event);
                    if self.echo_deadline.take().is_some() {
                        if let Err(error) = self.client.confirm_sent(now) {
                            self.fail(Failure::Uds(error));
                        }
                    }
                    return;
                }
            }
            if self.start.is_some() && !is_keep_alive(&event.value) {
                self.fail(Failure::OtherSender);
            }
        } else if id == self.route.response
            && event.direction == EventDirection::Rx
            // Older frames answer an earlier request.
            && self.start.is_some()
        {
            self.keep(event);
            if self.proposal.is_some() {
                // The response can be captured before the adapter's report.
                if self.deferred.len() >= DEFERRED_LIMIT {
                    return self.fail(Failure::Overflow);
                }
                self.deferred.push_back(*event);
            } else {
                self.receive(event, now);
            }
        }
    }

    fn keep(&mut self, event: &Observed<CanFrame>) {
        if self.frames.len() >= REPORT_FRAMES {
            self.omitted += 1;
            return;
        }
        let at = self
            .start
            .and_then(|start| elapsed(start, event.timestamp))
            .map(Duration::from_nanos);
        self.frames.push(ReportFrame {
            id: event.id,
            direction: event.direction,
            at,
            frame: event.value,
        });
    }

    fn receive(&mut self, event: &Observed<CanFrame>, now: Duration) {
        if self.report.is_some() {
            return;
        }
        if let Some(sender) = &mut self.sender {
            match sender.on_flow_control(&event.value, now) {
                Ok(true) => {}
                Ok(false) => {
                    if let Ok(Pci::Single(data)) = decode(&event.value, Addressing::Normal) {
                        let data = data.to_vec();
                        self.fail(Failure::EarlyResponse(data));
                    }
                }
                Err(error) => self.fail(Failure::Request(error)),
            }
            return;
        }
        let message = match self.receiver.on_frame(&event.value, now) {
            Ok(RxEvent::Complete(data)) => data.to_vec(),
            Ok(RxEvent::InProgress(_)) => {
                self.first.get_or_insert(event.timestamp);
                self.receiving = self.receiver.progress().map(|p| (p.received, p.total));
                if let Ok(Pci::First { data, .. }) = decode(&event.value, Addressing::Normal) {
                    if let Err(error) = self.client.on_response_start(data, now, TRANSFER_TIMEOUT) {
                        self.fail(Failure::Uds(error));
                    }
                }
                return;
            }
            Ok(_) => return,
            Err(error) => return self.fail(Failure::Response(error)),
        };
        self.first.get_or_insert(event.timestamp);
        self.end = Some(event.timestamp);
        self.receiving = None;
        match self.client.on_message(&message, now) {
            Ok(Some(done)) => self.finish(Ok(done.response), message),
            Ok(None) => {
                self.pending = self.pending.saturating_add(1);
                match receiver(self.rx, now) {
                    Ok(next) => self.receiver = next,
                    Err(error) => self.fail(Failure::Response(error)),
                }
            }
            Err(error) => self.fail(Failure::Uds(error)),
        }
    }
}

fn receiver(config: RxConfig, now: Duration) -> Result<ReceiveTransfer<Vec<u8>>, RxError> {
    ReceiveTransfer::new(config, vec![0; DEFAULT_MAX_PAYLOAD], now)
}

/// Whether a positive multi-DID response could not be split into its DIDs.
#[must_use]
pub fn unknown_did_length(failure: &Failure) -> Option<u16> {
    match failure {
        Failure::Uds(UdsError::Malformed {
            error: CodecError::UnknownDidLength(did),
            ..
        }) => Some(*did),
        _ => None,
    }
}
