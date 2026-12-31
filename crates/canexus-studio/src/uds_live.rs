//! UDS on the measurement bus: route, permissions, running request and the
//! exchanges seen on the channel. The capture worker owns every TX decision.
use crate::{
    capture::{Snapshot, TxLink},
    diagnostics::{link_label, Access, Diagnostics, Outcome},
    send_engine::{
        uds::{Phase, Request as BusRequest, Status},
        TxCommand,
    },
};
use canexus_core::{can::CanId, event::ChannelId, uds::Request};
use canexus_plugin_uds::{
    observer::{duration as time, summary},
    session::{Format, Progress},
    Exchange, Route,
};
use canexus_studio::design_system::components::{self as ds, ButtonKind, ChromeKind, StatusKind};
use eframe::egui;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);
/// Default wait for the first response frame. It has to cover P2 of the ECU
/// and the delivery of the frames to this program.
const DEFAULT_TIMEOUT_MS: u32 = 1000;

/// A request whose result is not in the history yet. It keeps its own link,
/// because the measurement can end first.
struct Waiting {
    ticket: u64,
    request: Request,
    route: Route,
    link: TxLink,
}

/// State of the measurement bus as a diagnostic target.
pub(crate) struct Bus {
    epoch: u64,
    channel: Option<u32>,
    profile_channel: Option<String>,
    request: String,
    response: String,
    timeout_ms: u32,
    /// Functional request instead of one to a single ECU.
    all_ecus: bool,
    fd: bool,
    bit_rate_switch: bool,
    /// Allowed for one measurement only.
    access: Access,
    waiting: Option<Waiting>,
    notice: String,
    code: String,
    description: String,
}

impl Default for Bus {
    fn default() -> Self {
        Self {
            epoch: 0,
            channel: None,
            profile_channel: None,
            request: "7E0".into(),
            response: "7E8".into(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            all_ecus: false,
            fd: false,
            bit_rate_switch: true,
            access: Access::default(),
            waiting: None,
            notice: String::new(),
            code: String::new(),
            description: String::new(),
        }
    }
}

fn parse_id(text: &str) -> Option<CanId> {
    let text = text.trim();
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if text.is_empty() || text.len() > 8 || !text.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let id = u32::from_str_radix(text, 16).ok()?;
    if text.len() > 3 {
        CanId::extended(id)
    } else {
        CanId::standard(id as u16)
    }
}

fn unanswered(pending: u32) -> &'static str {
    if pending == 0 {
        "No answer"
    } else {
        "No final answer"
    }
}

pub(crate) fn inspect(ui: &mut egui::Ui, x: &Exchange) -> Option<u64> {
    let mut jump = None;
    ds::tree_branch(
        ui,
        ("uds-transaction", x.frames[0].sequence),
        "UDS transaction",
        |ui| {
            ui.strong(summary(x));
            let mut route = format!(
                "CAN {} · 0x{:X}",
                x.route.channel.get() + 1,
                x.route.request.raw()
            );
            if !x.route.is_functional() {
                route.push_str(&format!(" → 0x{:X}", x.route.response.raw()));
            }
            ui.label(route);
            ui.label(x.request.to_string());
            if x.result.is_some() {
                ui.label(format!(
                    "First reply {} · Total {}",
                    time(x.first_response_ns),
                    time(x.elapsed_ns)
                ));
            }
            ui.label("ISO-TP frames · select a sequence to jump");
            ui.horizontal_wrapped(|ui| {
                for id in &x.frames {
                    if ds::button(ui, ButtonKind::Quiet, &format!("#{}", id.sequence), true)
                        .clicked()
                    {
                        jump = Some(id.sequence);
                    }
                }
            });
            if x.omitted > 0 {
                ui.label(format!("{} intermediate frames omitted", x.omitted));
            }
        },
    );
    jump
}

/// Portable physical route. Channel names are resolved by the project.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub channel: String,
    pub request_id: String,
    pub response_id: String,
    pub timeout_ms: u32,
    #[serde(default)]
    pub can_fd: bool,
    #[serde(default)]
    pub bit_rate_switch: bool,
}

