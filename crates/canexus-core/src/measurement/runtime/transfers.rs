//! Signals of J1939 messages that need several CAN frames (DEV-046).
//!
//! The decoder joins the frames of the transport protocol itself, because a
//! selection may start or change at any time and replays bypass the capture
//! worker. It does so only while a signal of a J1939 message is selected.

use super::{
    catalog::DbcSet, store_outcomes, CanFrame, CanId, DbcSourceId, Decoder, HashMap, Observed,
    Origin, RawEventId, SignalKey, SourceId, StoreState,
};
use crate::{
    can::CanFormat,
    dbc::import::DbcMessage,
    event::ChannelId,
    protocol_plugin::j1939::{route::Route, Header, Message, Outcome, Pgn, TP_CM, TP_DT},
};

/// Most source and channel pairs whose transfers are joined at once.
const MAX_ROUTES: usize = 256;
/// Most transfers in progress on one route.
const MAX_ACTIVE: usize = 254;

#[derive(Default)]
pub(super) struct Transfers {
    /// Selected identifiers by parameter group and sender.
    groups: HashMap<(Pgn, u8), Vec<CanId>>,
    routes: Vec<Route>,
    /// First event after each gap in the current input.
    losses: Vec<RawEventId>,
    generation: u64,
}

impl Transfers {
    /// Takes over the selected identifiers that a DBC declares as J1939.
    pub(super) fn select(&mut self, dbc: &DbcSet, wanted: impl Iterator<Item = CanId>) {
        self.groups.clear();
        for id in wanted {
            let Some(header) = Header::decode(id) else {
                continue;
            };
            let j1939 = dbc.iter().any(|slot| {
                let found = slot.entry.group_match(header.pgn, header.source);
                slot.enabled && found.message().is_some()
            });
            if j1939 {
                self.groups
                    .entry((header.pgn, header.source))
                    .or_default()
                    .push(id);
            }
        }
        if self.groups.is_empty() {
            self.routes.clear();
        }
    }

    /// Forgets everything when the store started a new dataset.
    pub(super) fn follow(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.routes.clear();
        }
    }

    /// Whether `event` may belong to a transfer of a selected message.
    pub(super) fn wants(&self, event: &Observed<CanFrame>) -> bool {
        if self.groups.is_empty() || event.value.flags().format != CanFormat::Classic {
            return false;
        }
        Header::decode(event.value.id())
            .is_some_and(|header| matches!(header.pgn.raw(), TP_CM | TP_DT))
    }

    /// Input of `source`, or of all, was lost before the next event.
    pub(super) fn interrupt(&mut self, source: Option<SourceId>) {
        for route in &mut self.routes {
            if source.is_none_or(|source| source == route.source()) {
                route.note_loss();
            }
        }
    }

    /// Gaps in the next input, by the first event after each.
    pub(super) fn note_losses(&mut self, losses: Vec<RawEventId>) {
        // A route without a frame since a former gap still has to know it.
        for first in std::mem::replace(&mut self.losses, losses) {
            for route in &mut self.routes {
                if lost_before(route, first) {
                    route.note_loss();
                }
            }
        }
    }

    /// The message that `event` completed.
    fn observe<'a>(&mut self, event: &'a Observed<CanFrame>) -> Option<Message<'a>> {
        let index = match self.routes.iter().position(|route| route.matches(event)) {
            Some(index) => index,
            None if self.routes.len() < MAX_ROUTES => {
                self.routes.push(Route::new(event, MAX_ACTIVE));
                self.routes.len() - 1
            }
            None => return None,
        };
        let route = &mut self.routes[index];
        if self
            .losses
            .iter()
            .any(|first| first.sequence <= event.id.sequence && lost_before(route, *first))
        {
            route.note_loss();
        }
        match route.observe(event) {
            Ok(Outcome::Message(message)) => Some(message),
            _ => None,
        }
    }
}

/// Whether the gap before `first` comes after the last frame of `route`.
fn lost_before(route: &Route, first: RawEventId) -> bool {
    let last = route.sequence();
    first.source == route.source() && last.is_some_and(|last| last < first.sequence)
}

/// Definition of a parameter group from `sender` in the enabled DBC of the
/// highest priority, by the same rule as in the Trace.
fn definition(
    dbc: &DbcSet,
    channel: ChannelId,
    pgn: Pgn,
    sender: u8,
) -> Option<(DbcSourceId, &DbcMessage)> {
    dbc.iter()
        .filter(|slot| slot.enabled && slot.scope.applies_to(channel))
        .find_map(|slot| {
            let message = slot.entry.group_match(pgn, sender).message()?;
            Some((slot.entry.id, message.message.as_ref()))
        })
}

