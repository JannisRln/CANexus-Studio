//! Standalone interactive component showcase with deterministic synthetic values.

use canexus_studio::{
    design_system::{self, Density, TypographyRole},
    toolbar_icons,
};

#[path = "../src/native_renderer.rs"]
mod native_renderer;

use std::{cell::Cell, rc::Rc, sync::Arc};

use craft_behavior::dock::{Layout, Node, Permissions, Workspace};
use craft_host::target::{Backend, ShellInfo};
use craft_ui_next::{
    contract::{Bind, BodyCx, PlainData, Tracked},
    docking::{DockConfig, DockPanels, PanelSpec, PanelSpecs},
    fonts::{I18nScripts, UiFonts},
    patterns::dock::DockArea,
    runtime::{env::RootEnv, frame::FrameInput, InstallSpec},
    shell::embed,
};
use craft_window::system::SystemWindows;
use eframe::egui;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum SamplePanel {
    Trace,
    Plugin,
}

struct SamplePanels;

impl DockPanels<SamplePanel> for SamplePanels {
    fn body(&mut self, panel: &SamplePanel, ui: &mut egui::Ui, _: &mut BodyCx<'_>) {
        match panel {
            SamplePanel::Trace => {
                let metrics = design_system::current_density(ui.ctx()).metrics();
                egui::Grid::new("dock-sample-trace")
                    .min_row_height(metrics.table_row)
                    .striped(true)
                    .show(ui, |ui| {
                        ui.strong("CAN ID");
                        ui.strong("Payload");
                        ui.end_row();
                        ui.monospace("0x18FEF100");
                        ui.monospace("04 8A FF 00 12 3C 00 01");
                        ui.end_row();
                    });
            }
            SamplePanel::Plugin => {
                ui.label("Synthetic plugin widget content");
                ui.weak("No plugin is loaded or executed by this fixture.");
            }
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct SampleSpecs;

impl PlainData for SampleSpecs {}

fn sample_permissions(_: &SamplePanel) -> Permissions {
    Permissions::ALL.closable(false).collapses(false)
}

impl PanelSpecs<SamplePanel> for SampleSpecs {
    fn spec(&self, panel: &SamplePanel) -> PanelSpec {
        PanelSpec::new(match panel {
            SamplePanel::Trace => "Trace",
            SamplePanel::Plugin => "Plugin widget — long title",
        })
        .host_body()
    }

    fn permissions(&self, panel: &SamplePanel) -> Permissions {
        sample_permissions(panel)
    }
}

fn sample_dock_layout() -> Arc<Workspace<SamplePanel>> {
    Arc::new(Workspace::new(Layout::new(
        Some(Node::tabs(vec![SamplePanel::Trace, SamplePanel::Plugin], 0)),
        Vec::new(),
    )))
}

const SMOKE_FRAME_LIMIT: usize = 120;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DemoState {
    Ready,
    #[default]
    Active,
    Error,
    Empty,
}

impl DemoState {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Active => "Active",
            Self::Error => "Error",
            Self::Empty => "Empty",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::Ready => "Synthetic analyzer is ready.",
            Self::Active => "Showing deterministic sample values.",
            Self::Error => "Synthetic decoder warning: one sample is out of range.",
            Self::Empty => "No samples match the current view.",
        }
    }

    fn color(self, visuals: &egui::Visuals) -> egui::Color32 {
        match self {
            Self::Ready => design_system::success_color(visuals),
            Self::Active => visuals.hyperlink_color,
            Self::Error => visuals.error_fg_color,
            Self::Empty => visuals.weak_text_color(),
        }
    }
}

#[derive(Clone, Copy)]
struct Sample {
    time: &'static str,
    signal: &'static str,
    value_mv: u16,
}

const SAMPLES: [Sample; 4] = [
    Sample {
        time: "0.000 s",
        signal: "Battery voltage",
        value_mv: 12_640,
    },
    Sample {
        time: "0.010 s",
        signal: "Battery voltage",
        value_mv: 12_655,
    },
    Sample {
        time: "0.020 s",
        signal: "Coolant temperature",
        value_mv: 2_180,
    },
    Sample {
        time: "0.030 s",
        signal: "Coolant temperature",
        value_mv: 2_205,
    },
];

#[derive(Clone, Copy, Debug, Default)]
struct SmokeEvidence {
    controls: bool,
    threshold_editor: bool,
    sample_table: bool,
    inspector: bool,
}

impl SmokeEvidence {
    fn complete(self) -> bool {
        self.controls && self.threshold_editor && self.sample_table && self.inspector
    }

