use super::*;
use crate::{
    dbc_library::{import_text, ChannelScope},
    offline_source::OfflinePlayer,
    trace_format::dbc_message_name,
};
use std::time::Duration;

use canexus_core::{
    can::CanFrameFlags,
    dbc::DbcSourceId,
    event::EventDirection,
    recording::reader::{ReadError, ReadErrorKind, RecordedFrame},
    recording::replay::{FrameSource, ReplayState, Speed},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
};

/// Classic frame of source 1; one tick is a millisecond.
pub(crate) fn frame(sequence: u64, ms: u64, id: u32, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            ms,
            ClockDomainId::new(0),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::extended(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    }
}

/// Broadcast of ten bytes 0..10 with PGN 0xFEE3 from sender 0x21 in the frames
/// `first`, `first + 1` and `first + 2`.
pub(crate) fn broadcast(first: u64, ms: u64) -> [Observed<CanFrame>; 3] {
    [
        frame(first, ms, 0x1CEC_FF21, &[32, 10, 0, 2, 255, 0xE3, 0xFE, 0]),
        frame(first + 1, ms + 50, 0x1CEB_FF21, &[1, 0, 1, 2, 3, 4, 5, 6]),
        frame(
            first + 2,
            ms + 100,
            0x1CEB_FF21,
            &[2, 7, 8, 9, 255, 255, 255, 255],
        ),
    ]
}

/// J1939 DBC that defines PGN 0xFEE3 with a signal in each packet.
pub(crate) fn config_dbc(id: u64) -> DbcSlot {
    slot(id, &[(0x18FE_E300, "EngineConfig")], true)
}

pub(crate) fn slot(id: u64, messages: &[(u32, &str)], j1939: bool) -> DbcSlot {
    let mut text: String = messages
        .iter()
        .map(|(id, name)| {
            format!(
                "BO_ {} {name}: 39 ECU\n SG_ First : 0|8@1+ (1,0) [0|255] \"\" ECU\n \
                 SG_ Ninth : 64|8@1+ (2,0) [0|510] \"rpm\" ECU\n\n",
                id | 0x8000_0000
            )
        })
        .collect();
    if j1939 {
        text.push_str("BA_DEF_ \"ProtocolType\" STRING ;\nBA_ \"ProtocolType\" \"J1939\";\n");
    }
    DbcSlot {
        entry: Arc::new(
            import_text(
                DbcSourceId::new(id),
                format!("j{id}.dbc"),
                None,
                &text,
                false,
            )
            .unwrap(),
        ),
        scope: ChannelScope::All,
        enabled: true,
    }
}

fn names(
    slots: &[DbcSlot],
    collector: &TransferCollector,
    events: &[Observed<CanFrame>],
) -> Vec<Option<String>> {
    events
        .iter()
        .map(|event| dbc_message_name(slots, Some(collector.log()), event).map(ToOwned::to_owned))
        .collect()
}

fn note(collector: &TransferCollector, event: &Observed<CanFrame>) -> Option<String> {
    let set = [config_dbc(1)];
    shown_transfer(&set, Some(collector.log()), event).map(|found| found.note(&set, event))
}

#[test]
fn only_the_last_frame_takes_the_name_and_signals() {
    let set = [config_dbc(1)];
    let mut events = broadcast(1, 0).to_vec();
    events.push(frame(4, 110, 0x18FE_F121, &[0; 8]));
    let before = events.clone();
    let mut collector = TransferCollector::default();
    collector.observe(&events[..2]);
    assert_eq!(names(&set, &collector, &events), [None, None, None, None]);
    assert_eq!(note(&collector, &events[0]), None);
    collector.observe(&events[2..]);
    assert_eq!(
        names(&set, &collector, &events),
        [None, None, Some("EngineConfig".to_owned()), None]
    );
    assert_eq!(events, before, "raw frames stay unchanged");

    let log = Some(collector.log());
    let FrameSignals::Matched {
        message,
        origin,
        entries,
        ..
    } = completed_signals(&set, log, &events[2], 8).unwrap()
    else {
        panic!("expected a decoded message");
    };
    assert_eq!(
        (message.as_str(), origin.as_str()),
        ("EngineConfig", "j1.dbc (slot 1, all channels)")
    );
    let lines: Vec<_> = entries.iter().map(|entry| entry.line()).collect();
    assert_eq!(lines, ["First = 0", "Ninth = 16 rpm"]);
    assert!(completed_signals(&set, log, &events[1], 8).is_none());

    for event in &events[..2] {
        assert_eq!(
            note(&collector, event).unwrap(),
            "Part of EngineConfig (PGN 0xFEE3) from 0x21, complete in frame 3"
        );
    }
    assert_eq!(
        note(&collector, &events[2]).unwrap(),
        "EngineConfig (PGN 0xFEE3) from 0x21, 10 bytes, complete"
    );
    assert_eq!(note(&collector, &events[3]), None);
}

