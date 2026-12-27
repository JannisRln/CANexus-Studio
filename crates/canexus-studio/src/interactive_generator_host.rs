//! Measurement-local Interactive Generator identities and command tracking.
//!
//! The project owns portable definitions and the capture worker owns the
//! runtime. This registry owns neither. It never schedules or transmits frames.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::Duration,
};

use canexus_core::{
    can::{payload_len_from_dlc, CanFormat},
    event::ChannelId,
    session::Generation,
    transmit::{
        interactive::{
            GeneratorId, GroupId, InteractiveAction, InteractiveError, InteractiveRequest,
            InteractiveSnapshot, MessageId, MessageKey, MessageState, MessageStatus, RunId,
            StartMessage, MAX_INTERACTIVE_MESSAGES, MAX_INTERACTIVE_REFUSALS,
        },
        scheduler::FrameUpdateError,
        TxError,
    },
};
use canexus_project::{
    generator_sequence::StepConfig,
    interactive_generator::{GeneratorConfig, MessageConfig, SendMode},
    interactive_generator_binding::{GeneratorBinding, LiveValue, ResolvedDbc},
    new_workspace_id,
};

use crate::interactive_generator_ui::{DbcKey, Draft, Message, Mode, Signal, Status};

/// Commands sent to the worker but not yet processed. Not larger than the
/// refusals the worker retains, so a late reader never misses one.
const MAX_OUTSTANDING: usize = MAX_INTERACTIVE_REFUSALS;

/// What a queued command is meant to do, for reporting its refusal.
enum Intent {
    Start(Vec<(String, LiveValue)>),
    Update(String, LiveValue),
    Stop(Vec<String>),
    StopWidget,
}

struct Outstanding {
    serial: u64,
    widget: String,
    intent: Intent,
}

/// Values and messages of one row in this measurement.
#[derive(Default)]
struct RowState {
    /// Last value handed to the worker, accepted or not.
    requested: Option<LiveValue>,
    /// Last value the worker accepted.
    accepted: Option<LiveValue>,
    /// Why the last command for this row had no effect.
    notice: Option<String>,
    /// The latest run a trigger started; both values above are older.
    trigger_run: Option<RunId>,
}

struct WidgetIdentities {
    generator: GeneratorId,
    messages: BTreeMap<String, MessageId>,
    groups: BTreeMap<String, GroupId>,
    rows: BTreeMap<String, RowState>,
}

/// One bounded, collision-free registry for the current measurement generation.
///
/// The capture worker executes commands and transmits on its own; nothing here
/// drives it. Commands run in queue order and the worker reports the serial it
/// processed last, so a command is finished as soon as that serial is reached.
/// How late the desktop looks is irrelevant: a hidden, minimized or stalled
/// view neither stops a job nor makes a command fail.
///
/// Mappings are retained until measurement end, including removed definitions.
pub struct MeasurementIdentities {
    generation: Generation,
    widgets: BTreeMap<String, WidgetIdentities>,
    next_serial: u64,
    outstanding: VecDeque<Outstanding>,
}

impl MeasurementIdentities {
    /// Create an empty registry for the generation reported by the live worker.
    #[must_use]
    pub fn new(generation: Generation) -> Self {
        Self {
            generation,
            widgets: BTreeMap::new(),
            next_serial: 1,
            outstanding: VecDeque::new(),
        }
    }

