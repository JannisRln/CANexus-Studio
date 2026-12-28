//! UDS requests of the Diagnostics panel on the shared transmit scheduler.
//!
//! One request runs at a time. [`Conversation`] owns the protocol; this file
//! turns its proposals into one-shot jobs and reports their confirmations.
//! The worker holds a service operation while a request runs and another one
//! while a session is kept active (see [`crate::tx_service`]).

use canexus_core::{
    can::CanFrame,
    event::Observed,
    transmit::{JobId, TxAuthorization, TxEvent, TxEventKind, TxJobSpec, TxScheduler},
    uds::{self, Authorization, KeepAlive, KeepAliveAction, SessionType},
};
use canexus_plugin_uds::{
    conversation::{Conversation, DidLengths},
    session::{keep_alive_frame, Failure, Format, Progress, Report},
    Route,
};
use std::{sync::Arc, time::Duration};

/// Interval of the suppressed TesterPresent, below S3 of 5 s.
pub(crate) const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(2);
/// Worker pass granularity while a request runs.
pub(super) const PASS: Duration = Duration::from_millis(2);
/// DID lengths and sessions remembered for one measurement.
const LENGTH_LIMIT: usize = 512;
const SESSION_LIMIT: usize = 32;

/// One explicit user request.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    /// Identity chosen by the panel to find its result.
    pub ticket: u64,
    pub route: Route,
    pub format: Format,
    pub request: uds::Request,
    /// Classes the user allowed for this measurement.
    pub authorization: Authorization,
    /// Longest wait for the first response frame.
    pub timeout: Duration,
}

/// State of the latest request.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Phase {
    #[default]
    Idle,
    Active(Progress),
    /// Nothing was sent.
    Refused(String),
    /// One result per answering ECU, never empty.
    Done(Arc<[Report]>),
}

/// Snapshot for the panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Status {
    pub ticket: u64,
    pub phase: Phase,
    /// Last session each ECU confirmed in this measurement.
    pub sessions: Vec<(Route, SessionType)>,
    /// ECU whose session is kept active.
    pub keep_alive: Option<(Route, Format)>,
    /// Why keeping the session active ended without the user.
    pub keep_alive_ended: Option<String>,
}

impl Status {
    pub(crate) fn busy(&self) -> bool {
        matches!(self.phase, Phase::Active(_))
    }

    pub(crate) fn session(&self, route: Route) -> Option<SessionType> {
        self.sessions
            .iter()
            .find(|(known, _)| *known == route)
            .map(|(_, session)| *session)
    }
}

struct Active {
    request: Conversation,
    /// The unconfirmed frame.
    job: Option<JobId>,
}

struct Kept {
    route: Route,
    format: Format,
    planner: KeepAlive,
    job: Option<JobId>,
}

#[derive(Default)]
pub(super) struct Controller {
    active: Option<Active>,
    kept: Option<Kept>,
    lengths: DidLengths,
    status: Status,
    dirty: bool,
}

pub(super) fn start(
    scheduler: &mut TxScheduler,
    route: Route,
    frame: CanFrame,
    physical: bool,
    now: Duration,
) -> Result<JobId, String> {
    let channel = route.channel;
    let auth = TxAuthorization::new([channel]).with_allow_physical(physical);
    scheduler
        .start(TxJobSpec::OneShot { channel, frame }, &auth, now)
        .map_err(|error| format!("{error:?}"))
}

impl Controller {
    pub(super) fn status(&self) -> &Status {
        &self.status
    }

    /// Whether the panel waits for an answer to a request with this route.
    pub(super) fn uses(&self, route: Route) -> bool {
        self.active.as_ref().is_some_and(|active| {
            let used = active.request.route();
            (used.channel, used.request) == (route.channel, route.request)
        })
    }

    pub(super) fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub(super) fn refuse(&mut self, ticket: u64, reason: &str) {
        if self.active.is_none() {
            self.status.ticket = ticket;
            self.status.phase = Phase::Refused(reason.into());
            self.dirty = true;
        }
    }

