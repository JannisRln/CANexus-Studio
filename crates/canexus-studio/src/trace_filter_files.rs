//! Files of Trace filter groups (ADR-015 stage 5): one file for each group of
//! a Trace, with one line for each rule. A file has no ID and does not name
//! its Trace, so that a copy in the folder of another Trace works there.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use canexus_project::channel_ref::{ChannelName, ChannelRef};

use crate::channel_names;
use crate::trace_filter_groups::{
    parse_id, DbcBinding, FilterGroups, FilterKind, Group, Rule, Target, MAX_NAME,
};

/// Contents of group files by their name without extension.
pub(crate) type Files = BTreeMap<String, Value>;

/// Rule that applies to all channels in a group for one channel, and a
/// database that is assigned to all channels in a rule for one channel.
const ALL: &str = "all";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct GroupFile {
    name: String,
    /// Channel of the rules that do not name one; absent for all channels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<ChannelRef>,
    // An empty list is written, so that the first rules of two people do not
    // meet at the same place.
    #[serde(default)]
    pass: Vec<RuleFile>,
    #[serde(default)]
    stop: Vec<RuleFile>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RuleFile {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel: Option<ChannelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dbc: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dbc_channel: Option<ChannelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    signal: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    condition: String,
}

fn is_all(channel: &ChannelRef) -> bool {
    matches!(channel, ChannelRef::Name(name) if name.as_str() == ALL)
}

fn stored_channel(channel: Option<u32>) -> Option<ChannelRef> {
    let Some(channel) = channel else {
        return ChannelName::try_from(ALL.to_owned())
            .ok()
            .map(ChannelRef::Name);
    };
    let stored = channel_names::reference(channel);
    // Here the name of such a channel would mean all of them.
    let ambiguous = is_all(&stored);
    Some(if ambiguous {
        ChannelRef::Number(channel)
    } else {
        stored
    })
}

fn read_channel(channel: &ChannelRef) -> Option<u32> {
    (!is_all(channel)).then(|| channel_names::number(channel))
}

impl RuleFile {
    fn new(
        rule: &Rule,
        group: Option<u32>,
        stored: &dyn Fn(&Path) -> Result<PathBuf, String>,
    ) -> Result<Self, String> {
        let target = &rule.target;
        let binding = target.dbc.as_ref();
        let path = binding.and_then(|binding| binding.path.as_deref());
        Ok(Self {
            id: format!("0x{}", target.id_text()),
            channel: (target.channel != group)
                .then(|| stored_channel(target.channel))
                .flatten(),
            dbc: path.map(stored).transpose()?,
            dbc_channel: binding
                .filter(|binding| binding.scope != target.channel)
                .and_then(|binding| stored_channel(binding.scope)),
            message: binding.map(|binding| binding.message.clone()),
            signal: binding.and_then(|binding| binding.signal.clone()),
            condition: rule.condition.clone(),
        })
    }

    fn rule(
        self,
        group: Option<u32>,
        opened: &dyn Fn(&Path) -> Result<PathBuf, String>,
    ) -> Result<Rule, String> {
        let id = parse_id(&self.id).ok_or_else(|| format!("\"{}\" is no CAN ID", self.id))?;
        let channel = self.channel.as_ref().map_or(group, read_channel);
        let scope = self.dbc_channel.as_ref().map_or(channel, read_channel);
        let dbc = match self.message {
            Some(message) => Some(DbcBinding {
                path: self.dbc.as_deref().map(opened).transpose()?,
                scope,
                message,
                signal: self.signal,
            }),
            None if self.dbc.is_some() || self.signal.is_some() || self.dbc_channel.is_some() => {
                return Err(format!("{}: the message is missing", self.id));
            }
            None => None,
        };
        let rule = Rule {
            key: 0,
            target: Target {
                id: id.raw(),
                extended: id.is_extended(),
                channel,
                dbc,
            },
            condition: self.condition,
        };
        rule.check()
            .map_err(|error| format!("{}: {error}", self.id))?;
        Ok(rule)
    }
}

/// Content of the file of a group. `stored` gives the path of a database.
pub(crate) fn write(
    group: &Group,
    stored: &dyn Fn(&Path) -> Result<PathBuf, String>,
) -> Result<Value, String> {
    let rules = |kind| {
        group
            .rules(kind)
            .iter()
            .map(|rule| RuleFile::new(rule, group.channel, stored))
            .collect::<Result<_, _>>()
    };
    let file = GroupFile {
        name: group.name.clone(),
        channel: group
            .channel
            .and_then(|channel| stored_channel(Some(channel))),
        pass: rules(FilterKind::Pass)?,
        stop: rules(FilterKind::Stop)?,
    };
    serde_json::to_value(file).map_err(|error| error.to_string())
}

/// Reads a group; its keys are set by the caller. `opened` gives the absolute
/// path of a database.
pub(crate) fn read(
    file: &str,
    content: &Value,
    opened: &dyn Fn(&Path) -> Result<PathBuf, String>,
) -> Result<Group, String> {
    let content = GroupFile::deserialize(content).map_err(|error| error.to_string())?;
    if content.name.trim().is_empty() || content.name.chars().count() > MAX_NAME {
        return Err(format!("the name must have 1 to {MAX_NAME} characters"));
    }
    let channel = content.channel.as_ref().and_then(read_channel);
    let rules = |rules: Vec<RuleFile>| {
        rules
            .into_iter()
            .map(|rule| rule.rule(channel, opened))
            .collect::<Result<_, _>>()
    };
    Ok(Group {
        key: 0,
        file: file.to_owned(),
        name: content.name,
        enabled: false,
        channel,
        pass: rules(content.pass)?,
        stop: rules(content.stop)?,
    })
}

/// A new file name: readable, and different from that of another person who
/// uses the same name.
pub(crate) fn new_name(group: &str, taken: &BTreeSet<String>) -> String {
    let mut words = String::new();
    for c in group.chars().flat_map(char::to_lowercase) {
        match c {
            'a'..='z' | '0'..='9' => words.push(c),
            'ä' => words.push_str("ae"),
            'ö' => words.push_str("oe"),
            'ü' => words.push_str("ue"),
            'ß' => words.push_str("ss"),
            _ if !words.is_empty() && !words.ends_with('-') => words.push('-'),
            _ => {}
        }
        if words.len() >= 40 {
            break;
        }
    }
    let words = words.trim_end_matches('-');
    let words = if words.is_empty() { "filter" } else { words };
    let random = canexus_project::new_workspace_id().unwrap_or_default();
    let random = random.split('-').next().unwrap_or_default();
    (1..)
        .map(|count| match (random, count) {
            ("", count) => format!("{words}-{count}"),
            (random, 1) => format!("{words}-{random}"),
            (random, count) => format!("{words}-{random}-{count}"),
        })
        .find(|name| !taken.contains(name))
        .unwrap_or_default()
}

/// Whether a file still has the name of a group that nobody has named.
pub(crate) fn automatic_name(file: &str) -> bool {
    let mut parts = file.split('-');
    parts.next() == Some("filter")
        && parts
            .next()
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        && parts.next().is_some_and(|random| random.len() == 8)
        && parts.next().is_none()
}

/// Settings of the groups beside their files.
#[derive(Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Saved {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    bypass: bool,
    /// Files of the groups that are switched on.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    on: BTreeMap<String, bool>,
    /// The groups themselves, unless the project has files for them.
    #[serde(skip_serializing_if = "Files::is_empty")]
    files: Files,
}