impl Target {
    pub fn validate(&self) -> Result<(), String> {
        let request = parse_id(&self.request_id).ok_or("Invalid request CAN ID")?;
        let response = parse_id(&self.response_id).ok_or("Invalid response CAN ID")?;
        if request == response
            || Some(request) == CanId::standard(0x7df)
            || Some(request) == CanId::extended(0x18db33f1)
        {
            return Err("Choose a physical request ID and a distinct response ID".into());
        }
        if !(50..=10_000).contains(&self.timeout_ms) || (self.bit_rate_switch && !self.can_fd) {
            return Err("Check timeout (50–10000 ms) and CAN FD settings".into());
        }
        Ok(())
    }
}

impl Bus {
    pub(crate) fn resolve_profile_channel(&mut self, channels: &[String]) {
        if let Some(name) = &self.profile_channel {
            self.channel = channels.iter().position(|c| c == name).map(|i| i as u32);
        }
    }

    pub(crate) fn offline_profile(&mut self, ui: &mut egui::Ui, channels: &[String]) {
        let selected = self.channel.unwrap_or(0) as usize;
        let name = channels
            .get(selected)
            .map_or("Missing channel", String::as_str);
        ds::combo(ui, "profile-channel", "Measurement channel", name, |ui| {
            for (index, channel) in channels.iter().enumerate() {
                if ui.selectable_label(index == selected, channel).clicked() {
                    self.channel = Some(index as u32);
                    self.profile_channel = Some(channel.clone());
                }
            }
        });
        for (text, label) in [
            (&mut self.request, "Request ID"),
            (&mut self.response, "Response ID"),
        ] {
            let invalid = parse_id(text).is_none();
            ds::text_field(
                ui,
                label,
                egui::TextEdit::singleline(text).desired_width(100.0),
                invalid,
            );
        }
        ds::numeric_field(
            ui,
            "Reply timeout",
            egui::DragValue::new(&mut self.timeout_ms)
                .range(50..=10_000)
                .suffix(" ms"),
        );
        ds::checkbox(ui, &mut self.fd, "CAN FD");
        if self.fd {
            ds::checkbox(ui, &mut self.bit_rate_switch, "Bit rate switch");
        }
    }

    pub(crate) fn profile_target(&self, channels: &[String]) -> Result<Target, String> {
        if self.all_ecus {
            return Err("Select a single ECU first".into());
        }
        if self.channel.is_none() && self.profile_channel.is_some() {
            return Err("Missing profile channel".into());
        }
        let channel = channels
            .get(self.channel.unwrap_or(0) as usize)
            .ok_or("No matching project channel")?;
        let target = Target {
            channel: channel.clone(),
            request_id: self.request.trim().into(),
            response_id: self.response.trim().into(),
            timeout_ms: self.timeout_ms,
            can_fd: self.fd,
            bit_rate_switch: self.fd && self.bit_rate_switch,
        };
        target.validate()?;
        Ok(target)
    }

    pub(crate) fn apply_target(
        &mut self,
        target: &Target,
        channels: &[String],
    ) -> Result<(), String> {
        if self.waiting.is_some() {
            return Err("Wait for the current exchange to finish".into());
        }
        target.validate()?;
        let channel = channels
            .iter()
            .position(|name| name == &target.channel)
            .ok_or("Unknown project channel")?;
        self.channel = Some(channel as u32);
        self.profile_channel = Some(target.channel.clone());
        self.all_ecus = false;
        self.request.clone_from(&target.request_id);
        self.response.clone_from(&target.response_id);
        self.fd = target.can_fd;
        self.bit_rate_switch = target.bit_rate_switch;
        self.timeout_ms = target.timeout_ms;
        self.access = Access::default();
        Ok(())
    }
}

impl Bus {
    fn route(&self) -> Option<Route> {
        let route = Route {
            channel: ChannelId::new(self.channel?),
            request: parse_id(&self.request)?,
            response: parse_id(&self.response)?,
        };
        (route.request != route.response).then_some(route)
    }

    /// All ECUs of the channel, with identifiers as long as the entered ones.
    fn everyone(&self) -> Option<Route> {
        let extended = parse_id(&self.request).is_some_and(|id| id.is_extended());
        Route::all_ecus(ChannelId::new(self.channel?), extended)
    }

    /// Where the next request goes.
    fn target_route(&self) -> Option<Route> {
        if self.all_ecus {
            self.everyone()
        } else {
            self.route()
        }
    }

