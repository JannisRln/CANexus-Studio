//! Offline, independently versioned project objects (REQ-GIT-011–015).
//! Only explicit saves publish files. Nothing here opens a device or runs user code.
use crate::{
    computed_definition::{ComputedDefinition, MAX_COMPUTED},
    conflicts::Resolver,
    discovery::{Discovery, Kind},
    page_storage::{
        directory, edited_text, invalid, merge_value, parse_edit, patch_table, publish_text,
        writer_lock,
    },
    read_project_text,
    trigger_definition::{TriggerDefinition, MAX_TRIGGERS},
    valid_page_name, ConflictChoices, Keep, LoadError, ProjectDefinition, ProjectFileAction,
    ProjectFileOutcome, ProjectInstance, WorkspaceSaveError, MAX_PROJECT_FILE_BYTES,
};
use crate::{ResourceKind, MAX_RESOURCES_PER_KIND};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use toml::{Table, Value};

const MAX_FILES: usize = 1024;
/// Most Trace presets of a project.
pub const MAX_TRACE_PRESETS: usize = 64;
/// Most macros of a project; each is a file of its own.
pub const MAX_MACROS: usize = 64;
const MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ObjectId(pub Kind, pub String);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fragment {
    pub root: String,
    pub text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Catalog(BTreeMap<ObjectId, Fragment>);

type ResourceLists = BTreeMap<ResourceKind, Vec<String>>;

impl Catalog {
    pub fn files(&self) -> &BTreeMap<ObjectId, Fragment> {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn from_files(files: impl IntoIterator<Item = (ObjectId, Fragment)>) -> Self {
        Self(files.into_iter().collect())
    }

    pub(crate) fn read(
        project: &Path,
        definition: &ProjectDefinition,
    ) -> Result<(Self, ResourceLists), LoadError> {
        let catalog = Self::scan(project, &definition.discovery)?;
        let resources = catalog.validate(project, None, definition)?;
        Ok((catalog, resources))
    }

    pub(crate) fn scan(project: &Path, discovery: &Discovery) -> Result<Self, LoadError> {
        let mut files = BTreeMap::new();
        let mut bytes = 0;
        let mut entries = 0;
        for kind in Kind::ALL.into_iter().filter(|k| *k != Kind::Pages) {
            for root in discovery.roots(kind) {
                let Some(dir) = directory(project, &root, false)? else {
                    continue;
                };
                let io = |e: std::io::Error| invalid(&dir, e);
                for entry in fs::read_dir(&dir).map_err(io)? {
                    entries += 1;
                    if entries > 8192 {
                        return Err(invalid(&dir, "discovery entry limit exceeded"));
                    }
                    let path = entry.map_err(io)?.path();
                    if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .filter(|s| valid_page_name(s))
                        .ok_or_else(|| invalid(&path, "invalid object filename"))?;
                    let text = read_project_text(&path).map_err(|e| invalid(&path, e))?;
                    bytes += text.len();
                    if files.len() >= MAX_FILES || bytes > MAX_BYTES {
                        return Err(invalid(&path, "object budget exceeded"));
                    }
                    if files
                        .insert(
                            ObjectId(kind, stem.into()),
                            Fragment {
                                root: root.clone(),
                                text,
                            },
                        )
                        .is_some()
                    {
                        return Err(invalid(&path, "duplicate object authority"));
                    }
                }
            }
        }
        Ok(Self(files))
    }

    fn validate(
        &self,
        project: &Path,
        shared: Option<&Self>,
        definition: &ProjectDefinition,
    ) -> Result<ResourceLists, LoadError> {
        let mut resources = definition.resources.clone();
        let instance = ProjectInstance::new(project)?;
        let mut owners = BTreeSet::new();
        let mut triggers = 0;
        let mut computed = 0;
        let mut trace_presets = 0;
        let mut diagnostics = 0;
        let mut macros = 0;
        let mut bytes = 0;
        for (id, file) in &self.0 {
            let path = Path::new(&file.root).join(format!("{}.toml", id.1));
            let bad = |msg: &str| invalid(&path, msg);
            bytes += file.text.len();
            if bytes > MAX_BYTES
                || self.0.len() > MAX_FILES
                || file.text.len() as u64 > MAX_PROJECT_FILE_BYTES
            {
                return Err(bad("object budget exceeded"));
            }
            let table = parse(&file.text).map_err(|e| invalid(&path, e))?;
            if !valid_page_name(&id.1)
                || table.get("id").and_then(Value::as_str) != Some(&id.1)
                || table.get("schema_version").and_then(Value::as_integer) != Some(1)
            {
                return Err(bad("expected schema_version 1 and id matching filename"));
            }
            if shared.is_some() && !matches!(id.0, Kind::Calibration | Kind::Measurements) {
                return Err(bad("unsupported personal object kind"));
            }
            if id.0 == Kind::Triggers {
                triggers += 1;
                if triggers > MAX_TRIGGERS {
                    return Err(bad("too many triggers"));
                }
                TriggerDefinition::decode(&id.1, &file.text).map_err(|e| invalid(&path, e))?;
                continue;
            }
            if id.0 == Kind::Computed {
                computed += 1;
                if computed > MAX_COMPUTED {
                    return Err(bad("too many computed signals"));
                }
                ComputedDefinition::decode(&id.1, &file.text).map_err(|e| invalid(&path, e))?;
                continue;
            }
            if id.0 == Kind::TracePresets {
                trace_presets += 1;
                if trace_presets > MAX_TRACE_PRESETS {
                    return Err(bad("too many Trace presets"));
                }
                // The Trace reads the rest. A preset it cannot use does not
                // keep the project from opening.
                let name = table.get("name").and_then(Value::as_str);
                if name.is_none_or(|name| name.trim().is_empty()) {
                    return Err(bad("a Trace preset needs a name"));
                }
                continue;
            }
            if id.0 == Kind::Diagnostics {
                diagnostics += 1;
                if diagnostics > 128 {
                    return Err(bad("too many diagnostic profiles"));
                }
                // Studio validates the protocol fields and reports unsupported profiles.
                if table
                    .get("name")
                    .and_then(Value::as_str)
                    .is_none_or(|name| name.trim().is_empty())
                {
                    return Err(bad("a diagnostic profile needs a name"));
                }
                continue;
            }
            if id.0 == Kind::Macros {
                macros += 1;
                if macros > MAX_MACROS {
                    return Err(bad("too many macros"));
                }
                // The desktop reads the steps. A macro that it cannot use
                // does not keep the project from opening.
                let name = table.get("name").and_then(Value::as_str);
                if name.is_none_or(|name| name.trim().is_empty()) {
                    return Err(bad("a macro needs a name"));
                }
                continue;
            }
            if id.0 == Kind::Ecus {
                for kind in [ResourceKind::Elf, ResourceKind::A2l] {
                    if let Some(v) = table.get(kind.key()) {
                        let expression = v.as_str().ok_or_else(|| bad("invalid resource path"))?;
                        instance
                            .input(expression)
                            .map_err(|_| bad("invalid project-relative resource"))?;
                        // Multiple logical ECUs can share one build artifact. Retain
                        // explicit manifest indices and never serialize this projection.
                        let list = resources.entry(kind).or_default();
                        if !list.iter().any(|e| e == expression) {
                            if list.len() >= MAX_RESOURCES_PER_KIND
                                || expression.len() > crate::MAX_RESOURCE_LEN
                            {
                                return Err(bad("resource limit exceeded"));
                            }
                            list.push(expression.into());
                        }
                    }
                }
                continue;
            }
            let ecu = table
                .get("ecu")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("missing ECU reference"))?;
            let reference = ObjectId(Kind::Ecus, ecu.into());
            if !self.0.contains_key(&reference)
                && !shared.is_some_and(|s| s.0.contains_key(&reference))
            {
                return Err(bad("unknown ECU reference"));
            }
            let key = match id.0 {
                Kind::Symbols => "aliases",
                Kind::Metadata => "metadata",
                Kind::Calibration => "values",
                Kind::Measurements => "signals",
                _ => return Err(bad("invalid object kind")),
            };
            if id.0 == Kind::Measurements && table.get("active").is_some_and(|v| !v.is_bool()) {
                return Err(bad("`active` must be true or false"));
            }
            let items = table
                .get(key)
                .and_then(Value::as_table)
                .ok_or_else(|| bad("missing object entries table"))?;
            for (name, value) in items {
                if name.trim().is_empty()
                    || name.len() > 1024
                    || match id.0 {
                        Kind::Symbols => value.as_str().is_none_or(|s| s.trim().is_empty()),
                        Kind::Metadata => !value.is_table(),
                        Kind::Measurements => !crate::measurement_lists::is_entry(name, value),
                        Kind::Calibration => {
                            !value.is_integer()
                                && !value.is_bool()
                                && value.as_float().is_none_or(|n| !n.is_finite())
                        }
                        _ => true,
                    }
                {
                    return Err(bad("invalid object entry"));
                }
                if matches!(id.0, Kind::Symbols | Kind::Metadata)
                    && !owners.insert((id.0, ecu.to_owned(), name.clone()))
                {
                    return Err(bad("duplicate ECU entry authority"));
                }
            }
        }
        Ok(resources)
    }
}

pub(crate) fn parse(text: &str) -> Result<Table, toml::de::Error> {
    text.trim_start_matches('\u{feff}').parse()
}

type Error = WorkspaceSaveError;
fn edit(e: impl std::fmt::Display) -> Error {
    Error::Edit(e.to_string())
}

/// Apply only the changed fields to the latest disk document.
pub(crate) fn merge(
    base: &str,
    draft: &Table,
    disk: &str,
    resolver: &mut Resolver<'_>,
) -> Result<String, Error> {
    let original = Value::Table(parse(base).map_err(edit)?);
    let current = Value::Table(parse(disk).map_err(edit)?);
    let desired = Value::Table(draft.clone());
    let open = resolver.open();
    let merged = merge_value(
        resolver,
        Some(&original),
        Some(&desired),
        Some(&current),
        "",
    );
    if resolver.open() != open {
        // Not all decided: the result is not used.
        return Ok(disk.into());
    }
    let Some(Value::Table(after)) = merged else {
        return Err(Error::Conflict);
    };
    let Value::Table(before) = current else {
        return Err(Error::Conflict);
    };
    if before == after {
        return Ok(disk.into());
    }
    let mut doc = parse_edit(disk)?;
    let generated = render(&after)?;
    patch_table(doc.as_table_mut(), generated.as_table(), &before, &after);
    let text = edited_text(disk, &doc);
    if parse(&text).map_err(edit)? != after {
        return Err(edit("object edit did not round-trip"));
    }
    Ok(text)
}

fn render(table: &Table) -> Result<toml_edit::DocumentMut, Error> {
    let mut document = parse_edit(&toml::to_string(table).map_err(edit)?)?;
    rows_on_lines(document.as_table_mut());
    if let Some(signals) = document.get_mut("signals").and_then(|s| s.as_table_mut()) {
        variables_on_lines(signals);
    }
    Ok(document)
}

/// Puts a variable with details on one line, like the others of its list.
fn variables_on_lines(signals: &mut toml_edit::Table) {
    for (mut key, item) in signals.iter_mut() {
        if let Some(details) = item.as_table() {
            *item = toml_edit::value(details.clone().into_inline_table());
            key.leaf_decor_mut().clear();
        }
    }
    signals.sort_values();
}

/// Puts each row of a table of numbers on its own line, so that a changed
/// row is one changed line for version control.
fn rows_on_lines(table: &mut toml_edit::Table) {
    for (_, item) in table.iter_mut() {
        if let Some(table) = item.as_table_mut() {
            rows_on_lines(table);
        } else if let Some(array) = item.as_array_mut() {
            split_rows(array, 1);
        }
    }
}

fn split_rows(array: &mut toml_edit::Array, level: usize) {
    if array.is_empty() || !array.iter().all(toml_edit::Value::is_array) {
        return;
    }
    let indent = "    ".repeat(level);
    for row in array.iter_mut() {
        row.decor_mut().set_prefix(format!("\n{indent}"));
        if let Some(row) = row.as_array_mut() {
            split_rows(row, level + 1);
        }
    }
    array.set_trailing_comma(true);
    array.set_trailing(format!("\n{}", "    ".repeat(level - 1)));
}

/// A session owns only staged edits. Successful writes leave the retry set.
#[derive(Clone)]
pub struct ObjectEdit {
    project: PathBuf,
    storage: PathBuf,
    discovery: Discovery,
    baseline: Catalog,
    drafts: BTreeMap<ObjectId, Option<Table>>,
    personal: bool,
    outcomes: Vec<ProjectFileOutcome>,
    /// Decisions for the conflicts of the next save.
    choices: ConflictChoices,
}

impl ObjectEdit {
    pub fn shared(project: &Path) -> Result<Self, Error> {
        let loaded = crate::load(project)?;
        Ok(Self {
            project: project.into(),
            storage: project.into(),
            discovery: loaded.definition.discovery,
            baseline: loaded.objects,
            drafts: BTreeMap::new(),
            personal: false,
            outcomes: vec![],
            choices: ConflictChoices::default(),
        })
    }

    /// Start an edit session from the exact snapshot displayed to the user.
    /// No filesystem access occurs until preview or explicit save.
    pub fn from_open_project(loaded: &crate::LoadedProject) -> Self {
        let project = loaded.instance.project_file().to_owned();
        Self {
            storage: project.clone(),
            project,
            discovery: loaded.definition.discovery.clone(),
            baseline: loaded.objects.clone(),
            drafts: BTreeMap::new(),
            personal: false,
            outcomes: vec![],
            choices: ConflictChoices::default(),
        }
    }

    /// Show the shared draft against the opening snapshot without refreshing
    /// from disk. Save still checks for external changes on its worker.
    pub fn staged_catalog(&self, definition: &ProjectDefinition) -> Result<Catalog, Error> {
        if self.personal || definition.discovery != self.discovery {
            return Err(Error::Conflict);
        }
        self.merge_drafts(&self.baseline, definition, None)
    }

    /// The caller supplies an existing, private per-user configuration directory.
    /// No directory or file is created by opening this session.
    pub fn personal(project: &Path, config: &Path) -> Result<Self, Error> {
        use sha2::{Digest, Sha256};
        let loaded = crate::load(project)?;
        let key = crate::ProjectKey::from_project(&loaded).map_err(edit)?;
        if !config.is_absolute() {
            return Err(edit("expected absolute personal storage path"));
        }
        let config = fs::canonicalize(config)?;
        let checkout = fs::canonicalize(loaded.instance.context().project_dir())?;
        if !config.is_dir()
            || config.starts_with(&checkout)
            || checkout.starts_with(config.join("canexus-personal"))
        {
            return Err(edit("personal storage must be outside the project"));
        }
        let prefix = format!(
            "canexus-personal/{:x}",
            Sha256::digest(key.as_str().as_bytes())
        );
        let discovery = Discovery::personal(&prefix);
        let storage = config.join("canexus.toml");
        let baseline = Catalog::scan(&storage, &discovery)?;
        baseline.validate(project, Some(&loaded.objects), &loaded.definition)?;
        Ok(Self {
            project: project.into(),
            storage,
            discovery,
            baseline,
            drafts: BTreeMap::new(),
            personal: true,
            outcomes: vec![],
            choices: ConflictChoices::default(),
        })
    }
    pub fn baseline(&self) -> &Catalog {
        &self.baseline
    }
    pub fn drafts(&self) -> &BTreeMap<ObjectId, Option<Table>> {
        &self.drafts
    }
    pub fn outcomes(&self) -> &[ProjectFileOutcome] {
        &self.outcomes
    }

    /// Stage a complete table or an explicit deletion. The save preflight
    /// checks references together so callers can stage objects in any order.
    pub fn stage(&mut self, id: ObjectId, table: Option<Table>) -> Result<(), Error> {
        if id.0 == Kind::Pages || !valid_page_name(&id.1) {
            return Err(edit("invalid modular object identity"));
        }
        if self.personal && !matches!(id.0, Kind::Measurements | Kind::Calibration) {
            return Err(edit("personal objects must be profiles or datasets"));
        }
        if table
            .as_ref()
            .map(|t| toml::to_string(t).map_err(edit))
            .transpose()?
            .is_some_and(|s| s.len() as u64 > MAX_PROJECT_FILE_BYTES)
        {
            return Err(edit("object too large"));
        }
        if self.drafts.len() >= MAX_FILES && !self.drafts.contains_key(&id) {
            return Err(edit("too many drafts"));
        }
        self.drafts.insert(id, table);
        Ok(())
    }

    /// Copy only schema-defined offline data. The shared save independently
    /// checks dependencies and never publishes local extension fields.
    pub fn export(&self, id: &ObjectId, target: &mut Self) -> Result<(), Error> {
        if !self.personal
            || target.personal
            || self.project != target.project
            || target.baseline.0.contains_key(id)
            || target.drafts.contains_key(id)
        {
            return Err(Error::Conflict);
        }
        let source = self.baseline.0.get(id).ok_or(Error::Conflict)?;
        let mut table = parse(&source.text).map_err(edit)?;
        let payload = match id.0 {
            Kind::Measurements => "signals",
            Kind::Calibration => "values",
            _ => return Err(Error::Conflict),
        };
        table.retain(|key, _| matches!(key, "schema_version" | "id" | "ecu") || key == payload);
        target.stage(id.clone(), Some(table))
    }

    /// Sets the decisions for conflicts that [`Self::preview`] or a save
    /// listed. They are used up by the next successful save.
    pub fn resolve(&mut self, choices: ConflictChoices) {
        self.choices = choices;
    }

    /// Re-read disk and return a validated view incorporating all pending
    /// drafts. Neither the baseline nor any files change on preview.
    pub fn preview(&self) -> Result<Catalog, Error> {
        self.candidate().map(|(_, next)| next)
    }

    /// Discard just one draft, including a conflicting deletion.
    pub fn discard(&mut self, id: &ObjectId) {
        self.drafts.remove(id);
    }

    fn candidate(&self) -> Result<(Catalog, Catalog), Error> {
        let definition = crate::parse_definition(&read_project_text(&self.project)?)?.0;
        if !self.personal && definition.discovery != self.discovery {
            return Err(Error::Conflict);
        }
        let shared = if self.personal {
            Some(Catalog::read(&self.project, &definition)?.0)
        } else {
            None
        };
        let disk = Catalog::scan(&self.storage, &self.discovery)?;
        let next = self.merge_drafts(&disk, &definition, shared.as_ref())?;
        Ok((disk, next))
    }

    fn merge_drafts(
        &self,
        disk: &Catalog,
        definition: &ProjectDefinition,
        shared: Option<&Catalog>,
    ) -> Result<Catalog, Error> {
        let mut next = disk.clone();
        let mut resolver = Resolver::new(&self.choices);
        for (id, draft) in &self.drafts {
            let old = self.baseline.0.get(id);
            let current = disk.0.get(id);
            let root = current.or(old).map_or_else(
                || self.discovery.roots(id.0)[0].clone(),
                |file| file.root.clone(),
            );
            resolver.path = format!("{root}/{}.toml", id.1);
            match (old, current, draft) {
                (None, None, Some(table)) => {
                    next.0.insert(
                        id.clone(),
                        Fragment {
                            root,
                            text: render(table)?.to_string(),
                        },
                    );
                }
                (Some(base), Some(file), Some(table)) if base.root == file.root => {
                    next.0.insert(
                        id.clone(),
                        Fragment {
                            root,
                            text: merge(&base.text, table, &file.text, &mut resolver)?,
                        },
                    );
                }
                (_, _, None) if old == current || current.is_none() => {
                    next.0.remove(id);
                }
                // Deleted on one side and changed on the other one, or added on
                // both: the file as a whole.
                _ => {
                    let mine = draft.as_ref().map(render).transpose()?;
                    let mine = mine.map(|document| document.to_string());
                    let disk = current.map(|file| file.text.clone());
                    if mine.is_some() && mine == disk {
                        continue;
                    }
                    match (resolver.pick("", mine.clone(), disk), mine) {
                        (Keep::Disk, _) => {}
                        (Keep::Mine, None) => {
                            next.0.remove(id);
                        }
                        (Keep::Mine, Some(text)) => {
                            next.0.insert(id.clone(), Fragment { root, text });
                        }
                    }
                }
            }
        }
        resolver.finish()?;
        next.validate(&self.project, shared, definition)?;
        Ok(next)
    }

    /// Preflight the complete graph, then publish in dependency order.
    /// On error inspect outcomes() for the exact published prefix.
    pub fn save(&mut self) -> Result<(), Error> {
        self.save_with(publish_text)
    }

    fn save_with(
        &mut self,
        mut publish: impl FnMut(&Path, &str, &Path, Option<&str>, Option<&str>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.outcomes.clear();
        let _lock = writer_lock(&self.project)?;
        let (disk, next) = self.candidate()?;
        let mut ids: Vec<_> = self.drafts.keys().cloned().collect();
        ids.sort_by_key(|id| {
            (
                !next.0.contains_key(id),
                id.0 == Kind::Ecus && !next.0.contains_key(id),
            )
        });
        for id in ids {
            let old = disk.0.get(&id);
            let new = next.0.get(&id);
            if old != new {
                let root = &new.or(old).ok_or(Error::Conflict)?.root;
                let relative_path = format!("{root}/{}.toml", id.1);
                let path = ProjectInstance::new(&self.storage)?
                    .context()
                    .project_dir()
                    .join(&relative_path);
                let action = if old.is_none() {
                    ProjectFileAction::Created
                } else if new.is_none() {
                    ProjectFileAction::Removed
                } else {
                    ProjectFileAction::Updated
                };
                let result = publish(
                    &self.storage,
                    root,
                    &path,
                    old.map(|f| f.text.as_str()),
                    new.map(|f| f.text.as_str()),
                );
                self.outcomes.push(ProjectFileOutcome {
                    relative_path,
                    result: result.as_ref().map(|_| action).map_err(ToString::to_string),
                });
                result?;
            }
            self.drafts.remove(&id);
            if let Some(file) = new {
                self.baseline.0.insert(id, file.clone());
            } else {
                self.baseline.0.remove(&id);
            }
        }
        self.baseline = next;
        self.choices = ConflictChoices::default();
        Ok(())
    }
}

/// Personal page files use the same validated page model and three-way save
/// as shared pages, with a worktree-specific root outside the checkout.
pub struct PersonalPages {
    project: PathBuf,
    storage: PathBuf,
    store: crate::page_storage::PageStore,
    outcomes: Vec<ProjectFileOutcome>,
}

impl ObjectEdit {
    pub fn personal_pages(&self) -> Result<PersonalPages, Error> {
        if !self.personal {
            return Err(edit("expected a personal session"));
        }
        let store =
            crate::page_storage::PageStore::scan(&self.storage, self.discovery.roots(Kind::Pages))?;
        store.model()?;
        Ok(PersonalPages {
            project: self.project.clone(),
            storage: self.storage.clone(),
            store,
            outcomes: vec![],
        })
    }
}

impl PersonalPages {
    pub fn workspace(&self) -> Result<Option<crate::WorkspaceDefinition>, LoadError> {
        self.store.model()
    }
    pub fn outcomes(&self) -> &[ProjectFileOutcome] {
        &self.outcomes
    }
    pub fn save(
        &mut self,
        workspace: Option<&crate::WorkspaceDefinition>,
    ) -> Result<crate::WorkspaceSaveOutcome, Error> {
        self.outcomes.clear();
        let _lock = writer_lock(&self.project)?;
        self.store
            .save_locked(&self.storage, workspace, &mut self.outcomes)
    }

    /// Share a saved layout only when no opaque provider payload needs
    /// dependency or authority checks outside the portable page schema.
    pub fn export(&self, id: &str) -> Result<crate::WorkspaceSaveOutcome, Error> {
        let page = self
            .workspace()?
            .and_then(|w| w.into_parts().1.into_iter().find(|p| p.id == id))
            .ok_or(Error::Conflict)?;
        if page.widgets.iter().any(|w| !w.configuration.is_empty()) {
            return Err(edit(
                "provider configuration requires explicit validation before export",
            ));
        }
        let mut shared = crate::WorkspaceEdit::open(&self.project)?;
        let mut pages = shared
            .workspace()
            .map(|w| w.pages().to_vec())
            .unwrap_or_default();
        pages.push(page);
        let model = crate::WorkspaceDefinition::new(id.into(), pages)?;
        shared.save(Some(&model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_named_entry_is_inserted_by_name() {
        let base = concat!(
            "id = \"ecu\"\nbitrate = 1\n\n",
            "[metadata.b] # keep\nmin = 1\n\n# about f\n[metadata.f]\nmin = 1\n\n",
            "[daq.rates]\n\"b\" = 1 # fast\n\"f\" = 2\n\n[aliases]\nb = \"x\"\nf = \"y\"\n",
        );
        let mut draft = parse(base).unwrap();
        let limits: Table = "min = 2".parse().unwrap();
        draft["metadata"]
            .as_table_mut()
            .unwrap()
            .insert("d".into(), Value::Table(limits));
        draft["daq"]["rates"]
            .as_table_mut()
            .unwrap()
            .insert("d".into(), Value::Integer(3));
        draft["aliases"]
            .as_table_mut()
            .unwrap()
            .insert("d".into(), Value::String("z".into()));
        // Fields of the format itself are not sorted.
        draft.insert("a_field".into(), Value::Integer(1));
        assert_eq!(
            merge(
                base,
                &draft,
                base,
                &mut Resolver::new(&ConflictChoices::default())
            )
            .unwrap(),
            concat!(
                "id = \"ecu\"\nbitrate = 1\na_field = 1\n\n",
                "[metadata.b] # keep\nmin = 1\n\n[metadata.d]\nmin = 2\n\n",
                "# about f\n[metadata.f]\nmin = 1\n\n",
                "[daq.rates]\n\"b\" = 1 # fast\nd = 3\n\"f\" = 2\n\n",
                "[aliases]\nb = \"x\"\nd = \"z\"\nf = \"y\"\n",
            )
        );
    }

    #[test]
    fn a_changed_row_of_an_array_is_one_changed_line() {
        let table = |cell: i64| -> Table {
            format!("list = [1, 2]\n[arrays.map]\nvalues = [[1, 2], [3, {cell}]]\n[arrays.deep]\nvalues = [[[1], [2]]]")
                .parse()
                .unwrap()
        };
        let first = render(&table(4)).unwrap().to_string();
        assert!(first.contains("list = [1, 2]\n"), "{first}");
        assert!(first.contains("values = [\n    [1, 2],\n    [3, 4],\n]\n"));
        assert!(first.contains("values = [\n    [\n        [1],\n        [2],\n    ],\n]\n"));
        assert_eq!(parse(&first).unwrap(), table(4));
        let changed = merge(
            &first,
            &table(5),
            &first,
            &mut Resolver::new(&ConflictChoices::default()),
        )
        .unwrap();
        let different = first
            .lines()
            .zip(changed.lines())
            .filter(|(a, b)| a != b)
            .count();
        assert_eq!(different, 1, "{changed}");
        assert_eq!(first.lines().count(), changed.lines().count());
    }

    #[test]
    fn partial_failure_retains_only_unpublished_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("canexus.toml");
        fs::write(&project, "schema_version=1\n[project]\nname='Test'").unwrap();
        let mut session = ObjectEdit::shared(&project).unwrap();
        for name in ["left", "right"] {
            session
                .stage(
                    ObjectId(Kind::Ecus, name.into()),
                    Some(format!("schema_version=1\nid='{name}'").parse().unwrap()),
                )
                .unwrap();
        }
        let result = session.save_with(|project, root, path, old, next| {
            if path.ends_with("right.toml") {
                return Err(edit("injected failure"));
            }
            publish_text(project, root, path, old, next)
        });
        assert!(result.is_err());
        assert_eq!(session.outcomes().len(), 2);
        assert!(session.outcomes()[0].result.is_ok());
        assert!(session.outcomes()[1].result.is_err());
        assert_eq!(session.drafts().len(), 1);
        let first = dir.path().join("canexus/ecus/left.toml");
        let external = "schema_version=1\nid='left' # colleague";
        fs::write(&first, external).unwrap();
        session.save().unwrap();
        assert_eq!(session.outcomes().len(), 1);
        assert_eq!(fs::read_to_string(first).unwrap(), external);
        assert_eq!(crate::load(&project).unwrap().objects.files().len(), 2);
    }
}
