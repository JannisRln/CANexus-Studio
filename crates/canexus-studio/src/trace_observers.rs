//! Observers of a Trace view (REQ-TRACE-074).
//!
//! An observer tells what a frame means to its protocol. This module is the
//! only place that knows which observers exist; the Trace itself reads the
//! neutral [`Meaning`]. Each view chooses which observers it uses and which
//! one answers first. That changes names, symbols, colors and texts of the
//! view, never its rows: nothing is hidden, and capture and recording do not
//! know about it.

use std::{ops::Deref, sync::Arc};

use canexus_core::{
    can::CanFrame,
    event::Observed,
    observer::{Info, Observer},
};
use canexus_plugin_uds::observer::UdsObserver;
use canexus_studio::{
    design_system::components as ds,
    toolbar_icons::{compact_icon, ToolbarIcon},
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::{j1939_frames::J1939Observer, trace_format::ViewContext, xcp_names::XcpObserver};

/// Most saved settings per view; bounds the saved layout.
const MAX_SETTINGS: usize = 64;
const MAX_ID: usize = 128;

/// Setting of one observer. Its position is its priority.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Setting {
    id: String,
    enabled: bool,
}

/// Observer settings of one view, shared with its background queries. Empty
/// means every observer in its default order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Settings(Arc<[Setting]>);

impl Deref for Settings {
    type Target = [Setting];

    fn deref(&self) -> &[Setting] {
        &self.0
    }
}

/// Calls `visit` for the observers of `view` by priority until it returns a
/// value. Runs per frame of a query, so it does not allocate.
pub(crate) fn find<'a, R>(
    view: &ViewContext<'a>,
    mut visit: impl FnMut(&dyn Observer<'a>) -> Option<R>,
) -> Option<R> {
    visit_all(view, |observer, enabled| {
        enabled.then(|| visit(observer)).flatten()
    })
}

