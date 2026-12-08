//! Exercise live read selection and completion using the real SDO host and TX scheduler.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{
        dictionary::{Address, DataType, Value, ValueError, Width},
        eds::{Description, Format, Limits},
        sdo::{
            client::{self, Authorization, Config, Endpoint, Permission},
            scheduler::{
                host::{Failure, Host, Routed},
                Dispatch, Drive, Error as OwnerError, Live, Receive, Report, Status,
            },
        },
        tools::{
            live_read::{
                Interpretation, PlanError, ReadOperation, ReadPlan, ReadState, StartError,
            },
            observation,
        },
        Heartbeat, NodeId,
    },
    event::ChannelId,
    time::TimestampOrigin,
    transmit::{TargetKind, TxAuthorization, TxConfig, TxRequest, TxScheduler},
    SourceId,
};
use std::time::Duration;

const EDS: &str = include_str!("fixtures/virtual_canopen.eds");

fn description(node: Option<NodeId>) -> Description {
    Description::parse(EDS.as_bytes(), Format::Eds, node, Limits::default()).unwrap()
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn live(endpoint: Endpoint, tx: &TxAuthorization) -> Live<'_> {
    Live {
        device: Authorization {
            endpoint,
            permission: Permission::ReadOnly,
            state: Some(Heartbeat::PreOperational),
        },
        revision: 1,
        transmit: tx,
    }
}

struct Fixture {
    config: Config,
    tx: TxAuthorization,
    scheduler: TxScheduler,
    host: Host<'static>,
    sequence: u64,
}

impl Fixture {
    fn new(target: TargetKind) -> Self {
        let endpoint = Endpoint {
            source: SourceId::new(1),
            channel: ChannelId::new(1),
            node: NodeId::new(3).unwrap(),
            generation: 1,
        };
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(endpoint.channel, target)
            .unwrap();
        Self {
            config: Config {
                endpoint,
                max_payload: 64,
                confirmation_timeout: ms(10),
                response_timeout: ms(20),
                transfer_timeout: ms(100),
            },
            tx: TxAuthorization::new([endpoint.channel]),
            scheduler,
            host: Host::new(2, 128).unwrap(),
            sequence: 0,
        }
    }

    fn plan(&self, index: u16) -> ReadPlan {
        ReadPlan::described(
            self.config.endpoint,
            &description(None),
            Address::new(index, 0),
        )
        .unwrap()
    }

    fn start(&mut self, plan: ReadPlan) -> ReadOperation {
        plan.start(
            self.config,
            live(self.config.endpoint, &self.tx),
            &mut self.host,
            &self.scheduler,
            Duration::ZERO,
        )
        .unwrap()
    }

    fn dispatch(&mut self, now: u64) -> TxRequest {
        self.host.drive(
            |ep| Some(live(ep, &self.tx)),
            |_, result| assert!(matches!(result, Ok(Drive::Queued(_)))),
            &mut self.scheduler,
            ms(now),
        );
        let mut requests = self.scheduler.poll(ms(now)).unwrap();
        assert_eq!(requests.len(), 1);
        let request = requests.pop().unwrap();
        assert_eq!(
            self.host
                .dispatch(
                    &request,
                    |ep| Some(live(ep, &self.tx)),
                    &mut self.scheduler,
                    ms(now),
                )
                .unwrap(),
            Routed::Endpoint {
                endpoint: self.config.endpoint,
                result: Dispatch::Authorized,
            }
        );
        assert_eq!(request.channel, self.config.endpoint.channel);
        assert_eq!(request.frame.id().raw(), 0x603);
        request
    }

    fn confirm(&mut self, request: TxRequest, now: u64) {
        assert!(matches!(
            self.host
                .report(
                    request.request,
                    Ok(TimestampOrigin::Synthetic),
                    |ep| Some(live(ep, &self.tx)),
                    &mut self.scheduler,
                    ms(now),
                )
                .unwrap(),
            Routed::Endpoint {
                result: Report::Confirmed(_),
                ..
            }
        ));
    }

    fn receive(&mut self, data: [u8; 8], now: u64) -> Result<Routed<Receive>, Failure> {
        self.sequence += 1;
        let frame = CanFrame::new(
            CanId::standard(0x583).unwrap(),
            CanFrameFlags::CLASSIC,
            8,
            &data,
        )
        .unwrap();
        let event = observation(frame, self.sequence);
        self.host.receive(
            self.config.endpoint.generation,
            &event,
            |ep| Some(live(ep, &self.tx)),
            &mut self.scheduler,
            ms(now),
        )
    }

