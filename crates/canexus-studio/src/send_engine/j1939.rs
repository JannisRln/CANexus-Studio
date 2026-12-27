//! J1939 requests of the widgets on the shared transmit scheduler.
//!
//! One request runs at a time in a measurement. [`Exchange`] owns the
//! protocol; this file turns its proposals into one-shot jobs. The worker
//! holds a service operation while a request runs (see
//! [`crate::tx_service`]).

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed},
    protocol_plugin::j1939::{
        exchange::{BeginError, Clear, Exchange, Report},
        request,
    },
    transmit::{JobId, TxAuthorization, TxEvent, TxEventKind, TxJobSpec, TxScheduler},
};
use std::{collections::VecDeque, sync::Arc, time::Duration};

/// Worker pass granularity while a request runs.
const PASS: Duration = Duration::from_millis(2);
/// Finished requests kept until their widgets have read them.
const RESULT_LIMIT: usize = 32;

/// One explicit user request.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Request {
    /// Identity chosen by the widget to find its result.
    pub ticket: u64,
    pub channel: ChannelId,
    pub request: request::Request,
    /// Set if the user confirmed clearing these faults.
    pub clear: Option<Clear>,
}

/// How a request ended.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Outcome {
    /// Nothing was sent.
    Refused(String),
    Done(Arc<Report>),
}

/// Snapshot for the widgets.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Status {
    pub running: Option<u64>,
    /// Latest results by ticket, oldest first.
    pub results: VecDeque<(u64, Outcome)>,
}

impl Status {
    pub(crate) fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub(crate) fn result(&self, ticket: u64) -> Option<&Outcome> {
        self.results
            .iter()
            .find(|(known, _)| *known == ticket)
            .map(|(_, outcome)| outcome)
    }
}

struct Active {
    ticket: u64,
    exchange: Exchange,
    /// The unconfirmed frame.
    job: Option<JobId>,
}

#[derive(Default)]
pub(super) struct Controller {
    active: Option<Active>,
    status: Status,
    dirty: bool,
}

fn start(
    scheduler: &mut TxScheduler,
    channel: ChannelId,
    frame: CanFrame,
    physical: bool,
    now: Duration,
) -> Result<JobId, String> {
    let auth = TxAuthorization::new([channel]).with_allow_physical(physical);
    scheduler
        .start(TxJobSpec::OneShot { channel, frame }, &auth, now)
        .map_err(|error| format!("{error:?}"))
}

impl Controller {
    pub(super) fn status(&self) -> &Status {
        &self.status
    }

    pub(super) fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    fn record(&mut self, ticket: u64, outcome: Outcome) {
        if self.status.results.len() >= RESULT_LIMIT {
            self.status.results.pop_front();
        }
        self.status.results.push_back((ticket, outcome));
        self.dirty = true;
    }

    pub(super) fn refuse(&mut self, ticket: u64, reason: &str) {
        self.record(ticket, Outcome::Refused(reason.into()));
    }

    pub(super) fn begin(&mut self, request: Request) {
        if self.active.is_some() {
            return self.refuse(request.ticket, "Another J1939 request is still running");
        }
        let exchange = match request.clear {
            Some(clear) => Exchange::begin_clear(request.channel, request.request, clear),
            None => Exchange::begin(request.channel, request.request),
        };
        match exchange {
            Ok(exchange) => {
                self.status.running = Some(request.ticket);
                self.active = Some(Active {
                    ticket: request.ticket,
                    exchange,
                    job: None,
                });
                self.dirty = true;
            }
            Err(error) => {
                let reason = match error {
                    BeginError::NotReadOnly(_) => "Only information can be requested here",
                    BeginError::InvalidFault => "This is not a fault that can be cleared",
                    BeginError::NoAddress | BeginError::Request(_) => {
                        "Own address and ECU address do not fit"
                    }
                };
                self.refuse(request.ticket, reason);
            }
        }
    }

    pub(super) fn cancel(&mut self, scheduler: &mut TxScheduler, reason: &str) {
        if let Some(active) = &mut self.active {
            active.exchange.cancel(reason);
            if let Some(job) = active.job.take() {
                scheduler.withdraw_job(job);
            }
            self.settle();
        }
    }

