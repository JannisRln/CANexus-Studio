//! Named, independent Trace view filters and transactional rule moves.
//! No capture, recording, or transport configuration is modified here.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use canexus_core::{
    can::{CanFrame, CanId},
    event::Observed,
};
use serde::{Deserialize, Serialize};

use crate::{
    dbc_library::{ChannelScope, DbcSlot},
    trace_signal_filter::SignalFilter,
};

pub(crate) const MAX_GROUPS: usize = 32;
pub(crate) const MAX_RULES: usize = 128;
pub(crate) const MAX_NAME: usize = 64;

pub(crate) type QueryKey = Vec<(FilterKind, Target, String)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FilterKind {
    Pass,
    Stop,
}

impl FilterKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Pass => "Pass",
            Self::Stop => "Stop",
        }
    }
}

/// A DBC interpretation is identified by its resource and configured scope,
/// not by a display name or process-local import number.
#[derive(Clone, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DbcBinding {
    pub(crate) path: Option<PathBuf>,
    pub(crate) scope: Option<u32>,
    pub(crate) message: String,
    pub(crate) signal: Option<String>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    pub(crate) id: u32,
    pub(crate) extended: bool,
    pub(crate) channel: Option<u32>,
    pub(crate) dbc: Option<DbcBinding>,
}

fn scope(slot: &DbcSlot) -> Option<u32> {
    match slot.scope {
        ChannelScope::All => None,
        ChannelScope::Channel(channel) => Some(channel),
    }
}

fn path(slot: &DbcSlot) -> Result<Option<PathBuf>, String> {
    slot.entry
        .path
        .as_ref()
        .map(|path| std::path::absolute(path).map_err(|error| error.to_string()))
        .transpose()
}

impl Target {
    pub(crate) fn frame(event: &Observed<CanFrame>) -> Self {
        Self {
            id: event.value.id().raw(),
            extended: event.value.id().is_extended(),
            channel: Some(event.channel.get()),
            dbc: None,
        }
    }

    pub(crate) fn from_dbc(
        slot: &DbcSlot,
        id: CanId,
        signal: Option<&str>,
        channel: Option<u32>,
    ) -> Result<Self, String> {
        let message = slot.entry.message(id).ok_or("Unknown DBC message")?;
        Ok(Self {
            id: id.raw(),
            extended: id.is_extended(),
            channel: channel.or_else(|| scope(slot)),
            dbc: Some(DbcBinding {
                path: path(slot)?,
                scope: scope(slot),
                message: message.message.name.clone(),
                signal: signal.map(str::to_owned),
            }),
        })
    }

    fn can_id(&self) -> Option<CanId> {
        if self.extended {
            CanId::extended(self.id)
        } else {
            CanId::standard(u16::try_from(self.id).ok()?)
        }
    }

    pub(crate) fn label(&self) -> String {
        let id = format!("0x{:X}{}", self.id, if self.extended { " ext" } else { "" });
        let channel = self.channel.map_or_else(
            || "all channels".to_owned(),
            |channel| format!("CAN {}", u64::from(channel) + 1),
        );
        match &self.dbc {
            Some(binding) => {
                let name = binding.signal.as_ref().map_or_else(
                    || binding.message.clone(),
                    |signal| format!("{}.{}", binding.message, signal),
                );
                let source = binding
                    .path
                    .as_ref()
                    .map_or_else(|| "demo".to_owned(), |path| path.display().to_string());
                format!("{name} · {id} · {channel} · {source}")
            }
            None => format!("{id} · {channel}"),
        }
    }

    pub(crate) fn is_signal(&self) -> bool {
        self.dbc
            .as_ref()
            .is_some_and(|binding| binding.signal.is_some())
    }

