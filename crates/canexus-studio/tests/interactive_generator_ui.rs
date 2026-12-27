//! Standalone renderer regression target, independent of the workspace shell.

use canexus_studio::design_system;
use canexus_studio::interactive_generator_ui;

use eframe::egui;
use interactive_generator_ui::{Channel, Draft, GeneratorUi, Message, Status, View};

#[test]
fn narrow_and_wide_docks_render_without_implicit_transmission() {
    for density in [
        design_system::Density::Compact,
        design_system::Density::Comfortable,
    ] {
        assert_inert_rendering(density);
    }
}

fn assert_inert_rendering(density: design_system::Density) {
    for width in [340.0, 1440.0] {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            for scale in [1.0, 1.5, 2.0] {
                let context = egui::Context::default();
                design_system::configure_theme(&context);
                design_system::configure_density(&context, density);
                context.set_theme(theme);
                context.set_pixels_per_point(scale);
                let mut first = GeneratorUi::default();
                let mut second = GeneratorUi::default();
                let rows = vec![Message {
                    id: "row-1".into(),
                    draft: Draft {
                        channel: "powertrain".into(),
                        ..Draft::default()
                    },
                    signals: Vec::new(),
                    problem: None,
                    dbc_changed: false,
                    status: Status::default(),
                }];
                let channels = [Channel {
                    key: "powertrain".into(),
                    label: "Powertrain".into(),
                    problem: None,
                }];
                for confirmed in [0, 1, 100_000] {
                    let mut rows = rows.clone();
                    rows[0].status.synthetic_confirmed = confirmed;
                    rows[0].status.requested = confirmed;
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 480.0),
                        )),
                        ..Default::default()
                    };
                    let mut output = context.run_ui(input, |ui| {
                        ui.columns(2, |columns| {
                            for (column, (key, state)) in columns
                                .iter_mut()
                                .zip([("first", &mut first), ("second", &mut second)])
                            {
                                assert!(state
                                    .show(
                                        column,
                                        View {
                                            widget_key: key,
                                            rows: &rows,
                                            channels: &channels,
                                            groups: &[],
                                            dbc: &[],
                                            requests: &[],
                                        },
                                        |_, _, _| None,
                                    )
                                    .is_empty());
                            }
                        });
                    });
                    output.textures_delta.clear();
                }
            }
        }
    }
}

/// Exercise the UI start intent against portable definitions and the real
/// scheduler; rendering and request construction alone never start a job.
/// Generation of a virtual measurement, which only the service can create.
fn generation() -> canexus_core::session::Generation {
    use std::time::{Duration, Instant};

    use canexus_core::{
        app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
        ingest::{BatchBudget, IngestConfig},
        session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        },
        SourceId,
    };

    let mut host = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = host.open_project(&[SourceId::new(1)]).unwrap();
    let client = host
        .connect(
            project,
            Origin::Gui,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let Reply::Started(session) = host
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
        panic!("expected virtual measurement");
    };
    session.generation()
}

