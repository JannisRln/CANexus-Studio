//! Real application-service/plugin-host J1939 feed integration.

use canexus_core::{
    app_service::{
        AppService, Command, ErrorKind, Origin, Permission, Reply, Scope, SERVICE_VERSION,
    },
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{capture::Poll, Error, Host, Limits, Requirement, CONTRACT_VERSION},
    protocol_plugin::j1939::{
        live::{Live, Report, Sink, MANIFEST},
        Config, Message, Monitor,
    },
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, SessionConfig,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const SOURCE: SourceId = SourceId::new(1);
const CHANNEL: ChannelId = ChannelId::new(2);

#[derive(Default)]
struct Evidence {
    messages: Vec<Vec<u8>>,
    report: Report,
    uncertain: bool,
    closed: bool,
    ordered: Vec<(&'static str, u64)>,
    claim_visible_in_callback: bool,
}

struct Probe(Arc<Mutex<Evidence>>);

impl Sink for Probe {
    fn message(&mut self, message: &Message<'_>) {
        self.0
            .lock()
            .unwrap()
            .messages
            .push(message.payload.to_vec());
    }

    fn observed(&mut self, message: &Message<'_>, monitor: &Monitor) {
        self.message(message);
        let mut evidence = self.0.lock().unwrap();
        evidence.ordered.push(("message", message.last.id.sequence));
        if message.pgn.raw() == 0xee00 {
            evidence.claim_visible_in_callback =
                monitor.claim(message.source).is_some_and(|claim| claim.name.0 == 42);
        }
    }

    fn loss(&mut self, sequence: u64) {
        self.0.lock().unwrap().ordered.push(("loss", sequence));
    }

    fn batch(&mut self, monitor: &Monitor, report: Report) {
        let mut evidence = self.0.lock().unwrap();
        evidence.report = report;
        evidence.uncertain = monitor.claim(1).is_some_and(|claim| claim.uncertain);
    }

    fn closed(&mut self, _: &Monitor) {
        self.0.lock().unwrap().closed = true;
    }
}

fn frame(sequence: u64, channel: ChannelId, id: u32, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel,
        direction: EventDirection::Rx,
        timestamp: EventTimestamp::new(
            sequence * 50_000_000,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        value: CanFrame::new(
            CanId::extended(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    }
}

#[test]
fn live_j1939_feed_is_authorized_route_scoped_and_loss_fenced() {
    let mut service = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = service.open_project(&[SOURCE]).unwrap();
    let client = service
        .connect(
            project,
            Origin::Cli,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
    service
        .grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    let Reply::Started(session) = service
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
        panic!("expected CAN session");
    };
    let evidence = Arc::new(Mutex::new(Evidence::default()));
    let probe = evidence.clone();
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(MANIFEST, move || {
        Live::new(
            session,
            Config {
                source: SOURCE,
                channel: CHANNEL,
                max_transfers: 2,
            },
            Probe(probe.clone()),
        )
        .map_err(|_| canexus_core::plugin_host::Fault(1))
    })
    .unwrap();
    host.set_enabled(MANIFEST.id, true).unwrap();
    let instance = host
        .open(
            &mut service,
            Requirement {
                id: MANIFEST.id,
                minimum: MANIFEST.version,
                maximum_exclusive: None,
            },
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(
        host.subscribe_capture(&service, instance, session, SOURCE, 1),
        Err(Error::Service(ErrorKind::PermissionDenied))
    );
    host.grant(
        &mut service,
        instance,
        Scope::Session(session),
        Permission::ReceiveCapture(SOURCE),
    )
    .unwrap();
    let feed = host
        .subscribe_capture(&service, instance, session, SOURCE, 1)
        .unwrap();
    let Some(StartedProvider::Can(capture)) = service.capture(session) else {
        panic!("expected CAN capture");
    };
    let input = capture.input();
    let generation = session.generation();
    let deliver = |host: &mut Host<'_>, event| {
        input.submit(generation, event).unwrap();
        assert_eq!(
            host.poll_capture(&service, instance, feed),
            Ok(Poll::Delivered { events: 1 })
        );
    };
    deliver(
        &mut host,
        frame(0, CHANNEL, 0x18eeff01, &42_u64.to_le_bytes()),
    );
    deliver(&mut host, frame(1, ChannelId::new(3), 0x18feca01, &[0; 8]));
    deliver(
        &mut host,
        frame(2, CHANNEL, 0x18ecff01, &[0x20, 10, 0, 2, 0xff, 4, 0xf0, 0]),
    );
    // Keep DT1 queued and overflow DT2. The reported watermark fences DT1.
    input
        .submit(
            generation,
            frame(3, CHANNEL, 0x18ebff01, &[1, 1, 2, 3, 4, 5, 6, 7]),
        )
        .unwrap();
    input
        .submit(
            generation,
            frame(
                4,
                CHANNEL,
                0x18ebff01,
                &[2, 8, 9, 10, 0xff, 0xff, 0xff, 0xff],
            ),
        )
        .unwrap();
    assert_eq!(
        host.poll_capture(&service, instance, feed),
        Ok(Poll::Delivered { events: 1 })
    );
    {
        let seen = evidence.lock().unwrap();
        assert_eq!(seen.messages.len(), 1);
        assert_eq!(seen.report.dropped, 1);
        assert_eq!(seen.report.fenced, 1);
        assert!(seen.uncertain);
    }
    deliver(&mut host, frame(5, CHANNEL, 0x18f00401, &[9; 8]));
    {
        let seen = evidence.lock().unwrap();
        assert_eq!(seen.messages.len(), 2);
        assert!(seen.claim_visible_in_callback);
        assert_eq!(
            seen.ordered,
            [("message", 0), ("loss", 4), ("message", 5)]
        );
    }
    host.revoke(
        &mut service,
        instance,
        Scope::Session(session),
        Permission::ReceiveCapture(SOURCE),
    )
    .unwrap();
    assert_eq!(
        host.poll_capture(&service, instance, feed),
        Err(Error::UnknownSubscription)
    );
    host.close(&mut service, instance).unwrap();
    assert!(evidence.lock().unwrap().closed);
    service.stop_capture(session).unwrap();
}