    fn valid(&self) -> bool {
        self.can_id().is_some()
            && self.dbc.as_ref().is_none_or(|binding| {
                !binding.message.is_empty()
                    && binding.message.len() <= 1024
                    && binding
                        .signal
                        .as_ref()
                        .is_none_or(|signal| !signal.is_empty() && signal.len() <= 1024)
                    && binding
                        .path
                        .as_ref()
                        .is_none_or(|path| path.is_absolute() && path.as_os_str().len() <= 8192)
                    && binding
                        .scope
                        .is_none_or(|channel| self.channel == Some(channel))
            })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    pub(crate) key: u64,
    pub(crate) target: Target,
    /// Empty selects signal presence; otherwise use the existing value grammar.
    pub(crate) condition: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Group {
    pub(crate) key: u64,
    pub(crate) name: String,
    pub(crate) kind: FilterKind,
    pub(crate) enabled: bool,
    pub(crate) rules: Vec<Rule>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FilterGroups {
    pub(crate) bypass: bool,
    pub(crate) groups: Vec<Group>,
    next_key: u64,
}

impl FilterGroups {
    /// New Trace views start with one editable, disabled Pass group.
    pub(crate) fn starter() -> Self {
        Self {
            bypass: false,
            groups: vec![Group {
                key: 1,
                name: "Pass filter 1".into(),
                kind: FilterKind::Pass,
                enabled: false,
                rules: Vec::new(),
            }],
            next_key: 1,
        }
    }

    pub(crate) fn is_starter(&self) -> bool {
        !self.bypass
            && self.next_key == 1
            && matches!(self.groups.as_slice(), [group]
                if group.key == 1
                    && group.name == "Pass filter 1"
                    && group.kind == FilterKind::Pass
                    && !group.enabled
                    && group.rules.is_empty())
    }

    pub(crate) fn active(&self) -> bool {
        !self.bypass
            && self
                .groups
                .iter()
                .any(|group| group.enabled && !group.rules.is_empty())
    }

    pub(crate) fn active_count(&self) -> usize {
        if self.bypass {
            0
        } else {
            self.groups
                .iter()
                .filter(|group| group.enabled && !group.rules.is_empty())
                .count()
        }
    }

    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.groups.len() > MAX_GROUPS {
            return Err("Too many Trace filter groups");
        }
        let mut keys = HashSet::new();
        let mut rule_count = 0;
        for group in &self.groups {
            if group.key == 0
                || group.key > self.next_key
                || !keys.insert(group.key)
                || group.name.trim().is_empty()
                || group.name.chars().count() > MAX_NAME
            {
                return Err("Invalid Trace filter group");
            }
            for rule in &group.rules {
                rule_count += 1;
                if rule_count > MAX_RULES
                    || rule.key == 0
                    || rule.key > self.next_key
                    || !keys.insert(rule.key)
                    || !rule.target.valid()
                    || rule.condition.chars().count()
                        > crate::trace_signal_filter::SIGNAL_FILTER_MAX
                    || (!rule.target.is_signal() && !rule.condition.is_empty())
                {
                    return Err("Invalid or excessive Trace filter rules");
                }
            }
        }
        Ok(())
    }

    fn key(&mut self) -> Result<u64, &'static str> {
        self.next_key = self
            .next_key
            .checked_add(1)
            .ok_or("Filter identity exhausted")?;
        Ok(self.next_key)
    }

    fn rule_count(&self) -> usize {
        self.groups.iter().map(|group| group.rules.len()).sum()
    }

    pub(crate) fn add_group(&mut self, kind: FilterKind) -> Result<u64, &'static str> {
        if self.groups.len() >= MAX_GROUPS {
            return Err("Filter group limit reached");
        }
        let key = self.key()?;
        self.groups.push(Group {
            key,
            name: format!("{} filter {key}", kind.label()),
            kind,
            enabled: true,
            rules: Vec::new(),
        });
        Ok(key)
    }

    pub(crate) fn remove_group(&mut self, key: u64) {
        self.groups.retain(|group| group.key != key);
    }

