//! Internal, versioned JSON-line IPC for trusted Python workers.
//! Stdout is protocol-only; stderr carries user output.

mod backlog;
mod can_buffer;
mod computed;
mod cyclic;
mod data_transport;
mod load;
mod modules;
mod pdo;
mod replay;
mod sequence;
mod signals;
mod status;
mod transmit;
mod uds;
pub(crate) mod values;

use crate::app_service::{
    AppService, ClientHandle, Command, ErrorKind, Origin, Permission, ProjectHandle, Reply, Scope,
    SessionHandle, TraceQuery, TraceSelector, TxEndpoint, SERVICE_VERSION,
};
use crate::can::{CanFormat, CanFrame, CanId};
use crate::dbc::{
    import::DbcMessage,
    signal::{DbcRawValue, DbcSignalRaw},
    DbcCatalog,
};
use crate::event::{ChannelId, EventDirection, Observed};
use crate::measurement::frame_source::FrameSource;
use crate::script_engine::{
    messages::{MessageQueue, ScriptMessage, ScriptMessageLevel, ScriptMessageStatus},
    preparation::{
        source_digest, PreparationPhase, PreparationRevision, PreparationStatus, RuntimeIdentity,
    },
    test_runner::TestRun,
    ScriptError, ScriptStopReason,
};
use crate::session::{provider::StartedProvider, CaptureBatch, Subscription, WaitAnyError};
use crate::SourceId;
use data_transport::DataTransport;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, TryLockError, Weak,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub use backlog::{ScriptBacklog, ScriptList};
pub use cyclic::{
    cyclic_link, CyclicControl, CyclicLease, CyclicState, ScriptCyclic, MAX_SCRIPT_CYCLIC,
};
pub use load::{ScriptCallbacks, ScriptLoad, ScriptQueue};
pub use sequence::{sequence_link, ScriptSequence, SequenceControl, SequenceEnd, SequenceLease};
pub use status::ScriptStatus;
pub use transmit::{ScriptTransmit, ScriptTxAction, ScriptTxRefusal, ScriptTxRequest};
pub use uds::{uds_link, ScriptUds, UdsAnswer, UdsReply, UdsWait};

/// Internal IPC revision; independent of the application service revision.
pub const IPC_VERSION: u16 = 1;
/// Maximum request bytes, including the newline.
pub const MAX_REQUEST_BYTES: usize = 4096;
/// Maximum response bytes, including the newline.
pub const MAX_RESPONSE_BYTES: usize = 65536;
// Conservative encoded bounds include escaping, numeric fields and separators.
const PAGE_ENVELOPE_BYTES: usize = 1024;
const RAW_FRAME_JSON_BYTES: usize = 1536;
const DECODED_FRAME_JSON_BYTES: usize = 15360;
/// The script API deliberately exposes smaller pages than the core service.
pub const MAX_SCRIPT_TRACE_ROWS: u32 = 64;
/// Maximum logical CAN channels per managed worker.
pub const MAX_SCRIPT_CAN_CHANNELS: usize = 8;

/// Owner-selected access for one script process. All access is scoped to the
/// supplied project/session. Transmission exists only on channels whose
/// `transmit` endpoint the owner approved, and only through `transmit`.
pub struct ScriptAccess {
    pub service: Arc<Mutex<AppService>>,
    pub project: ProjectHandle,
    pub session: Option<SessionHandle>,
    pub expires_at: Instant,
    pub project_info: bool,
    pub trace: bool,
    /// Owner-selected logical CAN channels of the exact capture generation.
    pub can_channels: Vec<ScriptCanChannel>,
    /// Batches each channel queue may hold before the newest are dropped and
    /// counted for this worker only; must not exceed the session's limit.
    pub queue_batches: usize,
    /// Channel and recording state of the measurement; `None` without one.
    pub status: Option<Arc<ScriptStatus>>,
    /// Transmit queue of the measurement host; `None` makes every channel
    /// receive-only.
    pub transmit: Option<Arc<dyn ScriptTransmit>>,
}

/// A portable name mapped by the trusted host to one runtime CAN channel.
pub struct ScriptCanChannel {
    pub name: String,
    pub source: SourceId,
    pub channel: ChannelId,
    pub dbc: Option<Arc<DbcCatalog<DbcMessage>>>,
    /// Endpoint the owner approves for `canexus.send`; `None` is receive-only.
    pub transmit: Option<TxEndpoint>,
}

struct PreparedState {
    status: PreparationStatus,
    active: Option<Arc<Binding>>,
    activation: Option<Arc<AtomicBool>>,
}

impl PreparedState {
    fn released(&self) -> bool {
        self.activation
            .as_ref()
            .is_some_and(|gate| gate.load(Ordering::Acquire))
    }
}

