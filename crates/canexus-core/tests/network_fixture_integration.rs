//! End-to-end deterministic capture through the shared session implementation.

use std::{
    collections::VecDeque,
    io,
    mem::size_of,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, ClientHandle, Command, ErrorKind, Origin, Permission, ProjectHandle, Reply,
        Scope, SessionHandle, TxEndpoint, SERVICE_VERSION,
    },
    can::CanFrame,
    event::{
        ethernet::{
            synthetic::{EthernetFixture, SyntheticError, VirtualEthernetAdapter},
            EthernetFrame, FcsPresence, TypeOrLength,
        },
        ChannelId, EventDirection, Observed,
    },
    ingest::{
        BatchBudget, BoundedIngest, BudgetedBytes, IngestConfig, IngestError, MemoryProfile,
        PayloadError, ResourceManager, SharedBatch,
    },
    plugin_host::{
        capture::{Batch, Delivery, Poll},
        Capabilities, Context, Error, Fault, Host, Kind, Limits, Manifest, Requirement, Runtime,
        CONTRACT_VERSION,
    },
    recording::{Recorder, RecordingFailure, RecordingPhase, RecordingWriter},
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider, Transport},
        EthernetCaptureSession, FlushClock, SessionConfig, SessionError, SessionPhase,
        SessionStatus, SourceStatus,
    },
    time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, PageRequest, TraceHistory},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const ETH: SourceId = SourceId::new(8);
const CAN: SourceId = SourceId::new(1);
const ETH_CLOCK: ClockDomainId = ClockDomainId::new(9);
const CAN_CLOCK: ClockDomainId = ClockDomainId::new(2);
const WAIT: Duration = Duration::from_secs(5);

fn config() -> SessionConfig {
    SessionConfig {
        ingest: IngestConfig::new(1, 4, 2).unwrap(),
        flush_after: Duration::from_millis(10),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    }
}

fn connect(service: &mut AppService, project: ProjectHandle) -> ClientHandle {
    service
        .connect(
            project,
            Origin::Cli,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap()
}

fn start(
    service: &mut AppService,
    client: ClientHandle,
    project: ProjectHandle,
    provider: ProviderId,
) -> SessionHandle {
    let command = Command::StartCapture { project, provider };
    assert_eq!(
        service
            .dispatch(client, SERVICE_VERSION, command)
            .unwrap_err()
            .kind(),
        ErrorKind::PermissionDenied
    );
    service
        .grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(provider),
        )
        .unwrap();
    let Reply::Started(session) = service.dispatch(client, SERVICE_VERSION, command).unwrap()
    else {
        panic!("expected capture");
    };
    assert_eq!(session.project(), project);
    session
}

fn stop(service: &mut AppService, client: ClientHandle, session: SessionHandle) -> SessionStatus {
    service
        .grant(client, Scope::Session(session), Permission::StopCapture)
        .unwrap();
    let Reply::Stopped(status) = service
        .dispatch(client, SERVICE_VERSION, Command::StopCapture(session))
        .unwrap()
    else {
        panic!("expected final health");
    };
    assert_eq!(status.phase, SessionPhase::Stopped);
    assert_eq!(status.generation, session.generation());
    assert!(service.capture(session).is_none());
    assert_eq!(
        service
            .dispatch(client, SERVICE_VERSION, Command::ReadHealth(session))
            .unwrap_err()
            .kind(),
        ErrorKind::StaleHandle
    );
    (*status).clone()
}

fn source_status(status: &SessionStatus, source: SourceId) -> &SourceStatus {
    status
        .sources
        .iter()
        .find(|entry| entry.source == source)
        .unwrap()
}

fn frame<const N: usize>() -> [u8; N] {
    let mut bytes = [0x5a; N];
    bytes[..6].fill(0xff);
    bytes[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
    bytes[12..14].copy_from_slice(&0x0800_u16.to_be_bytes());
    bytes
}

fn fixture(tick: u64, bytes: &[u8]) -> EthernetFixture<'_> {
    EthernetFixture {
        at_tick: tick,
        channel: ChannelId::new(3),
        direction: EventDirection::Rx,
        bytes,
    }
}

