//! Triggers saved as project files (DEV-041, REQ-TX-011/012, REQ-GIT-004).

use std::fs;

use canexus_project::{
    computed_definition::ComputedInput,
    discovery::Kind,
    generator_sequence::SignalReference,
    objects::{ObjectEdit, ObjectId},
    trigger_definition::{
        ActionConfig, BusEvent, Combine, ConditionConfig, Direction, FrameMatch, JobKind,
        JobReference, Rearm, SignalTest, TriggerDefinition, MAX_TRIGGERS,
    },
};

fn signal() -> SignalReference {
    SignalReference {
        channel: "Drive".into(),
        path: "dbc/truck.dbc".into(),
        message: "EEC1".into(),
        can_id: 0x0CF0_0400,
        extended: true,
        name: "Speed".into(),
    }
}

fn job(job: JobKind) -> JobReference {
    JobReference {
        widget: "w".into(),
        job,
        id: "a".into(),
    }
}

/// Uses every kind of condition and action.
fn full() -> TriggerDefinition {
    let frame = FrameMatch {
        channel: Some("Drive".into()),
        can_id: Some(0x123),
        data: vec![0x10, 0x20],
        mask: vec![0xF0, 0xFF],
        direction: Some(Direction::Rx),
        ..FrameMatch::default()
    };
    TriggerDefinition {
        enabled: false,
        combine: Combine::Any,
        rearm: Rearm::Holdoff,
        holdoff_ms: Some(500),
        pre_frames: 5,
        post_frames: 3,
        conditions: vec![
            ConditionConfig::Frame(frame),
            ConditionConfig::Signal {
                signal: signal(),
                test: SignalTest::GreaterOrEqual,
                value: 800.0,
            },
            ConditionConfig::AfterStart { ms: 1_000 },
            ConditionConfig::Count {
                frame: FrameMatch::default(),
                count: 3,
                window_ms: 100,
            },
        ],
        actions: vec![
            ActionConfig::Bookmark {
                label: "Hot".into(),
            },
            ActionConfig::Notify { text: "Hot".into() },
            ActionConfig::StartTx(job(JobKind::Sequence)),
            ActionConfig::StopTx(job(JobKind::Message)),
            ActionConfig::StartLogging,
            ActionConfig::StopLogging,
            ActionConfig::RunScript {
                script: "scripts/hot.py".into(),
            },
        ],
        ..TriggerDefinition::new("hot", "Hot")
    }
}

fn frame_trigger(id: &str) -> TriggerDefinition {
    TriggerDefinition {
        conditions: vec![ConditionConfig::Frame(FrameMatch::default())],
        ..TriggerDefinition::new(id, "Trigger")
    }
}

#[test]
fn every_condition_and_action_is_saved_and_read_back() {
    let full = full();
    let text = toml::to_string(&full.table().unwrap()).unwrap();
    assert_eq!(TriggerDefinition::decode("hot", &text).unwrap(), full);
    assert!(TriggerDefinition::decode("cold", &text).is_err());
    // What the user did not choose is not in the file.
    let text = toml::to_string(&frame_trigger("a").table().unwrap()).unwrap();
    for absent in ["combine", "holdoff_ms", "channel", "extended", "actions"] {
        assert!(!text.contains(absent), "{absent} in {text}");
    }
}

#[test]
fn a_bus_event_stores_a_window_only_if_it_is_counted() {
    let bus = |channel: Option<&str>, count, window_ms| ConditionConfig::Bus {
        event: BusEvent::BusOff,
        channel: channel.map(Into::into),
        count,
        window_ms,
    };
    let table = |condition| {
        TriggerDefinition {
            conditions: vec![condition],
            ..TriggerDefinition::new("a", "Trigger")
        }
        .table()
    };
    let text = toml::to_string(&table(bus(None, 1, None)).unwrap()).unwrap();
    assert!(text.contains("event = \"bus_off\""));
    for absent in ["count", "window_ms", "channel"] {
        assert!(!text.contains(absent), "{absent} in {text}");
    }
    for valid in [bus(None, 1, None), bus(Some("Drive"), 5, Some(100))] {
        let text = toml::to_string(&table(valid.clone()).unwrap()).unwrap();
        assert_eq!(
            TriggerDefinition::decode("a", &text).unwrap().conditions,
            [valid]
        );
    }
    for invalid in [
        bus(None, 0, None),
        bus(None, 2, None),
        bus(None, 1, Some(100)),
        bus(None, 257, Some(100)),
        bus(None, 2, Some(0)),
        bus(Some(""), 1, None),
    ] {
        assert!(table(invalid).unwrap_err().contains("condition 1"));
    }
}

#[test]
fn a_measured_value_needs_a_signal_and_a_number() {
    let table = |id: &str, value| {
        TriggerDefinition {
            conditions: vec![ConditionConfig::Value {
                signal: ComputedInput::Computed { id: id.into() },
                test: SignalTest::Greater,
                value,
            }],
            ..TriggerDefinition::new("a", "Trigger")
        }
        .table()
    };
    let text = toml::to_string(&table("power", -2.5).unwrap()).unwrap();
    let again = TriggerDefinition::decode("a", &text).unwrap();
    assert_eq!(again.table(), table("power", -2.5));
    for (id, value) in [("Not Portable", 1.0), ("power", f64::NAN)] {
        assert!(table(id, value).unwrap_err().contains("condition 1"));
    }
}