/// One gate per worker. No capture service mutex is held while the worker waits.
pub(super) struct PreparedControl {
    source_path: PathBuf,
    path: PathBuf,
    revision: PreparationRevision,
    timeout: Duration,
    began: Instant,
    warmup: bool,
    state: Mutex<PreparedState>,
    changed: Condvar,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedReady {
    source_sha256: String,
    runtime: RuntimeIdentity,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedFailure {
    detail: String,
}

impl PreparedControl {
    pub(super) fn new(
        source_path: PathBuf,
        path: PathBuf,
        digest: String,
        revision: PreparationRevision,
        timeout: Duration,
        warmup: bool,
    ) -> Self {
        Self {
            source_path,
            path,
            revision,
            timeout,
            began: Instant::now(),
            warmup,
            state: Mutex::new(PreparedState {
                status: PreparationStatus {
                    phase: PreparationPhase::Preparing,
                    runtime: None,
                    source_sha256: digest,
                    preparation_ms: None,
                    diagnostic: String::new(),
                },
                active: None,
                activation: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn status(&self) -> Option<PreparationStatus> {
        self.state.lock().ok().map(|state| {
            let mut status = state.status.clone();
            if status.phase == PreparationPhase::Ready && state.released() {
                status.phase = PreparationPhase::Active;
            }
            status
        })
    }

    fn active(&self) -> Option<Arc<Binding>> {
        let state = self.state.lock().ok()?;
        if state.released() {
            state.active.clone()
        } else {
            None
        }
    }

    fn bound(&self) -> Option<Arc<Binding>> {
        self.state.lock().ok()?.active.clone()
    }

    fn wake_activation(&self) {
        // Synchronize with the wait predicate to avoid a lost notification.
        let _state = self.state.lock();
        self.changed.notify_all();
    }

    fn fail(&self, detail: &str) {
        if let Ok(mut state) = self.state.lock() {
            if matches!(
                state.status.phase,
                PreparationPhase::Preparing | PreparationPhase::Ready
            ) {
                state.status.phase = PreparationPhase::Failed;
                state.status.diagnostic = detail.into();
            }
            self.changed.notify_all();
        }
    }

    fn close(&self) {
        let active = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.status.phase != PreparationPhase::Failed {
                state.status.phase = PreparationPhase::Stopped;
            }
            self.changed.notify_all();
            state.active.take()
        };
        if let Some(active) = active {
            active.close();
        }
    }

    fn expired(&self) -> bool {
        self.status().is_some_and(|status| {
            status.phase == PreparationPhase::Preparing && self.began.elapsed() >= self.timeout
        })
    }

    fn execute(&self, request: &Request) -> Result<Value, &'static str> {
        match request.method.as_str() {
            "prepare_plan" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                let state = self.state.lock().map_err(|_| "unavailable")?;
                if state.status.phase != PreparationPhase::Preparing {
                    return Err("invalid_preparation_state");
                }
                Ok(json!({
                    "source_sha256": state.status.source_sha256,
                    "warmup": self.warmup,
                }))
            }
            "prepare_ready" => {
                let ready: PreparedReady =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                // Recheck the resolved path and bytes after user initialization,
                // outside the state mutex. Activation independently checks again.
                let current = self.source_path.canonicalize().and_then(|path| {
                    if path != self.path {
                        return Err(io::Error::other("script target changed"));
                    }
                    source_digest(&path)
                });
                let mut state = self.state.lock().map_err(|_| "unavailable")?;
                if state.status.phase != PreparationPhase::Preparing {
                    return Err("invalid_preparation_state");
                }
                if !current.is_ok_and(|digest| digest == state.status.source_sha256) {
                    state.status.phase = PreparationPhase::Failed;
                    state.status.diagnostic = "script source changed during preparation".into();
                    return Err("invalid_preparation_identity");
                }
                if !ready.runtime.valid() || ready.source_sha256 != state.status.source_sha256 {
                    state.status.phase = PreparationPhase::Failed;
                    state.status.diagnostic =
                        "incompatible runtime or changed script source".into();
                    return Err("invalid_preparation_identity");
                }
                if self.began.elapsed() >= self.timeout {
                    state.status.phase = PreparationPhase::Failed;
                    state.status.diagnostic = "script preparation deadline exceeded".into();
                    return Err("preparation_timeout");
                }
                state.status.runtime = Some(ready.runtime);
                state.status.preparation_ms =
                    Some(u64::try_from(self.began.elapsed().as_millis()).unwrap_or(u64::MAX));
                state.status.phase = PreparationPhase::Ready;
                let mut state = self
                    .changed
                    .wait_while(state, |state| {
                        state.status.phase == PreparationPhase::Ready && !state.released()
                    })
                    .map_err(|_| "unavailable")?;
                if state.status.phase != PreparationPhase::Ready || !state.released() {
                    return Err("preparation_cancelled");
                }
                state.status.phase = PreparationPhase::Active;
                Ok(json!({}))
            }
            "prepare_failed" => {
                let failure: PreparedFailure =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                if failure.detail.len() > 512 {
                    return Err("invalid_params");
                }
                self.fail(&failure.detail);
                Ok(json!({}))
            }
            "ping" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                Ok(json!({"ipc_version": IPC_VERSION}))
            }
            _ => self.active().ok_or("not_activated")?.execute(request),
        }
    }
}

pub(super) struct Binding {
    service: Weak<Mutex<AppService>>,
    client: ClientHandle,
    project: ProjectHandle,
    session: Option<SessionHandle>,
    expires_at: Instant,
    closed: AtomicBool,
    events: Mutex<Vec<CanEvents>>,
    requires_channel: bool,
    tests: Option<Arc<Mutex<TestRun>>>,
    prepared: Option<PreparedControl>,
    messages: Mutex<MessageQueue>,
    queue_batches: usize,
    transmit: Option<Arc<dyn ScriptTransmit>>,
    cyclic: Mutex<cyclic::CyclicJobs>,
    /// Send sequences the script defined.
    sequences: Mutex<sequence::Sequences>,
    /// Diagnostic request the script waits for.
    uds: Mutex<uds::Waiting>,
    status: Option<Arc<ScriptStatus>>,
    load: load::LoadMeter,
    /// Measured values the event loop of the script listens to.
    watched: Mutex<values::Watch>,
}

impl Binding {
    pub(super) fn connect(
        access: ScriptAccess,
        tests: Option<Arc<Mutex<TestRun>>>,
    ) -> Result<Self, ErrorKind> {
        Self::connect_prepared(access, tests, None)
    }

    pub(super) fn connect_prepared(
        access: ScriptAccess,
        tests: Option<Arc<Mutex<TestRun>>>,
        prepared: Option<PreparedControl>,
    ) -> Result<Self, ErrorKind> {
        if access
            .session
            .is_some_and(|s| s.project() != access.project)
            || ((access.trace || !access.can_channels.is_empty()) && access.session.is_none())
        {
            return Err(ErrorKind::InvalidScope);
        }
        validate_channels(&access.can_channels)?;
        let mut service = access.service.lock().map_err(|_| ErrorKind::Unavailable)?;
        if access
            .session
            .is_some_and(|session| service.capture(session).is_none())
        {
            return Err(ErrorKind::StaleHandle);
        }
        let client = service
            .connect(access.project, Origin::Script, access.expires_at)
            .map_err(|error| error.kind())?;
        let grants = (|| {
            if access.project_info {
                service.grant(
                    client,
                    Scope::Project(access.project),
                    Permission::ProjectInfo,
                )?;
            }
            if access.trace {
                service.grant(
                    client,
                    Scope::Session(access.session.expect("validated trace scope")),
                    Permission::QueryTrace,
                )?;
            }
            for (index, channel) in access.can_channels.iter().enumerate() {
                if access.can_channels[..index]
                    .iter()
                    .any(|prior| prior.source == channel.source)
                {
                    continue;
                }
                service.grant(
                    client,
                    Scope::Session(access.session.expect("validated CAN scope")),
                    Permission::ReceiveCapture(channel.source),
                )?;
            }
            if access.transmit.is_some() {
                for (index, channel) in access.can_channels.iter().enumerate() {
                    let Some(endpoint) = channel.transmit.filter(|endpoint| {
                        !access.can_channels[..index]
                            .iter()
                            .any(|prior| prior.transmit == Some(*endpoint))
                    }) else {
                        continue;
                    };
                    service.grant(
                        client,
                        Scope::Session(access.session.expect("validated CAN scope")),
                        Permission::Transmit(endpoint),
                    )?;
                }
            }
            Ok::<(), crate::app_service::ServiceError>(())
        })();
        if let Err(error) = grants {
            service.disconnect(client);
            return Err(error.kind());
        }
        if let Some(status) = access.status.as_ref().filter(|_| access.session.is_some()) {
            status.values.enable();
        }
        let requires_channel = access.can_channels.len() > 1;
        let mut events = Vec::with_capacity(access.can_channels.len());
        let queue_batches = access.queue_batches.max(1);
        for channel in access.can_channels {
            let session = access.session.expect("validated CAN scope");
            let subscription = match service.capture(session) {
                Some(StartedProvider::Can(capture)) => {
                    capture.subscribe_channel(channel.source, channel.channel, queue_batches)
                }
                _ => {
                    service.disconnect(client);
                    return Err(ErrorKind::InvalidScope);
                }
            };
            match subscription {
                Ok(subscription) => events.push(CanEvents {
                    channel,
                    subscription: Arc::new(subscription),
                    batch: None,
                    offset: 0,
                    last_poll: None,
                    wanted: false,
                    pdos: Vec::new(),
                }),
                Err(_) => {
                    service.disconnect(client);
                    return Err(ErrorKind::Unavailable);
                }
            }
        }
        Ok(Self {
            service: Arc::downgrade(&access.service),
            client,
            project: access.project,
            session: access.session,
            expires_at: access.expires_at,
            closed: AtomicBool::new(false),
            events: Mutex::new(events),
            requires_channel,
            tests,
            prepared,
            messages: Mutex::new(MessageQueue::default()),
            queue_batches,
            transmit: access.transmit,
            cyclic: Mutex::default(),
            sequences: Mutex::default(),
            uds: Mutex::default(),
            status: access.status,
            load: load::LoadMeter::default(),
            watched: Mutex::default(),
        })
    }

    // Only the script-control and pipe threads call this. Callers must never
    // hold the shared service lock while starting/stopping a script.
    pub(super) fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(prepared) = &self.prepared {
            prepared.close();
        }
        if let Some(service) = self.service.upgrade() {
            if let Ok(mut service) = service.lock() {
                service.disconnect(self.client);
            }
        }
        if let Ok(mut events) = self.events.lock() {
            events.clear();
        }
        if let Some(status) = &self.status {
            status.forget_reader(self.client);
            status.signals.release(self.client);
        }
    }

    // The control worker checks lifetime even for scripts that never poll
    // CAN or call the SDK. A busy service is retried next control tick.
    fn scope_end(&self) -> Option<ScriptStopReason> {
        // EOF may precede normal child exit; the process supervisor owns exit.
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        if let Some(prepared) = &self.prepared {
            if let Some(active) = prepared.bound() {
                return active.scope_end();
            }
            if prepared.expired() {
                prepared.fail("script preparation deadline exceeded");
                return Some(ScriptStopReason::PreparationTimeout);
            }
        }
        if Instant::now() >= self.expires_at {
            return Some(ScriptStopReason::LeaseExpired);
        }
        let Some(service) = self.service.upgrade() else {
            return Some(ScriptStopReason::ServiceUnavailable);
        };
        let service = match service.try_lock() {
            Ok(service) => service,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(_)) => return Some(ScriptStopReason::ServiceUnavailable),
        };
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        if !service
            .client_summaries()
            .iter()
            .any(|client| client.client == self.client && client.project == self.project)
        {
            return Some(ScriptStopReason::ProjectOrClientEnded);
        }
        if self
            .session
            .is_some_and(|session| service.capture(session).is_none())
        {
            return Some(ScriptStopReason::SessionEnded);
        }
        None
    }

    pub(super) fn is_prepared(&self) -> bool {
        self.prepared.is_some()
    }

    fn stage_prepared(
        &self,
        revision: PreparationRevision,
        access: ScriptAccess,
        activation: Arc<AtomicBool>,
    ) -> Result<(), ScriptError> {
        let prepared = self
            .prepared
            .as_ref()
            .ok_or(ScriptError::InvalidPreparation)?;
        let service = self
            .service
            .upgrade()
            .ok_or(ScriptError::InvalidPreparation)?;
        if self.closed.load(Ordering::Acquire)
            || !Arc::ptr_eq(&service, &access.service)
            || access.project != self.project
            || access.session.is_none()
            || Instant::now() >= self.expires_at
            || access.expires_at > self.expires_at
        {
            return Err(ScriptError::InvalidPreparation);
        }
        let status = prepared.status().ok_or(ScriptError::InvalidPreparation)?;
        if status.phase != PreparationPhase::Ready {
            return Err(ScriptError::InvalidPreparation);
        }
        if revision != prepared.revision {
            prepared.fail("configuration or environment revision changed");
            return Err(ScriptError::InvalidPreparation);
        }
        // Never start an old compiled revision. Hash again on the control
        // worker, not on the measurement/capture path.
        let current = prepared.source_path.canonicalize().and_then(|path| {
            if path != prepared.path {
                return Err(io::Error::other("script target changed"));
            }
            source_digest(&path)
        });
        if !current.is_ok_and(|digest| digest == status.source_sha256) {
            prepared.fail("script source changed or became unreadable");
            return Err(ScriptError::InvalidPreparation);
        }
        // The original client must still exist. A failed/expired preparation
        // binding cannot be exchanged for a new live client.
        {
            let service = service
                .lock()
                .map_err(|_| ScriptError::InvalidPreparation)?;
            if !service.client_summaries().iter().any(|client| {
                client.client == self.client
                    && client.project == self.project
                    && !client.expires_in.is_zero()
            }) {
                prepared.fail("preparation client no longer live");
                return Err(ScriptError::InvalidPreparation);
            }
        }
        let active = Arc::new(Self::connect(access, None).map_err(ScriptError::Service)?);
        let mut state = prepared
            .state
            .lock()
            .map_err(|_| ScriptError::InvalidPreparation)?;
        if state.status.phase != PreparationPhase::Ready
            || state.active.is_some()
            || self.closed.load(Ordering::Acquire)
            || activation.load(Ordering::Acquire)
        {
            return Err(ScriptError::InvalidPreparation);
        }
        state.active = Some(active);
        state.activation = Some(activation);
        Ok(())
    }

    fn wake_activation(&self) {
        if let Some(prepared) = &self.prepared {
            prepared.wake_activation();
        }
    }

    fn dispatch(&self, command: Command) -> Result<Reply, ErrorKind> {
        if self.closed.load(Ordering::Acquire) {
            return Err(ErrorKind::UnknownClient);
        }
        let service = self.service.upgrade().ok_or(ErrorKind::Unavailable)?;
        // A busy capture/control service is explicit backpressure. Never
        // queue an unbounded number of script requests or wait for the lock.
        let mut service = service.try_lock().map_err(|_| ErrorKind::Unavailable)?;
        if self.closed.load(Ordering::Acquire) {
            return Err(ErrorKind::UnknownClient);
        }
        service
            .dispatch(self.client, SERVICE_VERSION, command)
            .map_err(|error| error.kind())
    }

