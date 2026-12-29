//! Project pages as folders with one file per widget (ADR-014, ADR-015).
//!
//! `<root>/<page>/page.toml` holds the title and order of a page, every other
//! TOML file in the folder one widget with its place. Named objects of a
//! widget are files in a folder that has the name of the widget file, see
//! [`crate::widget_objects`]. Any set of valid files is a workspace: contradictions between files have a fixed result and are
//! reported instead of refusing the project.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use toml::{Table, Value};
use toml_edit::{DocumentMut, Item};

use crate::conflicts::Resolver;
use crate::places::{self, first, Place, Places, Side};
use crate::widget_objects::Objects;
use crate::workspace::{
    parse_page, parse_widget, same_layout, valid_page_name, write_page_toml, write_widget_toml,
    PageHead, MAX_TOTAL_CONFIG_BYTES,
};
use crate::{
    input, read_project_text, widget_objects, widget_payload, ConflictChoices, Diagnostic,
    DiagnosticCode, Keep, LoadError, ProjectFileAction, ProjectFileOutcome, ProjectInstance,
    Severity, WidgetInstance, WorkspaceDefinition, WorkspacePage, WorkspaceSaveError,
    WorkspaceSaveOutcome, MAX_PROJECT_FILE_BYTES, MAX_WORKSPACE_PAGES, MAX_WORKSPACE_WIDGETS,
};

const MAX_DIRECTORY_ENTRIES: usize = 1024;
/// Limit for a save. Merged branches may hold more, so that reading allows
/// a multiple of it.
const MAX_AGGREGATE_BYTES: usize = 4 * 1024 * 1024;
const MAX_READ_BYTES: usize = 4 * MAX_AGGREGATE_BYTES;
/// Name of the file of the page itself, without extension.
const PAGE: &str = "page";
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

fn table(path: &Path, text: &str) -> Result<Table, LoadError> {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .parse()
        .map_err(|error: toml::de::Error| invalid(path, error))
}

/// A file by the folder of its page and its name without extension. The name
/// of an object is `<widget file>/<collection>/<object>`.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Key {
    page: String,
    file: String,
}

impl Key {
    fn head(page: &str) -> Self {
        Self {
            page: page.to_owned(),
            file: PAGE.to_owned(),
        }
    }

    fn object(page: &str, widget: &str, name: &str) -> Self {
        Self {
            page: page.to_owned(),
            file: format!("{widget}/{name}"),
        }
    }

    /// The widget file and the name of an object.
    fn owner(&self) -> Option<(&str, &str)> {
        self.file.split_once('/')
    }

    fn path(&self) -> PathBuf {
        PathBuf::from(format!("{self}.toml"))
    }

