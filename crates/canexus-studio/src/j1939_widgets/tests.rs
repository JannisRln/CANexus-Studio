use super::*;
use crate::j1939_transport::{
    tests::{broadcast, frame},
    TransferCollector,
};
use canexus_core::{can::CanFrame, event::EventDirection, event::Observed};

const NAME: u64 = 0x8000_0A00_1230_0005;

fn claim(sequence: u64, address: u32, name: u64) -> Observed<CanFrame> {
    frame(
        sequence,
        sequence * 1000,
        0x18EE_FF00 | address,
        &name.to_le_bytes(),
    )
}

/// DM1 (0xFECA) or DM2 (0xFECB) of `address` with one fault, amber lamp on.
fn fault(sequence: u64, group: u32, address: u32, spn: u8) -> Observed<CanFrame> {
    let data = [0x04, 0xFF, spn, 0, 4, 5, 0xFF, 0xFF];
    frame(
        sequence,
        sequence * 1000,
        0x1800_0000 | (group << 8) | address,
        &data,
    )
}

fn snapshot(events: &[Observed<CanFrame>]) -> (TransferCollector, Snapshot) {
    let mut collector = TransferCollector::default();
    collector.observe(events);
    let mut snapshot = Snapshot {
        transfers: collector.log().clone(),
        ..Snapshot::default()
    };
    snapshot.time_origins.record_first(events);
    (collector, snapshot)
}

fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
    match shape {
        egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
        egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, texts)),
        _ => {}
    }
}

fn shown(view: &mut J1939View, kind: &str, snapshot: &Snapshot) -> String {
    let context = egui::Context::default();
    let mut texts = Vec::new();
    // The first passes load fonts and measure the table.
    for _ in 0..4 {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 900.0),
            )),
            ..Default::default()
        };
        let mut output = context.run_ui(input, |ui| view.show(ui, kind, snapshot));
        output.textures_delta.clear();
        texts.clear();
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut texts);
        }
    }
    texts.join("\n")
}

fn status(snapshot: &Snapshot, address: u8) -> String {
    let rows = J1939View::default().rows(snapshot);
    let row = rows.iter().find(|row| row.address == address).unwrap();
    row.status().1
}

#[test]
fn the_explorer_lists_every_sender_and_what_it_claims() {
    let mut own = frame(2, 2000, 0x18EA_FFF9, &[0xCA, 0xFE, 0]);
    own.direction = EventDirection::Tx;
    let events = [
        frame(1, 1000, 0x0CF0_0400, &[0; 8]),
        own,
        claim(3, 0x10, NAME),
        claim(4, 0x20, NAME),
        claim(5, 0x30, NAME + 1),
        claim(6, 0x30, NAME + 2),
        claim(7, 0x40, NAME + 3),
        claim(8, 0xFE, NAME + 3),
    ];
    let (mut collector, snapshot) = snapshot(&events);
    for (address, expected) in [
        (0x00, "Sends without claim"),
        (0xF9, "Sent by CANexus"),
        (0x10, "Moved to 0x20"),
        (0x20, "Claimed, was 0x10"),
        (0x30, "Address conflict"),
        (0x40, "Gave up its address"),
    ] {
        assert_eq!(status(&snapshot, address), expected);
    }

    let mut view = J1939View::default();
    let text = shown(&mut view, NETWORK_KIND, &snapshot);
    assert!(text.contains("0x00") && text.contains("0x40"), "{text}");
    assert!(
        text.contains("An ECU found no free address at 7.000"),
        "{text}"
    );

    view.conflicts = true;
    let text = shown(&mut view, NETWORK_KIND, &snapshot);
    assert!(text.contains("0x30") && !text.contains("0x20"), "{text}");
    view.conflicts = false;
    view.search = "was 0X10".to_owned();
    view.ecu = Some(0x20);
    let text = shown(&mut view, NETWORK_KIND, &snapshot);
    assert!(text.contains("0x20") && !text.contains("0x30"), "{text}");
    assert!(text.contains(&format!("0x{NAME:016X}")), "{text}");

    collector.note_loss(1);
    assert_eq!(status(&snapshot, 0x20), "Claim may be outdated");
}

