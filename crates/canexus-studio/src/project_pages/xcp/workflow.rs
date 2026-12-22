//! Guided XCP workflow: one compact row of steps and the next action.
//!
//! The steps only describe the current configuration and live state. They
//! never connect, authorize or transmit; a suggested route is applied only
//! when the user clicks it, and every protected operation keeps its own
//! explicit confirmation in the link check.
use super::{components, egui, StatusKind};
use crate::toolbar_icons::ToolbarIcon;

/// Progress of one workflow step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Progress {
    Done,
    Current,
    Pending,
}

/// One step as shown in the row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Step {
    pub title: &'static str,
    pub progress: Progress,
    /// Short state, also the hover text of the step.
    pub detail: String,
}

/// CAN route the measurement can use, offered as one explicit click.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Route {
    pub channel: u32,
    pub master: u32,
    pub slave: u32,
    pub extended: bool,
}

/// Live measurement state relevant to XCP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Capture {
    /// No measurement with a transmit link is running.
    Stopped,
    /// Running, but transmission is not ready (listen-only or refused).
    NotArmed,
    /// Running, but neither the ECU's nor the chosen channel transmits.
    AmbiguousChannel,
    /// Running and ready on this desktop channel.
    Ready { channel: u32, simulated: bool },
}

/// XCP session state of the measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Session {
    Idle,
    Busy,
    Measuring,
}

/// Everything the workflow is derived from; no references into the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Facts {
    pub firmware: Option<String>,
    pub inspected: bool,
    pub signals: usize,
    pub capture: Capture,
    /// The configured route matches the running measurement.
    pub route_ready: bool,
    /// CAN IDs known from the ECU definition or the simulated ECU.
    pub known_ids: Option<(u32, u32, bool)>,
    pub session: Session,
}

/// The single action the workflow offers for the current step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Next {
    /// Guidance only; the action lives in another widget or the toolbar.
    Hint(String),
    /// Apply this route to the widget (no transmission).
    UseRoute(Route, String),
    /// Configure and confirm in the link check below.
    Confirm(String),
    /// Nothing left to do.
    Done(String),
}

/// CAN channels are shown 1-based like everywhere else on the desktop.
pub(super) fn can_name(channel: u32) -> String {
    format!("CAN {}", channel.saturating_add(1))
}

/// Derives the steps and the next action from the current facts.
pub(super) fn plan(facts: &Facts) -> (Vec<Step>, Next) {
    let mut next = None;
    let mut step = |title, done: bool, detail: String, action: &mut dyn FnMut() -> Next| {
        let progress = if done {
            Progress::Done
        } else if next.is_none() {
            next = Some(action());
            Progress::Current
        } else {
            Progress::Pending
        };
        Step {
            title,
            progress,
            detail,
        }
    };
    let firmware = step(
        "Firmware",
        facts.inspected,
        match (&facts.firmware, facts.inspected) {
            (Some(name), true) => name.clone(),
            (Some(name), false) => format!("{name} · not inspected"),
            (None, _) => "No ELF selected".into(),
        },
        &mut || {
            Next::Hint(if facts.firmware.is_some() {
                "Inspect the ELF in the Symbol Explorer.".into()
            } else {
                "Choose the firmware ELF in the Symbol Explorer.".into()
            })
        },
    );
    let signals = step(
        "Signals",
        facts.signals > 0,
        match facts.signals {
            0 => "None selected".into(),
            1 => "1 signal".into(),
            n => format!("{n} signals"),
        },
        &mut || {
            Next::Hint(
                "Add signals with + Signal in a plot or value display, or in the Symbol Explorer."
                    .into(),
            )
        },
    );
    let measurement = step(
        "Measurement",
        matches!(facts.capture, Capture::Ready { .. }),
        match &facts.capture {
            Capture::Stopped => "Stopped".into(),
            Capture::NotArmed => "Running · TX not ready".into(),
            Capture::AmbiguousChannel => "Running · ECU channel without TX".into(),
            Capture::Ready { channel, simulated } => format!(
                "{} · {}",
                can_name(*channel),
                if *simulated {
                    "simulated ECU"
                } else {
                    "physical"
                }
            ),
        },
        &mut || {
            Next::Hint(match facts.capture {
                Capture::Stopped => {
                    "Start the measurement with Start in the toolbar (with transmission on the ECU's CAN channel)."
                        .into()
                }
                Capture::NotArmed => {
                    "Restart the measurement with a transmit-capable channel.".into()
                }
                _ => "Restart the measurement with transmission on the ECU's CAN channel.".into(),
            })
        },
    );
    let route_detail = if facts.route_ready {
        match (&facts.capture, facts.known_ids) {
            (Capture::Ready { channel, .. }, Some((master, slave, _))) => {
                format!("{} · {master:X} → {slave:X}", can_name(*channel))
            }
            _ => "Ready".into(),
        }
    } else {
        "Not set".into()
    };
    let route = step("Route", facts.route_ready, route_detail, &mut || {
        match (&facts.capture, facts.known_ids) {
            (Capture::Ready { channel, .. }, Some((master, slave, extended))) => {
                let route = Route {
                    channel: *channel,
                    master,
                    slave,
                    extended,
                };
                let text = format!(
                    "Use {} with master {master:X} and slave {slave:X}{}.",
                    can_name(*channel),
                    if extended { " (29-bit)" } else { "" }
                );
                Next::UseRoute(route, text)
            }
            _ => Next::Hint(
                "Enter the ECU's master and slave CAN IDs under CAN route, or add them to the ECU definition."
                    .into(),
            ),
        }
    });
    let daq = step(
        "Measure",
        facts.session == Session::Measuring,
        match facts.session {
            Session::Idle => "Not connected".into(),
            Session::Busy => "Connected".into(),
            Session::Measuring => "DAQ running".into(),
        },
        &mut || {
            Next::Confirm(match facts.session {
                Session::Busy => "Session open. Start DAQ or disconnect in the toolbar above.".into(),
                _ if matches!(facts.capture, Capture::Ready { simulated: true, .. }) => {
                    "Choose Use simulated ECU settings below, validate, confirm and start DAQ."
                        .into()
                }
                _ => "Check the DAQ settings and ECU identity below, validate, confirm and start DAQ."
                    .into(),
            })
        },
    );
    let next = next.unwrap_or_else(|| {
        Next::Done("DAQ is running. Values appear in the plots and value widgets.".into())
    });
    (vec![firmware, signals, measurement, route, daq], next)
}

