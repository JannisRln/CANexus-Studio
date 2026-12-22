//! Exclusive Classic CAN session with optional build verification and predefined or dynamic DAQ.
use super::{canopen::Context, TxEngine};
use canexus_core::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed},
    measurement::{
        xcp::{daq_observation, XcpAcquisition, XcpBatch, XcpSignalDescriptor},
        xcp_replay::{ContextError, LiveDaq, LiveList as LiveDaqList, XcpDaqDecodeContext},
        MeasurementObservation, MeasurementScalar, XcpDaqOrigin,
    },
    transmit::{JobId, RequestId, TxAuthorization, TxRequest, TxScheduler},
    xcp::{
        calibration::PreparedDaq,
        can_transport::{CanEndpoint, Config, TxPadding},
        daq::{self, Control, ListSpec, Reply},
        dynamic_daq,
        identity::{
            BuildIdContract, Compatibility, CompleteIdentity, IdentityEvidence, MAX_EPK_BYTES,
        },
        AddressGranularity, ConnectionInfo, Identification, Response, Session,
    },
    SourceId,
};
use std::{collections::VecDeque, sync::Arc, time::Duration};
const HISTORY: usize = 256;
const PENDING_MEASUREMENTS: usize = 4096;

#[derive(Debug)]
pub(crate) struct DynamicPlan {
    pub id: u64,
    route: Probe,
    pub monitor: canexus_project::ElfRevisionMonitor,
    prepared: PreparedDaq,
    descriptors: Arc<[XcpSignalDescriptor]>,
    /// One DAQ list per event channel; list 0 has the route's spec.
    lists: Vec<dynamic_daq::ListRequest>,
}

impl DynamicPlan {
    /// One list with every signal on the route's event.
    pub(crate) fn new(
        route: Probe,
        prepared: PreparedDaq,
        monitor: canexus_project::ElfRevisionMonitor,
        descriptors: Vec<XcpSignalDescriptor>,
    ) -> Arc<Self> {
        let lists = match route.mode {
            Mode::Daq(spec) | Mode::Dynamic(spec, _) => prepared.single_list(spec),
            Mode::Check | Mode::Session => Vec::new(),
        };
        Self::grouped(route, prepared, monitor, descriptors, lists)
    }

    /// Several lists, for example one per measurement rate. Admission
    /// requires list 0 to carry the route's spec and every signal to be
    /// assigned exactly once (checked again by the Core transaction).
    pub(crate) fn grouped(
        route: Probe,
        prepared: PreparedDaq,
        monitor: canexus_project::ElfRevisionMonitor,
        descriptors: Vec<XcpSignalDescriptor>,
        lists: Vec<dynamic_daq::ListRequest>,
    ) -> Arc<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Arc::new(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            route,
            monitor,
            prepared,
            descriptors: descriptors.into(),
            lists,
        })
    }
    pub(crate) fn current(&self) -> bool {
        self.monitor.is_current()
    }
}

/// Acknowledged layout of one started list.
struct LiveList {
    spec: ListSpec,
    entries: Vec<Vec<daq::Entry>>,
}

struct Dynamic {
    plan: Arc<DynamicPlan>,
    acquisition: Arc<XcpAcquisition>,
    lists: Vec<LiveList>,
    values: Vec<Option<MeasurementObservation>>,
    pending_samples: Vec<(usize, MeasurementObservation)>,
    dropped_samples: u64,
    published: bool,
    changed: bool,
}

impl Drop for Dynamic {
    fn drop(&mut self) {
        self.acquisition.retire();
    }
}

