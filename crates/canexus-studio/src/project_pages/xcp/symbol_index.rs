//! Thin application adapter over the isolated `canexus-signal-engine`.
//!
//! The engine owns discovery, the compact index, matching, ranking, tree
//! pages and query caching. This module adds only project concerns: ECU
//! owners and their A2L/metadata annotations, scalar access facts from the
//! retained DWARF catalog, binding validation and revision checks. Row
//! numbers are generation-local engine ordinals; never send one to a device.
use super::{
    artifact_index, elf_build_id, resolution::Owners, scalar_facts, Arc, AtomicUsize, ElfArtifact,
    Fact, Kind, LoadedProject, Ordering, ScalarFacts, Selection, MAX_ELF_BYTES,
};
use canexus_core::{
    symbol_search::{Hit, Options, Query},
    xcp::{
        identity::ElfIdentityError,
        metadata::Opaque,
        scalar::{Codec, ScalarType},
        toolchain::{self, Toolchain},
    },
};
use canexus_project::PreparedElfCatalog;
use canexus_signal_engine::{
    self as engine, Annotation, Annotations, AnnotationsBuilder, BuildOptions, CancellationToken,
    EngineError, ScoreInput, SearchEngine, SearchOptions, SearchQuery, SignalId, SignalIndex,
    TemplateClass, TemplateFacts, TreeRequest, TypeCategory,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Mutex, OnceLock, Weak},
};

mod behind;
pub(super) use behind::{is_behind, Casts};

use crate::symbol_favorites::Names;

/// Entries that one request of the Symbol Explorer loads around the visible
/// ones.
pub(super) const WINDOW: usize = 256;

/// Most entries the Symbol Explorer scrolls through; a search narrows more.
pub(super) const MAX_ENTRIES: usize = engine::LOCATE_WINDOW;

/// Most rows behind opened pointers on one page.
const MAX_BEHIND: usize = 512;

#[derive(Default, Debug)]
pub(super) struct Progress {
    pub cancel: CancellationToken,
    /// Discovered index templates while indexing.
    pub scanned: AtomicUsize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct View {
    pub options: Options,
    pub tree: Option<bool>,
    pub expanded: BTreeSet<usize>,
    pub collapsed: BTreeSet<usize>,
    /// Types chosen for pointers instead of the declared ones.
    pub casts: Casts,
    /// Lists these variables only.
    pub only: Option<Names>,
    pub access: Access,
    /// List function variables without a fixed address; off by default.
    pub locals: bool,
    pub ecu: Option<String>,
    pub suggest: Option<super::resolution::Evidence>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) enum Access {
    #[default]
    All,
    Static,
    Scalar,
    Mutable,
    /// Arrays and structures, for the XCP Array widget.
    Aggregate,
    Pointer,
}

impl From<Access> for engine::Access {
    fn from(access: Access) -> Self {
        match access {
            Access::All => Self::All,
            Access::Static => Self::Static,
            Access::Scalar => Self::Scalar,
            Access::Mutable => Self::Mutable,
            Access::Aggregate => Self::Aggregate,
            Access::Pointer => Self::Pointer,
        }
    }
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
    /// First entry to load, and how many.
    pub offset: usize,
    pub limit: usize,
    /// Load the entries around this row instead, if it is listed.
    pub around: Option<usize>,
    pub selected: Vec<Selection>,
}

/// An array of numbers in the firmware.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Numbers {
    pub address: u64,
    pub kind: ScalarType,
    pub count: usize,
}

/// Presentation row, materialized on demand from engine metadata.
#[derive(Clone, Debug)]
pub(super) struct Row {
    pub name: String,
    pub concrete_path: Option<String>,
    pub leaf: String,
    pub ty: String,
    /// `None` for an A2L entry without a variable.
    pub category: Option<TypeCategory>,
    /// Size of the whole value, also of an array or structure.
    pub bytes: Option<u64>,
    pub address: String,
    pub selection: Option<Selection>,
    pub facts: Result<ScalarFacts, String>,
    pub depth: usize,
    pub expandable: bool,
    /// For a pointer, whether the firmware says what it refers to.
    pub pointer: Option<Result<(), Opaque>>,
    /// Levels behind a pointer with a fixed address; 0 for other rows.
    pub level: usize,
}

impl Row {
    /// Whether this row stays closed until the user opens it, in contrast to
    /// structures around a match.
    pub fn opens_by_hand(&self) -> bool {
        self.pointer.is_some() || self.level > 0
    }
}

