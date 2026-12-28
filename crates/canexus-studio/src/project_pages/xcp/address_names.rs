//! Reads the firmware of an ECU for the names in its XCP commands.
//!
//! A view that shows such an address asks for it. The firmware is then read in
//! the background and released when no view has asked for a while.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    sync::{atomic::Ordering, mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

use canexus_project::{
    xcp_ecu::{DaqRange, EcuDefinition},
    FileRevision,
};
use canexus_signal_engine::AddressMap;
use eframe::egui;

use super::{
    artifact_index, shared_index,
    symbol_index::{Index, Progress},
    variable_search::snapshot,
    workers, WorkerPermit, INDEX_IDLE,
};
use crate::{project_ui::ProjectUi, xcp_symbols::Symbols};

/// Time until a busy ELF worker is asked again.
const RETRY: Duration = Duration::from_millis(500);

/// What the names of an ECU are made of. Other values need another reading.
#[derive(Clone, Debug, PartialEq)]
struct Origin {
    artifact: String,
    generation: u64,
    revision: FileRevision,
    ranges: Vec<DaqRange>,
}

#[derive(Debug)]
struct Job {
    progress: Arc<Progress>,
    receiver: mpsc::Receiver<Option<Arc<AddressMap>>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.progress.cancel.cancel();
    }
}

#[derive(Debug)]
struct Names {
    origin: Origin,
    symbols: Symbols,
    asked: Option<Instant>,
    job: Option<Job>,
    /// The firmware has no usable debug information.
    unusable: bool,
}

thread_local! {
    static NAMES: RefCell<BTreeMap<String, Names>> = const { RefCell::new(BTreeMap::new()) };
}

/// Forgets every ECU that is not in `ecus`.
pub(super) fn keep(ecus: &[&str]) {
    NAMES.with_borrow_mut(|all| all.retain(|id, _| ecus.contains(&id.as_str())));
}

/// Names for the addresses of `ecu`, as far as its firmware is read already.
pub(super) fn symbols(project: &ProjectUi, ctx: &egui::Context, ecu: &EcuDefinition) -> Symbols {
    let origin = || {
        let artifact = ecu.elf.clone()?;
        let index = artifact_index(project.open_project()?, &artifact)?;
        Some(Origin {
            artifact,
            generation: project.elf_generation(),
            revision: project.elf_revision(index)?,
            ranges: ecu.daq.ranges.clone(),
        })
    };
    NAMES.with_borrow_mut(|all| {
        let Some(origin) = origin() else {
            all.remove(&ecu.id);
            return Symbols::default();
        };
        if all.get(&ecu.id).is_none_or(|names| names.origin != origin) {
            all.insert(ecu.id.clone(), Names::new(origin));
        }
        let Some(names) = all.get_mut(&ecu.id) else {
            return Symbols::default();
        };
        names.update(project, ctx);
        names.symbols.clone()
    })
}

impl Names {
    fn new(origin: Origin) -> Self {
        Self {
            symbols: Symbols::new(origin.ranges.clone(), None),
            origin,
            asked: None,
            job: None,
            unusable: false,
        }
    }

    fn update(&mut self, project: &ProjectUi, ctx: &egui::Context) {
        if self.symbols.take_wanted() {
            self.asked = Some(Instant::now());
        }
        if self.asked.is_none_or(|at| at.elapsed() >= INDEX_IDLE) {
            self.job = None;
            if self.symbols.has_map() {
                self.symbols = Symbols::new(self.origin.ranges.clone(), None);
            }
            return;
        }
        if let Some(job) = &self.job {
            let map = match job.receiver.try_recv() {
                Ok(map) => map,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => None,
            };
            self.job = None;
            self.unusable = map.is_none();
            if map.is_some() {
                self.symbols = Symbols::new(self.origin.ranges.clone(), map);
            }
        }
        if !self.symbols.has_map() && !self.unusable {
            self.job = self.start(project, ctx);
            if self.job.is_none() {
                ctx.request_repaint_after(RETRY);
            }
        }
    }

    /// Reads the firmware; `None` while something else reads one, because
    /// names can wait.
    fn start(&self, project: &ProjectUi, ctx: &egui::Context) -> Option<Job> {
        if workers().load(Ordering::Acquire) > 0 {
            return None;
        }
        let permit = WorkerPermit::acquire().ok()?;
        let artifact = self.origin.artifact.clone();
        let index = shared_index(&artifact, project);
        let opened = index
            .is_none()
            .then(|| {
                project
                    .open_project()
                    .map(|opened| snapshot(opened, project))
            })
            .flatten();
        let progress = Arc::new(Progress::default());
        let (worker, ctx) = (progress.clone(), ctx.clone());
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("xcp-address-names".into())
            .spawn(move || {
                let index = index.or_else(|| {
                    Index::build(opened.as_ref()?, &artifact, &worker)
                        .ok()
                        .map(Arc::new)
                });
                let map = index.map(|index| Arc::new(AddressMap::new(index.shared_signals())));
                drop(permit);
                let _ = sender.send(map);
                ctx.request_repaint();
            })
            .ok()?;
        Some(Job { progress, receiver })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_project::xcp_ecu::ecu_definitions;

    #[test]
    fn the_firmware_is_read_only_when_a_view_shows_an_address() {
        let dir = tempfile::tempdir().unwrap();
        let project = super::super::variable_search::tests::open_demo(dir.path());
        let mut ecu = ecu_definitions(&project.open_project().unwrap().objects)
            .into_iter()
            .find_map(Result::ok)
            .unwrap();
        let ctx = egui::Context::default();
        let first = symbols(&project, &ctx, &ecu);
        assert_eq!(first, symbols(&project, &ctx, &ecu), "nothing asked");
        let running = || NAMES.with_borrow(|all| all.values().any(|names| names.job.is_some()));
        assert!(!running());

        let start = ecu.daq.ranges[0].elf_start;
        let address = u32::try_from(start).unwrap();
        // Another reader goes first.
        let permit = WorkerPermit::acquire().unwrap();
        assert_eq!(first.name(0, address, 1), None);
        assert_eq!(symbols(&project, &ctx, &ecu), first);
        assert!(!running());
        drop(permit);
        let deadline = Instant::now() + Duration::from_secs(30);
        let found = loop {
            let found = symbols(&project, &ctx, &ecu);
            if found.has_map() {
                break found;
            }
            assert!(Instant::now() < deadline, "the firmware was not read");
            thread::sleep(Duration::from_millis(2));
        };
        assert_ne!(found, first, "views take over the names");
        let named = (0..260).filter_map(|offset| found.name(0, address + offset, 1));
        let named: std::collections::BTreeSet<_> = named.collect();
        assert!(named.iter().any(|name| !name.contains(" + ")), "{named:?}");
        assert_eq!(symbols(&project, &ctx, &ecu), found);

        // Other ranges are other names, and a removed ECU has none.
        ecu.daq.ranges.clear();
        assert!(!symbols(&project, &ctx, &ecu).has_map());
        keep(&[]);
        assert!(NAMES.with_borrow(BTreeMap::is_empty));
        ecu.elf = None;
        assert_eq!(symbols(&project, &ctx, &ecu), Symbols::NONE);
    }
}
