//! Presentation-only state for the built-in passive J1939 workbench.

use super::{List, Row, View};
use canexus_core::protocol_plugin::j1939::{Claim, Dtc, Message};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;
use std::collections::BTreeMap;

const MAX_TRAFFIC_KEYS: usize = 512;
const PREVIEW_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct TrafficKey {
    pgn: u32,
    source: u8,
    destination: Option<u8>,
}

#[derive(Clone)]
struct TrafficEntry {
    count: u64,
    first_sequence: u64,
    last_sequence: u64,
    length: usize,
    preview: [u8; PREVIEW_BYTES],
    priority: Option<u8>,
}

/// A bounded aggregate, not a second capture history.
#[derive(Clone, Default)]
pub(super) struct Traffic {
    entries: BTreeMap<TrafficKey, TrafficEntry>,
    omitted: u64,
}

impl Traffic {
    pub(super) fn observe(&mut self, message: &Message<'_>) {
        let key = TrafficKey {
            pgn: message.pgn.raw(),
            source: message.source,
            destination: message.destination,
        };
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_TRAFFIC_KEYS {
            self.omitted = self.omitted.saturating_add(1);
            return;
        }
        let entry = self.entries.entry(key).or_insert(TrafficEntry {
            count: 0,
            first_sequence: message.first.id.sequence,
            last_sequence: 0,
            length: 0,
            preview: [0; PREVIEW_BYTES],
            priority: None,
        });
        entry.count = entry.count.saturating_add(1);
        entry.last_sequence = message.last.id.sequence;
        entry.priority = message.priority;
        entry.length = message.payload.len();
        let count = entry.length.min(PREVIEW_BYTES);
        entry.preview[..count].copy_from_slice(&message.payload[..count]);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Page {
    #[default]
    Diagnostics,
    Traffic,
    Timeline,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum EcuFilter {
    #[default]
    All,
    Active,
    Uncertain,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Detail {
    #[default]
    Active,
    Previous,
    Identity,
}

#[derive(Default)]
pub(super) struct Preferences {
    page: Page,
    filter: EcuFilter,
    detail: Detail,
    selected: Option<u8>,
    ecu_query: String,
    dtc_query: String,
    traffic_query: String,
    traffic_latest: bool,
    timeline: super::timeline::Preferences,
}

fn uncertain(row: &Row) -> bool {
    row.claim
        .is_some_and(|claim| claim.uncertain || claim.contested)
        || row.active.as_ref().is_some_and(|list| list.uncertain)
        || row.previous.as_ref().is_some_and(|list| list.uncertain)
}

fn active(row: &Row) -> bool {
    row.active
        .as_ref()
        .is_some_and(|list| !list.dtcs.is_empty())
}

fn claim_label(claim: Option<Claim>) -> &'static str {
    match claim {
        Some(claim) if claim.contested && claim.uncertain => "Conflict / uncertain",
        Some(claim) if claim.contested => "Conflict",
        Some(claim) if claim.uncertain => "Uncertain",
        Some(_) => "Observed",
        None => "No claim",
    }
}

fn name_text(name: Option<canexus_core::protocol_plugin::j1939::Name>) -> String {
    name.map_or_else(|| "Unknown".into(), |name| format!("0x{:016X}", name.0))
}

fn number_matches(value: u64, query: &str) -> bool {
    if let Some(hex) = query.strip_prefix("0x") {
        u64::from_str_radix(hex, 16).ok() == Some(value)
    } else {
        value.to_string().contains(query)
    }
}

fn ecu_matches(address: u8, row: &Row, filter: EcuFilter, query: &str) -> bool {
    let allowed = match filter {
        EcuFilter::All => true,
        EcuFilter::Active => active(row),
        EcuFilter::Uncertain => uncertain(row),
    };
    allowed
        && (query.is_empty()
            || number_matches(u64::from(address), query)
            || row.claim.is_some_and(|claim| {
                name_text(Some(claim.name))
                    .to_ascii_lowercase()
                    .contains(query)
            }))
}

fn dtc_matches(dtc: &Dtc, query: &str) -> bool {
    query.is_empty()
        || number_matches(u64::from(dtc.spn), query)
        || number_matches(u64::from(dtc.fmi), query)
}

fn traffic_matches(key: TrafficKey, query: &str) -> bool {
    query.is_empty()
        || number_matches(u64::from(key.pgn), query)
        || number_matches(u64::from(key.source), query)
        || key
            .destination
            .is_some_and(|address| number_matches(u64::from(address), query))
}

fn lamp_fields(lamps: u8, flash: u8, shift: u8) -> (&'static str, &'static str) {
    let status = match (lamps >> shift) & 3 {
        0 => "Off",
        1 => "On",
        2 => "Error",
        _ => "Unavailable",
    };
    let flashing = match (flash >> shift) & 3 {
        0 => "Slow (1 Hz)",
        1 => "Fast (2 Hz)",
        2 => "Reserved",
        _ => "Unavailable / no flash",
    };
    (status, flashing)
}

fn list_count(list: Option<&List>) -> String {
    list.map_or_else(
        || "—".into(),
        |list| {
            if list.uncertain {
                format!("{} ?", list.dtcs.len())
            } else {
                list.dtcs.len().to_string()
            }
        },
    )
}

fn search(ui: &mut egui::Ui, query: &mut String, hint: &str) {
    ui.horizontal_wrapped(|ui| {
        ds::text_field(
            ui,
            "Filter",
            egui::TextEdit::singleline(query)
                .hint_text(hint)
                .char_limit(64)
                .desired_width(220.0),
            false,
        );
        if ds::button(ui, ButtonKind::Quiet, "Clear", !query.is_empty()).clicked() {
            query.clear();
        }
    });
}

impl Preferences {
    pub(super) fn clear_selection(&mut self) {
        self.selected = None;
        self.timeline.clear_selection();
    }

    pub(super) fn render(&mut self, ui: &mut egui::Ui, view: &View, running: bool) {
        let active_count = view.rows.values().filter(|row| active(row)).count();
        let uncertain_count = view.rows.values().filter(|row| uncertain(row)).count();
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("{} observed ECUs", view.rows.len()));
            ui.separator();
            ui.strong(format!("{active_count} with active DTCs"));
            ui.separator();
            ui.label(format!("{uncertain_count} uncertain / contested"));
            ui.separator();
            ui.label(format!("{} PGNs observed", view.messages));
        });
        if view.dropped != 0 || view.gaps != 0 || view.malformed != 0 || view.expired != 0 {
            ds::status(
                ui,
                StatusKind::Warning,
                "Incomplete or invalid capture evidence — inspect capture quality below.",
            );
        }
        ui.collapsing("Capture quality & transport", |ui| {
            ui.label(format!("Malformed: {} · Dropped: {} · Fenced: {} · Gaps: {}", view.malformed, view.dropped, view.fenced, view.gaps));
            ui.label(format!("Pending at last observation: {} · Expired: {}", view.pending, view.expired));
            ui.small("Counts are observations in this subscription, not proof of bus completeness or ECU liveness.");
            if let Some(claim) = view.cannot_claim {
                ui.label(format!("Last Cannot Claim: {} · event {} · {}", name_text(Some(claim.name)), claim.observation.id.sequence, claim_label(Some(claim))));
            }
        });
        ui.horizontal_wrapped(|ui| {
            for (page, label) in [
                (Page::Diagnostics, "ECUs & diagnostics"),
                (Page::Traffic, "PGN traffic"),
                (Page::Timeline, "Diagnostic history"),
            ] {
                if ds::page_tab(ui, self.page == page, label).clicked() {
                    self.page = page;
                }
            }
        });
        ui.separator();
        match self.page {
            Page::Diagnostics => self.diagnostics(ui, view, running),
            Page::Traffic => self.traffic(ui, view, running),
            Page::Timeline => self.timeline.render(ui, &view.timeline, running),
        }
    }