    pub(crate) fn duplicate_group(&mut self, key: u64) -> Result<(), &'static str> {
        let mut copy = self
            .groups
            .iter()
            .find(|group| group.key == key)
            .cloned()
            .ok_or("Filter group no longer exists")?;
        if self.groups.len() >= MAX_GROUPS || self.rule_count() + copy.rules.len() > MAX_RULES {
            return Err("Filter limit reached");
        }
        let mut next = self.clone();
        copy.key = next.key()?;
        let suffix = format!(" (copy {})", copy.key);
        copy.name = format!(
            "{}{suffix}",
            copy.name
                .chars()
                .take(MAX_NAME - suffix.len())
                .collect::<String>()
        );
        copy.enabled = false;
        for rule in &mut copy.rules {
            rule.key = next.key()?;
        }
        next.groups.push(copy);
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Add a batch without partially applying an invalid or oversized drop.
    pub(crate) fn add_targets(
        &mut self,
        destination: u64,
        targets: &[Target],
    ) -> Result<(), &'static str> {
        if targets.len() > MAX_RULES {
            return Err("Filter rule limit reached");
        }
        let mut next = self.clone();
        let index = next
            .groups
            .iter()
            .position(|group| group.key == destination)
            .ok_or("Filter group no longer exists")?;
        for target in targets {
            if !target.valid() {
                return Err("Incompatible filter target");
            }
            if next.groups[index]
                .rules
                .iter()
                .any(|rule| rule.target == *target && rule.condition.is_empty())
            {
                continue;
            }
            if next.rule_count() >= MAX_RULES {
                return Err("Filter rule limit reached");
            }
            let key = next.key()?;
            next.groups[index].rules.push(Rule {
                key,
                target: target.clone(),
                condition: String::new(),
            });
        }
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Move the entire batch by stable rule identity. Exact duplicate predicates
    /// coalesce; different conditions on the same target remain distinct.
    pub(crate) fn move_rules(
        &mut self,
        destination: u64,
        keys: &[u64],
    ) -> Result<(), &'static str> {
        if keys.len() > MAX_RULES {
            return Err("Filter rule limit reached");
        }
        let wanted: HashSet<_> = keys.iter().copied().collect();
        let mut next = self.clone();
        let index = next
            .groups
            .iter()
            .position(|group| group.key == destination)
            .ok_or("Filter group no longer exists")?;
        if next
            .groups
            .iter()
            .flat_map(|group| &group.rules)
            .filter(|rule| wanted.contains(&rule.key))
            .count()
            != wanted.len()
        {
            return Err("Selected filter rules changed; repeat the drag");
        }
        let mut moved = Vec::new();
        for group in &mut next.groups {
            if group.key != destination {
                group.rules.retain(|rule| {
                    if wanted.contains(&rule.key) {
                        moved.push(rule.clone());
                        false
                    } else {
                        true
                    }
                });
            }
        }
        for rule in moved {
            if !next.groups[index].rules.iter().any(|existing| {
                existing.target == rule.target && existing.condition == rule.condition
            }) {
                next.groups[index].rules.push(rule);
            }
        }
        next.validate()?;
        *self = next;
        Ok(())
    }

    pub(crate) fn remove_rules(&mut self, keys: &[u64]) {
        for group in &mut self.groups {
            group.rules.retain(|rule| !keys.contains(&rule.key));
        }
    }

    /// Only predicate-affecting state participates in query generations.
    pub(crate) fn query_key(&self) -> QueryKey {
        if self.bypass {
            return Vec::new();
        }
        self.groups
            .iter()
            .filter(|group| group.enabled)
            .flat_map(|group| {
                group
                    .rules
                    .iter()
                    .map(move |rule| (group.kind, rule.target.clone(), rule.condition.clone()))
            })
            .collect()
    }

    pub(crate) fn group_error(group: &Group, slots: &[DbcSlot]) -> Option<String> {
        group
            .rules
            .iter()
            .find_map(|rule| CompiledRule::new(rule, slots).err())
    }

    pub(crate) fn compile(&self, slots: &[DbcSlot]) -> Result<Compiled, String> {
        self.validate().map_err(str::to_owned)?;
        let mut compiled = Compiled::default();
        if self.bypass {
            return Ok(compiled);
        }
        for group in self.groups.iter().filter(|group| group.enabled) {
            for rule in &group.rules {
                let resolved = CompiledRule::new(rule, slots)
                    .map_err(|error| format!("{}: {error}", group.name))?;
                match group.kind {
                    FilterKind::Pass => {
                        compiled.pass.entry(resolved.id).or_default().push(resolved)
                    }
                    FilterKind::Stop => {
                        compiled.stop.entry(resolved.id).or_default().push(resolved)
                    }
                }
            }
        }
        Ok(compiled)
    }
}

struct CompiledRule {
    id: CanId,
    channel: Option<u32>,
    signal: Option<SignalFilter>,
}

