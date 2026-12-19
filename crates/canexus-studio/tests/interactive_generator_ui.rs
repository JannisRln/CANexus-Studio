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
                    status: Status::default(),
                }];
                let channels = [Channel {
                    key: "powertrain".into(),
                    label: "Powertrain".into(),
                    ready: true,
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
#[test]
fn explicit_start_intent_uses_shared_scheduler_and_widget_identity() {
    use std::{
        collections::BTreeMap,
        time::{Duration, Instant},
    };

    use canexus_core::{
        app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
        event::ChannelId,
        ingest::{BatchBudget, IngestConfig},
        session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        },
        transmit::{
            interactive::{InteractiveOutcome, InteractiveRuntime},
            TargetKind, TxAuthorization, TxConfig, TxScheduler,
        },
        SourceId,
    };
    use canexus_project::interactive_generator::{GeneratorConfig, MessageConfig, SendMode};
    use canexus_studio::interactive_generator_host::{
        project_message, CommandProgress, CommandUncertainty, MeasurementIdentities,
    };
    use interactive_generator_ui::Action;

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
    let generation = session.generation();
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
    });
    let channels = BTreeMap::from([("powertrain".into(), channel)]);
    let mut identities = MeasurementIdentities::new(generation);
    identities.register("widget-a", &config).unwrap();
    identities.register("widget-b", &config).unwrap();
    // Re-registering after a move must not allocate a new runtime identity.
    identities.register("widget-a", &config).unwrap();
    assert_eq!(identities.next_serial().unwrap(), 1);
    assert_eq!(identities.next_serial().unwrap(), 2);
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
    assert!(identities.result(&snapshot, 1).is_none());
    assert!(matches!(
        identities.result(&snapshot, 2),
        Some(Ok(InteractiveOutcome::Started(_)))
    ));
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

    // A real worker result is correlated once, even when two widgets compete
    // for the single-slot acknowledgement channel.
    let mut gate = MeasurementIdentities::new(generation);
    gate.register("widget-a", &GeneratorConfig::default())
        .unwrap();
    // Use a fresh worker: the serial namespace belongs to one measurement host.
    let mut worker = InteractiveRuntime::new(generation);
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    let initial = worker.snapshot(&scheduler);
    let mut commands = Vec::new();
    let timeout = Duration::from_secs(1);
    let mut stop_all_requests = 0;
    let serial = gate
        .submit_stop(
            &initial,
            Duration::ZERO,
            timeout,
            |ids, serial| Ok(ids.binding("widget-a", &channels)?.stop_generator(serial)),
            |request| {
                commands.push(request);
                Ok(())
            },
            || stop_all_requests += 1,
        )
        .unwrap();
    assert_eq!(stop_all_requests, 0);
    assert_eq!(
        gate.observe(Some(&initial), Duration::ZERO),
        CommandProgress::Waiting(serial)
    );
    assert!(gate
        .submit_stop(
            &initial,
            Duration::ZERO,
            timeout,
            |ids, serial| Ok(ids.binding("widget-a", &channels)?.stop_generator(serial)),
            |_| panic!("pending command must prevent enqueue"),
            || stop_all_requests += 1,
        )
        .is_err());
    assert_eq!(stop_all_requests, 1);
    assert_eq!(
        gate.observe(Some(&initial), Duration::ZERO),
        CommandProgress::Waiting(serial)
    );
    worker
        .apply(
            &mut scheduler,
            commands.pop().unwrap(),
            &auth,
            Duration::ZERO,
        )
        .unwrap();
    let acknowledged = worker.snapshot(&scheduler);
    assert!(matches!(
        gate.observe(Some(&acknowledged), Duration::ZERO),
        CommandProgress::Resolved {
            serial: reported,
            outcome: Ok(InteractiveOutcome::Stopped(_)),
        } if reported == serial
    ));
    assert_eq!(
        gate.observe(Some(&acknowledged), Duration::ZERO),
        CommandProgress::Idle
    );
    let lost = gate
        .submit(
            &acknowledged,
            Duration::ZERO,
            timeout,
            |ids, serial| Ok(ids.binding("widget-a", &channels)?.stop_generator(serial)),
            |_| Ok(()),
        )
        .unwrap();
    assert_eq!(
        gate.observe(Some(&acknowledged), timeout),
        CommandProgress::Uncertain {
            serial: lost,
            reason: CommandUncertainty::TimedOut,
        }
    );
    assert!(gate
        .submit(
            &acknowledged,
            timeout,
            timeout,
            |ids, serial| Ok(ids.binding("widget-a", &channels)?.stop_generator(serial)),
            |_| panic!("uncertain command must prevent enqueue"),
        )
        .is_err());
    let mut late = acknowledged.clone();
    late.last_result = Some((lost, Ok(InteractiveOutcome::Stopped(0))));
    assert_eq!(
        gate.observe(Some(&late), timeout),
        CommandProgress::Uncertain {
            serial: lost,
            reason: CommandUncertainty::TimedOut,
        }
    );

    // The first observation may itself occur after the deadline, for
    // example when the native host has stalled. A matching serial alone
    // cannot establish when the worker produced its result.
    let mut gate = MeasurementIdentities::new(generation);
    gate.register("widget-a", &GeneratorConfig::default())
        .unwrap();
    let serial = gate
        .submit(
            &initial,
            Duration::ZERO,
            timeout,
            |ids, serial| Ok(ids.binding("widget-a", &channels)?.stop_generator(serial)),
            |_| Ok(()),
        )
        .unwrap();
    let mut late = initial.clone();
    late.last_result = Some((serial, Ok(InteractiveOutcome::Stopped(0))));
    assert_eq!(
        gate.observe(Some(&late), timeout),
        CommandProgress::Uncertain {
            serial,
            reason: CommandUncertainty::TimedOut,
        }
    );
    assert!(gate
        .submit(
            &late,
            timeout,
            timeout,
            |ids, serial| Ok(ids.binding("widget-a", &channels)?.stop_generator(serial)),
            |_| panic!("late acknowledgement must not reopen dispatch"),
        )
        .is_err());

    let mut gate = MeasurementIdentities::new(generation);
    gate.register("widget-a", &GeneratorConfig::default())
        .unwrap();
    let serial = gate
        .submit(
            &initial,
            Duration::ZERO,
            timeout,
            |ids, serial| Ok(ids.binding("widget-a", &channels)?.stop_generator(serial)),
            |_| Ok(()),
        )
        .unwrap();
    let mut ended = initial.clone();
    ended.closed = true;
    ended.last_result = Some((serial, Ok(InteractiveOutcome::Stopped(0))));
    assert_eq!(
        gate.observe(Some(&ended), Duration::ZERO),
        CommandProgress::Uncertain {
            serial,
            reason: CommandUncertainty::SessionEnded,
        }
    );

    let mut gate = MeasurementIdentities::new(generation);
    gate.register("widget-a", &GeneratorConfig::default())
        .unwrap();
    let prepare = |ids: &MeasurementIdentities, serial| {
        Ok(ids.binding("widget-a", &channels)?.stop_generator(serial))
    };
    assert!(gate
        .submit_stop(
            &initial,
            Duration::ZERO,
            timeout,
            prepare,
            |_| Err("queue full".into()),
            || stop_all_requests += 1,
        )
        .is_err());
    assert_eq!(stop_all_requests, 2);
    assert_eq!(
        gate.observe(Some(&initial), Duration::ZERO),
        CommandProgress::Idle
    );
    let serial = gate
        .submit(&initial, Duration::ZERO, timeout, prepare, |_| Ok(()))
        .unwrap();
    assert_eq!(serial, 2, "queue refusal must not reuse a serial");
    let mut overwritten = initial.clone();
    overwritten.last_result = Some((serial + 1, Ok(InteractiveOutcome::Stopped(0))));
    assert_eq!(
        gate.observe(Some(&overwritten), Duration::ZERO),
        CommandProgress::Uncertain {
            serial,
            reason: CommandUncertainty::ResultSuperseded,
        }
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
    assert_eq!(copied, config.messages[0]);
    assert!(copy_messages(&config, &["missing".into()]).is_err());
    assert!(paste_messages(&config, "invalid config").is_err());
    assert_eq!(config.messages.len(), 1);
}