#[test]
fn definitions_that_cannot_work_are_refused() {
    type Change = fn(&mut TriggerDefinition);
    let changes: [(&str, Change); 15] = [
        ("name", |t| t.name = " ".into()),
        ("ID", |t| t.id = "Not Portable".into()),
        ("holdoff", |t| t.holdoff_ms = None),
        ("holdoff", |t| t.rearm = Rearm::Once),
        ("frames", |t| t.pre_frames = 1_001),
        ("conditions", |t| t.conditions.clear()),
        ("conditions", |t| {
            t.conditions.push(ConditionConfig::AfterStart { ms: 1 });
        }),
        ("condition 1", |t| {
            t.conditions[0] = ConditionConfig::Frame(FrameMatch {
                can_id: Some(0x800),
                ..FrameMatch::default()
            });
        }),
        ("condition 1", |t| {
            t.conditions[0] = ConditionConfig::Frame(FrameMatch {
                data: vec![1, 2],
                mask: vec![1],
                ..FrameMatch::default()
            });
        }),
        ("condition 2", |t| {
            t.conditions[1] = ConditionConfig::Signal {
                signal: signal(),
                test: SignalTest::Rising,
                value: f64::NAN,
            };
        }),
        ("condition 2", |t| {
            t.conditions[1] = ConditionConfig::Signal {
                signal: SignalReference {
                    path: "../outside.dbc".into(),
                    ..signal()
                },
                test: SignalTest::Rising,
                value: 1.0,
            };
        }),
        ("condition 4", |t| {
            t.conditions[3] = ConditionConfig::Count {
                frame: FrameMatch::default(),
                count: 0,
                window_ms: 100,
            };
        }),
        ("action 8", |t| t.actions.push(ActionConfig::StartLogging)),
        ("action 1", |t| {
            t.actions[0] = ActionConfig::Bookmark {
                label: "x".repeat(65),
            };
        }),
        ("action 10", |t| {
            let start = ActionConfig::StartTx(job(JobKind::Message));
            t.actions.extend([start.clone(), start.clone(), start]);
        }),
    ];
    for (problem, change) in changes {
        let mut trigger = full();
        change(&mut trigger);
        let error = trigger.table().unwrap_err();
        assert!(error.contains(problem), "{problem}: {error}");
    }
    let text = toml::to_string(&full().table().unwrap()).unwrap();
    let newer = text.replace("schema_version = 1", "schema_version = 2");
    assert!(TriggerDefinition::decode("hot", &newer).is_err());
    let unknown = format!("severity = 3\n{text}");
    assert!(TriggerDefinition::decode("hot", &unknown).is_err());
}

#[test]
fn each_trigger_is_its_own_file_and_an_edit_changes_only_its_lines() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("canexus.toml");
    fs::write(&project, "schema_version=1\n[project]\nname='Test'").unwrap();
    let id = |name: &str| ObjectId(Kind::Triggers, name.into());
    let stage = |edit: &mut ObjectEdit, trigger: &TriggerDefinition| {
        edit.stage(id(&trigger.id), Some(trigger.table().unwrap()))
            .unwrap();
        edit.save().unwrap();
    };
    let mut edit = ObjectEdit::shared(&project).unwrap();
    stage(&mut edit, &full());
    stage(&mut edit, &frame_trigger("second"));

    // A colleague added a comment; then one value changes here.
    let path = dir.path().join("canexus/triggers/hot.toml");
    let saved = format!("# Watch the engine\n{}", fs::read_to_string(&path).unwrap());
    fs::write(&path, &saved).unwrap();
    let second = fs::read(dir.path().join("canexus/triggers/second.toml")).unwrap();
    let mut trigger = full();
    trigger.enabled = true;
    stage(&mut edit, &trigger);
    let text = fs::read_to_string(&path).unwrap();
    let changed: Vec<_> = saved
        .lines()
        .zip(text.lines())
        .filter(|(a, b)| a != b)
        .collect();
    assert_eq!(changed, [("enabled = false", "enabled = true")]);
    assert_eq!(TriggerDefinition::decode("hot", &text).unwrap(), trigger);
    let unchanged = fs::read(dir.path().join("canexus/triggers/second.toml")).unwrap();
    assert_eq!(unchanged, second);

    // Neither opening nor a missing channel, DBC or widget writes or fails.
    let loaded = canexus_project::load(&project).unwrap();
    assert_eq!(loaded.objects.files().len(), 2);
    fs::write(&path, "schema_version = 1\nid = 'hot'\n").unwrap();
    let error = canexus_project::load(&project).unwrap_err().to_string();
    assert!(error.contains("hot.toml"), "{error}");
}

#[test]
fn a_project_has_a_bounded_number_of_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("canexus.toml");
    fs::write(&project, "schema_version=1\n[project]\nname='Test'").unwrap();
    let mut edit = ObjectEdit::shared(&project).unwrap();
    for index in 0..=MAX_TRIGGERS {
        let trigger = frame_trigger(&format!("t{index}"));
        let id = ObjectId(Kind::Triggers, trigger.id.clone());
        edit.stage(id, Some(trigger.table().unwrap())).unwrap();
        assert_eq!(edit.preview().is_ok(), index < MAX_TRIGGERS);
    }
}
