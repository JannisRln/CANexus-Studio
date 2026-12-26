//! egui rendering and command logic of the Send panel (DEV-012).
//!
//! The panel owns the editable frame list and talks to the transmit engine of
//! the running virtual capture through a [`TxLink`]. It never blocks: commands
//! go through a bounded queue and the status is a published snapshot.
//!
//! Row edits mark the job registry stale synchronously (see
//! [`SendPanel::mark_rows_edited`]). The only remaining window is inside one
//! row's widget code on the UI thread, between a widget mutating the row and
//! the bump right after that row is drawn: microseconds, bounded by one row.
//! Trigger starts in that window can still see the previous definition; the
//! post-draw comparison is the final safety net.
//!
//! Nothing is sent until the user arms transmission in this panel. The armed
//! flag is session state: it is not persisted, it is cleared whenever the
//! capture ends or restarts, and the engine refuses starts while disarmed even
//! if the UI were wrong (REQ-TX-007/008; authorization defaults are OPEN).

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use canexus_core::{
    can::CanFrame,
    transmit::{TxJobKind, TxTimestampKind},
};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, ChromeKind, StatusKind},
};
use eframe::egui;

mod generator;

use crate::{
    capture::{TxLink, TxSendError},
    dbc_library::DbcLibrary,
    diagnostics::hex,
    send_engine::{
        RowDefinition, RowId, RowState, RowStatus, TxCommand, TxStatus, TxTarget, LATE_TOLERANCE,
        VIRTUAL_CHANNELS,
    },
    send_list_file,
    send_model::{
        active_values, physical_to_raw_f64, preview, raw_to_physical, DbcBinding, FrameFormat,
        SendMode, SendRow, MAX_DATA_BYTES, MAX_DELAY_MS, MAX_PERIOD_MS, MAX_ROWS,
    },
    sequence_panel::SequencePanel,
};

/// Maximum DBC messages offered in the picker at once.
const PICKER_LIMIT: usize = 200;
/// Maximum TX log lines drawn.
const LOG_LINES: usize = 24;

/// First few diagnostics of a load, joined for the status line.
fn summarize(diagnostics: &[String]) -> String {
    const SHOWN: usize = 3;
    let mut text = diagnostics
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join(" | ");
    if diagnostics.len() > SHOWN {
        text.push_str(&format!(" | +{} more", diagnostics.len() - SHOWN));
    }
    text
}

/// What a row button asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RowAction {
    Send,
    Start,
    Stop,
    Duplicate,
    Delete,
}

/// State of the Send panel.
pub struct SendPanel {
    rows: Vec<SendRow>,
    /// Local editor selection; never part of a send-list or runtime identity.
    selected_row: Option<RowId>,
    next_id: RowId,
    armed: bool,
    /// Refused arms already applied (see `TxStatus::refused_arms`).
    seen_refused: u32,
    message: Option<String>,
    picker_filter: String,
    /// Path typed for the send list file buttons.
    list_path: String,
    picker: crate::file_picker::FilePicker,
    sequences: SequencePanel,
    generator: generator::GeneratorPanel,
    generator_open: bool,
    status: TxStatus,
    /// The rows as last published to the worker; any difference from the
    /// live rows is an unpublished edit.
    published_rows: Vec<SendRow>,
    /// Edit generation bumped synchronously by [`SendPanel::mark_rows_edited`]
    /// and not yet consumed by a publish.
    bumped_generation: Option<u64>,
    /// Rows and generation already built, waiting for a successful
    /// non-blocking `try_lock` (retry without rebuilding or re-bumping).
    pending: Option<PendingPublish>,
}

/// Already built registry contents of one edit generation.
struct PendingPublish {
    rows: BTreeMap<RowId, RowDefinition>,
    generation: u64,
    /// The live rows the map was built from.
    snapshot: Vec<SendRow>,
}

impl Default for SendPanel {
    fn default() -> Self {
        Self::new()
    }
}

impl SendPanel {
    /// Creates a panel with one example frame row; nothing is armed.
    #[must_use]
    pub fn new() -> Self {
        let mut panel = Self {
            rows: Vec::new(),
            selected_row: None,
            next_id: 1,
            armed: false,
            seen_refused: 0,
            message: None,
            picker_filter: String::new(),
            list_path: String::new(),
            picker: Default::default(),
            sequences: SequencePanel::new(),
            generator: generator::GeneratorPanel::default(),
            generator_open: false,
            status: TxStatus::default(),
            published_rows: Vec::new(),
            bumped_generation: None,
            pending: None,
        };
        panel.add_frame();
        panel
    }

    /// Whether the user armed transmission for the current session.
    #[cfg(test)]
    pub(crate) const fn is_armed(&self) -> bool {
        self.armed
    }

    /// Forgets the session: transmission is disarmed (REQ-TX-008).
    pub fn reset_session(&mut self) {
        self.armed = false;
        self.seen_refused = 0;
        self.status = TxStatus::default();
        self.sequences.reset_session();
        self.published_rows.clear();
        self.bumped_generation = None;
        self.pending = None;
    }

    /// Marks the Send rows as edited: bumps the registry's edit generation
    /// synchronously, so the capture worker refuses trigger starts from this
    /// moment on (fail-safe) instead of one draw pass later. Call it from
    /// every mutation site (widget change, add, delete, duplicate, DBC value
    /// edit) before the rest of the frame is drawn. Any built pending publish
    /// is dropped because it no longer matches the rows.
    ///
    /// During a continuous drag the registry stays stale and trigger starts
    /// stay refused, but [`Self::publish_jobs`] runs every frame, so the
    /// staleness ends at most one frame after the last change.
    pub fn mark_rows_edited(&mut self, link: Option<&TxLink>) {
        let Some(link) = link else { return };
        self.bumped_generation = Some(link.mark_rows_edited());
        self.pending = None;
    }

    /// Row ids and names, for the trigger form's TX action picker.
    #[must_use]
    pub fn row_names(&self) -> Vec<(RowId, String)> {
        self.rows
            .iter()
            .map(|row| (row.id, row.name.clone()))
            .collect()
    }

