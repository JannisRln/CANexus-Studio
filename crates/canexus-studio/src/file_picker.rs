//! Dependency-free in-app file picker (DEV-025).
//!
//! The picker lists one directory at a time on a single background worker and
//! never touches the filesystem on the GUI thread. It fills a text field only;
//! the owner keeps its existing confirm button and validation. Folder rows
//! navigate on click, file rows are selected on click and confirmed with
//! "Use this file" or a double-click. Listings are bounded.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use canexus_core::project_path::ProjectPathContext;
use canexus_studio::design_system::{
    components::{self as ds, ButtonKind, StatusKind},
    current_density,
};
use eframe::egui;

use crate::project_start::PathInput;

/// Upper bound of directory entries read per listing.
pub(crate) const MAX_ENTRIES: usize = 512;
const MAX_PATH_BYTES: usize = 4096;

/// Which files a picker offers; directories are always navigable.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FileFilter {
    /// Allowed extensions without the dot, matched case-insensitively.
    pub(crate) extensions: &'static [&'static str],
    /// Also offer "Use this folder" (for directory-based recordings).
    pub(crate) allow_folder: bool,
}

impl FileFilter {
    /// Returns whether `path` has one of the allowed extensions.
    pub(crate) fn accepts(&self, path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                self.extensions
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(ext))
            })
    }
}

#[derive(Debug)]
struct Listing {
    directory: PathBuf,
    folders: Vec<PathBuf>,
    files: Vec<PathBuf>,
    truncated: bool,
    /// Canonical form of the optional anchor directory (the project folder).
    anchor: Option<PathBuf>,
}

fn sort_key(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Lists `path` (a file means its parent) with at most [`MAX_ENTRIES`] entries.
fn scan(path: &Path, filter: FileFilter, anchor: Option<&Path>) -> io::Result<Listing> {
    let mut directory = fs::canonicalize(path)?;
    if directory.is_file() {
        directory = directory
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing folder"))?
            .to_path_buf();
    }
    let mut folders = Vec::new();
    let mut files = Vec::new();
    let mut truncated = false;
    for (index, entry) in fs::read_dir(&directory)?.enumerate() {
        if index == MAX_ENTRIES {
            truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        // Symlinks are followed for classification only.
        let kind_dir = kind.is_dir() || (kind.is_symlink() && path.is_dir());
        if kind_dir {
            folders.push(path);
        } else if filter.accepts(&path) {
            files.push(path);
        }
    }
    folders.sort_by_key(|p| sort_key(p));
    files.sort_by_key(|p| sort_key(p));
    Ok(Listing {
        directory,
        folders,
        files,
        truncated,
        anchor: anchor.and_then(|anchor| fs::canonicalize(anchor).ok()),
    })
}

/// Converts a chosen file into the slash-separated path relative to
/// `project_dir`. Files outside the project, or with names a project resource
/// cannot express, are rejected with a user-facing message.
pub(crate) fn project_relative(project_dir: &Path, file: &Path) -> Result<String, String> {
    let relative = file.strip_prefix(project_dir).map_err(|_| {
        "The Python file must be inside the project folder (next to canexus.toml).".to_owned()
    })?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(
                part.to_str()
                    .ok_or_else(|| "The file name is not valid UTF-8.".to_owned())?,
            ),
            _ => return Err("The file is not a plain path inside the project folder.".into()),
        }
    }
    let resource = parts.join("/");
    if resource.is_empty() {
        return Err("Choose a file, not the project folder.".into());
    }
    // Reuse the project's own resource rules so Add reference accepts the result.
    let context = ProjectPathContext::new(&project_dir.join("canexus.toml"))
        .map_err(|error| format!("Invalid project folder: {error:?}"))?;
    context.resolve_literal(&resource).map_err(|error| {
        format!("The file path cannot be used as a project resource: {error:?}")
    })?;
    Ok(resource)
}

/// Secondary "Browse…" button whose accessible name is `accessible_name`.
pub(crate) fn browse_button(ui: &mut egui::Ui, accessible_name: &str) -> bool {
    let response = ds::button(ui, ButtonKind::Secondary, "Browse…", true)
        .on_hover_text(accessible_name.trim_end_matches('…'));
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, accessible_name));
    response.clicked()
}

/// Inline picker state. One worker at a time; navigation during a scan is queued.
#[derive(Default)]
pub(crate) struct FilePicker {
    pub(crate) visible: bool,
    title: &'static str,
    filter: Option<FileFilter>,
    anchor: Option<PathBuf>,
    canonical_anchor: Option<PathBuf>,
    path: PathInput,
    listing: Option<Listing>,
    job: Option<mpsc::Receiver<io::Result<Listing>>>,
    /// Location text shown when the running scan started; a result only
    /// replaces the field if the user has not edited it since.
    scanned_text: String,
    /// Navigation requested while a scan ran; started once it ends.
    pending: Option<Vec<PathBuf>>,
    selected: Option<PathBuf>,
    error: Option<String>,
    /// Most recent folder shown, offered as a start location next time.
    last_dir: Option<PathBuf>,
}

