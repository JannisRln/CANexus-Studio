//! Functional plugin API: typed capture and commands share runtime state.

use canexus_core::{
    app_service::{
        AppService, Command, ErrorKind, Origin, Permission, Reply, Scope, SessionHandle,
        SERVICE_VERSION,
    },
    event::{
        ethernet::synthetic::{EthernetFixture, VirtualEthernetAdapter},
        ChannelId, EventDirection,
    },
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{
        capture::{Batch, Delivery, Poll},
        Action, Capabilities, Context, Error, Fault, Host, Kind, Limits, Manifest, Requirement,
        Runtime, CONTRACT_VERSION,
    },
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, SessionConfig,
    },
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};
use std::time::{Duration, Instant};

const SOURCE: SourceId = SourceId::new(1);
const OTHER: SourceId = SourceId::new(2);
const ID: &str = "example.counter";
const MANIFEST: Manifest<'static> = Manifest {
    id: ID,
    version: [1, 0, 0],
    contract_version: CONTRACT_VERSION,
    kind: Kind::Protocol,
    capabilities: Capabilities {
        discover_capture: false,
        read_capture_health: false,
        receive_capture: true,
    },
    actions: &[Action {
        id: "count",
        title: "Count observations",
        max_request_bytes: 0,
        max_reply_bytes: 24,
    }],
};

struct Counter {
    can: u64,
    ethernet: u64,
    overflow: u64,
    fail: bool,
}

impl Runtime for Counter {
    fn invoke(
        &mut self,
        _: &str,
        _: &[u8],
        reply: &mut [u8],
        _: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        reply[..8].copy_from_slice(&self.can.to_le_bytes());
        reply[8..16].copy_from_slice(&self.ethernet.to_le_bytes());
        reply[16..24].copy_from_slice(&self.overflow.to_le_bytes());
        Ok(24)
    }

    fn on_capture(&mut self, delivery: Delivery<'_>) -> Result<(), Fault> {
        if self.fail {
            return Err(Fault(99));
        }
        assert_eq!(delivery.source, SOURCE);
        match delivery.batch {
            Batch::Can(events) => {
                self.can += events.len() as u64;
                assert_eq!(events[0].timestamp.domain, ClockDomainId::new(1));
            }
            Batch::Ethernet(events) => {
                self.ethernet += events.len() as u64;
                assert_eq!(events[0].value.as_slice().len(), 60);
                assert_eq!(events[0].timestamp.domain, ClockDomainId::new(2));
            }
        }
        self.overflow = delivery.status.overflow_events;
        Ok(())
    }
}

fn make_service() -> AppService {
    AppService::new(
        CaptureProviders::new(true),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 4).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(128 * 1024),
    )
}

fn start(
    service: &mut AppService,
    project: canexus_core::app_service::ProjectHandle,
    provider: ProviderId,
) -> SessionHandle {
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
            Permission::StartCapture(provider),
        )
        .unwrap();
    let Reply::Started(session) = service
        .dispatch(
            owner,
            SERVICE_VERSION,
            Command::StartCapture { project, provider },
        )
        .unwrap()
    else {
        panic!("expected session");
    };
    service.disconnect(owner);
    session
}

fn requirement() -> Requirement<'static> {
    Requirement {
        id: ID,
        minimum: [1, 0, 0],
        maximum_exclusive: None,
    }
}

fn feed_can(service: &AppService, session: SessionHandle, count: usize) {
    let StartedProvider::Can(can) = service.capture(session).unwrap() else {
        panic!("CAN");
    };
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        SOURCE,
        ClockDomainId::new(1),
        TimestampResolution::new(1, 1).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();
    let input = can.input();
    for frame in script.iter().take(count) {
        assert!(input
            .poll_virtual(input.generation(), &mut adapter, frame.at_tick)
            .unwrap());
    }
}

