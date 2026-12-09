//! Host-side ownership bridge for native script transmission jobs (DEV-042).
//!
//! This is an internal Rust integration contract, not the Python SDK or an ABI.
//! It borrows the measurement's existing scheduler; it never creates another
//! scheduler, thread, adapter or protocol engine. The host must use the same
//! scheduler for the entire lifetime of this registry and serialize access
//! with its existing TX worker. See the integration note before enabling IPC.

use std::{collections::BTreeMap, time::Duration};

use serde::Serialize;

use crate::{
    app_service::{
        AppService, ClientHandle, OperationId, OperationState, Origin, Permission, Scope,
        SessionHandle, TxEndpoint, SERVICE_VERSION,
    },
    can::CanFrame,
    event::ChannelId,
    time::TimestampOrigin,
    transmit::{
        JobId, TxAuthorization, TxConfig, TxError, TxEvent, TxEventKind, TxFailure, TxJobSpec,
        TxRequest, TxScheduler, TxStep, TxTimestampKind,
    },
};

/// Hard limit on the number of script-owned jobs in one measurement.
pub const MAX_NATIVE_TX_JOBS: usize = 32;

/// Internal admission errors. Do not expose host diagnostics verbatim over IPC.
#[derive(Debug)]
pub enum NativeTxError {
    InvalidBinding,
    InvalidDeclaration,
    InvalidDeadline,
    UnsupportedCondition,
    Capacity,
    NotOwned,
    NotAuthorized,
    Service(crate::app_service::ServiceError),
    Scheduler(TxError),
}

impl From<crate::app_service::ServiceError> for NativeTxError {
    fn from(error: crate::app_service::ServiceError) -> Self {
        Self::Service(error)
    }
}

impl From<TxError> for NativeTxError {
    fn from(error: TxError) -> Self {
        Self::Scheduler(error)
    }
}

/// A host-resolved route, never taken from an untrusted worker request.
/// The logical name must be resolved from the active project's channel map.
#[derive(Clone, Copy, Debug)]
pub struct NativeTxBinding {
    pub channel: ChannelId,
    pub endpoint: TxEndpoint,
}

/// A portable route supplied by the measurement host, not by a worker.
#[derive(Clone, Debug)]
pub struct LogicalTxRoute {
    pub name: String,
    pub binding: NativeTxBinding,
}

/// A step in a prepared same-channel transmission sequence.
#[derive(Clone, Debug)]
pub enum PreparedTxStep {
    Send(CanFrame),
    Wait(Duration),
}

/// Inert operations that can be declared before a live channel exists.
/// These are Rust-only candidates, not a frozen Python API.
#[derive(Clone, Debug)]
pub enum PreparedTxAction {
    OneShot(CanFrame),
    Cyclic {
        frame: CanFrame,
        initial_delay: Duration,
        period: Duration,
        repetitions: Option<u32>,
    },
    Sequence(Vec<PreparedTxStep>),
}

impl PreparedTxAction {
    fn bind(&self, channel: ChannelId) -> TxJobSpec {
        match self {
            Self::OneShot(frame) => TxJobSpec::OneShot {
                channel,
                frame: *frame,
            },
            Self::Cyclic {
                frame,
                initial_delay,
                period,
                repetitions,
            } => TxJobSpec::Cyclic {
                channel,
                frame: *frame,
                initial_delay: *initial_delay,
                period: *period,
                repetitions: *repetitions,
            },
            Self::Sequence(steps) => TxJobSpec::Sequence {
                steps: steps
                    .iter()
                    .map(|step| match step {
                        PreparedTxStep::Send(frame) => TxStep::SendFrame {
                            channel,
                            frame: *frame,
                        },
                        PreparedTxStep::Wait(duration) => TxStep::Wait(*duration),
                    })
                    .collect(),
            },
        }
    }
}

/// One declaration, with an identity local to its preparation batch.
/// The relative deadline is measured from activation, not Python startup.
#[derive(Clone, Debug)]
pub struct PreparedTxDeclaration {
    pub id: u32,
    pub logical_channel: String,
    pub action: PreparedTxAction,
    pub deadline_after: Option<Duration>,
}

/// Bounded validated declarations that cannot access any live service.
/// Consumed on activation to prevent accidental reuse across generations.
pub struct PreparedTxBatch {
    declarations: Vec<PreparedTxDeclaration>,
}

