//! Sequences section of the Send panel (DEV-012, REQ-TX-001/004/007/009/010).
//!
//! The panel edits [`SequenceDraft`]s (session only; persistence is a
//! follow-up) and talks to the capture worker through the bounded, never
//! blocking [`TxLink`]. A start is a snapshot: the draft is converted to a core
//! definition on the UI thread and queued as one command. The worker enforces
//! authorization independently of this panel.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::collections::BTreeMap;

use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
use eframe::egui;

use crate::{
    capture::{TxLink, TxSendError},
    dbc_library::DbcLibrary,
    send_engine::{TxCommand, TxStatus, VIRTUAL_CHANNELS},
    send_model::{FrameFormat, SendRow},
    sequence_host::{SeqId, SeqLogEntry, SeqState, SeqStatus, FIRST_GENERATOR_RUN},
    sequence_model::{
        wait_leaf, FrameSource, SequenceDraft, StepDraft, StepKind, TimeoutDraft, Validation,
        MAX_DURATION_MS, MAX_SEQUENCES, MAX_STEPS,
    },
    trigger_model::{LeafDraft, LeafKind},
    trigger_panel::leaf_ui,
};

/// Maximum sequence event lines drawn.
const LOG_LINES: usize = 24;

/// What a sequence button asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SeqAction {
    Start,
    Stop,
    Delete,
}

/// What a step button asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StepAction {
    Up,
    Down,
    Remove,
}

/// State of the Sequences section.
#[derive(Default)]
pub struct SequencePanel {
    sequences: Vec<SequenceDraft>,
    next_id: SeqId,
    message: Option<String>,
    status: BTreeMap<SeqId, SeqStatus>,
    log: Vec<SeqLogEntry>,
    picker_filter: String,
}