    /// Folders of the file below the root of the pages, innermost first.
    fn folders(&self) -> impl Iterator<Item = String> {
        let path = self.to_string();
        let ends: Vec<usize> = path.match_indices('/').map(|(index, _)| index).collect();
        ends.into_iter()
            .rev()
            .map(move |end| path[..end].to_owned())
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.page, self.file)
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Content {
    Page(PageHead),
    /// Without the objects, which have files of their own.
    Widget(WidgetInstance, Place),
    Object(Table),
}

impl Content {
    fn text(&self) -> String {
        match self {
            Self::Page(head) => write_page_toml(head),
            Self::Widget(widget, place) => write_widget_toml(widget, place),
            Self::Object(object) => widget_objects::text(object),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct PageFile {
    root: String,
    content: Content,
    text: String,
}

impl PageFile {
    fn head(&self) -> Option<&PageHead> {
        match &self.content {
            Content::Page(head) => Some(head),
            Content::Widget(..) | Content::Object(_) => None,
        }
    }

    fn widget(&self) -> Option<(&WidgetInstance, &Place)> {
        match &self.content {
            Content::Widget(widget, place) => Some((widget, place)),
            Content::Page(_) | Content::Object(_) => None,
        }
    }

    fn object(&self) -> Option<&Table> {
        match &self.content {
            Content::Object(object) => Some(object),
            Content::Page(_) | Content::Widget(..) => None,
        }
    }
}

fn empty_page(id: &str, name: &str) -> WorkspacePage {
    WorkspacePage {
        id: id.to_owned(),
        name: name.to_owned(),
        floating: false,
        root: None,
        widgets: Vec::new(),
        nodes: Vec::new(),
        floating_groups: Vec::new(),
        minimized: Vec::new(),
        anchors: Vec::new(),
    }
}

fn decode(key: &Key, path: &Path, text: &str) -> Result<Content, LoadError> {
    decode_table(key, path, &table(path, text)?)
}

fn decode_table(key: &Key, path: &Path, table: &Table) -> Result<Content, LoadError> {
    if key.owner().is_some() {
        return widget_objects::parse(table)
            .map(Content::Object)
            .map_err(|error| invalid(path, error));
    }
    let mut page = empty_page(&key.page, &key.page);
    let content = if key.file == PAGE {
        let head = parse_page(table).map_err(|error| invalid(path, error))?;
        page.name.clone_from(&head.name);
        Content::Page(head)
    } else {
        let (widget, place) = parse_widget(table).map_err(|error| invalid(path, error))?;
        page.widgets.push(widget.clone());
        places::decode(
            &mut page,
            &[(widget.id.clone(), first())].into_iter().collect(),
        );
        Content::Widget(widget, place)
    };
    WorkspaceDefinition::new(page.id.clone(), vec![page]).map_err(|error| invalid(path, error))?;
    Ok(content)
}

#[derive(Clone, Debug, PartialEq)]
struct PendingSave {
    submitted: Option<WorkspaceDefinition>,
    files: BTreeMap<Key, PageFile>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PageStore {
    roots: Vec<String>,
    files: BTreeMap<Key, PageFile>,
    /// Files that are no part of a page.
    ignored: Vec<Diagnostic>,
    pending: Option<PendingSave>,
    /// Decisions for the conflicts of the next save.
    choices: ConflictChoices,
}

/// The files of one page: its name, `page.toml` and the widgets.
type Folder<'a> = (&'a str, Option<&'a PageHead>, Vec<(&'a Key, &'a PageFile)>);

/// The workspace that a set of files results in.
#[derive(Default)]
struct View {
    model: Option<WorkspaceDefinition>,
    /// Files whose content is not shown.
    hidden: BTreeSet<Key>,
    /// Pages without a file of their own.
    headless: BTreeSet<String>,
    /// Whether something is hidden because of a limit.
    full: bool,
    problems: Vec<Diagnostic>,
}

fn problem(path: impl Into<String>, message: String) -> Diagnostic {
    let code = DiagnosticCode::PageConflict;
    Diagnostic::new(Severity::Warning, code, path, message)
}

fn unused(path: impl Into<String>, message: String) -> Diagnostic {
    let code = DiagnosticCode::UnusedPageFile;
    Diagnostic::new(Severity::Warning, code, path, message)
}

fn sort_key(id: &str, order: Option<i64>) -> (bool, Option<i64>, &str) {
    (order.is_none(), order, id)
}

/// The names in a folder, sorted, so that every computer gets the same result.
fn names(dir: &Path) -> Result<Vec<String>, LoadError> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(|error| io_error(dir, error))? {
        let path = entry.map_err(|error| io_error(dir, error))?.path();
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            names.push(name.to_owned());
        }
        if names.len() > MAX_DIRECTORY_ENTRIES {
            return Err(invalid(dir, "page directory entry limit exceeded"));
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// The real folders in a page folder that may hold the objects of a widget,
/// with the names of their TOML files: `<widget file>/<collection>/<object>`.
/// The second list has the files whose name is not possible on every system.
fn object_names(folder: &Path) -> Result<(Vec<String>, Vec<String>), LoadError> {
    let folders = |dir: &Path| -> Result<Vec<String>, LoadError> {
        let mut found = Vec::new();
        for name in names(dir)? {
            let path = dir.join(&name);
            let metadata = fs::symlink_metadata(&path).map_err(|error| io_error(&path, error))?;
            if metadata.is_dir() && !input::is_link(&metadata) && !name.starts_with('.') {
                found.push(name);
            }
        }
        Ok(found)
    };
    let (mut objects, mut unusable) = (Vec::new(), Vec::new());
    for widget in folders(folder)? {
        for collection in folders(&folder.join(&widget))? {
            let dir = folder.join(&widget).join(&collection);
            for name in names(&dir)? {
                let Some(name) = name.strip_suffix(".toml") else {
                    continue;
                };
                let path = format!("{widget}/{collection}/{name}");
                if widget_objects::valid_name(&collection) && widget_objects::valid_name(name) {
                    objects.push(path);
                } else {
                    unusable.push(path);
                }
                if objects.len() + unusable.len() > MAX_DIRECTORY_ENTRIES {
                    return Err(invalid(folder, "page directory entry limit exceeded"));
                }
            }
        }
    }
    Ok((objects, unusable))
}

/// A readable, lasting file name for a widget.
fn file_name(widget: &WidgetInstance, taken: &BTreeSet<String>) -> String {
    let words = |text: &str, length| {
        let plain: String = text
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .take(length)
            .collect();
        plain.trim_matches('-').to_owned()
    };
    let kind = widget.kind.strip_prefix("builtin.").unwrap_or(&widget.kind);
    let short = format!("{}-{}", words(kind, 40), words(&widget.id, 8));
    if !taken.contains(&short) {
        return short;
    }
    let long = format!("{}-{}", words(kind, 40), words(&widget.id, 96));
    (1..)
        .map(|count| match count {
            1 => long.clone(),
            count => format!("{long}-{count}"),
        })
        .find(|name| !taken.contains(name))
        .unwrap_or(long)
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
        let mut store = Self {
            roots,
            ..Self::default()
        };
        let mut total = 0usize;
        for root in &store.roots {
            let Some(dir) = directory(project, root, false)? else {
                continue;
            };
            let mut pages = BTreeSet::new();
            for page in names(&dir)? {
                let shown = format!("{root}/{page}");
                let folder = dir.join(&page);
                let metadata =
                    fs::symlink_metadata(&folder).map_err(|error| io_error(&folder, error))?;
                if input::is_link(&metadata) {
                    return Err(invalid(&folder, "expected a real, non-linked directory"));
                }
                if !metadata.is_dir() {
                    if page.ends_with(".toml") {
                        store.ignored.push(unused(
                            shown,
                            "This file is not used: a page is a folder with a page.toml and one \
                             file per widget"
                                .into(),
                        ));
                    }
                    continue;
                }
                let mut files: Vec<String> = names(&folder)?
                    .iter()
                    .filter_map(|name| name.strip_suffix(".toml"))
                    .map(str::to_owned)
                    .collect();
                let (objects, unusable) = object_names(&folder)?;
                if files.is_empty() {
                    if !objects.is_empty() {
                        store.ignored.push(unused(
                            shown,
                            "This folder is not used: its page was deleted, only files of its \
                             widgets are left"
                                .into(),
                        ));
                    }
                    continue;
                }
                files.extend(objects);
                let reason = if !valid_page_name(&page) {
                    Some("the folder name is no valid page name")
                } else if store.files.keys().any(|key| key.page == page) && !pages.contains(&page) {
                    Some("another page folder has the same name")
                } else {
                    None
                };
                if let Some(reason) = reason {
                    store
                        .ignored
                        .push(unused(shown, format!("This page is not shown: {reason}")));
                    continue;
                }
                pages.insert(page.clone());
                for name in unusable {
                    store.ignored.push(unused(
                        format!("{root}/{page}/{name}.toml"),
                        "This file is not used: its name is not possible on every system".into(),
                    ));
                }
                for file in files {
                    let key = Key {
                        page: page.clone(),
                        file,
                    };
                    let path = dir.join(key.path());
                    let text = read_project_text(&path).map_err(|error| invalid(&path, error))?;
                    total += text.len();
                    if total > MAX_READ_BYTES {
                        return Err(invalid(&dir, "aggregate page byte limit exceeded"));
                    }
                    let file = PageFile {
                        root: root.clone(),
                        content: decode(&key, &path, &text)?,
                        text,
                    };
                    store.files.insert(key, file);
                }
            }
        }
        Ok(store)
    }

    /// Every used file by its path relative to the project folder.
    pub(crate) fn texts(&self) -> impl Iterator<Item = (String, &str)> {
        self.files
            .iter()
            .map(|(key, file)| (format!("{}/{key}.toml", file.root), file.text.as_str()))
    }

    /// The pages by their order, with the widget files of each.
    fn pages(&self) -> Vec<Folder<'_>> {
        let mut pages: BTreeMap<&str, (Option<&PageHead>, Vec<_>)> = BTreeMap::new();
        for (key, file) in &self.files {
            let page = pages.entry(&key.page).or_default();
            match file.head() {
                Some(head) => page.0 = Some(head),
                None => page.1.push((key, file)),
            }
        }
        let mut pages: Vec<_> = pages
            .into_iter()
            .map(|(id, (head, files))| (id, head, files))
            .collect();
        pages.sort_by_key(|(id, head, _)| sort_key(id, head.and_then(|head| head.order)));
        pages
    }

    fn view(&self) -> Result<View, LoadError> {
        let mut view = View::default();
        let mut pages: Vec<WorkspacePage> = Vec::new();
        let mut owner: BTreeMap<String, &str> = BTreeMap::new();
        let mut bytes = 0;
        for (id, head, files) in self.pages() {
            let root = files.first().map(|(_, file)| file.root.as_str());
            let root = root.or_else(|| self.files.get(&Key::head(id)).map(|f| f.root.as_str()));
            let folder = format!("{}/{id}", root.unwrap_or_default());
            let all = files.iter().map(|(key, _)| (*key).clone());
            if pages.len() == MAX_WORKSPACE_PAGES {
                view.full = true;
                view.hidden.extend(all.chain([Key::head(id)]));
                view.problems.push(unused(
                    folder,
                    format!(
                        "This page is not shown: a project has at most {MAX_WORKSPACE_PAGES} pages"
                    ),
                ));
                continue;
            }
            let mut page = empty_page(id, head.map_or(id, |head| &head.name));
            page.floating = head.is_some_and(|head| head.floating);
            if head.is_none() {
                view.headless.insert(id.to_owned());
                view.problems.push(problem(
                    &folder,
                    "The file page.toml is missing: the page has the name of its folder".into(),
                ));
            }
            let mut places = Places::new();
            let mut objects: BTreeMap<&str, Vec<_>> = BTreeMap::new();
            for (key, file) in &files {
                if let (Some((widget, name)), Some(object)) = (key.owner(), file.object()) {
                    let entry = objects.entry(widget).or_default();
                    entry.push((*key, name, object));
                }
            }
            for (key, file) in files {
                let Some((widget, place)) = file.widget() else {
                    continue;
                };
                let path = format!("{folder}/{}.toml", key.file);
                let own = objects.remove(key.file.as_str()).unwrap_or_default();
                let entries = own.iter().map(|(_, name, object)| (*name, *object));
                let joined = widget_objects::join(&widget.configuration, entries);
                let mut widget = widget.clone();
                if let Some(configuration) = joined {
                    widget.configuration = configuration;
                } else {
                    view.hidden
                        .extend(own.iter().map(|(key, ..)| (*key).clone()));
                    view.problems.push(unused(
                        format!("{folder}/{}", key.file),
                        format!(
                            "The files in this folder are not used: widget \"{}\" has no objects",
                            widget.title
                        ),
                    ));
                }
                let reason = if let Some(other) = owner.get(&widget.id) {
                    format!("the same widget is on page {other}")
                } else if owner.len() == MAX_WORKSPACE_WIDGETS
                    || bytes + widget.configuration.len() > MAX_TOTAL_CONFIG_BYTES
                {
                    view.full = true;
                    "the project has too many widgets".into()
                } else {
                    owner.insert(widget.id.clone(), id);
                    bytes += widget.configuration.len();
                    places.insert(widget.id.clone(), place.clone());
                    page.widgets.push(widget);
                    continue;
                };
                view.hidden.insert(key.clone());
                view.hidden
                    .extend(own.iter().map(|(key, ..)| (*key).clone()));
                view.problems.push(unused(
                    path,
                    format!("Widget \"{}\" is not shown: {reason}", widget.title),
                ));
            }
            for (widget, own) in objects {
                view.hidden
                    .extend(own.into_iter().map(|(key, ..)| key.clone()));
                view.problems.push(unused(
                    format!("{folder}/{widget}"),
                    format!("The files in this folder are not used: there is no {widget}.toml"),
                ));
            }
            let moved = arrange(&mut page, &places);
            if !moved.is_empty() {
                view.problems.push(problem(
                    folder,
                    format!(
                        "The place of these widgets did not fit to the others and was replaced: {}",
                        moved.join(", ")
                    ),
                ));
            }
            pages.push(page);
        }
        if let Some(first) = pages.first() {
            view.model = Some(WorkspaceDefinition::new(first.id.clone(), pages)?);
        }
        Ok(view)
    }

    pub(crate) fn model(&self) -> Result<Option<WorkspaceDefinition>, LoadError> {
        Ok(self.view()?.model)
    }

    /// The workspace and what could not be shown as saved.
    pub(crate) fn open(&self) -> Result<(Option<WorkspaceDefinition>, Vec<Diagnostic>), LoadError> {
        let mut view = self.view()?;
        view.problems.extend(self.ignored.iter().cloned());
        Ok((view.model, view.problems))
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
        self.save_with(project, desired, &mut Vec::new(), publish_text)
    }

    #[cfg(test)]
    fn save_with(
        &mut self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
        files: &mut Vec<ProjectFileOutcome>,
        publish: impl FnMut(
            &Path,
            &str,
            &Path,
            Option<&str>,
            Option<&str>,
        ) -> Result<(), WorkspaceSaveError>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        let _lock = writer_lock(project)?;
        self.save_with_locked(project, desired, files, publish)
    }

    /// Validates the complete proposed page graph without publishing files.
    /// The caller must hold the cooperating project writer lock.
    pub(crate) fn choices(&self) -> &ConflictChoices {
        &self.choices
    }

    pub(crate) fn resolve(&mut self, choices: ConflictChoices) {
        self.choices = choices;
    }

    pub(crate) fn preflight_locked(
        &self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
    ) -> Result<(), WorkspaceSaveError> {
        let current = Self::scan(project, self.roots.clone())?;
        self.candidate(&current, desired)?;
        Ok(())
    }

    /// Publishes page edits while the caller holds the project writer lock.
    pub(crate) fn save_locked(
        &mut self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
        files: &mut Vec<ProjectFileOutcome>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        self.save_with_locked(project, desired, files, publish_text)
    }

    fn candidate(
        &self,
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
                ..Self::default()
            }
        } else {
            self.prepare(desired)?
        };
        if current.files != self.files {
            candidate = merge_stores(self, &candidate, current, &self.choices)?;
            // Contradictions that Git may leave are refused here, because the
            // person who saves can still decide.
            let (merged, known) = (candidate.view()?, current.view()?);
            if let Some(key) = merged.hidden.difference(&known.hidden).next() {
                return Err(WorkspaceSaveError::Edit(if key.owner().is_some() {
                    format!("{key}.toml belongs to a widget that was deleted or moved")
                } else {
                    "a widget was moved to another page or added twice".into()
                }));
            }
            if let Some(page) = merged.headless.difference(&known.headless).next() {
                return Err(WorkspaceSaveError::Edit(format!(
                    "page {page}: conflicting addition, deletion or edit"
                )));
            }
        }
        candidate.validate()?;
        Ok(candidate)
    }

    fn save_with_locked(
        &mut self,
        project: &Path,
        desired: Option<&WorkspaceDefinition>,
        files: &mut Vec<ProjectFileOutcome>,
        mut publish: impl FnMut(
            &Path,
            &str,
            &Path,
            Option<&str>,
            Option<&str>,
        ) -> Result<(), WorkspaceSaveError>,
    ) -> Result<WorkspaceSaveOutcome, WorkspaceSaveError> {
        let current = Self::scan(project, self.roots.clone())?;
        let candidate = self.candidate(&current, desired)?;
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
        let directory = ProjectInstance::new(project)?
            .context()
            .project_dir()
            .to_path_buf();
        let mut published = Vec::new();
        for key in self.publication_order(&candidate) {
            let previous = self.files.get(&key);
            let next = candidate.files.get(&key).cloned();
            if previous == next.as_ref() {
                continue;
            }
            let root = &next
                .as_ref()
                .or(previous)
                .ok_or(WorkspaceSaveError::Conflict)?
                .root;
            let folders: Vec<String> = key.folders().map(|path| format!("{root}/{path}")).collect();
            let action = if next.is_none() {
                ProjectFileAction::Removed
            } else if previous.is_none() {
                ProjectFileAction::Created
            } else {
                ProjectFileAction::Updated
            };
            let result = publish(
                project,
                &folders[0],
                &directory.join(root).join(key.path()),
                previous.map(|file| file.text.as_str()),
                next.as_ref().map(|file| file.text.as_str()),
            );
            files.push(ProjectFileOutcome {
                relative_path: format!("{root}/{key}.toml"),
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
                    "partial page save; published: {}; failed {key}: {error}; draft can be retried",
                    published.join(", ")
                )));
            }
            if next.is_none() {
                // Only empty folders can be removed.
                for folder in &folders {
                    if fs::remove_dir(directory.join(folder)).is_err() {
                        break;
                    }
                }
            }
            published.push(key.to_string());
            if let Some(file) = next {
                self.files.insert(key, file);
            } else {
                self.files.remove(&key);
            }
        }
        if Self::scan(project, self.roots.clone())?.files != self.files {
            return Err(WorkspaceSaveError::Edit(
                "pages changed during publication; saved entries retained, retry the draft".into(),
            ));
        }
        self.pending = None;
        Ok(WorkspaceSaveOutcome::Updated)
    }