    fn format(&self) -> Format {
        if self.fd {
            Format::Fd {
                bit_rate_switch: self.bit_rate_switch,
            }
        } else {
            Format::Classic
        }
    }

    /// Takes over a new measurement and the result of a finished request.
    /// Returns the history entry of that result.
    pub(crate) fn sync(
        &mut self,
        snapshot: &Snapshot,
        tx: Option<&TxLink>,
        history: &mut Diagnostics,
    ) -> Option<u64> {
        if self.epoch != snapshot.epoch {
            self.epoch = snapshot.epoch;
            // Permissions never carry over to another measurement.
            self.access = Access::default();
            self.notice.clear();
        }
        if let Some(tx) = tx {
            let channels = tx.target().transmit_channels();
            if self.profile_channel.is_none() && self.channel.is_none_or(|c| !channels.contains(&c))
            {
                self.channel = channels.first().copied();
            }
        }
        let waiting = self.waiting.as_ref()?;
        let (live, status) = waiting.link.uds_status();
        let number = match &status.phase {
            Phase::Done(reports) if status.ticket == waiting.ticket => {
                let mut numbers = reports.iter().map(|report| history.record_report(report));
                let first = numbers.next()?;
                numbers.for_each(drop);
                first
            }
            Phase::Refused(reason) if status.ticket == waiting.ticket => {
                history.record_unsent(&waiting.request, waiting.route, failed(reason))
            }
            Phase::Active(_) if !live && status.ticket == waiting.ticket => history.record_unsent(
                &waiting.request,
                waiting.route,
                failed("The measurement ended during the request"),
            ),
            // The worker ended before it took the request.
            _ if !live => history.record_unsent(
                &waiting.request,
                waiting.route,
                failed("The measurement ended before the request was sent"),
            ),
            _ => return None,
        };
        self.waiting = None;
        Some(number)
    }

    pub(crate) fn busy(&self) -> bool {
        self.waiting.is_some()
    }

    pub(crate) fn measurement_address(&self, channels: &[String]) -> Option<String> {
        if self.all_ecus {
            return None;
        }
        let route = self.route()?;
        let channel = self.channel? as usize;
        let name = channels
            .get(channel)
            .map_or_else(|| format!("#{}", channel + 1), Clone::clone);
        if self
            .everyone()
            .is_some_and(|broadcast| broadcast.request == route.request)
        {
            return None;
        }
        let id = |id: CanId| {
            if id.is_extended() {
                format!("{:08X}", id.raw())
            } else {
                format!("{:03X}", id.raw())
            }
        };
        let format = if !self.fd {
            "CAN"
        } else if self.bit_rate_switch {
            "FD+BRS"
        } else {
            "FD"
        };
        Some(format!(
            "{name} · {format} {} → {}",
            id(route.request),
            id(route.response)
        ))
    }

    pub(crate) fn is_broadcast(&self) -> bool {
        self.all_ecus
    }

    pub(crate) fn blocked_reason(&self, request: &Request) -> Option<String> {
        self.access.blocked_reason(request)
    }

    /// Whether a request can be sent now, or why not.
    pub(crate) fn problem(&self, tx: &TxLink) -> Option<String> {
        if self.waiting.is_some() {
            return Some("A request is still running".into());
        }
        let Some(channel) = self.channel else {
            return Some("No channel of this measurement can send".into());
        };
        if self.profile_channel.is_some() && !tx.target().transmit_channels().contains(&channel) {
            return Some("Profile channel unavailable. Choose a channel explicitly.".into());
        }
        if let Some(reason) = tx.target().channel_problem(channel) {
            return Some(reason);
        }
        if let Some(reason) = tx.target().fd_problem(channel).filter(|_| self.fd) {
            return Some(reason);
        }
        if self.target_route().is_none() {
            return Some("Enter two different CAN IDs".into());
        }
        (!tx.uds_status().0).then(|| "The measurement is not ready to send".into())
    }

