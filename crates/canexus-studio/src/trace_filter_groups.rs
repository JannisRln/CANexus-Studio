//! Named, independent Trace view filters and transactional rule moves.
//! No capture, recording, or transport configuration is modified here.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
};

use canexus_core::{
    can::{CanFrame, CanId},
    event::Observed,
    protocol_plugin::j1939::{Header, Pgn},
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

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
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

    pub(crate) const ALL: [Self; 2] = [Self::Pass, Self::Stop];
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

    /// Identifier as written in the Trace ID column; `x` marks a 29-bit ID.
    pub(crate) fn id_text(&self) -> String {
        format!("{:X}{}", self.id, if self.extended { "x" } else { "" })
    }

    /// `Message` or `Signal (Message)` of a database-bound rule: the name that
    /// tells rules apart comes first and survives truncation.
    pub(crate) fn object_name(&self) -> Option<String> {
        let binding = self.dbc.as_ref()?;
        Some(match &binding.signal {
            Some(signal) => format!("{signal} ({})", binding.message),
            None => binding.message.clone(),
        })
    }

    /// Current DBC name of a plain ID rule, for display only: the first
    /// enabled database that applies to the rule's channel.
    pub(crate) fn known_name<'a>(&self, slots: &'a [DbcSlot]) -> Option<&'a str> {
        let id = self.can_id()?;
        slots
            .iter()
            .filter(|slot| slot.enabled)
            .filter(|slot| match (scope(slot), self.channel) {
                (Some(scope), Some(channel)) => scope == channel,
                _ => true,
            })
            .find_map(|slot| slot.entry.match_frame(id))
            .map(|message| message.message.name.as_str())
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

/// Parses a hexadecimal identifier: `123`, `0x123`, or `18FEF100x` for an
/// extended one. Values above 11 bits are always extended.
fn parse_id(text: &str) -> Option<CanId> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    let (digits, extended) = match digits.strip_suffix(['x', 'X']) {
        Some(digits) => (digits, true),
        None => (digits, false),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let raw = u32::from_str_radix(digits, 16).ok()?;
    match u16::try_from(raw) {
        Ok(raw) if raw <= 0x7FF && !extended => CanId::standard(raw),
        _ => CanId::extended(raw),
    }
}

/// Resolves a comma-separated list typed into a filter group. Each entry is a
/// message or `Message.Signal` name of an enabled DBC, or a hexadecimal ID that
/// applies to all channels. Names win over IDs; `0x` always selects an ID.
/// Nothing is returned unless every entry resolves.
pub(crate) fn resolve_text(text: &str, slots: &[DbcSlot]) -> Result<Vec<Target>, String> {
    let mut targets = Vec::new();
    for entry in text.split(',').map(str::trim).filter(|e| !e.is_empty()) {
        let before = targets.len();
        for slot in slots.iter().filter(|slot| slot.enabled) {
            for message in slot.entry.messages.iter() {
                let name = message.message.name.as_str();
                if name.eq_ignore_ascii_case(entry) {
                    targets.push(Target::from_dbc(slot, message.can_id, None, None)?);
                    continue;
                }
                // Names are ASCII identifiers; `get` keeps other input safe.
                let Some(signal) = entry
                    .get(..name.len())
                    .filter(|head| head.eq_ignore_ascii_case(name))
                    .and_then(|_| entry[name.len()..].strip_prefix('.'))
                else {
                    continue;
                };
                for candidate in &message.message.signals {
                    if candidate.name.eq_ignore_ascii_case(signal) {
                        targets.push(Target::from_dbc(
                            slot,
                            message.can_id,
                            Some(&candidate.name),
                            None,
                        )?);
                    }
                }
            }
        }
        if targets.len() == before {
            let id = parse_id(entry)
                .ok_or_else(|| format!("\"{entry}\" is no hex ID, message or Message.Signal"))?;
            targets.push(Target {
                id: id.raw(),
                extended: id.is_extended(),
                channel: None,
                dbc: None,
            });
        }
        if targets.len() > MAX_RULES {
            return Err("Filter rule limit reached".to_owned());
        }
    }
    Ok(targets)
}

