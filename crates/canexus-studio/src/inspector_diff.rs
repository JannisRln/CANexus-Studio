//! Comparison of a frame with a reference frame of the same message: a
//! section of the Inspector and the widget Frame Difference (REQ-TRACE-055).

use canexus_core::{can::CanFrame, event::Observed};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use crate::{
    capture::Snapshot,
    dbc_library::DbcSlot,
    plot::format_value,
    toolbar_icons::{icon_button, ToolbarIcon},
    trace_format::{format_seconds, ViewContext},
    trace_projection::same_identity,
    trace_signals::{decode_frame, FrameSignals, SignalEntry, MAX_INSPECTOR_SIGNALS},
    Panel, Trace,
};

const NONE: &str = "—";

/// A changed byte, including additions or removals when the payload length changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ByteChange {
    index: usize,
    before: Option<u8>,
    after: Option<u8>,
}

fn byte_changes(before: &[u8], after: &[u8]) -> Vec<ByteChange> {
    (0..before.len().max(after.len()))
        .filter_map(|index| {
            let before = before.get(index).copied();
            let after = after.get(index).copied();
            (before != after).then_some(ByteChange {
                index,
                before,
                after,
            })
        })
        .collect()
}

fn byte_label(byte: Option<u8>) -> String {
    byte.map_or_else(|| NONE.to_owned(), |value| format!("{value:02X}"))
}

fn difference(before: f64, after: f64) -> Option<f64> {
    let delta = after - before;
    (before.is_finite() && after.is_finite() && delta.is_finite()).then_some(delta)
}

/// One signal of both frames.
#[derive(Debug, PartialEq)]
struct SignalRow {
    name: String,
    unit: String,
    /// Value in the reference and in the frame, or why there is none.
    values: [Result<String, String>; 2],
    difference: Option<f64>,
    changed: bool,
}

/// The signals of both frames in the order of the message. Signals that only
/// the reference has, as with multiplexing, come last.
fn signal_rows(before: &[SignalEntry], after: &[SignalEntry]) -> Vec<SignalRow> {
    let find = |entries: &[SignalEntry], name: &str| {
        let position = entries.iter().position(|entry| entry.name == name);
        position.and_then(|index| entries.get(index).cloned())
    };
    let gone = before
        .iter()
        .filter(|entry| find(after, &entry.name).is_none());
    let mut rows = Vec::with_capacity(after.len());
    for entry in after.iter().chain(gone) {
        let both = [find(before, &entry.name), find(after, &entry.name)];
        let text = |entry: &Option<SignalEntry>| match entry {
            None => Err("Not in this frame".to_owned()),
            Some(entry) => match &entry.outcome {
                Err(error) => Err(error.clone()),
                Ok(value) => Ok(match &value.label {
                    Some(label) => format!("{} ({label})", value.physical),
                    None => value.physical.clone(),
                }),
            },
        };
        let value = |entry: &Option<SignalEntry>| {
            let value = entry.as_ref()?.outcome.as_ref().ok()?;
            Some((value.numeric, value.raw.clone()))
        };
        let numbers = [value(&both[0]), value(&both[1])];
        let raw = |index: usize| numbers[index].as_ref().map(|(_, raw)| raw);
        rows.push(SignalRow {
            name: entry.name.clone(),
            unit: entry.unit.clone(),
            values: [text(&both[0]), text(&both[1])],
            difference: match &numbers {
                [Some((before, _)), Some((after, _))] => difference(*before, *after),
                _ => None,
            },
            changed: raw(0) != raw(1) || both[0].is_none() != both[1].is_none(),
        });
    }
    rows
}

/// Buttons to set and clear the reference of a Trace.
fn reference_buttons(
    ui: &mut egui::Ui,
    reference: &mut Option<Observed<CanFrame>>,
    event: Option<&Observed<CanFrame>>,
) {
    let set = icon_button(ToolbarIcon::Pin, "Set comparison reference");
    if ui
        .add_enabled(event.is_some(), set)
        .on_hover_text("Compare other frames of this message with the selected one")
        .clicked()
    {
        *reference = event.copied();
    }
    if reference.is_some()
        && ui
            .add(icon_button(ToolbarIcon::Close, "Clear reference"))
            .clicked()
    {
        *reference = None;
    }
}

/// Section of the Inspector.
pub(crate) fn show(
    ui: &mut egui::Ui,
    reference: &mut Option<Observed<CanFrame>>,
    event: &Observed<CanFrame>,
    view: &ViewContext<'_>,
) {
    ui.horizontal_wrapped(|ui| reference_buttons(ui, reference, Some(event)));
    let Some(before) = reference.as_ref() else {
        return;
    };
    egui::CollapsingHeader::new("Difference from the reference")
        .default_open(true)
        .show(ui, |ui| {
            // The Inspector itself scrolls up and down.
            egui::ScrollArea::horizontal()
                .id_salt("frame-difference")
                .show(ui, |ui| comparison(ui, before, event, view, true));
        });
}