    /// Publishes the current row definitions to the capture worker so that
    /// trigger actions can start a row's job without a UI round trip.
    ///
    /// Call every frame, whether or not the panel is visible, and once more
    /// right after the panels were drawn so an edit is registered within the
    /// same pass. Rows are compared with the last published state; on any
    /// difference (add, edit, delete, reorder) the edit generation is bumped
    /// synchronously, which makes the worker refuse trigger starts until the
    /// new definitions are published, and the publish is retried every frame
    /// until the non-blocking `try_lock` succeeds. Nothing is built or
    /// published while the rows are unchanged. This never arms transmission.
    pub fn publish_jobs(&mut self, link: Option<&TxLink>) {
        let Some(link) = link else { return };
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.snapshot != self.rows)
        {
            // The rows changed again after the pending map was built.
            self.pending = None;
        }
        if self.pending.is_none() {
            if self.rows == self.published_rows && self.bumped_generation.is_none() {
                return;
            }
            // Safety net: an edit no mutation site reported bumps here.
            let generation = self
                .bumped_generation
                .take()
                .unwrap_or_else(|| link.mark_rows_edited());
            let rows: BTreeMap<RowId, RowDefinition> = self
                .rows
                .iter()
                .map(|row| {
                    (
                        row.id,
                        RowDefinition {
                            name: row.name.clone(),
                            job: row.build_job(),
                        },
                    )
                })
                .collect();
            self.pending = Some(PendingPublish {
                rows,
                generation,
                snapshot: self.rows.clone(),
            });
        }
        let published = self
            .pending
            .as_ref()
            .is_some_and(|pending| link.publish_jobs_at(pending.rows.clone(), pending.generation));
        if published {
            self.published_rows = self.rows.clone();
            self.pending = None;
        }
    }

    fn allocate_id(&mut self) -> RowId {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    /// Appends a literal frame row; returns its index.
    pub fn add_frame(&mut self) -> Option<usize> {
        if self.rows.len() >= MAX_ROWS {
            self.message = Some(format!("At most {MAX_ROWS} rows"));
            return None;
        }
        let id = self.allocate_id();
        self.rows.push(SendRow::new_frame(id));
        Some(self.rows.len() - 1)
    }

    /// Appends a row bound to a DBC message; returns its index.
    pub fn add_dbc(&mut self, binding: DbcBinding) -> Option<usize> {
        if self.rows.len() >= MAX_ROWS {
            self.message = Some(format!("At most {MAX_ROWS} rows"));
            return None;
        }
        let id = self.allocate_id();
        self.rows.push(SendRow::from_dbc(id, binding));
        Some(self.rows.len() - 1)
    }

    /// Duplicates a row below itself; returns the new index.
    pub fn duplicate(&mut self, index: usize) -> Option<usize> {
        if self.rows.len() >= MAX_ROWS {
            self.message = Some(format!("At most {MAX_ROWS} rows"));
            return None;
        }
        let id = self.allocate_id();
        let copy = self.rows.get(index)?.duplicate(id);
        self.rows.insert(index + 1, copy);
        Some(index + 1)
    }

    /// Removes a row and stops its job.
    pub fn delete(&mut self, index: usize, link: Option<&TxLink>) {
        if index >= self.rows.len() {
            return;
        }
        // Invalidate trigger lookups before queuing Stop. Keep the row if
        // the command was refused; a full queue requests the safety barrier.
        if let Some(link) = link {
            self.mark_rows_edited(Some(link));
            let id = self.rows[index].id;
            if !self.send(link, TxCommand::Stop(id)) {
                return;
            }
        }
        self.rows.remove(index);
    }

    /// Saves rows and sequences to `path` (DEV-012 send list file). Arming is
    /// never stored. The write is small, bounded and synchronous.
    pub fn save_list(&mut self, path: &Path) {
        self.message = Some(
            match send_list_file::save_file(path, &self.rows, self.sequences.drafts()) {
                Ok(bytes) => format!(
                    "Saved {} row(s) and {} sequence(s) ({bytes} bytes) to {}",
                    self.rows.len(),
                    self.sequences.drafts().len(),
                    path.display()
                ),
                Err(error) => format!("Save failed: {error}"),
            },
        );
    }

    /// Replaces rows and sequences only outside a measurement. A published
    /// idle snapshot cannot prove that the worker has no queued start.
    /// Loading never starts anything or changes authorization. Bad entries
    /// are skipped and reported; if nothing valid remains the list is kept.
    pub fn load_list(&mut self, path: &Path, link: Option<&TxLink>) {
        if link.is_some() {
            self.message =
                Some("Load refused: stop the measurement before replacing the list.".into());
            return;
        }
        if !self.status.active.is_empty() || self.sequences.any_active() {
            self.message = Some(
                "Load refused: jobs or sequences are running. Press Stop all first.".to_owned(),
            );
            return;
        }
        let loaded = match send_list_file::load_file(path, self.next_id, self.sequences.next_id()) {
            Ok(loaded) => loaded,
            Err(error) => {
                self.message = Some(format!("Load failed: {error}"));
                return;
            }
        };
        if loaded.rows.is_empty() && loaded.sequences.is_empty() && !loaded.diagnostics.is_empty() {
            self.message = Some(format!(
                "Nothing valid in the file; the current list was kept. {}",
                summarize(&loaded.diagnostics)
            ));
            return;
        }
        let next_row = loaded.rows.iter().map(|r| r.id).max().unwrap_or(0);
        self.next_id = self.next_id.max(next_row.saturating_add(1));
        let summary = format!(
            "Loaded {} row(s) and {} sequence(s)",
            loaded.rows.len(),
            loaded.sequences.len()
        );
        self.rows = loaded.rows;
        self.sequences.replace_drafts(loaded.sequences);
        self.mark_rows_edited(link);
        self.message = Some(if loaded.diagnostics.is_empty() {
            format!("{summary}. Nothing was started; arming is unchanged.")
        } else {
            format!("{summary}; skipped: {}", summarize(&loaded.diagnostics))
        });
    }

    fn send(&mut self, link: &TxLink, command: TxCommand) -> bool {
        let stopping = matches!(&command, TxCommand::Stop(_));
        match link.send(command) {
            Ok(()) => true,
            Err(TxSendError::QueueFull) if stopping => {
                link.request_stop_all();
                self.message = Some("Command queue full; Stop all requested".into());
                false
            }
            Err(TxSendError::QueueFull) => {
                self.message = Some("Command queue is full; try again".into());
                false
            }
            Err(TxSendError::Closed) => {
                self.message = Some("Capture ended; transmission is unavailable".into());
                self.armed = false;
                false
            }
        }
    }

    /// Central stop (REQ-TX-007).
    pub fn stop_all(&mut self, link: Option<&TxLink>) {
        if let Some(link) = link {
            link.request_stop_all();
        }
    }

    /// Why the row cannot start now, if it cannot.
    #[must_use]
    pub fn start_blocker(&self, index: usize, link: Option<&TxLink>) -> Option<String> {
        let row = self.rows.get(index)?;
        if link.is_none() {
            return Some("Start the virtual capture first".into());
        }
        if let Some(link) = link {
            if let Some(reason) = link.target().channel_problem(row.channel) {
                return Some(reason);
            }
        }
        if !self.armed {
            return Some("Transmission unavailable; check measurement status".into());
        }
        row.build_job().err()
    }

    /// Starts a row's job (Send for one-shot rows, Start for cyclic rows).
    ///
    /// Nothing is queued unless transmission is armed and the row is valid.
    pub fn start_row(&mut self, index: usize, link: Option<&TxLink>) -> bool {
        if let Some(reason) = self.start_blocker(index, link) {
            self.message = Some(reason);
            return false;
        }
        let (Some(link), Some(row)) = (link, self.rows.get(index)) else {
            return false;
        };
        let (id, job) = match row.build_job() {
            Ok(job) => (row.id, job),
            Err(error) => {
                self.message = Some(error);
                return false;
            }
        };
        self.send(link, TxCommand::Start { row: id, job })
    }

    /// Stops a row's job.
    pub fn stop_row(&mut self, index: usize, link: Option<&TxLink>) {
        if let (Some(link), Some(row)) = (link, self.rows.get(index)) {
            let id = row.id;
            self.send(link, TxCommand::Stop(id));
        }
    }

    /// Re-encodes a running DBC row after its signal values changed
    /// (SignalDriven jobs update in place).
    pub fn push_signals(&mut self, index: usize, link: Option<&TxLink>) {
        let (Some(link), Some(row)) = (link, self.rows.get(index)) else {
            return;
        };
        let Some(binding) = &row.dbc else { return };
        let running = self
            .status
            .rows
            .get(&row.id)
            .is_some_and(|status| status.state == RowState::Running);
        if !running
            || row.mode != SendMode::Cyclic
            || self
                .status
                .active
                .iter()
                .any(|job| job.row == row.id && job.generator)
        {
            return;
        }
        let values = active_values(&binding.message, &binding.values);
        let command = TxCommand::SetSignals {
            row: row.id,
            values,
        };
        self.send(link, command);
    }

    /// Adopts a status snapshot (normally fetched from the link each frame).
    pub fn set_status(&mut self, status: TxStatus) {
        self.armed = status.armed && !status.disposed;
        if status.refused_arms != self.seen_refused {
            // Show a readiness refusal reported by the measurement worker.
            self.message = status.notice.clone();
        }
        self.seen_refused = status.refused_arms;
        self.sequences.set_status(&status);
        self.status = status;
    }

    fn row_name(&self, id: RowId) -> String {
        self.rows
            .iter()
            .find(|row| row.id == id)
            .map_or_else(|| format!("row {id}"), |row| row.name.clone())
    }

    /// Draws the panel.
    ///
    /// A widget mutates its row inside `row_ui`; the edit generation is bumped
    /// right after that row is drawn, before the next row and the rest of the
    /// frame. The sub-row window between mutation and bump is bounded by one
    /// row's widget code on the UI thread (microseconds) and is accepted.
    pub fn show(&mut self, ui: &mut egui::Ui, link: Option<&TxLink>, library: &DbcLibrary) {
        design_system::native_scope(ui, |ui| self.show_contents(ui, link, library));
    }

    fn show_contents(&mut self, ui: &mut egui::Ui, link: Option<&TxLink>, library: &DbcLibrary) {
        match link {
            Some(link) => self.set_status(link.status()),
            None => self.reset_session(),
        }
        if link.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        }
        self.controls(ui, link);
        ui.horizontal_wrapped(|ui| {
            use crate::toolbar_icons::ToolbarIcon;
            if components::icon_toggle_button(
                ui,
                !self.generator_open,
                ToolbarIcon::Table,
                "Send list",
                true,
            )
            .clicked()
            {
                self.generator_open = false;
            }
            if components::icon_toggle_button(
                ui,
                self.generator_open,
                ToolbarIcon::Pulse,
                "Signal generator",
                true,
            )
            .clicked()
            {
                self.generator.select_initial(self.selected_row);
                self.generator_open = true;
            }
            if self.generator_open {
                let before = self.rows.len();
                self.add_message_picker(ui, library);
                if self.rows.len() != before {
                    self.generator.select(self.selected_row);
                    self.mark_rows_edited(link);
                }
            }
        });
        ui.separator();
        if self.generator_open {
            egui::ScrollArea::vertical()
                .id_salt("generator-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let command = self.generator.show(
                        ui,
                        link,
                        library,
                        &self.rows,
                        self.armed,
                        &self.status,
                    );
                    if let (Some(link), Some(command)) = (link, command) {
                        self.send(link, command);
                    }
                    ui.separator();
                    self.active_jobs(ui);
                    self.event_log(ui);
                });
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("send-scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let before = (self.rows.len(), self.next_id);
                self.toolbar(ui, library, link);
                if before != (self.rows.len(), self.next_id) {
                    self.mark_rows_edited(link);
                }
                let mut action = self.message_table(ui, link);
                if let Some(index) = self
                    .selected_row
                    .and_then(|id| self.rows.iter().position(|row| row.id == id))
                {
                    let row_id = self.rows[index].id;
                    let before = self.rows[index].clone();
                    ui.push_id(row_id, |ui| {
                        if let Some(found) = self.row_ui(ui, index, link) {
                            // A stop from the overview wins over an editor action.
                            if action.is_none() {
                                action = Some((index, found));
                            }
                        }
                    });
                    if self.rows[index] != before {
                        self.mark_rows_edited(link);
                        if before.enabled && !self.rows[index].enabled {
                            action = Some((index, RowAction::Stop));
                        }
                    }
                }
                if let Some((index, action)) = action {
                    match action {
                        RowAction::Send | RowAction::Start => {
                            self.start_row(index, link);
                        }
                        RowAction::Stop => self.stop_row(index, link),
                        RowAction::Duplicate => {
                            if let Some(copy) = self.duplicate(index) {
                                self.selected_row = Some(self.rows[copy].id);
                                self.mark_rows_edited(link);
                            }
                        }
                        RowAction::Delete => {
                            self.delete(index, link);
                            self.mark_rows_edited(link);
                        }
                    }
                }
                ui.separator();
                self.sequences
                    .show(ui, link, &self.rows, self.armed, library);
                ui.separator();
                self.active_jobs(ui);
                self.event_log(ui);
            });
    }

    /// Renders draft frames and independently reported runtime status.
    /// The table never starts jobs; Stop uses the existing bounded command path.
    fn message_table(
        &mut self,
        ui: &mut egui::Ui,
        link: Option<&TxLink>,
    ) -> Option<(usize, RowAction)> {
        self.selected_row = selected_row(&self.rows, self.selected_row);
        let mut action = None;
        egui::ScrollArea::horizontal()
            .id_salt("send-message-table")
            .show(ui, |ui| {
                components::table(ui, "messages", true, |ui| {
                    for header in [
                        "Name",
                        "",
                        "Enabled",
                        "Channel",
                        "ID",
                        "Format",
                        "Cycle",
                        "DLC",
                        "Draft payload",
                        "Job status",
                    ] {
                        if matches!(header, "Cycle" | "DLC") {
                            components::table_right(ui, |ui| components::table_header(ui, header));
                        } else {
                            components::table_header(ui, header);
                        }
                    }
                    ui.end_row();
                    for (index, row) in self.rows.iter().enumerate() {
                        let frame = row.build_frame();
                        ui.push_id((row.id, "select"), |ui| {
                            let name = ui
                                .selectable_label(self.selected_row == Some(row.id), &row.name)
                                .accessible_name(format!("Edit message {}", row.name));
                            if name.clicked() {
                                self.selected_row = Some(row.id);
                            }
                            components::context_menu(&name, |ui| {
                                if ui
                                    .add(icon_button(ToolbarIcon::Copy, "Copy name"))
                                    .clicked()
                                {
                                    ui.ctx().copy_text(row.name.clone());
                                    ui.close();
                                }
                                if let Ok(frame) = &frame {
                                    if ui
                                        .add(icon_button(ToolbarIcon::Copy, "Copy CAN ID"))
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(format!("0x{:X}", frame.id().raw()));
                                        ui.close();
                                    }
                                    if ui
                                        .add(icon_button(ToolbarIcon::Copy, "Copy draft payload"))
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(hex(frame.data()));
                                        ui.close();
                                    }
                                }
                            });
                        });
                        let status = self.status.rows.get(&row.id);
                        ui.push_id((row.id, "stop"), |ui| {
                            let running =
                                status.is_some_and(|status| status.state == RowState::Running);
                            if components::stop_button(ui, "Stop", running, link.is_some())
                                .accessible_name(format!("Stop message {}", row.name))
                                .clicked()
                            {
                                action = Some((index, RowAction::Stop));
                            }
                        });
                        ui.label(if row.enabled { "Yes" } else { "No" });
                        ui.monospace(format!("CAN {}", row.channel + 1));
                        match &frame {
                            Ok(frame) => {
                                ui.monospace(format!(
                                    "0x{:X} {}",
                                    frame.id().raw(),
                                    if frame.id().is_extended() {
                                        "Ext"
                                    } else {
                                        "Std"
                                    }
                                ));
                            }
                            Err(_) => {
                                ui.monospace(&row.id_text);
                            }
                        }
                        ui.label(match (row.format, row.brs) {
                            (FrameFormat::Classic, _) => "CAN",
                            (FrameFormat::Fd, false) => "CAN FD",
                            (FrameFormat::Fd, true) => "CAN FD BRS",
                        });
                        if row.mode == SendMode::Cyclic {
                            components::table_number(ui, format!("{} ms", row.period_ms));
                        } else {
                            components::table_right(ui, |ui| ui.label("One-shot"));
                        }
                        match frame {
                            Ok(frame) => {
                                components::table_number(ui, frame.dlc().to_string());
                                ui.monospace(hex(frame.data()));
                            }
                            Err(error) => {
                                ui.label("—");
                                components::status(ui, StatusKind::Error, "Invalid frame")
                                    .on_hover_text(error);
                            }
                        }
                        if let Some(status) = status {
                            components::status(
                                ui,
                                row_status_kind(status.state),
                                &status_text(status),
                            );
                        } else {
                            components::status(ui, StatusKind::Neutral, "Not started");
                        }
                        ui.end_row();
                    }
                });
            });
        action
    }

    fn controls(&mut self, ui: &mut egui::Ui, link: Option<&TxLink>) {
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            let target = link.map(|link| link.target().clone());
            let can_arm = target.as_ref().is_some_and(TxTarget::can_arm);
            let stop = components::button(ui, ButtonKind::Destructive, "Stop all", link.is_some())
                .on_hover_text("Stops every transmit job; healthy channels remain ready");
            if stop.clicked() {
                self.stop_all(link);
            }
            let text = if link.is_none() {
                "Start a capture to transmit".to_owned()
            } else if !can_arm {
                "Listen-only capture: restart as Receive + Transmit to send".to_owned()
            } else if self.armed && self.status.armed {
                match &target {
                    Some(physical @ TxTarget::Physical { .. }) => format!(
                        "TX ready: requested frames go to the REAL bus via {} · {} active job(s)",
                        physical.describe(),
                        self.status.active.len()
                    ),
                    _ => format!(
                        "TX ready (virtual channels only) · {} active job(s)",
                        self.status.active.len()
                    ),
                }
            } else {
                "TX unavailable: check measurement status".to_owned()
            };
            let kind = if self.armed && self.status.armed {
                if target.as_ref().is_some_and(TxTarget::is_physical) {
                    StatusKind::Warning
                } else {
                    StatusKind::Success
                }
            } else {
                StatusKind::Neutral
            };
            components::status(ui, kind, &text);
        });
        if let Some(message) = self.message.as_ref().or(self.status.notice.as_ref()) {
            components::status(ui, StatusKind::Warning, message);
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, library: &DbcLibrary, link: Option<&TxLink>) {
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            if components::button(
                ui,
                ButtonKind::Primary,
                "Add frame",
                self.rows.len() < MAX_ROWS,
            )
            .clicked()
            {
                if let Some(index) = self.add_frame() {
                    self.selected_row = Some(self.rows[index].id);
                }
            }
            self.add_message_picker(ui, library);
        });
        self.list_file_row(ui, link);
    }

    fn add_message_picker(&mut self, ui: &mut egui::Ui, library: &DbcLibrary) {
        let mut chosen = None;
        egui::ComboBox::from_id_salt("send-dbc-picker")
            .selected_text("Add DBC message")
            .height(260.0)
            .show_ui(ui, |ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.picker_filter)
                        .hint_text("Filter messages")
                        .desired_width(180.0),
                );
                chosen = self.picker(ui, library);
            });
        if let Some(binding) = chosen {
            if let Some(index) = self.add_dbc(binding) {
                self.selected_row = Some(self.rows[index].id);
            }
        }
    }

    fn list_file_row(&mut self, ui: &mut egui::Ui, link: Option<&TxLink>) {
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.list_path)
                    .desired_width(220.0)
                    .hint_text("path/to/send-list.toml"),
            )
            .on_hover_text(
                "Standalone send list file (rows and sequences). Arming is never saved; \
                 loading never starts anything.",
            )
            .accessible_name("Send list file path");
            if crate::file_picker::browse_button(ui, "Choose existing send list") {
                self.picker.open(
                    ui,
                    "Choose send list",
                    crate::file_picker::FileFilter { extensions: &["toml"] },
                    &self.list_path,
                    None,
                );
            }
            if ui.add(icon_button(ToolbarIcon::Save, "Save as…")).clicked() {
                self.picker.save(ui, "Choose send list destination", "toml", &self.list_path);
            }
            if let Some(path) = self.picker.ui(ui) {
                self.list_path = path.display().to_string();
            }
            let has_path = !self.list_path.trim().is_empty();
            if ui
                .add_enabled(has_path, icon_button(ToolbarIcon::Save, "Save list"))
                .on_hover_text("Write rows and sequences to the file; an unreadable existing file is never overwritten")
                .accessible_name("Save send list to file")
                .clicked()
            {
                let path = PathBuf::from(self.list_path.trim());
                self.save_list(&path);
            }
            if ui
                .add_enabled(has_path && link.is_none(), icon_button(ToolbarIcon::Import, "Load list"))
                .on_hover_text("Replace rows and sequences outside a measurement")
                .on_disabled_hover_text("Stop the measurement before loading a send list")
                .accessible_name("Load send list from file")
                .clicked()
            {
                let path = PathBuf::from(self.list_path.trim());
                self.load_list(&path, link);
            }
        });
    }

    fn picker(&self, ui: &mut egui::Ui, library: &DbcLibrary) -> Option<DbcBinding> {
        let needle = self.picker_filter.trim().to_lowercase();
        let mut shown = 0_usize;
        let mut chosen = None;
        let mut any = false;
        for slot in library.slots().iter().filter(|slot| slot.enabled) {
            for message in slot.entry.messages.iter() {
                any = true;
                let label = format!(
                    "{} · {} (0x{:X})",
                    slot.entry.label,
                    message.message.name,
                    message.can_id.raw()
                );
                if !needle.is_empty() && !label.to_lowercase().contains(&needle) {
                    continue;
                }
                if shown >= PICKER_LIMIT {
                    ui.label(format!(
                        "More than {PICKER_LIMIT} matches; refine the filter"
                    ));
                    return chosen;
                }
                shown += 1;
                if ui.selectable_label(false, label).clicked() {
                    chosen = Some(DbcBinding::new(
                        slot.entry.label.clone(),
                        message.can_id,
                        std::sync::Arc::clone(&message.message),
                    ));
                }
            }
        }
        if !any {
            ui.label("Load a DBC in the Signals panel first");
        }
        chosen
    }

    fn row_ui(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        link: Option<&TxLink>,
    ) -> Option<RowAction> {
        let blocker = self.start_blocker(index, link);
        let status = self.status.rows.get(&self.rows[index].id).cloned();
        let mut action = None;
        let mut signals_changed = false;
        let channels = link.map_or_else(|| VIRTUAL_CHANNELS.to_vec(), |l| l.target().channels());
        let row = &mut self.rows[index];
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                components::checkbox(ui, &mut row.enabled, "On")
                    .on_hover_text("Disabled rows cannot send or start");
                ui.add(
                    egui::TextEdit::singleline(&mut row.name)
                        .desired_width(110.0)
                        .char_limit(48),
                )
                .on_hover_text("Name");
                egui::ComboBox::from_id_salt("channel")
                    .selected_text(format!("CAN {}", row.channel + 1))
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        for channel in channels.iter().copied() {
                            ui.selectable_value(
                                &mut row.channel,
                                channel,
                                format!("CAN {}", channel + 1),
                            );
                        }
                    });
                if row.dbc.is_none() {
                    ui.label("ID");
                    ui.add(
                        egui::TextEdit::singleline(&mut row.id_text)
                            .desired_width(70.0)
                            .char_limit(10)
                            .font(egui::TextStyle::Monospace),
                    )
                    .on_hover_text("Hexadecimal CAN identifier");
                    ui.checkbox(&mut row.extended, "Ext");
                } else if let Some(binding) = &row.dbc {
                    ui.label(format!(
                        "0x{:X}{} ({})",
                        binding.can_id.raw(),
                        if binding.can_id.is_extended() {
                            " ext"
                        } else {
                            ""
                        },
                        binding.source
                    ));
                }
                let mut format = row.format;
                egui::ComboBox::from_id_salt("format")
                    .selected_text(match format {
                        FrameFormat::Classic => "CAN",
                        FrameFormat::Fd => "CAN FD",
                    })
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut format, FrameFormat::Classic, "CAN");
                        ui.selectable_value(&mut format, FrameFormat::Fd, "CAN FD");
                    });
                if format != row.format {
                    row.set_format(format);
                }
                ui.add_enabled(
                    row.format == FrameFormat::Fd,
                    egui::Checkbox::new(&mut row.brs, "BRS"),
                );
            });
            ui.horizontal_wrapped(|ui| {
                if row.dbc.is_none() {
                    ui.label("Data");
                    ui.add(
                        egui::TextEdit::singleline(&mut row.data_text)
                            .desired_width(220.0)
                            .char_limit(MAX_DATA_BYTES * 3)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("hex bytes, e.g. 12 AB"),
                    );
                }
                match row.build_frame() {
                    Ok(frame) => {
                        if row.dbc.is_some() {
                            ui.monospace(hex(frame.data()));
                        }
                        ui.label(format!("DLC {} · {} B", frame.dlc(), frame.data_len()));
                    }
                    Err(error) => {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.selectable_value(&mut row.mode, SendMode::OneShot, "One-shot");
                ui.selectable_value(&mut row.mode, SendMode::Cyclic, "Cyclic");
                if row.mode == SendMode::Cyclic {
                    ui.label("Period");
                    ui.add(
                        egui::DragValue::new(&mut row.period_ms)
                            .range(1..=MAX_PERIOD_MS)
                            .suffix(" ms"),
                    );
                    ui.label("Delay");
                    ui.add(
                        egui::DragValue::new(&mut row.delay_ms)
                            .range(0..=MAX_DELAY_MS)
                            .suffix(" ms"),
                    );
                    ui.label("Count");
                    ui.add(egui::DragValue::new(&mut row.repetitions).custom_formatter(
                        |value, _| {
                            if value == 0.0 {
                                "unlimited".to_owned()
                            } else {
                                format!("{value}")
                            }
                        },
                    ));
                }
            });
            ui.horizontal_wrapped(|ui| {
                let running = status
                    .as_ref()
                    .is_some_and(|status| status.state == RowState::Running);
                let startable = blocker.is_none();
                let label = if row.mode == SendMode::OneShot {
                    "Send"
                } else {
                    "Start"
                };
                let mut button =
                    components::button(ui, ButtonKind::Primary, label, startable && !running);
                if let Some(reason) = &blocker {
                    button = button.on_disabled_hover_text(reason);
                }
                if button.clicked() {
                    action = Some(if row.mode == SendMode::OneShot {
                        RowAction::Send
                    } else {
                        RowAction::Start
                    });
                }
                if components::stop_button(ui, "Stop", running, link.is_some()).clicked() {
                    action = Some(RowAction::Stop);
                }
                if components::button(ui, ButtonKind::Secondary, "Duplicate", true).clicked() {
                    action = Some(RowAction::Duplicate);
                }
                if components::button(ui, ButtonKind::Secondary, "Delete", true).clicked() {
                    action = Some(RowAction::Delete);
                }
                if let Some(status) = &status {
                    components::status(ui, row_status_kind(status.state), &status_text(status));
                }
            });
            if let Some(error) = status.as_ref().and_then(|status| status.error.as_ref()) {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            let format = row.flags();
            if let Some(binding) = &mut row.dbc {
                signals_changed = signal_editor(ui, binding, format);
            }
        });
        if signals_changed {
            self.push_signals(index, link);
        }
        action
    }

    fn active_jobs(&self, ui: &mut egui::Ui) {
        ui.strong(format!("Active jobs ({})", self.status.active.len()));
        if self.status.active.is_empty() {
            ui.label("None");
        }
        let names: HashMap<RowId, String> = self
            .status
            .active
            .iter()
            .map(|job| (job.row, self.row_name(job.row)))
            .collect();
        for job in &self.status.active {
            let row = self.status.rows.get(&job.row);
            let kind = match job.kind {
                TxJobKind::OneShot => "one-shot",
                TxJobKind::Cyclic if job.generator => "generator",
                TxJobKind::Cyclic => "cyclic",
                TxJobKind::Sequence => "sequence",
                TxJobKind::SignalDriven => "signal-driven",
            };
            let timing = if job.paused
                || (!job.signals.is_empty()
                    && job.signals.iter().all(|s| {
                        s.state != canexus_core::transmit::generator::SignalState::Running
                    })) {
                "paused".to_owned()
            } else {
                format!("next in {:.0} ms", job.next_due.as_secs_f64() * 1e3)
            };
            ui.label(format!(
                "{} · {kind} · {} frames · {timing}{}",
                names.get(&job.row).map_or("?", String::as_str),
                job.frames_requested,
                row.map_or_else(String::new, |row| format!(
                    " · late {} · missed {} · failed {}",
                    row.late, row.missed, row.failed
                ))
            ));
        }
        let totals = self.status.totals;
        ui.label(format!(
            "Totals: requested {} · late (> {} ms) {} · skipped slots {} · failed {} · cancelled {} · events dropped {}",
            totals.requested,
            LATE_TOLERANCE.as_millis(),
            totals.late,
            totals.missed_slots,
            totals.failed,
            totals.cancelled,
            totals.events_dropped
        ));
    }

    fn event_log(&self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("TX events")
            .id_salt("send-log")
            .show(ui, |ui| {
                ui.label(
                    "Request times are scheduler times, not proof of transmission. \
                     Confirmed times come from the virtual adapter (synthetic clock).",
                );
                for entry in self.status.log.iter().rev().take(LOG_LINES) {
                    let kind = match entry.timestamp {
                        TxTimestampKind::Request => "request time".to_owned(),
                        TxTimestampKind::Confirmation(origin) => {
                            format!("confirmed ({origin:?})")
                        }
                        TxTimestampKind::Report => "report".to_owned(),
                    };
                    let who = entry
                        .row
                        .map_or_else(String::new, |row| format!("{} · ", self.row_name(row)));
                    ui.monospace(format!(
                        "{:>10.3} ms [{kind}] {who}{}",
                        entry.at.as_secs_f64() * 1e3,
                        entry.text
                    ));
                }
            });
    }
}