/// Up to `limit` database names containing the last typed entry. Signals are
/// offered once the entry contains a dot, so messages stay easy to find.
pub(crate) fn suggest(text: &str, slots: &[DbcSlot], limit: usize) -> Vec<String> {
    let entry = text.rsplit(',').next().unwrap_or_default().trim();
    if entry.is_empty() {
        return Vec::new();
    }
    let needle = entry.to_ascii_lowercase();
    let mut names = Vec::new();
    for message in slots
        .iter()
        .filter(|slot| slot.enabled)
        .flat_map(|slot| slot.entry.messages.iter())
    {
        let name = &message.message.name;
        if let Some((head, tail)) = needle.split_once('.') {
            if name.eq_ignore_ascii_case(head) {
                names.extend(
                    message
                        .message
                        .signals
                        .iter()
                        .filter(|signal| signal.name.to_ascii_lowercase().contains(tail))
                        .map(|signal| format!("{name}.{}", signal.name)),
                );
            }
        } else if name.to_ascii_lowercase().contains(&needle) {
            names.push(name.clone());
        }
    }
    names.sort_unstable();
    names.dedup();
    names.retain(|name| !name.eq_ignore_ascii_case(entry));
    names.truncate(limit);
    names
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rule {
    pub(crate) key: u64,
    pub(crate) target: Target,
    /// Empty selects signal presence; otherwise use the existing value grammar.
    pub(crate) condition: String,
}

/// One named unit with its own Pass and Stop list, switched as a whole.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Group {
    pub(crate) key: u64,
    pub(crate) name: String,
    pub(crate) enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pass: Vec<Rule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stop: Vec<Rule>,
}

impl Group {
    fn new(key: u64, enabled: bool) -> Self {
        Self {
            key,
            name: format!("Filter {key}"),
            enabled,
            pass: Vec::new(),
            stop: Vec::new(),
        }
    }

    pub(crate) fn rules(&self, kind: FilterKind) -> &[Rule] {
        match kind {
            FilterKind::Pass => &self.pass,
            FilterKind::Stop => &self.stop,
        }
    }

    pub(crate) fn rules_mut(&mut self, kind: FilterKind) -> &mut Vec<Rule> {
        match kind {
            FilterKind::Pass => &mut self.pass,
            FilterKind::Stop => &mut self.stop,
        }
    }

    /// Pass rules, then Stop rules.
    pub(crate) fn all_rules(&self) -> impl Iterator<Item = &Rule> {
        self.pass.iter().chain(&self.stop)
    }

    pub(crate) fn all_rules_mut(&mut self) -> impl Iterator<Item = &mut Rule> {
        self.pass.iter_mut().chain(&mut self.stop)
    }

    pub(crate) fn len(&self) -> usize {
        self.pass.len() + self.stop.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FilterGroups {
    pub(crate) bypass: bool,
    pub(crate) groups: Vec<Group>,
    next_key: u64,
    /// Saved groups could not be read and were replaced by the starter group.
    #[serde(skip)]
    pub(crate) unreadable: bool,
}

/// Reads saved groups without failing the whole Trace view: groups in another
/// format, such as the former single-type ones, are dropped and reported.
pub(crate) fn deserialize_or_starter<'de, D>(deserializer: D) -> Result<FilterGroups, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Groups(FilterGroups),
        Unreadable(serde::de::IgnoredAny),
    }
    Ok(match Saved::deserialize(deserializer)? {
        Saved::Groups(groups) => groups,
        Saved::Unreadable(_) => FilterGroups {
            unreadable: true,
            ..FilterGroups::starter()
        },
    })
}

impl FilterGroups {
    /// New Trace views start with one editable, disabled group.
    pub(crate) fn starter() -> Self {
        Self {
            groups: vec![Group::new(1, false)],
            next_key: 1,
            ..Self::default()
        }
    }