    fn exchange(&mut self, now: u64, response: [u8; 8]) -> TxRequest {
        let request = self.dispatch(now);
        self.confirm(request, now + 1);
        self.receive(response, now + 2).unwrap();
        request
    }
}

#[test]
fn plans_validate_address_access_and_explicit_node_without_requiring_defaults() {
    let fixture = Fixture::new(TargetKind::Virtual);
    let endpoint = fixture.config.endpoint;
    let desc = description(None);
    assert_eq!(
        ReadPlan::raw(endpoint, Address::new(0, 0)),
        Err(PlanError::InvalidAddress)
    );
    let write_only = Address::new(0x2004, 0);
    assert_eq!(
        ReadPlan::described(endpoint, &desc, write_only),
        Err(PlanError::WriteOnly(write_only))
    );
    let absent = Address::new(0x9999, 0);
    assert_eq!(
        ReadPlan::described(endpoint, &desc, absent),
        Err(PlanError::MissingObject(absent))
    );
    assert_eq!(
        ReadPlan::described(
            endpoint,
            &description(NodeId::new(4)),
            Address::new(0x2000, 0),
        ),
        Err(PlanError::NodeMismatch)
    );
    assert_eq!(
        fixture.plan(0x2005).data_type(),
        Some(DataType::Unsigned(Width::Bits8))
    );
    assert_eq!(fixture.plan(0x2006).data_type(), None);
    assert_eq!(fixture.plan(0x2003).endpoint(), endpoint);
    assert_eq!(fixture.plan(0x2003).address(), Address::new(0x2003, 0));
}

#[test]
fn typed_expedited_read_waits_for_actual_confirmation_and_keeps_evidence() {
    let mut fixture = Fixture::new(TargetKind::Virtual);
    let operation = fixture.start(fixture.plan(0x2000));
    assert_eq!(
        operation.state(&fixture.host),
        ReadState::InProgress(Status::Ready)
    );
    assert!(fixture.scheduler.poll(Duration::ZERO).unwrap().is_empty());
    let request = fixture.dispatch(0);
    assert_eq!(request.frame.data(), &[0x40, 0, 0x20, 0, 0, 0, 0, 0]);
    assert!(matches!(
        fixture.receive([0x47, 0, 0x20, 0, 0xd6, 0xff, 0xff, 0], 1),
        Ok(Routed::Endpoint {
            result: Receive::Buffered,
            ..
        })
    ));
    assert_eq!(
        operation.state(&fixture.host),
        ReadState::InProgress(Status::AwaitingConfirmation)
    );
    fixture.confirm(request, 2);
    let ReadState::Complete(result) = operation.state(&fixture.host) else {
        panic!("expected correlated upload");
    };
    // The device response differs from the EDS factory default (-2).
    assert_eq!(result.bytes, &[0xd6, 0xff, 0xff]);
    assert_eq!(
        result.interpretation,
        Interpretation::Scalar(Value::Signed(-42))
    );
    assert_eq!(result.completion.size, Some(3));
    assert_eq!(result.completion.response.event.sequence, 1);
    assert_eq!(
        result.completion.response.event.source,
        fixture.config.endpoint.source
    );
}

#[test]
fn typed_segmented_read_uses_the_same_scheduler_and_preserves_wire_value() {
    let mut fixture = Fixture::new(TargetKind::Virtual);
    let operation = fixture.start(fixture.plan(0x2002));
    let first = fixture.exchange(0, [0x41, 2, 0x20, 0, 8, 0, 0, 0]);
    assert_eq!(first.frame.data()[..4], [0x40, 2, 0x20, 0]);
    let second = fixture.exchange(3, [0, 0xf0, 0xde, 0xbc, 0x9a, 0x78, 0x56, 0x34]);
    assert_eq!(second.frame.data()[0], 0x60);
    assert!(matches!(
        operation.state(&fixture.host),
        ReadState::InProgress(_)
    ));
    let third = fixture.exchange(6, [0x1d, 0x12, 0, 0, 0, 0, 0, 0]);
    assert_eq!(third.frame.data()[0], 0x70);
    let ReadState::Complete(result) = operation.state(&fixture.host) else {
        panic!("expected segmented upload");
    };
    assert_eq!(
        result.bytes,
        &[0xf0, 0xde, 0xbc, 0x9a, 0x78, 0x56, 0x34, 0x12]
    );
    assert_eq!(
        result.interpretation,
        Interpretation::Scalar(Value::Unsigned(0x1234_5678_9abc_def0))
    );
}

