//! Dedicated receive worker and independent hardware health snapshot.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use canexus_core::{
    can::CanFrameError,
    event::ChannelId,
    ingest::IngestError,
    session::{CaptureInput, SessionError},
    time::ClockDomainId,
    SourceId,
};

use crate::{Adapter, Device, Error, Poll, Timing};

const MAX_DRAIN: usize = 256;
const IDLE_WAIT: Duration = Duration::from_millis(1);

/// Resolved physical-to-logical mapping for one capture lifetime.
#[derive(Clone, Copy, Debug)]
pub struct WorkerConfig {
    pub device: Device,
    pub timing: Timing,
    pub source: SourceId,
    pub channel: ChannelId,
    pub domain: ClockDomainId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Starting,
    Running,
    Stopped,
    Faulted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    Driver(u32),
    InvalidTiming,
    InvalidRecord,
    Frame(CanFrameError),
    SequenceExhausted,
    Session(SessionError),
    Other,
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        match error {
            Error::Driver(status) => Self::Driver(status),
            Error::InvalidTiming => Self::InvalidTiming,
            Error::InvalidRecord => Self::InvalidRecord,
            Error::Frame(error) => Self::Frame(error),
            Error::SequenceExhausted => Self::SequenceExhausted,
            Error::Session(error) => Self::Session(error),
            _ => Self::Other,
        }
    }
}

/// Fixed-size health snapshot, independent of bounded subscriber queues.
/// Driver overflow reports are counts of reports, not estimates of lost frames.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Health {
    pub phase: Phase,
    pub received_frames: u64,
    pub submitted_frames: u64,
    pub rejected_frames: u64,
    pub driver_overflow_reports: u64,
    pub bus_status_reports: u64,
    pub other_reports: u64,
    pub last_driver_status: Option<u32>,
    pub fault: Option<Fault>,
    pub close_fault: Option<Fault>,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            phase: Phase::Starting,
            received_frames: 0,
            submitted_frames: 0,
            rejected_frames: 0,
            driver_overflow_reports: 0,
            bus_status_reports: 0,
            other_reports: 0,
            last_driver_status: None,
            fault: None,
            close_fault: None,
        }
    }
}

/// A native receive task. The driver context is created, polled and closed
/// on the same thread. No GUI or consumer callback executes there.
pub struct CaptureWorker {
    cancel: Arc<AtomicBool>,
    health: Arc<Mutex<Health>>,
    thread: Option<JoinHandle<()>>,
}

impl CaptureWorker {
    /// Starts asynchronously; open failures are reported through health.
    pub fn start(adapter: Adapter, config: WorkerConfig, input: CaptureInput) -> io::Result<Self> {
        let cancel = Arc::new(AtomicBool::new(false));
        let health = Arc::new(Mutex::new(Health::default()));
        let worker_cancel = Arc::clone(&cancel);
        let worker_health = Arc::clone(&health);
        let thread = thread::Builder::new()
            .name("canexus-hardware-rx".into())
            .spawn(move || run(adapter, config, input, &worker_cancel, &worker_health))?;
        Ok(Self {
            cancel,
            health,
            thread: Some(thread),
        })
    }

    /// Reads the latest health even when subscriber queues are full.
    pub fn health(&self) -> Health {
        *self.health.lock().expect("hardware health")
    }

    /// Requests cancellation without blocking the caller.
    pub fn request_stop(&self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    /// Joins the receive worker. Call from the session service, not the GUI.
    /// A hung vendor driver is not forcibly terminated by this in-process API.
    pub fn join(&mut self) -> thread::Result<()> {
        self.thread.take().map_or(Ok(()), JoinHandle::join)
    }

    /// Requests stop and waits for close. Stop before stopping CaptureSession.
    pub fn stop(&mut self) -> thread::Result<()> {
        self.request_stop();
        self.join()
    }
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.request_stop();
    }
}

fn publish(shared: &Mutex<Health>, health: Health) {
    *shared.lock().expect("hardware health") = health;
}

fn run(
    adapter: Adapter,
    config: WorkerConfig,
    input: CaptureInput,
    cancel: &AtomicBool,
    shared: &Mutex<Health>,
) {
    let mut health = Health::default();
    if cancel.load(Ordering::Acquire) {
        health.phase = Phase::Stopped;
        publish(shared, health);
        return;
    }
    let mut channel = match adapter.open(
        config.device,
        config.timing,
        config.source,
        config.channel,
        config.domain,
    ) {
        Ok(channel) => channel,
        Err(error) => {
            health.phase = Phase::Faulted;
            health.fault = Some(error.into());
            publish(shared, health);
            return;
        }
    };
    let generation = input.generation();
    health.phase = Phase::Running;
    publish(shared, health);

    'capture: while !cancel.load(Ordering::Acquire) {
        let mut idle = false;
        for _ in 0..MAX_DRAIN {
            if cancel.load(Ordering::Acquire) {
                break 'capture;
            }
            match channel.poll() {
                Ok(Poll::Empty) => {
                    idle = true;
                    break;
                }
                Ok(Poll::Frame(frame)) => {
                    health.received_frames = health.received_frames.saturating_add(1);
                    match input.submit(generation, frame) {
                        Ok(()) => {
                            health.submitted_frames = health.submitted_frames.saturating_add(1);
                        }
                        Err(SessionError::Ingest(
                            IngestError::BatchBudgetExhausted | IngestError::BatchAllocationFailed,
                        )) => {
                            // The session has already accounted for failed admission.
                            health.rejected_frames = health.rejected_frames.saturating_add(1);
                        }
                        Err(error) => {
                            health.rejected_frames = health.rejected_frames.saturating_add(1);
                            health.fault = Some(Fault::Session(error));
                            break 'capture;
                        }
                    }
                }
                Ok(Poll::Overflow(status)) => {
                    health.driver_overflow_reports =
                        health.driver_overflow_reports.saturating_add(1);
                    health.last_driver_status = Some(status);
                }
                Ok(Poll::BusStatus(status)) => {
                    health.bus_status_reports = health.bus_status_reports.saturating_add(1);
                    health.last_driver_status = Some(status);
                }
                Ok(Poll::Other(status)) => {
                    health.other_reports = health.other_reports.saturating_add(1);
                    health.last_driver_status = Some(status);
                }
                Err(error) => {
                    health.fault = Some(error.into());
                    break 'capture;
                }
            }
        }
        publish(shared, health);
        if idle {
            thread::park_timeout(IDLE_WAIT);
        }
    }

    if let Err(error) = channel.close() {
        health.close_fault = Some(error.into());
    }
    health.phase = if health.fault.is_some() || health.close_fault.is_some() {
        Phase::Faulted
    } else {
        Phase::Stopped
    };
    publish(shared, health);
}