    /// New files come before deleted ones: after an interruption something can
    /// be there twice, but nothing is lost. A page file is the first and last
    /// one of its page, a widget file the first and last one of its objects.
    fn publication_order(&self, candidate: &Self) -> Vec<Key> {
        let keys: BTreeSet<_> = self.files.keys().chain(candidate.files.keys()).collect();
        let mut keys: Vec<_> = keys.into_iter().cloned().collect();
        keys.sort_by_key(|key| {
            let deleted = !candidate.files.contains_key(key);
            let level = if key.file == PAGE {
                0
            } else {
                key.file.matches('/').count() as i8 + 1
            };
            (deleted, if deleted { -level } else { level })
        });
        keys
    }

    /// Finds the saved page of each desired one, also of a renamed one.
    fn sources(
        &self,
        desired: &WorkspaceDefinition,
    ) -> Result<BTreeMap<String, String>, WorkspaceSaveError> {
        let saved: BTreeSet<&str> = self.files.keys().map(|key| key.page.as_str()).collect();
        let wanted: BTreeSet<&str> = desired
            .pages()
            .iter()
            .map(|page| page.id.as_str())
            .collect();
        let mut sources: BTreeMap<String, String> = BTreeMap::new();
        for page in desired.pages() {
            // The destination may already have been saved by an earlier
            // edit; in that case its current bytes are authoritative.
            if saved.contains(page.id.as_str()) {
                sources.insert(page.id.clone(), page.id.clone());
                continue;
            }
            let history = desired.page_renames.get(&page.id);
            let source = history.into_iter().flatten().find(|source| {
                saved.contains(source.as_str()) && !wanted.contains(source.as_str())
            });
            let Some(source) = source else {
                continue;
            };
            if sources.values().any(|old| old == source) {
                return Err(WorkspaceSaveError::Edit(
                    "page rename would reuse an existing file; save separately".into(),
                ));
            }
            sources.insert(page.id.clone(), source.clone());
        }
        Ok(sources)
    }