/// Rows referenced by one page.
#[derive(Debug, Default)]
pub(super) struct Rows(BTreeMap<usize, Row>);
impl Rows {
    pub fn contains(&self, id: usize) -> bool {
        self.0.contains_key(&id)
    }
    pub fn insert(&mut self, id: usize, row: Row) {
        self.0.insert(id, row);
    }
}
impl std::ops::Index<usize> for Rows {
    type Output = Row;
    fn index(&self, id: usize) -> &Row {
        &self.0[&id]
    }
}

/// One immutable index generation of a firmware artifact.
pub(super) struct Index {
    engine: SearchEngine,
    annotations: Annotations,
    catalog: Arc<PreparedElfCatalog>,
    /// Signals and description-only entries of this generation.
    pub scanned: usize,
    pub templates: usize,
    pub disk_cached: bool,
    pub owners: Owners,
    pub complete: bool,
    pub impact: BTreeMap<String, Impact>,
    pub a2l_warning: Option<String>,
    build_id: Option<Vec<u8>>,
    /// Suggested EPK location from the symbol table (operator confirms it).
    epk: Option<canexus_core::xcp::identity::EpkCandidate>,
    pub build_identity_error: Option<ElfIdentityError>,
    /// Target and compilers of the firmware, for people.
    pub toolchain: Vec<String>,
    /// What stands out about them, and whether it is a contradiction.
    pub findings: Vec<(bool, String)>,
    monitor: canexus_project::ElfRevisionMonitor,
    /// Rows made for opened pointers.
    behind: Mutex<behind::Nodes>,
}

impl std::fmt::Debug for Index {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Index")
            .field("generation", &self.engine.index().generation())
            .field("scanned", &self.scanned)
            .field("complete", &self.complete)
            .finish_non_exhaustive()
    }
}

#[derive(Default, Debug)]
pub(super) struct Impact {
    pub all: Vec<(usize, Option<String>)>,
    pub unresolved: Vec<(usize, Option<String>)>,
}

/// Measurable values below one row.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Values {
    pub rows: Vec<usize>,
    pub paths: Vec<String>,
    /// Members that cannot be measured, for example pointers.
    pub skipped: usize,
}

fn too_many(limit: usize) -> String {
    format!(
        "More than {limit} values at once: choose fewer elements or open the struct and take single members."
    )
}

/// Array elements written as `0-3, 7`; `*` or nothing means all.
fn parse_elements(text: &str, length: u64, limit: usize) -> Result<Vec<u64>, String> {
    let text = text.trim();
    let all;
    let text = if text.is_empty() || text == "*" {
        all = format!("0-{}", length.saturating_sub(1));
        &all
    } else {
        text
    };
    let mut chosen = BTreeSet::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let number = |value: &str| {
            value
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("Write elements like 0-3, 7 instead of \"{part}\""))
        };
        let (first, last) = match part.split_once('-') {
            Some((first, last)) => (number(first)?, number(last)?),
            None => (number(part)?, number(part)?),
        };
        if first > last {
            return Err(format!("\"{part}\" runs backwards"));
        }
        if last >= length {
            return Err(format!(
                "Element {last} does not exist; the array has {length} elements, counted from 0"
            ));
        }
        if last - first >= limit as u64 {
            return Err(too_many(limit));
        }
        chosen.extend(first..=last);
        if chosen.len() > limit {
            return Err(too_many(limit));
        }
    }
    if chosen.is_empty() {
        return Err("Choose at least one element".into());
    }
    Ok(chosen.into_iter().collect())
}

/// Access facts of an index entry. `root` is the variable, if the selector
/// is unique and it has a static address.
fn facts_for(
    catalog: &super::Catalog<'_>,
    selection: Option<&Selection>,
    root: Option<&canexus_core::xcp::dwarf::Node<'_>>,
) -> Result<ScalarFacts, String> {
    match selection {
        None => Err("No bounded, exact UTF-8 selector".into()),
        Some(s) => match root {
            Some(root) => super::root_scalar_facts(catalog, root, s),
            None => Err("Unavailable location, ambiguous selector or layout limit".into()),
        },
    }
}

/// Most compilers listed for one firmware.
const MAX_COMPILERS: usize = 6;

/// The text of an unknown compiler may hold its whole command line. Its
/// middle is left out; the CLI prints all of it.
fn shortened(text: String) -> String {
    const START: usize = 100;
    const END: usize = 40;
    let length = text.chars().count();
    if length <= START + END {
        return text;
    }
    let start: String = text.chars().take(START).collect();
    let end: String = text.chars().skip(length - END).collect();
    format!("{start} … {end}")
}

/// Target first, then the compilers with most units.
fn toolchain_lines(toolchain: &Toolchain<'_>) -> Vec<String> {
    let groups = &toolchain.groups;
    let mut lines = vec![toolchain.target_label()];
    lines.extend(
        groups
            .iter()
            .take(MAX_COMPILERS)
            .map(|group| shortened(group.label())),
    );
    if groups.len() > MAX_COMPILERS {
        lines.push(format!("{} more", groups.len() - MAX_COMPILERS));
    }
    lines
}