/// Draws the step row and the next action; returns a route the user chose.
pub(super) fn show(ui: &mut egui::Ui, facts: &Facts) -> Option<Route> {
    let (steps, next) = plan(facts);
    let mut chosen = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (index, step) in steps.iter().enumerate() {
            if index > 0 {
                ui.weak("›");
            }
            let (kind, icon) = match step.progress {
                Progress::Done => (StatusKind::Success, ToolbarIcon::Success),
                Progress::Current => (StatusKind::Info, ToolbarIcon::ArrowDown),
                Progress::Pending => (StatusKind::Neutral, ToolbarIcon::More),
            };
            pill(ui, kind, icon, &format!("{} {}", index + 1, step.title))
                .on_hover_text(&step.detail);
        }
    });
    ui.horizontal_wrapped(|ui| match &next {
        Next::Hint(text) | Next::Confirm(text) => {
            ui.strong("Next:");
            ui.label(text);
        }
        Next::UseRoute(route, text) => {
            ui.strong("Next:");
            ui.label(text);
            if components::button(ui, components::ButtonKind::Primary, "Use this route", true)
                .on_hover_text("Sets channel, CAN IDs and the capture source of this widget. Nothing is transmitted.")
                .clicked()
            {
                chosen = Some(route.clone());
            }
        }
        Next::Done(text) => {
            components::status(ui, StatusKind::Success, text);
        }
    });
    chosen
}

/// A step pill whose size is known before placement, so the row wraps on
/// narrow docks instead of widening the widget.
fn pill(ui: &mut egui::Ui, kind: StatusKind, icon: ToolbarIcon, text: &str) -> egui::Response {
    let (fill, color) = kind.container(ui.visuals());
    let galley = egui::WidgetText::from(egui::RichText::new(text).small().color(color))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
    let icon_size = crate::toolbar_icons::SMALL_BUTTON_ICON_SIZE;
    let pad = egui::vec2(8.0, 3.0);
    let size = egui::vec2(
        pad.x * 2.0 + icon_size + 4.0 + galley.size().x,
        pad.y * 2.0 + galley.size().y.max(icon_size),
    );
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::same(10), fill);
        let icon_center = egui::pos2(rect.left() + pad.x + icon_size / 2.0, rect.center().y);
        crate::toolbar_icons::paint_icon(
            painter,
            icon,
            icon_center,
            icon_size / 16.0,
            egui::Stroke::new(1.5, color),
        );
        let text_pos = egui::pos2(
            rect.left() + pad.x + icon_size + 4.0,
            rect.center().y - galley.size().y / 2.0,
        );
        painter.galley(text_pos, galley, color);
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            firmware: Some("ecu.elf".into()),
            inspected: true,
            signals: 2,
            capture: Capture::Ready {
                channel: 0,
                simulated: false,
            },
            route_ready: true,
            known_ids: Some((0x7FD, 0x7FE, false)),
            session: Session::Idle,
        }
    }

    fn progress(facts: &Facts) -> Vec<Progress> {
        plan(facts).0.into_iter().map(|s| s.progress).collect()
    }

    #[test]
    fn the_first_open_step_is_current_and_later_ones_pending() {
        let mut f = facts();
        f.inspected = false;
        f.signals = 0;
        assert_eq!(
            progress(&f),
            [
                Progress::Current,
                Progress::Pending,
                Progress::Done,
                Progress::Done,
                Progress::Pending
            ]
        );
        assert!(matches!(plan(&f).1, Next::Hint(text) if text.contains("Inspect")));
    }

    #[test]
    fn a_running_measurement_offers_the_known_route_without_transmitting() {
        let mut f = facts();
        f.route_ready = false;
        let (_, next) = plan(&f);
        assert_eq!(
            next,
            Next::UseRoute(
                Route {
                    channel: 0,
                    master: 0x7FD,
                    slave: 0x7FE,
                    extended: false
                },
                "Use CAN 1 with master 7FD and slave 7FE.".into()
            )
        );
        f.known_ids = None;
        assert!(matches!(plan(&f).1, Next::Hint(text) if text.contains("CAN IDs")));
    }

    #[test]
    fn a_stopped_measurement_asks_for_start_and_daq_finishes_the_flow() {
        let mut f = facts();
        f.capture = Capture::Stopped;
        f.route_ready = false;
        assert!(matches!(plan(&f).1, Next::Hint(text) if text.contains("Start")));
        let mut f = facts();
        assert!(matches!(plan(&f).1, Next::Confirm(_)));
        f.session = Session::Measuring;
        assert!(progress(&f).iter().all(|p| *p == Progress::Done));
        assert!(matches!(plan(&f).1, Next::Done(_)));
    }
}