impl Decoder {
    /// Joins `event` to its transfer and stores the selected signals of a
    /// message that is now complete, at the time of its last frame.
    pub(super) fn decode_transfer(
        &mut self,
        state: &mut StoreState,
        event: &Observed<CanFrame>,
        t: f64,
    ) {
        let Some(message) = self.transfers.observe(event) else {
            return;
        };
        let Some(ids) = self.transfers.groups.get(&(message.pgn, message.source)) else {
            return;
        };
        let Some(dbc) = &self.dbc else { return };
        let Some((dbc_id, definition)) =
            definition(dbc, event.channel, message.pgn, message.source)
        else {
            return;
        };
        for id in ids {
            // A transfer has no priority of its own; the destination counts
            // for groups that have one, as for a single frame.
            let to = Header::decode(*id).and_then(|header| header.destination);
            if to.is_some() && to != message.destination.or(Some(u8::MAX)) {
                continue;
            }
            let targets: &[SignalKey] = self.wanted.get(id).map_or(&[], Vec::as_slice);
            if targets
                .iter()
                .any(|target| target.dbc_source() == Some(dbc_id))
            {
                let data = message.payload.as_ref();
                let outcomes = definition.decode_payload_signals(data);
                let origin = Origin {
                    event,
                    transferred: Some(*id),
                    t,
                };
                store_outcomes(state, &origin, (dbc_id, targets), (outcomes, data));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        catalog::{import_text, ChannelScope, DbcSlot},
        test_support::{observed, SRC},
        MeasurementReading, SeriesMeta,
    };
    use super::*;
    use crate::can::CanFrameFlags;
    use std::sync::Arc;

    /// PGN 0xFEE3 with 12 bytes: a value in the last bytes, beyond one frame.
    const DBC: &str = "BO_ 2566841088 Config: 12 ECU\n \
        SG_ First : 0|8@1+ (1,0) [0|255] \"\" ECU\n \
        SG_ Torque : 80|16@1+ (0.5,0) [0|100] \"Nm\" ECU\n\n\
        BA_DEF_ \"ProtocolType\" STRING ;\nBA_ \"ProtocolType\" \"J1939\";\n";
    const DEFINED: u32 = 0x18FE_E300;

    fn dbc(id: u64, text: &str, enabled: bool) -> DbcSlot {
        let id = DbcSourceId::new(id);
        let entry = import_text(id, "j1939".into(), None, text, false).unwrap();
        assert!(entry.is_j1939() || !text.contains("J1939"));
        DbcSlot {
            entry: Arc::new(entry),
            scope: ChannelScope::All,
            enabled,
        }
    }

    /// Selects both signals of the message with the identifier `id`.
    fn select(state: &mut StoreState, slot: &DbcSlot, id: u32) {
        let message = &slot.entry.messages[0];
        for signal in &message.message.signals {
            let id = CanId::extended(id).unwrap();
            let meta = SeriesMeta::new(slot.entry.id.get(), id, &message.message, signal);
            state.select(meta).unwrap();
        }
    }

    fn state(ids: &[u32]) -> StoreState {
        let slot = dbc(1, DBC, true);
        let mut state = StoreState::new(64);
        state.set_dbc(Arc::new(vec![slot.clone()]));
        for id in ids {
            select(&mut state, &slot, *id);
        }
        state
    }

    struct Bus {
        sequence: u64,
        ms: u64,
    }

    impl Bus {
        fn frame(&mut self, id: u32, data: &[u8]) -> Observed<CanFrame> {
            self.sequence += 1;
            self.ms += 10;
            let id = CanId::extended(id).unwrap();
            let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 8, data).unwrap();
            observed(frame, 0, self.ms, self.sequence)
        }

        /// A broadcast (BAM) of 12 bytes with this torque.
        fn broadcast(&mut self, sender: u8, torque: u16) -> Vec<Observed<CanFrame>> {
            let sender = u32::from(sender);
            let [low, high] = torque.to_le_bytes();
            vec![
                self.frame(0x1CEC_FF00 | sender, &[0x20, 12, 0, 2, 0xff, 0xe3, 0xfe, 0]),
                self.frame(0x1CEB_FF00 | sender, &[1, 7, 2, 3, 4, 5, 6, 7]),
                self.frame(0x1CEB_FF00 | sender, &[2, 8, 9, 10, low, high, 0xff, 0xff]),
            ]
        }
    }

    fn bus() -> Bus {
        Bus { sequence: 0, ms: 0 }
    }

    /// Physical values of `signal` in the message `id`; `None` for a gap.
    fn values(state: &StoreState, id: u32, signal: &str) -> Vec<Option<f64>> {
        let id = CanId::extended(id).unwrap();
        state
            .series
            .iter()
            .filter(|series| {
                let key = series.meta.key.as_dbc().unwrap();
                key.message == id && key.signal == signal
            })
            .flat_map(|series| series.samples())
            .map(|sample| match sample.observation.reading {
                MeasurementReading::Gap => None,
                _ => Some(sample.value()),
            })
            .collect()
    }

    #[test]
    fn a_multi_frame_message_gives_one_sample_at_its_last_frame() {
        let mut state = state(&[DEFINED]);
        let frames = bus().broadcast(0x00, 300);
        let mut decoder = Decoder::default();
        // Any split of the input, as the worker delivers it.
        for frame in &frames {
            assert!(values(&state, DEFINED, "Torque").is_empty());
            decoder.process(&mut state, std::slice::from_ref(frame));
        }
        assert_eq!(values(&state, DEFINED, "Torque"), [Some(150.0)]);
        assert_eq!(values(&state, DEFINED, "First"), [Some(7.0)]);
        let sample = state.series[0].samples().front().copied().unwrap();
        assert_eq!(sample.event_id(), Some(frames[2].id));
        // The identifier of the message is not passed off as that of a frame.
        assert!(matches!(
            sample.observation.provenance,
            crate::measurement::SampleProvenance::J1939Transfer { message, .. }
                if message.raw() == DEFINED
        ));
    }

    #[test]
    fn a_signal_beyond_64_bytes_gives_samples() {
        let text = DBC
            .replace("Config: 12", "Config: 100")
            .replace("80|16", "768|16");
        let slot = dbc(1, &text, true);
        let mut state = StoreState::new(64);
        state.set_dbc(Arc::new(vec![slot.clone()]));
        select(&mut state, &slot, DEFINED);
        let mut payload = [0; 105];
        payload[96] = 200;
        payload[100..].fill(0xff);
        let mut bus = bus();
        let mut frames = vec![bus.frame(0x1CEC_FF00, &[0x20, 100, 0, 15, 0xff, 0xe3, 0xfe, 0])];
        for (sequence, bytes) in (1..).zip(payload.chunks(7)) {
            frames.push(bus.frame(0x1CEB_FF00, &[&[sequence], bytes].concat()));
        }
        Decoder::default().process(&mut state, &frames);
        assert_eq!(values(&state, DEFINED, "Torque"), [Some(100.0)]);
    }

    #[test]
    fn senders_are_separate_and_unselected_ones_ignored() {
        let other = 0x0CFE_E321;
        let mut state = state(&[DEFINED, other]);
        let mut bus = bus();
        // Two transfers at the same time and a sender that is not selected.
        let (a, b, c) = (
            bus.broadcast(0x00, 2),
            bus.broadcast(0x21, 4),
            bus.broadcast(0x33, 6),
        );
        let mut mixed: Vec<_> = (0..3).flat_map(|i| [a[i], b[i], c[i]]).collect();
        for (index, frame) in mixed.iter_mut().enumerate() {
            frame.id.sequence = index as u64;
            frame.timestamp = a[0].timestamp;
        }
        Decoder::default().process(&mut state, &mixed);
        assert_eq!(values(&state, DEFINED, "Torque"), [Some(1.0)]);
        // The priority of the selection does not matter: a transfer has none.
        assert_eq!(values(&state, other, "Torque"), [Some(2.0)]);
        assert_eq!(state.series.len(), 4);
    }

    #[test]
    fn a_loss_never_joins_two_messages() {
        let mut state = state(&[DEFINED]);
        let mut bus = bus();
        let (first, second) = (bus.broadcast(0x00, 2), bus.broadcast(0x00, 400));
        // The end of the first and the start of the second message are lost.
        let events = [first[0], first[1], second[2]];
        let mut decoder = Decoder::default();
        decoder.transfers.note_losses(vec![second[2].id]);
        decoder.process(&mut state, &events);
        assert!(values(&state, DEFINED, "Torque").is_empty());

        // The first delivery after the loss has no transport frame.
        let (start, end) = (bus.broadcast(0x00, 2), bus.broadcast(0x00, 500));
        let other = bus.frame(0x18FE_F100, &[0; 8]);
        decoder.process(&mut state, &start[..2]);
        decoder.transfers.note_losses(vec![other.id]);
        decoder.process(&mut state, &[other]);
        decoder.transfers.note_losses(Vec::new());
        decoder.process(&mut state, &end[2..]);
        assert!(values(&state, DEFINED, "Torque").is_empty());

        // The same when the loss lies between two deliveries.
        let third = bus.broadcast(0x00, 6);
        decoder.process(&mut state, &third[..2]);
        decoder.transfers.interrupt(Some(SRC));
        decoder.process(&mut state, &third[2..]);
        assert!(values(&state, DEFINED, "Torque").is_empty());
        let fourth = bus.broadcast(0x00, 8);
        decoder.process(&mut state, &fourth);
        assert_eq!(values(&state, DEFINED, "Torque"), [Some(4.0)]);
    }

    /// Through the queue and the decode thread, live and as a replay.
    #[test]
    fn both_feeds_report_their_gaps() {
        use super::super::{FeedOrigin, SignalHub};
        use std::time::Duration;

        for origin in [FeedOrigin::Live, FeedOrigin::Replay] {
            let hub = SignalHub::with_capacity(64).unwrap();
            hub.set_active_origin(origin);
            let slot = dbc(1, DBC, true);
            hub.with_state(|state| {
                state.set_dbc(Arc::new(vec![slot.clone()]));
                select(state, &slot, DEFINED);
            });
            let mut bus = bus();
            let (a, b, c) = (
                bus.broadcast(0x00, 2),
                bus.broadcast(0x00, 400),
                bus.broadcast(0x00, 6),
            );
            let events = [a[0], a[1], b[2], c[0], c[1], c[2]];
            if origin == FeedOrigin::Live {
                let feed = hub.feed(origin).bind_fixture();
                feed.submit(&events);
                assert!(feed.drain(Duration::from_secs(5)));
            } else {
                let feed = hub.feed(origin).bind_replay().unwrap();
                feed.submit_timeline_with_gaps(
                    events.iter().map(|event| (*event, 0, event.id == b[2].id)),
                );
                assert!(feed.drain(Duration::from_secs(5)));
            }
            let torque = hub.with_state(|state| values(state, DEFINED, "Torque"));
            let torque: Vec<_> = torque.into_iter().flatten().collect();
            assert_eq!(torque, [3.0], "{origin:?}");
        }
    }

    #[test]
    fn a_new_dataset_or_selection_starts_without_old_transfers() {
        let mut state = state(&[DEFINED]);
        let frames = bus().broadcast(0x00, 2);
        let mut decoder = Decoder::default();
        decoder.process(&mut state, &frames[..2]);
        state.reset_data();
        decoder.process(&mut state, &frames[2..]);
        assert!(state.series.is_empty());
        // A replay from the start again.
        state.reset_data();
        decoder.process(&mut state, &frames);
        assert_eq!(values(&state, DEFINED, "Torque"), [Some(1.0)]);

        state.set_dbc(Arc::new(vec![dbc(1, DBC, false)]));
        decoder.process(&mut state, &frames);
        assert!(decoder.transfers.routes.is_empty(), "nothing to join");
        assert!(values(&state, DEFINED, "Torque").is_empty());
    }

    #[test]
    fn only_j1939_messages_are_joined() {
        let plain = DBC.replace("\"J1939\"", "\"StandardCAN\"");
        let slot = dbc(1, &plain, true);
        let mut state = StoreState::new(64);
        state.set_dbc(Arc::new(vec![slot.clone()]));
        select(&mut state, &slot, DEFINED);
        let mut decoder = Decoder::default();
        decoder.process(&mut state, &bus().broadcast(0x00, 2));
        assert!(decoder.transfers.groups.is_empty());
        assert!(state.series.is_empty());
    }

    /// The DBC of the highest priority decides, as for single frames.
    #[test]
    fn a_dbc_of_higher_priority_hides_the_selected_one() {
        let low = dbc(1, DBC, true);
        let high = dbc(2, DBC, true);
        let mut state = StoreState::new(64);
        state.set_dbc(Arc::new(vec![high, low.clone()]));
        select(&mut state, &low, DEFINED);
        Decoder::default().process(&mut state, &bus().broadcast(0x00, 2));
        assert!(state.series.is_empty());
    }

    #[test]
    fn a_directed_message_counts_for_its_destination() {
        // PGN 0xEF00 (PDU1) from 0x00, to 0xF9 or to 0x33.
        let text = DBC.replace("2566841088", &(0x98EF_F900_u32).to_string());
        let slot = dbc(1, &text, true);
        let mut state = StoreState::new(64);
        state.set_dbc(Arc::new(vec![slot.clone()]));
        select(&mut state, &slot, 0x18EF_F900);
        let mut bus = bus();
        let mut decoder = Decoder::default();
        for (to, torque) in [(0x33, 2), (0xF9, 4)] {
            let frames = [
                bus.frame(0x1CEC_0000 | to << 8, &[0x10, 12, 0, 2, 2, 0, 0xef, 0]),
                bus.frame(0x1CEC_0000 | to, &[0x11, 2, 1, 0xff, 0xff, 0, 0xef, 0]),
                bus.frame(0x1CEB_0000 | to << 8, &[1, 7, 2, 3, 4, 5, 6, 7]),
                bus.frame(0x1CEB_0000 | to << 8, &[2, 8, 9, 10, torque, 0, 0xff, 0xff]),
                bus.frame(0x1CEC_0000 | to, &[0x13, 12, 0, 2, 0xff, 0, 0xef, 0]),
            ];
            decoder.process(&mut state, &frames);
        }
        assert_eq!(values(&state, 0x18EF_F900, "Torque"), [Some(2.0)]);
    }
}
