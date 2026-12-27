//! Experimental contract of Trace observers in plugins (REQ-TRACE-074).

use canexus_core::{
    app_service::AppService,
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, IngestConfig},
    observer::{Info, Role, Status, Symbol},
    plugin_host::{
        panel,
        trace_observer::{
            Descriptor, Error, Observation, DESCRIBE_ACTION, MAX_FRAMES, MAX_NAME,
            MAX_REQUEST_BYTES, MAX_TEXT, OBSERVE_ACTION,
        },
        Action, Capabilities, Context, Error as HostError, Fault, Host, Kind, Limits, Manifest,
        Requirement, Runtime, CONTRACT_VERSION,
    },
    session::{provider::CaptureProviders, FlushClock, SessionConfig},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::time::Duration;

const ID: &str = "example.observer";
const DESCRIPTOR: &str =
    r#"{"schema_version":1,"title":"Answers","description":"Answers to a request."}"#;

const fn action(id: &'static str, request: usize, reply: usize) -> Action<'static> {
    Action {
        id,
        title: "Observer",
        max_request_bytes: request,
        max_reply_bytes: reply,
    }
}

const ACTIONS: &[Action<'static>] = &[
    action(DESCRIBE_ACTION, 0, 4096),
    action(OBSERVE_ACTION, MAX_REQUEST_BYTES, 65536),
];

/// Replies with a fixed text, or recognizes 0x101 as the answer to 0x100.
struct Protocol {
    descriptor: &'static str,
    reply: Option<String>,
    asked: bool,
}

impl Runtime for Protocol {
    fn invoke(
        &mut self,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
        _context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        let text = if action == DESCRIBE_ACTION {
            assert!(request.is_empty());
            self.descriptor.to_owned()
        } else if let Some(reply) = &self.reply {
            reply.clone()
        } else {
            // Flags, then a CXB2 CAN chunk of frames without payload.
            assert!(request[0] <= 1 && request[1..4] == [0; 3]);
            assert_eq!(&request[4..8], b"CXB2");
            if request[0] == 1 {
                self.asked = false;
            }
            let (records, rest) = request[4 + 120..].as_chunks::<60>();
            assert!(rest.is_empty());
            let mut found = Vec::new();
            for (index, record) in records.iter().enumerate() {
                match u32::from_le_bytes(record[52..56].try_into().unwrap()) {
                    0x100 => self.asked = true,
                    0x101 if std::mem::take(&mut self.asked) => found.push(format!(
                        r#"{{"index":{index},"name":"Answer","role":"response","status":"good"}}"#
                    )),
                    _ => {}
                }
            }
            format!(r#"{{"frames":[{}]}}"#, found.join(","))
        };
        reply[..text.len()].copy_from_slice(text.as_bytes());
        Ok(text.len())
    }
}

fn frame(sequence: u64, id: u16) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(CanId::standard(id).unwrap(), CanFrameFlags::CLASSIC, 0, &[]).unwrap(),
    }
}

fn run<T>(
    actions: &'static [Action<'static>],
    receive_capture: bool,
    descriptor: &'static str,
    reply: Option<String>,
    body: impl FnOnce(&mut Host<'_>, &mut AppService, canexus_core::plugin_host::Handle) -> T,
) -> T {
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
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(
        Manifest {
            id: ID,
            version: [1, 0, 0],
            contract_version: CONTRACT_VERSION,
            kind: Kind::Panel,
            capabilities: Capabilities {
                receive_capture,
                ..Capabilities::default()
            },
            actions,
        },
        move || {
            Ok(Protocol {
                descriptor,
                reply: reply.clone(),
                asked: false,
            })
        },
    )
    .unwrap();
    host.set_enabled(ID, true).unwrap();
    let requirement = Requirement {
        id: ID,
        minimum: [1, 0, 0],
        maximum_exclusive: None,
    };
    let instance = host
        .open(
            &mut service,
            requirement,
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    body(&mut host, &mut service, instance)
}

fn query(
    actions: &'static [Action<'static>],
    receive_capture: bool,
    descriptor: &'static str,
) -> Result<Option<Descriptor>, Error> {
    run(
        actions,
        receive_capture,
        descriptor,
        None,
        |host, service, instance| Descriptor::query(host, service, instance),
    )
}

fn answer(reply: &str, frames: &[Observed<CanFrame>]) -> Result<Vec<Option<Observation>>, Error> {
    run(
        ACTIONS,
        true,
        DESCRIPTOR,
        Some(reply.to_owned()),
        |host, service, instance| {
            Descriptor::query(host, service, instance)?
                .unwrap()
                .observe(host, service, false, frames)
        },
    )
}

#[test]
fn an_observer_remembers_the_stream_until_it_is_interrupted() {
    run(
        ACTIONS,
        true,
        DESCRIPTOR,
        None,
        |host, service, instance| {
            // It needs neither a panel nor a Trace View.
            let panels = panel::Catalog::query(host, service, instance).unwrap();
            assert!(panels.panels().is_empty());
            let observer = Descriptor::query(host, service, instance).unwrap().unwrap();
            assert_eq!(
                observer.info(),
                Info {
                    id: ID,
                    title: "Answers",
                    description: "Answers to a request.",
                }
            );
            let mut good = |restart, frames: &[Observed<CanFrame>]| {
                observer
                    .observe(host, service, restart, frames)
                    .unwrap()
                    .iter()
                    .map(|found| found.as_ref().is_some_and(|f| f.status == Status::Good))
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                good(true, &[frame(1, 0x101), frame(2, 0x100), frame(3, 0x101)]),
                [false, false, true]
            );
            // The request is in one batch and its answer in the next.
            assert_eq!(good(false, &[frame(4, 0x100)]), [false]);
            assert_eq!(good(false, &[frame(5, 0x101)]), [true]);
            assert_eq!(good(false, &[frame(6, 0x100)]), [false]);
            assert_eq!(good(true, &[frame(9, 0x101)]), [false]);
        },
    );
}

