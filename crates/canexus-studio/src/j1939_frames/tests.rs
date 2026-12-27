use super::*;
use crate::{
    j1939_transport::{
        tests::{config_dbc, frame, slot},
        TransferCollector,
    },
    trace_profile::transfer_interpretation,
    trace_style::RowKind,
};
use canexus_core::can::{CanFrameFlags, CanId};

/// Name, kind and interpretation as the Trace shows them.
type Shown = (Option<String>, RowKind, Option<String>);

fn shown(dbc: &[DbcSlot], collector: &TransferCollector, event: &Observed<CanFrame>) -> Shown {
    let view = ViewContext {
        dbc,
        transfers: Some(collector.log()),
        ..ViewContext::default()
    };
    (
        view.frame_name(event).map(|name| name.to_string()),
        view.row_kind(event),
        transfer_interpretation(&view, event),
    )
}

/// Shows a single frame on a channel with a J1939 DBC.
fn single(id: u32, data: &[u8]) -> (String, RowKind, String) {
    let event = frame(1, 0, id, data);
    let (name, kind, text) = shown(&[config_dbc(1)], &TransferCollector::default(), &event);
    (name.unwrap(), kind, text.unwrap())
}

fn expected(name: &str, kind: RowKind, text: &str) -> (String, RowKind, String) {
    (name.to_owned(), kind, text.to_owned())
}

#[test]
fn control_messages_are_named_and_explained() {
    for (id, data, name, kind, text) in [
        (
            0x18EA_00F9,
            &[0xEC, 0xFE, 0x00][..],
            "PGN request",
            RowKind::Observed(Role::Request, Status::Neutral),
            "Vehicle identification (PGN 0xFEEC) requested from 0x00",
        ),
        // The DBC names the requested application message.
        (
            0x18EA_FFF9,
            &[0xE3, 0xFE, 0x00],
            "PGN request",
            RowKind::Observed(Role::Request, Status::Neutral),
            "EngineConfig (PGN 0xFEE3) requested from all",
        ),
        (
            0x18E8_FF00,
            &[0, 0xFF, 0xFF, 0xFF, 0xF9, 0xCC, 0xFE, 0x00],
            "Acknowledgement",
            RowKind::Observed(Role::Response, Status::Good),
            "Accepted: DM3 clear previous faults (PGN 0xFECC), asked by 0xF9",
        ),
        (
            0x18E8_FF00,
            &[1, 0xFF, 0xFF, 0xFF, 0xFF, 0xF1, 0xFE, 0x00],
            "Negative acknowledgement",
            RowKind::Observed(Role::Response, Status::Bad),
            "Refused or not supported: PGN 0xFEF1",
        ),
        (
            0x18EE_FF21,
            &[0x39, 0x30, 0x40, 0x05, 0x08, 0x03, 0x00, 0x80],
            "Address claimed",
            RowKind::Message,
            "0x21 is manufacturer 42, function 3, instance 1, identity 12345",
        ),
        (
            0x18EE_FFFE,
            &[0x39, 0x30, 0x40, 0x05, 0x08, 0x03, 0x00, 0x80],
            "Cannot claim address",
            RowKind::Message,
            "No address for manufacturer 42, function 3, instance 1, identity 12345",
        ),
        (
            0x18FE_CA00,
            &[0x04, 0xFF, 0x64, 0x00, 0x04, 0x05, 0xFF, 0xFF],
            "DM1 active faults",
            RowKind::Message,
            "1 active fault, Amber warning (AWL) on: SPN 100 FMI 4 (5\u{d7})",
        ),
        (
            0x18FE_CB00,
            &[0x00, 0xFF, 0, 0, 0, 0, 0xFF, 0xFF],
            "DM2 previous faults",
            RowKind::Message,
            "No previous faults",
        ),
        (
            0x18C3_F900,
            &[19, 1, 0xFF, 0xFF, 0xFF, 0x64, 0x00, 0x04],
            "DM22 refused",
            RowKind::Observed(Role::Response, Status::Bad),
            "Clearing refused with reason 1: active fault SPN 100 FMI 4",
        ),
        // A wrong payload keeps the name and is not guessed.
        (
            0x18EA_00F9,
            &[0xEC],
            "PGN request",
            RowKind::Message,
            "Payload does not have the format of this message",
        ),
    ] {
        assert_eq!(single(id, data), expected(name, kind, text));
    }
}

