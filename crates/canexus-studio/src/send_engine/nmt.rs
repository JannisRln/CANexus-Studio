//! Dedicated, one-shot NMT jobs on the shared transmit scheduler.
//!
//! Driver acceptance is not evidence that any ECU changed state.

use canexus_core::{
    event::ChannelId,
    time::TimestampOrigin,
    transmit::{JobId, TxAuthorization, TxEvent, TxEventKind, TxJobSpec, TxScheduler, TxTimestampKind},
    SourceId,
};
use canexus_plugin_canopen::canopen::{nmt, NmtCommand, NmtTarget};
use std::time::Duration;

/// Explicit user intent, scoped to a logical channel in the current capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Request {
    pub serial: u64,
    pub channel: ChannelId,
    pub target: NmtTarget,
    pub command: NmtCommand,
    pub broadcast_confirmed: bool,
    pub heartbeat_timeout: Duration,
}

impl Request {
    pub(crate) fn valid(self) -> bool {
        (self.target != NmtTarget::All || self.broadcast_confirmed)
            && (Duration::from_millis(100)..=Duration::from_secs(10))
                .contains(&self.heartbeat_timeout)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Phase {
    #[default]
    Idle,
    Pending,
    DriverAccepted,
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Status {
    pub request: Option<Request>,
    pub phase: Phase,
}

impl Status {
    pub(crate) fn busy(&self) -> bool {
        self.phase == Phase::Pending
    }
}

#[derive(Default)]
pub(super) struct Controller {
    job: Option<JobId>,
    status: Status,
}

impl Controller {
    pub(super) fn status(&self) -> &Status {
        &self.status
    }

    pub(super) fn begin(
        &mut self,
        request: Request,
        source: SourceId,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<(), String> {
        if self.status.busy() {
            return Err("An NMT command is already pending".into());
        }
        self.status.request = Some(request);
        if !request.valid() {
            self.reject("Invalid NMT target confirmation or heartbeat timeout");
            return Err("Invalid NMT target confirmation or heartbeat timeout".into());
        }
        let proposal = nmt::plan(
            source,
            request.channel,
            request.target,
            request.command,
            nmt::Authorization {
                source,
                channel: request.channel,
                target: request.target,
                allowed: true,
            },
        )
        .map_err(|error| format!("NMT planning: {error:?}"))?;
        let authorization = TxAuthorization::new([request.channel]).with_allow_physical(true);
        match scheduler.start(
            TxJobSpec::OneShot {
                channel: request.channel,
                frame: proposal.frame,
            },
            &authorization,
            now,
        ) {
            Ok(job) => {
                self.job = Some(job);
                self.status.phase = Phase::Pending;
                Ok(())
            }
            Err(error) => {
                let reason = format!("NMT scheduler refused: {error:?}");
                self.reject(&reason);
                Err(reason)
            }
        }
    }

    pub(super) fn reject(&mut self, reason: &str) {
        self.job = None;
        self.status.phase = Phase::Failed(reason.into());
    }

    pub(super) fn refuse(&mut self, request: Request, reason: &str) {
        if !self.status.busy() {
            self.status.request = Some(request);
            self.reject(reason);
        }
    }

    pub(super) fn cancel(&mut self, scheduler: &mut TxScheduler, reason: &str) {
        if let Some(job) = self.job.take() {
            scheduler.withdraw_job(job);
            self.status.phase = Phase::Failed(reason.into());
        }
    }

    pub(super) fn event(&mut self, event: &TxEvent) {
        let Some(expected) = self.job else {
            return;
        };
        match &event.kind {
            TxEventKind::Confirmed { job, .. } if *job == expected => {
                self.job = None;
                self.status.phase = match event.timestamp {
                    TxTimestampKind::Confirmation(TimestampOrigin::Host) => {
                        Phase::DriverAccepted
                    }
                    _ => Phase::Failed("Missing physical driver acceptance".into()),
                };
            }
            TxEventKind::Failed { job, error, .. } if *job == expected => {
                self.reject(&format!("NMT transmission failed: {error:?}"));
            }
            TxEventKind::Cancelled { job, .. } if *job == expected => {
                self.reject("NMT cancelled before confirmation");
            }
            _ => {}
        }
    }

    pub(super) fn reconcile(&mut self, scheduler: &TxScheduler) {
        if self.job.is_some_and(|job| !scheduler.has_job_work(job)) {
            self.reject("NMT finished without retained driver confirmation");
        }
    }
}

/// Conservative live controller readiness; unknown or faulted buses refuse NMT.
pub(crate) fn healthy(health: &canexus_hardware::worker::Health) -> bool {
    health.phase == canexus_hardware::worker::Phase::Running
        && health.fault.is_none()
        && health.close_fault.is_none()
        && health.caps.is_some_and(|caps| caps.transmit && !caps.shared_without_init)
        && health.tx_armed
        && health.bus.state == canexus_hardware::BusState::ErrorActive
        && health.bus.chip_state_reports > 0
        && health.bus.error_frames == 0
        && health.driver_overflow_reports == 0
        && health.rejected_frames == 0
        && health.tx_reports_dropped == 0
}
