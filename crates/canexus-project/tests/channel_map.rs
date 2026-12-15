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
    let ra = map.resolve(&pa).unwrap();
    let rb = map.resolve(&pb).unwrap();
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
    let rows = map.resolve(&moved).unwrap();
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
    let rows = map.resolve(&project).unwrap();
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
    assert_eq!(map.resolve(&project).unwrap().len(), 3);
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
    let _ = map.resolve(&project).unwrap();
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

#[test]
fn whole_device_selector_overlaps_channel_selector() {
    let tmp = tempfile::tempdir().unwrap();
    let project = load(&project_in(tmp.path(), "p")).unwrap();
    let key = ProjectKey::from_project(&project).unwrap();
    let mut map = LocalChannelMap::new();
    map.set_mapping(&key, None, "CAN1", sel("vector", "VN1610"))
        .unwrap();
    map.set_mapping(
        &key,
        None,
        "CAN2",
        DeviceSelector::new("vector", "VN1610", Some("2")).unwrap(),
    )
    .unwrap();
    let rows = map.resolve(&project).unwrap();
    assert!(matches!(
        state(&rows, "CAN1"),
        ChannelState::Ambiguous { .. }
    ));
    assert!(matches!(
        state(&rows, "CAN2"),
        ChannelState::Ambiguous { .. }
    ));
    // Different channels on one device, and different device case, do not overlap.
    map.set_mapping(
        &key,
        None,
        "CAN1",
        DeviceSelector::new("vector", "VN1610", Some("1")).unwrap(),
    )
    .unwrap();
    let rows = map.resolve(&project).unwrap();
    assert!(matches!(state(&rows, "CAN1"), ChannelState::Mapped(_)));
    map.set_mapping(&key, None, "CAN2", sel("vector", "vn1610"))
        .unwrap();
    let rows = map.resolve(&project).unwrap();
    assert!(matches!(state(&rows, "CAN2"), ChannelState::Mapped(_)));
}

fn hostile_round_trip(dir_name: &str) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(dir_name);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("canexus.toml");
    fs::write(&file, ECU).unwrap();
    let key = ProjectKey::from_project_file(&file).unwrap();
    let mut map = LocalChannelMap::new();
    map.set_mapping(&key, Some("a\\b\"c"), "CAN\"1\\", sel("virtual", "v\"0"))
        .unwrap();
    let store = tmp.path().join("m.toml");
    map.save(&store).unwrap();
    assert_eq!(LocalChannelMap::load(&store).unwrap(), map);
}

#[test]
fn hostile_key_and_names_round_trip() {
    // Legal on every platform, but needs care in TOML keys.
    hostile_round_trip("we.ird dir [x] #1 'q'");
}

#[cfg(unix)]
#[test]
fn hostile_key_with_quote_and_backslash_round_trips() {
    hostile_round_trip("we\"ird\\dir.[x]");
}

#[test]
fn set_mapping_fails_early_when_store_would_be_too_large() {
    let tmp = tempfile::tempdir().unwrap();
    let mut map = LocalChannelMap::new();
    let long = "d".repeat(128);
    let mut failed = false;
    let mut last = None;
    for i in 0..1024 {
        let key =
            ProjectKey::from_project_file(&tmp.path().join(format!("p{i}-{}", "x".repeat(900))))
                .unwrap();
        for c in 0..32 {
            let name = format!("C{c}");
            let r = map.set_mapping(&key, Some("orig"), &name, sel("virtual", &long));
            if r == Err(MapError::TooLarge) {
                failed = true;
                last = Some((key.clone(), name));
                break;
            }
            r.unwrap();
        }
        if failed {
            break;
        }
    }
    assert!(failed);
    // A failed call must also roll back a changed label.
    let before = map.clone();
    let (key, name) = last.unwrap();
    let r = map.set_mapping(&key, Some("changed"), &name, sel("virtual", &long));
    assert_eq!(r, Err(MapError::TooLarge));
    assert_eq!(map, before);
    let store = tmp.path().join("m.toml");
    map.save(&store).unwrap();
    assert_eq!(LocalChannelMap::load(&store).unwrap(), map);
}

#[test]
fn concurrent_saves_leave_a_valid_store_and_no_temp_files() {
    let tmp = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(tmp.path().join("cfg").join("m.toml"));
    let key = ProjectKey::from_project_file(&project_in(tmp.path(), "p")).unwrap();
    let saved = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handles: Vec<_> = (0..4)
        .map(|n| {
            let (store, key, saved) = (store.clone(), key.clone(), saved.clone());
            std::thread::spawn(move || {
                for i in 0..25 {
                    let mut map = LocalChannelMap::new();
                    map.set_mapping(&key, None, "CAN1", sel("virtual", &format!("v{n}-{i}")))
                        .unwrap();
                    // Cleanly succeeds or fails; never corrupts.
                    if map.save(&store).is_ok() {
                        saved.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert!(saved.load(std::sync::atomic::Ordering::Relaxed) > 0);
    assert!(LocalChannelMap::load(&store).is_ok());
    let names: Vec<_> = fs::read_dir(store.parent().unwrap()).unwrap().collect();
    assert_eq!(names.len(), 1);
}

#[test]
fn directory_store_is_rejected_without_modification() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("map.toml");
    fs::create_dir(&store).unwrap();
    let marker = store.join("keep.txt");
    fs::write(&marker, "keep").unwrap();

    for result in [
        LocalChannelMap::load(&store).map(|_| ()),
        LocalChannelMap::new().save(&store),
    ] {
        assert!(matches!(
            result,
            Err(MapError::Io {
                kind: std::io::ErrorKind::InvalidInput,
                ..
            })
        ));
    }
    assert!(store.is_dir());
    assert_eq!(fs::read_to_string(marker).unwrap(), "keep");
}

#[cfg(unix)]
#[test]
fn socket_store_is_rejected_without_modification() {
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixListener;

    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("map.sock");
    let _listener = UnixListener::bind(&store).unwrap();

    for result in [
        LocalChannelMap::load(&store).map(|_| ()),
        LocalChannelMap::new().save(&store),
    ] {
        assert!(matches!(
            result,
            Err(MapError::Io {
                kind: std::io::ErrorKind::InvalidInput,
                ..
            })
        ));
    }
    assert!(fs::symlink_metadata(&store)
        .unwrap()
        .file_type()
        .is_socket());
}

#[cfg(unix)]
#[test]
fn save_replaces_regular_file_symlink_without_modifying_target() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("target.toml");
    let original = "schema_version = 1\n# original\n";
    fs::write(&target, original).unwrap();
    let store = tmp.path().join("map.toml");
    symlink(&target, &store).unwrap();

    let mut map = LocalChannelMap::load(&store).unwrap();
    let key = ProjectKey::from_project_file(&project_in(tmp.path(), "p")).unwrap();
    map.set_mapping(&key, None, "CAN1", sel("virtual", "v0"))
        .unwrap();
    map.save(&store).unwrap();

    assert!(!fs::symlink_metadata(&store)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(fs::read_to_string(target).unwrap(), original);
    assert_eq!(LocalChannelMap::load(&store).unwrap(), map);
}
