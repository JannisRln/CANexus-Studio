//! Toolkit-neutral external panel contract acceptance fixtures.

use canexus_core::{
    app_service::{
        AppService, Command, Origin, Permission, Reply as ServiceReply, Scope, SERVICE_VERSION,
    },
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{
        capture::{Delivery, Poll},
        panel::{
            Catalog, Error, Placement, Reply, SavedPanel, Status, Workspace, MAX_STATE_BYTES,
            MAX_VIEWS,
        },
        Action, Capabilities, Context, Error as HostError, Fault, Host, Kind, Limits, Manifest,
        Requirement, Runtime, CONTRACT_VERSION,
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

const ID: &str = "example.panel";
const LIFE: Duration = Duration::from_secs(60);
const SCHEMA: &str = r#"{"schema_version":1,"panels":[{"id":"counter","title":"Counter","state_version":1,"controls":[{"kind":"text","id":"heading","text":"Counter value"},{"kind":"button","id":"increment","label":"Increment","action":"add","request":[2]},{"kind":"readout","id":"value","label":"Value","action":"read","request":[]},{"kind":"readout","id":"received","label":"Received frames","action":"received","request":[]},{"kind":"button","id":"discover","label":"Discover","action":"discover","request":[]}]}]}"#;

const MANIFEST: Manifest<'static> = Manifest {
    id: ID,
    version: [1, 0, 0],
    contract_version: CONTRACT_VERSION,
    kind: Kind::Panel,
    capabilities: Capabilities {
        discover_capture: true,
        read_capture_health: false,
        receive_capture: true,
    },
    actions: &[
        Action {
            id: "panel.describe",
            title: "Panel description",
            max_request_bytes: 0,
            max_reply_bytes: 4096,
        },
        Action {
            id: "add",
            title: "Add",
            max_request_bytes: 1,
            max_reply_bytes: 1,
        },
        Action {
            id: "read",
            title: "Read",
            max_request_bytes: 0,
            max_reply_bytes: 16,
        },
        Action {
            id: "received",
            title: "Received",
            max_request_bytes: 0,
            max_reply_bytes: 16,
        },
        Action {
            id: "discover",
            title: "Discover",
            max_request_bytes: 0,
            max_reply_bytes: 1,
        },
    ],
};

struct Counter {
    project: canexus_core::app_service::ProjectHandle,
    schema: String,
    count: u8,
    received: usize,
}

impl Runtime for Counter {
    fn invoke(
        &mut self,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
        context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        match action {
            "panel.describe" => {
                reply[..self.schema.len()].copy_from_slice(self.schema.as_bytes());
                Ok(self.schema.len())
            }
            "add" => {
                self.count += request[0];
                reply[0] = self.count;
                Ok(1)
            }
            "read" => {
                let text = self.count.to_string();
                reply[..text.len()].copy_from_slice(text.as_bytes());
                Ok(text.len())
            }
            "received" => {
                let text = self.received.to_string();
                reply[..text.len()].copy_from_slice(text.as_bytes());
                Ok(text.len())
            }
            "discover" => {
                // A panel command has no extra authority over its ordinary runtime.
                context
                    .dispatch(Command::Discover(self.project))
                    .map_err(|_| Fault(91))?;
                reply[0] = 1;
                Ok(1)
            }
            _ => Err(Fault(1)),
        }
    }

    fn on_capture(&mut self, delivery: Delivery<'_>) -> Result<(), Fault> {
        self.received += delivery.batch.len();
        Ok(())
    }
}

fn service() -> AppService {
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

fn requirement() -> Requirement<'static> {
    Requirement {
        id: ID,
        minimum: [1, 0, 0],
        maximum_exclusive: None,
    }
}

fn host(project: canexus_core::app_service::ProjectHandle, schema: String) -> Host<'static> {
    let mut host = Host::new(project, Limits::default()).unwrap();
    host.register(MANIFEST, move || {
        Ok(Counter {
            project,
            schema: schema.clone(),
            count: 0,
            received: 0,
        })
    })
    .unwrap();
    host.set_enabled(ID, true).unwrap();
    host
}

