//! Independently discovered project page files (ADR-014).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use toml::{Table, Value};
use toml_edit::{DocumentMut, Item};

use crate::workspace::{clear_tab_selection, parse_page, valid_page_name, write_page_toml};
use crate::{
    input, read_project_text, LoadError, ProjectFileAction, ProjectFileOutcome, ProjectInstance,
    WorkspaceDefinition, WorkspacePage, WorkspaceSaveError, WorkspaceSaveOutcome,
    MAX_PROJECT_FILE_BYTES, MAX_WORKSPACE_PAGES, WORKSPACE_SCHEMA_VERSION,
};

const MAX_DIRECTORY_ENTRIES: usize = 1024;
const MAX_AGGREGATE_BYTES: usize = 4 * 1024 * 1024;
const ORDER_STEP: i64 = 1 << 32;

pub(crate) fn invalid(path: &Path, message: impl std::fmt::Display) -> LoadError {
    LoadError::Schema {
        key_path: path.display().to_string(),
        message: message.to_string(),
    }
}

fn io_error(path: &Path, error: io::Error) -> LoadError {
    LoadError::Io {
        kind: error.kind(),
        message: format!("{}: {error}", path.display()),
    }
}

/// Generates an independent random UUID v4 for new widget instances.
/// Fails explicitly if the OS random source is unavailable.
pub fn new_workspace_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        u16::from_be_bytes([bytes[4], bytes[5]]),
        u16::from_be_bytes([bytes[6], bytes[7]]),
        u16::from_be_bytes([bytes[8], bytes[9]]),
        u64::from_be_bytes([
            0, 0, bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
        ]),
    ))
}

pub(crate) fn directory(
    path: &Path,
    root: &str,
    create: bool,
) -> Result<Option<PathBuf>, LoadError> {
    let instance = ProjectInstance::new(path)?;
    let mut directory = instance.context().project_dir().to_path_buf();
    for component in root.split('/') {
        directory.push(component);
        match fs::symlink_metadata(&directory) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound && !create => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&directory) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(io_error(&directory, error)),
                }
            }
            Err(error) => return Err(io_error(&directory, error)),
        }
        let metadata =
            fs::symlink_metadata(&directory).map_err(|error| io_error(&directory, error))?;
        if input::is_link(&metadata) || !metadata.is_dir() {
            return Err(invalid(&directory, "expected a real, non-linked directory"));
        }
    }
    Ok(Some(directory))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PageFile {
    root: String,
    page: WorkspacePage,
    order: Option<i64>,
    text: String,
}

fn table(path: &Path, text: &str) -> Result<Table, LoadError> {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .parse()
        .map_err(|error: toml::de::Error| invalid(path, error))
}

fn decode(path: &Path, text: String) -> Result<PageFile, LoadError> {
    let (page, order) = decode_table(path, table(path, &text)?)?;
    Ok(PageFile {
        root: String::new(),
        page,
        order,
        text,
    })
}