    pub(super) fn tick(&mut self, scheduler: &mut TxScheduler, physical: bool, now: Duration) {
        let Some(active) = self.active.as_mut().filter(|active| active.job.is_none()) else {
            return;
        };
        if let Some(frame) = active.exchange.poll(now) {
            match start(scheduler, active.exchange.channel(), frame, physical, now) {
                Ok(job) => active.job = Some(job),
                Err(reason) => active.exchange.send_failed(&reason),
            }
        }
        self.settle();
    }

    pub(super) fn observe(&mut self, frames: &[Observed<CanFrame>], now: Duration) {
        if let Some(active) = &mut self.active {
            for frame in frames {
                active.exchange.observe(frame, now);
            }
            self.settle();
        }
    }

    /// Publishes the result once the last frame has left.
    fn settle(&mut self) {
        let Some(active) = self.active.as_ref().filter(|active| active.job.is_none()) else {
            return;
        };
        if let Some(report) = active.exchange.report() {
            let ticket = active.ticket;
            self.active = None;
            self.status.running = None;
            self.record(ticket, Outcome::Done(Arc::new(report)));
        }
    }

    pub(super) fn event(&mut self, event: &TxEvent) {
        let (job, error) = match &event.kind {
            TxEventKind::Confirmed { job, .. } => (*job, None),
            TxEventKind::Failed { job, error, .. } => (*job, Some(format!("{error:?}"))),
            TxEventKind::Cancelled { job, .. } => (*job, Some("cancelled".into())),
            _ => return,
        };
        self.sent(job, error.as_deref());
    }

    fn sent(&mut self, job: JobId, error: Option<&str>) {
        if let Some(active) = self.active.as_mut().filter(|a| a.job == Some(job)) {
            active.job = None;
            if let Some(reason) = error {
                active.exchange.send_failed(reason);
            }
            self.settle();
        }
    }

    /// The event log of the scheduler is bounded; its pending set is not.
    pub(super) fn reconcile(&mut self, scheduler: &TxScheduler) {
        let job = self.active.as_ref().and_then(|active| active.job);
        if let Some(job) = job.filter(|job| !scheduler.has_job_work(*job)) {
            self.sent(job, Some("no report from the adapter"));
        }
    }

