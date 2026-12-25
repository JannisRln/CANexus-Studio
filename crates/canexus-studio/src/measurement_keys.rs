//! F9 starts and Shift+F9 stops the measurement, in every native window.
//!
//! Each native window has its own key input, but only the main window owns the
//! measurement. A floating window therefore only notes the key; the main window
//! takes it and runs the checked command.

use crate::CommandId;
use eframe::egui;

fn slot() -> egui::Id {
    egui::Id::unique("measurement-key")
}

/// Removes F9 and Shift+F9 from `input` and returns the command of a new press.
///
/// Repeats of a held key are ignored: after Shift+F9, releasing Shift first
/// would otherwise start a new measurement and replace the stopped one.
fn pressed(input: &mut egui::InputState) -> Option<CommandId> {
    let mut command = None;
    input.events.retain(|event| {
        let egui::Event::Key {
            key: egui::Key::F9,
            pressed,
            repeat,
            modifiers,
            ..
        } = event
        else {
            return true;
        };
        if modifiers.alt || modifiers.ctrl || modifiers.command {
            return true;
        }
        if *pressed && !*repeat {
            if modifiers.shift {
                command = Some(CommandId::StopCapture);
            } else {
                // Stop wins if both arrive in one frame.
                command.get_or_insert(CommandId::StartCapture);
            }
        }
        false
    });
    command
}

/// Notes the keys of the window that `ctx` currently draws.
pub(crate) fn note(ctx: &egui::Context) {
    if let Some(command) = ctx.input_mut(pressed) {
        ctx.data_mut(|data| data.insert_temp(slot(), Some(command)));
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
}

/// Command requested in any window since the last call.
pub(crate) fn take(ctx: &egui::Context) -> Option<CommandId> {
    note(ctx);
    ctx.data_mut(|data| data.remove_temp::<Option<CommandId>>(slot()))
        .flatten()
}

#[cfg(test)]
pub(crate) fn key_event(modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key: egui::Key::F9,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Modifiers;

    fn frame(ctx: &egui::Context, events: Vec<egui::Event>) -> Option<CommandId> {
        let mut command = None;
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| command = command.or(take(ui.ctx())));
        output.textures_delta.clear();
        command
    }

    #[test]
    fn f9_starts_and_shift_f9_stops_once_per_press() {
        let ctx = egui::Context::default();
        let stop = frame(&ctx, vec![key_event(Modifiers::SHIFT)]);
        assert_eq!(stop, Some(CommandId::StopCapture));
        // F9 is still held after Shift was released.
        assert_eq!(frame(&ctx, vec![key_event(Modifiers::NONE)]), None);

        let ctx = egui::Context::default();
        let start = frame(&ctx, vec![key_event(Modifiers::NONE)]);
        assert_eq!(start, Some(CommandId::StartCapture));
        assert_eq!(frame(&ctx, Vec::new()), None);
    }

    #[test]
    fn other_modifiers_are_not_bound() {
        for modifiers in [Modifiers::CTRL, Modifiers::ALT, Modifiers::COMMAND] {
            let ctx = egui::Context::default();
            assert_eq!(frame(&ctx, vec![key_event(modifiers)]), None);
        }
    }
}
