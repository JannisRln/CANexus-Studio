//! Measurement-scoped Interactive Generator control plane.
//!
//! One capture worker owns this registry and the existing shared scheduler.
//! The registry never owns an adapter, thread, timer or persisted configuration.
//! A trusted host checks the live service client/endpoint grants before calling
//! it; the scheduler independently checks channel authorization.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Duration,
};

use super::{
    generator::{CompiledGenerator, GeneratorError, GeneratorRun},
    scheduler::FrameUpdateError,
    JobId, TxAuthorization, TxError, TxEvent, TxEventKind, TxFailure, TxJobSpec, TxScheduler,
    TxTimestampKind,
};
use crate::{
    can::{CanFrame, CanId},
    event::ChannelId,
    session::Generation,
    time::TimestampOrigin,
};

/// Maximum retained message identities per measurement.
pub const MAX_INTERACTIVE_MESSAGES: usize = 512;
/// Maximum commands in an atomic group start.
pub const MAX_INTERACTIVE_GROUP: usize = 32;
/// Refused commands retained for a host that reads the snapshot late. A host
/// with at most this many unprocessed commands never misses a refusal.
pub const MAX_INTERACTIVE_REFUSALS: usize = 64;

/// Stable caller-supplied widget identity (not a session or scheduler ID).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GeneratorId(pub u64);

/// Stable message identity within one generator.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct MessageId(pub u64);

/// Stable group identity within one generator.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GroupId(pub u64);

/// Globally distinct generator/message pair within a project.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct MessageKey {
    pub generator: GeneratorId,
    pub message: MessageId,
}

/// Exact, ephemeral execution identity. Never persist or restore it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunId {
    pub generation: Generation,
    pub key: MessageKey,
    pub job: JobId,
}

/// A validated-at-admission plan. Changes to values do not resend this plan.
#[derive(Clone, Debug)]
pub enum MessagePlan {
    /// One-shot, literal cyclic or DBC signal-driven cyclic job.
    Scheduled(TxJobSpec),
    /// Start idle; send only when the encoded payload changes.
    OnChange {
        channel: ChannelId,
        baseline: CanFrame,
    },
    /// A pre-encoded waveform using the same cyclic scheduling contract.
    Waveform {
        program: CompiledGenerator,
        run: GeneratorRun,
    },
}

impl MessagePlan {
    /// The immutable TX channel, or refusal of a sequence in this registry.
    pub fn channel(&self) -> Result<ChannelId, InteractiveError> {
        match self {
            Self::Scheduled(
                TxJobSpec::OneShot { channel, .. }
                | TxJobSpec::Cyclic { channel, .. }
                | TxJobSpec::SignalDriven { channel, .. },
            )
            | Self::OnChange { channel, .. } => Ok(*channel),
            Self::Waveform { program, .. } => Ok(program.channel()),
            Self::Scheduled(TxJobSpec::Sequence { .. }) => Err(InteractiveError::InvalidPlan),
        }
    }
}

/// One explicit start; portable configuration remains with the caller.
#[derive(Clone, Debug)]
pub struct StartMessage {
    pub key: MessageKey,
    pub group: Option<GroupId>,
    pub enabled: bool,
    pub plan: MessagePlan,
    /// J1939 source address the frame claims to come from. The message is
    /// refused or stopped if another node uses it on the same channel.
    pub source_address: Option<u8>,
}

/// Small runtime commands. Live edits carry an exact run and only the changed
/// encoded frame or signal value. A multiplexor change replaces the active
/// signal set atomically; it does not transfer a DBC definition or restart.
#[derive(Clone, Debug)]
pub enum InteractiveAction {
    Start(StartMessage),
    /// All supplied entries must be enabled and admissible; otherwise none can transmit.
    StartGroup(Vec<StartMessage>),
    Stop(MessageKey),
    /// Stops exactly the listed messages; idle or unknown entries are ignored.
    StopMessages(BTreeSet<MessageKey>),
    StopGroup {
        generator: GeneratorId,
        group: GroupId,
    },
    StopGenerator(GeneratorId),
    /// Disabling withdraws work. Enabling never starts transmission.
    SetEnabled {
        key: MessageKey,
        enabled: bool,
    },
    /// Deletion withdraws work and releases the retained status entry.
    Remove(MessageKey),
    UpdateFrame {
        run: RunId,
        frame: CanFrame,
    },
    UpdateSignal {
        run: RunId,
        name: String,
        value: f64,
    },
    ReplaceSignals {
        run: RunId,
        values: Vec<(String, f64)>,
    },
}