#[test]
fn explicit_start_intent_uses_shared_scheduler_and_widget_identity() {
    use std::{collections::BTreeMap, time::Duration};

    use canexus_core::{
        event::ChannelId,
        transmit::{
            interactive::{InteractiveOutcome, InteractiveRuntime},
            TargetKind, TxAuthorization, TxConfig, TxScheduler,
        },
    };
    use canexus_project::interactive_generator::{GeneratorConfig, MessageConfig, SendMode};
    use canexus_studio::interactive_generator_host::{project_message, MeasurementIdentities};
    use interactive_generator_ui::Action;

    let generation = generation();
    let channel = ChannelId::new(0);
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(channel, TargetKind::Virtual)
        .unwrap();
    let mut runtime = InteractiveRuntime::new(generation);
    let auth = TxAuthorization::new([channel]);
    let mut config = GeneratorConfig::default();
    config.messages.push(MessageConfig {
        id: "row-1".into(),
        name: "Frame".into(),
        group: None,
        enabled: true,
        channel: "powertrain".into(),
        can_id: 0x123,
        extended: false,
        fd: true,
        brs: true,
        payload: vec![42; 12],
        mode: SendMode::Cyclic,
        period_ms: 10,
        delay_ms: 5,
        repetitions: 2,
        dbc: None,
        waveform: None,
        requested_pgn: None,
    });
    let channels = BTreeMap::from([("powertrain".into(), channel)]);
    let mut identities = MeasurementIdentities::new(generation);
    identities.register("widget-a", &config).unwrap();
    identities.register("widget-b", &config).unwrap();
    // Re-registering after a move must not allocate a new runtime identity.
    identities.register("widget-a", &config).unwrap();
    let first = identities.binding("widget-a", &channels).unwrap();
    let second = identities.binding("widget-b", &channels).unwrap();
    assert_ne!(first.generator, second.generator);
    assert_eq!(first.messages["row-1"], second.messages["row-1"]);
    assert!(identities.binding("missing-widget", &channels).is_err());
    let Action::Start(selected) = Action::Start(vec!["row-1".into()]) else {
        unreachable!();
    };
    let start = first.start(&config, &selected, 1, |_| None).unwrap();
    assert!(scheduler.poll(Duration::ZERO).unwrap().is_empty());
    assert!(runtime
        .apply(
            &mut scheduler,
            start.clone(),
            &TxAuthorization::new([]),
            Duration::ZERO
        )
        .is_err());
    let InteractiveOutcome::Started(first_runs) = runtime
        .apply(&mut scheduler, start, &auth, Duration::ZERO)
        .unwrap()
    else {
        panic!("expected explicit start");
    };
    let InteractiveOutcome::Started(second_runs) = runtime
        .apply(
            &mut scheduler,
            second.start(&config, &selected, 2, |_| None).unwrap(),
            &auth,
            Duration::ZERO,
        )
        .unwrap()
    else {
        panic!("expected second start");
    };
    assert_ne!(first_runs[0].key, second_runs[0].key);
    let snapshot = runtime.snapshot(&scheduler);
    assert_eq!(
        identities
            .status(&snapshot, "widget-a", "row-1")
            .unwrap()
            .run,
        Some(first_runs[0])
    );
    assert_eq!(
        identities
            .status(&snapshot, "widget-b", "row-1")
            .unwrap()
            .run,
        Some(second_runs[0])
    );
    assert!(identities
        .status(&snapshot, "missing-widget", "row-1")
        .is_none());
    let projection = project_message(
        &config.messages[0],
        identities.status(&snapshot, "widget-b", "row-1"),
        false,
        None,
    );
    assert_eq!(projection.id, "row-1");
    assert_eq!(projection.draft.dlc, 9);
    assert_eq!(projection.draft.payload, ["2A"; 12].join(" "));
    assert!(projection.status.active);
    assert!(projection.status.effective_payload.is_none());
    assert!(first
        .start(&config, &["missing".into()], 3, |_| None)
        .is_err());
    assert!(first
        .start(&config, &["row-1".into(), "row-1".into()], 4, |_| None)
        .is_err());
    config.messages[0].channel = "unmapped".into();
    assert!(first.start(&config, &selected, 5, |_| None).is_err());
    config.messages[0].channel = "powertrain".into();
    config.messages[0].dbc = Some(canexus_project::interactive_generator::DbcReference {
        path: "bus.dbc".into(),
        message: "Frame".into(),
        definition: String::new(),
        signals: BTreeMap::new(),
    });
    assert!(first.start(&config, &selected, 6, |_| None).is_err());
    let unresolved = project_message(&config.messages[0], None, false, None);
    assert!(unresolved.problem.is_some());
    assert!(unresolved.signals.is_empty());
    runtime
        .apply(
            &mut scheduler,
            first.stop_generator(7),
            &auth,
            Duration::ZERO,
        )
        .unwrap();
    let due = scheduler.poll(Duration::from_millis(5)).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].job, second_runs[0].job);
    assert_eq!(due[0].frame.data(), &[42; 12]);

    // Command tracking. The worker answers in queue order; when the desktop
    // looks at the answer has no influence on it.
    config.messages[0].dbc = None;
    let mut gate = MeasurementIdentities::new(generation);
    gate.register("widget-a", &config).unwrap();
    let mut worker = InteractiveRuntime::new(generation);
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(channel, TargetKind::Virtual)
        .unwrap();
    let idle = worker.snapshot(&scheduler);
    let queue = std::cell::RefCell::new(Vec::new());
    let enqueue = |request| {
        queue.borrow_mut().push(request);
        Ok(())
    };
    // The worker clock only moves forward.
    let clock = std::cell::Cell::new(Duration::ZERO);
    let run = |worker: &mut InteractiveRuntime, scheduler: &mut TxScheduler| {
        for request in queue.borrow_mut().drain(..) {
            let _ = worker.apply(scheduler, request, &auth, clock.get());
        }
        worker.snapshot(scheduler)
    };
    let row = ["row-1".to_owned()];
    gate.start(
        &idle,
        "widget-a",
        &config,
        &row,
        &channels,
        |_| None,
        enqueue,
    )
    .unwrap();
    assert!(gate.is_pending("widget-a", "row-1"));
    // Stop is never blocked by a start that is still waiting.
    gate.stop(&idle, "widget-a", &row, enqueue).unwrap();
    let stopped = run(&mut worker, &mut scheduler);
    // Two commands were processed between two looks at the snapshot.
    gate.reconcile(&stopped);
    assert!(!gate.is_pending("widget-a", "row-1"));
    assert_eq!(gate.notice("widget-a", "row-1"), None);
    clock.set(Duration::from_secs(1));
    assert!(scheduler.poll(clock.get()).unwrap().is_empty());

    gate.start(
        &stopped,
        "widget-a",
        &config,
        &row,
        &channels,
        |_| None,
        enqueue,
    )
    .unwrap();
    let running = run(&mut worker, &mut scheduler);
    gate.reconcile(&running);
    assert_eq!(
        gate.accepted_payload("widget-a", "row-1"),
        Some(&[42_u8; 12][..])
    );
    let job = running.messages.values().next().unwrap().run;
    // An unchanged definition is not sent again.
    gate.update_running(
        &running,
        "widget-a",
        &config,
        |_| None,
        |_| panic!("nothing changed"),
    )
    .unwrap();
    // A full queue loses nothing: the change is offered again.
    config.messages[0].payload = vec![7; 12];
    assert!(gate
        .update_running(
            &running,
            "widget-a",
            &config,
            |_| None,
            |_| Err("queue full".into())
        )
        .is_err());
    gate.update_running(&running, "widget-a", &config, |_| None, enqueue)
        .unwrap();
    let changed = run(&mut worker, &mut scheduler);
    gate.reconcile(&changed);
    assert_eq!(
        gate.accepted_payload("widget-a", "row-1"),
        Some(&[7_u8; 12][..])
    );
    assert_eq!(changed.messages.values().next().unwrap().run, job);

    // A refused change names the reason; the old value keeps running.
    config.messages[0].payload = vec![7; 8];
    gate.update_running(&changed, "widget-a", &config, |_| None, enqueue)
        .unwrap();
    let refused = run(&mut worker, &mut scheduler);
    gate.reconcile(&refused);
    assert!(gate
        .notice("widget-a", "row-1")
        .is_some_and(|notice| notice.contains("previous value is still sent")));
    assert_eq!(
        gate.accepted_payload("widget-a", "row-1"),
        Some(&[7_u8; 12][..])
    );

    // Clearing Use withdraws the running row, deleting its widget as well.
    config.messages[0].enabled = false;
    assert_eq!(gate.withdrawn_rows(&refused, "widget-a", &config), row);
    gate.stop_removed(&refused, |_| true, |_| panic!("the widget exists"))
        .unwrap();
    assert!(gate
        .stop_removed(&refused, |_| false, |_| Err("queue full".into()))
        .is_err());
    gate.stop_removed(&refused, |_| false, enqueue).unwrap();
    // Asked for once, not with every frame until the worker answers.
    gate.stop_removed(&refused, |_| false, |_| panic!("already requested"))
        .unwrap();
    let removed = run(&mut worker, &mut scheduler);
    gate.reconcile(&removed);
    clock.set(Duration::from_secs(9));
    assert!(scheduler.poll(clock.get()).unwrap().is_empty());

    // The refusal of a disabled row reaches the row.
    config.messages[0].enabled = true;
    config.messages[0].payload = vec![42; 12];
    gate.start(
        &removed,
        "widget-a",
        &config,
        &row,
        &channels,
        |_| None,
        enqueue,
    )
    .unwrap();
    let denied = queue.borrow_mut().pop().unwrap();
    worker.refuse(
        denied.serial,
        canexus_core::transmit::interactive::InteractiveError::HostDenied("not armed".into()),
    );
    gate.reconcile(&worker.snapshot(&scheduler));
    assert_eq!(
        gate.notice("widget-a", "row-1"),
        Some("Not started: not armed")
    );
}