impl PreparedTxBatch {
    /// Validates portable names, declaration identities and scheduler shape.
    /// The actual scheduler validates its configured limits again at start.
    pub fn new(declarations: Vec<PreparedTxDeclaration>) -> Result<Self, NativeTxError> {
        if declarations.len() > MAX_NATIVE_TX_JOBS {
            return Err(NativeTxError::Capacity);
        }
        let config = TxConfig::default();
        for (index, declaration) in declarations.iter().enumerate() {
            if declaration.id == 0
                || declaration.logical_channel.is_empty()
                || declaration.logical_channel.len() > 128
                || declaration.logical_channel.trim() != declaration.logical_channel
                || declaration.logical_channel.chars().any(char::is_control)
                || declarations[..index]
                    .iter()
                    .any(|previous| previous.id == declaration.id)
            {
                return Err(NativeTxError::InvalidDeclaration);
            }
            if declaration
                .deadline_after
                .is_some_and(|duration| duration.is_zero())
            {
                return Err(NativeTxError::InvalidDeadline);
            }
            // Bound the allocation before translating the sequence.
            if let PreparedTxAction::Sequence(steps) = &declaration.action {
                if steps.len() > config.max_sequence_steps
                    || !steps
                        .iter()
                        .any(|step| matches!(step, PreparedTxStep::Send(_)))
                {
                    return Err(NativeTxError::InvalidDeclaration);
                }
            }
            declaration
                .action
                .bind(ChannelId::new(0))
                .validate(&config)
                .map_err(TxError::InvalidJob)?;
        }
        Ok(Self { declarations })
    }

    fn bind(
        self,
        routes: &[LogicalTxRoute],
        now: Duration,
    ) -> Result<Vec<(u32, NativeTxDefinition)>, NativeTxError> {
        self.declarations
            .into_iter()
            .map(|declaration| {
                let mut matches = routes
                    .iter()
                    .filter(|route| route.name == declaration.logical_channel);
                let route = matches.next().ok_or(NativeTxError::InvalidBinding)?;
                if matches.next().is_some() {
                    return Err(NativeTxError::InvalidBinding);
                }
                let deadline = declaration
                    .deadline_after
                    .map(|duration| {
                        now.checked_add(duration)
                            .filter(|value| value.as_nanos() <= u128::from(u64::MAX))
                            .ok_or(NativeTxError::InvalidDeadline)
                    })
                    .transpose()?;
                let definition = NativeTxDefinition {
                    binding: route.binding,
                    spec: declaration.action.bind(route.binding.channel),
                    deadline,
                };
                definition.validate(now)?;
                Ok((declaration.id, definition))
            })
            .collect()
    }
}

/// A typed, inert definition. Constructing it performs no transmission.
/// The deadline uses the same monotonic time base as the shared scheduler.
#[derive(Clone, Debug)]
pub struct NativeTxDefinition {
    pub binding: NativeTxBinding,
    pub spec: TxJobSpec,
    pub deadline: Option<Duration>,
}

impl NativeTxDefinition {
    fn validate(&self, now: Duration) -> Result<(), NativeTxError> {
        let binding = self.binding;
        if !binding.endpoint.is_transmit_capable()
            || matches!(binding.endpoint, TxEndpoint::Virtual(n) if n != binding.channel.get())
            || self.spec.tx_channels().as_slice() != [binding.channel]
        {
            return Err(NativeTxError::InvalidBinding);
        }
        // RX-dependent waits need independently authorized source bindings.
        // Do not accidentally grant observations via a transmit permission.
        if let TxJobSpec::Sequence { steps } = &self.spec {
            if steps
                .iter()
                .any(|step| matches!(step, TxStep::WaitForRx { .. }))
            {
                return Err(NativeTxError::UnsupportedCondition);
            }
        }
        if self
            .deadline
            .is_some_and(|deadline| deadline <= now || deadline.as_nanos() > u128::from(u64::MAX))
        {
            return Err(NativeTxError::InvalidDeadline);
        }
        Ok(())
    }
}

/// Bounded aggregate result, never a per-period callback to Python.
/// Completion of scheduling is distinct from confirmation by the adapter.
#[derive(Debug, Default, Serialize)]
struct Evidence {
    requested: u64,
    confirmed: u64,
    hardware_confirmed: u64,
    failed: u64,
    adapter_timeouts: u64,
    adapter_rejected: u64,
    bus_errors: u64,
    disconnected: u64,
    cancelled: u64,
    skipped_slots: u64,
    max_late_ns: u64,
    scheduling_completed: bool,
    stopped: bool,
    deadline_expired: bool,
}

