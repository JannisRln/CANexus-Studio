//! Multi-node integration on the real central scheduler.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{
        sdo::{
            client::{self, Authorization, Config, Endpoint, Permission, Request},
            scheduler::{
                host::{Error, Host, Routed, MAX_ROUTES},
                Dispatch, Drive, Error as OwnerError, Live, Receive, Report, Status,
            },
            Object,
        },
        Heartbeat, NodeId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{TargetKind, TxAuthorization, TxConfig, TxJobSpec, TxScheduler},
    SourceId,
};
use std::time::Duration;

const OBJECT: Object = Object {
    index: 0x2000,
    subindex: 0,
};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn config(node: u8, channel: u32, generation: u64) -> Config {
    Config {
        endpoint: Endpoint {
            source: SourceId::new(1),
            channel: ChannelId::new(channel),
            node: NodeId::new(node).unwrap(),
            generation,
        },
        max_payload: 64,
        confirmation_timeout: ms(10),
        response_timeout: ms(20),
        transfer_timeout: ms(100),
    }
}

fn live(endpoint: Endpoint, tx: &TxAuthorization) -> Live<'_> {
    Live {
        device: Authorization {
            endpoint,
            permission: Permission::ReadWrite,
            state: Some(Heartbeat::PreOperational),
        },
        revision: 1,
        transmit: tx,
    }
}

fn setup() -> (TxScheduler, TxAuthorization) {
    let channels = [ChannelId::new(0), ChannelId::new(1)];
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    for channel in channels {
        scheduler
            .register_channel(channel, TargetKind::Virtual)
            .unwrap();
    }
    (scheduler, TxAuthorization::new(channels))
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

fn reply(endpoint: Endpoint, sequence: u64, value: u8) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: endpoint.source,
            sequence,
        },
        channel: endpoint.channel,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: frame(
            0x580 + u16::from(endpoint.node.get()),
            &[0x4f, 0, 0x20, 0, value, 0, 0, 0],
        ),
    }
}

fn register(host: &mut Host<'_>, cfg: Config, scheduler: &TxScheduler, tx: &TxAuthorization) {
    host.register(
        cfg,
        OBJECT,
        Request::Upload,
        live(cfg.endpoint, tx),
        scheduler,
        ms(0),
    )
    .unwrap();
}

#[test]
fn two_routes_finish_independently_with_out_of_order_adapter_reports() {
    let (mut scheduler, tx) = setup();
    let mut host = Host::new(2, 128).unwrap();
    let a = config(3, 0, 7);
    let b = config(4, 0, 8);
    register(&mut host, a, &scheduler, &tx);
    register(&mut host, b, &scheduler, &tx);
    let mut queued = 0;
    host.drive(
        |ep| Some(live(ep, &tx)),
        |_, result| {
            assert!(matches!(result, Ok(Drive::Queued(_))));
            queued += 1;
        },
        &mut scheduler,
        ms(0),
    );
    assert_eq!(queued, 2);
    let requests = scheduler.poll(ms(0)).unwrap();
    for request in &requests {
        let endpoint = if request.frame.id().raw() == 0x603 {
            a.endpoint
        } else {
            b.endpoint
        };
        assert_eq!(
            host.dispatch(request, |ep| Some(live(ep, &tx)), &mut scheduler, ms(0))
                .unwrap(),
            Routed::Endpoint {
                endpoint,
                result: Dispatch::Authorized
            }
        );
    }
    assert_eq!(
        host.receive(
            7,
            &reply(b.endpoint, 1, 21),
            |ep| Some(live(ep, &tx)),
            &mut scheduler,
            ms(1)
        )
        .unwrap(),
        Routed::Unrelated
    );
    for (endpoint, sequence, value) in [(b.endpoint, 2, 22), (a.endpoint, 3, 11)] {
        assert_eq!(
            host.receive(
                endpoint.generation,
                &reply(endpoint, sequence, value),
                |ep| Some(live(ep, &tx)),
                &mut scheduler,
                ms(1)
            )
            .unwrap(),
            Routed::Endpoint {
                endpoint,
                result: Receive::Buffered
            }
        );
        assert!(host.uploaded(endpoint).is_none());
    }
    for request in requests.into_iter().rev() {
        let result = host
            .report(
                request.request,
                Ok(TimestampOrigin::Synthetic),
                |ep| Some(live(ep, &tx)),
                &mut scheduler,
                ms(2),
            )
            .unwrap();
        assert!(matches!(
            result,
            Routed::Endpoint {
                result: Report::Confirmed(Receive::Complete(_)),
                ..
            }
        ));
    }
    assert_eq!(host.uploaded(a.endpoint).unwrap().1, [11]);
    assert_eq!(host.uploaded(b.endpoint).unwrap().1, [22]);
    assert!(host.next_deadline().is_none());
}

