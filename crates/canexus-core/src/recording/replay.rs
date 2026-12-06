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
        } else if self.exhausted && self.pending.is_none() {
            ReplayState::Finished
        } else if self.playing {
            ReplayState::Playing
        } else {
            ReplayState::Paused
        }
    }

    /// Current playback speed.
    #[must_use]
    pub const fn speed(&self) -> Speed {
        self.speed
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
        self.source.bounds().map_or(raw, |(_, last)| raw.min(last))
    }

    fn sync(&mut self, now: Duration) {
        self.base_position = self.raw_position(now);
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

    /// Moves to `timeline_ns`. Before the start clamps to the first frame;
    /// after the end the position stays at the target and the engine
    /// finishes without emitting. A frame exactly at `timeline_ns` is
    /// emitted next. Play/pause intent is preserved.
    pub fn seek(&mut self, now: Duration, timeline_ns: u64) -> Result<(), ReplayError> {
        if self.cancelled || self.failed {
            return Ok(());
        }
        let target = match self.source.bounds() {
            Some((first, _)) => timeline_ns.max(first),
            None => timeline_ns,
        };
        self.pending = None;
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
                Ok(Some(frame)) => self.pending = Some(frame),
                Ok(None) => self.exhausted = true,
                Err(error) if matches!(error.kind, ReadErrorKind::Truncated) => {
                    self.truncated = true;
                    self.exhausted = true;
                }
                Err(error) if !error.is_fatal() => self.skipped_invalid += 1,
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
        let mut emitted = 0;
        let mut next_due_in = None;
        if self.playing && !self.cancelled && !self.failed {
            let unbounded = self.speed == Speed::Unbounded;
            let position = self.scaled(now);
            let mut reads = 0;
            while emitted < self.max_batch {
                self.fill(&mut reads)?;
                let Some(frame) = self.pending else { break };
                if !unbounded && frame.timeline_ns > position {
                    break;
                }
                self.pending = None;
                out.push(frame);
                emitted += 1;
                if unbounded {
                    self.base_position = self.base_position.max(frame.timeline_ns);
                }
            }
            if emitted == self.max_batch {
                next_due_in = Some(Duration::ZERO);
            } else if let Some(frame) = self.pending {
                next_due_in = Some(self.due_in(frame.timeline_ns, position));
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