/// Retains selection by stable row identity, falling back only when it disappears.
fn selected_row(rows: &[SendRow], selected: Option<RowId>) -> Option<RowId> {
    selected
        .filter(|id| rows.iter().any(|row| row.id == *id))
        .or_else(|| rows.first().map(|row| row.id))
}

fn row_status_kind(state: RowState) -> StatusKind {
    match state {
        RowState::Idle | RowState::Stopped => StatusKind::Neutral,
        RowState::Running | RowState::Completed => StatusKind::Success,
        RowState::Rejected => StatusKind::Error,
    }
}

fn status_text(status: &RowStatus) -> String {
    let state = match status.state {
        RowState::Idle => "idle",
        RowState::Running => "running",
        RowState::Completed => "completed",
        RowState::Stopped => "stopped",
        RowState::Rejected => "rejected",
    };
    format!(
        "{state} · confirmed {}/{} · late {} · failed {}",
        status.confirmed, status.requested, status.late, status.failed
    )
}

/// Edits the signal values of a DBC row; returns whether any value changed.
fn signal_editor(
    ui: &mut egui::Ui,
    binding: &mut DbcBinding,
    flags: canexus_core::can::CanFrameFlags,
) -> bool {
    let mut changed = false;
    let before = preview(binding, flags);
    egui::CollapsingHeader::new(format!("Signals of {}", binding.message.name))
        .id_salt("signals")
        .default_open(true)
        .show(ui, |ui| {
            ui.checkbox(&mut binding.raw_entry, "Edit raw values");
            let mut inactive = 0;
            let message = std::sync::Arc::clone(&binding.message);
            for (index, signal) in message.signals.iter().enumerate() {
                let item = &before.signals[index];
                if !item.active {
                    inactive += 1;
                    continue;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label(&signal.name);
                    let Some((_, physical)) = binding.values.get_mut(index) else {
                        return;
                    };
                    let edit = if binding.raw_entry {
                        let mut raw = physical_to_raw_f64(signal, *physical).unwrap_or(0.0);
                        let response = ui.add(egui::DragValue::new(&mut raw).speed(1.0));
                        if response.changed() {
                            *physical = raw_to_physical(signal, raw);
                        }
                        response.changed()
                    } else {
                        let response = ui.add(
                            egui::DragValue::new(physical)
                                .speed(0.1)
                                .max_decimals(6)
                                .suffix(if signal.unit.is_empty() {
                                    String::new()
                                } else {
                                    format!(" {}", signal.unit)
                                }),
                        );
                        response.changed()
                    };
                    changed |= edit;
                    if let Some(raw) = &item.raw {
                        ui.weak(format!("raw {raw}"));
                    }
                    if let Some(label) = &item.label {
                        ui.weak(format!("= {label}"));
                    }
                    if let Some(warning) = &item.range_warning {
                        ui.colored_label(ui.visuals().warn_fg_color, warning);
                    }
                    if let Some(error) = &item.error {
                        ui.colored_label(ui.visuals().error_fg_color, error);
                    }
                });
            }
            if inactive > 0 {
                ui.weak(format!(
                    "{inactive} signal(s) hidden: not selected by the multiplexor value"
                ));
            }
        });
    // Show the result of the edit made in this very frame.
    let after = if changed {
        preview(binding, flags)
    } else {
        before
    };
    match &after.frame {
        Ok(frame) => payload_line(ui, frame),
        Err(error) => {
            ui.colored_label(
                ui.visuals().error_fg_color,
                format!("Cannot encode: {error}"),
            );
        }
    }
    for warning in &after.round_trip {
        ui.colored_label(ui.visuals().warn_fg_color, warning);
    }
    changed
}