    pub(crate) fn is_starter(&self) -> bool {
        *self == Self::starter()
    }

    pub(crate) fn active(&self) -> bool {
        !self.bypass
            && self
                .groups
                .iter()
                .any(|group| group.enabled && !group.is_empty())
    }

    pub(crate) fn active_count(&self) -> usize {
        if self.bypass {
            0
        } else {
            self.groups
                .iter()
                .filter(|group| group.enabled && !group.is_empty())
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
            for rule in group.all_rules() {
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
        self.groups.iter().map(Group::len).sum()
    }

    pub(crate) fn add_group(&mut self) -> Result<u64, &'static str> {
        if self.groups.len() >= MAX_GROUPS {
            return Err("Filter group limit reached");
        }
        // Rules share the key counter, so number the names separately.
        let name = (1..)
            .map(|number| format!("Filter {number}"))
            .find(|name| self.groups.iter().all(|group| group.name != *name))
            .ok_or("Filter identity exhausted")?;
        let key = self.key()?;
        self.groups.push(Group {
            name,
            ..Group::new(key, true)
        });
        Ok(key)
    }

    /// Group that receives rules addressed to a list without naming a group:
    /// the first enabled one, else an empty one, else a new one. It is enabled,
    /// because the gesture asks for an immediate effect; a disabled group with
    /// rules is never switched on implicitly.
    fn destination(&mut self) -> Result<u64, &'static str> {
        let found = self
            .groups
            .iter()
            .find(|group| group.enabled)
            .or_else(|| self.groups.iter().find(|group| group.is_empty()))
            .map(|group| group.key);
        let key = match found {
            Some(key) => key,
            None => self.add_group()?,
        };
        for group in &mut self.groups {
            group.enabled |= group.key == key;
        }
        Ok(key)
    }

    /// Adds rules to the `kind` list of [`Self::destination`], or changes nothing.
    pub(crate) fn add_to_kind(
        &mut self,
        kind: FilterKind,
        targets: &[Target],
    ) -> Result<(), &'static str> {
        let mut next = self.clone();
        let key = next.destination()?;
        next.add_targets(key, kind, targets)?;
        *self = next;
        Ok(())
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
        if self.groups.len() >= MAX_GROUPS || self.rule_count() + copy.len() > MAX_RULES {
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
        for rule in copy.all_rules_mut() {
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
        kind: FilterKind,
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
                .rules(kind)
                .iter()
                .any(|rule| rule.target == *target && rule.condition.is_empty())
            {
                continue;
            }
            if next.rule_count() >= MAX_RULES {
                return Err("Filter rule limit reached");
            }
            let key = next.key()?;
            next.groups[index].rules_mut(kind).push(Rule {
                key,
                target: target.clone(),
                condition: String::new(),
            });
        }
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Moves the entire batch by stable rule identity. Without a destination
    /// group every rule stays in its group, without a kind it stays in a list of
    /// its kind. Exact duplicate predicates coalesce; different conditions on
    /// the same target remain distinct.
    pub(crate) fn move_rules(
        &mut self,
        destination: Option<u64>,
        kind: Option<FilterKind>,
        keys: &[u64],
    ) -> Result<(), &'static str> {
        if keys.len() > MAX_RULES {
            return Err("Filter rule limit reached");
        }
        let wanted: HashSet<_> = keys.iter().copied().collect();
        let mut next = self.clone();
        let mut found = 0;
        let mut moved = Vec::new();
        for group in &mut next.groups {
            let group_key = group.key;
            for from in FilterKind::ALL {
                let to = (destination.unwrap_or(group_key), kind.unwrap_or(from));
                group.rules_mut(from).retain(|rule| {
                    if !wanted.contains(&rule.key) {
                        return true;
                    }
                    found += 1;
                    // A rule that is already there keeps its position.
                    if to == (group_key, from) {
                        return true;
                    }
                    moved.push((to, rule.clone()));
                    false
                });
            }
        }
        if found != wanted.len() {
            return Err("Selected filter rules changed; repeat the drag");
        }
        for ((key, kind), rule) in moved {
            let rules = next
                .groups
                .iter_mut()
                .find(|group| group.key == key)
                .ok_or("Filter group no longer exists")?
                .rules_mut(kind);
            if !rules.iter().any(|existing| {
                existing.target == rule.target && existing.condition == rule.condition
            }) {
                rules.push(rule);
            }
        }
        next.validate()?;
        *self = next;
        Ok(())
    }

