//! Portable device-description bindings; authorization is never serialized.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

pub(crate) const MAX_BINDINGS: usize = 16;
pub(crate) const MAX_PATH_BYTES: usize = 512;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeviceBinding {
    /// Zero-based logical channel, never a physical adapter identifier.
    pub(crate) channel: u32,
    pub(crate) node: u8,
    /// Portable project-relative EDS/DCF reference.
    pub(crate) path: String,
}

impl DeviceBinding {
    pub(crate) fn valid(&self) -> bool {
        (1..=127).contains(&self.node)
            && self.channel <= 255
            && self.path.len() <= MAX_PATH_BYTES
            && !self.path.contains(['\\', ':', '
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("eds") || ext.eq_ignore_ascii_case("dcf")
                })
    }
}

pub(crate) fn valid_bindings(bindings: &[DeviceBinding]) -> bool {
    let mut routes = BTreeSet::new();
    bindings.len() <= MAX_BINDINGS
        && bindings
            .iter()
            .all(|binding| binding.valid() && routes.insert((binding.channel, binding.node)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_routes_are_unique_and_reject_escape() {
        let binding = DeviceBinding {
            channel: 0,
            node: 5,
            path: "devices/drive.eds".into(),
        };
        assert!(valid_bindings(std::slice::from_ref(&binding)));
        assert!(!valid_bindings(&[binding.clone(), binding.clone()]));
        assert!(valid_bindings(&[
            binding.clone(),
            DeviceBinding {
                channel: 1,
                ..binding.clone()
            }
        ]));
        for path in [
            "../drive.eds",
            "/drive.eds",
            "C:/drive.eds",
            "devices/../drive.eds",
        ] {
            assert!(!DeviceBinding {
                path: path.into(),
                ..binding.clone()
            }
            .valid());
        }
    }
}
])
            && !self.path.chars().any(char::is_control)
            && self
                .path
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".."))
            && std::path::Path::new(&self.path)
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("eds") || ext.eq_ignore_ascii_case("dcf"))
    }
}

pub(crate) fn valid_bindings(bindings: &[DeviceBinding]) -> bool {
    let mut routes = BTreeSet::new();
    bindings.len() <= MAX_BINDINGS
        && bindings
            .iter()
            .all(|binding| binding.valid() && routes.insert((binding.channel, binding.node)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_routes_are_unique_and_reject_escape() {
        let binding = DeviceBinding { channel: 0, node: 5, path: "devices/drive.eds".into() };
        assert!(valid_bindings(std::slice::from_ref(&binding)));
        assert!(!valid_bindings(&[binding.clone(), binding.clone()]));
        assert!(valid_bindings(&[binding.clone(), DeviceBinding { channel: 1, ..binding.clone() }]));
        for path in ["../drive.eds", "/drive.eds", "C:/drive.eds", "devices/../drive.eds"] {
            assert!(!DeviceBinding { path: path.into(), ..binding.clone() }.valid());
        }
    }
}