fn engine_error(error: EngineError, cancelled: &str) -> String {
    match error {
        EngineError::Cancelled => cancelled.into(),
        EngineError::InvalidQuery(message) => message,
        other => format!("Signal index: {other}"),
    }
}

type SharedIndices = BTreeMap<(PathBuf, [u8; 32]), Weak<SignalIndex>>;
static SHARED_INDICES: OnceLock<Mutex<SharedIndices>> = OnceLock::new();

fn cache_path(project: &LoadedProject, source: &engine::SourceIdentity) -> Option<PathBuf> {
    // Tests do not write to the real user's cache.
    if cfg!(test) {
        return None;
    }
    let project_file = project.instance.project_file();
    let state = crate::workspace_layout::state_dir()?;
    if state.starts_with(project_file.parent()?) {
        return None;
    }
    let project_hash = engine::source_identity(project_file.as_os_str().as_encoded_bytes());
    Some(
        state
            .join("symbol-index")
            .join(crate::diagnostics::hex(&project_hash.content_hash).replace(' ', ""))
            .join(format!(
                "studio-v{}-{}.cxsigix",
                engine::persist::FORMAT_VERSION,
                crate::diagnostics::hex(&source.content_hash).replace(' ', "")
            )),
    )
}

fn shared_signals(
    project: &LoadedProject,
    source: engine::SourceIdentity,
    progress: &Progress,
    build: impl FnOnce() -> engine::Result<SignalIndex>,
) -> engine::Result<Arc<SignalIndex>> {
    let key = (
        project.instance.project_file().to_owned(),
        source.content_hash,
    );
    let mut shared = SHARED_INDICES
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .map_err(|_| EngineError::Io("Shared symbol cache lock failed".into()))?;
    shared.retain(|_, index| index.strong_count() > 0);
    if progress.cancel.is_cancelled() {
        return Err(EngineError::Cancelled);
    }
    if let Some(index) = shared.get(&key).and_then(Weak::upgrade) {
        return Ok(index);
    }
    let index = if let Some(path) = cache_path(project, &source) {
        engine::persist::load_or_build(&path, &source, build)?.0
    } else {
        build()?
    };
    if progress.cancel.is_cancelled() {
        return Err(EngineError::Cancelled);
    }
    let index = Arc::new(index);
    shared.insert(key, Arc::downgrade(&index));
    Ok(index)
}

impl Index {
    pub fn current(&self) -> bool {
        self.monitor.is_current()
    }

