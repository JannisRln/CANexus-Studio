//! Exercise the real shared scheduler, client and virtual SDO server together.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{
        sdo::{
            client::{self, Authorization, Config, Endpoint, Permission, Request},
            scheduler::{Dispatch, Drive, Error, Live, Owner, Receive, Report, Status},
            virtual_node::{self, Access, Fixture, Length, Node},
            Object,
        },
        Heartbeat, NodeId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{TargetKind, TxAuthorization, TxConfig, TxFailure, TxJobSpec, TxScheduler},
    SourceId,
};
use std::time::Duration;

const SOURCE: SourceId = SourceId::new(1);
const CHANNEL: ChannelId = ChannelId::new(0);
const OBJECT: Object = Object {
    index: 0x2000,
    subindex: 0,
};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn config() -> Config {
    Config {
        endpoint: Endpoint {
            source: SOURCE,
            channel: CHANNEL,
            node: NodeId::new(3).unwrap(),
            generation: 7,
        },
        max_payload: 64,
        confirmation_timeout: ms(10),
        response_timeout: ms(20),
        transfer_timeout: ms(200),
    }
}

fn live(tx: &TxAuthorization) -> Live<'_> {
    Live {
        device: Authorization {
            endpoint: config().endpoint,
            permission: Permission::ReadWrite,
            state: Some(Heartbeat::PreOperational),
        },
        revision: 1,
        transmit: tx,
    }
}

fn scheduler(kind: TargetKind) -> TxScheduler {
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler.register_channel(CHANNEL, kind).unwrap();
    scheduler
}

fn frame(id: u16, bytes: &[u8]) -> CanFrame {
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        bytes.len() as u8,
        bytes,
    )
    .unwrap()
}

fn observed(sequence: u64, value: CanFrame) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: CHANNEL,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value,
    }
}

fn reply(sequence: u64) -> Observed<CanFrame> {
    observed(sequence, frame(0x583, &[0x43, 0, 0x20, 0, 42, 0, 0, 0]))
}

fn node(initial: &[u8]) -> Node {
    let mut server = Node::new(
        virtual_node::Config {
            node: config().endpoint.node,
            max_objects: 1,
            max_bytes: 256,
            max_transfer: 64,
            heartbeat_period: ms(100),
            sdo_timeout: ms(30),
        },
        &[Fixture {
            object: OBJECT,
            initial,
            access: Access::ReadWrite,
            length: Length::Variable(64),
        }],
        Duration::ZERO,
    )
    .unwrap();
    assert!(server.poll_heartbeat(Duration::ZERO).unwrap().is_some());
    server
}

