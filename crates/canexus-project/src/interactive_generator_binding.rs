//! Transient bridge from portable generator definitions to the shared TX scheduler.
//!
//! The measurement host supplies identities that it never reuses while a
//! generation is alive, exact logical channel bindings and a current DBC
//! resolver. This module cannot grant access, poll the scheduler or transmit.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use canexus_core::{
    can::{payload_len_from_dlc, CanFrame, CanFrameFlags, CanId},
    dbc::{
        codec::DbcMessageEncodeError,
        import::{DbcMessage, DEFINITION_DIGITS},
    },
    event::ChannelId,
    protocol_plugin::j1939::request::{RequestEffect, NULL_ADDRESS},
    session::Generation,
    transmit::{
        interactive::{
            GeneratorId, GroupId, InteractiveAction, InteractiveRequest, MessageId, MessageKey,
            MessagePlan, RunId, StartMessage, MAX_INTERACTIVE_GROUP,
        },
        TxJobSpec,
    },
};

use crate::interactive_generator::{GeneratorConfig, MessageConfig, SendMode};

pub(crate) fn is_definition_id(text: &str) -> bool {
    text.len() == DEFINITION_DIGITS
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Shown for a row whose message is defined differently than accepted.
pub const DEFINITION_CHANGED: &str = "DBC changed: stop the frame, check its values, then accept";

/// A host-resolved definition from the current verified DBC resource revision.
/// The host must refuse stale resources rather than fall back to saved bytes.
pub struct ResolvedDbc {
    pub path: String,
    pub id: CanId,
    pub message: DbcMessage,
    /// [`DbcMessage::definition_id`] of `message`.
    pub definition: String,
}

/// Measurement-local identity and routing snapshot for one widget.
pub struct GeneratorBinding<'a> {
    pub generation: Generation,
    pub generator: GeneratorId,
    pub messages: &'a BTreeMap<String, MessageId>,
    pub groups: &'a BTreeMap<String, GroupId>,
    pub channels: &'a BTreeMap<String, ChannelId>,
}

impl GeneratorBinding<'_> {
    fn validate_identities(&self) -> Result<(), String> {
        if self.messages.values().collect::<BTreeSet<_>>().len() != self.messages.len()
            || self.groups.values().collect::<BTreeSet<_>>().len() != self.groups.len()
        {
            return Err("aliased runtime identity".into());
        }
        Ok(())
    }

    fn key(&self, id: &str) -> Result<MessageKey, String> {
        Ok(MessageKey {
            generator: self.generator,
            message: *self.messages.get(id).ok_or("unbound message identity")?,
        })
    }

    fn request(&self, serial: u64, action: InteractiveAction) -> InteractiveRequest {
        InteractiveRequest {
            generation: self.generation,
            serial,
            action,
        }
    }

    /// Build a complete atomic start request from explicit selected row IDs.
    /// No state is mutated if any selected row cannot be resolved.
    pub fn start(
        &self,
        config: &GeneratorConfig,
        selected: &[String],
        serial: u64,
        mut resolve: impl FnMut(&MessageConfig) -> Option<ResolvedDbc>,
    ) -> Result<InteractiveRequest, String> {
        config.validate()?;
        self.validate_identities()?;
        if selected.is_empty() || selected.len() > MAX_INTERACTIVE_GROUP {
            return Err("invalid start selection size".into());
        }
        let mut keys = BTreeSet::new();
        let mut starts = Vec::with_capacity(selected.len());
        for id in selected {
            let key = self.key(id)?;
            if !keys.insert(key) {
                return Err("duplicate selected message".into());
            }
            let row = config
                .messages
                .iter()
                .find(|row| row.id == *id)
                .ok_or("message no longer exists")?;
            if !row.enabled {
                return Err("message disabled".into());
            }
            let channel = *self
                .channels
                .get(&row.channel)
                .ok_or("unbound logical channel")?;
            let group = row
                .group
                .as_ref()
                .map(|group| {
                    self.groups
                        .get(group)
                        .copied()
                        .ok_or("unbound group identity")
                })
                .transpose()?;
            starts.push(StartMessage {
                key,
                group,
                enabled: true,
                plan: compile(row, channel, &mut resolve)?,
                source_address: request_source(row),
            });
        }
        Ok(self.request(serial, InteractiveAction::StartGroup(starts)))
    }

    /// Stop exactly one message, including a disabled or removed portable row.
    pub fn stop_message(&self, id: &str, serial: u64) -> Result<InteractiveRequest, String> {
        self.validate_identities()?;
        Ok(self.request(serial, InteractiveAction::Stop(self.key(id)?)))
    }

    /// Replace the values of a running job without restarting it.
    #[must_use]
    pub fn update(&self, run: RunId, value: &LiveValue, serial: u64) -> InteractiveRequest {
        let action = match &value.signals {
            Some(values) => InteractiveAction::ReplaceSignals {
                run,
                values: values.clone(),
            },
            _ => InteractiveAction::UpdateFrame {
                run,
                frame: value.frame,
            },
        };
        self.request(serial, action)
    }

    /// Stop exactly the listed rows; idle rows are unaffected.
    pub fn stop_messages(&self, ids: &[String], serial: u64) -> Result<InteractiveRequest, String> {
        self.validate_identities()?;
        let keys = ids
            .iter()
            .map(|id| self.key(id))
            .collect::<Result<_, _>>()?;
        Ok(self.request(serial, InteractiveAction::StopMessages(keys)))
    }

    /// Explicit widget stop. Hiding or changing pages must not invoke this.
    pub fn stop_generator(&self, serial: u64) -> InteractiveRequest {
        self.request(serial, InteractiveAction::StopGenerator(self.generator))
    }

    /// Withdraw one identity before deleting it from the host registry.
    /// The caller must wait for successful runtime acknowledgement.
    pub fn remove_message(&self, id: &str, serial: u64) -> Result<InteractiveRequest, String> {
        self.validate_identities()?;
        Ok(self.request(serial, InteractiveAction::Remove(self.key(id)?)))
    }
}