#[test]
fn directed_transfers_name_the_sender_of_the_data() {
    // Two messages of one group; only the sender tells them apart.
    let dbc = [slot(
        1,
        &[(0x18FE_E321, "FromEngine"), (0x18FE_E302, "FromBrake")],
        true,
    )];
    let text = |id, data: &[u8]| {
        let event = frame(1, 0, id, data);
        shown(&dbc, &TransferCollector::default(), &event)
            .2
            .unwrap()
    };
    let group = "FromEngine (PGN 0xFEE3)";
    let cts = |packets| [17, packets, 1, 255, 255, 0xE3, 0xFE, 0];
    assert_eq!(
        text(0x1CEC_0221, &[16, 10, 0, 2, 2, 0xE3, 0xFE, 0]),
        format!("{group} to 0x02, 10 bytes in 2 packets")
    );
    assert_eq!(
        text(0x1CEC_2102, &cts(2)),
        format!("Send 2 packets from number 1 of {group}")
    );
    assert_eq!(text(0x1CEC_2102, &cts(0)), format!("Wait with {group}"));
    assert_eq!(
        text(0x1CEC_2102, &[19, 10, 0, 2, 255, 0xE3, 0xFE, 0]),
        format!("Received {group}, 10 bytes in 2 packets")
    );
    assert_eq!(
        text(0x1CEC_2102, &[255, 3, 255, 255, 255, 0xE3, 0xFE, 0]),
        "Aborted with reason 3: PGN 0xFEE3"
    );
    assert_eq!(text(0x1CEB_0221, &[2, 0, 0, 0, 0, 0, 0, 0]), "Packet 2");
}

#[test]
fn a_fault_list_of_several_frames_is_shown_on_its_last_frame() {
    // 22 bytes: lamps and five faults.
    let mut payload = vec![0x40, 0xFF];
    for spn in 1..=5 {
        payload.extend([spn, 0, 2, 1]);
    }
    let mut events = vec![frame(
        1,
        0,
        0x1CEC_FF21,
        &[32, 22, 0, 4, 255, 0xCA, 0xFE, 0],
    )];
    for (index, bytes) in payload.chunks(7).enumerate() {
        let mut data = [0xFF; 8];
        data[0] = index as u8 + 1;
        data[1..=bytes.len()].copy_from_slice(bytes);
        let sequence = index as u64 + 2;
        events.push(frame(sequence, sequence * 50, 0x1CEB_FF21, &data));
    }
    let dbc = [config_dbc(1)];
    let mut collector = TransferCollector::default();
    collector.observe(&events[..2]);
    let some = |name: &str, text: &str| {
        (
            Some(name.to_owned()),
            RowKind::Observed(Role::Transport, Status::Neutral),
            Some(text.to_owned()),
        )
    };
    assert_eq!(
        shown(&dbc, &collector, &events[0]),
        some(
            "TP.CM BAM",
            "DM1 active faults (PGN 0xFECA) to all, 22 bytes in 4 packets"
        )
    );
    assert_eq!(
        shown(&dbc, &collector, &events[1]),
        some("TP.DT", "Packet 1")
    );

    collector.observe(&events[2..]);
    assert_eq!(
        shown(&dbc, &collector, &events[0]),
        some(
            "TP.CM BAM",
            "Part of DM1 active faults (PGN 0xFECA) from 0x21, complete in frame 5"
        )
    );
    let (name, kind, text) = shown(&dbc, &collector, &events[4]);
    assert_eq!(
        (name.as_deref(), kind),
        (Some("DM1 active faults"), RowKind::Message)
    );
    assert_eq!(
        text.unwrap(),
        "5 active faults, Malfunction (MIL) on: SPN 1 FMI 2 (1\u{d7}), SPN 2 FMI 2 (1\u{d7}), \
         SPN 3 FMI 2 (1\u{d7}), SPN 4 FMI 2 (1\u{d7}) \u{2026} +1 more"
    );
}