#[test]
fn the_definition_follows_the_enabled_j1939_dbcs() {
    let events = broadcast(1, 0);
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let log = Some(collector.log());
    let last = &events[2];

    // The same message without the J1939 mark, or no DBC, shows raw frames.
    for set in [Vec::new(), vec![slot(1, &[(0x18FE_E300, "Raw")], false)]] {
        assert_eq!(dbc_message_name(&set, log, last), None);
        assert!(shown_transfer(&set, log, last).is_none());
    }
    // A J1939 DBC without this group shows the transfer, but no name.
    let other = [slot(1, &[(0x18F0_0400, "Eec1")], true)];
    assert_eq!(dbc_message_name(&other, log, last), None);
    let found = shown_transfer(&other, log, last).unwrap();
    assert_eq!(
        found.note(&other, last),
        "PGN 0xFEE3 from 0x21, 10 bytes, complete"
    );

    // Not exactly one definition for this sender: the next DBC decides.
    let mut set = vec![slot(
        1,
        &[(0x18FE_E300, "Engine"), (0x18FE_E30F, "Retarder")],
        true,
    )];
    assert_eq!(dbc_message_name(&set, log, last), None);
    set.push(config_dbc(2));
    assert_eq!(dbc_message_name(&set, log, last), Some("EngineConfig"));
    set[1].enabled = false;
    assert_eq!(dbc_message_name(&set, log, last), None);
    set[1].enabled = true;
    set[1].scope = ChannelScope::Channel(3);
    assert_eq!(dbc_message_name(&set, log, last), None);

    // The message wins over a definition of the transport frame itself.
    let set = [slot(
        1,
        &[(0x1CEB_FF21, "TpDt"), (0x18FE_E300, "Config")],
        true,
    )];
    assert_eq!(
        names(&set, &collector, &events),
        [None, Some("TpDt".to_owned()), Some("Config".to_owned())]
    );
}

