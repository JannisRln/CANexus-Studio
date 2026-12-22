//! Passive CANopen view of the existing hardware capture stream.
//! No adapter, TX command or independent capture session.

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, EventDirection, Observed},
    time::TimestampQuality,
    SourceId,
};
use canexus_hardware::{worker::Health, BusState};
use canexus_plugin_canopen::{
    canopen::{
        emergency_description,
        pdo::{Decoded, Mapping},
        sdo, NetworkMonitor, NmtCommand, NodeId, NodeSnapshot, Presence,
    },
    monitor::{default_pdo, history, transfer, LatestError, PdoActivity},
};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, StatusKind},
};
use eframe::egui;
use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

mod diagnostic_history;
pub(crate) mod grid;
pub(crate) mod text;
mod workspace;
pub(crate) use workspace::{workspace, Tool};

const PUBLISH_INTERVAL: Duration = Duration::from_millis(100);
const MAX_CHANNELS: usize = canexus_core::app_service::MAX_PHYSICAL_ENDPOINTS;

fn pdo_counts(counts: &[u64; 8]) -> String {
    format!(
        "T {}/{}/{}/{} · R {}/{}/{}/{}",
        counts[0], counts[2], counts[4], counts[6], counts[1], counts[3], counts[5], counts[7]
    )
}

const fn direction(direction: EventDirection) -> &'static str {
    match direction {
        EventDirection::Rx => "RX",
        EventDirection::Tx => "TX",
    }
}

/// Latest SDO frame interpretation, without claiming transaction correlation.
#[derive(Clone, Copy, Debug)]
struct SdoObservation {
    sequence: u64,
    direction: EventDirection,
    message: Result<sdo::Message, sdo::DecodeError>,
}

fn sdo_text(observation: SdoObservation) -> String {
    let detail = match observation.message {
        Ok(message) => text::sdo_message(message),
        Err(error) => format!("Invalid SDO frame: {error:?}"),
    };
    format!(
        "{detail} · {} seq {}",
        direction(observation.direction),
        observation.sequence
    )
}

#[derive(Clone, Debug)]
struct Row {
    node: NodeId,
    report: Option<NodeSnapshot>,
    command: Option<NmtCommand>,
    sdo_requests: u64,
    sdo_responses: u64,
    sdo_last: Option<SdoObservation>,
    transfer: transfer::Status,
    pdo: PdoActivity,
}

#[derive(Clone, Debug)]
struct ChannelSnapshot {
    channel: ChannelId,
    label: String,
    rows: Vec<Row>,
    history: history::Snapshot,
    overflow_reports: u64,
    rejected_frames: u64,
    malformed: u64,
    bus_state: BusState,
    faulted: bool,
    bus_error_frames: u64,
    sync_rx: u64,
    events: Arc<std::collections::VecDeque<diagnostic_history::Change>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    source: Option<SourceId>,
    channels: Arc<[ChannelSnapshot]>,
    elapsed: Duration,
    capture_loss: u64,
    finished: bool,
}

impl Snapshot {
    pub(crate) fn source(&self) -> Option<SourceId> {
        self.source
    }

    pub(crate) fn pdo_channels(&self) -> impl Iterator<Item = (ChannelId, &str)> {
        self.channels
            .iter()
            .map(|entry| (entry.channel, entry.label.as_str()))
    }

    /// The interpretation retains original capture provenance and never
    /// establishes a live device's actual mapping or applied value.
    pub(crate) fn latest_pdo<'a>(
        &self,
        mapping: &'a Mapping,
    ) -> Result<Option<Decoded<'a>>, LatestError> {
        let route = mapping.route();
        if self.source != Some(route.source) {
            return Ok(None);
        }
        let Some(row) = self
            .channels
            .iter()
            .find(|entry| entry.channel == route.channel)
            .and_then(|entry| entry.rows.iter().find(|row| row.node == route.node))
        else {
            return Ok(None);
        };
        row.pdo.decode_latest(mapping)
    }

    /// UI readiness hint only. The worker independently checks live evidence.
    pub(crate) fn nmt_destination_ready(
        &self,
        channel: ChannelId,
        target: canexus_plugin_canopen::canopen::NmtTarget,
        timeout: Duration,
    ) -> bool {
        if self.finished || self.pdo_uncertain(channel) {
            return false;
        }
        let Some(channel) = self.channels.iter().find(|state| state.channel == channel) else {
            return false;
        };
        if channel.bus_state != BusState::ErrorActive {
            return false;
        }
        match target {
            canexus_plugin_canopen::canopen::NmtTarget::All => true,
            canexus_plugin_canopen::canopen::NmtTarget::Node(node) => channel
                .rows
                .iter()
                .find(|row| row.node == node)
                .is_some_and(|row| {
                    matches!(
                        presence(self, channel, row, timeout),
                        Presence::Fresh { .. }
                    )
                }),
        }
    }

    pub(crate) fn pdo_uncertain(&self, channel: ChannelId) -> bool {
        self.capture_loss > 0
            || self
                .channels
                .iter()
                .find(|entry| entry.channel == channel)
                .is_none_or(ChannelSnapshot::uncertain)
    }
}

impl ChannelSnapshot {
    fn uncertain(&self) -> bool {
        self.overflow_reports > 0
            || self.rejected_frames > 0
            || self.malformed > 0
            || self.faulted
            || self.bus_error_frames > 0
            || self.bus_state == BusState::BusOff
    }
}

#[cfg(test)]
impl Snapshot {
    pub(crate) fn has_hardware_channel(&self, channel: ChannelId) -> bool {
        self.channels.iter().any(|entry| entry.channel == channel)
    }

    pub(crate) fn is_final_faulted(&self, channel: ChannelId) -> bool {
        self.finished
            && self.channels.iter().any(|entry| {
                entry.channel == channel && entry.faulted && entry.overflow_reports > 0
            })
    }
}