#[test]
fn without_the_observer_only_the_dbc_describes_a_transfer() {
    use crate::trace_observers::Settings;
    let events = [
        frame(1, 0, 0x1CEC_FF21, &[32, 9, 0, 2, 255, 0xE3, 0xFE, 0]),
        frame(2, 50, 0x1CEB_FF21, &[1, 7, 0, 0, 0, 0, 0, 0]),
        frame(3, 100, 0x1CEB_FF21, &[2, 0, 4, 255, 255, 255, 255, 255]),
    ];
    let dbc = [config_dbc(1)];
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let mut observers = Settings::default();
    observers.set_enabled("org.canexus.j1939", false);
    let view = ViewContext {
        dbc: &dbc,
        transfers: Some(collector.log()),
        observers: &observers,
        ..ViewContext::default()
    };
    assert_eq!(view.row_kind(&events[0]), RowKind::Raw);
    assert_eq!(transfer_interpretation(&view, &events[0]), None);
    let last = &events[2];
    assert_eq!(view.frame_name(last).unwrap().to_string(), "EngineConfig");
    let with = ViewContext {
        observers: &[],
        ..view
    };
    let signals = transfer_interpretation(&view, last);
    assert!(signals.as_deref().unwrap().contains("First"));
    assert_eq!(signals, transfer_interpretation(&with, last));
}

#[test]
fn only_j1939_channels_are_interpreted_and_the_dbc_comes_first() {
    let faults = [0x04, 0xFF, 0x64, 0x00, 0x04, 0x05, 0xFF, 0xFF];
    let event = frame(1, 0, 0x18FE_CA00, &faults);
    let none = TransferCollector::default();
    let raw = (None, RowKind::Raw, None);

    assert_eq!(shown(&[], &none, &event), raw);
    let other = slot(1, &[(0x18FE_E300, "EngineConfig")], false);
    assert_eq!(shown(&[other], &none, &event), raw);
    let mut disabled = config_dbc(1);
    disabled.enabled = false;
    assert_eq!(shown(&[disabled], &none, &event), raw);

    let own = slot(1, &[(0x18FE_CA00, "MyFaults")], true);
    let (name, kind, text) = shown(&[own], &none, &event);
    assert_eq!(
        (name.as_deref(), kind),
        (Some("MyFaults"), RowKind::Message)
    );
    assert_eq!(text, None, "the signals of the DBC are shown");

    // CAN FD, 11-bit identifiers and the extended data page are no J1939.
    let set = [config_dbc(1)];
    let mut fd = event;
    fd.value = CanFrame::new(event.value.id(), CanFrameFlags::FD, 8, &faults).unwrap();
    assert_eq!(shown(&set, &none, &fd), raw);
    let mut standard = event;
    let id = CanId::standard(0x6CA).unwrap();
    standard.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &faults).unwrap();
    assert_eq!(shown(&set, &none, &standard), raw);
    let extended_page = frame(1, 0, 0x1AFE_CA00, &faults);
    assert_eq!(shown(&set, &none, &extended_page), raw);
}

#[test]
fn the_inspector_shows_identifier_fields_and_the_whole_list() {
    let set = [config_dbc(1)];
    let view = ViewContext {
        dbc: &set,
        ..ViewContext::default()
    };
    let texts = |event: &Observed<CanFrame>| {
        let context = egui::Context::default();
        let mut output = context.run_ui(egui::RawInput::default(), |ui| {
            inspector_section(ui, event, &view);
        });
        output.textures_delta.clear();
        let mut found = Vec::new();
        for shape in output.shapes {
            if let egui::Shape::Text(text) = shape.shape {
                found.push(text.galley.text().to_owned());
            }
        }
        found
    };
    let faults = [0x04, 0xFF, 0x64, 0x00, 0x04, 0x05, 0xFF, 0xFF];
    let found = texts(&frame(1, 0, 0x18FE_CA21, &faults));
    for expected in [
        "DM1 active faults (PGN 0xFECA)",
        "0x21",
        "All",
        "6",
        "Amber warning (AWL)",
        "On \u{b7} Unavailable / no flash",
        "Faults (1)",
    ] {
        assert!(found.iter().any(|text| text == expected), "{found:?}");
    }
    // Application messages show the identifier fields only.
    let found = texts(&frame(1, 0, 0x18FE_E321, &[0; 8]));
    assert!(found.contains(&"EngineConfig (PGN 0xFEE3)".to_owned()));
    assert!(!found.contains(&"Amber warning (AWL)".to_owned()));
    let mut standard = frame(1, 0, 0x18FE_CA21, &faults);
    let id = CanId::standard(0x100).unwrap();
    standard.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &faults).unwrap();
    assert!(texts(&standard).is_empty());
}