fn feed_ethernet(service: &AppService, session: SessionHandle) {
    let StartedProvider::Ethernet(ethernet) = service.capture(session).unwrap() else {
        panic!("Ethernet");
    };
    let mut bytes = [0u8; 60];
    bytes[..6].fill(0xff);
    bytes[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
    bytes[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    let script = [EthernetFixture {
        at_tick: 1,
        channel: ChannelId::new(1),
        direction: EventDirection::Rx,
        bytes: &bytes,
    }];
    let mut adapter = VirtualEthernetAdapter::new(
        SOURCE,
        ClockDomainId::new(2),
        TimestampResolution::new(1, 1).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();
    let input = ethernet.input();
    assert!(input
        .poll_virtual(input.generation(), &mut adapter, 1)
        .unwrap());
}

fn register(host: &mut Host<'_>, fail: bool) {
    host.register(MANIFEST, move || {
        Ok(Counter {
            can: 0,
            ethernet: 0,
            overflow: 0,
            fail,
        })
    })
    .unwrap();
    host.set_enabled(ID, true).unwrap();
}

#[test]
fn actual_can_and_ethernet_deliveries_are_visible_through_one_command_api() {
    let mut service = make_service();
    let project = service.open_project(&[SOURCE, OTHER]).unwrap();
    let can = start(&mut service, project, ProviderId::VirtualCan);
    let ethernet = start(&mut service, project, ProviderId::SyntheticEthernet);
    let mut host = Host::new(project, Limits::default()).unwrap();
    register(&mut host, false);
    let instance = host
        .open(
            &mut service,
            requirement(),
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        host.subscribe_capture(&service, instance, can, SOURCE, 1),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    host.grant(
        &mut service,
        instance,
        Scope::Session(can),
        Permission::ReceiveCapture(SOURCE),
    )
    .unwrap();
    assert_eq!(
        host.subscribe_capture(&service, instance, can, OTHER, 1),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    assert_eq!(
        host.subscribe_capture(&service, instance, ethernet, SOURCE, 1),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    let can_feed = host
        .subscribe_capture(&service, instance, can, SOURCE, 1)
        .unwrap();
    assert_eq!(
        host.subscribe_capture(&service, instance, can, SOURCE, 1),
        Err(Error::DuplicateSubscription)
    );
    host.grant(
        &mut service,
        instance,
        Scope::Session(ethernet),
        Permission::ReceiveCapture(SOURCE),
    )
    .unwrap();
    let eth_feed = host
        .subscribe_capture(&service, instance, ethernet, SOURCE, 1)
        .unwrap();
    assert_eq!(
        host.poll_capture(&service, instance, can_feed),
        Ok(Poll::Empty)
    );
    feed_can(&service, can, 2);
    feed_ethernet(&service, ethernet);
    assert_eq!(
        host.capture_status(instance, can_feed)
            .unwrap()
            .overflow_events,
        1
    );
    assert_eq!(
        host.poll_capture(&service, instance, can_feed),
        Ok(Poll::Delivered { events: 1 })
    );
    let binding = host.commands(&service)[0];
    assert_eq!(binding.plugin_id, ID);
    let mut result = [0; 24];
    host.invoke_command(&mut service, binding, &[], &mut result)
        .unwrap();
    assert_eq!(u64::from_le_bytes(result[..8].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(result[16..24].try_into().unwrap()), 1);
    assert_eq!(
        host.poll_capture(&service, instance, eth_feed),
        Ok(Poll::Delivered { events: 1 })
    );
    host.invoke_command(&mut service, binding, &[], &mut result)
        .unwrap();
    assert_eq!(u64::from_le_bytes(result[8..16].try_into().unwrap()), 1);
    host.revoke(
        &mut service,
        instance,
        Scope::Session(can),
        Permission::ReceiveCapture(SOURCE),
    )
    .unwrap();
    assert_eq!(
        host.poll_capture(&service, instance, can_feed),
        Err(Error::UnknownSubscription)
    );
    service.stop_capture(ethernet).unwrap();
    assert_eq!(host.prune_capture(&service), 1);
    assert_eq!(
        host.poll_capture(&service, instance, eth_feed),
        Err(Error::UnknownSubscription)
    );
    host.close(&mut service, instance).unwrap();
    assert_eq!(
        host.invoke_command(&mut service, binding, &[], &mut result),
        Err(Error::StaleHandle)
    );
    assert!(host.commands(&service).is_empty());
    assert!(service.capture(can).is_some());
    service.stop_capture(can).unwrap();
}

#[test]
fn plugin_failure_detaches_only_its_feed_and_never_stops_capture() {
    let mut service = make_service();
    let project = service.open_project(&[SOURCE]).unwrap();
    let can = start(&mut service, project, ProviderId::VirtualCan);
    let mut host = Host::new(project, Limits::default()).unwrap();
    register(&mut host, true);
    let instance = host
        .open(
            &mut service,
            requirement(),
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    host.grant(
        &mut service,
        instance,
        Scope::Session(can),
        Permission::ReceiveCapture(SOURCE),
    )
    .unwrap();
    let feed = host
        .subscribe_capture(&service, instance, can, SOURCE, 1)
        .unwrap();
    feed_can(&service, can, 1);
    assert_eq!(
        host.poll_capture(&service, instance, feed),
        Err(Error::Plugin(Fault(99)))
    );
    assert_eq!(
        host.poll_capture(&service, instance, feed),
        Err(Error::UnknownSubscription)
    );
    assert!(service.capture(can).is_some());
    host.close(&mut service, instance).unwrap();
    service.stop_capture(can).unwrap();
}

#[test]
fn measurement_instances_cannot_inherit_other_generations_or_survive_stop() {
    let mut service = make_service();
    let project = service.open_project(&[SOURCE]).unwrap();
    let can = start(&mut service, project, ProviderId::VirtualCan);
    let ethernet = start(&mut service, project, ProviderId::SyntheticEthernet);
    let mut host = Host::new(project, Limits::default()).unwrap();
    register(&mut host, false);
    let instance = host
        .open_measurement(
            &mut service,
            can,
            requirement(),
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    let other = host
        .open_measurement(
            &mut service,
            ethernet,
            requirement(),
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    let client = service
        .client_summaries()
        .into_iter()
        .find(|row| row.plugin_measurement == Some(can))
        .unwrap()
        .client;
    // The central service rejects scope widening even if the owner bypasses
    // the Host convenience API. Capture control is not a plugin capability.
    for (scope, permission) in [
        (Scope::Session(ethernet), Permission::ReceiveCapture(SOURCE)),
        (Scope::Session(can), Permission::StopCapture),
    ] {
        assert_eq!(
            service.grant(client, scope, permission).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
    }
    assert_eq!(
        host.grant(
            &mut service,
            instance,
            Scope::Session(ethernet),
            Permission::ReceiveCapture(SOURCE),
        ),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    assert_eq!(
        host.subscribe_capture(&service, instance, ethernet, SOURCE, 1),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    host.grant(
        &mut service,
        instance,
        Scope::Session(can),
        Permission::ReceiveCapture(SOURCE),
    )
    .unwrap();
    let feed = host
        .subscribe_capture(&service, instance, can, SOURCE, 1)
        .unwrap();
    let binding = host
        .commands(&service)
        .into_iter()
        .find(|binding| binding.instance == instance)
        .unwrap();
    service.stop_capture(can).unwrap();
    assert!(!service
        .client_summaries()
        .iter()
        .any(|row| row.client == client));
    assert_eq!(host.commands(&service).len(), 1);
    assert_eq!(
        host.invoke_command(&mut service, binding, &[], &mut [0; 24]),
        Err(Error::Service(ErrorKind::StaleHandle))
    );
    assert!(host.poll_capture(&service, instance, feed).is_err());
    let report = host.reap_measurements(&mut service);
    assert_eq!((report.closed, report.failed), (1, 0));
    assert_eq!(host.health(instance), Err(Error::StaleHandle));
    assert!(host.health(other).is_ok());
    assert!(service.capture(ethernet).is_some());
    let report = host.retire_measurement(&mut service, ethernet);
    assert_eq!((report.closed, report.failed), (1, 0));
    assert_eq!(host.health(other), Err(Error::StaleHandle));
    assert!(service.capture(ethernet).is_some());
    assert_eq!(
        host.open_measurement(
            &mut service,
            can,
            requirement(),
            CONTRACT_VERSION,
            Duration::from_secs(60),
        ),
        Err(Error::Service(ErrorKind::StaleHandle))
    );
    service.stop_capture(ethernet).unwrap();
}
