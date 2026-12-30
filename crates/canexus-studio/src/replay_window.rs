//! The frames of a replay that the Trace views show (DEV-032).
//!
//! They are kept in the same kind of history as those of a measurement, so
//! filters, sorting, Fixed mode, search and export cover all of them and not
//! only the page on screen (REQ-CAN-007, REQ-TRACE-047).

use std::{
    collections::{BTreeSet, VecDeque},
    mem::size_of,
    sync::Arc,
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed, RawEventId},
    ingest::SharedBatch,
    recording::{mdf4::provenance::OriginalProvenance, reader::RecordedFrame},
    trace_history::{HistoryLimits, TraceHistory},
    SourceId,
};

use crate::{capture::ROW_LIMIT, timing_section::ReplayOrder};

/// Most frames kept; the oldest are released first.
pub(crate) const WINDOW_FRAMES: usize = 256 * 1024;

const FRAME_BYTES: usize = size_of::<Observed<CanFrame>>();

/// Entries per shared part of [`Provenances`].
const PART_ENTRIES: usize = 1024;

type Key = (RawEventId, ChannelId);

/// Original MDF4 metadata of retained frames, by rising frame number.
///
/// A copy shares the entries, so every published snapshot can have one.
#[derive(Clone, Debug, Default)]
pub(crate) struct Provenances {
    parts: VecDeque<Arc<Vec<(Key, OriginalProvenance)>>>,
}

impl Provenances {
    pub(crate) fn get(&self, key: &Key) -> Option<&OriginalProvenance> {
        let sequence = key.0.sequence;
        let before = |entry: &(Key, OriginalProvenance)| entry.0 .0.sequence < sequence;
        let part = self
            .parts
            .partition_point(|part| part.last().is_some_and(before));
        let part = self.parts.get(part)?;
        let (found, provenance) = part.get(part.partition_point(before))?;
        (found == key).then_some(provenance)
    }

    fn push(&mut self, key: Key, provenance: OriginalProvenance) {
        match self.parts.back_mut() {
            Some(part) if part.len() < PART_ENTRIES => {
                Arc::make_mut(part).push((key, provenance));
            }
            _ => self.parts.push_back(Arc::new(vec![(key, provenance)])),
        }
    }

    /// Releases the parts whose frames are all older than `sequence`.
    fn release_before(&mut self, sequence: u64) {
        while self
            .parts
            .front()
            .and_then(|part| part.last())
            .is_some_and(|entry| entry.0 .0.sequence < sequence)
        {
            self.parts.pop_front();
        }
    }
}

impl FromIterator<(Key, OriginalProvenance)> for Provenances {
    fn from_iter<I: IntoIterator<Item = (Key, OriginalProvenance)>>(entries: I) -> Self {
        let mut all = Self::default();
        for (key, provenance) in entries {
            all.push(key, provenance);
        }
        all
    }
}

/// Bounded history of the frames shown since the last jump.
pub(crate) struct ReplayWindow {
    history: TraceHistory<CanFrame>,
    limits: HistoryLimits,
    provenances: Provenances,
    admitted: u64,
    renumbered: bool,
    /// Numbers of the frames after a gap in the file.
    gaps: Arc<BTreeSet<u64>>,
}

impl ReplayWindow {
    /// An empty window for at most `frames` frames.
    pub(crate) fn new(frames: usize) -> Self {
        let bytes = frames.max(1) * FRAME_BYTES;
        let limits = HistoryLimits::new(bytes, frames.max(1), ROW_LIMIT).expect("positive limits");
        Self {
            history: TraceHistory::new(SourceId::new(0), limits),
            limits,
            provenances: Provenances::default(),
            admitted: 0,
            renumbered: false,
            gaps: Arc::default(),
        }
    }

    pub(crate) fn history(&self) -> &TraceHistory<CanFrame> {
        &self.history
    }

    pub(crate) fn provenances(&self) -> &Provenances {
        &self.provenances
    }

    /// Frames that entered the window since the recording was opened.
    pub(crate) fn admitted(&self) -> u64 {
        self.admitted
    }

    /// Records of the file before the frame with this number are missing.
    pub(crate) fn note_gap(&mut self, sequence: u64) {
        let oldest = self.history.oldest().map_or(0, |id| id.sequence);
        let gaps = Arc::make_mut(&mut self.gaps);
        while gaps.first().is_some_and(|&gap| gap < oldest) {
            gaps.pop_first();
        }
        gaps.insert(sequence);
    }