impl CompiledRule {
    fn new(rule: &Rule, slots: &[DbcSlot]) -> Result<Self, String> {
        let id = rule.target.can_id().ok_or("Invalid CAN identifier")?;
        let mut signal_filter = None;
        if let Some(binding) = &rule.target.dbc {
            let mut matching = slots.iter().filter(|slot| {
                scope(slot) == binding.scope && path(slot).ok().as_ref() == Some(&binding.path)
            });
            let slot = matching
                .next()
                .ok_or_else(|| format!("Missing DBC for {}", rule.target.label()))?;
            if matching.next().is_some() || !slot.enabled {
                return Err(format!(
                    "Ambiguous or disabled DBC for {}",
                    rule.target.label()
                ));
            }
            let message = slot
                .entry
                .message(id)
                .ok_or("DBC message no longer exists")?;
            if message.message.name != binding.message {
                return Err("DBC message identity changed".to_owned());
            }
            if let Some(signal) = &binding.signal {
                signal_filter = Some(SignalFilter::exact(slot, id, signal, &rule.condition)?);
            }
        }
        Ok(Self {
            id,
            channel: rule.target.channel,
            signal: signal_filter,
        })
    }

    fn matches(&self, slots: &[DbcSlot], event: &Observed<CanFrame>) -> bool {
        self.id == event.value.id()
            && self
                .channel
                .is_none_or(|channel| channel == event.channel.get())
            && self
                .signal
                .as_ref()
                .is_none_or(|signal| signal.matches(slots, event))
    }

    fn undecodable(&self) -> u64 {
        self.signal.as_ref().map_or(0, SignalFilter::undecodable)
    }
}

#[derive(Default)]
pub(crate) struct Compiled {
    pass: HashMap<CanId, Vec<CompiledRule>>,
    stop: HashMap<CanId, Vec<CompiledRule>>,
}

impl Compiled {
    pub(crate) fn matches(&self, slots: &[DbcSlot], event: &Observed<CanFrame>) -> bool {
        let id = event.value.id();
        let any = |rules: &HashMap<CanId, Vec<CompiledRule>>| {
            rules
                .get(&id)
                .is_some_and(|rules| rules.iter().any(|rule| rule.matches(slots, event)))
        };
        !any(&self.stop) && (self.pass.is_empty() || any(&self.pass))
    }

