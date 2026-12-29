//! Replay bar of an open recording: transport, position and speed in one row.
//! The loop range and the source details are shown on demand.

use super::*;

/// Room for the speed label and its field.
const SPEED_WIDTH: f32 = 130.0;

/// Width kept free after the position slider for the controls that follow it.
const AFTER_SLIDER: f32 = 610.0;
const MIN_SLIDER: f32 = 160.0;

impl RecordingUi {
    pub(super) fn replay_contents(&mut self, ui: &mut egui::Ui) -> Option<ViewChange> {
        let session = self.offline.as_ref()?;
        let status = session.status();
        let usable = replay_can_control(status.state);
        let mut close = false;
        let mut seek = None;
        let mut seeked = false;
        let mut stop_requested = false;
        let mut range_command = None;
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            ui.spacing_mut().combo_width = 64.0;
            ui.strong(format!("Offline: {}", session.label()))
                .on_hover_text(session.metadata().path.display().to_string());
            match status.state {
                ReplayState::Playing => {
                    if components::button(ui, ButtonKind::Secondary, "Pause", true).clicked() {
                        session.pause();
                    }
                }
                _ => {
                    if components::icon_button(
                        ui,
                        ButtonKind::Primary,
                        ToolbarIcon::Start,
                        "Play",
                        usable,
                    )
                    .on_hover_text(if status.state == ReplayState::Finished {
                        "Play from the start"
                    } else {
                        "Play from this position"
                    })
                    .clicked()
                    {
                        session.play();
                    }
                }
            }
            if components::button(ui, ButtonKind::Secondary, "Stop", usable)
                .accessible_name("Stop replay")
                .on_hover_text("Stop and return to the start")
                .clicked()
            {
                stop_requested = true;
                self.seek_drag = None;
            }
            let mut position = self
                .seek_drag
                .unwrap_or(fraction(status.position_ns, status.duration_ns));
            // The rest of this row; a wrapping row reports its whole width.
            let rest = ui.max_rect().right() - ui.cursor().left();
            ui.spacing_mut().slider_width = slider_width(rest);
            let slider = components::slider(
                ui,
                usable && status.duration_ns != 0,
                egui::Slider::new(&mut position, 0.0..=1.0)
                    .show_value(false)
                    .smart_aim(false),
            )
            .accessible_name("Replay position");
            if stop_requested {
                self.seek_drag = None;
            } else if slider.dragged() {
                self.seek_drag = Some(position);
            } else if slider.drag_stopped() || (slider.changed() && self.seek_drag.is_none()) {
                self.seek_drag = None;
                seek = Some((position * status.duration_ns as f64).round() as u64);
            }
            // Fixed digits: the controls after it must not move while playing.
            ui.monospace(position_text(&status, self.seek_drag))
                .on_hover_text(format!(
                    "{} of {} frames played",
                    status.emitted, status.total_frames
                ));
            components::status(
                ui,
                replay_status_kind(status.state),
                replay_state_text(status.state),
            );
            let mut selected = SPEEDS
                .iter()
                .position(|(_, milli)| speed_milli(status.speed) == *milli)
                .unwrap_or(3);
            let before = selected;
            // The label and its field wrap together.
            if ui.max_rect().right() - ui.cursor().left() < SPEED_WIDTH {
                ui.end_row();
            }
            components::combo(ui, "offline-speed", "Speed", SPEEDS[selected].0, |ui| {
                for (index, (label, _)) in SPEEDS.iter().enumerate() {
                    ui.selectable_value(&mut selected, index, *label);
                }
            });
            if selected != before {
                let speed = SPEEDS[selected]
                    .1
                    .and_then(Speed::new)
                    .unwrap_or(Speed::Unbounded);
                session.set_speed(speed);
            }
            if self
                .pending_loop
                .is_some_and(|wanted| wanted == status.looping || status.range_error.is_some())
            {
                self.pending_loop = None;
            }
            let mut looping = self.pending_loop.unwrap_or(status.looping);
            if components::checkbox(ui, &mut looping, "Loop")
                .accessible_name("Replay Loop")
                .on_hover_text(range_summary(&status))
                .changed()
            {
                self.pending_loop = Some(looping);
                session.set_loop(looping);
            }
            if components::toggle_button(
                ui,
                self.range_open || status.range_ns.is_some(),
                "Range",
                true,
            )
            .accessible_name("Replay range")
            .on_hover_text("Play only a part of the recording")
            .clicked()
            {
                self.range_open = !self.range_open;
            }
            if components::toggle_button(ui, self.details_open, "Details", true)
                .accessible_name("Offline source details")
                .on_hover_text("File, format and channels of this recording")
                .clicked()
            {
                self.details_open = !self.details_open;
            }
            close = components::button(ui, ButtonKind::Quiet, "Close", true)
                .accessible_name("Close replay")
                .on_hover_text("Close the recording and return to the measurement")
                .clicked();
        });
        if self.range_open {
            components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
                components::text_field(
                    ui,
                    "Range start (s)",
                    egui::TextEdit::singleline(&mut self.range_start_text)
                        .desired_width(70.0)
                        .hint_text("0.000"),
                    self.range_input_error.is_some(),
                )
                .accessible_name("Replay range start seconds");
                if components::button(ui, ButtonKind::Secondary, "Use position", true)
                    .accessible_name("Replay set range start from position")
                    .clicked()
                {
                    self.range_start_text = seconds_text(status.position_ns);
                }
                components::text_field(
                    ui,
                    "end (s)",
                    egui::TextEdit::singleline(&mut self.range_end_text)
                        .desired_width(70.0)
                        .hint_text(seconds_text(status.duration_ns)),
                    self.range_input_error.is_some(),
                )
                .accessible_name("Replay range end seconds");
                if components::button(ui, ButtonKind::Secondary, "Use position", true)
                    .accessible_name("Replay set range end from position")
                    .clicked()
                {
                    self.range_end_text = seconds_text(status.position_ns);
                }
                if components::button(ui, ButtonKind::Secondary, "Apply range", true)
                    .accessible_name("Replay apply range")
                    .clicked()
                {
                    match parse_range(
                        &self.range_start_text,
                        &self.range_end_text,
                        status.duration_ns,
                    ) {
                        Ok(range) => {
                            self.range_input_error = None;
                            range_command = Some(Some(range));
                        }
                        Err(message) => self.range_input_error = Some(message),
                    }
                }
                if components::button(
                    ui,
                    ButtonKind::Secondary,
                    "Clear range",
                    status.range_ns.is_some(),
                )
                .accessible_name("Replay clear range")
                .clicked()
                {
                    self.range_input_error = None;
                    self.range_start_text.clear();
                    self.range_end_text.clear();
                    range_command = Some(None);
                }
                ui.label(range_summary(&status));
            });
        }
        if let Some(range) = range_command {
            session.set_range(range);
            seeked = true;
        }
        if let Some(message) = &self.range_input_error {
            components::status(ui, StatusKind::Error, message);
        } else if let Some(error) = status.range_error {
            components::status(ui, StatusKind::Error, &range_error_text(error));
        }
        if stop_requested {
            session.stop();
            seeked = true;
        } else if let Some(relative) = seek {
            session.seek(relative);
            seeked = true;
        }
        if self.details_open {
            source_details(ui, session.metadata());
        }
        if status.state == ReplayState::Failed {
            if let Some(error) = session.failure() {
                components::status(ui, StatusKind::Error, &error);
            }
        }
        for warning in session.warnings() {
            components::status(
                ui,
                StatusKind::Warning,
                &format!("Incomplete recording: {warning}"),
            );
        }
        if status.truncated {
            components::status(
                ui,
                StatusKind::Warning,
                "Playback reached a truncated end: remaining frames are unavailable.",
            );
        }
        if status.skipped_invalid != 0 {
            components::status(
                ui,
                StatusKind::Warning,
                &format!("{} invalid packet(s) skipped", status.skipped_invalid),
            );
        }
        if close {
            self.offline = None;
            self.identity = None;
            self.reset_replay_inputs();
            return Some(ViewChange::SourceSwitched);
        }
        seeked.then_some(ViewChange::Seeked)
    }
}