#[test]
fn route_and_payload_budgets_are_enforced_and_terminal_routes_stay_reserved() {
    let (mut scheduler, tx) = setup();
    assert!(Host::new(MAX_ROUTES + 1, 128).is_err());
    let mut host = Host::new(3, 64).unwrap();
    let a = config(3, 0, 7);
    register(&mut host, a, &scheduler, &tx);
    let mut conflict = config(3, 0, 8);
    conflict.endpoint.source = SourceId::new(2);
    assert_eq!(
        host.register(
            conflict,
            OBJECT,
            Request::Upload,
            live(conflict.endpoint, &tx),
            &scheduler,
            ms(0)
        )
        .unwrap_err()
        .error,
        Error::RouteConflict(a.endpoint)
    );
    let b = config(3, 1, 9);
    assert_eq!(
        host.register(
            b,
            OBJECT,
            Request::Upload,
            live(b.endpoint, &tx),
            &scheduler,
            ms(0)
        )
        .unwrap_err()
        .error,
        Error::Capacity
    );
    host.cancel(a.endpoint, &mut scheduler).unwrap();
    assert_eq!(host.len(), 1);
    assert_eq!(host.reserved_bytes(), 64);
    assert!(host.reserves(a.endpoint.channel, CanId::standard(0x603).unwrap()));
    assert_eq!(
        host.register(
            conflict,
            OBJECT,
            Request::Upload,
            live(conflict.endpoint, &tx),
            &scheduler,
            ms(0)
        )
        .unwrap_err()
        .error,
        Error::RouteConflict(a.endpoint)
    );
}

#[test]
fn missing_context_and_route_loss_do_not_cancel_other_nodes() {
    let (mut scheduler, tx) = setup();
    let mut host = Host::new(2, 128).unwrap();
    let a = config(3, 0, 7);
    let b = config(3, 1, 8);
    register(&mut host, a, &scheduler, &tx);
    register(&mut host, b, &scheduler, &tx);
    host.drive(
        |ep| Some(live(ep, &tx)),
        |_, result| {
            result.unwrap();
        },
        &mut scheduler,
        ms(0),
    );
    let requests = scheduler.poll(ms(0)).unwrap();
    for request in &requests {
        if request.channel == a.endpoint.channel {
            let error = host
                .dispatch(request, |_| None, &mut scheduler, ms(0))
                .unwrap_err();
            assert_eq!(error.endpoint, a.endpoint);
            assert_eq!(error.error, Error::MissingContext);
            assert!(!scheduler.has_job_work(request.job));
        } else {
            host.dispatch(request, |ep| Some(live(ep, &tx)), &mut scheduler, ms(0))
                .unwrap();
            assert!(scheduler.has_job_work(request.job));
        }
    }
    assert_eq!(
        host.status(a.endpoint),
        Some(Status::Failed(OwnerError::Client(client::Error::Cancelled)))
    );
    assert_eq!(host.status(b.endpoint), Some(Status::AwaitingConfirmation));
    host.note_loss(a.endpoint.source, a.endpoint.channel, &mut scheduler);
    assert_eq!(host.status(b.endpoint), Some(Status::AwaitingConfirmation));
    host.note_loss(b.endpoint.source, b.endpoint.channel, &mut scheduler);
    assert_eq!(
        host.status(b.endpoint),
        Some(Status::Failed(OwnerError::Client(
            client::Error::CaptureLoss
        )))
    );
    assert!(requests
        .iter()
        .all(|request| !scheduler.has_job_work(request.job)));
}

#[test]
fn generic_reserved_frame_is_withdrawn_but_other_channel_is_unrelated() {
    let (mut scheduler, tx) = setup();
    let mut host = Host::new(1, 64).unwrap();
    let a = config(3, 0, 7);
    register(&mut host, a, &scheduler, &tx);
    for channel in [ChannelId::new(0), ChannelId::new(1)] {
        let job = scheduler
            .start(
                TxJobSpec::OneShot {
                    channel,
                    frame: frame(0x583, &[0; 8]),
                },
                &tx,
                ms(0),
            )
            .unwrap();
        let request = scheduler.poll(ms(0)).unwrap().pop().unwrap();
        let result = host.dispatch(
            &request,
            |_| panic!("foreign job must not request device authorization"),
            &mut scheduler,
            ms(0),
        );
        if channel == a.endpoint.channel {
            assert_eq!(
                result.unwrap_err().error,
                Error::Owner(OwnerError::ReservedRoute)
            );
            assert!(!scheduler.has_job_work(job));
        } else {
            assert_eq!(result.unwrap(), Routed::Unrelated);
            scheduler
                .confirm(request.request, ms(0), TimestampOrigin::Synthetic)
                .unwrap();
        }
    }
    assert_eq!(host.status(a.endpoint), Some(Status::Ready));
}

