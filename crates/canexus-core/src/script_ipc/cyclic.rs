//! Cyclic messages of approved scripts (REQ-SCR-006, REQ-SCR-029).
//!
//! `canexus.send_cyclic` hands one message to the measurement host, whose
//! transmit engine keeps the period. No Python code runs per frame. The
//! script and the host share one [`Shared`] per message: a new payload and
//! the stop request are slots, not queue entries, so neither can be refused
//! by a full queue and only the newest payload is sent.

use super::transmit::{can_id, frame_flags, ScriptTxAction};
use super::Binding;
use crate::app_service::TxEndpoint;
use crate::can::{payload_len_from_dlc, CanFrame};
use crate::event::ChannelId;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU8, Ordering},
    Arc, Mutex, PoisonError,
};
use std::time::Duration;

/// Cyclic messages one script may have running at the same time.
pub const MAX_SCRIPT_CYCLIC: usize = 32;
/// Ended messages whose state a script can still ask for.
const MAX_REMEMBERED: usize = 256;
/// Longest period and first delay.
const MAX_INTERVAL_MS: u32 = 3_600_000;

/// What became of a cyclic message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum CyclicState {
    /// Handed over; the transmit engine has not taken it yet.
    Starting = 0,
    /// The transmit engine sends it.
    Running = 1,
    /// Every requested frame was handed to the adapter.
    Finished = 2,
    /// Stopped by the script, Stop all, disarm or the end of the measurement.
    Stopped = 3,
    /// The transmit engine did not accept it; the transmit log has the reason.
    Refused = 4,
}

impl CyclicState {
    const fn from_raw(raw: u8) -> Self {
        match raw {
            0 => Self::Starting,
            1 => Self::Running,
            2 => Self::Finished,
            4 => Self::Refused,
            _ => Self::Stopped,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Stopped => "stopped",
            Self::Refused => "refused",
        }
    }

    const fn has_ended(self) -> bool {
        !matches!(self, Self::Starting | Self::Running)
    }
}

#[derive(Debug)]
struct Shared {
    state: AtomicU8,
    stop: AtomicBool,
    /// Newest payload the host has not taken yet.
    update: Mutex<Option<CanFrame>>,
}

impl Shared {
    fn state(&self) -> CyclicState {
        CyclicState::from_raw(self.state.load(Ordering::Acquire))
    }
}

/// Connects the two sides of a new cyclic message.
#[must_use]
pub fn cyclic_link() -> (CyclicControl, CyclicLease) {
    let shared = Arc::new(Shared {
        state: AtomicU8::new(CyclicState::Starting as u8),
        stop: AtomicBool::new(false),
        update: Mutex::new(None),
    });
    (CyclicControl(Arc::clone(&shared)), CyclicLease(shared))
}

/// Script side of one cyclic message.
#[derive(Clone, Debug)]
pub struct CyclicControl(Arc<Shared>);

impl CyclicControl {
    /// Current state as the host reported it.
    #[must_use]
    pub fn state(&self) -> CyclicState {
        self.0.state()
    }

    /// Replaces the payload the host sends next.
    pub fn update(&self, frame: CanFrame) {
        *self.0.update.lock().unwrap_or_else(PoisonError::into_inner) = Some(frame);
    }

    /// Asks the host to stop the message.
    pub fn stop(&self) {
        self.0.stop.store(true, Ordering::Release);
    }
}

/// Host side of one cyclic message. Dropping it on any path, also with the
/// start still queued, tells the script that the message stopped.
#[derive(Debug)]
pub struct CyclicLease(Arc<Shared>);

impl CyclicLease {
    /// The transmit engine accepted the message.
    pub fn running(&self) {
        self.set(CyclicState::Running);
    }

    /// The transmit engine refused the message.
    pub fn refused(self) {
        self.set(CyclicState::Refused);
    }

    /// Every requested frame was handed to the adapter.
    pub fn finished(self) {
        self.set(CyclicState::Finished);
    }

    /// Whether the script asked to stop.
    #[must_use]
    pub fn stop_requested(&self) -> bool {
        self.0.stop.load(Ordering::Acquire)
    }

    /// Takes the newest payload since the last call.
    #[must_use]
    pub fn take_update(&self) -> Option<CanFrame> {
        self.0
            .update
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn set(&self, state: CyclicState) {
        self.0.state.store(state as u8, Ordering::Release);
    }
}

impl Drop for CyclicLease {
    fn drop(&mut self) {
        if !self.0.state().has_ended() {
            self.set(CyclicState::Stopped);
        }
    }
}

/// One validated cyclic message for the transmit engine.
#[derive(Debug)]
pub struct ScriptCyclic {
    /// First payload.
    pub frame: CanFrame,
    /// Delay before the first frame.
    pub initial_delay: Duration,
    /// Period between frames; never zero.
    pub period: Duration,
    /// Number of frames, or until stopped.
    pub repetitions: Option<u32>,
    /// Link to the script that owns the message.
    pub lease: CyclicLease,
}

/// What a worker remembers about one cyclic message.
struct Entry {
    control: CyclicControl,
    channel: ChannelId,
    endpoint: TxEndpoint,
    /// First payload: identifier, flags and length stay as they are.
    frame: CanFrame,
}

/// Cyclic messages of one worker, by the number the script refers to.
#[derive(Default)]
pub(super) struct CyclicJobs {
    next: u32,
    entries: BTreeMap<u32, Entry>,
}

impl CyclicJobs {
    fn get(&self, job: u32) -> Result<&Entry, &'static str> {
        self.entries.get(&job).ok_or("unknown_job")
    }