    fn prepare(&self, desired: Option<&WorkspaceDefinition>) -> Result<Self, WorkspaceSaveError> {
        let view = self.view()?;
        if view.full {
            return Err(WorkspaceSaveError::Edit(
                "the project has too many pages or widgets; delete the page files named under \
                 Problems first"
                    .into(),
            ));
        }
        let mut candidate = Self {
            roots: self.roots.clone(),
            ..Self::default()
        };
        let Some(desired) = desired else {
            return Ok(candidate);
        };
        let sources = self.sources(desired)?;
        let head = |page: &str| {
            let source = Key::head(sources.get(page)?);
            self.files.get(&source).map(|file| (source, file))
        };
        let mut orders: BTreeMap<&str, Option<i64>> = self
            .pages()
            .into_iter()
            .map(|(id, head, _)| (id, head.and_then(|head| head.order)))
            .collect();
        for (page, source) in sources.iter().filter(|(page, source)| page != source) {
            if let Some(order) = orders.remove(source.as_str()) {
                orders.insert(page, order);
            }
        }
        let orders = order_keys(&orders, desired.pages())?;
        for (page, order) in desired.pages().iter().zip(orders) {
            let content = Content::Page(PageHead {
                name: page.name.clone(),
                floating: page.floating,
                order,
            });
            let saved = head(&page.id);
            let root = sources.get(&page.id).and_then(|source| {
                let mut files = self.files.iter();
                files
                    .find(|(key, _)| key.page == *source)
                    .map(|(_, file)| &file.root)
            });
            let root = root.unwrap_or(&self.roots[0]);
            candidate.put(
                Key::head(&page.id),
                root,
                content,
                saved.as_ref().map(|s| s.1),
            )?;

            // The saved places count while the layout is the same, even if one
            // of them had to be replaced to show the page.
            let before = sources.get(&page.id).and_then(|source| {
                let mut pages = view.model.iter().flat_map(WorkspaceDefinition::pages);
                pages.find(|page| page.id == *source)
            });
            let known: Places = before
                .into_iter()
                .flat_map(|page| &page.widgets)
                .filter_map(|widget| {
                    let (_, file) = self.shown(&widget.id, &view)?;
                    Some((widget.id.clone(), file.widget()?.1.clone()))
                })
                .collect();
            let places = if before.is_some_and(|before| same_layout(before, page)) {
                known
            } else {
                places::encode(page, &known).ok_or_else(|| {
                    WorkspaceSaveError::Edit(format!("page {}: unknown layout", page.id))
                })?
            };
            for widget in &page.widgets {
                let place = places.get(&widget.id).cloned().unwrap_or_else(first);
                let saved = self.shown(&widget.id, &view);
                // A file of the same widget in this folder is used again.
                let here = self.files.iter().find(|(key, file)| {
                    key.page == page.id && file.widget().is_some_and(|(w, _)| w.id == widget.id)
                });
                let key = here.or(saved).map(|(key, _)| key.file.clone());
                let taken: BTreeSet<String> = self
                    .files
                    .iter()
                    .filter(|(_, file)| file.widget().is_none_or(|(w, _)| w.id != widget.id))
                    .map(|(key, _)| key)
                    .chain(candidate.files.keys())
                    .filter(|key| key.page == page.id)
                    .map(|key| key.file.to_ascii_lowercase())
                    .collect();
                let file = key
                    .filter(|name| !taken.contains(&name.to_ascii_lowercase()))
                    .unwrap_or_else(|| file_name(widget, &taken));
                let key = Key {
                    page: page.id.clone(),
                    file,
                };
                let mut widget = widget.clone();
                let objects = widget_objects::split(&widget.configuration).map_err(|error| {
                    WorkspaceSaveError::Edit(format!("{}: {error}", widget.title))
                })?;
                if let Some((base, objects)) = objects {
                    // The text of the settings stays if only objects changed.
                    let old = saved.and_then(|(_, file)| file.widget());
                    widget.configuration = old
                        .map(|(old, _)| &old.configuration)
                        .filter(|old| widget_payload::same(old, &base))
                        .cloned()
                        .unwrap_or(base);
                    for (name, object) in objects {
                        let saved = saved.and_then(|(old, _)| {
                            self.files.get(&Key::object(&old.page, &old.file, &name))
                        });
                        let key = Key::object(&page.id, &key.file, &name);
                        candidate.put(key, root, Content::Object(object), saved)?;
                    }
                }
                let content = Content::Widget(widget, place);
                candidate.put(key, root, content, saved.map(|(_, file)| file))?;
            }
        }
        // A second file of a widget and files without a widget stay until
        // somebody decides.
        for key in &view.hidden {
            let file = &self.files[key];
            let widget = key.owner().map_or_else(
                || Some(file),
                |(widget, _)| {
                    let page = key.page.clone();
                    let file = widget.to_owned();
                    self.files.get(&Key { page, file })
                },
            );
            let kept = widget.and_then(PageFile::widget).is_none_or(|(widget, _)| {
                let used = |page: &WorkspacePage| page.widgets.iter().any(|w| w.id == widget.id);
                desired.pages().iter().any(used)
            });
            if kept
                && candidate.files.contains_key(&Key::head(&key.page))
                && !candidate.files.contains_key(key)
            {
                candidate.files.insert(key.clone(), file.clone());
            }
        }
        candidate.validate()?;
        let shown = candidate.view()?.model;
        if !shown.is_some_and(|shown| same_content(&shown, desired)) {
            return Err(WorkspaceSaveError::Edit(
                "the pages cannot be represented in files".into(),
            ));
        }
        Ok(candidate)
    }

