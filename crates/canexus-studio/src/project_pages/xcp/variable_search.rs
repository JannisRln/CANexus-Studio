//! ECU variable search for the "+ Signal" picker of plots and value
//! displays: one ECU's firmware, searched through the shared symbol index
//! off the GUI thread, results turned into measurement bindings.

use std::{sync::mpsc, time::Duration};

use canexus_project::{xcp_ecu, FileRevision, LoadedProject};
use eframe::egui;

use super::{
    artifact_index, plot_binding, share_index, shared_index,
    symbol_index::{Access, Numbers, Page, Request, View},
    Job, Selection, WorkerPermit, MAX_SEARCH_BYTES,
};
use crate::project_ui::ProjectUi;

/// Results listed per search; refine the search for more.
pub(crate) const MAX_RESULTS: usize = 64;

/// An ECU of the open project whose firmware can be searched.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SearchableEcu {
    pub id: String,
    pub label: String,
    artifact: String,
}

/// One found variable: its path and type, and the binding or why it cannot
/// be measured.
#[derive(Clone, Debug)]
pub(crate) struct Variable {
    pub path: String,
    pub ty: String,
    pub binding: Result<crate::plot::SignalBinding, String>,
}

/// A structure of the firmware.
#[derive(Debug)]
pub(super) struct Inside {
    pub(super) start: u64,
    pub(super) arrays: Vec<(Selection, Numbers)>,
}

/// State of one picker's variable search.
#[derive(Debug, Default)]
pub(crate) struct VariableSearch {
    ecu: Option<String>,
    /// Search arrays and structures instead of single values.
    aggregates: bool,
    /// Query of the shown results (or of the running job).
    searched: Option<(String, String)>,
    job: Option<Job>,
    revision: Option<FileRevision>,
    page: Option<Page>,
    /// The search could not start yet and is retried.
    waiting: bool,
    pub message: Option<String>,
}

/// ECUs of the open project with a firmware file.
pub(crate) fn searchable_ecus(project: &ProjectUi) -> Vec<SearchableEcu> {
    let Some(opened) = project.open_project() else {
        return Vec::new();
    };
    xcp_ecu::ecu_definitions(&opened.objects)
        .into_iter()
        .filter_map(Result::ok)
        .filter_map(|ecu| {
            let artifact = ecu.elf.clone()?;
            Some(SearchableEcu {
                label: ecu
                    .name
                    .clone()
                    .map_or_else(|| ecu.id.clone(), |name| format!("{name} ({})", ecu.id)),
                id: ecu.id,
                artifact,
            })
        })
        .collect()
}

impl VariableSearch {
    /// A search for arrays and structures. Unlike single values, they are
    /// listed without a query too.
    pub(super) fn for_aggregates() -> Self {
        Self {
            aggregates: true,
            ..Self::default()
        }
    }

    /// Whether it searches single values.
    pub(super) fn finds_values(&self) -> bool {
        !self.aggregates
    }

    /// The ECU searched, if any.
    pub(crate) fn ecu(&self) -> Option<&str> {
        self.ecu.as_deref()
    }

    /// Searches `ecu` from now on; results of another ECU are dropped.
    pub(crate) fn set_ecu(&mut self, ecu: Option<String>) {
        if self.ecu != ecu {
            *self = Self {
                ecu,
                aggregates: self.aggregates,
                ..Self::default()
            };
        }
    }

    /// True while the firmware index is built or searched.
    pub(crate) fn busy(&self) -> bool {
        self.job.is_some() || self.waiting
    }

