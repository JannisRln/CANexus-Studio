//! Names of the channels in project files.
//!
//! The application counts channels, a project names them: a channel added by
//! somebody else must not change which channel a filter or a signal means.
//! The numbers of saved settings are translated where they are read and
//! written, within [`ChannelNames::scope`]. Outside of it they are numbers.

use std::{
    cell::RefCell,
    sync::{Arc, Mutex, PoisonError},
};

use canexus_core::measurement::frame_source::CanopenSignal;
use canexus_project::{
    channel_ref::{CanopenReference, ChannelRef},
    LoadedProject,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Numbers from here on stand for channels a setting names and the project
/// does not have. No frame has such a number.
const MISSING: u32 = 0xFFFF_0000;
/// Names of the missing channels, for as long as the application runs.
static MISSING_NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
const MAX_MISSING: usize = 0xFFF0;

thread_local! {
    static CURRENT: RefCell<ChannelNames> = const { RefCell::new(ChannelNames(None)) };
}

/// Channels of a project in the order in which the application counts them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ChannelNames(Option<Arc<[String]>>);

impl ChannelNames {
    pub(crate) fn of(project: &LoadedProject) -> Self {
        Self::new(project.definition.channels.keys().cloned())
    }

    /// Whether the project still has these channels.
    pub(crate) fn are_of(&self, project: &LoadedProject) -> bool {
        self.0.is_some() && project.definition.channels.keys().eq(self.names())
    }

    pub(crate) fn new(names: impl IntoIterator<Item = String>) -> Self {
        Self(Some(names.into_iter().collect()))
    }

    fn names(&self) -> &[String] {
        self.0.as_deref().unwrap_or_default()
    }

    /// The channel as a project file names it.
    pub(crate) fn reference(&self, channel: u32) -> ChannelRef {
        let known = usize::try_from(channel).ok();
        let known = known.and_then(|index| self.names().get(index).cloned());
        known
            .or_else(|| missing_name(channel))
            .and_then(|name| name.try_into().ok())
            .map_or(ChannelRef::Number(channel), ChannelRef::Name)
    }

    /// The number of a channel that a project file names.
    pub(crate) fn number(&self, channel: &ChannelRef) -> u32 {
        match channel {
            ChannelRef::Number(number) => *number,
            ChannelRef::Name(name) => {
                let known = self.names().iter().position(|known| known == name.as_str());
                known
                    .and_then(|index| u32::try_from(index).ok())
                    .unwrap_or_else(|| missing_number(name.as_str()))
            }
        }
    }

    /// Runs `f`, which reads or writes settings of this project.
    pub(crate) fn scope<R>(&self, f: impl FnOnce() -> R) -> R {
        struct Restore(ChannelNames);
        impl Drop for Restore {
            fn drop(&mut self) {
                CURRENT.set(std::mem::take(&mut self.0));
            }
        }
        let _restore = Restore(CURRENT.replace(self.clone()));
        f()
    }
}

fn missing_number(name: &str) -> u32 {
    let mut names = MISSING_NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    let index = names.iter().position(|known| known == name);
    let index = index.or_else(|| {
        let free = names.len() < MAX_MISSING;
        free.then(|| {
            names.push(name.to_owned());
            names.len() - 1
        })
    });
    let index = index.and_then(|index| u32::try_from(index).ok());
    index.map_or(u32::MAX, |index| MISSING + index)
}

fn missing_name(channel: u32) -> Option<String> {
    let index = usize::try_from(channel.checked_sub(MISSING)?).ok()?;
    let names = MISSING_NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    names.get(index).cloned()
}

/// Whether a setting names a channel that the project does not have.
pub(crate) fn is_missing(channel: u32) -> bool {
    channel >= MISSING
}

/// A channel as the application shows it.
pub(crate) fn label(channel: u32) -> String {
    missing_name(channel).map_or_else(
        || format!("CAN {}", u64::from(channel) + 1),
        |name| format!("{name} (not in the project)"),
    )
}

/// The channel as the file that is being written names it.
pub(crate) fn reference(channel: u32) -> ChannelRef {
    CURRENT.with_borrow(|names| names.reference(channel))
}

/// The number of a channel in the file that is being read.
pub(crate) fn number(channel: &ChannelRef) -> u32 {
    CURRENT.with_borrow(|names| names.number(channel))
}

pub(crate) fn serialize<S: Serializer>(channel: &u32, serializer: S) -> Result<S::Ok, S::Error> {
    reference(*channel).serialize(serializer)
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    Ok(number(&ChannelRef::deserialize(deserializer)?))
}

/// For a setting that may apply to all channels.
pub(crate) mod optional {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        channel: &Option<u32>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        channel.map(reference).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<u32>, D::Error> {
        let channel = Option::<ChannelRef>::deserialize(deserializer)?;
        Ok(channel.as_ref().map(number))
    }
}

/// For a signal of a CANopen PDO.
pub(crate) mod canopen {
    use super::*;

    pub(crate) fn serialize<S: Serializer>(
        signal: &CanopenSignal,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        CanopenReference::new(signal, reference(signal.channel)).serialize(serializer)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<CanopenSignal, D::Error> {
        let signal = CanopenReference::deserialize(deserializer)?;
        Ok(signal.on(number(&signal.channel)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, PartialEq, Serialize)]
    struct Setting {
        #[serde(with = "super")]
        channel: u32,
        #[serde(with = "super::optional")]
        scope: Option<u32>,
    }

    fn names(names: &[&str]) -> ChannelNames {
        ChannelNames::new(names.iter().map(|&name| name.to_owned()))
    }

    #[test]
    fn a_setting_keeps_its_channel_when_the_list_changes() {
        let text = r#"{"channel":"engine","scope":"body"}"#;
        let read = |names: &ChannelNames| -> Setting {
            names.scope(|| serde_json::from_str(text).unwrap())
        };
        let before = names(&["body", "engine"]);
        let after = names(&["aux", "body", "engine"]);
        assert_eq!((read(&before).channel, read(&before).scope), (1, Some(0)));
        assert_eq!((read(&after).channel, read(&after).scope), (2, Some(1)));
        for names in [&before, &after] {
            let written = names.scope(|| serde_json::to_string(&read(names)).unwrap());
            assert_eq!(written, text);
        }
    }

    #[test]
    fn a_removed_channel_keeps_its_name_and_means_no_other_one() {
        let rest = names(&["body"]);
        let text = r#"{"channel":"engine-7f","scope":null}"#;
        let setting: Setting = rest.scope(|| serde_json::from_str(text).unwrap());
        assert!(is_missing(setting.channel));
        assert_eq!(label(setting.channel), "engine-7f (not in the project)");
        assert_eq!(
            rest.scope(|| serde_json::to_string(&setting).unwrap()),
            text
        );
        // It is found again as soon as the channel is back.
        let back = names(&["body", "engine-7f"]);
        assert_eq!(back.number(&rest.reference(setting.channel)), 1);
    }

    #[test]
    fn without_a_name_the_number_is_kept() {
        let text = r#"{"channel":3,"scope":0}"#;
        let setting: Setting = serde_json::from_str(text).unwrap();
        assert_eq!((setting.channel, setting.scope), (3, Some(0)));
        assert_eq!(serde_json::to_string(&setting).unwrap(), text);
        assert_eq!(label(3), "CAN 4");
        assert!(serde_json::from_str::<Setting>(r#"{"channel":"CAN 1"}"#).is_err());
    }
}