#[test]
fn segmented_read_and_write_use_real_scheduler_confirmations() {
    let tx = TxAuthorization::new([CHANNEL]);
    let mut scheduler = scheduler(TargetKind::Virtual);
    let mut server = node(&[1, 2]);
    let bytes = [0xA5; 17];
    let mut tick = 0;
    for request in [Request::Download(&bytes), Request::Upload] {
        let mut cfg = config();
        cfg.endpoint.generation += tick;
        let mut context = live(&tx);
        context.device.endpoint = cfg.endpoint;
        let mut owner = Owner::new(cfg, OBJECT, request, context, &scheduler, ms(tick)).unwrap();
        loop {
            tick += 1;
            let Drive::Queued(job) = owner.drive(context, &mut scheduler, ms(tick)).unwrap() else {
                panic!("expected queued proposal")
            };
            assert_eq!(owner.status(), Status::Queued);
            let request = scheduler.poll(ms(tick)).unwrap().pop().unwrap();
            assert_eq!(request.job, job);
            assert_eq!(
                owner.dispatch(&request, context, &mut scheduler, ms(tick)),
                Ok(Dispatch::Authorized)
            );
            assert_eq!(owner.status(), Status::AwaitingConfirmation);
            let response = server.receive(&request.frame, ms(tick)).unwrap().unwrap();
            tick += 1;
            let observation = observed(tick, response);
            // Real transports can deliver RX before the adapter confirmation.
            assert_eq!(
                owner.receive(
                    cfg.endpoint.generation,
                    &observation,
                    context,
                    &mut scheduler,
                    ms(tick)
                ),
                Ok(Receive::Buffered)
            );
            assert!(owner.uploaded().is_none());
            tick += 1;
            let Report::Confirmed(result) = owner
                .report(
                    request.request,
                    Ok(TimestampOrigin::Synthetic),
                    context,
                    &mut scheduler,
                    ms(tick),
                )
                .unwrap()
            else {
                panic!("expected report")
            };
            match result {
                Receive::Progress => assert_eq!(owner.status(), Status::Ready),
                Receive::Complete(done) => {
                    assert_eq!(done.response.event, observation.id);
                    assert_eq!(done.response.timestamp, observation.timestamp);
                    assert_eq!(done.size, Some(bytes.len()));
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        if request == Request::Upload {
            assert_eq!(owner.uploaded().unwrap().1, bytes);
        }
        assert_eq!(server.value(OBJECT), Some(bytes.as_slice()));
    }
}

#[test]
fn physical_permission_is_checked_at_admission_and_again_at_dispatch() {
    let denied = TxAuthorization::new([CHANNEL]);
    let allowed = TxAuthorization::new([CHANNEL]).with_allow_physical(true);
    let mut scheduler = scheduler(TargetKind::Physical);
    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&denied),
        &scheduler,
        ms(0),
    )
    .unwrap();
    assert!(matches!(
        owner.drive(live(&denied), &mut scheduler, ms(0)),
        Err(Error::Scheduler(_))
    ));
    assert!(scheduler.poll(ms(0)).unwrap().is_empty());

    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&allowed),
        &scheduler,
        ms(0),
    )
    .unwrap();
    owner.drive(live(&allowed), &mut scheduler, ms(0)).unwrap();
    let request = scheduler.poll(ms(0)).unwrap().pop().unwrap();
    assert_eq!(
        owner.dispatch(&request, live(&denied), &mut scheduler, ms(0)),
        Err(Error::ContextChanged)
    );
    assert!(!scheduler.has_job_work(request.job));
    assert_eq!(
        owner.report(
            request.request,
            Ok(TimestampOrigin::Host),
            live(&allowed),
            &mut scheduler,
            ms(1)
        ),
        Ok(Report::Unrelated)
    );
    assert!(owner.uploaded().is_none());
}

#[test]
fn reserved_ids_are_withdrawn_without_affecting_unrelated_jobs() {
    let tx = TxAuthorization::new([CHANNEL]);
    let mut scheduler = scheduler(TargetKind::Virtual);
    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(0),
    )
    .unwrap();
    let foreign = scheduler
        .start(
            TxJobSpec::OneShot {
                channel: CHANNEL,
                frame: frame(0x583, &[0; 8]),
            },
            &tx,
            ms(0),
        )
        .unwrap();
    let unrelated = scheduler
        .start(
            TxJobSpec::OneShot {
                channel: CHANNEL,
                frame: frame(0x123, &[1]),
            },
            &tx,
            ms(0),
        )
        .unwrap();
    for request in scheduler.poll(ms(0)).unwrap() {
        let result = owner.dispatch(&request, live(&tx), &mut scheduler, ms(0));
        if request.job == foreign {
            assert_eq!(result, Err(Error::ReservedRoute));
            assert!(!scheduler.has_job_work(foreign));
        } else {
            assert_eq!(request.job, unrelated);
            assert_eq!(result, Ok(Dispatch::Unrelated));
            assert!(scheduler.has_job_work(unrelated));
            scheduler
                .confirm(request.request, ms(0), TimestampOrigin::Synthetic)
                .unwrap();
        }
    }
    assert_eq!(owner.status(), Status::Ready);
}