fn saved(id: &str, version: u16) -> SavedPanel {
    SavedPanel::new(id, ID, "counter", version, Placement::Docked).unwrap()
}

#[test]
fn views_share_runtime_but_not_state_and_recreation_fences_stale_input() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = host(project, SCHEMA.to_owned());
    let instance = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFE)
        .unwrap();
    let catalog = Catalog::query(&mut host, &mut service, instance).unwrap();
    let mut workspace = Workspace::new(project);
    workspace.insert(saved("left", 1)).unwrap();
    workspace.insert(saved("right", 1)).unwrap();
    let left = workspace.bind(&host, &service, "left", &catalog).unwrap();
    let right = workspace.bind(&host, &service, "right", &catalog).unwrap();
    workspace.set_state(left, b"left-only").unwrap();
    workspace.set_state(right, b"right-only").unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, left, "increment"),
        Ok(Reply::Command(vec![2]))
    );
    assert_eq!(
        workspace.invoke(&mut host, &mut service, right, "value"),
        Ok(Reply::Readout("2".into()))
    );
    let floating = workspace.recreate(left, Placement::Floating).unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, left, "increment"),
        Err(Error::StaleView)
    );
    assert_eq!(workspace.set_state(left, b"bad"), Err(Error::StaleView));
    let docked = workspace.recreate(floating, Placement::Docked).unwrap();
    assert_eq!(
        workspace.presentation("left").unwrap().saved.state(),
        b"left-only"
    );
    assert_eq!(
        workspace.presentation("right").unwrap().saved.state(),
        b"right-only"
    );
    workspace.hide(docked).unwrap();
    assert_eq!(
        workspace.presentation("left").unwrap().status,
        Status::Hidden
    );
    assert_eq!(
        workspace.invoke(&mut host, &mut service, docked, "increment"),
        Err(Error::StaleView)
    );
    workspace.show("left").unwrap();
    let reopened = workspace.bind(&host, &service, "left", &catalog).unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, reopened, "value"),
        Ok(Reply::Readout("2".into()))
    );
    assert_eq!(
        workspace.invoke(&mut host, &mut service, reopened, "heading"),
        Err(Error::UnknownControl)
    );
    assert_eq!(
        workspace.invoke(&mut host, &mut service, reopened, "discover"),
        Err(Error::Host(HostError::Plugin(Fault(91))))
    );
    host.grant(
        &mut service,
        instance,
        Scope::Project(project),
        Permission::Discover,
    )
    .unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, reopened, "discover"),
        Ok(Reply::Command(vec![1]))
    );
    host.revoke(
        &mut service,
        instance,
        Scope::Project(project),
        Permission::Discover,
    )
    .unwrap();
    assert_eq!(
        workspace.invoke(&mut host, &mut service, reopened, "discover"),
        Err(Error::Host(HostError::Plugin(Fault(91))))
    );
    assert_eq!(
        workspace.invoke(&mut host, &mut service, right, "value"),
        Ok(Reply::Readout("2".into()))
    );
    drop(workspace);
    assert_eq!(host.close_all(&mut service).closed, 1);
}

#[test]
fn restored_placeholders_keep_state_until_compatible_explicit_rebind() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = host(project, SCHEMA.to_owned());
    let instance = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFE)
        .unwrap();
    let catalog = Catalog::query(&mut host, &mut service, instance).unwrap();
    let mut workspace = Workspace::new(project);
    workspace.insert(saved("counter-1", 1)).unwrap();
    let view = workspace
        .bind(&host, &service, "counter-1", &catalog)
        .unwrap();
    workspace.set_state(view, b"filter").unwrap();
    workspace.recreate(view, Placement::Floating).unwrap();
    let bytes = workspace.encode().unwrap();
    let mut restored = Workspace::decode(project, &bytes).unwrap();
    assert_eq!(restored.encode().unwrap(), bytes);
    assert_eq!(
        restored.presentation("counter-1").unwrap().status,
        Status::Placeholder(None)
    );
    assert_eq!(
        restored
            .presentation("counter-1")
            .unwrap()
            .saved
            .placement(),
        Placement::Floating
    );
    host.close(&mut service, instance).unwrap();
    assert_eq!(workspace.prune(&host, &service), 1);
    assert_eq!(
        restored.bind(&host, &service, "counter-1", &catalog),
        Err(Error::Host(HostError::StaleHandle))
    );
    assert_eq!(
        restored.presentation("counter-1").unwrap().saved.state(),
        b"filter"
    );
    host.set_enabled(ID, false).unwrap();
    host.set_enabled(ID, true).unwrap();
    let next = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFE)
        .unwrap();
    let new_catalog = Catalog::query(&mut host, &mut service, next).unwrap();
    let token = restored
        .bind(&host, &service, "counter-1", &new_catalog)
        .unwrap();
    assert_eq!(
        restored.invoke(&mut host, &mut service, view, "increment"),
        Err(Error::StaleView)
    );
    assert_eq!(
        restored.invoke(&mut host, &mut service, token, "value"),
        Ok(Reply::Readout("0".into()))
    );
    assert_eq!(
        restored.presentation("counter-1").unwrap().saved.state(),
        b"filter"
    );
    host.close_all(&mut service);
}