    fn running(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| !entry.control.state().has_ended())
            .count()
    }
}

/// The payload as bytes or as physical DBC values.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Content {
    Data(Vec<u8>),
    Signals(Vec<(String, f64)>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StartParams {
    channel: Option<String>,
    can_id: u32,
    extended: bool,
    fd: bool,
    brs: bool,
    content: Content,
    period_ms: u32,
    delay_ms: u32,
    count: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateParams {
    job: u32,
    content: Content,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobParams {
    job: u32,
}

impl Binding {
    /// Queues a cyclic message and returns its number for this script.
    pub(super) fn start_cyclic(&self, params: &StartParams) -> Result<u32, &'static str> {
        if !(1..=MAX_INTERVAL_MS).contains(&params.period_ms)
            || params.delay_ms > MAX_INTERVAL_MS
            || params.count == Some(0)
        {
            return Err("invalid_params");
        }
        let (channel, endpoint) = self.transmit_route(params.channel.as_deref())?;
        let id = can_id(params.can_id, params.extended)?;
        let flags = frame_flags(params.fd, params.brs, false);
        let frame = match &params.content {
            Content::Data(data) => data_frame(id, flags, data)?,
            Content::Signals(signals) => self.encode_signals(channel, id, flags, signals)?,
        };
        // Held until the message is queued, so the limit is exact.
        let mut jobs = self.cyclic.lock().map_err(|_| "unavailable")?;
        if jobs.running() >= MAX_SCRIPT_CYCLIC {
            return Err("too_many_cyclic");
        }
        let (control, lease) = cyclic_link();
        self.submit(
            channel,
            endpoint,
            ScriptTxAction::Cyclic(ScriptCyclic {
                frame,
                initial_delay: Duration::from_millis(params.delay_ms.into()),
                period: Duration::from_millis(params.period_ms.into()),
                repetitions: params.count,
                lease,
            }),
        )?;
        while jobs.entries.len() >= MAX_REMEMBERED {
            let ended = jobs
                .entries
                .iter()
                .find(|(_, entry)| entry.control.state().has_ended())
                .map(|(job, _)| *job);
            let Some(ended) = ended else { break };
            jobs.entries.remove(&ended);
        }
        let job = jobs.next;
        jobs.next = job.checked_add(1).ok_or("too_many_cyclic")?;
        jobs.entries.insert(
            job,
            Entry {
                control,
                channel,
                endpoint,
                frame,
            },
        );
        Ok(job)
    }

    /// Replaces the payload from the next frame on; the period continues.
    pub(super) fn update_cyclic(&self, params: &UpdateParams) -> Result<(), &'static str> {
        let transmit = self.transmit.as_ref().ok_or("receive_only_channel")?;
        let (control, channel, endpoint, first) = {
            let jobs = self.cyclic.lock().map_err(|_| "unavailable")?;
            let entry = jobs.get(params.job)?;
            let control = entry.control.clone();
            (control, entry.channel, entry.endpoint, entry.frame)
        };
        // After Stop all this is the same answer as for an ordinary send.
        self.verify_transmit(endpoint)?;
        if control.state().has_ended() {
            return Err("cyclic_ended");
        }
        let frame = match &params.content {
            Content::Data(data) => data_frame(first.id(), first.flags(), data)?,
            Content::Signals(signals) => {
                self.encode_signals(channel, first.id(), first.flags(), signals)?
            }
        };
        if frame.dlc() != first.dlc() {
            return Err("invalid_frame");
        }
        control.update(frame);
        transmit.wake();
        Ok(())
    }

    /// Asks the host to stop. A message that already ended stays ended.
    pub(super) fn stop_cyclic(&self, params: &JobParams) -> Result<(), &'static str> {
        let jobs = self.cyclic.lock().map_err(|_| "unavailable")?;
        jobs.get(params.job)?.control.stop();
        if let Some(transmit) = &self.transmit {
            transmit.wake();
        }
        Ok(())
    }

    /// State name of a cyclic message of this script.
    pub(super) fn cyclic_state(&self, params: &JobParams) -> Result<&'static str, &'static str> {
        let jobs = self.cyclic.lock().map_err(|_| "unavailable")?;
        Ok(jobs.get(params.job)?.control.state().name())
    }
}

/// A data frame whose length must be a valid Classic CAN or CAN FD length.
pub(super) fn data_frame(
    id: crate::can::CanId,
    flags: crate::can::CanFrameFlags,
    data: &[u8],
) -> Result<CanFrame, &'static str> {
    let dlc = (0..=15)
        .find(|&dlc| payload_len_from_dlc(flags.format, dlc).map(usize::from) == Some(data.len()))
        .ok_or("invalid_frame")?;
    CanFrame::new(id, flags, dlc, data).map_err(|_| "invalid_frame")
}