impl InteractiveAction {
    /// Whether a single or grouped start contains a compiled waveform.
    #[must_use]
    pub fn contains_waveform(&self) -> bool {
        match self {
            Self::Start(start) => matches!(&start.plan, MessagePlan::Waveform { .. }),
            Self::StartGroup(starts) => starts
                .iter()
                .any(|start| matches!(&start.plan, MessagePlan::Waveform { .. })),
            _ => false,
        }
    }
}

/// Command envelope; the generation is taken from the live measurement,
/// never from persisted configuration.
#[derive(Clone, Debug)]
pub struct InteractiveRequest {
    pub generation: Generation,
    /// Caller correlation ID, echoed in the latest command result.
    pub serial: u64,
    pub action: InteractiveAction,
}

/// Typed command/admission failure, separate from adapter results.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InteractiveError {
    StaleGeneration,
    Closed,
    InvalidPlan,
    InvalidGroup,
    Capacity,
    Duplicate(MessageKey),
    Disabled(MessageKey),
    Busy(MessageKey),
    /// Another node sends with the J1939 source address of the message.
    AddressInUse {
        key: MessageKey,
        address: u8,
    },
    StaleRun(RunId),
    Scheduler {
        key: MessageKey,
        error: TxError,
    },
    Waveform {
        key: MessageKey,
        error: GeneratorError,
    },
    Frame {
        key: MessageKey,
        error: FrameUpdateError,
    },
    /// The live host service refused the request before scheduler admission.
    HostDenied(String),
}

/// Successful control-plane outcome, not proof of bus transmission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InteractiveOutcome {
    Started(Vec<RunId>),
    Stopped(usize),
    Enabled,
    Removed,
    Updated,
}

/// Scheduling and reporting state. Completed means no remaining scheduler
/// work; inspect counters to distinguish failure, host acceptance and echo.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MessageState {
    #[default]
    Idle,
    Running,
    AwaitingReports,
    Completed,
    Stopped,
    /// The bounded event stream lost the terminal scheduling evidence.
    EndedUnknown,
}

/// Per-run evidence. Lateness is host scheduler lateness, not bus jitter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MessageCounters {
    pub requested: u64,
    pub host_accepted: u64,
    pub hardware_confirmed: u64,
    pub synthetic_confirmed: u64,
    pub other_confirmed: u64,
    pub failed: u64,
    pub cancelled: u64,
    pub missed_slots: u64,
    pub deadline_misses: u64,
    pub max_lateness: Duration,
    pub last_lateness: Option<Duration>,
    /// Maximum absolute change of consecutive request lateness values.
    pub max_request_jitter: Duration,
    pub last_confirmation: Option<(Duration, TimestampOrigin)>,
    pub last_failure: Option<TxFailure>,
    pub evidence_incomplete: bool,
}

/// Retained state of one configured message, without a configuration copy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageStatus {
    pub run: Option<RunId>,
    pub channel: Option<ChannelId>,
    pub group: Option<GroupId>,
    pub enabled: bool,
    /// J1939 source address of the current run.
    pub source_address: Option<u8>,
    /// The run was stopped because another node uses `source_address`.
    pub address_conflict: bool,
    /// A trigger started the current run, not a command of the host.
    pub by_trigger: bool,
    pub state: MessageState,
    pub counters: MessageCounters,
    /// The next scheduler deadline; idle change jobs have none.
    pub next_due: Option<Duration>,
}

impl Default for MessageStatus {
    fn default() -> Self {
        Self {
            run: None,
            channel: None,
            group: None,
            enabled: true,
            source_address: None,
            address_conflict: false,
            by_trigger: false,
            state: MessageState::Idle,
            counters: MessageCounters::default(),
            next_due: None,
        }
    }
}

/// A bounded snapshot for every independent widget on this measurement.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InteractiveSnapshot {
    pub generation: Generation,
    pub closed: bool,
    pub messages: BTreeMap<MessageKey, MessageStatus>,
    pub last_result: Option<(u64, Result<InteractiveOutcome, InteractiveError>)>,
    /// Most recent refusals by command serial, oldest first (bounded).
    pub refusals: VecDeque<(u64, InteractiveError)>,
    pub events_dropped: u64,
}

const fn address_bit(address: u8) -> (usize, u64) {
    ((address >> 6) as usize, 1 << (address & 63))
}

