//! Loads the project's EDS/DCF assignments as passive measurement sources.
//!
//! Every CANopen Network Explorer of the project contributes, not only the
//! visible one, because Graphics and Numeric widgets on any page may show the
//! mapped objects. Files are read and compiled on a worker thread.

use std::{
    path::{Path, PathBuf},
    sync::{
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    thread,
};

use canexus_core::{
    event::ChannelId,
    measurement::frame_source::{FrameSource, FrameSources},
};
use canexus_plugin_canopen::canopen::{measurement::device_sources, pdo::Kind, NodeId};

use crate::canopen_description::{binding::DeviceBinding, load_project_description};

/// Device assignments loaded for one project.
const MAX_DEVICES: usize = 128;

/// Sources of all readable assignments and one note per problem.
pub(crate) struct Loaded {
    pub(crate) sources: FrameSources,
    pub(crate) notes: Vec<String>,
}

#[derive(Default)]
pub(crate) struct CanopenSources {
    wanted: Option<(PathBuf, Vec<DeviceBinding>)>,
    job: Option<Receiver<Loaded>>,
    refresh: bool,
    loaded: FrameSources,
}

impl CanopenSources {
    /// Reads the files again on the next update, for example after a reload.
    pub(crate) fn refresh(&mut self) {
        self.refresh = true;
    }

    pub(crate) fn is_loading(&self) -> bool {
        self.job.is_some()
    }

    /// The sources loaded last.
    pub(crate) fn loaded(&self) -> FrameSources {
        Arc::clone(&self.loaded)
    }

    /// Starts loading when the assignments changed and returns a finished
    /// result once. A newer request discards an unfinished older one.
    pub(crate) fn update(
        &mut self,
        project: Option<&Path>,
        bindings: Vec<DeviceBinding>,
    ) -> Option<Loaded> {
        let loaded = self.poll(project, bindings)?;
        self.loaded = Arc::clone(&loaded.sources);
        Some(loaded)
    }

    fn poll(&mut self, project: Option<&Path>, mut bindings: Vec<DeviceBinding>) -> Option<Loaded> {
        bindings.sort_by(|a, b| (a.channel, a.node, &a.path).cmp(&(b.channel, b.node, &b.path)));
        bindings.dedup();
        let wanted = project
            .filter(|_| !bindings.is_empty())
            .map(|project| (project.to_path_buf(), bindings));
        if self.wanted != wanted || std::mem::take(&mut self.refresh) {
            self.refresh = false;
            self.job = None;
            self.wanted.clone_from(&wanted);
            let Some((project, bindings)) = wanted else {
                return Some(Loaded {
                    sources: Arc::new([]),
                    notes: Vec::new(),
                });
            };
            let (sender, receiver) = mpsc::sync_channel(1);
            let worker = thread::Builder::new()
                .name("canopen-sources".into())
                .spawn(move || {
                    let _ = sender.send(load(&project, &bindings));
                });
            match worker {
                Ok(_) => self.job = Some(receiver),
                Err(error) => return Some(failed(format!("Cannot start loader: {error}"))),
            }
        }
        match self.job.as_ref()?.try_recv() {
            Ok(loaded) => {
                self.job = None;
                Some(loaded)
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.job = None;
                Some(failed("Loader stopped unexpectedly".into()))
            }
        }
    }
}

fn failed(note: String) -> Loaded {
    Loaded {
        sources: Arc::new([]),
        notes: vec![note],
    }
}

fn load(project: &Path, bindings: &[DeviceBinding]) -> Loaded {
    let instance = match canexus_project::ProjectInstance::new(&project.join("canexus.toml")) {
        Ok(instance) => instance,
        Err(error) => return failed(error.to_string()),
    };
    let mut sources: Vec<Arc<dyn FrameSource>> = Vec::new();
    let mut notes = Vec::new();
    if bindings.len() > MAX_DEVICES {
        notes.push(format!(
            "Only the first {MAX_DEVICES} of {} device assignments are used",
            bindings.len()
        ));
    }
    for binding in bindings.iter().take(MAX_DEVICES) {
        let device = instance
            .input(&binding.path)
            .map_err(|error| format!("{error:?}"))
            .and_then(|input| load_project_description(input, NodeId::new(binding.node)))
            .and_then(|description| {
                device_sources(&description, &binding.path, ChannelId::new(binding.channel))
                    .ok_or_else(|| "no node ID".into())
            });
        match device {
            Ok(device) => {
                sources.extend(device.sources);
                notes.extend(device.problems.iter().map(|problem| {
                    let kind = match problem.kind {
                        Kind::Transmit => 'T',
                        Kind::Receive => 'R',
                    };
                    format!(
                        "{} node {}: {kind}PDO{} not usable: {:?}",
                        binding.path,
                        binding.node,
                        problem.number.get(),
                        problem.error.problem
                    )
                }));
            }
            Err(error) => notes.push(format!("{} node {}: {error}", binding.path, binding.node)),
        }
    }
    Loaded {
        sources: sources.into(),
        notes,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// TPDO1 at the default COB-ID with one INTEGER16 object `Speed`.
    pub(crate) const DRIVE: &str = "\
[1800]\nParameterName=TPDO\nObjectType=9\nSubNumber=2\n\
[1800sub0]\nParameterName=Highest\nDataType=5\nAccessType=ro\nDefaultValue=1\n\
[1800sub1]\nParameterName=COB-ID\nDataType=7\nAccessType=rw\nDefaultValue=$NODEID+0x180\n\
[1A00]\nParameterName=Mapping\nObjectType=9\nSubNumber=2\n\
[1A00sub0]\nParameterName=Count\nDataType=5\nAccessType=rw\nDefaultValue=1\n\
[1A00sub1]\nParameterName=Slot\nDataType=7\nAccessType=rw\nDefaultValue=0x20000010\n\
[2000]\nParameterName=Speed\nDataType=3\nAccessType=ro\nPDOMapping=1\n";

    pub(crate) fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("canexus.toml"),
            "schema_version = 1\n[project]\nid = \"net\"\nname = \"Net\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("drive.eds"), DRIVE).unwrap();
        dir
    }

    pub(crate) fn binding(node: u8, path: &str) -> DeviceBinding {
        DeviceBinding {
            channel: 0,
            node,
            path: path.into(),
        }
    }

    pub(crate) fn finish(
        loader: &mut CanopenSources,
        project: &Path,
        bindings: &[DeviceBinding],
    ) -> Loaded {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(loaded) = loader.update(Some(project), bindings.to_vec()) {
                return loaded;
            }
            assert!(Instant::now() < deadline, "description loader timed out");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn assignments_load_once_and_a_broken_file_does_not_hide_the_others() {
        let dir = project();
        let bindings = [
            binding(6, "missing.eds"),
            binding(5, "drive.eds"),
            binding(5, "drive.eds"),
        ];
        let mut loader = CanopenSources::default();
        let loaded = finish(&mut loader, dir.path(), &bindings);
        assert_eq!(loaded.sources.len(), 1);
        assert_eq!(loaded.sources[0].can_id().raw(), 0x185);
        assert_eq!(loader.loaded().len(), 1);
        assert_eq!(loaded.notes.len(), 1, "{:?}", loaded.notes);
        assert!(loaded.notes[0].starts_with("missing.eds node 6"));

        // Unchanged assignments keep the installed sources and their samples.
        assert!(!loader.is_loading());
        assert!(loader.update(Some(dir.path()), bindings.to_vec()).is_none());
        assert!(!loader.is_loading());
        loader.refresh();
        assert_eq!(finish(&mut loader, dir.path(), &bindings).sources.len(), 1);

        // Closing the project retires the sources without another load.
        let closed = loader.update(None, Vec::new()).unwrap();
        assert!(closed.sources.is_empty() && closed.notes.is_empty());
        assert!(loader.loaded().is_empty());
        assert!(loader.update(None, Vec::new()).is_none());
    }
}
