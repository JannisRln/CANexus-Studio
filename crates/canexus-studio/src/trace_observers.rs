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
    observer::{Info, Meaning, Name, Observer, Symbol},
};
use canexus_plugin_canopen::observer::CanopenObserver;
use canexus_plugin_uds::observer::UdsObserver;
use canexus_studio::{
    design_system::components as ds,
    toolbar_icons::{compact_icon, ToolbarIcon},
};
use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::j1939_transport::TransferLog;
use crate::{
    dbc_observer::DbcObserver,
    external_observers::{External, ExternalObserver},
    j1939_frames::J1939Observer,
    trace_format::ViewContext,
    trace_profile::bounded,
    trace_style::RowKind,
    xcp_names::XcpObserver,
};

/// Most saved settings per view; bounds the saved layout.
const MAX_SETTINGS: usize = 64;
/// A plugin ID with the prefix of its observer.
const MAX_ID: usize = 160;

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

/// Calls `visit` for the observers of `view` by priority, with whether the
/// view uses each, until it returns a value. Runs per frame of a query, so it
/// does not allocate.
fn visit_all<'a, R>(
    view: &ViewContext<'a>,
    mut visit: impl FnMut(&dyn Observer<'a>, bool) -> Option<R>,
) -> Option<R> {
    let dbc = DbcObserver {
        slots: view.dbc,
        transfers: view.transfers,
        summary: view.summary,
        choices: view.choices,
    };
    let xcp = XcpObserver {
        routes: view.xcp,
        connections: view.transfers.map(|log| &log.xcp),
    };
    let uds = UdsObserver(view.transfers.map(|log| &log.uds));
    let canopen = CanopenObserver(view.transfers.map(|log| &log.canopen));
    let j1939 = J1939Observer {
        dbc: view.dbc,
        transfers: view.transfers,
    };
    // Definitions of the project before protocols; of those, configured routes
    // before plugins the user activated, then conventional IDs, and those
    // before a whole channel.
    let known: [&dyn Observer<'a>; 5] = [&dbc, &xcp, &uds, &canopen, &j1939];
    let (first, last) = known.split_at(2);
    let externals = || {
        view.transfers
            .into_iter()
            .flat_map(|log| log.external.iter())
            .map(|external| ExternalObserver {
                external,
                latest: view.latest,
            })
    };
    let settings = view.observers;
    for setting in settings {
        let found = if let Some(observer) = known.iter().find(|one| one.info().id == setting.id) {
            visit(*observer, setting.enabled)
        } else {
            externals()
                .find(|one| one.external.id() == setting.id)
                .and_then(|observer| visit(&observer, setting.enabled))
        };
        if found.is_some() {
            return found;
        }
    }
    let mut unset = |observer: &dyn Observer<'a>| {
        let id = observer.info().id;
        if settings.iter().any(|setting| setting.id == id) {
            None
        } else {
            visit(observer, true)
        }
    };
    first
        .iter()
        .find_map(|observer| unset(*observer))
        .or_else(|| externals().find_map(|observer| unset(&observer)))
        .or_else(|| last.iter().find_map(|observer| unset(*observer)))
}

/// Calls `visit` for the observers that describe `event`, by priority: those
/// that only name it, and the first protocol that recognizes it. A second
/// protocol is not asked, because a frame belongs to one.
fn describe<'a, R>(
    view: &ViewContext<'a>,
    event: &Observed<CanFrame>,
    mut visit: impl FnMut(&dyn Observer<'a>, Meaning<'a>) -> Option<R>,
) -> Option<R> {
    let mut claimed = false;
    visit_all(view, |observer, enabled| {
        let meaning = enabled.then(|| observer.observe(event)).flatten()?;
        if !meaning.only_names() && std::mem::replace(&mut claimed, true) {
            return None;
        }
        visit(observer, meaning)
    })
}

/// Name by the first observer that recognizes `event`.
pub(crate) fn name<'a>(view: &ViewContext<'a>, event: &Observed<CanFrame>) -> Option<Name<'a>> {
    describe(view, event, |_, meaning| Some(meaning.name))
}

/// One line of text by the first observer that has one for `event`.
pub(crate) fn detail(view: &ViewContext<'_>, event: &Observed<CanFrame>) -> Option<String> {
    describe(view, event, |observer, _| observer.detail(event)).map(bounded)
}

/// How a row looks and which observer says so.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Look<'a> {
    pub(crate) kind: RowKind,
    pub(crate) symbol: Option<Symbol>,
    pub(crate) source: Option<&'a str>,
}

