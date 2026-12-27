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
    let mut widget = J1939Widget::from(view.clone());
    let text = drawn(&mut widget, kind, snapshot, None);
    *view = widget.view;
    text
}

fn drawn(widget: &mut J1939Widget, kind: &str, snapshot: &Snapshot, tx: Option<&TxLink>) -> String {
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
        let mut output = context.run_ui(input, |ui| widget.show(ui, kind, snapshot, tx));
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

/// A measurement on the virtual bus whose ECU answers at 0x00.
struct Virtual {
    capture: crate::capture::Capture,
    shared: std::sync::Arc<std::sync::Mutex<Snapshot>>,
    tx: TxLink,
}

fn wait(what: &str, condition: &mut dyn FnMut() -> bool) {
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Virtual {
    fn start() -> Self {
        use crate::{
            capture::{manual_profile, Capture, CaptureSource, PageRequests},
            recording_ui::RecordingUi,
        };
        use canexus_core::ingest::ResourceManager;
        use std::sync::{Arc, Mutex};
        let shared = Arc::new(Mutex::new(Snapshot::default()));
        let capture = Capture::start_with_source(
            Arc::clone(&shared),
            ResourceManager::new(manual_profile(16).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingUi::new().tap(),
            None,
            None,
            CaptureSource::Virtual,
        )
        .unwrap();
        let tx = capture.tx();
        wait("the measurement", &mut || {
            tx.j1939_status().0 && shared.lock().unwrap().epoch != 0
        });
        Self {
            capture,
            shared,
            tx,
        }
    }

    fn now(&self) -> Snapshot {
        self.shared.lock().unwrap().clone()
    }

    fn drawn(&self, widget: &mut J1939Widget) -> String {
        drawn(widget, DIAGNOSTICS_KIND, &self.now(), Some(&self.tx))
    }

    fn wait_for(&self, widget: &mut J1939Widget, text: &str) {
        wait(text, &mut || self.drawn(widget).contains(text));
    }

    /// Waits for a whole text: "2 previous faults" is also a part of "Waiting
    /// for DM2 previous faults".
    fn wait_for_line(&self, widget: &mut J1939Widget, line: &str) {
        wait(line, &mut || {
            self.drawn(widget).lines().any(|text| text == line)
        });
    }

    /// Clicks on the last text `label`, which is the topmost one.
    fn click(&self, widget: &mut J1939Widget, label: &str) {
        self.click_in(widget, DIAGNOSTICS_KIND, label);
    }

    fn click_in(&self, widget: &mut J1939Widget, kind: &str, label: &str) {
        let context = egui::Context::default();
        let snapshot = self.now();
        let mut position = None;
        for pass in 0..7 {
            let mut input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 900.0),
                )),
                ..Default::default()
            };
            if let Some(pos) = position.filter(|_| pass > 3) {
                input.events.push(egui::Event::PointerMoved(pos));
                if pass > 4 {
                    input.events.push(egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: pass == 5,
                        modifiers: egui::Modifiers::default(),
                    });
                }
            }
            let mut output = context.run_ui(input, |ui| {
                widget.show(ui, kind, &snapshot, Some(&self.tx));
            });
            output.textures_delta.clear();
            if pass <= 3 {
                position = output
                    .shapes
                    .iter()
                    .rev()
                    .find_map(|clipped| find(&clipped.shape, label));
            }
        }
        assert!(position.is_some(), "no {label}");
    }
}

fn find(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
    match shape {
        egui::Shape::Text(text) if text.galley.text() == label => {
            Some(text.pos + text.galley.size() / 2.0)
        }
        egui::Shape::Vec(shapes) => shapes.iter().rev().find_map(|shape| find(shape, label)),
        _ => None,
    }
}

#[test]
fn the_explorer_asks_once_to_open_the_diagnostics_of_the_selected_ecu() {
    let mut bus = Virtual::start();
    let mut widget = J1939Widget::default();
    bus.click(&mut widget, "Request DM1");
    // A request to all ECUs collects answers until its time is over.
    wait("the result", &mut || {
        let status = bus.tx.j1939_status().1;
        !status.busy() && !status.results.is_empty()
    });
    let sent = bus.tx.j1939_status().1.results.len();
    let text = drawn(&mut widget, NETWORK_KIND, &bus.now(), Some(&bus.tx));
    assert!(!text.contains("Open Diagnostics"), "no ECU selected");
    widget.view.ecu = Some(0x00);
    assert!(widget.take_open_diagnostics().is_none());
    bus.click_in(&mut widget, NETWORK_KIND, "Open Diagnostics");
    let open = widget.take_open_diagnostics().unwrap();
    assert!(open.is_shown_by(&open.new_view()));
    assert_eq!(open.new_view().ecu, Some(0x00));
    assert!(widget.take_open_diagnostics().is_none());
    let status = bus.tx.j1939_status().1;
    assert!(status.results.len() == sent && !status.busy(), "sent");
    bus.capture.stop();
}