#[test]
fn incomplete_transfers_say_why_and_have_no_name() {
    let set = [config_dbc(1)];
    let incomplete = |reason: &str| {
        format!("Incomplete EngineConfig (PGN 0xFEE3) from 0x21, 7 of 10 bytes: {reason}")
    };

    // Any later frame of the channel shows that time has passed.
    let events = broadcast(1, 0);
    let mut collector = TransferCollector::default();
    collector.observe(&events[..2]);
    collector.observe(&[frame(9, 5_000, 0x18FE_F121, &[0; 8])]);
    let timeout = incomplete("the next frame did not arrive in time");
    assert_eq!(note(&collector, &events[0]).unwrap(), timeout);
    assert_eq!(note(&collector, &events[1]).unwrap(), timeout);

    // Growing loss ends the transfer, the same total does not.
    let mut collector = TransferCollector::default();
    collector.note_loss(4);
    collector.observe(&events[..2]);
    collector.note_loss(4);
    assert_eq!(note(&collector, &events[0]), None);
    collector.note_loss(5);
    collector.observe(&events[2..]);
    assert_eq!(
        note(&collector, &events[0]).unwrap(),
        incomplete("frames were lost during capture")
    );
    assert_eq!(note(&collector, &events[2]), None);
    assert_eq!(names(&set, &collector, &events), [None, None, None]);

    let mut collector = TransferCollector::default();
    let mut wrong = events;
    wrong[2] = frame(3, 100, 0x1CEB_FF21, &[3, 7, 8, 9, 255, 255, 255, 255]);
    collector.observe(&wrong);
    let text = incomplete("packet missing or out of order");
    assert_eq!(note(&collector, &wrong[2]).unwrap(), text);

    // A new announcement ends the first transfer and is complete itself.
    let mut collector = TransferCollector::default();
    let next = broadcast(3, 100);
    collector.observe(&events[..2]);
    collector.observe(&next);
    let text = incomplete("the sender announced another transfer");
    assert_eq!(note(&collector, &events[1]).unwrap(), text);
    assert_eq!(
        names(&set, &collector, &next),
        [None, None, Some("EngineConfig".to_owned())]
    );

    // RTS and CTS without the final acknowledgement, then an abort.
    let mut directed = vec![
        frame(1, 0, 0x1CEC_0221, &[16, 10, 0, 2, 2, 0xE3, 0xFE, 0]),
        frame(2, 5, 0x1CEC_2102, &[17, 2, 1, 255, 255, 0xE3, 0xFE, 0]),
        frame(3, 10, 0x1CEB_0221, &[1, 0, 1, 2, 3, 4, 5, 6]),
        frame(4, 15, 0x1CEB_0221, &[2, 7, 8, 9, 255, 255, 255, 255]),
    ];
    let mut collector = TransferCollector::default();
    collector.observe(&directed);
    collector.observe(&[frame(9, 5_000, 0x18FE_F121, &[0; 8])]);
    assert_eq!(
        note(&collector, &directed[3]).unwrap(),
        "Incomplete EngineConfig (PGN 0xFEE3) from 0x21, 10 of 10 bytes: \
         not acknowledged in time"
    );
    directed[3] = frame(4, 15, 0x1CEC_2102, &[255, 3, 255, 255, 255, 0xE3, 0xFE, 0]);
    let mut collector = TransferCollector::default();
    collector.observe(&directed);
    let aborted = incomplete("aborted with reason 3");
    for event in &directed {
        assert_eq!(note(&collector, event).unwrap(), aborted);
    }
}

#[test]
fn a_repeated_or_restarted_replay_never_joins_two_passes() {
    let events = broadcast(1, 0);
    let mut collector = TransferCollector::default();
    // The first pass ends in the middle; the second starts from the beginning.
    collector.observe(&events[..2]);
    collector.observe(&events);
    assert!(note(&collector, &events[2]).unwrap().contains("complete"));

    let mut collector = TransferCollector::default();
    collector.observe(&events[..2]);
    collector.restart();
    collector.observe(&events[2..]);
    assert_eq!(note(&collector, &events[2]), None);

    // Each channel has its own transfers.
    let mut collector = TransferCollector::default();
    let mut other = events;
    other[2].channel = ChannelId::new(1);
    collector.observe(&other);
    assert_eq!(note(&collector, &other[2]), None);
}

#[test]
fn the_oldest_links_are_dropped_first() {
    let log = TransferLog::default();
    let transfer = |first: u64| {
        let events = broadcast(first, 0);
        let mut collector = TransferCollector::default();
        collector.observe(&events);
        let found = collector.log().get(&events[2]).unwrap();
        drop(collector);
        (events, Arc::try_unwrap(found).unwrap())
    };
    let (first, found) = transfer(1);
    log.add(found, 6);
    let (second, found) = transfer(11);
    log.add(found, 6);
    assert!(log.get(&first[0]).is_some());
    // The first transfer again, as in a replay loop: its new links stay.
    log.add(transfer(1).1, 6);
    assert!(log.get(&first[0]).is_some());
    assert!(log.get(&second[0]).is_some());
    log.add(transfer(21).1, 6);
    assert!(log.get(&second[0]).is_none());
    assert!(log.get(&first[2]).is_some());
    {
        let links = log.links();
        assert_eq!(
            (links.frames.len(), links.linked, links.order.len()),
            (6, 6, 2)
        );
    }
    // Nothing is left of messages that are no longer linked.
    log.add(transfer(31).1, 2);
    assert!(log.links().latest.is_empty());
}