/// Body of the widget Frame Difference for the Trace it follows.
pub(crate) fn widget(
    ui: &mut egui::Ui,
    source: Panel,
    trace: &mut Trace,
    snapshot: &Snapshot,
    view: &ViewContext<'_>,
    unchanged: &mut bool,
) {
    let event = trace.inspected_frame(snapshot).copied();
    ui.horizontal_wrapped(|ui| {
        reference_buttons(ui, &mut trace.diff_reference, event.as_ref());
        ds::checkbox(ui, unchanged, "Show unchanged")
            .on_hover_text("Also show bytes and signals that are the same in both frames");
        for (frame, label) in [
            (trace.diff_reference, "Show reference in Trace"),
            (event, "Show frame in Trace"),
        ] {
            let Some(frame) = frame else { continue };
            if ds::button(ui, ButtonKind::Quiet, label, true).clicked() {
                trace.show_source_sequence(source, frame.id.sequence);
            }
        }
    });
    match (trace.diff_reference, event) {
        (None, _) => {
            ds::empty_state(
                ui,
                "Select a frame in the Trace and set it as comparison reference.",
            );
        }
        (Some(_), None) => {
            ds::empty_state(ui, "Select a frame of the same message to compare it.");
        }
        (Some(before), Some(event)) => {
            egui::ScrollArea::both()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    comparison(ui, &before, &event, view, !*unchanged);
                });
        }
    }
}

/// Text of a changed value: bold as well, not to depend on the color.
fn emphasized(ui: &egui::Ui, text: impl Into<String>, changed: bool) -> egui::RichText {
    let text = egui::RichText::new(text).monospace();
    if changed {
        text.strong()
            .color(StatusKind::Warning.foreground(ui.visuals()))
    } else {
        text
    }
}

/// No comparison across sources, channels, formats or messages.
fn comparison(
    ui: &mut egui::Ui,
    before: &Observed<CanFrame>,
    after: &Observed<CanFrame>,
    view: &ViewContext<'_>,
    changes_only: bool,
) {
    frames(ui, before, after, view);
    if !same_identity(before, after) {
        ds::status(
            ui,
            StatusKind::Neutral,
            "The reference has another source, channel, message, direction or format.",
        );
        return;
    }
    bytes(ui, before.value.data(), after.value.data(), changes_only);
    signals(ui, before, after, view.dbc, changes_only);
}

/// What is compared: sequence and time of both frames.
fn frames(
    ui: &mut egui::Ui,
    before: &Observed<CanFrame>,
    after: &Observed<CanFrame>,
    view: &ViewContext<'_>,
) {
    let times = [before, after].map(|event| view.relative_ns(&event.timestamp));
    let comparable = before.timestamp.domain == after.timestamp.domain && times.iter().all(|t| t.1);
    ds::table(ui, "difference-frames", false, |ui| {
        for (name, event, time) in [
            ("Reference", before, times[0]),
            ("Selected", after, times[1]),
        ] {
            ui.label(name);
            ui.monospace(format!("#{}", event.id.sequence));
            ui.monospace(format!("{} s", format_seconds(time.0, 6)));
            ui.end_row();
        }
        if comparable {
            ui.label("Time between");
            ui.label("");
            ui.monospace(format!("{} s", format_seconds(times[1].0 - times[0].0, 6)));
            ui.end_row();
        }
    });
}

/// Both payloads below each other, in rows that fit.
fn bytes(ui: &mut egui::Ui, before: &[u8], after: &[u8], changes_only: bool) {
    let changes = byte_changes(before, after);
    ui.separator();
    ui.strong(match changes.len() {
        0 => "Payload unchanged".to_owned(),
        1 => "1 byte changed".to_owned(),
        count => format!("{count} bytes changed"),
    });
    let length = before.len().max(after.len());
    let per_row = if ui.available_width() > 620.0 { 16 } else { 8 };
    for start in (0..length).step_by(per_row) {
        let row = start..(start + per_row).min(length);
        if changes_only && !changes.iter().any(|change| row.contains(&change.index)) {
            continue;
        }
        ds::table(ui, ("difference-bytes", start), false, |ui| {
            ds::table_header(ui, "Byte");
            for index in row.clone() {
                ds::table_header(ui, &index.to_string());
            }
            ui.end_row();
            for (name, data) in [("Reference", before), ("Selected", after)] {
                ui.label(name);
                for index in row.clone() {
                    let changed = changes.iter().any(|change| change.index == index);
                    let byte = byte_label(data.get(index).copied());
                    ui.label(emphasized(ui, byte, changed));
                }
                ui.end_row();
            }
        });
    }
}