/// Single-worker registry sharing all TX resources with other producers.
pub struct InteractiveRuntime {
    generation: Generation,
    messages: BTreeMap<MessageKey, MessageStatus>,
    // Only jobs with active or pending work; retained status is separate.
    by_job: BTreeMap<JobId, MessageKey>,
    last_result: Option<(u64, Result<InteractiveOutcome, InteractiveError>)>,
    refusals: VecDeque<(u64, InteractiveError)>,
    events_dropped: u64,
    /// J1939 source addresses received so far by channel number, one bit per
    /// address.
    used_addresses: BTreeMap<u32, [u64; 4]>,
    closed: bool,
}

impl InteractiveRuntime {
    /// Creates an empty registry for an already allocated capture generation.
    #[must_use]
    pub fn new(generation: Generation) -> Self {
        Self {
            generation,
            messages: BTreeMap::new(),
            by_job: BTreeMap::new(),
            last_result: None,
            refusals: VecDeque::new(),
            events_dropped: 0,
            used_addresses: BTreeMap::new(),
            closed: false,
        }
    }

    /// Notes the J1939 source address of a frame that another node sent on
    /// `channel`, and stops the messages that use the same address. Returns
    /// whether work was withdrawn. An address stays in use until the end of
    /// the measurement.
    ///
    /// Call it for received frames only, never for the own transmissions.
    pub fn observe_received(
        &mut self,
        scheduler: &mut TxScheduler,
        channel: ChannelId,
        id: CanId,
    ) -> bool {
        // Identifiers with the extended data page are not J1939.
        const EXTENDED_DATA_PAGE: u32 = 1 << 25;
        if !id.is_extended() || id.raw() & EXTENDED_DATA_PAGE != 0 {
            return false;
        }
        let address = id.raw() as u8;
        let used = self.used_addresses.entry(channel.get()).or_default();
        let (word, bit) = address_bit(address);
        if used[word] & bit != 0 {
            return false;
        }
        used[word] |= bit;
        let mut stopped = false;
        for status in self.messages.values_mut() {
            if status.channel == Some(channel)
                && status.source_address == Some(address)
                && status
                    .run
                    .is_some_and(|run| scheduler.withdraw_job(run.job))
            {
                status.state = MessageState::Stopped;
                status.address_conflict = true;
                stopped = true;
            }
        }
        stopped
    }

    /// Whether another node has sent with this J1939 source address on
    /// `channel` in this measurement.
    #[must_use]
    pub fn address_in_use(&self, channel: ChannelId, address: u8) -> bool {
        let (word, bit) = address_bit(address);
        self.used_addresses
            .get(&channel.get())
            .is_some_and(|used| used[word] & bit != 0)
    }

    fn check_generation(&self, generation: Generation) -> Result<(), InteractiveError> {
        if generation != self.generation {
            return Err(InteractiveError::StaleGeneration);
        }
        if self.closed {
            return Err(InteractiveError::Closed);
        }
        Ok(())
    }

    fn current(&self, run: RunId) -> Result<&MessageStatus, InteractiveError> {
        self.check_generation(run.generation)?;
        self.messages
            .get(&run.key)
            .filter(|status| status.run == Some(run) && status.enabled)
            .ok_or(InteractiveError::StaleRun(run))
    }

    /// Exact channels needing live service approval for this command.
    /// Stops, deletion and enable toggles have no TX permission requirement.
    pub fn channels(
        &self,
        request: &InteractiveRequest,
    ) -> Result<Vec<ChannelId>, InteractiveError> {
        self.check_generation(request.generation)?;
        let mut channels = Vec::new();
        match &request.action {
            InteractiveAction::Start(start) => channels.push(start.plan.channel()?),
            InteractiveAction::StartGroup(starts) => {
                if starts.is_empty() || starts.len() > MAX_INTERACTIVE_GROUP {
                    return Err(InteractiveError::InvalidGroup);
                }
                for start in starts {
                    let channel = start.plan.channel()?;
                    if !channels.contains(&channel) {
                        channels.push(channel);
                    }
                }
            }
            InteractiveAction::UpdateFrame { run, .. }
            | InteractiveAction::UpdateSignal { run, .. }
            | InteractiveAction::ReplaceSignals { run, .. } => {
                let status = self.current(*run)?;
                channels.push(status.channel.ok_or(InteractiveError::StaleRun(*run))?);
            }
            _ => {}
        }
        Ok(channels)
    }

    /// Records a refused command without starting or changing scheduler work.
    pub fn refuse(&mut self, serial: u64, error: InteractiveError) {
        self.record(serial, Err(error));
    }