impl SequencePanel {
    /// Creates an empty section.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_id: 1,
            ..Self::default()
        }
    }

    /// Forgets the status of the previous capture session. Drafts stay.
    pub fn reset_session(&mut self) {
        self.status.clear();
        self.log.clear();
        self.message = None;
    }

    /// Adopts the sequence part of a published transmit status.
    pub fn set_status(&mut self, status: &TxStatus) {
        let own = |id: &SeqId| *id < FIRST_GENERATOR_RUN;
        self.status.clone_from(&status.sequences);
        self.status.retain(|id, _| own(id));
        self.log.clone_from(&status.sequence_log);
        self.log.retain(|entry| own(&entry.seq));
    }

    /// The sequence drafts, for saving a send list file.
    #[must_use]
    pub fn drafts(&self) -> &[SequenceDraft] {
        &self.sequences
    }

    /// The id the next new sequence receives.
    #[must_use]
    pub const fn next_id(&self) -> SeqId {
        self.next_id
    }

    /// Whether any sequence is executing according to the last status.
    #[must_use]
    pub fn any_active(&self) -> bool {
        self.status.values().any(|status| !status.state.is_final())
    }

    /// Replaces all drafts by loaded ones (never starts anything). The caller
    /// guarantees that no sequence is running.
    pub fn replace_drafts(&mut self, sequences: Vec<SequenceDraft>) {
        let next = sequences.iter().map(|s| s.id).max().unwrap_or(0);
        self.next_id = self.next_id.max(next.saturating_add(1)).max(1);
        self.sequences = sequences;
        self.status.clear();
        self.message = None;
    }

    #[cfg(test)]
    pub(crate) fn sequences_mut_for_test(&mut self) -> &mut Vec<SequenceDraft> {
        &mut self.sequences
    }

    #[cfg(test)]
    pub(crate) fn set_running_for_test(&mut self, id: SeqId) {
        self.status.insert(
            id,
            SeqStatus {
                state: crate::sequence_host::SeqState::Running,
                ..SeqStatus::default()
            },
        );
    }

    /// Adds a sequence; `None` at the bound.
    pub fn add_sequence(&mut self) -> Option<usize> {
        if self.sequences.len() >= MAX_SEQUENCES {
            return None;
        }
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);
        self.sequences.push(SequenceDraft::new(id));
        Some(self.sequences.len() - 1)
    }

    /// Whether the sequence is executing according to the last status.
    #[must_use]
    pub fn is_active(&self, id: SeqId) -> bool {
        self.status
            .get(&id)
            .is_some_and(|status| !status.state.is_final())
    }

    /// Why the sequence cannot start now, if it cannot.
    #[must_use]
    pub fn start_blocker(
        &self,
        index: usize,
        rows: &[SendRow],
        armed: bool,
        link: Option<&TxLink>,
    ) -> Option<String> {
        let sequence = self.sequences.get(index)?;
        if link.is_none() {
            return Some("Start the virtual capture first".into());
        }
        if !armed {
            return Some("Transmission unavailable; check measurement status".into());
        }
        if self.is_active(sequence.id) {
            return Some("Already running; stop it first".into());
        }
        sequence.validate(rows).first()
    }

    /// Queues the start of a sequence. Nothing is queued unless transmission
    /// is armed and the definition is valid; the reason is shown otherwise.
    pub fn start(
        &mut self,
        index: usize,
        rows: &[SendRow],
        armed: bool,
        link: Option<&TxLink>,
    ) -> bool {
        if let Some(reason) = self.start_blocker(index, rows, armed, link) {
            self.message = Some(reason);
            return false;
        }
        let (Some(link), Some(sequence)) = (link, self.sequences.get(index)) else {
            return false;
        };
        let id = sequence.id;
        let definition = match sequence.build(rows) {
            Ok(definition) => definition,
            Err(validation) => {
                self.message = validation.first();
                return false;
            }
        };
        let queued = self.send(
            link,
            TxCommand::SeqStart {
                id,
                def: Box::new(definition),
            },
        );
        if queued {
            self.message = None;
        }
        queued
    }

    /// Stops one sequence. If the command queue is full the never-lost Stop
    /// all flag is used instead, so a stop cannot be delayed by traffic.
    pub fn stop(&mut self, index: usize, link: Option<&TxLink>) {
        let (Some(link), Some(sequence)) = (link, self.sequences.get(index)) else {
            return;
        };
        if let Err(TxSendError::QueueFull) = link.send(TxCommand::SeqStop(sequence.id)) {
            link.request_stop_all();
            self.message = Some("Command queue full; Stop all requested".into());
        }
    }

    /// Deletes a sequence after requesting cancellation even if its queued
    /// start has not yet appeared in the published status.
    pub fn delete(&mut self, index: usize, link: Option<&TxLink>) {
        if index >= self.sequences.len() {
            return;
        }
        self.stop(index, link);
        self.sequences.remove(index);
    }

    fn send(&mut self, link: &TxLink, command: TxCommand) -> bool {
        match link.send(command) {
            Ok(()) => true,
            Err(TxSendError::QueueFull) => {
                self.message = Some("Command queue is full; try again".into());
                false
            }
            Err(TxSendError::Closed) => {
                self.message = Some("Capture ended; transmission is unavailable".into());
                false
            }
        }
    }

    fn name_of(&self, id: SeqId) -> String {
        self.sequences
            .iter()
            .find(|sequence| sequence.id == id)
            .map_or_else(
                || format!("sequence {id}"),
                |sequence| sequence.name.clone(),
            )
    }

    /// Draws the section. `rows` are the Send rows a step may reference.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        link: Option<&TxLink>,
        rows: &[SendRow],
        armed: bool,
        library: &DbcLibrary,
    ) {
        egui::CollapsingHeader::new(format!("Sequences ({})", self.sequences.len()))
            .id_salt("send-sequences")
            .default_open(!self.sequences.is_empty())
            .show(ui, |ui| {
                ui.label(
                    "Ordered steps that send, wait and react to frames. Sequences use the \
                     same measurement readiness as Send rows; Stop all or a fault cancels them at \
                     once. Sequences are saved with the Send list (Save list / Load list).",
                );
                if components::button(
                    ui,
                    ButtonKind::Primary,
                    "New sequence",
                    self.sequences.len() < MAX_SEQUENCES,
                )
                .clicked()
                {
                    self.add_sequence();
                }
                if let Some(message) = &self.message {
                    components::status(ui, StatusKind::Warning, message);
                }
                let mut action: Option<(usize, SeqAction)> = None;
                for index in 0..self.sequences.len() {
                    let id = self.sequences[index].id;
                    ui.push_id(("sequence", id), |ui| {
                        if let Some(found) = self.sequence_ui(ui, index, rows, armed, link, library)
                        {
                            action = Some((index, found));
                        }
                    });
                }
                if let Some((index, action)) = action {
                    match action {
                        SeqAction::Start => {
                            self.start(index, rows, armed, link);
                        }
                        SeqAction::Stop => self.stop(index, link),
                        SeqAction::Delete => self.delete(index, link),
                    }
                }
                self.event_log(ui);
            });
    }

    fn sequence_ui(
        &mut self,
        ui: &mut egui::Ui,
        index: usize,
        rows: &[SendRow],
        armed: bool,
        link: Option<&TxLink>,
        library: &DbcLibrary,
    ) -> Option<SeqAction> {
        let id = self.sequences[index].id;
        let blocker = self.start_blocker(index, rows, armed, link);
        let channels = link.map_or_else(|| VIRTUAL_CHANNELS.to_vec(), |l| l.target().channels());
        let status = self.status.get(&id).cloned();
        let running = status
            .as_ref()
            .is_some_and(|status| matches!(status.state, SeqState::Running | SeqState::Waiting));
        let validation = self.sequences[index].validate(rows);
        let mut action = None;
        let filter = &mut self.picker_filter;
        let sequence = &mut self.sequences[index];
        egui::Frame::group(ui.style()).show(ui, |ui| {
            let name = sequence.name.clone();
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut sequence.name)
                        .desired_width(150.0)
                        .char_limit(48),
                )
                .accessible_name(format!("Sequence {id} name"));
                let start = components::button(ui, ButtonKind::Primary, "Start", blocker.is_none())
                    .on_hover_text(
                        blocker
                            .clone()
                            .unwrap_or_else(|| "Start this sequence".to_owned()),
                    );
                let start = start.accessible_name(format!("Start sequence {name}"));
                if start.clicked() {
                    action = Some(SeqAction::Start);
                }
                let stop = components::stop_button(ui, "Stop", running, link.is_some())
                    .on_hover_text("Cancel this sequence now");
                let stop = stop.accessible_name(format!("Stop sequence {name}"));
                if stop.clicked() {
                    action = Some(SeqAction::Stop);
                }
                let delete = components::button(ui, ButtonKind::Secondary, "Delete", true);
                let delete = delete.accessible_name(format!("Delete sequence {name}"));
                if delete.clicked() {
                    action = Some(SeqAction::Delete);
                }
            });
            if let Some(error) = &validation.definition {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            steps_ui(ui, sequence, rows, &channels, &validation, library, filter);
            status_ui(ui, status.as_ref());
        });
        action
    }

    fn event_log(&self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Sequence events")
            .id_salt("send-sequence-log")
            .show(ui, |ui| {
                if self.log.is_empty() {
                    ui.label("None");
                }
                for entry in self.log.iter().rev().take(LOG_LINES) {
                    ui.monospace(format!(
                        "{:>10.3} ms {} · {}",
                        entry.at.as_secs_f64() * 1e3,
                        self.name_of(entry.seq),
                        entry.text
                    ));
                }
            });
    }
}