#[test]
fn wrong_route_epoch_and_direction_are_ignored_and_early_reply_is_bounded() {
    let tx = TxAuthorization::new([CHANNEL]);
    let mut scheduler = scheduler(TargetKind::Virtual);
    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(0),
    )
    .unwrap();
    owner.drive(live(&tx), &mut scheduler, ms(0)).unwrap();
    let request = scheduler.poll(ms(0)).unwrap().pop().unwrap();
    owner
        .dispatch(&request, live(&tx), &mut scheduler, ms(0))
        .unwrap();
    let mut wrong = reply(1);
    wrong.id.source = SourceId::new(2);
    assert_eq!(
        owner.receive(7, &wrong, live(&tx), &mut scheduler, ms(1)),
        Ok(Receive::Ignored)
    );
    let mut wrong = reply(1);
    wrong.channel = ChannelId::new(1);
    assert_eq!(
        owner.receive(7, &wrong, live(&tx), &mut scheduler, ms(1)),
        Ok(Receive::Ignored)
    );
    let mut wrong = reply(1);
    wrong.direction = EventDirection::Tx;
    assert_eq!(
        owner.receive(7, &wrong, live(&tx), &mut scheduler, ms(1)),
        Ok(Receive::Ignored)
    );
    assert_eq!(
        owner.receive(6, &reply(1), live(&tx), &mut scheduler, ms(1)),
        Ok(Receive::Ignored)
    );
    assert_eq!(
        owner.receive(7, &reply(1), live(&tx), &mut scheduler, ms(1)),
        Ok(Receive::Buffered)
    );
    assert_eq!(
        owner.receive(7, &reply(2), live(&tx), &mut scheduler, ms(2)),
        Err(Error::DuplicateEarlyResponse)
    );
    assert!(!scheduler.has_job_work(request.job));
    assert!(owner.uploaded().is_none());
}

#[test]
fn response_before_dispatch_is_not_reused_and_adapter_failure_is_terminal() {
    let tx = TxAuthorization::new([CHANNEL]);
    let mut scheduler = scheduler(TargetKind::Virtual);
    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(0),
    )
    .unwrap();
    let Drive::Queued(job) = owner.drive(live(&tx), &mut scheduler, ms(0)).unwrap() else {
        panic!("expected job")
    };
    assert_eq!(
        owner.receive(7, &reply(1), live(&tx), &mut scheduler, ms(1)),
        Err(Error::UnexpectedResponse)
    );
    assert!(!scheduler.has_job_work(job));

    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(2),
    )
    .unwrap();
    owner.drive(live(&tx), &mut scheduler, ms(2)).unwrap();
    let request = scheduler.poll(ms(2)).unwrap().pop().unwrap();
    owner
        .dispatch(&request, live(&tx), &mut scheduler, ms(2))
        .unwrap();
    owner
        .receive(7, &reply(2), live(&tx), &mut scheduler, ms(3))
        .unwrap();
    assert_eq!(
        owner.report(
            request.request,
            Err(TxFailure::Disconnected),
            live(&tx),
            &mut scheduler,
            ms(4)
        ),
        Err(Error::Adapter(TxFailure::Disconnected))
    );
    assert_eq!(
        owner.status(),
        Status::Failed(Error::Adapter(TxFailure::Disconnected))
    );
    assert!(owner.uploaded().is_none());
}