    pub(super) fn begin(&mut self, request: Request, now: Duration) {
        if self.active.is_some() {
            return;
        }
        match Conversation::begin(
            request.route,
            request.format,
            request.request,
            &request.authorization,
            request.timeout,
            self.lengths.clone(),
            now,
        ) {
            Ok(active) => {
                self.status.ticket = request.ticket;
                self.status.phase = Phase::Active(active.progress());
                self.active = Some(Active {
                    request: active,
                    job: None,
                });
                self.dirty = true;
            }
            Err(Failure::Uds(error)) => {
                self.refuse(request.ticket, &crate::diagnostics::describe_error(&error));
            }
            Err(Failure::NotSingleFrame) => {
                self.refuse(request.ticket, crate::diagnostics::NOT_SINGLE_FRAME);
            }
            Err(error) => self.refuse(request.ticket, &format!("{error:?}")),
        }
    }

    /// Starts or ends the periodic TesterPresent. It is sent only while the
    /// ECU is known to be in a session other than the default one.
    pub(super) fn keep_alive(
        &mut self,
        target: Option<(Route, Format)>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) {
        self.drop_kept(scheduler);
        self.status.keep_alive = target;
        self.status.keep_alive_ended = None;
        self.kept = target.map(|(route, format)| {
            let mut planner = KeepAlive::new(KEEP_ALIVE_INTERVAL);
            if let Some(session) = self.status.session(route) {
                planner.session_changed(session, now);
            }
            Kept {
                route,
                format,
                planner,
                job: None,
            }
        });
        self.dirty = true;
    }

    fn drop_kept(&mut self, scheduler: &mut TxScheduler) {
        if let Some(job) = self.kept.take().and_then(|kept| kept.job) {
            scheduler.withdraw_job(job);
        }
    }

    pub(super) fn end_keep_alive(&mut self, scheduler: &mut TxScheduler, reason: &str) {
        if self.kept.is_some() {
            self.drop_kept(scheduler);
            self.status.keep_alive = None;
            self.status.keep_alive_ended = Some(reason.into());
            self.dirty = true;
        }
    }

    /// Ends the running request and the kept session.
    pub(super) fn cancel(&mut self, scheduler: &mut TxScheduler, reason: &str, now: Duration) {
        if let Some(active) = &mut self.active {
            active.request.cancel(reason);
            self.settle(scheduler, now);
        }
        self.end_keep_alive(scheduler, reason);
    }

    pub(super) fn tick(&mut self, scheduler: &mut TxScheduler, physical: bool, now: Duration) {
        if let Some(active) = &mut self.active {
            let route = active.request.route();
            if let Some(frame) = active.request.poll(now) {
                match start(scheduler, route, frame, physical, now) {
                    Ok(job) => active.job = Some(job),
                    Err(reason) => active.request.send_failed(&reason),
                }
            }
            self.settle(scheduler, now);
            return;
        }
        let Some(kept) = &mut self.kept else { return };
        if kept.job.is_some() || kept.planner.poll(now) != KeepAliveAction::Due {
            return;
        }
        kept.planner.note_activity(now);
        let sent = keep_alive_frame(kept.route, kept.format)
            .ok_or_else(|| "Invalid CAN identifier".to_owned())
            .and_then(|frame| start(scheduler, kept.route, frame, physical, now));
        match sent {
            Ok(job) => kept.job = Some(job),
            Err(reason) => self.end_keep_alive(scheduler, &reason),
        }
    }

    pub(super) fn observe(
        &mut self,
        frames: &[Observed<CanFrame>],
        scheduler: &mut TxScheduler,
        now: Duration,
    ) {
        if let Some(active) = &mut self.active {
            for frame in frames {
                active.request.observe(frame, now);
            }
            self.settle(scheduler, now);
        }
    }

    /// Publishes the progress, or the result of a finished request.
    fn settle(&mut self, scheduler: &mut TxScheduler, now: Duration) {
        let Some(active) = &self.active else { return };
        if !active.request.finished() {
            let phase = Phase::Active(active.request.progress());
            self.dirty |= self.status.phase != phase;
            self.status.phase = phase;
            return;
        }
        let Some(active) = self.active.take() else {
            return;
        };
        if let Some(job) = active.job {
            scheduler.withdraw_job(job);
        }
        let reports = active.request.into_reports();
        for report in reports.iter().filter(|r| !r.route.is_functional()) {
            self.learn(report, now);
        }
        self.status.phase = Phase::Done(reports.into());
        self.dirty = true;
    }