impl From<&FilterGroups> for Saved {
    fn from(groups: &FilterGroups) -> Self {
        let mut rest = groups.clone();
        let same = |path: &Path| Ok(path.to_owned());
        let files = rest.take_files(&same).unwrap_or_default();
        Self {
            bypass: rest.bypass,
            on: rest.missing.into_iter().map(|file| (file, true)).collect(),
            files,
        }
    }
}

impl From<Saved> for FilterGroups {
    fn from(saved: Saved) -> Self {
        let on = saved.on.into_iter().filter(|(_, on)| *on);
        let mut groups = Self::chosen(saved.bypass, on.map(|(file, _)| file).collect());
        groups.put_files(saved.files, &|path| Ok(path.to_owned()));
        groups
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn same(path: &Path) -> Result<PathBuf, String> {
        Ok(path.to_owned())
    }

    fn opened(path: &Path) -> Result<PathBuf, String> {
        Ok(std::env::temp_dir().join(path))
    }

    fn stored(path: &Path) -> Result<PathBuf, String> {
        path.strip_prefix(std::env::temp_dir())
            .map(Path::to_owned)
            .map_err(|error| error.to_string())
    }

    #[test]
    fn a_file_names_the_channel_once_and_comes_back_unchanged() {
        let names = channel_names::ChannelNames::new(["aux", "body"].map(str::to_owned));
        names.scope(|| {
        let content = json!({
            "name": "Engine", "channel": "body",
            "pass": [
                {"id": "0x100"},
                {"id": "0x200", "channel": "all"},
                {"id": "0x18FEF100x", "channel": "aux"},
                {"id": "0x300", "dbc": "db/a.dbc", "message": "M", "signal": "S", "condition": "> 3"}
            ],
            "stop": [{"id": "0x400", "dbc": "db/a.dbc", "dbc_channel": "all", "message": "N"}]
        });
        let group = read("engine-1", &content, &opened).unwrap();
        let channels: Vec<_> = group.pass.iter().map(|rule| rule.target.channel).collect();
        assert_eq!(channels, [Some(1), None, Some(0), Some(1)]);
        assert!(group.pass[2].target.extended);
        assert_eq!(group.pass[3].target.dbc.as_ref().unwrap().scope, Some(1));
        assert_eq!(group.stop[0].target.dbc.as_ref().unwrap().scope, None);
        assert_eq!(write(&group, &stored), Ok(content));
        // Small files written by hand are enough.
        let group = read("x", &json!({"name": "X", "stop": [{"id": "7DF"}]}), &same).unwrap();
        assert_eq!((group.channel, group.pass.len()), (None, 0));
        assert_eq!(group.stop[0].target.id, 0x7DF);
        });
    }

    /// "all" is every channel, also in a project with a channel of this name.
    #[test]
    fn a_channel_named_all_is_not_every_channel() {
        let names = channel_names::ChannelNames::new(["aux", "all"].map(str::to_owned));
        names.scope(|| {
            for group in [None, Some(1)] {
                for channel in [None, Some(0), Some(1)] {
                    assert_eq!(
                        stored_channel(channel).as_ref().and_then(read_channel),
                        channel
                    );
                    let mut content = json!({"name": "A", "pass": [{"id": "0x1"}]});
                    if let Some(group) = group {
                        content["channel"] = json!(group);
                    }
                    let mut group = read("a", &content, &same).unwrap();
                    group.pass[0].target.channel = channel;
                    let again = read("a", &write(&group, &same).unwrap(), &same).unwrap();
                    assert_eq!(again.pass[0].target.channel, channel);
                    assert_eq!(again.channel, group.channel);
                }
            }
        });
    }

    #[test]
    fn a_wrong_file_says_what_is_wrong() {
        for (content, reason) in [
            (json!({}), "name"),
            (json!({"name": " "}), "name"),
            (
                json!({"name": "A", "channel": "CAN 0"}),
                "name of a channel",
            ),
            (json!({"name": "A", "colour": 1}), "colour"),
            (json!({"name": "A", "pass": [{"id": "0xZZ"}]}), "no CAN ID"),
            (
                json!({"name": "A", "pass": [{"id": "0x1", "signal": "S"}]}),
                "message is missing",
            ),
            (
                json!({"name": "A", "pass": [{"id": "0x1", "condition": "> 1"}]}),
                "0x1",
            ),
        ] {
            let error = read("a", &content, &opened).unwrap_err();
            assert!(error.contains(reason), "{content}: {error}");
        }
    }

    #[test]
    fn file_names_are_readable_and_unique() {
        let first = new_name("Motor Öl / 2", &BTreeSet::new());
        assert!(first.starts_with("motor-oel-2-"), "{first}");
        let second = new_name("Motor Öl / 2", &BTreeSet::from([first.clone()]));
        assert_ne!(first, second);
        assert!(new_name("日本", &BTreeSet::new()).starts_with("filter-"));
        assert!(new_name(&"x".repeat(64), &BTreeSet::new()).len() < 60);
        assert!(automatic_name(&new_name("Filter 12", &BTreeSet::new())));
        for name in [&first, "filter-3", "filter-oil-12345678", "engine-5c1e0b7a"] {
            assert!(!automatic_name(name), "{name}");
        }
    }
}