    /// The file that a widget is shown from.
    fn shown(&self, widget: &str, view: &View) -> Option<(&Key, &PageFile)> {
        self.files.iter().find(|(key, file)| {
            file.widget().is_some_and(|(w, _)| w.id == widget) && !view.hidden.contains(*key)
        })
    }

    /// Adds a file; one that was `saved` before keeps its form and comments.
    fn put(
        &mut self,
        key: Key,
        root: &str,
        content: Content,
        saved: Option<&PageFile>,
    ) -> Result<(), WorkspaceSaveError> {
        let path = key.path();
        let text = match saved {
            Some(old) if old.content == content => old.text.clone(),
            Some(old) => edit_file(&key, &path, old, &content)?,
            None => content.text(),
        };
        if text.len() as u64 > MAX_PROJECT_FILE_BYTES {
            return Err(invalid(&path, "page byte limit exceeded").into());
        }
        if decode(&key, &path, &text)? != content {
            return Err(invalid(&path, "page round-trip failed").into());
        }
        let root = root.to_owned();
        self.files.insert(
            key,
            PageFile {
                root,
                content,
                text,
            },
        );
        Ok(())
    }

    fn validate(&self) -> Result<(), WorkspaceSaveError> {
        if self
            .files
            .values()
            .map(|file| file.text.len())
            .sum::<usize>()
            > MAX_AGGREGATE_BYTES
        {
            return Err(WorkspaceSaveError::Edit("page byte budget exceeded".into()));
        }
        Ok(())
    }
}