    /// Remembers DID lengths and the session for later requests.
    fn learn(&mut self, report: &Report, now: Duration) {
        use uds::Response;
        let route = report.route;
        let session = match (&report.request, &report.result) {
            (uds::Request::SessionControl { session, .. }, Ok(None)) => Some(*session),
            (_, Ok(Some(Response::SessionControl { session, .. }))) => Some(*session),
            (uds::Request::EcuReset { .. }, Ok(None))
            | (_, Ok(Some(Response::EcuReset { .. }))) => Some(SessionType::Default),
            (_, Ok(Some(Response::ReadDataByIdentifier { records }))) => {
                for record in records {
                    self.lengths
                        .retain(|(r, did, _)| *r != route || *did != record.did);
                    if self.lengths.len() >= LENGTH_LIMIT {
                        self.lengths.remove(0);
                    }
                    self.lengths.push((route, record.did, record.data.len()));
                }
                None
            }
            _ => None,
        };
        if let Some(session) = session {
            let sessions = &mut self.status.sessions;
            sessions.retain(|(known, _)| *known != route);
            if sessions.len() >= SESSION_LIMIT {
                sessions.remove(0);
            }
            sessions.push((route, session));
        }
        if let Some(kept) = self.kept.as_mut().filter(|kept| kept.route == route) {
            match session {
                Some(session) => kept.planner.session_changed(session, now),
                None => kept.planner.note_activity(now),
            }
        }
    }

    pub(super) fn event(&mut self, event: &TxEvent, scheduler: &mut TxScheduler, now: Duration) {
        let (job, result) = match &event.kind {
            TxEventKind::Confirmed { job, .. } => (*job, Ok(())),
            TxEventKind::Failed { job, error, .. } => (*job, Err(format!("{error:?}"))),
            TxEventKind::Cancelled { job, .. } => (*job, Err("cancelled".into())),
            _ => return,
        };
        if let Some(active) = self.active.as_mut().filter(|a| a.job == Some(job)) {
            active.job = None;
            match result {
                Ok(()) => active.request.confirm(now),
                Err(reason) => active.request.send_failed(&reason),
            }
            self.settle(scheduler, now);
        } else if let Some(kept) = self.kept.as_mut().filter(|k| k.job == Some(job)) {
            kept.job = None;
            if let Err(reason) = result {
                self.end_keep_alive(scheduler, &format!("Transmission failed: {reason}"));
            }
        }
    }

    /// The event log of the scheduler is bounded; its pending set is not.
    pub(super) fn reconcile(&mut self, scheduler: &mut TxScheduler, now: Duration) {
        let lost = |job: Option<JobId>| job.is_some_and(|job| !scheduler.has_job_work(job));
        let (request, kept) = (
            self.active.as_ref().is_some_and(|active| lost(active.job)),
            self.kept.as_ref().is_some_and(|kept| lost(kept.job)),
        );
        if let Some(active) = self.active.as_mut().filter(|_| request) {
            active.job = None;
            active.request.send_failed("no report from the adapter");
            self.settle(scheduler, now);
        }
        if kept {
            self.end_keep_alive(scheduler, "No report from the adapter");
        }
    }