#[test]
fn a_transfer_knows_the_same_message_before_it() {
    let previous = |collector: &TransferCollector, last: &Observed<CanFrame>| {
        let transfer = collector.log().get(last).unwrap();
        transfer.previous().map(<[u8]>::to_vec)
    };
    let payload: Vec<u8> = (0..10).collect();
    let mut collector = TransferCollector::default();
    let runs: Vec<_> = (0..6)
        .map(|run| broadcast(1 + run * 10, run * 1000))
        .collect();
    collector.observe(&runs[0]);
    collector.observe(&runs[1]);
    assert_eq!(previous(&collector, &runs[0][2]), None);
    assert_eq!(previous(&collector, &runs[1][2]), Some(payload.clone()));
    // An incomplete one or lost frames in between: nobody knows the message
    // before this one.
    collector.observe(&[runs[2][0], runs[2][2]]);
    collector.observe(&runs[3]);
    assert_eq!(previous(&collector, &runs[3][2]), None);
    collector.note_loss(1);
    collector.observe(&runs[4]);
    assert_eq!(previous(&collector, &runs[4][2]), None);
    collector.observe(&runs[5]);
    assert_eq!(previous(&collector, &runs[5][2]), Some(payload));
    // Again from the beginning, as in a replay loop.
    collector.observe(&runs[0]);
    assert_eq!(previous(&collector, &runs[0][2]), None);
}

/// Recording in memory; `None` is an unreadable record.
struct Recorded {
    frames: Vec<Option<Observed<CanFrame>>>,
    next: usize,
}

const STEP_NS: u64 = 50_000_000;

impl FrameSource for Recorded {
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        let Some(frame) = self.frames.get(self.next) else {
            return Ok(None);
        };
        let offset = self.next as u64;
        self.next += 1;
        let observed = frame.ok_or(ReadError {
            offset,
            kind: ReadErrorKind::InvalidPacket("corrupt"),
        })?;
        Ok(Some(RecordedFrame {
            observed,
            original_provenance: None,
            timeline_ns: offset * STEP_NS,
            offset,
        }))
    }
    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
        self.next = usize::try_from(timeline_ns.div_ceil(STEP_NS)).unwrap();
        Ok(())
    }
    fn bounds(&self) -> Option<(u64, u64)> {
        Some((0, (self.frames.len() as u64 - 1) * STEP_NS))
    }
}

fn replay(frames: Vec<Option<Observed<CanFrame>>>, batch: usize) -> OfflinePlayer<Recorded> {
    let count = frames.len() as u64;
    let mut player = OfflinePlayer::new(Recorded { frames, next: 0 }, count, batch).unwrap();
    player.set_speed(Duration::ZERO, Speed::Unbounded);
    player
}

fn play(player: &mut OfflinePlayer<Recorded>, done: impl Fn(&OfflinePlayer<Recorded>) -> bool) {
    player.play(Duration::ZERO);
    for _ in 0..100 {
        player.poll(Duration::ZERO);
        if done(player) {
            return;
        }
    }
    panic!("replay made no progress");
}

