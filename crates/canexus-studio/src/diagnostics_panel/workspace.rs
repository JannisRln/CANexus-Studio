//! Navigation and read-only views over the panel's bounded exchange history.
use super::*;

#[derive(Default)]
pub(super) struct Workspace {
    pub(super) faults: bool,
    browse: bool,
    query: String,
    pub(super) favorites: Vec<Service>,
    snapshot: Option<u64>,
    mask: u8,
}

pub(super) fn group(service: Service) -> &'static str {
    match service {
        Service::SessionControl | Service::TesterPresent | Service::EcuReset => "Session & ECU",
        Service::ReadDid | Service::WriteDid => "Data identifiers",
        Service::ReadDtc | Service::ClearDtc => "Fault memory",
    }
}

fn matches_service(service: Service, query: &str) -> bool {
    let text = format!("{} {}", group(service), service.label()).to_ascii_lowercase();
    query
        .split_whitespace()
        .all(|word| text.contains(&word.to_ascii_lowercase()))
}

fn fault_event(entry: &HistoryEntry) -> bool {
    matches!(entry.sid, 0x19 | 0x14)
}

fn snapshot_label(entry: &HistoryEntry) -> String {
    format!(
        "#{} · {} · {} · {}",
        entry.number,
        entry.link.as_deref().unwrap_or("Demo ECU"),
        history_preview(&entry.request_bytes),
        short_result(&entry.outcome)
    )
}

impl DiagnosticsPanel {
    pub(super) fn prepare(&mut self, service: Service) {
        self.workspace.faults = false;
        self.parameters.open = false;
        self.workspace.browse = false;
        self.mode = Mode::Form;
        self.form.service = service;
        self.focus_raw = false;
        self.error = None;
    }

    fn prepare_read(&mut self) {
        self.prepare(Service::ReadDtc);
        self.form.dtc_sub = DtcSub::ByMask;
        self.form.mask = "FF".into();
    }