    pub(super) fn next_wake(&self, now: Duration) -> Option<Duration> {
        if self.active.is_some() {
            return Some(now + PASS);
        }
        match self.kept.as_ref()?.planner.poll(now) {
            KeepAliveAction::WaitUntil { due } => Some(due),
            KeepAliveAction::Due => Some(now + PASS),
            KeepAliveAction::Inactive => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::send_engine::{TxCommand, TxEngine};
    use canexus_core::{
        event::{EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use canexus_plugin_uds::sim::SimulatedEcu;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    /// The engine and the demo ECU on one bus.
    struct Bench {
        engine: TxEngine,
        ecu: SimulatedEcu,
        sequence: u64,
        format: Format,
        /// Frames of the engine with their time.
        sent: Vec<(u64, Vec<u8>)>,
        now: u64,
    }

    impl Bench {
        fn new() -> Self {
            Self {
                engine: TxEngine::new(),
                ecu: crate::diagnostics::virtual_bus_ecu().unwrap(),
                sequence: 0,
                format: Format::Classic,
                sent: Vec::new(),
                now: 0,
            }
        }

        fn armed() -> Self {
            let mut bench = Self::new();
            bench.engine.apply(TxCommand::Arm(true), Duration::ZERO);
            bench
        }

        fn event(&mut self, direction: EventDirection, frame: CanFrame) -> Observed<CanFrame> {
            self.sequence += 1;
            Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    sequence: self.sequence,
                },
                channel: route().channel,
                timestamp: EventTimestamp::new(
                    self.now * 1_000_000,
                    ClockDomainId::new(1),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Hardware,
                    TimestampQuality::Uncorrelated,
                ),
                direction,
                value: frame,
            }
        }

        fn run(&mut self, milliseconds: u64) {
            for _ in 0..milliseconds {
                self.now += 1;
                let now = ms(self.now);
                let mut captured = Vec::new();
                for emission in self.engine.step(now, 16) {
                    self.engine.confirm(emission.request, now);
                    self.sent.push((self.now, emission.frame.data().to_vec()));
                    captured.push(self.event(EventDirection::Tx, emission.frame));
                    self.ecu.on_frame(&emission.frame, now);
                }
                while let Some(frame) = self.ecu.poll(now) {
                    captured.push(self.event(EventDirection::Rx, frame));
                }
                self.engine.feed_frames(&captured, now);
            }
        }

        fn begin(&mut self, ticket: u64, request: uds::Request, authorization: Authorization) {
            self.engine.begin_uds(
                Request {
                    ticket,
                    route: route(),
                    format: self.format,
                    request,
                    authorization,
                    timeout: ms(100),
                },
                ms(self.now),
            );
        }

        fn report(&self) -> Report {
            match &self.engine.uds_status().phase {
                Phase::Done(reports) => reports[0].clone(),
                phase => panic!("{phase:?}"),
            }
        }

        fn keep_alives(&self) -> Vec<u64> {
            self.sent
                .iter()
                .filter(|(_, data)| data[..3] == [2, 0x3e, 0x80])
                .map(|(at, _)| *at)
                .collect()
        }
    }

    fn route() -> Route {
        Route::conventional(crate::virtual_xcp::CHANNEL, 0).unwrap()
    }

    fn read(dids: &[u16]) -> uds::Request {
        uds::Request::ReadDataByIdentifier {
            dids: dids.to_vec(),
        }
    }

    fn session(session: SessionType) -> uds::Request {
        uds::Request::SessionControl {
            session,
            suppress_positive_response: false,
        }
    }

    #[test]
    fn a_read_is_segmented_and_its_did_length_is_remembered() {
        let mut bench = Bench::armed();
        // Two DIDs of unknown length cannot be separated.
        bench.begin(1, read(&[0xf190, 0x0100]), Authorization::read_only());
        bench.run(50);
        assert!(bench.report().result.is_err());
        for (ticket, did) in [(2, 0xf190), (3, 0x0100)] {
            bench.begin(ticket, read(&[did]), Authorization::read_only());
            bench.run(50);
            assert_eq!(bench.engine.uds_status().ticket, ticket);
            assert!(bench.report().result.is_ok());
        }
        bench.begin(4, read(&[0xf190, 0x0100]), Authorization::read_only());
        bench.run(50);
        let report = bench.report();
        let Ok(Some(uds::Response::ReadDataByIdentifier { records })) = &report.result else {
            panic!("{:?}", report.result);
        };
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].data, b"WCNX0DEMO00000001");
    }