    pub(crate) fn remove_rules(&mut self, keys: &[u64]) {
        for group in &mut self.groups {
            for kind in FilterKind::ALL {
                group
                    .rules_mut(kind)
                    .retain(|rule| !keys.contains(&rule.key));
            }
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
            .flat_map(|group| FilterKind::ALL.map(|kind| (kind, group.rules(kind))))
            .flat_map(|(kind, rules)| {
                rules
                    .iter()
                    .map(move |rule| (kind, rule.target.clone(), rule.condition.clone()))
            })
            .collect()
    }

    pub(crate) fn group_error(group: &Group, slots: &[DbcSlot]) -> Option<String> {
        group
            .all_rules()
            .find_map(|rule| CompiledRule::new(rule, slots).err())
    }

    pub(crate) fn compile(&self, slots: &[DbcSlot]) -> Result<Compiled, String> {
        self.validate().map_err(str::to_owned)?;
        let mut compiled = Compiled::default();
        if self.bypass {
            return Ok(compiled);
        }
        for group in self.groups.iter().filter(|group| group.enabled) {
            for (list, rules) in [
                (&mut compiled.pass, &group.pass),
                (&mut compiled.stop, &group.stop),
            ] {
                for rule in rules {
                    let resolved = CompiledRule::new(rule, slots)
                        .map_err(|error| format!("{}: {error}", group.name))?;
                    list.push(resolved);
                }
            }
        }
        Ok(compiled)
    }
}

struct CompiledRule {
    id: CanId,
    /// Import generation of the DBC of a rule on a J1939 definition. Such a
    /// rule selects every frame the DBC decodes with that definition.
    group: Option<u64>,
    channel: Option<u32>,
    signal: Option<SignalFilter>,
}

impl CompiledRule {
    fn new(rule: &Rule, slots: &[DbcSlot]) -> Result<Self, String> {
        let id = rule.target.can_id().ok_or("Invalid CAN identifier")?;
        let mut signal_filter = None;
        let mut group = None;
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
            group = message.j1939.then_some(slot.entry.generation);
            if let Some(signal) = &binding.signal {
                signal_filter = Some(SignalFilter::exact(slot, id, signal, &rule.condition)?);
            }
        }
        Ok(Self {
            id,
            group,
            channel: rule.target.channel,
            signal: signal_filter,
        })
    }