/// Whether both have the same content in files, whatever the form of the
/// settings.
fn same_content(a: &WorkspaceDefinition, b: &WorkspaceDefinition) -> bool {
    let settings = |workspace: &WorkspaceDefinition| {
        let mut pages = workspace.pages().to_vec();
        let mut settings = BTreeMap::new();
        for widget in pages.iter_mut().flat_map(|page| &mut page.widgets) {
            let split = widget_objects::split(&widget.configuration).ok().flatten();
            let base = std::mem::take(&mut widget.configuration);
            settings.insert(widget.id.clone(), split.unwrap_or((base, Objects::new())));
        }
        let plain = workspace.replace_layout(workspace.active_page().to_owned(), pages);
        plain.ok().map(|plain| (plain, settings))
    };
    let (Some((a, left)), Some((b, right))) = (settings(a), settings(b)) else {
        return false;
    };
    a.same_portable_layout(&b)
        && left.len() == right.len()
        && left.iter().zip(&right).all(|((a, left), (b, right))| {
            a == b && left.1 == right.1 && widget_payload::same(&left.0, &right.0)
        })
}

/// Arranges the page by its places; returns the titles of the widgets whose
/// place had to be replaced.
fn arrange(page: &mut WorkspacePage, places: &Places) -> Vec<String> {
    let mut moved = places::decode(page, places);
    if WorkspaceDefinition::new(page.id.clone(), vec![page.clone()]).is_err() {
        // Too many widgets beside each other: show all of them as tabs.
        moved = page
            .widgets
            .iter()
            .map(|widget| widget.id.clone())
            .collect();
        let lead = moved.first().cloned();
        let tabs = moved
            .iter()
            .zip(0..)
            .map(|(id, order)| {
                let place = Place {
                    beside: lead.clone().filter(|lead| lead != id),
                    side: Side::Tab,
                    order,
                    ..first()
                };
                (id.clone(), place)
            })
            .collect();
        places::decode(page, &tabs);
    }
    page.widgets
        .iter()
        .filter(|widget| moved.contains(&widget.id))
        .map(|widget| widget.title.clone())
        .collect()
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

/// The files of one page, or of one widget with its objects.
type Files<'a> = BTreeMap<&'a Key, &'a PageFile>;

/// Text of all files, to tell one state from another. `None` without files.
fn whole(files: &Files<'_>) -> Option<String> {
    let texts: Vec<_> = files.values().map(|file| file.text.as_str()).collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// A page or widget that one side deleted and the other one changed, or a page
/// that both sides added, is kept or dropped as a whole.
fn whole_choices(
    baseline: &PageStore,
    draft: &PageStore,
    disk: &PageStore,
    resolver: &mut Resolver<'_>,
) -> BTreeMap<Key, Keep> {
    fn files<'a>(store: &'a PageStore, keep: &dyn Fn(&Key) -> bool) -> Files<'a> {
        store.files.iter().filter(|(key, _)| keep(key)).collect()
    }
    let mut chosen = BTreeMap::new();
    let mut decide = |head: &Key, name: &str, keep: &dyn Fn(&Key) -> bool| {
        let [a, b, c] = [baseline, draft, disk].map(|store| files(store, keep));
        if b == a || c == a || b == c {
            return false;
        }
        let has = |files: &Files<'_>| files.contains_key(head);
        let added = a.is_empty() && has(&b) && has(&c) && head.file == PAGE;
        if !(added || has(&a) && has(&b) != has(&c)) {
            return false;
        }
        let root = [&a, &b, &c]
            .into_iter()
            .find_map(|files| files.values().next())
            .map_or("", |file| file.root.as_str());
        resolver.path = format!("{root}/{name}");
        let side = resolver.pick("", whole(&b), whole(&c));
        chosen.extend(
            [a, b, c]
                .iter()
                .flat_map(|files| files.keys())
                .map(|key| ((*key).clone(), side)),
        );
        true
    };
    let keys: BTreeSet<_> = [baseline, draft, disk]
        .into_iter()
        .flat_map(|store| store.files.keys())
        .collect();
    let pages: BTreeSet<_> = keys.iter().map(|key| key.page.as_str()).collect();
    for page in pages {
        if decide(&Key::head(page), page, &|key| key.page == page) {
            continue;
        }
        for widget in keys
            .iter()
            .filter(|key| key.page == page && key.file != PAGE && key.owner().is_none())
        {
            decide(widget, &format!("{widget}.toml"), &|key| {
                key.page == page
                    && (key.file == widget.file
                        || key.owner().is_some_and(|(owner, _)| owner == widget.file))
            });
        }
    }
    chosen
}

/// Whose order of the pages is kept if both sides changed it.
fn order_choice(
    baseline: &PageStore,
    draft: &PageStore,
    disk: &PageStore,
    resolver: &mut Resolver<'_>,
) -> Option<Keep> {
    let order = |store: &PageStore, key: &Key| {
        let head = store.files.get(key).and_then(PageFile::head);
        head.map(|head| head.order)
    };
    let changed = |store: &PageStore| {
        baseline.files.keys().any(|key| {
            order(store, key).is_some_and(|new| order(baseline, key).is_some_and(|old| old != new))
        })
    };
    if !changed(draft) || !changed(disk) {
        return None;
    }
    let names = |store: &PageStore| {
        let mut pages: Vec<_> = store
            .files
            .iter()
            .filter_map(|(key, file)| Some((key.page.as_str(), file.head()?.order)))
            .collect();
        pages.sort_by_key(|(page, order)| sort_key(page, *order));
        let names: Vec<_> = pages.into_iter().map(|(page, _)| page).collect();
        names.join(", ")
    };
    let (mine, other) = (names(draft), names(disk));
    if mine == other {
        return Some(Keep::Disk);
    }
    resolver.path = baseline.roots.first().cloned().unwrap_or_default();
    Some(resolver.pick("order of the pages", Some(mine), Some(other)))
}