fn payload_line(ui: &mut egui::Ui, frame: &CanFrame) {
    ui.monospace(format!(
        "Payload ({} bytes, DLC {}, id 0x{:X}): {}",
        frame.data_len(),
        frame.dlc(),
        frame.id().raw(),
        hex(frame.data())
    ));
}

#[cfg(test)]
mod tests {
    #[test]
    fn message_selection_survives_reordering_and_deleted_rows() {
        let mut panel = super::SendPanel::new();
        panel.add_frame();
        let first = panel.rows[0].id;
        let second = panel.rows[1].id;
        assert_eq!(super::selected_row(&panel.rows, Some(second)), Some(second));
        panel.rows.swap(0, 1);
        assert_eq!(super::selected_row(&panel.rows, Some(second)), Some(second));
        panel.rows.remove(0);
        assert_eq!(super::selected_row(&panel.rows, Some(second)), Some(first));
        panel.rows.clear();
        assert_eq!(super::selected_row(&panel.rows, Some(second)), None);
    }

    use super::*;
    use crate::{
        dbc_library::{import_text, ChannelScope, DEMO_DBC},
        send_engine::{RowJob, Schedule},
    };
    use std::sync::mpsc::Receiver;

    fn queued(receiver: &Receiver<TxCommand>) -> Vec<TxCommand> {
        receiver.try_iter().collect()
    }