struct ChannelState {
    channel: ChannelId,
    label: String,
    monitor: NetworkMonitor,
    history: history::History,
    sdo: [[u64; 2]; 127],
    sdo_last: [Option<SdoObservation>; 127],
    transfers: Vec<transfer::Tracker>,
    pdo: Box<[PdoActivity]>,
    overflow_reports: u64,
    rejected_frames: u64,
    malformed: u64,
    bus_state: BusState,
    faulted: bool,
    bus_error_frames: u64,
    sync_rx: u64,
    events: Arc<std::collections::VecDeque<diagnostic_history::Change>>,
}

impl ChannelState {
    fn uncertain(&self) -> bool {
        self.overflow_reports > 0
            || self.rejected_frames > 0
            || self.malformed > 0
            || self.faulted
            || self.bus_error_frames > 0
            || self.bus_state == BusState::BusOff
    }
}

pub(crate) struct Collector<'a> {
    source: SourceId,
    channels: Vec<ChannelState>,
    elapsed: Duration,
    published: Option<Duration>,
    capture_loss: u64,
    output: &'a Mutex<Snapshot>,
}

impl<'a> Collector<'a> {
    pub(crate) fn new(
        source: SourceId,
        channels: Vec<(ChannelId, String)>,
        output: &'a Mutex<Snapshot>,
    ) -> Self {
        let channels = channels
            .into_iter()
            .take(MAX_CHANNELS)
            .map(|(channel, label)| ChannelState {
                channel,
                label,
                monitor: NetworkMonitor::new(source, channel),
                history: history::History::new(source, channel),
                sdo: [[0; 2]; 127],
                sdo_last: [None; 127],
                transfers: (1..=127)
                    .map(|raw| {
                        transfer::Tracker::new(
                            source,
                            channel,
                            NodeId::new(raw).expect("valid node"),
                        )
                    })
                    .collect(),
                pdo: vec![PdoActivity::default(); 127].into_boxed_slice(),
                overflow_reports: 0,
                rejected_frames: 0,
                malformed: 0,
                bus_state: BusState::Unknown,
                faulted: false,
                bus_error_frames: 0,
                sync_rx: 0,
                events: Arc::default(),
            })
            .collect();
        Self {
            source,
            channels,
            elapsed: Duration::ZERO,
            published: None,
            capture_loss: 0,
            output,
        }
    }

    pub(crate) fn observe(&mut self, events: &[Observed<CanFrame>], now: Duration) {
        if self.channels.is_empty() {
            return;
        }
        self.elapsed = self.elapsed.max(now);
        for event in events {
            if event.id.source != self.source {
                continue;
            }
            let frame = &event.value;
            if frame.id().is_extended()
                || frame.flags().format != CanFormat::Classic
                || frame.flags().remote
            {
                continue;
            }
            let Some(channel) = self
                .channels
                .iter_mut()
                .find(|channel| channel.channel == event.channel)
            else {
                continue;
            };
            channel.history.observe(event, now);
            diagnostic_history::record_change(channel, event, now);
            if event.direction == EventDirection::Rx
                && frame.id().raw() == 0x80
                && frame.data().len() <= 1
            {
                channel.sync_rx = channel.sync_rx.saturating_add(1);
            }
            if event.timestamp.quality == TimestampQuality::Discontinuous {
                channel.malformed = channel.malformed.saturating_add(1);
            }
            if (event.direction == EventDirection::Rx || frame.id().raw() == 0)
                && channel.monitor.observe(event, now).is_err()
            {
                channel.malformed = channel.malformed.saturating_add(1);
            }
            let raw = frame.id().raw();
            let correlate = self.capture_loss == 0 && !channel.uncertain();
            // Only a received boot-up can restore a server's correlation epoch.
            if correlate
                && event.direction == EventDirection::Rx
                && (0x701..=0x77f).contains(&raw)
                && frame.data() == [0]
            {
                channel.transfers[(raw - 0x701) as usize].observe(event, now);
            }
            if let Some((node, _)) = default_pdo(raw) {
                channel.pdo[node].observe(event, now);
                continue;
            }
            let (node, side) = match raw {
                0x601..=0x67f => (raw - 0x600, 0),
                0x581..=0x5ff => (raw - 0x580, 1),
                _ => continue,
            };
            if frame.data_len() != 8 {
                channel.malformed = channel.malformed.saturating_add(1);
                continue;
            }
            let count = &mut channel.sdo[node as usize - 1][side];
            *count = count.saturating_add(1);
            // This is a frame-level interpretation, not a transfer result.
            let message = match sdo::decode(frame) {
                Ok(Some(decoded)) => Ok(decoded.message),
                Err(error) => Err(error),
                Ok(None) => continue,
            };
            if correlate {
                channel.transfers[node as usize - 1].observe(event, now);
            }
            channel.sdo_last[node as usize - 1] = Some(SdoObservation {
                sequence: event.id.sequence,
                direction: event.direction,
                message,
            });
        }
    }

    /// Worker-side device evidence for a manual NMT command. Broadcast is
    /// explicitly confirmed and scoped to one configured healthy channel.
    pub(crate) fn nmt_ready(
        &self,
        request: crate::send_engine::nmt::Request,
        now: Duration,
    ) -> bool {
        if !request.valid() || self.capture_loss != 0 {
            return false;
        }
        let Some(channel) = self
            .channels
            .iter()
            .find(|state| state.channel == request.channel)
        else {
            return false;
        };
        if channel.uncertain() {
            return false;
        }
        match request.target {
            canexus_plugin_canopen::canopen::NmtTarget::All => true,
            canexus_plugin_canopen::canopen::NmtTarget::Node(node) => channel
                .monitor
                .node(node)
                .and_then(|report| report.heartbeat)
                .is_some_and(|report| {
                    now.saturating_sub(report.observed_at) < request.heartbeat_timeout
                }),
        }
    }