    #[cfg(test)]
    pub fn catalog(&self) -> &super::Catalog<'_> {
        self.catalog.borrow_dependent()
    }

    fn signals(&self) -> &SignalIndex {
        self.engine.index()
    }

    /// The signals without the debug information, which needs more memory.
    pub(super) fn shared_signals(&self) -> Arc<SignalIndex> {
        self.engine.index().clone()
    }

    fn id(&self, ordinal: usize) -> SignalId {
        SignalId {
            generation: self.signals().generation(),
            ordinal: ordinal as u64,
        }
    }

    /// Whether a row exists only as an A2L or metadata description.
    pub fn is_description(&self, id: usize) -> bool {
        self.annotations.descriptive(id as u64).is_some()
    }

    /// Whether this is a function variable without a fixed address.
    pub fn is_local(&self, id: usize) -> bool {
        self.signals()
            .metadata(self.id(id))
            .is_ok_and(|meta| meta.local)
    }

    /// Ancestors of a row, from its parent up to the root.
    pub fn ancestors(&self, id: usize) -> Vec<usize> {
        let behind = self.behind_ancestors(id);
        let id = behind.last().copied().unwrap_or(id);
        let mut ancestors: Vec<usize> = self
            .signals()
            .ancestors(self.id(id))
            .map(|ids| ids.into_iter().map(|a| a.ordinal as usize).collect())
            .unwrap_or_default();
        ancestors.reverse();
        behind.into_iter().chain(ancestors).collect()
    }

    /// Rows with these names, also those that are only described. A name
    /// that several units define gives a row for each.
    fn named(&self, names: &BTreeSet<String>) -> BTreeSet<u64> {
        let found = names.iter().flat_map(|name| self.signals().find_path(name));
        let mut found: BTreeSet<u64> = found.map(|id| id.ordinal).collect();
        found.extend(
            (self.signals().signal_count()..)
                .zip(self.annotations.descriptive_entries())
                .filter(|(_, entry)| names.contains(&entry.name))
                .map(|(id, _)| id),
        );
        found
    }

    /// Rows whose qualified path equals `path` (duplicates across units
    /// included; description-only entries excluded).
    pub fn find(&self, path: &str) -> Vec<usize> {
        self.signals()
            .find_path(path)
            .into_iter()
            .map(|id| id.ordinal as usize)
            .collect()
    }

    /// First element of the array at `id` (nested arrays included), or `id`
    /// itself if it is no array.
    fn first_element(&self, id: usize) -> usize {
        let signals = self.signals();
        let mut at = id;
        while let Some(first) = signals
            .children(self.id(at))
            .ok()
            .and_then(|mut children| children.next())
            .filter(|&first| {
                signals
                    .metadata(first)
                    .is_ok_and(|meta| meta.kind == engine::SignalKind::Element)
            })
        {
            at = first.ordinal as usize;
        }
        at
    }

    /// Where the numbers of an array are and what they are. `None` for
    /// anything else.
    pub fn numbers(&self, id: usize) -> Option<Numbers> {
        let first = self.first_element(id);
        if first == id || is_behind(id) {
            return None;
        }
        let catalog = self.catalog.borrow_dependent();
        let resolve = |id| {
            let key = self.signals().metadata(self.id(id)).ok()?.selector?;
            super::metadata::resolve(catalog, &key).ok()
        };
        let (whole, first) = (resolve(id)?, resolve(first)?);
        let kind = Codec::for_reading(catalog, &first).ok()?.kind();
        Some(Numbers {
            address: whole.address_candidate(),
            kind,
            count: usize::try_from(whole.byte_size()).ok()? / kind.bytes(),
        })
    }

    /// Address of a variable or of a part of it.
    pub fn address(&self, id: usize) -> Option<u64> {
        let key = self.signals().metadata(self.id(id)).ok()?.selector?;
        let resolved = super::metadata::resolve(self.catalog.borrow_dependent(), &key).ok()?;
        Some(resolved.address_candidate())
    }

    /// Array lengths whose elements can be chosen for a row: the array itself
    /// and, for a `generic` row (`wheels[*].speed`), every array on its path.
    pub fn selectable_dimensions(&self, id: usize, generic: bool) -> Vec<u64> {
        if is_behind(id) {
            return self.behind_dimensions(id);
        }
        let signals = self.signals();
        let dimensions = |id| signals.array_dimensions(self.id(id)).unwrap_or_default();
        let mut all = dimensions(self.first_element(id));
        if !generic {
            all.drain(..dimensions(id).len());
        }
        all
    }

    /// Every measurable value of a row: the variable itself, the chosen
    /// elements of an array and all members of a struct. `elements` has one
    /// entry per [`Self::selectable_dimensions`]. More than `limit` values are
    /// refused, never cut off.
    pub fn values(
        &self,
        id: usize,
        generic: bool,
        elements: &[String],
        limit: usize,
    ) -> Result<Values, String> {
        /// Bounds the walk through structs without measurable members.
        const MAX_VISITED: usize = 4096;
        if self.is_description(id) {
            return Err("Description only · not in the firmware's debug information".into());
        }
        if !generic {
            if let Some(values) = self.behind_values(id, elements, limit) {
                return values;
            }
        }
        let signals = self.signals();
        let base = self.id(self.first_element(id));
        let dimensions = self.selectable_dimensions(id, generic);
        if dimensions.len() != elements.len() {
            return Err("Choose the array elements".into());
        }
        // Elements already fixed by the row itself, for example `wheels[2]`.
        let mut positions = vec![if generic {
            Vec::new()
        } else {
            signals
                .array_indices(self.id(id))
                .map_err(|e| engine_error(e, "Cancelled"))?
        }];
        for (text, &length) in elements.iter().zip(&dimensions) {
            let chosen = parse_elements(text, length, limit)?;
            if positions.len() * chosen.len() > limit {
                return Err(too_many(limit));
            }
            positions = positions
                .iter()
                .flat_map(|prefix| {
                    chosen.iter().map(move |&index| {
                        let mut position = prefix.clone();
                        position.push(index);
                        position
                    })
                })
                .collect();
        }
        let mut values = Values::default();
        let mut visited = 0;
        for position in positions {
            let start = signals
                .instantiate(base, &position)
                .map_err(|e| engine_error(e, "Cancelled"))?;
            let mut open = vec![signals
                .children(start)
                .map_err(|e| engine_error(e, "Cancelled"))?];
            let mut next = Some(start);
            loop {
                if let Some(node) = next {
                    visited += 1;
                    if visited > MAX_VISITED {
                        return Err(too_many(limit));
                    }
                    let meta = signals
                        .metadata(node)
                        .map_err(|e| engine_error(e, "Cancelled"))?;
                    if meta.expandable {
                        if node != start {
                            open.push(
                                signals
                                    .children(node)
                                    .map_err(|e| engine_error(e, "Cancelled"))?,
                            );
                        }
                    } else if meta.scalar {
                        if values.rows.len() == limit {
                            return Err(too_many(limit));
                        }
                        values.rows.push(node.ordinal as usize);
                        values.paths.push(meta.path);
                    } else {
                        values.skipped += 1;
                    }
                }
                let Some(children) = open.last_mut() else {
                    break;
                };
                next = children.next();
                if next.is_none() {
                    open.pop();
                }
            }
        }
        if values.rows.is_empty() {
            return Err("Nothing measurable here (no fixed address or unsupported type)".into());
        }
        Ok(values)
    }

    /// Materializes one row, computing access facts from the catalog.
    pub fn row(&self, id: usize) -> Option<Row> {
        self.row_mode(id, false)
    }

    /// Row as a list shows it, with the type chosen for a pointer.
    fn listed(&self, id: usize, generic: bool, casts: &Casts) -> Option<Row> {
        let mut row = self.row_mode(id, generic)?;
        if let Some(cast) = casts.get(&id) {
            self.cast(&mut row, cast);
        }
        Some(row)
    }

    /// The row of the search index that `id` belongs to: `id` itself, or the
    /// pointer that leads to it.
    pub fn indexed(&self, id: usize) -> usize {
        self.behind_ancestors(id).last().copied().unwrap_or(id)
    }

    /// Selector of an entry, without the place of the build.
    fn selection(&self, meta: &engine::SignalMetadata) -> Option<Selection> {
        let mut key = meta.selector.clone()?;
        // Variables without a fixed address cannot be selected anyway.
        if !meta.local {
            key = key.portable(self.catalog.borrow_dependent());
        }
        Selection::from_key(key, None)
    }

    fn row_mode(&self, id: usize, generic: bool) -> Option<Row> {
        if is_behind(id) {
            return self.behind_row(id);
        }
        let signals = self.signals();
        if let Some(entry) = self.annotations.descriptive(id as u64) {
            return Some(Row {
                name: entry.name.clone(),
                concrete_path: None,
                leaf: entry.name.clone(),
                ty: "A2L".into(),
                category: None,
                bytes: None,
                address: String::new(),
                selection: None,
                facts: Err("Description only · no verified DWARF selector".into()),
                depth: 0,
                expandable: false,
                pointer: None,
                level: 0,
            });
        }
        let meta = signals.metadata(self.id(id)).ok()?;
        if generic {
            let (path, leaf) = signals.generic_path(self.id(id)).ok()?;
            if path != meta.path {
                return Some(Row {
                    leaf: path[leaf..].to_owned(),
                    name: path,
                    facts: Err(format!("Search for one element, for example {}", meta.path)),
                    concrete_path: Some(meta.path),
                    ty: meta.type_name,
                    category: Some(meta.category),
                    bytes: meta.byte_size,
                    address: String::new(),
                    selection: None,
                    depth: meta.depth,
                    expandable: meta.expandable,
                    pointer: None,
                    level: 0,
                });
            }
        }
        let selection = self.selection(&meta);
        let catalog = self.catalog.borrow_dependent();
        let facts = match selection.as_ref() {
            _ if meta.local => Err(
                "Function variable without a fixed address · choose a global or static variable"
                    .into(),
            ),
            _ if meta.expandable => Err("Expand this entry and choose one of its values".into()),
            Some(s) => scalar_facts(catalog, s),
            None => Err(
                "Declared in an unnamed block or file · cannot be selected unambiguously".into(),
            ),
        };
        // A persisted presentation index is not authoritative for addresses.
        let address = selection
            .as_ref()
            .and_then(|s| super::metadata::resolve(catalog, &s.key()).ok())
            .map_or_else(String::new, |resolved| {
                format!("0x{:X}", resolved.address_candidate())
            });
        let pointer = selection
            .as_ref()
            .filter(|_| !meta.local && !meta.expandable)
            .and_then(|selection| self.pointer(selection));
        Some(Row {
            concrete_path: None,
            leaf: meta.leaf().to_owned(),
            ty: match &facts {
                Ok(facts) => facts.typed(meta.type_name),
                Err(_) => meta.type_name,
            },
            category: Some(meta.category),
            bytes: meta.byte_size,
            address,
            selection,
            facts,
            depth: meta.depth,
            expandable: meta.expandable || matches!(pointer, Some(Ok(()))),
            pointer,
            level: 0,
            name: meta.path,
        })
    }

    pub(super) fn build(
        project: &LoadedProject,
        path: &str,
        progress: &Progress,
    ) -> Result<Self, String> {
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
        let epk = canexus_core::xcp::identity::find_epk_candidate(artifact.bytes());
        let mut owners = Owners::load(project, path)?;
        let (names, a2l_warning) = match owners.a2l(project) {
            Ok(names) => (names, None),
            Err(e) => (
                Vec::new(),
                Some(format!("A2L descriptions incomplete · {e}")),
            ),
        };
        let catalog = artifact
            .prepare_catalog()
            .map_err(|e| format!("DWARF catalog: {e:?}"))?;
        let dwarf = catalog.borrow_dependent();
        if dwarf.nodes().is_empty() {
            return Err(
                "No supported DWARF entries. Select a firmware ELF built with debug information."
                    .into(),
            );
        }
        // Access classes per template follow the legacy row facts; array
        // elements share their template's class.
        let classify = |facts: &TemplateFacts<'_, '_>| {
            let selection = facts
                .key
                .cloned()
                .and_then(|key| Selection::from_key(key, None));
            // The value of a pointer is an address. It can be measured, but is
            // not listed or added among ordinary values.
            let pointer = facts
                .root
                .zip(selection.as_ref())
                .and_then(|(root, s)| super::metadata::resolve_root(dwarf, root, &s.steps).ok())
                .is_some_and(|resolved| resolved.ty().kind == Kind::Pointer);
            match facts_for(dwarf, selection.as_ref(), facts.root) {
                Ok(scalar) if !pointer => TemplateClass {
                    scalar: true,
                    read_only: scalar.read_only,
                },
                _ => TemplateClass::default(),
            }
        };
        let source = engine::source_identity(artifact.bytes());
        let signals = shared_signals(project, source.clone(), progress, || {
            SignalIndex::build(
                dwarf,
                source,
                &BuildOptions {
                    cancel: Some(progress.cancel.clone()),
                    classify: Some(&classify),
                    progress: Some(&progress.scanned),
                    ..BuildOptions::default()
                },
            )
        })
        .map_err(|e| engine_error(e, "Indexing cancelled"))?;
        let mut builder = AnnotationsBuilder::new();
        for ecu in &owners.ecus {
            builder.context(ecu);
        }
        for (ecu, path, extra) in owners.annotations() {
            builder.annotate(
                ecu,
                path,
                Annotation {
                    unit: extra.unit.clone(),
                    description: extra.description.clone(),
                    aliases: extra.aliases.clone(),
                },
            );
        }
        for (ecu, name) in &names {
            builder.descriptive(ecu, name);
        }
        let annotations = builder.build(&signals);
        let templates = signals.statistics().templates;
        let scanned = usize::try_from(signals.signal_count())
            .unwrap_or(usize::MAX)
            .saturating_add(annotations.descriptive_entries().len());
        progress.scanned.store(templates, Ordering::Relaxed);
        let toolchain = Toolchain::of(dwarf);
        let mut index = Self {
            toolchain: toolchain_lines(&toolchain),
            findings: toolchain
                .findings
                .iter()
                .map(|finding| (finding.is_conflict(), finding.to_string()))
                .collect(),
            complete: signals.is_complete(),
            disk_cached: signals.from_cache(),
            templates,
            engine: SearchEngine::new(signals),
            annotations,
            catalog: Arc::clone(&catalog),
            scanned,
            a2l_warning,
            impact: BTreeMap::new(),
            owners,
            build_id,
            epk,
            build_identity_error,
            monitor: artifact.monitor(),
            behind: Mutex::default(),
        };
        let mut impact: BTreeMap<String, Impact> = BTreeMap::new();
        for (i, binding) in index.owners.bindings.iter().enumerate() {
            if progress.cancel.is_cancelled() {
                return Err("Indexing cancelled".into());
            }
            let status = binding.status(&index).err();
            let entry = impact.entry(binding.ecu.clone()).or_default();
            if status.is_some() {
                entry.unresolved.push((i, status.clone()));
            }
            entry.all.push((i, status));
        }
        index.impact = impact;
        artifact
            .verify_contents()
            .map_err(|e| format!("ELF changed during inspection: {e:?}. Reload the project."))?;
        Ok(index)
    }

    /// The compilation unit that defines a variable, as the firmware names it.
    pub fn source_of(&self, s: &Selection) -> Option<String> {
        let dwarf = self.catalog.borrow_dependent();
        let root = super::metadata::Cursor::for_selector(dwarf, &s.key()).ok()?;
        let unit = dwarf.get(dwarf.unit_of(root.variable().id)?.root)?;
        Some(String::from_utf8_lossy(unit.name?).into_owned())
    }

    /// Compiler and layout options of the unit that defines the type of a
    /// variable; `None` if the firmware does not name them.
    pub fn compiler_of(&self, s: &Selection) -> Option<String> {
        let dwarf = self.catalog.borrow_dependent();
        let resolved = super::metadata::resolve(dwarf, &s.key()).ok()?;
        let unit = dwarf.unit_of(resolved.ty().id)?;
        let Fact::Value(compiler) = toolchain::compiler(unit) else {
            return None;
        };
        let mut text = compiler.to_string();
        for option in compiler.layout_options() {
            text.push(' ');
            text.push_str(option);
        }
        Some(shortened(text))
    }

    pub fn validate(&self, s: &Selection) -> Result<ScalarFacts, String> {
        if !self.current() {
            return Err("ELF revision is no longer current".into());
        }
        if s.ecu
            .as_ref()
            .is_some_and(|ecu| !self.owners.ecus.contains(ecu))
        {
            return Err("ECU and artifact mismatch".into());
        }
        // The full DWARF catalog, not the presentation hierarchy, proves the
        // exact root/unit/scope and each member/element step. Unsupported
        // unrelated subtrees must not disable an otherwise proven selector.
        scalar_facts(self.catalog.borrow_dependent(), s)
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
    pub epk: Option<canexus_core::xcp::identity::EpkCandidate>,
    pub total: usize,
    /// Matches among hidden function locals; counted only if nothing else
    /// matches.
    pub hidden_locals: usize,
    pub candidates: Vec<Candidate>,
    /// Not every row behind the opened pointers fits on this page.
    pub cut: bool,
    /// Rows of the candidates.
    pub rows: Rows,
    /// Array elements are listed once, as `[*]`.
    generic: bool,
    checked: Vec<Result<ScalarFacts, String>>,
}