#[derive(Serialize)]
struct ResultEnvelope<'a> {
    version: u16,
    outcome: &'static str,
    event_loss: bool,
    evidence: &'a Evidence,
}

struct Owned {
    client: ClientHandle,
    operation: OperationId,
    binding: NativeTxBinding,
    authorization: TxAuthorization,
    deadline: Option<Duration>,
    stop_generation: u64,
    events_dropped_at_start: u64,
    last_event_seq: Option<u64>,
    invalid_event_order: bool,
    evidence: Evidence,
}

impl Owned {
    fn authorized(&self, service: &AppService, session: SessionHandle) -> bool {
        service
            .verify_approval(
                self.client,
                session,
                Permission::Transmit(self.binding.endpoint),
            )
            .is_ok()
            && service
                .operation_status(self.client, self.operation)
                .is_ok_and(|op| {
                    op.scope == Scope::Session(session) && op.state == OperationState::Running
                })
    }

    fn expired(&self, now: Duration) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }
}

/// Registry of jobs owned by exact script clients in one measurement.
/// A client handle is the non-reused worker identity, not a script file name.
/// The application-service operation ID is the external correlation identity.
pub struct NativeTxJobs {
    session: SessionHandle,
    jobs: BTreeMap<JobId, Owned>,
}

impl NativeTxJobs {
    /// Creates an empty registry for an exact measurement generation.
    pub fn new(session: SessionHandle) -> Self {
        Self {
            session,
            jobs: BTreeMap::new(),
        }
    }

    /// Bind and start a prepared batch on the existing measurement worker.
    /// All definitions bind before any start. If any admission fails, withdraw
    /// all jobs started by this call before returning; the host must not poll
    /// the scheduler or release the activation barrier until this returns.
    pub fn activate_prepared(
        &mut self,
        service: &mut AppService,
        scheduler: &mut TxScheduler,
        client: ClientHandle,
        batch: PreparedTxBatch,
        routes: &[LogicalTxRoute],
        now: Duration,
    ) -> Result<Vec<(u32, OperationId)>, NativeTxError> {
        let definitions = batch.bind(routes, now)?;
        if definitions.len() > MAX_NATIVE_TX_JOBS.saturating_sub(self.jobs.len()) {
            return Err(NativeTxError::Capacity);
        }
        let mut started = Vec::with_capacity(definitions.len());
        for (id, definition) in definitions {
            match self.start(service, scheduler, client, definition, now) {
                Ok(operation) => started.push((id, operation)),
                Err(error) => {
                    for (_, operation) in started {
                        self.cancel(service, scheduler, client, operation);
                    }
                    return Err(error);
                }
            }
        }
        Ok(started)
    }

    /// Starts a definition only with a live script client and exact TX grant.
    /// The service operation registry supplies bounded admission and auditing.
    pub fn start(
        &mut self,
        service: &mut AppService,
        scheduler: &mut TxScheduler,
        client: ClientHandle,
        definition: NativeTxDefinition,
        now: Duration,
    ) -> Result<OperationId, NativeTxError> {
        definition.validate(now)?;
        if self.jobs.len() >= MAX_NATIVE_TX_JOBS {
            return Err(NativeTxError::Capacity);
        }
        if !service
            .client_summaries()
            .iter()
            .any(|entry| entry.client == client && entry.origin == Origin::Script)
        {
            return Err(NativeTxError::NotAuthorized);
        }
        let scope = Scope::Session(self.session);
        let operation = service.begin_operation(
            client,
            SERVICE_VERSION,
            scope,
            Permission::Transmit(definition.binding.endpoint),
        )?;
        service.start_operation(client, operation)?;
        let owned = Owned {
            client,
            operation,
            binding: definition.binding,
            authorization: TxAuthorization::new([definition.binding.channel]).with_allow_physical(
                matches!(definition.binding.endpoint, TxEndpoint::Physical(_)),
            ),
            deadline: definition.deadline,
            stop_generation: scheduler.stop_generation(),
            events_dropped_at_start: scheduler.stats().events_dropped,
            last_event_seq: None,
            invalid_event_order: false,
            evidence: Evidence::default(),
        };
        let job = match scheduler.start(definition.spec, &owned.authorization, now) {
            Ok(job) => job,
            Err(error) => {
                let _ = service.fail_operation(
                    operation,
                    scope,
                    crate::app_service::ErrorKind::ProviderFailure,
                );
                return Err(error.into());
            }
        };
        self.jobs.insert(job, owned);
        Ok(operation)
    }