fn adapter<'a>(script: &'a [EthernetFixture<'a>]) -> VirtualEthernetAdapter<'a> {
    VirtualEthernetAdapter::new(
        ETH,
        ETH_CLOCK,
        TimestampResolution::new(125, 2).unwrap(),
        script,
    )
    .unwrap()
}

struct CheckingWriter {
    expected: VecDeque<SharedBatch<BudgetedBytes>>,
}

impl RecordingWriter<BudgetedBytes> for CheckingWriter {
    fn write_batch(&mut self, batch: &SharedBatch<BudgetedBytes>) -> io::Result<()> {
        let expected = self.expected.pop_front().expect("expected batch");
        assert!(expected.shares_storage_with(batch));
        let event = &batch.events()[0];
        let frame = EthernetFrame::parse(event.value.as_slice(), FcsPresence::Absent).unwrap();
        assert_eq!(frame.type_or_length(), TypeOrLength::EtherType(0x0800));
        assert_eq!(event.timestamp.domain, ETH_CLOCK);
        Ok(())
    }

    fn finalize(&mut self) -> io::Result<()> {
        assert!(self.expected.is_empty());
        Ok(())
    }
}

#[test]
fn registered_providers_replay_independent_clocks_into_trace_and_recorder() {
    let config = config();
    let short = frame::<60>();
    let long = frame::<1514>();
    let jumbo = frame::<9014>();
    let script = [
        fixture(1, &short),
        fixture(10, &long),
        EthernetFixture {
            direction: EventDirection::Tx,
            ..fixture(10, &jumbo)
        },
    ];
    let eth_inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let can_inline = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let budget =
        BatchBudget::new(3 * eth_inline + short.len() + long.len() + jumbo.len() + can_inline);
    let mut service = AppService::new(CaptureProviders::new(true), config, budget.clone());
    let project = service.open_project(&[ETH, CAN]).unwrap();
    let client = connect(&mut service, project);
    service
        .grant(client, Scope::Project(project), Permission::Discover)
        .unwrap();
    let Reply::Providers(providers) = service
        .dispatch(client, SERVICE_VERSION, Command::Discover(project))
        .unwrap()
    else {
        panic!("expected capabilities");
    };
    assert_eq!(
        providers.iter().map(|p| p.transport).collect::<Vec<_>>(),
        [Transport::Can, Transport::Ethernet]
    );
    assert!(providers.iter().all(|p| p.capture && !p.physical_device));
    let eth_handle = start(&mut service, client, project, ProviderId::SyntheticEthernet);
    let can_handle = start(&mut service, client, project, ProviderId::VirtualCan);
    assert_ne!(eth_handle.generation(), can_handle.generation());
    let Some(StartedProvider::Ethernet(ethernet)) = service.capture(eth_handle) else {
        panic!("wrong transport");
    };
    let Some(StartedProvider::Can(can)) = service.capture(can_handle) else {
        panic!("wrong transport");
    };

    let trace = ethernet.subscribe(ETH, 3).unwrap();
    let sink = ethernet.subscribe(ETH, 3).unwrap();
    let can_trace = can.subscribe(CAN, 1).unwrap();
    let eth_input = ethernet.input();
    let can_input = can.input();
    assert_ne!(eth_input.generation(), can_input.generation());
    let mut eth = adapter(&script);
    let can_script = fixtures::mixed_classic_fd();
    let mut virtual_can = VirtualCanAdapter::new(
        CAN,
        CAN_CLOCK,
        TimestampResolution::new(1, 1).unwrap(),
        &can_script,
    )
    .unwrap();
    eth.start().unwrap();
    virtual_can.start().unwrap();

    assert!(!eth_input
        .poll_virtual(eth_input.generation(), &mut eth, 0)
        .unwrap());
    for fixture in &script {
        assert!(eth_input
            .poll_virtual(eth_input.generation(), &mut eth, fixture.at_tick)
            .unwrap());
        assert!(can_input
            .poll_virtual(can_input.generation(), &mut virtual_can, 25)
            .unwrap());
        let delivery = can_trace.recv_timeout(WAIT).unwrap();
        assert_eq!(delivery.batch.events()[0].timestamp.domain, CAN_CLOCK);
        assert_eq!(
            delivery.batch.events()[0].timestamp.quality,
            TimestampQuality::Uncorrelated
        );
    }
    assert!(!eth_input
        .poll_virtual(eth_input.generation(), &mut eth, 10)
        .unwrap());
    assert_eq!(eth.remaining(), 0);

    let mut history = TraceHistory::new(
        ETH,
        HistoryLimits::new(3 * size_of::<Observed<BudgetedBytes>>(), 3, 1).unwrap(),
    );
    let mut expected = VecDeque::new();
    for _ in 0..3 {
        let delivery = trace.recv_timeout(WAIT).unwrap();
        assert_eq!(delivery.generation, eth_input.generation());
        expected.push_back(delivery.batch.clone());
        history.append(delivery.batch).unwrap();
    }
    let mut recorder = Recorder::start(CheckingWriter { expected }, 3, 1).unwrap();
    for _ in 0..3 {
        let delivery = sink.recv_timeout(WAIT).unwrap();
        assert_eq!(delivery.generation, eth_input.generation());
        recorder.try_submit(delivery.batch).unwrap();
    }
    let mut cursor = None;
    for (sequence, fixture) in script.iter().enumerate() {
        let page = history
            .page_with(PageRequest { cursor, limit: 1 }, |_| true)
            .unwrap();
        let event = page.rows[0];
        assert_eq!(event.id.source, ETH);
        assert_eq!(event.id.sequence, sequence as u64);
        assert_eq!(event.channel, fixture.channel);
        assert_eq!(event.timestamp.ticks, fixture.at_tick);
        assert_eq!(event.timestamp.domain, ETH_CLOCK);
        assert_eq!(event.timestamp.origin, TimestampOrigin::Synthetic);
        assert_eq!(event.timestamp.quality, TimestampQuality::Uncorrelated);
        assert_eq!(event.direction, fixture.direction);
        assert_eq!(event.value.as_slice(), fixture.bytes);
        cursor = page.next;
    }
    assert!(cursor.is_none());
    eth.stop().unwrap();
    virtual_can.stop().unwrap();
    let eth_done = stop(&mut service, client, eth_handle);
    let can_done = stop(&mut service, client, can_handle);
    assert_eq!(source_status(&eth_done, ETH).ingest.accepted_events, 3);
    assert_eq!(source_status(&can_done, CAN).ingest.accepted_events, 3);
    let status = recorder.finish(WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete);
    assert_eq!(status.written_events, 3);
    assert!(status.worker_exited);
    assert_eq!(
        budget.live_bytes(),
        3 * eth_inline + short.len() + long.len() + jumbo.len()
    );
    drop(history);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn stale_or_unknown_session_does_not_consume_fixture() {
    let config = config();
    let budget = BatchBudget::new(4096);
    let old = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let old_input = old.input();
    old.stop();
    let current = EthernetCaptureSession::start(config, budget.clone(), &[ETH]).unwrap();
    let input = current.input();
    let other = EthernetCaptureSession::start(config, budget.clone(), &[CAN]).unwrap();
    let other_input = other.input();
    let bytes = frame::<128>();
    let script = [fixture(1, &bytes)];
    let mut eth = adapter(&script);
    eth.start().unwrap();

    assert_eq!(
        input.poll_virtual(old_input.generation(), &mut eth, 1),
        Err(SessionError::StaleGeneration)
    );
    assert_eq!(
        old_input.poll_virtual(old_input.generation(), &mut eth, 1),
        Err(SessionError::Stopped)
    );
    assert_eq!(
        other_input.poll_virtual(other_input.generation(), &mut eth, 1),
        Err(SessionError::UnknownSource)
    );
    assert_eq!(eth.remaining(), 1);
    assert_eq!(eth.now_ticks(), 0);
    assert_eq!(budget.peak_bytes(), 0);

    assert!(input.poll_virtual(input.generation(), &mut eth, 1).unwrap());
    assert_eq!(eth.remaining(), 0);
    assert_eq!(
        input.poll_virtual(input.generation(), &mut eth, 0),
        Err(SessionError::VirtualEthernet(
            SyntheticError::ClockMovedBackwards
        ))
    );
    current.stop();
    other.stop();
    eth.stop().unwrap();
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn borrowed_adapter_does_not_copy_fixture_bytes() {
    let bytes = frame::<128>();
    let script = [fixture(0, &bytes), fixture(0, &bytes)];
    let mut eth = adapter(&script);
    assert_eq!(eth.poll(0), Err(IngestError::NotRunning.into()));
    eth.start().unwrap();
    for sequence in 0..2 {
        let event = eth.poll(0).unwrap().unwrap();
        assert_eq!(event.id.sequence, sequence);
        assert_eq!(event.value.as_ptr(), bytes.as_ptr());
    }
    assert!(eth.poll(0).unwrap().is_none());
    eth.stop().unwrap();
    assert_eq!(eth.poll(0), Err(IngestError::Stopped.into()));
}

#[test]
fn consumed_ethernet_loss_fences_recording_and_preserves_can_reserve() {
    let config = config();
    let bytes = frame::<128>();
    let script = [fixture(0, &bytes), fixture(1, &bytes), fixture(2, &bytes)];
    let eth_inline = BoundedIngest::<BudgetedBytes>::batch_bytes(config.ingest).unwrap();
    let can_inline = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let common = eth_inline + bytes.len();
    let manager =
        ResourceManager::new(MemoryProfile::new(common + can_inline, can_inline, 0).unwrap());
    let mut service =
        AppService::with_resource_manager(CaptureProviders::new(true), config, &manager);
    let project = service.open_project(&[ETH, CAN]).unwrap();
    let client = connect(&mut service, project);
    let eth_handle = start(&mut service, client, project, ProviderId::SyntheticEthernet);
    let can_handle = start(&mut service, client, project, ProviderId::VirtualCan);
    let Some(StartedProvider::Ethernet(ethernet)) = service.capture(eth_handle) else {
        panic!("wrong transport");
    };
    let Some(StartedProvider::Can(can)) = service.capture(can_handle) else {
        panic!("wrong transport");
    };

    let stalled = ethernet.subscribe(ETH, 1).unwrap();
    let can_trace = can.subscribe(CAN, 1).unwrap();
    let eth_input = ethernet.input();
    let can_input = can.input();
    let mut eth = adapter(&script);
    let can_script = fixtures::mixed_classic_fd();
    let mut virtual_can = VirtualCanAdapter::new(
        CAN,
        CAN_CLOCK,
        TimestampResolution::new(1, 1).unwrap(),
        &can_script,
    )
    .unwrap();
    eth.start().unwrap();
    virtual_can.start().unwrap();
    assert!(eth_input
        .poll_virtual(eth_input.generation(), &mut eth, 0)
        .unwrap());
    assert_eq!(
        eth_input.poll_virtual(eth_input.generation(), &mut eth, 1),
        Err(SessionError::Payload(PayloadError::BudgetExhausted))
    );
    assert_eq!(eth.remaining(), 1);
    assert_eq!(
        source_status(&ethernet.status(), ETH)
            .last_payload_rejection
            .unwrap()
            .id
            .sequence,
        1
    );

    for _ in 0..3 {
        assert!(can_input
            .poll_virtual(can_input.generation(), &mut virtual_can, 25)
            .unwrap());
        let delivery = can_trace.recv_timeout(WAIT).unwrap();
        assert_eq!(manager.usage().capture_reserve.live_bytes, can_inline);
        drop(delivery);
    }
    assert_eq!(manager.usage().shared.live_bytes, common);
    let pinned = stalled.recv_timeout(WAIT).unwrap();
    drop(pinned);
    assert!(eth_input
        .poll_virtual(eth_input.generation(), &mut eth, 2)
        .unwrap());
    let delivery = stalled.recv_timeout(WAIT).unwrap();
    assert_eq!(delivery.batch.events()[0].id.sequence, 2);
    drop(delivery);
    let done = stop(&mut service, client, eth_handle);
    let eth_status = source_status(&done, ETH);
    assert_eq!(eth_status.ingest.accepted_events, 2);
    assert_eq!(eth_status.payload_rejections, 1);
    let can_done = stop(&mut service, client, can_handle);
    assert_eq!(source_status(&can_done, CAN).ingest.accepted_events, 3);
    let mut recorder = Recorder::start(
        CheckingWriter {
            expected: VecDeque::new(),
        },
        1,
        1,
    )
    .unwrap();
    assert!(recorder.report_upstream_loss(eth_status.payload_rejections));
    let status = recorder.finish(WAIT);
    assert_eq!(
        status.phase,
        RecordingPhase::Incomplete(RecordingFailure::UpstreamLoss)
    );
    assert_eq!(status.upstream_lost_events, 1);
    assert!(status.worker_exited);
    assert_eq!(manager.usage().live_bytes(), 0);
}

#[test]
fn ethernet_capture_is_read_only_and_disabled_provider_never_gets_a_grant() {
    let mut service = AppService::new(
        CaptureProviders::new(true),
        config(),
        BatchBudget::new(4096),
    );
    let project = service.open_project(&[ETH]).unwrap();
    let client = connect(&mut service, project);
    let session = start(&mut service, client, project, ProviderId::SyntheticEthernet);
    for permission in [
        Permission::ArmTransmit(TxEndpoint::Virtual(0)),
        Permission::Transmit(TxEndpoint::Virtual(0)),
        Permission::DiagnosticRequest(TxEndpoint::Virtual(0)),
        Permission::CalibrationWrite(TxEndpoint::Virtual(0)),
    ] {
        assert_eq!(
            service
                .grant(client, Scope::Session(session), permission)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidScope
        );
    }
    stop(&mut service, client, session);

    let mut service = AppService::new(
        CaptureProviders::new(false),
        config(),
        BatchBudget::new(4096),
    );
    let project = service.open_project(&[CAN]).unwrap();
    let client = connect(&mut service, project);
    assert_eq!(
        service
            .grant(
                client,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::SyntheticEthernet),
            )
            .unwrap_err()
            .kind(),
        ErrorKind::Unavailable
    );
    let session = start(&mut service, client, project, ProviderId::VirtualCan);
    stop(&mut service, client, session);
}

struct CaptureProbe<'a> {
    can: &'a AtomicUsize,
    ethernet: &'a AtomicUsize,
    expected: &'a [u8],
}

impl Runtime for CaptureProbe<'_> {
    fn invoke(
        &mut self,
        _: &str,
        _: &[u8],
        _: &mut [u8],
        _: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        Err(Fault(1))
    }

    fn on_capture(&mut self, delivery: Delivery<'_>) -> Result<(), Fault> {
        match delivery.batch {
            Batch::Can(events) => {
                assert_eq!(delivery.source, CAN);
                assert_eq!(events[0].timestamp.domain, CAN_CLOCK);
                self.can.fetch_add(events.len(), Ordering::Relaxed);
            }
            Batch::Ethernet(events) => {
                assert_eq!(delivery.source, ETH);
                assert_eq!(events[0].timestamp.domain, ETH_CLOCK);
                assert_eq!(events[0].value.as_slice(), self.expected);
                self.ethernet.fetch_add(events.len(), Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

#[test]
fn shared_plugin_host_receives_both_transports_and_fences_old_feeds() {
    let budget = BatchBudget::new(64 * 1024);
    let mut service = AppService::new(CaptureProviders::new(true), config(), budget.clone());
    let project = service.open_project(&[CAN, ETH]).unwrap();
    let client = connect(&mut service, project);
    let can = start(&mut service, client, project, ProviderId::VirtualCan);
    let ethernet = start(&mut service, client, project, ProviderId::SyntheticEthernet);
    let bytes = frame::<1514>();
    let can_count = AtomicUsize::new(0);
    let eth_count = AtomicUsize::new(0);
    let mut host = Host::new(project, Limits::default()).unwrap();
    let manifest = Manifest {
        id: "fixture.network",
        version: [1, 0, 0],
        contract_version: CONTRACT_VERSION,
        kind: Kind::Protocol,
        capabilities: Capabilities {
            discover_capture: false,
            read_capture_health: false,
            receive_capture: true,
        },
        actions: &[],
    };
    host.register(manifest, || {
        Ok(CaptureProbe {
            can: &can_count,
            ethernet: &eth_count,
            expected: &bytes,
        })
    })
    .unwrap();
    host.set_enabled(manifest.id, true).unwrap();
    let instance = host
        .open(
            &mut service,
            Requirement {
                id: manifest.id,
                minimum: manifest.version,
                maximum_exclusive: None,
            },
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        host.subscribe_capture(&service, instance, ethernet, ETH, 1),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    for (session, source) in [(can, CAN), (ethernet, ETH)] {
        host.grant(
            &mut service,
            instance,
            Scope::Session(session),
            Permission::ReceiveCapture(source),
        )
        .unwrap();
    }
    let can_feed = host
        .subscribe_capture(&service, instance, can, CAN, 1)
        .unwrap();
    let eth_feed = host
        .subscribe_capture(&service, instance, ethernet, ETH, 1)
        .unwrap();
    let Some(StartedProvider::Can(capture)) = service.capture(can) else {
        panic!("expected CAN");
    };
    let can_input = capture.input();
    let Some(StartedProvider::Ethernet(capture)) = service.capture(ethernet) else {
        panic!("expected Ethernet");
    };
    let eth_input = capture.input();
    let can_script = fixtures::mixed_classic_fd();
    let mut virtual_can = VirtualCanAdapter::new(
        CAN,
        CAN_CLOCK,
        TimestampResolution::new(1, 1).unwrap(),
        &can_script,
    )
    .unwrap();
    let eth_script = [fixture(1, &bytes), fixture(2, &bytes)];
    let mut virtual_eth = adapter(&eth_script);
    virtual_can.start().unwrap();
    virtual_eth.start().unwrap();
    assert!(can_input
        .poll_virtual(can.generation(), &mut virtual_can, 25)
        .unwrap());
    assert!(eth_input
        .poll_virtual(ethernet.generation(), &mut virtual_eth, 1)
        .unwrap());
    assert_eq!(
        host.poll_capture(&service, instance, can_feed),
        Ok(Poll::Delivered { events: 1 })
    );
    assert_eq!(
        host.poll_capture(&service, instance, eth_feed),
        Ok(Poll::Delivered { events: 1 })
    );
    assert!(eth_input
        .poll_virtual(ethernet.generation(), &mut virtual_eth, 2)
        .unwrap());
    host.revoke(
        &mut service,
        instance,
        Scope::Session(ethernet),
        Permission::ReceiveCapture(ETH),
    )
    .unwrap();
    assert_eq!(
        host.poll_capture(&service, instance, eth_feed),
        Err(Error::UnknownSubscription)
    );
    assert_eq!(eth_count.load(Ordering::Relaxed), 1);
    assert!(can_input
        .poll_virtual(can.generation(), &mut virtual_can, 25)
        .unwrap());
    assert_eq!(
        host.poll_capture(&service, instance, can_feed),
        Ok(Poll::Delivered { events: 1 })
    );
    assert_eq!(can_count.load(Ordering::Relaxed), 2);
    stop(&mut service, client, can);
    assert_eq!(host.prune_capture(&service), 1);
    let Reply::Started(restarted) = service
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::StartCapture {
                project,
                provider: ProviderId::VirtualCan,
            },
        )
        .unwrap()
    else {
        panic!("expected restarted capture");
    };
    assert_ne!(can.generation(), restarted.generation());
    assert_eq!(
        host.subscribe_capture(&service, instance, restarted, CAN, 1),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    host.close(&mut service, instance).unwrap();
    stop(&mut service, client, restarted);
    stop(&mut service, client, ethernet);
    assert_eq!(budget.live_bytes(), 0);
}
