//! Several people work on one project, each with a firmware build of their own
//! in a folder of their own (ADR-015, REQ-GIT-012).

use std::{fs, path::Path, process::Command};

use canexus_core::{can::CanId, event::ChannelId};
use canexus_project::{
    discovery::Kind as ObjectKind,
    objects::{ObjectEdit, ObjectId},
    xcp_ecu::{ecu_definitions, EcuDefinition, IdentityContract},
    ElfArtifact, LoadedProject, MAX_ELF_BYTES,
};

use super::{artifact_index, dynamic, Selection};
use crate::send_engine::xcp::{DynamicPlan, Expected, Mode, Probe};

const ELF: &[u8] = include_bytes!("../../../assets/demo-firmware/demo_ecu.elf");
const ECU: &str = "canexus/ecus/demo_ecu.toml";

fn git(folder: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(folder)
        .args(["-c", "user.name=test", "-c", "user.email=test@localhost"])
        .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
        .args(arguments)
        .output()
        .expect("git is installed");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{arguments:?}: {stdout}{stderr}");
    stdout
}

/// `bytes` with each `from` replaced by `to` of the same length.
fn patched(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut bytes = bytes.to_vec();
    let places: Vec<_> = (0..=bytes.len() - from.len())
        .filter(|&at| bytes[at..].starts_with(from))
        .collect();
    assert_eq!(places.len(), 1, "unexpected test firmware");
    bytes[places[0]..][..to.len()].copy_from_slice(to);
    bytes
}

/// The demo firmware as version 2 with the EPK at another place.
fn next_build() -> Vec<u8> {
    let bytes = patched(ELF, b"TC3XX 1.0.0", b"TC3XX 2.0.0");
    let symbol = |address: u32, size: u32| [address.to_le_bytes(), size.to_le_bytes()].concat();
    patched(&bytes, &symbol(0x8000_0014, 32), &symbol(0x8000_0018, 28))
}

fn ecu(project: &LoadedProject) -> EcuDefinition {
    let mut ecus = ecu_definitions(&project.objects)
        .into_iter()
        .filter_map(Result::ok);
    ecus.next().unwrap()
}

/// What the ECU would be asked for with the settings of the project alone.
fn plan(project: &LoadedProject) -> std::sync::Arc<DynamicPlan> {
    let ecu = ecu(project);
    let IdentityContract::EpkFromElf { extension } = ecu.identity else {
        panic!("{:?}", ecu.identity);
    };
    let artifact = ecu.elf.clone().unwrap();
    let index = artifact_index(project, &artifact).unwrap();
    let transport = ecu.transport.as_ref().unwrap();
    let id = |id: u32| CanId::standard(id.try_into().unwrap()).unwrap();
    let key = dynamic::Key {
        generation: 1,
        revision: ElfArtifact::load(project, index, MAX_ELF_BYTES)
            .unwrap()
            .revision(),
        artifact,
        selected: vec![Selection {
            root: "battery_voltage_v".into(),
            ecu: Some(ecu.id.clone()),
            ..Selection::default()
        }],
        route: Probe {
            generation: 1,
            source: crate::capture::SOURCE,
            channel: ChannelId::new(0),
            master: id(transport.master_id),
            slave: id(transport.slave_id),
            mode: Mode::Poll(0),
            identity: None,
            exclusive_confirmed: false,
            allocation_confirmed: false,
        },
        epk_extension: Some(extension),
        memory: dynamic::ecu_memory(&ecu.daq.ranges).unwrap(),
        ieee: ecu.daq.ieee754,
        events: vec![None],
        meanings: Vec::new(),
        blocks: Vec::new(),
    };
    key.prepare(project).unwrap()
}

/// Sets the rate of a variable in the ECU file, like the Symbol Explorer.
fn set_rate(manifest: &Path, variable: &str) {
    let mut edit = ObjectEdit::shared(manifest).unwrap();
    let id = ObjectId(ObjectKind::Ecus, "demo_ecu".into());
    let text = fs::read_to_string(manifest.with_file_name(ECU)).unwrap();
    let mut table: toml::Table = text.parse().unwrap();
    table["daq"]["rates"]
        .as_table_mut()
        .unwrap()
        .insert(variable.into(), 1.into());
    edit.stage(id, Some(table)).unwrap();
    edit.save().unwrap();
}

#[test]
fn people_with_different_builds_share_one_project() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let origin = root.join("origin");
    fs::create_dir(&origin).unwrap();
    crate::demo_project::materialize(&origin).unwrap();
    // Firmware is built, not versioned.
    fs::write(origin.join(".gitignore"), "/firmware/\n").unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    git(&origin, &["add", "-A"]);
    git(&origin, &["commit", "-qm", "project"]);

    let mut people = Vec::new();
    for (name, build) in [("anna", ELF.to_vec()), ("ben", next_build())] {
        git(root, &["clone", "-q", "origin", name]);
        let manifest = root.join(name).join("canexus.toml");
        let own = root.join(format!("{name}-build/out.elf"));
        fs::create_dir(own.parent().unwrap()).unwrap();
        fs::write(&own, build).unwrap();
        canexus_project::set_local_elf(&manifest, "firmware/demo_ecu.elf", Some(&own)).unwrap();
        people.push((root.join(name), manifest, own));
    }
    let load = |manifest: &Path| canexus_project::load(manifest).unwrap();
    let expected = |manifest: &Path| plan(&load(manifest)).route().identity;
    let (first, second) = (
        Expected::epk(0x8000_0014, 0, 32),
        Expected::epk(0x8000_0018, 0, 28),
    );
    let (anna, ben) = (&people[0], &people[1]);
    assert_eq!(expected(&anna.1), first);
    assert_eq!(
        expected(&ben.1),
        second,
        "each ECU is checked for its build"
    );

    // A rebuild is nothing to commit.
    fs::write(&anna.2, next_build()).unwrap();
    assert_eq!(expected(&anna.1), second);
    for person in &people {
        assert_eq!(git(&person.0, &["status", "--porcelain"]), "");
    }

    // Both change the ECU; only what they changed is in the commit.
    for (person, variable) in [(anna, "ambient"), (ben, "vehicle_speed_kmh")] {
        set_rate(&person.1, variable);
        let diff = git(&person.0, &["diff", "-U0"]);
        let changed: Vec<_> = diff
            .lines()
            .filter(|line| {
                line.starts_with(['+', '-']) && !line.starts_with("+++") && !line.starts_with("---")
            })
            .collect();
        assert_eq!(changed, [format!("+{variable} = 1")], "{diff}");
        git(&person.0, &["add", "-A"]);
        git(&person.0, &["commit", "-qm", variable]);
    }
    git(
        &anna.0,
        &["pull", "-q", "--no-rebase", "--no-edit", "../ben", "main"],
    );
    let merged = load(&anna.1);
    let rates = ecu(&merged).daq.rates;
    assert!(rates.contains_key("ambient") && rates.contains_key("vehicle_speed_kmh"));
    assert_eq!(plan(&merged).route().identity, second);
    let personal = merged.resources.iter().filter(|resource| resource.personal);
    assert_eq!(personal.map(|elf| &elf.path).collect::<Vec<_>>(), [&anna.2]);
}
