//! Deterministic, sans-IO virtual replay engine.
//!
//! The engine never reads a clock, sleeps or spawns threads: the caller
//! supplies a monotonic `Duration` (any fixed origin) with each control call
//! and poll. Playback position is a pure function of the last control event
//! and the supplied time, so identical inputs always produce identical
//! output. Frames are emitted unchanged, in file order, in bounded batches.
//!
//! This is a virtual (offline) replay: emitted frames feed analysis views and
//! must never be routed to a physical transmitter by this module. Related
//! requirements: REQ-LOG-001, REQ-TRACE-046/047/048, REQ-CAN-007/010
//! (offline seek, pause and speed without activating physical replay).

use std::time::Duration;

use super::reader::{CancelToken, ReadError, ReadErrorKind, RecordedFrame};

/// A time-seekable stream of recorded frames in file order.
pub trait FrameSource {
    /// Next frame, `Ok(None)` at the end of the data.
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError>;

    /// Positions the source so the next frame is the first one whose
    /// timeline is at or after `timeline_ns`.
    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError>;

    /// Smallest and largest timeline value when known (for example from an
    /// index).
    fn bounds(&self) -> Option<(u64, u64)>;
}

/// Playback rate. Finite rates use integer milli-units: 1000 is 1.0x.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Speed {
    /// Scaled real time, `0.1x` (100) through `100x` (100_000).
    Milli(u32),
    /// Every remaining frame is due immediately ("as fast as possible"),
    /// still limited by the batch size per poll.
    Unbounded,
}

impl Speed {
    /// Slowest accepted finite rate (0.1x).
    pub const MIN_MILLI: u32 = 100;
    /// Fastest accepted finite rate (100x).
    pub const MAX_MILLI: u32 = 100_000;
    /// Real time.
    pub const REAL_TIME: Self = Self::Milli(1000);

    /// Validates a finite rate.
    #[must_use]
    pub const fn new(milli: u32) -> Option<Self> {
        if milli >= Self::MIN_MILLI && milli <= Self::MAX_MILLI {
            Some(Self::Milli(milli))
        } else {
            None
        }
    }
}

/// Observable engine state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayState {
    /// Position is held; polls emit nothing.
    Paused,
    /// Position advances with the supplied time.
    Playing,
    /// Playing and the source is exhausted.
    Finished,
    /// Cancelled; terminal.
    Cancelled,
    /// A fatal source error occurred; terminal.
    Failed,
}

/// Failure of an engine call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayError {
    /// Fatal source failure.
    Source(ReadError),
    /// Batch size of zero.
    ZeroBatch,
    /// Finite speed outside 0.1x..=100x.
    InvalidSpeed,
    /// Range start is not strictly before its end.
    InvalidRange,
    /// Range lies (partly) outside the known source bounds.
    RangeOutOfBounds,
    /// Looping was requested without a range and without known bounds.
    LoopNeedsBounds,
}

/// Result of one poll.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PollStatus {
    /// Frames appended to the output by this poll.
    pub emitted: usize,
    /// State after the poll.
    pub state: ReplayState,
    /// Wall time from `now` until the next frame is due, if known. Zero when
    /// more frames are already due (batch limit reached).
    pub next_due_in: Option<Duration>,
}

/// Work bound per poll when the source yields many invalid packets.
const MAX_SOURCE_READS_PER_POLL: usize = 4096;

/// Virtual replay engine over any [`FrameSource`].
pub struct ReplayEngine<S> {
    source: S,
    max_batch: usize,
    cancel: CancelToken,
    speed: Speed,
    playing: bool,
    positioned: bool,
    exhausted: bool,
    failed: bool,
    cancelled: bool,
    truncated: bool,
    base_position: u64,
    base_wall: Duration,
    pending: Option<RecordedFrame>,
    emitted: u64,
    skipped_invalid: u64,
    /// The pending (or next loaded) frame follows a skipped invalid packet.
    after_skip: bool,
    /// Batch offsets of the last poll's frames that follow a skip.
    poll_gaps: Vec<usize>,
    /// Batch offset at which the last poll wrapped to the range start.
    poll_wrap: Option<usize>,
    range: Option<(u64, u64)>,
    looping: bool,
    loop_iterations: u64,
    iter_emitted: u64,
}