fn merge_stores(
    baseline: &PageStore,
    draft: &PageStore,
    disk: &PageStore,
    choices: &ConflictChoices,
) -> Result<PageStore, WorkspaceSaveError> {
    let mut resolver = Resolver::new(choices);
    let whole = whole_choices(baseline, draft, disk, &mut resolver);
    let order = order_choice(baseline, draft, disk, &mut resolver);
    let keys: BTreeSet<_> = baseline
        .files
        .keys()
        .chain(draft.files.keys())
        .chain(disk.files.keys())
        .collect();
    let mut merged = PageStore {
        roots: baseline.roots.clone(),
        ..PageStore::default()
    };
    for key in keys {
        let original = baseline.files.get(key);
        let desired = draft.files.get(key);
        let external = disk.files.get(key);
        let order = order.filter(|_| key.file == PAGE);
        let file = if let Some(side) = whole.get(key) {
            match side {
                Keep::Mine => desired.cloned(),
                Keep::Disk => external.cloned(),
            }
        } else if let (Some(original), Some(desired), Some(external), true) = (
            original,
            desired,
            external,
            order.is_some() || (desired != original && external != original && desired != external),
        ) {
            resolver.path = format!("{}/{key}.toml", external.root);
            Some(merge_file(
                key,
                original,
                desired,
                external,
                order,
                &mut resolver,
            )?)
        } else if desired == original || desired == external {
            external.cloned()
        } else if external == original {
            desired.cloned()
        } else {
            let root = external.or(desired).or(original);
            let root = root.map_or("", |file| file.root.as_str());
            resolver.path = format!("{root}/{key}.toml");
            let text = |file: Option<&PageFile>| file.map(|file| file.text.clone());
            match resolver.pick("", text(desired), text(external)) {
                Keep::Mine => desired.cloned(),
                Keep::Disk => external.cloned(),
            }
        };
        if let Some(file) = file {
            merged.files.insert(key.clone(), file);
        }
    }
    resolver.finish()?;
    Ok(merged)
}

fn merge_file(
    key: &Key,
    original: &PageFile,
    desired: &PageFile,
    external: &PageFile,
    order: Option<Keep>,
    resolver: &mut Resolver<'_>,
) -> Result<PageFile, WorkspaceSaveError> {
    let path = key.path();
    let value = |file: &PageFile| table(&path, &file.content.text());
    let (before, mut mine, mut other) = (value(original)?, value(desired)?, value(external)?);
    if let Some(side) = order {
        // The order is decided for all pages together. The side that is not
        // kept counts as unchanged.
        let dropped = match side {
            Keep::Mine => &mut other,
            Keep::Disk => &mut mine,
        };
        dropped.remove("order");
        if let Some(order) = before.get("order") {
            dropped.insert("order".into(), order.clone());
        }
    }
    let open = resolver.open();
    let merged = merge_value(
        resolver,
        Some(&Value::Table(before)),
        Some(&Value::Table(mine)),
        Some(&Value::Table(other)),
        "",
    );
    if resolver.open() != open {
        // Not all decided: the result is not used.
        return Ok(external.clone());
    }
    let Some(Value::Table(merged)) = merged else {
        return Err(invalid(&path, "invalid merged page").into());
    };
    let content = decode_table(key, &path, &merged)?;
    if content == external.content {
        return Ok(external.clone());
    }
    Ok(PageFile {
        root: external.root.clone(),
        text: edit_file(key, &path, external, &content)?,
        content,
    })
}

/// Merge only proven independent keys. Array entries are matched by stable
/// identity and unchanged ordering; arbitrary concurrent sequence edits
/// are deliberately left to the user rather than guessed.
pub(crate) fn merge_value(
    resolver: &mut Resolver<'_>,
    original: Option<&Value>,
    desired: Option<&Value>,
    external: Option<&Value>,
    field: &str,
) -> Option<Value> {
    if desired == original || desired == external {
        return external.cloned();
    }
    if external == original {
        return desired.cloned();
    }
    if field == "configuration" {
        if let (Some(Value::String(a)), Some(Value::String(b)), Some(Value::String(c))) =
            (original, desired, external)
        {
            let open = resolver.open();
            let merged = crate::widget_payload::merge(resolver, a, b, c)
                .or_else(|| crate::interactive_generator::merge_payload(resolver, a, b, c));
            if let Some(text) = merged {
                return Some(Value::String(text));
            }
            if resolver.open() != open {
                return external.cloned();
            }
        }
    }
    let inner = |name: &str| {
        if field.is_empty() {
            name.to_owned()
        } else {
            format!("{field}.{name}")
        }
    };
    // The parts of a place have no meaning without each other.
    if field != "place" {
        if let (Some(Value::Table(a)), Some(Value::Table(b)), Some(Value::Table(c))) =
            (original, desired, external)
        {
            let keys: BTreeSet<_> = a.keys().chain(b.keys()).chain(c.keys()).collect();
            let mut table = Table::new();
            for key in keys {
                let (a, b, c) = (a.get(key), b.get(key), c.get(key));
                if let Some(value) = merge_value(resolver, a, b, c, &inner(key)) {
                    table.insert(key.clone(), value);
                }
            }
            return Some(Value::Table(table));
        }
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
            let entries = a.iter().zip(b).zip(c).filter_map(|((a, b), c)| {
                let field = inner(identity(a).unwrap_or("?"));
                merge_value(resolver, Some(a), Some(b), Some(c), &field)
            });
            return Some(Value::Array(entries.collect()));
        }
    }
    let text = |value: Option<&Value>| value.map(ToString::to_string);
    match resolver.pick(field, text(desired), text(external)) {
        Keep::Mine => desired.cloned(),
        Keep::Disk => external.cloned(),
    }
}

/// Retain a longest in-order subsequence of existing pages. Only newly
/// inserted/moved pages get new sparse keys, never a global renumbering.
fn order_keys(
    previous: &BTreeMap<&str, Option<i64>>,
    pages: &[WorkspacePage],
) -> Result<Vec<Option<i64>>, WorkspaceSaveError> {
    let mut old: Vec<_> = previous.iter().map(|(id, order)| (*id, *order)).collect();
    old.sort_by_key(|(id, order)| sort_key(id, *order));
    let indices: Vec<_> = pages
        .iter()
        .map(|page| old.iter().position(|(id, _)| *id == page.id))
        .collect();
    // Unordered external pages are valid. When inserting or reordering
    // across them, give only those previously unordered pages explicit keys.
    let stable =
        indices.iter().all(Option::is_some) && indices.windows(2).all(|pair| pair[0] < pair[1]);
    let indices: Vec<_> = indices
        .into_iter()
        .map(|index| index.filter(|&index| stable || old[index].1.is_some()))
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
            result[start] = previous[pages[start].id.as_str()];
            start += 1;
            continue;
        }
        let end = (start..pages.len())
            .find(|&i| keep[i])
            .unwrap_or(pages.len());
        let left = if start == 0 { None } else { result[start - 1] };
        let right = (end < pages.len())
            .then(|| previous[pages[end].id.as_str()])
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