#[test]
fn replay_joins_frames_only_without_gaps_and_jumps() {
    let events = broadcast(1, 0);
    let set = [config_dbc(1)];
    let finished = |player: &OfflinePlayer<Recorded>| {
        player.status(Duration::ZERO).state == ReplayState::Finished
    };
    let name = |player: &mut OfflinePlayer<Recorded>| {
        let snapshot = player.snapshot(Default::default());
        let last = snapshot.rows.last().unwrap();
        assert_eq!(*last, events[2], "raw frame unchanged");
        dbc_message_name(&set, Some(&snapshot.transfers), last).map(ToOwned::to_owned)
    };
    let recorded = events.map(Some).to_vec();

    let mut player = replay(recorded.clone(), 8);
    play(&mut player, finished);
    assert_eq!(name(&mut player).as_deref(), Some("EngineConfig"));

    // Every pass of a loop starts again with the announcement.
    let mut player = replay(recorded.clone(), 8);
    player.set_loop(Duration::ZERO, true);
    play(&mut player, |player| {
        player.status(Duration::ZERO).loop_iterations >= 2
    });
    let snapshot = player.snapshot(Default::default());
    let found = shown_transfer(&set, Some(&snapshot.transfers), &events[2]).unwrap();
    let payload = found.completed_by(&events[2]).unwrap();
    assert_eq!(payload, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);

    // The views only show the pass that runs.
    let mut frames = vec![Some(frame(1, 0, 0x18FE_F121, &[0; 8]))];
    frames.extend(broadcast(2, 50).map(Some));
    let first = frames[0].unwrap();
    let mut player = replay(frames, 5);
    player.set_loop(Duration::ZERO, true);
    player.play(Duration::ZERO);
    // One poll ends with the first frame of the next pass.
    while player.status(Duration::ZERO).loop_iterations == 0 {
        player.poll(Duration::ZERO);
    }
    let snapshot = player.snapshot(Default::default());
    assert_eq!(*snapshot.rows, [first]);

    // Started in the middle of the transfer: the time before is read too.
    let mut player = replay(recorded.clone(), 8);
    player.seek(Duration::ZERO, STEP_NS);
    play(&mut player, finished);
    assert_eq!(name(&mut player).as_deref(), Some("EngineConfig"));
    // Its start is too long ago.
    let mut player = replay(recorded, 8);
    player.lead_ns = 0;
    player.seek(Duration::ZERO, STEP_NS);
    play(&mut player, finished);
    assert_eq!(name(&mut player), None);

    // An unreadable record may have been part of the transfer.
    let mut player = replay(
        vec![Some(events[0]), Some(events[1]), None, Some(events[2])],
        8,
    );
    play(&mut player, finished);
    assert_eq!(name(&mut player), None);
    let snapshot = player.snapshot(Default::default());
    let found = shown_transfer(&set, Some(&snapshot.transfers), &events[0]).unwrap();
    let text = found.note(&set, &events[0]);
    assert!(text.ends_with("frames were lost during capture"), "{text}");
}

#[test]
fn queries_filter_and_sort_by_the_name_of_the_last_frame() {
    use crate::{
        trace_controls::{Column, ModeControls},
        trace_projection::TraceMode,
        trace_query::{
            run,
            tests::{archive_source, batch_of, request, spec},
        },
    };
    use canexus_core::trace_history::{HistoryLimits, TraceHistory};

    let mut events = broadcast(0, 0).to_vec();
    events.push(frame(3, 110, 0x18FE_F121, &[0; 8]));
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let limits = HistoryLimits::new(1 << 20, 1 << 10, 16).unwrap();
    let mut history = TraceHistory::new(SourceId::new(1), limits);
    history.append(batch_of(&events)).unwrap();
    let mut source = archive_source(history);
    source.transfers = collector.log().clone();

    let sequences = |controls: &ModeControls, mode| {
        let mut request = request(spec(mode, controls, 100), source.clone());
        request.dbc = vec![config_dbc(1)];
        let found = run(request).unwrap().entries;
        found.iter().map(|entry| entry.seq).collect::<Vec<_>>()
    };
    let named = ModeControls {
        name: "engineconf".into(),
        ..ModeControls::default()
    };
    assert_eq!(sequences(&named, TraceMode::Chronological), [2]);
    assert_eq!(sequences(&named, TraceMode::Fixed).len(), 1);
    let announced = ModeControls {
        name: "tp.cm".into(),
        ..ModeControls::default()
    };
    assert_eq!(sequences(&announced, TraceMode::Chronological), [0]);
    let mut sorted = ModeControls {
        sort: Column::Name,
        ..ModeControls::default()
    };
    let up = sequences(&sorted, TraceMode::Chronological);
    sorted.descending = true;
    let down = sequences(&sorted, TraceMode::Chronological);
    // No name, EngineConfig, TP.CM BAM, TP.DT.
    assert_eq!(up, [3, 2, 0, 1]);
    assert_eq!(down, [1, 0, 2, 3]);
}

