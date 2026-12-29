//! Read-only EDS/DCF workbench. Imports and semantic validation run off the UI
//! thread; a draft PDO mapping never changes the resource or sends a frame.

use crate::canopen_live::grid::{self, Cell};
use crate::toolbar_icons::{icon_button, ToolbarIcon};
use canexus_core::{
    can::{CanFrame, CanFrameFlags},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use canexus_plugin_canopen::canopen::{
    dictionary::{Access, Address, PdoAccess, Value},
    eds::{Description, Diagnostic, Format, Limits, Problem},
    pdo::{Kind, Mapping, Number, Sample},
    NodeId,
};
use canexus_studio::design_system::components::{self, StatusKind};
use eframe::egui;
use std::{
    fs::{self, File},
    path::PathBuf,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::Duration,
};

pub(crate) mod binding;
mod favorites;
mod live_pdo;

use binding::{DeviceBinding, MAX_BINDINGS};

const SOURCE: SourceId = SourceId::new(0);
const CHANNEL: ChannelId = ChannelId::new(0);
const MAX_PATH: usize = 4096;
const MAX_WORD_TEXT: usize = 1024;
const MAX_FILTER: usize = 128;

fn address_text(address: Address) -> String {
    format!("{:04X}:{:02X}", address.index, address.subindex)
}

pub(crate) fn value_text(value: Value) -> String {
    match value {
        Value::Boolean(value) => value.to_string(),
        Value::Signed(value) => value.to_string(),
        Value::Unsigned(value) => value.to_string(),
        Value::Real32Bits(bits) => format!("{} (0x{bits:08X})", f32::from_bits(bits)),
        Value::Real64Bits(bits) => format!("{} (0x{bits:016X})", f64::from_bits(bits)),
    }
}

/// CiA 301 name of a static data type code.
pub(crate) fn type_text(code: u16) -> String {
    let name = match code {
        0x01 => "BOOLEAN",
        0x02 => "INTEGER8",
        0x03 => "INTEGER16",
        0x04 => "INTEGER32",
        0x05 => "UNSIGNED8",
        0x06 => "UNSIGNED16",
        0x07 => "UNSIGNED32",
        0x08 => "REAL32",
        0x09 => "VISIBLE_STRING",
        0x0A => "OCTET_STRING",
        0x0B => "UNICODE_STRING",
        0x0C => "TIME_OF_DAY",
        0x0D => "TIME_DIFFERENCE",
        0x0F => "DOMAIN",
        0x10 => "INTEGER24",
        0x11 => "REAL64",
        0x12 => "INTEGER40",
        0x13 => "INTEGER48",
        0x14 => "INTEGER56",
        0x15 => "INTEGER64",
        0x16 => "UNSIGNED24",
        0x18 => "UNSIGNED40",
        0x19 => "UNSIGNED48",
        0x1A => "UNSIGNED56",
        0x1B => "UNSIGNED64",
        _ => return format!("0x{code:04X}"),
    };
    name.into()
}

pub(crate) const fn access_text(access: Access) -> &'static str {
    match access {
        Access::ReadOnly => "Read only",
        Access::WriteOnly => "Write only",
        Access::ReadWrite => "Read / write",
        Access::Constant => "Constant",
    }
}

pub(crate) const fn pdo_text(pdo: PdoAccess) -> &'static str {
    match pdo {
        PdoAccess::None => "–",
        PdoAccess::Transmit => "TPDO",
        PdoAccess::Receive => "RPDO",
        PdoAccess::Both => "Both",
    }
}

const OBJECT_COLUMNS: [grid::Column; 6] = [
    grid::column("Address", 58.0, 0.0),
    grid::column("Name", 100.0, 3.0),
    grid::column("Type", 84.0, 0.5),
    grid::column("Access", 74.0, 0.3),
    grid::column("PDO", 38.0, 0.3),
    grid::column("File value", 70.0, 1.0),
];

/// Virtualized Object Dictionary list. Returns an object to add to the favorites,
/// or to take out.
fn object_table(
    ui: &mut egui::Ui,
    loaded: &Loaded,
    matching: &[Address],
    favorites: &std::collections::BTreeSet<Address>,
    selected: &mut Option<Address>,
    max_height: f32,
) -> Option<Address> {
    let height = grid::row_height(ui);
    let lead = height + ui.spacing().item_spacing.x;
    let widths = grid::widths(ui.available_width() - lead, &OBJECT_COLUMNS);
    let mut toggled = None;
    egui::ScrollArea::horizontal()
        .id_salt("canopen-object-columns")
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.horizontal(|ui| {
                ui.add_space(lead);
                grid::header(ui, &OBJECT_COLUMNS, &widths);
            });
            egui::ScrollArea::vertical()
                .id_salt("canopen-objects")
                .max_height((max_height - height).max(height))
                .show_rows(ui, height, matching.len(), |ui, visible| {
                    for index in visible {
                        let address = matching[index];
                        let Some(object) = loaded.description.object(address) else {
                            continue;
                        };
                        ui.push_id((address.index, address.subindex), |ui| {
                            ui.horizontal(|ui| {
                                let favorite = favorites.contains(&address);
                                if favorite_button(ui, favorite, height).clicked() {
                                    toggled = Some(address);
                                }
                                let value = match loaded.description.value(address) {
                                    Ok(Some(value)) => Cell::mono(value_text(value)),
                                    Ok(None) => Cell::text("–"),
                                    Err(_) => Cell::state(StatusKind::Error, "Invalid"),
                                };
                                let cells = [
                                    Cell::mono(address_text(address)),
                                    Cell::text(object.name.chars().take(100).collect::<String>()),
                                    Cell::text(type_text(object.type_code)),
                                    Cell::text(access_text(object.access)),
                                    Cell::text(pdo_text(object.pdo)),
                                    value,
                                ];
                                if grid::row(
                                    ui,
                                    &widths,
                                    index % 2 == 1,
                                    *selected == Some(address),
                                    &cells,
                                )
                                .on_hover_text(format!(
                                    "{}\nFile value from EDS / DCF, not a device reading",
                                    object.name
                                ))
                                .clicked()
                                {
                                    *selected = Some(address);
                                }
                            });
                        });
                    }
                });
        });
    toggled
}