impl<S: FrameSource> ReplayEngine<S> {
    /// Creates a paused engine emitting at most `max_batch` frames per poll.
    pub fn new(source: S, max_batch: usize) -> Result<Self, ReplayError> {
        if max_batch == 0 {
            return Err(ReplayError::ZeroBatch);
        }
        Ok(Self {
            source,
            max_batch,
            cancel: CancelToken::new(),
            speed: Speed::REAL_TIME,
            playing: false,
            positioned: false,
            exhausted: false,
            failed: false,
            cancelled: false,
            truncated: false,
            base_position: 0,
            base_wall: Duration::ZERO,
            pending: None,
            emitted: 0,
            skipped_invalid: 0,
            after_skip: false,
            poll_gaps: Vec::new(),
            poll_wrap: None,
            range: None,
            looping: false,
            loop_iterations: 0,
            iter_emitted: 0,
        })
    }

    /// Token another thread may use to cancel the engine.
    #[must_use]
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Cancels the engine; terminal. Buffered state is dropped.
    pub fn cancel(&mut self) {
        self.cancel.cancel();
        self.cancelled = true;
        self.pending = None;
        self.playing = false;
    }

    /// The wrapped source.
    #[must_use]
    pub const fn source(&self) -> &S {
        &self.source
    }

    /// Frames emitted so far.
    #[must_use]
    pub const fn emitted(&self) -> u64 {
        self.emitted
    }

    /// Recoverable invalid packets skipped.
    #[must_use]
    pub const fn skipped_invalid(&self) -> u64 {
        self.skipped_invalid
    }

    /// Offsets, within the frames the last [`Self::poll`] appended, of the
    /// frames that directly follow one or more skipped invalid packets, in
    /// ascending order. A consumer that measures intervals between frames
    /// must not span such a gap. Bounded by the batch size.
    #[must_use]
    pub fn last_poll_gaps(&self) -> &[usize] {
        &self.poll_gaps
    }

    /// Offset, within the frames the last [`Self::poll`] appended, of the
    /// first frame after a loop wrap. The timeline jumps back there, so a
    /// consumer must treat it like a seek. It equals the number of appended
    /// frames when the wrap was not followed by a frame yet. A poll wraps at
    /// most once.
    #[must_use]
    pub const fn last_poll_wrap(&self) -> Option<usize> {
        self.poll_wrap
    }

    /// True if the source ended in a truncated block (incomplete recording).
    #[must_use]
    pub const fn truncated(&self) -> bool {
        self.truncated
    }

    /// Current state.
    #[must_use]
    pub fn state(&self) -> ReplayState {
        if self.cancelled || self.cancel.is_cancelled() {
            ReplayState::Cancelled
        } else if self.failed {
            ReplayState::Failed
        } else if self.exhausted && self.pending.is_none() && !self.wraps() {
            ReplayState::Finished
        } else if self.playing {
            ReplayState::Playing
        } else {
            ReplayState::Paused
        }
    }

    /// Number of completed loop wraps (REQ-TX-016). Stalls longer than one
    /// range length skip whole iterations; each skipped iteration counts.
    #[must_use]
    pub const fn loop_iterations(&self) -> u64 {
        self.loop_iterations
    }

    /// Active playback range `(start_ns, end_ns)`, both inclusive.
    #[must_use]
    pub const fn range(&self) -> Option<(u64, u64)> {
        self.range
    }

    /// Whether looping is enabled.
    #[must_use]
    pub const fn looping(&self) -> bool {
        self.looping
    }

    /// Range that bounds playback: the explicit range, else the source
    /// bounds while looping.
    fn active_range(&self) -> Option<(u64, u64)> {
        self.range.or_else(|| {
            if self.looping {
                self.source.bounds().filter(|(first, last)| last > first)
            } else {
                None
            }
        })
    }

    /// Current playback speed.
    #[must_use]
    pub const fn speed(&self) -> Speed {
        self.speed
    }

    /// True when reaching the end of the data wraps instead of finishing.
    fn wraps(&self) -> bool {
        // An unbounded pass that emitted nothing would spin; it finishes.
        let empty_pass = self.speed == Speed::Unbounded && self.iter_emitted == 0 && self.exhausted;
        self.looping && self.active_range().is_some() && !empty_pass
    }

