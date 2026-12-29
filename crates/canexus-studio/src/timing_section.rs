//! Message timing of a section of the Trace (REQ-TRACE-041): of all frames
//! from one to another, which the user chose there.
//!
//! The capture keeps its statistics only since the start and for the last
//! seconds. A section is therefore measured from the retained history, in RAM
//! and on disk, on a thread of its own and by the same [`TimingCollector`].

use std::{
    collections::BTreeSet,
    ops::ControlFlow,
    sync::{
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    thread,
};

use canexus_core::{
    can::CanFrame,
    event::Observed,
    recording::reader::CancelToken,
    trace_spill::{SpillError, TraceSpill},
};
use eframe::egui;

use crate::{
    capture::Snapshot,
    dbc_library::DbcSlot,
    msg_timing::{TimeoutChoice, TimingCollector, TimingRequest, TimingSnapshot},
    trace_query::{HistorySource, QueryError, RamSource},
};

/// Frames measured between two cancellation checks.
const CANCEL_STRIDE: u64 = 4096;
/// Reads of the disk without holding the RAM history, before the rest is read
/// while holding it. More is only moved to the disk during a fast measurement.
const DISK_ROUNDS: u32 = 3;

/// Numbers of the first and the last frame of a section, both included.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Bounds {
    pub(crate) first: u64,
    pub(crate) last: u64,
    /// Measurement or replay position that gave the numbers.
    pub(crate) epoch: u64,
}

/// What is known about the numbers of the frames of a replay.
#[derive(Clone, Debug, Default)]
pub(crate) struct ReplayOrder {
    /// Frames before which records of the file could not be read.
    pub(crate) gaps: Arc<BTreeSet<u64>>,
    /// Frames have other numbers than in the file, so its sources are no
    /// longer known.
    pub(crate) renumbered: bool,
}

/// The measured section.
#[derive(Debug)]
pub(crate) struct Measured {
    pub(crate) timing: TimingSnapshot,
    /// First and last frame that was still there.
    pub(crate) ends: Option<(Observed<CanFrame>, Observed<CanFrame>)>,
    pub(crate) frames: u64,
    /// What makes the numbers incomplete.
    pub(crate) notes: Vec<String>,
}

/// The section that the Bus Statistics show.
pub(crate) struct Section {
    bounds: Bounds,
    /// Names and limits; a change measures again.
    request: TimingRequest,
    /// The history was that of a running measurement.
    live: bool,
    running: Option<Receiver<Result<Measured, QueryError>>>,
    /// Last result; stays until the next one is there.
    result: Option<Result<Measured, String>>,
    cancel: CancelToken,
}