#[test]
fn fault_lists_are_independent_and_say_when_they_may_be_outdated() {
    let events = [
        frame(1, 1000, 0x0CF0_0400, &[0; 8]),
        fault(2, 0xFECA, 0x00, 100),
        frame(3, 3000, 0x18FE_CA03, &[0, 0xFF, 0, 0, 0, 0, 0xFF, 0xFF]),
    ];
    let (mut collector, snapshot) = snapshot(&events);
    let mut view = J1939View::default();
    let text = shown(&mut view, DIAGNOSTICS_KIND, &snapshot);
    for expected in ["0x00", "0x03", "None", "Not received"] {
        assert!(text.contains(expected), "{expected}: {text}");
    }

    view.ecu = Some(0x00);
    let text = shown(&mut view, DIAGNOSTICS_KIND, &snapshot);
    for expected in ["1 active fault", "received at 1.000 s", "100", "Amber"] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    assert!(!text.contains("outdated"), "{text}");
    view.previous = true;
    let text = shown(&mut view, DIAGNOSTICS_KIND, &snapshot);
    assert!(text.contains("has not sent its previous faults"), "{text}");

    // The previous list does not replace the active one.
    collector.observe(&[fault(4, 0xFECB, 0x00, 77)]);
    assert!(shown(&mut view, DIAGNOSTICS_KIND, &snapshot).contains("77"));
    view.previous = false;
    assert!(shown(&mut view, DIAGNOSTICS_KIND, &snapshot).contains("100"));

    // An empty list is a statement, a missing one is not.
    view.ecu = Some(0x03);
    let text = shown(&mut view, DIAGNOSTICS_KIND, &snapshot);
    assert!(text.contains("No active faults"), "{text}");
    view.ecu = Some(0x55);
    let text = shown(&mut view, DIAGNOSTICS_KIND, &snapshot);
    assert!(text.contains("0x55 has not sent active faults"), "{text}");

    collector.note_loss(1);
    view.ecu = Some(0x00);
    let text = shown(&mut view, DIAGNOSTICS_KIND, &snapshot);
    assert!(text.contains("May be outdated"), "{text}");
}

#[test]
fn an_empty_channel_says_where_j1939_is() {
    let (_, nothing) = snapshot(&[]);
    let mut view = J1939View::default();
    let text = shown(&mut view, NETWORK_KIND, &nothing);
    assert!(text.contains("No J1939 messages on CAN 1 yet"), "{text}");
    let (_, seen) = snapshot(&[frame(1, 0, 0x0CF0_0400, &[0; 8])]);
    view.channel = 2;
    for kind in [NETWORK_KIND, DIAGNOSTICS_KIND] {
        let text = shown(&mut view, kind, &seen);
        assert!(text.contains("There are some on CAN 1."), "{text}");
    }
}

#[test]
fn a_waiting_transfer_ends_without_further_extended_identifiers() {
    let mut collector = TransferCollector::default();
    let events = broadcast(1, 0);
    collector.observe(&events[..2]);
    let mut standard = frame(3, 2000, 0, &[0; 8]);
    standard.value = CanFrame::new(
        canexus_core::can::CanId::standard(0x123).unwrap(),
        standard.value.flags(),
        8,
        &[0; 8],
    )
    .unwrap();
    assert!(collector.log().get(&events[0]).is_none());
    collector.observe(&[standard]);
    assert!(collector.log().get(&events[0]).is_some());
    // A jump in a replay also forgets the ECUs.
    assert_eq!(collector.log().j1939_channels().len(), 1);
    collector.restart();
    assert!(collector.log().j1939_channels().is_empty());
}
