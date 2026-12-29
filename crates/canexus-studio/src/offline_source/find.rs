//! The replay worker's part of the search in a recording.
//!
//! The search reads the file with the engine of the replay, like the time
//! before a position. The views keep what they show until there is a match;
//! then the position moves to it. A search covers the recording, or the
//! range, once and continues at the other end.

use super::*;
use crate::{
    j1939_transport::TransferCollector,
    replay_find::{Query, Status},
};

/// Time one step may take, so that commands are seen soon.
const STEP: Duration = Duration::from_millis(8);
/// First part read backwards; each further one is twice as long.
const FIRST_PART_NS: u64 = 1_000_000_000;

/// Times from the first value up to but not including the second.
type Part = (u64, u64);

pub(super) struct Finding {
    query: Query,
    /// Where the replay stands, and up to where the views got frames.
    position: u64,
    shown_to: u64,
    /// The part to search now and the one after it.
    leg: Part,
    next_leg: Option<Part>,
    /// Being read; within `leg`.
    part: Part,
    /// Matches count behind (forward) or before the starting frame only.
    from: Option<RawEventId>,
    /// Last match in `part`, for a backward search.
    best: Option<(u64, Observed<CanFrame>)>,
    transfers: TransferCollector,
    done_ns: u64,
    total_ns: u64,
}

enum Outcome {
    Continue,
    Found(u64, Observed<CanFrame>),
    Nothing,
}

impl Finding {
    fn enter(&mut self, leg: Part) {
        self.leg = leg;
        self.part = if self.query.forward {
            leg
        } else {
            (leg.1.saturating_sub(FIRST_PART_NS).max(leg.0), leg.1)
        };
    }

    /// Looks at frames of the part. True ends the part early.
    fn look(
        &mut self,
        frames: &[RecordedFrame],
        origins: &crate::trace_format::TimeOrigins,
    ) -> bool {
        for frame in frames {
            let event = &frame.observed;
            self.transfers.observe(std::slice::from_ref(event));
            if self.from == Some(event.id) {
                self.from = None;
                if !self.query.forward {
                    // The frames behind it do not count.
                    return true;
                }
                continue;
            }
            // Backwards, matches before the starting frame are kept in case
            // it follows in this part.
            if self.query.forward && self.from.is_some() {
                continue;
            }
            if self.query.matches(event, origins, self.transfers.log()) {
                self.best = Some((frame.timeline_ns, *event));
                if self.query.forward {
                    return true;
                }
            }
        }
        false
    }

    /// Chooses the next part after one was read to its end.
    fn next(&mut self) -> Outcome {
        if self.from.is_some() && !self.query.forward {
            // The starting frame is before this part.
            self.best = None;
        }
        if let Some((time, event)) = self.best.take() {
            return Outcome::Found(time, event);
        }
        self.done_ns += self.part.1 - self.part.0;
        let start = self.part.0;
        if !self.query.forward && start > self.leg.0 {
            let length = (self.part.1 - start).saturating_mul(2);
            self.part = (start.saturating_sub(length).max(self.leg.0), start);
            return Outcome::Continue;
        }
        self.from = None;
        match self.next_leg.take() {
            Some(leg) => {
                self.enter(leg);
                Outcome::Continue
            }
            None => Outcome::Nothing,
        }
    }
}

impl<S: FrameSource> OfflinePlayer<S> {
    /// Starts a waiting search and reads the next frames of the running one.
    /// False if there is none.
    pub(super) fn find(&mut self, now: Duration) -> bool {
        if self.finding.is_some() && self.finder.is_cancelled() {
            self.end_find(now);
        }
        if let Some(query) = self.finder.take_waiting() {
            self.end_find(now);
            self.begin_find(now, query);
        }
        if self.finding.is_none() {
            return false;
        }
        let until = Instant::now() + STEP;
        while self.finding.is_some() && Instant::now() < until {
            self.find_step(now);
        }
        if let Some(finding) = &self.finding {
            let part = finding.done_ns as f32 / finding.total_ns.max(1) as f32;
            self.finder.report(Status::Running(part.min(1.0)));
        }
        self.dirty = true;
        true
    }

    fn begin_find(&mut self, now: Duration, query: Query) {
        self.pause(now);
        let (start, last) = self.bounds();
        let end = last.saturating_add(1);
        let position = self.engine.position(now);
        let finished = self.engine.state() == ReplayState::Finished || position >= last;
        let shown_to = if finished { end } else { position };
        // Numbers given by the window are not those of the file.
        let from = query.from.filter(|_| !self.window.renumbered());
        let forward = query.forward;
        let behind = if from.is_some() {
            self.shown_from.min(shown_to)
        } else {
            shown_to
        };
        let legs = if forward {
            [(behind, end), (start, shown_to)]
        } else {
            [(start, shown_to), (behind, end)]
        };
        let mut legs = legs.into_iter().filter(|leg| leg.0 < leg.1);
        let Some(first) = legs.next() else {
            self.finder.report(Status::NotFound);
            return;
        };
        let next_leg = legs.next();
        let length = |leg: Part| leg.1 - leg.0;
        let mut finding = Finding {
            query,
            position,
            shown_to,
            leg: first,
            next_leg,
            part: first,
            from,
            best: None,
            transfers: TransferCollector::default(),
            done_ns: 0,
            total_ns: length(first) + next_leg.map_or(0, length),
        };
        finding.enter(first);
        self.finding = Some(finding);
        self.start_part(now);
    }