    /// Folds a raw position that ran past the range end of a looping,
    /// playing, finite-speed engine back into the range.
    fn fold_loop(&self, raw: u64) -> u64 {
        if let Some((start, end)) = self.active_range() {
            if self.looping && self.playing && end > start && self.speed != Speed::Unbounded {
                let q = raw.saturating_sub(start);
                let period = end - start;
                if q > period {
                    return start + q % period;
                }
            }
        }
        raw
    }

    /// Wraps to the range start once the range end is reached. Returns true
    /// if a wrap happened. The anchor is re-based so the overshoot past the
    /// end carries into the next iteration (no drift, no catch-up burst).
    fn try_wrap(&mut self, now: Duration) -> Result<bool, ReplayError> {
        let Some((start, end)) = self.active_range() else {
            return Ok(false);
        };
        if !self.looping || !self.exhausted || self.pending.is_some() || !self.wraps() {
            return Ok(false);
        }
        let period = end - start;
        let q = self.scaled(now).saturating_sub(start);
        let (target, iterations) = if self.speed == Speed::Unbounded {
            (start, 1)
        } else if q >= period {
            (start + q % period, q / period)
        } else {
            return Ok(false);
        };
        self.loop_iterations = self.loop_iterations.saturating_add(iterations);
        // Seek the source to the range start (not the overshoot target) so
        // frames inside the overshoot are still emitted exactly once.
        self.reposition(now, start)?;
        self.base_position = target;
        Ok(true)
    }

    fn scaled(&self, now: Duration) -> u64 {
        let Speed::Milli(milli) = self.speed else {
            return self.base_position;
        };
        let wall = now.saturating_sub(self.base_wall).as_nanos();
        let advance = wall.saturating_mul(u128::from(milli)) / 1000;
        self.base_position
            .saturating_add(u64::try_from(advance).unwrap_or(u64::MAX))
    }

    fn raw_position(&self, now: Duration) -> u64 {
        if self.playing {
            self.scaled(now)
        } else {
            self.base_position
        }
    }

    /// Timeline position in nanoseconds at `now`, clamped to the known end.
    ///
    /// The position is expressed on the recording's timeline, not as a
    /// file or segment offset, so it is unaffected by segment boundaries.
    #[must_use]
    pub fn position(&self, now: Duration) -> u64 {
        let raw = self.raw_position(now);
        if let Some((_, end)) = self.active_range() {
            return self.fold_loop(raw).min(end);
        }
        self.source.bounds().map_or(raw, |(_, last)| raw.min(last))
    }

    fn sync(&mut self, now: Duration) {
        self.base_position = self.fold_loop(self.raw_position(now));
        self.base_wall = now;
    }

    fn ensure_positioned(&mut self) -> Result<(), ReplayError> {
        if self.positioned {
            return Ok(());
        }
        self.positioned = true;
        if let Some((first, _)) = self.source.bounds() {
            self.base_position = first;
        } else {
            self.fill(&mut 0)?;
            if let Some(frame) = &self.pending {
                self.base_position = frame.timeline_ns;
            }
        }
        Ok(())
    }

    /// Starts or resumes playback at `now`.
    pub fn play(&mut self, now: Duration) -> Result<(), ReplayError> {
        if self.cancelled || self.failed {
            return Ok(());
        }
        self.ensure_positioned()?;
        if !self.playing {
            self.playing = true;
            self.base_wall = now;
        }
        Ok(())
    }

    /// Pauses at `now`, freezing the position.
    pub fn pause(&mut self, now: Duration) {
        if self.playing {
            self.sync(now);
            self.playing = false;
        }
    }

    /// Changes speed at `now` without moving the position.
    pub fn set_speed(&mut self, now: Duration, speed: Speed) -> Result<(), ReplayError> {
        if let Speed::Milli(milli) = speed {
            if Speed::new(milli).is_none() {
                return Err(ReplayError::InvalidSpeed);
            }
        }
        self.sync(now);
        self.speed = speed;
        Ok(())
    }

