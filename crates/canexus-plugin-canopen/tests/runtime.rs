//! Shared host integration using real bounded virtual CAN capture queues.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, Command, Origin, Permission, ProjectHandle, Reply, Scope, SessionHandle,
        SERVICE_VERSION,
    },
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{capture::Poll, Error, Handle, Host, Limits, Requirement, CONTRACT_VERSION},
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, SessionConfig,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use canexus_plugin_canopen::{
    canopen::{Message, NodeId, Presence},
    plugin::CanopenConfig,
    runtime::{Live, Notice, MANIFEST},
};

const SOURCE: SourceId = SourceId::new(1);

type Output = Arc<Mutex<Vec<(usize, &'static str, u64)>>>;

fn start(service: &mut AppService, project: ProjectHandle) -> SessionHandle {
    let owner = service
        .connect(
            project,
            Origin::Cli,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
    service
        .grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    let Reply::Started(session) = service
        .dispatch(
            owner,
            SERVICE_VERSION,
            Command::StartCapture {
                project,
                provider: ProviderId::VirtualCan,
            },
        )
        .unwrap()
    else {
        panic!("expected virtual CAN");
    };
    service.disconnect(owner);
    session
}

fn host(session: SessionHandle, output: Output) -> Host<'static> {
    let mut host = Host::new(session.project(), Limits::default()).unwrap();
    let next = AtomicUsize::new(0);
    // The existing factory has no configuration argument. The fixture
    // selects one of two preplanned routes for consecutive instance opens.
    host.register(MANIFEST, move || {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let output = Arc::clone(&output);
        let mut tick = 0;
        Ok(Live::new(
            session,
            CanopenConfig {
                source: SOURCE,
                channel: ChannelId::new(index as u32 + 1),
            },
            move || {
                tick += 1;
                Duration::from_millis(tick)
            },
            move |notice: Notice<'_>| {
                let mut output = output.lock().unwrap();
                match notice {
                    Notice::Observation {
                        event,
                        elapsed,
                        decoded: Ok(Some(Message::Heartbeat(node, _))),
                        network,
                    } => {
                        assert_eq!(node, NodeId::new(1).unwrap());
                        assert_eq!(
                            network.presence(node, elapsed, Duration::from_secs(1)),
                            Ok(Presence::Fresh {
                                age: Duration::ZERO,
                            })
                        );
                        output.push((index, "heartbeat", event.id.sequence));
                    }
                    Notice::Loss { through } => output.push((index, "loss", through)),
                    Notice::Closed => output.push((index, "closed", 0)),
                    _ => {}
                }
            },
        ))
    })
    .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    host
}

fn open(host: &mut Host<'_>, service: &mut AppService, session: SessionHandle) -> Handle {
    host.open_measurement(
        service,
        session,
        Requirement {
            id: MANIFEST.id,
            minimum: MANIFEST.version,
            maximum_exclusive: None,
        },
        CONTRACT_VERSION,
        Duration::from_secs(60),
    )
    .unwrap()
}

fn heartbeat(sequence: u64, channel: u32) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: ChannelId::new(channel),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x701).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[5],
        )
        .unwrap(),
    }
}

#[test]
fn independent_channels_loss_and_measurement_restart() {
    let mut service = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 4).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(128 * 1024),
    );
    let project = service.open_project(&[SOURCE]).unwrap();
    let session = start(&mut service, project);
    let output = Output::default();
    let mut owner = host(session, Arc::clone(&output));
    let a = open(&mut owner, &mut service, session);
    let b = open(&mut owner, &mut service, session);
    assert_ne!(a, b);
    assert!(matches!(
        owner.subscribe_capture(&service, a, session, SOURCE, 1),
        Err(Error::Service(_))
    ));
    for instance in [a, b] {
        owner
            .grant(
                &mut service,
                instance,
                Scope::Session(session),
                Permission::ReceiveCapture(SOURCE),
            )
            .unwrap();
    }
    let feeds = [
        (
            a,
            owner
                .subscribe_capture(&service, a, session, SOURCE, 1)
                .unwrap(),
        ),
        (
            b,
            owner
                .subscribe_capture(&service, b, session, SOURCE, 1)
                .unwrap(),
        ),
    ];
    let StartedProvider::Can(capture) = service.capture(session).unwrap() else {
        panic!("CAN expected");
    };
    let input = capture.input();
    let submit = |sequence, channel| {
        input
            .submit(session.generation(), heartbeat(sequence, channel))
            .unwrap();
    };
    let poll = |owner: &mut Host<'_>| {
        for (instance, feed) in feeds {
            assert_eq!(
                owner.poll_capture(&service, instance, feed),
                Ok(Poll::Delivered { events: 1 })
            );
        }
    };
    submit(0, 1);
    poll(&mut owner);
    submit(1, 1);
    submit(2, 1); // Both one-batch queues overflow.
    poll(&mut owner);
    submit(3, 2);
    poll(&mut owner);
    assert_eq!(
        *output.lock().unwrap(),
        [
            (0, "heartbeat", 0),
            (0, "loss", 2),
            (1, "loss", 2),
            (1, "heartbeat", 3),
        ]
    );

    service.stop_capture(session).unwrap();
    assert_eq!(owner.reap_measurements(&mut service).closed, 2);
    assert!(matches!(owner.health(a), Err(Error::StaleHandle)));
    assert!(matches!(owner.health(b), Err(Error::StaleHandle)));
    assert_eq!(output.lock().unwrap().len(), 6);

    let next = start(&mut service, project);
    assert_ne!(next, session);
    let mut owner = host(next, Arc::clone(&output));
    let instance = open(&mut owner, &mut service, next);
    owner
        .grant(
            &mut service,
            instance,
            Scope::Session(next),
            Permission::ReceiveCapture(SOURCE),
        )
        .unwrap();
    let feed = owner
        .subscribe_capture(&service, instance, next, SOURCE, 1)
        .unwrap();
    let StartedProvider::Can(capture) = service.capture(next).unwrap() else {
        panic!("CAN expected");
    };
    capture
        .input()
        .submit(next.generation(), heartbeat(0, 1))
        .unwrap();
    assert_eq!(
        owner.poll_capture(&service, instance, feed),
        Ok(Poll::Delivered { events: 1 })
    );
    assert_eq!(output.lock().unwrap().last(), Some(&(0, "heartbeat", 0)));
    owner.close_all(&mut service);
    service.stop_capture(next).unwrap();
}