impl FilePicker {
    /// Opens the picker. The start location is the folder of `field`, else
    /// `anchor` (project folder), else the last used folder, else home.
    pub(crate) fn open(
        &mut self,
        title: &'static str,
        filter: FileFilter,
        field: &str,
        anchor: Option<&Path>,
    ) {
        self.visible = true;
        self.title = title;
        self.filter = Some(filter);
        self.anchor = anchor.map(Path::to_path_buf);
        self.canonical_anchor = None;
        self.selected = None;
        let mut candidates = Vec::new();
        let field = field.trim();
        if !field.is_empty() {
            let path = PathBuf::from(field);
            // Relative field values are resolved against the anchor, if any.
            let path = match (&self.anchor, path.is_relative()) {
                (Some(anchor), true) => anchor.join(path),
                _ => path,
            };
            candidates.push(path.clone());
            if let Some(parent) = path.parent() {
                candidates.push(parent.to_path_buf());
            }
        }
        candidates.extend(self.anchor.clone());
        candidates.extend(self.last_dir.clone());
        candidates.push(
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map_or_else(|| PathBuf::from("."), PathBuf::from),
        );
        self.start(candidates);
    }

    #[cfg(test)]
    pub(crate) fn is_loading(&self) -> bool {
        self.job.is_some()
    }

