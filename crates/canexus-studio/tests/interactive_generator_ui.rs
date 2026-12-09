//! Standalone renderer regression target, independent of the workspace shell.

#[path = "../src/design_system.rs"]
mod design_system;
#[path = "../src/interactive_generator_ui.rs"]
pub mod interactive_generator_ui;

use eframe::egui;
use interactive_generator_ui::{Channel, Draft, GeneratorUi, Message, Status, View};

#[test]
fn narrow_and_wide_docks_render_without_implicit_transmission() {
    for width in [340.0, 1440.0] {
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            for scale in [1.0, 1.5, 2.0] {
                let context = egui::Context::default();
                design_system::configure_theme(&context);
                context.set_theme(theme);
                context.set_pixels_per_point(scale);
                let mut first = GeneratorUi::default();
                let mut second = GeneratorUi::default();
                let rows = vec![Message {
                    id: "row-1".into(),
                    draft: Draft {
                        channel: "powertrain".into(),
                        ..Draft::default()
                    },
                    signals: Vec::new(),
                    problem: None,
                    status: Status::default(),
                }];
                let channels = [Channel {
                    key: "powertrain".into(),
                    label: "Powertrain".into(),
                    ready: true,
                }];
                for confirmed in [0, 1, 100_000] {
                    let mut rows = rows.clone();
                    rows[0].status.synthetic_confirmed = confirmed;
                    rows[0].status.requested = confirmed;
                    let input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 480.0),
                        )),
                        ..Default::default()
                    };
                    let mut output = context.run_ui(input, |ui| {
                        ui.columns(2, |columns| {
                            for (column, (key, state)) in columns
                                .iter_mut()
                                .zip([("first", &mut first), ("second", &mut second)])
                            {
                                assert!(state
                                    .show(
                                        column,
                                        View {
                                            widget_key: key,
                                            rows: &rows,
                                            channels: &channels,
                                            groups: &[],
                                            dbc: &[],
                                        },
                                        |_, _, _| None,
                                    )
                                    .is_empty());
                            }
                        });
                    });
                    output.textures_delta.clear();
                }
            }
        }
    }
}