impl Dynamic {
    fn decode(
        &mut self,
        frame: &Observed<CanFrame>,
        list: usize,
        first: u8,
        ecu_timestamp: Option<daq::EcuTimestamp>,
        bytes: &[u8],
    ) -> Result<(), &'static str> {
        let live = self
            .lists
            .get(list)
            .ok_or("Unexpected PID in exclusive dynamic DAQ")?;
        let spec = live.spec;
        let odt = bytes[0]
            .checked_sub(first)
            .map(usize::from)
            .ok_or("Unexpected PID in exclusive dynamic DAQ")?;
        let group = live
            .entries
            .get(odt)
            .ok_or("Unexpected PID in exclusive dynamic DAQ")?;
        let mut offset = 1 + ecu_timestamp.map_or(0, |time| usize::from(time.width));
        for entry in group {
            let end = offset + entry.codec.kind().bytes();
            let field = bytes
                .get(offset..end)
                .ok_or("Truncated dynamic DAQ measurement")?;
            let index = entry
                .signal
                .checked_sub(1)
                .and_then(|i| usize::try_from(i).ok())
                .filter(|&i| i < self.values.len())
                .ok_or("Unknown dynamic DAQ signal")?;
            let observation = daq_observation(
                frame,
                XcpDaqOrigin {
                    list: spec.list,
                    odt,
                    event: spec.event,
                    signal: entry.signal,
                    ecu_timestamp,
                },
                entry.decode_sample(field),
            )
            .ok_or("Invalid DAQ measurement provenance")?;
            self.values[index] = Some(observation);
            if self.pending_samples.len() == PENDING_MEASUREMENTS {
                self.dropped_samples = self.dropped_samples.saturating_add(1);
            } else {
                self.pending_samples.push((index, observation));
            }
            self.changed = true;
            offset = end;
        }
        Ok(())
    }

    fn take(&mut self) -> Option<XcpBatch> {
        self.acquisition.activate();
        if self.published && self.pending_samples.is_empty() && self.dropped_samples == 0 {
            return None;
        }
        self.published = true;
        Some(XcpBatch {
            acquisition: Arc::clone(&self.acquisition),
            samples: std::mem::take(&mut self.pending_samples),
            dropped: std::mem::take(&mut self.dropped_samples),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Check,
    Session,
    Daq(ListSpec),
    Dynamic(ListSpec, u64),
}

/// The ECU identity evidence a probe requires before it may continue.
///
/// Build IDs and EPKs are immutable snapshots submitted with the probe.
/// `Unverified` is only constructed after the user explicitly accepts a
/// measurement without identity evidence and is only valid for dynamic DAQ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expected {
    /// Vendor GET_ID type returning the GNU build ID as ASCII hex.
    BuildId { kind: u8, len: usize, id: [u8; 64] },
    /// EPK string read with SHORT_UPLOAD and compared with the ELF bytes.
    Epk {
        address: u32,
        extension: u8,
        length: u8,
    },
    /// Explicitly accepted measurement without identity evidence.
    Unverified,
}

impl Expected {
    pub(crate) fn new(kind: u8, bytes: &[u8]) -> Option<Self> {
        BuildIdContract::new(kind)?;
        if bytes.is_empty() {
            return None;
        }
        let mut id = [0; 64];
        id.get_mut(..bytes.len())?.copy_from_slice(bytes);
        Some(Self::BuildId {
            kind,
            len: bytes.len(),
            id,
        })
    }

    /// An EPK comparison of 1–128 bytes at an ECU address.
    pub(crate) fn epk(address: u32, extension: u8, length: usize) -> Option<Self> {
        if !(1..=MAX_EPK_BYTES).contains(&length) {
            return None;
        }
        Some(Self::Epk {
            address,
            extension,
            length: u8::try_from(length).ok()?,
        })
    }

    /// The submitted build ID, if this identity is a build ID.
    pub(crate) fn build_id(&self) -> Option<&[u8]> {
        match self {
            Self::BuildId { len, id, .. } => id.get(..*len),
            _ => None,
        }
    }

    fn valid_for(self, mode: Mode) -> bool {
        match self {
            Self::BuildId { kind, .. } => BuildIdContract::new(kind).is_some(),
            Self::Epk { length, .. } => {
                matches!(mode, Mode::Dynamic(..))
                    && (1..=MAX_EPK_BYTES).contains(&usize::from(length))
            }
            Self::Unverified => matches!(mode, Mode::Dynamic(..)),
        }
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
    pub allocation_confirmed: bool,
}

impl Probe {
    pub(crate) fn valid(self) -> bool {
        self.exclusive_confirmed
            && self.allocation_confirmed == matches!(self.mode, Mode::Dynamic(..))
            && self.identity.is_none_or(|id| id.valid_for(self.mode))
            && !matches!(self.mode, Mode::Daq(spec) if spec.prescaler == 0)
            && !matches!(self.mode, Mode::Dynamic(spec,id) if id==0 || spec.list!=0 || spec.prescaler==0 || self.identity.is_none())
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
    pub signals: Arc<[(String, Option<f64>)]>,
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
    released: Released,
    /// Requested lists in configuration and START order (one for
    /// predefined DAQ).
    lists: Vec<ListSpec>,
    /// Distinct event channels of the lists, queried before allocation.
    events: Vec<u16>,
    /// Position in `events`, then in `lists` while setting modes and
    /// starting, then while stopping.
    cursor: usize,
    dynamic: Option<Dynamic>,
    end: bool,
    closing: Option<(Duration, u64)>,
    width: usize,
    granularity: usize,
    stream: Option<Stream>,
    identity: Vec<u8>,
    processor: Option<daq::ProcessorInfo>,
    resolution: Option<daq::ResolutionInfo>,
    endpoint: CanEndpoint,
    session: Session,
    /// The route runs on the in-process virtual bus and its simulated ECU.
    virtual_bus: bool,
    since: Duration,
    poll: Option<u64>,
    job: Option<JobId>,
    dispatched: Option<(RequestId, CanFrame)>,
    confirmed: bool,
    echo: bool,
    reply: Option<CanFrame>,
    info: Option<ConnectionInfo>,
    /// The recording decode context of this acquisition was handed out.
    context_taken: bool,
}

#[derive(Default)]
pub(super) struct Controller {
    pub(super) status: Status,
    pending: Option<Pending>,
    /// TX evidence at the end of the last XCP session of this capture. A new
    /// session requires that nothing else was sent since then.
    released: Released,
}

/// Scheduler requests and adapter TX counters consumed by finished XCP
/// sessions (all zero on a fresh capture).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Released {
    requested: u64,
    accepted: u64,
    failed: u64,
}

impl TxEngine {
    pub(crate) fn probe_current(&self) -> bool {
        self.xcp.current()
    }
    pub(crate) fn probe_status(&self) -> &Status {
        &self.xcp.status
    }

    /// Drains the bounded typed output only after the actual verified START
    /// transition. Pending, failed or stopping contexts never publish.
    pub(crate) fn take_xcp_measurements(&mut self) -> Option<XcpBatch> {
        let ready = self.xcp.current() && matches!(self.xcp.status.phase, Phase::Measuring { .. });
        let pending = self.xcp.pending.as_mut()?;
        let dynamic = pending.dynamic.as_mut()?;
        if !ready || pending.end {
            dynamic.acquisition.retire();
            return None;
        }
        dynamic.take()
    }

    /// Captures the decode context of the verified dynamic acquisition once,
    /// after the actual START transition (DEV-DEC-049). Recordings store it
    /// so replay can decode the raw DAQ frames. A capture failure is
    /// returned, never hidden, so a recording cannot claim decodable output.
    pub(crate) fn take_xcp_context(&mut self) -> Option<Result<XcpDaqDecodeContext, ContextError>> {
        let ready = self.xcp.current() && matches!(self.xcp.status.phase, Phase::Measuring { .. });
        let pending = self.xcp.pending.as_mut()?;
        if !ready || pending.end || pending.context_taken {
            return None;
        }
        let dynamic = pending.dynamic.as_ref()?;
        let stream = pending.stream.as_ref()?;
        if !matches!(pending.probe.mode, Mode::Dynamic(..)) {
            return None;
        }
        let lists: Vec<_> = dynamic
            .lists
            .iter()
            .zip(&stream.first_pids)
            .map(|(list, &first_pid)| LiveDaqList {
                spec: list.spec,
                first_pid,
                entries: &list.entries,
            })
            .collect();
        let probe = pending.probe;
        let context = match pending.info {
            Some(info) => XcpDaqDecodeContext::capture(&LiveDaq {
                source: probe.source,
                channel: probe.channel,
                master: probe.master,
                slave: probe.slave,
                from_sequence: stream.start_sequence,
                lists: &lists,
                byte_order: info.byte_order,
                resolution: pending.resolution,
                descriptors: &dynamic.plan.descriptors,
                build_identity: probe.identity.as_ref().and_then(Expected::build_id),
            }),
            None => Err(ContextError::Timestamp),
        };
        pending.context_taken = true;
        Some(context)
    }

    /// Records the TX evidence a finished session leaves behind.
    fn release(&mut self) {
        let (accepted, failed) = self.canopen.capture_evidence().map_or(
            (self.xcp.released.accepted, self.xcp.released.failed),
            |(context, ..)| (context.health.tx_accepted, context.health.tx_failed),
        );
        self.xcp.released = Released {
            requested: self.scheduler.stats().requested,
            accepted,
            failed,
        };
    }

    pub(crate) fn cancel_probe(&mut self, reason: &str) {
        if let Some(mut pending) = self.xcp.pending.take() {
            if let Some(job) = pending.job.take() {
                self.scheduler.withdraw_job(job);
            }
            self.release();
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
        self.admit_probe(probe, None, now);
    }

    pub(crate) fn begin_dynamic(&mut self, probe: Probe, plan: Arc<DynamicPlan>, now: Duration) {
        self.admit_probe(probe, Some(plan), now);
    }

    fn admit_probe(&mut self, probe: Probe, plan: Option<Arc<DynamicPlan>>, now: Duration) {
        let dynamic = match (probe.mode, plan) {
            (Mode::Dynamic(spec, id), Some(plan))
                if plan.current()
                    && plan.id == id
                    && probe.allocation_confirmed
                    && plan.route
                        == (Probe {
                            mode: Mode::Daq(spec),
                            exclusive_confirmed: false,
                            allocation_confirmed: false,
                            ..probe
                        })
                    && plan
                        .prepared
                        .matches_selection(probe.generation, plan.descriptors.len())
                    && (1..=32).contains(&plan.descriptors.len())
                    && plan.lists.first().is_some_and(|list| list.spec == spec)
                    && plan.descriptors.iter().all(|descriptor| {
                        descriptor.key.channel() == probe.channel
                            && descriptor.key.request_id() == probe.master
                            && descriptor.key.response_id() == probe.slave
                    }) =>
            {
                Some(Dynamic {
                    values: vec![None; plan.descriptors.len()],
                    acquisition: Arc::new(XcpAcquisition::new(
                        plan.id,
                        Arc::clone(&plan.descriptors),
                    )),
                    lists: Vec::new(),
                    pending_samples: Vec::new(),
                    dropped_samples: 0,
                    published: false,
                    plan,
                    changed: false,
                })
            }
            (Mode::Dynamic(..), _) | (_, Some(_)) => {
                self.refuse_probe(probe, "Missing, changed or invalid ELF plan");
                return;
            }
            _ => None,
        };
        if self.probe_status().busy() {
            return;
        }
        let Some((context, _, loss)) = self.canopen.capture_evidence() else {
            self.refuse_probe(probe, "Requires one physical CAN channel");
            return;
        };
        if !probe.valid()
            || !self.is_armed()
            || !(self.physical || context.virtual_bus)
            || self.xcp.pending.is_some()
            || context.channel != probe.channel
            || context.source != probe.source
            || context.generation != probe.generation
            || loss
            || self.canopen.busy()
            || self.nmt.status().busy()
            || self.sequences.has_active()
            || !idle(&self.scheduler, self.xcp.released.requested)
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
        self.xcp.status = Status {
            probe: Some(probe),
            phase: Phase::Quiet,
            ..Status::default()
        };
        let lists: Vec<ListSpec> = match (&dynamic, probe.mode) {
            (Some(d), _) => d.plan.lists.iter().map(|list| list.spec).collect(),
            (None, Mode::Daq(spec)) => vec![spec],
            _ => Vec::new(),
        };
        let mut events: Vec<u16> = lists.iter().map(|list| list.event).collect();
        events.sort_unstable();
        events.dedup();
        self.xcp.pending = Some(Pending {
            probe,
            released: self.xcp.released,
            lists,
            events,
            cursor: 0,
            dynamic,
            end: false,
            closing: None,
            width: 0,
            granularity: 1,
            stream: None,
            identity: Vec::new(),
            processor: None,
            resolution: None,
            endpoint,
            session,
            virtual_bus: context.virtual_bus,
            since: now,
            poll: None,
            job: None,
            dispatched: None,
            confirmed: false,
            echo: false,
            reply: None,
            info: None,
            context_taken: false,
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
        if !self.xcp.current() {
            self.cancel_probe("ELF binding revoked. Verify ECU allocation before retrying.");
            return;
        }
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
        if let Some(dynamic) = &mut pending.dynamic {
            self.dirty |= std::mem::take(&mut dynamic.changed);
        }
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
                    self.release();
                }
                self.dirty |= previous != phase;
                self.xcp.status.phase = phase;
            }
            Ok(None) => {}
        }
    }
}

/// Nothing but earlier XCP sessions was ever sent and nothing is pending.
fn idle(scheduler: &TxScheduler, released: u64) -> bool {
    scheduler.stats().requested == released
        && scheduler.pending_requests() == 0
        && scheduler.active_jobs().is_empty()
}

impl Controller {
    pub(super) fn current(&self) -> bool {
        self.pending
            .as_ref()
            .and_then(|p| p.dynamic.as_ref())
            .is_none_or(|d| d.plan.current())
    }

    pub(super) fn snapshot(&self) -> Status {
        let mut status = self.status.clone();
        if self.current() && matches!(status.phase, Phase::Measuring { .. }) {
            if let Some(d) = self.pending.as_ref().and_then(|p| p.dynamic.as_ref()) {
                status.signals = d
                    .plan
                    .descriptors
                    .iter()
                    .zip(&d.values)
                    .map(|(descriptor, value)| {
                        (
                            descriptor.key.name().to_owned(),
                            value
                                .and_then(|observation| observation.reading.physical())
                                .map(MeasurementScalar::as_f64),
                        )
                    })
                    .collect();
            }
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
        if p.dynamic.as_ref().is_some_and(|d| !d.plan.current())
            || p.job != Some(request.job)
            || p.dispatched.is_some()
        {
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
        if p.dynamic.as_ref().is_some_and(|d| !d.plan.current()) {
            return Err("ELF binding revoked");
        }
        for event in events {
            if p.virtual_bus && event.id.source == route.source && event.channel != route.channel {
                // Other virtual channels share the capture sequence.
                continue;
            }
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
                    if p.processor.is_some_and(|info| info.properties & 0x40 != 0)
                        && bytes[0] & 0x80 != 0
                    {
                        return Err("DAQ overload reported by ECU");
                    }
                    let list = match &p.dynamic {
                        Some(d) => stream.first_pids.iter().enumerate().find_map(|(i, &pid)| {
                            let odts = d.lists.get(i)?.entries.len();
                            let odt = usize::from(bytes[0].checked_sub(pid)?);
                            (odt < odts).then_some(i)
                        }),
                        None => Some(0),
                    }
                    .ok_or("Unexpected PID in exclusive dynamic DAQ")?;
                    let stopping = p.reply.is_some()
                        && matches!(
                            p.session.pending_command(),
                            Some(canexus_core::xcp::CommandKind::Daq(Control::StopList(l)))
                                if p.lists.get(list).is_some_and(|spec| spec.list == l)
                        );
                    if list < stream.stopped || stopping {
                        return Err("DTO after stop acknowledgement");
                    }
                    let first_pid = stream.first_pids[list];
                    let first = bytes[0] == first_pid;
                    let width = if p.lists.get(list).is_some_and(|spec| spec.timestamp) {
                        p.width
                    } else {
                        0
                    };
                    if bytes.len() < 1 + p.granularity + if first { width } else { 0 } {
                        return Err("Truncated DAQ payload");
                    }
                    if let Some(d) = &mut p.dynamic {
                        let ecu_timestamp = if first && width != 0 {
                            Some(
                                daq::EcuTimestamp::decode(
                                    &bytes[1..1 + width],
                                    p.info.ok_or("Missing DAQ connection")?.byte_order,
                                    p.resolution.ok_or("Missing DAQ resolution")?,
                                )
                                .ok_or("Invalid DAQ timestamp")?,
                            )
                        } else {
                            None
                        };
                        d.decode(event, list, first_pid, ecu_timestamp, bytes)?;
                    }
                    if first {
                        // Raw history and the latest packet follow list 0;
                        // the count covers every list.
                        if list == 0 {
                            if stream.history.len() == HISTORY {
                                stream.history.pop_front();
                            }
                            stream.history.push_back((event.id.sequence, event.value));
                            stream.latest = Some(event.value);
                        }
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
                    let first_pid = *bytes.get(1).ok_or("Missing DAQ PID")?;
                    p.stream
                        .get_or_insert_with(|| Stream {
                            history: VecDeque::with_capacity(HISTORY),
                            start_sequence: event.id.sequence,
                            first_pids: Vec::new(),
                            stopped: 0,
                            packets: 0,
                            latest: None,
                        })
                        .first_pids
                        .push(first_pid);
                }
                p.reply = Some(event.value);
            }
        }
        Ok(())
    }
}

struct Stream {
    history: VecDeque<(u64, CanFrame)>,
    /// Original capture sequence of the slave's first START response.
    start_sequence: u64,
    /// First absolute PID of every started list, in START order.
    first_pids: Vec<u8>,
    /// Lists whose STOP the ECU acknowledged, in START order.
    stopped: usize,
    packets: u64,
    latest: Option<CanFrame>,
}

impl Stream {
    fn phase(&self) -> Phase {
        Phase::Measuring {
            first_pid: self.first_pids.first().copied().unwrap_or_default(),
            packets: self.packets,
            latest: self.latest,
        }
    }
}

enum Next {
    Configure(canexus_core::xcp::Command),
    Connect,
    Identity(u8),
    Upload,
    /// Read the next EPK chunk with SHORT_UPLOAD.
    Epk,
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
                Mode::Daq(_) | Mode::Dynamic(..) => {
                    self.cursor = 0;
                    match self.lists.first() {
                        Some(spec) => Next::Control(Control::StopList(spec.list)),
                        None => Next::Disconnect,
                    }
                }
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
            if !idle(scheduler, self.released.requested)
                || context.health.tx_accepted != self.released.accepted
                || context.health.tx_failed != self.released.failed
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
            Next::Configure(command) => (
                Ok(command),
                Phase::Preparing("Configuring dynamic DAQ · waiting for ECU acknowledgement"),
            ),
            Next::Connect => (self.session.connect(), Phase::Connecting),
            Next::Identity(kind) => (
                self.session.get_id(kind),
                Phase::Preparing("Requesting ECU build ID"),
            ),
            Next::Upload => (
                self.session.upload_identity_chunk(),
                Phase::Preparing("Reading ECU build ID"),
            ),
            Next::Epk => (self.epk_chunk(), Phase::Preparing("Reading ECU EPK")),
            Next::Status => (
                self.session.get_status(),
                Phase::Preparing("Checking DAQ status and protection"),
            ),
            Next::Control(control) => (
                self.session.daq_control(control),
                Phase::Preparing(match control {
                    Control::StartList(_) => "Starting verified DAQ list",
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
        let auth = TxAuthorization::new([context.channel]).with_allow_physical(!self.virtual_bus);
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
    /// Builds the next bounded SHORT_UPLOAD for the EPK, continuing after the
    /// bytes already received. Byte granularity is required.
    fn epk_chunk(&mut self) -> Result<canexus_core::xcp::Command, canexus_core::xcp::Error> {
        let Some(Expected::Epk {
            address,
            extension,
            length,
        }) = self.probe.identity
        else {
            return Err(canexus_core::xcp::Error::UnexpectedResponse);
        };
        let info = self
            .info
            .filter(|info| info.granularity == AddressGranularity::Byte)
            .ok_or(canexus_core::xcp::Error::UnexpectedResponse)?;
        let offset = self.identity.len();
        let remaining = usize::from(length).saturating_sub(offset);
        let chunk = remaining.min(usize::from(info.max_cto).saturating_sub(1));
        let address = u32::try_from(offset)
            .ok()
            .and_then(|offset| address.checked_add(offset))
            .ok_or(canexus_core::xcp::Error::UnexpectedResponse)?;
        self.session
            .short_upload(address, extension, u8::try_from(chunk).unwrap_or(0))
    }

    fn advance(&mut self, frame: CanFrame, status: &mut Status) -> Result<Next, &'static str> {
        let reply = self
            .session
            .receive(frame.data())
            .map_err(|_| "Malformed XCP reply")?;
        match reply {
            Response::Connected(info) => {
                self.info = Some(info);
                match self.probe.identity {
                    Some(Expected::BuildId { kind, .. }) => return Ok(Next::Identity(kind)),
                    Some(Expected::Epk { .. }) => return Ok(Next::Epk),
                    Some(Expected::Unverified) | None => {}
                }
            }
            Response::Read(data) => {
                let Some(Expected::Epk { length, .. }) = self.probe.identity else {
                    return Err("Unexpected protocol response");
                };
                self.identity.extend_from_slice(data);
                if self.identity.len() < usize::from(length) {
                    return Ok(Next::Epk);
                }
                self.identity.truncate(usize::from(length));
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
                if self.dynamic.is_some()
                    && matches!(
                        command,
                        canexus_core::xcp::CommandKind::Daq(
                            Control::Configure(_) | Control::StartList(_)
                        )
                    )
                {
                    return Err(
                        "Dynamic DAQ rejected. ECU configuration may be incomplete. No retry.",
                    );
                }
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
                if let Mode::Dynamic(..) = self.probe.mode {
                    let d = self.dynamic.as_ref().ok_or("Missing ELF plan")?;
                    let expected = self.probe.identity.ok_or("Missing identity contract")?;
                    let unverified = expected == Expected::Unverified;
                    if !d.plan.current()
                        || (!unverified && status.compatibility != Some(Compatibility::Match))
                    {
                        return Err("ELF binding lost before FREE_DAQ");
                    }
                    let identity = match expected {
                        Expected::BuildId { kind, .. } => {
                            IdentityEvidence::GetId(CompleteIdentity {
                                kind,
                                bytes: &self.identity,
                            })
                        }
                        Expected::Epk { .. } => IdentityEvidence::Epk(&self.identity),
                        Expected::Unverified => IdentityEvidence::UnverifiedAcknowledged,
                    };
                    let result = d.plan.prepared.begin(
                        &mut self.session,
                        &d.plan.lists,
                        identity,
                        self.probe.allocation_confirmed,
                    );
                    return Ok(match result {
                        Ok(command) => Next::Configure(command),
                        Err(_) => refuse(
                            status,
                            "ELF plan incompatible with ECU limits. No allocation sent.",
                        ),
                    });
                }
                return Ok(Next::Control(Control::ProcessorInfo));
            }
            Response::Daq(reply) => return self.daq_reply(reply, status),
            _ => return Err("Unexpected protocol response"),
        }
        let comparison = match self.probe.identity {
            Some(Expected::BuildId { kind, len, id }) => Some(
                BuildIdContract::new(kind)
                    .ok_or("Invalid GET_ID type")?
                    .compare(
                        id.get(..len),
                        Some(CompleteIdentity {
                            kind,
                            bytes: &self.identity,
                        }),
                    ),
            ),
            Some(Expected::Epk { .. }) => Some(
                self.dynamic
                    .as_ref()
                    .ok_or("Missing ELF plan")?
                    .plan
                    .prepared
                    .compare(IdentityEvidence::Epk(&self.identity)),
            ),
            Some(Expected::Unverified) | None => None,
        };
        if let Some(comparison) = comparison {
            status.compatibility = Some(comparison);
            if comparison != Compatibility::Match {
                return Ok(refuse(
                    status,
                    match (comparison, self.probe.identity) {
                        (Compatibility::Mismatch, Some(Expected::Epk { .. })) => {
                            "ECU EPK differs from the ELF. The ECU runs different firmware."
                        }
                        (Compatibility::Mismatch, _) => {
                            "ECU build ID differs from the submitted ID"
                        }
                        _ => "ECU identity is inconclusive",
                    },
                ));
            }
        }
        Ok(match self.probe.mode {
            Mode::Check => Next::Disconnect,
            Mode::Session => Next::Stay,
            Mode::Daq(_) | Mode::Dynamic(..)
                if self.info.is_some_and(|info| {
                    info.resources & daq::RESOURCE != 0
                        && info.granularity == AddressGranularity::Byte
                }) =>
            {
                if self.dynamic.is_some() {
                    Next::Control(Control::ProcessorInfo)
                } else {
                    Next::Status
                }
            }
            Mode::Daq(_) | Mode::Dynamic(..) => {
                refuse(status, "ECU does not support byte-addressed DAQ")
            }
        })
    }

    fn daq_reply(&mut self, reply: Reply, status: &mut Status) -> Result<Next, &'static str> {
        if !matches!(self.probe.mode, Mode::Daq(_) | Mode::Dynamic(..)) {
            return Err("No DAQ request");
        }
        let spec = *self.lists.first().ok_or("No DAQ request")?;
        let current = self.lists.get(self.cursor).copied();
        Ok(match reply {
            Reply::Processor(info)
                if self.lists.iter().all(|&spec| {
                    if self.dynamic.is_some() {
                        dynamic_daq::supports(info, spec)
                    } else {
                        info.supports(spec)
                    }
                }) =>
            {
                self.processor = Some(info);
                Next::Control(Control::ResolutionInfo)
            }
            Reply::Processor(info)
                if self
                    .lists
                    .iter()
                    .any(|list| info.max_event_channel != 0 && list.event >= info.max_event_channel) =>
            {
                refuse(
                    status,
                    "The ECU has no event channel with the number of a selected rate. Choose an existing rate.",
                )
            }
            Reply::Resolution(info) => {
                let processor = self.processor.ok_or("Missing DAQ capabilities")?;
                // Lists request the ECU timestamp together; the Core may
                // still drop it for a list whose values cannot fit next to it.
                let timestamped = self.lists.iter().any(|list| list.timestamp);
                let timestamp_valid = if timestamped {
                    matches!(info.timestamp_mode & 7, 1 | 2 | 4)
                        && info.timestamp_ticks > 0
                        && info.timestamp_mode >> 4 <= 12
                } else {
                    processor.properties & 0x10 == 0 || info.timestamp_mode & 8 == 0
                };
                self.width = if timestamped {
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
                self.resolution = Some(info);
                self.cursor = 0;
                if self.dynamic.is_some() {
                    Next::Control(Control::EventInfo(
                        *self.events.first().ok_or("No DAQ event")?,
                    ))
                } else {
                    Next::Control(Control::ListMode(spec.list))
                }
            }
            Reply::Event(event)
                if self.dynamic.is_some()
                    && self.events.get(self.cursor) == Some(&event.event)
                    && event.supports_daq() =>
            {
                self.cursor += 1;
                match self.events.get(self.cursor) {
                    Some(&next) => Next::Control(Control::EventInfo(next)),
                    None => Next::Status,
                }
            }
            Reply::Configured(_) => {
                let d = self
                    .dynamic
                    .as_mut()
                    .ok_or("Unexpected configuration reply")?;
                if !d.plan.current() {
                    return Err("ELF changed during dynamic allocation");
                }
                if let Some(command) = d
                    .plan
                    .prepared
                    .advance(&mut self.session)
                    .map_err(|_| "Dynamic DAQ transaction lost")?
                {
                    Next::Configure(command)
                } else {
                    let layout = d
                        .plan
                        .prepared
                        .layout(&self.session, self.endpoint)
                        .ok_or("Missing acknowledged DAQ layout")?;
                    if layout.lists().len() != self.lists.len()
                        || layout.lists().iter().zip(&self.lists).any(|(list, spec)| {
                            list.spec.list != spec.list
                                || list.spec.event != spec.event
                                || list.spec.prescaler != spec.prescaler
                        })
                    {
                        return Err("Acknowledged DAQ layout differs from the plan");
                    }
                    // The acknowledged modes, including a dropped timestamp.
                    self.lists = layout.lists().iter().map(|list| list.spec).collect();
                    d.lists = layout
                        .lists()
                        .iter()
                        .map(|list| LiveList {
                            spec: list.spec,
                            entries: list.odts().iter().map(|odt| odt.entries.to_vec()).collect(),
                        })
                        .collect();
                    self.cursor = 0;
                    Next::Control(Control::ListMode(self.lists[0].list))
                }
            }
            Reply::Mode(mode)
                if current.is_some_and(|spec| {
                    mode.matches(spec)
                        && (self.dynamic.is_none()
                            || (mode.priority == 0
                                && mode.flags == if spec.timestamp { 0x10 } else { 0 }))
                }) =>
            {
                Next::Control(Control::StartList(current.ok_or("No DAQ list")?))
            }
            Reply::Started {
                first_pid,
                spec: actual,
            } if Some(actual) == current
                && self.stream.as_ref().is_some_and(|s| {
                    s.first_pids.len() == self.cursor + 1 && s.first_pids.last() == Some(&first_pid)
                }) =>
            {
                self.cursor += 1;
                match self.lists.get(self.cursor) {
                    Some(next) => Next::Control(Control::ListMode(next.list)),
                    None => Next::Stay,
                }
            }
            Reply::Stopped { list } if current.is_some_and(|spec| spec.list == list) => {
                self.cursor += 1;
                if let Some(stream) = &mut self.stream {
                    stream.stopped = self.cursor;
                }
                match self.lists.get(self.cursor) {
                    Some(next) => Next::Control(Control::StopList(next.list)),
                    None => {
                        self.stream = None;
                        Next::Disconnect
                    }
                }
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
