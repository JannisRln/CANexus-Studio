//! Bounded history of diagnostic observations, not a fault-state inference engine.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use canexus_core::protocol_plugin::j1939::{Dtc, Message, Monitor, Name, Provenance};
use canexus_studio::design_system::components::{self as ds, StatusKind};
use eframe::egui;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

const CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Kind {
    Dm1,
    Dm2,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Dm1 => "DM1",
            Self::Dm2 => "DM2",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Evidence {
    name: Option<Name>,
    destination: Option<u8>,
    uncertain: bool,
    lamps: u8,
    flash: u8,
    dtcs: Arc<[Dtc]>,
}

#[derive(Clone, Debug)]
enum Event {
    List {
        source: u8,
        kind: Kind,
        first: Provenance,
        last: Provenance,
        evidence: Evidence,
    },
    InvalidList {
        source: u8,
        kind: Kind,
        first: Provenance,
        last: Provenance,
    },
    Loss {
        through: u64,
    },
    Malformed {
        sequence: u64,
    },
}

impl Event {
    fn source(&self) -> Option<u8> {
        match self {
            Self::List { source, .. } | Self::InvalidList { source, .. } => Some(*source),
            Self::Loss { .. } | Self::Malformed { .. } => None,
        }
    }

    fn kind(&self) -> Option<Kind> {
        match self {
            Self::List { kind, .. } | Self::InvalidList { kind, .. } => Some(*kind),
            Self::Loss { .. } | Self::Malformed { .. } => None,
        }
    }

    fn sequence(&self) -> u64 {
        match self {
            Self::List { last, .. } | Self::InvalidList { last, .. } => last.id.sequence,
            Self::Loss { through } => *through,
            Self::Malformed { sequence } => *sequence,
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::List { evidence, .. } => {
                let quality = if evidence.uncertain {
                    " · uncertain"
                } else {
                    ""
                };
                format!("{} reported DTCs{quality}", evidence.dtcs.len())
            }
            Self::InvalidList { .. } => "Invalid or unsupported diagnostic list".into(),
            Self::Loss { .. } => "Capture loss — continuity broken".into(),
            Self::Malformed { .. } => "Malformed route observation".into(),
        }
    }
}

#[derive(Clone)]
struct Entry {
    id: u64,
    event: Event,
}

/// Immutable display snapshots share the retained entries and DTC arrays.
#[derive(Clone, Default)]
pub(super) struct Timeline {
    entries: VecDeque<Arc<Entry>>,
    next_id: u64,
    evicted: u64,
    repeated: u64,
}

impl Timeline {
    fn push(&mut self, event: Event) {
        if self.entries.len() == CAPACITY {
            self.entries.pop_front();
            self.evicted = self.evicted.saturating_add(1);
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.entries.push_back(Arc::new(Entry { id, event }));
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Worker-only exact comparison state, limited to two lists per legal SA.
/// The history is not used to reconstruct state after an evidence boundary.
#[derive(Default)]
pub(super) struct Journal {
    previous: BTreeMap<(u8, Kind), Evidence>,
}

impl Journal {
    pub(super) fn observe(
        &mut self,
        timeline: &mut Timeline,
        message: &Message<'_>,
        monitor: &Monitor,
    ) -> bool {
        let kind = match message.pgn.raw() {
            0xfeca => Kind::Dm1,
            0xfecb => Kind::Dm2,
            _ => return false,
        };
        let key = (message.source, kind);
        let snapshot = monitor
            .diagnostics()
            .ecu(message.source)
            .and_then(|ecu| match kind {
                Kind::Dm1 => ecu.active.as_ref(),
                Kind::Dm2 => ecu.previously_active.as_ref(),
            })
            .filter(|snapshot| snapshot.last.id == message.last.id);
        let Some(snapshot) = snapshot else {
            self.previous.remove(&key);
            timeline.push(Event::InvalidList {
                source: message.source,
                kind,
                first: message.first,
                last: message.last,
            });
            return true;
        };
        if let Some(previous) = self.previous.get(&key) {
            if previous.name == snapshot.name
                && previous.destination == snapshot.destination
                && previous.uncertain == snapshot.uncertain
                && previous.lamps == snapshot.lamps
                && previous.flash == snapshot.flash
                && previous.dtcs.as_ref() == snapshot.dtcs()
            {
                timeline.repeated = timeline.repeated.saturating_add(1);
                return false;
            }
        }
        let evidence = Evidence {
            name: snapshot.name,
            destination: snapshot.destination,
            uncertain: snapshot.uncertain,
            lamps: snapshot.lamps,
            flash: snapshot.flash,
            dtcs: Arc::from(snapshot.dtcs()),
        };
        self.previous.insert(key, evidence.clone());
        timeline.push(Event::List {
            source: message.source,
            kind,
            first: snapshot.first,
            last: snapshot.last,
            evidence,
        });
        true
    }

    pub(super) fn loss(&mut self, timeline: &mut Timeline, sequence: u64) {
        self.previous.clear();
        timeline.push(Event::Loss { through: sequence });
    }

    pub(super) fn malformed(&mut self, timeline: &mut Timeline, sequence: u64) {
        self.previous.clear();
        timeline.push(Event::Malformed { sequence });
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Filter {
    #[default]
    All,
    Dm1,
    Dm2,
    Boundaries,
}

#[derive(Default)]
pub(super) struct Preferences {
    filter: Filter,
    source: String,
    selected: Option<u64>,
}

fn matches(event: &Event, filter: Filter, address: Option<u8>) -> bool {
    let kind = event.kind();
    let allowed = match filter {
        Filter::All => true,
        Filter::Dm1 => kind == Some(Kind::Dm1),
        Filter::Dm2 => kind == Some(Kind::Dm2),
        Filter::Boundaries => kind.is_none() || matches!(event, Event::InvalidList { .. }),
    };
    allowed && (event.source().is_none() || address.is_none_or(|sa| event.source() == Some(sa)))
}

impl Preferences {
    pub(super) fn clear_selection(&mut self) {
        self.selected = None;
    }

    pub(super) fn render(&mut self, ui: &mut egui::Ui, timeline: &Timeline, running: bool) {
        ui.heading("Diagnostic history");
        ui.small("Observed list changes only; identical reports are counted, not retained as new rows. No inferred fault clear or complete log.");
        ui.horizontal_wrapped(|ui| {
            let invalid = !self.source.trim().is_empty()
                && !matches!(self.source.trim().parse::<u8>(), Ok(value) if value < 254);
            ds::text_field(
                ui,
                "Source address",
                egui::TextEdit::singleline(&mut self.source)
                    .hint_text("All")
                    .char_limit(3)
                    .desired_width(52.0),
                invalid,
            );
            ui.selectable_value(&mut self.filter, Filter::All, "All");
            ui.selectable_value(&mut self.filter, Filter::Dm1, "DM1");
            ui.selectable_value(&mut self.filter, Filter::Dm2, "DM2");
            ui.selectable_value(&mut self.filter, Filter::Boundaries, "Invalid / loss");
        });
        ui.small(format!(
            "{} retained / {CAPACITY} · {} older entries evicted · {} identical reports",
            timeline.entries.len(),
            timeline.evicted,
            timeline.repeated
        ));
        let address = if self.source.trim().is_empty() {
            None
        } else if let Ok(address) = self.source.trim().parse::<u8>() {
            if address >= 254 {
                ds::status(
                    ui,
                    StatusKind::Error,
                    "Enter a source address from 0 to 253.",
                );
                return;
            }
            Some(address)
        } else {
            ds::status(
                ui,
                StatusKind::Error,
                "Enter a decimal source address from 0 to 253.",
            );
            return;
        };
        let rows: Vec<_> = timeline
            .entries
            .iter()
            .rev()
            .filter(|entry| matches(&entry.event, self.filter, address))
            .collect();
        if rows.is_empty() {
            ui.label(if timeline.entries.is_empty() {
                if running {
                    "Waiting for diagnostic observations."
                } else {
                    "Connect to a measurement to inspect diagnostic history."
                }
            } else {
                "No observations match the filter."
            });
        }
        let row_height = ds::table_row_content_height(ui);
        egui::ScrollArea::vertical()
            .id_salt("j1939-history")
            .max_height(240.0)
            .show_rows(ui, row_height, rows.len(), |ui, range| {
                for entry in &rows[range] {
                    let event = &entry.event;
                    let kind = event.kind().map_or("Capture", Kind::label);
                    let source = event
                        .source()
                        .map_or_else(|| "—".into(), |sa| sa.to_string());
                    let label = format!(
                        "{} · {kind} · SA {source} · {}",
                        event.sequence(),
                        event.summary()
                    );
                    if ui
                        .selectable_label(self.selected == Some(entry.id), label)
                        .clicked()
                    {
                        self.selected = Some(entry.id);
                    }
                }
            });
        let Some(selected) = self.selected else {
            ui.small("Select an observation to inspect its evidence.");
            return;
        };
        if let Some(entry) = timeline.entries.iter().find(|entry| entry.id == selected) {
            ui.separator();
            detail(ui, &entry.event);
        } else {
            self.selected = None;
            ui.label("Selected observation was evicted from the bounded history.");
        }
    }
}

fn detail(ui: &mut egui::Ui, event: &Event) {
    ui.strong(event.summary());
    match event {
        Event::List {
            source,
            kind,
            first,
            last,
            evidence,
        } => {
            ui.label(format!(
                "{} · SA {} · events {}–{}",
                kind.label(),
                source,
                first.id.sequence,
                last.id.sequence
            ));
            ui.label(format!(
                "NAME {} · lamp 0x{:02X} · flash 0x{:02X}",
                evidence
                    .name
                    .map_or_else(|| "Unknown".into(), |name| format!("0x{:016X}", name.0)),
                evidence.lamps,
                evidence.flash
            ));
            ui.small(format!("Original capture clock: {:?}", last.timestamp));
            if ui
                .add(icon_button(ToolbarIcon::Copy, "Copy observation as TSV"))
                .clicked()
            {
                use std::fmt::Write as _;
                let mut text = format!(
                    "Type\tSA\tFirst event\tLast event\tUncertain\n{}\t{}\t{}\t{}\t{}\nSPN\tFMI\tOccurrence\n",
                    kind.label(),
                    source,
                    first.id.sequence,
                    last.id.sequence,
                    evidence.uncertain
                );
                for dtc in evidence.dtcs.iter() {
                    let count = dtc
                        .occurrence_count
                        .map_or_else(|| "N/A".into(), |n| n.to_string());
                    let _ = writeln!(text, "{}\t{}\t{count}", dtc.spn, dtc.fmi);
                }
                ui.ctx().copy_text(text);
            }
            egui::ScrollArea::vertical()
                .id_salt("j1939-history-dtcs")
                .max_height(180.0)
                .show_rows(ui, 20.0, evidence.dtcs.len(), |ui, range| {
                    for dtc in &evidence.dtcs[range] {
                        ui.monospace(format!(
                            "SPN {} · FMI {} · occurrence {}",
                            dtc.spn,
                            dtc.fmi,
                            dtc.occurrence_count
                                .map_or_else(|| "N/A".into(), |n| n.to_string())
                        ));
                    }
                });
        }
        Event::InvalidList { first, last, .. } => {
            ui.label(format!(
                "Events {}–{}; no valid list inferred.",
                first.id.sequence, last.id.sequence
            ));
        }
        Event::Loss { through } => {
            ui.label(format!("Continuity fenced through source event {through}. Subsequent lists are new observations, not inferred transitions."));
        }
        Event::Malformed { sequence } => {
            ui.label(format!(
                "Source event {sequence} could not be decoded. Comparison baseline cleared."
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_ui::j1939::tests::event;
    use canexus_core::{
        event::ChannelId,
        protocol_plugin::j1939::{Config, Outcome},
        SourceId,
    };
    use std::time::Duration;

    fn monitor() -> Monitor {
        Monitor::new(Config {
            source: SourceId::new(1),
            channel: ChannelId::new(0),
            max_transfers: 2,
        })
        .unwrap()
    }

    fn observe(
        journal: &mut Journal,
        history: &mut Timeline,
        monitor: &mut Monitor,
        sequence: u64,
        id: u32,
        data: &[u8],
    ) {
        let frame = event(sequence, id, data);
        let Outcome::Message(message) = monitor
            .observe(&frame, Duration::from_millis(sequence))
            .unwrap()
        else {
            panic!("expected message");
        };
        journal.observe(history, &message, monitor);
    }

    #[test]
    fn exact_repeats_are_suppressed_but_dm2_and_loss_are_independent() {
        let mut monitor = monitor();
        let mut journal = Journal::default();
        let mut history = Timeline::default();
        let data = [0, 0xff, 1, 0, 3, 1, 0xff, 0xff];
        observe(
            &mut journal,
            &mut history,
            &mut monitor,
            1,
            0x18feca01,
            &data,
        );
        observe(
            &mut journal,
            &mut history,
            &mut monitor,
            2,
            0x18feca01,
            &data,
        );
        observe(
            &mut journal,
            &mut history,
            &mut monitor,
            3,
            0x18fecb01,
            &data,
        );
        assert_eq!(history.len(), 2);
        assert_eq!(history.repeated, 1);
        monitor.note_loss_through(4);
        journal.loss(&mut history, 4);
        observe(
            &mut journal,
            &mut history,
            &mut monitor,
            5,
            0x18feca01,
            &data,
        );
        assert_eq!(history.len(), 4);
        assert!(matches!(
            history.entries[2].event,
            Event::Loss { through: 4 }
        ));
        assert_eq!(history.entries[3].event.sequence(), 5);
    }

    #[test]
    fn changed_occurrence_empty_and_invalid_lists_are_not_inferred_clears() {
        let mut monitor = monitor();
        let mut journal = Journal::default();
        let mut history = Timeline::default();
        for (sequence, data) in [
            (1, [0, 0xff, 1, 0, 3, 1, 0xff, 0xff]),
            (2, [0, 0xff, 1, 0, 3, 2, 0xff, 0xff]),
            (3, [0, 0xff, 1, 0, 3, 0x80, 0xff, 0xff]),
            (4, [0, 0xff, 0, 0, 0, 0, 0xff, 0xff]),
        ] {
            observe(
                &mut journal,
                &mut history,
                &mut monitor,
                sequence,
                0x18feca01,
                &data,
            );
        }
        assert_eq!(history.len(), 4);
        assert!(matches!(
            history.entries[2].event,
            Event::InvalidList { .. }
        ));
        let Event::List { evidence, .. } = &history.entries[3].event else {
            panic!("expected explicit empty list");
        };
        assert!(evidence.dtcs.is_empty());
    }

    #[test]
    fn bounded_history_shares_snapshots_and_reports_evictions() {
        let mut history = Timeline::default();
        let mut journal = Journal::default();
        for sequence in 0..CAPACITY as u64 {
            journal.malformed(&mut history, sequence);
        }
        let snapshot = history.clone();
        assert!(Arc::ptr_eq(&snapshot.entries[1], &history.entries[1]));
        journal.loss(&mut history, CAPACITY as u64);
        assert_eq!(history.len(), CAPACITY);
        assert_eq!(history.evicted, 1);
        assert_eq!(history.entries[0].event.sequence(), 1);
        assert_eq!(snapshot.entries[0].event.sequence(), 0);
        assert!(matches(
            &history.entries[CAPACITY - 1].event,
            Filter::Boundaries,
            Some(7)
        ));
    }
}
