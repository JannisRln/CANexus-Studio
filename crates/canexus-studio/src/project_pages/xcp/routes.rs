//! Shown ECU signals follow the ECU definition.
//!
//! A plot or value display saves the ECU and the name of a signal. The ECU
//! definition is the only place that says which firmware and XCP route it
//! has, so a changed one applies to every shown signal at once and changes no
//! other file. Whether the firmware still has the name, and which type it
//! has, is resolved again for every firmware.

use canexus_core::{
    can::CanId,
    event::ChannelId,
    measurement::xcp::{XcpSignalKey, XcpSignalReference},
    xcp::sessions::EcuKey,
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

/// Firmware and route of every complete ECU: ID, ELF and route.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct EcuRoutes(Vec<(EcuKey, String, Route)>);

impl EcuRoutes {
    /// What is measured for a saved signal; `None` while its ECU has no
    /// firmware or route.
    pub(crate) fn key(&self, signal: &XcpSignalReference) -> Option<XcpSignalKey> {
        let (ecu, elf, route) = self.0.iter().find(|(id, ..)| id == signal.ecu())?;
        XcpSignalKey::new(
            elf.clone(),
            Some(ecu.clone()),
            route.channel,
            route.master,
            route.slave,
            signal.symbol().clone(),
        )
    }

    /// The only ECU, reached at the route of `key`.
    #[cfg(test)]
    pub(crate) fn of(key: &XcpSignalKey) -> Self {
        let route = Route {
            channel: key.channel(),
            master: key.request_id(),
            slave: key.response_id(),
        };
        let ecu = key.ecu().cloned();
        Self(
            ecu.map(|ecu| (ecu, key.artifact().to_owned(), route))
                .into_iter()
                .collect(),
        )
    }
}

/// Where the ECUs of the open project are reached.
#[derive(Debug, Default)]
pub(crate) struct Routes {
    ecus: EcuRoutes,
    /// Every XCP route, also of ECUs without firmware.
    names: XcpNames,
}

impl Routes {
    /// Reads the saved definitions.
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
            ecus: EcuRoutes(
                routes
                    .into_iter()
                    .filter_map(|(route, ecu)| Some((EcuKey::new(&ecu.id).ok()?, ecu.elf?, route)))
                    .collect(),
            ),
        }
    }

    /// Routes that name XCP frames in the Trace.
    pub(crate) fn names(&self) -> &XcpNames {
        &self.names
    }

    /// Where a variable of the current firmware is measured.
    pub(super) fn signal(&self, selection: &Selection) -> Option<XcpSignalKey> {
        let ecu = EcuKey::new(selection.ecu.as_deref()?).ok()?;
        self.ecus
            .key(&XcpSignalReference::new(ecu, selection.key())?)
    }

    /// Firmware and route of the complete ECUs.
    pub(crate) fn ecus(&self) -> &EcuRoutes {
        &self.ecus
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::xcp::metadata::SymbolKey;

    #[test]
    fn firmware_and_route_of_a_saved_signal_come_from_its_ecu() {
        let ecu = |id: &str| EcuKey::new(id).unwrap();
        let signal = |id: &str| {
            let symbol = SymbolKey {
                root: "speed".into(),
                unit: None,
                scope: Some(Vec::new()),
                steps: Vec::new(),
            };
            XcpSignalReference::new(ecu(id), symbol).unwrap()
        };
        let route = |channel, extended: bool| Route {
            channel: ChannelId::new(channel),
            master: if extended {
                CanId::extended(0x7fd).unwrap()
            } else {
                CanId::standard(0x7fd).unwrap()
            },
            slave: if extended {
                CanId::extended(0x7fe).unwrap()
            } else {
                CanId::standard(0x7fe).unwrap()
            },
        };
        let mut routes = EcuRoutes(vec![(ecu("motor"), "a.elf".into(), route(0, false))]);
        let before = routes.key(&signal("motor")).unwrap();
        assert_eq!(before.artifact(), "a.elf");
        assert_eq!(before.channel(), ChannelId::new(0));
        routes.0[0] = (ecu("motor"), "b.elf".into(), route(3, true));
        let after = routes.key(&signal("motor")).unwrap();
        assert_eq!(after.artifact(), "b.elf");
        assert_eq!(after.channel(), ChannelId::new(3));
        assert!(after.request_id().is_extended());
        // The saved form is the same before and after.
        assert_eq!(before.reference(), after.reference());
        assert_eq!(routes.key(&signal("brake")), None);
    }
}