fn signals(
    ui: &mut egui::Ui,
    before: &Observed<CanFrame>,
    after: &Observed<CanFrame>,
    dbc: &[DbcSlot],
    changes_only: bool,
) {
    ui.separator();
    let decoded = [before, after].map(|event| decode_frame(dbc, event, MAX_INSPECTOR_SIGNALS));
    let [FrameSignals::Matched {
        entries: old,
        truncated: old_rest,
        frame_error: old_error,
        ..
    }, FrameSignals::Matched {
        message,
        origin,
        entries: new,
        truncated: new_rest,
        frame_error: new_error,
    }] = &decoded
    else {
        ui.label("No enabled DBC defines this message.");
        return;
    };
    if let Some(error) = old_error.as_ref().or(new_error.as_ref()) {
        ui.label(format!("Signals cannot be compared: {error}"));
        return;
    }
    let rows = signal_rows(old, new);
    let changed = rows.iter().filter(|row| row.changed).count();
    ui.strong(format!(
        "{message}: {changed} of {} signals changed",
        rows.len()
    ))
    .on_hover_text(origin);
    let shown = || rows.iter().filter(|row| row.changed || !changes_only);
    if shown().next().is_some() {
        ds::table(ui, "difference-signals", true, |ui| {
            for title in ["Signal", "Reference", "Selected", "Difference", "Unit"] {
                ds::table_header(ui, title);
            }
            ui.end_row();
            for row in shown() {
                ui.label(&row.name);
                for value in &row.values {
                    match value {
                        Ok(value) => {
                            let text = emphasized(ui, value, row.changed);
                            ds::table_right(ui, |ui| ui.label(text));
                        }
                        Err(reason) => {
                            ds::table_number(ui, NONE).on_hover_text(reason);
                        }
                    }
                }
                let sign = |delta: f64| if delta > 0.0 { "+" } else { "" };
                let delta = row.difference.map_or_else(
                    || NONE.to_owned(),
                    |delta| format!("{}{}", sign(delta), format_value(delta)),
                );
                ds::table_number(ui, delta);
                ui.label(&row.unit);
                ui.end_row();
            }
        });
    }
    if *old_rest > 0 || *new_rest > 0 {
        ui.label(format!(
            "Only the first {MAX_INSPECTOR_SIGNALS} signals of each frame are compared."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::dbc::signal::{DbcByteOrder, DbcSignalLayout, DbcSignedness};

    #[test]
    fn compares_changed_added_removed_and_equal_payload_bytes() {
        assert_eq!(
            byte_changes(&[1, 2, 3], &[1, 9]),
            vec![
                ByteChange {
                    index: 1,
                    before: Some(2),
                    after: Some(9),
                },
                ByteChange {
                    index: 2,
                    before: Some(3),
                    after: None,
                },
            ]
        );
        assert_eq!(
            byte_changes(&[], &[0]),
            vec![ByteChange {
                index: 0,
                before: None,
                after: Some(0),
            }]
        );
        assert!(byte_changes(&[0, 255], &[0, 255]).is_empty());
    }

    #[test]
    fn physical_difference_preserves_sign_and_rejects_nonfinite_results() {
        assert_eq!(difference(12.5, 10.0), Some(-2.5));
        assert_eq!(difference(1.0, 1.0), Some(0.0));
        assert_eq!(difference(f64::NAN, 1.0), None);
        assert_eq!(difference(-f64::MAX, f64::MAX), None);
    }

    fn entry(name: &str, value: Option<(f64, Option<&str>)>) -> SignalEntry {
        let outcome = value.map(|(numeric, label)| crate::trace_signals::SignalValue {
            physical: numeric.to_string(),
            numeric,
            raw: numeric.to_string(),
            raw_hex: String::new(),
            label: label.map(str::to_owned),
        });
        SignalEntry {
            name: name.into(),
            unit: "V".into(),
            layout: DbcSignalLayout::new(0, 8, DbcByteOrder::Intel, DbcSignedness::Unsigned)
                .unwrap(),
            outcome: outcome.ok_or_else(|| "payload too short".to_owned()),
        }
    }

    #[test]
    fn signals_of_both_frames_are_compared_by_name() {
        let before = [
            entry("Gear", Some((1.0, Some("First")))),
            entry("Speed", Some((10.0, None))),
            entry("Old", Some((3.0, None))),
            entry("Short", None),
        ];
        let after = [
            entry("Speed", Some((12.5, None))),
            entry("Gear", Some((1.0, Some("First")))),
            entry("New", Some((4.0, None))),
            entry("Short", None),
        ];
        let rows = signal_rows(&before, &after);
        let names: Vec<_> = rows.iter().map(|row| (&*row.name, row.changed)).collect();
        let expected = [
            ("Speed", true),
            ("Gear", false),
            ("New", true),
            ("Short", false),
            ("Old", true),
        ];
        assert_eq!(names, expected);
        assert_eq!(rows[0].difference, Some(2.5));
        assert_eq!(rows[1].values[1], Ok("1 (First)".to_owned()));
        assert_eq!(rows[2].values[0], Err("Not in this frame".to_owned()));
        assert_eq!(rows[3].values[1], Err("payload too short".to_owned()));
        assert_eq!(
            (&rows[4].values[0], rows[4].difference),
            (&Ok("3".to_owned()), None)
        );
    }
}
