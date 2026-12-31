//! Bundled demo project: a simulated vehicle with a DBC, an ELF and one XCP
//! ECU, written to the per-user state directory so it can be opened like any
//! other project. Use it with the "Virtual vehicle" capture source.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
};

/// Project-relative path and content of every bundled file.
pub(crate) const FILES: [(&str, &[u8]); 18] = [
    (
        "canexus.toml",
        include_bytes!("../assets/demo-project/canexus.toml"),
    ),
    (
        "demo-vehicle.dbc",
        crate::vehicle_sim::DEMO_VEHICLE_DBC.as_bytes(),
    ),
    (
        "canexus/computed/battery-power.toml",
        include_bytes!("../assets/demo-project/canexus/computed/battery-power.toml"),
    ),
    (
        "demo-values.odx-d",
        include_bytes!("../assets/demo-project/demo-values.odx-d"),
    ),
    (
        "vehicle.odx-d",
        include_bytes!("../assets/demo-project/vehicle.odx-d"),
    ),
    (
        "canexus/diagnostics/demo_ecu.toml",
        include_bytes!("../assets/demo-project/canexus/diagnostics/demo_ecu.toml"),
    ),
    (
        "canexus/ecus/demo_ecu.toml",
        include_bytes!("../assets/demo-project/canexus/ecus/demo_ecu.toml"),
    ),
    (
        "canexus/metadata/demo_ecu.toml",
        include_bytes!("../assets/demo-project/canexus/metadata/demo_ecu.toml"),
    ),
    ("firmware/demo_ecu.elf", crate::virtual_xcp::DEMO_ELF),
    (
        "canexus/pages/main/page.toml",
        include_bytes!("../assets/demo-project/canexus/pages/main/page.toml"),
    ),
    (
        "canexus/pages/main/signals-b5cc8c5b.toml",
        include_bytes!("../assets/demo-project/canexus/pages/main/signals-b5cc8c5b.toml"),
    ),
    (
        "canexus/pages/main/trace-3a22587e.toml",
        include_bytes!("../assets/demo-project/canexus/pages/main/trace-3a22587e.toml"),
    ),
    (
        "canexus/pages/xcp/graphics-0b7f4d2e.toml",
        include_bytes!("../assets/demo-project/canexus/pages/xcp/graphics-0b7f4d2e.toml"),
    ),
    (
        "canexus/pages/xcp/numeric-7c3e9a15.toml",
        include_bytes!("../assets/demo-project/canexus/pages/xcp/numeric-7c3e9a15.toml"),
    ),
    (
        "canexus/pages/xcp/page.toml",
        include_bytes!("../assets/demo-project/canexus/pages/xcp/page.toml"),
    ),
    (
        "canexus/pages/xcp/xcp-array-3f61c8d2.toml",
        include_bytes!("../assets/demo-project/canexus/pages/xcp/xcp-array-3f61c8d2.toml"),
    ),
    (
        "canexus/pages/xcp/xcp-calibration-e2a47c58.toml",
        include_bytes!("../assets/demo-project/canexus/pages/xcp/xcp-calibration-e2a47c58.toml"),
    ),
    (
        "canexus/pages/xcp/xcp-symbols-5149205b.toml",
        include_bytes!("../assets/demo-project/canexus/pages/xcp/xcp-symbols-5149205b.toml"),
    ),
];

/// Version of the bundled demo content. A new version uses a new folder, so
/// an older demo (with edits the user may want to keep) is never overwritten
/// and never mixed with firmware the simulated ECU no longer serves.
const DEMO_VERSION: u32 = 22;

/// Default location: `<state dir>/demo-project-v<version>`.
pub(crate) fn default_dir() -> Option<PathBuf> {
    Some(crate::workspace_layout::state_dir()?.join(format!("demo-project-v{DEMO_VERSION}")))
}

/// Whether `project_file` is the bundled demo of an older application version.
/// Its files are kept, but they can lack settings this version needs.
pub(crate) fn is_outdated(project_file: &Path) -> bool {
    project_file
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("demo-project"))
        .is_some_and(|rest| {
            rest.is_empty()
                || rest
                    .strip_prefix("-v")
                    .and_then(|version| version.parse::<u32>().ok())
                    .is_some_and(|version| version < DEMO_VERSION)
        })
}