    pub(crate) fn health(&mut self, channel: ChannelId, health: &Health) {
        if let Some(state) = self
            .channels
            .iter_mut()
            .find(|state| state.channel == channel)
        {
            state.overflow_reports = state.overflow_reports.max(health.driver_overflow_reports);
            state.rejected_frames = state.rejected_frames.max(health.rejected_frames);
            state.bus_state = health.bus.state;
            state.faulted |= health.fault.is_some()
                || health.close_fault.is_some()
                || health.bus.state == BusState::BusOff;
            state.bus_error_frames = state.bus_error_frames.max(health.bus.error_frames);
        }
    }

    pub(crate) fn note_loss(&mut self, count: u64) {
        // Loss counts are cumulative. Preserve the worst seen value across
        // relay teardown; these are not an exact count of missing CANopen frames.
        self.capture_loss = self.capture_loss.max(count);
    }

    pub(crate) fn due(&self, now: Duration) -> bool {
        !self.channels.is_empty()
            && self
                .published
                .is_none_or(|last| now.saturating_sub(last) >= PUBLISH_INTERVAL)
    }

    pub(crate) fn tick(&mut self, now: Duration, loss: u64) {
        self.elapsed = self.elapsed.max(now);
        self.note_loss(loss);
        if self.channels.is_empty() {
            return;
        }
        if self.due(now) {
            for channel in &mut self.channels {
                if self.capture_loss == 0 && !channel.uncertain() {
                    for tracker in &mut channel.transfers {
                        tracker.expire(self.elapsed);
                    }
                }
            }
            self.publish(false);
            self.published = Some(now);
        }
    }

    fn publish(&mut self, finished: bool) {
        let channels: Vec<_> = self
            .channels
            .iter_mut()
            .map(|channel| {
                let rows = (1..=127)
                    .filter_map(|raw| {
                        let node = NodeId::new(raw).expect("valid node");
                        let report = channel.monitor.node(node).copied();
                        let command = channel.monitor.last_command(node).map(|event| event.value);
                        let [sdo_requests, sdo_responses] = channel.sdo[usize::from(raw - 1)];
                        // A broadcast NMT alone must not invent 127 discovered nodes.
                        let pdo = channel.pdo[usize::from(raw - 1)];
                        if report.is_none()
                            && sdo_requests == 0
                            && sdo_responses == 0
                            && !pdo.observed()
                        {
                            return None;
                        }
                        Some(Row {
                            node,
                            report,
                            command,
                            sdo_requests,
                            sdo_responses,
                            sdo_last: channel.sdo_last[usize::from(raw - 1)],
                            transfer: channel.transfers[usize::from(raw - 1)]
                                .status(self.capture_loss > 0 || channel.uncertain(), finished),
                            pdo,
                        })
                    })
                    .collect();
                ChannelSnapshot {
                    channel: channel.channel,
                    label: channel.label.clone(),
                    rows,
                    history: channel.history.snapshot(),
                    sync_rx: channel.sync_rx,
                    events: Arc::clone(&channel.events),
                    overflow_reports: channel.overflow_reports,
                    rejected_frames: channel.rejected_frames,
                    malformed: channel.malformed,
                    bus_state: channel.bus_state,
                    faulted: channel.faulted,
                    bus_error_frames: channel.bus_error_frames,
                }
            })
            .collect();
        *self.output.lock().unwrap_or_else(PoisonError::into_inner) = Snapshot {
            source: Some(self.source),
            channels: channels.into(),
            elapsed: self.elapsed,
            capture_loss: self.capture_loss,
            finished,
        };
    }
}

impl Drop for Collector<'_> {
    fn drop(&mut self) {
        self.publish(true);
    }
}