fn status_ui(ui: &mut egui::Ui, status: Option<&SeqStatus>) {
    let Some(status) = status else {
        ui.label("Not started");
        return;
    };
    let step = status
        .step
        .map_or_else(String::new, |step| format!(" · step {}", step + 1));
    let kind = match status.state {
        SeqState::Running | SeqState::Completed => StatusKind::Success,
        SeqState::Waiting => StatusKind::Info,
        SeqState::Failed | SeqState::Refused => StatusKind::Error,
        SeqState::Cancelled => StatusKind::Neutral,
    };
    components::status(
        ui,
        kind,
        &format!(
            "{}{step} · iterations {} · retries {} · frames scheduled {}",
            status.state.label(),
            status.iterations,
            status.retries,
            status.sent
        ),
    );
    if let Some(failure) = &status.failure {
        components::status(ui, StatusKind::Error, &format!("Failed: {failure}"));
    }
    if let Some(message) = &status.message {
        let color = if status.state == SeqState::Refused {
            ui.visuals().error_fg_color
        } else {
            ui.visuals().warn_fg_color
        };
        ui.colored_label(color, message);
    }
}

fn steps_ui(
    ui: &mut egui::Ui,
    sequence: &mut SequenceDraft,
    rows: &[SendRow],
    channels: &[u32],
    validation: &Validation,
    library: &DbcLibrary,
    filter: &mut String,
) {
    let count = sequence.steps.len();
    let name = sequence.name.clone();
    let mut action: Option<(usize, StepAction)> = None;
    for (index, step) in sequence.steps.iter_mut().enumerate() {
        let number = index + 1;
        ui.push_id(("step", index), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("{number}."));
                step_fields(
                    ui,
                    step,
                    rows,
                    channels,
                    count,
                    library,
                    filter,
                    (&name, number),
                );
                let up = ui.add_enabled(index > 0, icon_button(ToolbarIcon::ArrowUp, "Up"));
                let up = up.accessible_name(format!("Move step {number} of {name} up"));
                if up.clicked() {
                    action = Some((index, StepAction::Up));
                }
                let down = ui.add_enabled(
                    index + 1 < count,
                    icon_button(ToolbarIcon::ArrowDown, "Down"),
                );
                let down = down.accessible_name(format!("Move step {number} of {name} down"));
                if down.clicked() {
                    action = Some((index, StepAction::Down));
                }
                let remove = ui.add(icon_button(ToolbarIcon::Delete, "Remove"));
                let remove = remove.accessible_name(format!("Remove step {number} of {name}"));
                if remove.clicked() {
                    action = Some((index, StepAction::Remove));
                }
            });
            if let Some(Some(error)) = validation.step_errors.get(index) {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
    }
    if let Some((index, step_action)) = action {
        match step_action {
            StepAction::Up => sequence.move_up(index),
            StepAction::Down => sequence.move_down(index),
            StepAction::Remove => sequence.remove_step(index),
        };
    }
    ui.horizontal_wrapped(|ui| {
        ui.label("Add step");
        for kind in StepKind::ALL {
            let button = ui.add_enabled(count < MAX_STEPS, egui::Button::new(kind.label()));
            let button = button.accessible_name(format!("Add {} step to {name}", kind.label()));
            if button.clicked() {
                sequence.add_step(kind);
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn step_fields(
    ui: &mut egui::Ui,
    step: &mut StepDraft,
    rows: &[SendRow],
    channels: &[u32],
    count: usize,
    library: &DbcLibrary,
    filter: &mut String,
    (name, number): (&str, usize),
) {
    match step {
        StepDraft::Send(source) => send_fields(ui, source, rows, channels, (name, number)),
        StepDraft::Wait { ms } => {
            ui.label("Wait");
            ui.add(
                egui::DragValue::new(ms)
                    .range(1..=MAX_DURATION_MS)
                    .suffix(" ms"),
            )
            .accessible_name(format!("Wait duration of step {number} of {name}"));
        }
        StepDraft::WaitFor {
            leaf,
            timeout_ms,
            on_timeout,
        } => {
            ui.label("Wait for");
            wait_for_fields(
                ui,
                leaf,
                timeout_ms,
                on_timeout,
                count,
                library,
                filter,
                (name, number),
            );
        }
        StepDraft::Goto {
            target,
            count: times,
        } => {
            ui.label("Go to step");
            let mut shown = target.saturating_add(1);
            if ui
                .add(egui::DragValue::new(&mut shown).range(1..=count.max(1)))
                .accessible_name(format!("Goto target of step {number} of {name}"))
                .changed()
            {
                *target = shown.saturating_sub(1);
            }
            ui.label("times");
            ui.add(egui::DragValue::new(times).range(1..=10_000))
                .accessible_name(format!("Goto count of step {number} of {name}"));
        }
        StepDraft::Stop => {
            ui.label("Stop (end the sequence)");
        }
    }
}

fn send_fields(
    ui: &mut egui::Ui,
    source: &mut FrameSource,
    rows: &[SendRow],
    channels: &[u32],
    (name, number): (&str, usize),
) {
    ui.label("Send");
    let current = match source {
        FrameSource::Row(Some(id)) => rows
            .iter()
            .find(|row| row.id == *id)
            .map_or_else(|| "Missing row".to_owned(), |row| row.name.clone()),
        FrameSource::Row(None) => "Choose a frame".to_owned(),
        FrameSource::Inline(_) => "Inline frame".to_owned(),
    };
    egui::ComboBox::from_id_salt("source")
        .selected_text(current)
        .show_ui(ui, |ui| {
            for row in rows {
                let selected = matches!(source, FrameSource::Row(Some(id)) if *id == row.id);
                if ui.selectable_label(selected, &row.name).clicked() {
                    *source = FrameSource::Row(Some(row.id));
                }
            }
            let inline = matches!(source, FrameSource::Inline(_));
            if ui.selectable_label(inline, "Inline frame").clicked() && !inline {
                *source = FrameSource::Inline(Box::new(SendRow::new_frame(0)));
            }
        })
        .response
        .accessible_name(format!("Frame source of step {number} of {name}"));
    if let FrameSource::Inline(row) = source {
        egui::ComboBox::from_id_salt("channel")
            .selected_text(format!("CAN {}", row.channel + 1))
            .width(70.0)
            .show_ui(ui, |ui| {
                for channel in channels.iter().copied() {
                    ui.selectable_value(&mut row.channel, channel, format!("CAN {}", channel + 1));
                }
            });
        ui.label("ID");
        ui.add(
            egui::TextEdit::singleline(&mut row.id_text)
                .desired_width(70.0)
                .char_limit(10)
                .font(egui::TextStyle::Monospace),
        )
        .accessible_name(format!("Inline frame ID of step {number} of {name}"));
        ui.checkbox(&mut row.extended, "Ext");
        let mut fd = row.format == FrameFormat::Fd;
        if ui.checkbox(&mut fd, "FD").changed() {
            row.set_format(if fd {
                FrameFormat::Fd
            } else {
                FrameFormat::Classic
            });
        }
        ui.label("Data");
        ui.add(
            egui::TextEdit::singleline(&mut row.data_text)
                .desired_width(160.0)
                .char_limit(crate::send_model::MAX_DATA_BYTES * 3)
                .font(egui::TextStyle::Monospace)
                .hint_text("hex bytes"),
        )
        .accessible_name(format!("Inline frame data of step {number} of {name}"));
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_for_fields(
    ui: &mut egui::Ui,
    leaf: &mut LeafDraft,
    timeout_ms: &mut u64,
    on_timeout: &mut TimeoutDraft,
    count: usize,
    library: &DbcLibrary,
    filter: &mut String,
    (name, number): (&str, usize),
) {
    egui::ComboBox::from_id_salt("leaf-kind")
        .selected_text(leaf.kind().label())
        .show_ui(ui, |ui| {
            for kind in [LeafKind::Frame, LeafKind::Signal] {
                if ui
                    .selectable_label(leaf.kind() == kind, kind.label())
                    .clicked()
                    && leaf.kind() != kind
                {
                    *leaf = wait_leaf(kind);
                }
            }
        })
        .response
        .accessible_name(format!("Condition kind of step {number} of {name}"));
    leaf_ui(ui, leaf, library, &[], filter);
    ui.label("Timeout");
    ui.add(
        egui::DragValue::new(timeout_ms)
            .range(1..=MAX_DURATION_MS)
            .suffix(" ms"),
    )
    .accessible_name(format!("Timeout of step {number} of {name}"));
    let label = match on_timeout {
        TimeoutDraft::Fail => "Fail",
        TimeoutDraft::Continue => "Continue",
        TimeoutDraft::Goto { .. } => "Go to step",
    };
    egui::ComboBox::from_id_salt("on-timeout")
        .selected_text(label)
        .show_ui(ui, |ui| {
            let goto = matches!(on_timeout, TimeoutDraft::Goto { .. });
            if ui
                .selectable_label(*on_timeout == TimeoutDraft::Fail, "Fail")
                .clicked()
            {
                *on_timeout = TimeoutDraft::Fail;
            }
            if ui
                .selectable_label(*on_timeout == TimeoutDraft::Continue, "Continue")
                .clicked()
            {
                *on_timeout = TimeoutDraft::Continue;
            }
            if ui.selectable_label(goto, "Go to step").clicked() && !goto {
                *on_timeout = TimeoutDraft::Goto {
                    target: 0,
                    retries: 1,
                };
            }
        })
        .response
        .accessible_name(format!("Timeout action of step {number} of {name}"));
    if let TimeoutDraft::Goto { target, retries } = on_timeout {
        let mut shown = target.saturating_add(1);
        if ui
            .add(egui::DragValue::new(&mut shown).range(1..=count.max(1)))
            .accessible_name(format!("Retry target of step {number} of {name}"))
            .changed()
        {
            *target = shown.saturating_sub(1);
        }
        ui.label("retries");
        ui.add(egui::DragValue::new(retries).range(1..=10_000))
            .accessible_name(format!("Retries of step {number} of {name}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        send_engine::SeqStatusMap,
        sequence_model::{FrameSource, StepDraft},
    };
    use std::sync::mpsc::Receiver;

    fn queued(receiver: &Receiver<TxCommand>) -> Vec<TxCommand> {
        receiver.try_iter().collect()
    }

    fn rows() -> Vec<SendRow> {
        vec![SendRow::new_frame(1)]
    }

    fn valid_panel() -> SequencePanel {
        let mut panel = SequencePanel::new();
        let index = panel.add_sequence().unwrap();
        panel.sequences[index].steps = vec![
            StepDraft::Send(FrameSource::Row(Some(1))),
            StepDraft::Wait { ms: 10 },
        ];
        panel
    }

    #[test]
    fn nothing_is_queued_while_disarmed_or_without_a_capture() {
        let (link, receiver) = TxLink::detached();
        let mut panel = valid_panel();
        assert!(!panel.start(0, &rows(), false, Some(&link)));
        assert_eq!(
            panel.message.as_deref(),
            Some("Transmission unavailable; check measurement status")
        );
        assert!(!panel.start(0, &rows(), true, None));
        assert_eq!(
            panel.message.as_deref(),
            Some("Start the virtual capture first")
        );
        assert!(queued(&receiver).is_empty());
    }

    #[test]
    fn an_invalid_sequence_cannot_start_and_shows_why() {
        let (link, receiver) = TxLink::detached();
        let mut panel = valid_panel();
        panel.sequences[0].steps[0] = StepDraft::Send(FrameSource::Row(Some(42)));
        let blocker = panel.start_blocker(0, &rows(), true, Some(&link)).unwrap();
        assert!(blocker.starts_with("Step 1:"), "{blocker}");
        assert!(!panel.start(0, &rows(), true, Some(&link)));
        assert!(queued(&receiver).is_empty());
        panel.sequences[0].steps.clear();
        assert_eq!(
            panel
                .start_blocker(0, &rows(), true, Some(&link))
                .as_deref(),
            Some("Add at least one step")
        );
    }

    #[test]
    fn a_valid_armed_start_queues_the_definition_snapshot() {
        let (link, receiver) = TxLink::detached();
        let mut panel = valid_panel();
        assert!(panel.start(0, &rows(), true, Some(&link)));
        let commands = queued(&receiver);
        let [TxCommand::SeqStart { id, def }] = commands.as_slice() else {
            panic!("expected one start command: {commands:?}");
        };
        assert_eq!(*id, panel.sequences[0].id);
        assert_eq!(def.steps().len(), 2);
        // A running sequence cannot be started twice from the panel.
        panel.status.insert(
            *id,
            SeqStatus {
                state: SeqState::Waiting,
                ..SeqStatus::default()
            },
        );
        assert!(!panel.start(0, &rows(), true, Some(&link)));
        assert_eq!(
            panel.message.as_deref(),
            Some("Already running; stop it first")
        );
        assert!(queued(&receiver).is_empty());
    }

    #[test]
    fn stop_and_delete_queue_a_stop_and_a_full_queue_falls_back_to_stop_all() {
        let (link, receiver) = TxLink::detached();
        let mut panel = valid_panel();
        let id = panel.sequences[0].id;
        panel.status.insert(
            id,
            SeqStatus {
                state: SeqState::Running,
                ..SeqStatus::default()
            },
        );
        panel.stop(0, Some(&link));
        assert!(matches!(queued(&receiver)[..], [TxCommand::SeqStop(stopped)] if stopped == id));
        panel.delete(0, Some(&link));
        assert!(panel.sequences.is_empty());
        assert!(matches!(queued(&receiver)[..], [TxCommand::SeqStop(_)]));
        // Fill the bounded queue: the stop must not be lost.
        let mut panel = valid_panel();
        while link.send(TxCommand::StopAll).is_ok() {}
        panel.stop(0, Some(&link));
        assert_eq!(link.pending_safety() & 1, 1);
        assert!(panel
            .message
            .as_deref()
            .unwrap()
            .contains("Stop all requested"));
    }

    #[test]
    fn deleting_before_start_status_arrives_still_requests_stop() {
        let (link, receiver) = TxLink::detached();
        let mut panel = valid_panel();
        let id = panel.sequences[0].id;
        assert!(panel.start(0, &rows(), true, Some(&link)));
        assert!(!panel.is_active(id));
        panel.delete(0, Some(&link));
        assert!(panel.sequences.is_empty());
        assert!(matches!(
            queued(&receiver)[..],
            [TxCommand::SeqStart { id: started, .. }, TxCommand::SeqStop(stopped)]
                if started == id && stopped == id
        ));
    }

    #[test]
    fn sequences_are_bounded_and_status_follows_the_published_snapshot() {
        let mut panel = SequencePanel::new();
        while panel.add_sequence().is_some() {}
        assert_eq!(panel.sequences.len(), MAX_SEQUENCES);
        let status = TxStatus {
            sequences: SeqStatusMap::from([(
                1,
                SeqStatus {
                    state: SeqState::Failed,
                    failure: Some("step 2: wait timed out".into()),
                    ..SeqStatus::default()
                },
            )]),
            ..TxStatus::default()
        };
        panel.set_status(&status);
        assert!(!panel.is_active(1));
        panel.reset_session();
        assert!(panel.status.is_empty());
        // Drafts survive a new capture session.
        assert_eq!(panel.sequences.len(), MAX_SEQUENCES);
    }

    #[test]
    fn panel_renders_every_step_kind_and_status_without_panicking() {
        let library = DbcLibrary::default();
        let (link, _receiver) = TxLink::detached();
        let mut panel = valid_panel();
        for kind in StepKind::ALL {
            panel.sequences[0].add_step(kind);
        }
        panel.sequences[0].add_step(StepKind::Goto);
        panel.sequences[0].steps[1] =
            StepDraft::Send(FrameSource::Inline(Box::new(SendRow::new_frame(0))));
        panel.status.insert(
            panel.sequences[0].id,
            SeqStatus {
                state: SeqState::Failed,
                step: Some(1),
                iterations: 3,
                retries: 1,
                sent: 4,
                failure: Some("step 2: wait timed out".into()),
                ..SeqStatus::default()
            },
        );
        let context = egui::Context::default();
        for link in [None, Some(&link), None] {
            for _ in 0..2 {
                let mut output = context.run_ui(egui::RawInput::default(), |ui| {
                    ui.set_min_size(egui::vec2(480.0, 900.0));
                    panel.show(ui, link, &rows(), true, &library);
                });
                output.textures_delta.clear();
            }
        }
    }
}