fn decode_table(path: &Path, mut root: Table) -> Result<(WorkspacePage, Option<i64>), LoadError> {
    if root.remove("schema_version").and_then(|v| v.as_integer())
        != Some(i64::from(WORKSPACE_SCHEMA_VERSION))
    {
        return Err(invalid(path, "unsupported page schema version"));
    }
    let order = root
        .remove("order")
        .map(|value| {
            value
                .as_integer()
                .ok_or_else(|| invalid(path, "order must be an integer"))
        })
        .transpose()?;
    let value = root
        .remove("page")
        .ok_or_else(|| invalid(path, "missing page table"))?;
    if !root.is_empty() {
        return Err(invalid(path, "unknown page document keys"));
    }
    let mut page = parse_page(&value).map_err(|error| invalid(path, error))?;
    if !valid_page_name(&page.id)
        || path.file_stem().and_then(|s| s.to_str()) != Some(page.id.as_str())
    {
        return Err(invalid(
            path,
            "filename must match the user-defined portable page name",
        ));
    }
    // Validate before normalizing transient active-tab selection.
    WorkspaceDefinition::new(page.id.clone(), vec![page.clone()])
        .map_err(|error| invalid(path, error))?;
    clear_tab_selection(&mut page);
    Ok((page, order))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PendingSave {
    submitted: Option<WorkspaceDefinition>,
    files: BTreeMap<String, PageFile>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct PageStore {
    roots: Vec<String>,
    files: BTreeMap<String, PageFile>,
    pending: Option<PendingSave>,
}

fn ordered(files: &BTreeMap<String, PageFile>) -> Vec<&PageFile> {
    let mut pages: Vec<_> = files.values().collect();
    pages.sort_by(|a, b| {
        (a.order.is_none(), a.order, &a.page.id).cmp(&(b.order.is_none(), b.order, &b.page.id))
    });
    pages
}

impl PageStore {
    #[cfg(test)]
    fn read(project: &Path) -> Result<Self, LoadError> {
        Self::from_manifest(project, &read_project_text(project)?)
    }
    pub(crate) fn from_manifest(project: &Path, text: &str) -> Result<Self, LoadError> {
        let roots = crate::parse_definition(text)?
            .0
            .discovery
            .roots(crate::discovery::Kind::Pages);
        Self::scan(project, roots)
    }

    pub(crate) fn scan(project: &Path, roots: Vec<String>) -> Result<Self, LoadError> {
        let mut files = BTreeMap::new();
        let mut total = 0usize;
        for root in &roots {
            let Some(dir) = directory(project, root, false)? else {
                continue;
            };
            for (index, entry) in fs::read_dir(&dir)
                .map_err(|error| io_error(&dir, error))?
                .enumerate()
            {
                if index >= MAX_DIRECTORY_ENTRIES {
                    return Err(invalid(&dir, "page directory entry limit exceeded"));
                }
                let path = entry.map_err(|error| io_error(&dir, error))?.path();
                if path.extension().and_then(|s| s.to_str()) != Some("toml") {
                    continue;
                }
                if files.len() >= MAX_WORKSPACE_PAGES {
                    return Err(invalid(&dir, "too many project pages"));
                }
                let text = read_project_text(&path).map_err(|error| invalid(&path, error))?;
                total += text.len();
                if total > MAX_AGGREGATE_BYTES {
                    return Err(invalid(&dir, "aggregate page byte limit exceeded"));
                }
                let mut file = decode(&path, text)?;
                file.root.clone_from(root);
                if files.insert(file.page.id.clone(), file).is_some() {
                    return Err(invalid(&path, "duplicate page identity"));
                }
            }
        }
        Ok(Self {
            roots,
            files,
            pending: None,
        })
    }

    pub(crate) fn model(&self) -> Result<Option<WorkspaceDefinition>, LoadError> {
        let pages = ordered(&self.files);
        let Some(first) = pages.first() else {
            return Ok(None);
        };
        WorkspaceDefinition::new(
            first.page.id.clone(),
            pages.iter().map(|file| file.page.clone()).collect(),
        )
        .map(Some)
    }

    /// Scoped save with a three-way comparison against the opened file bytes.
    /// A partial publication advances only the successfully written baseline
    /// entries, so the caller can keep its draft and retry without rollback.
    #[cfg(test)]
    pub(crate) fn save(
        &mut self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        self.save_with(project, desired, &mut Vec::new(), publish)
    }

    #[cfg(test)]
    fn save_with(
        &mut self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
        files: &mut Vec<ProjectFileOutcome>,
        publish_file: impl FnMut(
            &Path,
            &Path,
            Option<&PageFile>,
            Option<&PageFile>,
        ) -> Result<(), WorkspaceSaveError>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        let _lock = writer_lock(project)?;
        self.save_with_locked(project, desired, files, publish_file)
    }

    /// Validates the complete proposed page graph without publishing files.
    /// The caller must hold the cooperating project writer lock.
    pub(crate) fn preflight_locked(
        &self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
    ) -> Result<(), WorkspaceSaveError> {
        let current = Self::scan(project, self.roots.clone())?;
        self.candidate(project, &current, desired)?;
        Ok(())
    }

    /// Publishes page edits while the caller holds the project writer lock.
    pub(crate) fn save_locked(
        &mut self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
        files: &mut Vec<ProjectFileOutcome>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        self.save_with_locked(project, desired, files, publish)
    }

    fn candidate(
        &self,
        project: &Path,
        current: &Self,
        desired: Option<&WorkspaceDefinition>,
    ) -> Result<Self, WorkspaceSaveError> {
        let mut candidate = if let Some(pending) = &self.pending {
            let same = match (&pending.submitted, desired) {
                (Some(a), Some(b)) => a.same_portable_layout(b),
                (None, None) => true,
                _ => false,
            };
            if !same {
                return Err(WorkspaceSaveError::Edit(
                    "a partial save is pending; retry its original draft or reload before editing"
                        .into(),
                ));
            }
            Self {
                roots: self.roots.clone(),
                files: pending.files.clone(),
                pending: None,
            }
        } else {
            self.prepare(desired)?
        };
        if current.files != self.files {
            // A partial rename or widget move can temporarily leave duplicate
            // widget identities on disk. Its exact published prefix is retained
            // in self.files. Permit a three-way retry against that baseline,
            // but still require a fully valid merged target.
            if self.pending.is_none() || self.model().is_ok() {
                current.validate()?;
            }
            candidate = merge_stores(self, &candidate, current)?;
            candidate.validate()?;
        }
        current.validate_publication(&candidate)?;
        current.validate_directory_publication(project, &candidate)?;
        Ok(candidate)
    }

    fn save_with_locked(
        &mut self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
        files: &mut Vec<ProjectFileOutcome>,
        mut publish_file: impl FnMut(
            &Path,
            &Path,
            Option<&PageFile>,
            Option<&PageFile>,
        ) -> Result<(), WorkspaceSaveError>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        let current = Self::scan(project, self.roots.clone())?;
        let candidate = self.candidate(project, &current, desired)?;
        // Do not advance the baseline on conflict; the caller retains its draft.
        if candidate.files == current.files {
            *self = current;
            return Ok(WorkspaceSaveOutcome::Unchanged);
        }

        // All parsing, graph checks and serialization complete before any write.
        // Retain the merged target even when publishing only a prefix succeeds.
        // Retrying the same original draft cannot delete an externally added page.
        *self = current;
        self.pending = Some(PendingSave {
            submitted: desired.cloned(),
            files: candidate.files.clone(),
        });
        let mut published = Vec::new();
        for id in self.publication_order(&candidate) {
            let previous = self.files.get(&id);
            let next = candidate.files.get(&id).cloned();
            if previous == next.as_ref() {
                continue;
            }
            let root = &next
                .as_ref()
                .or(previous)
                .ok_or(WorkspaceSaveError::Conflict)?
                .root;
            let path = ProjectInstance::new(project)?
                .context()
                .project_dir()
                .join(root)
                .join(format!("{id}.toml"));
            let action = if next.is_none() {
                ProjectFileAction::Removed
            } else if previous.is_none() {
                ProjectFileAction::Created
            } else {
                ProjectFileAction::Updated
            };
            let result = publish_file(project, &path, previous, next.as_ref());
            files.push(ProjectFileOutcome {
                relative_path: format!("{root}/{id}.toml"),
                result: result
                    .as_ref()
                    .map(|()| action)
                    .map_err(ToString::to_string),
            });
            if let Err(error) = result {
                if published.is_empty() {
                    return Err(error);
                }
                return Err(WorkspaceSaveError::Edit(format!(
                    "partial page save; published: {}; failed {id}: {error}; draft can be retried",
                    published.join(", ")
                )));
            }
            if let Some(file) = next {
                self.files.insert(id.clone(), file);
            } else {
                self.files.remove(&id);
            }
            published.push(id);
        }
        if Self::scan(project, self.roots.clone())?.files != self.files {
            return Err(WorkspaceSaveError::Edit(
                "pages changed during publication; saved entries retained, retry the draft".into(),
            ));
        }
        self.pending = None;
        Ok(WorkspaceSaveOutcome::Updated)
    }

    fn publication_order(&self, candidate: &Self) -> Vec<String> {
        let mut ids: Vec<_> = self
            .files
            .keys()
            .chain(candidate.files.keys())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        // Publish new names before deleting old files. On interruption the
        // old page remains recoverable rather than being lost.
        ids.sort_by_key(|id| !candidate.files.contains_key(id));
        ids
    }

    /// Check every published prefix, not merely the final graph. Otherwise a
    /// failed delete after a rename at the page/byte limit would leave a
    /// directory that even the retry scanner refuses to read.
    fn validate_publication(&self, candidate: &Self) -> Result<(), WorkspaceSaveError> {
        let mut count = self.files.len();
        let mut bytes: usize = self.files.values().map(|file| file.text.len()).sum();
        for id in self.publication_order(candidate) {
            if let Some(old) = self.files.get(&id) {
                count -= 1;
                bytes -= old.text.len();
            }
            if let Some(new) = candidate.files.get(&id) {
                count += 1;
                bytes += new.text.len();
            }
            if count > MAX_WORKSPACE_PAGES || bytes > MAX_AGGREGATE_BYTES {
                return Err(WorkspaceSaveError::Edit(
                    "intermediate page publication exceeds the page or byte budget; save fewer pages in a separate operation first"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// Reserve room for each temporary file as well as each new page. The
    /// discovery entry budget includes unrelated files and abandoned temps.
    fn validate_directory_publication(
        &self,
        project: &Path,
        candidate: &Self,
    ) -> Result<(), WorkspaceSaveError> {
        let order = self.publication_order(candidate);
        for root in &self.roots {
            let mut changes = order
                .iter()
                .filter_map(|id| {
                    let old = self.files.get(id);
                    let new = candidate.files.get(id);
                    if old != new && new.or(old).is_some_and(|file| file.root == *root) {
                        Some((old, new))
                    } else {
                        None
                    }
                })
                .peekable();
            if changes.peek().is_none() {
                continue;
            }
            let mut count = 0;
            if let Some(dir) = directory(project, root, false)? {
                for entry in fs::read_dir(&dir).map_err(|error| io_error(&dir, error))? {
                    entry.map_err(|error| io_error(&dir, error))?;
                    count += 1;
                    if count > MAX_DIRECTORY_ENTRIES {
                        return Err(invalid(&dir, "page directory entry limit exceeded").into());
                    }
                }
            }
            for (old, new) in changes {
                // No-clobber publication may temporarily retain both the
                // new directory entry and its source temporary file.
                let needed = if old.is_none() { 2 } else { 1 };
                if new.is_some() && count > MAX_DIRECTORY_ENTRIES - needed {
                    return Err(WorkspaceSaveError::Edit(format!(
                        "page directory {root} has no room for a publication temporary file"
                    )));
                }
                match (old, new) {
                    (None, Some(_)) => count += 1,
                    (Some(_), None) => {
                        count = count.checked_sub(1).ok_or(WorkspaceSaveError::Conflict)?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn prepare(&self, desired: Option<&WorkspaceDefinition>) -> Result<Self, WorkspaceSaveError> {
        let pages = desired.map_or(&[][..], WorkspaceDefinition::pages);
        let desired_ids: BTreeSet<_> = pages.iter().map(|page| page.id.as_str()).collect();
        let mut sources = BTreeMap::new();
        let mut order_files = self.files.clone();
        if let Some(model) = desired {
            for page in pages {
                // The destination may already have been saved by an earlier
                // edit; in that case its current bytes are authoritative.
                if self.files.contains_key(&page.id) {
                    continue;
                }
                let Some(history) = model.page_renames.get(&page.id) else {
                    continue;
                };
                let source = history.iter().find(|source| {
                    self.files.contains_key(*source) && !desired_ids.contains(source.as_str())
                });
                let Some(source) = source else {
                    continue;
                };
                if sources.values().any(|old| old == source) {
                    return Err(WorkspaceSaveError::Edit(
                        "page rename would reuse an existing file; save separately".into(),
                    ));
                }
                let mut file = order_files.remove(source).ok_or_else(|| {
                    WorkspaceSaveError::Edit("page rename source unavailable".into())
                })?;
                file.page.id.clone_from(&page.id);
                order_files.insert(page.id.clone(), file);
                sources.insert(page.id.clone(), source.clone());
            }
        }
        let orders = order_keys(&order_files, pages)?;
        let mut candidate = Self::default();
        for (page, order) in pages.iter().zip(orders) {
            if !valid_page_name(&page.id) {
                return Err(WorkspaceSaveError::Edit(format!(
                    "page {} requires a valid user-defined portable page name",
                    page.id
                )));
            }
            let mut page = page.clone();
            clear_tab_selection(&mut page);
            let name = PathBuf::from(format!("{}.toml", page.id));
            let source = sources.get(&page.id).unwrap_or(&page.id).clone();
            let saved = self.files.get(&source);
            crate::page_order::arrange(&mut page, saved.map(|old| &old.page));
            let text = match saved {
                Some(old) if old.page == page && old.order == order => old.text.clone(),
                Some(old) => edit_page(&name, old, &page, order)?,
                None => write_page_toml(&page, order),
            };
            if text.len() as u64 > MAX_PROJECT_FILE_BYTES {
                return Err(invalid(&name, "page byte limit exceeded").into());
            }
            let mut file = decode(&name, text)?;
            file.root = self
                .files
                .get(&source)
                .map_or_else(|| self.roots[0].clone(), |f| f.root.clone());
            if file.page != page || file.order != order {
                return Err(invalid(&name, "page round-trip failed").into());
            }
            candidate.files.insert(page.id.clone(), file);
        }
        candidate.validate()?;
        if ordered(&candidate.files)
            .iter()
            .map(|file| file.page.id.as_str())
            .ne(pages.iter().map(|page| page.id.as_str()))
        {
            return Err(WorkspaceSaveError::Edit(
                "page order cannot be represented".into(),
            ));
        }
        Ok(candidate)
    }

    fn validate(&self) -> Result<(), WorkspaceSaveError> {
        if self
            .files
            .values()
            .map(|file| file.text.len())
            .sum::<usize>()
            > MAX_AGGREGATE_BYTES
            || self
                .files
                .values()
                .any(|file| file.text.len() as u64 > MAX_PROJECT_FILE_BYTES)
        {
            return Err(WorkspaceSaveError::Edit("page byte budget exceeded".into()));
        }
        self.model()?;
        Ok(())
    }
}

/// Releases the OS lock explicitly before closing its handle. On Unix, a
/// concurrent fork can temporarily retain the open file description even
/// when the original descriptor is closed (including with close-on-exec).
pub(crate) struct WriterLock(File);

impl Drop for WriterLock {
    fn drop(&mut self) {
        // Closing the handle is still the fallback if unlocking fails.
        let _ = self.0.unlock();
    }
}

/// A cooperating writer lock is outside the checkout. Canonicalizing the
/// project parent gives independent worktrees independent locks. The file is
/// intentionally retained: deleting a locked inode would break exclusion.
pub(crate) fn writer_lock(project: &Path) -> Result<WriterLock, WorkspaceSaveError> {
    let root = fs::canonicalize(
        project
            .parent()
            .ok_or_else(|| WorkspaceSaveError::Edit("missing project parent".into()))?,
    )?;
    let temporary = fs::canonicalize(std::env::temp_dir())?;
    if temporary.starts_with(&root) {
        return Err(WorkspaceSaveError::Edit(
            "temporary lock directory must be outside the project".into(),
        ));
    }
    let dir = temporary.join("canexus-project-page-locks");
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = fs::symlink_metadata(&dir)?;
    if input::is_link(&metadata) || !metadata.is_dir() {
        return Err(WorkspaceSaveError::Edit(
            "unsafe page lock directory".into(),
        ));
    }
    // Stable FNV-1a key, not used as a security identifier. A hash collision
    // can only serialize unrelated projects; it cannot redirect page writes.
    let mut hash = 0xcbf29ce484222325u64;
    let key = root.to_string_lossy();
    let key = if cfg!(windows) {
        key.to_lowercase()
    } else {
        key.into_owned()
    };
    for byte in key.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    let path = dir.join(format!("{hash:016x}.lock"));
    match fs::symlink_metadata(&path) {
        Ok(metadata) if input::is_link(&metadata) || !metadata.is_file() => {
            return Err(WorkspaceSaveError::Edit("unsafe page lock file".into()));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().map_err(|error| {
        WorkspaceSaveError::Edit(format!("another project writer is active: {error:?}"))
    })?;
    Ok(WriterLock(file))
}

fn merge_stores(
    baseline: &PageStore,
    draft: &PageStore,
    disk: &PageStore,
) -> Result<PageStore, WorkspaceSaveError> {
    let order_changed = |store: &PageStore| {
        baseline.files.iter().any(|(id, original)| {
            store
                .files
                .get(id)
                .is_some_and(|file| file.order != original.order)
        })
    };
    if order_changed(draft) && order_changed(disk) {
        return Err(WorkspaceSaveError::Edit(
            "conflicting page reorder; resolve the order explicitly".into(),
        ));
    }
    let ids: BTreeSet<_> = baseline
        .files
        .keys()
        .chain(draft.files.keys())
        .chain(disk.files.keys())
        .cloned()
        .collect();
    let mut merged = PageStore::default();
    for id in ids {
        let path = PathBuf::from(format!("{id}.toml"));
        let original = baseline.files.get(&id);
        let desired = draft.files.get(&id);
        let external = disk.files.get(&id);
        let file = if original.is_none() && desired.is_some() && external.is_some() {
            return Err(WorkspaceSaveError::Edit(format!(
                "page {id}: file name was independently created"
            )));
        } else if desired == original {
            external.cloned()
        } else if external == original {
            desired.cloned()
        } else if desired == external {
            external.cloned()
        } else if let (Some(original), Some(desired), Some(external)) =
            (original, desired, external)
        {
            Some(merge_page(&path, original, desired, external)?)
        } else {
            return Err(WorkspaceSaveError::Edit(format!(
                "page {id}: conflicting addition, deletion or edit"
            )));
        };
        if let Some(file) = file {
            merged.files.insert(id, file);
        }
    }
    Ok(merged)
}

fn merge_page(
    path: &Path,
    original: &PageFile,
    desired: &PageFile,
    external: &PageFile,
) -> Result<PageFile, WorkspaceSaveError> {
    let value =
        |file: &PageFile| table(path, &write_page_toml(&file.page, file.order)).map(Value::Table);
    let original = value(original)?;
    let desired = value(desired)?;
    let current = value(external)?;
    let merged =
        merge_value(Some(&original), Some(&desired), Some(&current), "page").map_err(|field| {
            WorkspaceSaveError::Edit(format!("{}: conflicting field {field}", path.display()))
        })?;
    let Some(Value::Table(merged)) = merged else {
        return Err(invalid(path, "invalid merged page").into());
    };
    let (page, order) = decode_table(path, merged)?;
    if page == external.page && order == external.order {
        return Ok(external.clone());
    }
    let text = edit_page(path, external, &page, order)?;
    let mut file = decode(path, text)?;
    file.root.clone_from(&external.root);
    Ok(file)
}

/// Merge only proven independent keys. Array entries are matched by stable
/// identity and unchanged ordering; arbitrary concurrent sequence edits
/// are deliberately refused rather than guessed.
pub(crate) fn merge_value(
    original: Option<&Value>,
    desired: Option<&Value>,
    external: Option<&Value>,
    field: &str,
) -> Result<Option<Value>, String> {
    if desired == original || desired == external {
        return Ok(external.cloned());
    }
    if external == original {
        return Ok(desired.cloned());
    }
    if field.ends_with(".configuration") {
        if let (Some(Value::String(a)), Some(Value::String(b)), Some(Value::String(c))) =
            (original, desired, external)
        {
            return crate::widget_payload::merge(a, b, c)
                .unwrap_or_else(|| crate::interactive_generator::merge_payload(a, b, c))
                .map(|text| Some(Value::String(text)))
                .map_err(|detail| format!("{field}: {detail}"));
        }
    }
    if let (Some(Value::Table(a)), Some(Value::Table(b)), Some(Value::Table(c))) =
        (original, desired, external)
    {
        let keys: BTreeSet<_> = a.keys().chain(b.keys()).chain(c.keys()).collect();
        let mut table = Table::new();
        for key in keys {
            let path = format!("{field}.{key}");
            if let Some(value) = merge_value(a.get(key), b.get(key), c.get(key), &path)? {
                table.insert(key.clone(), value);
            }
        }
        return Ok(Some(Value::Table(table)));
    }
    if let (Some(Value::Array(a)), Some(Value::Array(b)), Some(Value::Array(c))) =
        (original, desired, external)
    {
        if a.len() == b.len()
            && a.len() == c.len()
            && a.iter().zip(b).zip(c).all(|((a, b), c)| {
                let id = identity(a);
                id.is_some() && id == identity(b) && id == identity(c)
            })
        {
            let mut array = Vec::with_capacity(a.len());
            for ((a, b), c) in a.iter().zip(b).zip(c) {
                let path = format!("{field}.{}", identity(a).unwrap_or("?"));
                let value =
                    merge_value(Some(a), Some(b), Some(c), &path)?.ok_or_else(|| path.clone())?;
                array.push(value);
            }
            return Ok(Some(Value::Array(array)));
        }
    }
    Err(field.to_owned())
}

/// Retain a longest in-order subsequence of existing pages. Only newly
/// inserted/moved pages get new sparse keys, never a global renumbering.
fn order_keys(
    previous: &BTreeMap<String, PageFile>,
    pages: &[WorkspacePage],
) -> Result<Vec<Option<i64>>, WorkspaceSaveError> {
    let old = ordered(previous);
    let indices: Vec<_> = pages
        .iter()
        .map(|page| old.iter().position(|file| file.page.id == page.id))
        .collect();
    // Unordered external pages are valid. When inserting or reordering
    // across them, give only those previously unordered pages explicit keys.
    let stable =
        indices.iter().all(Option::is_some) && indices.windows(2).all(|pair| pair[0] < pair[1]);
    let indices: Vec<_> = indices
        .into_iter()
        .map(|index| index.filter(|&index| stable || old[index].order.is_some()))
        .collect();
    let mut lengths = vec![0usize; pages.len()];
    let mut parent = vec![None; pages.len()];
    for (i, index) in indices.iter().enumerate() {
        let Some(index) = index else {
            continue;
        };
        lengths[i] = 1;
        for j in 0..i {
            if indices[j].is_some_and(|earlier| earlier < *index) && lengths[j] + 1 > lengths[i] {
                lengths[i] = lengths[j] + 1;
                parent[i] = Some(j);
            }
        }
    }
    let mut keep = vec![false; pages.len()];
    let mut cursor = lengths
        .iter()
        .enumerate()
        .max_by_key(|(_, length)| **length)
        .and_then(|(i, length)| (*length > 0).then_some(i));
    while let Some(i) = cursor {
        keep[i] = true;
        cursor = parent[i];
    }
    let mut result = vec![None; pages.len()];
    let mut start = 0;
    while start < pages.len() {
        if keep[start] {
            result[start] = previous[&pages[start].id].order;
            start += 1;
            continue;
        }
        let end = (start..pages.len())
            .find(|&i| keep[i])
            .unwrap_or(pages.len());
        let left = if start == 0 { None } else { result[start - 1] };
        let right = (end < pages.len())
            .then(|| previous[&pages[end].id].order)
            .flatten();
        if start > 0 && left.is_none() {
            return Err(WorkspaceSaveError::Edit(
                "cannot insert after an unordered page without an explicit order".into(),
            ));
        }
        let count = (end - start) as i128;
        let low = left.map_or_else(
            || {
                right.map_or(0, |key| {
                    i128::from(key) - i128::from(ORDER_STEP) * (count + 1)
                })
            },
            i128::from,
        );
        let high = right.map_or(low + i128::from(ORDER_STEP) * (count + 1), i128::from);
        let step = (high - low) / (count + 1);
        if step <= 0 {
            return Err(WorkspaceSaveError::Edit(
                "page order key gap exhausted".into(),
            ));
        }
        for (offset, order) in result[start..end].iter_mut().enumerate() {
            *order = Some(
                i64::try_from(low + step * (offset as i128 + 1)).map_err(|_| {
                    WorkspaceSaveError::Edit("page order key range exhausted".into())
                })?,
            );
        }
        start = end;
    }
    Ok(result)
}

/// Text of an edited document with the byte order mark and the uniform
/// Windows line endings of the text it was read from.
pub(crate) fn edited_text(original: &str, document: &DocumentMut) -> String {
    let mut edited = document.to_string();
    if original.starts_with('\u{feff}') {
        edited.insert(0, '\u{feff}');
    }
    if original.contains("\r\n") && !original.replace("\r\n", "").contains('\n') {
        edited = edited.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    edited
}

pub(crate) fn parse_edit(text: &str) -> Result<DocumentMut, WorkspaceSaveError> {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .parse()
        .map_err(|error: toml_edit::TomlError| WorkspaceSaveError::Edit(error.to_string()))
}

fn edit_page(
    path: &Path,
    old: &PageFile,
    page: &WorkspacePage,
    order: Option<i64>,
) -> Result<String, WorkspaceSaveError> {
    let generated = write_page_toml(page, order);
    let mut document = parse_edit(&old.text)?;
    let replacement = parse_edit(&generated)?;
    let before = table(path, &write_page_toml(&old.page, old.order))?;
    let after = table(path, &generated)?;
    patch_table(
        document.as_table_mut(),
        replacement.as_table(),
        &before,
        &after,
    );
    let edited = edited_text(&old.text, &document);
    let round_trip = decode(path, edited.clone())?;
    if &round_trip.page != page || round_trip.order != order {
        return Err(invalid(path, "format-preserving edit did not round-trip").into());
    }
    Ok(edited)
}

/// Tables with one entry per name chosen by the user, without own order.
const SORTED_TABLES: [&str; 4] = ["contracts", "metadata", "rates", "values"];

/// Adds an entry before the first greater name. Existing entries keep their
/// order, comments and form. Two people who add different entries then
/// usually change different places of the file.
pub(crate) fn insert_sorted(target: &mut toml_edit::Table, name: &str, mut item: Item) {
    let later: Vec<String> = target
        .iter()
        .map(|(key, _)| key.to_owned())
        .skip_while(|key| key.as_str() < name)
        .collect();
    let position = later
        .first()
        .and_then(|key| target.get(key))
        .and_then(Item::as_table)
        .and_then(toml_edit::Table::position);
    if let (Some(table), Some(position)) = (item.as_table_mut(), position) {
        // Tables of the same position are written in the order of the keys.
        table.set_position(Some(position));
    }
    let later: Vec<_> = later
        .iter()
        .filter_map(|key| target.remove_entry(key))
        .collect();
    target.insert(name, item);
    for (key, item) in later {
        target.insert_formatted(&key, item);
    }
}

pub(crate) fn patch_table(
    target: &mut toml_edit::Table,
    replacement: &toml_edit::Table,
    before: &Table,
    after: &Table,
) {
    for key in before.keys().filter(|key| !after.contains_key(*key)) {
        target.remove(key);
    }
    for (key, value) in after {
        if before.get(key) == Some(value) {
            continue;
        }
        let Some(item) = replacement.get(key) else {
            continue;
        };
        if let Some(existing) = target.get_mut(key) {
            if let (Some(a), Some(b), Some(old), Some(new)) = (
                before.get(key).and_then(Value::as_table),
                value.as_table(),
                existing.as_table_mut(),
                item.as_table(),
            ) {
                patch_table(old, new, a, b);
                if SORTED_TABLES.contains(&key.as_str()) {
                    for name in b.keys().filter(|name| !a.contains_key(*name)) {
                        if let Some(entry) = old.remove(name) {
                            insert_sorted(old, name, entry);
                        }
                    }
                }
                continue;
            }
            if let (Some(a), Some(b), Some(old), Some(new)) = (
                before.get(key).and_then(Value::as_array),
                value.as_array(),
                existing.as_array_of_tables_mut(),
                item.as_array_of_tables(),
            ) {
                // In-place edits of existing widget/node fields preserve their
                // table headers, comments and other keys.
                if a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|(a, b)| identity(a).is_some() && identity(a) == identity(b))
                {
                    for (((old, new), a), b) in old.iter_mut().zip(new.iter()).zip(a).zip(b) {
                        if let (Some(a), Some(b)) = (a.as_table(), b.as_table()) {
                            patch_table(old, new, a, b);
                        }
                    }
                    continue;
                }
                // Structural edits retain the complete decorated table for
                // each unchanged identity. Reuse positions from the generated
                // sequence so serialized ordering follows the requested model.
                if a.iter().all(|value| identity(value).is_some())
                    && b.iter().all(|value| identity(value).is_some())
                {
                    let mut tables = toml_edit::ArrayOfTables::new();
                    for (index, new_table) in new.iter().enumerate() {
                        let desired = &b[index];
                        let mut entry = new_table.clone();
                        if let Some(index) =
                            a.iter().position(|old| identity(old) == identity(desired))
                        {
                            if let Some(old_table) = old.get(index) {
                                entry = old_table.clone();
                                if let (Some(a), Some(b)) =
                                    (a[index].as_table(), desired.as_table())
                                {
                                    patch_table(&mut entry, new_table, a, b);
                                }
                                if let Some(position) = new_table.position() {
                                    entry.set_position(Some(position));
                                }
                            }
                        }
                        tables.push(entry);
                    }
                    *old = tables;
                    continue;
                }
            }
            let mut updated: Item = item.clone();
            if let (Some(old), Some(new)) = (existing.as_value(), updated.as_value_mut()) {
                *new.decor_mut() = old.decor().clone();
            }
            *existing = updated;
        } else {
            target.insert(key, item.clone());
        }
    }
}

fn identity(value: &Value) -> Option<&str> {
    let table = value.as_table()?;
    table.get("id").or_else(|| table.get("root"))?.as_str()
}

fn publish(
    project: &Path,
    path: &Path,
    old: Option<&PageFile>,
    next: Option<&PageFile>,
) -> Result<(), WorkspaceSaveError> {
    let root = &next.or(old).ok_or(WorkspaceSaveError::Conflict)?.root;
    publish_text(
        project,
        root,
        path,
        old.map(|f| f.text.as_str()),
        next.map(|f| f.text.as_str()),
    )
}

pub(crate) fn publish_text(
    project: &Path,
    root: &str,
    path: &Path,
    old: Option<&str>,
    next: Option<&str>,
) -> Result<(), WorkspaceSaveError> {
    let parent = directory(project, root, old.is_none())?.ok_or(WorkspaceSaveError::Conflict)?;
    if path.parent() != Some(parent.as_path()) {
        return Err(WorkspaceSaveError::Conflict);
    }
    let check = || -> Result<(), WorkspaceSaveError> {
        match old {
            Some(file) if read_project_text(path)? == file => Ok(()),
            None => match fs::symlink_metadata(path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error.into()),
                Ok(_) => Err(WorkspaceSaveError::Conflict),
            },
            Some(_) => Err(WorkspaceSaveError::Conflict),
        }
    };
    check()?;
    if let Some(file) = next {
        let mut temp = tempfile::NamedTempFile::new_in(&parent)?;
        temp.write_all(file.as_bytes())?;
        if old.is_some() {
            temp.as_file()
                .set_permissions(fs::metadata(path)?.permissions())?;
        }
        temp.as_file().sync_all()?;
        check()?;
        if old.is_some() {
            temp.persist(path).map_err(|error| error.error)?;
        } else {
            temp.persist_noclobber(path).map_err(|error| error.error)?;
        }
    } else {
        check()?;
        fs::remove_file(path)?;
    }
    #[cfg(unix)]
    if let Ok(directory) = fs::File::open(&parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(id: &str, name: &str) -> WorkspacePage {
        WorkspacePage {
            id: id.into(),
            name: name.into(),
            floating: false,
            root: None,
            widgets: vec![],
            nodes: vec![],
            floating_groups: vec![],
            minimized: Vec::new(),
            anchors: Vec::new(),
        }
    }

    #[test]
    fn partial_save_retry_preserves_external_page_and_exact_baseline() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("canexus.toml");
        fs::write(&project, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        let a = "analysis";
        let b = "measurement";
        let c = "diagnostics";
        let d = "external";
        let original = WorkspaceDefinition::new(a.into(), vec![page(a, "A")]).unwrap();
        let mut store = PageStore::read(&project).unwrap();
        store.save(&project, Some(&original)).unwrap();
        let mut external = PageStore::read(&project).unwrap();
        let other = WorkspaceDefinition::new(a.into(), vec![page(a, "A"), page(d, "D")]).unwrap();
        external.save(&project, Some(&other)).unwrap();

        let draft = WorkspaceDefinition::new(
            a.into(),
            vec![page(a, "Renamed"), page(b, "B"), page(c, "C")],
        )
        .unwrap();
        let mut count = 0;
        let mut files = Vec::new();
        let error = store
            .save_with(
                &project,
                Some(&draft),
                &mut files,
                |project, path, old, new| {
                    count += 1;
                    if count == 2 {
                        return Err(io::Error::other("injected write failure").into());
                    }
                    publish(project, path, old, new)
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("partial page save"));
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].relative_path, "canexus/pages/analysis.toml");
        assert_eq!(files[0].result, Ok(ProjectFileAction::Updated));
        assert_eq!(files[1].relative_path, "canexus/pages/diagnostics.toml");
        assert!(files[1].result.is_err());
        assert_eq!(store.files, PageStore::read(&project).unwrap().files);
        assert!(store.pending.is_some());
        assert!(store.save(&project, Some(&original)).is_err());

        store.save(&project, Some(&draft)).unwrap();
        let reopened = PageStore::read(&project).unwrap();
        assert_eq!(reopened.files.len(), 4);
        assert_eq!(reopened.files[d].page.name, "D");
        assert_eq!(reopened.files[a].page.name, "Renamed");
        assert!(store.pending.is_none());
    }

    #[test]
    fn rename_at_page_limit_is_refused_before_any_publication() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("canexus.toml");
        fs::write(&project, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        let pages = (0..MAX_WORKSPACE_PAGES)
            .map(|index| page(&format!("page-{index:02}"), "Page"))
            .collect();
        let mut draft = WorkspaceDefinition::new("page-00".into(), pages).unwrap();
        let mut store = PageStore::read(&project).unwrap();
        store.save(&project, Some(&draft)).unwrap();
        let baseline = store.clone();
        draft
            .apply(crate::WorkspaceCommand::RenamePageFile {
                page: "page-00".into(),
                new_id: "renamed".into(),
            })
            .unwrap();
        let mut files = Vec::new();
        let error = store
            .save_with(&project, Some(&draft), &mut files, |_, _, _, _| {
                panic!("publication must not begin")
            })
            .unwrap_err();
        assert!(error.to_string().contains("intermediate page publication"));
        assert!(files.is_empty());
        assert_eq!(store, baseline);
        assert_eq!(PageStore::read(&project).unwrap(), baseline);
    }

    #[test]
    fn directory_budget_reserves_space_for_publication_temps() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("canexus.toml");
        fs::write(&project, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        let pages = dir.path().join("canexus/pages");
        fs::create_dir_all(&pages).unwrap();
        for index in 0..MAX_DIRECTORY_ENTRIES - 2 {
            fs::write(pages.join(format!("unrelated-{index}.txt")), "").unwrap();
        }

        let mut store = PageStore::read(&project).unwrap();
        let draft = WorkspaceDefinition::new(
            "analysis".into(),
            vec![page("analysis", "Analysis"), page("other", "Other")],
        )
        .unwrap();
        let mut files = Vec::new();
        let error = store
            .save_with(&project, Some(&draft), &mut files, |_, _, _, _| {
                panic!("publication must not begin")
            })
            .unwrap_err();
        assert!(error.to_string().contains("publication temporary file"));
        assert!(files.is_empty());
        assert_eq!(
            fs::read_dir(&pages).unwrap().count(),
            MAX_DIRECTORY_ENTRIES - 2
        );
        assert!(store.model().unwrap().is_none());

        let single =
            WorkspaceDefinition::new("analysis".into(), vec![page("analysis", "Analysis")])
                .unwrap();
        store.save(&project, Some(&single)).unwrap();
        fs::write(pages.join("additional.txt"), "").unwrap();
        assert_eq!(fs::read_dir(&pages).unwrap().count(), MAX_DIRECTORY_ENTRIES);
        assert!(PageStore::read(&project)
            .unwrap()
            .model()
            .unwrap()
            .is_some());
        // Deleting requires no temporary file and remains possible.
        store.save(&project, None).unwrap();
        assert_eq!(
            fs::read_dir(&pages).unwrap().count(),
            MAX_DIRECTORY_ENTRIES - 1
        );
    }

    #[test]
    fn intermediate_byte_budget_is_checked_before_publication() {
        let mut current = PageStore::default();
        for index in 0..4 {
            let id = format!("page-{index}");
            current.files.insert(
                id.clone(),
                PageFile {
                    root: "canexus/pages".into(),
                    page: page(&id, "Page"),
                    order: None,
                    text: " ".repeat(MAX_PROJECT_FILE_BYTES as usize),
                },
            );
        }
        let mut candidate = current.clone();
        let mut renamed = candidate.files.remove("page-0").unwrap();
        renamed.page.id = "renamed".into();
        candidate.files.insert("renamed".into(), renamed);
        let error = current.validate_publication(&candidate).unwrap_err();
        assert!(error.to_string().contains("intermediate page publication"));
        assert!(current.validate_publication(&current).is_ok());
    }

    #[test]
    fn partial_rename_retry_merges_independent_external_edit() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("canexus.toml");
        fs::write(&project, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        let mut source = page("analysis", "Analysis");
        source.root = Some("root".into());
        source.widgets.push(crate::WidgetInstance {
            id: "trace-widget".into(),
            kind: "builtin.trace".into(),
            title: "Trace".into(),
            configuration_version: 1,
            configuration: String::new(),
        });
        source.nodes.push(crate::DockNode::Tabs {
            id: "root".into(),
            widgets: vec!["trace-widget".into()],
            active: 0,
        });
        let mut draft =
            WorkspaceDefinition::new("analysis".into(), vec![source, page("other", "Other")])
                .unwrap();
        let mut store = PageStore::read(&project).unwrap();
        store.save(&project, Some(&draft)).unwrap();
        draft
            .apply(crate::WorkspaceCommand::RenamePageFile {
                page: "analysis".into(),
                new_id: "renamed".into(),
            })
            .unwrap();
        let mut files = Vec::new();
        let error = store
            .save_with(
                &project,
                Some(&draft),
                &mut files,
                |project, path, old, new| {
                    if new.is_none() {
                        return Err(io::Error::other("injected delete failure").into());
                    }
                    publish(project, path, old, new)
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("partial page save"));
        assert!(store.model().is_err());
        let other = dir.path().join("canexus/pages/other.toml");
        let text = fs::read_to_string(&other).unwrap();
        fs::write(&other, format!("# independent edit\n{text}")).unwrap();

        store.save(&project, Some(&draft)).unwrap();
        let reopened = PageStore::read(&project).unwrap();
        assert!(reopened
            .model()
            .unwrap()
            .unwrap()
            .same_portable_layout(&draft));
        assert!(!reopened.files.contains_key("analysis"));
        assert!(reopened.files["other"]
            .text
            .starts_with("# independent edit\n"));
        assert!(store.pending.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn writer_lock_releases_with_an_inherited_descriptor_still_open() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("canexus.toml");
        let first = writer_lock(&project).unwrap();
        // A cloned descriptor shares the open file description, just like
        // a descriptor inherited by a child between fork and exec.
        let inherited = first.0.try_clone().unwrap();
        assert!(writer_lock(&project).is_err());
        drop(first);
        let second = writer_lock(&project).unwrap();
        drop(inherited);
        assert!(writer_lock(&project).is_err());
        drop(second);
        assert!(writer_lock(&project).is_ok());
    }

    #[test]
    fn cooperating_writer_lock_refuses_second_writer() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("canexus.toml");
        let first = writer_lock(&project).unwrap();
        assert!(writer_lock(&project).is_err());
        drop(first);
        assert!(writer_lock(&project).is_ok());
    }
}