fn presence(
    snapshot: &Snapshot,
    channel: &ChannelSnapshot,
    row: &Row,
    timeout: Duration,
) -> Presence {
    if snapshot.capture_loss > 0 || channel.uncertain() {
        return Presence::Uncertain;
    }
    let Some(report) = row.report.and_then(|report| report.heartbeat) else {
        return Presence::Unknown;
    };
    let age = snapshot.elapsed.saturating_sub(report.observed_at);
    if age >= timeout {
        Presence::TimedOut { age }
    } else {
        Presence::Fresh { age }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PresenceFilter {
    #[default]
    All,
    Fresh,
    Timeout,
    Uncertain,
    Unknown,
}

impl PresenceFilter {
    fn matches(self, presence: Presence) -> bool {
        match self {
            Self::All => true,
            Self::Fresh => matches!(presence, Presence::Fresh { .. }),
            Self::Timeout => matches!(presence, Presence::TimedOut { .. }),
            Self::Uncertain => presence == Presence::Uncertain,
            Self::Unknown => presence == Presence::Unknown,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct MonitorFilter {
    node: u8,
    presence: PresenceFilter,
    descending: bool,
}

impl MonitorFilter {
    fn matches(self, node: NodeId, presence: Presence) -> bool {
        (self.node == 0 || self.node == node.get()) && self.presence.matches(presence)
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        components::toolbar_group(ui, |ui| {
            components::numeric_field(
                ui,
                "Node filter (0 = all)",
                egui::DragValue::new(&mut self.node).range(0..=127),
            );
            ui.label("Presence:");
            for (value, label) in [
                (PresenceFilter::All, "All"),
                (PresenceFilter::Fresh, "Fresh"),
                (PresenceFilter::Timeout, "Timeout"),
                (PresenceFilter::Uncertain, "Uncertain"),
                (PresenceFilter::Unknown, "Unknown"),
            ] {
                ui.selectable_value(&mut self.presence, value, label);
            }
            components::checkbox(ui, &mut self.descending, "Descending node ID");
            if components::button(ui, ButtonKind::Quiet, "Reset monitor filters", true).clicked() {
                *self = Self::default();
            }
        });
    }
}

pub(crate) fn show(ui: &mut egui::Ui, snapshot: &Snapshot, active: bool, timeout_ms: &mut u32) {
    show_selectable(ui, snapshot, active, timeout_ms, None);
}

pub(crate) fn show_selectable(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    active: bool,
    timeout_ms: &mut u32,
    selection: Option<&mut crate::canopen_panel::nmt_toolbar::Selection>,
) {
    design_system::native_scope(ui, |ui| {
        show_contents(ui, snapshot, active, timeout_ms, selection);
    });
}

fn show_contents(
    ui: &mut egui::Ui,
    snapshot: &Snapshot,
    active: bool,
    timeout_ms: &mut u32,
    mut selection: Option<&mut crate::canopen_panel::nmt_toolbar::Selection>,
) {
    let running = active && !snapshot.finished;
    components::toolbar_group(ui, |ui| {
        components::status(ui, StatusKind::Info, "Passive CANopen");
        components::status(
            ui,
            StatusKind::Neutral,
            if running {
                "Capture active"
            } else {
                "Capture stopped — historical observations"
            },
        );
        components::numeric_field(
            ui,
            "Heartbeat timeout (ms)",
            egui::DragValue::new(timeout_ms).range(100..=10_000),
        );
    });
    if snapshot.capture_loss > 0 {
        components::status(
            ui,
            StatusKind::Warning,
            &format!(
                "Capture loss: {}; all node presence is uncertain.",
                snapshot.capture_loss
            ),
        );
    }
    ui.label("Passive monitoring — no automatic CANopen transmission.");
    components::tree_branch(ui, "monitor-evidence", "Observation limits", |ui| {
        ui.label("Predefined Classic CAN connection set; configure a heartbeat-based CANopen bus. IDs alone do not prove device identity or PDO mapping.");
        ui.label("SDO correlation describes matching observed frames only, never authorization, readback or persistence. Default expedited/segmented transfers, 256-byte bound; disabled after capture uncertainty.");
        ui.label("PDO counts: T = TPDO, R = RPDO, numbered 1–4. RX and local TX are separate; PDO activity does not establish heartbeat presence.");
    });
    if diagnostic_history::show_tabs(ui, snapshot) {
        return;
    }
    let timeout = Duration::from_millis(u64::from(*timeout_ms));
    let filter_id = ui.make_persistent_id("canopen-monitor-filters");
    let mut filter = ui.ctx().data_mut(|data| {
        data.get_temp::<MonitorFilter>(filter_id)
            .unwrap_or_default()
    });
    filter.show(ui);
    ui.ctx()
        .data_mut(|data| data.insert_temp(filter_id, filter));
    if snapshot.channels.is_empty() {
        components::empty_state(
            ui,
            "Start a Vector hardware capture to monitor its selected logical channels.",
        );
        return;
    }
    let matching = matching_nodes(snapshot, filter, timeout);
    components::tree_branch(
        ui,
        "canopen-channel-details",
        "Channel health / selection",
        |ui| {
            for channel in snapshot.channels.iter() {
                ui.push_id(channel.channel.get(), |ui| {
                let label = format!("CAN {} — {}", channel.channel.get() + 1, channel.label);
                if let Some(selection) = selection.as_deref_mut() {
                    if components::toggle_button(ui, selection.channel == Some(channel.channel) && selection.node.is_none(), &label, true).clicked() {
                        selection.select_channel(channel.channel);
                    }
                } else {
                    ui.strong(label);
                }
                ui.label(format!("Controller {:?}; bus error frames {}; overflow reports {}; rejected frames {}; malformed/discontinuous {}", channel.bus_state, channel.bus_error_frames, channel.overflow_reports, channel.rejected_frames, channel.malformed));
                if channel.faulted {
                    components::status(ui, StatusKind::Error, "Bus-off or capture fault observed; node presence is uncertain.");
                } else if channel.uncertain() {
                    components::status(ui, StatusKind::Warning, "Channel uncertain — observations may be incomplete.");
                }
            });
            }
        },
    );
    if snapshot.channels.iter().any(|channel| channel.faulted) {
        components::status(
            ui,
            StatusKind::Error,
            "Bus-off or capture fault observed. See channel health.",
        );
    } else if snapshot.channels.iter().any(|channel| channel.uncertain()) {
        components::status(
            ui,
            StatusKind::Warning,
            "Channel uncertainty observed. See channel health.",
        );
    }
    let total: usize = snapshot
        .channels
        .iter()
        .map(|channel| channel.rows.len())
        .sum();
    ui.label(format!(
        "{} / {total} node candidates · grouped by channel",
        matching.len()
    ));
    if matching.is_empty() {
        components::empty_state(ui, "No matching observed node candidates.");
        return;
    }
    let height = components::table_row_content_height(ui).max(ui.spacing().interact_size.y);
    egui::ScrollArea::horizontal()
        .id_salt("canopen-node-columns")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                for (width, heading) in MONITOR_COLUMNS {
                    monitor_cell(ui, width, height, heading.to_owned(), StatusKind::Neutral);
                }
            });
            egui::ScrollArea::vertical()
                .id_salt("canopen-node-rows")
                .auto_shrink([false, false])
                .show_rows(ui, height, matching.len(), |ui, visible| {
                    for &(channel, row) in &matching[visible] {
                        ui.push_id((channel.channel.get(), row.node.get()), |ui| {
                            ui.horizontal(|ui| {
                                let label = format!("CAN {} / Node {}", channel.channel.get() + 1, row.node.get());
                                if let Some(selection) = selection.as_deref_mut() {
                                    let selected = selection.channel == Some(channel.channel) && selection.node == Some(row.node);
                                    if ui.add_sized([MONITOR_COLUMNS[0].0, height], egui::Button::selectable(selected, label)).clicked() {
                                        selection.select_node(channel.channel, row.node);
                                    }
                                } else {
                                    monitor_cell(ui, MONITOR_COLUMNS[0].0, height, label, StatusKind::Neutral);
                                }
                                let heartbeat = row.report.and_then(|report| report.heartbeat);
                                let state = heartbeat.map_or_else(|| "Not observed".into(), |report| format!("{} · {} ms", text::heartbeat(report.value), report.observed_at.as_millis()));
                                let (kind, text) = match presence(snapshot, channel, row, timeout) {
                                    Presence::Unknown => (StatusKind::Neutral, "Unknown".into()),
                                    Presence::Uncertain => (StatusKind::Warning, "Uncertain".into()),
                                    Presence::Fresh { age } => (StatusKind::Success, format!("Fresh ({} ms)", age.as_millis())),
                                    Presence::TimedOut { age } => (StatusKind::Error, format!("Timeout ({} ms)", age.as_millis())),
                                };
                                let text = if running { text } else { format!("At stop: {text}") };
                                let values = [
                                    (StatusKind::Neutral, state),
                                    (kind, text),
                                    (StatusKind::Neutral, row.command.map_or_else(|| "None observed".into(), |command| text::command(command).into())),
                                    (StatusKind::Neutral, format!("{} / {}", row.sdo_requests, row.sdo_responses)),
                                    (StatusKind::Neutral, row.sdo_last.map_or_else(|| "None observed".into(), sdo_text)),
                                    (StatusKind::Neutral, row.transfer.text()),
                                    (StatusKind::Neutral, pdo_counts(row.pdo.rx())),
                                    (StatusKind::Neutral, pdo_counts(row.pdo.tx())),
                                    (StatusKind::Neutral, row.pdo.last().map_or_else(|| "None observed".into(), |last| format!("0x{:03X} {} · {} · seq {}", last.event.value.id().raw(), direction(last.event.direction), text::hex(last.event.value.data()), last.event.id.sequence))),
                                    (StatusKind::Neutral, row.report.and_then(|report| report.emergency).map_or_else(|| "None observed".into(), |report| format!("0x{:04X} {} · register 0x{:02X} · manufacturer {} · seq {}", report.value.code, emergency_description(report.value.code), report.value.register, text::hex(&report.value.manufacturer), report.event.sequence))),
                                ];
                                for ((width, _), (kind, value)) in MONITOR_COLUMNS.iter().skip(1).zip(values) {
                                    monitor_cell(ui, *width, height, value, kind);
                                }
                            });
                        });
                    }
                });
        });
}

/// Fixed logical widths keep virtual rows aligned without measuring hidden cells.
const MONITOR_COLUMNS: [(f32, &str); 11] = [
    (148.0, "Channel / node"),
    (180.0, "Heartbeat / delivery ms"),
    (160.0, "Presence / age"),
    (152.0, "Latest NMT request"),
    (136.0, "SDO req / resp"),
    (280.0, "Latest SDO frame"),
    (248.0, "SDO transfer"),
    (184.0, "PDO RX"),
    (184.0, "PDO TX"),
    (300.0, "Last PDO"),
    (300.0, "Last EMCY"),
];

fn monitor_cell(ui: &mut egui::Ui, width: f32, height: f32, text: String, kind: StatusKind) {
    let color = if kind == StatusKind::Neutral {
        ui.visuals().text_color()
    } else {
        kind.foreground(ui.visuals())
    };
    ui.add_sized(
        [width, height],
        egui::Label::new(egui::RichText::new(&text).color(color))
            .wrap_mode(egui::TextWrapMode::Truncate),
    )
    .on_hover_text(text);
}

/// Select observed candidates only; ordering and filter state are view-local.
fn matching_nodes(
    snapshot: &Snapshot,
    filter: MonitorFilter,
    timeout: Duration,
) -> Vec<(&ChannelSnapshot, &Row)> {
    let mut matching = Vec::new();
    for channel in snapshot.channels.iter() {
        let start = matching.len();
        matching.extend(channel.rows.iter().filter_map(|row| {
            filter
                .matches(row.node, presence(snapshot, channel, row, timeout))
                .then_some((channel, row))
        }));
        if filter.descending {
            matching[start..].reverse();
        }
    }
    matching
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::RawEventId,
        time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampResolution},
    };
    const SOURCE: SourceId = SourceId::new(1);

    fn event(channel: u32, sequence: u64, id: u16, bytes: &[u8]) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SOURCE,
                sequence,
            },
            channel: ChannelId::new(channel),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                bytes.len() as u8,
                bytes,
            )
            .unwrap(),
        }
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn history_excludes_periodic_repeats_and_keeps_broadcasts() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
        collector.observe(
            &[
                event(0, 0, 0x701, &[5]),
                event(0, 1, 0x701, &[5]),
                event(0, 2, 0, &[2, 0]),
                event(0, 3, 0x701, &[4]),
                event(0, 4, 0x702, &[5]),
            ],
            ms(1),
        );
        drop(collector);
        let snapshot = output.lock().unwrap();
        let events = &snapshot.channels[0].events;
        assert_eq!(events.len(), 4);
        assert_eq!(events.iter().filter(|e| e.matches(1)).count(), 3);
        assert_eq!(events.iter().filter(|e| e.matches(2)).count(), 2);
    }

    #[test]
    fn sync_candidates_are_receive_only_and_channel_scoped() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(
            SOURCE,
            vec![
                (ChannelId::new(0), "A".into()),
                (ChannelId::new(1), "B".into()),
            ],
            &output,
        );
        let mut tx = event(0, 3, 0x80, &[]);
        tx.direction = EventDirection::Tx;
        collector.observe(
            &[
                event(0, 0, 0x80, &[]),
                event(0, 1, 0x80, &[1]),
                event(1, 2, 0x80, &[1, 2]),
                tx,
            ],
            ms(1),
        );
        drop(collector);
        let snapshot = output.lock().unwrap();
        assert_eq!(snapshot.channels[0].sync_rx, 2);
        assert_eq!(snapshot.channels[1].sync_rx, 0);
    }

    #[test]
    fn live_workspace_routes_only_node_tools_to_selected_node() {
        use crate::canopen_panel::nmt_toolbar::Selection;
        let output = Mutex::new(Snapshot::default());
        let ch = ChannelId::new(0);
        let mut collector = Collector::new(SOURCE, vec![(ch, "A".into())], &output);
        collector.observe(&[event(0, 0, 0x703, &[5])], ms(1));
        drop(collector);
        let snapshot = output.lock().unwrap();
        let ctx = egui::Context::default();
        let mut selection = Selection::default();
        selection.select_node(ch, NodeId::new(3).unwrap());
        for (tab, expected) in [
            ("Object Dictionary", Some(Tool::Dictionary)),
            ("PDO", Some(Tool::Pdo)),
            ("EDS / DCF", Some(Tool::Descriptions)),
            ("History", None),
            ("EMCY", None),
            ("Overview", Some(Tool::Favorites)),
        ] {
            let mut shown = None;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let id = ui.make_persistent_id(("canopen-workspace-tab", true));
                ui.ctx().data_mut(|d| d.insert_temp(id, tab));
                workspace(
                    ui,
                    &snapshot,
                    false,
                    &mut 1000,
                    &mut selection,
                    (None, &[]),
                    |_, tool, destination, _| {
                        assert_eq!(destination.node, NodeId::new(3));
                        shown = Some(tool);
                    },
                );
            });
            output.textures_delta.clear();
            assert!(shown == expected, "{tab}");
        }
    }

    #[test]
    fn overview_and_history_render_operator_wording_in_every_theme_and_width() {
        use crate::canopen_panel::nmt_toolbar::Selection;
        let output = Mutex::new(Snapshot::default());
        let ch = ChannelId::new(0);
        let mut collector = Collector::new(SOURCE, vec![(ch, "A".into())], &output);
        collector.observe(
            &[
                event(0, 0, 0x703, &[127]),
                event(0, 1, 0x83, &[0x10, 0x23, 1, 0, 0, 0, 0, 0]),
                event(0, 2, 0x183, &[1, 2]),
                event(0, 3, 0x583, &[0x4B, 0x17, 0x10, 0, 0xF4, 1, 0, 0]),
            ],
            ms(1),
        );
        drop(collector);
        let snapshot = output.lock().unwrap();
        fn collect(shape: &egui::Shape, text: &mut String) {
            match shape {
                egui::Shape::Text(shape) => {
                    text.push_str(shape.galley.text());
                    text.push('\n');
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect(s, text)),
                _ => {}
            }
        }
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            for width in [420.0, 1200.0] {
                for (node, tab, expected) in [
                    (false, "Overview", "Pre-operational"),
                    (true, "Overview", "Current, device output side"),
                    (true, "Overview", "Read response 1017:00 · F4 01"),
                    (true, "Overview", "01 02"),
                    (true, "EMCY", "0x083"),
                    (true, "History", "Pre-operational"),
                ] {
                    let ctx = egui::Context::default();
                    design_system::configure_theme(&ctx);
                    ctx.set_theme(theme);
                    let mut selection = Selection::default();
                    if node {
                        selection.select_node(ch, NodeId::new(3).unwrap());
                    } else {
                        selection.select_channel(ch);
                    }
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 2000.0),
                        )),
                        ..Default::default()
                    };
                    let mut text = String::new();
                    // Panels and grids settle their measured sizes first.
                    for _ in 0..3 {
                        let mut output = ctx.run_ui(input.clone(), |ui| {
                            let id = ui.make_persistent_id(("canopen-workspace-tab", node));
                            ui.ctx().data_mut(|d| d.insert_temp(id, tab));
                            workspace(
                                ui,
                                &snapshot,
                                true,
                                &mut 1000,
                                &mut selection,
                                (None, &[]),
                                |_, _, _, _| {},
                            );
                        });
                        text.clear();
                        output
                            .shapes
                            .iter()
                            .for_each(|s| collect(&s.shape, &mut text));
                        output.textures_delta.clear();
                    }
                    assert!(text.contains(expected), "{tab} {width}: {expected}\n{text}");
                    for debug in ["Some(", "NodeId", "PreOperational", "Object {"] {
                        assert!(!text.contains(debug), "{debug} in {tab}:\n{text}");
                    }
                }
            }
        }
    }

    #[test]
    fn nmt_worker_requires_fresh_selected_node_on_exact_channel() {
        use canexus_plugin_canopen::canopen::NmtTarget;
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(
            SOURCE,
            vec![
                (ChannelId::new(0), "A".into()),
                (ChannelId::new(1), "B".into()),
            ],
            &output,
        );
        let mut request = crate::send_engine::nmt::Request {
            serial: 1,
            channel: ChannelId::new(0),
            target: NmtTarget::Node(NodeId::new(3).unwrap()),
            command: NmtCommand::Start,
            broadcast_confirmed: false,
            heartbeat_timeout: ms(1000),
        };
        assert!(!collector.nmt_ready(request, ms(0)));
        collector.observe(&[event(1, 0, 0x703, &[127])], ms(0));
        assert!(!collector.nmt_ready(request, ms(1)));
        collector.observe(&[event(0, 1, 0x703, &[127])], ms(10));
        assert!(collector.nmt_ready(request, ms(11)));
        assert!(!collector.nmt_ready(request, ms(1010)));
        request.target = NmtTarget::All;
        assert!(!collector.nmt_ready(request, ms(11)));
        request.broadcast_confirmed = true;
        assert!(collector.nmt_ready(request, ms(11)));
        collector.note_loss(1);
        assert!(!collector.nmt_ready(request, ms(11)));
    }

    #[test]
    fn diagnostic_history_survives_stop_and_loss_without_inventing_nodes() {
        let output = Mutex::new(Snapshot::default());
        {
            let mut collector =
                Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
            let mut local = event(0, 0, 0x83, &[0; 8]);
            local.direction = EventDirection::Tx;
            collector.observe(&[local, event(0, 1, 0x583, &[1])], ms(0));
            collector.tick(ms(0), 0);
            let before = output.lock().unwrap().clone();
            assert!(before.channels[0].rows.is_empty());
            assert_eq!(before.channels[0].history.emergency[0].event, local);
            assert!(before.channels[0].history.sdo[0].is_error());
            collector.tick(ms(100), 2);
            let after = output.lock().unwrap().clone();
            assert_eq!(after.capture_loss, 2);
            assert!(Arc::ptr_eq(
                &before.channels[0].history.emergency,
                &after.channels[0].history.emergency
            ));
        }
        let stopped = output.lock().unwrap();
        assert!(stopped.finished);
        assert_eq!(stopped.channels[0].history.sdo.len(), 1);
        assert_eq!(stopped.channels[0].history.sdo_evicted, 0);
    }

    #[test]
    fn monitor_filters_are_independent_and_distinguish_unknown_from_uncertain() {
        let node = NodeId::new(3).unwrap();
        let other = NodeId::new(4).unwrap();
        let filter = MonitorFilter {
            node: 3,
            presence: PresenceFilter::Uncertain,
            descending: true,
        };
        assert!(filter.matches(node, Presence::Uncertain));
        assert!(!filter.matches(other, Presence::Uncertain));
        assert!(!filter.matches(node, Presence::Unknown));
        assert!(MonitorFilter::default().matches(other, Presence::Unknown));
    }

    #[test]
    fn virtual_rows_keep_exact_channel_identity_and_filter_before_reversing() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(
            SOURCE,
            vec![
                (ChannelId::new(0), "A".into()),
                (ChannelId::new(1), "B".into()),
            ],
            &output,
        );
        collector.observe(
            &[
                event(0, 0, 0x703, &[127]),
                event(1, 1, 0x703, &[5]),
                event(0, 2, 0x604, &[0; 8]),
            ],
            ms(10),
        );
        collector.tick(ms(20), 0);
        let snapshot = output.lock().unwrap().clone();
        let filter = MonitorFilter {
            descending: true,
            ..MonitorFilter::default()
        };
        let matching = matching_nodes(&snapshot, filter, ms(100));
        let keys: Vec<_> = matching
            .iter()
            .map(|(channel, row)| (channel.channel.get(), row.node.get()))
            .collect();
        assert_eq!(keys, vec![(0, 4), (0, 3), (1, 3)]);
        let filter = MonitorFilter {
            presence: PresenceFilter::Unknown,
            ..filter
        };
        let matching = matching_nodes(&snapshot, filter, ms(100));
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].0.channel, ChannelId::new(0));
        assert_eq!(matching[0].1.node.get(), 4);
    }

    #[test]
    fn default_pdo_slots_cover_only_nodes_one_to_127() {
        for slot in 0..8 {
            let base = 0x180 + 0x80 * slot;
            assert_eq!(default_pdo(base), None);
            assert_eq!(default_pdo(base + 1), Some((0, slot as usize)));
            assert_eq!(default_pdo(base + 127), Some((126, slot as usize)));
        }
        assert_eq!(default_pdo(0x180), None);
        assert_eq!(default_pdo(0x580), None);
        assert_eq!(default_pdo(0x581), None);
    }

    #[test]
    fn pdo_activity_is_channel_and_direction_specific_without_presence() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(
            SOURCE,
            vec![
                (ChannelId::new(0), "A".into()),
                (ChannelId::new(1), "B".into()),
            ],
            &output,
        );
        let mut tx = event(0, 1, 0x203, &[0x12, 0x34]);
        tx.direction = EventDirection::Tx;
        collector.observe(
            &[
                event(0, 0, 0x183, &[1]),
                tx,
                event(1, 2, 0x483, &[2]),
                event(0, 3, 0x180, &[3]),
            ],
            ms(10),
        );
        collector.tick(ms(10), 0);
        let snapshot = output.lock().unwrap().clone();
        let a = &snapshot.channels[0];
        let b = &snapshot.channels[1];
        assert_eq!(a.rows.len(), 1);
        assert_eq!(b.rows.len(), 1);
        let row = &a.rows[0];
        assert_eq!(row.node.get(), 3);
        assert_eq!(*row.pdo.rx(), [1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(*row.pdo.tx(), [0, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(*b.rows[0].pdo.rx(), [0, 0, 0, 0, 0, 0, 1, 0]);
        assert_eq!(*b.rows[0].pdo.tx(), [0; 8]);
        let last = row.pdo.last().unwrap();
        assert_eq!(last.event.id.sequence, 1);
        assert_eq!(last.event.value.id().raw(), 0x203);
        assert_eq!(last.event.direction, EventDirection::Tx);
        assert_eq!(last.event.value.data(), &[0x12, 0x34]);
        assert_eq!(presence(&snapshot, a, row, ms(100)), Presence::Unknown);
    }

    #[test]
    fn sdo_abort_details_are_frame_evidence_not_heartbeat() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
        collector.observe(
            &[event(0, 0, 0x583, &[0x80, 0, 0x20, 1, 0, 0, 2, 6])],
            ms(0),
        );
        collector.tick(ms(0), 0);
        let snapshot = output.lock().unwrap().clone();
        let channel = &snapshot.channels[0];
        let row = &channel.rows[0];
        let observation = row.sdo_last.unwrap();
        assert_eq!(
            observation.message,
            Ok(sdo::Message::Abort(
                sdo::Object {
                    index: 0x2000,
                    subindex: 1,
                },
                0x0602_0000
            ))
        );
        assert!(sdo_text(observation).contains("Object does not exist"));
        assert_eq!(
            presence(&snapshot, channel, row, ms(100)),
            Presence::Unknown
        );
    }

    #[test]
    fn matched_sdo_is_not_reported_after_capture_loss() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
        collector.observe(
            &[
                event(0, 0, 0x603, &[0x40, 0, 0x20, 1, 0, 0, 0, 0]),
                event(0, 1, 0x583, &[0x43, 0, 0x20, 1, 1, 2, 3, 4]),
            ],
            ms(0),
        );
        collector.tick(ms(0), 0);
        {
            let snapshot = output.lock().unwrap();
            let transfer::Status::Complete {
                evidence,
                bytes,
                len,
                retained,
            } = snapshot.channels[0].rows[0].transfer
            else {
                panic!("expected matching observed frames");
            };
            assert_eq!(evidence.request.event.sequence, 0);
            assert_eq!(evidence.response.event.sequence, 1);
            assert_eq!(evidence.size, Some(4));
            assert_eq!(retained, 4);
            assert_eq!(&bytes[..len], &[1, 2, 3, 4]);
        }
        collector.tick(ms(100), 1);
        assert!(matches!(
            output.lock().unwrap().channels[0].rows[0].transfer,
            transfer::Status::Uncertain
        ));
    }

    #[test]
    fn pending_sdo_expires_without_another_frame_and_stop_is_incomplete() {
        let output = Mutex::new(Snapshot::default());
        {
            let mut collector =
                Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
            collector.observe(
                &[event(0, 0, 0x603, &[0x40, 0, 0x20, 1, 0, 0, 0, 0])],
                ms(0),
            );
            collector.tick(ms(0), 0);
            assert!(matches!(
                output.lock().unwrap().channels[0].rows[0].transfer,
                transfer::Status::Pending
            ));
            collector.tick(ms(1000), 0);
            assert!(matches!(
                output.lock().unwrap().channels[0].rows[0].transfer,
                transfer::Status::Failed(sdo::Error::TimedOut)
            ));
            collector.observe(
                &[
                    event(0, 1, 0x703, &[0]),
                    event(0, 2, 0x603, &[0x40, 0, 0x20, 1, 0, 0, 0, 0]),
                ],
                ms(1100),
            );
        }
        assert!(matches!(
            output.lock().unwrap().channels[0].rows[0].transfer,
            transfer::Status::Incomplete
        ));
    }

    #[test]
    fn channels_are_independent_and_sdo_only_rows_do_not_imply_heartbeat() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(
            SOURCE,
            vec![
                (ChannelId::new(0), "A".into()),
                (ChannelId::new(1), "B".into()),
            ],
            &output,
        );
        collector.observe(
            &[
                event(0, 0, 0x703, &[127]),
                event(1, 1, 0x703, &[5]),
                event(0, 2, 0x604, &[0; 8]),
                event(0, 3, 0x583, &[0; 8]),
                event(0, 4, 0, &[1, 0]),
            ],
            ms(10),
        );
        collector.tick(ms(20), 0);
        let snapshot = output.lock().unwrap().clone();
        assert_eq!(snapshot.channels.len(), 2);
        let a = &snapshot.channels[0];
        let b = &snapshot.channels[1];
        assert_eq!(a.rows.len(), 2);
        assert_eq!(a.rows[0].sdo_responses, 1);
        assert_eq!(a.rows[1].sdo_requests, 1);
        assert!(a.rows[1].report.is_none());
        assert_eq!(
            presence(&snapshot, a, &a.rows[1], ms(100)),
            Presence::Unknown
        );
        assert_ne!(a.rows[0].report, b.rows[0].report);
        assert!(matches!(
            presence(&snapshot, b, &b.rows[0], ms(100)),
            Presence::Fresh { .. }
        ));
        collector.tick(ms(120), 0);
        let snapshot = output.lock().unwrap().clone();
        assert!(matches!(
            presence(
                &snapshot,
                &snapshot.channels[1],
                &snapshot.channels[1].rows[0],
                ms(100)
            ),
            Presence::TimedOut { .. }
        ));
    }

    #[test]
    fn losses_are_sticky_and_stop_publishes_last_observations() {
        let output = Mutex::new(Snapshot::default());
        {
            let mut collector =
                Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
            collector.observe(&[event(0, 0, 0x703, &[127])], ms(0));
            collector.health(
                ChannelId::new(0),
                &Health {
                    driver_overflow_reports: 1,
                    ..Default::default()
                },
            );
            collector.tick(ms(10), 1);
            collector.observe(&[event(0, 1, 0x703, &[5])], ms(20));
            collector.tick(ms(20), 0);
        }
        let snapshot = output.lock().unwrap().clone();
        assert!(snapshot.finished);
        assert_eq!(snapshot.capture_loss, 1);
        assert_eq!(snapshot.channels[0].overflow_reports, 1);
        assert_eq!(
            presence(
                &snapshot,
                &snapshot.channels[0],
                &snapshot.channels[0].rows[0],
                ms(100)
            ),
            Presence::Uncertain
        );
    }

    #[test]
    fn transmitted_heartbeat_or_emcy_is_not_device_evidence() {
        let output = Mutex::new(Snapshot::default());
        let mut collector = Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
        let mut heartbeat = event(0, 0, 0x703, &[5]);
        heartbeat.direction = EventDirection::Tx;
        let mut emergency = event(0, 1, 0x83, &[0; 8]);
        emergency.direction = EventDirection::Tx;
        collector.observe(&[heartbeat, emergency], ms(0));
        collector.tick(ms(0), 0);
        assert!(output.lock().unwrap().channels[0].rows.is_empty());
        let mut request = event(0, 2, 0, &[1, 3]);
        request.direction = EventDirection::Tx;
        collector.observe(&[request, event(0, 3, 0x703, &[127])], ms(10));
        collector.tick(ms(100), 0);
        let snapshot = output.lock().unwrap().clone();
        let row = &snapshot.channels[0].rows[0];
        assert_eq!(row.command, Some(NmtCommand::Start));
        assert_eq!(
            row.report.unwrap().heartbeat.unwrap().value,
            canexus_plugin_canopen::canopen::Heartbeat::PreOperational
        );
        assert!(row.report.unwrap().emergency.is_none());
    }

    #[test]
    fn no_hardware_channels_and_foreign_events_cannot_create_live_rows() {
        let output = Mutex::new(Snapshot::default());
        {
            let mut collector = Collector::new(SOURCE, Vec::new(), &output);
            collector.observe(&[event(0, 0, 0x703, &[5])], ms(0));
        }
        assert!(output.lock().unwrap().channels.is_empty());
        let mut collector = Collector::new(SOURCE, vec![(ChannelId::new(0), "A".into())], &output);
        let mut wrong = event(0, 0, 0x703, &[5]);
        wrong.id.source = SourceId::new(9);
        collector.observe(&[wrong, event(1, 1, 0x703, &[5])], ms(0));
        collector.tick(ms(10), 0);
        assert!(output.lock().unwrap().channels[0].rows.is_empty());
    }
}
