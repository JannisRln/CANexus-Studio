//! Measurement-local Interactive Generator identity and acknowledgement bridge.
//!
//! The project owns portable definitions and the capture worker owns the
//! runtime. This registry owns neither. It never schedules or transmits frames.

use std::collections::BTreeMap;

use canexus_core::{
    event::ChannelId,
    session::Generation,
    transmit::interactive::{
        GeneratorId, GroupId, InteractiveError, InteractiveOutcome, InteractiveSnapshot, MessageId,
        MessageKey, MessageStatus, MAX_INTERACTIVE_MESSAGES,
    },
};
use canexus_project::{
    interactive_generator::GeneratorConfig, interactive_generator_binding::GeneratorBinding,
};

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
}

impl MeasurementIdentities {
    /// Create an empty registry for the generation reported by the live worker.
    #[must_use]
    pub fn new(generation: Generation) -> Self {
        Self {
            generation,
            widgets: BTreeMap::new(),
            next_serial: 1,
        }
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