/// Writes missing demo files below `dir` and returns its `canexus.toml`.
///
/// Existing files are never overwritten, so edits and saved pages survive.
/// A deleted page or widget stays deleted; delete the folder to restore the
/// bundled state.
pub(crate) fn materialize(dir: &Path) -> io::Result<PathBuf> {
    let manifest = dir.join(FILES[0].0);
    let exists = manifest.exists();
    // The manifest comes last: once it is there, the pages are complete.
    for (relative, content) in FILES.into_iter().rev() {
        if exists && relative.starts_with("canexus/pages/") {
            continue;
        }
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => io::Write::write_all(&mut file, content)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Ok(manifest)
}

/// Materializes the demo project off the GUI thread.
pub(crate) fn spawn() -> mpsc::Receiver<Result<PathBuf, String>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let result = std::thread::Builder::new()
        .name("demo-project".into())
        .spawn(move || {
            let result = default_dir()
                .ok_or_else(|| "No per-user state directory for the demo project".to_owned())
                .and_then(|dir| {
                    materialize(&dir).map_err(|error| {
                        format!(
                            "Cannot write the demo project to {}: {error}",
                            dir.display()
                        )
                    })
                });
            let _ = sender.send(result);
        });
    if let Err(error) = result {
        let (sender, receiver) = mpsc::sync_channel(1);
        let _ = sender.send(Err(format!(
            "Cannot start the demo project writer: {error}"
        )));
        return receiver;
    }
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_may_read_the_whole_ram_of_its_ecu() {
        let (_, ecu) = FILES
            .iter()
            .find(|(path, _)| path.ends_with("ecus/demo_ecu.toml"))
            .unwrap();
        let ecu: toml::Table = std::str::from_utf8(ecu).unwrap().parse().unwrap();
        let ranges = ecu["daq"]["ranges"].as_array().unwrap();
        let has = |start: u32, length: usize| {
            ranges.iter().any(|range| {
                range["elf_start"].as_integer() == Some(start.into())
                    && range["length"].as_integer() == i64::try_from(length).ok()
            })
        };
        use crate::virtual_xcp::{RAM_BASE, RAM_LEN};
        assert!(has(RAM_BASE, RAM_LEN), "{ranges:?}");
    }

    #[test]
    fn only_older_demo_folders_are_outdated() {
        let outdated = |dir: &str| is_outdated(&Path::new(dir).join("canexus.toml"));
        assert!(outdated("state/demo-project"));
        assert!(outdated("state/demo-project-v2"));
        assert!(!outdated(&format!("state/demo-project-v{DEMO_VERSION}")));
        assert!(!outdated("state/demo-project-copy"));
        assert!(!outdated("state/engine"));
    }

    #[test]
    fn demo_project_loads_with_assigned_dbcs_and_an_xcp_ecu() {
        let dir = std::env::temp_dir().join(format!("canexus-demo-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let manifest = materialize(&dir).unwrap();
        let project = canexus_project::load(&manifest).expect("demo project loads");
        assert!(project.diagnostics.is_empty(), "{:?}", project.diagnostics);
        let workspace = project.definition.workspace.as_ref().expect("pages");
        let pages: Vec<_> = workspace
            .pages()
            .iter()
            .map(|page| page.id.as_str())
            .collect();
        assert_eq!(pages, ["main", "xcp"]);
        let names: Vec<_> = project.definition.channels.keys().cloned().collect();
        assert_eq!(names, ["can1_powertrain", "can2_chassis"]);
        for channel in &names {
            assert_eq!(
                project.definition.dbc_assignments[channel],
                ["demo-vehicle.dbc"]
            );
        }
        // Rewriting keeps user edits.
        fs::write(dir.join("demo-vehicle.dbc"), "edited").unwrap();
        materialize(&dir).unwrap();
        assert_eq!(fs::read(dir.join("demo-vehicle.dbc")).unwrap(), b"edited");
        // A deleted widget does not come back, a missing firmware does.
        let widget = dir.join("canexus/pages/xcp/numeric-7c3e9a15.toml");
        fs::remove_file(&widget).unwrap();
        fs::remove_file(dir.join("firmware/demo_ecu.elf")).unwrap();
        materialize(&dir).unwrap();
        assert!(!widget.exists());
        assert!(dir.join("firmware/demo_ecu.elf").exists());
        let ecus = canexus_project::xcp_ecu::ecu_definitions(&project.objects);
        let [Ok(ecu)] = ecus.as_slice() else {
            panic!("one discovered demo ECU expected: {ecus:?}");
        };
        let transport = ecu.transport.as_ref().expect("XCP on CAN transport");
        assert_eq!(transport.channel, "can1_powertrain");
        assert_eq!(
            transport.master_id,
            u32::from(crate::virtual_xcp::MASTER_ID)
        );
        assert_eq!(transport.slave_id, u32::from(crate::virtual_xcp::SLAVE_ID));
        let _ = fs::remove_dir_all(&dir);
    }
}