/// Painted star: the bundled fonts have no star glyph.
fn favorite_button(ui: &mut egui::Ui, on: bool, size: f32) -> egui::Response {
    let response = ui.add(
        egui::Button::selectable(false, "")
            .frame_when_inactive(false)
            .min_size(egui::Vec2::splat(size)),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Button, ui.is_enabled(), on, "Favorite")
    });
    let center = response.rect.center();
    let points: Vec<_> = (0..10)
        .map(|i| {
            let radius = if i % 2 == 0 { 6.5 } else { 2.8 };
            let angle = std::f32::consts::PI * (i as f32 / 5.0 - 0.5);
            center + egui::vec2(angle.cos(), angle.sin()) * radius
        })
        .collect();
    let color = if on {
        StatusKind::Info.foreground(ui.visuals())
    } else {
        ui.visuals().weak_text_color()
    };
    if on {
        // The star is concave: fill it as triangles around the centre.
        for i in 0..10 {
            ui.painter().add(egui::Shape::convex_polygon(
                vec![center, points[i], points[(i + 1) % 10]],
                color,
                egui::Stroke::new(0.5, color),
            ));
        }
    }
    ui.painter().add(egui::Shape::closed_line(
        points,
        egui::Stroke::new(1.2, color),
    ));
    response.on_hover_text(if on {
        "Remove from favorites"
    } else {
        "Add to favorites · shown live on the node overview"
    })
}

fn selected_node(text: &str) -> Result<Option<NodeId>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse::<u8>()
        .ok()
        .and_then(NodeId::new)
        .map(Some)
        .ok_or_else(|| "Node ID must be blank or 1–127.".into())
}

struct Loaded {
    path: PathBuf,
    description: Description,
    diagnostics: Vec<Diagnostic>,
    addresses: Vec<Address>,
    errors: usize,
}

impl Loaded {
    fn read(path: PathBuf, node: Option<NodeId>) -> Result<Self, String> {
        if !path.is_absolute() {
            return Err("Select an absolute EDS/DCF file path.".into());
        }
        let format = match path.extension().and_then(|ext| ext.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("eds") => Format::Eds,
            Some(ext) if ext.eq_ignore_ascii_case("dcf") => Format::Dcf,
            _ => return Err("Expected an .eds or .dcf file.".into()),
        };
        // Explicit manual input; links are followed (DEV-DEC-052).
        let metadata = fs::metadata(&path).map_err(|error| error.to_string())?;
        if !metadata.file_type().is_file() {
            return Err("Description must be a regular file, not a directory or device.".into());
        }
        let limits = Limits::default();
        if metadata.len() > limits.bytes as u64 {
            return Err("Description exceeds the input byte limit.".into());
        }
        let file = File::open(&path).map_err(|error| error.to_string())?;
        if !file
            .metadata()
            .map_err(|error| error.to_string())?
            .is_file()
        {
            return Err("Opened description is not a regular file.".into());
        }
        Self::parse_file(path, file, format, node, limits)
    }

    fn read_project(
        input: canexus_project::ProjectInput,
        node: Option<NodeId>,
    ) -> Result<Self, String> {
        let path = input.path().to_path_buf();
        let format = match path.extension().and_then(|ext| ext.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("eds") => Format::Eds,
            Some(ext) if ext.eq_ignore_ascii_case("dcf") => Format::Dcf,
            _ => return Err("Expected an .eds or .dcf file.".into()),
        };
        let limits = Limits::default();
        let file = input.open().map_err(|error| error.to_string())?;
        if file.metadata().map_err(|error| error.to_string())?.len() > limits.bytes as u64 {
            return Err("Description exceeds the input byte limit.".into());
        }
        Self::parse_file(path, file, format, node, limits)
    }

    fn parse_file(
        path: PathBuf,
        file: File,
        format: Format,
        node: Option<NodeId>,
        limits: Limits,
    ) -> Result<Self, String> {
        let description = Description::read(file, format, node, limits)
            .map_err(|error| format!("Description import: {error:?}"))?;
        let diagnostics = description.validate();
        let errors = diagnostics
            .iter()
            .filter(|d| d.error.problem != Problem::Unsupported)
            .count();
        let addresses = description.objects().map(|object| object.address).collect();
        Ok(Self {
            path,
            description,
            diagnostics,
            addresses,
            errors,
        })
    }

    fn filter(&self, query: &str) -> Vec<Address> {
        let query = query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return self.addresses.clone();
        }
        self.description
            .objects()
            .filter(|object| {
                address_text(object.address)
                    .to_ascii_lowercase()
                    .contains(&query)
                    || object.name.to_ascii_lowercase().contains(&query)
            })
            .map(|object| object.address)
            .collect()
    }
}

/// Reads a project description for passive decoding. One with errors is
/// refused, as it is for an assignment made in the workbench.
pub(crate) fn load_project_description(
    input: canexus_project::ProjectInput,
    node: Option<NodeId>,
) -> Result<Description, String> {
    let loaded = Loaded::read_project(input, node)?;
    if loaded.errors == 0 {
        Ok(loaded.description)
    } else {
        Err(format!("{} description errors", loaded.errors))
    }
}

struct LoadJob {
    receiver: Receiver<Result<Loaded, String>>,
}

impl LoadJob {
    fn start(path: PathBuf, node: Option<NodeId>) -> Result<Self, String> {
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("canopen-description-load".into())
            .spawn(move || {
                let _ = sender.send(Loaded::read(path, node));
            })
            .map_err(|error| format!("Cannot start description worker: {error}"))?;
        Ok(Self { receiver })
    }

    fn start_project(
        input: canexus_project::ProjectInput,
        node: Option<NodeId>,
    ) -> Result<Self, String> {
        let (sender, receiver) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("canopen-project-description-load".into())
            .spawn(move || {
                let _ = sender.send(Loaded::read_project(input, node));
            })
            .map_err(|error| format!("Cannot start description worker: {error}"))?;
        Ok(Self { receiver })
    }

    fn poll(&self) -> Option<Result<Loaded, String>> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err("Description worker stopped.".into())),
        }
    }
}

fn mapping_word(text: &str) -> Option<u32> {
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if text.len() != 8 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(text, 16).ok()
}

fn words(text: &str) -> Result<Vec<u32>, String> {
    if text.len() > MAX_WORD_TEXT {
        return Err("Mapping text exceeds limit.".into());
    }
    let mut result = Vec::new();
    for token in text.split_ascii_whitespace() {
        if result.len() == 64 {
            return Err("At most 64 mapping entries.".into());
        }
        result.push(mapping_word(token).ok_or("Each mapping word must contain eight hex digits.")?);
    }
    if result.is_empty() {
        return Err("Enter at least one mapping word.".into());
    }
    Ok(result)
}

fn payload(text: &str) -> Result<Vec<u8>, String> {
    let compact: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if compact.len() > 16
        || !compact.len().is_multiple_of(2)
        || !compact.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err("Enter at most eight complete hexadecimal bytes.".into());
    }
    (0..compact.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&compact[i..i + 2], 16).map_err(|error| error.to_string()))
        .collect()
}

