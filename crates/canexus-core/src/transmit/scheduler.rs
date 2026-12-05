//! The sans-IO scheduler itself.

use std::{collections::BTreeMap, collections::VecDeque, time::Duration};

use super::{
    event::{StopReason, TxEvent, TxEventKind, TxFailure, TxTimestampKind},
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
    /// Next time the job needs attention.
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
}

struct JobEntry {
    runtime: Runtime,
    kind: TxJobKind,
    started_at: u64,
    frames: u64,
    physical: bool,
}

struct Pending {
    job: JobId,
    channel: ChannelId,
}

/// Deterministic transmission scheduler. See the module docs of
/// [`crate::transmit`] for the safety and timing contract.
pub struct TxScheduler {
    config: TxConfig,
    channels: Vec<(ChannelId, TargetKind)>,
    jobs: BTreeMap<JobId, JobEntry>,
    pending: BTreeMap<RequestId, Pending>,
    events: VecDeque<TxEvent>,
    stats: TxStats,
    next_job: u64,
    next_request: u64,
    next_seq: u64,
    now: u64,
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
            stats: TxStats::default(),
            next_job: 1,
            next_request: 1,
            next_seq: 0,
            now: 0,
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

    /// Starts a job. Nothing is transmitted before this explicit call and no
    /// job exists on load. Every transmit channel must be registered, covered
    /// by `auth`, and physical ones need `auth.allow_physical()`.
    pub fn start(
        &mut self,
        spec: TxJobSpec,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<JobId, TxError> {
        self.advance(now)?;
        let result = self.start_inner(spec, auth);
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

    fn start_inner(&mut self, spec: TxJobSpec, auth: &TxAuthorization) -> Result<JobId, TxError> {
        if self.disposed {
            return Err(TxError::Disposed);
        }
        let mut physical = false;
        for channel in spec.tx_channels() {
            let Some((_, kind)) = self.channels.iter().find(|(c, _)| *c == channel) else {
                return Err(TxError::Denied(TxDenial::UnknownChannel(channel)));
            };
            if !auth.covers(channel) {
                return Err(TxError::Denied(TxDenial::ChannelNotAuthorized(channel)));
            }
            if *kind == TargetKind::Physical {
                if !auth.allow_physical() {
                    return Err(TxError::Denied(TxDenial::PhysicalNotConfirmed(channel)));
                }
                physical = true;
            }
        }
        spec.validate(&self.config).map_err(TxError::InvalidJob)?;
        if self.jobs.len() >= self.config.max_jobs {
            return Err(TxError::TooManyJobs);
        }
        let (runtime, kind) = Runtime::new(spec, self.now)?;
        let id = JobId(self.next_job);
        self.next_job = self.next_job.checked_add(1).ok_or(TxError::IdExhausted)?;
        self.jobs.insert(
            id,
            JobEntry {
                runtime,
                kind,
                started_at: self.now,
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
        self.advance(now)?;
        let now_ns = self.now;
        let mut out = Vec::new();
        while out.len() < self.config.max_batch {
            let mut best: Option<(u64, JobId)> = None;
            for (id, entry) in &self.jobs {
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
            self.run_step(id, now_ns, &mut out)?;
        }
        Ok(out)
    }

    fn run_step(
        &mut self,
        id: JobId,
        now_ns: u64,
        out: &mut Vec<TxRequest>,
    ) -> Result<(), TxError> {
        let max_catch_up = self.config.max_catch_up;
        let outcome = match self.jobs.get_mut(&id) {
            Some(entry) => entry.runtime.step(now_ns, max_catch_up),
            None => return Ok(()),
        };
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
            self.pending.insert(request, Pending { job: id, channel });
            self.emit(
                TxTimestampKind::Request,
                now_ns,
                TxEventKind::Requested {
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
        Ok(())
    }

    /// Central stop: ends every job and returns how many were running.
    pub fn stop_all(&mut self) -> usize {
        self.stop_every(StopReason::StopAll)
    }

    /// Stops all jobs for a lifecycle reason and refuses further starts
    /// (REQ-TX-009). Idempotent. In-flight requests can still be reported.
    pub fn dispose(&mut self, reason: DisposeReason) -> usize {
        self.disposed = true;
        self.stop_every(StopReason::Dispose(reason))
    }

    fn stop_every(&mut self, reason: StopReason) -> usize {
        let ids: Vec<JobId> = self.jobs.keys().copied().collect();
        self.jobs.clear();
        for job in &ids {
            self.emit(
                TxTimestampKind::Report,
                self.now,
                TxEventKind::JobStopped { job: *job, reason },
            );
        }
        ids.len()
    }

    /// Reports adapter confirmation of a request. `at` is the adapter's
    /// timestamp and `origin` says whether it is hardware, host or synthetic.
    pub fn confirm(
        &mut self,
        request: RequestId,
        at: Duration,
        origin: TimestampOrigin,
    ) -> Result<(), TxError> {
        let pending = self
            .pending
            .remove(&request)
            .ok_or(TxError::UnknownRequest(request))?;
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
        let pending = self
            .pending
            .remove(&request)
            .ok_or(TxError::UnknownRequest(request))?;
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
                next_due: Duration::from_nanos(e.runtime.next_due()),
                frames_requested: e.frames,
            })
            .collect()
    }

    /// Earliest time any job needs attention, for host sleep planning.
    #[must_use]
    pub fn next_due(&self) -> Option<Duration> {
        self.jobs
            .values()
            .map(|e| e.runtime.next_due())
            .min()
            .map(Duration::from_nanos)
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
        if self.events.len() >= self.config.max_events {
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