    fn demo_library() -> DbcLibrary {
        let mut library = DbcLibrary::default();
        let entry =
            import_text(library.allocate_id(), "demo".into(), None, DEMO_DBC, false).unwrap();
        library.add(entry, ChannelScope::All).unwrap();
        library
    }

    fn binding(library: &DbcLibrary, name: &str) -> DbcBinding {
        let entry = &library.slots()[0].entry;
        let message = entry
            .messages
            .iter()
            .find(|m| m.message.name == name)
            .unwrap();
        DbcBinding::new(
            entry.label.clone(),
            message.can_id,
            std::sync::Arc::clone(&message.message),
        )
    }

    #[test]
    fn a_readiness_refusal_shows_the_reason() {
        let mut panel = SendPanel::new();
        assert!(!panel.armed);
        panel.set_status(TxStatus {
            refused_arms: 1,
            notice: Some("listen-only".into()),
            ..TxStatus::default()
        });
        assert!(!panel.armed);
        assert_eq!(panel.message.as_deref(), Some("listen-only"));
    }

    #[test]
    fn only_a_ready_measurement_allows_explicit_send() {
        let (link, receiver) = TxLink::detached();
        let mut panel = SendPanel::new();
        assert!(!panel.armed);
        assert!(!panel.start_row(0, Some(&link)));
        assert_eq!(
            panel.message.as_deref(),
            Some("Transmission unavailable; check measurement status")
        );
        assert!(queued(&receiver).is_empty());
        assert!(!panel.start_row(0, None));
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        assert!(panel.armed);
        assert!(
            queued(&receiver).is_empty(),
            "readiness itself queues nothing"
        );
        assert!(panel.start_row(0, Some(&link)));
        let commands = queued(&receiver);
        let TxCommand::Start { row, job } = &commands[0] else {
            panic!("expected a start command");
        };
        assert_eq!(*row, panel.rows[0].id);
        let RowJob::Frame {
            frame, schedule, ..
        } = job
        else {
            panic!("expected a literal frame");
        };
        assert_eq!(frame.id().raw(), 0x123);
        assert_eq!(frame.data(), &[0, 0]);
        assert_eq!(*schedule, Schedule::OneShot);
    }