    /// Earliest deadline of any still-active owned job. Include this in the
    /// existing worker's next-wake calculation; do not create a timer thread.
    #[must_use]
    pub fn next_deadline(&self) -> Option<Duration> {
        self.jobs
            .values()
            .filter(|owned| !owned.evidence.deadline_expired)
            .filter_map(|owned| owned.deadline)
            .min()
    }

    /// Whether a scheduler request belongs to this registry.
    #[must_use]
    pub fn owns(&self, job: JobId) -> bool {
        self.jobs.contains_key(&job)
    }

    /// Revalidate at dispatch, not just at admission. The host must also retain
    /// its existing adapter-queue withdrawal and final dispatch fences.
    pub fn validate_dispatch(
        &self,
        service: &AppService,
        scheduler: &TxScheduler,
        request: &TxRequest,
        now: Duration,
    ) -> Result<(), NativeTxError> {
        let owned = self.jobs.get(&request.job).ok_or(NativeTxError::NotOwned)?;
        if owned.stop_generation != scheduler.stop_generation()
            || owned.expired(now)
            || !owned.authorized(service, self.session)
        {
            return Err(NativeTxError::NotAuthorized);
        }
        scheduler.validate_dispatch(request, &owned.authorization)?;
        Ok(())
    }

    /// Fence revoked, disconnected, expired or centrally stopped jobs before
    /// polling, processing confirmations and dispatch. No worker IPC is needed
    /// for cyclic jobs.
    /// Deadline expiry also withdraws already-pending adapter requests; the
    /// deadline is measured in host time, not an adapter timestamp domain.
    pub fn reconcile(
        &mut self,
        service: &mut AppService,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) {
        service.sweep_expired();
        let session = self.session;
        self.jobs.retain(|job, owned| {
            if owned.stop_generation != scheduler.stop_generation()
                || !owned.authorized(service, session)
            {
                scheduler.withdraw_job(*job);
                let _ = service.cancel_operation(owned.client, owned.operation);
                return false;
            }
            if owned.expired(now) && scheduler.has_job_work(*job) {
                owned.evidence.deadline_expired = true;
                scheduler.withdraw_job(*job);
            }
            true
        });
    }

    /// Cancel one owned job, even when its scheduling has finished but an
    /// adapter confirmation is still pending. No new TX grant is needed.
    pub fn cancel(
        &mut self,
        service: &mut AppService,
        scheduler: &mut TxScheduler,
        client: ClientHandle,
        operation: OperationId,
    ) -> bool {
        let job = self.jobs.iter().find_map(|(id, owned)| {
            (owned.client == client && owned.operation == operation).then_some(*id)
        });
        if let Some(job) = job {
            self.jobs.remove(&job);
            scheduler.withdraw_job(job);
            let _ = service.cancel_operation(client, operation);
            true
        } else {
            false
        }
    }

    /// Worker termination hook. Other clients' jobs remain untouched.
    pub fn cancel_worker(
        &mut self,
        service: &mut AppService,
        scheduler: &mut TxScheduler,
        client: ClientHandle,
    ) {
        self.jobs.retain(|job, owned| {
            if owned.client != client {
                return true;
            }
            scheduler.withdraw_job(*job);
            let _ = service.cancel_operation(client, owned.operation);
            false
        });
    }

    /// Update an existing signal-driven job through the shared DBC encoder.
    pub fn update_signal(
        &self,
        service: &AppService,
        scheduler: &mut TxScheduler,
        client: ClientHandle,
        operation: OperationId,
        update: (&str, f64),
        now: Duration,
    ) -> Result<(), NativeTxError> {
        let (job, owned) = self
            .jobs
            .iter()
            .find(|(_, owned)| owned.client == client && owned.operation == operation)
            .ok_or(NativeTxError::NotOwned)?;
        if owned.stop_generation != scheduler.stop_generation()
            || owned.expired(now)
            || !owned.authorized(service, self.session)
        {
            return Err(NativeTxError::NotAuthorized);
        }
        scheduler.update_signal(*job, update.0, update.1)?;
        Ok(())
    }

