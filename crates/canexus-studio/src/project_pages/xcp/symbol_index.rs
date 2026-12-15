//! Immutable, artifact-local search projection. Never send a row number to a device.
use super::{
    artifact_index, dwarf, elf_build_id, resolution::Owners, scalar_facts, Arc, AtomicBool,
    AtomicUsize, Catalog, ElfArtifact, LoadedProject, Ordering, ScalarFacts, Selection,
    MAX_ELF_BYTES, PAGE_SIZE,
};
use canexus_core::{
    symbol_search::{Fields, Hit, Options, Query},
    xcp::hierarchy,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default, Debug)]
pub(super) struct Progress {
    pub cancel: AtomicBool,
    pub scanned: AtomicUsize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct View {
    pub options: Options,
    pub tree: Option<bool>,
    pub expanded: BTreeSet<usize>,
    pub collapsed: BTreeSet<usize>,
    pub favorites: BTreeSet<usize>,
    pub only_favorites: bool,
    pub access: Access,
    pub ecu: Option<String>,
    pub suggest: Option<super::resolution::Evidence>,
    pub reveal: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Access {
    #[default]
    All,
    Static,
    Scalar,
    Mutable,
}

impl View {
    pub fn tree(&self, filter: &str) -> bool {
        self.tree
            .unwrap_or(filter.is_empty() && self.suggest.is_none())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Request {
    pub artifact: String,
    pub filter: String,
    pub view: View,
    pub offset: usize,
    pub selected: Vec<Selection>,
}

#[derive(Debug)]
pub(super) struct Row {
    pub descriptive_ecu: Option<String>,
    pub name: String,
    pub leaf: String,
    pub ty: String,
    pub address: String,
    pub selection: Option<Selection>,
    pub facts: Result<ScalarFacts, String>,
    pub parent: Option<usize>,
    pub depth: usize,
    pub expandable: bool,
}

#[derive(Debug)]
pub(super) struct Index {
    pub rows: Vec<Row>,
    pub owners: Owners,
    pub complete: bool,
    pub paths: BTreeMap<String, Vec<usize>>,
    pub impact: BTreeMap<String, Impact>,
    pub a2l_warning: Option<String>,
    build_id: Option<Vec<u8>>,
    monitor: canexus_project::ElfRevisionMonitor,
}

#[derive(Default, Debug)]
pub(super) struct Impact {
    pub all: Vec<(usize, Option<String>)>,
    pub unresolved: Vec<(usize, Option<String>)>,
}
impl Index {
    pub fn current(&self) -> bool {
        self.monitor.check()
    }
    pub fn ancestors(&self, id: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.rows[id].parent, |&i| self.rows[i].parent)
    }
    fn build(project: &LoadedProject, path: &str, progress: &Progress) -> Result<Self, String> {
        let index = artifact_index(project, path)
            .ok_or("ELF resource is missing or ambiguous. Reload the project.")?;
        let artifact = ElfArtifact::load(project, index, MAX_ELF_BYTES)
            .map_err(|error| format!("ELF snapshot: {error:?}"))?;
        let catalog = Catalog::parse(artifact.bytes(), dwarf::Limits::default())
            .map_err(|e| format!("DWARF catalog: {e:?}"))?;
        if catalog.nodes().is_empty() {
            return Err(
                "No supported DWARF entries. Select a firmware ELF built with debug information."
                    .into(),
            );
        }
        let build_id = elf_build_id(artifact.bytes())
            .map_err(|e| format!("ELF build identity: {e:?}"))?
            .map(<[u8]>::to_vec);
        let mut rows = Vec::new();
        let mut paths = BTreeMap::<String, Vec<usize>>::new();
        let mut parents = Vec::new();
        let mut bytes = 0usize;
        let complete = hierarchy::walk(&catalog, |entry| {
            if progress.cancel.load(Ordering::Relaxed) {
                return false;
            }
            parents.truncate(entry.depth);
            let parent = parents.last().copied();
            let id = rows.len();
            parents.push(id);
            let selection = entry.key.and_then(|k| Selection::from_key(k, None));
            // Include the owned selector, path lookup and presentation strings.
            bytes += 640
                + entry.path.len() * 4
                + entry.leaf.len()
                + entry.ty.len() * 2
                + selection
                    .as_ref()
                    .map_or(0, |s| s.unit.len() + s.steps.len() * 48);
            if bytes > 160 * 1024 * 1024 {
                return false;
            }
            let facts = match &selection {
                None => Err("No bounded, exact UTF-8 selector".into()),
                Some(s) if entry.address.is_some() => scalar_facts(&catalog, s),
                Some(s)
                    if catalog.variables(s.root.as_bytes()).nth(64).is_none()
                        && entry.depth == 0
                        && !entry.expandable =>
                {
                    scalar_facts(&catalog, s)
                }
                Some(_) => Err("Unavailable location, ambiguous selector or layout limit".into()),
            };
            paths.entry(entry.path.clone()).or_default().push(id);
            rows.push(Row {
                descriptive_ecu: None,
                name: entry.path,
                leaf: entry.leaf,
                ty: entry.ty,
                address: entry
                    .address
                    .map_or_else(String::new, |a| format!("0x{a:X}")),
                selection,
                facts,
                parent,
                depth: entry.depth,
                expandable: entry.expandable,
            });
            progress.scanned.store(rows.len(), Ordering::Relaxed);
            true
        });
        if progress.cancel.load(Ordering::Relaxed) {
            return Err("Indexing cancelled".into());
        }
        artifact
            .verify_contents()
            .map_err(|e| format!("ELF changed during inspection: {e:?}. Reload the project."))?;
        let mut owners = Owners::load(project, path)?;
        let mut a2l_warning = None;
        match owners.a2l(project) {
            Ok(names) => {
                for (ecu, name) in names {
                    if paths.contains_key(&name) {
                        continue;
                    }
                    rows.push(Row {
                        descriptive_ecu: Some(ecu),
                        name: name.clone(),
                        leaf: name,
                        ty: "A2L".into(),
                        address: String::new(),
                        selection: None,
                        facts: Err("Description only · no matching DWARF selector".into()),
                        parent: None,
                        depth: 0,
                        expandable: false,
                    });
                }
            }
            Err(e) => a2l_warning = Some(format!("A2L descriptions incomplete · {e}")),
        }
        let mut index = Self {
            a2l_warning,
            impact: BTreeMap::new(),
            rows,
            paths,
            owners,
            complete,
            build_id,
            monitor: artifact.monitor(),
        };
        for (i, binding) in index.owners.bindings.iter().enumerate() {
            if progress.cancel.load(Ordering::Relaxed) {
                return Err("Indexing cancelled".into());
            }
            let status = binding.status(&index).err();
            let impact = index.impact.entry(binding.ecu.clone()).or_default();
            if status.is_some() {
                impact.unresolved.push((i, status.clone()));
            }
            impact.all.push((i, status));
        }
        Ok(index)
    }

    pub fn validate(&self, s: &Selection) -> Result<ScalarFacts, String> {
        if s.ecu
            .as_ref()
            .is_some_and(|ecu| !self.owners.ecus.contains(ecu))
        {
            return Err("ECU and artifact mismatch".into());
        }
        let ids = self
            .paths
            .get(&s.label())
            .ok_or("Missing variable or member")?;
        let mut exact = ids
            .iter()
            .map(|&id| &self.rows[id])
            .filter(|r| r.selection.as_ref().is_some_and(|key| key.key() == s.key()));
        let row = exact
            .next()
            .ok_or("Missing exact scope or compilation unit")?;
        if exact.next().is_some() {
            return Err("Ambiguous variable".into());
        }
        let facts = row.facts.clone()?;
        s.compatible(&facts)?;
        Ok(facts)
    }
}

#[derive(Debug)]
pub(super) struct Candidate {
    pub id: usize,
    pub hit: Hit,
    pub selection: Option<Selection>,
    pub facts: Result<ScalarFacts, String>,
    pub name: String,
}

#[derive(Debug)]
pub(super) struct Page {
    pub request: Request,
    pub index: Arc<Index>,
    pub build_id: Option<Vec<u8>>,
    pub total: usize,
    pub candidates: Vec<Candidate>,
    pub filtered_tree: Vec<usize>,
    checked: Vec<Result<ScalarFacts, String>>,
}

impl Page {
    pub fn facts(&self, selection: &Selection) -> Option<&Result<ScalarFacts, String>> {
        self.request
            .selected
            .iter()
            .position(|v| v == selection)
            .map(|i| &self.checked[i])
            .or_else(|| {
                self.candidates
                    .iter()
                    .find(|row| {
                        row.selection
                            .as_ref()
                            .is_some_and(|s| s.key() == selection.key() && s.ecu == selection.ecu)
                            && row.facts.as_ref().ok() == selection.expected.as_ref()
                    })
                    .map(|r| &r.facts)
            })
    }
}

pub(super) fn inspect(
    project: Option<&LoadedProject>,
    mut request: Request,
    cache: Option<Arc<Index>>,
    progress: &Progress,
) -> Result<Page, String> {
    let query = Query::new(&request.filter, &request.view.options)?;
    let index = match cache {
        Some(index) => index,
        None => Arc::new(Index::build(
            project.ok_or("Missing ELF snapshot")?,
            &request.artifact,
            progress,
        )?),
    };
    if !index.monitor.check() {
        return Err("ELF changed. Reload the project.".into());
    }
    if request.view.ecu.is_none() && index.owners.ecus.len() == 1 {
        request.view.ecu = index.owners.ecus.first().cloned()
    }
    let view = &request.view;
    let tree = view.tree(&request.filter);
    let filtered = !request.filter.is_empty() || view.only_favorites || view.access != Access::All;
    let mut matched = vec![false; index.rows.len()];
    let mut order = Vec::new();
    let mut visible = vec![false; index.rows.len()];
    let fields = |row: &Row| index.owners.fields(view.ecu.as_deref(), &row.name);
    let hit = |row: &Row| {
        let extra = fields(row);
        query.matches(&Fields {
            path: &row.name,
            leaf: &row.leaf,
            ty: &row.ty,
            address: &row.address,
            unit: &extra.unit,
            description: &extra.description,
            aliases: &extra.aliases,
        })
    };
    for (i, row) in index.rows.iter().enumerate() {
        if progress.cancel.load(Ordering::Relaxed) {
            return Err("Search cancelled".into());
        }
        if row.descriptive_ecu.is_some() && row.descriptive_ecu != view.ecu {
            continue;
        }
        if view.only_favorites && !view.favorites.contains(&i) {
            continue;
        }
        let access = match view.access {
            Access::All => true,
            Access::Static => !row.address.is_empty(),
            Access::Scalar => row.facts.is_ok(),
            Access::Mutable => row.facts.as_ref().is_ok_and(|f| !f.read_only),
        };
        if !access {
            continue;
        }
        if let Some(h) = hit(row) {
            matched[i] = true;
            if tree || filtered {
                visible[i] = true;
                if filtered {
                    for parent in index.ancestors(i) {
                        visible[parent] = true
                    }
                }
            }
            if !tree {
                let score = view
                    .suggest
                    .as_ref()
                    .map_or(0, |path| path.score(row, fields(row)));
                order.push((i, h.rank, score));
            }
        }
    }
    let mut filtered_tree = Vec::new();
    if tree || filtered {
        for (i, row) in index.rows.iter().enumerate() {
            if let Some(parent) = row.parent {
                visible[i] &= visible[parent]
                    && if filtered {
                        !view.collapsed.contains(&parent)
                    } else {
                        view.expanded.contains(&parent)
                    };
            }
            if visible[i] {
                if tree {
                    order.push((i, 0, 0));
                } else {
                    filtered_tree.push(i);
                }
            }
        }
    }
    if !tree {
        order.sort_by_key(|&(i, rank, score)| {
            let row = &index.rows[i];
            (
                rank,
                score,
                row.depth,
                &row.name,
                row.selection.as_ref().map(|s| &s.unit),
                i,
            )
        });
    }
    if let Some(id) = view.reveal {
        if let Some(pos) = order.iter().position(|&(i, _, _)| i == id) {
            request.offset = pos / PAGE_SIZE * PAGE_SIZE;
        }
    }
    let total = order.len();
    let candidates = order
        .into_iter()
        .skip(request.offset)
        .take(PAGE_SIZE)
        .map(|(id, _, _)| {
            let row = &index.rows[id];
            let mut selection = row.selection.clone();
            if let Some(s) = &mut selection {
                s.ecu = view.ecu.clone()
            }
            Candidate {
                id,
                name: row.name.clone(),
                selection,
                facts: row.facts.clone(),
                hit: if matched[id] {
                    hit(row).expect("deterministic query")
                } else {
                    Hit {
                        rank: 0,
                        spans: vec![],
                        evidence: "Parent".into(),
                    }
                },
            }
        })
        .collect();
    let checked = request.selected.iter().map(|s| index.validate(s)).collect();
    Ok(Page {
        request,
        build_id: index.build_id.clone(),
        index,
        total,
        candidates,
        filtered_tree,
        checked,
    })
}