#[test]
fn the_interpretation_describes_each_frame_of_a_transfer() {
    use crate::trace_observers::detail;

    let set = [config_dbc(1)];
    let other = [slot(1, &[(0x18F0_0400, "Eec1")], true)];
    let events = broadcast(1, 0);
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let text = |dbc: &[DbcSlot], event| {
        let view = ViewContext {
            dbc,
            transfers: Some(collector.log()),
            ..ViewContext::default()
        };
        detail(&view, event)
    };
    assert_eq!(
        text(&set, &events[0]).unwrap(),
        "Part of EngineConfig (PGN 0xFEE3) from 0x21, complete in frame 3"
    );
    let last = text(&set, &events[2]).unwrap();
    assert!(last.contains("First") && last.contains("16 rpm"), "{last}");
    let unknown = text(&other, &events[2]).unwrap();
    assert!(
        unknown.starts_with("PGN 0xFEE3 from 0x21, 10 bytes, complete: "),
        "{unknown}"
    );
    assert_eq!(text(&[], &events[2]), None);
    assert_eq!(text(&set, &frame(9, 0, 0x18FE_F121, &[0; 8])), None);
}

#[test]
fn a_source_frame_can_be_opened_from_the_inspector() {
    let set = [config_dbc(1)];
    let events = broadcast(1, 0);
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let view = ViewContext {
        dbc: &set,
        transfers: Some(collector.log()),
        ..ViewContext::default()
    };
    let context = egui::Context::default();
    let mut opened = std::collections::BTreeSet::new();
    // Clicks down the left side; the lists open on the way.
    for step in 0..120 {
        let pos = egui::pos2(40.0, step as f32 * 8.0);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for input in [egui::Event::PointerMoved(pos), button(true), button(false)] {
            let input = egui::RawInput {
                time: Some(step as f64),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 960.0),
                )),
                events: vec![input],
                ..Default::default()
            };
            let mut output = context.run_ui(input, |ui| {
                opened.extend(inspector_section(ui, &events[2], &view));
            });
            output.textures_delta.clear();
        }
    }
    assert!(!opened.is_empty());
    assert!(opened.iter().all(|sequence| (1..=3).contains(sequence)));
}

/// Graphics and Numeric bind the message of the transfer, not its last frame.
#[test]
fn a_finished_message_has_an_identifier_to_bind() {
    let set = [config_dbc(1)];
    let events = broadcast(0, 0);
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let log = Some(collector.log());
    let bound = |event| {
        crate::trace_signals::bindable_message(&set, log, event).map(|(_, message, id)| {
            assert_eq!(message.message.name, "EngineConfig");
            id.raw()
        })
    };
    // Sender 0x21 of the transfer, although the DBC names 0x00.
    assert_eq!(bound(&events[2]), Some(0x18FE_E321));
    assert_eq!(bound(&events[0]), None);
    assert_eq!(bound(&events[1]), None);
    // A single frame keeps its own identifier.
    let single = frame(9, 500, 0x0CFE_E333, &[0; 8]);
    assert_eq!(bound(&single), Some(0x0CFE_E333));
}

/// Signals of a multi-frame message reach the store of Graphics and Numeric.
#[test]
fn a_replay_decodes_the_signals_of_finished_messages_only() {
    use crate::signal_store::{FeedOrigin, SeriesMeta, SignalHub};

    let set = [config_dbc(1)];
    let (a, b) = (broadcast(0, 0), broadcast(3, 1000));
    let mut frames = a.map(Some).to_vec();
    // The record between the frames of the second message is unreadable.
    frames.extend([Some(b[0]), Some(b[1]), None, Some(b[2])]);
    let mut player = replay(frames, 3);
    let hub = SignalHub::with_capacity(64).unwrap();
    hub.set_active_origin(FeedOrigin::Replay);
    let message = &set[0].entry.messages[0].message;
    // As bound from the Trace: with the sender of the transfer.
    let id = CanId::extended(0x18FE_E321).unwrap();
    hub.with_state(|state| {
        state.set_dbc(Arc::new(set.to_vec()));
        for signal in &message.signals {
            let meta = SeriesMeta::new(set[0].entry.id.get(), id, message, signal);
            state.select(meta).unwrap();
        }
    });
    let feed = hub.feed(FeedOrigin::Replay);
    player.set_signal_feed(Some(feed.clone())).unwrap();
    play(&mut player, |player| {
        player.status(Duration::ZERO).state == ReplayState::Finished
    });
    assert!(feed.drain(Duration::from_secs(10)));
    let values: Vec<_> = hub.with_state(|state| {
        let samples = state.series().iter().flat_map(|series| series.samples());
        samples.map(|sample| (sample.t, sample.value())).collect()
    });
    // First byte and ninth byte, times two, at the time of the last frame.
    assert_eq!(values, [(0.1, 0.0), (0.1, 16.0)]);
}