    /// Collects a finished search and starts one for `query` when it
    /// differs from the shown results. An empty query lists nothing.
    pub(crate) fn update(&mut self, project: &ProjectUi, ctx: &egui::Context, query: &str) {
        self.poll(project);
        let Some(ecu) = searchable_ecus(project)
            .into_iter()
            .find(|candidate| Some(&candidate.id) == self.ecu.as_ref())
        else {
            self.page = None;
            self.searched = None;
            return;
        };
        let query = query.trim();
        if query.is_empty() && !self.aggregates {
            self.page = None;
            self.searched = None;
            self.message = None;
            return;
        }
        if query.len() > MAX_SEARCH_BYTES {
            self.message = Some("Search exceeds 512 UTF-8 bytes".into());
            return;
        }
        let wanted = (ecu.artifact.clone(), query.to_owned());
        if self.job.is_some() || self.searched.as_ref() == Some(&wanted) {
            return;
        }
        let Some((opened, index)) = project
            .open_project()
            .and_then(|opened| Some((opened, artifact_index(opened, &ecu.artifact)?)))
            .filter(|(_, index)| project.elf_snapshot_current(*index))
        else {
            self.message = Some("The firmware of this ECU is not available.".into());
            return;
        };
        let revision = project.elf_revision(index);
        let cache = self
            .page
            .as_ref()
            .filter(|page| {
                page.request.artifact == ecu.artifact
                    && self.revision == revision
                    && page.index.current()
            })
            .map(|page| page.index.clone())
            .or_else(|| shared_index(&ecu.artifact, project));
        let snapshot = cache.is_none().then(|| snapshot(opened, project));
        let request = Request {
            artifact: ecu.artifact.clone(),
            filter: query.to_owned(),
            view: View {
                tree: Some(false),
                access: if self.aggregates {
                    Access::Aggregate
                } else {
                    Access::Scalar
                },
                ecu: Some(ecu.id.clone()),
                ..View::default()
            },
            offset: 0,
            limit: MAX_RESULTS,
            around: None,
            selected: Vec::new(),
        };
        match WorkerPermit::acquire()
            .and_then(|permit| Job::start(snapshot, request, ctx.clone(), cache, permit))
        {
            Ok(job) => {
                self.job = Some(job);
                self.waiting = false;
                self.revision = revision;
                self.searched = Some(wanted);
                self.message = None;
            }
            Err(error) => {
                // Usually both ELF workers are busy (e.g. the Symbol
                // Explorer builds the index); retry shortly.
                self.message = Some(error);
                self.waiting = true;
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }
    }

    fn poll(&mut self, project: &ProjectUi) {
        let Some(job) = &self.job else {
            return;
        };
        let result = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("ELF worker stopped unexpectedly".into()),
        };
        self.job = None;
        match result {
            Ok(page) if page.index.current() => {
                share_index(&page.request.artifact, project, &page.index);
                self.page = Some(page);
                self.message = None;
            }
            Ok(_) => {
                self.page = None;
                self.searched = None;
                self.message = Some("ELF changed. Searching again.".into());
            }
            Err(error) => {
                self.page = None;
                self.message = Some(error);
            }
        }
    }

    /// Total matches of the shown search.
    pub(crate) fn total(&self) -> usize {
        self.page.as_ref().map_or(0, |page| page.total)
    }

    /// The shown arrays and structures: path, type and what to show, or why
    /// that is not possible.
    pub(super) fn aggregates(&self) -> Vec<(String, String, Result<Selection, &'static str>)> {
        let Some(page) = &self.page else {
            return Vec::new();
        };
        page.candidates
            .iter()
            .take(MAX_RESULTS)
            .map(|candidate| {
                let row = &page.rows[candidate.id];
                let selection = row
                    .selection
                    .clone()
                    .map(|mut selection| {
                        selection.ecu = page.request.view.ecu.clone();
                        selection
                    })
                    .ok_or("Inside an array: search for one element, for example name[0]");
                (candidate.name.clone(), row.ty.clone(), selection)
            })
            .collect()
    }

