//! Nonblocking, explicit single-read UI over the capture-owned TX link.

use crate::toolbar_icons::{icon_button, ToolbarIcon};
use crate::{
    canopen_description::DescriptionWorkbench,
    capture::TxLink,
    send_engine::{
        canopen::{SdoPhase, SdoRequest, SdoStatus},
        TxCommand,
    },
};
use canexus_core::event::ChannelId;
use canexus_plugin_canopen::canopen::{
    dictionary::{Access, Address, DataType, Value},
    tools::live_read::{physical::Plan, Interpretation, ReadPlan},
    NodeId,
};
use canexus_studio::design_system::components::{self, StatusKind};
use eframe::egui;
use std::time::Duration;

pub(super) struct Form {
    target: Option<(ChannelId, NodeId)>,
    draft_address: Option<Address>,
    index: String,
    subindex: String,
    described: bool,
    write: bool,
    value: String,
    consent: bool,
    write_consent: bool,
    confirmed_plan: Option<Plan>,
    notice: Option<String>,
    assigned_route: Option<(u32, u8)>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            target: None,
            draft_address: None,
            index: "1000".into(),
            subindex: "00".into(),
            described: false,
            write: false,
            value: String::new(),
            consent: false,
            write_consent: false,
            confirmed_plan: None,
            notice: None,
            assigned_route: None,
        }
    }
}

fn hex(text: &str) -> Option<u16> {
    let text = text.trim();
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u16::from_str_radix(digits, 16).ok()
}

fn address(index: &str, subindex: &str) -> Option<Address> {
    let index = hex(index).filter(|index| *index != 0)?;
    let subindex = u8::try_from(hex(subindex)?).ok()?;
    Some(Address::new(index, subindex))
}

fn display_value(interpretation: Interpretation, bytes: &[u8]) -> String {
    match interpretation {
        Interpretation::Scalar(value) => match value {
            Value::Boolean(v) => v.to_string(),
            Value::Signed(v) => v.to_string(),
            Value::Unsigned(v) => v.to_string(),
            Value::Real32Bits(v) => f32::from_bits(v).to_string(),
            Value::Real64Bits(v) => f64::from_bits(v).to_string(),
        },
        Interpretation::Raw => {
            let prefix = &bytes[..bytes.len().min(16)];
            let suffix = if bytes.len() > prefix.len() {
                " …"
            } else {
                ""
            };
            format!("{prefix:02X?}{suffix}")
        }
        Interpretation::UnknownLength => "Length unknown".into(),
        Interpretation::InvalidScalar(_) => "Invalid scalar".into(),
    }
}

fn edit_bits(ui: &mut egui::Ui, draft: &mut String, bits: u32) -> bool {
    let mut changed = false;
    ui.collapsing("Bit editor", |ui| {
        let text = draft.trim();
        let parsed = if text.is_empty() {
            Ok(0)
        } else if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16)
        } else {
            text.parse::<u64>()
        };
        let Ok(mut value) = parsed else {
            ui.weak("Enter decimal or hexadecimal digits.");
            return;
        };
        if bits < 64 && value >= 1u64 << bits {
            ui.weak("Value exceeds object width.");
            return;
        }
        ui.monospace(format!("{value}  ·  0x{value:X}"));
        for byte in (0..bits / 8).rev() {
            ui.horizontal(|ui| {
                for bit in (byte * 8..byte * 8 + 8).rev() {
                    let mask = 1u64 << bit;
                    let set = value & mask != 0;
                    if ui
                        .selectable_label(set, if set { "1" } else { "0" })
                        .on_hover_text(format!("Bit {bit}"))
                        .clicked()
                    {
                        value ^= mask;
                        *draft = value.to_string();
                        changed = true;
                    }
                }
            });
        }
    });
    changed
}

/// Why SDO is unavailable, without hiding the offline description.
fn blocked(ui: &mut egui::Ui, reason: &str) {
    components::status_with_icon(ui, StatusKind::Warning, ToolbarIcon::Warning, reason);
}

