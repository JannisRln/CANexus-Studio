//! Standalone renderer regression target, independent of the workspace shell.

use canexus_studio::design_system;
#[path = "../src/interactive_generator_ui.rs"]
pub mod interactive_generator_ui;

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
            interactive::{GeneratorId, InteractiveOutcome, InteractiveRuntime, MessageId},
            TargetKind, TxAuthorization, TxConfig, TxScheduler,
        },
        SourceId,
    };
    use canexus_project::{
        interactive_generator::{GeneratorConfig, MessageConfig, SendMode},
        interactive_generator_binding::GeneratorBinding,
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
    let messages = BTreeMap::from([("row-1".into(), MessageId(1))]);
    let groups = BTreeMap::new();
    let channels = BTreeMap::from([("powertrain".into(), channel)]);
    let first = GeneratorBinding {
        generation,
        generator: GeneratorId(1),
        messages: &messages,
        groups: &groups,
        channels: &channels,
    };
    let second = GeneratorBinding {
        generator: GeneratorId(2),
        ..first
    };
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
}