#[test]
fn owned_download_survives_command_buffer_release_and_fenced_route_replacement() {
    let (mut scheduler, tx) = setup();
    let mut host: Host<'static> = Host::new(1, 64).unwrap();
    let first = config(3, 0, 7);
    let mut input = vec![42, 43, 44];
    host.register_owned(
        first,
        OBJECT,
        Request::Download(&input),
        live(first.endpoint, &tx),
        &scheduler,
        ms(0),
    )
    .unwrap();
    input.fill(0);
    drop(input);
    let next = config(3, 0, 8);
    assert_eq!(
        host.replace_drained_owned(
            first.endpoint,
            next,
            OBJECT,
            Request::Upload,
            live(next.endpoint, &tx),
            &scheduler,
            ms(0)
        )
        .unwrap_err()
        .error,
        Error::RouteStillActive
    );
    host.drive(
        |ep| Some(live(ep, &tx)),
        |_, result| {
            result.unwrap();
        },
        &mut scheduler,
        ms(0),
    );
    let request = scheduler.poll(ms(0)).unwrap().pop().unwrap();
    assert_eq!(&request.frame.data()[4..7], &[42, 43, 44]);
    host.dispatch(&request, |ep| Some(live(ep, &tx)), &mut scheduler, ms(0))
        .unwrap();
    host.report(
        request.request,
        Ok(TimestampOrigin::Synthetic),
        |ep| Some(live(ep, &tx)),
        &mut scheduler,
        ms(1),
    )
    .unwrap();
    let mut response = reply(first.endpoint, 1, 0);
    response.value = frame(0x583, &[0x60, 0, 0x20, 0, 0, 0, 0, 0]);
    assert!(matches!(
        host.receive(
            7,
            &response,
            |ep| Some(live(ep, &tx)),
            &mut scheduler,
            ms(2)
        )
        .unwrap(),
        Routed::Endpoint {
            result: Receive::Complete(_),
            ..
        }
    ));

    assert_eq!(
        host.replace_drained_owned(
            first.endpoint,
            first,
            OBJECT,
            Request::Upload,
            live(first.endpoint, &tx),
            &scheduler,
            ms(2)
        )
        .unwrap_err()
        .error,
        Error::InvalidReplacement
    );
    let mut oversized = next;
    oversized.max_payload = 65;
    assert_eq!(
        host.replace_drained_owned(
            first.endpoint,
            oversized,
            OBJECT,
            Request::Upload,
            live(next.endpoint, &tx),
            &scheduler,
            ms(2)
        )
        .unwrap_err()
        .error,
        Error::Capacity
    );
    assert!(matches!(
        host.status(first.endpoint),
        Some(Status::Complete(_))
    ));
    host.replace_drained_owned(
        first.endpoint,
        next,
        OBJECT,
        Request::Upload,
        live(next.endpoint, &tx),
        &scheduler,
        ms(2),
    )
    .unwrap();
    assert_eq!(host.len(), 1);
    assert_eq!(host.reserved_bytes(), 64);
    assert_eq!(host.status(first.endpoint), None);
    assert_eq!(
        host.receive(
            7,
            &reply(first.endpoint, 2, 99),
            |_| panic!("old epoch must not obtain authorization"),
            &mut scheduler,
            ms(2)
        )
        .unwrap(),
        Routed::Unrelated
    );
    host.drive(
        |ep| Some(live(ep, &tx)),
        |_, result| {
            result.unwrap();
        },
        &mut scheduler,
        ms(3),
    );
    let request = scheduler.poll(ms(3)).unwrap().pop().unwrap();
    host.dispatch(&request, |ep| Some(live(ep, &tx)), &mut scheduler, ms(3))
        .unwrap();
    host.report(
        request.request,
        Ok(TimestampOrigin::Synthetic),
        |ep| Some(live(ep, &tx)),
        &mut scheduler,
        ms(4),
    )
    .unwrap();
    assert!(matches!(
        host.receive(
            8,
            &reply(next.endpoint, 3, 42),
            |ep| Some(live(ep, &tx)),
            &mut scheduler,
            ms(5)
        )
        .unwrap(),
        Routed::Endpoint {
            result: Receive::Complete(_),
            ..
        }
    ));
    assert_eq!(host.uploaded(next.endpoint).unwrap().1, [42]);
}
