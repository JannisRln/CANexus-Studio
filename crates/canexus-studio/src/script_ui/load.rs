//! How well a running script keeps up, for the Script Manager
//! (REQ-SCR-041).

use std::time::Duration;

use canexus_core::script_ipc::ScriptLoad;
use eframe::egui;

use crate::design_system::components::{self, StatusKind};

/// A script that stays away from its data for longer is worth a word.
const AWAY: Duration = Duration::from_secs(1);

fn time(value: Duration) -> String {
    let micros = value.as_micros();
    match micros {
        0..1_000 => format!("{micros} µs"),
        1_000..1_000_000 => format!("{}.{} ms", micros / 1_000, micros / 100 % 10),
        _ => format!("{}.{} s", micros / 1_000_000, micros / 100_000 % 10),
    }
}

/// Events the script missed because its queue was full.
fn lost(load: &ScriptLoad) -> Option<String> {
    let events = load.queue.as_ref()?.lost_events;
    (events > 0).then(|| format!("{events} events lost"))
}

fn label(load: &ScriptLoad) -> String {
    let mut parts = Vec::new();
    if let Some(callbacks) = &load.callbacks {
        if !callbacks.longest_name.is_empty() {
            parts.push(format!(
                "Longest callback {} ({})",
                time(callbacks.longest),
                callbacks.longest_name
            ));
        }
        if !callbacks.longest_collection.is_zero() {
            parts.push(format!(
                "longest garbage collection {}",
                time(callbacks.longest_collection)
            ));
        }
    }
    if let Some(queue) = &load.queue {
        parts.push(format!(
            "{} events waiting · queue at most {} of {} batches",
            queue.waiting_events, queue.peak_batches, queue.capacity_batches
        ));
        if let Some(away) = queue.away.filter(|away| *away >= AWAY) {
            parts.push(format!("no data fetched for {} s", away.as_secs()));
        }
    }
    parts.join(" · ")
}

/// Marks a script that loses events in the list of scripts.
pub(super) fn show_loss(ui: &mut egui::Ui, load: &ScriptLoad) {
    if let Some(lost) = lost(load) {
        components::status(ui, StatusKind::Warning, &lost);
    }
}

/// Shows the times and the queue of the selected script.
pub(super) fn show(ui: &mut egui::Ui, load: &ScriptLoad) {
    let text = label(load);
    if text.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        show_loss(ui, load);
        ui.label(text).on_hover_text(
            "Times are the longest of this run. A callback that takes long lets events wait; \
             when the queue is full, new events are lost for this script only. \
             Measurement and recording are not affected.",
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::script_ipc::{ScriptCallbacks, ScriptQueue};

    #[test]
    fn the_label_names_times_queue_and_loss() {
        let mut load = ScriptLoad::default();
        assert_eq!(label(&load), "");
        load.callbacks = Some(ScriptCallbacks {
            longest: Duration::from_micros(35_260),
            longest_name: "on_speed".into(),
            longest_collection: Duration::from_micros(800),
        });
        assert_eq!(
            label(&load),
            "Longest callback 35.2 ms (on_speed) · longest garbage collection 800 µs"
        );
        load.queue = Some(ScriptQueue {
            waiting_events: 12,
            peak_batches: 3,
            capacity_batches: 64,
            lost_events: 0,
            away: Some(Duration::from_millis(900)),
        });
        load.callbacks = None;
        assert_eq!(
            label(&load),
            "12 events waiting · queue at most 3 of 64 batches"
        );
        assert_eq!(lost(&load), None);
        let queue = load.queue.as_mut().unwrap();
        queue.away = Some(Duration::from_millis(4_200));
        queue.lost_events = 7;
        assert!(label(&load).ends_with("no data fetched for 4 s"));
        assert_eq!(lost(&load).as_deref(), Some("7 events lost"));
        assert_eq!(time(Duration::from_millis(61_500)), "61.5 s");
    }
}