#[test]
fn faults_are_cleared_only_after_the_confirmation() {
    let mut bus = Virtual::start();
    let mut widget = J1939Widget::default();
    widget.view.ecu = Some(0x00);
    bus.click(&mut widget, "Request DM1");
    bus.wait_for_line(&mut widget, "1 active fault");
    let sent = bus.tx.j1939_status().1.results.len();

    // Opening and cancelling the question sends nothing.
    bus.click(&mut widget, "Clear all\u{2026}");
    let text = bus.drawn(&mut widget);
    for expected in ["Clear all active faults?", "0x00", "DM11", "CAN 1"] {
        assert!(text.contains(expected), "{expected}: {text}");
    }
    bus.click(&mut widget, "Cancel");
    assert!(!bus.drawn(&mut widget).contains("Clear all active faults?"));
    // Another ECU behind the address, or another measurement, ends it.
    let target = widget.view.target(0x00);
    let all = Clear::All(FaultList::Active);
    widget.requests.ask_to_clear(&bus.now(), target, all);
    let mut foreign = bus.now();
    foreign.transfers = snapshot(&[claim(1, 0x00, NAME)]).1.transfers;
    let text = drawn(&mut widget, DIAGNOSTICS_KIND, &foreign, Some(&bus.tx));
    assert!(
        text.contains("This address was claimed meanwhile"),
        "{text}"
    );
    foreign.epoch += 1;
    let text = drawn(&mut widget, DIAGNOSTICS_KIND, &foreign, Some(&bus.tx));
    assert!(!text.contains("Clear all active faults?"), "{text}");
    let status = bus.tx.j1939_status().1;
    assert!(status.results.len() == sent && !status.busy());

    // The acknowledgement does not change the list, a new list does.
    bus.click(&mut widget, "Clear all\u{2026}");
    bus.click(&mut widget, "Clear faults");
    bus.wait_for(&mut widget, "0x00 accepted clearing all active faults");
    assert!(bus
        .drawn(&mut widget)
        .lines()
        .any(|text| text == "1 active fault"));
    bus.click(&mut widget, "Request DM1");
    bus.wait_for_line(&mut widget, "No active faults");

    // A single fault of the other list.
    widget.view.previous = true;
    bus.click(&mut widget, "Request DM2");
    bus.wait_for_line(&mut widget, "2 previous faults");
    bus.click(&mut widget, "Clear\u{2026}");
    assert!(bus.drawn(&mut widget).contains("SPN 520192, FMI 3"));
    bus.click(&mut widget, "Clear faults");
    bus.wait_for(
        &mut widget,
        "accepted clearing the previous fault SPN 520192",
    );
    // It is still listed, but the ECU does not know it any more.
    bus.click(&mut widget, "Clear\u{2026}");
    bus.click(&mut widget, "Clear faults");
    bus.wait_for(&mut widget, "refused with code 2");
    bus.click(&mut widget, "Request DM2");
    bus.wait_for_line(&mut widget, "1 previous fault");
    bus.capture.stop();
}

/// Whole path on the virtual bus: the widgets ask, the worker authorizes and
/// sends, the demo ECU answers and the observations show the result.
#[test]
fn a_virtual_measurement_answers_the_requests_of_both_widgets() {
    use canexus_core::protocol_plugin::j1939::Pgn;
    let Virtual {
        mut capture,
        shared,
        tx,
    } = Virtual::start();
    let now = || shared.lock().unwrap().clone();
    let mut widget = J1939Widget::default();
    let text = drawn(&mut widget, NETWORK_KIND, &now(), Some(&tx));
    assert!(text.contains("No J1939 messages"), "{text}");
    assert!(!text.contains("Start the measurement"), "{text}");
    assert_eq!(tx.j1939_status().1.results.len(), 0, "nothing on its own");

    let ask = |widget: &mut J1939Widget, ecu: u8, group: u32| {
        let target = widget.view.target(ecu);
        widget.requests.send(&tx, target, Pgn::new(group).unwrap());
        // Only an address that never answers waits long enough to be drawn.
        if ecu == 0x42 {
            let text = drawn(widget, NETWORK_KIND, &now(), Some(&tx));
            // A slow machine may already be past the answer timeout.
            let shown = text.contains("Waiting for") || text.contains("did not answer");
            assert!(shown, "{text}");
        }
        wait("the result", &mut || {
            !drawn(widget, NETWORK_KIND, &now(), Some(&tx)).contains("Waiting for")
        });
    };
    ask(&mut widget, GLOBAL_ADDRESS, requests::ADDRESS_CLAIM);
    let text = drawn(&mut widget, NETWORK_KIND, &now(), Some(&tx));
    assert!(text.contains("answer from 0x00"), "{text}");
    assert_eq!(status(&now(), 0x00), "Claimed");
    assert_eq!(status(&now(), 0xF9), "Sent by CANexus");

    widget.view.ecu = Some(0x00);
    ask(&mut widget, 0x00, 0xFEEC);
    let text = drawn(&mut widget, NETWORK_KIND, &now(), Some(&tx));
    assert!(text.contains("WCNX0DEMO00000001"), "{text}");
    ask(&mut widget, 0x00, 0xFEE5);
    let text = drawn(&mut widget, NETWORK_KIND, &now(), Some(&tx));
    assert!(text.contains("does not support Engine hours"), "{text}");

    // The previous faults come as a transfer directed at CANexus.
    ask(&mut widget, 0x00, requests::DM2);
    widget.view.previous = true;
    // The list appears with the captured acknowledgement of CANexus.
    wait("the previous faults", &mut || {
        drawn(&mut widget, DIAGNOSTICS_KIND, &now(), Some(&tx)).contains("2 previous faults")
    });
    widget.view.previous = false;
    let text = drawn(&mut widget, DIAGNOSTICS_KIND, &now(), Some(&tx));
    assert!(text.contains("has not sent active faults"), "{text}");
    ask(&mut widget, 0x42, requests::DM1);
    let text = drawn(&mut widget, DIAGNOSTICS_KIND, &now(), Some(&tx));
    assert!(text.contains("0x42 did not answer"), "{text}");

    // A request does not outlive its measurement.
    let target = widget.view.target(0x42);
    widget
        .requests
        .send(&tx, target, Pgn::new(requests::DM1).unwrap());
    capture.stop();
    wait("the end", &mut || {
        let text = drawn(&mut widget, DIAGNOSTICS_KIND, &now(), Some(&tx));
        !text.contains("Waiting for")
    });
}
