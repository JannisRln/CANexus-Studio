//! Measurement-local Interactive Generator identity and acknowledgement bridge.
//!
//! The project owns portable definitions and the capture worker owns the
//! runtime. This registry owns neither. It never schedules or transmits frames.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use canexus_core::{
    can::{payload_len_from_dlc, CanFormat, CanFrameFlags, CanId},
    event::ChannelId,
    session::Generation,
    transmit::interactive::{
        GeneratorId, GroupId, InteractiveError, InteractiveOutcome, InteractiveRequest,
        InteractiveSnapshot, MessageId, MessageKey, MessageState, MessageStatus,
        MAX_INTERACTIVE_MESSAGES,
    },
};
use canexus_project::{
    interactive_generator::{GeneratorConfig, MessageConfig, SendMode},
    interactive_generator_binding::{GeneratorBinding, ResolvedDbc},
    new_workspace_id,
};

use crate::interactive_generator_ui::{DbcKey, Draft, Message, Mode, Signal, Status};

/// Why an accepted queue entry has no trustworthy command result.
///
/// None of these states proves cancellation. The host must request the
/// independent central Stop all fence and require a new measurement before
/// dispatching more interactive commands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandUncertainty {
    SessionEnded,
    ResultSuperseded,
    TimedOut,
}

/// Control-plane evidence, never a statement about bus transmission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandProgress {
    Idle,
    Waiting(u64),
    Resolved {
        serial: u64,
        outcome: Result<InteractiveOutcome, InteractiveError>,
    },
    Uncertain {
        serial: u64,
        reason: CommandUncertainty,
    },
}

struct PendingCommand {
    serial: u64,
    deadline: Duration,
}

struct WidgetIdentities {
    generator: GeneratorId,
    messages: BTreeMap<String, MessageId>,
    groups: BTreeMap<String, GroupId>,
}

/// One bounded, collision-free registry for the current measurement generation.
///
/// Retain mappings until measurement end, including removed definitions. The
/// workspace must allocate fresh portable IDs for new definitions and must
/// await runtime cancellation before removing an active definition.
pub struct MeasurementIdentities {
    generation: Generation,
    widgets: BTreeMap<String, WidgetIdentities>,
    next_serial: u64,
    pending: Option<PendingCommand>,
    uncertainty: Option<(u64, CommandUncertainty)>,
}

impl MeasurementIdentities {
    /// Create an empty registry for the generation reported by the live worker.
    #[must_use]
    pub fn new(generation: Generation) -> Self {
        Self {
            generation,
            widgets: BTreeMap::new(),
            next_serial: 1,
            pending: None,
            uncertainty: None,
        }
    }

    #[must_use]
    pub const fn generation(&self) -> Generation {
        self.generation
    }

    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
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

    /// Allocate a unique correlation serial across all widgets in this session.
    /// Do not reuse a serial when a bounded queue refuses a command.
    pub fn next_serial(&mut self) -> Result<u64, String> {
        let serial = self.next_serial;
        self.next_serial = serial
            .checked_add(1)
            .ok_or("measurement command identity exhausted")?;
        Ok(serial)
    }

    /// Queue at most one result-dependent interactive command per measurement.
    ///
    /// The caller supplies the latest worker snapshot, a monotonic clock and
    /// the existing nonblocking TX queue. The deadline bounds acknowledgement
    /// waiting, not hardware execution. A rejected queue entry is never retried.
    /// Emergency Stop all must remain independent of this normal command gate;
    /// if a scoped Stop cannot be queued, the host uses that safety path.
    pub fn submit(
        &mut self,
        snapshot: &InteractiveSnapshot,
        now: Duration,
        timeout: Duration,
        prepare: impl FnOnce(&Self, u64) -> Result<InteractiveRequest, String>,
        enqueue: impl FnOnce(InteractiveRequest) -> Result<(), String>,
    ) -> Result<u64, String> {
        if self.uncertainty.is_some() {
            return Err("unconfirmed command; stop the measurement".into());
        }
        if self.pending.is_some() {
            return Err("an interactive command is awaiting acknowledgement".into());
        }
        if snapshot.closed || snapshot.generation != self.generation {
            return Err("interactive measurement is unavailable".into());
        }
        let deadline = now
            .checked_add(timeout)
            .filter(|deadline| *deadline > now)
            .ok_or("invalid acknowledgement deadline")?;
        let serial = self.next_serial()?;
        // A nonempty worker result at or beyond this serial would mean another
        // producer used the registry's private command namespace.
        if snapshot
            .last_result
            .as_ref()
            .is_some_and(|(reported, _)| *reported >= serial)
        {
            self.uncertainty = Some((serial, CommandUncertainty::ResultSuperseded));
            return Err("interactive command namespace is not exclusive".into());
        }
        let request = prepare(self, serial)?;
        if request.generation != self.generation || request.serial != serial {
            return Err("interactive command identity mismatch".into());
        }
        enqueue(request)?;
        self.pending = Some(PendingCommand { serial, deadline });
        Ok(serial)
    }

