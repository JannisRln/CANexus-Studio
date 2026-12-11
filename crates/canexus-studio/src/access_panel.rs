//! egui rendering of the hidden "Access & Audit" panel (DEV-017).
//!
//! The panel is a client of the capture worker's application service. It only
//! enqueues bounded requests ([`ServiceLink::request`]) and draws the latest
//! immutable [`ServiceSnapshot`]; owner revokes and trace/project queries run
//! on the capture worker, never on the UI thread. Every list is bounded by the
//! snapshot and drawn inside its own `ui.scope`.

use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, ChromeKind, StatusKind},
};
use eframe::egui;

use crate::service_link::{
    panel_query, permission_name, AuditLine, ServiceLink, ServiceRequest, ServiceSnapshot,
    AUDIT_ROWS,
};

/// The panel keeps no state of its own: the query cursor is the one the
/// service returned in the last snapshot.
#[derive(Default)]
pub(crate) struct AccessPanel;

impl AccessPanel {
    /// Draws the panel. `link` is `None` while no capture runs.
    pub(crate) fn show(ui: &mut egui::Ui, link: Option<&ServiceLink>) {
        design_system::native_scope(ui, |ui| Self::show_contents(ui, link));
    }

    fn show_contents(ui: &mut egui::Ui, link: Option<&ServiceLink>) {
        ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt("access-audit")
                .accessibility_label("Access & Audit"),
            |ui| {
                let Some(link) = link else {
                    components::empty_state(ui, "No active application service.");
                    return;
                };
                // The worker publishes only while this panel is drawn.
                link.set_visible(true);
                let snapshot = link.snapshot();
                if snapshot.serial == 0 {
                    link.request(ServiceRequest::Refresh);
                    components::status(ui, StatusKind::Info, "Waiting for service snapshot.");
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(250));
                egui::ScrollArea::vertical()
                    .id_salt("access-audit-scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        Self::approvals(ui, link, &snapshot);
                        ui.separator();
                        Self::clients(ui, &snapshot);
                        ui.separator();
                        Self::audit(ui, &snapshot);
                        ui.separator();
                        Self::query(ui, link, &snapshot);
                    });
            },
        );
    }

    fn approvals(ui: &mut egui::Ui, link: &ServiceLink, snapshot: &ServiceSnapshot) {
        ui.strong("Active approvals");
        if let Some(notice) = &snapshot.notice {
            ui.label(notice);
        }
        ui.scope(|ui| {
            if snapshot.approvals.is_empty() {
                ui.label("None. No active-operation approvals.");
            }
            for (index, row) in snapshot.approvals.iter().enumerate() {
                ui.push_id(("approval", index), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!(
                            "{} client {:?} \u{2022} {} on {} \u{2022} session {} \u{2022} \
                             since {} s{}",
                            row.origin,
                            row.client,
                            permission_name(row.permission),
                            row.endpoint,
                            row.generation,
                            row.age.as_secs(),
                            if row.armed { " \u{2022} armed" } else { "" },
                        ));
                        if components::button(ui, ButtonKind::Destructive, "Revoke", true)
                            .on_hover_text(
                                "Ends this approval now. Revoking an arm approval also ends \
                                 the transmit approvals of that client and endpoint.",
                            )
                            .clicked()
                        {
                            link.request(ServiceRequest::Revoke {
                                client: row.client,
                                session: row.session,
                                permission: row.permission,
                            });
                        }
                    });
                });
            }
        });
    }

    fn clients(ui: &mut egui::Ui, snapshot: &ServiceSnapshot) {
        ui.strong("Clients and limits");
        ui.scope(|ui| {
            for (index, row) in snapshot.clients.iter().enumerate() {
                ui.push_id(("client", index), |ui| ui.label(&row.text));
            }
        });
    }

    fn audit(ui: &mut egui::Ui, snapshot: &ServiceSnapshot) {
        ui.strong("Audit");
        ui.label(format!(
            "Newest {AUDIT_ROWS} per ring. Overwritten: control {}, routine {}, rejected {}; \
             repeated no-op safety commands counted instead of recorded: {}.",
            snapshot.dropped[0], snapshot.dropped[1], snapshot.dropped[2], snapshot.deduped,
        ));
        for (name, lines) in [
            ("Control (owner and accepted changes)", &snapshot.control),
            ("Routine (accepted reads)", &snapshot.routine),
            ("Rejected", &snapshot.rejected),
        ] {
            ui.scope(|ui| {
                ui.push_id(name, |ui| {
                    Self::ring(ui, name, lines);
                });
            });
        }
    }

    fn ring(ui: &mut egui::Ui, name: &str, lines: &[AuditLine]) {
        components::tree_branch(ui, name, &format!("{name} ({})", lines.len()), |ui| {
            for line in lines.iter().rev() {
                let text = egui::RichText::new(&line.text).monospace();
                ui.label(if line.ok {
                    text
                } else {
                    text.color(StatusKind::Warning.foreground(ui.visuals()))
                });
            }
        });
    }

    fn query(ui: &mut egui::Ui, link: &ServiceLink, snapshot: &ServiceSnapshot) {
        ui.strong("Trace and project query (through the service)");
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            if components::button(ui, ButtonKind::Secondary, "Newest rows", true).clicked() {
                link.request(ServiceRequest::Trace(panel_query(None)));
            }
            let next = snapshot
                .trace
                .as_ref()
                .and_then(|trace| trace.as_ref().ok())
                .and_then(|trace| trace.next_after);
            if components::button(ui, ButtonKind::Secondary, "Next page", next.is_some())
                .clicked()
            {
                link.request(ServiceRequest::Trace(panel_query(next)));
            }
            if components::button(ui, ButtonKind::Secondary, "Project info", true).clicked() {
                link.request(ServiceRequest::Project);
            }
        });
        ui.scope(|ui| match &snapshot.trace {
            None => {
                ui.label("No trace page requested.");
            }
            Some(Err(error)) => {
                components::status(ui, StatusKind::Error, error);
            }
            Some(Ok(page)) => {
                ui.label(format!(
                    "Session {} \u{2022} {} row(s){}{}",
                    page.generation,
                    page.rows.len(),
                    if page.truncated {
                        " \u{2022} truncated"
                    } else {
                        ""
                    },
                    page.next_after.map_or(String::new(), |after| format!(
                        " \u{2022} next after {after}"
                    )),
                ));
                for (index, row) in page.rows.iter().enumerate() {
                    ui.push_id(("trace-row", index), |ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "{:>8}  {:>12} ns  kind {}  {}",
                                row.sequence, row.timestamp_ns, row.kind, row.data
                            ))
                            .monospace(),
                        )
                    });
                }
            }
        });
        ui.scope(|ui| match &snapshot.project {
            None => {}
            Some(Err(error)) => {
                components::status(ui, StatusKind::Error, error);
            }
            Some(Ok(project)) => {
                ui.label(format!(
                    "Project \"{}\" \u{2022} {} live session(s) \u{2022} {} resource(s){}",
                    project.name,
                    project.sessions,
                    project.resources.len(),
                    if project.truncated {
                        " (truncated)"
                    } else {
                        ""
                    },
                ));
                for (index, resource) in project.resources.iter().enumerate() {
                    ui.push_id(("resource", index), |ui| ui.label(resource));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_studio::design_system::Density;

    #[test]
    fn inactive_service_renders_without_changing_parent_style() {
        let ctx = egui::Context::default();
        design_system::legacy_host::configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                design_system::configure_density(&ctx, density);
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let parent_fill = ui.visuals().panel_fill;
                    AccessPanel::show(ui, None);
                    assert_eq!(ui.visuals().panel_fill, parent_fill);
                });
                output.textures_delta.clear();
            }
        }
    }
}