    fn matches(&self, slots: &[DbcSlot], event: &Observed<CanFrame>) -> bool {
        let id = event.value.id();
        let selected = match self.group {
            None => self.id == id,
            Some(generation) => slots
                .iter()
                .find(|slot| slot.entry.generation == generation)
                .and_then(|slot| slot.entry.match_frame(id))
                .is_some_and(|found| found.can_id == self.id),
        };
        selected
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

/// Pass and Stop rules of all enabled groups. Stop applies to every group.
#[derive(Default)]
pub(crate) struct Compiled {
    pass: RuleSet,
    stop: RuleSet,
}

/// Rules indexed so that a frame is checked only against possible matches.
#[derive(Default)]
struct RuleSet {
    exact: HashMap<CanId, Vec<CompiledRule>>,
    groups: HashMap<Pgn, Vec<CompiledRule>>,
}

impl RuleSet {
    fn push(&mut self, rule: CompiledRule) {
        match rule.group.and_then(|_| Header::decode(rule.id)) {
            Some(header) => self.groups.entry(header.pgn).or_default().push(rule),
            None => self.exact.entry(rule.id).or_default().push(rule),
        }
    }

    fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.groups.is_empty()
    }

    fn matches(&self, slots: &[DbcSlot], event: &Observed<CanFrame>) -> bool {
        let id = event.value.id();
        let any = |rules: Option<&Vec<CompiledRule>>| {
            rules.is_some_and(|rules| rules.iter().any(|rule| rule.matches(slots, event)))
        };
        any(self.exact.get(&id))
            || (!self.groups.is_empty()
                && any(Header::decode(id).and_then(|header| self.groups.get(&header.pgn))))
    }

    fn undecodable(&self) -> u64 {
        self.exact
            .values()
            .chain(self.groups.values())
            .flatten()
            .map(CompiledRule::undecodable)
            .fold(0, u64::saturating_add)
    }
}

impl Compiled {
    pub(crate) fn matches(&self, slots: &[DbcSlot], event: &Observed<CanFrame>) -> bool {
        !self.stop.matches(slots, event)
            && (self.pass.is_empty() || self.pass.matches(slots, event))
    }

    pub(crate) fn undecodable(&self) -> u64 {
        self.pass
            .undecodable()
            .saturating_add(self.stop.undecodable())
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
        groups
            .add_targets(1, FilterKind::Pass, &[Target::frame(&first)])
            .unwrap();
        assert!(!groups.active());
        assert!(groups.compile(&[]).unwrap().matches(&[], &second));
        groups.groups[0].enabled = true;
        assert!(groups.active());
        let compiled = groups.compile(&[]).unwrap();
        assert!(compiled.matches(&[], &first));
        assert!(!compiled.matches(&[], &second));
    }

