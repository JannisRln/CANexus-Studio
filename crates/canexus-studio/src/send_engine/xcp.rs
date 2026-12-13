//! Exclusive Classic CAN session with optional build verification and predefined DAQ.
use super::{canopen::Context, TxEngine};
use canexus_core::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed},
    transmit::{JobId, RequestId, TxAuthorization, TxRequest, TxScheduler},
    xcp::{
        can_transport::{CanEndpoint, Config, TxPadding},
        daq::{self, Control, ListSpec, Reply},
        identity::{BuildIdContract, Compatibility, CompleteIdentity},
        AddressGranularity, ConnectionInfo, Identification, Response, Session,
    },
    SourceId,
};
use std::{collections::VecDeque, sync::Arc, time::Duration};
const HISTORY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Check,
    Session,
    Daq(ListSpec),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Expected {
    pub kind: u8,
    len: usize,
    id: [u8; 64],
}

impl Expected {
    pub(crate) fn new(kind: u8, bytes: &[u8]) -> Option<Self> {
        BuildIdContract::new(kind)?;
        if bytes.is_empty() {
            return None;
        }
        let mut id = [0; 64];
        id.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(Self {
            kind,
            len: bytes.len(),
            id,
        })
    }
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.id[..self.len]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Probe {
    pub mode: Mode,
    pub identity: Option<Expected>,
    pub generation: u64,
    pub source: SourceId,
    pub channel: ChannelId,
    pub master: CanId,
    pub slave: CanId,
    pub exclusive_confirmed: bool,
}

impl Probe {
    pub(crate) fn valid(self) -> bool {
        self.exclusive_confirmed
            && self
                .identity
                .is_none_or(|id| BuildIdContract::new(id.kind).is_some())
            && !matches!(self.mode, Mode::Daq(spec) if spec.prescaler == 0)
            && self.source == crate::capture::SOURCE
            && self.generation != 0
            && self.master != self.slave
            && self.master.is_extended() == self.slave.is_extended()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Phase {
    #[default]
    Idle,
    Quiet,
    Connecting,
    Preparing(&'static str),
    Online(ConnectionInfo),
    Measuring {
        first_pid: u8,
        packets: u64,
        latest: Option<CanFrame>,
    },
    Disconnecting,
    Verified(ConnectionInfo),
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Status {
    pub probe: Option<Probe>,
    pub phase: Phase,
    pub compatibility: Option<Compatibility>,
    pub samples: Arc<[(u64, CanFrame)]>,
    pub data_offset: usize,
    pub reason: Option<&'static str>,
}

impl Status {
    pub(crate) fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Quiet
                | Phase::Connecting
                | Phase::Disconnecting
                | Phase::Preparing(_)
                | Phase::Online(_)
                | Phase::Measuring { .. }
        )
    }
}

struct Pending {
    probe: Probe,
    end: bool,
    closing: Option<(Duration, u64)>,
    width: usize,
    granularity: usize,
    stream: Option<Stream>,
    identity: Vec<u8>,
    processor: Option<daq::ProcessorInfo>,
    endpoint: CanEndpoint,
    session: Session,
    since: Duration,
    poll: Option<u64>,
    job: Option<JobId>,
    dispatched: Option<(RequestId, CanFrame)>,
    confirmed: bool,
    echo: bool,
    reply: Option<CanFrame>,
    info: Option<ConnectionInfo>,
}

#[derive(Default)]
pub(super) struct Controller {
    pub(super) status: Status,
    pending: Option<Pending>,
    used: bool,
}

impl TxEngine {
    pub(crate) fn probe_status(&self) -> &Status {
        &self.xcp.status
    }

    pub(crate) fn cancel_probe(&mut self, reason: &str) {
        if let Some(mut pending) = self.xcp.pending.take() {
            if let Some(job) = pending.job.take() {
                self.scheduler.withdraw_job(job);
            }
            self.xcp.status.phase = Phase::Failed(reason.into());
            self.dirty = true;
        }
    }

    pub(crate) fn refuse_probe(&mut self, probe: Probe, reason: &str) {
        if !self.probe_status().busy() {
            self.xcp.status = Status {
                probe: Some(probe),
                phase: Phase::Failed(reason.into()),
                ..Status::default()
            };
            self.dirty = true;
        }
    }

    pub(crate) fn begin_probe(&mut self, probe: Probe, now: Duration) {
        if self.probe_status().busy() {
            return;
        }
        let Some((context, _, loss)) = self.canopen.capture_evidence() else {
            self.refuse_probe(probe, "Requires one physical CAN channel");
            return;
        };
        if !probe.valid()
            || !self.is_armed()
            || !self.physical
            || self.xcp.used
            || context.channel != probe.channel
            || context.source != probe.source
            || context.generation != probe.generation
            || loss
            || self.canopen.busy()
            || self.nmt.status().busy()
            || self.sequences.has_active()
            || !idle(&self.scheduler)
        {
            self.refuse_probe(
                probe,
                "Start a fresh, exclusive TX-enabled capture and confirm the exact route",
            );
            return;
        }
        let Ok(endpoint) = CanEndpoint::new(Config {
            source: probe.source,
            channel: probe.channel,
            request_id: probe.master,
            response_id: probe.slave,
            format: CanFormat::Classic,
            max_dlc: 8,
            bit_rate_switch: false,
            padding: TxPadding::Minimal { byte: 0 },
        }) else {
            self.refuse_probe(probe, "Invalid CAN route");
            return;
        };
        let limits = endpoint.limits();
        let Ok(session) = Session::new(limits.max_cto, limits.max_dto, limits.padding) else {
            self.refuse_probe(probe, "Invalid XCP capacity");
            return;
        };
        self.xcp.used = true;
        self.xcp.status = Status {
            probe: Some(probe),
            phase: Phase::Quiet,
            ..Status::default()
        };
        self.xcp.pending = Some(Pending {
            probe,
            end: false,
            closing: None,
            width: 0,
            granularity: 1,
            stream: None,
            identity: Vec::new(),
            processor: None,
            endpoint,
            session,
            since: now,
            poll: None,
            job: None,
            dispatched: None,
            confirmed: false,
            echo: false,
            reply: None,
            info: None,
        });
        self.dirty = true;
    }

    pub(super) fn tick_probe(&mut self) {
        if self.xcp.pending.is_none() {
            return;
        }
        let Some((context, delivered, false)) = self.canopen.capture_evidence() else {
            self.cancel_probe("Capture loss or discontinuity");
            return;
        };
        if !self.is_armed()
            || !context.healthy()
            || self.xcp.status.probe.is_none_or(|p| {
                p.generation != context.generation
                    || p.source != context.source
                    || p.channel != context.channel
            })
        {
            self.cancel_probe("Capture health, route or TX permission lost");
            return;
        }
        let Some(pending) = self.xcp.pending.as_mut() else {
            return;
        };
        let previous = self.xcp.status.phase.clone();
        let result = pending.tick(
            context,
            delivered,
            &mut self.scheduler,
            self.now,
            &mut self.xcp.status,
        );
        match result {
            Err(reason) => self.cancel_probe(reason),
            Ok(Some(phase)) => {
                if matches!(phase, Phase::Verified(_)) {
                    self.xcp.pending = None;
                }
                self.dirty |= previous != phase;
                self.xcp.status.phase = phase;
            }
            Ok(None) => {}
        }
    }
}

fn idle(scheduler: &TxScheduler) -> bool {
    scheduler.stats().requested == 0
        && scheduler.pending_requests() == 0
        && scheduler.active_jobs().is_empty()
}

impl Controller {
    pub(super) fn snapshot(&self) -> Status {
        let mut status = self.status.clone();
        if matches!(status.phase, Phase::Measuring { .. }) {
            if let Some(stream) = self.pending.as_ref().and_then(|p| p.stream.as_ref()) {
                status.samples = stream.history.iter().copied().collect();
            }
        }
        status
    }

    pub(super) fn end(&mut self, probe: Probe) {
        if self.status.probe == Some(probe)
            && matches!(
                self.status.phase,
                Phase::Online(_) | Phase::Measuring { .. }
            )
        {
            if let Some(p) = &mut self.pending {
                p.end = true;
            }
        }
    }

    pub(super) fn dispatch(&mut self, request: &TxRequest) -> bool {
        let Some(p) = self.pending.as_mut() else {
            return true;
        };
        if p.job != Some(request.job) || p.dispatched.is_some() {
            return false;
        }
        p.dispatched = Some((request.request, request.frame));
        true
    }

    pub(super) fn report(&mut self, request: RequestId) -> bool {
        let Some(p) = self.pending.as_mut() else {
            return false;
        };
        if p.dispatched.is_some_and(|(id, _)| id == request) {
            p.confirmed = true;
            return true;
        }
        false
    }

    pub(super) fn observe(&mut self, events: &[Observed<CanFrame>]) -> Result<(), &'static str> {
        let Some(p) = self.pending.as_mut() else {
            return Ok(());
        };
        let route = p.endpoint.config();
        for event in events {
            if event.id.source != route.source || event.channel != route.channel {
                return Err("Unexpected capture source");
            }
            if event.value.id() == route.request_id {
                if p.echo
                    || event.direction != EventDirection::Tx
                    || p.dispatched.is_none_or(|(_, frame)| frame != event.value)
                {
                    return Err("Unexpected traffic on master ID");
                }
                p.echo = true;
            } else if event.value.id() == route.response_id {
                let Ok(Some(bytes)) = p.endpoint.receive(event, p.session.state()) else {
                    return Err("Invalid frame on the ECU route");
                };
                if bytes[0] <= 0xfb {
                    let stream = p
                        .stream
                        .as_mut()
                        .ok_or("Unexpected DTO outside active acquisition")?;
                    if p.reply.is_some()
                        && matches!(
                            p.session.pending_command(),
                            Some(canexus_core::xcp::CommandKind::Daq(Control::StopList(_)))
                        )
                    {
                        return Err("DTO after stop acknowledgement");
                    }
                    if p.processor.is_some_and(|info| info.properties & 0x40 != 0)
                        && bytes[0] & 0x80 != 0
                    {
                        return Err("DAQ overload reported by ECU");
                    }
                    let first = bytes[0] == stream.first_pid;
                    if bytes.len() < 1 + p.granularity + if first { p.width } else { 0 } {
                        return Err("Truncated DAQ payload");
                    }
                    if first {
                        if stream.history.len() == HISTORY {
                            stream.history.pop_front();
                        }
                        stream.history.push_back((event.id.sequence, event.value));
                        stream.latest = Some(event.value);
                        stream.packets = stream.packets.saturating_add(1);
                    }
                    continue;
                }
                if !p.echo || p.reply.is_some() || !matches!(bytes[0], 0xfe | 0xff) {
                    return Err("Missing TX echo or ambiguous slave response");
                }
                // A DTO may follow the START response in the same receive batch.
                // Keep it private until confirmation, drain and protocol validation.
                if bytes[0] == 0xff
                    && matches!(
                        p.session.pending_command(),
                        Some(canexus_core::xcp::CommandKind::Daq(Control::StartList(_)))
                    )
                {
                    p.stream = Some(Stream {
                        history: VecDeque::with_capacity(HISTORY),
                        first_pid: *bytes.get(1).ok_or("Missing DAQ PID")?,
                        packets: 0,
                        latest: None,
                    });
                }
                p.reply = Some(event.value);
            }
        }
        Ok(())
    }
}

struct Stream {
    history: VecDeque<(u64, CanFrame)>,
    first_pid: u8,
    packets: u64,
    latest: Option<CanFrame>,
}

impl Stream {
    fn phase(&self) -> Phase {
        Phase::Measuring {
            first_pid: self.first_pid,
            packets: self.packets,
            latest: self.latest,
        }
    }
}

enum Next {
    Connect,
    Identity(u8),
    Upload,
    Status,
    Control(Control),
    Stay,
    Disconnect,
    Finished,
}

impl Pending {
    fn tick(
        &mut self,
        context: Context,
        delivered: Option<u64>,
        scheduler: &mut TxScheduler,
        now: Duration,
        status: &mut Status,
    ) -> Result<Option<Phase>, &'static str> {
        if matches!(status.phase, Phase::Online(_) | Phase::Measuring { .. }) {
            if !self.end {
                return Ok(self.stream.as_ref().map(Stream::phase));
            }
            let (started, baseline) = *self
                .closing
                .get_or_insert((now, context.health.rx_drain.empty_polls));
            if now.saturating_sub(started) >= Duration::from_secs(2) {
                return Err("Timeout draining capture before closing the session");
            }
            if context.drained(baseline, delivered).is_none() {
                return Ok(None);
            }
            let next = match self.probe.mode {
                Mode::Daq(spec) => Next::Control(Control::StopList(spec.list)),
                _ => Next::Disconnect,
            };
            return self.issue(next, context, scheduler, now);
        }
        let elapsed = now.checked_sub(self.since).ok_or("Clock regression")?;
        if elapsed >= Duration::from_secs(2) {
            return Err("Timeout waiting for hardware drain, TX echo or response");
        }
        // The admission context may date back to capture startup. Start
        // the drain barrier only after the worker refreshes it for this check.
        let poll = *self.poll.get_or_insert(context.health.rx_drain.empty_polls);
        if self.job.is_none() {
            if !idle(scheduler) || context.health.tx_accepted != 0 || context.health.tx_failed != 0
            {
                return Err("Previous TX detected");
            }
            if elapsed < Duration::from_millis(250) {
                return Ok(None);
            }
        } else if !self.confirmed || self.reply.is_none() {
            return Ok(None);
        }
        // A quiet bench can have no RX sequence yet. Still require a fresh
        // hardware empty poll and an empty adapter queue before CONNECT.
        let empty_bus = self.job.is_none()
            && context.queue_empty
            && delivered.is_none()
            && context.health.received_frames == 0
            && context.health.last_received_sequence.is_none()
            && context.health.rx_drain.through_sequence.is_none()
            && context.health.rx_drain.empty_polls > poll;
        if !empty_bus && context.drained(poll, delivered).is_none() {
            return Ok(None);
        }
        let next = if let Some(reply) = self.reply.take() {
            self.advance(reply, status)?
        } else {
            Next::Connect
        };
        self.issue(next, context, scheduler, now)
    }

