//! DEV-029 local channel mapping tests (REQ-HAL-008, REQ-PROJ-012, CR-007).

use std::fs;
use std::path::{Path, PathBuf};

use canexus_project::{
    load, ChannelState, DeviceSelector, LocalChannelMap, MapError, ProjectKey, MAX_MAP_FILE_BYTES,
};

const ECU: &str = "schema_version = 1\n\n[project]\nname = \"ECU\"\n\n[channels.CAN1]\ntype = \"can\"\nbitrate = 500000\n\n[channels.CAN2]\ntype = \"can\"\nbitrate = 500000\n";

fn project_in(root: &Path, dir: &str) -> PathBuf {
    let d = root.join(dir);
    fs::create_dir_all(&d).unwrap();
    let file = d.join("canexus.toml");
    fs::write(&file, ECU).unwrap();
    file
}

fn sel(backend: &str, device: &str) -> DeviceSelector {
    DeviceSelector::new(backend, device, None).unwrap()
}

fn state<'a>(rows: &'a [canexus_project::ResolvedChannel], name: &str) -> &'a ChannelState {
    &rows.iter().find(|r| r.name == name).unwrap().state
}

#[test]
fn distinct_projects_resolve_independently() {
    let tmp = tempfile::tempdir().unwrap();
    let a = project_in(tmp.path(), "a");
    let b = project_in(tmp.path(), "b");
    let (pa, pb) = (load(&a).unwrap(), load(&b).unwrap());
    let (ka, kb) = (
        ProjectKey::from_project(&pa).unwrap(),
        ProjectKey::from_project(&pb).unwrap(),
    );
    assert_ne!(ka, kb);
    let mut map = LocalChannelMap::new();
    map.set_mapping(&ka, Some("ECU"), "CAN1", sel("socketcan", "can0"))
        .unwrap();
    let ra = map.resolve(&ka, &pa);
    let rb = map.resolve(&kb, &pb);
    assert_eq!(
        state(&ra, "CAN1"),
        &ChannelState::Mapped(sel("socketcan", "can0"))
    );
    assert_eq!(state(&ra, "CAN2"), &ChannelState::Unmapped);
    assert_eq!(state(&rb, "CAN1"), &ChannelState::Unmapped);
}

#[test]
fn relocated_project_is_unmapped() {
    let tmp = tempfile::tempdir().unwrap();
    let old = project_in(tmp.path(), "old");
    let key = ProjectKey::from_project(&load(&old).unwrap()).unwrap();
    let mut map = LocalChannelMap::new();
    map.set_mapping(&key, None, "CAN1", sel("pcan", "PCAN_USBBUS1"))
        .unwrap();
    let new_dir = tmp.path().join("new");
    fs::rename(tmp.path().join("old"), &new_dir).unwrap();
    let moved = load(&new_dir.join("canexus.toml")).unwrap();
    let new_key = ProjectKey::from_project(&moved).unwrap();
    let rows = map.resolve(&new_key, &moved);
    assert!(rows.iter().all(|r| r.state == ChannelState::Unmapped));
}

#[test]
fn stale_and_ambiguous_entries_are_reported_not_deleted() {
    let tmp = tempfile::tempdir().unwrap();
    let file = project_in(tmp.path(), "p");
    let project = load(&file).unwrap();
    let key = ProjectKey::from_project(&project).unwrap();
    let mut map = LocalChannelMap::new();
    map.set_mapping(&key, None, "GONE", sel("virtual", "v0"))
        .unwrap();
    map.set_mapping(&key, None, "CAN1", sel("socketcan", "can0"))
        .unwrap();
    map.set_mapping(&key, None, "CAN2", sel("socketcan", "can0"))
        .unwrap();
    let rows = map.resolve(&key, &project);
    assert_eq!(
        state(&rows, "GONE"),
        &ChannelState::MappingRefersToUnknownChannel(sel("virtual", "v0"))
    );
    for name in ["CAN1", "CAN2"] {
        match state(&rows, name) {
            ChannelState::Ambiguous { channels, .. } => assert_eq!(channels, &["CAN1", "CAN2"]),
            other => panic!("expected ambiguous, got {other:?}"),
        }
    }
    // Reporting must not delete the stale entry.
    assert_eq!(map.resolve(&key, &project).len(), 3);
}

#[test]
fn corrupt_store_is_error_and_not_overwritten() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("cfg").join("channel-map.toml");
    fs::create_dir_all(store.parent().unwrap()).unwrap();
    for bad in [
        "this is = = not toml".to_owned(),
        "schema_version = 1\nbogus = 1\n".to_owned(),
        "schema_version = 1\n[projects.\"/x/canexus.toml\".channels.CAN1]\nbackend = \"PCAN\"\ndevice = \"d\"\n".to_owned(),
        "x".repeat(MAX_MAP_FILE_BYTES as usize + 1),
    ] {
        fs::write(&store, &bad).unwrap();
        assert!(LocalChannelMap::load(&store).is_err());
        let err = LocalChannelMap::new().save(&store).unwrap_err();
        assert!(matches!(err, MapError::Corrupt { .. } | MapError::TooLarge));
        assert_eq!(fs::read_to_string(&store).unwrap(), bad);
    }
    fs::write(&store, "schema_version = 2\n").unwrap();
    assert_eq!(
        LocalChannelMap::load(&store).unwrap_err(),
        MapError::NewerSchema { found: 2 }
    );
}

#[test]
fn missing_store_is_empty_and_save_round_trips_atomically() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("cfg").join("channel-map.toml");
    assert_eq!(
        LocalChannelMap::load(&store).unwrap(),
        LocalChannelMap::new()
    );
    let file = project_in(tmp.path(), "p");
    let key = ProjectKey::from_project(&load(&file).unwrap()).unwrap();
    let mut map = LocalChannelMap::new();
    map.set_mapping(
        &key,
        Some("ECU \"x\""),
        "CAN1",
        DeviceSelector::new("vector", "VN1610", Some("1")).unwrap(),
    )
    .unwrap();
    map.save(&store).unwrap();
    assert_eq!(LocalChannelMap::load(&store).unwrap(), map);
    map.set_mapping(&key, None, "CAN2", sel("virtual", "v1"))
        .unwrap();
    map.save(&store).unwrap();
    assert_eq!(LocalChannelMap::load(&store).unwrap(), map);
    let names: Vec<_> = fs::read_dir(store.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "no temp file left behind: {names:?}");
}

#[test]
fn nothing_is_written_inside_the_project_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let file = project_in(tmp.path(), "ecu");
    let dir = file.parent().unwrap();
    let listing = |d: &Path| {
        let mut v: Vec<_> = fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        v.sort();
        v
    };
    let before = listing(dir);
    let content = fs::read(&file).unwrap();
    let project = load(&file).unwrap();
    let key = ProjectKey::from_project(&project).unwrap();
    let store = tmp.path().join("user-config").join("map.toml");
    let mut map = LocalChannelMap::load(&store).unwrap();
    map.set_mapping(&key, None, "CAN1", sel("socketcan", "can0"))
        .unwrap();
    map.save(&store).unwrap();
    let _ = map.resolve(&key, &project);
    assert_eq!(listing(dir), before);
    assert_eq!(fs::read(&file).unwrap(), content);
}

#[test]
fn invalid_inputs_are_rejected() {
    assert!(DeviceSelector::new("", "d", None).is_err());
    assert!(DeviceSelector::new("Bad Backend", "d", None).is_err());
    assert!(DeviceSelector::new("pcan", "", None).is_err());
    assert!(ProjectKey::from_project_file(Path::new("relative/canexus.toml")).is_err());
}