impl Drop for Section {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// What to show of a [`Section`].
pub(crate) enum Shown<'a> {
    Running,
    Done(&'a Measured),
    Failed(&'a str),
}

impl Section {
    /// Starts to measure the frames in `bounds`.
    pub(crate) fn start(
        bounds: Bounds,
        snapshot: &Snapshot,
        dbc: &[DbcSlot],
        timeout: TimeoutChoice,
        ctx: &egui::Context,
    ) -> Self {
        let request = TimingRequest::default();
        request.offer(dbc, timeout);
        let mut section = Self {
            bounds,
            request,
            live: false,
            running: None,
            result: None,
            cancel: CancelToken::new(),
        };
        section.measure(snapshot, ctx);
        section
    }

    fn measure(&mut self, snapshot: &Snapshot, ctx: &egui::Context) {
        self.cancel.cancel();
        self.cancel = CancelToken::new();
        self.running = None;
        let Some(source) = HistorySource::from_snapshot(snapshot) else {
            self.result = Some(Err("The frames are no longer there.".to_owned()));
            return;
        };
        self.live = matches!(source.ram, RamSource::Live(_));
        let order = snapshot
            .replay
            .is_some()
            .then(|| snapshot.replay_order.clone());
        let (bounds, cancel) = (self.bounds, self.cancel.clone());
        let collector = TimingCollector::new(self.request.clone());
        let ctx = ctx.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("timing-section".to_owned())
            .spawn(move || {
                let measured = measure(&source, order, bounds, collector, &cancel);
                // A dropped receiver only means that nobody waits any more.
                let _ = sender.send(measured);
                ctx.request_repaint();
            });
        match spawned {
            Ok(_) => self.running = Some(receiver),
            Err(error) => {
                self.result = Some(Err(format!("Cannot start the measurement: {error}")));
            }
        }
    }

    /// Takes the result, and measures again after a change of the DBCs or the
    /// timeout. Returns whether the section still belongs to `snapshot`.
    pub(crate) fn follow(
        &mut self,
        snapshot: &Snapshot,
        dbc: &[DbcSlot],
        timeout: TimeoutChoice,
        ctx: &egui::Context,
    ) -> bool {
        if snapshot.epoch != self.bounds.epoch {
            return false;
        }
        if self.request.offer(dbc, timeout) {
            self.measure(snapshot, ctx);
        }
        if let Some(receiver) = &self.running {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return true,
                Err(TryRecvError::Disconnected) => {
                    Err(QueryError::Source("The measurement failed.".to_owned()))
                }
            };
            self.running = None;
            self.result = Some(match result {
                Ok(measured) => Ok(measured),
                Err(QueryError::Source(_)) if self.live && snapshot.archive.is_some() => {
                    // Stopped in between: the frames are now in the archive.
                    self.measure(snapshot, ctx);
                    return true;
                }
                Err(QueryError::Source(error)) => Err(error),
                Err(QueryError::Cancelled) => Err("Cancelled.".to_owned()),
            });
        }
        true
    }

    pub(crate) fn shown(&self) -> Shown<'_> {
        match &self.result {
            None => Shown::Running,
            Some(Ok(measured)) => Shown::Done(measured),
            Some(Err(error)) => Shown::Failed(error),
        }
    }
}

/// Takes the frames of a section in their order.
struct Scan<'a> {
    collector: TimingCollector,
    order: Option<ReplayOrder>,
    bounds: Bounds,
    ends: Option<(Observed<CanFrame>, Observed<CanFrame>)>,
    frames: u64,
    cancel: &'a CancelToken,
}

