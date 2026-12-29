//! Computed signals as project files (REQ-SIG-013).
#![allow(clippy::unwrap_used)]

use std::fs;

use canexus_project::{
    computed_definition::{ComputedDefinition, ComputedInput, DbcInput, MAX_COMPUTED},
    discovery::Kind,
    objects::{ObjectEdit, ObjectId},
};

fn power() -> ComputedDefinition {
    let dbc = |signal: &str| {
        ComputedInput::Dbc(DbcInput {
            path: "dbc/engine.dbc".into(),
            channel: Some(1),
            can_id: 0x18F0_0400,
            extended: true,
            signal: signal.into(),
        })
    };
    let xcp = serde_json::json!({
        "kind": "xcp", "artifact": "build/ecu.elf", "ecu": "ecu1", "channel": 1,
        "master": 1536, "slave": 1537, "extended": false,
        "root": "load", "unit": "main.c", "scope": [], "steps": [{"kind": "member", "name": "now"}]
    });
    let pdo = serde_json::json!({
        "kind": "canopen", "resource": "eds/drive.eds", "channel": 0, "node": 5,
        "direction": "transmit", "pdo": 1, "index": 24641, "subindex": 0, "name": "Status"
    });
    let other = ComputedInput::Computed { id: "loss".into() };
    ComputedDefinition {
        unit: "kW".into(),
        formula: "torque * speed / 9550 + load + status - loss".into(),
        inputs: [
            ("torque".to_owned(), dbc("Torque")),
            ("speed".to_owned(), dbc("Speed")),
            ("load".to_owned(), serde_json::from_value(xcp).unwrap()),
            ("status".to_owned(), serde_json::from_value(pdo).unwrap()),
            ("loss".to_owned(), other),
        ]
        .into(),
        ..ComputedDefinition::new("power", "Engine power")
    }
}

#[test]
fn every_kind_of_input_survives_the_file() {
    let power = power();
    let text = toml::to_string(&power.table().unwrap()).unwrap();
    assert_eq!(ComputedDefinition::decode("power", &text).unwrap(), power);
    assert_eq!(power.parsed().unwrap().inputs().len(), 5);
    assert!(ComputedDefinition::decode("other", &text).is_err());
    let newer = text.replace("schema_version = 1", "schema_version = 2");
    assert!(ComputedDefinition::decode("power", &newer).is_err());
    let unknown = format!("color = 3\n{text}");
    assert!(ComputedDefinition::decode("power", &unknown).is_err());
}

#[test]
fn a_signal_of_a_script_has_no_formula_in_its_file() {
    let signal = ComputedDefinition {
        script: true,
        ..ComputedDefinition::new("power", "Engine power")
    };
    let text = toml::to_string(&signal.table().unwrap()).unwrap();
    assert!(!text.contains("formula"), "{text}");
    assert_eq!(ComputedDefinition::decode("power", &text).unwrap(), signal);
}

#[test]
fn what_cannot_be_saved_is_named() {
    type Change = fn(&mut ComputedDefinition);
    let cases: [(Change, &str); 8] = [
        (|c| c.script = true, "script"),
        (|c| c.id = "Power".into(), "ID"),
        (|c| c.name = " ".into(), "name"),
        (|c| c.unit = "k\nW".into(), "unit"),
        (|c| c.unit = "x".repeat(33), "unit"),
        (|c| c.formula = "1".repeat(5000), "long"),
        (
            |c| {
                let input = c.inputs["speed"].clone();
                c.inputs.insert("a b".into(), input);
            },
            "a b",
        ),
        (
            |c| {
                if let Some(ComputedInput::Dbc(dbc)) = c.inputs.get_mut("speed") {
                    dbc.path = "../engine.dbc".into();
                }
            },
            "speed",
        ),
    ];
    for (change, problem) in cases {
        let mut signal = power();
        change(&mut signal);
        let error = signal.table().unwrap_err();
        assert!(error.contains(problem), "{problem}: {error}");
    }
}

#[test]
fn a_wrong_formula_does_not_block_the_project() {
    for (formula, problem) in [
        ("speed *", "ends"),
        ("speed + rpm", "rpm"),
        ("1 + 1", "no signal"),
    ] {
        let mut signal = power();
        signal.formula = formula.into();
        assert!(signal.table().is_ok());
        let error = signal.parsed().unwrap_err();
        assert!(error.contains(problem), "{problem}: {error}");
    }
}

#[test]
fn each_signal_is_its_own_file_and_their_number_is_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("canexus.toml");
    fs::write(&project, "schema_version=1\n[project]\nname='Test'").unwrap();
    let mut edit = ObjectEdit::shared(&project).unwrap();
    let id = |name: &str| ObjectId(Kind::Computed, name.into());
    edit.stage(id("power"), Some(power().table().unwrap()))
        .unwrap();
    edit.save().unwrap();
    let path = dir.path().join("canexus/computed/power.toml");
    let saved = format!("# Shaft\n{}", fs::read_to_string(&path).unwrap());
    fs::write(&path, &saved).unwrap();
    let mut changed = power();
    changed.unit = "W".into();
    edit.stage(id("power"), Some(changed.table().unwrap()))
        .unwrap();
    edit.save().unwrap();
    let text = fs::read_to_string(&path).unwrap();
    let lines: Vec<_> = saved
        .lines()
        .zip(text.lines())
        .filter(|(before, after)| before != after)
        .collect();
    assert_eq!(lines, [("unit = \"kW\"", "unit = \"W\"")]);
    let loaded = canexus_project::load(&project).unwrap();
    assert_eq!(loaded.objects.files().len(), 1);

    for index in 1..=MAX_COMPUTED {
        let mut signal = power();
        signal.id = format!("c{index}");
        edit.stage(id(&signal.id), Some(signal.table().unwrap()))
            .unwrap();
        if index + 1 >= MAX_COMPUTED {
            assert_eq!(edit.preview().is_ok(), index < MAX_COMPUTED);
        }
    }
    fs::write(&path, "schema_version = 1\nid = 'power'\n").unwrap();
    let error = canexus_project::load(&project).unwrap_err().to_string();
    assert!(error.contains("power.toml"), "{error}");
}