    fn issue(
        &mut self,
        next: Next,
        context: Context,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Option<Phase>, &'static str> {
        let (command, phase) = match next {
            Next::Connect => (self.session.connect(), Phase::Connecting),
            Next::Identity(kind) => (
                self.session.get_id(kind),
                Phase::Preparing("Requesting ECU build ID"),
            ),
            Next::Upload => (
                self.session.upload_identity_chunk(),
                Phase::Preparing("Reading ECU build ID"),
            ),
            Next::Status => (
                self.session.get_status(),
                Phase::Preparing("Checking DAQ status and protection"),
            ),
            Next::Control(control) => (
                self.session.daq_control(control),
                Phase::Preparing(match control {
                    Control::StartList(_) => "Starting predefined list",
                    Control::StopList(_) => "Stopping acquisition",
                    _ => "Checking ECU capabilities and list mode",
                }),
            ),
            Next::Disconnect => (self.session.disconnect(), Phase::Disconnecting),
            Next::Finished => {
                return Ok(Some(Phase::Verified(
                    self.info.ok_or("Missing connection")?,
                )))
            }
            Next::Stay => {
                self.dispatched = None;
                self.echo = false;
                return Ok(Some(match &self.stream {
                    Some(stream) => stream.phase(),
                    None => Phase::Online(self.info.ok_or("Missing connection")?),
                }));
            }
        };
        let command = command.map_err(|_| "XCP command refused")?;
        let auth = TxAuthorization::new([context.channel]).with_allow_physical(true);
        self.job = Some(
            self.endpoint
                .submit(&command, self.session.state(), scheduler, &auth, now)
                .map_err(|_| "Scheduler refused XCP command")?,
        );
        self.dispatched = None;
        self.confirmed = false;
        self.echo = false;
        self.since = now;
        self.poll = Some(context.health.rx_drain.empty_polls);
        Ok(Some(phase))
    }
}

impl Pending {
    fn advance(&mut self, frame: CanFrame, status: &mut Status) -> Result<Next, &'static str> {
        let reply = self
            .session
            .receive(frame.data())
            .map_err(|_| "Malformed XCP reply")?;
        match reply {
            Response::Connected(info) => {
                self.info = Some(info);
                if let Some(expected) = self.probe.identity {
                    return Ok(Next::Identity(expected.kind));
                }
            }
            Response::Disconnected => return Ok(Next::Finished),
            Response::Identification { data, .. } => match data {
                Identification::Deferred { bytes } if (1..=128).contains(&bytes) => {
                    return Ok(Next::Upload)
                }
                Identification::Inline(bytes) => self.identity.extend_from_slice(bytes),
                _ => {
                    return Ok(refuse(
                        status,
                        "ECU identity missing or larger than 128 hexadecimal characters",
                    ))
                }
            },
            Response::IdentityChunk { data, remaining } => {
                self.identity.extend_from_slice(data);
                if remaining > 0 {
                    return Ok(Next::Upload);
                }
            }
            Response::Rejected { command, .. } => {
                if matches!(
                    command,
                    canexus_core::xcp::CommandKind::Disconnect
                        | canexus_core::xcp::CommandKind::Daq(Control::StopList(_))
                ) {
                    return Err("ECU refused to stop or disconnect. Check ECU state.");
                }
                return Ok(refuse(status, "ECU rejected the requested operation"));
            }
            Response::Status(flags) => {
                if flags.session_flags & 0xc0 != 0 || flags.protection_flags & daq::RESOURCE != 0 {
                    return Ok(refuse(
                        status,
                        "DAQ already running, in resume mode or protected",
                    ));
                }
                return Ok(Next::Control(Control::ProcessorInfo));
            }
            Response::Daq(reply) => return self.daq_reply(reply, status),
            _ => return Err("Unexpected protocol response"),
        }
        if let Some(expected) = self.probe.identity {
            let comparison = BuildIdContract::new(expected.kind)
                .ok_or("Invalid GET_ID type")?
                .compare(
                    Some(expected.bytes()),
                    Some(CompleteIdentity {
                        kind: expected.kind,
                        bytes: &self.identity,
                    }),
                );
            status.compatibility = Some(comparison);
            if comparison != Compatibility::Match {
                return Ok(refuse(
                    status,
                    if comparison == Compatibility::Mismatch {
                        "ECU build ID differs from the submitted ID"
                    } else {
                        "ECU identity is inconclusive"
                    },
                ));
            }
        }
        Ok(match self.probe.mode {
            Mode::Check => Next::Disconnect,
            Mode::Session => Next::Stay,
            Mode::Daq(_)
                if self.info.is_some_and(|info| {
                    info.resources & daq::RESOURCE != 0
                        && info.granularity == AddressGranularity::Byte
                }) =>
            {
                Next::Status
            }
            Mode::Daq(_) => refuse(status, "ECU does not support byte-addressed DAQ"),
        })
    }

