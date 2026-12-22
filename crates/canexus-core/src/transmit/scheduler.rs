//! The sans-IO scheduler itself.

use std::{collections::BTreeMap, collections::VecDeque, time::Duration};

use super::{
    event::{StopReason, TxEvent, TxEventKind, TxFailure, TxTimestampKind},
    generator::{
        CompiledGenerator, GeneratorError, GeneratorRun, Playback, SignalAction, SignalStatus,
    },
    job::{Runtime, TxJobKind, TxJobSpec},
    ns, DisposeReason, JobId, RequestId, TargetKind, TxAuthorization, TxConfig, TxDenial, TxError,
};
use crate::{can::CanFrame, event::ChannelId, time::TimestampOrigin};

/// One frame the adapter must transmit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TxRequest {
    /// Request id to quote in `confirm` / `fail`.
    pub request: RequestId,
    /// Owning job.
    pub job: JobId,
    /// Target channel.
    pub channel: ChannelId,
    /// Frame to send.
    pub frame: CanFrame,
    /// Time the slot was due.
    pub scheduled: Duration,
    /// Time `poll` produced the request (the "request timestamp").
    pub requested_at: Duration,
}

/// Refusal of a live literal-frame update.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FrameUpdateError {
    /// The job is no longer active.
    UnknownJob(JobId),
    /// The job is a one-shot, sequence, DBC or waveform job.
    NotEditable,
    /// ID, frame flags or DLC differ from the admitted frame.
    IncompatibleFrame,
    /// The supplied host time is invalid.
    Clock(TxError),
}

/// Visible description of a running job (REQ-TX-007).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveJob {
    /// Job id.
    pub id: JobId,
    /// Category.
    pub kind: TxJobKind,
    /// Channels it transmits on.
    pub channels: Vec<ChannelId>,
    /// Whether any channel is physical.
    pub physical: bool,
    /// Start time.
    pub started_at: Duration,
    /// Next time the job needs attention; idle or paused jobs use u64::MAX ns.
    pub next_due: Duration,
    /// Frames requested so far.
    pub frames_requested: u64,
}

/// Cumulative counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TxStats {
    /// Frames requested from adapters.
    pub requested: u64,
    /// Requests later than the configured tolerance.
    pub late: u64,
    /// Largest observed lateness in nanoseconds.
    pub max_late_ns: u64,
    /// Cyclic slots skipped instead of burst-sent.
    pub missed_slots: u64,
    /// Events dropped because the queue was full.
    pub events_dropped: u64,
    /// Polls that stopped early because the pending table was full.
    pub backpressure_polls: u64,
    /// Requests withdrawn because their job was stopped.
    pub cancelled: u64,
    /// Cancellation ids dropped because `drain_cancelled` was not called.
    pub cancellations_dropped: u64,
    /// Pending requests expired without adapter report.
    pub expired: u64,
    /// Sequences re-anchored after a long stall.
    pub sequence_resyncs: u64,
}

struct JobEntry {
    runtime: Runtime,
    kind: TxJobKind,
    started_at: u64,
    paused_at: Option<u64>,
    group_paused: bool,
    frames: u64,
    physical: bool,
}

impl JobEntry {
    fn idle(&self) -> bool {
        self.paused_at.is_some() || self.runtime.is_waiting_for_change()
    }
}

struct Pending {
    job: JobId,
    channel: ChannelId,
    frame: CanFrame,
    requested_at: u64,
}

/// Deterministic transmission scheduler. See the module docs of
/// [`crate::transmit`] for the safety and timing contract.
pub struct TxScheduler {
    config: TxConfig,
    channels: Vec<(ChannelId, TargetKind)>,
    jobs: BTreeMap<JobId, JobEntry>,
    pending: BTreeMap<RequestId, Pending>,
    events: VecDeque<TxEvent>,
    cancelled: VecDeque<RequestId>,
    stats: TxStats,
    next_job: u64,
    next_request: u64,
    next_seq: u64,
    now: u64,
    stop_generation: u64,
    disposed: bool,
}