    fn receive_can(&self, query: CanQuery<'_>) -> Result<Value, &'static str> {
        let page = self.receive_page(query)?;
        Ok(json!({
            "generation": page.generation,
            "logical_channel": page.logical_channel,
            "frames": page.frames.iter().map(|frame| {
                let mut value = pdo::frame_json(&page.pdos, frame);
                value["logical_channel"] = json!(page.logical_channel);
                if let Some(dbc) = &page.dbc {
                    let (signals, omitted) = decode_signals(dbc, frame, query.selected);
                    value["signals"] = json!(signals);
                    value["signals_omitted"] = json!(omitted);
                }
                value
            }).collect::<Vec<_>>(),
            "overflow_events": page.overflow,
            "pending_events": page.pending,
        }))
    }

    /// A zero wire deadline waits until an event, teardown or lease expiry.
    /// Positive deadlines are bounded snapshots of the same event stream.
    fn live_wait(&self, timeout_ms: u64) -> Result<Duration, &'static str> {
        let lease = self.expires_at.saturating_duration_since(Instant::now());
        match timeout_ms {
            0 => Ok(lease),
            1..=1000 => Ok(lease.min(Duration::from_millis(timeout_ms))),
            _ => Err("invalid_params"),
        }
    }

    fn receive_buffer(&self, request: &Request) -> Result<WireReply, &'static str> {
        if request.version != IPC_VERSION {
            return Err("incompatible_version");
        }
        if self.closed.load(Ordering::Acquire) {
            return Err("unknown_client");
        }
        if let Some(prepared) = &self.prepared {
            return prepared
                .active()
                .ok_or("not_activated")?
                .receive_buffer(request);
        }
        let params: WaitParams =
            serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
        let invalid_limit = !(1..=can_buffer::MAX_ITEMS).contains(&params.limit);
        if invalid_limit || params.signals.is_some() {
            return Err("invalid_params");
        }
        let budget = params.max_bytes.unwrap_or(MAX_RESPONSE_BYTES);
        let limit = binary_wait_limit(params.limit, budget)?;
        let page = self.receive_page(CanQuery {
            limit,
            decode: false,
            selected: None,
            channel: params.channel.as_deref(),
            wait: Some(self.live_wait(params.timeout_ms)?),
        })?;
        let bytes = can_buffer::encode(&page.frames);
        Ok(WireReply::Binary {
            metadata: json!({
                "format": can_buffer::FORMAT,
                "count": page.frames.len(),
                "record_bytes": can_buffer::RECORD_BYTES,
                "binary_bytes": bytes.len(),
                "generation": page.generation,
                "logical_channel": page.logical_channel,
                "overflow_events": page.overflow,
                "pending_events": page.pending,
            }),
            bytes,
        })
    }

    fn receive_page(&self, query: CanQuery<'_>) -> Result<ReceivedCanPage, &'static str> {
        let session = self.session.ok_or("no_measurement")?;
        let shared_service = self.service.upgrade().ok_or("stale_handle")?;
        let began = Instant::now();
        let mut first = true;
        loop {
            let service = transmit::lock_service(&shared_service)?;
            if self.closed.load(Ordering::Acquire) {
                return Err("unknown_client");
            }
            let mut events = self.events.lock().map_err(|_| "unavailable")?;
            let index = channel_index(&events, query.channel, self.requires_channel)?;
            let source = events[index].channel.source;
            if let Err(error) =
                service.verify_approval(self.client, session, Permission::ReceiveCapture(source))
            {
                events.retain(|state| state.channel.source != source);
                return Err(error_name(error.kind()));
            }
            let state = &mut events[index];
            state.wanted = true;
            let dbc = if query.decode {
                Some(Arc::clone(state.channel.dbc.as_ref().ok_or("missing_dbc")?))
            } else {
                None
            };
            if first {
                if query.wait.is_none() {
                    let now = Instant::now();
                    if state
                        .last_poll
                        .is_some_and(|last| now.duration_since(last) < Duration::from_millis(10))
                    {
                        return Err("rate_limited");
                    }
                    state.last_poll = Some(now);
                }
                if let (Some(dbc), Some(selected)) = (&dbc, query.selected) {
                    validate_signal_selection(dbc, selected)?;
                }
                first = false;
            }
            // Authorize each dequeue. Mixed-channel shared batches still
            // require exact filtering before crossing the worker boundary.
            let (frames, overflow, pending) = state.take(query.limit as usize)?;
            let remaining = query
                .wait
                .unwrap_or_default()
                .saturating_sub(began.elapsed());
            if !frames.is_empty() || remaining.is_zero() {
                let logical_channel = state.channel.name.clone();
                let pdos = state.pdos.clone();
                drop(events);
                drop(service);
                return Ok(ReceivedCanPage {
                    generation: session.generation().get(),
                    logical_channel,
                    frames,
                    dbc,
                    pdos,
                    overflow,
                    pending,
                });
            }
            let subscription = Arc::clone(&state.subscription);
            drop(events);
            drop(service);
            if pending != 0 {
                // Already queued/retained work: scan again within the same
                // deadline rather than waiting for another publication.
                continue;
            }

            // The existing capture condition variable wakes on publication or
            // detach. No service or event mutex is held during the wait.
            match subscription.recv_timeout(remaining) {
                Ok(batch) => {
                    let mut events = self.events.lock().map_err(|_| "unavailable")?;
                    let state = events
                        .iter_mut()
                        .find(|state| Arc::ptr_eq(&state.subscription, &subscription))
                        .ok_or("stale_handle")?;
                    if self.closed.load(Ordering::Acquire) {
                        return Err("unknown_client");
                    }
                    // One serial IPC reader owns the cursor. Keep the newly
                    // received batch even if the service is busy on recheck.
                    if state.batch.is_some() {
                        return Err("invalid_event_state");
                    }
                    state.batch = Some(batch);
                    state.offset = 0;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("stale_handle");
                }
            }
            // Recheck the live client, session and source grant before any
            // delivery, including a timeout response. No stale batch escapes.
        }
    }

    /// Wait across explicit logical CAN channels, returning one raw page.
    /// No new subscription is created; all selected grants are checked before
    /// any dequeue and again after a readiness wakeup.
    fn receive_any_can(&self, params: &WaitAnyParams) -> Result<Value, &'static str> {
        let count = params.channels.len();
        let decoded = params.signals.is_some();
        let maximum = if decoded { 4 } else { 32 };
        if count == 0
            || count > MAX_SCRIPT_CAN_CHANNELS
            || params.start_index >= count
            || !(1..=maximum).contains(&params.limit)
            || params.channels.iter().enumerate().any(|(i, name)| {
                name.is_empty() || name.len() > 128 || params.channels[..i].contains(name)
            })
        {
            return Err("invalid_params");
        }
        let selections = params.signals.as_deref().unwrap_or_default();
        if decoded
            && (selections.is_empty()
                || selections.len() > count
                || selections
                    .iter()
                    .map(|selection| selection.keys.len())
                    .sum::<usize>()
                    > MAX_SIGNALS_PER_FRAME
                || selections.iter().enumerate().any(|(i, selection)| {
                    selection.keys.is_empty()
                        || !params.channels.contains(&selection.channel)
                        || selections[..i]
                            .iter()
                            .any(|prior| prior.channel == selection.channel)
                }))
        {
            return Err("invalid_params");
        }
        let limit = bounded_page_limit(
            params.limit,
            decoded,
            params.max_bytes.unwrap_or(MAX_RESPONSE_BYTES),
        )? as usize;
        let wait = self.live_wait(params.timeout_ms)?;
        let began = Instant::now();
        let session = self.session.ok_or("no_measurement")?;
        let shared_service = self.service.upgrade().ok_or("stale_handle")?;

        let mut first = true;
        loop {
            let service = transmit::lock_service(&shared_service)?;
            if self.closed.load(Ordering::Acquire) {
                return Err("unknown_client");
            }
            let mut events = self.events.lock().map_err(|_| "unavailable")?;
            let indices = params
                .channels
                .iter()
                .map(|name| channel_index(&events, Some(name), self.requires_channel))
                .collect::<Result<Vec<_>, _>>()?;
            for &index in &indices {
                let source = events[index].channel.source;
                if let Err(error) = service.verify_approval(
                    self.client,
                    session,
                    Permission::ReceiveCapture(source),
                ) {
                    events.retain(|state| state.channel.source != source);
                    return Err(error_name(error.kind()));
                }
                events[index].wanted = true;
            }

            // Validate every requested DBC selector before any channel dequeues.
            // Catalogs are immutable within the bound session.
            if first {
                for selection in selections {
                    let index = channel_index(&events, Some(&selection.channel), true)?;
                    let dbc = events[index].channel.dbc.as_ref().ok_or("missing_dbc")?;
                    validate_signal_selection(dbc, &selection.keys)?;
                }
                first = false;
            }
            // Serve retained or queued work in caller-specified rotation order.
            // The conservative decoded bound applies when any channel decodes.
            let mut pending_work = false;
            for offset in 0..count {
                let position = (params.start_index + offset) % count;
                let state = &mut events[indices[position]];
                let status = state.subscription.status().ok_or("stale_handle")?;
                if status.pending_events == 0 && state.retained_count() == 0 {
                    continue;
                }
                let (frames, overflow, pending) = state.take(limit)?;
                pending_work |= pending != 0;
                if !frames.is_empty() {
                    let logical_channel = state.channel.name.clone();
                    let pdos = state.pdos.clone();
                    let selection = selections
                        .iter()
                        .find(|selection| selection.channel == logical_channel);
                    let dbc = selection
                        .map(|_| state.channel.dbc.as_ref().cloned().ok_or("missing_dbc"))
                        .transpose()?;
                    drop(events);
                    drop(service);
                    return Ok(json!({
                        "generation": session.generation().get(),
                        "logical_channel": logical_channel,
                        "frames": frames.iter().map(|frame| {
                            let mut value = pdo::frame_json(&pdos, frame);
                            value["logical_channel"] = json!(logical_channel);
                            if let (Some(dbc), Some(selection)) = (&dbc, selection) {
                                let (signals, omitted) =
                                    decode_signals(dbc, frame, Some(&selection.keys));
                                value["signals"] = json!(signals);
                                value["signals_omitted"] = json!(omitted);
                            }
                            value
                        }).collect::<Vec<_>>(),
                        "overflow_events": overflow,
                        "pending_events": pending,
                        "next_start_index": (position + 1) % count,
                    }));
                }
            }

            let remaining = wait.saturating_sub(began.elapsed());
            if remaining.is_zero() {
                return Ok(Value::Null);
            }
            let subscriptions: Vec<_> = indices
                .iter()
                .map(|&index| Arc::clone(&events[index].subscription))
                .collect();
            drop(events);
            drop(service);
            if pending_work {
                // A bounded scan may leave matching observations in a retained
                // mixed-channel batch. Do not sleep while that work remains.
                continue;
            }

            let selected: Vec<_> = subscriptions.iter().map(Arc::as_ref).collect();
            match Subscription::wait_any(&selected, params.start_index, remaining) {
                Ok(_) | Err(WaitAnyError::Timeout) => {}
                Err(WaitAnyError::Disconnected) => return Err("stale_handle"),
                Err(WaitAnyError::InvalidSet) => return Err("invalid_event_state"),
            }
            // Readiness never grants authority or advances a cursor. Loop back
            // under the service guard before examining or delivering data.
        }
    }

    /// Inspect an authorized consumer without advancing its live cursor.
    /// The control stream remains usable during a blocking data wait.
    fn subscription_stats(&self, channel: Option<&str>) -> Result<Value, &'static str> {
        let session = self.session.ok_or("no_measurement")?;
        let shared_service = self.service.upgrade().ok_or("stale_handle")?;
        let service = shared_service.try_lock().map_err(|_| "unavailable")?;
        if self.closed.load(Ordering::Acquire) {
            return Err("unknown_client");
        }
        let mut events = self.events.lock().map_err(|_| "unavailable")?;
        let index = channel_index(&events, channel, self.requires_channel)?;
        let source = events[index].channel.source;
        if let Err(error) =
            service.verify_approval(self.client, session, Permission::ReceiveCapture(source))
        {
            events.retain(|state| state.channel.source != source);
            return Err(error_name(error.kind()));
        }
        let state = &events[index];
        let status = state.subscription.status().ok_or("stale_handle")?;
        let retained = state.retained_count() as u64;
        Ok(json!({
            "generation": session.generation().get(),
            "subscription_id": status.id.get(),
            "logical_channel": state.channel.name,
            "queued_batches": status.delivery.queued_batches,
            "queued_events": status.delivery.queued_events,
            "received_events": status.received_events,
            "overflow_events": status.overflow_events,
            "discarded_events": status.discarded_events,
            "dropped_batches": status.delivery.dropped_batches,
            "pending_events": status.pending_events.saturating_add(retained),
            "capture_pending_events": status.pending_events,
            "capture_queue_occupied": status.pending_events != 0,
            "retained_events": retained,
            "peak_pending_batches": status.peak_pending_batches,
            "queue_capacity_batches": self.queue_batches,
        }))
    }

    fn channels(&self) -> Result<Value, &'static str> {
        let Some(session) = self.session else {
            return Ok(json!([]));
        };
        let service = self.service.upgrade().ok_or("stale_handle")?;
        // Every run() starts with this query: ride out a short contention.
        let service = transmit::lock_service(&service)?;
        if self.closed.load(Ordering::Acquire) {
            return Err("unknown_client");
        }
        let events = self.events.lock().map_err(|_| "unavailable")?;
        let channels: Vec<_> = events
            .iter()
            .filter(|state| {
                service
                    .verify_approval(
                        self.client,
                        session,
                        Permission::ReceiveCapture(state.channel.source),
                    )
                    .is_ok()
            })
            .map(|state| {
                json!({
                    "name": state.channel.name,
                    "source": state.channel.source.get(),
                    "channel": state.channel.channel.get(),
                    "dbc": state.channel.dbc.is_some(),
                    "transmit": self.transmit.is_some() && state.channel.transmit.is_some(),
                    "state": self.status.as_ref().map_or("error_active", |status| {
                        status.channel_name(state.channel.channel)
                    }),
                })
            })
            .collect();
        Ok(json!(channels))
    }

    /// Names of the channels whose DBC defines one signal, for handlers that
    /// do not name a channel.
    fn signal_channels(&self, key: &SignalSelector) -> Result<Value, &'static str> {
        let events = self.events.lock().map_err(|_| "unavailable")?;
        let selected = std::slice::from_ref(key);
        let names: Vec<&str> = events
            .iter()
            .filter(|state| {
                state
                    .channel
                    .dbc
                    .as_ref()
                    .is_some_and(|dbc| validate_signal_selection(dbc, selected).is_ok())
            })
            .map(|state| state.channel.name.as_str())
            .collect();
        Ok(json!(names))
    }

    fn execute(&self, request: &Request) -> Result<Value, &'static str> {
        if request.version != IPC_VERSION {
            return Err("incompatible_version");
        }
        if self.closed.load(Ordering::Acquire) {
            return Err("unknown_client");
        }
        if let Some(prepared) = &self.prepared {
            return prepared.execute(request);
        }
        if request.method.starts_with("test_") {
            if self.closed.load(Ordering::Acquire) {
                return Err("unknown_client");
            }
            let tests = self.tests.as_ref().ok_or("unsupported_method")?;
            return tests
                .lock()
                .map_err(|_| "unavailable")?
                .request(&request.method, request.params.clone());
        }
        match request.method.as_str() {
            "ping" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                Ok(json!({"ipc_version": IPC_VERSION}))
            }
            "write" => {
                let params: WriteParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                let level = ScriptMessageLevel::parse(&params.level).ok_or("invalid_params")?;
                self.messages
                    .lock()
                    .map_err(|_| "unavailable")?
                    .push(level, &params.text);
                Ok(json!({}))
            }
            "send" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.send(&params)?;
                Ok(json!({}))
            }
            "send_signals" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.send_signals(&params)?;
                Ok(json!({}))
            }
            "send_cyclic" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                Ok(json!({"job": self.start_cyclic(&params)?}))
            }
            "cyclic_update" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.update_cyclic(&params)?;
                Ok(json!({}))
            }
            "cyclic_stop" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.stop_cyclic(&params)?;
                Ok(json!({}))
            }
            "sequence_new" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                Ok(json!({"job": self.new_sequence(&params)?}))
            }
            "sequence_step" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.add_sequence_step(params)?;
                Ok(json!({}))
            }
            "sequence_start" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.start_sequence(&params)?;
                Ok(json!({}))
            }
            "sequence_stop" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.stop_sequence(&params)?;
                Ok(json!({}))
            }
            method @ ("sequence_state" | "sequence_wait") => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.sequence_state(&params, method == "sequence_wait")
            }
            "uds_read" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.start_uds(&params)?;
                Ok(json!({}))
            }
            "uds_answer" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                self.poll_uds()
            }
            "cyclic_state" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                Ok(json!({"state": self.cyclic_state(&params)?}))
            }
            "project_info" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                match self
                    .dispatch(Command::ProjectInfo(self.project))
                    .map_err(error_name)?
                {
                    Reply::Project(report) => Ok(json!({
                        "name": report.name,
                        "sources": report.sources.iter().map(|s| s.get()).collect::<Vec<_>>(),
                        "generations": report.sessions.iter().map(|s| s.generation().get()).collect::<Vec<_>>(),
                        "truncated": report.truncated,
                    })),
                    _ => Err("unexpected_reply"),
                }
            }
            "trace" => {
                let params: TraceParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                if !(1..=MAX_SCRIPT_TRACE_ROWS).contains(&params.limit) {
                    return Err("invalid_params");
                }
                let session = self.session.ok_or("no_measurement")?;
                let selector =
                    params
                        .after
                        .map_or(TraceSelector::Newest, |anchor| TraceSelector::After {
                            anchor,
                        });
                match self
                    .dispatch(Command::QueryTrace {
                        session,
                        query: TraceQuery {
                            selector,
                            limit: params.limit,
                        },
                    })
                    .map_err(error_name)?
                {
                    Reply::Trace(page) => Ok(json!({
                        "generation": page.generation.get(),
                        "rows": page.rows.into_iter().map(|row| json!({
                            "sequence": row.sequence,
                            "source": row.source.get(),
                            "timestamp_ns": row.timestamp_ns,
                            "kind": row.kind,
                            "data": row.data,
                            "truncated": row.truncated,
                        })).collect::<Vec<_>>(),
                        "next_after": page.next_after,
                        "truncated": page.truncated,
                    })),
                    _ => Err("unexpected_reply"),
                }
            }
            "channels" => {
                serde_json::from_value::<EmptyParams>(request.params.clone())
                    .map_err(|_| "invalid_params")?;
                self.channels()
            }
            "status_changes" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.status_changes(&params)
            }
            "replay_clock" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.replay_clock(&params)
            }
            "module_events" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.module_events(&params)
            }
            "watch_value" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.watch_value(params)
            }
            "watch_canopen" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.watch_canopen(&params)
            }
            "read_values" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.read_values(&params)
            }
            "list_values" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.list_values(&params)
            }
            "set_signal" => {
                let params =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.set_signal(params)
            }
            "signal_channels" => {
                let key: SignalSelector =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.signal_channels(&key)
            }
            "subscription_stats" => {
                let params: SubscriptionStatsParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.subscription_stats(params.channel.as_deref())
            }
            "poll_can" => {
                let params: PollParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                if !(1..=32).contains(&params.limit) {
                    return Err("invalid_params");
                }
                let max_bytes = params.max_bytes.unwrap_or(MAX_RESPONSE_BYTES);
                let limit = bounded_page_limit(params.limit, false, max_bytes)?;
                self.receive_can(CanQuery {
                    limit,
                    decode: false,
                    selected: None,
                    channel: params.channel.as_deref(),
                    wait: None,
                })
            }
            "poll_signals" => {
                let params: SignalPollParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                if !(1..=4).contains(&params.limit) {
                    return Err("invalid_params");
                }
                let max_bytes = params.max_bytes.unwrap_or(MAX_RESPONSE_BYTES);
                let limit = bounded_page_limit(params.limit, true, max_bytes)?;
                self.receive_can(CanQuery {
                    limit,
                    decode: true,
                    selected: params.signals.as_deref(),
                    channel: params.channel.as_deref(),
                    wait: None,
                })
            }
            "wait_can_any" => {
                let params: WaitAnyParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                self.receive_any_can(&params)
            }
            "wait_can" | "wait_signals" => {
                let params: WaitParams =
                    serde_json::from_value(request.params.clone()).map_err(|_| "invalid_params")?;
                let decode = request.method == "wait_signals";
                let maximum = if decode { 4 } else { 32 };
                let invalid_limit = !(1..=maximum).contains(&params.limit);
                if invalid_limit || (!decode && params.signals.is_some()) {
                    return Err("invalid_params");
                }
                let max_bytes = params.max_bytes.unwrap_or(MAX_RESPONSE_BYTES);
                let limit = bounded_page_limit(params.limit, decode, max_bytes)?;
                self.receive_can(CanQuery {
                    limit,
                    decode,
                    selected: params.signals.as_deref(),
                    channel: params.channel.as_deref(),
                    wait: Some(self.live_wait(params.timeout_ms)?),
                })
            }
            _ => Err("unsupported_method"),
        }
    }
}