impl Page {
    /// Entries of the search index on this page, without those behind opened
    /// pointers, which `total` does not count either.
    pub fn loaded(&self) -> usize {
        self.candidates.iter().filter(|c| !is_behind(c.id)).count()
    }

    /// Adds a row that is not among the candidates, for its details.
    /// Returns whether it is available.
    pub fn retain(&mut self, id: usize) -> bool {
        if !self.rows.contains(id) {
            let Some(row) = self
                .index
                .listed(id, self.generic, &self.request.view.casts)
            else {
                return false;
            };
            self.rows.insert(id, row);
        }
        true
    }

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
    // Validate first so that query errors keep their matcher wording.
    Query::new(&request.filter, &request.view.options)?;
    let index = match cache {
        Some(index) => {
            if !index.monitor.check() {
                return Err("ELF changed. Reload the project.".into());
            }
            index
        }
        None => Arc::new(Index::build(
            project.ok_or("Missing ELF snapshot")?,
            &request.artifact,
            progress,
        )?),
    };
    if request.view.ecu.is_none() && index.owners.ecus.len() == 1 {
        request.view.ecu = index.owners.ecus.first().cloned();
    }
    let view = &request.view;
    let only = view.only.as_ref().map(|names| index.named(names));
    let score = |input: &ScoreInput<'_>| -> u32 {
        let Some(evidence) = view.suggest.as_ref() else {
            return 0;
        };
        let cost = evidence.quick_score(input.path, input.leaf, || {
            let row = index.row(input.ordinal as usize).unwrap_or_else(|| Row {
                name: input.path.to_owned(),
                concrete_path: None,
                leaf: input.leaf.to_owned(),
                ty: input.type_name.to_owned(),
                category: None,
                bytes: None,
                address: String::new(),
                selection: None,
                facts: Err(String::new()),
                depth: input.depth,
                expandable: false,
                pointer: None,
                level: 0,
            });
            let extra = index.owners.fields(view.ecu.as_deref(), &row.name);
            evidence.score(&row, extra)
        });
        u32::try_from(cost).unwrap_or(u32::MAX)
    };
    let mut search = SearchQuery::new(&request.filter, &view.options);
    search.access = view.access.into();
    // A replacement for a saved reference may itself be a function local.
    search.locals = view.locals || view.suggest.is_some();
    // Numeric subscripts request an exact concrete path. Otherwise search
    // the generic hierarchy; a wildcard result is never a binding.
    let explicit = view.options.mode != engine::SearchMode::Regex
        && request
            .filter
            .as_bytes()
            .windows(2)
            .any(|w| w[0] == b'[' && w[1].is_ascii_digit());
    let concrete: BTreeSet<u64> = if explicit {
        index
            .find(&request.filter)
            .into_iter()
            .map(|id| id as u64)
            .filter(|id| only.as_ref().is_none_or(|only| only.contains(id)))
            .collect()
    } else {
        BTreeSet::new()
    };
    search.generic_arrays = !explicit && only.is_none();
    search.only = if explicit {
        Some(&concrete)
    } else {
        only.as_ref()
    };
    search.annotations = Some(&index.annotations);
    search.context = view
        .ecu
        .as_deref()
        .and_then(|ecu| index.annotations.context(ecu));
    if view.suggest.is_some() {
        search.secondary = Some(&score);
    }
    let options = SearchOptions {
        offset: request.offset,
        limit: request.limit,
        around: request.around.map(|id| id as u64),
        cancel: Some(progress.cancel.clone()),
        ..SearchOptions::default()
    };
    let cancelled = "Search cancelled";
    let (total, candidates) = if view.tree(&request.filter) && search.only.is_none() {
        let expanded: BTreeSet<u64> = view
            .expanded
            .iter()
            .filter(|&&id| !is_behind(id))
            .map(|&id| id as u64)
            .collect();
        let collapsed: BTreeSet<u64> = view.collapsed.iter().map(|&id| id as u64).collect();
        let tree = index
            .engine
            .tree_page(
                &search,
                &TreeRequest {
                    expanded: &expanded,
                    collapsed: &collapsed,
                    offset: request.offset,
                    page_size: request.limit,
                    reveal: options.around,
                },
                &options,
            )
            .map_err(|e| engine_error(e, cancelled))?;
        let ordinals: Vec<u64> = tree.rows.iter().map(|r| r.id.ordinal).collect();
        let hits = index
            .engine
            .hits(&search, &ordinals)
            .map_err(|e| engine_error(e, cancelled))?;
        request.offset = tree.offset;
        let candidates = ordinals
            .iter()
            .zip(hits)
            .map(|(&id, hit)| {
                (
                    id as usize,
                    hit.unwrap_or_else(|| Hit {
                        rank: 0,
                        spans: vec![],
                        evidence: "Parent".into(),
                    }),
                )
            })
            .collect::<Vec<_>>();
        (tree.total, candidates)
    } else {
        let page = index
            .engine
            .search(&search, &options)
            .map_err(|e| engine_error(e, cancelled))?;
        let candidates = page
            .results
            .into_iter()
            .map(|result| {
                let id = result.id.ordinal as usize;
                (
                    id,
                    Hit {
                        rank: result.rank,
                        spans: result.spans,
                        evidence: result.evidence,
                    },
                )
            })
            .collect::<Vec<_>>();
        request.offset = page.offset;
        (page.total, candidates)
    };
    let hidden_locals = if total == 0 && !search.locals {
        let mut hidden = search;
        hidden.locals = true;
        hidden.secondary = None;
        let options = SearchOptions {
            offset: 0,
            limit: 1,
            around: None,
            ..options
        };
        let page = index
            .engine
            .search(&hidden, &options)
            .map_err(|e| engine_error(e, cancelled))?;
        usize::try_from(page.total).unwrap_or(usize::MAX)
    } else {
        0
    };
    let mut cut = false;
    let mut room = MAX_BEHIND;
    let candidates: Vec<_> = candidates
        .into_iter()
        .flat_map(|(id, hit)| {
            let mut below = Vec::new();
            if view.expanded.contains(&id)
                && index
                    .row_mode(id, search.generic_arrays)
                    .is_some_and(|row| row.opens_by_hand())
            {
                cut |= !index.opened(id, view, &mut room, &mut below);
            }
            let behind = below.into_iter().map(|id| {
                let hit = Hit {
                    rank: 0,
                    spans: vec![],
                    evidence: "Behind a pointer".into(),
                };
                (id, hit)
            });
            std::iter::once((id, hit)).chain(behind).collect::<Vec<_>>()
        })
        .collect();
    let generic = search.generic_arrays;
    let mut rows = BTreeMap::new();
    for &(id, _) in &candidates {
        if progress.cancel.is_cancelled() {
            return Err(cancelled.into());
        }
        if let Some(row) = index.listed(id, generic, &view.casts) {
            rows.insert(id, row);
        }
    }
    let candidates = candidates
        .into_iter()
        .filter_map(|(id, hit)| {
            let row = rows.get(&id)?;
            let mut selection = row.selection.clone();
            if let Some(s) = &mut selection {
                s.ecu.clone_from(&request.view.ecu);
            }
            Some(Candidate {
                id,
                name: row.name.clone(),
                selection,
                facts: row.facts.clone(),
                hit,
            })
        })
        .collect();
    let checked = request.selected.iter().map(|s| index.validate(s)).collect();
    Ok(Page {
        request,
        build_id: index.build_id.clone(),
        epk: index.epk.clone(),
        index,
        total: usize::try_from(total).unwrap_or(usize::MAX),
        hidden_locals,
        candidates,
        cut,
        rows: Rows(rows),
        generic,
        checked,
    })
}