/// Look of the row of `event`. The protocol decides it, even if an observer
/// above, such as a DBC, gave the name.
pub(crate) fn look<'a>(view: &ViewContext<'a>, event: &Observed<CanFrame>) -> Look<'a> {
    let mut named = None;
    let protocol = describe(view, event, |observer, meaning| {
        let title = observer.info().title;
        if meaning.only_names() {
            named.get_or_insert((title, meaning));
            return None;
        }
        Some((title, meaning))
    });
    let kind = RowKind::of(
        named.is_some(),
        protocol.or(named).map(|(_, meaning)| meaning).as_ref(),
    );
    // Supporting traffic with a name of its own is an ordinary message.
    let source = if kind == RowKind::Message {
        named.or(protocol)
    } else {
        protocol
    };
    Look {
        kind,
        symbol: protocol.and_then(|(_, meaning)| meaning.symbol),
        source: source.map(|(title, _)| title),
    }
}

/// Every observer by priority and whether these settings use it.
fn list<'a>(settings: &'a [Setting], transfers: &'a TransferLog) -> Vec<(Info<'a>, bool)> {
    let view = ViewContext {
        observers: settings,
        transfers: Some(transfers),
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
    pub(crate) fn disabled(&self, transfers: &TransferLog) -> usize {
        list(self, transfers)
            .iter()
            .filter(|(_, enabled)| !enabled)
            .count()
    }

    fn apply(&mut self, shown: &[(Info<'_>, bool)], transfers: &TransferLog) {
        let default = list(&[], transfers);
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
        self.set_enabled_in(id, enabled, &TransferLog::default());
    }

    #[cfg(test)]
    pub(crate) fn set_enabled_in(&mut self, id: &str, enabled: bool, transfers: &TransferLog) {
        let current = self.clone();
        let mut shown = list(&current, transfers);
        for (info, used) in &mut shown {
            if info.id == id {
                *used = enabled;
            }
        }
        self.apply(&shown, transfers);
    }
}

/// Editor of the settings; returns whether they changed.
pub(crate) fn show(ui: &mut egui::Ui, settings: &mut Settings, transfers: &TransferLog) -> bool {
    let current = settings.clone();
    let mut shown = list(&current, transfers);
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
                changed |= ds::visibility(ui, enabled, info.title)
                    .on_hover_text(if *enabled {
                        "Used in this Trace. Click to switch it off."
                    } else {
                        "Not used in this Trace. Click to switch it on."
                    })
                    .changed();
            });
            ui.label(egui::RichText::new(info.description).small().weak());
            let external = transfers.external.iter().find(|one| one.id() == info.id);
            if let Some(note) = external.and_then(External::note) {
                ds::status(ui, ds::StatusKind::Warning, &note);
            }
        });
        ui.add_space(4.0);
    }
    if let Some((from, to)) = moved {
        shown.swap(from, to);
        changed = true;
    }
    if changed {
        settings.apply(&shown, transfers);
    }
    ds::note(
        ui,
        "The topmost observer that recognizes a frame names it. Colors and symbols come from the topmost protocol.",
    );
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xcp_names::tests::{frame, routes};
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
        assert_eq!(settings.disabled(&TransferLog::default()), 1);
        let view = ViewContext {
            observers: &settings,
            ..view
        };
        assert_eq!(view.row_kind(&answer), RowKind::Raw);
        assert_eq!(view.frame_name(&answer), None);
        assert_eq!(look(&view, &answer).source, None);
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
        let transfers = TransferLog::default();
        let mut shown = list(&current, &transfers);
        shown.swap(1, 2);
        settings.apply(&shown, &TransferLog::default());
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
        assert_eq!(look(&view, &positive).source, Some("UDS and ISO-TP"));
        assert_eq!(look(&view, &data).source, Some("DBC"));
        assert_eq!(detail(&view, &positive).unwrap(), "A = 2");

        // Above the DBC, a protocol also gives the name.
        let mut settings = Settings::default();
        let current = Settings::default();
        let transfers = TransferLog::default();
        let mut listed = list(&current, &transfers);
        listed.swap(0, 2);
        settings.apply(&listed, &TransferLog::default());
        let moved = ViewContext {
            observers: &settings,
            ..view
        };
        let name = |event| moved.frame_name(event).unwrap().to_string();
        assert_eq!(name(&positive), "UDS TesterPresent response");
        assert_eq!(name(&other), "DiagAnswer", "not a diagnostic frame");
        assert_eq!(look(&moved, &positive), look(&view, &positive));
        assert_eq!(
            detail(&moved, &positive).unwrap(),
            "A = 2",
            "the protocol has no text of its own"
        );

        let settings = off(crate::dbc_observer::ID);
        let without = ViewContext {
            observers: &settings,
            ..view
        };
        assert_eq!(without.frame_name(&other), None);
        assert_eq!(without.row_kind(&other), RowKind::Raw);
        assert_eq!(detail(&without, &other), None);
        assert_eq!(
            without.row_kind(&data),
            RowKind::Observed(Role::Data, Status::Neutral)
        );

        let settings = off(UDS);
        let without = ViewContext {
            observers: &settings,
            ..view
        };
        assert_eq!(without.row_kind(&positive), RowKind::Message);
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
    fn a_click_on_the_eye_switches_one_observer() {
        let ctx = egui::Context::default();
        canexus_studio::design_system::configure_theme(&ctx);
        let mut settings = Settings::default();
        let transfers = TransferLog::default();
        let frame = |settings: &mut Settings, events| {
            let input = egui::RawInput {
                events,
                ..egui::RawInput::default()
            };
            let mut changed = false;
            let mut output = ctx.run_ui(input, |ui| {
                changed = show(ui, settings, &transfers);
            });
            output.textures_delta.clear();
            let title = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "UDS and ISO-TP" => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            });
            (changed, title.expect("the observer is listed"))
        };
        let (_, position) = frame(&mut settings, Vec::new());
        for expected in [off(UDS), Settings::default()] {
            let button = |pressed| egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(&mut settings, vec![egui::Event::PointerMoved(position)]);
            frame(&mut settings, vec![button(true)]);
            assert!(frame(&mut settings, vec![button(false)]).0);
            assert_eq!(settings, expected);
        }
    }

    #[test]
    fn showing_the_editor_changes_nothing() {
        let ctx = egui::Context::default();
        canexus_studio::design_system::configure_theme(&ctx);
        for before in [Settings::default(), off(UDS)] {
            let mut settings = before.clone();
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                assert!(!show(ui, &mut settings, &TransferLog::default()));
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
        assert_eq!(
            restored.disabled(&TransferLog::default()),
            1,
            "only available ones count"
        );
        restored.set_enabled(XCP, true);
        assert!(restored.contains(&foreign));
        let text = serde_json::to_string(&restored[..]).unwrap();
        let again = Settings::restore(serde_json::from_str(&text).unwrap());
        assert_eq!(again, restored);
    }

    #[test]
    fn canopen_answers_are_colored_once_the_channel_shows_canopen() {
        let look = |events: &[Observed<CanFrame>]| {
            let mut collector = crate::j1939_transport::TransferCollector::default();
            collector.observe(events);
            let view = ViewContext {
                transfers: Some(collector.log()),
                ..ViewContext::default()
            };
            let kinds: Vec<_> = events.iter().map(|event| view.row_kind(event)).collect();
            kinds
        };
        let request = [0x40, 0x18, 0x10, 1, 0, 0, 0, 0];
        let answer = frame(0x585, &[0x43, 0x18, 0x10, 1, 1, 0, 0, 0], 2);
        let abort = frame(0x585, &[0x80, 0x18, 0x10, 1, 0, 0, 2, 6], 4);
        assert_eq!(look(&[answer, abort]), [RowKind::Raw, RowKind::Raw]);
        assert_eq!(
            look(&[
                frame(0x605, &request, 1),
                answer,
                frame(0x605, &request, 3),
                abort
            ]),
            [
                RowKind::Observed(Role::Request, Status::Neutral),
                RowKind::Observed(Role::Response, Status::Good),
                RowKind::Observed(Role::Request, Status::Neutral),
                RowKind::Observed(Role::Response, Status::Bad),
            ]
        );
    }

    #[test]
    fn every_observer_can_be_switched_and_moved() {
        let transfers = TransferLog::default();
        let ids: Vec<_> = list(&[], &transfers)
            .iter()
            .map(|(info, _)| info.id)
            .collect();
        assert_eq!(
            ids,
            [
                crate::dbc_observer::ID,
                XCP,
                UDS,
                "org.canexus.canopen",
                "org.canexus.j1939"
            ]
        );
        for (index, id) in ids.iter().enumerate() {
            assert!(!ids[..index].contains(id));
            assert_eq!(off(id).disabled(&TransferLog::default()), 1);
        }
    }
}
