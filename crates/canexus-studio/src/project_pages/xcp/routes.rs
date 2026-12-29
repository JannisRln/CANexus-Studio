//! Shown ECU signals follow the ECU definition.
//!
//! A plot or value display saves the firmware and XCP route of a signal. The
//! ECU definition is the authority for both (DEV-DEC-056). A changed channel
//! or CAN ID only says where the same variable is reached, so shown signals
//! take it over at once. Another firmware file can change what a name means:
//! signals move to it only when the user asks for it.

use std::cell::RefCell;

use canexus_core::{
    can::CanId, event::ChannelId, measurement::xcp::XcpSignalKey, xcp::sessions::EcuKey,
};
use canexus_project::xcp_ecu::{self, EcuDefinition};

use eframe::egui;

use super::{address_names, LoadedProject, Selection};
use crate::{project_ui::ProjectUi, xcp_names::XcpNames};

/// CAN route of an ECU on the desktop's channels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Route {
    pub(super) channel: ChannelId,
    pub(super) master: CanId,
    pub(super) slave: CanId,
}

/// Resolves the XCP route of a definition, or says what is missing.
pub(super) fn route_of(
    definition: &EcuDefinition,
    project: &LoadedProject,
) -> Result<Route, &'static str> {
    let transport = definition
        .transport
        .as_ref()
        .ok_or("Set the XCP route in the ECU setup.")?;
    let channel = project
        .definition
        .channels
        .keys()
        .position(|name| *name == transport.channel)
        .and_then(|index| u32::try_from(index).ok())
        .map(ChannelId::new)
        .ok_or("The ECU route uses a channel that is not in the project.")?;
    let id = |raw: u32| {
        if transport.extended {
            CanId::extended(raw)
        } else {
            u16::try_from(raw).ok().and_then(CanId::standard)
        }
    };
    match (id(transport.master_id), id(transport.slave_id)) {
        (Some(master), Some(slave)) => Ok(Route {
            channel,
            master,
            slave,
        }),
        _ => Err("The ECU route has invalid CAN IDs."),
    }
}

thread_local! {
    /// ECU whose shown signals should move to its current firmware.
    static USE_FIRMWARE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Asks the host to move the shown signals of `ecu` to its firmware.
pub(super) fn use_current_firmware(ecu: &str) {
    USE_FIRMWARE.set(Some(ecu.to_owned()));
}

/// Firmware and route of every complete ECU of the open project.
#[derive(Debug, Default)]
pub(crate) struct Routes {
    ecus: Vec<(String, String, Route)>,
    /// Every XCP route, also of ECUs without firmware.
    names: XcpNames,
    /// ECU whose signals also take over the firmware, once.
    firmware: Option<String>,
}

impl Routes {
    /// Reads the saved definitions and takes a pending firmware request.
    pub(crate) fn load(ui: &ProjectUi, ctx: &egui::Context) -> Self {
        let Some(project) = ui.open_project() else {
            address_names::keep(&[]);
            return Self::default();
        };
        let routes: Vec<_> = xcp_ecu::ecu_definitions(&project.objects)
            .into_iter()
            .filter_map(Result::ok)
            .filter_map(|ecu| Some((route_of(&ecu, project).ok()?, ecu)))
            .collect();
        let ids: Vec<_> = routes.iter().map(|(_, ecu)| ecu.id.as_str()).collect();
        address_names::keep(&ids);
        Self {
            names: routes
                .iter()
                .map(|(route, ecu)| crate::xcp_names::Route {
                    ecu: ecu.id.clone(),
                    channel: route.channel,
                    master: route.master,
                    slave: route.slave,
                    symbols: address_names::symbols(ui, ctx, ecu),
                })
                .collect(),
            ecus: routes
                .into_iter()
                .filter_map(|(route, ecu)| Some((ecu.id, ecu.elf?, route)))
                .collect(),
            firmware: USE_FIRMWARE.take(),
        }
    }

    /// Routes that name XCP frames in the Trace.
    pub(crate) fn names(&self) -> &XcpNames {
        &self.names
    }

    /// Where a variable of the current firmware is measured.
    pub(super) fn signal(&self, selection: &Selection) -> Option<XcpSignalKey> {
        let ecu = selection.ecu.as_deref()?;
        let (_, elf, route) = self.ecus.iter().find(|(id, ..)| id == ecu)?;
        XcpSignalKey::new(
            elf.clone(),
            Some(EcuKey::new(ecu).ok()?),
            route.channel,
            route.master,
            route.slave,
            selection.key(),
        )
    }

    /// The identity `key` should have now, if it differs.
    pub(crate) fn follow(&self, key: &XcpSignalKey) -> Option<XcpSignalKey> {
        let ecu = key.ecu()?;
        let (id, elf, route) = self.ecus.iter().find(|(id, ..)| id == ecu.as_str())?;
        if key.artifact() != elf && self.firmware.as_ref() != Some(id) {
            return None;
        }
        let current = XcpSignalKey::new(
            elf.clone(),
            Some(ecu.clone()),
            route.channel,
            route.master,
            route.slave,
            key.symbol().clone(),
        )?;
        (current != *key).then_some(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::metadata::SymbolKey;

    fn key(elf: &str, channel: u32, extended: bool) -> XcpSignalKey {
        let id = |raw: u16| {
            if extended {
                CanId::extended(raw.into()).unwrap()
            } else {
                CanId::standard(raw).unwrap()
            }
        };
        XcpSignalKey::new(
            elf.into(),
            Some(EcuKey::new("motor").unwrap()),
            ChannelId::new(channel),
            id(0x7fd),
            id(0x7fe),
            SymbolKey {
                root: "speed".into(),
                unit: Some("main.c".into()),
                scope: Some(Vec::new()),
                steps: Vec::new(),
            },
        )
        .unwrap()
    }

    #[test]
    fn signals_follow_a_changed_route_but_not_silently_another_firmware() {
        let mut routes = Routes {
            names: XcpNames::default(),
            ecus: vec![(
                "motor".into(),
                "new.elf".into(),
                Route {
                    channel: ChannelId::new(3),
                    master: CanId::extended(0x7fd).unwrap(),
                    slave: CanId::extended(0x7fe).unwrap(),
                },
            )],
            firmware: None,
        };
        let current = key("new.elf", 3, true);
        assert_eq!(routes.follow(&current), None);
        assert_eq!(
            routes.follow(&key("new.elf", 0, true)),
            Some(current.clone())
        );
        assert_eq!(
            routes.follow(&key("new.elf", 3, false)),
            Some(current.clone())
        );
        assert_eq!(routes.follow(&key("old.elf", 0, false)), None);
        routes.firmware = Some("motor".into());
        assert_eq!(routes.follow(&key("old.elf", 0, false)), Some(current));
        routes.ecus.clear();
        assert_eq!(routes.follow(&key("new.elf", 0, true)), None);
    }
}
