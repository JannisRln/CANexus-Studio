//! Physical SDO evidence is exercised on the real central scheduler.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{
        dictionary::{Address, Value},
        eds::{Description, Format, Limits},
        sdo::{
            client::{Authorization, Config, Endpoint, Permission},
            scheduler::{host::Routed, Dispatch, Status},
        },
        tools::{
            live_read::{
                physical::{Error, PhysicalRead, Plan, State},
                ReadPlan,
            },
            live_write::{PlanError, WritePlan},
        },
        Heartbeat, NodeId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{
        TargetKind, TxAuthorization, TxConfig, TxEventKind, TxFailure, TxJobSpec, TxRequest,
        TxScheduler, TxTimestampKind,
    },
    SourceId,
};
use std::time::Duration;

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn config() -> Config {
    Config {
        endpoint: Endpoint {
            source: SourceId::new(1),
            channel: ChannelId::new(2),
            node: NodeId::new(3).unwrap(),
            generation: 7,
        },
        max_payload: 64,
        confirmation_timeout: ms(10),
        response_timeout: ms(20),
        transfer_timeout: ms(100),
    }
}

fn live(
    endpoint: Endpoint,
    tx: &TxAuthorization,
) -> canexus_core::canopen::sdo::scheduler::Live<'_> {
    canexus_core::canopen::sdo::scheduler::Live {
        device: Authorization {
            endpoint,
            permission: Permission::ReadOnly,
            state: Some(Heartbeat::PreOperational),
        },
        revision: 1,
        transmit: tx,
    }
}

fn permitted(
    endpoint: Endpoint,
    tx: &TxAuthorization,
    permission: Permission,
) -> canexus_core::canopen::sdo::scheduler::Live<'_> {
    let mut context = live(endpoint, tx);
    context.device.permission = permission;
    context
}

fn frame(id: u16, data: [u8; 8]) -> CanFrame {
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        8,
        &data,
    )
    .unwrap()
}

fn observed(
    direction: EventDirection,
    value: CanFrame,
    sequence: u64,
    ticks: u64,
) -> Observed<CanFrame> {
    let endpoint = config().endpoint;
    Observed {
        id: RawEventId {
            source: endpoint.source,
            sequence,
        },
        channel: endpoint.channel,
        timestamp: EventTimestamp::new(
            ticks,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000, 1).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        ),
        direction,
        value,
    }
}

fn setup() -> (TxScheduler, TxAuthorization) {
    let channel = config().endpoint.channel;
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(channel, TargetKind::Physical)
        .unwrap();
    (
        scheduler,
        TxAuthorization::new([channel]).with_allow_physical(true),
    )
}

struct Fixture {
    scheduler: TxScheduler,
    auth: TxAuthorization,
    read: PhysicalRead,
    permission: Permission,
}

impl Fixture {
    fn new() -> Self {
        let (scheduler, auth) = setup();
        let cfg = config();
        let plan = ReadPlan::raw(cfg.endpoint, Address::new(0x2000, 0)).unwrap();
        let read = PhysicalRead::start(
            plan,
            cfg,
            live(cfg.endpoint, &auth),
            &scheduler,
            Duration::ZERO,
            10,
        )
        .unwrap();
        Self {
            scheduler,
            auth,
            read,
            permission: Permission::ReadOnly,
        }
    }

    fn write(plan: WritePlan) -> Self {
        let (scheduler, auth) = setup();
        let cfg = config();
        let mut context = live(cfg.endpoint, &auth);
        context.device.permission = Permission::ReadWrite;
        let read = PhysicalRead::start(
            Plan::Write(plan),
            cfg,
            context,
            &scheduler,
            Duration::ZERO,
            10,
        )
        .unwrap();
        Self {
            scheduler,
            auth,
            read,
            permission: Permission::ReadWrite,
        }
    }