fn validate_channels(channels: &[ScriptCanChannel]) -> Result<(), ErrorKind> {
    if channels.len() > MAX_SCRIPT_CAN_CHANNELS {
        return Err(ErrorKind::LimitReached);
    }
    for (index, channel) in channels.iter().enumerate() {
        if channel.name.is_empty()
            || channel.name.len() > 128
            || channel.name.trim() != channel.name
            || channel.name.chars().any(char::is_control)
            || channels[..index].iter().any(|prior| {
                prior.name == channel.name
                    || (prior.source == channel.source && prior.channel == channel.channel)
            })
            || channel.dbc.as_ref().is_some_and(|dbc| {
                dbc.channel().source != channel.source || dbc.channel().channel != channel.channel
            })
        {
            return Err(ErrorKind::InvalidScope);
        }
    }
    Ok(())
}

fn channel_index(
    events: &[CanEvents],
    channel: Option<&str>,
    requires_channel: bool,
) -> Result<usize, &'static str> {
    if events.is_empty() {
        return Err("permission_denied");
    }
    match channel {
        Some(name) => events
            .iter()
            .position(|state| state.channel.name == name)
            .ok_or("unknown_channel"),
        None if !requires_channel && events.len() == 1 => Ok(0),
        None => Err("channel_required"),
    }
}