/// Column filters, the signal filter and Pass/Stop groups take the last frame
/// of a finished message for that message.
#[test]
fn filters_cover_finished_messages_by_their_last_frame() {
    use crate::{
        trace_controls::ModeControls,
        trace_filter_groups::{resolve_text, FilterKind},
        trace_projection::TraceMode,
        trace_query::{
            run,
            tests::{archive_source, batch_of, request, spec},
        },
    };
    use canexus_core::trace_history::{HistoryLimits, TraceHistory};

    // The ninth byte is 8, so the signal is 16. The second broadcast of the
    // message is never finished.
    let mut events = broadcast(0, 0).to_vec();
    events.push(frame(3, 110, 0x18FE_F121, &[0; 8]));
    events.extend(&broadcast(4, 2000)[..2]);
    // A single frame of the same group has no ninth byte.
    events.push(frame(6, 2100, 0x18FE_E333, &[0; 8]));
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let limits = HistoryLimits::new(1 << 20, 1 << 10, 16).unwrap();
    let mut history = TraceHistory::new(SourceId::new(1), limits);
    history.append(batch_of(&events)).unwrap();
    let mut source = archive_source(history);
    source.transfers = collector.log().clone();
    let set = vec![config_dbc(1)];
    let shown = |controls: &ModeControls| {
        let mut spec = spec(TraceMode::Chronological, controls, 100);
        spec.filters = controls.parse_filters_with(&set).unwrap();
        let mut request = request(spec, source.clone());
        request.dbc = set.clone();
        let found = run(request).unwrap().entries;
        found.iter().map(|entry| entry.seq).collect::<Vec<_>>()
    };

    let signal = |text: &str| {
        shown(&ModeControls {
            signal: text.into(),
            ..ModeControls::default()
        })
    };
    assert_eq!(signal("Ninth = 16"), [2]);
    assert_eq!(signal("EngineConfig.Ninth > 16"), [0; 0]);
    assert_eq!(signal("@j1.dbc::EngineConfig.Ninth < 17"), [2]);
    assert_eq!(signal("First = 0"), [2, 6]);

    let group = |kind, entry: &str, condition: &str| {
        let mut controls = ModeControls::default();
        let targets = resolve_text(entry, &set).unwrap();
        controls.groups.add_to_kind(kind, &targets).unwrap();
        controls.groups.groups[0].rules_mut(kind)[0].condition = condition.into();
        shown(&controls)
    };
    assert_eq!(group(FilterKind::Pass, "EngineConfig", ""), [2, 6]);
    assert_eq!(group(FilterKind::Stop, "EngineConfig", ""), [0, 1, 3, 4, 5]);
    assert_eq!(group(FilterKind::Pass, "EngineConfig.Ninth", ""), [2]);
    assert_eq!(
        group(FilterKind::Pass, "EngineConfig.Ninth", "> 16"),
        [0; 0]
    );
    // A rule for the identifier of the transport frames stays one.
    assert_eq!(group(FilterKind::Pass, "0x1CEBFF21", ""), [1, 2, 5]);
}

/// The menu entry of a finished message gives a filter that finds it again.
#[test]
fn a_finished_message_is_filtered_by_its_value() {
    let set = [config_dbc(1)];
    let events = broadcast(0, 0);
    let mut collector = TransferCollector::default();
    collector.observe(&events);
    let log = Some(collector.log());
    let text = |event| crate::trace_profile::signal_filter_text(&set, log, event, "Ninth");
    assert_eq!(text(&events[2]).as_deref(), Some("EngineConfig.Ninth = 16"));
    assert_eq!(text(&events[1]), None);
}