impl TxScheduler {
    /// Creates a scheduler with no channels and no jobs.
    pub fn new(config: TxConfig) -> Result<Self, TxError> {
        if !config.is_valid() {
            return Err(TxError::InvalidConfig);
        }
        Ok(Self {
            config,
            channels: Vec::new(),
            jobs: BTreeMap::new(),
            pending: BTreeMap::new(),
            events: VecDeque::new(),
            cancelled: VecDeque::new(),
            stats: TxStats::default(),
            next_job: 1,
            next_request: 1,
            next_seq: 0,
            now: 0,
            stop_generation: 0,
            disposed: false,
        })
    }

    /// Declares whether a channel is virtual or physical. Unregistered
    /// channels are denied. A kind cannot be changed once registered.
    pub fn register_channel(
        &mut self,
        channel: ChannelId,
        kind: TargetKind,
    ) -> Result<(), TxError> {
        match self.channels.iter().find(|(c, _)| *c == channel) {
            Some((_, existing)) if *existing == kind => Ok(()),
            Some(_) => Err(TxError::ChannelKindConflict(channel)),
            None if self.channels.len() >= self.config.max_channels => {
                Err(TxError::TooManyChannels)
            }
            None => {
                self.channels.push((channel, kind));
                Ok(())
            }
        }
    }

    /// Rechecks the same channel authorization used for scheduler admission.
    pub(crate) fn authorize_channel(
        &self,
        channel: ChannelId,
        auth: &TxAuthorization,
    ) -> Result<TargetKind, TxError> {
        let Some((_, kind)) = self.channels.iter().find(|(c, _)| *c == channel) else {
            return Err(TxError::Denied(TxDenial::UnknownChannel(channel)));
        };
        if !auth.covers(channel) {
            return Err(TxError::Denied(TxDenial::ChannelNotAuthorized(channel)));
        }
        if *kind == TargetKind::Physical && !auth.allow_physical() {
            return Err(TxError::Denied(TxDenial::PhysicalNotConfirmed(channel)));
        }
        Ok(*kind)
    }