    pub(crate) fn undecodable(&self) -> u64 {
        self.pass
            .values()
            .chain(self.stop.values())
            .flatten()
            .map(CompiledRule::undecodable)
            .fold(0, u64::saturating_add)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_projection::test_event;
    use canexus_core::event::ChannelId;

    #[test]
    fn starter_pass_filter_does_not_filter_until_enabled() {
        let mut groups = FilterGroups::starter();
        let first = test_event(1);
        let mut second = first;
        second.channel = ChannelId::new(1);
        assert!(groups.validate().is_ok());
        assert_eq!(groups.active_count(), 0);
        groups.add_targets(1, &[Target::frame(&first)]).unwrap();
        assert!(!groups.active());
        assert!(groups.compile(&[]).unwrap().matches(&[], &second));
        groups.groups[0].enabled = true;
        assert!(groups.active());
        let compiled = groups.compile(&[]).unwrap();
        assert!(compiled.matches(&[], &first));
        assert!(!compiled.matches(&[], &second));
    }

    #[test]
    fn enabled_groups_union_and_stop_precedence() {
        let mut groups = FilterGroups::default();
        let pass = groups.add_group(FilterKind::Pass).unwrap();
        let other = groups.add_group(FilterKind::Pass).unwrap();
        let stop = groups.add_group(FilterKind::Stop).unwrap();
        let first = test_event(1);
        let mut second = first;
        second.channel = ChannelId::new(1);
        groups.add_targets(pass, &[Target::frame(&first)]).unwrap();
        groups
            .add_targets(other, &[Target::frame(&second)])
            .unwrap();
        groups.add_targets(stop, &[Target::frame(&first)]).unwrap();
        let compiled = groups.compile(&[]).unwrap();
        assert!(!compiled.matches(&[], &first));
        assert!(compiled.matches(&[], &second));
        groups.groups[2].enabled = false;
        assert!(groups.compile(&[]).unwrap().matches(&[], &first));
        groups.groups[0].enabled = false;
        assert!(!groups.compile(&[]).unwrap().matches(&[], &first));
        groups.bypass = true;
        assert!(groups.compile(&[]).unwrap().matches(&[], &first));
        assert!(!groups.groups[0].enabled);
    }

    #[test]
    fn batch_moves_are_atomic_and_preserve_distinct_rules() {
        let mut groups = FilterGroups::default();
        let pass = groups.add_group(FilterKind::Pass).unwrap();
        let stop = groups.add_group(FilterKind::Stop).unwrap();
        let first = test_event(1);
        let mut second = first;
        second.channel = ChannelId::new(1);
        groups
            .add_targets(pass, &[Target::frame(&first), Target::frame(&second)])
            .unwrap();
        let keys: Vec<_> = groups.groups[0].rules.iter().map(|rule| rule.key).collect();
        let before = groups.clone();
        assert!(groups.move_rules(stop, &[keys[0], u64::MAX]).is_err());
        assert_eq!(groups, before);
        groups.move_rules(stop, &keys).unwrap();
        assert!(groups.groups[0].rules.is_empty());
        assert_eq!(groups.groups[1].rules, before.groups[0].rules);
        assert!(!groups.compile(&[]).unwrap().matches(&[], &first));
        groups.duplicate_group(stop).unwrap();
        assert!(!groups.groups[2].enabled);
        assert_ne!(groups.groups[2].rules[0].key, keys[0]);
        let encoded = serde_json::to_string(&groups).unwrap();
        assert_eq!(
            serde_json::from_str::<FilterGroups>(&encoded).unwrap(),
            groups
        );
    }

    #[test]
    fn exact_dbc_signal_presence_respects_mux_and_missing_resource() {
        use crate::dbc_library::import_text;
        use canexus_core::{can::CanFrameFlags, dbc::DbcSourceId};
        use std::sync::Arc;

        let fixture = "VERSION \"t\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\n\
BO_ 291 Muxed: 2 ECU\n \
SG_ Sel M : 0|8@1+ (1,0) [0|255] \"\" ECU\n \
SG_ A m0 : 8|8@1+ (1,0) [0|255] \"\" ECU\n \
SG_ B m1 : 8|8@1+ (1,0) [0|255] \"\" ECU\n";
        let slot = DbcSlot {
            entry: Arc::new(
                import_text(
                    DbcSourceId::new(1),
                    "fixture.dbc".into(),
                    None,
                    fixture,
                    false,
                )
                .unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        };
        let slots = [slot];
        let id = CanId::standard(0x123).unwrap();
        let mut groups = FilterGroups::default();
        let pass = groups.add_group(FilterKind::Pass).unwrap();
        let a = Target::from_dbc(&slots[0], id, Some("A"), Some(0)).unwrap();
        groups.add_targets(pass, &[a]).unwrap();

        let mut event = test_event(1);
        event.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[0, 42]).unwrap();
        assert!(groups.compile(&slots).unwrap().matches(&slots, &event));
        event.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[1, 42]).unwrap();
        assert!(!groups.compile(&slots).unwrap().matches(&slots, &event));
        groups.groups[0].rules[0].condition = "> 50".into();
        event.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[0, 42]).unwrap();
        assert!(!groups.compile(&slots).unwrap().matches(&slots, &event));
        groups.groups[0].rules[0].condition = "> 40".into();
        assert!(groups.compile(&slots).unwrap().matches(&slots, &event));
        assert!(groups.compile(&[]).is_err());
        groups.groups[0].enabled = false;
        assert!(groups.compile(&[]).unwrap().matches(&[], &event));
    }

    #[test]
    fn empty_groups_are_neutral_and_extended_ids_remain_distinct() {
        let mut groups = FilterGroups::default();
        let pass = groups.add_group(FilterKind::Pass).unwrap();
        let event = test_event(1);
        assert!(groups.compile(&[]).unwrap().matches(&[], &event));
        let mut target = Target::frame(&event);
        target.extended = true;
        groups.add_targets(pass, &[target]).unwrap();
        assert!(!groups.compile(&[]).unwrap().matches(&[], &event));
    }
}
