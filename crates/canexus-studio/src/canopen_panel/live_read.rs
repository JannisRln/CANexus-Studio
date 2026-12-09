//! Nonblocking, explicit single-read UI over the capture-owned TX link.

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
    dictionary::Address,
    tools::live_read::{physical::Plan, ReadPlan},
    NodeId,
};
use eframe::egui;
use std::time::Duration;

pub(super) struct Form {
    node: u8,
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
            node: 1,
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

impl Form {
    pub(super) fn reset_session(&mut self) {
        self.consent = false;
        self.write_consent = false;
        self.confirmed_plan = None;
        self.write = false;
        self.value.clear();
        self.notice = None;
        self.assigned_route = None;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        tx: Option<&TxLink>,
        status: &SdoStatus,
        descriptions: &mut DescriptionWorkbench,
        heartbeat_ms: u32,
    ) {
        ui.label("Explicit SDO upload or typed download on a dedicated single-channel CANopen bench. Both send CAN frames. One admitted operation per capture; no automatic retry.");
        let channel = tx.and_then(|link| {
            let target = link.target();
            let channels = target.transmit_channels();
            if target.is_physical() && target.channels().len() == 1 && channels.len() == 1 {
                Some(ChannelId::new(channels[0]))
            } else {
                None
            }
        });
        let nmt_busy = tx.is_some_and(|link| link.nmt_status().busy());
        let armed = tx.is_some_and(TxLink::canopen_armed) && !nmt_busy;
        if nmt_busy {
            ui.label("Wait for the pending NMT command before starting SDO.");
        }
        if channel.is_none() {
            ui.label("Start a single physical transmit-capable channel to enable active SDO.");
        } else if !armed {
            ui.label("Start a transmit-capable measurement; check its TX readiness.");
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
            if let Some((_, node)) = assigned {
                self.node = node;
                self.described = true;
            }
        }
        ui.add_enabled_ui(!status.busy() && !status.used, |ui| {
            ui.horizontal_wrapped(|ui| {
                let label = ui.label("Live SDO node ID");
                if ui
                    .add(egui::DragValue::new(&mut self.node).range(1..=127))
                    .labelled_by(label.id)
                    .changed()
                {
                    self.consent = false;
                }
                let raw = ui
                    .selectable_value(&mut self.described, false, "Raw read")
                    .changed();
                let typed = ui
                    .selectable_value(&mut self.described, true, "EDS/DCF object")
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
            let previous_write = self.write;
            ui.horizontal(|ui| {
                ui.label("Operation");
                ui.selectable_value(&mut self.write, false, "Read");
                ui.selectable_value(&mut self.write, true, "Write");
            });
            if previous_write != self.write {
                self.consent = false;
                self.write_consent = false;
                self.confirmed_plan = None;
            }
            if self.write {
                self.described = true;
                ui.label("Writes require a fresh pre-operational heartbeat and a selected read/write scalar. Acknowledgement is not readback or persistence.");
                let label = ui.label("New value (EDS scalar syntax)");
                ui.add(egui::TextEdit::singleline(&mut self.value).char_limit(128))
                    .labelled_by(label.id);
            }
            if self.described {
                if let Some((bound_channel, node)) = descriptions.selected_route() {
                    ui.label(format!(
                        "Assigned device: CAN {} / node {node}",
                        bound_channel + 1
                    ));
                    if ui.button("Use assigned node").clicked() {
                        self.node = node;
                        self.consent = false;
                        self.write_consent = false;
                    }
                }
                descriptions.show_object_picker(ui);
                if let Some(summary) = descriptions.object_summary() {
                    ui.label(summary);
                }
            }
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
        let plan = channel.and_then(|channel| {
            let endpoint = TxLink::canopen_endpoint(channel, NodeId::new(self.node)?);
            Some(if self.write {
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
            })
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
                if ui.button("Cancel SDO (Stop all TX)").clicked() {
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
    fn address_validation_is_hex_and_bounded() {
        assert_eq!(address("0x2000", "ff"), Some(Address::new(0x2000, 0xff)));
        assert_eq!(address("0000", "0"), None);
        assert_eq!(address("10000", "0"), None);
        assert_eq!(address("2000", "100"), None);
        assert_eq!(address("xyz", "0"), None);
    }
}