    /// Restricts playback to the inclusive timeline range `(start, end)`, or
    /// clears it with `None`. The position moves to the nearest point inside
    /// the new range (outside positions snap to `start`/`end`); play/pause
    /// is preserved. Invalid ranges leave the engine unchanged.
    pub fn set_range(
        &mut self,
        now: Duration,
        range: Option<(u64, u64)>,
    ) -> Result<(), ReplayError> {
        if let Some((start, end)) = range {
            if start >= end {
                return Err(ReplayError::InvalidRange);
            }
            if let Some((first, last)) = self.source.bounds() {
                if start < first || end > last {
                    return Err(ReplayError::RangeOutOfBounds);
                }
            }
        } else if self.looping {
            match self.source.bounds() {
                None => return Err(ReplayError::LoopNeedsBounds),
                Some((first, last)) if last <= first => return Err(ReplayError::InvalidRange),
                Some(_) => {}
            }
        }
        if self.cancelled || self.failed {
            return Ok(());
        }
        self.ensure_positioned()?;
        let current = self.position(now);
        self.range = range;
        let target = match range {
            Some((start, end)) => current.clamp(start, end),
            None => current,
        };
        self.reposition(now, target)
    }

    /// Enables or disables looping. At the end of the active range (the
    /// explicit range, else the source bounds) playback wraps to its start;
    /// without looping it finishes. Looping needs a range or known bounds.
    pub fn set_loop(&mut self, now: Duration, enabled: bool) -> Result<(), ReplayError> {
        if enabled && self.range.is_none() {
            match self.source.bounds() {
                None => return Err(ReplayError::LoopNeedsBounds),
                Some((first, last)) if last <= first => return Err(ReplayError::InvalidRange),
                Some(_) => {}
            }
        }
        self.sync(now);
        self.looping = enabled;
        Ok(())
    }

    /// Moves to `timeline_ns`. Before the start clamps to the first frame
    /// (or the range start); with a range, targets after its end clamp to
    /// the range end; otherwise after the end the position stays at the
    /// target and the engine finishes without emitting. A frame exactly at `timeline_ns` is
    /// emitted next. Play/pause intent is preserved.
    pub fn seek(&mut self, now: Duration, timeline_ns: u64) -> Result<(), ReplayError> {
        if self.cancelled || self.failed {
            return Ok(());
        }
        let mut target = match self.source.bounds() {
            Some((first, _)) => timeline_ns.max(first),
            None => timeline_ns,
        };
        if let Some((start, end)) = self.range {
            target = target.clamp(start, end);
        }
        self.reposition(now, target)
    }

    /// Like [`Self::seek`] to `target`, but the next frames are those from
    /// `from` on. Read them with [`Self::advance`], so that views can show
    /// what happened before `target`.
    pub fn seek_from(&mut self, now: Duration, from: u64, target: u64) -> Result<(), ReplayError> {
        self.seek(now, from.min(target))?;
        self.base_position = target;
        Ok(())
    }

    /// Appends the frames before `end` at once, whatever the speed and also
    /// while paused, but at most the batch size. True once all of them were
    /// appended. With `end` at or after the end of the data or range the
    /// frames at that end are included. The position is held at `position`,
    /// where playback continues. It never wraps, and [`Self::emitted`] does
    /// not count these frames.
    pub fn advance(
        &mut self,
        now: Duration,
        end: u64,
        position: u64,
        out: &mut Vec<RecordedFrame>,
    ) -> Result<bool, ReplayError> {
        self.poll_gaps.clear();
        self.poll_wrap = None;
        if self.cancel.is_cancelled() || self.cancelled || self.failed {
            return Ok(true);
        }
        self.positioned = true;
        self.base_position = position;
        self.base_wall = now;
        let bounds = self.active_range().or(self.source.bounds());
        let to_end = bounds.is_some_and(|(_, last)| end >= last);
        let mut reads = 0;
        for emitted in 0..self.max_batch {
            self.fill(&mut reads)?;
            let Some(frame) = self
                .pending
                .take_if(|frame| to_end || frame.timeline_ns < end)
            else {
                // The next one is later, or there is none; otherwise only the
                // read budget is spent.
                return Ok(self.pending.is_some() || self.exhausted);
            };
            if std::mem::take(&mut self.after_skip) {
                self.poll_gaps.push(emitted);
            }
            out.push(frame);
            self.iter_emitted += 1;
        }
        Ok(false)
    }