/// The slider takes what the other controls leave. In a narrow window it keeps
/// a usable length and the controls after it continue in the next row.
fn slider_width(available: f32) -> f32 {
    (available - AFTER_SLIDER).max(MIN_SLIDER)
}

fn source_details(ui: &mut egui::Ui, metadata: &crate::offline_source::SourceMetadata) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Source: {}", metadata.path.display()));
                if components::button(ui, ButtonKind::Quiet, "Copy path", true).clicked() {
                    ui.ctx().copy_text(metadata.path.display().to_string());
                }
            });
            ui.label(format!(
                "{} | {} data file(s) | {:.1} MiB",
                metadata.format,
                metadata.data_files,
                metadata.data_bytes as f64 / 1_048_576.0,
            ));
            ui.label(format!(
                "{} sparse index points | {}",
                metadata.index_points,
                if metadata.ordered {
                    "Ordered timeline"
                } else {
                    "Unordered timeline"
                },
            ));
            if let Some(channels) = &metadata.channels {
                let scope = if channels.observed {
                    "Observed"
                } else {
                    "Indexed declarations"
                };
                let limit = if channels.capped { " or more" } else { "" };
                ui.label(format!(
                    "{scope}: {}{limit} source/channel pairs",
                    channels.count
                ));
                for (source, channel) in &channels.preview {
                    ui.label(format!(
                        "Source {} / channel {}",
                        source.get(),
                        channel.get()
                    ));
                }
                if channels.count > channels.preview.len() || channels.capped {
                    ui.label("Channel preview is limited to eight pairs.");
                }
            } else {
                ui.label("Channel inventory unavailable.");
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
        match shape {
            egui::Shape::Text(text) => out.push((text.galley.text().to_owned(), text.pos)),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, out)),
            _ => {}
        }
    }

    /// Texts with their position after the layout has settled.
    fn bar(recording: &mut RecordingUi, width: f32) -> Vec<(String, egui::Pos2)> {
        let context = egui::Context::default();
        design_system::configure_theme(&context);
        design_system::configure_density(&context, design_system::Density::Compact);
        let mut texts = Vec::new();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 600.0),
                )),
                ..Default::default()
            };
            let mut output = context.run_ui(input, |ui| {
                assert!(recording.replay_bar(ui).is_none());
            });
            output.textures_delta.clear();
            texts.clear();
            for shape in &output.shapes {
                collect(&shape.shape, &mut texts);
            }
        }
        texts
    }

    fn find(texts: &[(String, egui::Pos2)], label: &str) -> Option<egui::Pos2> {
        texts.iter().find(|(text, _)| text == label).map(|t| t.1)
    }

    fn open_recording(directory: &Path) -> RecordingUi {
        let log = directory.join("drive.asc");
        std::fs::write(
            &log,
            "date x\nbase hex  timestamps absolute\n\
             1.000000 1 123 Rx d 1 00\n2.000000 1 123 Rx d 1 01\n",
        )
        .unwrap();
        let mut recording = RecordingUi::new();
        recording.open_path = log.display().to_string();
        recording.begin_open();
        let deadline = Instant::now() + Duration::from_secs(20);
        while !recording.is_offline_open() {
            assert!(Instant::now() < deadline, "{:?}", recording.open_message);
            recording.tick(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        recording
    }

    #[test]
    fn the_transport_fits_one_row_and_shows_the_rest_on_demand() {
        let directory = tempfile::tempdir().unwrap();
        let mut recording = open_recording(directory.path());
        let texts = bar(&mut recording, 1260.0);
        let play = find(&texts, "Play").unwrap();
        for label in ["Stop", "Loop", "Range", "Details", "Close"] {
            let at = find(&texts, label).unwrap_or_else(|| panic!("{label} missing"));
            assert!((at.y - play.y).abs() < 8.0, "{label} left the first row");
        }
        assert!(find(&texts, "Apply range").is_none());
        assert!(!texts.iter().any(|(text, _)| text.starts_with("Source: ")));

        recording.range_open = true;
        recording.details_open = true;
        let texts = bar(&mut recording, 1260.0);
        assert!(find(&texts, "Apply range").unwrap().y > play.y + 8.0);
        assert!(texts.iter().any(|(text, _)| text.starts_with("Source: ")));
    }

    #[test]
    fn a_narrow_window_keeps_every_control_on_screen() {
        let directory = tempfile::tempdir().unwrap();
        let mut recording = open_recording(directory.path());
        let texts = bar(&mut recording, 740.0);
        for label in ["Play", "Stop", "Loop", "Range", "Details", "Close"] {
            let at = find(&texts, label).unwrap_or_else(|| panic!("{label} missing"));
            assert!((0.0..700.0).contains(&at.x), "{label} at {}", at.x);
        }
        let (speed, value) = (find(&texts, "Speed"), find(&texts, "1x"));
        assert!((speed.unwrap().y - value.unwrap().y).abs() < 8.0);
    }

    #[test]
    fn the_slider_takes_the_free_width_but_stays_usable() {
        assert_eq!(slider_width(1000.0), 1000.0 - AFTER_SLIDER);
        assert_eq!(slider_width(300.0), MIN_SLIDER);
        assert_eq!(slider_width(10.0), MIN_SLIDER);
    }
}
