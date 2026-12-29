//! Favorite objects of the assigned CANopen devices. They belong to the user:
//! a file in the state directory of the user keeps them for each project and
//! device, so that they stay with a new description of the device.

use std::{collections::BTreeSet, path::PathBuf};

use canexus_plugin_canopen::canopen::dictionary::Address;
use canexus_project::LoadedProject;
use serde::{Deserialize, Serialize};

use super::address_text;
use crate::project_record::{Kept, Kind, Store};

const MAX_FAVORITES: usize = 1000;

/// Channel and node of a device.
type Route = (u32, u8);

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Device {
    #[serde(with = "crate::channel_names")]
    channel: u32,
    node: u8,
    /// As shown, for example `6041:00`.
    objects: BTreeSet<String>,
}

#[derive(Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    devices: Vec<Device>,
}

struct Change {
    route: Route,
    address: Address,
    add: bool,
}

fn parse(text: &str) -> Option<Address> {
    let (index, subindex) = text.split_once(':')?;
    let index = u16::from_str_radix(index, 16).ok()?;
    Some(Address::new(index, u8::from_str_radix(subindex, 16).ok()?))
}

impl Saved {
    fn len(&self) -> usize {
        self.devices.iter().map(|device| device.objects.len()).sum()
    }

    fn of(&self, (channel, node): Route) -> BTreeSet<Address> {
        let mut devices = self.devices.iter();
        let device = devices.find(|device| (device.channel, device.node) == (channel, node));
        let objects = device.iter().flat_map(|device| &device.objects);
        objects.filter_map(|text| parse(text)).collect()
    }
}

impl Kept for Saved {
    type Change = Change;
    const KIND: Kind = Kind {
        name: "canopen-objects",
        max_bytes: 1024 * 1024,
    };

    fn valid(&self) -> bool {
        let mut objects = self.devices.iter().flat_map(|device| &device.objects);
        self.len() <= MAX_FAVORITES && objects.all(|text| parse(text).is_some())
    }

    fn apply(&mut self, change: &Change) {
        let (channel, node) = change.route;
        let object = address_text(change.address);
        let known = self
            .devices
            .iter()
            .position(|device| (device.channel, device.node) == change.route);
        if !change.add {
            if let Some(index) = known {
                self.devices[index].objects.remove(&object);
                if self.devices[index].objects.is_empty() {
                    self.devices.remove(index);
                }
            }
        } else if self.len() < MAX_FAVORITES {
            match known {
                Some(index) => {
                    self.devices[index].objects.insert(object);
                }
                None => self.devices.push(Device {
                    channel,
                    node,
                    objects: BTreeSet::from([object]),
                }),
            }
        }
    }
}

/// The favorites of the loaded description.
#[derive(Default)]
pub(super) struct ObjectFavorites {
    store: Store<Saved>,
    /// Device of the description. Without one, the favorites last until
    /// another description is loaded.
    route: Option<Route>,
    shown: BTreeSet<Address>,
}

impl ObjectFavorites {
    /// Starts to keep the favorites in `directory`.
    pub(super) fn keep_in(&mut self, directory: PathBuf) {
        self.store.keep_in(directory);
    }

    /// Follows the open project. Returns whether the favorites changed.
    pub(super) fn follow(&mut self, project: Option<&LoadedProject>) -> bool {
        let changed = self.store.follow(project) && self.route.is_some();
        if changed {
            self.load();
        }
        changed
    }

    /// Another description was loaded.
    pub(super) fn show(&mut self, route: Option<Route>) {
        self.route = route;
        self.load();
    }

    fn load(&mut self) {
        let saved = self.store.get().zip(self.route);
        self.shown = saved.map_or_else(BTreeSet::new, |(saved, route)| saved.of(route));
    }

    pub(super) fn shown(&self) -> &BTreeSet<Address> {
        &self.shown
    }

    /// Why the favorites cannot be read or saved.
    pub(super) fn error(&self) -> Option<&str> {
        self.store.error()
    }

    /// Adds the object, or takes it out.
    pub(super) fn toggle(&mut self, address: Address) {
        let add = !self.shown.contains(&address);
        let changed = self.route.is_some_and(|route| {
            self.store.change(Change {
                route,
                address,
                add,
            })
        });
        if changed {
            self.load();
        } else if add {
            self.shown.insert(address);
        } else {
            self.shown.remove(&address);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::Path, time::Duration};

    fn project(directory: &Path, channels: &[&str]) -> LoadedProject {
        fs::create_dir_all(directory).unwrap();
        let file = directory.join("canexus.toml");
        let mut text = "schema_version = 1\n[project]\nname = \"P\"\n".to_owned();
        for channel in channels {
            text += &format!("[channels.{channel}]\ntype = \"can\"\nbitrate = 500000\n");
        }
        fs::write(&file, text).unwrap();
        canexus_project::load(&file).unwrap()
    }

    fn open(directory: &Path, project: &LoadedProject) -> ObjectFavorites {
        let mut favorites = ObjectFavorites::default();
        favorites.keep_in(directory.to_owned());
        for _ in 0..500 {
            favorites.follow(Some(project));
            if favorites.store.get().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(favorites.error(), None);
        favorites
    }

    #[test]
    fn each_device_keeps_its_favorites() {
        let root = tempfile::tempdir().unwrap();
        let (local, home) = (root.path().join("local"), root.path().join("a"));
        let status = Address::new(0x6041, 0);
        let mut favorites = open(&local, &project(&home, &["drive"]));
        favorites.show(Some((0, 5)));
        favorites.toggle(status);
        favorites.toggle(Address::new(0x1018, 0x0A));
        favorites.toggle(Address::new(0x1018, 0x0A));
        favorites.show(Some((0, 6)));
        assert!(favorites.shown().is_empty());
        drop(favorites);

        // Another channel in front changes the number of the channel.
        let mut favorites = open(&local, &project(&home, &["body", "drive"]));
        favorites.show(Some((1, 5)));
        assert_eq!(favorites.shown(), &BTreeSet::from([status]));
        favorites.show(Some((0, 5)));
        assert!(favorites.shown().is_empty());
    }

    #[test]
    fn a_description_without_a_device_has_favorites_until_the_next_one() {
        let mut favorites = ObjectFavorites::default();
        favorites.show(None);
        favorites.toggle(Address::new(0x6041, 0));
        assert_eq!(favorites.shown().len(), 1);
        assert!(!favorites.follow(None));
        assert_eq!(favorites.shown().len(), 1);
        favorites.show(None);
        assert!(favorites.shown().is_empty());
    }
}