    #[must_use]
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    /// Whether no widget was shown in this measurement yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.widgets.is_empty()
    }

    /// Register the validated portable IDs before dispatching any user intent.
    ///
    /// All capacity checks precede mutation. Re-registering an existing widget
    /// preserves its namespace and its previously allocated IDs.
    pub fn register(&mut self, widget: &str, config: &GeneratorConfig) -> Result<(), String> {
        config.validate()?;
        if widget.is_empty()
            || widget.len() > 96
            || !widget
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err("invalid widget identity".into());
        }
        let existing = self.widgets.get(widget);
        let new_messages = config
            .messages
            .iter()
            .filter(|row| !existing.is_some_and(|ids| ids.messages.contains_key(&row.id)))
            .count();
        let new_groups = config
            .groups
            .iter()
            .filter(|group| !existing.is_some_and(|ids| ids.groups.contains_key(&group.id)))
            .count();
        let message_count: usize = self.widgets.values().map(|ids| ids.messages.len()).sum();
        let group_count: usize = self.widgets.values().map(|ids| ids.groups.len()).sum();
        if (existing.is_none() && self.widgets.len() >= MAX_INTERACTIVE_MESSAGES)
            || message_count + new_messages > MAX_INTERACTIVE_MESSAGES
            || group_count + new_groups > MAX_INTERACTIVE_MESSAGES
        {
            return Err("measurement identity capacity exceeded; stop the measurement".into());
        }
        let generator = GeneratorId(self.widgets.len() as u64 + 1);
        let ids = self
            .widgets
            .entry(widget.to_owned())
            .or_insert_with(|| WidgetIdentities {
                generator,
                messages: BTreeMap::new(),
                groups: BTreeMap::new(),
                rows: BTreeMap::new(),
            });
        for row in &config.messages {
            let next = MessageId(ids.messages.len() as u64 + 1);
            ids.messages.entry(row.id.clone()).or_insert(next);
        }
        for group in &config.groups {
            let next = GroupId(ids.groups.len() as u64 + 1);
            ids.groups.entry(group.id.clone()).or_insert(next);
        }
        Ok(())
    }

    /// Take over the results the worker published since the last call.
    pub fn reconcile(&mut self, snapshot: &InteractiveSnapshot) {
        if snapshot.generation != self.generation {
            return;
        }
        let processed = snapshot
            .last_result
            .as_ref()
            .map_or(0, |(serial, _)| *serial);
        while self
            .outstanding
            .front()
            .is_some_and(|command| snapshot.closed || command.serial <= processed)
        {
            let Some(command) = self.outstanding.pop_front() else {
                break;
            };
            let refusal = snapshot
                .refusals
                .iter()
                .find(|(serial, _)| *serial == command.serial)
                .map(|(_, error)| error);
            let Some(widget) = self.widgets.get_mut(&command.widget) else {
                continue;
            };
            match (command.intent, refusal) {
                (Intent::Start(rows), Some(error)) => {
                    for (id, _) in rows {
                        widget.rows.entry(id).or_default().notice =
                            Some(format!("Not started: {}", describe(error)));
                    }
                }
                (Intent::Start(rows), None) => {
                    for (id, value) in rows {
                        widget.rows.entry(id).or_default().accepted = Some(value);
                    }
                }
                (Intent::Update(id, value), None) => {
                    widget.rows.entry(id).or_default().accepted = Some(value);
                }
                // The job ended on its own before the change arrived.
                (Intent::Update(..), Some(error)) if job_ended(error) => {}
                (Intent::Update(id, _), Some(error)) => {
                    widget.rows.entry(id).or_default().notice = Some(format!(
                        "Change refused, the previous value is still sent: {}",
                        describe(error)
                    ));
                }
                (Intent::Stop(_) | Intent::StopWidget, _) => {}
            }
        }
        // The values of a trigger's run are not known here. Forgetting the
        // older ones makes `update_running` send the current ones.
        for ids in self.widgets.values_mut() {
            for (row, message) in &ids.messages {
                let key = MessageKey {
                    generator: ids.generator,
                    message: *message,
                };
                let status = snapshot.messages.get(&key).filter(|s| s.by_trigger);
                let Some(run) = status.and_then(|status| status.run) else {
                    continue;
                };
                let state = ids.rows.entry(row.clone()).or_default();
                if state.trigger_run != Some(run) {
                    *state = RowState {
                        trigger_run: Some(run),
                        ..RowState::default()
                    };
                }
            }
        }
    }

    /// Identity of a registered row in this measurement.
    #[must_use]
    pub fn key(&self, widget: &str, row: &str) -> Option<MessageKey> {
        let ids = self.widgets.get(widget)?;
        Some(MessageKey {
            generator: ids.generator,
            message: *ids.messages.get(row)?,
        })
    }

    /// What a start of this row would send now, for a trigger that starts it
    /// later. Nothing is started here.
    pub fn start_message(
        &self,
        widget: &str,
        config: &GeneratorConfig,
        row: &str,
        channels: &BTreeMap<String, ChannelId>,
        mut resolve: impl FnMut(&MessageConfig) -> Option<ResolvedDbc>,
    ) -> Result<StartMessage, String> {
        let definition = config.messages.iter().find(|message| message.id == row);
        if definition.is_some_and(|row| !row.enabled) {
            return Err("Use is off".into());
        }
        let binding = self.binding(widget, channels)?;
        let request = binding.start(config, &[row.to_owned()], 0, &mut resolve)?;
        match request.action {
            InteractiveAction::StartGroup(mut starts) => starts.pop(),
            _ => None,
        }
        .ok_or_else(|| "message no longer exists".into())
    }

    /// Whether a start or stop of this row has not been processed yet.
    #[must_use]
    pub fn is_pending(&self, widget: &str, row: &str) -> bool {
        self.last_control(widget, row).is_some()
    }

    /// The newest unprocessed start (`true`) or stop (`false`) of a row.
    fn last_control(&self, widget: &str, row: &str) -> Option<bool> {
        self.outstanding
            .iter()
            .rev()
            .filter(|command| command.widget == widget)
            .find_map(|command| match &command.intent {
                Intent::Start(rows) => rows.iter().any(|(id, _)| id == row).then_some(true),
                Intent::Stop(rows) => rows.iter().any(|id| id == row).then_some(false),
                Intent::StopWidget => Some(false),
                Intent::Update(..) => None,
            })
    }

    /// Why the last command for a row had no effect.
    #[must_use]
    pub fn notice(&self, widget: &str, row: &str) -> Option<&str> {
        self.widgets.get(widget)?.rows.get(row)?.notice.as_deref()
    }

    /// The payload the worker accepted last for a row, never the draft.
    #[must_use]
    pub fn accepted_payload(&self, widget: &str, row: &str) -> Option<&[u8]> {
        let state = self.widgets.get(widget)?.rows.get(row)?;
        Some(state.accepted.as_ref()?.frame.data())
    }

    fn submit(
        &mut self,
        snapshot: &InteractiveSnapshot,
        widget: &str,
        intent: Intent,
        prepare: impl FnOnce(&Self, u64) -> Result<InteractiveRequest, String>,
        enqueue: impl FnOnce(InteractiveRequest) -> Result<(), String>,
    ) -> Result<(), String> {
        if snapshot.closed || snapshot.generation != self.generation {
            return Err("the measurement has ended".into());
        }
        if self.outstanding.len() >= MAX_OUTSTANDING {
            return Err("too many commands are waiting for the measurement".into());
        }
        // A serial is consumed even when the queue refuses the command.
        let serial = self.next_serial;
        self.next_serial = serial
            .checked_add(1)
            .ok_or("measurement command identity exhausted")?;
        enqueue(prepare(self, serial)?)?;
        self.outstanding.push_back(Outstanding {
            serial,
            widget: widget.to_owned(),
            intent,
        });
        Ok(())
    }

    /// Start the selected rows together with their current definitions.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &mut self,
        snapshot: &InteractiveSnapshot,
        widget: &str,
        config: &GeneratorConfig,
        selected: &[String],
        channels: &BTreeMap<String, ChannelId>,
        mut resolve: impl FnMut(&MessageConfig) -> Option<ResolvedDbc>,
        enqueue: impl FnOnce(InteractiveRequest) -> Result<(), String>,
    ) -> Result<(), String> {
        let values = selected
            .iter()
            .map(|id| {
                let row = config
                    .messages
                    .iter()
                    .find(|row| row.id == *id)
                    .ok_or("message no longer exists")?;
                Ok((id.clone(), LiveValue::of(row, resolve(row).as_ref())?))
            })
            .collect::<Result<Vec<_>, String>>()?;
        self.submit(
            snapshot,
            widget,
            Intent::Start(values.clone()),
            |ids, serial| {
                ids.binding(widget, channels)?
                    .start(config, selected, serial, &mut resolve)
            },
            enqueue,
        )?;
        if let Some(widget) = self.widgets.get_mut(widget) {
            for (id, value) in values {
                let state = widget.rows.entry(id).or_default();
                state.requested = Some(value);
                state.notice = None;
            }
        }
        Ok(())
    }

    /// Stop exactly the listed rows. The caller must request the central Stop
    /// all if this fails: an operator must never be left unable to stop.
    pub fn stop(
        &mut self,
        snapshot: &InteractiveSnapshot,
        widget: &str,
        rows: &[String],
        enqueue: impl FnOnce(InteractiveRequest) -> Result<(), String>,
    ) -> Result<(), String> {
        let channels = BTreeMap::new();
        self.submit(
            snapshot,
            widget,
            Intent::Stop(rows.to_vec()),
            |ids, serial| ids.binding(widget, &channels)?.stop_messages(rows, serial),
            enqueue,
        )?;
        if let Some(widget) = self.widgets.get_mut(widget) {
            for id in rows {
                widget.rows.entry(id.clone()).or_default().notice = None;
            }
        }
        Ok(())
    }

    /// Whether a job of this row runs or is about to run.
    fn needs_stop(&self, snapshot: &InteractiveSnapshot, widget: &str, row: &str) -> bool {
        self.last_control(widget, row).unwrap_or_else(|| {
            self.status(snapshot, widget, row)
                .is_some_and(|status| status.state == MessageState::Running)
        })
    }

    /// Number of jobs of a widget that send or wait for their last report.
    #[must_use]
    pub fn active_jobs(&self, snapshot: &InteractiveSnapshot, widget: &str) -> usize {
        let Some(ids) = self.widgets.get(widget) else {
            return 0;
        };
        ids.messages
            .keys()
            .filter_map(|row| self.status(snapshot, widget, row))
            .filter(|status| is_active(status.state))
            .count()
    }

    /// Rows that still run although the definition no longer permits it:
    /// deleted, or no longer enabled.
    #[must_use]
    pub fn withdrawn_rows(
        &self,
        snapshot: &InteractiveSnapshot,
        widget: &str,
        config: &GeneratorConfig,
    ) -> Vec<String> {
        let Some(ids) = self.widgets.get(widget) else {
            return Vec::new();
        };
        ids.messages
            .keys()
            .filter(|id| {
                !config
                    .messages
                    .iter()
                    .any(|row| row.id == **id && row.enabled)
                    && self.needs_stop(snapshot, widget, id)
            })
            .cloned()
            .collect()
    }

    /// Hand changed payloads and signal values of running rows to the worker,
    /// without restarting them. A change the queue refuses is offered again on
    /// the next call; an invalid definition leaves the accepted value running.
    pub fn update_running(
        &mut self,
        snapshot: &InteractiveSnapshot,
        widget: &str,
        config: &GeneratorConfig,
        mut resolve: impl FnMut(&MessageConfig) -> Option<ResolvedDbc>,
        mut enqueue: impl FnMut(InteractiveRequest) -> Result<(), String>,
    ) -> Result<(), String> {
        let channels = BTreeMap::new();
        for row in config.messages.iter().filter(|row| row.enabled) {
            if row.mode == SendMode::OneShot || self.is_pending(widget, &row.id) {
                continue;
            }
            let Some(run) = self
                .status(snapshot, widget, &row.id)
                .filter(|status| status.state == MessageState::Running)
                .and_then(|status| status.run)
            else {
                continue;
            };
            let Ok(value) = LiveValue::of(row, resolve(row).as_ref()) else {
                continue;
            };
            let requested = |ids: &Self| {
                let state = ids.widgets.get(widget)?.rows.get(&row.id)?;
                state.requested.clone()
            };
            if requested(self).as_ref() == Some(&value) {
                continue;
            }
            self.submit(
                snapshot,
                widget,
                Intent::Update(row.id.clone(), value.clone()),
                |ids, serial| Ok(ids.binding(widget, &channels)?.update(run, &value, serial)),
                &mut enqueue,
            )?;
            if let Some(widget) = self.widgets.get_mut(widget) {
                let state = widget.rows.entry(row.id.clone()).or_default();
                state.requested = Some(value);
                state.notice = None;
            }
        }
        Ok(())
    }

    /// Stop everything owned by widgets that no longer exist in the project
    /// (REQ-TX-024). Hidden, minimized or moved widgets still exist. The
    /// caller must request the central Stop all if this fails.
    pub fn stop_removed(
        &mut self,
        snapshot: &InteractiveSnapshot,
        exists: impl Fn(&str) -> bool,
        mut enqueue: impl FnMut(InteractiveRequest) -> Result<(), String>,
    ) -> Result<(), String> {
        let removed: Vec<String> = self
            .widgets
            .iter()
            .filter(|(widget, ids)| {
                !exists(widget)
                    && ids
                        .messages
                        .keys()
                        .any(|row| self.needs_stop(snapshot, widget, row))
            })
            .map(|(widget, _)| widget.clone())
            .collect();
        let channels = BTreeMap::new();
        for widget in removed {
            self.submit(
                snapshot,
                &widget,
                Intent::StopWidget,
                |ids, serial| Ok(ids.binding(&widget, &channels)?.stop_generator(serial)),
                &mut enqueue,
            )?;
        }
        Ok(())
    }

    /// Borrow the existing portable-to-runtime compiler for a registered widget.
    pub fn binding<'a>(
        &'a self,
        widget: &str,
        channels: &'a BTreeMap<String, ChannelId>,
    ) -> Result<GeneratorBinding<'a>, String> {
        let ids = self.widgets.get(widget).ok_or("unregistered widget")?;
        Ok(GeneratorBinding {
            generation: self.generation,
            generator: ids.generator,
            messages: &ids.messages,
            groups: &ids.groups,
            channels,
        })
    }

    /// Resolve a row only inside the current measurement and widget namespace.
    #[must_use]
    pub fn status<'a>(
        &self,
        snapshot: &'a InteractiveSnapshot,
        widget: &str,
        row: &str,
    ) -> Option<&'a MessageStatus> {
        if snapshot.generation != self.generation || snapshot.closed {
            return None;
        }
        let ids = self.widgets.get(widget)?;
        snapshot.messages.get(&MessageKey {
            generator: ids.generator,
            message: *ids.messages.get(row)?,
        })
    }
}