    #[test]
    fn a_new_session_or_ended_capture_disarms_without_persisting() {
        let (link, receiver) = TxLink::detached();
        let mut panel = SendPanel::new();
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        assert!(panel.armed);
        panel.reset_session();
        assert!(!panel.armed);
        assert!(!panel.start_row(0, Some(&link)));
        assert!(queued(&receiver).is_empty());
        // Arming is not part of any saved state: the panel has no serializer
        // and a freshly created panel is disarmed.
        assert!(!SendPanel::new().armed);
    }

    #[test]
    fn invalid_rows_cannot_start_and_report_why() {
        let (link, receiver) = TxLink::detached();
        let mut panel = SendPanel::new();
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        panel.rows[0].data_text = "12 zz".into();
        assert!(panel
            .start_blocker(0, Some(&link))
            .unwrap()
            .contains("hexadecimal"));
        assert!(!panel.start_row(0, Some(&link)));
        panel.rows[0].data_text = "12 34".into();
        panel.rows[0].enabled = false;
        assert!(!panel.start_row(0, Some(&link)));
        assert!(queued(&receiver).is_empty());
    }

    #[test]
    fn stop_all_stop_row_and_delete_send_commands() {
        let (link, receiver) = TxLink::detached();
        let mut panel = SendPanel::new();
        let second = panel.duplicate(0).unwrap();
        assert_eq!(panel.rows.len(), 2);
        assert_ne!(panel.rows[0].id, panel.rows[second].id);
        panel.stop_all(Some(&link));
        assert_eq!(link.pending_safety(), 1);
        panel.stop_row(1, Some(&link));
        let id = panel.rows[1].id;
        panel.delete(1, Some(&link));
        assert_eq!(panel.rows.len(), 1);
        let commands = queued(&receiver);
        assert!(matches!(commands[0], TxCommand::Stop(row) if row == id));
        assert!(matches!(commands[1], TxCommand::Stop(row) if row == id));
        panel.stop_all(None);
        assert!(queued(&receiver).is_empty());
    }

