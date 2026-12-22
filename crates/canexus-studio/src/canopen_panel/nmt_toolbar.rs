//! Selection-driven NMT controls. No hardware commands are dispatched here.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use canexus_core::event::ChannelId;
use canexus_plugin_canopen::canopen::{NmtCommand, NmtTarget, NodeId};
use eframe::egui;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Selection {
    pub(crate) channel: Option<ChannelId>,
    pub(crate) node: Option<NodeId>,
}

impl Selection {
    pub(crate) fn select_channel(&mut self, channel: ChannelId) {
        self.channel = Some(channel);
        self.node = None;
    }

    pub(crate) fn select_node(&mut self, channel: ChannelId, node: NodeId) {
        // A double click must never widen the destination to a broadcast.
        self.channel = Some(channel);
        self.node = Some(node);
    }

    pub(crate) fn target(self) -> Option<(ChannelId, NmtTarget)> {
        Some((
            self.channel?,
            self.node.map_or(NmtTarget::All, NmtTarget::Node),
        ))
    }

    fn label(self, name: Option<&str>) -> String {
        match self.target() {
            Some((channel, target)) => {
                let channel = channel_label(channel, name);
                match target {
                    NmtTarget::Node(node) => format!("{channel} / Node {}", node.get()),
                    NmtTarget::All => format!("{channel} / All nodes"),
                }
            }
            None => "Select a channel or node".into(),
        }
    }
}

pub(crate) fn channel_label(channel: ChannelId, name: Option<&str>) -> String {
    let logical = format!("CAN {}", channel.get() + 1);
    match name {
        Some(name) if !name.trim().is_empty() && name != logical => format!("{name} · {logical}"),
        _ => logical,
    }
}

#[derive(Default)]
pub(super) struct Toolbar {
    pending: Option<(Selection, NmtCommand)>,
}

const COMMANDS: [(NmtCommand, &str, &str); 5] = [
    (
        NmtCommand::Start,
        "Start",
        "Start remote node (Operational)",
    ),
    (NmtCommand::Stop, "Stop", "Stop remote node"),
    (
        NmtCommand::EnterPreOperational,
        "Pre-op",
        "Enter Pre-operational",
    ),
    (NmtCommand::ResetNode, "Reset node", "Reset node"),
    (
        NmtCommand::ResetCommunication,
        "Reset comm.",
        "Reset communication",
    ),
];

impl Toolbar {
    pub(super) fn cancel(&mut self) {
        self.pending = None;
    }

    fn reconcile(&mut self, selection: Selection, measuring: bool, permitted: bool) -> bool {
        let enabled = measuring && permitted && selection.target().is_some();
        if !enabled || self.pending.is_some_and(|(target, _)| target != selection) {
            self.cancel();
        }
        enabled
    }

    /// Return a user-confirmed exact destination and command. Broadcast
    /// confirmation is tied to both selection and command, never persisted.
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        destination: (Selection, Option<&str>),
        measuring: bool,
        permitted: bool,
        reason: &str,
        prefix: impl FnOnce(&mut egui::Ui),
    ) -> Option<(NmtTarget, NmtCommand)> {
        let (selection, name) = destination;
        let enabled = self.reconcile(selection, measuring, permitted);
        let target = selection.target().map(|(_, target)| target);
        let mut requested = None;
        ui.horizontal_wrapped(|ui| {
            prefix(ui);
            let destination = selection.label(name);
            if target == Some(NmtTarget::All) {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("{destination} · Broadcast"),
                );
            } else {
                ui.strong(&destination);
            }
            ui.separator();
            ui.strong("NMT");
            let compact = ui.available_width() < 455.0;
            for (command, label, tooltip) in COMMANDS {
                let button = ui.add_enabled(
                    enabled && target.is_some(),
                    egui::Button::new(if compact {
                        String::new()
                    } else {
                        format!("    {label}")
                    })
                    .min_size(egui::vec2(26.0, 24.0))
                    .sense(egui::Sense::click()),
                );
                let origin = egui::pos2(button.rect.left() + 10.0, button.rect.center().y);
                let color = ui.style().interact(&button).fg_stroke.color;
                paint_icon(ui.painter(), origin, color, command);
                if button
                    .on_hover_text(format!("{tooltip} · {destination}"))
                    .clicked()
                {
                    if target == Some(NmtTarget::All) {
                        self.pending = Some((selection, command));
                    } else if let Some(target) = target {
                        self.pending = None;
                        requested = Some((target, command));
                    }
                }
            }
        });
        if !measuring {
            ui.weak("Measurement stopped — start a measurement to send NMT");
        } else if !enabled {
            ui.weak(reason);
        }
        if let Some((_, command)) = self.pending {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "Send \"{}\" to every node on {}?",
                        crate::canopen_live::text::command(command),
                        selection
                            .channel
                            .map_or_else(String::new, |ch| channel_label(ch, name))
                    ),
                );
                if ui
                    .add(icon_button(ToolbarIcon::Send, "Confirm broadcast"))
                    .clicked()
                {
                    requested = Some((NmtTarget::All, command));
                    self.pending = None;
                }
                if ui.add(icon_button(ToolbarIcon::Close, "Cancel")).clicked() {
                    self.pending = None;
                }
            });
        }
        requested
    }
}