#[test]
fn inclusive_deadline_loss_restart_and_global_stop_invalidate_work() {
    let tx = TxAuthorization::new([CHANNEL]);
    let mut scheduler = scheduler(TargetKind::Virtual);
    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(0),
    )
    .unwrap();
    let Drive::Queued(job) = owner.drive(live(&tx), &mut scheduler, ms(0)).unwrap() else {
        panic!("expected job")
    };
    assert_eq!(owner.next_deadline(), Some(ms(10)));
    assert_eq!(
        owner.drive(live(&tx), &mut scheduler, ms(10)),
        Err(Error::Client(client::Error::ConfirmationTimeout))
    );
    assert!(!scheduler.has_job_work(job));

    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(10),
    )
    .unwrap();
    owner.drive(live(&tx), &mut scheduler, ms(10)).unwrap();
    let request = scheduler.poll(ms(10)).unwrap().pop().unwrap();
    owner
        .dispatch(&request, live(&tx), &mut scheduler, ms(10))
        .unwrap();
    owner
        .report(
            request.request,
            Ok(TimestampOrigin::Synthetic),
            live(&tx),
            &mut scheduler,
            ms(11),
        )
        .unwrap();
    assert_eq!(owner.next_deadline(), Some(ms(31)));
    assert_eq!(
        owner.drive(live(&tx), &mut scheduler, ms(31)),
        Err(Error::Client(client::Error::ResponseTimeout))
    );

    for mode in 0..3 {
        let mut owner = Owner::new(
            config(),
            OBJECT,
            Request::Upload,
            live(&tx),
            &scheduler,
            ms(32),
        )
        .unwrap();
        let Drive::Queued(job) = owner.drive(live(&tx), &mut scheduler, ms(32)).unwrap() else {
            panic!("expected job")
        };
        match mode {
            0 => {
                owner.note_loss(&mut scheduler);
                assert_eq!(
                    owner.status(),
                    Status::Failed(Error::Client(client::Error::CaptureLoss))
                );
            }
            1 => {
                let boot = observed(1, frame(0x703, &[0]));
                assert_eq!(
                    owner.receive(7, &boot, live(&tx), &mut scheduler, ms(32)),
                    Err(Error::Client(client::Error::ServerRestarted))
                );
            }
            _ => {
                scheduler.stop_all();
                assert_eq!(
                    owner.drive(live(&tx), &mut scheduler, ms(32)),
                    Err(Error::SchedulerLost)
                );
            }
        }
        assert!(!scheduler.has_job_work(job));
        assert!(owner.uploaded().is_none());
    }
}

#[test]
fn revision_change_after_confirmation_never_yields_success() {
    let tx = TxAuthorization::new([CHANNEL]);
    let mut scheduler = scheduler(TargetKind::Virtual);
    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(0),
    )
    .unwrap();
    owner.drive(live(&tx), &mut scheduler, ms(0)).unwrap();
    let request = scheduler.poll(ms(0)).unwrap().pop().unwrap();
    owner
        .dispatch(&request, live(&tx), &mut scheduler, ms(0))
        .unwrap();
    owner
        .report(
            request.request,
            Ok(TimestampOrigin::Synthetic),
            live(&tx),
            &mut scheduler,
            ms(1),
        )
        .unwrap();
    let mut changed = live(&tx);
    changed.revision += 1;
    assert_eq!(
        owner.receive(7, &reply(2), changed, &mut scheduler, ms(2)),
        Err(Error::ContextChanged)
    );
    assert!(owner.uploaded().is_none());
}

#[test]
fn permission_upgrade_and_modified_scheduler_request_fail_closed() {
    let tx = TxAuthorization::new([CHANNEL]);
    let upgraded = TxAuthorization::new([CHANNEL]).with_allow_physical(true);
    let mut scheduler = scheduler(TargetKind::Virtual);
    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(0),
    )
    .unwrap();
    assert_eq!(
        owner.drive(live(&upgraded), &mut scheduler, ms(0)),
        Err(Error::ContextChanged)
    );
    assert!(scheduler.poll(ms(0)).unwrap().is_empty());

    let mut owner = Owner::new(
        config(),
        OBJECT,
        Request::Upload,
        live(&tx),
        &scheduler,
        ms(1),
    )
    .unwrap();
    owner.drive(live(&tx), &mut scheduler, ms(1)).unwrap();
    let mut request = scheduler.poll(ms(1)).unwrap().pop().unwrap();
    request.frame = frame(0x603, &[0; 8]);
    assert_eq!(
        owner.dispatch(&request, live(&tx), &mut scheduler, ms(1)),
        Err(Error::UnexpectedDispatch)
    );
    assert!(!scheduler.has_job_work(request.job));
    assert!(owner.uploaded().is_none());
}