    /// Starts a job. Nothing is transmitted before this explicit call and no
    /// job exists on load. Every transmit channel must be registered, covered
    /// by `auth`, and physical ones need `auth.allow_physical()`.
    pub fn start(
        &mut self,
        spec: TxJobSpec,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<JobId, TxError> {
        self.start_with_pattern(spec, auth, now, None)
    }

    /// Starts an event-driven literal-frame job with an initial baseline.
    ///
    /// Starting never emits a frame. A changed encoded payload schedules one
    /// request; multiple updates before polling coalesce into the latest value.
    /// The job uses normal admission, limits and central cancellation.
    /// Listings classify it as cyclic; use `is_on_change` to distinguish it.
    pub fn start_on_change(
        &mut self,
        channel: ChannelId,
        frame: CanFrame,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<JobId, TxError> {
        let job = self.start(
            TxJobSpec::Cyclic {
                channel,
                frame,
                initial_delay: Duration::ZERO,
                period: Duration::from_nanos(1),
                repetitions: None,
            },
            auth,
            now,
        )?;
        if let Some(entry) = self.jobs.get_mut(&job) {
            entry.runtime.set_on_change();
        }
        Ok(job)
    }

    /// Starts a compiled signal pattern through ordinary cyclic TX admission.
    /// No encoding, allocation of samples or waveform evaluation occurs in poll.
    /// Authorization, pending requests, catch-up and central stop are shared.
    pub fn start_generator(
        &mut self,
        program: CompiledGenerator,
        run: GeneratorRun,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<JobId, GeneratorError> {
        let repetitions = program.validate_run(run, now)?;
        let spec = TxJobSpec::Cyclic {
            channel: program.channel,
            frame: program.frames[0],
            initial_delay: run.initial_delay,
            period: program.period,
            repetitions,
        };
        self.start_with_pattern(spec, auth, now, Some(Playback::new(program)))
            .map_err(GeneratorError::Scheduler)
    }

    fn start_with_pattern(
        &mut self,
        spec: TxJobSpec,
        auth: &TxAuthorization,
        now: Duration,
        pattern: Option<Playback>,
    ) -> Result<JobId, TxError> {
        self.advance(now)?;
        let result = self.start_inner(spec, auth, pattern);
        if let Err(error) = &result {
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::Rejected {
                    job: None,
                    error: error.clone(),
                },
            );
        }
        result
    }

    fn start_inner(
        &mut self,
        spec: TxJobSpec,
        auth: &TxAuthorization,
        pattern: Option<Playback>,
    ) -> Result<JobId, TxError> {
        if self.disposed {
            return Err(TxError::Disposed);
        }
        let mut physical = false;
        for channel in spec.tx_channels() {
            physical |= self.authorize_channel(channel, auth)? == TargetKind::Physical;
        }
        spec.validate(&self.config).map_err(TxError::InvalidJob)?;
        if self.jobs.len() >= self.config.max_jobs {
            return Err(TxError::TooManyJobs);
        }
        let (mut runtime, kind) = Runtime::new(spec, self.now)?;
        if let Some(frames) = pattern {
            runtime.set_pattern(frames);
        }
        let id = JobId(self.next_job);
        self.next_job = self.next_job.checked_add(1).ok_or(TxError::IdExhausted)?;
        self.jobs.insert(
            id,
            JobEntry {
                runtime,
                kind,
                started_at: self.now,
                paused_at: None,
                group_paused: false,
                frames: 0,
                physical,
            },
        );
        self.emit(
            TxTimestampKind::Report,
            self.now,
            TxEventKind::JobStarted { job: id },
        );
        Ok(id)
    }

    /// Returns due frame requests, at most `max_batch`, ordered by
    /// (due time, job id). Remaining due work stays queued for the next call.
    ///
    /// Stops early when `max_pending` requests await confirmation.
    pub fn poll(&mut self, now: Duration) -> Result<Vec<TxRequest>, TxError> {
        let mut out = Vec::new();
        self.poll_into(now, &mut out)?;
        Ok(out)
    }

    /// Polls into a caller-owned reusable batch, replacing its previous contents.
    /// After reserving `max_batch` entries the batch need not allocate again.
    pub fn poll_into(&mut self, now: Duration, out: &mut Vec<TxRequest>) -> Result<(), TxError> {
        out.clear();
        self.advance(now)?;
        let now_ns = self.now;
        while out.len() < self.config.max_batch {
            let mut best: Option<(u64, JobId)> = None;
            for (id, entry) in &self.jobs {
                if entry.idle() {
                    continue;
                }
                let due = entry.runtime.next_due();
                if due <= now_ns && best.is_none_or(|(d, _)| due < d) {
                    best = Some((due, *id));
                }
            }
            let Some((_, id)) = best else { break };
            if self.jobs[&id].runtime.emits() && self.pending.len() >= self.config.max_pending {
                self.stats.backpressure_polls += 1;
                break;
            }
            self.run_step(id, now_ns, out)?;
        }
        Ok(())
    }

    fn run_step(
        &mut self,
        id: JobId,
        now_ns: u64,
        out: &mut Vec<TxRequest>,
    ) -> Result<(), TxError> {
        let max_catch_up = self.config.max_catch_up;
        let max_lag = ns(self.config.max_sequence_lag);
        let outcome = match self.jobs.get_mut(&id) {
            Some(entry) => {
                let outcome = entry.runtime.step(now_ns, max_catch_up, max_lag);
                if !outcome.completed && entry.runtime.signals_idle() {
                    entry.paused_at = Some(now_ns);
                }
                outcome
            }
            None => return Ok(()),
        };
        if let Some(lag) = outcome.resync_lag {
            self.stats.sequence_resyncs += 1;
            self.emit(
                TxTimestampKind::Report,
                now_ns,
                TxEventKind::SequenceResync {
                    job: id,
                    lag: Duration::from_nanos(lag),
                },
            );
        }
        if outcome.skipped > 0 {
            self.stats.missed_slots += outcome.skipped;
            self.emit(
                TxTimestampKind::Report,
                now_ns,
                TxEventKind::SlotsSkipped {
                    job: id,
                    count: outcome.skipped,
                },
            );
        }
        if let Some((channel, frame, scheduled)) = outcome.frame {
            let request = RequestId(self.next_request);
            self.next_request = self
                .next_request
                .checked_add(1)
                .ok_or(TxError::IdExhausted)?;
            let late_ns = now_ns - scheduled.min(now_ns);
            self.stats.requested += 1;
            if Duration::from_nanos(late_ns) > self.config.late_tolerance {
                self.stats.late += 1;
            }
            self.stats.max_late_ns = self.stats.max_late_ns.max(late_ns);
            if let Some(entry) = self.jobs.get_mut(&id) {
                entry.frames += 1;
            }
            self.pending.insert(
                request,
                Pending {
                    job: id,
                    channel,
                    frame,
                    requested_at: now_ns,
                },
            );
            self.emit(
                TxTimestampKind::Request,
                now_ns,
                TxEventKind::Requested {
                    generator_slot: outcome.generator_slot,
                    request,
                    job: id,
                    channel,
                    scheduled: Duration::from_nanos(scheduled),
                    late: Duration::from_nanos(late_ns),
                },
            );
            out.push(TxRequest {
                request,
                job: id,
                channel,
                frame,
                scheduled: Duration::from_nanos(scheduled),
                requested_at: Duration::from_nanos(now_ns),
            });
        }
        if let Some((step, action)) = outcome.timeout {
            self.emit(
                TxTimestampKind::Report,
                now_ns,
                TxEventKind::JobTimeout {
                    job: id,
                    step,
                    action,
                },
            );
        }
        if outcome.failed {
            self.jobs.remove(&id);
            self.emit(
                TxTimestampKind::Report,
                now_ns,
                TxEventKind::JobStopped {
                    job: id,
                    reason: StopReason::SequenceTimeout,
                },
            );
        } else if outcome.completed {
            self.jobs.remove(&id);
            self.emit(
                TxTimestampKind::Report,
                now_ns,
                TxEventKind::JobCompleted { job: id },
            );
        }
        Ok(())
    }

    /// Feeds an observed frame to sequences waiting for it. Call `poll(now)`
    /// for the same instant first so steps due earlier have been processed.
    pub fn on_rx(
        &mut self,
        now: Duration,
        channel: ChannelId,
        frame: &CanFrame,
    ) -> Result<(), TxError> {
        self.advance(now)?;
        let now_ns = self.now;
        for entry in self.jobs.values_mut() {
            entry.runtime.on_rx(now_ns, channel, frame);
        }
        Ok(())
    }

    /// Updates a signal of a signal-driven job; the next slot uses the newly
    /// encoded frame. On failure the previous frame is kept.
    pub fn update_signal(&mut self, job: JobId, name: &str, value: f64) -> Result<(), TxError> {
        let result = match self.jobs.get_mut(&job) {
            None => Err(TxError::UnknownJob(job)),
            Some(entry) => entry
                .runtime
                .update_signal(name, value)
                .unwrap_or(Err(TxError::NotSignalDriven(job))),
        };
        if let Err(error) = &result {
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::Rejected {
                    job: Some(job),
                    error: error.clone(),
                },
            );
        }
        result
    }

    /// Atomically replaces the active signal set of a DBC cyclic job.
    /// The next slot uses the new encoding; failure preserves all old values.
    /// Does not restart the job, reset its slot counter or rewrite issued requests.
    pub fn replace_signals(
        &mut self,
        job: JobId,
        values: Vec<(String, f64)>,
    ) -> Result<(), TxError> {
        let result = match self.jobs.get_mut(&job) {
            None => Err(TxError::UnknownJob(job)),
            Some(entry) => entry
                .runtime
                .replace_signals(values)
                .unwrap_or(Err(TxError::NotSignalDriven(job))),
        };
        if let Err(error) = &result {
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::Rejected {
                    job: Some(job),
                    error: error.clone(),
                },
            );
        }
        result
    }