// A single budgeted shared batch may be partially consumed. No per-frame
// allocations occur on the capture path and no extra publisher is installed.
struct CanEvents {
    channel: ScriptCanChannel,
    subscription: Arc<Subscription>,
    batch: Option<CaptureBatch>,
    offset: usize,
    last_poll: Option<Instant>,
    // The script asked for this channel at least once.
    wanted: bool,
    /// PDO layouts whose values the frames carry for the script.
    pdos: Vec<Arc<dyn FrameSource>>,
}

// A waiting bridge may hold an Arc temporarily; detach explicitly so close
// wakes that wait without waiting for the last Arc to be dropped.
impl Drop for CanEvents {
    fn drop(&mut self) {
        self.subscription.unsubscribe();
    }
}

#[derive(Clone, Copy)]
struct CanQuery<'a> {
    limit: u32,
    decode: bool,
    selected: Option<&'a [SignalSelector]>,
    channel: Option<&'a str>,
    wait: Option<Duration>,
}

struct ReceivedCanPage {
    generation: u64,
    logical_channel: String,
    frames: Vec<Observed<CanFrame>>,
    dbc: Option<Arc<DbcCatalog<DbcMessage>>>,
    pdos: Vec<Arc<dyn FrameSource>>,
    overflow: u64,
    pending: u64,
}

type CanPage = (Vec<Observed<CanFrame>>, u64, u64);

impl CanEvents {
    fn retained_count(&self) -> usize {
        self.batch.as_ref().map_or(0, |batch| {
            batch.batch.events()[self.offset..]
                .iter()
                .filter(|event| event.channel == self.channel.channel)
                .count()
        })
    }

    fn take(&mut self, limit: usize) -> Result<CanPage, &'static str> {
        let mut frames = Vec::with_capacity(limit);
        let mut scanned = 0;
        while frames.len() < limit && scanned < 128 {
            if self.batch.is_none() {
                match self.subscription.recv_timeout(Duration::ZERO) {
                    Ok(batch) => {
                        self.batch = Some(batch);
                        self.offset = 0;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        return Err("stale_handle");
                    }
                }
            }
            let batch = self.batch.as_ref().expect("received batch");
            let count = (limit - frames.len()).min(128 - scanned);
            let end = (self.offset + count).min(batch.batch.len());
            frames.extend(
                batch.batch.events()[self.offset..end]
                    .iter()
                    .filter(|event| event.channel == self.channel.channel)
                    .copied(),
            );
            scanned += end - self.offset;
            self.offset = end;
            if end == batch.batch.len() {
                self.batch = None;
                self.offset = 0;
            }
        }
        let status = self.subscription.status().ok_or("stale_handle")?;
        let retained = self.retained_count();
        // A mixed batch can end with unrelated observations. Release it before
        // sleeping so that the next wake cannot collide with a stale tail.
        if retained == 0 {
            self.batch = None;
            self.offset = 0;
        }
        Ok((
            frames,
            status.overflow_events,
            status.pending_events.saturating_add(retained as u64),
        ))
    }
}

fn can_json(frame: &Observed<CanFrame>) -> Value {
    let flags = frame.value.flags();
    let time = frame.timestamp;
    json!({
        "source": frame.id.source.get(),
        "sequence": frame.id.sequence,
        "channel": frame.channel.get(),
        "direction": match frame.direction {
            EventDirection::Rx => "rx",
            EventDirection::Tx => "tx",
        },
        "can_id": frame.value.id().raw(),
        "extended": frame.value.id().is_extended(),
        "fd": flags.format == CanFormat::Fd,
        "brs": flags.bit_rate_switch,
        "esi": flags.error_state_indicator,
        "remote": flags.remote,
        "dlc": frame.value.dlc(),
        "data": frame.value.data(),
        "ticks": time.ticks,
        "clock_domain": time.domain.get(),
        "resolution_numerator_ns": time.resolution.numerator_ns(),
        "resolution_denominator": time.resolution.denominator(),
        "timestamp_ns": time.elapsed_ns(),
        "timestamp_origin": time.origin.as_str(),
        "timestamp_quality": format!("{:?}", time.quality),
    })
}

// Four frames * sixteen signal entries * 768 encoded bytes leaves room
// for frame metadata and the envelope under MAX_RESPONSE_BYTES.
const MAX_SIGNALS_PER_FRAME: usize = 16;
const MAX_SIGNAL_BYTES: usize = 768;

fn decode_signals(
    catalog: &DbcCatalog<DbcMessage>,
    frame: &Observed<CanFrame>,
    selected: Option<&[SignalSelector]>,
) -> (Vec<Value>, usize) {
    if selected.is_some_and(|keys| !keys.iter().any(|key| key.id() == Some(frame.value.id()))) {
        return (Vec::new(), 0);
    }
    let Some(interpretation) = catalog.default_interpretation(frame) else {
        return (Vec::new(), 0);
    };
    let message = interpretation.definition;
    let Ok(outcomes) = message.decode_signals(&frame.value) else {
        return (Vec::new(), 0);
    };
    let mut signals = Vec::new();
    let mut omitted = 0;
    for outcome in outcomes {
        if selected.is_some_and(|keys| {
            !keys
                .iter()
                .any(|key| key.id() == Some(frame.value.id()) && key.name == outcome.signal.name)
        }) {
            continue;
        }
        if signals.len() == MAX_SIGNALS_PER_FRAME
            || message.name.len() > 128
            || outcome.signal.name.len() > 128
            || outcome.signal.unit.len() > 128
        {
            omitted += 1;
            continue;
        }
        let mut entry = json!({
            "dbc_source": interpretation.dbc_source.get(),
            "message": message.name,
            "name": outcome.signal.name,
            "unit": outcome.signal.unit,
        });
        match outcome.result {
            Ok(value) => {
                if value.label.is_some_and(|label| label.len() > 256) {
                    omitted += 1;
                    continue;
                }
                let (kind, raw) = match value.raw {
                    DbcSignalRaw::Integer(DbcRawValue::Unsigned(raw)) => ("unsigned", json!(raw)),
                    DbcSignalRaw::Integer(DbcRawValue::Signed(raw)) => ("signed", json!(raw)),
                    DbcSignalRaw::Float(raw) => ("float", json!(raw)),
                };
                entry["raw_kind"] = json!(kind);
                entry["raw"] = raw;
                entry["physical"] = json!(value.physical);
                entry["label"] = json!(value.label);
            }
            Err(error) => {
                entry["error"] = json!(format!("{error:?}"));
            }
        }
        if serde_json::to_vec(&entry).is_ok_and(|bytes| bytes.len() <= MAX_SIGNAL_BYTES) {
            signals.push(entry);
        } else {
            omitted += 1;
        }
    }
    (signals, omitted)
}

// Validate against the same first enabled definition used by decoding.
// Invalid selections never consume a pending capture page.
fn validate_signal_selection(
    catalog: &DbcCatalog<DbcMessage>,
    selected: &[SignalSelector],
) -> Result<(), &'static str> {
    if selected.is_empty() || selected.len() > MAX_SIGNALS_PER_FRAME {
        return Err("invalid_params");
    }
    for (index, key) in selected.iter().enumerate() {
        let id = key.id().ok_or("invalid_params")?;
        if key.name.is_empty() || key.name.len() > 128 || selected[..index].contains(key) {
            return Err("invalid_params");
        }
        let message = catalog
            .sources()
            .iter()
            .filter(|source| source.is_enabled())
            .find_map(|source| source.message(id))
            .ok_or("unknown_signal")?;
        if !message.signals.iter().any(|signal| signal.name == key.name) {
            return Err("unknown_signal");
        }
    }
    Ok(())
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.close();
    }
}