#[test]
fn a_descriptor_is_optional_and_checked() {
    const OTHER: &[Action<'static>] = &[action("about", 0, 16)];
    const NO_OBSERVE: &[Action<'static>] = &[action(DESCRIBE_ACTION, 0, 4096)];
    const SMALL: &[Action<'static>] = &[
        action(DESCRIBE_ACTION, 0, 4096),
        action(OBSERVE_ACTION, MAX_REQUEST_BYTES - 1, 65536),
    ];
    const LARGE: &[Action<'static>] = &[
        action(DESCRIBE_ACTION, 0, 4097),
        action(OBSERVE_ACTION, MAX_REQUEST_BYTES, 65536),
    ];
    assert_eq!(query(OTHER, true, DESCRIPTOR), Ok(None));
    for actions in [NO_OBSERVE, SMALL, LARGE] {
        assert_eq!(query(actions, true, DESCRIPTOR), Err(Error::InvalidAction));
    }
    assert_eq!(
        query(ACTIONS, false, DESCRIPTOR),
        Err(Error::MissingCapability)
    );
    assert_eq!(
        query(
            ACTIONS,
            true,
            r#"{"schema_version":2,"title":"T","description":"D"}"#
        ),
        Err(Error::IncompatibleSchema(2))
    );
    for text in [
        r#"{"schema_version":1,"title":"","description":"D"}"#,
        r#"{"schema_version":1,"title":"T\n","description":"D"}"#,
        r#"{"schema_version":1,"title":"T"}"#,
        r#"{"schema_version":1,"title":"T","description":"D","color":"red"}"#,
        "",
    ] {
        assert_eq!(query(ACTIONS, true, text), Err(Error::InvalidSchema));
    }
}

#[test]
fn a_reply_is_accepted_or_rejected_as_a_whole() {
    let frames = [frame(1, 1), frame(2, 2)];
    let full = r#"{"frames":[{"index":1,"name":"Unlock","role":"control","status":"bad","symbol":"key","text":"Denied"}]}"#;
    assert_eq!(
        answer(full, &frames),
        Ok(vec![
            None,
            Some(Observation {
                name: "Unlock".into(),
                role: Role::Control,
                status: Status::Bad,
                symbol: Some(Symbol::Key),
                text: Some("Denied".into()),
            })
        ])
    );
    let short = answer(
        r#"{"frames":[{"index":0,"name":"A","role":"message"}]}"#,
        &frames,
    )
    .unwrap();
    assert!(short[0].as_ref().unwrap().meaning().only_names());

    let long_name = format!(
        r#"{{"frames":[{{"index":0,"name":"{}","role":"data"}}]}}"#,
        "x".repeat(MAX_NAME + 1)
    );
    let long_text = format!(
        r#"{{"frames":[{{"index":0,"name":"A","role":"data","text":"{}"}}]}}"#,
        "x".repeat(MAX_TEXT + 1)
    );
    for reply in [
        r#"{"frames":[{"index":2,"name":"A","role":"data"}]}"#,
        r#"{"frames":[{"index":1,"name":"A","role":"data"},{"index":1,"name":"B","role":"data"}]}"#,
        r#"{"frames":[{"index":0,"name":" ","role":"data"}]}"#,
        r#"{"frames":[{"index":0,"name":"A\u0007","role":"data"}]}"#,
        r#"{"frames":[{"index":0,"name":"A","role":"answer"}]}"#,
        r#"{"frames":[{"index":0,"name":"A","role":"data","status":"green"}]}"#,
        r#"{"frames":[{"index":0,"name":"A","role":"data","symbol":"skull"}]}"#,
        r#"{"frames":[{"index":0,"name":"A","role":"data","color":"red"}]}"#,
        r#"{"frames":[{"index":0,"name":"A"}]}"#,
        r#"{"frames":[],"more":1}"#,
        "not json",
        &long_name,
        &long_text,
    ] {
        assert_eq!(answer(reply, &frames), Err(Error::InvalidReply), "{reply}");
    }
    assert_eq!(answer(full, &[]), Err(Error::InvalidRequest));
    assert_eq!(
        answer(full, &[frame(1, 1); MAX_FRAMES + 1]),
        Err(Error::InvalidRequest)
    );
}

#[test]
fn a_closed_instance_is_not_asked() {
    run(
        ACTIONS,
        true,
        DESCRIPTOR,
        None,
        |host, service, instance| {
            let observer = Descriptor::query(host, service, instance).unwrap().unwrap();
            host.close_all(service);
            assert_eq!(
                observer.observe(host, service, true, &[frame(1, 1)]),
                Err(Error::Host(HostError::StaleHandle))
            );
        },
    );
}