    /// Sends `request`, or records why it was blocked. Returns the history
    /// entry of a blocked or refused request.
    pub(crate) fn send(
        &mut self,
        request: Request,
        snapshot: &Snapshot,
        tx: &TxLink,
        history: &mut Diagnostics,
    ) -> Result<Option<u64>, String> {
        if let Some(problem) = self.problem(tx) {
            return Err(problem);
        }
        let route = self.target_route().ok_or("Enter two different CAN IDs")?;
        if let Some(reason) = self.access.blocked_reason(&request) {
            let outcome = Outcome::Blocked(reason);
            return Ok(Some(history.record_unsent(&request, route, outcome)));
        }
        // The Trace names the frames of this pair as well.
        if !self.all_ecus {
            self.decode_in_trace(snapshot);
        }
        let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
        tx.send(TxCommand::Uds(Box::new(BusRequest {
            ticket,
            route,
            format: self.format(),
            request: request.clone(),
            authorization: self.access.authorization(),
            timeout: Duration::from_millis(u64::from(self.timeout_ms)),
        })))
        .map_err(|error| format!("The measurement did not take the request ({error:?})"))?;
        self.waiting = Some(Waiting {
            ticket,
            request,
            route,
            link: tx.clone(),
        });
        Ok(None)
    }

    fn known(&self, snapshot: &Snapshot) -> bool {
        self.route().is_some_and(|route| {
            Route::usual(route.channel, route.request) == Some(route)
                || snapshot.transfers.uds.custom() == Some(route)
        })
    }

    fn decode_in_trace(&self, snapshot: &Snapshot) -> bool {
        self.known(snapshot)
            || self
                .route()
                .is_some_and(|route| snapshot.transfers.uds.configure(route))
    }

    /// Channel, identifiers, permissions and the state of the ECU.
    pub(crate) fn target(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot, tx: &TxLink) {
        let (_, status) = tx.uds_status();
        let route = self.route();
        ds::toolbar_group(ui, |ui| {
            for channel in tx.target().transmit_channels() {
                let label = format!("CAN {}", channel + 1);
                if ds::toggle_button(ui, self.channel == Some(channel), &label, true).clicked() {
                    self.channel = Some(channel);
                    self.profile_channel = None;
                }
            }
            for (label, text) in [
                ("Request ID", &mut self.request),
                ("Response ID", &mut self.response),
            ] {
                let invalid = parse_id(text).is_none();
                ui.add_enabled_ui(!self.all_ecus, |ui| {
                    ds::text_field(
                        ui,
                        label,
                        egui::TextEdit::singleline(text).desired_width(80.0),
                        invalid,
                    )
                })
                .inner
                .on_hover_text("Hexadecimal: up to 3 digits for 11 bit, 4 to 8 digits for 29 bit");
            }
            let everyone = if parse_id(&self.request).is_some_and(|id| id.is_extended()) {
                "All ECUs (18DB33F1)"
            } else {
                "All ECUs (7DF)"
            };
            ds::checkbox(ui, &mut self.all_ecus, everyone).on_hover_text(
                "Send one request that every ECU of the channel receives. Each ECU that answers within the reply timeout gets its own entry.",
            );
            ds::numeric_field(
                ui,
                "Reply timeout",
                egui::DragValue::new(&mut self.timeout_ms)
                    .range(50..=10_000)
                    .suffix(" ms"),
            )
            .on_hover_text("Longest wait for the first frame of the answer");
            ds::checkbox(ui, &mut self.fd, "CAN FD").on_hover_text(
                "Send requests as CAN FD frames of up to 64 bytes. The ECU has to answer with CAN FD as well.",
            );
            if self.fd {
                ds::checkbox(ui, &mut self.bit_rate_switch, "Bit rate switch")
                    .on_hover_text("Send the data at the data bit rate of the channel");
            }
            if !self.known(snapshot)
                && ds::button(ui, ButtonKind::Quiet, "Decode in Trace", route.is_some())
                    .on_hover_text("Name the frames of this pair in the Trace without sending")
                    .clicked()
            {
                self.notice = if self.decode_in_trace(snapshot) {
                    String::new()
                } else {
                    "The Trace decodes 7E0 to 7EF and 18DAxxF1 only in the standard pairs".into()
                };
            }
        });
        ui.horizontal_wrapped(|ui| {
            ds::checkbox(
                ui,
                &mut self.access.state_changing,
                "Allow state-changing requests",
            )
            .on_hover_text(
                "Other sessions, reset, write and clear. Valid until this measurement ends.",
            );
            ds::checkbox(ui, &mut self.access.raw, "Allow unmodelled raw services").on_hover_text(
                "Services without a form can change the ECU as well. Valid until this measurement ends.",
            );
            let kept = route.map(|route| (route, self.format()));
            let mut keep = kept.is_some() && status.keep_alive == kept;
            if ui
                .add_enabled_ui(route.is_some() && (keep || !self.all_ecus), |ui| {
                    ds::checkbox(ui, &mut keep, "Keep session active")
                })
                .inner
                .on_hover_text(
                    "Sends Tester Present to the ECU with these CAN IDs every 2 s while it is in another session than Default",
                )
                .changed()
                && tx.send(TxCommand::UdsKeepAlive(kept.filter(|_| keep))).is_err()
            {
                self.notice = "The measurement did not take the command".into();
            }
        });
        self.state(ui, tx, route, &status);
    }

