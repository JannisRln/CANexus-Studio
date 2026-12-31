//! Comparison of a frame with a reference frame of the same message: a
//! section of the Inspector and the widget Frame Difference (REQ-TRACE-055).

use canexus_core::{can::CanFrame, event::Observed};
use canexus_plugin_uds::{observer::duration, Exchange};
use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
use eframe::egui;

use crate::{
    capture::Snapshot,
    dbc_library::DbcSlot,
    j1939_frames::group_text,
    j1939_transport::{shown_transfer, Transfer},
    plot::format_value,
    toolbar_icons::{icon_button, ToolbarIcon},
    trace_format::{format_seconds, ViewContext},
    trace_projection::same_identity,
    trace_signals::{
        decode_frame, decode_transfer, FrameSignals, SignalEntry, MAX_INSPECTOR_SIGNALS,
    },
    Panel, Trace,
};

const NONE: &str = "—";
/// Most rows of bytes shown at once; a message can have 1785 bytes.
const MAX_BYTE_ROWS: usize = 64;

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

/// Bits that differ between two bytes, as a mask and in words. `None` if they
/// are equal or one of the frames has no such byte.
fn changed_bits(before: Option<u8>, after: Option<u8>) -> Option<(String, String)> {
    let (before, after) = (before?, after?);
    let mask = before ^ after;
    if mask == 0 {
        return None;
    }
    let bit = |byte: u8, bit: u32| (byte >> bit) & 1;
    let bits = (0..u8::BITS).filter(|&index| bit(mask, index) == 1);
    let lines: Vec<_> = bits
        .map(|index| {
            let (old, new) = (bit(before, index), bit(after, index));
            format!("Bit {index}: {old} → {new}")
        })
        .collect();
    Some((format!("{mask:02X}"), lines.join("\n")))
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
    /// The value on the bus, before factor, offset and value table.
    raw: [Option<String>; 2],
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
            None => Err("Not in this message".to_owned()),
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
        let raw_text = |entry: &Option<SignalEntry>| {
            let value = entry.as_ref()?.outcome.as_ref().ok()?;
            Some(format!("Raw value {} ({})", value.raw, value.raw_hex))
        };
        rows.push(SignalRow {
            raw: [raw_text(&both[0]), raw_text(&both[1])],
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
    let transfers = [before, after].map(|event| shown_transfer(view.dbc, view.transfers, event));
    if let [Some(old), Some(new)] = &transfers {
        if let (Some(from), Some(to)) = (old.payload(), new.payload()) {
            messages(ui, (old, from), (new, to), view.dbc, changes_only);
            return;
        }
    }
    let exchanges = [before, after].map(|event| view.transfers?.uds.exchange(event));
    if let [Some(old), Some(new)] = &exchanges {
        exchange(ui, old, new, changes_only);
        return;
    }
    if !same_identity(before, after) {
        ds::status(
            ui,
            StatusKind::Neutral,
            "The reference has another source, channel, message, direction or format.",
        );
        return;
    }
    if transfers.iter().any(Option::is_some) || exchanges.iter().any(Option::is_some) {
        ui.add(
            egui::Label::new(
                "Only the frames are compared: one of them is not in a complete message.",
            )
            .wrap(),
        );
    }
    bytes(
        ui,
        "Payload",
        before.value.data(),
        after.value.data(),
        changes_only,
    );
    let decoded = [before, after].map(|event| decode_frame(view.dbc, event, MAX_INSPECTOR_SIGNALS));
    signals(ui, &decoded, changes_only);
}

/// Compares the J1939 messages of several frames that both frames belong to,
/// no matter which of their frames is selected.
fn messages(
    ui: &mut egui::Ui,
    (old, before): (&Transfer, &[u8]),
    (new, after): (&Transfer, &[u8]),
    dbc: &[DbcSlot],
    changes_only: bool,
) {
    let title = |transfer: &Transfer| {
        let sender = transfer.sender();
        let group = group_text(dbc, transfer.channel(), transfer.pgn(), sender);
        format!("{group} from 0x{sender:02X}")
    };
    if !old.same_message(new) {
        let text = format!("The reference belongs to another message: {}.", title(old));
        ds::status(ui, StatusKind::Neutral, &text);
        return;
    }
    ui.add(egui::Label::new(format!("Whole message: {}", title(new))).wrap());
    if std::ptr::eq(old, new) {
        ui.label("Both frames belong to the same message.");
        return;
    }
    if before.len() != after.len() {
        ui.label(format!(
            "Length: {} and {} bytes",
            before.len(),
            after.len()
        ));
    }
    bytes(ui, "Payload", before, after, changes_only);
    let decoded = [(old, before), (new, after)]
        .map(|(transfer, data)| decode_transfer(dbc, transfer, data, MAX_INSPECTOR_SIGNALS));
    signals(ui, &decoded, changes_only);
}

/// Compares the diagnostic requests and answers that both frames belong to, no
/// matter which of their frames is selected.
fn exchange(ui: &mut egui::Ui, old: &Exchange, new: &Exchange, changes_only: bool) {
    if old.route != new.route {
        ds::status(
            ui,
            StatusKind::Neutral,
            "The reference belongs to a diagnostic request to another ECU.",
        );
        return;
    }
    let mut title = format!("Whole request and answer: 0x{:X}", new.route.request.raw());
    if !new.route.is_functional() {
        title.push_str(&format!(" → 0x{:X}", new.route.response.raw()));
    }
    ui.add(egui::Label::new(title).wrap());
    if std::ptr::eq(old, new) {
        ui.label("Both frames belong to the same request.");
        return;
    }
    let answer = |exchange: &Exchange| {
        let label = exchange.result.map(|label| label.to_string());
        label.unwrap_or_else(|| "No answer".to_owned())
    };
    // These names are too long to stand side by side.
    let names = [
        ("Request", old.request.to_string(), new.request.to_string()),
        ("Answer", answer(old), answer(new)),
    ];
    for (name, before, after) in names {
        let mut line = |text| ui.add(egui::Label::new(text).wrap());
        if before == after {
            line(format!("{name}: {after}"));
        } else {
            line(format!("{name} in the reference: {before}"));
            line(format!("{name} in the selection: {after}"));
        }
    }
    let sides = [old, new].map(|exchange| {
        [
            exchange.value.clone().unwrap_or_else(|| NONE.to_owned()),
            exchange.pending.to_string(),
            duration(exchange.elapsed_ns),
        ]
    });
    let changed = |index: usize| sides[0][index] != sides[1][index];
    let rows = || (0..sides[0].len()).filter(|index| !changes_only || changed(*index));
    if rows().next().is_some() {
        ds::table(ui, "difference-exchange", true, |ui| {
            for title in ["", "Reference", "Selected"] {
                ds::table_header(ui, title);
            }
            ui.end_row();
            for index in rows() {
                ui.label(["Value", "Response pending", "Total time"][index]);
                for side in &sides {
                    ui.label(emphasized(ui, &side[index], changed(index)));
                }
                ui.end_row();
            }
        });
    }
    let (Some(old), Some(new)) = (&old.messages, &new.messages) else {
        ui.label("The data of this service is not kept.");
        return;
    };
    bytes(ui, "Request", &old.request, &new.request, changes_only);
    if let (Some(old), Some(new)) = (&old.response, &new.response) {
        bytes(ui, "Answer", old, new, changes_only);
    }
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
fn bytes(ui: &mut egui::Ui, name: &str, before: &[u8], after: &[u8], changes_only: bool) {
    let changes = byte_changes(before, after);
    ui.separator();
    ui.strong(match changes.len() {
        0 => format!("{name} unchanged"),
        1 => format!("{name}: 1 byte changed"),
        count => format!("{name}: {count} bytes changed"),
    });
    let length = before.len().max(after.len());
    let per_row = if ui.available_width() > 620.0 { 16 } else { 8 };
    let differs = |index: usize| before.get(index) != after.get(index);
    let mut rows = (0..length)
        .step_by(per_row)
        .map(|start| start..(start + per_row).min(length))
        .filter(|row| !changes_only || row.clone().any(differs));
    for row in rows.by_ref().take(MAX_BYTE_ROWS) {
        let start = row.start;
        ds::table(ui, ("difference-bytes", name, start), false, |ui| {
            ds::table_header(ui, "Byte");
            for index in row.clone() {
                ds::table_header(ui, &index.to_string());
            }
            ui.end_row();
            for (name, data) in [("Reference", before), ("Selected", after)] {
                ui.label(name);
                for index in row.clone() {
                    let byte = byte_label(data.get(index).copied());
                    ui.label(emphasized(ui, byte, differs(index)));
                }
                ui.end_row();
            }
            let bits: Vec<_> = row
                .map(|index| changed_bits(before.get(index).copied(), after.get(index).copied()))
                .collect();
            if bits.iter().any(Option::is_some) {
                ui.label("Changed bits")
                    .on_hover_text("Mask of the bits that differ, bit 0 is the lowest one");
                for bits in bits {
                    let (mask, lines) = bits.unwrap_or_default();
                    let mask = ui.monospace(mask);
                    if !lines.is_empty() {
                        mask.on_hover_text(lines);
                    }
                }
                ui.end_row();
            }
        });
    }
    let rest = rows.count();
    if rest > 0 {
        ui.label(format!("+{rest} more rows not shown"));
    }
}

fn signals(ui: &mut egui::Ui, decoded: &[FrameSignals; 2], changes_only: bool) {
    ui.separator();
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
    }] = decoded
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
                for (value, raw) in row.values.iter().zip(&row.raw) {
                    match value {
                        Ok(value) => {
                            let text = emphasized(ui, value, row.changed);
                            let hint = raw.as_deref().unwrap_or_default();
                            ds::table_right(ui, |ui| ui.label(text).on_hover_text(hint));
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
            "Only the first {MAX_INSPECTOR_SIGNALS} signals of each side are compared."
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        trace_change::{reference_text, row_change},
        trace_projection::TraceRow,
    };
    use canexus_core::can::{CanFrameFlags, CanId};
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
    fn changed_bits_are_named_only_for_bytes_both_frames_have() {
        let (mask, lines) = changed_bits(Some(0b0001_0011), Some(0b0001_1010)).unwrap();
        assert_eq!(mask, "09");
        assert_eq!(lines, "Bit 0: 1 → 0\nBit 3: 0 → 1");
        assert_eq!(changed_bits(Some(1), Some(1)), None);
        assert_eq!(changed_bits(None, Some(1)), None);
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
        assert_eq!(rows[0].raw[1], Some("Raw value 12.5 ()".to_owned()));
        assert_eq!(rows[2].raw[0], None);
        assert_eq!(rows[1].values[1], Ok("1 (First)".to_owned()));
        assert_eq!(rows[2].values[0], Err("Not in this message".to_owned()));
        assert_eq!(rows[3].values[1], Err("payload too short".to_owned()));
        assert_eq!(
            (&rows[4].values[0], rows[4].difference),
            (&Ok("3".to_owned()), None)
        );
    }

    /// Every text of the comparison.
    fn texts(
        before: &Observed<CanFrame>,
        after: &Observed<CanFrame>,
        view: &ViewContext<'_>,
    ) -> Vec<String> {
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            comparison(ui, before, after, view, true);
        });
        output.textures_delta.clear();
        let mut shapes: Vec<_> = output.shapes.into_iter().map(|clip| clip.shape).collect();
        let mut texts = Vec::new();
        while let Some(shape) = shapes.pop() {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::Shape::Vec(inner) => shapes.extend(inner),
                _ => {}
            }
        }
        texts
    }

    #[test]
    fn messages_of_several_frames_are_compared_as_a_whole() {
        use crate::j1939_transport::{
            tests::{broadcast, config_dbc, frame},
            TransferCollector,
        };
        let slots = [config_dbc(1)];
        let mut events = broadcast(1, 0).to_vec();
        events.extend(broadcast(4, 1000));
        // The ninth byte, in the second packet.
        events[5] = frame(6, 1100, 0x1CEB_FF21, &[2, 7, 40, 9, 255, 255, 255, 255]);
        // Another message of the same sender, and one that is not finished.
        events.push(frame(
            7,
            2000,
            0x1CEC_FF21,
            &[32, 9, 0, 2, 255, 0xE4, 0xFE, 0],
        ));
        events.push(frame(8, 2050, 0x1CEB_FF21, &[1; 8]));
        events.push(frame(9, 2100, 0x1CEB_FF21, &[2; 8]));
        events.push(frame(
            10,
            3000,
            0x1CEC_FF21,
            &[32, 10, 0, 2, 255, 0xE3, 0xFE, 0],
        ));
        let mut collector = TransferCollector::default();
        collector.observe(&events);
        let view = ViewContext {
            dbc: &slots,
            transfers: Some(collector.log()),
            ..ViewContext::default()
        };
        let cell = |before: usize, after: usize| {
            reference_text(&slots, view.transfers, &events[before], &events[after])
        };
        let change = |index: usize| {
            let row = TraceRow::new(&events[index]);
            row_change(&slots, view.transfers, &row).text()
        };
        assert_eq!(change(5), "Ninth 16\u{2192}80 rpm (\u{394}+64)");
        assert_eq!(change(2), "Unknown: no complete message before this one");
        for part in [0, 1, 3, 4, 9] {
            assert_eq!(
                change(part),
                "Unknown: only the last frame of a message is compared"
            );
        }
        assert_eq!(cell(1, 5), "Ninth 16\u{2192}80 rpm (\u{394}+64)");
        assert_eq!([cell(1, 3), cell(1, 4)], ["\u{2014}", "\u{2014}"]);
        assert_eq!([cell(1, 0), cell(1, 2)], ["Reference", "Reference"]);
        assert_eq!([cell(1, 6), cell(1, 8)], ["Other message", "Other message"]);
        // Any frame of a message stands for all of it.
        for (before, after) in [(0, 5), (1, 3), (2, 4)] {
            let shown = texts(&events[before], &events[after], &view);
            for text in [
                "Payload: 1 byte changed",
                "EngineConfig: 1 of 2 signals changed",
                "+64",
            ] {
                assert!(shown.iter().any(|shown| shown == text), "{text}: {shown:?}");
            }
            assert!(shown.iter().any(|text| text.starts_with("Whole message: ")));
        }
        let shown = texts(&events[1], &events[2], &view).join("\n");
        assert!(shown.contains("Both frames belong to the same message."));
        let shown = texts(&events[1], &events[7], &view).join("\n");
        assert!(shown.contains("The reference belongs to another message: "));
        assert!(!shown.contains("changed"), "{shown}");
        let shown = texts(&events[0], &events[9], &view).join("\n");
        assert!(shown.contains("Only the frames are compared"), "{shown}");
        assert!(shown.contains("Payload unchanged"), "{shown}");
    }

    #[test]
    fn diagnostic_requests_are_compared_with_their_answers() {
        use crate::j1939_transport::{tests::frame, TransferCollector};
        let frames: &[(u16, &[u8])] = &[
            // The answer of the second read differs in its last byte and
            // comes after "response pending".
            (0x7e0, &[3, 0x22, 0xf1, 0x95]),
            (0x7e8, &[0x10, 8, 0x62, 0xf1, 0x95, 1, 2, 3]),
            (0x7e0, &[0x30, 0, 0]),
            (0x7e8, &[0x21, 4, 5]),
            (0x7e0, &[3, 0x22, 0xf1, 0x95]),
            (0x7e8, &[3, 0x7f, 0x22, 0x78]),
            (0x7e8, &[0x10, 8, 0x62, 0xf1, 0x95, 1, 2, 3]),
            (0x7e0, &[0x30, 0, 0]),
            (0x7e8, &[0x21, 4, 6]),
            (0x7e0, &[2, 0x27, 1]),
            (0x7e8, &[4, 0x67, 1, 0xaa, 0xbb]),
            (0x7e0, &[2, 0x27, 1]),
            (0x7e8, &[4, 0x67, 1, 0xcc, 0xdd]),
            (0x7e1, &[2, 0x3e, 0]),
            (0x7e9, &[2, 0x7e, 0]),
            (0x100, &[1]),
        ];
        let events: Vec<_> = (0..)
            .zip(frames)
            .map(|(sequence, (id, data))| {
                let mut event = frame(sequence, sequence, 0, data);
                event.value = CanFrame::new(
                    CanId::standard(*id).unwrap(),
                    CanFrameFlags::CLASSIC,
                    data.len() as u8,
                    data,
                )
                .unwrap();
                event
            })
            .collect();
        let transfers = TransferCollector::default();
        let mut uds = canexus_plugin_uds::capture::Collector::new(
            canexus_core::session::Generation::unique().unwrap(),
            events[0].id.source,
            [events[0].channel].into_iter(),
            transfers.log().uds.clone(),
        )
        .unwrap();
        uds.observe(&events, std::time::Duration::ZERO);
        let view = ViewContext {
            transfers: Some(transfers.log()),
            ..ViewContext::default()
        };
        let shown = |before: usize, after: usize| texts(&events[before], &events[after], &view);
        let cell = |before: usize, after: usize| {
            reference_text(&[], view.transfers, &events[before], &events[after])
        };
        let answered = cell(1, 8);
        assert_eq!(answered, "Byte 7 05\u{2192}06 (bits 0,1)");
        for part in 4..8 {
            assert_eq!(cell(1, part), "\u{2014}");
        }
        assert_eq!([cell(1, 0), cell(1, 3)], ["Reference", "Reference"]);
        // Without a reference, an answer is compared with the one before.
        let change = |index: usize| {
            let row = TraceRow {
                previous: Some(&events[index - 1]),
                ..TraceRow::new(&events[index])
            };
            row_change(&[], view.transfers, &row).text()
        };
        assert_eq!(change(8), answered);
        let bytes = |index: usize| crate::uds_frames::changed_bytes(view.transfers, &events[index]);
        assert_eq!([1, 6, 8].map(bytes), [None, Some(0), Some(0b100)]);
        // The same request; "response pending" and flow control are no answer.
        assert_eq!([4, 5, 7].map(bytes), [Some(0), None, None]);
        assert!(change(3).ends_with("the same request was not sent before"));
        assert!(change(6).ends_with("the answer is compared at its last frame"));
        assert_eq!(cell(1, 10), "Other request");
        assert_eq!(cell(1, 14), "Other message");
        assert!(cell(10, 12).starts_with("Unknown: the data of this service"));
        // Any frame of the request or the answer stands for all of it.
        for (before, after) in [(0, 8), (3, 4), (2, 5)] {
            let shown = shown(before, after);
            for text in [
                "Whole request and answer: 0x7E0 → 0x7E8",
                "Request unchanged",
                "Answer: 1 byte changed",
                "Response pending",
            ] {
                assert!(shown.iter().any(|shown| shown == text), "{text}: {shown:?}");
            }
        }
        let secret = shown(10, 12).join("\n");
        assert!(secret.contains("The data of this service is not kept."));
        assert!(!secret.contains("CC"), "{secret}");
        let same = shown(1, 3).join("\n");
        assert!(same.contains("Both frames belong to the same request."));
        assert!(shown(1, 14).join("\n").contains("to another ECU"));
        assert!(shown(1, 15).join("\n").contains("another source"));
    }
}