    pub(super) fn next_wake(&self, now: Duration) -> Option<Duration> {
        self.active.is_some().then_some(now + PASS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send_engine::{tests::generation, TxCommand, TxEngine};
    use canexus_core::{
        event::{EventDirection, RawEventId},
        protocol_plugin::j1939::{
            exchange::{Failure, Reply},
            sim::SimulatedEcu,
            Name, Pgn,
        },
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    const CHANNEL: ChannelId = ChannelId::new(0);

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn request(ticket: u64, pgn: u32) -> Request {
        Request {
            ticket,
            channel: CHANNEL,
            request: request::Request {
                pgn: Pgn::new(pgn).unwrap(),
                source: 0xf9,
                destination: 0,
                priority: 6,
            },
            clear: None,
        }
    }

    /// The engine and the demo ECU on one bus.
    struct Bench {
        engine: TxEngine,
        ecu: SimulatedEcu,
        sequence: u64,
        sent: usize,
        now: u64,
    }

    impl Bench {
        fn new(armed: bool) -> Self {
            let mut engine = TxEngine::new();
            engine.bind_interactive(generation());
            if armed {
                engine.apply(TxCommand::Arm(true), Duration::ZERO);
            }
            Self {
                engine,
                ecu: SimulatedEcu::new(0, Name(5)),
                sequence: 0,
                sent: 0,
                now: 0,
            }
        }

        fn event(&mut self, direction: EventDirection, value: CanFrame) -> Observed<CanFrame> {
            self.sequence += 1;
            Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    sequence: self.sequence,
                },
                channel: CHANNEL,
                timestamp: EventTimestamp::new(
                    self.now,
                    ClockDomainId::new(1),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Hardware,
                    TimestampQuality::Uncorrelated,
                ),
                direction,
                value,
            }
        }

        fn run(&mut self, milliseconds: u64) {
            for _ in 0..milliseconds {
                self.now += 1;
                let now = ms(self.now);
                let mut captured = Vec::new();
                for emission in self.engine.step(now, 16) {
                    self.engine.confirm(emission.request, now);
                    self.sent += 1;
                    captured.push(self.event(EventDirection::Tx, emission.frame));
                    self.ecu.on_frame(&emission.frame, now);
                }
                while let Some(frame) = self.ecu.poll(now) {
                    captured.push(self.event(EventDirection::Rx, frame));
                }
                self.engine.feed_frames(&captured, now);
            }
        }

        fn result(&self, ticket: u64) -> &Outcome {
            let status = self.engine.j1939_status();
            status.result(ticket).expect("a result")
        }
    }

    fn failure(outcome: &Outcome) -> &Failure {
        match outcome {
            Outcome::Done(report) => report.result.as_ref().unwrap_err(),
            Outcome::Refused(reason) => panic!("{reason}"),
        }
    }

    #[test]
    fn a_long_answer_is_received_and_later_results_do_not_replace_it() {
        let mut bench = Bench::new(true);
        bench.engine.begin_j1939(request(1, 0xfeec), ms(0));
        // Only one request runs at a time.
        bench.engine.begin_j1939(request(2, 0xfeca), ms(0));
        assert!(matches!(bench.result(2), Outcome::Refused(_)));
        assert_eq!(bench.engine.j1939_status().running, Some(1));
        bench.run(50);
        assert!(!bench.engine.j1939_status().busy());
        assert_eq!(bench.sent, 3);
        bench.engine.begin_j1939(request(3, 0xfee5), ms(50));
        bench.run(50);
        assert!(matches!(failure(bench.result(3)), Failure::Refused(_)));
        let Outcome::Done(report) = bench.result(1) else {
            panic!("no report");
        };
        assert_eq!(
            report.result,
            Ok(Reply::Payload(b"WCNX0DEMO00000001*".to_vec()))
        );
    }

    #[test]
    fn requests_need_the_worker_an_active_engine_and_a_free_address() {
        let mut bench = Bench::new(false);
        bench.engine.begin_j1939(request(1, 0xfeec), ms(0));
        assert!(matches!(bench.result(1), Outcome::Refused(_)));
        bench.engine.apply(TxCommand::Arm(true), ms(0));
        bench
            .engine
            .apply(TxCommand::J1939(request(2, 0xfeec)), ms(0));
        assert!(matches!(bench.result(2), Outcome::Refused(_)));
        // Clearing faults is not possible this way.
        bench.engine.begin_j1939(request(3, 0xfed3), ms(0));
        assert!(matches!(bench.result(3), Outcome::Refused(_)));
        let id = canexus_core::can::CanId::extended(0x0cf0_04f9).unwrap();
        let flags = canexus_core::can::CanFrameFlags::CLASSIC;
        let other = CanFrame::new(id, flags, 8, &[0; 8]).unwrap();
        let other = bench.event(EventDirection::Rx, other);
        bench.engine.feed_frames(&[other], ms(0));
        bench.engine.begin_j1939(request(4, 0xfeec), ms(0));
        assert!(
            matches!(bench.result(4), Outcome::Refused(reason) if reason.contains("0xF9")),
            "{:?}",
            bench.result(4)
        );
        bench.run(20);
        assert_eq!(bench.sent, 0);
    }

    #[test]
    fn stop_all_and_disarm_withdraw_the_request() {
        for command in [TxCommand::StopAll, TxCommand::Arm(false)] {
            let mut bench = Bench::new(true);
            bench.engine.begin_j1939(request(1, 0xfeec), ms(0));
            // The frame is taken from the scheduler but not handed over yet.
            let emission = bench.engine.step(ms(1), 16).remove(0);
            bench.engine.apply(command, ms(1));
            assert!(!bench.engine.may_dispatch(emission.request));
            assert!(matches!(failure(bench.result(1)), Failure::Cancelled(_)));
            bench.now = 1;
            bench.run(2000);
            assert_eq!(bench.sent, 0);
        }
    }
}