fn error_name(error: ErrorKind) -> &'static str {
    match error {
        ErrorKind::IncompatibleVersion => "incompatible_version",
        ErrorKind::UnknownClient => "unknown_client",
        ErrorKind::ExpiredClient => "expired_client",
        ErrorKind::PermissionDenied => "permission_denied",
        ErrorKind::StaleHandle => "stale_handle",
        ErrorKind::InvalidScope => "invalid_scope",
        ErrorKind::InvalidSources => "invalid_sources",
        ErrorKind::LimitReached => "limit_reached",
        ErrorKind::ResourceBusy => "resource_busy",
        ErrorKind::Unavailable => "unavailable",
        ErrorKind::ProviderFailure => "provider_failure",
        ErrorKind::RateLimited => "rate_limited",
        ErrorKind::Unauthenticated => "unauthenticated",
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u16,
    id: u64,
    method: String,
    params: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

/// Untrusted `write` parameters; the host re-validates level and bounds text.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteParams {
    text: String,
    level: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscriptionStatsParams {
    channel: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PollParams {
    limit: u32,
    channel: Option<String>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignalPollParams {
    limit: u32,
    channel: Option<String>,
    signals: Option<Vec<SignalSelector>>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitParams {
    limit: u32,
    timeout_ms: u64,
    max_bytes: Option<usize>,
    channel: Option<String>,
    signals: Option<Vec<SignalSelector>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitAnyParams {
    channels: Vec<String>,
    start_index: usize,
    limit: u32,
    timeout_ms: u64,
    max_bytes: Option<usize>,
    signals: Option<Vec<ChannelSignalSelection>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelSignalSelection {
    channel: String,
    keys: Vec<SignalSelector>,
}

fn binary_wait_limit(limit: u32, max_bytes: usize) -> Result<u32, &'static str> {
    if !(PAGE_ENVELOPE_BYTES + can_buffer::RECORD_BYTES..=MAX_RESPONSE_BYTES).contains(&max_bytes) {
        return Err("invalid_byte_budget");
    }
    Ok(limit.min(((max_bytes - PAGE_ENVELOPE_BYTES) / can_buffer::RECORD_BYTES) as u32))
}

fn bounded_page_limit(limit: u32, decode: bool, max_bytes: usize) -> Result<u32, &'static str> {
    let frame_bound = if decode {
        DECODED_FRAME_JSON_BYTES
    } else {
        RAW_FRAME_JSON_BYTES
    };
    if max_bytes > MAX_RESPONSE_BYTES || max_bytes < PAGE_ENVELOPE_BYTES + frame_bound {
        return Err("invalid_byte_budget");
    }
    let fits = (max_bytes - PAGE_ENVELOPE_BYTES) / frame_bound;
    Ok(limit.min(fits as u32))
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct SignalSelector {
    can_id: u32,
    extended: bool,
    name: String,
}

impl SignalSelector {
    fn id(&self) -> Option<CanId> {
        if self.extended {
            CanId::extended(self.can_id)
        } else {
            CanId::standard(u16::try_from(self.can_id).ok()?)
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceParams {
    limit: u32,
    after: Option<u64>,
}

fn read_request(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut line = Vec::new();
    let count = reader
        .take(MAX_REQUEST_BYTES as u64)
        .read_until(b'\n', &mut line)?;
    if count == 0 {
        return Ok(None);
    }
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversize or incomplete script request",
        ));
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn error_reply(id: u64, code: &str) -> Value {
    json!({"version": IPC_VERSION, "id": id, "error": {"code": code}})
}

fn is_data_method(method: &str) -> bool {
    matches!(
        method,
        "poll_can"
            | "poll_signals"
            | "wait_can"
            | "wait_signals"
            | "wait_can_buffer"
            | "wait_can_any"
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenDataParams {
    token: String,
}

enum WireReply {
    Json(Value),
    Binary { metadata: Value, bytes: Vec<u8> },
}

fn serve(
    mut reader: impl BufRead,
    mut writer: impl Write,
    binding: &Binding,
    mut execute: impl FnMut(&Request) -> Result<WireReply, &'static str>,
) -> io::Result<()> {
    let mut previous = 0;
    while !binding.closed.load(Ordering::Acquire) {
        let Some(request) = read_request(&mut reader)? else {
            return Ok(());
        };
        if request.id <= previous {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "non-increasing script request ID",
            ));
        }
        previous = request.id;
        let (reply, mut binary) = match execute(&request) {
            Ok(WireReply::Json(result)) => (
                json!({"version": IPC_VERSION, "id": request.id, "result": result}),
                Vec::new(),
            ),
            Ok(WireReply::Binary { metadata, bytes }) => (
                json!({"version": IPC_VERSION, "id": request.id, "result": metadata}),
                bytes,
            ),
            Err(code) => (error_reply(request.id, code), Vec::new()),
        };
        let mut encoded = serde_json::to_vec(&reply)?;
        let response_limit = if is_data_method(&request.method) {
            request
                .params
                .get("max_bytes")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .filter(|value| (PAGE_ENVELOPE_BYTES..=MAX_RESPONSE_BYTES).contains(value))
                .unwrap_or(MAX_RESPONSE_BYTES)
        } else {
            MAX_RESPONSE_BYTES
        };
        if encoded.len() + binary.len() >= response_limit {
            encoded = serde_json::to_vec(&error_reply(request.id, "response_too_large"))?;
            binary.clear();
        }
        encoded.push(b'\n');
        writer.write_all(&encoded)?;
        writer.write_all(&binary)?;
        writer.flush()?;
    }
    Ok(())
}

pub(super) struct Bridge {
    binding: Arc<Binding>,
    failed: Arc<AtomicBool>,
    data: Arc<DataTransport>,
    thread: JoinHandle<()>,
}

impl Bridge {
    pub(super) fn spawn(
        output: impl Read + Send + 'static,
        input: impl Write + Send + 'static,
        binding: Binding,
    ) -> io::Result<Self> {
        let binding = Arc::new(binding);
        let failed = Arc::new(AtomicBool::new(false));
        let data = Arc::new(DataTransport::default());
        let thread_data = Arc::clone(&data);
        let thread_binding = Arc::clone(&binding);
        let thread_failed = Arc::clone(&failed);
        let thread = thread::Builder::new()
            .name("canexus-script-ipc".into())
            .spawn(move || {
                let result = serve(BufReader::new(output), input, &thread_binding, |request| {
                    if request.version != IPC_VERSION {
                        return Err("incompatible_version");
                    }
                    if thread_binding.closed.load(Ordering::Acquire) {
                        return Err("unknown_client");
                    }
                    if is_data_method(&request.method) {
                        return Err("wrong_transport");
                    }
                    if request.method == "open_data" {
                        let params: OpenDataParams = serde_json::from_value(request.params.clone())
                            .map_err(|_| "invalid_params")?;
                        let port = thread_data.open(&thread_binding, &params.token)?;
                        return Ok(WireReply::Json(json!({"port": port, "transport": "loopback_json_v1", "can_buffer": can_buffer::FORMAT, "event_wait": "lease_v1"})));
                    }
                    if request.method == "report_load" {
                        return thread_binding
                            .load
                            .report(&request.params)
                            .map(WireReply::Json);
                    }
                    thread_binding.execute(request).map(WireReply::Json)
                });
                if result.is_err() {
                    thread_failed.store(true, Ordering::Release);
                }
                thread_data.close();
                thread_binding.close();
            })?;
        Ok(Self {
            binding,
            failed,
            data,
            thread,
        })
    }

    pub(super) fn read_messages(&self, max: usize) -> Vec<ScriptMessage> {
        self.binding
            .messages
            .lock()
            .map(|mut queue| queue.drain(max))
            .unwrap_or_default()
    }

    pub(super) fn message_status(&self) -> ScriptMessageStatus {
        self.binding
            .messages
            .lock()
            .map(|queue| queue.status())
            .unwrap_or_default()
    }

    pub(super) fn load(&self) -> ScriptLoad {
        self.binding.load()
    }

    pub(super) fn close(&self) {
        self.data.close();
        self.binding.close();
    }

    pub(super) fn scope_end(&self) -> Option<ScriptStopReason> {
        self.binding.scope_end()
    }

    pub(super) fn preparation_status(&self) -> Option<PreparationStatus> {
        self.binding
            .prepared
            .as_ref()
            .and_then(PreparedControl::status)
    }

    pub(super) fn activate_prepared(
        &self,
        revision: PreparationRevision,
        access: ScriptAccess,
    ) -> Result<(), ScriptError> {
        let activation = Arc::new(AtomicBool::new(false));
        self.stage_prepared(revision, access, Arc::clone(&activation))?;
        activation.store(true, Ordering::Release);
        self.wake_activation();
        Ok(())
    }

    pub(super) fn stage_prepared(
        &self,
        revision: PreparationRevision,
        access: ScriptAccess,
        activation: Arc<AtomicBool>,
    ) -> Result<(), ScriptError> {
        self.binding.stage_prepared(revision, access, activation)
    }

    pub(super) fn wake_activation(&self) {
        self.binding.wake_activation();
    }

    pub(super) fn finished(&self) -> bool {
        self.thread.is_finished() && self.data.finished()
    }

    pub(super) fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire) || self.data.failed()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn rejects_oversize_and_incomplete_requests_without_reading_to_eof() {
        let mut oversized = Cursor::new(vec![b'x'; MAX_REQUEST_BYTES * 2]);
        assert!(read_request(&mut oversized).is_err());
        assert_eq!(oversized.position(), MAX_REQUEST_BYTES as u64);
        assert!(read_request(&mut Cursor::new(b"{}")).is_err());
    }

    #[test]
    fn rejects_extra_envelope_fields_and_duplicate_ids() {
        let mut duplicate =
            Cursor::new(b"{\"version\":1,\"id\":1,\"id\":2,\"method\":\"ping\",\"params\":{}}\n");
        assert!(read_request(&mut duplicate).is_err());
        let mut extra = Cursor::new(
            b"{\"version\":1,\"id\":1,\"method\":\"ping\",\"params\":{},\"project\":7}\n",
        );
        assert!(read_request(&mut extra).is_err());
    }

    #[test]
    fn signal_pages_preserve_priority_scope_and_report_omissions() {
        use crate::can::{CanFrameFlags, CanId};
        use crate::dbc::{import::parse_dbc_source, DbcChannel, DbcSourceId};
        use crate::event::{ChannelId, RawEventId};
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };

        let mut text = String::from("BO_ 291 Engine: 8 ECU\n");
        for bit in 0..17 {
            use std::fmt::Write as _;
            writeln!(text, " SG_ S{bit} : {bit}|1@1+ (1,0) [0|1] \"\" ECU").unwrap();
        }
        let source = SourceId::new(1);
        let channel = ChannelId::new(2);
        let catalog = DbcCatalog::new(
            DbcChannel { source, channel },
            vec![
                parse_dbc_source(DbcSourceId::new(9), false, &text).unwrap(),
                parse_dbc_source(DbcSourceId::new(7), true, &text).unwrap(),
                parse_dbc_source(DbcSourceId::new(8), true, &text).unwrap(),
            ],
        )
        .unwrap();
        let mut event = Observed {
            id: RawEventId {
                source,
                sequence: 1,
            },
            channel,
            timestamp: EventTimestamp::new(
                0,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(291).unwrap(),
                CanFrameFlags::CLASSIC,
                8,
                &[255; 8],
            )
            .unwrap(),
        };
        let (signals, omitted) = decode_signals(&catalog, &event, None);
        assert_eq!(signals.len(), 16);
        assert_eq!(omitted, 1);
        assert!(signals.iter().all(|signal| signal["dbc_source"] == 7));
        assert_eq!(signals[0]["raw"], 1);
        let selected = [SignalSelector {
            can_id: 291,
            extended: false,
            name: "S16".into(),
        }];
        assert_eq!(validate_signal_selection(&catalog, &selected), Ok(()));
        let (signals, omitted) = decode_signals(&catalog, &event, Some(&selected));
        assert_eq!(omitted, 0);
        assert_eq!(signals.len(), 1);
        assert_eq!(signals[0]["name"], "S16");
        let unknown = [SignalSelector {
            can_id: 291,
            extended: true,
            name: "S16".into(),
        }];
        assert_eq!(
            validate_signal_selection(&catalog, &unknown),
            Err("unknown_signal")
        );
        event.channel = ChannelId::new(3);
        assert_eq!(decode_signals(&catalog, &event, None), (Vec::new(), 0));
        event.channel = channel;
        event.value = CanFrame::new(
            CanId::extended(291).unwrap(),
            CanFrameFlags::CLASSIC,
            8,
            &[255; 8],
        )
        .unwrap();
        assert_eq!(decode_signals(&catalog, &event, None), (Vec::new(), 0));
    }

    #[test]
    fn typed_buffer_budget_is_validated_before_consuming() {
        assert_eq!(binary_wait_limit(128, 1167), Err("invalid_byte_budget"));
        assert_eq!(binary_wait_limit(128, 1168), Ok(1));
        assert_eq!(binary_wait_limit(128, 1312), Ok(2));
        assert_eq!(binary_wait_limit(128, MAX_RESPONSE_BYTES), Ok(128));
        assert_eq!(
            binary_wait_limit(128, MAX_RESPONSE_BYTES + 1),
            Err("invalid_byte_budget")
        );
    }

    #[test]
    fn json_page_byte_budget_is_bounded_before_dequeue() {
        use crate::can::CanFrameFlags;
        use crate::event::RawEventId;
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };

        assert_eq!(bounded_page_limit(32, false, 4096), Ok(2));
        assert_eq!(bounded_page_limit(4, true, 16384), Ok(1));
        assert_eq!(bounded_page_limit(32, false, MAX_RESPONSE_BYTES), Ok(32));
        assert_eq!(bounded_page_limit(4, true, MAX_RESPONSE_BYTES), Ok(4));
        assert_eq!(
            bounded_page_limit(1, false, 1024),
            Err("invalid_byte_budget")
        );
        assert_eq!(
            bounded_page_limit(1, true, MAX_RESPONSE_BYTES + 1),
            Err("invalid_byte_budget")
        );
        let event = Observed {
            id: RawEventId {
                source: SourceId::new(u64::MAX),
                sequence: u64::MAX,
            },
            channel: ChannelId::new(u32::MAX),
            timestamp: EventTimestamp::new(
                u64::MAX,
                ClockDomainId::new(u64::MAX),
                TimestampResolution::new(u64::MAX, u64::MAX).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Discontinuous,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::extended(0x1fffffff).unwrap(),
                CanFrameFlags::FD,
                15,
                &[255; 64],
            )
            .unwrap(),
        };
        let mut frame = can_json(&event);
        frame["logical_channel"] = json!("\"".repeat(128));
        let raw_len = serde_json::to_vec(&frame).unwrap().len();
        assert!(raw_len < RAW_FRAME_JSON_BYTES, "{raw_len}");
        frame["signals"] = json!(vec![
            "x".repeat(MAX_SIGNAL_BYTES - 2);
            MAX_SIGNALS_PER_FRAME
        ]);
        frame["signals_omitted"] = json!(512);
        let decoded_len = serde_json::to_vec(&frame).unwrap().len();
        assert!(decoded_len < DECODED_FRAME_JSON_BYTES, "{decoded_len}");
    }

    #[test]
    fn snapshot_budgets_preserve_unconsumed_events_and_wire_bounds() {
        use crate::can::CanFrameFlags;
        use crate::dbc::{import::parse_dbc_source, DbcChannel, DbcSourceId};
        use crate::event::RawEventId;
        use crate::ingest::{BatchBudget, IngestConfig};
        use crate::session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        };
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };

        let service = Arc::new(Mutex::new(AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(4, 4, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        )));
        let source = SourceId::new(1);
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session, input, independent) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[source]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual capture");
            };
            let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                panic!("expected CAN capture");
            };
            (
                project,
                session,
                capture.input(),
                capture.subscribe(source, 1).unwrap(),
            )
        };
        let binding = Arc::new(
            Binding::connect(
                ScriptAccess {
                    service: Arc::clone(&service),
                    project,
                    session: Some(session),
                    expires_at: expiry,
                    project_info: false,
                    trace: false,
                    can_channels: vec![ScriptCanChannel {
                        name: "test".into(),
                        source,
                        channel: ChannelId::new(1),
                        dbc: Some(Arc::new(
                            DbcCatalog::new(
                                DbcChannel {
                                    source,
                                    channel: ChannelId::new(1),
                                },
                                vec![parse_dbc_source(
                                    DbcSourceId::new(1),
                                    true,
                                    "BO_ 291 Engine: 1 ECU\n SG_ Speed : 0|8@1+ (1,0) [0|255] \"\" ECU\n",
                                )
                                .unwrap()],
                            )
                            .unwrap(),
                        )),transmit: None, }],queue_batches: 1, status: None, transmit: None, },
                None,
            )
            .unwrap(),
        );
        for sequence in 0..4 {
            input
                .submit(
                    session.generation(),
                    Observed {
                        id: RawEventId { source, sequence },
                        channel: ChannelId::new(1),
                        timestamp: EventTimestamp::new(
                            sequence,
                            ClockDomainId::new(1),
                            TimestampResolution::new(1, 1).unwrap(),
                            TimestampOrigin::Synthetic,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction: EventDirection::Rx,
                        value: CanFrame::new(
                            CanId::standard(291).unwrap(),
                            CanFrameFlags::CLASSIC,
                            1,
                            &[42],
                        )
                        .unwrap(),
                    },
                )
                .unwrap();
        }
        let received = independent.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(received.batch.events().len(), 4);
        let request = |method: &str, params: Value| {
            let mut input = serde_json::to_vec(&json!({
                "version": IPC_VERSION, "id": 1, "method": method, "params": params
            }))
            .unwrap();
            input.push(b'\n');
            let mut output = Vec::new();
            serve(Cursor::new(input), &mut output, &binding, |request| {
                binding.execute(request).map(WireReply::Json)
            })
            .unwrap();
            let reply: Value = serde_json::from_slice(&output).unwrap();
            (reply, output.len())
        };
        assert_eq!(
            binding.subscription_stats(None).unwrap()["pending_events"],
            4
        );
        for (method, budget) in [("poll_can", 2559), ("poll_signals", 16383)] {
            let (reply, _) = request(method, json!({"limit": 4, "max_bytes": budget}));
            assert_eq!(reply["error"]["code"], "invalid_byte_budget");
        }
        assert_eq!(
            binding.subscription_stats(None).unwrap()["pending_events"],
            4
        );
        let (decoded, size) = request("poll_signals", json!({"limit": 4, "max_bytes": 16384}));
        assert!(size <= 16384);
        assert_eq!(decoded["result"]["frames"].as_array().unwrap().len(), 1);
        assert_eq!(decoded["result"]["frames"][0]["sequence"], 0);
        assert_eq!(
            decoded["result"]["frames"][0]["signals"][0]["physical"],
            42.0
        );
        assert_eq!(decoded["result"]["pending_events"], 3);
        // Keep the existing nonblocking snapshot rate limit between requests.
        thread::sleep(Duration::from_millis(20));
        let (raw, size) = request("poll_can", json!({"limit": 32, "max_bytes": 2560}));
        assert!(size <= 2560);
        assert_eq!(raw["result"]["frames"].as_array().unwrap().len(), 1);
        assert_eq!(raw["result"]["frames"][0]["sequence"], 1);
        assert_eq!(raw["result"]["pending_events"], 2);
        // An older request without a budget retains the full-page default.
        thread::sleep(Duration::from_millis(20));
        let (remaining, _) = request("poll_can", json!({"limit": 32}));
        let frames = remaining["result"]["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["sequence"], 2);
        assert_eq!(frames[1]["sequence"], 3);
        assert_eq!(remaining["result"]["pending_events"], 0);
        assert_eq!(independent.status().unwrap().overflow_events, 0);
        binding.close();
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    #[test]
    fn blocking_wait_rechecks_revoked_grant_before_delivery() {
        use crate::can::CanFrameFlags;
        use crate::event::RawEventId;
        use crate::ingest::{BatchBudget, IngestConfig};
        use crate::session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        };
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };

        let service = Arc::new(Mutex::new(AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        )));
        let source = SourceId::new(1);
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session, input, independent) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[source]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual capture");
            };
            let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                panic!("expected CAN capture");
            };
            (
                project,
                session,
                capture.input(),
                capture.subscribe(source, 1).unwrap(),
            )
        };
        let binding = Arc::new(
            Binding::connect(
                ScriptAccess {
                    service: Arc::clone(&service),
                    project,
                    session: Some(session),
                    expires_at: expiry,
                    project_info: false,
                    trace: false,
                    can_channels: vec![ScriptCanChannel {
                        name: "test".into(),
                        source,
                        channel: ChannelId::new(1),
                        dbc: None,
                        transmit: None,
                    }],
                    queue_batches: 1,
                    status: None,
                    transmit: None,
                },
                None,
            )
            .unwrap(),
        );
        let client = binding.client;
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        let waiting = Arc::clone(&binding);
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            waiting.receive_can(CanQuery {
                limit: 1,
                decode: false,
                selected: None,
                channel: None,
                wait: Some(Duration::from_secs(1)),
            })
        });
        started_rx.recv().unwrap();
        // Let the bridge enter the empty subscription's condition wait.
        // The service stays usable while it waits.
        thread::sleep(Duration::from_millis(30));
        service.lock().unwrap().revoke(
            client,
            Scope::Session(session),
            Permission::ReceiveCapture(source),
        );
        input
            .submit(
                session.generation(),
                Observed {
                    id: RawEventId {
                        source,
                        sequence: 0,
                    },
                    channel: ChannelId::new(1),
                    timestamp: EventTimestamp::new(
                        0,
                        ClockDomainId::new(1),
                        TimestampResolution::new(1, 1).unwrap(),
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanFrame::new(
                        CanId::standard(0x123).unwrap(),
                        CanFrameFlags::CLASSIC,
                        1,
                        &[42],
                    )
                    .unwrap(),
                },
            )
            .unwrap();
        assert_eq!(worker.join().unwrap(), Err("permission_denied"));
        let received = independent.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(received.batch.events()[0].value.data(), &[42]);
        assert_eq!(independent.status().unwrap().overflow_events, 0);
        binding.close();
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    #[test]
    fn multi_channel_wait_preserves_rotation_byte_bounds_and_authorization() {
        use crate::can::CanFrameFlags;
        use crate::dbc::{import::parse_dbc_source, DbcChannel, DbcSourceId};
        use crate::event::RawEventId;
        use crate::ingest::{BatchBudget, IngestConfig};
        use crate::session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        };
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };

        let service = Arc::new(Mutex::new(AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        )));
        let first = SourceId::new(1);
        let second = SourceId::new(2);
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session, input, independent) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[first, second]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual capture");
            };
            let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                panic!("expected CAN capture");
            };
            (
                project,
                session,
                capture.input(),
                capture.subscribe(second, 4).unwrap(),
            )
        };
        let binding = Binding::connect(
            ScriptAccess {
                service: Arc::clone(&service),
                project,
                session: Some(session),
                expires_at: expiry,
                project_info: false,
                trace: false,
                can_channels: vec![
                    ScriptCanChannel {
                        name: "first".into(),
                        source: first,
                        channel: ChannelId::new(1),
                        dbc: None,transmit: None, },
                    ScriptCanChannel {
                        name: "second".into(),
                        source: second,
                        channel: ChannelId::new(2),
                        dbc: Some(Arc::new(
                            DbcCatalog::new(
                                DbcChannel {
                                    source: second,
                                    channel: ChannelId::new(2),
                                },
                                vec![parse_dbc_source(
                                    DbcSourceId::new(1),
                                    true,
                                    "BO_ 291 Engine: 1 ECU\n SG_ Speed : 0|8@1+ (1,0) [0|255] \"\" ECU\n",
                                )
                                .unwrap()],
                            )
                            .unwrap(),
                        )),transmit: None, },
                ],queue_batches: 1, status: None, transmit: None, },
            None,
        )
        .unwrap();
        let submit = |source, channel, sequence| {
            input
                .submit(
                    session.generation(),
                    Observed {
                        id: RawEventId { source, sequence },
                        channel: ChannelId::new(channel),
                        timestamp: EventTimestamp::new(
                            sequence,
                            ClockDomainId::new(source.get()),
                            TimestampResolution::new(1, 1).unwrap(),
                            TimestampOrigin::Synthetic,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction: EventDirection::Rx,
                        value: CanFrame::new(
                            CanId::standard(0x123).unwrap(),
                            CanFrameFlags::CLASSIC,
                            1,
                            &[42],
                        )
                        .unwrap(),
                    },
                )
                .unwrap();
        };
        let request = |channels: Value, start_index, max_bytes, timeout_ms| {
            let mut input = serde_json::to_vec(&json!({
                "version": IPC_VERSION, "id": 1, "method": "wait_can_any",
                "params": {"channels": channels, "start_index": start_index,
                    "limit": 32, "max_bytes": max_bytes, "timeout_ms": timeout_ms}
            }))
            .unwrap();
            input.push(b'\n');
            let mut output = Vec::new();
            serve(Cursor::new(input), &mut output, &binding, |request| {
                binding.execute(request).map(WireReply::Json)
            })
            .unwrap();
            let reply: Value = serde_json::from_slice(&output).unwrap();
            (reply, output.len())
        };
        let channels = json!(["first", "second"]);
        let decoded_request = |channel: &str, name: &str, max_bytes| {
            let params = WaitAnyParams {
                channels: vec!["first".into(), "second".into()],
                start_index: 1,
                limit: 4,
                timeout_ms: 1,
                max_bytes: Some(max_bytes),
                signals: Some(vec![ChannelSignalSelection {
                    channel: channel.into(),
                    keys: vec![SignalSelector {
                        can_id: 291,
                        extended: false,
                        name: name.into(),
                    }],
                }]),
            };
            binding.receive_any_can(&params)
        };
        assert!(request(channels.clone(), 0, 2560, 1).0["result"].is_null());
        submit(first, 1, 0);
        submit(second, 2, 0);
        // Only the second subscription overflows. The independent consumer
        // still receives both original observations.
        submit(second, 2, 1);
        assert_eq!(
            request(channels.clone(), 0, 2559, 1).0["error"]["code"],
            "invalid_byte_budget"
        );
        assert_eq!(
            request(json!(["first", "first"]), 0, 2560, 1).0["error"]["code"],
            "invalid_params"
        );
        assert_eq!(
            request(json!(["first", "unknown"]), 0, 2560, 1).0["error"]["code"],
            "unknown_channel"
        );
        assert_eq!(
            decoded_request("second", "Speed", 16383),
            Err("invalid_byte_budget")
        );
        assert_eq!(decoded_request("first", "Speed", 16384), Err("missing_dbc"));
        assert_eq!(
            decoded_request("second", "Unknown", 16384),
            Err("unknown_signal")
        );
        assert_eq!(
            binding.subscription_stats(Some("first")).unwrap()["pending_events"],
            1
        );
        let (a, size) = request(channels.clone(), 0, 2560, 1);
        assert!(size <= 2560);
        assert_eq!(a["result"]["logical_channel"], "first");
        assert_eq!(a["result"]["frames"][0]["sequence"], 0);
        assert_eq!(a["result"]["overflow_events"], 0);
        assert_eq!(a["result"]["next_start_index"], 1);
        submit(first, 1, 1);
        let (b, size) = request(channels.clone(), 1, 2560, 1);
        assert!(size <= 2560);
        assert_eq!(b["result"]["logical_channel"], "second");
        assert_eq!(b["result"]["overflow_events"], 1);
        assert_eq!(b["result"]["frames"][0]["sequence"], 0);
        assert_eq!(b["result"]["next_start_index"], 0);
        assert_eq!(
            binding.subscription_stats(Some("first")).unwrap()["pending_events"],
            1
        );
        let raw = decoded_request("second", "Speed", 16384).unwrap();
        assert_eq!(raw["logical_channel"], "first");
        assert_eq!(raw["frames"][0]["sequence"], 1);
        assert!(raw["frames"][0].get("signals").is_none());
        submit(second, 2, 2);
        let decoded = decoded_request("second", "Speed", 16384).unwrap();
        assert_eq!(decoded["logical_channel"], "second");
        assert_eq!(decoded["frames"][0]["sequence"], 2);
        assert_eq!(decoded["frames"][0]["signals"][0]["physical"], 42.0);
        assert_eq!(decoded["frames"][0]["signals_omitted"], 0);
        assert!(serde_json::to_vec(&decoded).unwrap().len() < 16384);

        // A selected grant can disappear while the common condition wait is
        // sleeping. Wake it with a different channel; no data may escape.
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(0);
        thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                started_tx.send(()).unwrap();
                binding.receive_any_can(&WaitAnyParams {
                    channels: vec!["first".into(), "second".into()],
                    start_index: 0,
                    limit: 1,
                    timeout_ms: 1000,
                    max_bytes: Some(2560),
                    signals: None,
                })
            });
            started_rx.recv().unwrap();
            thread::sleep(Duration::from_millis(30));
            service.lock().unwrap().revoke(
                binding.client,
                Scope::Session(session),
                Permission::ReceiveCapture(second),
            );
            submit(first, 1, 2);
            assert_eq!(waiter.join().unwrap(), Err("permission_denied"));
        });
        assert_eq!(
            binding.subscription_stats(Some("first")).unwrap()["pending_events"],
            1
        );
        for sequence in 0..3 {
            let delivery = independent.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(delivery.batch.events()[0].id.sequence, sequence);
        }
        assert_eq!(independent.status().unwrap().overflow_events, 0);
        binding.close();
        service.lock().unwrap().stop_capture(session).unwrap();
    }
}