    #[test]
    fn requests_need_the_worker_an_active_engine_and_the_class_permission() {
        let mut bench = Bench::new();
        bench.begin(1, read(&[0xf190]), Authorization::read_only());
        assert!(matches!(bench.engine.uds_status().phase, Phase::Refused(_)));
        bench.engine.apply(TxCommand::Arm(true), Duration::ZERO);
        bench.engine.apply(
            TxCommand::Uds(Box::new(Request {
                ticket: 2,
                route: route(),
                format: Format::Classic,
                request: read(&[0xf190]),
                authorization: Authorization::read_only(),
                timeout: ms(100),
            })),
            Duration::ZERO,
        );
        assert!(matches!(bench.engine.uds_status().phase, Phase::Refused(_)));
        bench.begin(
            3,
            session(SessionType::Extended),
            Authorization::read_only(),
        );
        assert_eq!(bench.engine.uds_status().ticket, 3);
        assert!(matches!(bench.engine.uds_status().phase, Phase::Refused(_)));
        bench.run(20);
        assert!(bench.sent.is_empty());
    }

    #[test]
    fn can_fd_needs_a_channel_opened_for_it() {
        use crate::send_engine::{PhysicalChannel, TxTarget};
        let format = Format::Fd {
            bit_rate_switch: true,
        };
        for fd in [false, true] {
            let mut bench = Bench::new();
            bench.format = format;
            bench.engine = TxEngine::with_target(&TxTarget::Physical {
                channels: vec![PhysicalChannel {
                    channel: route().channel.get(),
                    label: "test".into(),
                    transmit: true,
                    fd,
                }],
            });
            bench.engine.apply(TxCommand::Arm(true), Duration::ZERO);
            bench
                .engine
                .keep_uds_session(route(), format, Duration::ZERO);
            bench.begin(1, read(&[0xf190]), Authorization::read_only());
            bench.run(50);
            let status = bench.engine.uds_status();
            assert_eq!(status.keep_alive.is_some(), fd);
            if fd {
                assert!(bench.report().result.is_ok());
            } else {
                let Phase::Refused(reason) = &status.phase else {
                    panic!("{:?}", status.phase);
                };
                assert!(reason.contains("Classic CAN"));
                assert!(bench.sent.is_empty());
            }
        }
    }

    #[test]
    fn stop_all_and_disarm_end_the_request_and_the_kept_session() {
        for command in [TxCommand::StopAll, TxCommand::Arm(false)] {
            let mut bench = Bench::armed();
            bench
                .engine
                .keep_uds_session(route(), Format::Classic, Duration::ZERO);
            bench.begin(1, read(&[0xf190]), Authorization::read_only());
            // The frame is taken from the scheduler but not handed over yet.
            let emission = bench.engine.step(ms(1), 16).remove(0);
            bench.engine.apply(command, ms(1));
            assert!(!bench.engine.may_dispatch(emission.request));
            assert!(matches!(bench.report().result, Err(Failure::Cancelled(_))));
            assert_eq!(bench.engine.uds_status().keep_alive, None);
            assert!(bench.engine.uds_status().keep_alive_ended.is_some());
            bench.now = 1;
            bench.run(3000);
            assert!(bench.sent.is_empty());
        }
    }

    #[test]
    fn the_session_is_kept_only_while_it_is_not_the_default_session() {
        let write = Authorization::read_only().with_state_changing();
        let mut bench = Bench::armed();
        bench
            .engine
            .keep_uds_session(route(), Format::Classic, Duration::ZERO);
        bench.run(5000);
        assert!(bench.keep_alives().is_empty());
        bench.begin(1, session(SessionType::Extended), write.clone());
        bench.run(12_000);
        assert_eq!(
            bench.engine.uds_status().session(route()),
            Some(SessionType::Extended)
        );
        let sent = bench.keep_alives();
        assert!((5..=6).contains(&sent.len()), "{sent:?}");
        // The ECU is still in the extended session, so it accepts the write.
        bench.begin(
            2,
            uds::Request::WriteDataByIdentifier {
                did: 0x0100,
                data: vec![9, 8, 7],
            },
            write.clone(),
        );
        // The demo ECU answers writes with NRC 0x78 first.
        bench.run(3000);
        assert_eq!(bench.report().pending, 1);
        assert!(
            matches!(
                bench.report().result,
                Ok(Some(uds::Response::WriteDataByIdentifier { did: 0x0100 }))
            ),
            "{:?}",
            bench.report().result
        );
        bench.begin(3, session(SessionType::Default), write);
        bench.run(100);
        let count = bench.keep_alives().len();
        bench.run(5000);
        assert_eq!(bench.keep_alives().len(), count);
    }

