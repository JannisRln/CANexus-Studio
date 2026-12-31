//! Favorite signals in the Signal Explorer and in the signal picker.

use super::*;

/// A favorite or recently used signal as lists show it.
#[derive(Clone, Debug)]
pub(crate) struct KnownSignal {
    pub(crate) binding: SignalBinding,
    pub(crate) name: String,
    pub(crate) detail: String,
    /// `None` if the project does not have the signal now.
    pub(crate) meta: Option<SeriesMeta>,
}

/// The described favorites, with what they were described from.
#[derive(Default)]
pub(super) struct Described {
    key: Option<(u64, u64)>,
    signals: Vec<KnownSignal>,
}

/// Star that adds the signal to the favorites or takes it out. Returns
/// whether it was clicked.
pub(crate) fn star(ui: &mut egui::Ui, name: &str, on: bool) -> bool {
    let (icon, text) = if on {
        (ToolbarIcon::StarFilled, "Remove from favorites")
    } else {
        (ToolbarIcon::Star, "Add to favorites")
    };
    compact_icon(ui, icon, &format!("{text}: {name}"), text).clicked()
}

impl SignalWorkspace {
    /// Name, origin and present state of a kept signal.
    fn describe(&self, binding: &SignalBinding) -> KnownSignal {
        let (slots, ecus) = (self.library.slots(), &self.ecus);
        let units = &self.computed_units;
        let mut meta = Self::computed_input(slots, ecus, &self.frame_sources, units, binding);
        let (name, detail) = match binding {
            SignalBinding::Dbc(dbc) => {
                let channel = dbc
                    .channel
                    .map_or_else(|| "all channels".to_owned(), crate::channel_names::label);
                let id = format!("0x{:X}", dbc.message);
                let message = meta.as_ref().map(|meta| meta.message_name.as_str());
                let parts = [message.unwrap_or_default(), &id, &channel];
                let parts: Vec<_> = parts.into_iter().filter(|part| !part.is_empty()).collect();
                (dbc.signal.clone(), parts.join(" · "))
            }
            SignalBinding::Xcp(xcp) => (xcp.symbol().path(), format!("ECU {}", xcp.ecu().as_str())),
            SignalBinding::Uds(signal) => (
                signal.field.clone(),
                format!(
                    "UDS · {} · 0x{:04X} · {}",
                    signal.ecu, signal.did, signal.source
                ),
            ),
            SignalBinding::Canopen(signal) => (
                signal.name.clone(),
                format!(
                    "Node {} · {:04X}:{:02X} · {}",
                    signal.node,
                    signal.index,
                    signal.subindex,
                    crate::channel_names::label(signal.channel)
                ),
            ),
            SignalBinding::Computed(signal) => {
                let mut entries = self.computed.entries().iter();
                let entry = entries.find(|entry| entry.definition.id == signal.computed);
                meta = entry.map(computed_signals::Entry::meta);
                entry.map_or_else(
                    || (signal.computed.clone(), "Computed signal".to_owned()),
                    |entry| (entry.definition.name.clone(), entry.origin()),
                )
            }
        };
        KnownSignal {
            binding: binding.clone(),
            name,
            detail,
            meta,
        }
    }

    pub(crate) fn favorites(&self) -> &Favorites {
        &self.favorites
    }

    pub(crate) fn toggle_favorite(&mut self, binding: &SignalBinding) {
        self.favorites.toggle(binding);
    }

    /// Favorite and recently used signals that match a search.
    pub(crate) fn known_signals(&self, query: &str) -> [Vec<KnownSignal>; 2] {
        let query = tokens(query);
        let describe = |binding| Some(self.describe(binding)).filter(|one| matches(one, &query));
        let favorites = self.favorites.favorites().iter();
        let recent = self.favorites.recent();
        [
            favorites.filter_map(describe).collect(),
            recent.filter_map(describe).collect(),
        ]
    }