fn edit_file(
    key: &Key,
    path: &Path,
    old: &PageFile,
    content: &Content,
) -> Result<String, WorkspaceSaveError> {
    let generated = content.text();
    let mut document = parse_edit(&old.text)?;
    let replacement = parse_edit(&generated)?;
    patch_table(
        document.as_table_mut(),
        replacement.as_table(),
        &table(path, &old.content.text())?,
        &table(path, &generated)?,
    );
    let edited = edited_text(&old.text, &document);
    if decode(key, path, &edited)? != *content {
        return Err(invalid(path, "format-preserving edit did not round-trip").into());
    }
    Ok(edited)
}

/// Tables with one entry per name chosen by the user, without own order.
const SORTED_TABLES: [&str; 8] = [
    "aliases",
    "contracts",
    "inputs",
    "labels",
    "metadata",
    "rates",
    "signals",
    "values",
];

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

/// Tables of an item in the order in which they are written, if their
/// positions are the same.
fn each_table(item: &mut Item, visit: &mut impl FnMut(&mut toml_edit::Table)) {
    fn walk(table: &mut toml_edit::Table, visit: &mut impl FnMut(&mut toml_edit::Table)) {
        visit(table);
        for (_, item) in table.iter_mut() {
            each_table(item, visit);
        }
    }
    match item {
        Item::Table(table) => walk(table, visit),
        Item::ArrayOfTables(tables) => tables.iter_mut().for_each(|table| walk(table, visit)),
        _ => {}
    }
}

/// Writes all tables of an item together at one place. Positions from
/// another document mean nothing here: they spread the tables over the file.
fn place(item: &mut Item, position: isize) {
    each_table(item, &mut |table| {
        if table.position().is_some() {
            table.set_position(Some(position));
        }
    });
}

/// The place of the first table of an item.
fn first_position(item: &mut Item) -> Option<isize> {
    let mut first = None;
    each_table(item, &mut |table| first = first.or(table.position()));
    first
}

/// Adds an entry behind everything the table has.
fn insert_last(target: &mut toml_edit::Table, key: &str, mut item: Item) {
    let mut last = target.position();
    for (_, item) in target.iter_mut() {
        each_table(item, &mut |table| last = last.max(table.position()));
    }
    if let Some(last) = last {
        place(&mut item, last);
    }
    target.insert(key, item);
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
            let position = first_position(existing);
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
                        .all(|(a, b)| entry_key(a).is_some() && entry_key(a) == entry_key(b))
                {
                    for (((old, new), a), b) in old.iter_mut().zip(new.iter()).zip(a).zip(b) {
                        if let (Some(a), Some(b)) = (a.as_table(), b.as_table()) {
                            patch_table(old, new, a, b);
                        }
                    }
                    continue;
                }
                // Structural edits retain the complete decorated table for
                // each unchanged identity. All stand where the first one was,
                // in the order of the requested model.
                if a.iter().all(|value| entry_key(value).is_some())
                    && b.iter().all(|value| entry_key(value).is_some())
                {
                    let mut tables = toml_edit::ArrayOfTables::new();
                    for (index, new_table) in new.iter().enumerate() {
                        let desired = &b[index];
                        let mut entry = new_table.clone();
                        if let Some(index) = a
                            .iter()
                            .position(|old| entry_key(old) == entry_key(desired))
                        {
                            if let Some(old_table) = old.get(index) {
                                entry = old_table.clone();
                                if let (Some(a), Some(b)) =
                                    (a[index].as_table(), desired.as_table())
                                {
                                    patch_table(&mut entry, new_table, a, b);
                                }
                            }
                        }
                        tables.push(entry);
                    }
                    *old = tables;
                    if let Some(position) = position {
                        place(existing, position);
                    }
                    continue;
                }
            }
            if let (Some(a), Some(b), Some(old), Some(new)) = (
                before.get(key).and_then(Value::as_array),
                value.as_array(),
                existing.as_array_mut(),
                item.as_array(),
            ) {
                if patch_lines(old, new, a, b) {
                    continue;
                }
            }
            let mut updated: Item = item.clone();
            if let (Some(old), Some(new)) = (existing.as_value(), updated.as_value_mut()) {
                *new.decor_mut() = old.decor().clone();
            }
            *existing = updated;
            if let Some(position) = position {
                place(existing, position);
            }
        } else {
            insert_last(target, key, item.clone());
        }
    }
}

/// Changes a list with one line for each entry. Lines of unchanged entries
/// stay as they are, with their comments.
fn patch_lines(
    target: &mut toml_edit::Array,
    replacement: &toml_edit::Array,
    before: &[Value],
    after: &[Value],
) -> bool {
    let lines = |array: &toml_edit::Array| {
        array.iter().all(|entry| {
            let prefix = entry.decor().prefix().and_then(|text| text.as_str());
            prefix.is_some_and(|text| text.contains('\n'))
        })
    };
    if target.len() != before.len()
        || replacement.len() != after.len()
        || !lines(target)
        || !lines(replacement)
    {
        return false;
    }
    let mut old: Vec<_> = target.iter().cloned().map(Some).collect();
    target.clear();
    for (value, new) in after.iter().zip(replacement.iter()) {
        let same = before
            .iter()
            .zip(&mut old)
            .find_map(|(a, entry)| (a == value).then(|| entry.take()).flatten());
        target.push_formatted(same.unwrap_or_else(|| new.clone()));
    }
    target.set_trailing_comma(!target.is_empty());
    true
}

fn identity(value: &Value) -> Option<&str> {
    let table = value.as_table()?;
    table.get("id").or_else(|| table.get("root"))?.as_str()
}

/// What tells the entries of a list apart when their text is edited; event
/// channels have numbers.
fn entry_key(value: &Value) -> Option<&Value> {
    let table = value.as_table()?;
    let key = table.get("id").or_else(|| table.get("root"))?;
    (key.is_str() || key.is_integer()).then_some(key)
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
#[path = "page_storage_tests.rs"]
mod tests;