    fn state(&self, ui: &mut egui::Ui, tx: &TxLink, route: Option<Route>, status: &Status) {
        ui.horizontal_wrapped(|ui| {
            if self.waiting.is_some() {
                let text = match &status.phase {
                    Phase::Active(Progress::Sending { sent, total }) if *sent > 0 => {
                        format!("Sending {sent} of {total} bytes")
                    }
                    Phase::Active(Progress::Receiving { received, total }) => {
                        format!("Receiving {received} of {total} bytes")
                    }
                    Phase::Active(Progress::Waiting { pending }) if *pending > 0 => {
                        format!("The ECU needs more time ({pending} × NRC 0x78)")
                    }
                    Phase::Active(Progress::Collecting { ecus }) => {
                        format!("Waiting for all ECUs · {ecus} answered")
                    }
                    _ => "Waiting for the ECU".into(),
                };
                ds::status(ui, StatusKind::Info, &text);
                ui.ctx().request_repaint_after(Duration::from_millis(30));
            } else if let Some(problem) = self.problem(tx) {
                ds::status(ui, StatusKind::Warning, &problem);
            } else {
                ds::status(ui, StatusKind::Success, "Ready to send");
            }
            if self.all_ecus {
                ui.label("Sessions vary by ECU");
            } else if let Some(route) = route {
                let session = status.session(route);
                let name = session
                    .map(crate::diagnostics::session_label)
                    .unwrap_or_else(|| "Unknown".into());
                ds::status(
                    ui,
                    StatusKind::Info,
                    &format!("Last recorded session · {name}"),
                );
                if status.keep_alive == Some((route, self.format())) {
                    ui.label("Tester Present · every 2 s outside Default");
                }
            }
            if let Some(reason) = &status.keep_alive_ended {
                ds::status(
                    ui,
                    StatusKind::Warning,
                    &format!("Session is no longer kept active: {reason}"),
                );
            }
            if !self.notice.is_empty() {
                ui.label(&self.notice);
            }
        });
    }

    /// Exchanges of any tester on the channel, and the names for them.
    pub(crate) fn observed(&mut self, ui: &mut egui::Ui, snapshot: &Snapshot) {
        let log = &snapshot.transfers.uds;
        let Some(channel) = self.channel else { return };
        let rows = log.recent(ChannelId::new(channel));
        ds::tree_branch(
            ui,
            "uds-observed",
            &format!("Seen on CAN {} ({})", channel + 1, rows.len()),
            |ui| {
                if rows.is_empty() {
                    ds::empty_state(ui, "No requests yet. One without an answer appears after 5 s or with the next request.");
                    return;
                }
                egui::ScrollArea::both()
                    .id_salt("uds-observed-scroll")
                    .max_height(240.0)
                    .show(ui, |ui| {
                        egui::Grid::new("uds-rows").striped(true).show(ui, |ui| {
                            for title in [
                                "ECU",
                                "Request",
                                "Result",
                                "Value",
                                "First reply",
                                "Total",
                                "Pending",
                            ] {
                                ui.strong(title);
                            }
                            ui.end_row();
                            for x in rows {
                                if x.route.is_functional() {
                                    ui.label("All ECUs");
                                } else {
                                    ui.monospace(format!("0x{:X}", x.route.response.raw()));
                                }
                                ui.label(x.request.to_string());
                                match x.result {
                                    Some(result) => ui.label(result.to_string()),
                                    None => {
                                        ds::status(ui, StatusKind::Warning, unanswered(x.pending))
                                    }
                                };
                                ui.label(x.value.as_deref().unwrap_or("—"));
                                for ns in [x.first_response_ns, x.elapsed_ns] {
                                    let missing = x.result.is_none() && ns.is_none();
                                    ui.label(if missing { "—".into() } else { time(ns) });
                                }
                                ui.label(x.pending.to_string());
                                ui.end_row();
                            }
                        });
                    });
            },
        );
        ds::tree_branch(ui, "uds-catalog", "Names of DIDs and DTCs", |ui| {
            ui.label("4 hex digits for a DID with text, 6 for a DTC. Used for new replies in the Trace and in the list above.");
            ds::toolbar_group(ui, |ui| {
                ds::text_field(
                    ui,
                    "Code",
                    egui::TextEdit::singleline(&mut self.code)
                        .char_limit(6)
                        .desired_width(80.0),
                    false,
                );
                ds::text_field(
                    ui,
                    "Name",
                    egui::TextEdit::singleline(&mut self.description)
                        .char_limit(64)
                        .desired_width(200.0),
                    false,
                );
                if ds::button(ui, ButtonKind::Quiet, "Add name", true).clicked() {
                    self.notice = if log.describe(&self.code, &self.description) {
                        format!("Name added for {}", self.code)
                    } else {
                        "Check the code and the name".into()
                    };
                }
            });
        });
    }