    /// Updates the encoded payload of a literal cyclic or change-driven job.
    /// The channel, ID, flags and DLC are immutable. Already-issued requests
    /// retain their original contents. Returns false for an identical frame.
    pub fn update_frame(
        &mut self,
        job: JobId,
        frame: CanFrame,
        now: Duration,
    ) -> Result<bool, FrameUpdateError> {
        self.advance(now).map_err(FrameUpdateError::Clock)?;
        self.jobs
            .get_mut(&job)
            .ok_or(FrameUpdateError::UnknownJob(job))?
            .runtime
            .update_frame(frame, self.now)
    }

    /// Stops one job.
    pub fn stop(&mut self, job: JobId) -> Result<(), TxError> {
        if self.jobs.remove(&job).is_none() {
            return Err(TxError::UnknownJob(job));
        }
        self.emit(
            TxTimestampKind::Report,
            self.now,
            TxEventKind::JobStopped {
                job,
                reason: StopReason::User,
            },
        );
        self.cancel_pending_for(job);
        Ok(())
    }

    fn cancel_pending_for(&mut self, job: JobId) {
        let ids: Vec<RequestId> = self
            .pending
            .iter()
            .filter(|(_, p)| p.job == job)
            .map(|(id, _)| *id)
            .collect();
        self.cancel(&ids);
    }