    /// Moves the reader to the start of the part.
    fn start_part(&mut self, now: Duration) {
        let Some(finding) = &mut self.finding else {
            return;
        };
        finding.transfers.restart();
        let (from, position) = (finding.part.0, finding.position);
        if let Err(error) = self.engine.seek_from(now, from, position) {
            self.fail_find(&error);
        }
    }

    fn find_step(&mut self, now: Duration) {
        let Some(finding) = &mut self.finding else {
            return;
        };
        self.scratch.clear();
        let (end, position) = (finding.part.1, finding.position);
        let read = self.engine.advance(now, end, position, &mut self.scratch);
        let ended = finding.look(&self.scratch, &self.time_origins);
        self.scratch.clear();
        let complete = match read {
            Ok(complete) => complete,
            Err(error) => {
                self.fail_find(&error);
                return;
            }
        };
        if !ended && !complete {
            return;
        }
        match finding.next() {
            Outcome::Continue => self.start_part(now),
            Outcome::Found(time, event) => {
                self.finding = None;
                let last = self.bounds().1;
                // Everything at the time of the match is shown with it.
                self.jumped(now, time.saturating_add(1).min(last));
                self.finder.report(Status::Found {
                    event,
                    epoch: self.page_epoch,
                });
            }
            Outcome::Nothing => {
                self.end_find(now);
                self.finder.report(Status::NotFound);
            }
        }
    }

    /// Ends a search without a match: the replay continues where it was.
    pub(super) fn end_find(&mut self, now: Duration) {
        let Some(finding) = self.finding.take() else {
            return;
        };
        let (position, shown_to) = (finding.position, finding.shown_to);
        let mut read = self
            .engine
            .seek_from(now, position, position)
            .map(|()| shown_to <= position);
        // At the end the last frames were shown already.
        while read == Ok(false) {
            self.scratch.clear();
            read = self
                .engine
                .advance(now, shown_to, position, &mut self.scratch);
        }
        self.scratch.clear();
        if let Err(error) = read {
            self.fail(&error);
        }
        self.finder.report(Status::Idle);
        self.dirty = true;
    }

    fn fail_find(&mut self, error: &ReplayError) {
        self.finding = None;
        self.finder.report(Status::Idle);
        self.fail(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        offline_source::tests::{open, player},
        recording_fixtures::{frame, record, STEP_NS},
        replay_find::Text,
        trace_controls::ModeControls,
        trace_format::{NumberBase, TimeMode, Zone},
    };

    /// Frame `i` of the fixture has the identifier 100 + i % 100 (hex) and is
    /// `i` steps after the first one.
    const COUNT: u64 = 3_000;

    fn query(id: &str, forward: bool, from: Option<u64>) -> Query {
        let controls = ModeControls {
            id: id.to_owned(),
            ..Default::default()
        };
        Query {
            forward,
            from: from.map(|sequence| frame(sequence).id),
            filters: controls.parse_filters().unwrap(),
            text: None,
            dbc: Vec::new(),
            time_mode: TimeMode::Relative,
            base: NumberBase::Hex,
            zone: Zone::Utc,
        }
    }

    fn settle(player: &mut OfflinePlayer<RecordingSource>) {
        for _ in 0..100_000 {
            player.poll(Duration::ZERO);
            if player.lead.is_none() && player.finding.is_none() && !player.finder.is_waiting() {
                return;
            }
        }
        panic!("the search did not end");
    }

    /// Runs a search and returns the number of the match.
    fn search(player: &mut OfflinePlayer<RecordingSource>, query: Query) -> Option<u64> {
        let number = player.finder.start(query);
        settle(player);
        match player.finder.status(number) {
            Status::Found { event, epoch } => {
                // The match is at the end of what the views show.
                let snapshot = player.snapshot(PageRequests::default());
                assert_eq!(snapshot.epoch, epoch);
                assert_eq!(snapshot.rows.last(), Some(&event));
                assert!(player.finder.take_moved());
                Some(event.id.sequence)
            }
            Status::NotFound => None,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_search_covers_the_recording_once_in_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), COUNT, 1 << 16);
        let mut player = player(open(&set).unwrap());
        player.lead_ns = 20 * STEP_NS;
        // At the end, as after opening.
        player.seek(Duration::ZERO, u64::MAX);
        settle(&mut player);
        // Frames 5, 261, ... 2821 have this identifier.
        let last = 5 + 11 * 256;
        assert_eq!(search(&mut player, query("105", false, None)), Some(last));
        let previous = search(&mut player, query("105", false, Some(last)));
        assert_eq!(previous, Some(last - 256));
        let next = search(&mut player, query("105", true, Some(last - 256)));
        assert_eq!(next, Some(last));
        // Continued at the other end.
        assert_eq!(search(&mut player, query("105", true, Some(last))), Some(5));
        assert_eq!(
            search(&mut player, query("105", false, Some(5))),
            Some(last)
        );
        // The only match is the starting frame.
        let only = |forward, from| Query {
            text: Some(Text::Cells {
                needle: "1234".into(),
                columns: vec![crate::trace_controls::Column::Sequence],
            }),
            ..query("", forward, from)
        };
        for (forward, from) in [(true, None), (true, Some(1234)), (false, Some(1234))] {
            assert_eq!(search(&mut player, only(forward, from)), Some(1234));
        }
    }