    fn dispatch(&mut self, time: u64) -> TxRequest {
        let endpoint = config().endpoint;
        self.read
            .drive(
                permitted(endpoint, &self.auth, self.permission),
                &mut self.scheduler,
                ms(time),
            )
            .unwrap();
        let request = self.scheduler.poll(ms(time)).unwrap().pop().unwrap();
        assert_eq!(
            self.read
                .dispatch(
                    &request,
                    permitted(endpoint, &self.auth, self.permission),
                    &mut self.scheduler,
                    ms(time),
                )
                .unwrap(),
            Routed::Endpoint {
                endpoint,
                result: Dispatch::Authorized,
            }
        );
        request
    }

    fn report(
        &mut self,
        request: TxRequest,
        result: Result<(), TxFailure>,
        time: u64,
    ) -> Result<bool, Error> {
        self.read.driver_report(
            request.request,
            result,
            permitted(config().endpoint, &self.auth, self.permission),
            &mut self.scheduler,
            ms(time),
        )
    }

    fn observe(&mut self, event: Observed<CanFrame>, time: u64) -> Result<bool, Error> {
        self.read.observe(
            config().endpoint.generation,
            &event,
            permitted(config().endpoint, &self.auth, self.permission),
            &mut self.scheduler,
            ms(time),
        )
    }

    fn echo(
        &mut self,
        request: TxRequest,
        sequence: u64,
        ticks: u64,
        time: u64,
    ) -> Result<bool, Error> {
        self.observe(
            observed(EventDirection::Tx, request.frame, sequence, ticks),
            time,
        )
    }

    fn response(
        &mut self,
        data: [u8; 8],
        sequence: u64,
        ticks: u64,
        time: u64,
    ) -> Result<bool, Error> {
        self.observe(
            observed(EventDirection::Rx, frame(0x583, data), sequence, ticks),
            time,
        )
    }

    fn verify(&mut self, through: u64, time: u64) -> Result<(), Error> {
        self.read.verify_drained(
            through,
            permitted(config().endpoint, &self.auth, self.permission),
            &mut self.scheduler,
            ms(time),
        )
    }

    fn candidate(&mut self) -> TxRequest {
        let request = self.dispatch(0);
        self.report(request, Ok(()), 1).unwrap();
        self.echo(request, 11, 100, 2).unwrap();
        self.response([0x4f, 0, 0x20, 0, 42, 0, 0, 0], 12, 200, 3)
            .unwrap();
        assert!(matches!(self.read.state(), State::AwaitingDrain(_)));
        request
    }
}

#[test]
fn driver_acceptance_is_not_confirmation_and_early_delivery_keeps_original_clock() {
    let mut fixture = Fixture::new();
    let request = fixture.dispatch(0);
    assert_eq!(request.frame.data(), &[0x40, 0, 0x20, 0, 0, 0, 0, 0]);
    assert!(fixture.report(request, Ok(()), 1).unwrap());
    assert_eq!(fixture.scheduler.pending_requests(), 1);
    fixture
        .response([0x4f, 0, 0x20, 0, 42, 0, 0, 0], 11, 300, 2)
        .unwrap();
    assert_eq!(
        fixture.read.state(),
        State::InProgress(Status::AwaitingConfirmation)
    );
    assert_eq!(fixture.verify(11, 2), Err(Error::NotComplete));
    fixture.echo(request, 12, 200, 3).unwrap();
    assert_eq!(fixture.scheduler.pending_requests(), 0);
    assert!(matches!(fixture.read.state(), State::AwaitingDrain(_)));
    assert!(fixture.read.final_echo().is_none());
    assert_eq!(fixture.verify(11, 3), Err(Error::DrainIncomplete));
    fixture.verify(12, 4).unwrap();
    let State::Verified(result) = fixture.read.state() else {
        panic!("expected verified upload");
    };
    assert_eq!(result.bytes, &[42]);
    assert_eq!(result.completion.response.event.sequence, 11);
    assert_eq!(result.completion.response.timestamp.ticks, 300);
    let echo = fixture.read.final_echo().unwrap();
    assert_eq!(echo.id.sequence, 12);
    assert_eq!(echo.timestamp.ticks, 200);
    let confirmations = fixture
        .scheduler
        .drain_events(128)
        .into_iter()
        .filter(|event| matches!(event.kind, TxEventKind::Confirmed { .. }))
        .collect::<Vec<_>>();
    assert_eq!(confirmations.len(), 1);
    assert_eq!(
        confirmations[0].timestamp,
        TxTimestampKind::Confirmation(TimestampOrigin::Host)
    );
}