impl Form {
    pub(super) fn reset_session(&mut self) {
        self.consent = false;
        self.write_consent = false;
        self.confirmed_plan = None;
        self.write = false;
        self.value.clear();
        self.notice = None;
        self.assigned_route = None;
        self.target = None;
        self.draft_address = None;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        tx: Option<&TxLink>,
        status: &SdoStatus,
        descriptions: &mut DescriptionWorkbench,
        heartbeat_ms: u32,
        target: (ChannelId, NodeId),
    ) {
        if self.target != Some(target) {
            self.reset_session();
            self.target = Some(target);
            self.described = descriptions.selected_address().is_some()
                || descriptions.selected_route().is_some();
        }
        let channel = tx.and_then(|link| {
            let device = link.target();
            let channels = device.transmit_channels();
            if device.is_physical() && device.channels().len() == 1 && channels.len() == 1 {
                Some(ChannelId::new(channels[0])).filter(|id| *id == target.0)
            } else {
                None
            }
        });
        let nmt_busy = tx.is_some_and(|link| link.nmt_status().busy());
        let armed = tx.is_some_and(TxLink::canopen_armed) && !nmt_busy;
        if nmt_busy {
            blocked(ui, "Wait for the pending NMT command before starting SDO.");
        }
        if channel.is_none() {
            blocked(
                ui,
                "SDO access is off: start a measurement with one physical, transmit-capable channel.",
            );
        } else if !armed {
            blocked(
                ui,
                "SDO access is off: the running measurement is not ready to transmit.",
            );
        }
        if tx.is_none() || !armed || status.used || status.busy() {
            self.consent = false;
            self.write_consent = false;
            self.confirmed_plan = None;
        }
        let assigned = descriptions.selected_route();
        if self.assigned_route != assigned {
            self.assigned_route = assigned;
            self.consent = false;
            self.write_consent = false;
            self.confirmed_plan = None;
            self.write = false;
            self.value.clear();
            self.described = assigned.is_some() || descriptions.selected_address().is_some();
        }
        let matches = descriptions.matches_target(target);
        if !matches {
            self.described = false;
            self.write = false;
            self.write_consent = false;
            self.value.clear();
            ui.weak("Assign a matching description in EDS / DCF for typed access.");
        }
        ui.add_enabled_ui(!status.busy(), |ui| {
            ui.horizontal_wrapped(|ui| {
                let typed = ui
                    .add_enabled_ui(matches, |ui| {
                        ui.selectable_value(&mut self.described, true, "EDS/DCF object")
                            .changed()
                    })
                    .inner;
                let raw = ui
                    .selectable_value(&mut self.described, false, "Raw read")
                    .on_hover_text("Read any address without a device description")
                    .changed();
                if raw {
                    self.write = false;
                }
                if raw || typed {
                    self.consent = false;
                    self.write_consent = false;
                    self.confirmed_plan = None;
                }
            });
            if !self.described && !self.write {
                ui.horizontal_wrapped(|ui| {
                    let label = ui.label("Object index (hex)");
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.index)
                                .desired_width(65.0)
                                .char_limit(6),
                        )
                        .labelled_by(label.id)
                        .changed()
                    {
                        self.consent = false;
                    }
                    let label = ui.label("Subindex (hex)");
                    if ui
                        .add(
                            egui::TextEdit::singleline(&mut self.subindex)
                                .desired_width(45.0)
                                .char_limit(4),
                        )
                        .labelled_by(label.id)
                        .changed()
                    {
                        self.consent = false;
                    }
                });
            }
        });
        let split =
            self.described && ui.available_width() >= 810.0 && descriptions.inspector_visible();
        if self.described {
            let mut picker = |ui: &mut egui::Ui| {
                ui.add_enabled_ui(!status.busy(), |ui| {
                    descriptions.show_object_picker(ui, true, split)
                });
            };
            if split {
                let max = ui.available_width() - 355.0;
                egui::Panel::left(ui.make_persistent_id("dictionary-list"))
                    .default_size(max)
                    .size_range(380.0..=max)
                    .resizable(true)
                    .show(ui, picker);
            } else {
                picker(ui);
            }
            if !descriptions.inspector_visible() {
                self.consent = false;
                self.write_consent = false;
                return;
            }
        }
        let margin = egui::Margin {
            left: if split { 8 } else { 0 },
            ..Default::default()
        };
        egui::Frame::new().inner_margin(margin).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("object-inspector")
                .show(ui, |ui| {
                    self.inspector(
                        ui,
                        tx,
                        status,
                        descriptions,
                        heartbeat_ms,
                        (channel, target, armed),
                    );
                });
        });
    }

    fn inspector(
        &mut self,
        ui: &mut egui::Ui,
        tx: Option<&TxLink>,
        status: &SdoStatus,
        descriptions: &DescriptionWorkbench,
        heartbeat_ms: u32,
        context: (Option<ChannelId>, (ChannelId, NodeId), bool),
    ) {
        let (channel, target, armed) = context;
        if self.described {
            descriptions.show_object_details(ui);
            ui.separator();
        }
        let selected = if self.described {
            descriptions.selected_address()
        } else {
            address(&self.index, &self.subindex)
        };
        if self.draft_address != selected {
            self.draft_address = selected;
            self.value.clear();
            self.write = false;
            self.consent = false;
            self.write_consent = false;
            self.confirmed_plan = None;
        }
        let current = match (&status.phase, status.plan) {
            (SdoPhase::Verified(result), Some(plan))
                if !plan.is_write()
                    && plan.endpoint().channel == target.0
                    && plan.endpoint().node == target.1
                    && Some(plan.address()) == selected =>
            {
                display_value(result.interpretation, &result.bytes)
            }
            _ => "No verified read".into(),
        };
        let object = self
            .described
            .then(|| descriptions.selected_object())
            .flatten();
        let editable = object.is_some_and(|o| {
            o.access == Access::ReadWrite
                && o.entry().is_some()
                && !matches!(o.address.index, 0x1010 | 0x1011)
        }) && !status.used
            && !status.busy();
        let previous_write = self.write;
        egui::Grid::new("live-sdo-values").show(ui, |ui| {
            ui.label("Current value");
            ui.monospace(current);
            if ui
                .add_enabled(
                    !status.busy()
                        && !status.used
                        && (!self.described
                            || object.is_some_and(|o| o.access != Access::WriteOnly)),
                    egui::Button::selectable(!self.write, "Read"),
                )
                .clicked()
            {
                self.write = false;
            }
            ui.end_row();
            ui.label("Write value");

            let edited = ui
                .add_enabled(
                    editable,
                    egui::TextEdit::singleline(&mut self.value)
                        .hint_text("EDS scalar")
                        .desired_width(140.0)
                        .char_limit(128),
                )
                .changed();
            if ui
                .add_enabled(editable, egui::Button::selectable(self.write, "Write"))
                .clicked()
                || edited
            {
                self.write = true;
            }
            ui.end_row();
        });
        if editable {
            if let Some(DataType::Unsigned(width)) =
                object.and_then(|o| o.entry()).map(|e| e.data_type)
            {
                if edit_bits(ui, &mut self.value, width.bits()) {
                    self.write = true;
                    self.write_consent = false;
                    self.consent = false;
                }
            }
        }
        if previous_write != self.write {
            self.consent = false;
            self.write_consent = false;
            self.confirmed_plan = None;
        }
        if self.write {
            ui.label("Writes require a fresh pre-operational heartbeat and a selected read/write scalar. Acknowledgement is not readback or persistence.");
        }
        let plan = channel.map(|channel| {
            let endpoint = TxLink::canopen_endpoint(channel, target.1);
            if self.write {
                descriptions
                    .selected_write_plan(endpoint, &self.value)
                    .map(Plan::Write)
            } else if self.described {
                descriptions.selected_read_plan(endpoint).map(Plan::Read)
            } else {
                address(&self.index, &self.subindex)
                    .ok_or_else(|| "Enter a nonzero index and 8-bit subindex in hex".into())
                    .and_then(|address| {
                        ReadPlan::raw(endpoint, address)
                            .map(Plan::Read)
                            .map_err(|error| format!("{error:?}"))
                    })
            }
        });
        let current_plan = plan
            .as_ref()
            .and_then(|result| result.as_ref().ok())
            .copied();
        if self.confirmed_plan != current_plan {
            self.consent = false;
            self.write_consent = false;
            self.confirmed_plan = current_plan;
        }
        match &plan {
            Some(Ok(plan)) => {
                let address = plan.address();
                ui.label(format!(
                    "CAN {} · Node {} · {:04X}:{:02X} · {:?}",
                    plan.endpoint().channel.get() + 1,
                    plan.endpoint().node.get(),
                    address.index,
                    address.subindex,
                    plan.data_type()
                ));
                if let Plan::Write(write) = plan {
                    ui.label(format!(
                        "Exact requested value: {:?} · bytes {:02X?}",
                        write.value(),
                        write.bytes()
                    ));
                }
            }
            Some(Err(error)) => {
                ui.label(error);
            }
            None => {}
        }
        ui.add_enabled(
                armed && channel.is_some() && !status.busy() && !status.used,
                egui::Checkbox::new(&mut self.consent, "I confirm a dedicated bench, no other SDO master, and known default SDO support for this node"),
            );
        if self.write {
            ui.add_enabled(
                armed && self.consent && current_plan.is_some() && !status.busy() && !status.used,
                egui::Checkbox::new(
                    &mut self.write_consent,
                    "I explicitly authorize changing this exact node, object and value",
                ),
            );
        }
        let enabled = armed
            && self.consent
            && (!self.write || self.write_consent)
            && !status.busy()
            && !status.used
            && current_plan.is_some();
        components::note(
            ui,
            "Reads and writes send CAN frames. One operation per measurement, no automatic retry.",
        );
        let action = if self.write {
            "Write live SDO"
        } else {
            "Read live SDO"
        };
        if ui.add_enabled(enabled, egui::Button::new(action)).clicked() {
            if let (Some(link), Some(Ok(plan))) = (tx, plan) {
                let command = TxCommand::CanopenSdo(SdoRequest {
                    plan,
                    heartbeat_timeout: Duration::from_millis(u64::from(heartbeat_ms)),
                    exclusive_bench: self.consent,
                    write_confirmed: self.write && self.write_consent,
                });
                self.notice = Some(match link.send(command) {
                    Ok(()) => "SDO queued for worker preflight".into(),
                    Err(error) => format!("SDO not queued: {error:?}"),
                });
                self.consent = false;
                self.write_consent = false;
            }
        }
        if status.busy() {
            if let Some(link) = tx {
                if ui
                    .add(icon_button(ToolbarIcon::Stop, "Cancel SDO (Stop all TX)"))
                    .clicked()
                {
                    link.request_stop_all();
                }
            }
        }
        if let Some(notice) = &self.notice {
            ui.label(notice);
        }
        if let Some(plan) = status.plan {
            let address = plan.address();
            ui.label(format!(
                "Operation: CAN {} / node {} / {:04X}:{:02X}",
                plan.endpoint().channel.get() + 1,
                plan.endpoint().node.get(),
                address.index,
                address.subindex
            ));
        }
        match &status.phase {
            SdoPhase::Idle => {}
            SdoPhase::Preparing => {
                ui.spinner();
                ui.label("Preflight: waiting for fresh heartbeat and actual receive drain");
            }
            SdoPhase::Active(state) => {
                ui.spinner();
                ui.label(state);
            }
            SdoPhase::AwaitingDrain => {
                ui.label(
                    "Protocol response received — awaiting final hardware and subscriber drain",
                );
            }
            SdoPhase::Failed(reason) => {
                ui.colored_label(ui.visuals().error_fg_color, reason);
                if status.plan.is_some_and(|plan| plan.is_write()) {
                    ui.label("Write outcome unverified. If a frame reached the ECU, the value may have changed. No retry or rollback was sent.");
                }
            }
            SdoPhase::Verified(result) | SdoPhase::Acknowledged(result) => {
                let bytes = &result.bytes;
                let interpretation = result.interpretation;
                let completion = result.completion;
                let echo = result.echo;
                if matches!(&status.phase, SdoPhase::Acknowledged(_)) {
                    ui.label("Physical SDO download acknowledged — readback and persistence not verified");
                } else {
                    ui.label("Verified physical SDO upload");
                }
                ui.label(format!(
                    "Meaningful length: {:?}; interpretation: {interpretation:?}",
                    completion.size
                ));
                ui.label(format!(
                    "RX seq {} · ticks {} · domain {} · {:?}",
                    completion.response.event.sequence,
                    completion.response.timestamp.ticks,
                    completion.response.timestamp.domain.get(),
                    completion.response.timestamp.origin
                ));
                ui.label(format!(
                    "TX echo seq {} · ticks {} · domain {} · {:?}",
                    echo.id.sequence,
                    echo.timestamp.ticks,
                    echo.timestamp.domain.get(),
                    echo.timestamp.origin
                ));
                egui::ScrollArea::vertical()
                    .id_salt("physical-sdo-bytes")
                    .max_height(160.0)
                    .show_rows(ui, 20.0, bytes.len().div_ceil(16), |ui, rows| {
                        for row in rows {
                            let start = row * 16;
                            let end = (start + 16).min(bytes.len());
                            let data = bytes[start..end]
                                .iter()
                                .map(|byte| format!("{byte:02X}"))
                                .collect::<Vec<_>>()
                                .join(" ");
                            ui.monospace(format!("{start:04X}  {data}"));
                        }
                    });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspector_formats_scalar_and_limits_raw_preview() {
        assert_eq!(
            display_value(Interpretation::Scalar(Value::Signed(-12)), &[]),
            "-12"
        );
        assert_eq!(
            display_value(
                Interpretation::Scalar(Value::Real32Bits(1.5_f32.to_bits())),
                &[]
            ),
            "1.5"
        );
        assert_eq!(
            display_value(Interpretation::Raw, &[0xA5; 512])
                .matches("A5")
                .count(),
            16
        );
    }

    #[test]
    fn address_validation_is_hex_and_bounded() {
        assert_eq!(address("0x2000", "ff"), Some(Address::new(0x2000, 0xff)));
        assert_eq!(address("0000", "0"), None);
        assert_eq!(address("10000", "0"), None);
        assert_eq!(address("2000", "100"), None);
        assert_eq!(address("xyz", "0"), None);
    }
}
