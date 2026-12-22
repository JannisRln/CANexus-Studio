//! Experimental host-rendered Trace View descriptor contract (REQ-TRACE-067).

use canexus_core::{
    app_service::AppService,
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, IngestConfig},
    plugin_host::{
        trace_view::{
            resolve, validate, Binding, Catalog, Column, Error, Field, Mode, Resolution, Summary,
            Value, MAX_COLUMNS, MAX_DESCRIPTOR_BYTES, MAX_ROWS, MAX_ROWS_REQUEST_BYTES,
            MAX_SETTINGS_BYTES, MAX_VALUE_COLUMNS,
        },
        Action, Capabilities, Context, Fault, Host, Kind, Limits, Manifest, Requirement, Runtime,
        CONTRACT_VERSION,
    },
    session::{provider::CaptureProviders, FlushClock, SessionConfig},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::time::Duration;

const ID: &str = "example.trace-views";
const DESCRIPTOR: &str = r#"{"schema_version":1,"views":[{"id":"overview","title":"Body overview","settings_version":2,"modes":["fixed","chronological"],"columns":[{"field":"name","title":"Message"},{"field":"interpretation"},{"field":"age"},{"field":"status"},{"field":"id"}],"summary":"all","actions":[{"id":"explain","label":"Explain row","action":"explain","request":[1]}]}]}"#;

const ACTIONS: &[Action<'static>] = &[
    Action {
        id: "trace_view.describe",
        title: "Trace views",
        max_request_bytes: 0,
        max_reply_bytes: 4096,
    },
    Action {
        id: "explain",
        title: "Explain",
        max_request_bytes: 1,
        max_reply_bytes: 64,
    },
];

fn manifest(actions: &'static [Action<'static>]) -> Manifest<'static> {
    Manifest {
        id: ID,
        version: [1, 2, 0],
        contract_version: CONTRACT_VERSION,
        kind: Kind::Panel,
        capabilities: Capabilities::default(),
        actions,
    }
}

struct Describer(String);

impl Runtime for Describer {
    fn invoke(
        &mut self,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
        _context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        match action {
            "trace_view.describe" => {
                let bytes = self.0.as_bytes();
                reply
                    .get_mut(..bytes.len())
                    .ok_or(Fault(2))?
                    .copy_from_slice(bytes);
                Ok(bytes.len())
            }
            "explain" => {
                let text: &[u8] = if request == [1] {
                    b"Body overview row"
                } else {
                    b"\x07"
                };
                reply[..text.len()].copy_from_slice(text);
                Ok(text.len())
            }
            _ => Err(Fault(1)),
        }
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

fn query(actions: &'static [Action<'static>], descriptor: &str) -> Result<Option<Catalog>, Error> {
    with_host(actions, descriptor, |_, _, catalog| catalog)
}

fn with_host<T>(
    actions: &'static [Action<'static>],
    descriptor: &str,
    then: impl FnOnce(&mut Host<'static>, &mut AppService, Result<Option<Catalog>, Error>) -> T,
) -> T {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = Host::new(project, Limits::default()).unwrap();
    let descriptor = descriptor.to_owned();
    host.register(manifest(actions), move || Ok(Describer(descriptor.clone())))
        .unwrap();
    host.set_enabled(ID, true).unwrap();
    let instance = host
        .open(
            &mut service,
            Requirement {
                id: ID,
                minimum: [1, 0, 0],
                maximum_exclusive: None,
            },
            CONTRACT_VERSION,
            Duration::from_secs(60),
        )
        .unwrap();
    let catalog = Catalog::query(&mut host, &mut service, instance);
    then(&mut host, &mut service, catalog)
}

#[test]
fn a_live_provider_describes_host_rendered_views_through_the_dispatcher() {
    let catalog = query(ACTIONS, DESCRIPTOR).unwrap().unwrap();
    assert_eq!(catalog.plugin_id(), ID);
    assert_eq!(catalog.plugin_version(), [1, 2, 0]);
    let view = &catalog.views()[0];
    assert_eq!(view.title, "Body overview");
    assert_eq!(view.summary, Summary::All);
    assert!(view.supports(Mode::Chronological));
    let fixed: Vec<_> = view
        .columns_in(Mode::Fixed)
        .filter_map(Column::field)
        .collect();
    let chrono: Vec<_> = view
        .columns_in(Mode::Chronological)
        .filter_map(Column::field)
        .collect();
    assert_eq!(
        fixed,
        [
            Field::Name,
            Field::Interpretation,
            Field::Age,
            Field::Status,
            Field::Id
        ]
    );
    // Fixed-only fields are omitted by the host, never rejected or invented.
    assert_eq!(chrono, [Field::Name, Field::Interpretation, Field::Id]);
    assert_eq!(view.actions[0].action, "explain");
}

#[test]
fn a_plugin_without_the_describe_action_contributes_no_views() {
    const NONE: &[Action<'static>] = &[Action {
        id: "explain",
        title: "Explain",
        max_request_bytes: 1,
        max_reply_bytes: 64,
    }];
    assert_eq!(query(NONE, DESCRIPTOR), Ok(None));
    const UNBOUNDED: &[Action<'static>] = &[Action {
        id: "trace_view.describe",
        title: "Trace views",
        max_request_bytes: 0,
        max_reply_bytes: MAX_DESCRIPTOR_BYTES + 1,
    }];
    assert_eq!(
        query(UNBOUNDED, DESCRIPTOR),
        Err(Error::MissingDescribeAction)
    );
}