    fn rendered_regions(self) -> String {
        [
            (self.controls, "theme and state controls"),
            (self.threshold_editor, "threshold editor"),
            (self.sample_table, "synthetic sample table"),
            (self.inspector, "Inspector"),
        ]
        .into_iter()
        .filter_map(|(rendered, label)| rendered.then_some(label))
        .collect::<Vec<_>>()
        .join(", ")
    }
}

struct App {
    theme: egui::ThemePreference,
    state: DemoState,
    selected_sample: Option<usize>,
    filter: String,
    brs: bool,
    fd: bool,
    sample_rate: u16,
    notice: Option<&'static str>,
    preview_light_correction: bool,
    dock_open: bool,
    example_page: usize,
    demo_dialog: bool,
    demo_drop: bool,
    demo_toggle: bool,
    dock_layout: Arc<Workspace<SamplePanel>>,
    dock_specs: Tracked<SampleSpecs>,
    dock_error: Option<String>,
    threshold_draft: String,
    applied_threshold_mv: u16,
    threshold_error: Option<String>,
    smoke_evidence: Option<Rc<Cell<SmokeEvidence>>>,
    smoke_timed_out: Option<Rc<Cell<bool>>>,
    smoke_ready_to_close: bool,
    smoke_frames: usize,
}

fn parse_threshold_mv(input: &str) -> Result<u16, &'static str> {
    let value = input
        .trim()
        .parse::<u16>()
        .map_err(|_| "Enter a whole number from 0 to 5000 mV.")?;
    if value > 5_000 {
        return Err("The threshold must be between 0 and 5000 mV.");
    }
    Ok(value)
}

fn showcase_profile<'a>(
    args: impl IntoIterator<Item = &'a str>,
) -> Result<(egui::ThemePreference, Density), String> {
    let mut theme = egui::ThemePreference::System;
    let mut density = Density::Compact;
    for arg in args {
        match arg {
            "--smoke" | "--demo-workspace" => {}
            "--theme=system" => theme = egui::ThemePreference::System,
            "--theme=light" => theme = egui::ThemePreference::Light,
            "--theme=dark" => theme = egui::ThemePreference::Dark,
            "--density=compact" => density = Density::Compact,
            "--density=comfortable" => density = Density::Comfortable,
            _ => return Err(format!("Unknown showcase argument: {arg}")),
        }
    }
    Ok((theme, density))
}

impl App {
    fn show(&mut self, ui: &mut egui::Ui) -> SmokeEvidence {
        use design_system::components as controls;

        let mut evidence = SmokeEvidence::default();
        let context = ui.ctx().clone();
        let previous_theme = self.theme;
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let toolbar = ui.horizontal_wrapped(|ui| {
                        ui.heading("CANexus Studio · Component showcase");
                        ui.separator();
                        ui.label("Theme");
                        ui.selectable_value(
                            &mut self.theme,
                            egui::ThemePreference::System,
                            "System",
                        );
                        ui.selectable_value(&mut self.theme, egui::ThemePreference::Light, "Light");
                        ui.selectable_value(&mut self.theme, egui::ThemePreference::Dark, "Dark");
                    });
                    evidence.controls = ui.is_rect_visible(toolbar.response.rect);
                    if self.theme != previous_theme {
                        context.set_theme(self.theme);
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Density");
                        design_system::density_choices(ui);
                    });

