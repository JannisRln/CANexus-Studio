//! Panel-local parameter catalog. Selection prepares a read, never a send.
use super::{
    components, egui, odx, ButtonKind, Diagnostics, FormState, Mode, Outcome, Service, StatusKind,
};
use crate::file_picker::{FileFilter, FilePicker};
use std::thread::JoinHandle;

#[derive(Default)]
pub(super) struct Browser {
    pub open: bool,
    pub(super) pending: Option<odx::Parameter>,
    pub(super) results: std::collections::BTreeMap<u64, Decoded>,
    picker: FilePicker,
    pub(super) path: Option<std::path::PathBuf>,
    opening: Option<std::path::PathBuf>,
    loading: Option<JoinHandle<Result<odx::Catalog, String>>>,
    pub(super) catalog: odx::Catalog,
    pub(super) revision: u64,
    pub(super) ecu: String,
    error: Option<String>,
    search: String,
    pub(super) selected: Option<usize>,
    matches: Vec<usize>,
}

pub(super) struct Decoded {
    title: String,
    values: Result<Vec<String>, &'static str>,
}

impl Browser {
    pub(super) fn binding(&self, mode: Mode, form: &FormState) -> Option<odx::Parameter> {
        let row = self.catalog.rows.get(self.selected?)?;
        (mode == Mode::Form
            && form.service == Service::ReadDid
            && form.did.eq_ignore_ascii_case(&format!("{:04X}", row.did)))
        .then(|| row.clone())
    }

    pub(super) fn complete(&mut self, number: u64, controller: &Diagnostics) {
        let parameter = self.pending.take();
        self.record(number, parameter, controller);
    }

    pub(super) fn record(
        &mut self,
        number: u64,
        parameter: Option<odx::Parameter>,
        controller: &Diagnostics,
    ) {
        let Some(row) = parameter else {
            return;
        };
        let history = controller.history();
        let Some(entry) = history.iter().find(|e| e.number == number) else {
            return;
        };
        let [hi, lo] = row.did.to_be_bytes();
        if !matches!(entry.outcome, Outcome::Positive(_)) || entry.request_bytes != [0x22, hi, lo] {
            return;
        }
        let values = entry
            .response_bytes
            .strip_prefix(&[0x62, hi, lo])
            .ok_or("Response does not echo the requested DID")
            .and_then(|data| row.layout.and_then(|layout| layout.decode(data)));
        self.results
            .retain(|n, _| history.front().is_some_and(|e| *n >= e.number));
        self.results.insert(
            number,
            Decoded {
                title: format!("{} · {}", row.name, row.source),
                values,
            },
        );
    }

    pub(super) fn result(&self, ui: &mut egui::Ui, number: u64) {
        let Some(decoded) = self.results.get(&number) else {
            return;
        };
        ui.strong(&decoded.title);
        match &decoded.values {
            Ok(values) => {
                for line in values {
                    ui.monospace(line);
                }
            }
            Err(reason) => {
                components::status(
                    ui,
                    StatusKind::Warning,
                    &format!("ODX · raw response only · {reason}"),
                );
            }
        }
    }

    fn filter(&mut self) {
        self.matches = self.find(&self.search);
    }

