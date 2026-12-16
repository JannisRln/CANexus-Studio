//! Explicit, per-Trace reference-frame comparisons for the analysis workflow.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use std::collections::HashMap;

use canexus_core::{can::CanFrame, event::Observed};
use eframe::egui;

use crate::{dbc_library::DbcSlot, plot::format_value, trace_projection::same_identity};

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
    byte.map_or_else(|| "—".to_owned(), |value| format!("{value:02X}"))
}

fn difference(before: f64, after: f64) -> Option<f64> {
    let delta = after - before;
    (before.is_finite() && after.is_finite() && delta.is_finite()).then_some(delta)
}

/// Shows a comparison to a user-selected immutable frame. No cross-source,
/// cross-channel, cross-format or cross-message comparison is implicit.
pub(crate) fn show(
    ui: &mut egui::Ui,
    reference: &mut Option<Observed<CanFrame>>,
    event: &Observed<CanFrame>,
    dbc: &[DbcSlot],
) {
    ui.horizontal_wrapped(|ui| {
        if ui
            .add(icon_button(ToolbarIcon::Pin, "Set comparison reference"))
            .clicked()
        {
            *reference = Some(*event);
        }
        if reference.is_some()
            && ui
                .add(icon_button(ToolbarIcon::Close, "Clear reference"))
                .clicked()
        {
            *reference = None;
        }
    });
    let Some(before) = reference.as_ref() else {
        return;
    };
    ui.label(format!(
        "Reference sequence {} · current sequence {}",
        before.id.sequence, event.id.sequence
    ));
    if !same_identity(before, event) {
        ui.label("Reference has a different source, channel, message, direction or format.");
        return;
    }
    egui::CollapsingHeader::new("Payload and signal differences")
        .default_open(true)
        .show(ui, |ui| {
            let changes = byte_changes(before.value.data(), event.value.data());
            if changes.is_empty() {
                ui.label("Payload unchanged");
            } else {
                ui.label(format!("{} changed payload bytes (hex)", changes.len()));
                egui::ScrollArea::vertical()
                    .id_salt("payload-differences")
                    .max_height(100.0)
                    .show(ui, |ui| {
                        for change in changes {
                            ui.monospace(format!(
                                "Byte {}: {} → {}",
                                change.index,
                                byte_label(change.before),
                                byte_label(change.after)
                            ));
                        }
                    });
            }
            show_signals(ui, before, event, dbc);
        });
}

fn show_signals(
    ui: &mut egui::Ui,
    before: &Observed<CanFrame>,
    after: &Observed<CanFrame>,
    dbc: &[DbcSlot],
) {
    let Some((slot, definition)) =
        crate::trace_signals::find_message(dbc, after.channel, after.value.id())
    else {
        ui.label("No enabled DBC interpretation for signal differences.");
        return;
    };
    ui.label(format!(
        "Signal differences · current DBC: {}",
        slot.entry.label
    ));
    let (Ok(before), Ok(after)) = (
        definition.message.decode_signals(&before.value),
        definition.message.decode_signals(&after.value),
    ) else {
        ui.label("Cannot decode both frames.");
        return;
    };
    let limit = crate::trace_signals::MAX_INSPECTOR_SIGNALS;
    let baseline: HashMap<_, _> = before
        .iter()
        .take(limit)
        .map(|outcome| (outcome.signal.name.as_str(), &outcome.result))
        .collect();
    let current: HashMap<_, _> = after
        .iter()
        .take(limit)
        .map(|outcome| (outcome.signal.name.as_str(), &outcome.result))
        .collect();
    if before.len() > limit || after.len() > limit {
        ui.label("Signal differences truncated; only the first 512 active signals per frame.");
    }
    egui::ScrollArea::vertical()
        .id_salt("signal-differences")
        .max_height(160.0)
        .show(ui, |ui| {
            for outcome in after.iter().take(limit) {
                let name = &outcome.signal.name;
                match (baseline.get(name.as_str()), &outcome.result) {
                    (Some(Ok(previous)), Ok(value)) => {
                        let delta = difference(previous.physical, value.physical)
                            .map_or_else(|| "unavailable".to_owned(), format_value);
                        ui.label(format!(
                            "{name}: {} → {} · Δ={} {}",
                            format_value(previous.physical),
                            format_value(value.physical),
                            delta,
                            outcome.signal.unit
                        ));
                        if previous.raw != value.raw {
                            ui.weak(format!("Raw: {:?} → {:?}", previous.raw, value.raw));
                        }
                    }
                    (None, _) => {
                        ui.label(format!("{name}: not present in reference"));
                    }
                    _ => {
                        ui.label(format!("{name}: difference unavailable (decode failure)"));
                    }
                }
            }
            for outcome in before.iter().take(limit) {
                let name = &outcome.signal.name;
                if !current.contains_key(name.as_str()) {
                    ui.label(format!("{name}: not present in current frame"));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