    fn diagnostics(&mut self, ui: &mut egui::Ui, view: &View, running: bool) {
        if view.rows.is_empty() {
            ui.label(if running {
                "Waiting for Address Claimed, DM1 or DM2 on this route."
            } else {
                "Connect to a measurement to inspect observed ECUs."
            });
            return;
        }
        if ui.available_width() >= 880.0 {
            ui.columns(2, |columns| {
                self.ecu_list(&mut columns[0], view);
                self.details(&mut columns[1], view);
            });
        } else {
            self.ecu_list(ui, view);
            ui.separator();
            self.details(ui, view);
        }
    }

    fn ecu_list(&mut self, ui: &mut egui::Ui, view: &View) {
        ui.heading("Network");
        search(ui, &mut self.ecu_query, "Address or NAME (decimal / 0x)");
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.filter, EcuFilter::All, "All");
            ui.selectable_value(&mut self.filter, EcuFilter::Active, "Active DTCs");
            ui.selectable_value(&mut self.filter, EcuFilter::Uncertain, "Uncertain");
        });
        let query = self.ecu_query.trim().to_ascii_lowercase();
        let rows: Vec<_> = view
            .rows
            .iter()
            .filter(|(address, row)| ecu_matches(**address, row, self.filter, &query))
            .collect();
        if self
            .selected
            .is_none_or(|address| !view.rows.contains_key(&address))
        {
            self.selected = rows.first().map(|(address, _)| **address);
        }
        ui.small(format!(
            "{} of {} ECUs · SA in decimal and hex",
            rows.len(),
            view.rows.len()
        ));
        if rows.is_empty() {
            ui.label("No ECUs match this filter.");
        }
        egui::ScrollArea::vertical()
            .id_salt("j1939-ecu-list")
            .max_height(280.0)
            .show(ui, |ui| {
                ds::table(ui, "j1939-ecu-grid-v2", true, |ui| {
                        for label in ["SA", "Claim / evidence", "DM1", "DM2"] {
                            ds::table_header(ui, label);
                        }
                        ui.end_row();
                        for (&address, row) in rows {
                            if ui
                                .selectable_label(
                                    self.selected == Some(address),
                                    format!("{address} / {address:02X}"),
                                )
                                .on_hover_text(name_text(row.claim.map(|claim| claim.name)))
                                .clicked()
                            {
                                self.selected = Some(address);
                            }
                            ui.label(claim_label(row.claim));
                            ui.label(list_count(row.active.as_ref()));
                            ui.label(list_count(row.previous.as_ref()));
                            ui.end_row();
                        }
                    });
            });
        ui.small("— not observed · ? uncertain list");
        if self.selected.is_some_and(|address| {
            view.rows
                .get(&address)
                .is_some_and(|row| !ecu_matches(address, row, self.filter, &query))
        }) {
            ui.small("Selected ECU is hidden by the current filter.");
        }
    }

    fn details(&mut self, ui: &mut egui::Ui, view: &View) {
        let Some(address) = self.selected else {
            ui.label("Select an ECU.");
            return;
        };
        let Some(row) = view.rows.get(&address) else {
            return;
        };
        ui.heading(format!("ECU {address} (0x{address:02X})"));
        ui.horizontal_wrapped(|ui| {
            ui.monospace(name_text(row.claim.map(|claim| claim.name)));
            if let Some(claim) = row.claim {
                if ds::button(ui, ButtonKind::Secondary, "Copy NAME", true).clicked() {
                    ui.ctx().copy_text(name_text(Some(claim.name)));
                }
            }
        });
        ui.label(claim_label(row.claim));
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut self.detail,
                Detail::Active,
                format!("DM1 · {}", list_count(row.active.as_ref())),
            );
            ui.selectable_value(
                &mut self.detail,
                Detail::Previous,
                format!("DM2 · {}", list_count(row.previous.as_ref())),
            );
            ui.selectable_value(&mut self.detail, Detail::Identity, "NAME");
        });
        match self.detail {
            Detail::Active => self.diagnostics_list(ui, row.active.as_ref(), "Active DTCs (DM1)"),
            Detail::Previous => {
                self.diagnostics_list(ui, row.previous.as_ref(), "Previously active DTCs (DM2)")
            }
            Detail::Identity => identity(ui, row.claim),
        }
    }

    fn diagnostics_list(&mut self, ui: &mut egui::Ui, list: Option<&List>, title: &str) {
        ui.strong(title);
        let Some(list) = list else {
            ui.label("No diagnostic list observed. This does not mean there are no faults.");
            return;
        };
        if list.uncertain {
            ds::status(ui, StatusKind::Warning, "Uncertain evidence");
        } else {
            ds::status(ui, StatusKind::Neutral, "Last observed list");
        }
        ui.small(format!(
            "Event {} · associated NAME {}",
            list.sequence,
            name_text(list.name)
        ));
        ui.collapsing("Reported lamp states", |ui| {
            ui.small(format!(
                "Status 0x{:02X} · flash 0x{:02X}; observed values, not live indicators",
                list.lamps, list.flash
            ));
            ds::table(ui, "j1939-lamp-states", true, |ui| {
                    for label in ["Lamp", "Status", "Flash code"] {
                        ds::table_header(ui, label);
                    }
                    ui.end_row();
                    for (label, shift) in [
                        ("Malfunction (MIL)", 6),
                        ("Red stop (RSL)", 4),
                        ("Amber warning (AWL)", 2),
                        ("Protect (PL)", 0),
                    ] {
                        let (status, flashing) = lamp_fields(list.lamps, list.flash, shift);
                        ui.label(label);
                        ui.strong(status);
                        ui.label(flashing);
                        ui.end_row();
                    }
                });
        });
        if list.dtcs.is_empty() {
            ui.label("Observed list contains no DTCs.");
            return;
        }
        search(ui, &mut self.dtc_query, "Filter SPN / FMI");
        let query = self.dtc_query.trim().to_ascii_lowercase();
        let dtcs: Vec<_> = list
            .dtcs
            .iter()
            .filter(|dtc| dtc_matches(dtc, &query))
            .collect();
        ui.horizontal_wrapped(|ui| {
            ui.small(format!("{} of {} DTCs", dtcs.len(), list.dtcs.len()));
            if ds::button(ui, ButtonKind::Secondary, "Copy filtered DTCs", !dtcs.is_empty()).clicked()
            {
                let mut text = String::from("SPN\tFMI\tOccurrence\n");
                for dtc in &dtcs {
                    use std::fmt::Write as _;
                    let occurrence = dtc
                        .occurrence_count
                        .map_or_else(|| "N/A".into(), |count| count.to_string());
                    let _ = writeln!(text, "{}\t{}\t{}", dtc.spn, dtc.fmi, occurrence);
                }
                ui.ctx().copy_text(text);
            }
        });
        if dtcs.is_empty() {
            ui.label("No DTCs match this filter.");
        }
        ui.horizontal(|ui| {
            ui.add_sized([90.0, 20.0], egui::Label::new("SPN"));
            ui.add_sized([60.0, 20.0], egui::Label::new("FMI"));
            ui.label("Occurrence");
        });
        let row_height = ds::table_row_content_height(ui);
        egui::ScrollArea::vertical()
            .id_salt("j1939-dtc-rows")
            .max_height(300.0)
            .show_rows(ui, row_height, dtcs.len(), |ui, range| {
                for dtc in &dtcs[range] {
                    ui.horizontal(|ui| {
                        ui.add_sized([90.0, row_height], egui::Label::new(dtc.spn.to_string()));
                        ui.add_sized([60.0, row_height], egui::Label::new(dtc.fmi.to_string()));
                        ui.label(
                            dtc.occurrence_count
                                .map_or_else(|| "N/A".into(), |count| count.to_string()),
                        );
                    });
                }
            });
    }

    fn traffic(&mut self, ui: &mut egui::Ui, view: &View, running: bool) {
        ui.heading("Observed parameter groups");
        ui.small("Latest complete payload per PGN / source / destination. Not a raw trace or complete log.");
        search(
            ui,
            &mut self.traffic_query,
            "PGN, source or destination (decimal / 0x)",
        );
        ds::checkbox(ui, &mut self.traffic_latest, "Most recently observed first");
        let query = self.traffic_query.trim().to_ascii_lowercase();
        let mut rows: Vec<_> = view
            .traffic
            .entries
            .iter()
            .filter(|(key, _)| traffic_matches(**key, &query))
            .collect();
        if self.traffic_latest {
            rows.sort_unstable_by_key(|(_, entry)| std::cmp::Reverse(entry.last_sequence));
        }
        ui.small(format!(
            "{} of {} groups · limit {MAX_TRAFFIC_KEYS} · untracked messages {}",
            rows.len(),
            view.traffic.entries.len(),
            view.traffic.omitted
        ));
        if rows.is_empty() {
            ui.label(if view.traffic.entries.is_empty() {
                if running {
                    "Waiting for complete J1939 messages."
                } else {
                    "Connect to a measurement to inspect PGNs."
                }
            } else {
                "No PGNs match this filter."
            });
        }
        if view.dropped != 0 || view.gaps != 0 {
            ds::status(
                ui,
                StatusKind::Warning,
                "Counts and latest payloads may be incomplete after capture loss.",
            );
        }
        const WIDTHS: [f32; 7] = [95.0, 44.0, 44.0, 120.0, 55.0, 120.0, 380.0];
        egui::ScrollArea::horizontal()
            .id_salt("j1939-traffic-horizontal")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    for (width, label) in WIDTHS.into_iter().zip([
                        "PGN (hex)",
                        "SA",
                        "DA",
                        "Count",
                        "Bytes",
                        "Last event",
                        "Payload prefix",
                    ]) {
                        ui.add_sized(
                            [width, 20.0],
                            egui::Label::new(egui::RichText::new(label).strong()),
                        );
                    }
                });
                ui.separator();
                let row_height = ds::table_row_content_height(ui);
                egui::ScrollArea::vertical()
                    .id_salt("j1939-traffic-rows")
                    .max_height(380.0)
                    .show_rows(ui, row_height, rows.len(), |ui, range| {
                        for (key, entry) in &rows[range] {
                            let mut prefix = entry.preview[..entry.length.min(PREVIEW_BYTES)]
                                .iter()
                                .map(|byte| format!("{byte:02X}"))
                                .collect::<Vec<_>>()
                                .join(" ");
                            if entry.length > PREVIEW_BYTES {
                                prefix.push_str(" …");
                            }
                            ui.horizontal(|ui| {
                                let cells = [
                                    format!("0x{:05X}", key.pgn),
                                    key.source.to_string(),
                                    key.destination
                                        .map_or_else(|| "—".into(), |value| value.to_string()),
                                    entry.count.to_string(),
                                    entry.length.to_string(),
                                    entry.last_sequence.to_string(),
                                    prefix,
                                ];
                                for (width, value) in WIDTHS.into_iter().zip(cells) {
                                    ui.add_sized(
                                        [width, row_height],
                                        egui::Label::new(egui::RichText::new(value).monospace()),
                                    )
                                    .on_hover_text(format!(
                                        "First event: {} · latest priority: {:?}",
                                        entry.first_sequence, entry.priority
                                    ));
                                }
                            });
                        }
                    });
            });
    }
}