#[test]
fn incompatible_state_and_cross_project_binding_do_not_discard_records() {
    let mut service = service();
    let a = service.open_project(&[SourceId::new(1)]).unwrap();
    let b = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host_a = host(a, SCHEMA.to_owned());
    let instance = host_a
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFE)
        .unwrap();
    let catalog = Catalog::query(&mut host_a, &mut service, instance).unwrap();
    let mut workspace = Workspace::new(a);
    workspace.insert(saved("old", 2)).unwrap();
    assert_eq!(
        workspace.bind(&host_a, &service, "old", &catalog),
        Err(Error::IncompatibleState {
            saved: 2,
            current: 1
        })
    );
    assert_eq!(
        workspace.presentation("old").unwrap().saved.state_version(),
        2
    );
    workspace.reset_unbound_state("old", 1).unwrap();
    let token = workspace.bind(&host_a, &service, "old", &catalog).unwrap();
    assert_eq!(
        workspace.set_state(token, &vec![0; MAX_STATE_BYTES + 1]),
        Err(Error::StateLimit)
    );
    let mut foreign = Workspace::new(b);
    foreign.insert(saved("old", 1)).unwrap();
    assert_eq!(
        foreign.bind(&host_a, &service, "old", &catalog),
        Err(Error::WrongProject)
    );
    service.close_project(a);
    assert!(matches!(
        workspace.invoke(&mut host_a, &mut service, token, "value"),
        Err(Error::Host(_))
    ));
    assert!(matches!(
        workspace.presentation("old").unwrap().status,
        Status::Placeholder(Some(Error::Host(_)))
    ));
    host_a.close_all(&mut service);
}

#[test]
fn invalid_schema_cannot_contribute_controls() {
    let cases = [
        (
            SCHEMA.replace("\"schema_version\":1", "\"schema_version\":2"),
            Error::IncompatibleSchema(2),
        ),
        (
            SCHEMA.replace("\"action\":\"add\"", "\"action\":\"undeclared\""),
            Error::InvalidControl,
        ),
        (
            SCHEMA.replace("\"action\":\"add\"", "\"action\":\"panel.describe\""),
            Error::InvalidControl,
        ),
        (
            SCHEMA.replace("\"request\":[2]", "\"request\":[2,3]"),
            Error::InvalidControl,
        ),
        (
            SCHEMA.replace("\"id\":\"increment\"", "\"id\":\"heading\""),
            Error::InvalidControl,
        ),
        (
            SCHEMA.replace("\"state_version\":1", "\"state_version\":0"),
            Error::InvalidSchema,
        ),
        (
            SCHEMA.replace(
                "\"title\":\"Counter\"",
                "\"title\":\"Counter\",\"path\":\"evil\"",
            ),
            Error::InvalidSchema,
        ),
    ];
    for (schema, expected) in cases {
        let mut service = service();
        let project = service.open_project(&[SourceId::new(1)]).unwrap();
        let mut host = host(project, schema);
        let instance = host
            .open(&mut service, requirement(), CONTRACT_VERSION, LIFE)
            .unwrap();
        assert!(
            matches!(Catalog::query(&mut host, &mut service, instance), Err(error) if error == expected)
        );
        host.close_all(&mut service);
    }
}

