//! Immutable, artifact-local search projection. Never send a row number to a device.
use super::{
    artifact_index, elf_build_id, resolution::Owners, scalar_facts, Arc, AtomicBool, AtomicUsize,
    ElfArtifact, LoadedProject, Ordering, ScalarFacts, Selection, MAX_ELF_BYTES, PAGE_SIZE,
};
use canexus_core::{
    symbol_search::{Fields, Hit, Options, Query},
    xcp::{hierarchy, identity::ElfIdentityError},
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
    pub marked: BTreeSet<usize>,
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

#[derive(Debug, Default)]
pub(super) struct Rows(BTreeMap<usize, Row>);
impl std::ops::Index<usize> for Rows {
    type Output = Row;
    fn index(&self, id: usize) -> &Row {
        &self.0[&id]
    }
}

#[derive(Debug)]
pub(super) struct Index {
    pub rows: Rows,
    pub scanned: usize,
    pub streaming: bool,
    pub owners: Owners,
    pub complete: bool,
    pub paths: BTreeMap<String, Vec<usize>>,
    pub impact: BTreeMap<String, Impact>,
    pub a2l_warning: Option<String>,
    build_id: Option<Vec<u8>>,
    pub build_identity_error: Option<ElfIdentityError>,
    monitor: canexus_project::ElfRevisionMonitor,
}

#[derive(Default, Debug)]
pub(super) struct Impact {
    pub all: Vec<(usize, Option<String>)>,
    pub unresolved: Vec<(usize, Option<String>)>,
}
type Descriptions = Vec<(String, String)>;
impl Index {
    pub fn current(&self) -> bool {
        self.monitor.is_current()
    }
    pub fn ancestors(&self, id: usize) -> impl Iterator<Item = usize> + '_ {
        std::iter::successors(self.rows[id].parent, |&i| self.rows[i].parent)
    }
    fn build(
        project: &LoadedProject,
        path: &str,
    ) -> Result<(Self, ElfArtifact, Descriptions), String> {
        let resource = artifact_index(project, path)
            .ok_or("ELF resource is missing or ambiguous. Reload the project.")?;
        let artifact = ElfArtifact::load(project, resource, MAX_ELF_BYTES)
            .map_err(|e| format!("ELF snapshot: {e:?}"))?;
        // Offline symbol resolution does not establish ECU build identity.
        // Keep malformed notes visible without blocking independent DWARF parsing.
        // Never expose a partial or guessed build ID to the live-operation gates.
        let (build_id, build_identity_error) = match elf_build_id(artifact.bytes()) {
            Ok(id) => (id.map(<[u8]>::to_vec), None),
            Err(error) => (None, Some(error)),
        };
        let mut owners = Owners::load(project, path)?;
        let (names, a2l_warning) = match owners.a2l(project) {
            Ok(names) => (names, None),
            Err(e) => (
                Vec::new(),
                Some(format!("A2L descriptions incomplete · {e}")),
            ),
        };
        Ok((
            Self {
                a2l_warning,
                impact: BTreeMap::new(),
                rows: Rows::default(),
                paths: BTreeMap::new(),
                owners,
                complete: false,
                build_id,
                build_identity_error,
                monitor: artifact.monitor(),
                scanned: 0,
                streaming: false,
            },
            artifact,
            names,
        ))
    }

    pub fn validate(&self, s: &Selection) -> Result<ScalarFacts, String> {
        if s.ecu
            .as_ref()
            .is_some_and(|ecu| !self.owners.ecus.contains(ecu))
        {
            return Err("ECU and artifact mismatch".into());
        }
        if !self.complete {
            return Err("Incomplete hierarchy · exact identity unverified".into());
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

// Only the reusable presentation cache has a budget. A miss transparently
// switches to a cursor over the project's immutable catalog. Ordinals in this
// generation remain stable even for rows outside the retained page.
const CACHE_BYTES: usize = 32 * 1024 * 1024;

impl Row {
    fn from_entry(
        catalog: &super::Catalog<'_>,
        entry: hierarchy::Entry,
        parent: Option<usize>,
    ) -> Self {
        let selection = entry.key.and_then(|k| Selection::from_key(k, None));
        let facts = match &selection {
            None => Err("No bounded, exact UTF-8 selector".into()),
            Some(s)
                if entry.address.is_some()
                    || (entry.depth == 0
                        && !entry.expandable
                        && catalog.variables(s.root.as_bytes()).nth(64).is_none()) =>
            {
                scalar_facts(catalog, s)
            }
            _ => Err("Unavailable location, ambiguous selector or layout limit".into()),
        };
        Self {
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
        }
    }

    fn match_with<T>(
        &self,
        id: usize,
        owners: &Owners,
        view: &View,
        matcher: impl FnOnce(&Fields<'_>) -> Option<T>,
    ) -> Option<T> {
        if self.descriptive_ecu.is_some() && self.descriptive_ecu != view.ecu
            || view.only_favorites && !view.favorites.contains(&id)
        {
            return None;
        }
        let allowed = match view.access {
            Access::All => true,
            Access::Static => !self.address.is_empty(),
            Access::Scalar => self.facts.is_ok(),
            Access::Mutable => self.facts.as_ref().is_ok_and(|f| !f.read_only),
        };
        if !allowed {
            return None;
        }
        let extra = owners.fields(view.ecu.as_deref(), &self.name);
        matcher(&Fields {
            path: &self.name,
            leaf: &self.leaf,
            ty: &self.ty,
            address: &self.address,
            unit: &extra.unit,
            description: &extra.description,
            aliases: &extra.aliases,
        })
    }
}

#[derive(Ord, PartialOrd, Eq, PartialEq)]
struct Ranked {
    rank: u32,
    score: usize,
    depth: usize,
    name: String,
    unit: Option<String>,
    id: usize,
    ancestors: Vec<usize>,
}

#[derive(Default)]
struct Window {
    total: usize,
    offset: usize,
    ids: Vec<usize>,
    stack: Vec<usize>,
    last_parent: Option<usize>,
    ranked: std::collections::BinaryHeap<Ranked>,
    outline: BTreeSet<usize>,
    retain: BTreeSet<usize>,
    paths: BTreeSet<String>,
}

impl Window {
    fn tree_row(&mut self, id: usize, reveal: Option<usize>) {
        if self.total.is_multiple_of(PAGE_SIZE) && reveal.is_some_and(|id| !self.ids.contains(&id))
        {
            self.ids.clear();
            self.paths.clear();
            self.offset = self.total;
        }
        if self.total >= self.offset && self.ids.len() < PAGE_SIZE {
            self.ids.push(id);
        }
        self.total += 1;
    }

    fn visit(&mut self, id: usize, row: &Row, owners: &Owners, request: &Request, query: &Query) {
        self.stack.truncate(row.depth);
        let view = &request.view;
        let filtered =
            !request.filter.is_empty() || view.only_favorites || view.access != Access::All;
        if let Some(rank) = row.match_with(id, owners, view, |fields| query.rank(fields)) {
            if view.tree(&request.filter) {
                // Preorder guarantees each ancestor precedes all its matches.
                for i in 0..self.stack.len() {
                    let parent = self.stack[i];
                    if filtered && self.last_parent.is_none_or(|last| last < parent) {
                        self.tree_row(parent, view.reveal);
                        self.last_parent = Some(parent);
                    }
                    let collapsed = if filtered {
                        view.collapsed.contains(&parent)
                    } else {
                        !view.expanded.contains(&parent)
                    };
                    if collapsed {
                        self.stack.push(id);
                        return;
                    }
                }
                self.tree_row(id, view.reveal);
                if self.ids.last() == Some(&id) {
                    self.paths.insert(row.name.clone());
                }
                self.last_parent = Some(id);
            } else {
                let score = view.suggest.as_ref().map_or(0, |e| {
                    e.score(row, owners.fields(view.ecu.as_deref(), &row.name))
                });
                self.total += 1;
                let capacity = self.offset.saturating_add(PAGE_SIZE);
                let unit = row.selection.as_ref().map(|s| s.unit.as_str());
                // Compare borrowed keys before cloning the path and ancestors.
                // IDs are unique, so the final ancestor tie-break cannot differ.
                let key = (rank, score, row.depth, row.name.as_str(), unit, id);
                if self.ranked.len() < capacity
                    || self.ranked.peek().is_some_and(|worst| {
                        key < (
                            worst.rank,
                            worst.score,
                            worst.depth,
                            worst.name.as_str(),
                            worst.unit.as_deref(),
                            worst.id,
                        )
                    })
                {
                    if self.ranked.len() == capacity {
                        self.ranked.pop();
                    }
                    self.ranked.push(Ranked {
                        rank,
                        score,
                        depth: row.depth,
                        name: row.name.clone(),
                        unit: unit.map(str::to_owned),
                        id,
                        ancestors: self.stack.clone(),
                    });
                }
            }
        }
        self.stack.push(id);
    }

    fn finish(&mut self, request: &Request) {
        let filtered = !request.filter.is_empty()
            || request.view.only_favorites
            || request.view.access != Access::All;
        for result in std::mem::take(&mut self.ranked)
            .into_sorted_vec()
            .into_iter()
            .skip(self.offset)
        {
            self.ids.push(result.id);
            self.paths.insert(result.name);
            self.retain.extend(&result.ancestors);
            if filtered {
                for id in result.ancestors.into_iter().chain([result.id]) {
                    self.outline.insert(id);
                    if request.view.collapsed.contains(&id) {
                        break;
                    }
                }
            }
        }
        self.retain.extend(&self.ids);
        self.retain.extend(&request.marked);
    }
}

pub(super) fn inspect(
    project: Option<&LoadedProject>,
    request: Request,
    cache: Option<Arc<Index>>,
    progress: &Progress,
) -> Result<Page, String> {
    inspect_with_budget(project, request, cache, progress, CACHE_BYTES)
}

pub(super) fn inspect_with_budget(
    project: Option<&LoadedProject>,
    mut request: Request,
    cache: Option<Arc<Index>>,
    progress: &Progress,
    budget: usize,
) -> Result<Page, String> {
    let query = Query::new(&request.filter, &request.view.options)?;
    let mut window = Window {
        offset: request.offset,
        ..Default::default()
    };
    let index = if let Some(index) = cache {
        if !index.monitor.check() {
            return Err("ELF changed. Reload the project.".into());
        }
        select_ecu(&mut request, &index.owners);
        for (&id, row) in &index.rows.0 {
            if progress.cancel.load(Ordering::Relaxed) {
                return Err("Search cancelled".into());
            }
            window.visit(id, row, &index.owners, &request, &query);
        }
        window.finish(&request);
        index
    } else {
        let (mut index, artifact, names) =
            Index::build(project.ok_or("Missing ELF snapshot")?, &request.artifact)?;
        select_ecu(&mut request, &index.owners);
        let prepared = artifact
            .prepare_catalog()
            .map_err(|e| format!("DWARF catalog: {e:?}"))?;
        let catalog = prepared.borrow_dependent();
        if catalog.nodes().is_empty() {
            return Err(
                "No supported DWARF entries. Select a firmware ELF built with debug information."
                    .into(),
            );
        }
        let mut descriptions: BTreeSet<_> = names.iter().map(|(_, n)| n.as_str()).collect();
        let mut bytes = 0usize;
        index.complete = hierarchy::walk(catalog, |entry| {
            if progress.cancel.load(Ordering::Relaxed) {
                return false;
            }
            let id = index.scanned;
            index.scanned += 1;
            descriptions.remove(entry.path.as_str());
            let parent = entry.depth.checked_sub(1).map(|p| window.stack[p]);
            let row = Row::from_entry(catalog, entry, parent);
            window.visit(id, &row, &index.owners, &request, &query);
            if !index.streaming {
                bytes = bytes
                    .saturating_add(768 + row.name.len() * 4 + row.leaf.len() + row.ty.len() * 2);
                if bytes > budget {
                    index.streaming = true;
                    index.rows.0.clear();
                } else {
                    index.rows.0.insert(id, row);
                }
            }
            progress.scanned.store(index.scanned, Ordering::Relaxed);
            true
        });
        if progress.cancel.load(Ordering::Relaxed) {
            return Err("Indexing cancelled".into());
        }
        for (ecu, name) in &names {
            if !descriptions.contains(name.as_str()) {
                continue;
            }
            let id = index.scanned;
            index.scanned += 1;
            let row = Row {
                descriptive_ecu: Some(ecu.clone()),
                name: name.clone(),
                leaf: name.clone(),
                ty: "A2L".into(),
                address: String::new(),
                selection: None,
                facts: Err("Description only · no verified DWARF selector".into()),
                parent: None,
                depth: 0,
                expandable: false,
            };
            window.visit(id, &row, &index.owners, &request, &query);
            index.rows.0.insert(id, row);
        }
        window.finish(&request);
        if index.streaming {
            index.materialize(catalog, &window, &request, progress)?;
        }
        for (&id, row) in &index.rows.0 {
            if row.descriptive_ecu.is_none() {
                index.paths.entry(row.name.clone()).or_default().push(id);
            }
        }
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
        artifact
            .verify_contents()
            .map_err(|e| format!("ELF changed during inspection: {e:?}. Reload the project."))?;
        Arc::new(index)
    };
    request.offset = window.offset;
    let candidates = window
        .ids
        .into_iter()
        .map(|id| {
            let row = &index.rows[id];
            let mut selection = row.selection.clone();
            if let Some(s) = &mut selection {
                s.ecu.clone_from(&request.view.ecu);
            }
            Candidate {
                id,
                name: row.name.clone(),
                selection,
                facts: row.facts.clone(),
                hit: row
                    .match_with(id, &index.owners, &request.view, |fields| {
                        query.matches(fields)
                    })
                    .unwrap_or_else(|| Hit {
                        rank: 0,
                        spans: vec![],
                        evidence: "Parent".into(),
                    }),
            }
        })
        .collect();
    let checked = request.selected.iter().map(|s| index.validate(s)).collect();
    Ok(Page {
        request,
        build_id: index.build_id.clone(),
        index,
        total: window.total,
        candidates,
        filtered_tree: window.outline.into_iter().collect(),
        checked,
    })
}

fn select_ecu(request: &mut Request, owners: &Owners) {
    if request.view.ecu.is_none() && owners.ecus.len() == 1 {
        request.view.ecu = owners.ecus.first().cloned();
    }
}

impl Index {
    // Replay the immutable traversal for the requested page, stored references
    // and their ancestors. No row offset is persisted outside this generation.
    fn materialize(
        &mut self,
        catalog: &super::Catalog<'_>,
        window: &Window,
        request: &Request,
        progress: &Progress,
    ) -> Result<(), String> {
        let mut wanted: BTreeSet<String> = self
            .owners
            .bindings
            .iter()
            .map(|b| b.path.clone())
            .collect();
        wanted.extend(request.selected.iter().map(Selection::label));
        // Include every same-path candidate, even duplicates outside this page
        // or excluded by a field/access filter. A partial page cannot prove uniqueness.
        wanted.extend(window.paths.iter().cloned());
        let mut stack = Vec::<(usize, hierarchy::Entry)>::new();
        let mut ordinal = 0;
        self.complete &= hierarchy::walk(catalog, |entry| {
            if progress.cancel.load(Ordering::Relaxed) {
                return false;
            }
            let id = ordinal;
            ordinal += 1;
            stack.truncate(entry.depth);
            let keep = window.retain.contains(&id) || wanted.contains(&entry.path);
            stack.push((id, entry));
            if keep {
                let mut parent = None;
                for (i, item) in &stack {
                    self.rows
                        .0
                        .entry(*i)
                        .or_insert_with(|| Row::from_entry(catalog, item.clone(), parent));
                    parent = Some(*i);
                }
            }
            true
        });
        if progress.cancel.load(Ordering::Relaxed) {
            return Err("Indexing cancelled".into());
        }
        Ok(())
    }
}