/// Draw small monochrome vector icons to avoid platform-specific glyphs.
fn paint_icon(
    painter: &egui::Painter,
    origin: egui::Pos2,
    color: egui::Color32,
    command: NmtCommand,
) {
    let point = |x: f32, y: f32| origin + egui::vec2(x, y);
    let stroke = egui::Stroke::new(1.5, color);
    let line = |a, b| {
        painter.line_segment([a, b], stroke);
    };
    match command {
        NmtCommand::Start => {
            painter.add(egui::Shape::convex_polygon(
                vec![point(-4.0, -5.0), point(5.0, 0.0), point(-4.0, 5.0)],
                color,
                egui::Stroke::NONE,
            ));
        }
        NmtCommand::Stop => {
            painter.rect_filled(
                egui::Rect::from_center_size(origin, egui::vec2(9.0, 9.0)),
                0.0,
                color,
            );
        }
        NmtCommand::EnterPreOperational => {
            line(point(-5.0, -3.0), point(5.0, -3.0));
            line(point(-5.0, 3.0), point(5.0, 3.0));
            painter.circle_filled(point(-1.0, -3.0), 2.0, color);
            painter.circle_filled(point(2.0, 3.0), 2.0, color);
        }
        NmtCommand::ResetNode => {
            painter.add(egui::Shape::line(
                vec![
                    point(4.0, -3.0),
                    point(0.0, -5.0),
                    point(-4.0, -3.0),
                    point(-5.0, 1.0),
                    point(-2.0, 5.0),
                    point(3.0, 4.0),
                    point(5.0, 0.0),
                ],
                stroke,
            ));
            line(point(4.0, -3.0), point(1.0, -3.0));
            line(point(4.0, -3.0), point(4.0, -6.0));
        }
        NmtCommand::ResetCommunication => {
            line(point(-5.0, -3.0), point(5.0, -3.0));
            line(point(5.0, -3.0), point(2.0, -6.0));
            line(point(5.0, -3.0), point(2.0, 0.0));
            line(point(5.0, 3.0), point(-5.0, 3.0));
            line(point(-5.0, 3.0), point(-2.0, 0.0));
            line(point(-5.0, 3.0), point(-2.0, 6.0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_measurement_cancels_broadcast_even_with_a_valid_selection_and_grant() {
        let mut selection = Selection::default();
        selection.select_channel(ChannelId::new(0));
        let mut toolbar = Toolbar {
            pending: Some((selection, NmtCommand::Start)),
        };
        assert!(toolbar.reconcile(selection, true, true));
        assert!(toolbar.pending.is_some());
        assert!(!toolbar.reconcile(selection, false, true));
        assert!(toolbar.pending.is_none());
        assert!(toolbar.reconcile(selection, true, true));
        assert!(toolbar.pending.is_none());
        assert!(!toolbar.reconcile(selection, true, false));
        assert!(!toolbar.reconcile(Selection::default(), true, true));
    }

    #[test]
    fn exact_channel_and_node_selection_never_broadcasts_without_a_channel() {
        let mut selection = Selection::default();
        let a = ChannelId::new(0);
        let b = ChannelId::new(1);
        let node = NodeId::new(5).unwrap();
        assert_eq!(selection.target(), None);
        selection.select_node(a, node);
        assert_eq!(selection.target(), Some((a, NmtTarget::Node(node))));
        selection.select_node(a, node);
        assert_eq!(selection.target(), Some((a, NmtTarget::Node(node))));
        selection.select_channel(a);
        assert_eq!(selection.target(), Some((a, NmtTarget::All)));
        selection.select_node(a, node);
        selection.select_channel(b);
        assert_eq!(selection.label(Some("Drive")), "Drive · CAN 2 / All nodes");
        assert_eq!(selection.target(), Some((b, NmtTarget::All)));
        selection.select_node(b, node);
        assert_eq!(selection.target(), Some((b, NmtTarget::Node(node))));
    }
}