// The importer already checks this property when compiling the original PDO.
// Preserve the zero (static mapping) case rather than silently permitting edits.
fn granularity(description: &Description) -> Result<u8, String> {
    let Some(value) = description
        .section("DeviceInfo")
        .and_then(|section| section.get("Granularity"))
    else {
        return Ok(8);
    };
    let value = value.value.trim();
    let (digits, radix) = if let Some(hex) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        (hex, 16)
    } else if value.len() > 1 && value.starts_with('0') {
        (value, 8)
    } else {
        (value, 10)
    };
    u8::from_str_radix(digits, radix).map_err(|_| "Invalid mapping granularity.".into())
}

struct Draft {
    original: Mapping,
    replacement: Option<Mapping>,
    words: String,
    original_words: String,
    dirty: bool,
    granularity: u8,
}

impl Draft {
    fn load(description: &Description, kind: Kind, number: Number) -> Result<Self, String> {
        let original = description
            .compile_pdo(SOURCE, CHANNEL, kind, number, 0)
            .map_err(|error| format!("Original mapping: {error:?}"))?
            .ok_or("PDO is disabled or has no active mapping.")?;
        let original_words = original
            .fields()
            .map(|field| {
                let address = field.descriptor.address;
                format!(
                    "{:04X}{:02X}{:02X}",
                    address.index, address.subindex, field.descriptor.bits
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Self {
            original,
            replacement: None,
            words: original_words.clone(),
            original_words,
            dirty: false,
            granularity: granularity(description)?,
        })
    }

    fn edit(&mut self) {
        self.replacement = None;
        self.dirty = true;
    }

    fn compile(&mut self, description: &Description) -> Result<(), String> {
        self.edit();
        if self.granularity == 0 {
            return Err("Static mapping: draft edits are not supported.".into());
        }
        let words = words(&self.words)?;
        self.replacement = Some(
            Mapping::compile_with_granularity(
                self.original.route(),
                1,
                description.dictionary(),
                &words,
                self.granularity,
            )
            .map_err(|error| format!("Draft mapping: {error:?}"))?,
        );
        self.dirty = false;
        Ok(())
    }

    fn restore(&mut self) {
        self.words.clone_from(&self.original_words);
        self.replacement = None;
        self.dirty = false;
    }

    fn mapping(&self) -> Option<&Mapping> {
        if self.dirty {
            None
        } else {
            Some(self.replacement.as_ref().unwrap_or(&self.original))
        }
    }

    fn decode(&self, text: &str) -> Result<Vec<Sample>, String> {
        let mapping = self.mapping().ok_or("Validate the edited mapping first.")?;
        let bytes = payload(text)?;
        let route = mapping.route();
        let frame = CanFrame::new(route.id, CanFrameFlags::CLASSIC, bytes.len() as u8, &bytes)
            .map_err(|error| format!("Payload: {error:?}"))?;
        let event = Observed {
            id: RawEventId {
                source: route.source,
                sequence: 0,
            },
            channel: route.channel,
            timestamp: EventTimestamp::new(
                0,
                ClockDomainId::new(0),
                TimestampResolution::new(1_000_000, 1).expect("positive resolution"),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: frame,
        };
        let decoded = mapping
            .decode(&event, Duration::ZERO)
            .map_err(|error| format!("PDO decode: {error:?}"))?
            .ok_or("Mapping route mismatch.")?;
        Ok(decoded.samples().collect())
    }
}

struct PdoEditor {
    kind: Kind,
    number: String,
    draft: Option<Draft>,
    payload: String,
    decoded: Option<Vec<Sample>>,
    error: Option<String>,
}

impl Default for PdoEditor {
    fn default() -> Self {
        Self {
            kind: Kind::Transmit,
            number: "1".into(),
            draft: None,
            payload: String::new(),
            decoded: None,
            error: None,
        }
    }
}

impl PdoEditor {
    fn invalidate(&mut self) {
        self.draft = None;
        self.decoded = None;
        self.error = None;
    }

    fn show(&mut self, ui: &mut egui::Ui, loaded: &Loaded) {
        components::note(
            ui,
            "Try out a mapping locally. This changes neither the file nor a device.",
        );
        ui.horizontal_wrapped(|ui| {
            let old = self.kind;
            ui.selectable_value(&mut self.kind, Kind::Transmit, "TPDO");
            ui.selectable_value(&mut self.kind, Kind::Receive, "RPDO");
            let label = ui.label("PDO number");
            let changed = ui
                .add(
                    egui::TextEdit::singleline(&mut self.number)
                        .char_limit(3)
                        .desired_width(60.0),
                )
                .labelled_by(label.id)
                .changed();
            if changed || old != self.kind {
                self.invalidate();
            }
            if ui
                .add(icon_button(ToolbarIcon::Import, "Load configured mapping"))
                .clicked()
            {
                self.invalidate();
                let result = self
                    .number
                    .parse::<u16>()
                    .ok()
                    .and_then(Number::new)
                    .ok_or_else(|| "PDO number must be 1–512.".to_string())
                    .and_then(|number| Draft::load(&loaded.description, self.kind, number));
                match result {
                    Ok(draft) => self.draft = Some(draft),
                    Err(error) => self.error = Some(error),
                }
            }
        });
        if let Some(draft) = &mut self.draft {
            let route = draft.original.route();
            let title = format!(
                "{} {} · COB-ID 0x{:X}",
                match route.kind {
                    Kind::Transmit => "TPDO",
                    Kind::Receive => "RPDO",
                },
                route.number.get(),
                route.id.raw(),
            );
            let editable = draft.granularity != 0;
            components::card_columns(ui, 2, 340.0, |ui, card| {
                if card == 0 {
                    components::section(ui, None, ToolbarIcon::Table, &title, None, |ui| {
                        let label = ui.label("Mapping entries (hex, one per line)");
                        let changed = ui
                            .add_enabled(
                                editable,
                                egui::TextEdit::multiline(&mut draft.words)
                                    .font(egui::TextStyle::Monospace)
                                    .char_limit(MAX_WORD_TEXT)
                                    .desired_rows(4)
                                    .desired_width(280.0),
                            )
                            .labelled_by(label.id)
                            .on_hover_text("4 digits index, 2 digits subindex, 2 digits bit length")
                            .changed();
                        if changed {
                            draft.edit();
                            self.decoded = None;
                            self.error = None;
                        }
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .add_enabled(
                                    editable,
                                    icon_button(ToolbarIcon::Apply, "Validate mapping draft"),
                                )
                                .clicked()
                            {
                                self.decoded = None;
                                self.error = draft.compile(&loaded.description).err();
                            }
                            if ui
                                .add(icon_button(ToolbarIcon::Reset, "Restore original mapping"))
                                .clicked()
                            {
                                draft.restore();
                                self.decoded = None;
                                self.error = None;
                            }
                        });
                        if !editable {
                            components::note(
                                ui,
                                "The device does not allow changing this mapping.",
                            );
                        }
                        let Some(mapping) = draft.mapping() else {
                            components::status_with_icon(
                                ui,
                                StatusKind::Warning,
                                ToolbarIcon::Warning,
                                "Mapping changed. Validate it before decoding.",
                            );
                            return;
                        };
                        ui.label(format!(
                            "{} mapping: {} bits, {} bytes",
                            if draft.replacement.is_some() {
                                "Validated draft"
                            } else {
                                "Original"
                            },
                            mapping.payload_bits(),
                            mapping.payload_len()
                        ));
                        ui.spacing_mut().item_spacing.x = 16.0;
                        components::table(ui, "canopen-mapping-slots", true, |ui| {
                            for heading in ["Slot", "Object", "Name", "First bit", "Bits"] {
                                components::table_header(ui, heading);
                            }
                            ui.end_row();
                            for (i, field) in mapping.fields().enumerate() {
                                let address = field.descriptor.address;
                                ui.label((i + 1).to_string());
                                ui.monospace(address_text(address));
                                ui.label(
                                    field
                                        .entry
                                        .and_then(|_| loaded.description.object(address))
                                        .map_or("Dummy", |object| object.name.as_str()),
                                );
                                ui.label(field.bit_offset.to_string());
                                ui.label(field.descriptor.bits.to_string());
                                ui.end_row();
                            }
                        });
                    });
                    return;
                }
                components::section(ui, None, ToolbarIcon::Bars, "Test decoding", None, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let label = ui.label("Test payload (hex)");
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.payload)
                                    .char_limit(32)
                                    .desired_width(150.0),
                            )
                            .labelled_by(label.id)
                            .changed()
                        {
                            self.decoded = None;
                        }
                        if ui
                            .add_enabled(
                                draft.mapping().is_some(),
                                icon_button(ToolbarIcon::Apply, "Decode test payload"),
                            )
                            .clicked()
                        {
                            self.decoded = None;
                            self.error = None;
                            match draft.decode(&self.payload) {
                                Ok(samples) => self.decoded = Some(samples),
                                Err(error) => self.error = Some(error),
                            }
                        }
                    });
                    let Some(samples) = &self.decoded else {
                        ui.weak("Enter bytes to see the decoded values.");
                        return;
                    };
                    ui.label(format!(
                        "Decoded {} values (synthetic payload)",
                        samples.len()
                    ));
                    for sample in samples {
                        ui.monospace(format!(
                            "{}  {} = {}",
                            sample.slot,
                            address_text(sample.entry.address),
                            value_text(sample.value)
                        ));
                    }
                });
            });
        }
        if let Some(error) = &self.error {
            components::status_with_icon(ui, StatusKind::Error, ToolbarIcon::Error, error);
        }
    }
}