    /// Escalate a refused scoped Stop through the independent central fence.
    /// A busy acknowledgement slot must not leave the operator unable to stop.
    pub fn submit_stop(
        &mut self,
        snapshot: &InteractiveSnapshot,
        now: Duration,
        timeout: Duration,
        prepare: impl FnOnce(&Self, u64) -> Result<InteractiveRequest, String>,
        enqueue: impl FnOnce(InteractiveRequest) -> Result<(), String>,
        request_stop_all: impl FnOnce(),
    ) -> Result<u64, String> {
        self.submit(snapshot, now, timeout, prepare, enqueue)
            .map_err(|error| {
                request_stop_all();
                format!("Scoped Stop failed ({error}). Stop all requested.")
            })
    }

    /// Reconcile the single worker result slot against the pending command.
    ///
    /// The exact acknowledgement must be observed before the deadline.
    /// Once uncertain, fail closed for the rest of the measurement. An old
    /// snapshot or a late result cannot clear the uncertainty; the caller must
    /// use central Stop all and dispose of the measurement.
    pub fn observe(
        &mut self,
        snapshot: Option<&InteractiveSnapshot>,
        now: Duration,
    ) -> CommandProgress {
        if let Some((serial, reason)) = self.uncertainty {
            return CommandProgress::Uncertain { serial, reason };
        }
        let Some(pending) = &self.pending else {
            return CommandProgress::Idle;
        };
        let serial = pending.serial;
        let reason = match snapshot {
            None => {
                if now < pending.deadline {
                    return CommandProgress::Waiting(serial);
                }
                CommandUncertainty::TimedOut
            }
            Some(snapshot) if snapshot.closed || snapshot.generation != self.generation => {
                CommandUncertainty::SessionEnded
            }
            // The snapshot has no result timestamp. Once the observation
            // deadline is reached, even an exact serial cannot establish
            // that the acknowledgement arrived within the allowed interval.
            Some(_) if now >= pending.deadline => CommandUncertainty::TimedOut,
            Some(snapshot) => {
                if let Some((reported, outcome)) = &snapshot.last_result {
                    if *reported == serial {
                        self.pending = None;
                        return CommandProgress::Resolved {
                            serial,
                            outcome: outcome.clone(),
                        };
                    }
                    if *reported > serial {
                        self.pending = None;
                        self.uncertainty = Some((serial, CommandUncertainty::ResultSuperseded));
                        return CommandProgress::Uncertain {
                            serial,
                            reason: CommandUncertainty::ResultSuperseded,
                        };
                    }
                }
                return CommandProgress::Waiting(serial);
            }
        };
        self.pending = None;
        self.uncertainty = Some((serial, reason));
        CommandProgress::Uncertain { serial, reason }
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

    /// Match the exact command result, not a result belonging to another row.
    ///
    /// The worker retains only its latest result. A missing result is not proof
    /// of success or permission to retry; the host must reconcile live state.
    #[must_use]
    pub fn result<'a>(
        &self,
        snapshot: &'a InteractiveSnapshot,
        serial: u64,
    ) -> Option<&'a Result<InteractiveOutcome, InteractiveError>> {
        if snapshot.generation != self.generation || snapshot.closed {
            return None;
        }
        let (reported, result) = snapshot.last_result.as_ref()?;
        (*reported == serial).then_some(result)
    }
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
        active: matches!(
            runtime.state,
            MessageState::Running | MessageState::AwaitingReports
        ),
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
        error: counters
            .last_failure
            .as_ref()
            .map(|failure| format!("{failure:?}")),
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
    if let Some(reference) = &row.dbc {
        let id = if row.extended {
            CanId::extended(row.can_id)
        } else {
            u16::try_from(row.can_id).ok().and_then(CanId::standard)
        };
        let flags = if row.fd {
            CanFrameFlags {
                bit_rate_switch: row.brs,
                ..CanFrameFlags::FD
            }
        } else {
            CanFrameFlags::CLASSIC
        };
        if let (Some(id), Some(dbc)) = (id, resolved) {
            if dbc.path != reference.path || dbc.id != id || dbc.message.name != reference.message {
                problem = Some("DBC message identity mismatch".into());
            } else if problem.is_none() {
                let values: Vec<_> = reference
                    .signals
                    .iter()
                    .map(|(name, value)| (name.as_str(), *value))
                    .collect();
                match dbc.message.encode_frame(id, flags, &values) {
                    Ok(frame) => {
                        payload = frame.data().to_vec();
                        for signal in &dbc.message.signals {
                            if let Some(value) = reference.signals.get(&signal.name) {
                                signals.push(Signal {
                                    name: signal.name.clone(),
                                    value: *value,
                                    unit: signal.unit.clone(),
                                    editable: true,
                                });
                            }
                        }
                    }
                    Err(error) => problem = Some(format!("DBC encoding failed: {error:?}")),
                }
            }
        } else {
            problem = Some("Unresolved or stale DBC resource".into());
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
    let payload = payload
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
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
        },
        signals,
        problem,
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
    let mut incoming = GeneratorConfig::decode(text)?;
    if incoming.messages.is_empty() {
        return Err("clipboard contains no messages".into());
    }
    let mut candidate = config.clone();
    let mut group_ids = BTreeMap::new();
    for mut group in incoming.groups.drain(..) {
        let fresh = new_workspace_id()?;
        group_ids.insert(group.id, fresh.clone());
        group.id = fresh;
        candidate.groups.push(group);
    }
    for mut row in incoming.messages.drain(..) {
        row.id = new_workspace_id()?;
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
    candidate.encode()?;
    Ok(candidate)
}