    pub(super) fn navigation(&mut self, ui: &mut egui::Ui) {
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            for (faults, label) in [(false, "Console"), (true, "Fault memory")] {
                if components::page_tab(ui, self.workspace.faults == faults, label).clicked() {
                    self.workspace.faults = faults;
                }
            }
            ui.separator();
            for (service, label) in [
                (Service::SessionControl, "Change session"),
                (Service::TesterPresent, "Tester Present"),
            ] {
                if components::button(ui, ButtonKind::Quiet, label, true)
                    .on_hover_text("Open the service form without sending")
                    .clicked()
                {
                    self.prepare(service);
                    self.form.suppress = false;
                }
            }
        });
    }

    pub(super) fn service_browser(&mut self, ui: &mut egui::Ui) {
        let current = self.form.service;
        let open = &mut self.parameters.open;
        let favorite = self.workspace.favorites.contains(&current);
        components::toolbar_group(ui, |ui| {
            if components::toggle_button(ui, self.workspace.browse, "Browse services", true)
                .clicked()
            {
                self.workspace.browse = !self.workspace.browse;
                *open = false;
            }
            if components::toggle_button(ui, *open, "ODX / PDX", true).clicked() {
                *open = !*open;
                self.workspace.browse = false;
            }
            if components::toggle_button(ui, favorite, "Favorite", true)
                .on_hover_text("Pin this service in the browser until the panel closes")
                .clicked()
            {
                if favorite {
                    self.workspace.favorites.retain(|&s| s != current);
                } else {
                    self.workspace.favorites.push(current);
                }
            }
        });
        if !self.workspace.browse {
            return;
        }
        components::text_field(
            ui,
            "Find service",
            egui::TextEdit::singleline(&mut self.workspace.query)
                .hint_text("Name, group or SID")
                .char_limit(64)
                .desired_width(f32::INFINITY),
            false,
        );
        let mut choice = None;
        let mut found = false;
        for category in [
            "Favorites",
            "Session & ECU",
            "Data identifiers",
            "Fault memory",
        ] {
            let mut services = Service::ALL
                .into_iter()
                .filter(|&s| {
                    (if category == "Favorites" {
                        self.workspace.favorites.contains(&s)
                    } else {
                        group(s) == category
                    }) && matches_service(s, &self.workspace.query)
                })
                .peekable();
            if services.peek().is_none() {
                continue;
            }
            found = true;
            egui::CollapsingHeader::new(category)
                .id_salt(("uds-services", category, !self.workspace.query.is_empty()))
                .default_open(true)
                .show(ui, |ui| {
                    for service in services {
                        if ui
                            .selectable_label(current == service, service.label())
                            .clicked()
                        {
                            choice = Some(service);
                        }
                    }
                });
        }
        if !found {
            components::empty_state(ui, "No services match. Try a SID such as 22.");
        }
        if let Some(service) = choice {
            self.prepare(service);
            self.workspace.query.clear();
        }
        ui.separator();
    }

    pub(super) fn fault_memory(&mut self, ui: &mut egui::Ui) {
        components::toolbar_group(ui, |ui| {
            ui.strong("Recorded fault memory");
            if components::button(ui, ButtonKind::Primary, "Prepare read", true)
                .on_hover_text("Review 19 02 FF in the console for the current target")
                .clicked()
            {
                self.prepare_read();
            }
        });
        components::note(
            ui,
            "History across targets. Read again after clearing faults or changing ECU.",
        );
        let history = self.controller.history();
        let Some(latest) = history.iter().rev().find(|e| fault_event(e)) else {
            self.workspace.snapshot = None;
            components::empty_state(
                ui,
                "No DTC requests recorded. Prepare a read, then send it in the console.",
            );
            return;
        };
        let pick = &mut self.workspace.snapshot;
        let selected =
            pick.and_then(|id| history.iter().find(|e| e.number == id && fault_event(e)));
        if selected.is_none() {
            *pick = None;
        }
        components::combo(
            ui,
            "fault-event",
            "Exchange",
            &selected
                .map(|entry| format!("#{}", entry.number))
                .unwrap_or_else(|| "Latest".into()),
            |ui| {
                ui.selectable_value(pick, None, "Latest");
                for entry in history.iter().rev().filter(|e| fault_event(e)) {
                    ui.selectable_value(
                        pick,
                        Some(entry.number),
                        format!(
                            "#{} · {} · {:02X}",
                            entry.number,
                            entry.link.as_deref().unwrap_or("Demo ECU"),
                            entry.sid
                        ),
                    )
                    .on_hover_text(snapshot_label(entry));
                }
            },
        );
        let entry = selected.unwrap_or(latest);
        ui.label(snapshot_label(entry));
        if components::button(ui, ButtonKind::Quiet, "Inspect exchange", true).clicked() {
            self.selected = Some(entry.number);
            self.reveal_detail = true;
            self.workspace.faults = false;
        }
        if entry.dtcs.is_empty() {
            show_outcome(ui, &entry.outcome);
            return;
        }
        let mask = &mut self.workspace.mask;
        components::toolbar_group(ui, |ui| {
            for (bit, label) in [
                (0, "All"),
                (1, "Failed now"),
                (4, "Pending"),
                (8, "Confirmed"),
                (128, "Warning lamp"),
            ] {
                if components::toggle_button(ui, *mask == bit, label, true).clicked() {
                    *mask = bit;
                }
            }
        });
        let count = entry
            .dtcs
            .iter()
            .filter(|d| *mask == 0 || d.status & *mask != 0)
            .count();
        ui.label(format!("{count} of {} DTCs", entry.dtcs.len()));
        if count == 0 {
            components::empty_state(ui, "No DTCs with this status in the selected response.");
        } else {
            ui.push_id(entry.number, |ui| dtc_table(ui, entry, *mask));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_accepts_sid_and_group_tokens() {
        assert!(matches_service(Service::ReadDid, "DATA 22"));
        assert!(matches_service(Service::ReadDtc, "read dtc"));
        assert!(!matches_service(Service::ClearDtc, "read dtc"));
        assert_eq!(
            Service::ALL
                .iter()
                .filter(|&&s| matches_service(s, "fault memory"))
                .count(),
            2
        );
    }

    #[test]
    fn shortcuts_preserve_raw_drafts_and_prepare_without_sending() {
        let mut panel = DiagnosticsPanel::default();
        panel.load_raw(&[0x22, 0xf1, 0x90]);
        panel.workspace.faults = true;
        panel.prepare_read();
        assert_eq!(
            panel
                .request()
                .unwrap()
                .encode(canexus_core::uds::DEFAULT_MAX_PAYLOAD)
                .unwrap(),
            [0x19, 2, 255]
        );
        assert!(!panel.workspace.faults);
        assert!(panel.controller.history().is_empty());
        panel.send(None);
        let entry = panel.controller.history().back().unwrap();
        assert!(fault_event(entry));
        assert_eq!(entry.dtcs.len(), 3);
        assert!(snapshot_label(entry).contains("Demo ECU"));
        panel.prepare(Service::SessionControl);
        assert_eq!(panel.raw, "22 F1 90");
        assert!(!panel.controller.allow_state_changing());
        assert_eq!(panel.controller.history().len(), 1);
    }

    #[test]
    fn viewing_faults_and_services_is_passive() {
        let mut panel = DiagnosticsPanel::default();
        panel.prepare_read();
        panel.send(None);
        panel.workspace.snapshot = panel.selected;
        panel.workspace.mask = 128;
        panel.workspace.browse = true;
        panel.workspace.favorites.push(Service::ReadDtc);
        let ctx = egui::Context::default();
        design_system::legacy_host::configure_theme(&ctx);
        for faults in [true, false] {
            panel.workspace.faults = faults;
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
                assert_eq!(panel.workspace.snapshot, panel.selected);
                assert_eq!(panel.controller.history().len(), 1);
                assert!(!panel.controller.allow_raw());
            }
        }
    }
}