#[derive(Default)]
pub(crate) struct DescriptionWorkbench {
    path: String,
    picker: crate::file_picker::FilePicker,
    node: String,
    job: Option<LoadJob>,
    loaded: Option<Loaded>,
    error: Option<String>,
    filter: String,
    favorites: favorites::ObjectFavorites,
    favorites_only: bool,
    hide_details: bool,
    queued_target: Option<(ChannelId, Option<NodeId>)>,
    matching: Vec<Address>,
    selected: Option<Address>,
    pdo: PdoEditor,
    show_pdo: bool,
    live_pdo: live_pdo::View,
    bindings: Vec<DeviceBinding>,
    project_dir: Option<PathBuf>,
    binding_channel: u32,
    pending_binding: Option<DeviceBinding>,
    loaded_binding: Option<DeviceBinding>,
    /// The running import was requested with the Import action.
    explicit_import: bool,
    /// An explicit import finished; its file may have new contents.
    reimported: bool,
}

impl DescriptionWorkbench {
    pub(crate) fn bindings(&self) -> &[DeviceBinding] {
        &self.bindings
    }

    /// Whether the user imported an assigned description since the last call.
    pub(crate) fn take_reimported(&mut self) -> bool {
        std::mem::take(&mut self.reimported)
    }

    pub(crate) fn project_dir(&self) -> Option<PathBuf> {
        self.project_dir.clone()
    }

    pub(crate) fn restore_bindings(
        &mut self,
        project_dir: Option<PathBuf>,
        bindings: Vec<DeviceBinding>,
    ) {
        if self.project_dir == project_dir && self.bindings == bindings {
            return;
        }
        let mut favorites = std::mem::take(&mut self.favorites);
        favorites.show(None);
        *self = Self {
            project_dir,
            bindings,
            favorites,
            ..Self::default()
        };
    }

    pub(crate) fn selected_object(&self) -> Option<&canexus_plugin_canopen::canopen::eds::Object> {
        self.loaded.as_ref()?.description.object(self.selected?)
    }

    pub(crate) fn selected_address(&self) -> Option<Address> {
        self.selected
    }

    /// Follow explicit tree selections. Keep at most one import in flight.
    pub(crate) fn select_target(&mut self, channel: ChannelId, node: Option<NodeId>) {
        self.selected = None;
        self.live_pdo.invalidate();
        if self.job.is_some() {
            self.queued_target = Some((channel, node));
            return;
        }
        self.binding_channel = channel.get();
        self.node = node.map(|n| n.get().to_string()).unwrap_or_default();
        if self.project_dir.is_none() {
            return;
        }
        let route = node.map(|n| (channel.get(), n.get()));
        if route.is_some() && self.selected_route() == route {
            return;
        }
        self.loaded_binding = None;
        self.loaded = None;
        self.error = None;
        self.path.clear();
        if let Some(binding) = self
            .bindings
            .iter()
            .find(|b| Some((b.channel, b.node)) == route)
            .cloned()
        {
            self.path.clone_from(&binding.path);
            self.start_binding(binding);
        }
    }