fn identity(ui: &mut egui::Ui, claim: Option<Claim>) {
    let Some(claim) = claim else {
        ui.label("No address claim observed.");
        return;
    };
    let name = claim.name;
    ui.small(format!(
        "Claim event {} · {}",
        claim.observation.id.sequence,
        claim_label(Some(claim))
    ));
    ds::property_grid(ui, "j1939-name-fields", |ui| {
            for (label, value) in [
                ("Manufacturer code", name.manufacturer_code().to_string()),
                ("Identity number", name.identity_number().to_string()),
                ("Function", name.function().to_string()),
                ("Function instance", name.function_instance().to_string()),
                ("ECU instance", name.ecu_instance().to_string()),
                ("Vehicle system", name.vehicle_system().to_string()),
                (
                    "Vehicle system instance",
                    name.vehicle_system_instance().to_string(),
                ),
                ("Industry group", name.industry_group().to_string()),
                (
                    "Arbitrary address capable",
                    if name.arbitrary_address_capable() {
                        "Yes".into()
                    } else {
                        "No".into()
                    },
                ),
            ] {
                ui.label(label);
                ui.monospace(value);
                ui.end_row();
            }
        });
    ui.small("Numeric NAME fields only; no licensed manufacturer or SPN dictionary is included.");
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, Observed, RawEventId},
        protocol_plugin::j1939::{Config, Monitor, Outcome},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use std::time::Duration;

    #[test]
    fn passive_workbench_renders_all_pages_with_observed_and_missing_data() {
        use canexus_studio::design_system::{self, Density};

        let ctx = egui::Context::default();
        design_system::configure_theme(&ctx);
        let mut preferences = Preferences::default();
        let mut view = View::default();
        view.rows.insert(
            1,
            Row {
                active: Some(List {
                    sequence: 1,
                    name: None,
                    uncertain: true,
                    lamps: 0,
                    flash: 0,
                    dtcs: std::sync::Arc::from([Dtc {
                        spn: 1234,
                        fmi: 5,
                        occurrence_count: None,
                    }]),
                }),
                ..Row::default()
            },
        );
        view.dropped = 1;
        for theme in [
            egui::ThemePreference::System,
            egui::ThemePreference::Light,
            egui::ThemePreference::Dark,
        ] {
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                design_system::configure_density(&ctx, density);
                for scale in [1.0, 1.5, 2.0] {
                    ctx.set_pixels_per_point(scale);
                    for page in [Page::Diagnostics, Page::Traffic, Page::Timeline] {
                        preferences.page = page;
                        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                            preferences.render(ui, &view, false);
                        });
                        output.textures_delta.clear();
                    }
                }
            }
        }
        assert_eq!(view.dropped, 1);
        assert_eq!(view.rows[&1].active.as_ref().unwrap().dtcs[0].spn, 1234);
    }

    #[test]
    fn filters_distinguish_missing_empty_active_and_uncertain_lists() {
        let mut row = Row::default();
        assert!(ecu_matches(10, &row, EcuFilter::All, "0xa"));
        assert!(!ecu_matches(10, &row, EcuFilter::Active, ""));
        row.active = Some(List {
            sequence: 1,
            name: None,
            uncertain: true,
            lamps: 0,
            flash: 0,
            dtcs: std::sync::Arc::from([]),
        });
        assert!(ecu_matches(10, &row, EcuFilter::Uncertain, ""));
        assert_eq!(list_count(row.active.as_ref()), "0 ?");
        row.active.as_mut().unwrap().dtcs = std::sync::Arc::from([Dtc {
            spn: 1234,
            fmi: 5,
            occurrence_count: None,
        }]);
        assert!(ecu_matches(10, &row, EcuFilter::Active, ""));
        assert!(dtc_matches(&row.active.as_ref().unwrap().dtcs[0], "0x4d2"));
        assert!(dtc_matches(&row.active.as_ref().unwrap().dtcs[0], "5"));
        assert!(!dtc_matches(&row.active.as_ref().unwrap().dtcs[0], "999"));
    }

    #[test]
    fn lamp_fields_preserve_all_status_and_flash_codes() {
        let lamps = 0b01_10_11_00;
        let flash = 0b00_01_10_11;
        assert_eq!(lamp_fields(lamps, flash, 6), ("On", "Slow (1 Hz)"));
        assert_eq!(lamp_fields(lamps, flash, 4), ("Error", "Fast (2 Hz)"));
        assert_eq!(lamp_fields(lamps, flash, 2), ("Unavailable", "Reserved"));
        assert_eq!(
            lamp_fields(lamps, flash, 0),
            ("Off", "Unavailable / no flash")
        );
    }

    #[test]
    fn traffic_aggregate_is_bounded_and_existing_keys_keep_updating() {
        let source = SourceId::new(1);
        let channel = ChannelId::new(0);
        let mut monitor = Monitor::new(Config {
            source,
            channel,
            max_transfers: 2,
        })
        .unwrap();
        let mut traffic = Traffic::default();
        for index in 0..=MAX_TRAFFIC_KEYS + 1 {
            let key = if index == MAX_TRAFFIC_KEYS + 1 {
                0
            } else {
                index
            };
            let address = (key % 254) as u32;
            let pgn = 0xf000 + (key / 254) as u32;
            let event = Observed {
                id: RawEventId {
                    source,
                    sequence: index as u64,
                },
                channel,
                direction: EventDirection::Rx,
                timestamp: EventTimestamp::new(
                    index as u64,
                    ClockDomainId::new(1),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                value: CanFrame::new(
                    CanId::extended(0x18000000 | (pgn << 8) | address).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[index as u8],
                )
                .unwrap(),
            };
            let Outcome::Message(message) = monitor
                .observe(&event, Duration::from_millis(index as u64))
                .unwrap()
            else {
                panic!("ordinary PGN");
            };
            traffic.observe(&message);
        }
        assert_eq!(traffic.entries.len(), MAX_TRAFFIC_KEYS);
        assert_eq!(traffic.omitted, 1);
        let entry = &traffic.entries[&TrafficKey {
            pgn: 0xf000,
            source: 0,
            destination: None,
        }];
        assert_eq!(entry.count, 2);
        assert_eq!(entry.first_sequence, 0);
        assert_eq!(entry.last_sequence, MAX_TRAFFIC_KEYS as u64 + 1);
        assert_eq!(entry.preview[0], (MAX_TRAFFIC_KEYS + 1) as u8);
    }
}