    #[test]
    fn without_a_match_the_replay_stays_where_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), COUNT, 1 << 16);
        let mut player = player(open(&set).unwrap());
        player.lead_ns = 20 * STEP_NS;
        for target in [100 * STEP_NS, u64::MAX] {
            player.seek(Duration::ZERO, target);
            settle(&mut player);
            let before = player.snapshot(PageRequests::default());
            let status = player.status(Duration::ZERO);
            for forward in [true, false] {
                assert_eq!(search(&mut player, query("7FF", forward, None)), None);
            }
            // The same after a cancelled search.
            let number = player.finder.start(query("7FF", true, None));
            let waiting = player.finder.take_waiting().unwrap();
            player.begin_find(Duration::ZERO, waiting);
            player.find_step(Duration::ZERO);
            assert!(player.finding.is_some());
            player.finder.cancel(number);
            settle(&mut player);
            assert_eq!(player.finder.status(number), Status::Idle);
            let after = player.snapshot(PageRequests::default());
            assert_eq!(
                (after.epoch, after.accepted),
                (before.epoch, before.accepted)
            );
            assert_eq!(player.status(Duration::ZERO), status);
        }
        // Playback goes on with the next frame.
        player.seek(Duration::ZERO, 100 * STEP_NS);
        settle(&mut player);
        assert_eq!(search(&mut player, query("7FF", true, None)), None);
        player.play(Duration::ZERO);
        player.poll(Duration::ZERO);
        let snapshot = player.snapshot(PageRequests::default());
        assert_eq!(snapshot.rows.last(), Some(&frame(100)));
        assert_eq!(snapshot.rows.len(), 21);
    }

    #[test]
    fn a_search_stays_in_the_range_and_a_command_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let set = record(dir.path(), COUNT, 1 << 16);
        let mut player = player(open(&set).unwrap());
        player.set_range(Duration::ZERO, Some((300 * STEP_NS, 600 * STEP_NS)));
        settle(&mut player);
        assert_eq!(search(&mut player, query("105", true, None)), Some(517));
        assert_eq!(
            search(&mut player, query("105", true, Some(517))),
            Some(517)
        );
        assert_eq!(search(&mut player, query("7FF", true, None)), None);

        let number = player.finder.start(query("7FF", true, None));
        apply(&mut player, Command::Seek(400 * STEP_NS), Duration::ZERO);
        settle(&mut player);
        assert_eq!(player.finder.status(number), Status::NotFound);
        // A newer search replaces the older one.
        let old = player.finder.start(query("105", true, None));
        let new = player.finder.start(query("106", true, None));
        settle(&mut player);
        assert_eq!(player.finder.status(old), Status::Idle);
        assert!(matches!(player.finder.status(new), Status::Found { .. }));
    }

    /// Measures a search without a match. Run it in release with
    /// `--ignored --nocapture`; it writes about 700 MB.
    #[test]
    #[ignore = "large recording"]
    fn a_large_recording_is_searched() {
        let dir = tempfile::tempdir().unwrap();
        let count = 5_000_000;
        let set = record(dir.path(), count, 64 << 20);
        let mut player = player(open(&set).unwrap());
        player.seek(Duration::ZERO, u64::MAX);
        settle(&mut player);
        for (name, text) in [
            ("identifier", None),
            (
                "text",
                Some(Text::Cells {
                    needle: "nosuch".into(),
                    columns: crate::visible_columns(
                        crate::trace_projection::TraceMode::Chronological,
                        &crate::workspace_layout::TraceColumns::default(),
                    )
                    .iter()
                    .map(|column| column.0)
                    .collect(),
                }),
            ),
        ] {
            for forward in [true, false] {
                let id = if text.is_some() { "" } else { "7FF" };
                let started = Instant::now();
                let found = search(
                    &mut player,
                    Query {
                        text: text.clone(),
                        ..query(id, forward, None)
                    },
                );
                assert_eq!(found, None);
                println!(
                    "{name}, forward {forward}: {count} frames in {:?}",
                    started.elapsed()
                );
            }
        }
    }
}