    fn record(&mut self, serial: u64, result: Result<InteractiveOutcome, InteractiveError>) {
        if let Err(error) = &result {
            if self.refusals.len() >= MAX_INTERACTIVE_REFUSALS {
                self.refusals.pop_front();
            }
            self.refusals.push_back((serial, error.clone()));
        }
        self.last_result = Some((serial, result));
    }

    /// Executes one explicit command under current host-provided authorization.
    /// The capture worker must not poll/dispatch concurrently with this call.
    pub fn apply(
        &mut self,
        scheduler: &mut TxScheduler,
        request: InteractiveRequest,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<InteractiveOutcome, InteractiveError> {
        let serial = request.serial;
        let result = self.apply_inner(scheduler, request, auth, now);
        self.record(serial, result.clone());
        result
    }

    /// Starts one message for a trigger, under the same checks as
    /// [`Self::apply`]. The command results of the host stay untouched: its
    /// serials do not count this start.
    pub fn start_by_trigger(
        &mut self,
        scheduler: &mut TxScheduler,
        start: StartMessage,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<(), InteractiveError> {
        self.check_generation(self.generation)?;
        let key = start.key;
        self.start_group(scheduler, vec![start], auth, now)?;
        if let Some(status) = self.messages.get_mut(&key) {
            status.by_trigger = true;
        }
        Ok(())
    }

    /// Stops one message for a trigger; `false` if it was not running.
    pub fn stop_by_trigger(&mut self, scheduler: &mut TxScheduler, key: MessageKey) -> bool {
        self.stop_matching(scheduler, |candidate, _| candidate == key) > 0
    }

    fn apply_inner(
        &mut self,
        scheduler: &mut TxScheduler,
        request: InteractiveRequest,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<InteractiveOutcome, InteractiveError> {
        self.check_generation(request.generation)?;
        match request.action {
            InteractiveAction::Start(start) => self.start_group(scheduler, vec![start], auth, now),
            InteractiveAction::StartGroup(starts) => self.start_group(scheduler, starts, auth, now),
            InteractiveAction::Stop(key) => Ok(InteractiveOutcome::Stopped(
                self.stop_matching(scheduler, |candidate, _| candidate == key),
            )),
            InteractiveAction::StopMessages(keys) => Ok(InteractiveOutcome::Stopped(
                self.stop_matching(scheduler, |candidate, _| keys.contains(&candidate)),
            )),
            InteractiveAction::StopGroup { generator, group } => Ok(InteractiveOutcome::Stopped(
                self.stop_matching(scheduler, |key, status| {
                    key.generator == generator && status.group == Some(group)
                }),
            )),
            InteractiveAction::StopGenerator(generator) => Ok(InteractiveOutcome::Stopped(
                self.stop_matching(scheduler, |key, _| key.generator == generator),
            )),
            InteractiveAction::SetEnabled { key, enabled } => {
                if !self.messages.contains_key(&key)
                    && self.messages.len() >= MAX_INTERACTIVE_MESSAGES
                {
                    return Err(InteractiveError::Capacity);
                }
                if !enabled {
                    self.stop_matching(scheduler, |candidate, _| candidate == key);
                }
                self.messages.entry(key).or_default().enabled = enabled;
                Ok(InteractiveOutcome::Enabled)
            }
            InteractiveAction::Remove(key) => {
                self.stop_matching(scheduler, |candidate, _| candidate == key);
                if let Some(run) = self.messages.remove(&key).and_then(|status| status.run) {
                    self.by_job.remove(&run.job);
                }
                Ok(InteractiveOutcome::Removed)
            }
            InteractiveAction::UpdateFrame { run, frame } => {
                self.authorize_run(scheduler, run, auth)?;
                scheduler
                    .update_frame(run.job, frame, now)
                    .map_err(|error| InteractiveError::Frame {
                        key: run.key,
                        error,
                    })?;
                Ok(InteractiveOutcome::Updated)
            }
            InteractiveAction::UpdateSignal { run, name, value } => {
                self.authorize_run(scheduler, run, auth)?;
                scheduler
                    .update_signal(run.job, &name, value)
                    .map_err(|error| InteractiveError::Scheduler {
                        key: run.key,
                        error,
                    })?;
                Ok(InteractiveOutcome::Updated)
            }
            InteractiveAction::ReplaceSignals { run, values } => {
                self.authorize_run(scheduler, run, auth)?;
                scheduler
                    .replace_signals(run.job, values)
                    .map_err(|error| InteractiveError::Scheduler {
                        key: run.key,
                        error,
                    })?;
                Ok(InteractiveOutcome::Updated)
            }
        }
    }

    fn authorize_run(
        &self,
        scheduler: &TxScheduler,
        run: RunId,
        auth: &TxAuthorization,
    ) -> Result<(), InteractiveError> {
        let status = self.current(run)?;
        let channel = status.channel.ok_or(InteractiveError::StaleRun(run))?;
        scheduler
            .authorize_channel(channel, auth)
            .map_err(|error| InteractiveError::Scheduler {
                key: run.key,
                error,
            })?;
        Ok(())
    }

    fn start_group(
        &mut self,
        scheduler: &mut TxScheduler,
        starts: Vec<StartMessage>,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<InteractiveOutcome, InteractiveError> {
        if starts.is_empty() || starts.len() > MAX_INTERACTIVE_GROUP {
            return Err(InteractiveError::InvalidGroup);
        }
        let mut keys = BTreeSet::new();
        let mut additional = 0;
        for start in &starts {
            if !keys.insert(start.key) {
                return Err(InteractiveError::Duplicate(start.key));
            }
            let previous = self.messages.get(&start.key);
            if !start.enabled || previous.is_some_and(|status| !status.enabled) {
                return Err(InteractiveError::Disabled(start.key));
            }
            if previous
                .and_then(|status| status.run)
                .is_some_and(|run| scheduler.has_job_work(run.job))
            {
                return Err(InteractiveError::Busy(start.key));
            }
            if previous.is_none() {
                additional += 1;
            }
            let channel = start.plan.channel()?;
            if let Some(address) = start
                .source_address
                .filter(|&address| self.address_in_use(channel, address))
            {
                return Err(InteractiveError::AddressInUse {
                    key: start.key,
                    address,
                });
            }
            scheduler
                .authorize_channel(channel, auth)
                .map_err(|error| InteractiveError::Scheduler {
                    key: start.key,
                    error,
                })?;
        }
        if self.messages.len() + additional > MAX_INTERACTIVE_MESSAGES {
            return Err(InteractiveError::Capacity);
        }
        let mut admitted: Vec<(RunId, MessageStatus)> = Vec::with_capacity(starts.len());
        // Admission order is the supplied group order. No poll is possible
        // inside this transaction; a later refusal withdraws all earlier jobs.
        for start in starts {
            let channel = start.plan.channel()?;
            let result = match start.plan {
                MessagePlan::Scheduled(spec) => {
                    scheduler
                        .start(spec, auth, now)
                        .map_err(|error| InteractiveError::Scheduler {
                            key: start.key,
                            error,
                        })
                }
                MessagePlan::OnChange { channel, baseline } => scheduler
                    .start_on_change(channel, baseline, auth, now)
                    .map_err(|error| InteractiveError::Scheduler {
                        key: start.key,
                        error,
                    }),
                MessagePlan::Waveform { program, run } => scheduler
                    .start_generator(program, run, auth, now)
                    .map_err(|error| InteractiveError::Waveform {
                        key: start.key,
                        error,
                    }),
            };
            let job = match result {
                Ok(job) => job,
                Err(error) => {
                    for (run, _) in admitted {
                        scheduler.withdraw_job(run.job);
                    }
                    return Err(error);
                }
            };
            let run = RunId {
                generation: self.generation,
                key: start.key,
                job,
            };
            let status = MessageStatus {
                run: Some(run),
                channel: Some(channel),
                group: start.group,
                source_address: start.source_address,
                state: MessageState::Running,
                ..MessageStatus::default()
            };
            admitted.push((run, status));
        }
        let mut runs = Vec::with_capacity(admitted.len());
        for (run, status) in admitted {
            if let Some(previous) = self.messages.get(&run.key).and_then(|status| status.run) {
                self.by_job.remove(&previous.job);
            }
            self.messages.insert(run.key, status);
            self.by_job.insert(run.job, run.key);
            runs.push(run);
        }
        Ok(InteractiveOutcome::Started(runs))
    }

    fn stop_matching(
        &mut self,
        scheduler: &mut TxScheduler,
        mut matches: impl FnMut(MessageKey, &MessageStatus) -> bool,
    ) -> usize {
        let mut count = 0;
        for (&key, status) in &mut self.messages {
            if !matches(key, status) {
                continue;
            }
            if status
                .run
                .is_some_and(|run| scheduler.withdraw_job(run.job))
            {
                status.state = MessageState::Stopped;
                count += 1;
            }
        }
        count
    }

    /// Called before central Stop all/disarm/disposal, while jobs still exist.
    /// Does not touch unrelated producers or revoke measurement readiness.
    pub fn mark_central_stop(&mut self, scheduler: &TxScheduler) {
        for status in self.messages.values_mut() {
            if status
                .run
                .is_some_and(|run| scheduler.has_job_work(run.job))
            {
                status.state = MessageState::Stopped;
            }
        }
    }

    /// Permanently retires the registry at measurement/project shutdown.
    pub fn close(&mut self, scheduler: &mut TxScheduler) {
        self.stop_matching(scheduler, |_, _| true);
        self.closed = true;
    }

    /// Observes the same bounded scheduler events already used by the Send
    /// panel. No separate adapter or hot-path event queue is introduced.
    pub fn observe(&mut self, event: &TxEvent, late_tolerance: Duration) {
        let job = match &event.kind {
            TxEventKind::Requested { job, .. }
            | TxEventKind::Confirmed { job, .. }
            | TxEventKind::Failed { job, .. }
            | TxEventKind::Cancelled { job, .. }
            | TxEventKind::SlotsSkipped { job, .. }
            | TxEventKind::JobCompleted { job }
            | TxEventKind::JobStopped { job, .. } => *job,
            _ => return,
        };
        let Some(key) = self.by_job.get(&job) else {
            return;
        };
        let Some(status) = self.messages.get_mut(key) else {
            return;
        };
        let counters = &mut status.counters;
        match &event.kind {
            TxEventKind::Requested { late, .. } => {
                counters.requested += 1;
                if let Some(previous) = counters.last_lateness {
                    counters.max_request_jitter =
                        counters.max_request_jitter.max(previous.abs_diff(*late));
                }
                counters.last_lateness = Some(*late);
                counters.max_lateness = counters.max_lateness.max(*late);
                counters.deadline_misses += u64::from(*late > late_tolerance);
            }
            TxEventKind::Confirmed { .. } => {
                if let TxTimestampKind::Confirmation(origin) = event.timestamp {
                    counters.last_confirmation = Some((event.at, origin));
                    match origin {
                        TimestampOrigin::Hardware => counters.hardware_confirmed += 1,
                        TimestampOrigin::Host => counters.host_accepted += 1,
                        TimestampOrigin::Synthetic => counters.synthetic_confirmed += 1,
                        TimestampOrigin::Imported => counters.other_confirmed += 1,
                    }
                }
            }
            TxEventKind::Failed { error, .. } => {
                counters.failed += 1;
                counters.last_failure = Some(*error);
            }
            TxEventKind::Cancelled { .. } => counters.cancelled += 1,
            TxEventKind::SlotsSkipped { count, .. } => counters.missed_slots += count,
            TxEventKind::JobCompleted { .. } if status.state != MessageState::Stopped => {
                status.state = MessageState::AwaitingReports;
            }
            TxEventKind::JobStopped { .. } => status.state = MessageState::Stopped,
            _ => {}
        }
    }

    /// Reconciles authoritative pending work even when event notifications
    /// overflow. A lost terminal event is not fabricated as success.
    pub fn reconcile(&mut self, scheduler: &TxScheduler) {
        let dropped = scheduler.stats().events_dropped;
        let loss = dropped != self.events_dropped;
        self.events_dropped = dropped;
        let messages = &mut self.messages;
        self.by_job.retain(|job, key| {
            let Some(status) = messages.get_mut(key) else {
                return false;
            };
            status.counters.evidence_incomplete |= loss;
            if scheduler.has_job_work(*job) {
                return true;
            }
            status.state = match status.state {
                MessageState::AwaitingReports => MessageState::Completed,
                MessageState::Running => MessageState::EndedUnknown,
                state => state,
            };
            false
        });
    }

    /// Builds a bounded snapshot; idle on-change jobs have no deadline.
    #[must_use]
    pub fn snapshot(&self, scheduler: &TxScheduler) -> InteractiveSnapshot {
        let mut messages = self.messages.clone();
        for status in messages.values_mut() {
            status.next_due = status.run.and_then(|run| scheduler.job_next_due(run.job));
        }
        InteractiveSnapshot {
            generation: self.generation,
            closed: self.closed,
            messages,
            last_result: self.last_result.clone(),
            refusals: self.refusals.clone(),
            events_dropped: self.events_dropped,
        }
    }
}