#[test]
fn every_segment_requires_driver_acceptance_and_matching_hardware_echo() {
    let mut fixture = Fixture::new();
    let request = fixture.dispatch(0);
    fixture.echo(request, 11, 100, 1).unwrap();
    fixture
        .response([0x41, 0, 0x20, 0, 8, 0, 0, 0], 12, 200, 2)
        .unwrap();
    assert_eq!(fixture.scheduler.pending_requests(), 1);
    fixture.report(request, Ok(()), 3).unwrap();

    let second = fixture.dispatch(4);
    assert_eq!(second.frame.data()[0], 0x60);
    fixture.report(second, Ok(()), 5).unwrap();
    fixture.echo(second, 13, 300, 6).unwrap();
    fixture
        .response([0, 1, 2, 3, 4, 5, 6, 7], 14, 400, 7)
        .unwrap();

    let third = fixture.dispatch(8);
    assert_eq!(third.frame.data()[0], 0x70);
    fixture.echo(third, 15, 500, 9).unwrap();
    fixture
        .response([0x1d, 8, 0, 0, 0, 0, 0, 0], 16, 600, 10)
        .unwrap();
    assert_eq!(fixture.scheduler.pending_requests(), 1);
    fixture.report(third, Ok(()), 11).unwrap();
    fixture.verify(16, 12).unwrap();
    let State::Verified(result) = fixture.read.state() else {
        panic!("expected segmented read");
    };
    assert_eq!(result.bytes, &[1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn mismatched_echo_or_incompatible_timestamp_cannot_confirm() {
    for case in 0..4 {
        let mut fixture = Fixture::new();
        let request = fixture.dispatch(0);
        fixture.report(request, Ok(()), 1).unwrap();
        let mut echo = observed(EventDirection::Tx, request.frame, 12, 200);
        let expected = match case {
            0 => {
                echo.timestamp.origin = TimestampOrigin::Host;
                Error::InvalidTimestamp
            }
            1 => {
                echo.timestamp.quality = TimestampQuality::Discontinuous;
                Error::InvalidTimestamp
            }
            2 => {
                echo.value = frame(0x603, [0x40, 1, 0x20, 0, 0, 0, 0, 0]);
                Error::UnexpectedEcho
            }
            _ => {
                fixture
                    .response([0x4f, 0, 0x20, 0, 42, 0, 0, 0], 11, 100, 2)
                    .unwrap();
                Error::ResponseBeforeEcho
            }
        };
        assert_eq!(fixture.observe(echo, 3), Err(expected.clone()));
        assert_eq!(fixture.read.state(), State::Failed(expected));
        assert_eq!(fixture.scheduler.pending_requests(), 0);
    }
}

#[test]
fn foreign_routes_are_ignored_and_competing_master_fails_closed() {
    let mut fixture = Fixture::new();
    let request = fixture.dispatch(0);
    let mut foreign = observed(EventDirection::Rx, request.frame, 11, 100);
    foreign.channel = ChannelId::new(1);
    assert!(!fixture.observe(foreign, 1).unwrap());
    foreign.channel = config().endpoint.channel;
    foreign.id.source = SourceId::new(2);
    assert!(!fixture.observe(foreign, 1).unwrap());
    foreign.id.source = config().endpoint.source;
    assert!(!fixture
        .read
        .observe(
            config().endpoint.generation - 1,
            &foreign,
            live(config().endpoint, &fixture.auth),
            &mut fixture.scheduler,
            ms(1),
        )
        .unwrap());
    assert_eq!(fixture.observe(foreign, 2), Err(Error::CompetingMaster));
    assert_eq!(fixture.scheduler.pending_requests(), 0);
}

#[test]
fn candidate_read_is_invalidated_by_late_loss_stop_or_extra_route_traffic() {
    let mut fixture = Fixture::new();
    fixture.candidate();
    fixture.read.note_loss(&mut fixture.scheduler);
    assert_eq!(fixture.read.state(), State::Failed(Error::CaptureLoss));
    assert_eq!(fixture.verify(12, 4), Err(Error::CaptureLoss));

    let mut fixture = Fixture::new();
    fixture.candidate();
    fixture.scheduler.stop_all();
    assert_eq!(fixture.verify(12, 4), Err(Error::ContextChanged));

    let mut fixture = Fixture::new();
    fixture.candidate();
    assert_eq!(
        fixture.response([0x4f, 0, 0x20, 0, 42, 0, 0, 0], 13, 300, 4),
        Err(Error::UnexpectedResponse)
    );
    assert!(fixture.read.final_echo().is_none());
}

#[test]
fn failed_driver_and_missing_echo_do_not_leak_pending_scheduler_work() {
    let mut fixture = Fixture::new();
    let request = fixture.dispatch(0);
    assert_eq!(
        fixture.report(request, Err(TxFailure::Rejected), 1),
        Err(Error::Adapter(TxFailure::Rejected))
    );
    assert_eq!(fixture.scheduler.pending_requests(), 0);
    assert!(fixture.report(request, Ok(()), 2).unwrap());
    assert_eq!(
        fixture.read.state(),
        State::Failed(Error::Adapter(TxFailure::Rejected))
    );

    let mut fixture = Fixture::new();
    let request = fixture.dispatch(0);
    fixture.report(request, Ok(()), 1).unwrap();
    assert!(fixture
        .read
        .drive(
            live(config().endpoint, &fixture.auth),
            &mut fixture.scheduler,
            ms(10),
        )
        .is_err());
    assert_eq!(fixture.scheduler.pending_requests(), 0);
    assert!(matches!(fixture.read.state(), State::Failed(_)));
}

#[test]
fn terminal_reservation_still_refuses_generic_tx_and_consumes_retired_reports() {
    let mut fixture = Fixture::new();
    let request = fixture.candidate();
    fixture.verify(12, 4).unwrap();
    assert!(fixture.report(request, Ok(()), 5).unwrap());
    let endpoint = config().endpoint;
    fixture
        .scheduler
        .start(
            TxJobSpec::OneShot {
                channel: endpoint.channel,
                frame: request.frame,
            },
            &fixture.auth,
            ms(5),
        )
        .unwrap();
    let ordinary = fixture.scheduler.poll(ms(5)).unwrap().pop().unwrap();
    assert!(fixture
        .read
        .dispatch(
            &ordinary,
            live(endpoint, &fixture.auth),
            &mut fixture.scheduler,
            ms(5),
        )
        .is_err());
    assert!(!fixture.read.owns_request(ordinary.request));
    assert!(!fixture.scheduler.has_job_work(ordinary.job));
    assert!(matches!(fixture.read.state(), State::Verified(_)));
}

#[test]
fn admission_refuses_missing_physical_permission_and_preexisting_scheduler_work() {
    let (mut scheduler, auth) = setup();
    let cfg = config();
    let plan = ReadPlan::raw(cfg.endpoint, Address::new(0x2000, 0)).unwrap();
    let denied = TxAuthorization::new([cfg.endpoint.channel]);
    assert!(matches!(
        PhysicalRead::start(
            plan,
            cfg,
            live(cfg.endpoint, &denied),
            &scheduler,
            Duration::ZERO,
            10,
        ),
        Err(Error::PhysicalPermission)
    ));
    scheduler
        .start(
            TxJobSpec::OneShot {
                channel: cfg.endpoint.channel,
                frame: frame(0x603, [0x40, 0, 0x20, 0, 0, 0, 0, 0]),
            },
            &auth,
            Duration::ZERO,
        )
        .unwrap();
    assert!(matches!(
        PhysicalRead::start(
            plan,
            cfg,
            live(cfg.endpoint, &auth),
            &scheduler,
            Duration::ZERO,
            10,
        ),
        Err(Error::BusyScheduler)
    ));
}

fn description() -> Description {
    Description::parse(
        include_bytes!("fixtures/virtual_canopen.eds"),
        Format::Eds,
        Some(config().endpoint.node),
        Limits::default(),
    )
    .unwrap()
}

fn write_plan(index: u16, input: &str) -> WritePlan {
    WritePlan::described(
        config().endpoint,
        &description(),
        Address::new(index, 0),
        input,
    )
    .unwrap()
}

#[test]
fn typed_write_checks_access_node_range_and_persistence_commands() {
    let desc = description();
    let endpoint = config().endpoint;
    let plan = write_plan(0x2000, "-2");
    assert_eq!(plan.value(), Value::Signed(-2));
    assert_eq!(plan.bytes(), &[0xfe, 0xff, 0xff]);
    assert!(matches!(
        WritePlan::described(endpoint, &desc, Address::new(0x2000, 0), "101"),
        Err(PlanError::Description(_))
    ));
    for index in [0x2003, 0x2004, 0x2006] {
        assert_eq!(
            WritePlan::described(endpoint, &desc, Address::new(index, 0), "7"),
            Err(PlanError::AccessDenied(Address::new(index, 0)))
        );
    }
    let mut other = endpoint;
    other.node = NodeId::new(4).unwrap();
    assert_eq!(
        WritePlan::described(other, &desc, Address::new(0x2000, 0), "1"),
        Err(PlanError::NodeMismatch)
    );
    for index in [0x1010, 0x1011] {
        assert_eq!(
            WritePlan::described(endpoint, &desc, Address::new(index, 1), "1"),
            Err(PlanError::SpecialCommand(Address::new(index, 1)))
        );
    }
}

#[test]
fn physical_download_needs_write_permission_and_preoperational_state() {
    let (scheduler, auth) = setup();
    let cfg = config();
    let plan = Plan::Write(write_plan(0x2000, "42"));
    assert!(matches!(
        PhysicalRead::start(plan, cfg, live(cfg.endpoint, &auth), &scheduler, ms(0), 10),
        Err(Error::PhysicalPermission)
    ));
    let mut context = permitted(cfg.endpoint, &auth, Permission::ReadWrite);
    context.device.state = Some(Heartbeat::Operational);
    assert!(matches!(
        PhysicalRead::start(plan, cfg, context, &scheduler, ms(0), 10),
        Err(Error::PhysicalPermission)
    ));
    assert_eq!(scheduler.pending_requests(), 0);
}

#[test]
fn expedited_download_ack_is_not_verified_before_echo_and_drain() {
    let plan = write_plan(0x2000, "-2");
    let mut fixture = Fixture::write(plan);
    let request = fixture.dispatch(0);
    assert_eq!(
        request.frame.data(),
        &[0x27, 0, 0x20, 0, 0xfe, 0xff, 0xff, 0]
    );
    fixture.report(request, Ok(()), 1).unwrap();
    fixture
        .response([0x60, 0, 0x20, 0, 0, 0, 0, 0], 11, 200, 2)
        .unwrap();
    assert_eq!(fixture.scheduler.pending_requests(), 1);
    assert_eq!(fixture.verify(11, 2), Err(Error::NotComplete));
    fixture.echo(request, 12, 100, 3).unwrap();
    assert!(matches!(fixture.read.state(), State::AwaitingDrain(_)));
    assert_eq!(fixture.verify(11, 3), Err(Error::DrainIncomplete));
    fixture.verify(12, 4).unwrap();
    let State::Acknowledged {
        plan: actual,
        completion,
    } = fixture.read.state()
    else {
        panic!("expected drained download acknowledgement");
    };
    assert_eq!(actual, plan);
    assert_eq!(completion.size, Some(3));
    assert_eq!(completion.response.event.sequence, 11);
    assert_eq!(fixture.read.final_echo().unwrap().id.sequence, 12);
}

#[test]
fn segmented_download_requires_each_exact_frame_echo_and_server_ack() {
    let plan = write_plan(0x2002, "0x123456789ABCDEF0");
    let mut fixture = Fixture::write(plan);
    let init = fixture.dispatch(0);
    assert_eq!(init.frame.data(), &[0x21, 2, 0x20, 0, 8, 0, 0, 0]);
    fixture.report(init, Ok(()), 1).unwrap();
    fixture.echo(init, 11, 100, 2).unwrap();
    fixture
        .response([0x60, 2, 0x20, 0, 0, 0, 0, 0], 12, 200, 3)
        .unwrap();

    let first = fixture.dispatch(4);
    assert_eq!(
        first.frame.data(),
        &[0, 0xf0, 0xde, 0xbc, 0x9a, 0x78, 0x56, 0x34]
    );
    fixture.report(first, Ok(()), 5).unwrap();
    fixture.echo(first, 13, 300, 6).unwrap();
    fixture
        .response([0x20, 0, 0, 0, 0, 0, 0, 0], 14, 400, 7)
        .unwrap();

    let last = fixture.dispatch(8);
    assert_eq!(last.frame.data(), &[0x1d, 0x12, 0, 0, 0, 0, 0, 0]);
    fixture.echo(last, 15, 500, 9).unwrap();
    fixture
        .response([0x30, 0, 0, 0, 0, 0, 0, 0], 16, 600, 10)
        .unwrap();
    assert_eq!(fixture.scheduler.pending_requests(), 1);
    fixture.report(last, Ok(()), 11).unwrap();
    fixture.verify(16, 12).unwrap();
    assert!(
        matches!(fixture.read.state(), State::Acknowledged { completion, .. } if completion.size == Some(8))
    );
}

#[test]
fn write_revocation_abort_and_lost_ack_never_show_success() {
    let plan = write_plan(0x2000, "42");
    let mut fixture = Fixture::write(plan);
    let sent = fixture.dispatch(0);
    fixture.report(sent, Ok(()), 1).unwrap();
    fixture.permission = Permission::ReadOnly;
    assert_eq!(fixture.echo(sent, 11, 100, 2), Err(Error::ContextChanged));
    assert_eq!(fixture.scheduler.pending_requests(), 0);

    let mut fixture = Fixture::write(plan);
    let sent = fixture.dispatch(0);
    fixture.report(sent, Ok(()), 1).unwrap();
    fixture.echo(sent, 11, 100, 2).unwrap();
    assert!(fixture
        .response([0x80, 0, 0x20, 0, 0x30, 0, 9, 6], 12, 200, 3)
        .is_err());
    assert!(matches!(fixture.read.state(), State::Failed(_)));

    let mut fixture = Fixture::write(plan);
    let sent = fixture.dispatch(0);
    fixture.report(sent, Ok(()), 1).unwrap();
    fixture.echo(sent, 11, 100, 2).unwrap();
    assert!(fixture
        .read
        .drive(
            permitted(config().endpoint, &fixture.auth, Permission::ReadWrite),
            &mut fixture.scheduler,
            ms(23),
        )
        .is_err());
    assert!(matches!(fixture.read.state(), State::Failed(_)));
}

#[test]
fn download_candidate_is_invalidated_by_late_capture_loss() {
    let mut fixture = Fixture::write(write_plan(0x2000, "42"));
    let sent = fixture.dispatch(0);
    fixture.report(sent, Ok(()), 1).unwrap();
    fixture.echo(sent, 11, 100, 2).unwrap();
    fixture
        .response([0x60, 0, 0x20, 0, 0, 0, 0, 0], 12, 200, 3)
        .unwrap();
    assert!(matches!(fixture.read.state(), State::AwaitingDrain(_)));
    fixture.read.note_loss(&mut fixture.scheduler);
    assert_eq!(fixture.read.state(), State::Failed(Error::CaptureLoss));
    assert!(fixture.read.final_echo().is_none());
}