/// [`find`] including the observers that are switched off.
fn visit_all<'a, R>(
    view: &ViewContext<'a>,
    mut visit: impl FnMut(&dyn Observer<'a>, bool) -> Option<R>,
) -> Option<R> {
    let xcp = XcpObserver(view.xcp);
    let uds = UdsObserver(view.transfers.map(|log| &log.uds));
    let j1939 = J1939Observer {
        dbc: view.dbc,
        transfers: view.transfers,
    };
    // Configured routes before conventional IDs, and those before a whole
    // channel.
    let known: [&dyn Observer<'a>; 3] = [&xcp, &uds, &j1939];
    let settings = view.observers;
    for setting in settings {
        let observer = known.iter().find(|known| known.info().id == setting.id);
        if let Some(found) = observer.and_then(|observer| visit(*observer, setting.enabled)) {
            return Some(found);
        }
    }
    for observer in known {
        let id = observer.info().id;
        if !settings.iter().any(|setting| setting.id == id) {
            if let Some(found) = visit(observer, true) {
                return Some(found);
            }
        }
    }
    None
}

/// Text of the first observer that has one for `event`. An observer that
/// recognizes the frame without a text ends the search, so that name and text
/// come from the same protocol.
pub(crate) fn detail(
    view: &ViewContext<'_>,
    event: &Observed<CanFrame>,
    defined: bool,
) -> Option<String> {
    find(view, |observer| {
        if let Some(text) = observer.detail(event, defined) {
            return Some(Some(text));
        }
        observer.observe(event).is_some().then_some(None)
    })
    .flatten()
}

/// Every observer by priority and whether these settings use it.
fn list(settings: &[Setting]) -> Vec<(Info<'_>, bool)> {
    let view = ViewContext {
        observers: settings,
        ..ViewContext::default()
    };
    let mut found = Vec::new();
    visit_all(&view, |observer, enabled| {
        found.push((observer.info(), enabled));
        None::<()>
    });
    found
}

impl Settings {
    /// Saved settings without repeated or invalid entries. Entries of an
    /// observer that is not available stay, so its setting is not lost.
    pub(crate) fn restore(saved: Vec<Setting>) -> Self {
        let mut kept: Vec<Setting> = Vec::new();
        for setting in saved {
            let valid = !setting.id.is_empty() && setting.id.len() <= MAX_ID;
            if valid
                && kept.len() < MAX_SETTINGS
                && !kept.iter().any(|other| other.id == setting.id)
            {
                kept.push(setting);
            }
        }
        Self(kept.into())
    }

    /// Number of available observers this view does not use.
    pub(crate) fn disabled(&self) -> usize {
        list(self).iter().filter(|(_, enabled)| !enabled).count()
    }

    fn apply(&mut self, shown: &[(Info<'_>, bool)]) {
        let default = list(&[]);
        let unavailable: Vec<Setting> = self
            .iter()
            .filter(|setting| !shown.iter().any(|(info, _)| info.id == setting.id))
            .cloned()
            .collect();
        self.0 = if shown == default && unavailable.is_empty() {
            // The default is saved as nothing.
            Arc::default()
        } else {
            shown
                .iter()
                .map(|(info, enabled)| Setting {
                    id: info.id.to_owned(),
                    enabled: *enabled,
                })
                .chain(unavailable)
                .collect()
        };
    }

    /// Switches the observer with this ID on or off.
    #[cfg(test)]
    pub(crate) fn set_enabled(&mut self, id: &str, enabled: bool) {
        let current = self.clone();
        let mut shown = list(&current);
        for (info, used) in &mut shown {
            if info.id == id {
                *used = enabled;
            }
        }
        self.apply(&shown);
    }
}

/// Editor of the settings; returns whether they changed.
pub(crate) fn show(ui: &mut egui::Ui, settings: &mut Settings) -> bool {
    let current = settings.clone();
    let mut shown = list(&current);
    let mut moved = None;
    let mut changed = false;
    let last = shown.len().saturating_sub(1);
    for (index, (info, enabled)) in shown.iter_mut().enumerate() {
        ui.push_id(info.id, |ui| {
            ui.horizontal(|ui| {
                for (icon, name, target) in [
                    (ToolbarIcon::ArrowUp, "Raise priority", index.checked_sub(1)),
                    (
                        ToolbarIcon::ArrowDown,
                        "Lower priority",
                        (index < last).then_some(index + 1),
                    ),
                ] {
                    ui.add_enabled_ui(target.is_some(), |ui| {
                        let label = format!("{name} of {}", info.title);
                        if compact_icon(ui, icon, &label, name).clicked() {
                            moved = target.map(|target| (index, target));
                        }
                    });
                }
                changed |= ds::checkbox(ui, enabled, info.title)
                    .on_hover_text(if *enabled {
                        "Used in this Trace. Click to switch it off."
                    } else {
                        "Not used in this Trace. Click to switch it on."
                    })
                    .changed();
            });
            ui.label(egui::RichText::new(info.description).small().weak());
        });
        ui.add_space(4.0);
    }
    if let Some((from, to)) = moved {
        shown.swap(from, to);
        changed = true;
    }
    if changed {
        settings.apply(&shown);
    }
    ds::note(
        ui,
        "The first observer that recognizes a frame describes it. A message name from a DBC stays.",
    );
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        trace_style::RowKind,
        xcp_names::tests::{frame, routes},
    };
    use canexus_core::observer::{Role, Status};

    const UDS: &str = "org.canexus.uds";
    const XCP: &str = "org.canexus.xcp";

    fn off(id: &str) -> Settings {
        let mut settings = Settings::default();
        settings.set_enabled(id, false);
        settings
    }

    #[test]
    fn an_observer_that_is_off_leaves_the_frame_as_it_is() {
        let answer = frame(0x7e8, &[2, 0x7e, 0], 1);
        let view = ViewContext::default();
        assert_eq!(
            view.row_kind(&answer),
            RowKind::Observed(Role::Response, Status::Good)
        );
        let settings = off(UDS);
        assert_eq!(settings.disabled(), 1);
        let view = ViewContext {
            observers: &settings,
            ..view
        };
        assert_eq!(view.row_kind(&answer), RowKind::Raw);
        assert_eq!(view.frame_name(&answer), None);
        assert_eq!(view.row_source(&answer), None);
    }

    #[test]
    fn the_first_observer_in_the_order_of_the_view_answers() {
        // One ID that both XCP and UDS recognize.
        let event = frame(0x7e8, &[3, 0x7f, 0x22, 0x31], 1);
        let mut route = routes()[0].clone();
        route.slave = event.value.id();
        let routes = [route];
        let mut settings = Settings::default();
        let name = |settings: &Settings| {
            ViewContext {
                xcp: &routes,
                observers: settings,
                ..ViewContext::default()
            }
            .frame_name(&event)
            .unwrap()
            .to_string()
        };
        assert_eq!(name(&settings), "demo_ecu DAQ");
        let current = settings.clone();
        let mut shown = list(&current);
        shown.swap(0, 1);
        settings.apply(&shown);
        assert!(name(&settings).starts_with("UDS "));
        settings.set_enabled(UDS, false);
        assert_eq!(name(&settings), "demo_ecu DAQ");
    }

    #[test]
    fn a_dbc_names_the_frame_and_the_protocol_tells_how_it_went() {
        use crate::dbc_library::{import_text, ChannelScope, DbcSlot};
        use canexus_core::dbc::DbcSourceId;
        // 0x7E8 and, on an XCP route, 0x7F1.
        let text = "BO_ 2024 DiagAnswer: 8 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" ECU\n\n\
                    BO_ 2033 Measured: 8 ECU\n SG_ B : 0|8@1+ (1,0) [0|255] \"\" ECU\n";
        let dbc = [DbcSlot {
            entry: Arc::new(
                import_text(DbcSourceId::new(1), "diag".into(), None, text, false).unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        }];
        let routes = routes();
        let view = ViewContext {
            dbc: &dbc,
            xcp: &routes,
            ..ViewContext::default()
        };
        let positive = frame(0x7e8, &[2, 0x7e, 0], 1);
        let negative = frame(0x7e8, &[3, 0x7f, 0x22, 0x31], 2);
        let other = frame(0x7e8, &[0xff; 8], 3);
        let data = frame(0x7f1, &[0, 1, 2], 4);
        let error = frame(0x7f1, &[0xfe, 0x24], 5);
        let shown = [&positive, &negative, &other, &data, &error].map(|event| {
            (
                view.frame_name(event).unwrap().to_string(),
                view.row_kind(event),
            )
        });
        let row = |name: &str, kind| (name.to_owned(), kind);
        assert_eq!(
            shown,
            [
                row(
                    "DiagAnswer",
                    RowKind::Observed(Role::Response, Status::Good)
                ),
                row("DiagAnswer", RowKind::Observed(Role::Response, Status::Bad)),
                row("DiagAnswer", RowKind::Message),
                // Supporting traffic does not push a defined message back.
                row("Measured", RowKind::Message),
                row("Measured", RowKind::Observed(Role::Control, Status::Bad)),
            ]
        );
        let settings = off(UDS);
        let without = ViewContext {
            observers: &settings,
            ..view
        };
        assert_eq!(without.row_kind(&positive), RowKind::Message);
        assert_eq!(
            detail(&view, &positive, true),
            None,
            "the signals are shown"
        );
    }

    #[test]
    fn a_name_filter_sees_the_names_of_its_view_in_both_modes() {
        use crate::{
            trace_controls::TraceControls,
            trace_projection::{TraceMode, TraceRow},
        };
        let answer = frame(0x7e8, &[2, 0x7e, 0], 1);
        let mut view = TraceControls::default();
        let hit = |view: &TraceControls, mode| {
            let filters = view.get(mode).parse_filters_with(&[]).unwrap();
            let ctx = ViewContext {
                observers: &filters.observers,
                ..ViewContext::default()
            };
            filters.matches(&TraceRow::new(&answer), &ctx)
        };
        for mode in [TraceMode::Chronological, TraceMode::Fixed] {
            view.get_mut(mode).name = "tester".into();
            assert!(hit(&view, mode));
        }
        view.set_observers(off(UDS));
        let mut restored = TraceControls::default();
        restored.restore_preferences(view.preferences());
        for mode in [TraceMode::Chronological, TraceMode::Fixed] {
            assert!(!hit(&view, mode));
            assert_eq!(restored.get(mode).observers, off(UDS));
            view.get_mut(mode).name.clear();
            assert!(hit(&view, mode), "switching off hides no frame");
        }
    }

    #[test]
    fn showing_the_editor_changes_nothing() {
        let ctx = egui::Context::default();
        canexus_studio::design_system::configure_theme(&ctx);
        for before in [Settings::default(), off(UDS)] {
            let mut settings = before.clone();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                assert!(!show(ui, &mut settings));
            });
            output.textures_delta.clear();
            assert_eq!(settings, before);
        }
    }

    #[test]
    fn settings_survive_a_restart_and_keep_unavailable_observers() {
        assert!(off(UDS).len() > 1);
        let mut settings = off(UDS);
        settings.set_enabled(UDS, true);
        assert!(settings.is_empty(), "the default is saved as nothing");

        let foreign = Setting {
            id: "com.example.lin".into(),
            enabled: false,
        };
        let repeated = Setting {
            id: XCP.into(),
            enabled: false,
        };
        let mut restored = Settings::restore(vec![
            foreign.clone(),
            repeated.clone(),
            repeated,
            Setting {
                id: String::new(),
                enabled: false,
            },
        ]);
        assert_eq!(restored.len(), 2);
        assert_eq!(restored.disabled(), 1, "only available ones count");
        restored.set_enabled(XCP, true);
        assert!(restored.contains(&foreign));
        let text = serde_json::to_string(&restored[..]).unwrap();
        let again = Settings::restore(serde_json::from_str(&text).unwrap());
        assert_eq!(again, restored);
    }

    #[test]
    fn every_observer_can_be_switched_and_moved() {
        let ids: Vec<_> = list(&[]).iter().map(|(info, _)| info.id).collect();
        assert_eq!(ids, [XCP, UDS, "org.canexus.j1939"]);
        for (index, id) in ids.iter().enumerate() {
            assert!(!ids[..index].contains(id));
            assert_eq!(off(id).disabled(), 1);
        }
    }
}