    #[test]
    fn rows_are_bounded_and_full_command_queue_is_reported() {
        let mut panel = SendPanel::new();
        while panel.add_frame().is_some() {}
        assert_eq!(panel.rows.len(), MAX_ROWS);
        assert!(panel.duplicate(0).is_none());
        let (link, _receiver) = TxLink::detached();
        for _ in 0..200 {
            panel.stop_row(0, Some(&link));
        }
        assert_eq!(
            panel.message.as_deref(),
            Some("Command queue full; Stop all requested")
        );
        assert_eq!(link.pending_safety() & 1, 1);
        // A full queue never orphans a job: the row stays until Stop is queued.
        let before = panel.rows.len();
        panel.delete(0, Some(&link));
        assert_eq!(panel.rows.len(), before);
        // Stop all still gets through even with a full command queue.
        panel.stop_all(Some(&link));
        assert_eq!(link.pending_safety(), 1);
        let (closed, receiver) = TxLink::detached();
        drop(receiver);
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        assert!(!panel.start_row(0, Some(&closed)));
        assert!(!panel.armed);
    }

    #[test]
    fn dbc_rows_send_encoded_frames_and_update_running_jobs() {
        let library = demo_library();
        let (link, receiver) = TxLink::detached();
        let mut panel = SendPanel::new();
        let mut engine_binding = binding(&library, "EngineStatus");
        engine_binding.values[0].1 = 50.0;
        let index = panel.add_dbc(engine_binding).unwrap();
        panel.rows[index].mode = SendMode::Cyclic;
        panel.rows[index].period_ms = 20;
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        assert!(panel.start_row(index, Some(&link)));
        let id = panel.rows[index].id;
        let commands = queued(&receiver);
        let TxCommand::Start {
            job: RowJob::Dbc {
                values, id: can_id, ..
            },
            ..
        } = &commands[0]
        else {
            panic!("expected a DBC job");
        };
        assert_eq!(can_id.raw(), 291);
        assert_eq!(values[0], ("Throttle".to_owned(), 50.0));
        // An edit of a row that is not running queues nothing.
        panel.push_signals(index, Some(&link));
        assert!(queued(&receiver).is_empty());
        let mut status = TxStatus::default();
        status.rows.insert(
            id,
            RowStatus {
                state: RowState::Running,
                ..RowStatus::default()
            },
        );
        panel.set_status(status);
        panel.rows[index].dbc.as_mut().unwrap().values[0].1 = 25.0;
        panel.push_signals(index, Some(&link));
        let commands = queued(&receiver);
        let TxCommand::SetSignals { row, values } = &commands[0] else {
            panic!("expected a signal update");
        };
        assert_eq!(*row, id);
        assert_eq!(values[0], ("Throttle".to_owned(), 25.0));
    }