#[test]
fn raw_unknown_length_and_invalid_scalar_results_remain_distinct() {
    for (index, response, expected) in [
        (
            0x2006,
            [0x43, 6, 0x20, 0, b'T', b'e', b's', b't'],
            Interpretation::Raw,
        ),
        (
            0x2000,
            [0x42, 0, 0x20, 0, 1, 2, 3, 4],
            Interpretation::UnknownLength,
        ),
        (
            0x2001,
            [0x4f, 1, 0x20, 0, 2, 0, 0, 0],
            Interpretation::InvalidScalar(ValueError::InvalidBoolean(2)),
        ),
        (
            0x2000,
            [0x4f, 0, 0x20, 0, 1, 0, 0, 0],
            Interpretation::InvalidScalar(ValueError::Length {
                expected: 3,
                actual: 1,
            }),
        ),
    ] {
        let mut fixture = Fixture::new(TargetKind::Virtual);
        let operation = fixture.start(fixture.plan(index));
        fixture.exchange(0, response);
        let ReadState::Complete(result) = operation.state(&fixture.host) else {
            panic!("protocol upload must preserve raw evidence");
        };
        assert_eq!(result.interpretation, expected);
        assert!(!result.bytes.is_empty());
    }
    let mut fixture = Fixture::new(TargetKind::Virtual);
    let manual = ReadPlan::raw(fixture.config.endpoint, Address::new(0x3000, 1)).unwrap();
    let operation = fixture.start(manual);
    fixture.exchange(0, [0x4f, 0, 0x30, 1, 42, 0, 0, 0]);
    let ReadState::Complete(result) = operation.state(&fixture.host) else {
        panic!("manual raw upload must not require metadata");
    };
    assert_eq!(result.interpretation, Interpretation::Raw);
    assert_eq!(result.bytes, &[42]);
}

#[test]
fn wrong_endpoint_capacity_and_missing_permissions_cannot_start_transmission() {
    let mut fixture = Fixture::new(TargetKind::Virtual);
    let plan = fixture.plan(0x2002);
    let mut config = fixture.config;
    config.endpoint.generation += 1;
    assert_eq!(
        plan.start(
            config,
            live(config.endpoint, &fixture.tx),
            &mut fixture.host,
            &fixture.scheduler,
            Duration::ZERO,
        )
        .unwrap_err(),
        StartError::EndpointMismatch
    );
    config = fixture.config;
    config.max_payload = 4;
    assert_eq!(
        plan.start(
            config,
            live(config.endpoint, &fixture.tx),
            &mut fixture.host,
            &fixture.scheduler,
            Duration::ZERO,
        )
        .unwrap_err(),
        StartError::InsufficientPayloadCapacity
    );
    let mut denied = live(fixture.config.endpoint, &fixture.tx);
    denied.device.permission = Permission::Denied;
    assert!(matches!(
        plan.start(
            fixture.config,
            denied,
            &mut fixture.host,
            &fixture.scheduler,
            Duration::ZERO,
        ),
        Err(StartError::Host(_))
    ));
    let no_tx = TxAuthorization::new([]);
    assert!(matches!(
        plan.start(
            fixture.config,
            live(fixture.config.endpoint, &no_tx),
            &mut fixture.host,
            &fixture.scheduler,
            Duration::ZERO,
        ),
        Err(StartError::Host(_))
    ));
    assert!(fixture.host.is_empty());
    assert!(fixture.scheduler.poll(Duration::ZERO).unwrap().is_empty());

    let mut physical = Fixture::new(TargetKind::Physical);
    let operation = physical.start(physical.plan(0x2000));
    physical.host.drive(
        |ep| Some(live(ep, &physical.tx)),
        |_, result| assert!(result.is_err()),
        &mut physical.scheduler,
        Duration::ZERO,
    );
    assert!(matches!(
        operation.state(&physical.host),
        ReadState::Failed(OwnerError::Scheduler(_))
    ));
    assert!(physical.scheduler.poll(Duration::ZERO).unwrap().is_empty());
}