/// Typed identifier of a saved row.
#[must_use]
pub fn row_can_id(row: &MessageConfig) -> Option<CanId> {
    if row.extended {
        CanId::extended(row.can_id)
    } else {
        u16::try_from(row.can_id).ok().and_then(CanId::standard)
    }
}

/// What a row currently transmits: the encoded frame and, for a DBC row, the
/// physical values of the signals its multiplexors select.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveValue {
    pub frame: CanFrame,
    /// Active signal values of a cyclic DBC row, whose job encodes them itself.
    pub signals: Option<Vec<(String, f64)>>,
}

impl LiveValue {
    /// Encodes the saved definition. A DBC row needs its current definition;
    /// a missing or different message is refused, never replaced silently.
    pub fn of(row: &MessageConfig, dbc: Option<&ResolvedDbc>) -> Result<Self, String> {
        if row.requested_pgn.is_some() {
            return Ok(Self {
                frame: request_frame(row)?,
                signals: None,
            });
        }
        let id = row_can_id(row).ok_or("invalid CAN identifier")?;
        let flags = if row.fd {
            CanFrameFlags {
                bit_rate_switch: row.brs,
                ..CanFrameFlags::FD
            }
        } else {
            CanFrameFlags::CLASSIC
        };
        let Some(reference) = &row.dbc else {
            let dlc = (0..=15)
                .find(|&dlc| {
                    payload_len_from_dlc(flags.format, dlc).map(usize::from)
                        == Some(row.payload.len())
                })
                .ok_or("invalid payload length")?;
            let frame = CanFrame::new(id, flags, dlc, &row.payload)
                .map_err(|error| format!("invalid frame: {error:?}"))?;
            return Ok(Self {
                frame,
                signals: None,
            });
        };
        let dbc = dbc.ok_or("DBC message not available on this channel")?;
        if dbc.path != reference.path || dbc.id != id || dbc.message.name != reference.message {
            return Err("DBC message identity mismatch".into());
        }
        let message = &dbc.message;
        if dbc.definition != reference.definition {
            return Err(DEFINITION_CHANGED.into());
        }
        if let Some(unknown) = reference
            .signals
            .keys()
            .find(|name| !message.signals.iter().any(|signal| signal.name == **name))
        {
            return Err(format!("signal {unknown} is no longer in the DBC message"));
        }
        let value = |index: usize| {
            let signal: &canexus_core::dbc::import::DbcSignal = &message.signals[index];
            reference.signals.get(&signal.name).copied()
        };
        // Values of unselected multiplexed signals stay saved but are not sent.
        let signals: Vec<_> = message
            .active_signals(value)
            .into_iter()
            .enumerate()
            .filter(|(_, active)| *active)
            .filter_map(|(index, _)| Some((message.signals[index].name.clone(), value(index)?)))
            .collect();
        let values: Vec<_> = signals.iter().map(|(n, v)| (n.as_str(), *v)).collect();
        let frame = message
            .encode_frame(id, flags, &values)
            .map_err(|error| match error {
                DbcMessageEncodeError::UnrepresentableLength(length) if length > 64 => {
                    format!("the DBC message has {length} bytes and does not fit one CAN frame")
                }
                DbcMessageEncodeError::UnrepresentableLength(length) if !row.fd => {
                    format!("the DBC message has {length} bytes; turn on FD")
                }
                error => format!("DBC encoding failed: {error:?}"),
            })?;
        Ok(Self {
            frame,
            signals: (row.mode == SendMode::Cyclic).then_some(signals),
        })
    }
}