    fn start_binding(&mut self, binding: DeviceBinding) {
        if self.job.is_some() {
            return;
        }
        self.live_pdo.invalidate();
        self.error = None;
        self.loaded_binding = None;
        let result: Result<LoadJob, String> = (|| {
            if !binding.valid() {
                return Err("Enter a portable EDS/DCF path and explicit Node ID.".into());
            }
            if self.bindings.len() >= MAX_BINDINGS
                && !self
                    .bindings
                    .iter()
                    .any(|entry| (entry.channel, entry.node) == (binding.channel, binding.node))
            {
                return Err("At most 16 device bindings per Network Explorer.".into());
            }
            let root = self.project_dir.as_ref().ok_or("Open a project first")?;
            let instance = canexus_project::ProjectInstance::new(&root.join("canexus.toml"))
                .map_err(|error| error.to_string())?;
            let input = instance
                .input(&binding.path)
                .map_err(|error| format!("{error:?}"))?;
            LoadJob::start_project(input, NodeId::new(binding.node))
        })();
        match result {
            Ok(job) => {
                self.job = Some(job);
                self.pending_binding = Some(binding);
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn start(&mut self) {
        if self.job.is_some() {
            return;
        }
        self.error = None;
        self.loaded_binding = None;
        self.live_pdo.invalidate();
        if self.project_dir.is_some() {
            let Some(node) = selected_node(&self.node).ok().flatten() else {
                self.error = Some("Project bindings require an explicit Node ID.".into());
                return;
            };
            self.start_binding(DeviceBinding {
                channel: self.binding_channel,
                node: node.get(),
                path: self.path.trim().to_owned(),
            });
            self.explicit_import = self.job.is_some();
            return;
        }
        let result = if self.path.len() > MAX_PATH || self.path.trim().is_empty() {
            Err("Enter a description path (maximum 4096 bytes).".into())
        } else {
            selected_node(&self.node)
                .and_then(|node| LoadJob::start(PathBuf::from(self.path.trim()), node))
        };
        match result {
            Ok(job) => self.job = Some(job),
            Err(error) => self.error = Some(error),
        }
    }

    pub(crate) fn poll(&mut self) {
        let Some(result) = self.job.as_ref().and_then(LoadJob::poll) else {
            return;
        };
        self.job = None;
        let binding = self.pending_binding.take();
        let explicit = std::mem::take(&mut self.explicit_import);
        match result {
            Ok(loaded) => {
                if let Some(binding) = binding.filter(|_| loaded.errors == 0) {
                    self.reimported |= explicit;
                    self.bindings.retain(|entry| {
                        (entry.channel, entry.node) != (binding.channel, binding.node)
                    });
                    self.bindings.push(binding.clone());
                    self.bindings
                        .sort_by_key(|entry| (entry.channel, entry.node));
                    self.loaded_binding = Some(binding);
                }
                self.favorites.show(self.selected_route());
                self.favorites_only = false;
                self.matching = loaded.filter(&self.filter);
                self.loaded = Some(loaded);
                self.selected = None;
                self.pdo = PdoEditor::default();
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        if let Some((channel, node)) = self.queued_target.take() {
            self.select_target(channel, node);
        }
    }

    /// Starts to keep the favorites in `directory`.
    pub(crate) fn keep_favorites_in(&mut self, directory: PathBuf) {
        self.favorites.keep_in(directory);
    }

    /// Follows the open project. Call it every frame.
    pub(crate) fn follow_favorites(&mut self, project: Option<&canexus_project::LoadedProject>) {
        if self.favorites.follow(project) && self.favorites_only {
            if let Some(loaded) = &self.loaded {
                self.matching = loaded.filter(&self.filter);
                self.matching.retain(|a| self.favorites.shown().contains(a));
            }
        }
    }

    /// Clear mapping authority on a capture epoch change.
    pub(crate) fn reset_live_pdo(&mut self) {
        self.live_pdo.invalidate();
    }

    pub(crate) fn show_favorites(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &crate::canopen_live::Snapshot,
        target: (ChannelId, NodeId),
    ) {
        if self.matches_target(target) {
            if let Some(loaded) = &self.loaded {
                self.live_pdo
                    .favorites(ui, snapshot, loaded, self.favorites.shown(), target.0);
            }
        }
    }

    pub(crate) fn show_live_pdo(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &crate::canopen_live::Snapshot,
        active: bool,
        target: (ChannelId, NodeId),
    ) {
        let ready = self.job.is_none()
            && self.error.is_none()
            && self.loaded.as_ref().is_some_and(|loaded| {
                loaded.errors == 0 && loaded.description.node() == Some(target.1)
            })
            && self.check_endpoint(target.0, target.1).is_ok();
        let Some(loaded) = self.loaded.as_ref().filter(|_| ready) else {
            let detail = if self.job.is_some() {
                "Loading the EDS / DCF…"
            } else if let Some(error) = &self.error {
                error.as_str()
            } else if self
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.errors != 0)
            {
                "The EDS / DCF has errors. Open the EDS / DCF tab to see them."
            } else {
                "Assign an EDS / DCF to this node in the EDS / DCF tab."
            };
            components::empty_state_with_icon(
                ui,
                ToolbarIcon::Bars,
                "No PDO mapping for this node",
                detail,
            );
            return;
        };
        self.live_pdo
            .show(ui, loaded, snapshot, active, Some(target.0));
    }

    pub(crate) fn selected_route(&self) -> Option<(u32, u8)> {
        self.loaded_binding
            .as_ref()
            .map(|binding| (binding.channel, binding.node))
    }

    fn check_endpoint(&self, channel: ChannelId, node: NodeId) -> Result<(), String> {
        if self.project_dir.is_some() && self.selected_route() != Some((channel.get(), node.get()))
        {
            return Err(
                "Load the EDS/DCF assigned to this exact logical channel and Node ID.".into(),
            );
        }
        Ok(())
    }

    pub(crate) fn show_object_details(&self, ui: &mut egui::Ui) {
        if let Some(loaded) = &self.loaded {
            Self::details(ui, loaded, self.selected);
        }
    }

    pub(crate) fn inspector_visible(&self) -> bool {
        !self.hide_details || self.loaded.is_none()
    }

    pub(crate) fn show_object_picker(&mut self, ui: &mut egui::Ui, live: bool, split: bool) {
        let Some(loaded) = &self.loaded else {
            ui.label("Assign a device description in EDS / DCF first.");
            return;
        };
        ui.horizontal_wrapped(|ui| {
            let search = components::text_field(
                ui,
                "Filter object address/name",
                egui::TextEdit::singleline(&mut self.filter)
                    .desired_width(205.0)
                    .hint_text("Search index or name")
                    .char_limit(MAX_FILTER),
                false,
            );
            let changed = ui
                .toggle_value(&mut self.favorites_only, "Favorites")
                .changed();
            if changed || search.changed() {
                self.matching = loaded.filter(&self.filter);
                if self.favorites_only {
                    self.matching.retain(|a| self.favorites.shown().contains(a));
                }
            }
            if let Some(error) = self.favorites.error() {
                let text = format!("Favorites: {error}");
                components::status(ui, StatusKind::Error, &text);
            }
            ui.add(
                egui::Label::new(format!("{} matching objects", self.matching.len()))
                    .wrap_mode(egui::TextWrapMode::Extend),
            );
            if ui
                .selectable_label(!self.hide_details, "Inspector")
                .clicked()
            {
                self.hide_details = !self.hide_details;
            }
        });
        let side = !live && !self.hide_details && ui.available_width() >= 780.0;
        // A horizontal layout only offers one row of height, so measure first.
        let max_height = if split || self.hide_details && live {
            ui.available_height().max(120.0)
        } else {
            240.0
        };
        ui.horizontal_top(|ui| {
            let width = (ui.available_width() - if side { 245.0 } else { 0.0 }).max(1.0);
            ui.allocate_ui_with_layout(
                egui::vec2(width, max_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(width);
                    let toggled = object_table(
                        ui,
                        loaded,
                        &self.matching,
                        self.favorites.shown(),
                        &mut self.selected,
                        max_height,
                    );
                    if let Some(address) = toggled {
                        self.favorites.toggle(address);
                        if self.favorites_only {
                            self.matching.retain(|a| self.favorites.shown().contains(a));
                        }
                    }
                },
            );
            if side {
                ui.vertical(|ui| {
                    ui.set_width(220.0);
                    Self::details(ui, loaded, self.selected);
                });
            }
        });
        if !live && !side && !self.hide_details {
            Self::details(ui, loaded, self.selected);
        }
    }

    fn details(ui: &mut egui::Ui, loaded: &Loaded, selected: Option<Address>) {
        let Some(object) = selected.and_then(|a| loaded.description.object(a)) else {
            ui.label("Select an object to inspect its properties.");
            return;
        };
        ui.horizontal_wrapped(|ui| {
            ui.monospace(address_text(object.address));
            ui.strong(&object.name);
        });
        if let Err(error) = loaded.description.value(object.address) {
            components::status_with_icon(
                ui,
                StatusKind::Error,
                ToolbarIcon::Error,
                &format!("Invalid file value: {:?}", error.problem),
            );
        }
        let mut rows = vec![
            ("Data type", type_text(object.type_code)),
            ("Access", access_text(object.access).into()),
            ("PDO mapping", pdo_text(object.pdo).into()),
        ];
        for (name, property) in [
            ("Default", &object.default),
            ("Parameter", &object.parameter),
            ("Minimum", &object.low_limit),
            ("Maximum", &object.high_limit),
        ] {
            if let Some(property) = property {
                rows.push((name, property.value.chars().take(512).collect()));
            }
        }
        rows.push(("Source line", object.line.to_string()));
        components::property_rows(ui, &rows);
    }

    pub(crate) fn selected_read_plan(
        &self,
        endpoint: canexus_plugin_canopen::canopen::sdo::client::Endpoint,
    ) -> Result<canexus_plugin_canopen::canopen::tools::live_read::ReadPlan, String> {
        if self.job.is_some() || self.error.is_some() {
            return Err("Description is loading or has an import error".into());
        }
        let loaded = self
            .loaded
            .as_ref()
            .ok_or("Import a device description first")?;
        if loaded.errors != 0 {
            return Err("Resolve description validation errors before a typed read".into());
        }
        self.check_endpoint(endpoint.channel, endpoint.node)?;
        let address = self
            .selected
            .ok_or("Select an Object Dictionary entry first")?;
        canexus_plugin_canopen::canopen::tools::live_read::ReadPlan::described(
            endpoint,
            &loaded.description,
            address,
        )
        .map_err(|error| format!("Selected object: {error:?}"))
    }

    /// Build a typed write plan from the selected validated description.
    pub(crate) fn selected_write_plan(
        &self,
        endpoint: canexus_plugin_canopen::canopen::sdo::client::Endpoint,
        value: &str,
    ) -> Result<canexus_plugin_canopen::canopen::tools::live_write::WritePlan, String> {
        if self.job.is_some() || self.error.is_some() {
            return Err("Description is loading or has an import error".into());
        }
        let loaded = self
            .loaded
            .as_ref()
            .ok_or("Import a device description first")?;
        if loaded.errors != 0 {
            return Err("Resolve description validation errors before a typed write".into());
        }
        self.check_endpoint(endpoint.channel, endpoint.node)?;
        let address = self
            .selected
            .ok_or("Select an Object Dictionary entry first")?;
        canexus_plugin_canopen::canopen::tools::live_write::WritePlan::described(
            endpoint,
            &loaded.description,
            address,
            value,
        )
        .map_err(|error| format!("Selected object: {error:?}"))
    }

    pub(crate) fn poll_import(&mut self, ui: &egui::Ui) {
        self.poll();
        if self.job.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(30));
        }
    }

    pub(crate) fn matches_target(&self, (channel, node): (ChannelId, NodeId)) -> bool {
        self.job.is_none()
            && self.error.is_none()
            && self.check_endpoint(channel, node).is_ok()
            && self
                .loaded
                .as_ref()
                .is_some_and(|loaded| loaded.description.node().is_none_or(|bound| bound == node))
    }

    fn show_bindings(&mut self, ui: &mut egui::Ui, target: Option<(ChannelId, NodeId)>) {
        if self.project_dir.is_none() {
            return;
        }
        let mut load = None;
        let mut remove = None;
        let bindings: Vec<_> = self
            .bindings
            .iter()
            .filter(|binding| {
                target.is_none_or(|(channel, node)| {
                    (channel.get(), node.get()) == (binding.channel, binding.node)
                })
            })
            .collect();
        if bindings.is_empty() {
            ui.weak("No device description assigned yet.");
            return;
        }
        ui.spacing_mut().item_spacing.x = 16.0;
        components::table(ui, "canopen-device-bindings", true, |ui| {
            for heading in ["Channel", "Node", "EDS / DCF", ""] {
                components::table_header(ui, heading);
            }
            ui.end_row();
            for binding in bindings {
                ui.label(crate::channel_names::label(binding.channel));
                ui.label(binding.node.to_string());
                ui.label(&binding.path);
                ui.horizontal(|ui| {
                    let idle = self.job.is_none();
                    if self.loaded_binding.as_ref() == Some(binding) {
                        components::status_with_icon(
                            ui,
                            StatusKind::Success,
                            ToolbarIcon::Success,
                            "Loaded",
                        );
                    } else if ui
                        .add_enabled(idle, icon_button(ToolbarIcon::Import, "Load"))
                        .clicked()
                    {
                        load = Some(binding.clone());
                    }
                    if ui
                        .add_enabled(idle, icon_button(ToolbarIcon::Delete, "Remove"))
                        .clicked()
                    {
                        remove = Some(binding.clone());
                    }
                });
                ui.end_row();
            }
        });
        if let Some(binding) = remove {
            self.bindings.retain(|entry| entry != &binding);
            if self.loaded_binding.as_ref() == Some(&binding) {
                self.loaded_binding = None;
                self.loaded = None;
                self.selected = None;
                self.live_pdo.invalidate();
            }
        }
        if let Some(binding) = load {
            self.path.clone_from(&binding.path);
            self.node = binding.node.to_string();
            self.binding_channel = binding.channel;
            self.start_binding(binding);
        }
        components::note(ui, "Saved with the project's CANopen widget.");
    }

    fn import_form(&mut self, ui: &mut egui::Ui, target: Option<(ChannelId, NodeId)>) {
        let idle = self.job.is_none();
        let project = self.project_dir.is_some();
        components::form_row(ui, "EDS/DCF file", |ui, label| {
            ui.add_enabled(
                idle,
                egui::TextEdit::singleline(&mut self.path)
                    .hint_text(if project {
                        "Path relative to the project"
                    } else {
                        "Absolute path"
                    })
                    .desired_width(components::path_field_width(ui))
                    .char_limit(MAX_PATH),
            )
            .labelled_by(label);
            if crate::file_picker::browse_button(ui, "Choose EDS/DCF file") {
                self.picker.open(
                    ui,
                    "Choose EDS/DCF file",
                    crate::file_picker::FileFilter {
                        extensions: &["eds", "dcf"],
                    },
                    &self.path,
                    self.project_dir.as_deref(),
                );
            }
        });
        if let Some(path) = self.picker.ui(ui) {
            if let Some(dir) = &self.project_dir {
                match crate::file_picker::project_relative(dir, &path) {
                    Ok(relative) => self.path = relative,
                    Err(error) => self.error = Some(error),
                }
            } else {
                self.path = path.display().to_string();
            }
        }
        if let Some((channel, node)) = target {
            self.binding_channel = channel.get();
            self.node = node.get().to_string();
            components::form_row(ui, "Assign to", |ui, _| {
                ui.label(format!(
                    "{} · Node {}",
                    crate::channel_names::label(channel.get()),
                    node.get()
                ));
            });
        } else {
            if project {
                components::form_row(ui, "CAN channel", |ui, label| {
                    let mut channel = self.binding_channel + 1;
                    ui.add_enabled(idle, egui::DragValue::new(&mut channel).range(1..=256))
                        .labelled_by(label);
                    self.binding_channel = channel - 1;
                });
            }
            components::form_row(ui, "Node ID", |ui, label| {
                ui.add_enabled(
                    idle,
                    egui::TextEdit::singleline(&mut self.node)
                        .hint_text("1–127")
                        .desired_width(60.0)
                        .char_limit(3),
                )
                .labelled_by(label);
                if !project {
                    ui.weak("Optional for DCF");
                }
            });
        }
        let action = if project {
            "Assign and load"
        } else {
            "Import description"
        };
        let ready = idle && !self.path.trim().is_empty();
        if components::button(ui, components::ButtonKind::Primary, action, ready).clicked() {
            self.start();
        }
    }

    pub(crate) fn show(&mut self, ui: &mut egui::Ui) {
        self.show_for(ui, None);
    }

    pub(crate) fn show_for(&mut self, ui: &mut egui::Ui, target: Option<(ChannelId, NodeId)>) {
        self.poll_import(ui);
        ui.spacing_mut().item_spacing.y = 6.0;
        components::section(
            ui,
            None,
            ToolbarIcon::Import,
            "Device description (EDS / DCF)",
            None,
            |ui| {
                self.import_form(ui, target);
                if self.job.is_some() {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading description…");
                    });
                    ui.ctx().request_repaint_after(Duration::from_millis(30));
                }
                if let Some(error) = &self.error {
                    components::status_with_icon(ui, StatusKind::Error, ToolbarIcon::Error, error);
                }
                self.show_bindings(ui, target);
                components::note(
                    ui,
                    "The file is only read. It does not show that a device is connected.",
                );
            },
        );
        let Some(loaded) = &self.loaded else {
            return;
        };
        ui.label(format!(
            "Loaded: {} · {} · {} · {} objects · {} errors · {} warnings",
            loaded.path.display(),
            match loaded.description.format() {
                Format::Eds => "EDS",
                Format::Dcf => "DCF",
            },
            loaded.description.node().map_or_else(
                || "no Node ID".into(),
                |node| format!("node {}", node.get())
            ),
            loaded.addresses.len(),
            loaded.errors,
            loaded.diagnostics.len() - loaded.errors
        ));
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.show_pdo, false, "Object Dictionary");
            ui.selectable_value(&mut self.show_pdo, true, "PDO mapping");
        });
        if self.show_pdo {
            self.pdo.show(ui, loaded);
            return;
        }
        self.show_object_picker(ui, false, false);
        let Some(loaded) = &self.loaded else { return };
        let row_height = components::table_row_content_height(ui).max(ui.spacing().interact_size.y);
        egui::CollapsingHeader::new(format!("Import diagnostics ({})", loaded.diagnostics.len()))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("canopen-import-diagnostics")
                    .max_height(140.0)
                    .show_rows(ui, row_height, loaded.diagnostics.len(), |ui, visible| {
                        for diagnostic in &loaded.diagnostics[visible] {
                            let text = format!(
                                "Line {} · {:?} · {:?}",
                                diagnostic.error.line, diagnostic.address, diagnostic.error.problem
                            );
                            if diagnostic.error.problem == Problem::Unsupported {
                                ui.label(text);
                            } else {
                                ui.colored_label(ui.visuals().error_fg_color, text);
                            }
                        }
                    });
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    const EDS: &str = include_str!("canopen_fixture.eds");

    fn description(text: &str) -> Description {
        Description::parse(
            text.as_bytes(),
            Format::Eds,
            NodeId::new(3),
            Limits::default(),
        )
        .unwrap()
    }

    fn await_load(workbench: &mut DescriptionWorkbench) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while workbench.job.is_some() {
            workbench.poll();
            assert!(Instant::now() < deadline, "description load timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn project_assignments_load_by_route_and_fail_closed_on_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("drive.eds"), EDS).unwrap();
        let mut workbench = DescriptionWorkbench {
            project_dir: Some(dir.path().to_path_buf()),
            path: "drive.eds".into(),
            node: "3".into(),
            ..Default::default()
        };
        workbench.start();
        await_load(&mut workbench);
        assert!(workbench.error.is_none());
        assert_eq!(workbench.selected_route(), Some((0, 3)));
        assert_eq!(workbench.bindings().len(), 1);
        assert!(workbench.matches_target((ChannelId::new(0), NodeId::new(3).unwrap())));
        assert!(!workbench.matches_target((ChannelId::new(0), NodeId::new(4).unwrap())));
        assert!(workbench
            .check_endpoint(ChannelId::new(0), NodeId::new(3).unwrap())
            .is_ok());
        assert!(workbench
            .check_endpoint(ChannelId::new(1), NodeId::new(3).unwrap())
            .is_err());
        assert!(workbench
            .check_endpoint(ChannelId::new(0), NodeId::new(4).unwrap())
            .is_err());

        workbench.binding_channel = 1;
        workbench.start();
        await_load(&mut workbench);
        assert_eq!(workbench.bindings().len(), 2);
        assert_eq!(workbench.selected_route(), Some((1, 3)));

        let bindings = workbench.bindings().to_vec();
        workbench.restore_bindings(None, Vec::new());
        assert!(workbench.loaded.is_none());
        workbench.restore_bindings(Some(dir.path().to_path_buf()), bindings);
        assert!(workbench.selected_route().is_none());
        workbench.select_target(ChannelId::new(1), NodeId::new(3));
        workbench.select_target(ChannelId::new(0), NodeId::new(3));
        await_load(&mut workbench);
        assert_eq!(workbench.selected_route(), Some((0, 3)));
        workbench.path = "missing.eds".into();
        workbench.node = "3".into();
        workbench.start();
        await_load(&mut workbench);
        assert!(workbench.error.is_some());
        assert!(workbench.selected_route().is_none());
        assert_eq!(workbench.bindings().len(), 2);
    }

    #[test]
    fn asynchronous_load_retains_previous_resource_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device.EDS");
        fs::write(&path, EDS).unwrap();
        let mut workbench = DescriptionWorkbench {
            path: path.display().to_string(),
            node: "3".into(),
            ..Default::default()
        };
        workbench.start();
        await_load(&mut workbench);
        let loaded = workbench.loaded.as_ref().unwrap();
        assert_eq!(loaded.description.node(), NodeId::new(3));
        assert_eq!(loaded.errors, 0);
        assert_eq!(
            loaded.filter("position"),
            [Address::new(0x1a00, 1), Address::new(0x2000, 0)]
        );
        assert_eq!(loaded.filter("2001:00"), [Address::new(0x2001, 0)]);
        workbench.path = dir.path().join("absent.eds").display().to_string();
        workbench.start();
        await_load(&mut workbench);
        assert!(workbench.error.is_some());
        assert_eq!(workbench.loaded.as_ref().unwrap().path, path);
        assert_eq!(fs::read_to_string(path).unwrap(), EDS);
    }

    #[test]
    fn import_is_bounded_and_dcf_identity_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device.dcf");
        let text = format!("{EDS}\n[DeviceComissioning]\nNodeID=5\n");
        fs::write(&path, &text).unwrap();
        assert_eq!(
            Loaded::read(path.clone(), None).unwrap().description.node(),
            NodeId::new(5)
        );
        assert!(Loaded::read(path, NodeId::new(6)).is_err());
        let large = dir.path().join("large.eds");
        let file = File::create(&large).unwrap();
        file.set_len(Limits::default().bytes as u64 + 1).unwrap();
        assert!(Loaded::read(large, None).is_err());
        assert!(Loaded::read(PathBuf::from("relative.eds"), None).is_err());
        assert!(Loaded::read(dir.path().to_path_buf(), None).is_err());
        assert!(selected_node("0").is_err());
        assert_eq!(selected_node(""), Ok(None));
    }

    #[test]
    fn mapping_edits_invalidate_old_results_and_restore_original() {
        let description = description(EDS);
        let mut draft = Draft::load(&description, Kind::Transmit, Number::new(1).unwrap()).unwrap();
        assert_eq!(draft.original_words, "20000020");
        assert_eq!(
            draft.decode("2A 00 00 00").unwrap()[0].value,
            Value::Unsigned(42)
        );
        draft.words = "20000020\n20000020".into();
        draft.edit();
        assert!(draft.decode("2A000000").is_err());
        draft.compile(&description).unwrap();
        let samples = draft.decode("010000002A000000").unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[1].value, Value::Unsigned(42));
        draft.words = "20000020\n20010020".into();
        assert!(draft.compile(&description).is_err());
        assert!(draft.mapping().is_none());
        draft.restore();
        assert_eq!(
            draft.decode("2A000000").unwrap()[0].value,
            Value::Unsigned(42)
        );
        assert_eq!(
            description.value(Address::new(0x2000, 0)).unwrap(),
            Some(Value::Unsigned(3))
        );
    }

    #[test]
    fn static_mapping_remains_decodable_but_is_not_editable() {
        let description = description(&EDS.replace("Granularity=8", "Granularity=0"));
        let mut draft = Draft::load(&description, Kind::Transmit, Number::new(1).unwrap()).unwrap();
        assert_eq!(draft.granularity, 0);
        assert!(draft.decode("01000000").is_ok());
        assert!(draft.compile(&description).is_err());
        draft.restore();
        assert!(draft.decode("01000000").is_ok());
    }

    #[test]
    fn malformed_payload_mapping_and_oversized_inputs_are_rejected() {
        for input in ["1", "ZZ", "é", "000000000000000000"] {
            assert!(payload(input).is_err());
        }
        for input in ["", "2000002", "2000002Z", "0x200000200"] {
            assert!(words(input).is_err());
        }
        assert!(words(&"20000001 ".repeat(65)).is_err());
        let description = description(EDS);
        let draft = Draft::load(&description, Kind::Transmit, Number::new(1).unwrap()).unwrap();
        assert!(draft.decode("00").is_err());
        assert!(Draft::load(&description, Kind::Transmit, Number::new(2).unwrap()).is_err());
    }

    #[test]
    fn imported_object_and_mapping_views_render_without_a_native_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("device.eds");
        fs::write(&path, EDS).unwrap();
        let mut workbench = DescriptionWorkbench {
            path: path.display().to_string(),
            node: "3".into(),
            ..Default::default()
        };
        workbench.start();
        await_load(&mut workbench);
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| workbench.show(ui));
        output.textures_delta.clear();
        workbench.show_pdo = true;
        workbench.pdo.draft = Some(
            Draft::load(
                &workbench.loaded.as_ref().unwrap().description,
                Kind::Transmit,
                Number::new(1).unwrap(),
            )
            .unwrap(),
        );
        let mut output = context.run_ui(egui::RawInput::default(), |ui| workbench.show(ui));
        output.textures_delta.clear();
        assert!(workbench.loaded.is_some());
    }
}