#[test]
fn clipboard_round_trip_preserves_definitions_and_allocates_fresh_ids() {
    use canexus_project::interactive_generator::{
        GeneratorConfig, MessageConfig, MessageGroup, SendMode,
    };
    use canexus_studio::interactive_generator_host::{copy_messages, paste_messages};

    let mut config = GeneratorConfig::default();
    config.groups.push(MessageGroup {
        id: "group-a".into(),
        name: "Group A".into(),
    });
    config.messages.push(MessageConfig {
        id: "row-a".into(),
        name: "Frame".into(),
        group: Some("group-a".into()),
        enabled: true,
        channel: "powertrain".into(),
        can_id: 0x123,
        extended: false,
        fd: true,
        brs: true,
        payload: vec![42; 12],
        mode: SendMode::Cyclic,
        period_ms: 10,
        delay_ms: 5,
        repetitions: 2,
        dbc: None,
        waveform: None,
        requested_pgn: None,
    });
    let text = copy_messages(&config, &["row-a".into()]).unwrap();
    let candidate = paste_messages(&config, &text).unwrap();
    assert_eq!(candidate.messages.len(), 2);
    assert_eq!(candidate.groups.len(), 2);
    assert_ne!(candidate.messages[0].id, candidate.messages[1].id);
    assert_ne!(candidate.groups[0].id, candidate.groups[1].id);
    let mut copied = candidate.messages[1].clone();
    assert_eq!(copied.group.as_ref(), Some(&candidate.groups[1].id));
    copied.id.clone_from(&config.messages[0].id);
    copied.group.clone_from(&config.messages[0].group);
    assert!(!copied.enabled, "a pasted row must not be ready to send");
    copied.enabled = true;
    assert_eq!(copied, config.messages[0]);
    assert!(copy_messages(&config, &["missing".into()]).is_err());
    assert!(paste_messages(&config, "invalid config").is_err());
    assert_eq!(config.messages.len(), 1);
}