#[test]
fn invalid_incompatible_and_over_budget_descriptors_are_rejected() {
    let reject = |json: &str| validate(json.as_bytes(), ACTIONS).unwrap_err();
    let view = |body: &str| format!(r#"{{"schema_version":1,"views":[{{{body}}}]}}"#);
    assert_eq!(
        reject(r#"{"schema_version":2,"views":[]}"#),
        Error::IncompatibleSchema(2)
    );
    assert_eq!(
        reject(r#"{"schema_version":1,"views":[]}"#),
        Error::InvalidSchema
    );
    assert_eq!(reject("not json"), Error::InvalidSchema);
    // Unknown fields and egui-like layout data are not part of the contract.
    assert_eq!(
        reject(&view(
            r#""id":"a","title":"A","settings_version":1,"modes":["fixed"],"columns":[{"field":"id"}],"widget":"egui""#
        )),
        Error::InvalidSchema
    );
    assert_eq!(
        reject(&view(
            r#""id":"Bad Id","title":"A","settings_version":1,"modes":["fixed"],"columns":[{"field":"id"}]"#
        )),
        Error::InvalidView
    );
    assert_eq!(
        reject(&view(
            r#""id":"a","title":"A","settings_version":0,"modes":["fixed"],"columns":[{"field":"id"}]"#
        )),
        Error::InvalidView
    );
    assert_eq!(
        reject(&view(
            r#""id":"a","title":"A","settings_version":1,"modes":["fixed"],"columns":[{"field":"id"},{"field":"id"}]"#
        )),
        Error::InvalidColumn
    );
    // A Chronological view of only Fixed fields would show nothing.
    assert_eq!(
        reject(&view(
            r#""id":"a","title":"A","settings_version":1,"modes":["chronological"],"columns":[{"field":"age"}]"#
        )),
        Error::InvalidColumn
    );
    // Actions must name a declared, bounded, non-describe action.
    for action in [
        r#"{"id":"x","label":"X","action":"undeclared"}"#,
        r#"{"id":"x","label":"X","action":"trace_view.describe"}"#,
        r#"{"id":"x","label":"X","action":"explain","request":[1,2]}"#,
    ] {
        assert_eq!(
            reject(&view(&format!(
                r#""id":"a","title":"A","settings_version":1,"modes":["fixed"],"columns":[{{"field":"id"}}],"actions":[{action}]"#
            ))),
            Error::InvalidAction
        );
    }
    let many: Vec<_> = (0..=MAX_COLUMNS).map(|_| r#"{"field":"id"}"#).collect();
    assert_eq!(
        reject(&view(&format!(
            r#""id":"a","title":"A","settings_version":1,"modes":["fixed"],"columns":[{}]"#,
            many.join(",")
        ))),
        Error::InvalidColumn
    );
    let huge = format!("{DESCRIPTOR}{}", " ".repeat(MAX_DESCRIPTOR_BYTES));
    assert_eq!(reject(&huge), Error::InvalidSchema);
    // A failed query contributes nothing.
    assert_eq!(
        query(ACTIONS, r#"{"schema_version":1,"views":[]}"#),
        Err(Error::InvalidSchema)
    );
}

#[test]
fn saved_bindings_resolve_or_fall_back_without_losing_settings() {
    let catalog = Catalog::from_reply(ID, [1, 2, 0], DESCRIPTOR.as_bytes(), ACTIONS).unwrap();
    let mut binding = Binding::new(&catalog, &catalog.views()[0]);
    binding.settings = b"opaque".to_vec();
    binding.validate().unwrap();
    assert!(
        matches!(resolve([&catalog], &binding), Resolution::Ready(view) if view.id == "overview")
    );
    assert_eq!(resolve([], &binding), Resolution::MissingProvider);
    let mut other = binding.clone();
    other.view_id = "gone".into();
    assert_eq!(resolve([&catalog], &other), Resolution::MissingView);
    let mut old = binding.clone();
    old.settings_version = 1;
    assert_eq!(
        resolve([&catalog], &old),
        Resolution::IncompatibleSettings {
            saved: 1,
            current: 2
        }
    );
    // A round trip preserves the opaque settings verbatim.
    let json = serde_json::to_string(&binding).unwrap();
    assert_eq!(serde_json::from_str::<Binding>(&json).unwrap(), binding);
    let mut big = binding;
    big.settings = vec![0; MAX_SETTINGS_BYTES + 1];
    assert_eq!(big.validate(), Err(Error::InvalidBinding));
}

#[test]
fn context_actions_run_only_through_the_checked_descriptor_binding() {
    with_host(ACTIONS, DESCRIPTOR, |host, service, catalog| {
        let catalog = catalog.unwrap().unwrap();
        assert_eq!(
            catalog.invoke(host, service, "overview", "explain"),
            Ok("Body overview row".to_owned())
        );
        assert_eq!(
            catalog.invoke(host, service, "overview", "missing"),
            Err(Error::UnknownAction)
        );
        assert_eq!(
            catalog.invoke(host, service, "gone", "explain"),
            Err(Error::UnknownView)
        );
        // A detached catalog (e.g. restored from text) cannot run commands.
        let detached = Catalog::from_reply(ID, [1, 2, 0], DESCRIPTOR.as_bytes(), ACTIONS).unwrap();
        assert_eq!(
            detached.invoke(host, service, "overview", "explain"),
            Err(Error::Unbound)
        );
    });
}

const VALUES: &str = r#"{"schema_version":1,"views":[{"id":"v","title":"V","settings_version":1,"modes":["fixed","chronological"],"columns":[{"field":"id"},{"value":{"id":"n","kind":"number","unit":"V","decimals":1},"title":"N"},{"value":{"id":"i","kind":"integer"},"title":"I"},{"value":{"id":"b","kind":"boolean"},"title":"B"},{"value":{"id":"t","kind":"text"},"title":"T"}]}]}"#;
const ROWS: &[Action<'static>] = &[
    ACTIONS[0],
    Action {
        id: "trace_view.rows",
        title: "Values",
        max_request_bytes: MAX_ROWS_REQUEST_BYTES,
        max_reply_bytes: 4096,
    },
];

/// Replies to row requests with fixed text after checking the request frame.
struct Computer(&'static str);

impl Runtime for Computer {
    fn invoke(
        &mut self,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
        _context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        let text = if action == "trace_view.rows" {
            // View ID, then a CXB2 CAN chunk with the exact frame count.
            assert_eq!(&request[..7], b"\x01\0vCXB2");
            assert_eq!(request[7], 1);
            assert_eq!(request[3 + 40], 1);
            assert_eq!(request[3 + 120], 7, "sequence");
            assert_eq!(request.len(), 3 + 120 + 60 + 2);
            assert!(request.ends_with(&[0xAB, 0xCD]));
            self.0
        } else {
            VALUES
        };
        reply[..text.len()].copy_from_slice(text.as_bytes());
        Ok(text.len())
    }
}

fn frame() -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: 7,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[0xAB, 0xCD],
        )
        .unwrap(),
    }
}

fn compute(
    reply: &'static str,
    receive_capture: bool,
    view: &str,
    rows: &[Observed<CanFrame>],
) -> Result<Vec<Vec<Value>>, Error> {
    let mut service = service();
    let project = service.open_project(&[SourceId::new(1)]).unwrap();
    let mut host = Host::new(project, Limits::default()).unwrap();
    let manifest = Manifest {
        capabilities: Capabilities {
            receive_capture,
            ..Capabilities::default()
        },
        ..manifest(ROWS)
    };
    host.register(manifest, move || Ok(Computer(reply)))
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
    Catalog::query(&mut host, &mut service, instance)?
        .unwrap()
        .rows(&mut host, &mut service, view, rows)
}

#[test]
fn plugin_columns_return_typed_values_for_the_requested_frames() {
    assert_eq!(
        compute(
            r#"{"rows":[[1.5,18446744073709551615,true,"ok"]]}"#,
            true,
            "v",
            &[frame()]
        ),
        Ok(vec![vec![
            Value::Number(1.5),
            Value::Integer(i128::from(u64::MAX)),
            Value::Boolean(true),
            Value::Text("ok".into())
        ]])
    );
    // Not applicable and invalid stay distinct; a number accepts an integer.
    assert_eq!(
        compute(
            r#"{"rows":[[2,null,{"invalid":"CRC"},""]]}"#,
            true,
            "v",
            &[frame()]
        ),
        Ok(vec![vec![
            Value::Number(2.0),
            Value::Missing,
            Value::Invalid("CRC".into()),
            Value::Text(String::new())
        ]])
    );
}

#[test]
fn plugin_column_replies_and_requests_are_checked_as_a_whole() {
    for reply in [
        r#"{"rows":[]}"#,
        r#"{"rows":[[1,1,true,"a"],[1,1,true,"a"]]}"#,
        r#"{"rows":[[1,1,true]]}"#,
        r#"{"rows":[["1",1,true,"a"]]}"#,
        r#"{"rows":[[1,1.5,true,"a"]]}"#,
        r#"{"rows":[[1,1,1,"a"]]}"#,
        r#"{"rows":[[1,1,true,"a\n"]]}"#,
        r#"{"rows":[[1,1,true,{"invalid":""}]]}"#,
        r#"{"rows":[[1,1,true,{"error":"x"}]]}"#,
        r#"{"rows":[[1,1,true,"a"]],"more":1}"#,
        "not json",
    ] {
        assert_eq!(
            compute(reply, true, "v", &[frame()]),
            Err(Error::InvalidReply),
            "{reply}"
        );
    }
    // No frame leaves the host without the declared capability.
    assert_eq!(
        compute("", false, "v", &[frame()]),
        Err(Error::MissingRowCapability)
    );
    assert_eq!(compute("", true, "x", &[frame()]), Err(Error::UnknownView));
    assert_eq!(compute("", true, "v", &[]), Err(Error::InvalidRowRequest));
    assert_eq!(
        compute("", true, "v", &[frame(); MAX_ROWS + 1]),
        Err(Error::InvalidRowRequest)
    );
}

#[test]
fn plugin_column_descriptors_are_validated() {
    let check = |columns: &str, actions| {
        validate(
            format!(r#"{{"schema_version":1,"views":[{{"id":"a","title":"A","settings_version":1,"modes":["fixed"],"columns":[{columns}]}}]}}"#).as_bytes(),
            actions,
        )
        .map(|_| ())
    };
    let column = |id: &str| format!(r#"{{"value":{{"id":"{id}","kind":"text"}},"title":"T"}}"#);
    assert_eq!(check(&column("a"), ROWS), Ok(()));
    // The rows action must be declared and accept a full request.
    assert_eq!(check(&column("a"), ACTIONS), Err(Error::InvalidAction));
    for bad in [
        r#"{"value":{"id":"a","kind":"text"}}"#.to_owned(),
        r#"{"value":{"id":"a","kind":"text","decimals":1},"title":"T"}"#.to_owned(),
        r#"{"value":{"id":"a","kind":"number","decimals":10},"title":"T"}"#.to_owned(),
        r#"{"value":{"id":"a","kind":"number","unit":""},"title":"T"}"#.to_owned(),
        [column("a"), column("a")].join(","),
        (0..=MAX_VALUE_COLUMNS)
            .map(|index| column(&format!("c{index}")))
            .collect::<Vec<_>>()
            .join(","),
    ] {
        assert_eq!(check(&bad, ROWS), Err(Error::InvalidColumn), "{bad}");
    }
    for bad in [
        r#"{"title":"T"}"#,
        r#"{"field":"id","value":{"id":"a","kind":"text"},"title":"T"}"#,
        r#"{"value":{"id":"a","kind":"color"},"title":"T"}"#,
    ] {
        assert_eq!(check(bad, ROWS), Err(Error::InvalidSchema), "{bad}");
    }
    let views = validate(VALUES.as_bytes(), ROWS).unwrap();
    let json = serde_json::to_string(&views[0]).unwrap();
    assert_eq!(
        serde_json::from_str::<canexus_core::plugin_host::trace_view::View>(&json).unwrap(),
        views[0]
    );
}
