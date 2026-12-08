//! Nonblocking, explicit single-read UI over the capture-owned TX link.

use crate::{
    canopen_description::DescriptionWorkbench,
    capture::TxLink,
    send_engine::{
        canopen::{ReadPhase, ReadRequest, ReadStatus},
        TxCommand,
    },
};
use canexus_core::{
    canopen::{dictionary::Address, tools::live_read::ReadPlan, NodeId},
    event::ChannelId,
};
use eframe::egui;
use std::time::Duration;

pub(super) struct Form {
    node: u8,
    index: String,
    subindex: String,
    described: bool,
    consent: bool,
    notice: Option<String>,
}

impl Default for Form {
    fn default() -> Self {
        Self {
            node: 1,
            index: "1000".into(),
            subindex: "00".into(),
            described: false,
            consent: false,
            notice: None,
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
        self.notice = None;
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        tx: Option<&TxLink>,
        status: &ReadStatus,
        descriptions: &DescriptionWorkbench,
        heartbeat_ms: u32,
    ) {
        ui.label("Read-only upload on a dedicated single-channel CANopen bench. A read sends CAN frames. One admitted operation per capture; no automatic retry.");
        let channel = tx.and_then(|link| {
            let target = link.target();
            let channels = target.transmit_channels();
            if target.is_physical() && target.channels().len() == 1 && channels.len() == 1 {
                Some(ChannelId::new(channels[0]))
            } else {
                None
            }
        });
        let armed = tx.is_some_and(TxLink::canopen_armed);
        if channel.is_none() {
            ui.label("Start a single physical transmit-capable channel to enable active SDO.");
        } else if !armed {
            ui.label("Arm the physical channel in the central Send panel first.");
        }
        if tx.is_none() || !armed || status.used || status.busy() {
            self.consent = false;
        }
        ui.add_enabled_ui(!status.busy() && !status.used, |ui| {
            ui.horizontal_wrapped(|ui| {
                let label = ui.label("Live read node ID");
                if ui
                    .add(egui::DragValue::new(&mut self.node).range(1..=127))
                    .labelled_by(label.id)
                    .changed()
                {
                    self.consent = false;
                }
                if ui
                    .checkbox(&mut self.described, "Use selected EDS/DCF object")
                    .changed()
                {
                    self.consent = false;
                }
            });
            if !self.described {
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
            Some(if self.described {
                descriptions.selected_read_plan(endpoint)
            } else {
                address(&self.index, &self.subindex)
                    .ok_or_else(|| "Enter a nonzero index and 8-bit subindex in hex".into())
                    .and_then(|address| {
                        ReadPlan::raw(endpoint, address).map_err(|error| format!("{error:?}"))
                    })
            })
        });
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
        let enabled =
            armed && self.consent && !status.busy() && !status.used && matches!(&plan, Some(Ok(_)));
        if ui
            .add_enabled(enabled, egui::Button::new("Read live SDO"))
            .clicked()
        {
            if let (Some(link), Some(Ok(plan))) = (tx, plan) {
                let command = TxCommand::CanopenRead(ReadRequest {
                    plan,
                    heartbeat_timeout: Duration::from_millis(u64::from(heartbeat_ms)),
                    exclusive_bench: self.consent,
                });
                self.notice = Some(match link.send(command) {
                    Ok(()) => "Read queued for worker preflight".into(),
                    Err(error) => format!("Read not queued: {error:?}"),
                });
                self.consent = false;
            }
        }
        if status.busy() {
            if let Some(link) = tx {
                if ui.button("Cancel read (Stop all TX)").clicked() {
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
            ReadPhase::Idle => {}
            ReadPhase::Preparing => {
                ui.spinner();
                ui.label("Preflight: waiting for fresh heartbeat and actual receive drain");
            }
            ReadPhase::Active(state) => {
                ui.spinner();
                ui.label(state);
            }
            ReadPhase::AwaitingDrain => {
                ui.label(
                    "Protocol response received — awaiting final hardware and subscriber drain",
                );
            }
            ReadPhase::Failed(reason) => {
                ui.colored_label(ui.visuals().error_fg_color, reason);
            }
            ReadPhase::Verified(result) => {
                let bytes = &result.bytes;
                let interpretation = result.interpretation;
                let completion = result.completion;
                let echo = result.echo;
                ui.label("Verified physical SDO upload");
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