    fn reposition(&mut self, now: Duration, target: u64) -> Result<(), ReplayError> {
        self.pending = None;
        self.after_skip = false;
        self.iter_emitted = 0;
        self.exhausted = false;
        self.truncated = false;
        self.positioned = true;
        if let Err(error) = self.source.seek_to_time(target) {
            self.failed = true;
            return Err(ReplayError::Source(error));
        }
        self.base_position = target;
        self.base_wall = now;
        Ok(())
    }

    /// Loads the next frame into `pending`, bounded by `reads`.
    fn fill(&mut self, reads: &mut usize) -> Result<(), ReplayError> {
        while self.pending.is_none() && !self.exhausted && *reads < MAX_SOURCE_READS_PER_POLL {
            *reads += 1;
            match self.source.next_frame() {
                Ok(Some(frame)) => {
                    if self
                        .active_range()
                        .is_some_and(|(_, end)| frame.timeline_ns > end)
                    {
                        self.exhausted = true;
                    } else {
                        self.pending = Some(frame);
                    }
                }
                Ok(None) => self.exhausted = true,
                Err(error) if matches!(error.kind, ReadErrorKind::Truncated) => {
                    self.truncated = true;
                    self.exhausted = true;
                }
                Err(error) if !error.is_fatal() => {
                    self.skipped_invalid += 1;
                    self.after_skip = true;
                }
                Err(error) => {
                    self.failed = true;
                    return Err(ReplayError::Source(error));
                }
            }
        }
        Ok(())
    }

    /// Appends frames due at `now` (at most the batch size) to `out`.
    pub fn poll(
        &mut self,
        now: Duration,
        out: &mut Vec<RecordedFrame>,
    ) -> Result<PollStatus, ReplayError> {
        if self.cancel.is_cancelled() {
            self.cancelled = true;
            self.pending = None;
            self.playing = false;
        }
        self.poll_gaps.clear();
        self.poll_wrap = None;
        let mut emitted = 0;
        let mut next_due_in = None;
        if self.playing && !self.cancelled && !self.failed {
            let unbounded = self.speed == Speed::Unbounded;
            let mut position = self.scaled(now);
            let mut reads = 0;
            let mut wrapped = false;
            while emitted < self.max_batch {
                self.fill(&mut reads)?;
                if self.pending.is_none() && !wrapped && self.try_wrap(now)? {
                    wrapped = true;
                    self.poll_wrap = Some(emitted);
                    position = self.scaled(now);
                    continue;
                }
                let Some(frame) = self.pending else { break };
                if !unbounded && frame.timeline_ns > position {
                    break;
                }
                self.pending = None;
                if std::mem::take(&mut self.after_skip) {
                    self.poll_gaps.push(emitted);
                }
                out.push(frame);
                self.iter_emitted += 1;
                emitted += 1;
                if unbounded {
                    self.base_position = self.base_position.max(frame.timeline_ns);
                }
            }
            if emitted == self.max_batch {
                next_due_in = Some(Duration::ZERO);
            } else if let Some(frame) = self.pending {
                next_due_in = Some(self.due_in(frame.timeline_ns, position));
            } else if self.wraps() && self.exhausted {
                next_due_in = Some(match (self.active_range(), self.speed) {
                    (Some((_, end)), Speed::Milli(_)) => self.due_in(end, position),
                    _ => Duration::ZERO,
                });
            } else if !self.exhausted {
                // Read budget exhausted by invalid packets; poll again.
                next_due_in = Some(Duration::ZERO);
            }
        }
        self.emitted += emitted as u64;
        Ok(PollStatus {
            emitted,
            state: self.state(),
            next_due_in,
        })
    }

    fn due_in(&self, frame_ns: u64, position: u64) -> Duration {
        let Speed::Milli(milli) = self.speed else {
            return Duration::ZERO;
        };
        let remaining = u128::from(frame_ns.saturating_sub(position));
        let wall = (remaining * 1000).div_ceil(u128::from(milli));
        Duration::from_nanos(u64::try_from(wall).unwrap_or(u64::MAX))
    }
}