    /// Central stop: ends every job and returns how many were running.
    pub fn stop_all(&mut self) -> usize {
        self.stop_every(StopReason::StopAll)
    }

    /// Changes on every central stop/dispose, even with no active jobs.
    /// Protocol owners can detect cancellation after adapter confirmation.
    #[must_use]
    pub const fn stop_generation(&self) -> u64 {
        self.stop_generation
    }

    /// Whether this scheduler permanently refuses new work.
    #[must_use]
    pub const fn is_disposed(&self) -> bool {
        self.disposed
    }

    /// Whether a job still has scheduled or unconfirmed work. A one-shot
    /// job can have completed scheduling while its adapter request is pending.
    #[must_use]
    pub fn has_job_work(&self, job: JobId) -> bool {
        self.jobs.contains_key(&job) || self.pending.values().any(|p| p.job == job)
    }

    /// Withdraw this job's remaining work, including pending requests of an
    /// already completed one-shot job. Does not stop any unrelated job.
    /// The adapter must discard withdrawn requests not yet executed.
    pub fn withdraw_job(&mut self, job: JobId) -> bool {
        let active = self.jobs.remove(&job).is_some();
        if active {
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::JobStopped {
                    job,
                    reason: StopReason::User,
                },
            );
        }
        let ids: Vec<RequestId> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.job == job)
            .map(|(id, _)| *id)
            .collect();
        let withdrawn = active || !ids.is_empty();
        self.cancel(&ids);
        withdrawn
    }

    /// Recheck live channel authorization and pending request identity
    /// immediately before adapter dispatch. Admission is not durable consent.
    /// The caller must pass the original scheduler-produced request.
    pub fn validate_dispatch(
        &self,
        request: &TxRequest,
        auth: &TxAuthorization,
    ) -> Result<(), TxError> {
        if self.disposed {
            return Err(TxError::Disposed);
        }
        if !self.pending.get(&request.request).is_some_and(|p| {
            p.job == request.job && p.channel == request.channel && p.frame == request.frame
        }) {
            return Err(TxError::UnknownRequest(request.request));
        }
        let Some((_, kind)) = self.channels.iter().find(|(c, _)| *c == request.channel) else {
            return Err(TxError::Denied(TxDenial::UnknownChannel(request.channel)));
        };
        if !auth.covers(request.channel) {
            return Err(TxError::Denied(TxDenial::ChannelNotAuthorized(
                request.channel,
            )));
        }
        if *kind == TargetKind::Physical && !auth.allow_physical() {
            return Err(TxError::Denied(TxDenial::PhysicalNotConfirmed(
                request.channel,
            )));
        }
        Ok(())
    }

    /// Stops all jobs for a lifecycle reason and refuses further starts
    /// (REQ-TX-009). Idempotent. Unreported requests are cancelled.
    pub fn dispose(&mut self, reason: DisposeReason) -> usize {
        if !self.disposed {
            self.disposed = true;
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::Disposed { reason },
            );
        }
        self.stop_every(StopReason::Dispose(reason))
    }

    fn stop_every(&mut self, reason: StopReason) -> usize {
        if let Some(next) = self.stop_generation.checked_add(1) {
            self.stop_generation = next;
        } else {
            self.disposed = true;
        }
        let ids: Vec<JobId> = self.jobs.keys().copied().collect();
        self.jobs.clear();
        for job in &ids {
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::JobStopped { job: *job, reason },
            );
        }
        let all: Vec<RequestId> = self.pending.keys().copied().collect();
        self.cancel(&all);
        ids.len()
    }

    /// Withdraws pending requests. Adapters must discard cancelled requests
    /// they have not executed yet (see `drain_cancelled`).
    fn cancel(&mut self, ids: &[RequestId]) {
        for id in ids {
            let Some(p) = self.pending.remove(id) else {
                continue;
            };
            self.stats.cancelled += 1;
            if self.cancelled.len() >= self.config.max_pending {
                self.cancelled.pop_front();
                self.stats.cancellations_dropped += 1;
            }
            self.cancelled.push_back(*id);
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::Cancelled {
                    request: *id,
                    job: p.job,
                    channel: p.channel,
                },
            );
        }
    }

    /// Removes and returns ids of requests cancelled by stop, stop-all or
    /// dispose since the last call. The adapter must drop any of them it has
    /// not transmitted yet; a later `confirm`/`fail` of such an id is rejected.
    pub fn drain_cancelled(&mut self) -> Vec<RequestId> {
        self.cancelled.drain(..).collect()
    }

    /// Expires requests the adapter never reported within `max_pending_age`,
    /// emitting a `Failed` event with `AdapterTimeout` for each, so polling
    /// cannot stall forever. Returns the number expired.
    pub fn expire_pending(&mut self, now: Duration) -> Result<usize, TxError> {
        self.advance(now)?;
        let age = ns(self.config.max_pending_age);
        let expired: Vec<RequestId> = self
            .pending
            .iter()
            .take_while(|(_, p)| self.now - p.requested_at > age)
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            if let Some(p) = self.pending.remove(id) {
                self.stats.expired += 1;
                // An adapter that still holds an expired request must not send
                // it later: publish the id like any other withdrawn request.
                if self.cancelled.len() >= self.config.max_pending {
                    self.cancelled.pop_front();
                    self.stats.cancellations_dropped += 1;
                }
                self.cancelled.push_back(*id);
                self.emit(
                    TxTimestampKind::Report,
                    self.now,
                    TxEventKind::Failed {
                        request: *id,
                        job: p.job,
                        channel: p.channel,
                        error: TxFailure::AdapterTimeout,
                    },
                );
            }
        }
        Ok(expired.len())
    }

    /// Reports adapter confirmation of a request. `at` is the adapter's
    /// timestamp and `origin` says whether it is hardware, host or synthetic.
    pub fn confirm(
        &mut self,
        request: RequestId,
        at: Duration,
        origin: TimestampOrigin,
    ) -> Result<(), TxError> {
        let pending = self.take_pending(request)?;
        self.emit(
            TxTimestampKind::Confirmation(origin),
            ns(at),
            TxEventKind::Confirmed {
                request,
                job: pending.job,
                channel: pending.channel,
            },
        );
        Ok(())
    }

    /// Reports an adapter failure for a request.
    pub fn fail(&mut self, request: RequestId, error: TxFailure) -> Result<(), TxError> {
        let pending = self.take_pending(request)?;
        self.emit(
            TxTimestampKind::Report,
            self.now,
            TxEventKind::Failed {
                request,
                job: pending.job,
                channel: pending.channel,
                error,
            },
        );
        Ok(())
    }

    fn take_pending(&mut self, request: RequestId) -> Result<Pending, TxError> {
        self.pending.remove(&request).ok_or_else(|| {
            let error = TxError::UnknownRequest(request);
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::Rejected {
                    job: None,
                    error: error.clone(),
                },
            );
            error
        })
    }

    /// Lists running jobs in id order.
    #[must_use]
    pub fn active_jobs(&self) -> Vec<ActiveJob> {
        self.jobs
            .iter()
            .map(|(id, e)| ActiveJob {
                id: *id,
                kind: e.kind,
                channels: e.runtime.channels(),
                physical: e.physical,
                started_at: Duration::from_nanos(e.started_at),
                next_due: Duration::from_nanos(if e.idle() {
                    u64::MAX
                } else {
                    e.runtime.next_due()
                }),
                frames_requested: e.frames,
            })
            .collect()
    }

    /// Next deadline of one active job; idle and paused jobs have no deadline.
    #[must_use]
    pub fn job_next_due(&self, job: JobId) -> Option<Duration> {
        self.jobs
            .get(&job)
            .filter(|entry| !entry.idle())
            .map(|entry| Duration::from_nanos(entry.runtime.next_due()))
    }

    /// Earliest time any job needs attention, for host sleep planning.
    #[must_use]
    pub fn next_due(&self) -> Option<Duration> {
        self.jobs
            .values()
            .filter(|e| !e.idle())
            .map(|e| e.runtime.next_due())
            .min()
            .map(Duration::from_nanos)
    }

    /// Whether the active job emits only after a changed encoded payload.
    #[must_use]
    pub fn is_on_change(&self, job: JobId) -> bool {
        self.jobs
            .get(&job)
            .is_some_and(|entry| entry.runtime.is_on_change())
    }

    /// Freeze a generator at its next unissued slot. Already requested slots
    /// are consumed. As for stop, the host must discard withdrawn requests.
    /// Repeated pauses leave the original pause time intact.
    pub fn pause_generator(&mut self, job: JobId, now: Duration) -> Result<(), TxError> {
        self.advance(now)?;
        let entry = self.jobs.get_mut(&job).ok_or(TxError::UnknownJob(job))?;
        if !entry.runtime.is_generator() {
            return Err(TxError::NotGenerator(job));
        }
        entry.group_paused = true;
        entry.paused_at.get_or_insert(self.now);
        self.cancel_pending_for(job);
        Ok(())
    }

    /// Resume on the original timeline shifted by the paused interval.
    /// Recheck live authority before restoring any deadline. A failed
    /// authorization or timing check leaves the generator paused.
    pub fn resume_generator(
        &mut self,
        job: JobId,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<(), TxError> {
        self.advance(now)?;
        let entry = self.jobs.get(&job).ok_or(TxError::UnknownJob(job))?;
        if !entry.runtime.is_generator() {
            return Err(TxError::NotGenerator(job));
        }
        for channel in entry.runtime.channels() {
            self.authorize_channel(channel, auth)?;
        }
        let entry = self.jobs.get_mut(&job).ok_or(TxError::UnknownJob(job))?;
        if let Some(paused_at) = entry.paused_at.filter(|_| !entry.runtime.signals_idle()) {
            entry
                .runtime
                .shift_generator(self.now - paused_at)
                .ok_or(TxError::GeneratorTimeOverflow(job))?;
            entry.paused_at = None;
        }
        entry.group_paused = false;
        Ok(())
    }

    /// Snapshot of independently controlled signals in compilation order.
    #[must_use]
    pub fn generator_signals(&self, job: JobId) -> Vec<SignalStatus> {
        self.jobs
            .get(&job)
            .map_or_else(Vec::new, |entry| entry.runtime.generator_signals())
    }

    /// Change one column without creating another frame job. Paused signals
    /// retain their last sample. When all columns are idle, suspend the bus
    /// deadline until a column resumes. Group pause takes precedence.
    pub fn control_signal(
        &mut self,
        job: JobId,
        index: usize,
        action: SignalAction,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<(), TxError> {
        self.advance(now)?;
        let entry = self.jobs.get(&job).ok_or(TxError::UnknownJob(job))?;
        let enable = matches!(action, SignalAction::Start | SignalAction::Resume);
        if enable {
            if entry.group_paused {
                return Err(TxError::InvalidGeneratorSignal(job, index));
            }
            for channel in entry.runtime.channels() {
                self.authorize_channel(channel, auth)?;
            }
        }
        let entry = self.jobs.get_mut(&job).ok_or(TxError::UnknownJob(job))?;
        let shift = if enable {
            entry.paused_at.map_or(0, |t| self.now - t)
        } else {
            0
        };
        if entry.runtime.control_signal(job, index, action, shift)? {
            return self.stop(job);
        }
        if entry.runtime.signals_idle() {
            entry.paused_at.get_or_insert(self.now);
        } else if !entry.group_paused {
            entry.paused_at = None;
        }
        if !enable {
            self.cancel_pending_for(job);
        }
        Ok(())
    }

    /// Whether a generator is active with its timeline frozen.
    #[must_use]
    pub fn is_generator_paused(&self, job: JobId) -> bool {
        self.jobs.get(&job).is_some_and(|e| e.group_paused)
    }

    /// Whether an active cyclic job owns a compiled generator pattern.
    #[must_use]
    pub fn is_generator(&self, job: JobId) -> bool {
        self.jobs
            .get(&job)
            .is_some_and(|entry| entry.runtime.is_generator())
    }

    /// Whether the job is a currently active signal-driven job.
    #[must_use]
    pub fn is_signal_driven(&self, job: JobId) -> bool {
        self.jobs
            .get(&job)
            .is_some_and(|e| e.runtime.is_signal_driven())
    }

    /// Requests awaiting confirmation or failure.
    #[must_use]
    pub fn pending_requests(&self) -> usize {
        self.pending.len()
    }

    /// Whether an adapter request is still valid. Unlike the bounded
    /// cancellation notification queue, this is authoritative after expiry,
    /// targeted withdrawal, central stop or disposal.
    #[must_use]
    pub fn is_request_pending(&self, request: RequestId) -> bool {
        self.pending.contains_key(&request)
    }

    /// Removes and returns up to `max` queued events, oldest first.
    pub fn drain_events(&mut self, max: usize) -> Vec<TxEvent> {
        let n = max.min(self.events.len());
        self.events.drain(..n).collect()
    }

    /// Cumulative counters, including dropped events.
    #[must_use]
    pub const fn stats(&self) -> TxStats {
        self.stats
    }

    fn advance(&mut self, now: Duration) -> Result<(), TxError> {
        let now = ns(now);
        if now < self.now {
            return Err(TxError::ClockMovedBackwards);
        }
        self.now = now;
        Ok(())
    }

    fn emit(&mut self, timestamp: TxTimestampKind, at_ns: u64, kind: TxEventKind) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let limit = if kind.is_safety() {
            self.config.max_events
        } else {
            self.config.max_events - self.config.safety_reserve
        };
        if self.events.len() >= limit {
            self.stats.events_dropped += 1;
            return;
        }
        self.events.push_back(TxEvent {
            seq,
            at: Duration::from_nanos(at_ns),
            timestamp,
            kind,
        });
    }
}