    pub(crate) fn order(&self) -> ReplayOrder {
        ReplayOrder {
            gaps: Arc::clone(&self.gaps),
            renumbered: self.renumbered,
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.history.stats().retained_events
    }

    /// Whether a frame of the window has another number than in the file.
    pub(crate) fn renumbered(&self) -> bool {
        self.renumbered
    }

    pub(crate) fn clear(&mut self) {
        self.history = TraceHistory::new(self.history.source(), self.limits);
        self.provenances = Provenances::default();
        self.renumbered = false;
        self.gaps = Arc::default();
    }

    /// Adds `frames` and releases the oldest ones beyond the limit.
    ///
    /// The numbers of a history rise and have one source. A frame for which
    /// that is not so, as in a file joined from several, gets the source of
    /// the window and the next free number, also in `frames`.
    pub(crate) fn extend(&mut self, frames: &mut [RecordedFrame]) {
        for part in frames.chunks_mut(self.limits.max_event_bytes() / FRAME_BYTES) {
            let mut last = self.history.newest().map(|id| id.sequence);
            if last.is_none() {
                self.history = TraceHistory::new(part[0].observed.id.source, self.limits);
            }
            let source = self.history.source();
            for frame in &mut *part {
                let id = &mut frame.observed.id;
                if let Some(last) = last {
                    if id.source != source || id.sequence <= last {
                        *id = RawEventId {
                            source,
                            sequence: last.saturating_add(1),
                        };
                        self.renumbered = true;
                    }
                }
                last = Some(id.sequence);
            }
            let events: Vec<_> = part.iter().map(|frame| frame.observed).collect();
            if self
                .history
                .append(SharedBatch::from_events(events))
                .is_err()
            {
                // Only possible if the file uses the highest number there is.
                continue;
            }
            for frame in &*part {
                if let Some(provenance) = frame.original_provenance {
                    let key = (frame.observed.id, frame.observed.channel);
                    self.provenances.push(key, provenance);
                }
            }
            if let Some(oldest) = self.history.oldest() {
                self.provenances.release_before(oldest.sequence);
            }
            self.admitted += part.len() as u64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording_fixtures::frame;
    use canexus_core::{
        time::{correlation::ClockEpoch, ClockDomainId},
        trace_history::SequenceAnchor,
    };

    fn recorded(sequence: u64) -> RecordedFrame {
        RecordedFrame {
            observed: frame(sequence),
            original_provenance: None,
            timeline_ns: sequence,
            offset: 0,
        }
    }

    fn add(window: &mut ReplayWindow, sequences: std::ops::Range<u64>) {
        let mut frames: Vec<_> = sequences.map(recorded).collect();
        window.extend(&mut frames);
    }

    fn page(window: &ReplayWindow, anchor: SequenceAnchor) -> Vec<u64> {
        let rows = window.history().sequence_page(anchor, 3).unwrap();
        rows.iter().map(|row| row.id.sequence).collect()
    }

    #[test]
    fn the_oldest_frames_go_first() {
        let mut window = ReplayWindow::new(100);
        window.extend(&mut []);
        assert_eq!(window.len(), 0);
        for start in (0..240).step_by(40) {
            add(&mut window, start..start + 40);
            assert!(window.len() <= 100);
        }
        assert_eq!(page(&window, SequenceAnchor::Latest), [237, 238, 239]);
        assert_eq!(window.history().oldest().unwrap().sequence, 160);
        assert_eq!(page(&window, SequenceAnchor::AtOrAfter(0)), [160, 161, 162]);
        assert_eq!(window.admitted(), 240);
        window.clear();
        assert_eq!(window.len(), 0);
        // More frames at once than the window has room for.
        add(&mut window, 0..150);
        assert_eq!(page(&window, SequenceAnchor::Latest), [147, 148, 149]);
        assert_eq!(window.admitted(), 390);
    }

    #[test]
    fn frames_that_do_not_follow_get_the_next_number() {
        let mut window = ReplayWindow::new(100);
        let mut other = recorded(7);
        other.observed.id.source = SourceId::new(9);
        let mut frames = [recorded(10), other, recorded(11), recorded(3), recorded(20)];
        window.extend(&mut frames);
        let numbers = frames.map(|frame| frame.observed.id.sequence);
        assert_eq!(numbers, [10, 11, 12, 13, 20]);
        assert!(frames
            .iter()
            .all(|frame| frame.observed.id.source == frame_source()));
        assert_eq!(window.len(), 5);
        assert!(window.renumbered());
        // A window that starts with the other source keeps its number.
        window.clear();
        window.extend(&mut [other]);
        assert_eq!(page(&window, SequenceAnchor::Latest), [7]);
        assert!(!window.renumbered());
        assert_eq!(window.history().source(), SourceId::new(9));
        // Nothing is after the highest number.
        window.clear();
        window.extend(&mut [recorded(u64::MAX)]);
        window.extend(&mut [recorded(1)]);
        assert_eq!(window.len(), 1);
    }

    fn frame_source() -> SourceId {
        frame(0).id.source
    }

    #[test]
    fn provenance_follows_the_retained_frames_and_copies_stay() {
        let provenance = |sequence| OriginalProvenance {
            id: RawEventId {
                source: SourceId::new(77),
                sequence: sequence + 1_000,
            },
            channel: ChannelId::new(0),
            timestamp: frame(0).timestamp,
            reference: ClockEpoch {
                domain: ClockDomainId::new(9),
                generation: 1,
            },
            reference_bounds_ns: (0, 0),
        };
        let mut window = ReplayWindow::new(2_000);
        let mut copy = Provenances::default();
        for sequence in 0..5_000 {
            // Every other frame has some.
            let mut frame = recorded(sequence);
            frame.original_provenance = (sequence % 2 == 0).then(|| provenance(sequence));
            window.extend(&mut [frame]);
            if sequence == 1_500 {
                copy = window.provenances().clone();
            }
        }
        let key = |sequence| (frame(sequence).id, frame(sequence).channel);
        let found = |all: &Provenances, sequence| {
            let found = all.get(&key(sequence));
            found.map(|found| found.id.sequence)
        };
        assert_eq!(found(window.provenances(), 4_998), Some(5_998));
        assert_eq!(found(window.provenances(), 3_000), Some(4_000));
        assert_eq!(found(window.provenances(), 3_001), None);
        assert_eq!(found(window.provenances(), 0), None);
        assert!(window.provenances().parts.len() <= 3);
        assert_eq!(found(&copy, 0), Some(1_000));
        assert_eq!(found(&copy, 1_500), Some(2_500));
        assert_eq!(found(&copy, 1_502), None);
    }
}