#[test]
fn remote_abort_and_central_stop_never_become_completed_reads() {
    let mut fixture = Fixture::new(TargetKind::Virtual);
    let operation = fixture.start(fixture.plan(0x2000));
    let request = fixture.dispatch(0);
    fixture.confirm(request, 1);
    assert!(fixture.receive([0x80, 0, 0x20, 0, 0, 0, 2, 6], 2).is_err());
    assert!(matches!(
        operation.state(&fixture.host),
        ReadState::Failed(OwnerError::Client(client::Error::Abort(_)))
    ));

    let mut fixture = Fixture::new(TargetKind::Virtual);
    let operation = fixture.start(fixture.plan(0x2000));
    let request = fixture.dispatch(0);
    fixture.scheduler.stop_all();
    fixture.host.drive(
        |ep| Some(live(ep, &fixture.tx)),
        |_, result| assert!(result.is_err()),
        &mut fixture.scheduler,
        ms(1),
    );
    assert_eq!(
        operation.state(&fixture.host),
        ReadState::Failed(OwnerError::SchedulerLost)
    );
    assert!(!fixture.scheduler.has_job_work(request.job));
    assert_eq!(
        fixture.receive([0x47, 0, 0x20, 0, 1, 2, 3, 0], 2).unwrap(),
        Routed::Unrelated
    );
}

#[test]
fn drained_virtual_route_replacement_retires_old_operation_generation() {
    let mut fixture = Fixture::new(TargetKind::Virtual);
    let previous = fixture.config.endpoint;
    let old = fixture.start(fixture.plan(0x2000));
    fixture.exchange(0, [0x47, 0, 0x20, 0, 1, 0, 0, 0]);
    assert!(matches!(old.state(&fixture.host), ReadState::Complete(_)));
    // This synthetic transport has no unobserved RX or outstanding adapter
    // work. Real hardware must establish its own fence before replacement.
    assert_eq!(fixture.scheduler.pending_requests(), 0);
    fixture.config.endpoint.generation += 1;
    let next = fixture
        .plan(0x2003)
        .start_after_drain(
            previous,
            fixture.config,
            live(fixture.config.endpoint, &fixture.tx),
            &mut fixture.host,
            &fixture.scheduler,
            ms(3),
        )
        .unwrap();
    assert_eq!(old.state(&fixture.host), ReadState::Missing);
    assert_eq!(fixture.host.len(), 1);
    fixture.exchange(3, [0x4f, 3, 0x20, 0, 9, 0, 0, 0]);
    let ReadState::Complete(result) = next.state(&fixture.host) else {
        panic!("expected second upload");
    };
    assert_eq!(
        result.interpretation,
        Interpretation::Scalar(Value::Unsigned(9))
    );
}

#[test]
fn response_timeout_and_capture_loss_invalidate_pending_reads() {
    let mut fixture = Fixture::new(TargetKind::Virtual);
    let operation = fixture.start(fixture.plan(0x2000));
    let request = fixture.dispatch(0);
    fixture.confirm(request, 1);
    fixture.host.drive(
        |ep| Some(live(ep, &fixture.tx)),
        |_, result| assert!(result.is_err()),
        &mut fixture.scheduler,
        ms(21),
    );
    assert_eq!(
        operation.state(&fixture.host),
        ReadState::Failed(OwnerError::Client(client::Error::ResponseTimeout))
    );
    assert_eq!(
        fixture.receive([0x47, 0, 0x20, 0, 1, 2, 3, 0], 22).unwrap(),
        Routed::Unrelated
    );

    let mut fixture = Fixture::new(TargetKind::Virtual);
    let operation = fixture.start(fixture.plan(0x2000));
    let request = fixture.dispatch(0);
    let endpoint = fixture.config.endpoint;
    fixture
        .host
        .note_loss(endpoint.source, endpoint.channel, &mut fixture.scheduler);
    assert_eq!(
        operation.state(&fixture.host),
        ReadState::Failed(OwnerError::Client(client::Error::CaptureLoss))
    );
    assert!(!fixture.scheduler.has_job_work(request.job));
    assert_eq!(
        fixture
            .host
            .report(
                request.request,
                Ok(TimestampOrigin::Synthetic),
                |ep| Some(live(ep, &fixture.tx)),
                &mut fixture.scheduler,
                ms(1),
            )
            .unwrap(),
        Routed::Unrelated
    );
}
