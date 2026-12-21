//! Native file and folder selection. Only the owning form applies the answer.
use canexus_core::project_path::ProjectPathContext;
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use craft_dialogs::{Answer, Dialogs, FileDialog, Wake};
use eframe::egui;
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

type Reply = mpsc::Sender<Answer>;
type Requests = Vec<(FileDialog, Reply)>;

fn requests_id() -> egui::Id {
    egui::Id::unique("studio-native-dialogs")
}

/// All panels share one queue owned by the app and its native window.
#[derive(Default)]
pub(crate) struct NativeDialogs(Option<Dialogs<Reply>>);

impl NativeDialogs {
    pub(crate) fn poll(&mut self) {
        if let Some(dialogs) = &mut self.0 {
            for (reply, answer) in dialogs.take_answers() {
                let _ = reply.send(answer);
            }
        }
    }

    pub(crate) fn show(&mut self, ctx: &egui::Context, frame: Option<&eframe::Frame>) {
        let requests = ctx.data_mut(|data| data.remove_temp::<Requests>(requests_id()));
        if self.0.is_none() && requests.is_none() {
            return;
        }
        let dialogs = self.0.get_or_insert_with(|| {
            let ctx = ctx.clone();
            Dialogs::new(Wake::new(move || ctx.request_repaint()))
        });
        for (dialog, reply) in requests.into_iter().flatten() {
            dialogs.ask(dialog, reply);
        }
        dialogs.show_pending(frame);
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FileFilter {
    /// Allowed extensions without the dot, matched case-insensitively.
    pub(crate) extensions: &'static [&'static str],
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

/// Converts a chosen file into the slash-separated path relative to
/// `project_dir`. Files outside the project folder get leading `..`
/// components (DEV-DEC-052); files on another drive or with names a project
/// resource cannot express are rejected with a user-facing message.
pub(crate) fn project_relative(project_dir: &Path, file: &Path) -> Result<String, String> {
    // A native Windows dialog can return a drive or UNC path while the
    // canonical project directory has the extended-length prefix.
    #[cfg(windows)]
    let (project_dir, file) = {
        let normalize = |p: &Path| {
            p.to_str()
                .map(crate::project_start::display_path)
                .map(PathBuf::from)
                .unwrap_or_else(|| p.to_owned())
        };
        (normalize(project_dir), normalize(file))
    };
    #[cfg(windows)]
    let project_dir = project_dir.as_path();
    let base: Vec<_> = project_dir.components().collect();
    let target: Vec<_> = file.components().collect();
    let shared = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    // Different Windows drive or UNC share: no relative path exists.
    if shared == 0 {
        return Err("The file must be on the same drive as the project folder.".into());
    }
    let mut parts = vec![".."; base.len() - shared];
    for component in &target[shared..] {
        match component {
            std::path::Component::Normal(part) => parts.push(
                part.to_str()
                    .ok_or_else(|| "The file name is not valid UTF-8.".to_owned())?,
            ),
            _ => return Err("The file path is not a plain file path.".into()),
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

#[derive(Default)]
pub(crate) struct FilePicker {
    pending: Option<mpsc::Receiver<Answer>>,
    anchor: Option<PathBuf>,
    filter: Option<FileFilter>,
    error: Option<String>,
}

impl FilePicker {
    pub(crate) fn open(
        &mut self,
        ui: &egui::Ui,
        title: &str,
        filter: FileFilter,
        field: &str,
        anchor: Option<&Path>,
    ) {
        let dialog = FileDialog::open().title(title).filter(
            filter.extensions.join(", ").to_uppercase(),
            filter.extensions,
        );
        self.start(ui, dialog, field, anchor, Some(filter));
    }

    pub(crate) fn save(&mut self, ui: &egui::Ui, title: &str, ext: &str, field: &str) {
        self.start(
            ui,
            FileDialog::save()
                .title(title)
                .filter(ext.to_uppercase(), &[ext]),
            field,
            None,
            None,
        );
    }

    pub(crate) fn folder(&mut self, ui: &egui::Ui, title: &str, field: &str) {
        self.start(ui, FileDialog::folder().title(title), field, None, None);
    }

    /// Fill a path field without starting the operation that uses it.
    pub(crate) fn browse(
        &mut self,
        ui: &mut egui::Ui,
        field: &mut String,
        title: &str,
        dialog: impl FnOnce() -> FileDialog,
    ) -> bool {
        if browse_button(ui, title) {
            self.start(ui, dialog().title(title), field, None, None);
        }
        if let Some(path) = self.ui(ui) {
            *field = crate::project_start::display_path(&path.display().to_string());
            return true;
        }
        false
    }

    fn start(
        &mut self,
        ui: &egui::Ui,
        mut dialog: FileDialog,
        field: &str,
        anchor: Option<&Path>,
        filter: Option<FileFilter>,
    ) {
        if self.pending.is_some() {
            return;
        }
        self.error = None;
        self.anchor = anchor.map(Path::to_owned);
        self.filter = filter;
        let path = anchor.unwrap_or(Path::new("")).join(field.trim());
        if dialog.kind == craft_dialogs::Kind::Save {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                dialog = dialog.file_name(name);
            }
        }
        let directory = if !field.trim().is_empty()
            && (dialog.kind != craft_dialogs::Kind::Folder
                || path.file_name().is_some_and(|s| s == "canexus.toml"))
        {
            path.parent()
        } else {
            Some(path.as_path())
        };
        if let Some(dir) = directory.filter(|d| d.is_absolute()) {
            dialog = dialog.directory(dir);
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        ui.ctx().data_mut(|data| {
            data.get_temp_mut_or_default::<Requests>(requests_id())
                .push((dialog, tx))
        });
    }

    pub(crate) fn selected_file(&self) -> bool {
        self.filter.is_some()
    }

    pub(crate) fn anchor(&self) -> Option<&Path> {
        self.anchor.as_deref()
    }

    fn poll(&mut self) -> Option<PathBuf> {
        let answer = match self.pending.as_ref()?.try_recv() {
            Ok(answer) => answer,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Answer::Unavailable("Dialog closed unexpectedly".into())
            }
        };
        self.pending = None;
        match answer {
            Answer::Saved { path, .. } => Some(path),
            Answer::Paths(mut paths) => {
                let path = paths.pop()?;
                if let Some(filter) = self.filter.filter(|f| !f.accepts(&path)) {
                    self.error = Some(format!(
                        "Choose a file of type {}.",
                        filter.extensions.join(", ")
                    ));
                    return None;
                }
                Some(path)
            }
            Answer::Unavailable(error) => {
                self.error = Some(error);
                None
            }
            _ => None,
        }
    }

    pub(crate) fn ui(&mut self, ui: &mut egui::Ui) -> Option<PathBuf> {
        let path = self.poll();
        if let Some(error) = &self.error {
            ds::status(ui, StatusKind::Error, error);
        }
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    const DBC: FileFilter = FileFilter {
        extensions: &["dbc"],
    };

    #[test]
    fn craft_queue_routes_each_answer_to_its_own_form() {
        use craft_dialogs::{Kind, Request};
        let ctx = egui::Context::default();
        let mut dialogs = Dialogs::new(Wake::none());
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_owned();
        dialogs.set_override(Some(Box::new(move |request| {
            let Request::File(dialog) = request else {
                return Answer::Cancelled;
            };
            assert_eq!(dialog.directory.as_ref(), Some(&dir));
            match dialog.kind {
                Kind::Open { multiple: false } => Answer::Paths(vec![dir.join("bus.dbc")]),
                Kind::Folder => Answer::Paths(vec![dir.clone()]),
                Kind::Save => {
                    assert_eq!(dialog.file_name.as_deref(), Some("list.toml"));
                    Answer::Saved {
                        path: dir.join("list.toml"),
                        filter: None,
                    }
                }
                _ => Answer::Cancelled,
            }
        })));
        let mut native = NativeDialogs(Some(dialogs));
        let mut file = FilePicker::default();
        let mut folder = FilePicker::default();
        let mut save = FilePicker::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            file.open(ui, "DBC", DBC, "old.dbc", Some(root.path()));
            folder.folder(
                ui,
                "Project",
                root.path().join("canexus.toml").to_str().unwrap(),
            );
            save.save(
                ui,
                "Send list",
                "toml",
                root.path().join("list.toml").to_str().unwrap(),
            );
        });
        output.textures_delta.clear();
        native.show(&ctx, None);
        native.poll();
        assert_eq!(folder.poll().as_deref(), Some(root.path()));
        assert_eq!(file.poll(), Some(root.path().join("bus.dbc")));
        assert_eq!(save.poll(), Some(root.path().join("list.toml")));
        assert!(file.poll().is_none());
    }

    #[test]
    fn native_answers_preserve_cancel_errors_and_folder_selection() {
        let mut picker = FilePicker::default();
        for (filter, answer, expected, error) in [
            (Some(DBC), Answer::Cancelled, None, false),
            (
                None,
                Answer::Saved {
                    path: "out.csv".into(),
                    filter: None,
                },
                Some("out.csv"),
                false,
            ),
            (
                Some(DBC),
                Answer::Paths(vec!["x.DBC".into()]),
                Some("x.DBC"),
                false,
            ),
            (Some(DBC), Answer::Paths(vec!["x.py".into()]), None, true),
            (
                None,
                Answer::Paths(vec!["segments".into()]),
                Some("segments"),
                false,
            ),
            (
                None,
                Answer::Unavailable("portal unavailable".into()),
                None,
                true,
            ),
        ] {
            let (tx, rx) = mpsc::channel();
            picker.pending = Some(rx);
            picker.error = None;
            picker.filter = filter;
            tx.send(answer).unwrap();
            assert_eq!(picker.poll(), expected.map(PathBuf::from));
            assert_eq!(picker.error.is_some(), error);
            assert!(picker.pending.is_none());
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
    fn project_relative_climbs_out_of_the_project_folder_with_parent_components() {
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
        let parent = project.parent().unwrap();
        assert_eq!(
            project_relative(&project, &parent.join("build").join("ecu.elf")).unwrap(),
            "../build/ecu.elf"
        );
        #[cfg(unix)]
        {
            let depth = project.components().count() - 1;
            assert_eq!(
                project_relative(&project, Path::new("/elsewhere/t.py")).unwrap(),
                "../".repeat(depth) + "elsewhere/t.py"
            );
        }
        // No relative path exists to another drive.
        #[cfg(windows)]
        {
            let drive = crate::project_start::display_path(project.to_str().unwrap())
                .chars()
                .next()
                .unwrap()
                .to_ascii_uppercase();
            let other = if drive == 'Z' { 'Y' } else { 'Z' };
            let path = std::path::PathBuf::from(format!("{other}:\\elsewhere\\t.py"));
            assert!(project_relative(&project, &path).is_err());
        }
        assert!(project_relative(&project, &project).is_err());
        assert!(project_relative(&project, &project.join("bad:name.py")).is_err());
    }
}