                    ui.add_space(8.0);
                    let status = egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let state_label = ui.strong("Synthetic state");
                            let state_control = egui::ComboBox::from_id_salt("showcase-state")
                                .selected_text(self.state.label())
                                .show_ui(ui, |ui| {
                                    for state in [
                                        DemoState::Ready,
                                        DemoState::Active,
                                        DemoState::Error,
                                        DemoState::Empty,
                                    ] {
                                        ui.selectable_value(&mut self.state, state, state.label());
                                    }
                                });
                            state_control.response.labelled_by(state_label.id);
                            ui.colored_label(self.state.color(ui.visuals()), self.state.message());
                        });
                    });
                    evidence.controls &= ui.is_rect_visible(status.response.rect);

                    ui.add_space(8.0);
                    ui.columns(2, |columns| {
                        let property_editor =
                            egui::Frame::group(columns[0].style()).show(&mut columns[0], |ui| {
                                ui.heading("Property editor");
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        controls::text_field(
                                            ui,
                                            "Alarm threshold (mV, 0–5000)",
                                            egui::TextEdit::singleline(&mut self.threshold_draft)
                                                .id_salt("threshold-millivolts")
                                                .desired_width(112.0),
                                            self.threshold_error.is_some(),
                                        );
                                    });
                                    if controls::button(
                                        ui,
                                        controls::ButtonKind::Secondary,
                                        "Apply threshold",
                                        true,
                                    )
                                    .clicked()
                                    {
                                        match parse_threshold_mv(&self.threshold_draft) {
                                            Ok(value) => {
                                                self.applied_threshold_mv = value;
                                                self.threshold_error = None;
                                            }
                                            Err(message) => {
                                                self.threshold_error = Some(message.into())
                                            }
                                        }
                                    }
                                });
                                ui.label(format!("Applied: {} mV", self.applied_threshold_mv));
                                if let Some(error) = &self.threshold_error {
                                    ui.colored_label(DemoState::Error.color(ui.visuals()), error);
                                }
                            });
                        evidence.threshold_editor =
                            columns[0].is_rect_visible(property_editor.response.rect);

                        let table =
                            egui::Frame::group(columns[0].style()).show(&mut columns[0], |ui| {
                                ui.heading("Synthetic samples");
                                controls::table(ui, "showcase-samples", true, |ui| {
                                    controls::table_header(ui, "Time");
                                    controls::table_header(ui, "Signal");
                                    controls::table_header(ui, "Value");
                                    ui.end_row();
                                    if self.state == DemoState::Empty {
                                        ui.label("—");
                                        ui.label("No matching samples");
                                        ui.label("—");
                                        ui.end_row();
                                    } else {
                                        for (index, sample) in SAMPLES.iter().enumerate() {
                                            let response = ui.selectable_label(
                                                self.selected_sample == Some(index),
                                                sample.time,
                                            );
                                            if response.clicked() {
                                                self.selected_sample = Some(index);
                                            }
                                            ui.label(sample.signal);
                                            ui.monospace(format!("{} mV", sample.value_mv));
                                            ui.end_row();
                                        }
                                    }
                                });
                            });
                        evidence.sample_table = columns[0].is_rect_visible(table.response.rect);

                        let inspector =
                            egui::Frame::group(columns[1].style()).show(&mut columns[1], |ui| {
                                ui.heading("Inspector");
                                if self.state == DemoState::Empty {
                                    ui.label("No sample is available in the empty state.");
                                } else if let Some(sample) =
                                    self.selected_sample.and_then(|index| SAMPLES.get(index))
                                {
                                    ui.label("Selected synthetic sample");
                                    ui.monospace(format!("Time: {}", sample.time));
                                    ui.label(format!("Signal: {}", sample.signal));
                                    ui.monospace(format!("Value: {} mV", sample.value_mv));
                                } else {
                                    ui.label("Select a sample row to inspect its value.");
                                }
                                ui.separator();
                                ui.label(format!(
                                    "Applied threshold: {} mV",
                                    self.applied_threshold_mv
                                ));
                            });
                        evidence.inspector = columns[1].is_rect_visible(inspector.response.rect);
                    });

                    ui.separator();
                    self.component_samples(ui);
                    Self::token_reference(ui);
                });
        });
        evidence
    }

    fn token_reference(ui: &mut egui::Ui) {
        use design_system::components as controls;

        controls::tree_branch(ui, "typography-reference", "Typography reference", |ui| {
            ui.label("Candidate font names are reference metadata, not loaded fonts.");
            for (role, sample) in [
                (TypographyRole::DisplayLg, "CANexus Studio"),
                (TypographyRole::DisplayLgMobile, "Workspace"),
                (TypographyRole::HeadlineMd, "Measurement"),
                (TypographyRole::TitleSm, "Property Inspector"),
                (TypographyRole::BodyMd, "Battery voltage"),
                (TypographyRole::BodySm, "Signal quality and age"),
                (TypographyRole::LabelMd, "CAN ID"),
                (TypographyRole::LabelSm, "Payload"),
                (TypographyRole::MonoMd, "0x18FEF100  0123456789"),
                (TypographyRole::MonoSm, "04 8A FF 00  12.640 V"),
            ] {
                let t = role.token();
                ui.label(egui::RichText::new(sample).font(role.font()));
                ui.weak(format!(
                    "{role:?}: {} · {} pt · weight {} · line {} pt",
                    t.family, t.size, t.weight, t.line_height
                ));
            }
            ui.monospace("ÄÖÜ äöü ß ° µ μ Ω ± − × ÷ ≤ ≥ → ← ↔ ⇧ Δ €");
        });
        controls::tree_branch(ui, "color-reference", "Semantic color reference", |ui| {
            let t = design_system::theme_for(ui.visuals());
            controls::table(ui, "semantic-pairs", false, |ui| {
                controls::table_header(ui, "Role");
                controls::table_header(ui, "Color pair");
                ui.end_row();
                for (name, background, foreground) in [
                    ("Background", t.background, t.on_background),
                    ("Surface", t.surface, t.on_surface),
                    ("Data canvas", t.surface_container_lowest, t.on_surface),
                    ("Low surface", t.surface_container_low, t.on_surface),
                    ("Chrome", t.surface_container, t.on_surface),
                    ("High surface", t.surface_container_high, t.on_surface),
                    ("Highest surface", t.surface_container_highest, t.on_surface),
                    ("Dim surface", t.surface_dim, t.on_surface),
                    ("Bright surface", t.surface_bright, t.on_surface),
                    ("Variant", t.surface_variant, t.on_surface_variant),
                    ("Primary", t.primary, t.on_primary),
                    (
                        "Primary container",
                        t.primary_container,
                        t.on_primary_container,
                    ),
                    ("Secondary", t.secondary, t.on_secondary),
                    (
                        "Secondary container",
                        t.secondary_container,
                        t.on_secondary_container,
                    ),
                    ("Tertiary", t.tertiary, t.on_tertiary),
                    (
                        "Tertiary container",
                        t.tertiary_container,
                        t.on_tertiary_container,
                    ),
                    ("Success", t.success, t.on_success),
                    (
                        "Success container",
                        t.success_container,
                        t.on_success_container,
                    ),
                    ("Warning", t.warning, t.on_warning),
                    (
                        "Warning container",
                        t.warning_container,
                        t.on_warning_container,
                    ),
                    ("Error", t.error, t.on_error),
                    ("Error container", t.error_container, t.on_error_container),
                    ("Inverse", t.inverse_surface, t.inverse_on_surface),
                ] {
                    ui.label(name);
                    egui::Frame::new().fill(background).show(ui, |ui| {
                        ui.colored_label(foreground, "Sample 0123");
                    });
                    ui.end_row();
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(t.outline, "Outline");
                ui.colored_label(t.outline_variant, "Divider");
                ui.colored_label(
                    design_system::control_outline_for(ui.visuals()),
                    "Control edge",
                );
                ui.colored_label(t.primary, "Focus");
            });
        });
        controls::tree_branch(ui, "density-reference", "Density and scale", |ui| {
            let compact = Density::Compact.metrics();
            let comfortable = Density::Comfortable.metrics();
            let active = design_system::current_density(ui.ctx());
            ui.label(format!("Active profile: {active:?}"));
            ui.label(format!(
                "Effective scale: {:.2} px/pt",
                ui.ctx().pixels_per_point()
            ));
            controls::table(ui, "density-metrics", true, |ui| {
                controls::table_header(ui, "Logical points");
                controls::table_header(ui, "Compact");
                controls::table_header(ui, "Comfortable");
                ui.end_row();
                for (name, c, f) in [
                    ("Table row", compact.table_row, comfortable.table_row),
                    ("Control", compact.control, comfortable.control),
                    ("Icon", compact.icon, comfortable.icon),
                    (
                        "Widget title",
                        compact.widget_title,
                        comfortable.widget_title,
                    ),
                    (
                        "Global toolbar",
                        compact.global_toolbar,
                        comfortable.global_toolbar,
                    ),
                    (
                        "Widget toolbar",
                        compact.widget_toolbar,
                        comfortable.widget_toolbar,
                    ),
                ] {
                    ui.label(name);
                    ui.monospace(format!("{c}"));
                    ui.monospace(format!("{f}"));
                    ui.end_row();
                }
            });
        });
    }

    fn component_samples(&mut self, ui: &mut egui::Ui) {
        use design_system::components as controls;
        use toolbar_icons::{toolbar_icon, ToolbarIcon};

        ui.heading("Engineering controls");
        if controls::button(
            ui,
            controls::ButtonKind::Secondary,
            "Open Craft docking showcase",
            true,
        )
        .clicked()
        {
            self.dock_open = true;
            self.dock_layout = sample_dock_layout();
            self.dock_error = None;
        }
        ui.horizontal_wrapped(|ui| {
            for (icon, label, enabled) in [
                (ToolbarIcon::Pulse, "Signal generator", true),
                (ToolbarIcon::Older, "Older", true),
                (ToolbarIcon::Newer, "Newer", true),
                (ToolbarIcon::Refresh, "Refresh", true),
                (ToolbarIcon::Live, "Live", true),
                (ToolbarIcon::Freeze, "Freeze", true),
                (ToolbarIcon::Resume, "Resume", true),
                (ToolbarIcon::Filter, "Filters", true),
                (ToolbarIcon::ActiveFilter, "Active filters", true),
                (ToolbarIcon::Columns, "Columns", true),
                (ToolbarIcon::DockLeft, "Dock left", true),
                (ToolbarIcon::DockRight, "Dock right", true),
                (ToolbarIcon::DockTop, "Dock above", true),
                (ToolbarIcon::DockBottom, "Dock below", true),
                (ToolbarIcon::Export, "Export", false),
                (ToolbarIcon::Apply, "Apply", true),
                (ToolbarIcon::Save, "Save", true),
                (ToolbarIcon::ClearFilter, "Clear filters", true),
                (ToolbarIcon::AddFilter, "Add column filter", true),
                (ToolbarIcon::NewProject, "New Project", true),
                (ToolbarIcon::OpenProject, "Open Project", true),
                (ToolbarIcon::Start, "Start", true),
                (ToolbarIcon::Stop, "Stop", false),
                (ToolbarIcon::Search, "Search", true),
                (ToolbarIcon::Add, "Add", true),
                (ToolbarIcon::Close, "Close", true),
                (ToolbarIcon::Detach, "Detach", true),
                (ToolbarIcon::Dock, "Dock", true),
                (ToolbarIcon::Settings, "Settings", true),
                (ToolbarIcon::More, "More", true),
                (ToolbarIcon::Warning, "Warning", true),
                (ToolbarIcon::Error, "Error", true),
                (ToolbarIcon::Success, "Success", true),
                (ToolbarIcon::Info, "Info", true),
                (ToolbarIcon::Plot, "Plot", true),
                (ToolbarIcon::Tree, "Tree", true),
                (ToolbarIcon::Properties, "Properties", true),
                (ToolbarIcon::Plugin, "Plugin", true),
                (ToolbarIcon::Copy, "Copy", true),
                (ToolbarIcon::Delete, "Delete", true),
                (ToolbarIcon::Edit, "Edit", true),
                (ToolbarIcon::ArrowUp, "Move up", true),
                (ToolbarIcon::ArrowDown, "Move down", true),
                (ToolbarIcon::Reset, "Reset", true),
                (ToolbarIcon::Connect, "Connect", true),
                (ToolbarIcon::Disconnect, "Disconnect", true),
                (ToolbarIcon::Target, "Jump", true),
                (ToolbarIcon::Reveal, "Reveal", true),
                (ToolbarIcon::Conceal, "Conceal", true),
                (ToolbarIcon::Import, "Import", true),
                (ToolbarIcon::Send, "Send", true),
                (ToolbarIcon::Record, "Record", true),
                (ToolbarIcon::Expand, "Expand", true),
                (ToolbarIcon::Collapse, "Collapse", true),
                (ToolbarIcon::Table, "Trace", true),
                (ToolbarIcon::Gauge, "Gauge", true),
                (ToolbarIcon::Network, "Network", true),
                (ToolbarIcon::Pulse, "Diagnostics", true),
                (ToolbarIcon::Bolt, "Trigger", true),
                (ToolbarIcon::Bars, "Statistics", true),
                (ToolbarIcon::Shield, "Access", true),
                (ToolbarIcon::Code, "Script", true),
                (ToolbarIcon::Terminal, "Console", true),
                (ToolbarIcon::Structure, "Structure", true),
                (ToolbarIcon::Union, "Union", true),
                (ToolbarIcon::Array, "Array", true),
                (ToolbarIcon::Pointer, "Pointer", true),
                (ToolbarIcon::Bitfield, "Bitfield", true),
                (ToolbarIcon::Enumeration, "Enumeration", true),
                (ToolbarIcon::Integer, "Integer", true),
                (ToolbarIcon::Float, "Floating point", true),
                (ToolbarIcon::Boolean, "On and off", true),
            ] {
                let selected = match icon {
                    ToolbarIcon::Filter => Some(false),
                    ToolbarIcon::ActiveFilter => Some(true),
                    _ => None,
                };
                if toolbar_icon(ui, icon, label, label, selected, enabled).clicked() {
                    self.notice = Some(label);
                }
            }
        });
        ui.horizontal_wrapped(|ui| {
            controls::search_field(
                ui,
                "showcase-search",
                "Search samples",
                &mut self.filter,
                "CAN ID or signal",
            );
            controls::checkbox(ui, &mut self.brs, "BRS");
            controls::radio(ui, &mut self.fd, false, "Classical CAN");
            controls::radio(ui, &mut self.fd, true, "CAN FD");
            controls::numeric_field(
                ui,
                "Sample rate",
                egui::DragValue::new(&mut self.sample_rate)
                    .range(1..=1000)
                    .suffix(" Hz"),
            );
            ui.add_enabled(false, egui::Button::new("Unavailable action"))
                .on_disabled_hover_text("Synthetic disabled control");
        });
        if let Some(notice) = self.notice {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    design_system::success_color(ui.visuals()),
                    format!("Demo action: {notice}"),
                );
                if ui.button("Dismiss").clicked() {
                    self.notice = None;
                }
            });
        }
        let response = ui.monospace("0x18FEF100  FD BRS  8  04 8A FF 00 12 3C 00 01");
        response.context_menu(|ui| {
            if ui.button("Copy payload").clicked() {
                ui.ctx().copy_text("04 8A FF 00 12 3C 00 01".to_owned());
                ui.close();
            }
        });
        ui.collapsing("Signal Explorer — long engineering label", |ui| {
            ui.label("Powertrain_v4.dbc");
            ui.monospace("ECM_01_Torque.EngineSpeed");
        });
        controls::chrome(ui, controls::ChromeKind::PageStrip, |ui| {
            if controls::page_tab(ui, self.example_page == 0, "Bus Analysis").clicked() {
                self.example_page = 0;
            }
            if controls::page_tab(ui, self.example_page == 1, "Signal Plots").clicked() {
                self.example_page = 1;
            }
            if toolbar_icon(
                ui,
                ToolbarIcon::Add,
                "Add Page",
                "Example page creation",
                None,
                true,
            )
            .clicked()
            {
                self.notice = Some("Add Page");
            }
        });
        controls::notification(ui, controls::StatusKind::Info, "Reference fixture", |ui| {
            ui.label("Synthetic data; no measurement or plugin runtime is started.");
        });
        ui.heading("Action and focus states");
        ui.horizontal_wrapped(|ui| {
            for (kind, label) in [
                (controls::ButtonKind::Primary, "Primary"),
                (controls::ButtonKind::Secondary, "Secondary"),
                (controls::ButtonKind::Destructive, "Destructive"),
                (controls::ButtonKind::Quiet, "Quiet"),
            ] {
                if controls::button(ui, kind, label, true).clicked() {
                    self.notice = Some(label);
                }
            }
            controls::button(ui, controls::ButtonKind::Primary, "Disabled primary", false);
        });
        ui.horizontal_wrapped(|ui| {
            // Labelled actions resolve their shared icon from the leading verb.
            for (kind, label, enabled) in [
                (controls::ButtonKind::Primary, "Start generator", true),
                (controls::ButtonKind::Secondary, "Copy payload", true),
                (controls::ButtonKind::Secondary, "Export CSV", true),
                (controls::ButtonKind::Destructive, "Delete row", true),
                (controls::ButtonKind::Quiet, "Reset view", true),
                (controls::ButtonKind::Secondary, "Save list", false),
            ] {
                if controls::button(ui, kind, label, enabled).clicked() {
                    self.notice = Some(label);
                }
            }
        });
        ui.label("Use Tab to inspect focus; Enter or Space activates the sample only.");
        ui.horizontal_wrapped(|ui| {
            for (kind, label) in [
                (controls::StatusKind::Neutral, "Idle"),
                (controls::StatusKind::Info, "Loading"),
                (controls::StatusKind::Success, "Running"),
                (controls::StatusKind::Warning, "Warning"),
                (controls::StatusKind::Error, "Error"),
            ] {
                controls::status(ui, kind, label);
            }
        });
        controls::widget_title(ui, "Property Inspector", |ui| {
            controls::button(ui, controls::ButtonKind::Primary, "Apply", true);
            controls::button(ui, controls::ButtonKind::Destructive, "Remove", false);
        });
        controls::property_grid(ui, "shared-properties", |ui| {
            controls::table_header(ui, "Property");
            controls::table_header(ui, "Value");
            ui.end_row();
            ui.label("CAN ID");
            ui.monospace("0x18FEF100");
            ui.end_row();
        });
        controls::tree_branch(ui, "shared-tree", "Powertrain.dbc", |ui| {
            ui.label("ECM_01_Torque");
        });
        controls::chrome(ui, controls::ChromeKind::WidgetToolbar, |ui| {
            if controls::toggle_button(ui, self.demo_toggle, "Fixed", true).clicked() {
                self.demo_toggle = !self.demo_toggle;
            }
            controls::menu(ui, "Actions", |ui| {
                if controls::button(ui, controls::ButtonKind::Secondary, "Open dialog", true)
                    .clicked()
                {
                    self.demo_dialog = true;
                    ui.close();
                }
            });
        });
        controls::drag_source(ui, egui::Id::unique("showcase-drag"), 42_u32, |ui| {
            ui.label("Drag synthetic signal");
        });
        let (_, dropped) = controls::drop_zone::<u32, _>(ui, |ui| {
            ui.label(if self.demo_drop {
                "Signal received"
            } else {
                "Drop signal here"
            });
        });
        if dropped.is_some() {
            self.demo_drop = true;
        }
        ui.heading("Signal palette reference");
        ui.checkbox(
            &mut self.preview_light_correction,
            "Preview proposed light signal corrections (not approved)",
        );
        let canvas = ui.visuals().extreme_bg_color;
        let (rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(1.0), 96.0),
            egui::Sense::hover(),
        );
        ui.painter().rect_filled(rect, 0.0, canvas);
        for slot in 0..6 {
            let color = design_system::reference_signal_color(
                slot,
                self.preview_light_correction && !ui.visuals().dark_mode,
            );
            let y = rect.top() + 8.0 + slot as f32 * 15.0;
            let x = rect.left() + 48.0;
            ui.painter().text(
                egui::pos2(rect.left() + 4.0, y),
                egui::Align2::LEFT_CENTER,
                format!("Ch{}", slot + 1),
                design_system::TypographyRole::MonoSm.font(),
                ui.visuals().text_color(),
            );
            ui.painter().line_segment(
                [egui::pos2(x, y), egui::pos2(rect.right().max(x), y)],
                egui::Stroke::new(2.0, color),
            );
        }
    }
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, _: &mut egui::RawInput) {
        embed::before_input(ctx, |_| {
            FrameInput::new(design_system::craft_next::root_appearance(
                RootEnv::new(),
                ctx.theme(),
                design_system::current_density(ctx),
            ))
        });
    }

    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        embed::logic(ctx, || embed::CloseDecision::Close);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        embed::before_ui(ui.ctx(), frame);
        let evidence = self.show(ui);
        egui::Window::new("Craft dock and plugin chrome")
            .open(&mut self.dock_open)
            .default_size([560.0, 280.0])
            .show(ui.ctx(), |ui| {
                if let Some(error) = &self.dock_error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                let config = DockConfig::default()
                    .native_windows(false)
                    .new_dock_zones(false)
                    .close_menu_items(false)
                    .close_button(false);
                let output = DockArea::new(
                    "Showcase dock",
                    Bind::given(Arc::clone(&self.dock_layout)),
                    &self.dock_specs,
                    &mut SamplePanels,
                    config,
                )
                .show(ui);
                let mut actions = output.actions;
                actions.extend(output.requested);
                if !actions.is_empty() {
                    let mut candidate = (*self.dock_layout).clone();
                    match candidate.apply_all(actions, false, sample_permissions) {
                        Ok(_) => {
                            self.dock_layout = Arc::new(candidate);
                            self.dock_error = None;
                        }
                        Err(error) => {
                            self.dock_error = Some(format!("Dock action failed: {error:?}"));
                        }
                    }
                }
            });
        if self.demo_dialog {
            let response = design_system::components::dialog(
                ui.ctx(),
                egui::Id::unique("showcase-modal"),
                "Synthetic property dialog",
                |ui| {
                    ui.label("No project data is modified.");
                    ui.button("Close").clicked()
                },
            );
            if response.inner || response.should_close() {
                self.demo_dialog = false;
            }
        }
        if let Some(shared) = &self.smoke_evidence {
            shared.set(evidence);
            self.smoke_frames = self.smoke_frames.saturating_add(1);
            if self.smoke_ready_to_close {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else if evidence.complete() {
                self.smoke_ready_to_close = true;
                ui.ctx().request_repaint();
            } else if self.smoke_frames >= SMOKE_FRAME_LIMIT {
                if let Some(timed_out) = &self.smoke_timed_out {
                    timed_out.set(true);
                }
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ui.ctx().request_repaint();
            }
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let smoke = args.iter().any(|arg| arg == "--smoke");
    let (theme, density) = showcase_profile(args.iter().map(String::as_str))?;
    let smoke_evidence = Rc::new(Cell::new(SmokeEvidence::default()));
    let smoke_timed_out = Rc::new(Cell::new(false));
    let app_smoke_evidence = smoke.then(|| Rc::clone(&smoke_evidence));
    let app_smoke_timed_out = smoke.then(|| Rc::clone(&smoke_timed_out));
    let mut options = eframe::NativeOptions {
        viewport: canexus_studio::app_icon::main_window(egui::ViewportBuilder::default())
            .with_inner_size([1120.0, 660.0])
            .with_min_inner_size([760.0, 560.0]),
        ..Default::default()
    };
    native_renderer::configure_renderer(&mut options);
    eframe::run_native(
        "CANexus Studio | Component showcase",
        options,
        Box::new(move |creation| {
            design_system::configure_theme(&creation.egui_ctx);
            design_system::configure_density(&creation.egui_ctx, density);
            creation.egui_ctx.set_theme(theme);
            let shell = ShellInfo::current().backend(Backend::from_env());
            let spec = InstallSpec::new(shell, Arc::new(SystemWindows));
            embed::install(&creation.egui_ctx, spec, &UiFonts::new(&I18nScripts))?;
            Ok(Box::new(App {
                theme,
                state: DemoState::Active,
                selected_sample: Some(0),
                filter: String::new(),
                brs: true,
                fd: true,
                sample_rate: 100,
                notice: None,
                preview_light_correction: false,
                dock_open: false,
                example_page: 0,
                demo_dialog: false,
                demo_drop: false,
                demo_toggle: false,
                dock_layout: sample_dock_layout(),
                dock_specs: Tracked::new(SampleSpecs),
                dock_error: None,
                threshold_draft: "2500".into(),
                applied_threshold_mv: 2_500,
                threshold_error: None,
                smoke_evidence: app_smoke_evidence,
                smoke_timed_out: app_smoke_timed_out,
                smoke_ready_to_close: false,
                smoke_frames: 0,
            }))
        }),
    )?;

    if smoke {
        let evidence = smoke_evidence.get();
        if smoke_timed_out.get() || !evidence.complete() {
            return Err(format!(
                "Showcase smoke did not render all regions within {SMOKE_FRAME_LIMIT} frames; rendered: {}",
                evidence.rendered_regions()
            )
            .into());
        }
        println!("Rendered visible {}", evidence.rendered_regions());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn showcase_profile_defaults_and_explicit_profiles() {
        assert_eq!(
            showcase_profile(["--smoke", "--demo-workspace"]),
            Ok((egui::ThemePreference::System, Density::Compact))
        );
        assert_eq!(
            showcase_profile(["--theme=light", "--density=comfortable"]),
            Ok((egui::ThemePreference::Light, Density::Comfortable))
        );
        assert_eq!(
            showcase_profile(["--density=compact", "--theme=dark", "--smoke"]),
            Ok((egui::ThemePreference::Dark, Density::Compact))
        );
        assert!(showcase_profile(["--theme=invalid"]).is_err());
        assert!(showcase_profile(["--density=invalid"]).is_err());
    }

    #[test]
    fn threshold_is_numeric_and_within_the_declared_millivolt_range() {
        assert_eq!(parse_threshold_mv("2500"), Ok(2500));
        assert_eq!(parse_threshold_mv(" 0 "), Ok(0));
        assert_eq!(
            parse_threshold_mv("5001"),
            Err("The threshold must be between 0 and 5000 mV.")
        );
        assert_eq!(
            parse_threshold_mv("high"),
            Err("Enter a whole number from 0 to 5000 mV.")
        );
    }
}