/// REQ-J1939-009: the request goes through the shared scheduler and stops when
/// an ECU turns out to have the same address.
#[test]
fn a_request_stops_and_says_why_when_an_ecu_has_its_source_address() {
    use std::{collections::BTreeMap, time::Duration};

    use canexus_core::{
        can::CanId,
        event::ChannelId,
        transmit::{
            interactive::InteractiveRuntime, TargetKind, TxAuthorization, TxConfig, TxScheduler,
        },
    };
    use canexus_project::interactive_generator::{GeneratorConfig, MessageConfig, SendMode};
    use canexus_studio::interactive_generator_host::{project_message, MeasurementIdentities};

    let generation = generation();
    let channel = ChannelId::new(0);
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(channel, TargetKind::Virtual)
        .unwrap();
    let auth = TxAuthorization::new([channel]);
    let mut worker = InteractiveRuntime::new(generation);
    let mut config = GeneratorConfig::default();
    config.messages.push(MessageConfig {
        id: "vin".into(),
        name: "Request VIN".into(),
        group: None,
        enabled: true,
        channel: "drive".into(),
        can_id: 0x18EA_FFF9,
        extended: true,
        fd: false,
        brs: false,
        payload: Vec::new(),
        mode: SendMode::Cyclic,
        period_ms: 1000,
        delay_ms: 0,
        repetitions: 0,
        dbc: None,
        waveform: None,
        requested_pgn: Some(0xFEEC),
    });
    let channels = BTreeMap::from([("drive".to_owned(), channel)]);
    let row = ["vin".to_owned()];
    let mut ids = MeasurementIdentities::new(generation);
    ids.register("widget", &config).unwrap();
    let start = |ids: &mut MeasurementIdentities,
                 worker: &mut InteractiveRuntime,
                 scheduler: &mut TxScheduler,
                 now| {
        let snapshot = worker.snapshot(scheduler);
        ids.start(
            &snapshot,
            "widget",
            &config,
            &row,
            &channels,
            |_| None,
            |request| {
                let _ = worker.apply(scheduler, request, &auth, now);
                Ok(())
            },
        )
        .unwrap();
        ids.reconcile(&worker.snapshot(scheduler));
    };
    start(&mut ids, &mut worker, &mut scheduler, Duration::ZERO);
    assert_eq!(ids.notice("widget", "vin"), None);
    let sent = scheduler.poll(Duration::ZERO).unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].frame.id().raw(), 0x18EA_FFF9);
    assert_eq!(sent[0].frame.data(), [0xEC, 0xFE, 0x00]);

    let ecu = CanId::extended(0x18FE_CAF9).unwrap();
    assert!(worker.observe_received(&mut scheduler, channel, ecu));
    let snapshot = worker.snapshot(&scheduler);
    let status = ids.status(&snapshot, "widget", "vin");
    let shown = project_message(&config.messages[0], status, false, None);
    assert!(!shown.status.active);
    let reason = shown.status.error.unwrap();
    assert!(reason.contains("0xF9"), "{reason}");
    let later = Duration::from_secs(5);
    assert!(scheduler.poll(later).unwrap().is_empty());

    // Starting again is refused with the same reason.
    start(&mut ids, &mut worker, &mut scheduler, later);
    let notice = ids.notice("widget", "vin").unwrap();
    assert!(notice.contains("0xF9"), "{notice}");
    assert!(scheduler.poll(later).unwrap().is_empty());
}

