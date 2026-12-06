use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus-project-channels-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const PROJECT: &str = "schema_version = 1\n[project]\nname = \"P\"\n[channels.CAN1]\ntype = \"can\"\nbitrate = 500000\n";

fn channels(project: &std::path::Path, store: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["project", "channels"])
        .arg(project)
        .arg("--map-store")
        .arg(store)
        .output()
        .expect("CLI process starts")
}

#[test]
fn channels_exit_codes_follow_mapping_state() {
    let dir = Dir::new();
    let project = dir.0.join("canexus.toml");
    fs::write(&project, PROJECT).unwrap();
    let store = dir.0.join("store").join("map.toml");

    // Missing store: unmapped, exit 1, note on stderr.
    let output = channels(&project, &store);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"CAN1\" unmapped"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not exist"));

    // Mapped: exit 0.
    let key = canexus_project::ProjectKey::from_project_file(&project).unwrap();
    let mut map = canexus_project::LocalChannelMap::new();
    map.set_mapping(
        &key,
        None,
        "CAN1",
        canexus_project::DeviceSelector::new("socketcan", "can0", None).unwrap(),
    )
    .unwrap();
    map.save(&store).unwrap();
    let output = channels(&project, &store);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("mapped socketcan:can0"));

    // Stale extra entry: exit 1.
    map.set_mapping(
        &key,
        None,
        "OLD",
        canexus_project::DeviceSelector::new("pcan", "usb1", None).unwrap(),
    )
    .unwrap();
    map.save(&store).unwrap();
    assert_eq!(channels(&project, &store).status.code(), Some(1));

    // Corrupt store: exit 2.
    fs::write(&store, "garbage = = =").unwrap();
    assert_eq!(channels(&project, &store).status.code(), Some(2));
}