/// Source address that no other node may use while `row` sends its request.
pub(crate) fn request_source(row: &MessageConfig) -> Option<u8> {
    row.j1939_request()
        .map(|request| request.source)
        .filter(|&source| source != NULL_ADDRESS)
}

/// The frame of a J1939 request. Requests that clear faults are refused here:
/// they need a confirmation of their own. Only groups known to be plain
/// information may be requested repeatedly.
fn request_frame(row: &MessageConfig) -> Result<CanFrame, String> {
    let request = row.j1939_request().ok_or("invalid J1939 request")?;
    let pgn = request.pgn;
    let name = pgn
        .standard_name()
        .map_or_else(|| format!("PGN 0x{:X}", pgn.raw()), str::to_owned);
    match (pgn.request_effect(), row.mode) {
        (RequestEffect::ClearsFaults, _) => Err(format!(
            "{name}: the generator does not send requests that clear faults"
        )),
        (_, SendMode::OnChange | SendMode::Waveform) => {
            Err("a request is sent once or cyclically".into())
        }
        (RequestEffect::Unknown, SendMode::Cyclic) => Err(format!(
            "{name} is not known to be read-only; request it with One-shot"
        )),
        _ => request
            .frame()
            .map_err(|error| format!("invalid J1939 request: {error:?}")),
    }
}

fn compile(
    row: &MessageConfig,
    channel: ChannelId,
    resolve: &mut impl FnMut(&MessageConfig) -> Option<ResolvedDbc>,
) -> Result<MessagePlan, String> {
    if row.mode == SendMode::Waveform {
        return Err("waveform requires the qualified generator compiler".into());
    }
    let initial_delay = Duration::from_millis(row.delay_ms);
    let period = Duration::from_millis(row.period_ms);
    let repetitions = (row.repetitions != 0).then_some(row.repetitions);
    if row.mode != SendMode::Cyclic && !initial_delay.is_zero() {
        return Err("non-cyclic delayed start is unsupported".into());
    }
    let dbc = row.dbc.as_ref().and_then(|_| resolve(row));
    let LiveValue { frame, signals } = LiveValue::of(row, dbc.as_ref())?;
    Ok(match (row.mode, signals.zip(dbc)) {
        (SendMode::Cyclic, Some((values, dbc))) => {
            MessagePlan::Scheduled(TxJobSpec::SignalDriven {
                channel,
                id: frame.id(),
                flags: frame.flags(),
                message: dbc.message,
                values,
                initial_delay,
                period,
                repetitions,
            })
        }
        (SendMode::Cyclic, None) => MessagePlan::Scheduled(TxJobSpec::Cyclic {
            channel,
            frame,
            initial_delay,
            period,
            repetitions,
        }),
        (SendMode::OneShot, _) => MessagePlan::Scheduled(TxJobSpec::OneShot { channel, frame }),
        (SendMode::OnChange, _) => MessagePlan::OnChange {
            channel,
            baseline: frame,
        },
        (SendMode::Waveform, _) => {
            return Err("waveform requires the qualified generator compiler".into())
        }
    })
}