    pub(super) fn find(&self, search: &str) -> Vec<usize> {
        let term = search.trim().to_lowercase();
        self.catalog
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                let mut text =
                    format!("0x{:04X} {} {}", row.did, row.name, row.source).to_lowercase();
                if let Ok(layout) = &row.layout {
                    for field in layout.names() {
                        text.push(' ');
                        text.push_str(&field.to_lowercase());
                    }
                }
                term.split_whitespace()
                    .all(|word| text.contains(word))
                    .then_some(i)
            })
            .collect()
    }

    fn finish(&mut self, result: Result<odx::Catalog, String>) {
        match result {
            Ok(catalog) => {
                self.path = self.opening.take();
                self.revision = self.revision.wrapping_add(1);
                self.catalog = catalog;
                self.selected = None;
                self.error = None;
                self.search.clear();
                self.filter();
            }
            Err(error) => {
                self.opening = None;
                self.error = Some(error);
            }
        }
    }

    pub(super) fn select_unique(&mut self, did: u16) {
        let mut rows = self
            .catalog
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.did == did);
        let first = rows.next().map(|(i, _)| i);
        self.selected = first.filter(|_| rows.next().is_none());
    }

    pub(super) fn loading(&self) -> bool {
        self.loading.is_some()
    }

    pub(super) fn use_profile(
        &mut self,
        path: Option<std::path::PathBuf>,
        root: std::path::PathBuf,
    ) {
        self.opening = None;
        self.finish(Ok(odx::Catalog::default()));
        self.open = path.is_some();
        if let Some(path) = path {
            self.path = Some(path.clone());
            self.start(path, Some(root));
        }
    }

    fn start(&mut self, path: std::path::PathBuf, root: Option<std::path::PathBuf>) {
        self.error = None;
        self.opening = Some(path.clone());
        self.loading =
            match std::thread::Builder::new()
                .name("odx-import".into())
                .spawn(move || {
                    if let Some(root) = root {
                        let base = root.canonicalize().map_err(|e| e.to_string())?;
                        let file = path
                            .canonicalize()
                            .map_err(|e| format!("{} · {e}", path.display()))?;
                        if !file.starts_with(base) {
                            return Err("Catalog is outside the project".into());
                        }
                        return odx::load(&file);
                    }
                    odx::load(&path)
                }) {
                Ok(job) => Some(job),
                Err(error) => {
                    self.error = Some(error.to_string());
                    None
                }
            };
    }

    pub(super) fn poll(&mut self, ui: &mut egui::Ui) {
        if self.loading.as_ref().is_some_and(JoinHandle::is_finished) {
            let job = self.loading.take().expect("finished job");
            self.finish(
                job.join()
                    .unwrap_or_else(|_| Err("Import worker stopped".into())),
            );
        }
        if self.loading.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, service: Service, did: &str) -> Option<u16> {
        if let Some(path) = self.picker.ui(ui) {
            self.start(path, None);
        }
        if self.loading.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
            ui.spinner();
            ui.label("Reading diagnostic descriptions…");
            return None;
        }
        if !self.open {
            if let Some(row) = self.selected.and_then(|i| self.catalog.rows.get(i)) {
                if service == Service::ReadDid
                    && did.eq_ignore_ascii_case(&format!("{:04X}", row.did))
                {
                    ui.label(format!("{} · {}", row.name, row.source));
                    if let Err(reason) = row.layout {
                        components::note(ui, &format!("Raw response only · {reason}"));
                    }
                }
            }
            return None;
        }
        components::toolbar_group(ui, |ui| {
            if components::button(ui, ButtonKind::Quiet, "Open ODX-D or PDX…", true).clicked() {
                self.picker.open(
                    ui,
                    "Choose diagnostic descriptions",
                    FileFilter {
                        extensions: &["odx-d", "odx", "pdx"],
                    },
                    "",
                    None,
                );
            }
            if !self.catalog.rows.is_empty()
                && components::button(ui, ButtonKind::Quiet, "Unload", true).clicked()
            {
                self.finish(Ok(odx::Catalog::default()));
            }
        });
        if let Some(message) = &self.error {
            components::status(ui, StatusKind::Error, message);
            if !self.catalog.rows.is_empty() {
                ui.label("Previous catalog still loaded.");
            }
        }
        components::note(
            ui,
            "Fixed 0x22 reads only. Check the ECU and DID before sending.",
        );
        if self.catalog.rows.is_empty() {
            return None;
        }
        if self.catalog.skipped != 0 {
            components::tree_branch(
                ui,
                "odx-skip",
                &format!("{} services skipped · first examples", self.catalog.skipped),
                |ui| {
                    for warning in &self.catalog.warnings {
                        ui.label(warning);
                    }
                },
            );
        }
        if components::text_field(
            ui,
            "Find parameter",
            egui::TextEdit::singleline(&mut self.search)
                .hint_text("Name, DID or source")
                .char_limit(96)
                .desired_width(f32::INFINITY),
            false,
        )
        .changed()
        {
            self.filter();
        }
        ui.label(format!(
            "{} of {} parameters",
            self.matches.len(),
            self.catalog.rows.len()
        ));
        let mut choice = None;
        let height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .id_salt("odx-rows")
            .max_height(190.0)
            .show_rows(ui, height, self.matches.len(), |ui, range| {
                for position in range {
                    let i = self.matches[position];
                    let row = &self.catalog.rows[i];
                    let text = format!("{:04X}  {} · {}", row.did, row.name, row.source);
                    if ui
                        .add_sized(
                            [ui.available_width(), height],
                            egui::Button::selectable(self.selected == Some(i), &text).truncate(),
                        )
                        .on_hover_text(&text)
                        .clicked()
                    {
                        self.selected = Some(i);
                        self.open = false;
                        choice = Some(row.did);
                    }
                }
            });
        ui.separator();
        choice
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::FormState;

    #[test]
    fn search_and_failed_reload_keep_the_previous_catalog() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/demo-project/vehicle.odx-d");
        let mut browser = Browser::default();
        browser.finish(odx::load(&path));
        browser.search = "engine F190 vehicle".into();
        browser.filter();
        assert_eq!(browser.matches, [0]);
        browser.finish(Err("malformed file".into()));
        assert!(browser.error.is_some());
        assert_eq!(browser.catalog.rows[0].did, 0xf190);
        browser.search = "Other ECU".into();
        browser.filter();
        assert!(browser.matches.is_empty());
    }

    #[test]
    fn catalog_renders_without_sending_or_changing_the_editor() {
        use super::super::{design_system, DiagnosticsPanel, Snapshot};
        let ctx = egui::Context::default();
        design_system::legacy_host::configure_theme(&ctx);
        let mut panel = DiagnosticsPanel::default();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/demo-project/vehicle.odx-d");
        panel.parameters.finish(odx::load(&path));
        panel.parameters.open = true;
        panel.form.did = "F195".into();
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for width in [320.0, 1200.0] {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 900.0),
                    )),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| panel.show(ui, &Snapshot::default(), None));
                output.textures_delta.clear();
                assert_eq!(panel.form.did, "F195");
                assert!(panel.controller.history().is_empty());
                assert!(!panel.controller.allow_state_changing());
            }
        }
    }

    #[test]
    fn imported_read_cannot_retarget_pending_write() {
        let mut form = FormState {
            service: Service::WriteDid,
            write_did: "0100".into(),
            data: "01".into(),
            ..Default::default()
        };
        let write = form.build().unwrap();
        form.service = Service::ReadDid;
        form.did = "F195".into();
        assert_eq!(
            form.build().unwrap().encode(4095).unwrap(),
            [0x22, 0xf1, 0x95]
        );
        form.service = Service::WriteDid;
        assert_eq!(form.build().unwrap(), write);
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::*;
    #[test]
    fn results_remain_bound_to_original_exchange() {
        let mut panel = super::super::DiagnosticsPanel::default();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/demo-project/vehicle.odx-d");
        panel.parameters.finish(odx::load(&path));
        panel.parameters.selected = Some(0);
        panel.send(None);
        let first = panel.selected.unwrap();
        panel.mode = Mode::Raw;
        panel.raw = "22 F1 90".into();
        panel.send(None);
        panel.parameters.finish(Ok(odx::Catalog::default()));
        assert_eq!(panel.parameters.results.len(), 1);
        assert_eq!(
            panel.parameters.results[&first].values.as_ref().unwrap(),
            &["VIN · WCNX0DEMO00000001"]
        );
    }
}