    /// Lists the favorites above all other signals of the explorer.
    pub(super) fn show_favorites(&mut self, ui: &mut egui::Ui, latest: &Live) -> usize {
        if let Some(error) = self.favorites.error() {
            ds::status(ui, StatusKind::Error, &format!("Favorites: {error}"));
        }
        if self.favorites.favorites().is_empty() {
            return 0;
        }
        let key = (self.revision, self.favorites.revision());
        if self.described.key != Some(key) {
            let signals = self.favorites.favorites().iter();
            self.described = Described {
                key: Some(key),
                signals: signals.map(|binding| self.describe(binding)).collect(),
            };
        }
        let query = tokens(&self.search);
        let known = self.described.signals.iter();
        let shown: Vec<_> = known.filter(|one| matches(one, &query)).collect();
        if shown.is_empty() {
            return 0;
        }
        let mut change = None;
        let height = ui.available_height() * 0.4;
        egui::CollapsingHeader::new("Favorites")
            .default_open(true)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("favorite-signals")
                    .auto_shrink([false, true])
                    .max_height(height)
                    .show(ui, |ui| {
                        for (index, one) in shown.iter().enumerate() {
                            let action = ui.push_id(index, |ui| favorite_row(ui, one, latest));
                            if let Some(action) = action.inner {
                                change = Some(((*one).clone(), action));
                            }
                        }
                    });
            });
        let count = shown.len();
        if let Some((one, action)) = change {
            match (action, one.meta) {
                (RowAction::Star, _) => self.toggle_favorite(&one.binding),
                (RowAction::Select(true), Some(meta)) => {
                    self.select_meta(meta, Some(one.binding));
                }
                (RowAction::Select(false), Some(meta)) => {
                    self.apply(vec![Action::Deselect(meta.key)]);
                }
                (RowAction::Select(_), None) => {}
            }
        }
        count
    }
}

fn matches(one: &KnownSignal, query: &[String]) -> bool {
    let unit = one.meta.as_ref().map_or("", |meta| &meta.unit);
    token_mask(query, [&*one.name, &*one.detail, unit]) == full_mask(query.len())
}

fn favorite_row(ui: &mut egui::Ui, one: &KnownSignal, latest: &Live) -> Option<RowAction> {
    if let Some(meta) = &one.meta {
        let drag = DragPayload::Bindings(vec![one.binding.clone()]);
        let hint = "Show this signal in the measurement widget";
        let row = (one.name.as_str(), one.detail.as_str(), hint);
        return catalog_row(ui, row, meta, latest, Some(drag), Some(true));
    }
    ui.horizontal_wrapped(|ui| {
        let clicked = star(ui, &one.name, true);
        ui.weak(&one.name);
        ui.weak(&one.detail);
        ui.weak("not in the project now");
        clicked.then_some(RowAction::Star)
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn favorites_and_used_signals_are_offered_while_the_project_has_them() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"P\"\n").unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut workspace = SignalWorkspace::new();
        workspace.load_demo_blocking();
        workspace.keep_favorites_in(root.path().with_extension("local"));
        for _ in 0..500 {
            workspace.follow_computed(Some(&project), std::iter::empty());
            if workspace.favorites().ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let panel = Panel::ProjectWidget(1);
        workspace.install_project_graphics(
            vec![(panel, PlotPreferences::default())],
            vec![(panel, "A".into(), DisplayKind::Graphics)],
            |_| true,
            false,
        );
        let slots = workspace.library.slots();
        let message = &slots[0].entry.messages[0];
        let bindings: Vec<_> = message
            .message
            .signals
            .iter()
            .take(2)
            .map(|signal| {
                let name = signal.name.clone();
                let key = SignalKey::dbc(slots[0].entry.id, message.can_id, name);
                binding_for(&slots[0], &key).unwrap()
            })
            .collect();
        let names: Vec<_> = (message.message.signals.iter().take(2))
            .map(|signal| signal.name.clone())
            .collect();

        workspace.apply(vec![Action::Favorite(bindings[0].clone())]);
        workspace
            .picker_add(PickerTarget::Panel(panel), bindings[1].clone())
            .unwrap();
        let [favorites, recent] = workspace.known_signals("");
        assert_eq!(favorites.len(), 1);
        assert_eq!(favorites[0].name, names[0]);
        assert!(favorites[0].meta.is_some());
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].name, names[1]);
        assert_eq!(workspace.known_signals(&names[0])[1].len(), 0, "searched");

        let id = workspace.library.slots()[0].entry.id;
        workspace.apply(vec![Action::Remove(id)]);
        let [favorites, _] = workspace.known_signals("");
        assert_eq!(favorites[0].name, names[0]);
        assert!(favorites[0].meta.is_none(), "kept without its database");

        workspace.apply(vec![Action::Favorite(bindings[0].clone())]);
        assert!(workspace.known_signals("")[0].is_empty());
        drop(workspace);
        std::fs::remove_dir_all(root.path().with_extension("local")).unwrap();
    }
}