    /// Starts a scan trying `candidates` in order, or queues it behind the
    /// running one so that only one worker exists at a time.
    fn start(&mut self, candidates: Vec<PathBuf>) {
        if self.job.is_some() {
            self.pending = Some(candidates);
            return;
        }
        let Some(filter) = self.filter else { return };
        if let Some(first) = candidates.first() {
            self.path.set_path(first);
        }
        self.scanned_text = self.path.text.clone();
        self.error = None;
        self.listing = None;
        self.selected = None;
        let anchor = self.anchor.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        match thread::Builder::new()
            .name("file-picker".into())
            .spawn(move || {
                let mut last = io::Error::new(io::ErrorKind::NotFound, "No folder to list");
                for candidate in candidates {
                    match scan(&candidate, filter, anchor.as_deref()) {
                        Ok(listing) => {
                            let _ = sender.send(Ok(listing));
                            return;
                        }
                        Err(error) => last = error,
                    }
                }
                let _ = sender.send(Err(last));
            }) {
            Ok(_) => self.job = Some(receiver),
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    /// Collects a finished scan and starts queued navigation.
    pub(crate) fn poll(&mut self) {
        if let Some(job) = &self.job {
            match job.try_recv() {
                Ok(Ok(listing)) => {
                    // Typing during a scan must survive its completion.
                    if self.path.text == self.scanned_text {
                        self.path.set_path(&listing.directory);
                    }
                    self.last_dir = Some(listing.directory.clone());
                    if listing.anchor.is_some() {
                        self.canonical_anchor.clone_from(&listing.anchor);
                    }
                    self.listing = Some(listing);
                    self.job = None;
                }
                Ok(Err(error)) => {
                    self.error = Some(error.to_string());
                    self.job = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.error = Some("File picker worker stopped".into());
                    self.job = None;
                }
            }
        }
        if self.job.is_none() {
            if let Some(candidates) = self.pending.take() {
                self.start(candidates);
            }
        }
    }

    /// Canonical anchor (project folder) known after the first listing,
    /// else the anchor as given.
    pub(crate) fn anchor(&self) -> Option<&Path> {
        self.canonical_anchor.as_deref().or(self.anchor.as_deref())
    }

    /// Draws the picker; returns the chosen file or folder (canonical path).
    pub(crate) fn ui(&mut self, ui: &mut egui::Ui) -> Option<PathBuf> {
        if !self.visible {
            return None;
        }
        self.poll();
        if self.job.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        }
        let allow_folder = self.filter.is_some_and(|filter| filter.allow_folder);
        let mut navigate = None;
        let mut chosen = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.strong(self.title);
            ui.horizontal_wrapped(|ui| {
                // Location stays editable while a folder is read; Go during a
                // scan is queued until that scan ends.
                ds::text_field(
                    ui,
                    "Location",
                    egui::TextEdit::singleline(&mut self.path.text)
                        .desired_width(240.0)
                        .char_limit(MAX_PATH_BYTES),
                    false,
                );
                if ds::button(ui, ButtonKind::Primary, "Go", true).clicked() {
                    navigate = Some(PathBuf::from(self.path.value().trim()));
                }
                if ds::button(ui, ButtonKind::Quiet, "Cancel", true).clicked() {
                    self.visible = false;
                }
            });
            if self.job.is_some() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading folder…");
                });
            }
            if let Some(error) = &self.error {
                ds::status(ui, StatusKind::Error, error);
            }
            if let Some(listing) = &self.listing {
                ui.horizontal_wrapped(|ui| {
                    if let Some(parent) = listing.directory.parent() {
                        if ds::button(ui, ButtonKind::Secondary, "Up", true).clicked() {
                            navigate = Some(parent.to_path_buf());
                        }
                    }
                    if ds::button(ui, ButtonKind::Primary, "Use this file", self.selected.is_some())
                        .clicked()
                    {
                        chosen.clone_from(&self.selected);
                    }
                    if allow_folder
                        && ds::button(ui, ButtonKind::Secondary, "Use this folder", true).clicked()
                    {
                        chosen = Some(listing.directory.clone());
                    }
                });
                if listing.truncated {
                    ui.label(format!(
                        "Listing limited to {MAX_ENTRIES} entries. Enter a path to navigate directly."
                    ));
                }
                if listing.folders.is_empty() && listing.files.is_empty() {
                    ui.weak("No matching files or folders here.");
                }
                ui.separator();
                let height = current_density(ui.ctx()).metrics().control;
                egui::ScrollArea::vertical()
                    .id_salt("file-picker-list")
                    .max_height(280.0)
                    .show(ui, |ui| {
                        for folder in &listing.folders {
                            let name = folder.file_name().unwrap_or_default().to_string_lossy();
                            if ui
                                .add_sized(
                                    [ui.available_width(), height],
                                    egui::Button::new(format!("{name}/")),
                                )
                                .clicked()
                            {
                                navigate = Some(folder.clone());
                            }
                        }
                        for file in &listing.files {
                            let name = file.file_name().unwrap_or_default().to_string_lossy();
                            let is_selected = self.selected.as_ref() == Some(file);
                            let response = ui.add_sized(
                                [ui.available_width(), height],
                                egui::Button::new(name.as_ref()).selected(is_selected),
                            );
                            if response.double_clicked() {
                                chosen = Some(file.clone());
                            } else if response.clicked() {
                                self.selected = Some(file.clone());
                            }
                        }
                    });
            }
        });
        if let Some(path) = navigate {
            self.start(vec![path]);
        }
        if chosen.is_some() {
            self.visible = false;
        }
        chosen
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DBC: FileFilter = FileFilter {
        extensions: &["dbc"],
        allow_folder: false,
    };

    fn settle(picker: &mut FilePicker) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while picker.is_loading() {
            assert!(std::time::Instant::now() < deadline, "scan did not finish");
            picker.poll();
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn extension_filter_is_case_insensitive() {
        assert!(DBC.accepts(Path::new("a/b.DBC")));
        assert!(DBC.accepts(Path::new("b.dbc")));
        assert!(!DBC.accepts(Path::new("b.dbc.txt")));
        assert!(!DBC.accepts(Path::new("dbc")));
    }

    #[test]
    fn listing_shows_folders_and_matching_files_only() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("Zeta")).unwrap();
        fs::create_dir(root.path().join("alpha")).unwrap();
        fs::write(root.path().join("b.DBC"), "").unwrap();
        fs::write(root.path().join("a.dbc"), "").unwrap();
        fs::write(root.path().join("notes.txt"), "").unwrap();
        let listing = scan(root.path(), DBC, None).unwrap();
        let names =
            |paths: &[PathBuf]| -> Vec<String> { paths.iter().map(|p| sort_key(p)).collect() };
        assert_eq!(names(&listing.folders), ["alpha", "zeta"]);
        assert_eq!(names(&listing.files), ["a.dbc", "b.dbc"]);
        assert!(!listing.truncated);
        // A file path lists its parent.
        let listing = scan(&root.path().join("a.dbc"), DBC, None).unwrap();
        assert_eq!(listing.directory, fs::canonicalize(root.path()).unwrap());
    }

    #[test]
    fn listing_is_bounded() {
        let root = tempfile::tempdir().unwrap();
        for index in 0..MAX_ENTRIES + 10 {
            fs::write(root.path().join(format!("f{index}.dbc")), "").unwrap();
        }
        let listing = scan(root.path(), DBC, None).unwrap();
        assert!(listing.truncated);
        assert_eq!(listing.files.len(), MAX_ENTRIES);
    }

    #[test]
    fn recording_mode_offers_files_and_folder_selection() {
        let filter = FileFilter {
            extensions: &["pcapng", "asc", "blf", "mf4"],
            allow_folder: true,
        };
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("segments")).unwrap();
        for name in ["a.pcapng", "b.ASC", "c.blf", "d.mf4", "e.dbc"] {
            fs::write(root.path().join(name), "").unwrap();
        }
        let listing = scan(root.path(), filter, None).unwrap();
        assert_eq!(listing.files.len(), 4);
        assert_eq!(listing.folders.len(), 1);
    }

    #[test]
    fn project_relative_accepts_inside_and_rejects_outside() {
        let root = tempfile::tempdir().unwrap();
        let project = fs::canonicalize(root.path()).unwrap();
        assert_eq!(
            project_relative(&project, &project.join("scripts").join("t.py")).unwrap(),
            "scripts/t.py"
        );
        assert_eq!(
            project_relative(&project, &project.join("t.py")).unwrap(),
            "t.py"
        );
        assert!(project_relative(&project, Path::new("/elsewhere/t.py")).is_err());
        assert!(project_relative(&project, &project).is_err());
        assert!(project_relative(&project, &project.join("bad:name.py")).is_err());
    }

    #[test]
    fn start_location_falls_back_through_candidates() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().to_path_buf();
        let mut picker = FilePicker::default();
        // Field points to a missing file in a missing folder: anchor is used.
        picker.open("t", DBC, "/definitely/missing/x.dbc", Some(&project));
        settle(&mut picker);
        let listing = picker.listing.as_ref().expect("fell back to anchor");
        assert_eq!(listing.directory, fs::canonicalize(&project).unwrap());
        assert_eq!(
            picker.anchor(),
            Some(fs::canonicalize(&project).unwrap().as_path())
        );
        // An existing file's folder wins over the anchor.
        let sub = project.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("x.dbc"), "").unwrap();
        picker.open(
            "t",
            DBC,
            sub.join("x.dbc").to_str().unwrap(),
            Some(&project),
        );
        settle(&mut picker);
        let listing = picker.listing.as_ref().unwrap();
        assert_eq!(listing.directory, fs::canonicalize(&sub).unwrap());
        assert_eq!(listing.files.len(), 1);
        // A missing file whose folder exists lists that folder.
        picker.open("t", DBC, sub.join("new.dbc").to_str().unwrap(), None);
        settle(&mut picker);
        assert_eq!(
            picker.listing.as_ref().unwrap().directory,
            fs::canonicalize(&sub).unwrap()
        );
    }

    #[test]
    fn navigation_during_a_scan_is_queued_and_typing_survives() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        let mut picker = FilePicker {
            filter: Some(DBC),
            ..FilePicker::default()
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        picker.path.set_path(root.path());
        picker.scanned_text = picker.path.text.clone();
        picker.job = Some(receiver);
        picker.path.text = target.display().to_string();
        picker.start(vec![target.clone()]);
        assert!(picker.pending.is_some());
        sender
            .send(Ok(Listing {
                directory: root.path().to_path_buf(),
                folders: Vec::new(),
                files: Vec::new(),
                truncated: false,
                anchor: None,
            }))
            .unwrap();
        picker.poll();
        assert_eq!(picker.path.value(), target.display().to_string());
        settle(&mut picker);
        assert_eq!(
            picker.listing.as_ref().unwrap().directory,
            fs::canonicalize(&target).unwrap()
        );
        assert!(picker.pending.is_none());
    }

    #[test]
    fn missing_folder_reports_an_error() {
        let mut picker = FilePicker {
            filter: Some(DBC),
            ..FilePicker::default()
        };
        picker.start(vec![PathBuf::from("/definitely/missing/folder")]);
        settle(&mut picker);
        assert!(picker.error.is_some());
        assert!(picker.listing.is_none());
    }

    #[test]
    fn headless_render_draws_listing_and_actions() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.mf4"), "").unwrap();
        let filter = FileFilter {
            extensions: &["mf4"],
            allow_folder: true,
        };
        let mut picker = FilePicker::default();
        picker.open("Choose a recording", filter, "", Some(root.path()));
        settle(&mut picker);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(picker.ui(ui).is_none());
        });
        output.textures_delta.clear();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            assert!(picker.ui(ui).is_none());
        });
        let mut labels = Vec::new();
        for shape in &output.shapes {
            if let egui::epaint::Shape::Text(text) = &shape.shape {
                labels.push(text.galley.text().to_owned());
            }
        }
        for expected in ["Use this file", "Use this folder", "a.mf4", "Go", "Up"] {
            assert!(
                labels.iter().any(|label| label == expected),
                "missing {expected}: {labels:?}"
            );
        }
    }
}