const fn is_active(state: MessageState) -> bool {
    matches!(state, MessageState::Running | MessageState::AwaitingReports)
}

/// Refusals that only say the job was already over.
fn job_ended(error: &InteractiveError) -> bool {
    matches!(
        error,
        InteractiveError::StaleRun(_)
            | InteractiveError::Scheduler {
                error: TxError::UnknownJob(_),
                ..
            }
            | InteractiveError::Frame {
                error: FrameUpdateError::UnknownJob(_),
                ..
            }
    )
}

/// Why the measurement refused a command, for the user.
#[must_use]
pub fn describe(error: &InteractiveError) -> String {
    match error {
        InteractiveError::HostDenied(reason) => reason.clone(),
        InteractiveError::Busy(_) => "a selected frame is still being sent".into(),
        InteractiveError::AddressInUse { address, .. } => format!(
            "source address 0x{address:02X} belongs to another ECU on this channel; \
             choose a free one"
        ),
        InteractiveError::StaleGeneration | InteractiveError::Closed => {
            "the measurement has ended".into()
        }
        InteractiveError::Capacity => "too many frames in this measurement".into(),
        InteractiveError::Scheduler { error, .. } => format!("{error:?}"),
        InteractiveError::Frame { error, .. } => format!("{error:?}"),
        error => format!("{error:?}"),
    }
}