    /// Short description of the target for the editor.
    pub(crate) fn label(&self) -> String {
        self.target_route()
            .map_or_else(|| "the ECU".into(), link_label)
    }
}

fn failed(reason: &str) -> Outcome {
    Outcome::Failed(reason.to_owned())
}

/// Switches between the measurement bus and the built-in demo ECU.
pub(crate) fn target_switch(ui: &mut egui::Ui, demo: &mut bool) {
    ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
        if ds::toggle_button(ui, !*demo, "Measurement bus", true).clicked() {
            *demo = false;
        }
        if ds::toggle_button(ui, *demo, "Demo ECU without bus", true).clicked() {
            *demo = true;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn named_channel_survives_reordering_and_never_falls_back_when_missing() {
        let mut bus = Bus::default();
        bus.access.raw = true;
        bus.access.state_changing = true;
        let channels = ["body".to_owned(), "engine".to_owned()];
        let mut target = bus.profile_target(&channels).unwrap();
        target.channel = "engine".into();
        target.request_id = "000007E0".into();
        bus.apply_target(&target, &channels).unwrap();
        assert!(!bus.access.raw && !bus.access.state_changing);
        assert_eq!(bus.channel, Some(1));
        assert!(bus.route().unwrap().request.is_extended());
        bus.resolve_profile_channel(&channels[1..]);
        assert_eq!(bus.channel, Some(0));
        bus.resolve_profile_channel(&channels[..1]);
        assert!(bus.channel.is_none());
        assert!(bus.route().is_none());
    }

    #[test]
    fn polling_never_accepts_functional_request_addresses() {
        let mut bus = Bus {
            channel: Some(0),
            ..Bus::default()
        };
        assert!(bus.measurement_address(&[]).is_some());
        bus.all_ecus = true;
        assert!(bus.measurement_address(&[]).is_none());
        bus.all_ecus = false;
        for id in ["7DF", "18DB33F1"] {
            bus.request = id.into();
            assert!(bus.measurement_address(&[]).is_none());
        }
    }

    #[test]
    fn route_format_preserves_ide() {
        assert_eq!(parse_id("7E0"), CanId::standard(0x7e0));
        assert_eq!(parse_id("000007E0"), CanId::extended(0x7e0));
        for invalid in ["800", "-", "20000000", ""] {
            assert_eq!(parse_id(invalid), None);
        }
    }

    /// The path of the panel: a virtual measurement hosts the simulated ECU,
    /// the worker authorizes and sends, the Trace decodes the same frames.
    #[test]
    fn a_virtual_measurement_answers_reads_and_permitted_writes() {
        use crate::{
            capture::{manual_profile, Capture, CaptureSource, PageRequests},
            recording_ui::RecordingUi,
        };
        use canexus_core::{ingest::ResourceManager, uds::SessionType};
        use std::{
            sync::{Arc, Mutex},
            time::Instant,
        };
        let wait = |what: &str, condition: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !condition() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let shared = Arc::new(Mutex::new(Snapshot::default()));
        let mut capture = Capture::start_with_source(
            Arc::clone(&shared),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingUi::new().tap(),
            None,
            None,
            CaptureSource::Virtual,
        )
        .unwrap();
        let tx = capture.tx();
        wait("the measurement", &mut || {
            tx.uds_status().0 && shared.lock().unwrap().epoch != 0
        });
        let mut history = Diagnostics::new();
        let mut bus = Bus::default();
        let mut run = |bus: &mut Bus, request: Request| {
            let snapshot = shared.lock().unwrap().clone();
            bus.sync(&snapshot, Some(&tx), &mut history);
            let mut number = bus.send(request, &snapshot, &tx, &mut history).unwrap();
            if number.is_none() {
                assert!(bus.problem(&tx).is_some(), "one request at a time");
            }
            wait("the result", &mut || {
                number = number.or(bus.sync(&snapshot, Some(&tx), &mut history));
                number.is_some()
            });
            history.history().back().unwrap().clone()
        };
        let vin = run(
            &mut bus,
            Request::ReadDataByIdentifier { dids: vec![0xf190] },
        );
        assert!(matches!(vin.outcome, Outcome::Positive(_)), "{vin:?}");
        assert_eq!(&vin.response_bytes[3..], b"WCNX0DEMO00000001");
        assert_eq!(vin.link.as_deref(), Some("CAN 1 · 7E0 → 7E8"));
        // Request, first frame, flow control, two consecutive frames.
        assert_eq!(vin.frames.len(), 5);
        assert!(vin.first_reply.is_some());
        let seen = || {
            let log = shared.lock().unwrap().transfers.uds.clone();
            log.recent(ChannelId::new(0)).len()
        };
        wait("the decoded exchange", &mut || seen() == 1);

        let extended = Request::SessionControl {
            session: SessionType::Extended,
            suppress_positive_response: false,
        };
        let write = Request::WriteDataByIdentifier {
            did: 0x0100,
            data: vec![1, 2, 3],
        };
        let blocked = run(&mut bus, extended.clone());
        assert!(matches!(blocked.outcome, Outcome::Blocked(_)));
        assert!(blocked.frames.is_empty());
        assert_eq!(seen(), 1, "a blocked request stays local");
        bus.access.state_changing = true;
        for request in [extended, write] {
            let entry = run(&mut bus, request);
            assert!(matches!(entry.outcome, Outcome::Positive(_)), "{entry:?}");
        }

        bus.fd = true;
        let vin = run(
            &mut bus,
            Request::ReadDataByIdentifier { dids: vec![0xf190] },
        );
        assert_eq!(&vin.response_bytes[3..], b"WCNX0DEMO00000001");
        assert_eq!(vin.frames.len(), 2, "one CAN FD frame holds the answer");
        wait("the decoded CAN FD exchange", &mut || seen() == 4);

        // One simulated ECU answers a request to all of them.
        bus.fd = false;
        bus.all_ecus = true;
        let vin = run(
            &mut bus,
            Request::ReadDataByIdentifier { dids: vec![0xf190] },
        );
        assert_eq!(&vin.response_bytes[3..], b"WCNX0DEMO00000001");
        assert_eq!(vin.link.as_deref(), Some("CAN 1 · 7E0 → 7E8"));
        let unknown = run(
            &mut bus,
            Request::ReadDataByIdentifier { dids: vec![0x9999] },
        );
        assert_eq!(
            unknown.outcome,
            Outcome::Failed("No ECU answered in time".into())
        );
        assert_eq!(unknown.link.as_deref(), Some("CAN 1 · 7DF → all ECUs"));
        let long = Request::ReadDataByIdentifier {
            dids: vec![0xf190; 4],
        };
        assert!(
            matches!(run(&mut bus, long).outcome, Outcome::Failed(why) if why.contains("one frame"))
        );

        // The measurement ends: nothing can be sent, and the next one starts
        // without the permission.
        capture.stop();
        wait("the end", &mut || capture.is_finished());
        assert!(bus.problem(&tx).is_some());
        let next = Snapshot {
            epoch: shared.lock().unwrap().epoch + 1,
            ..Snapshot::default()
        };
        bus.sync(&next, None, &mut history);
        assert_eq!(bus.access, Access::default());
    }
}