    use canexus_core::script_ipc::{uds_link, ScriptUds, UdsAnswer, UdsWait};

    fn ask(bench: &mut Bench, request: uds::Request) -> UdsWait {
        let owner = crate::send_engine::tests::script_owner(route().channel.get());
        let (wait, reply) = uds_link();
        let request = ScriptUds {
            request_id: route().request,
            response_id: route().response,
            fd: false,
            request,
            timeout: ms(100),
            reply,
        };
        bench.engine.begin_script_uds(owner, request, ms(bench.now));
        wait
    }

    fn failure(wait: &UdsWait) -> String {
        match wait.wait(Duration::ZERO) {
            Some(UdsAnswer::Failed(text)) => text,
            answer => panic!("{answer:?}"),
        }
    }

    #[test]
    fn a_script_reads_an_ecu_without_touching_the_panel() {
        let mut bench = Bench::armed();
        let wait = ask(&mut bench, read(&[0xf190]));
        assert!(bench.engine.has_script_jobs());
        bench.run(100);
        let Some(UdsAnswer::Response(response)) = wait.wait(Duration::ZERO) else {
            panic!("no answer");
        };
        assert_eq!(response[..3], [0x62, 0xf1, 0x90]);
        assert_eq!(response.len(), 20);
        assert!(!bench.engine.has_script_jobs());
        assert_eq!(bench.engine.uds_status().phase, Phase::Idle);
        // A negative answer is an answer too.
        let wait = ask(&mut bench, read(&[0x1234]));
        bench.run(50);
        assert_eq!(
            wait.wait(Duration::ZERO),
            Some(UdsAnswer::Response(vec![0x7f, 0x22, 0x31]))
        );
    }

    #[test]
    fn a_state_changing_request_of_a_script_is_never_sent() {
        let mut bench = Bench::armed();
        let wait = ask(
            &mut bench,
            uds::Request::WriteDataByIdentifier {
                did: 0xf190,
                data: vec![1],
            },
        );
        bench.run(20);
        assert!(failure(&wait).contains("NotAuthorized"));
        assert!(bench.sent.is_empty());
    }

    #[test]
    fn script_and_panel_do_not_ask_one_ecu_at_the_same_time() {
        let mut bench = Bench::armed();
        let first = ask(&mut bench, read(&[0xf190]));
        assert!(failure(&ask(&mut bench, read(&[0xf190]))).contains("still running"));
        bench.begin(7, read(&[0xf190]), Authorization::read_only());
        assert!(
            matches!(&bench.engine.uds_status().phase, Phase::Refused(text) if text.contains("script"))
        );
        bench.run(100);
        assert!(matches!(
            first.wait(Duration::ZERO),
            Some(UdsAnswer::Response(_))
        ));
        bench.begin(8, read(&[0xf190]), Authorization::read_only());
        assert!(failure(&ask(&mut bench, read(&[0xf190]))).contains("still running"));
        bench.run(100);
        assert!(bench.report().result.is_ok());
    }

    #[test]
    fn a_request_ends_with_the_approval_of_its_script_and_with_stop_all() {
        let mut bench = Bench::armed();
        let wait = ask(&mut bench, read(&[0xf190]));
        bench.engine.reconcile_scripts(|_| true, ms(bench.now));
        assert_eq!(wait.wait(Duration::ZERO), None);
        bench.engine.reconcile_scripts(|_| false, ms(bench.now));
        assert_eq!(wait.wait(Duration::ZERO), Some(UdsAnswer::Stopped));
        let wait = ask(&mut bench, read(&[0xf190]));
        bench.engine.apply(TxCommand::StopAll, ms(bench.now));
        assert_eq!(wait.wait(Duration::ZERO), Some(UdsAnswer::Stopped));
        bench.run(20);
        assert!(bench.sent.is_empty());

        let mut bench = Bench::new();
        assert!(failure(&ask(&mut bench, read(&[0xf190]))).contains("not active"));
    }
}