    fn daq_reply(&mut self, reply: Reply, status: &mut Status) -> Result<Next, &'static str> {
        let Mode::Daq(spec) = self.probe.mode else {
            return Err("No DAQ request");
        };
        Ok(match reply {
            Reply::Processor(info) if info.supports(spec) => {
                self.processor = Some(info);
                Next::Control(Control::ResolutionInfo)
            }
            Reply::Resolution(info) => {
                let processor = self.processor.ok_or("Missing DAQ capabilities")?;
                let timestamp_valid = if spec.timestamp {
                    matches!(info.timestamp_mode & 7, 1 | 2 | 4)
                        && info.timestamp_ticks > 0
                        && info.timestamp_mode >> 4 <= 12
                } else {
                    processor.properties & 0x10 == 0 || info.timestamp_mode & 8 == 0
                };
                self.width = if spec.timestamp {
                    usize::from(info.timestamp_mode & 7)
                } else {
                    0
                };
                self.granularity = usize::from(info.daq_granularity);
                status.data_offset = 1 + self.width;
                if self.info.is_none_or(|connection| {
                    usize::from(connection.max_dto) < status.data_offset + self.granularity
                }) || !timestamp_valid
                    || !matches!(info.daq_granularity, 1 | 2 | 4 | 8)
                    || info.max_entry_size == 0
                {
                    return Ok(refuse(
                        status,
                        "Unsupported DAQ resolution or timestamp mode",
                    ));
                }
                Next::Control(Control::ListMode(spec.list))
            }
            Reply::Mode(mode) if mode.matches(spec) => Next::Control(Control::StartList(spec)),
            Reply::Started {
                first_pid,
                spec: actual,
            } if actual == spec
                && self
                    .stream
                    .as_ref()
                    .is_some_and(|s| s.first_pid == first_pid) =>
            {
                Next::Stay
            }
            Reply::Stopped { list } if list == spec.list => {
                self.stream = None;
                Next::Disconnect
            }
            _ => refuse(
                status,
                "ECU capabilities or predefined list differ from the requested DAQ settings",
            ),
        })
    }
}

fn refuse(status: &mut Status, reason: &'static str) -> Next {
    status.reason = Some(reason);
    Next::Disconnect
}