    #[test]
    fn panel_renders_empty_dbc_running_and_error_states() {
        let library = demo_library();
        let (link, _receiver) = TxLink::detached();
        let mut panel = SendPanel::new();
        let mut fd = binding(&library, "FdSensorBlock");
        fd.values[0].1 = 165.0;
        fd.values[1].1 = 25.0;
        panel.add_dbc(fd).unwrap();
        panel.add_dbc(binding(&library, "BrakeStatus")).unwrap();
        panel.rows[0].data_text = "bad".into();
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        let context = egui::Context::default();
        for link in [None, Some(&link), None] {
            for _ in 0..2 {
                let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_min_size(egui::vec2(420.0, 700.0));
                    panel.show(ui, link, &library);
                });
                output.textures_delta.clear();
            }
        }
        assert!(!panel.armed, "rendering without a link disarms the panel");
        let empty = DbcLibrary::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            panel.show(ui, None, &empty);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn an_edit_is_published_at_once_and_a_deleted_row_disappears() {
        let mut panel = SendPanel::new();
        let (link, _receiver) = TxLink::detached();
        panel.publish_jobs(Some(&link));
        let id = panel.rows[0].id;
        let first = link.registered_job(id).expect("row registered");
        let Ok(RowJob::Frame { frame, .. }) = first.job else {
            panic!("frame job expected");
        };
        assert_eq!(frame.data(), &[0, 0]);
        panel.rows[0].data_text = "AA BB".into();
        panel.publish_jobs(Some(&link));
        let Ok(RowJob::Frame { frame, .. }) = link.registered_job(id).unwrap().job else {
            panic!("frame job expected");
        };
        assert_eq!(frame.data(), &[0xAA, 0xBB], "the new definition is used");
        panel.rows.clear();
        panel.publish_jobs(Some(&link));
        assert!(link.registered_job(id).is_none());
    }

    #[test]
    fn marking_an_edit_bumps_the_generation_before_publish() {
        let mut panel = SendPanel::new();
        let (link, _receiver) = TxLink::detached();
        panel.publish_jobs(Some(&link));
        let settled = link.job_table().edit_generation();
        assert!(!link.job_table().is_stale());
        panel.rows[0].data_text = "01".into();
        panel.mark_rows_edited(Some(&link));
        assert_eq!(link.job_table().edit_generation(), settled + 1);
        assert!(link.job_table().is_stale(), "stale before any publish");
        panel.publish_jobs(Some(&link));
        assert_eq!(
            link.job_table().edit_generation(),
            settled + 1,
            "publish consumes the bumped generation"
        );
        assert!(!link.job_table().is_stale());
    }

    #[test]
    fn a_failed_try_lock_retries_without_a_second_bump() {
        let mut panel = SendPanel::new();
        let (link, _receiver) = TxLink::detached();
        panel.publish_jobs(Some(&link));
        let id = panel.rows[0].id;
        let settled = link.job_table().edit_generation();
        panel.rows[0].data_text = "AA".into();
        panel.mark_rows_edited(Some(&link));
        {
            let _reading = link.job_table().hold_lock();
            panel.publish_jobs(Some(&link));
            panel.publish_jobs(Some(&link));
            assert!(link.job_table().is_stale());
        }
        assert_eq!(link.job_table().edit_generation(), settled + 1);
        panel.publish_jobs(Some(&link));
        assert_eq!(link.job_table().edit_generation(), settled + 1);
        assert!(!link.job_table().is_stale());
        let Ok(RowJob::Frame { frame, .. }) = link.registered_job(id).unwrap().job else {
            panic!("frame job expected");
        };
        assert_eq!(frame.data(), &[0xAA]);
    }

    #[test]
    fn an_unreported_edit_is_caught_by_the_post_draw_comparison() {
        let mut panel = SendPanel::new();
        let (link, _receiver) = TxLink::detached();
        panel.publish_jobs(Some(&link));
        let settled = link.job_table().edit_generation();
        panel.rows[0].data_text = "CC".into();
        panel.publish_jobs(Some(&link));
        assert_eq!(link.job_table().edit_generation(), settled + 1);
        assert!(!link.job_table().is_stale());
    }

    #[test]
    fn an_edit_during_a_failed_lock_rebuilds_with_a_second_bump() {
        let mut panel = SendPanel::new();
        let (link, _receiver) = TxLink::detached();
        panel.publish_jobs(Some(&link));
        let id = panel.rows[0].id;
        let settled = link.job_table().edit_generation();
        panel.rows[0].data_text = "AA".into();
        panel.mark_rows_edited(Some(&link));
        {
            let _reading = link.job_table().hold_lock();
            panel.publish_jobs(Some(&link));
            panel.rows[0].data_text = "BB".into();
            panel.mark_rows_edited(Some(&link));
            panel.publish_jobs(Some(&link));
            assert!(link.job_table().is_stale());
        }
        panel.publish_jobs(Some(&link));
        assert_eq!(link.job_table().edit_generation(), settled + 2);
        assert!(!link.job_table().is_stale());
        let Ok(RowJob::Frame { frame, .. }) = link.registered_job(id).unwrap().job else {
            panic!("frame job expected");
        };
        assert_eq!(frame.data(), &[0xBB], "the latest rows are published");
    }
    #[test]
    fn list_files_round_trip_through_the_panel_and_never_restore_arming() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.toml");
        let mut panel = SendPanel::new();
        panel.rows[0].name = "First".into();
        panel.add_frame();
        panel.rows[1].name = "Second".into();
        panel.sequences.add_sequence();
        panel.sequences.sequences_mut_for_test()[0].steps =
            vec![crate::sequence_model::StepDraft::Send(
                crate::sequence_model::FrameSource::Row(Some(panel.rows[1].id)),
            )];
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        assert!(panel.is_armed());
        panel.save_list(&path);
        assert!(panel.message.as_deref().unwrap().starts_with("Saved 2 row"));

        let mut fresh = SendPanel::new();
        fresh.load_list(&path, None);
        assert!(!fresh.is_armed());
        assert_eq!(fresh.rows.len(), 2);
        assert_eq!(fresh.rows[1].name, "Second");
        let step = &fresh.sequences.drafts()[0].steps[0];
        assert_eq!(
            *step,
            crate::sequence_model::StepDraft::Send(crate::sequence_model::FrameSource::Row(Some(
                fresh.rows[1].id
            )))
        );
        // Loading outside the measurement leaves the panel idle.
        assert!(fresh.status.active.is_empty());
    }

    #[test]
    fn load_is_refused_even_before_a_queued_start_is_visible() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.toml");
        let (link, receiver) = TxLink::detached();
        let mut panel = SendPanel::new();
        panel.save_list(&path);
        panel.rows[0].name = "Edited".into();
        panel.set_status(TxStatus {
            armed: true,
            ..TxStatus::default()
        });
        assert!(panel.start_row(0, Some(&link)));
        assert!(panel.status.active.is_empty());
        let before = panel.rows.clone();
        panel.load_list(&path, Some(&link));
        assert_eq!(panel.rows, before);
        assert!(panel
            .message
            .as_deref()
            .unwrap()
            .contains("stop the measurement"));
        assert!(matches!(queued(&receiver)[..], [TxCommand::Start { .. }]));
    }

    #[test]
    fn load_is_refused_while_jobs_or_sequences_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.toml");
        let mut panel = SendPanel::new();
        panel.save_list(&path);
        panel.rows[0].name = "Changed".into();
        panel.status.active.push(crate::send_engine::ActiveRow {
            channel: 0,
            row: panel.rows[0].id,
            kind: TxJobKind::Cyclic,
            generator: false,
            signals: Vec::new(),
            id: 1,
            paused: false,
            frames_requested: 1,
            next_due: std::time::Duration::ZERO,
        });
        panel.load_list(&path, None);
        assert!(panel.message.as_deref().unwrap().contains("Stop all"));
        assert_eq!(panel.rows[0].name, "Changed");
        panel.status.active.clear();
        panel.sequences.set_running_for_test(7);
        panel.load_list(&path, None);
        assert!(panel.message.as_deref().unwrap().contains("Load refused"));
        assert_eq!(panel.rows[0].name, "Changed");
    }

    #[test]
    fn load_with_only_bad_entries_keeps_the_current_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        std::fs::write(
            &path,
            "format = \"canexus-send-list\"\nversion = 1\n[[row]]\nname = \"x\"\nid = \"ZZ\"\ndata = \"\"\n",
        )
        .unwrap();
        let mut panel = SendPanel::new();
        let before = panel.rows.clone();
        panel.load_list(&path, None);
        assert_eq!(panel.rows, before);
        assert!(panel.message.as_deref().unwrap().contains("kept"));
    }
}