impl Scan<'_> {
    /// Number of the next frame to read.
    fn next(&self) -> u64 {
        let last = self.ends.map(|(_, last)| last.id.sequence);
        last.map_or(self.bounds.first, |last| last.saturating_add(1))
    }

    fn event(&mut self, event: &Observed<CanFrame>) -> ControlFlow<()> {
        let number = event.id.sequence;
        if number > self.bounds.last {
            return ControlFlow::Break(());
        }
        if number < self.next() {
            return ControlFlow::Continue(());
        }
        if self.ends.is_some() {
            // The numbers of a measurement have no holes unless frames are
            // missing. Those of a file can, for example without the other
            // channels; there only an unreadable record is a gap.
            let gap = match &self.order {
                None => number != self.next(),
                Some(order) => order.gaps.range(self.next()..=number).next().is_some(),
            };
            if gap {
                self.collector.note_gap();
            }
        }
        self.collector.observe(std::slice::from_ref(event));
        let first = self.ends.map_or(*event, |(first, _)| first);
        self.ends = Some((first, *event));
        self.frames += 1;
        if self.frames.is_multiple_of(CANCEL_STRIDE) && self.cancel.is_cancelled() {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    /// Reads the disk history up to `last`; returns why it cannot be read.
    fn disk(&mut self, spill: &TraceSpill, last: u64) -> Result<Option<String>, QueryError> {
        let (first, cancel) = (self.next(), self.cancel);
        match spill.scan(first, last, Some(cancel), |event| self.event(&event)) {
            Ok(_) => Ok(None),
            Err(SpillError::Cancelled) => Err(QueryError::Cancelled),
            Err(error) => Ok(Some(format!(
                "The Trace history on disk cannot be read ({error:?})."
            ))),
        }
    }
}

/// Measures the frames in `bounds`. Blocking; run it on a worker.
fn measure(
    source: &HistorySource,
    order: Option<ReplayOrder>,
    bounds: Bounds,
    mut collector: TimingCollector,
    cancel: &CancelToken,
) -> Result<Measured, QueryError> {
    collector.refresh();
    let renumbered = order.as_ref().is_some_and(|order| order.renumbered);
    let mut scan = Scan {
        collector,
        order,
        bounds,
        ends: None,
        frames: 0,
        cancel,
    };
    let mut disk = source.spill.as_deref();
    let mut disk_error = None;
    // Frames on disk that were already read.
    let mut read = bounds.first;
    for round in 1.. {
        let view = source.ram_view(cancel)?;
        let oldest = view.oldest_sequence().unwrap_or(u64::MAX);
        let through = bounds.last.min(oldest.saturating_sub(1));
        if let Some(spill) = disk.filter(|_| read < oldest && read <= bounds.last) {
            // Holding the frames in RAM for long would take their memory from
            // a running measurement.
            let held = (round > DISK_ROUNDS).then_some(view);
            crate::trace_export::wait_for_spill_drain(spill, cancel);
            disk_error = scan.disk(spill, through)?;
            read = through.saturating_add(1);
            if disk_error.is_some() {
                disk = None;
            }
            let Some(view) = held else { continue };
            ram(&mut scan, view);
        } else {
            ram(&mut scan, view);
        }
        break;
    }
    if cancel.is_cancelled() {
        return Err(QueryError::Cancelled);
    }
    let mut notes = Vec::new();
    let start = scan.ends.map(|(first, _)| first.id.sequence);
    if start != Some(bounds.first) {
        notes.push("The first frames of the section are no longer in the history.".to_owned());
    }
    notes.extend(disk_error);
    if renumbered {
        notes.push("Files joined into this recording are not told apart.".to_owned());
    }
    Ok(Measured {
        timing: scan.collector.snapshot(),
        ends: scan.ends,
        frames: scan.frames,
        notes,
    })
}

/// Reads the frames in RAM and releases each batch once it is done.
fn ram(scan: &mut Scan<'_>, view: canexus_core::trace_query::RetainedView<CanFrame>) {
    for batch in view.into_batches() {
        let events = batch.events();
        if events
            .last()
            .is_none_or(|event| event.id.sequence < scan.next())
        {
            continue;
        }
        for event in events {
            if scan.event(event).is_break() {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dbc_library::{import_text, ChannelScope},
        spill_pages::fixture::evicted_history,
        trace_query::tests::{archive_source, batch_of, history_of, traffic},
    };
    use canexus_core::{
        dbc::DbcSourceId,
        event::EventDirection,
        trace_history::{HistoryLimits, TraceHistory},
    };

    fn bounds(first: u64, last: u64) -> Bounds {
        Bounds {
            first,
            last,
            epoch: 0,
        }
    }

    fn collector() -> TimingCollector {
        let request = TimingRequest::default();
        request.offer(&[], TimeoutChoice::Off);
        TimingCollector::new(request)
    }

    fn run(source: &HistorySource, order: Option<ReplayOrder>, bounds: Bounds) -> Measured {
        measure(source, order, bounds, collector(), &CancelToken::new()).unwrap()
    }

    /// The table that the capture would have after only these frames.
    fn expected(events: impl Iterator<Item = Observed<CanFrame>>) -> TimingSnapshot {
        let mut collector = collector();
        collector.refresh();
        collector.observe(&events.collect::<Vec<_>>());
        collector.snapshot()
    }

    #[test]
    fn a_section_is_timed_like_a_measurement_of_only_its_frames() {
        let source = archive_source(history_of(900, 64));
        let measured = run(&source, None, bounds(100, 611));
        assert_eq!(measured.timing, expected((100..=611).map(traffic)));
        assert_eq!(measured.frames, 512);
        assert_eq!(measured.ends, Some((traffic(100), traffic(611))));
        assert!(measured.notes.is_empty());
        let received = (100..=611)
            .map(traffic)
            .filter(|event| event.direction == EventDirection::Rx);
        let rows = measured.timing.rows.iter();
        assert_eq!(
            rows.map(|row| row.observations).sum::<u64>(),
            received.count() as u64
        );
    }

    #[test]
    fn a_section_reaches_from_the_disk_into_the_ram() {
        let dir = tempfile::tempdir().unwrap();
        let (spill, history) = evicted_history(dir.path(), 40, 16 << 20);
        let oldest = history.oldest().unwrap().sequence;
        let newest = history.newest().unwrap().sequence;
        assert!(oldest > 20);
        let mut source = archive_source(history);
        let all = bounds(5, newest);
        let missing = run(&source, None, all);
        assert_eq!(missing.frames, newest - oldest + 1);
        assert_eq!(missing.notes.len(), 1, "says that the start is gone");

        source.spill = Some(spill);
        let measured = run(&source, None, all);
        assert_eq!(measured.frames, newest - 4);
        assert_eq!(measured.timing.loss_fences, 0);
        assert!(measured.notes.is_empty());
        // Entirely on disk.
        let measured = run(&source, None, bounds(5, 9));
        assert_eq!((measured.frames, measured.timing.loss_fences), (5, 0));
    }

    /// A history in which the frames 20 to 29 are missing.
    fn holed() -> HistorySource {
        let limits = HistoryLimits::new(1 << 30, 1 << 20, 2048).unwrap();
        let mut history = TraceHistory::new(traffic(0).id.source, limits);
        for range in [0..20, 30..60] {
            let events: Vec<_> = range.map(traffic).collect();
            history.append(batch_of(&events)).unwrap();
        }
        archive_source(history)
    }

    #[test]
    fn no_period_spans_missing_frames() {
        let live = run(&holed(), None, bounds(0, 59));
        assert_eq!(live.timing.loss_fences, 1);
        // The numbers of a file may have holes; its reader knows the gaps.
        let whole = run(&holed(), Some(ReplayOrder::default()), bounds(0, 59));
        assert_eq!(whole.timing.loss_fences, 0);
        let mut order = ReplayOrder {
            gaps: Arc::new(BTreeSet::from([0, 30, 60])),
            renumbered: false,
        };
        let gap = run(&holed(), Some(order.clone()), bounds(0, 59));
        assert_eq!(gap.timing, live.timing);
        assert!(gap.notes.is_empty());
        order.renumbered = true;
        assert_eq!(run(&holed(), Some(order), bounds(0, 59)).notes.len(), 1);
    }

    #[test]
    fn a_section_follows_the_settings_and_ends_with_its_measurement() {
        let source = archive_source(history_of(300, 64));
        let RamSource::Archive(archive) = source.ram else {
            unreachable!()
        };
        let mut snapshot = Snapshot {
            archive: Some(archive),
            ..Snapshot::default()
        };
        let ctx = egui::Context::default();
        let off = TimeoutChoice::Off;
        let mut section = Section::start(bounds(10, 200), &snapshot, &[], off, &ctx);
        let wait = |section: &mut Section, dbc: &[DbcSlot], timeout| {
            for _ in 0..500 {
                assert!(section.follow(&snapshot, dbc, timeout, &ctx));
                if section.running.is_none() {
                    break;
                }
                thread::sleep(std::time::Duration::from_millis(5));
            }
            let Shown::Done(measured) = section.shown() else {
                panic!("not measured");
            };
            (measured.frames, measured.timing.policy)
        };
        assert_eq!(wait(&mut section, &[], off), (191, Some(off.policy())));
        let text = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\nBO_ 256 Fast: 8 ECU\n";
        let slot = DbcSlot {
            entry: Arc::new(
                import_text(DbcSourceId::new(1), "a".into(), None, text, false).unwrap(),
            ),
            scope: ChannelScope::All,
            enabled: true,
        };
        let double = TimeoutChoice::Cycles200;
        let found = wait(&mut section, std::slice::from_ref(&slot), double);
        assert_eq!(found, (191, Some(double.policy())));
        let Shown::Done(measured) = section.shown() else {
            unreachable!()
        };
        assert!(measured.timing.rows.iter().any(|row| &*row.name == "Fast"));

        snapshot.epoch += 1;
        assert!(!section.follow(&snapshot, &[slot], double, &ctx));
    }
}
