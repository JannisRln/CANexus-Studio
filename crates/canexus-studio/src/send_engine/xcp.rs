//! Single-use, exclusive Classic CAN link check. No address or memory operations.
use super::{canopen::Context, TxEngine};
use canexus_core::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed},
    transmit::{JobId, RequestId, TxAuthorization, TxRequest, TxScheduler},
    xcp::{
        can_transport::{CanEndpoint, Config, TxPadding},
        ConnectionInfo, Response, Session,
    },
    SourceId,
};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Probe {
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
    Disconnecting,
    Verified(ConnectionInfo),
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Status {
    pub probe: Option<Probe>,
    pub phase: Phase,
}

impl Status {
    pub(crate) fn busy(&self) -> bool {
        matches!(
            self.phase,
            Phase::Quiet | Phase::Connecting | Phase::Disconnecting
        )
    }
}

struct Pending {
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
        };
        self.xcp.pending = Some(Pending {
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
        let result = pending.tick(context, delivered, &mut self.scheduler, self.now);
        match result {
            Err(reason) => self.cancel_probe(reason),
            Ok(Some(phase)) => {
                if !matches!(phase, Phase::Connecting | Phase::Disconnecting) {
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
                if !p.echo
                    || p.reply.is_some()
                    || !matches!(p.endpoint.receive(event, p.session.state()), Ok(Some(_)))
                {
                    return Err("Missing TX echo or ambiguous slave response");
                }
                p.reply = Some(event.value);
            }
        }
        Ok(())
    }
}

impl Pending {
    fn tick(
        &mut self,
        context: Context,
        delivered: Option<u64>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Option<Phase>, &'static str> {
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
        if let Some(reply) = self.reply.take() {
            match (self.info, self.session.receive(reply.data())) {
                (None, Ok(Response::Connected(info))) => self.info = Some(info),
                (Some(info), Ok(Response::Disconnected)) => return Ok(Some(Phase::Verified(info))),
                _ => return Err("XCP rejected the check or returned an invalid reply"),
            }
        }
        let (command, phase) = if self.info.is_none() {
            (self.session.connect(), Phase::Connecting)
        } else {
            (self.session.disconnect(), Phase::Disconnecting)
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