    /// Consume a copy of each event from the host's existing event fanout.
    /// Do not drain the scheduler separately or forward the same event twice.
    pub fn observe(&mut self, event: &TxEvent) {
        let job = match &event.kind {
            TxEventKind::Requested { job, .. }
            | TxEventKind::Confirmed { job, .. }
            | TxEventKind::Failed { job, .. }
            | TxEventKind::Cancelled { job, .. }
            | TxEventKind::JobCompleted { job }
            | TxEventKind::JobStopped { job, .. }
            | TxEventKind::SlotsSkipped { job, .. } => *job,
            _ => return,
        };
        let Some(owned) = self.jobs.get_mut(&job) else {
            return;
        };
        if owned.last_event_seq.is_some_and(|seq| event.seq <= seq) {
            owned.invalid_event_order = true;
            return;
        }
        owned.last_event_seq = Some(event.seq);
        let evidence = &mut owned.evidence;
        match &event.kind {
            TxEventKind::Requested { late, .. } => {
                evidence.requested = evidence.requested.saturating_add(1);
                evidence.max_late_ns = evidence
                    .max_late_ns
                    .max(u64::try_from(late.as_nanos()).unwrap_or(u64::MAX));
            }
            TxEventKind::Confirmed { .. } => {
                evidence.confirmed = evidence.confirmed.saturating_add(1);
                if event.timestamp == TxTimestampKind::Confirmation(TimestampOrigin::Hardware) {
                    evidence.hardware_confirmed = evidence.hardware_confirmed.saturating_add(1);
                }
            }
            TxEventKind::Failed { error, .. } => {
                evidence.failed = evidence.failed.saturating_add(1);
                let counter = match error {
                    TxFailure::AdapterTimeout => &mut evidence.adapter_timeouts,
                    TxFailure::Rejected => &mut evidence.adapter_rejected,
                    TxFailure::BusError => &mut evidence.bus_errors,
                    TxFailure::Disconnected => &mut evidence.disconnected,
                };
                *counter = counter.saturating_add(1);
            }
            TxEventKind::Cancelled { .. } => {
                evidence.cancelled = evidence.cancelled.saturating_add(1);
            }
            TxEventKind::JobCompleted { .. } => evidence.scheduling_completed = true,
            TxEventKind::JobStopped { .. } => evidence.stopped = true,
            TxEventKind::SlotsSkipped { count, .. } => {
                evidence.skipped_slots = evidence.skipped_slots.saturating_add(*count);
            }
            _ => {}
        }
    }

    /// Publish bounded terminal evidence through the service operation
    /// registry, after the host has forwarded all drained scheduler events.
    /// "Done" in the service means a result was delivered, not TX success.
    pub fn finish(&mut self, service: &mut AppService, scheduler: &TxScheduler) {
        let scope = Scope::Session(self.session);
        self.jobs.retain(|job, owned| {
            if owned.stop_generation != scheduler.stop_generation()
                || !owned.authorized(service, self.session)
            {
                // Reconcile must still run before polling or dispatch. If the
                // job has work, keep its ownership record for withdrawal there.
                if scheduler.has_job_work(*job) {
                    return true;
                }
                let _ = service.cancel_operation(owned.client, owned.operation);
                return false;
            }
            if scheduler.has_job_work(*job) {
                return true;
            }
            let evidence = &owned.evidence;
            let event_loss = owned.invalid_event_order
                || scheduler.stats().events_dropped != owned.events_dropped_at_start;
            let outcome = if evidence.deadline_expired {
                "deadline_expired"
            } else if event_loss {
                "indeterminate"
            } else if evidence.stopped || evidence.cancelled != 0 {
                "cancelled"
            } else if evidence.failed != 0 || evidence.skipped_slots != 0 {
                "failed"
            } else if evidence.scheduling_completed
                && evidence.requested != 0
                && evidence.requested == evidence.confirmed
            {
                "completed"
            } else {
                "indeterminate"
            };
            let result = ResultEnvelope {
                version: 1,
                outcome,
                event_loss,
                evidence,
            };
            if let Ok(bytes) = serde_json::to_vec(&result) {
                let _ = service.complete_operation(owned.operation, scope, bytes);
            } else {
                let _ = service.fail_operation(
                    owned.operation,
                    scope,
                    crate::app_service::ErrorKind::ProviderFailure,
                );
            }
            false
        });
    }
}