    /// The shown single values: path, type and what to measure, or why that
    /// is not possible.
    pub(super) fn values(&self) -> Vec<(String, String, Result<Selection, String>)> {
        let Some(page) = &self.page else {
            return Vec::new();
        };
        let selection = |id: usize| {
            let row = &page.rows[id];
            row.facts.as_ref().map_err(Clone::clone)?;
            let mut selection = row
                .selection
                .clone()
                .ok_or("Choose one array element, for example name[0]")?;
            selection.ecu = page.request.view.ecu.clone();
            Ok(selection)
        };
        page.candidates
            .iter()
            .take(MAX_RESULTS)
            .map(|candidate| {
                let row = &page.rows[candidate.id];
                (
                    candidate.name.clone(),
                    row.ty.clone(),
                    selection(candidate.id),
                )
            })
            .collect()
    }

    /// The array or structure with exactly the searched path; `None` while
    /// the search runs.
    pub(super) fn aggregate(&self, path: &str) -> Option<Result<Selection, String>> {
        if self.busy() {
            return None;
        }
        if let Some(message) = &self.message {
            return Some(Err(message.clone()));
        }
        let arrays = self.aggregates().into_iter();
        let found = arrays.map(|(name, _, selection)| (name, selection.map_err(str::to_owned)));
        Some(only(path, found, "array"))
    }

    /// The address of the structure `path` and the arrays of numbers in it.
    /// `None` until the search for exactly this path is done.
    pub(super) fn inside(&self, path: &str) -> Option<Result<Inside, String>> {
        if self.busy() {
            return None;
        }
        if let Some(message) = &self.message {
            return Some(Err(message.clone()));
        }
        let missing = || format!("no structure {path} in the firmware");
        let page = match &self.page {
            Some(page) => page,
            None => return Some(Err(missing())),
        };
        let mut wholes = page.candidates.iter().filter(|found| found.name == path);
        let start = match (wholes.next(), wholes.next()) {
            (Some(_), Some(_)) => {
                return Some(Err(format!("several variables {path} in the firmware")))
            }
            (whole, _) => whole.and_then(|whole| page.index.address(whole.id)),
        };
        let Some(start) = start else {
            return Some(Err(missing()));
        };
        let arrays = page
            .candidates
            .iter()
            .filter(|found| {
                let rest = found.name.strip_prefix(path);
                rest.is_some_and(|rest| rest.starts_with('.'))
            })
            .filter_map(|found| {
                let mut selection = page.rows[found.id].selection.clone()?;
                selection.ecu.clone_from(&page.request.view.ecu);
                Some((selection, page.index.numbers(found.id)?))
            })
            .collect();
        Some(Ok(Inside { start, arrays }))
    }

    /// Like [`Self::aggregate`] for a single value.
    pub(super) fn value(&self, path: &str) -> Option<Result<Selection, String>> {
        if self.busy() {
            return None;
        }
        if let Some(message) = &self.message {
            return Some(Err(message.clone()));
        }
        let values = self.values().into_iter();
        let found = values.map(|(name, _, selection)| (name, selection));
        Some(only(path, found, "value"))
    }

    /// The shown results, at most [`MAX_RESULTS`].
    pub(crate) fn results(&self, project: &ProjectUi) -> Vec<Variable> {
        let (Some(page), Some(opened)) = (&self.page, project.open_project()) else {
            return Vec::new();
        };
        page.candidates
            .iter()
            .take(MAX_RESULTS)
            .map(|candidate| {
                let row = &page.rows[candidate.id];
                Variable {
                    path: candidate.name.clone(),
                    ty: row.ty.clone(),
                    binding: binding(opened, page, candidate.id),
                }
            })
            .collect()
    }
}

/// The one result with exactly this path.
fn only(
    path: &str,
    found: impl Iterator<Item = (String, Result<Selection, String>)>,
    what: &str,
) -> Result<Selection, String> {
    let mut found = found.filter(|(name, _)| name == path);
    match (found.next(), found.next()) {
        (None, _) => Err(format!("no {what} of this name in the firmware")),
        (Some(_), Some(_)) => Err(format!("several {what}s of this name in the firmware")),
        (Some((_, selection)), None) => selection,
    }
}