/// REQ-TX-025, IG-E2E-06: a running job never mixes two DBC definitions.
#[test]
fn a_running_row_keeps_its_accepted_values_when_the_dbc_changes() {
    use std::{collections::BTreeMap, time::Duration};

    use canexus_core::{
        can::CanId,
        dbc::{import::import_dbc, DbcSourceId},
        event::ChannelId,
        transmit::{
            interactive::InteractiveRuntime, TargetKind, TxAuthorization, TxConfig, TxScheduler,
        },
    };
    use canexus_project::{
        interactive_generator::{DbcReference, GeneratorConfig, MessageConfig, SendMode},
        interactive_generator_binding::ResolvedDbc,
    };
    use canexus_studio::interactive_generator_host::{project_message, MeasurementIdentities};

    let resolve = |factor: u32| {
        let text = format!(
            "VERSION \"\"\nBU_: E\nBO_ 100 M: 1 E\n SG_ S : 0|8@1+ ({factor},0) [0|0] \"\" E\n"
        );
        let import = import_dbc(DbcSourceId::new(1), true, &text).unwrap();
        let (id, message) = import.source.into_messages().next().unwrap();
        ResolvedDbc {
            path: "bus.dbc".into(),
            id,
            definition: message.definition_id(),
            message,
        }
    };
    let generation = generation();
    let channel = ChannelId::new(0);
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(channel, TargetKind::Virtual)
        .unwrap();
    let auth = TxAuthorization::new([channel]);
    let mut worker = InteractiveRuntime::new(generation);
    let mut config = GeneratorConfig::default();
    config.messages.push(MessageConfig {
        id: "row".into(),
        name: "M".into(),
        group: None,
        enabled: true,
        channel: "drive".into(),
        can_id: CanId::standard(100).unwrap().raw(),
        extended: false,
        fd: false,
        brs: false,
        payload: Vec::new(),
        mode: SendMode::Cyclic,
        period_ms: 10,
        delay_ms: 0,
        repetitions: 0,
        dbc: Some(DbcReference {
            path: "bus.dbc".into(),
            message: "M".into(),
            definition: resolve(1).definition,
            signals: BTreeMap::from([("S".into(), 8.0)]),
        }),
        waveform: None,
        requested_pgn: None,
    });
    let channels = BTreeMap::from([("drive".to_owned(), channel)]);
    let mut ids = MeasurementIdentities::new(generation);
    ids.register("widget", &config).unwrap();
    ids.start(
        &worker.snapshot(&scheduler),
        "widget",
        &config,
        &["row".to_owned()],
        &channels,
        |_| Some(resolve(1)),
        |request| {
            let _ = worker.apply(&mut scheduler, request, &auth, Duration::ZERO);
            Ok(())
        },
    )
    .unwrap();
    ids.reconcile(&worker.snapshot(&scheduler));
    let sent = scheduler.poll(Duration::ZERO).unwrap();
    assert_eq!(sent[0].frame.data(), [8]);

    // Neither the new scaling nor an edit on top of it reaches the job.
    for value in [8.0, 20.0] {
        let reference = config.messages[0].dbc.as_mut().unwrap();
        reference.signals.insert("S".into(), value);
        ids.update_running(
            &worker.snapshot(&scheduler),
            "widget",
            &config,
            |_| Some(resolve(2)),
            |_| panic!("no change may be sent"),
        )
        .unwrap();
    }
    let sent = scheduler.poll(Duration::from_millis(10)).unwrap();
    assert_eq!(sent[0].frame.data(), [8]);
    let snapshot = worker.snapshot(&scheduler);
    let status = ids.status(&snapshot, "widget", "row");
    let shown = project_message(&config.messages[0], status, false, Some(&resolve(2)));
    assert!(shown.status.active && shown.dbc_changed && shown.problem.is_some());
    assert_eq!(ids.accepted_payload("widget", "row"), Some(&[8][..]));
}