/// Payload bytes in the format of the table.
#[must_use]
pub fn payload_text(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn micros(value: Duration) -> u64 {
    u64::try_from(value.as_micros()).unwrap_or(u64::MAX)
}

/// Project actual scheduler evidence without treating host acceptance as TX.
/// A pending flag must come from the caller's outstanding command tracking.
#[must_use]
pub fn project_status(runtime: Option<&MessageStatus>, pending: bool) -> Status {
    let Some(runtime) = runtime else {
        return Status {
            pending,
            ..Status::default()
        };
    };
    let counters = &runtime.counters;
    Status {
        active: is_active(runtime.state),
        pending,
        requested: counters.requested,
        host_accepted: counters.host_accepted,
        hardware_confirmed: counters.hardware_confirmed,
        synthetic_confirmed: counters.synthetic_confirmed,
        other_confirmed: counters.other_confirmed,
        failed: counters.failed,
        cancelled: counters.cancelled,
        missed_slots: counters.missed_slots,
        evidence_incomplete: counters.evidence_incomplete
            || runtime.state == MessageState::EndedUnknown,
        timestamp_quality: counters
            .last_confirmation
            .as_ref()
            .map(|(_, origin)| format!("{origin:?}")),
        error: if let Some(address) = runtime.source_address.filter(|_| runtime.address_conflict) {
            Some(format!(
                "Stopped: another ECU also uses source address 0x{address:02X}"
            ))
        } else {
            counters
                .last_failure
                .as_ref()
                .map(|failure| format!("{failure:?}"))
        },
        last_lateness_us: counters.last_lateness.map(micros),
        max_lateness_us: micros(counters.max_lateness),
        max_request_jitter_us: micros(counters.max_request_jitter),
        label: match runtime.state {
            MessageState::Idle => "Idle",
            MessageState::Running => "Running",
            MessageState::AwaitingReports => "Awaiting reports",
            MessageState::Completed => "Completed",
            MessageState::Stopped => "Stopped",
            MessageState::EndedUnknown => "Ended; evidence incomplete",
        }
        .into(),
        // The worker snapshot does not report effective payload or revision.
        // Never substitute draft bytes for an acknowledged runtime payload.
        ..Status::default()
    }
}

/// Project one portable row for the native renderer. The caller must supply
/// only a DBC resolution verified against the current resource revision and
/// logical channel. Missing or mismatched bindings are visibly non-startable.
/// This function neither edits the project nor constructs a TX command.
#[must_use]
pub fn project_message(
    row: &MessageConfig,
    runtime: Option<&MessageStatus>,
    pending: bool,
    resolved: Option<&ResolvedDbc>,
) -> Message {
    let mut problem = row.validate().err();
    let mut payload = row.payload.clone();
    let mut signals = Vec::new();
    let mut dbc_changed = false;
    if let Some(reference) = &row.dbc {
        if let Some(dbc) = resolved.filter(|dbc| dbc.message.name == reference.message) {
            dbc_changed = dbc.definition != reference.definition;
            let definitions = &dbc.message.signals;
            let active = dbc
                .message
                .active_signals(|index| reference.signals.get(&definitions[index].name).copied());
            signals = definitions
                .iter()
                .zip(active)
                .filter(|(_, active)| *active)
                .map(|(signal, _)| Signal {
                    name: signal.name.clone(),
                    // A signal without a saved value is sent as raw zero.
                    value: reference
                        .signals
                        .get(&signal.name)
                        .copied()
                        .unwrap_or_else(|| signal.conversion.convert_float(0.0)),
                    unit: signal.unit.clone(),
                    editable: true,
                })
                .collect();
        }
        match LiveValue::of(row, resolved) {
            Ok(value) => payload = value.frame.data().to_vec(),
            Err(error) => {
                // Show the declared length, not an empty classic frame.
                payload =
                    resolved.map_or_else(Vec::new, |dbc| vec![0; usize::from(dbc.message.length)]);
                problem.get_or_insert(error);
            }
        }
    }
    let request = row.j1939_request();
    if let Some(request) = request {
        payload = request.payload().to_vec();
        if let Err(error) = LiveValue::of(row, None) {
            problem.get_or_insert(error);
        }
    }
    let format = if row.fd {
        CanFormat::Fd
    } else {
        CanFormat::Classic
    };
    let dlc = (0..=15)
        .find(|&dlc| payload_len_from_dlc(format, dlc).map(usize::from) == Some(payload.len()))
        .unwrap_or(u8::MAX);
    let payload = payload_text(&payload);
    Message {
        id: row.id.clone(),
        draft: Draft {
            name: row.name.clone(),
            group: row.group.clone(),
            enabled: row.enabled,
            channel: row.channel.clone(),
            can_id: format!("0x{:X}", row.can_id),
            extended: row.extended,
            fd: row.fd,
            brs: row.brs,
            dlc,
            payload,
            cycle_ms: row.period_ms,
            delay_ms: row.delay_ms,
            repetitions: row.repetitions,
            mode: match row.mode {
                SendMode::OneShot => Mode::OneShot,
                SendMode::Cyclic => Mode::Cyclic,
                SendMode::OnChange => Mode::OnChange,
                SendMode::Waveform => Mode::Waveform,
            },
            dbc: row.dbc.as_ref().map(|reference| DbcKey {
                path: reference.path.clone(),
                message: reference.message.clone(),
                can_id: row.can_id,
                extended: row.extended,
            }),
            request,
        },
        signals,
        problem,
        dbc_changed,
        status: project_status(runtime, pending),
    }
}

/// Copy a lossless, bounded subset of the portable definition. Include only
/// referenced groups; keep DBC values and waveform definitions intact.
pub fn copy_messages(config: &GeneratorConfig, selected: &[String]) -> Result<String, String> {
    config.validate()?;
    if selected.is_empty() {
        return Err("select at least one message".into());
    }
    let ids: BTreeSet<_> = selected.iter().collect();
    if ids.len() != selected.len() {
        return Err("duplicate selected message".into());
    }
    let mut subset = GeneratorConfig::default();
    subset.messages = config
        .messages
        .iter()
        .filter(|row| ids.contains(&row.id))
        .cloned()
        .collect();
    if subset.messages.len() != selected.len() {
        return Err("selected message no longer exists".into());
    }
    subset.groups = config
        .groups
        .iter()
        .filter(|group| {
            subset
                .messages
                .iter()
                .any(|row| row.group.as_ref() == Some(&group.id))
        })
        .cloned()
        .collect();
    subset.encode()
}

/// Validate a complete clipboard candidate and allocate fresh group and row
/// IDs. Return a new portable draft; the caller owns explicit project editing
/// and save. No runtime, permission or active state is copied.
pub fn paste_messages(config: &GeneratorConfig, text: &str) -> Result<GeneratorConfig, String> {
    config.validate()?;
    let incoming = GeneratorConfig::decode(text)?;
    if incoming.messages.is_empty() {
        return Err("clipboard contains no messages".into());
    }
    add_definitions(config, incoming)
}

/// Add all definitions of another generator with fresh identities. The rows
/// have Use off, and sequences keep sending their own rows.
pub fn add_definitions(
    config: &GeneratorConfig,
    mut incoming: GeneratorConfig,
) -> Result<GeneratorConfig, String> {
    let mut candidate = config.clone();
    let mut group_ids = BTreeMap::new();
    for mut group in incoming.groups.drain(..) {
        let fresh = new_workspace_id()?;
        group_ids.insert(group.id, fresh.clone());
        group.id = fresh;
        candidate.groups.push(group);
    }
    let mut row_ids = BTreeMap::new();
    for mut row in incoming.messages.drain(..) {
        let fresh = new_workspace_id()?;
        row_ids.insert(std::mem::replace(&mut row.id, fresh.clone()), fresh);
        // New rows never arrive ready to send.
        row.enabled = false;
        row.group = row
            .group
            .map(|group| {
                group_ids
                    .get(&group)
                    .cloned()
                    .ok_or("missing clipboard group")
            })
            .transpose()?;
        candidate.messages.push(row);
    }
    for mut sequence in incoming.sequences.drain(..) {
        sequence.id = new_workspace_id()?;
        for step in &mut sequence.steps {
            if let StepConfig::Send { message } = step {
                // A row that was deleted already must not turn into another.
                *message = match row_ids.get(message) {
                    Some(fresh) => fresh.clone(),
                    None => new_workspace_id()?,
                };
            }
        }
        candidate.sequences.push(sequence);
    }
    candidate.encode()?;
    Ok(candidate)
}