/// The measurement binding of one result row, validated like an explicit
/// add in the Symbol Explorer.
fn binding(
    project: &LoadedProject,
    page: &Page,
    id: usize,
) -> Result<crate::plot::SignalBinding, String> {
    let row = &page.rows[id];
    row.facts.as_ref().map_err(Clone::clone)?;
    let mut selection = row
        .selection
        .clone()
        .ok_or("Choose one array element, for example name[0]")?;
    selection.ecu = page.request.view.ecu.clone();
    selection.expected = Some(page.index.validate(&selection)?);
    plot_binding(project, &page.request.artifact, &selection)
}

/// Project snapshot for building an index, with the current symbol catalog.
pub(super) fn snapshot(opened: &LoadedProject, project: &ProjectUi) -> LoadedProject {
    let mut snapshot = opened.clone();
    if let Some(objects) = project.symbol_catalog() {
        snapshot.objects.clone_from(objects);
    }
    snapshot
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::{
        thread,
        time::{Duration, Instant},
    };

    pub(crate) fn open_demo(dir: &std::path::Path) -> ProjectUi {
        crate::demo_project::materialize(dir).unwrap();
        reopen(dir)
    }

    /// Opens the project in `dir` as it is there.
    pub(crate) fn reopen(dir: &std::path::Path) -> ProjectUi {
        let manifest = dir.join("canexus.toml");
        let mut project = ProjectUi::with_store_path(None);
        project.request_open(&manifest.display().to_string());
        let deadline = Instant::now() + Duration::from_secs(10);
        while project.is_loading() {
            project.poll();
            assert!(Instant::now() < deadline, "project load timed out");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(project.open_project().is_some());
        project
    }

    fn search(search: &mut VariableSearch, project: &ProjectUi, query: &str) {
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            search.update(project, &ctx, query);
            if !search.busy() && search.searched.as_ref().is_some_and(|(_, q)| q == query) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "search timed out: {:?}",
                search.message
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn demo_ecu_variables_become_measurement_bindings() {
        let dir = tempfile::tempdir().unwrap();
        let project = open_demo(dir.path());
        let ecus = searchable_ecus(&project);
        assert_eq!(ecus.len(), 1, "{ecus:?}");
        assert_eq!(ecus[0].id, "demo_ecu");

        let mut variables = VariableSearch::default();
        variables.set_ecu(Some(ecus[0].id.clone()));
        // Nothing is searched without a query.
        variables.update(&project, &egui::Context::default(), "  ");
        assert!(!variables.busy());
        assert!(variables.results(&project).is_empty());

        search(&mut variables, &project, "speed");
        assert!(variables.message.is_none(), "{:?}", variables.message);
        let results = variables.results(&project);
        let paths: Vec<_> = results.iter().map(|v| v.path.as_str()).collect();
        assert!(paths.contains(&"vehicle_speed_kmh"), "{paths:?}");
        assert!(paths.contains(&"engine.engine_speed_rpm"), "{paths:?}");
        assert!(variables.total() >= results.len());
        let speed = results
            .iter()
            .find(|v| v.path == "vehicle_speed_kmh")
            .unwrap();
        let crate::plot::SignalBinding::Xcp(binding) = speed.binding.as_ref().unwrap() else {
            panic!("an ECU variable must bind to XCP");
        };
        let key = binding
            .resolve()
            .expect("binding resolves to a measurement key");
        assert_eq!(key.ecu().map(|ecu| ecu.as_str()), Some("demo_ecu"));

        // A second search reuses the index and replaces the results.
        search(&mut variables, &project, "lambda");
        let results = variables.results(&project);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, "lambda_ppm");
        assert!(results[0].binding.is_ok());

        // Another ECU drops the results; an unknown one lists nothing.
        variables.set_ecu(Some("missing".into()));
        variables.update(&project, &egui::Context::default(), "lambda");
        assert!(variables.results(&project).is_empty());
        assert!(!variables.busy());
    }
}