    #[test]
    fn typed_entries_resolve_ids_names_and_signals_or_nothing() {
        use crate::dbc_library::{import_text, DEMO_DBC};
        use canexus_core::dbc::DbcSourceId;
        use std::sync::Arc;

        let mut slots = [DbcSlot {
            entry: Arc::new(
                import_text(DbcSourceId::new(1), "demo".into(), None, DEMO_DBC, false).unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        }];
        let one = |text: &str, slots: &[DbcSlot]| {
            let mut targets = resolve_text(text, slots).unwrap();
            assert_eq!(targets.len(), 1, "{text}");
            targets.remove(0)
        };
        for (text, id, extended) in [
            ("123", 0x123, false),
            ("0x7ff", 0x7FF, false),
            ("123x", 0x123, true),
            ("800", 0x800, true),
            ("18FEF100", 0x18FE_F100, true),
        ] {
            let target = one(text, &slots);
            assert_eq!((target.id, target.extended), (id, extended), "{text}");
            assert_eq!((target.channel, target.dbc), (None, None));
        }
        for invalid in [
            "20000000",
            "xyz",
            "0x",
            "x",
            "Nope.Signal",
            "123, nope",
            "ä.b",
        ] {
            assert!(resolve_text(invalid, &slots).is_err(), "{invalid}");
        }
        assert_eq!(resolve_text(" , ", &slots), Ok(Vec::new()));
        assert_eq!(resolve_text("123, 456", &slots).unwrap().len(), 2);

        let message = slots[0].entry.messages[0].message.clone();
        let named = one(&message.name.to_lowercase(), &slots);
        assert_eq!(named.object_name().as_deref(), Some(message.name.as_str()));
        let full = format!("{}.{}", message.name, message.signals[0].name);
        let signal = one(&full, &slots);
        assert!(signal.is_signal());
        assert_eq!(
            signal.object_name(),
            Some(format!("{} ({})", message.signals[0].name, message.name))
        );

        assert!(suggest(&message.name[..2], &slots, 5).contains(&message.name));
        assert!(suggest(&format!("{}.", message.name), &slots, 99).contains(&full));
        assert!(suggest("", &slots, 5).is_empty());
        slots[0].enabled = false;
        assert!(resolve_text(&full, &slots).is_err());
        assert!(suggest(&message.name[..2], &slots, 5).is_empty());
    }

    #[test]
    fn adding_to_a_list_never_enables_existing_rules() {
        let event = test_event(1);
        let target = [Target::frame(&event)];
        let mut groups = FilterGroups::starter();
        // The empty starter group is reused, takes effect and holds both lists.
        groups.add_to_kind(FilterKind::Pass, &target).unwrap();
        assert_eq!((groups.groups.len(), groups.active_count()), (1, 1));
        groups.add_to_kind(FilterKind::Pass, &target).unwrap();
        groups.add_to_kind(FilterKind::Stop, &target).unwrap();
        let first = &groups.groups[0];
        assert_eq!((first.pass.len(), first.stop.len()), (1, 1), "coalesced");
        // A disabled group with rules stays untouched; a new one is created.
        groups.groups[0].enabled = false;
        groups.add_to_kind(FilterKind::Stop, &target).unwrap();
        assert_eq!(groups.groups.len(), 2);
        assert_eq!(groups.groups[1].name, "Filter 2", "rules use no numbers");
        assert!(!groups.groups[0].enabled && groups.groups[1].enabled);
        // A rejected batch changes nothing.
        let before = groups.clone();
        let mut invalid = target[0].clone();
        invalid.id = u32::MAX;
        assert!(groups.add_to_kind(FilterKind::Stop, &[invalid]).is_err());
        assert_eq!(groups, before);
    }

    #[test]
    fn enabled_groups_union_and_stop_applies_across_groups() {
        let mut groups = FilterGroups::default();
        let one = groups.add_group().unwrap();
        let two = groups.add_group().unwrap();
        let first = test_event(1);
        let mut second = first;
        second.channel = ChannelId::new(1);
        let (a, b) = ([Target::frame(&first)], [Target::frame(&second)]);
        groups.add_targets(one, FilterKind::Pass, &a).unwrap();
        groups.add_targets(two, FilterKind::Pass, &b).unwrap();
        // The Stop list of the second group also hides a match of the first.
        groups.add_targets(two, FilterKind::Stop, &a).unwrap();
        let compiled = groups.compile(&[]).unwrap();
        assert!(!compiled.matches(&[], &first));
        assert!(compiled.matches(&[], &second));
        // Disabling a group suspends both of its lists.
        groups.groups[1].enabled = false;
        let compiled = groups.compile(&[]).unwrap();
        assert!(compiled.matches(&[], &first));
        assert!(!compiled.matches(&[], &second));
        groups.groups[0].enabled = false;
        groups.groups[1].enabled = true;
        assert!(!groups.compile(&[]).unwrap().matches(&[], &first));
        groups.bypass = true;
        assert!(groups.compile(&[]).unwrap().matches(&[], &first));
        assert!(!groups.groups[0].enabled);
    }

    #[test]
    fn batch_moves_are_atomic_and_preserve_distinct_rules() {
        let mut groups = FilterGroups::default();
        let one = groups.add_group().unwrap();
        let two = groups.add_group().unwrap();
        let first = test_event(1);
        let mut second = first;
        second.channel = ChannelId::new(1);
        groups
            .add_targets(
                one,
                FilterKind::Pass,
                &[Target::frame(&first), Target::frame(&second)],
            )
            .unwrap();
        let rules = groups.groups[0].pass.clone();
        let keys: Vec<_> = rules.iter().map(|rule| rule.key).collect();
        let before = groups.clone();
        for (destination, keys) in [
            (Some(two), vec![keys[0], u64::MAX]),
            (Some(99), keys.clone()),
        ] {
            assert!(groups
                .move_rules(destination, Some(FilterKind::Stop), &keys)
                .is_err());
            assert_eq!(groups, before);
        }
        // Within the group, to the other list.
        groups
            .move_rules(None, Some(FilterKind::Stop), &keys)
            .unwrap();
        assert!(groups.groups[0].pass.is_empty());
        assert_eq!(groups.groups[0].stop, rules);
        assert!(!groups.compile(&[]).unwrap().matches(&[], &first));
        // To another group: each rule keeps its list.
        groups
            .move_rules(None, Some(FilterKind::Pass), &keys[..1])
            .unwrap();
        groups.move_rules(Some(two), None, &keys).unwrap();
        assert!(groups.groups[0].is_empty());
        assert_eq!(groups.groups[1].pass, rules[..1]);
        assert_eq!(groups.groups[1].stop, rules[1..]);
        // A move onto itself changes nothing.
        let settled = groups.clone();
        groups.move_rules(Some(two), None, &keys).unwrap();
        assert_eq!(groups, settled);
        // Equal predicates coalesce.
        groups
            .add_targets(one, FilterKind::Pass, &[Target::frame(&first)])
            .unwrap();
        let copy = groups.groups[0].pass[0].key;
        groups.move_rules(Some(two), None, &[copy]).unwrap();
        assert_eq!(groups.groups[1].pass, rules[..1]);

        groups.duplicate_group(two).unwrap();
        assert!(!groups.groups[2].enabled);
        assert_ne!(groups.groups[2].pass[0].key, keys[0]);
        assert_ne!(groups.groups[2].stop[0].key, keys[1]);
        let encoded = serde_json::to_string(&groups).unwrap();
        assert_eq!(
            serde_json::from_str::<FilterGroups>(&encoded).unwrap(),
            groups
        );
    }

    #[test]
    fn unreadable_saved_groups_are_dropped_and_reported() {
        let read = |text: &str| {
            deserialize_or_starter(&mut serde_json::Deserializer::from_str(text)).unwrap()
        };
        let old = read(
            r#"{"bypass":false,"groups":[{"key":1,"name":"Pass filter 1","kind":"pass","enabled":true,"rules":[]}],"next_key":1}"#,
        );
        assert!(old.unreadable && !old.active());
        assert!(!old.is_starter(), "the view must report the loss");
        assert_eq!(old.groups, FilterGroups::starter().groups);
        let mut current = FilterGroups::starter();
        current
            .add_to_kind(FilterKind::Stop, &[Target::frame(&test_event(1))])
            .unwrap();
        assert_eq!(read(&serde_json::to_string(&current).unwrap()), current);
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
        let pass = groups.add_group().unwrap();
        let a = Target::from_dbc(&slots[0], id, Some("A"), Some(0)).unwrap();
        groups.add_targets(pass, FilterKind::Pass, &[a]).unwrap();

        let mut event = test_event(1);
        event.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[0, 42]).unwrap();
        assert!(groups.compile(&slots).unwrap().matches(&slots, &event));
        event.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[1, 42]).unwrap();
        assert!(!groups.compile(&slots).unwrap().matches(&slots, &event));
        groups.groups[0].pass[0].condition = "> 50".into();
        event.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[0, 42]).unwrap();
        assert!(!groups.compile(&slots).unwrap().matches(&slots, &event));
        groups.groups[0].pass[0].condition = "> 40".into();
        assert!(groups.compile(&slots).unwrap().matches(&slots, &event));
        assert!(groups.compile(&[]).is_err());
        groups.groups[0].enabled = false;
        assert!(groups.compile(&[]).unwrap().matches(&[], &event));
    }

    #[test]
    fn empty_groups_are_neutral_and_extended_ids_remain_distinct() {
        let mut groups = FilterGroups::default();
        let pass = groups.add_group().unwrap();
        let event = test_event(1);
        assert!(groups.compile(&[]).unwrap().matches(&[], &event));
        let mut target = Target::frame(&event);
        target.extended = true;
        groups
            .add_targets(pass, FilterKind::Pass, &[target])
            .unwrap();
        assert!(!groups.compile(&[]).unwrap().matches(&[], &event));
    }
}