#[test]
fn snapshot_validation_and_limits_are_transactional() {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut workspace = Workspace::new(project);
    for index in 0..MAX_VIEWS {
        workspace.insert(saved(&format!("v{index}"), 1)).unwrap();
    }
    assert_eq!(workspace.insert(saved("v0", 1)), Err(Error::DuplicateView));
    assert_eq!(workspace.insert(saved("extra", 1)), Err(Error::ViewLimit));
    let bytes = workspace.encode().unwrap();
    assert_eq!(
        Workspace::decode(project, &bytes)
            .unwrap()
            .encode()
            .unwrap(),
        bytes
    );
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["schema_version"] = 2.into();
    assert!(matches!(
        Workspace::decode(project, &serde_json::to_vec(&value).unwrap()),
        Err(Error::IncompatibleWorkspace(2))
    ));
    value["schema_version"] = 1.into();
    value["panels"][1] = value["panels"][0].clone();
    assert!(matches!(
        Workspace::decode(project, &serde_json::to_vec(&value).unwrap()),
        Err(Error::DuplicateView)
    ));
    value["panels"][1]["id"] = "../invalid".into();
    assert!(matches!(
        Workspace::decode(project, &serde_json::to_vec(&value).unwrap()),
        Err(Error::InvalidIdentity)
    ));
}

#[test]
fn closing_and_recreating_views_does_not_detach_live_capture() {
    let source = SourceId::new(1);
    let mut service = service();
    let project = service.open_project(&[source]).unwrap();
    let owner = service
        .connect(project, Origin::Cli, Instant::now() + LIFE)
        .unwrap();
    service
        .grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .unwrap();
    let ServiceReply::Started(session) = service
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
        panic!("expected virtual CAN session");
    };
    service.disconnect(owner);
    let mut host = host(project, SCHEMA.to_owned());
    let instance = host
        .open(&mut service, requirement(), CONTRACT_VERSION, LIFE)
        .unwrap();
    host.grant(
        &mut service,
        instance,
        Scope::Session(session),
        Permission::ReceiveCapture(source),
    )
    .unwrap();
    let feed = host
        .subscribe_capture(&service, instance, session, source, 4)
        .unwrap();
    let catalog = Catalog::query(&mut host, &mut service, instance).unwrap();
    let mut workspace = Workspace::new(project);
    workspace.insert(saved("counter-1", 1)).unwrap();
    let mut view = workspace
        .bind(&host, &service, "counter-1", &catalog)
        .unwrap();

    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(
        source,
        ClockDomainId::new(1),
        TimestampResolution::new(1, 1).unwrap(),
        &script,
    )
    .unwrap();
    adapter.start().unwrap();
    for (index, frame) in script.iter().enumerate() {
        {
            let StartedProvider::Can(can) = service.capture(session).unwrap() else {
                panic!("CAN");
            };
            let input = can.input();
            assert!(input
                .poll_virtual(input.generation(), &mut adapter, frame.at_tick)
                .unwrap());
        }
        assert_eq!(
            host.poll_capture(&service, instance, feed),
            Ok(Poll::Delivered { events: 1 })
        );
        match index {
            0 => view = workspace.recreate(view, Placement::Floating).unwrap(),
            1 => workspace.hide(view).unwrap(),
            2 => {
                workspace.show("counter-1").unwrap();
                view = workspace
                    .bind(&host, &service, "counter-1", &catalog)
                    .unwrap();
                view = workspace.recreate(view, Placement::Docked).unwrap();
            }
            _ => {}
        }
    }
    assert_eq!(
        workspace.invoke(&mut host, &mut service, view, "received"),
        Ok(Reply::Readout("4".into()))
    );
    assert_eq!(
        host.capture_status(instance, feed).unwrap().received_events,
        4
    );
    drop(workspace);
    assert_eq!(host.poll_capture(&service, instance, feed), Ok(Poll::Empty));
    host.close_all(&mut service);
    service.stop_capture(session).unwrap();
}
