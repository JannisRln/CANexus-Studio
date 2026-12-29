//! Durable PCAPNG and MDF4 recording of the live capture, independent of the RAM Trace.
//!
//! REQ-LOG-006: RAM-only capture and optional durable recording are separate.
//! REQ-ARCH-013: the capture worker never waits for disk. It only offers
//! shared batch references to a bounded queue ([`RecordingTap::submit`]); all
//! file I/O runs on the recorder worker owned by the core `RollingRecorder`.
//! Starting, failing or stopping a recording never changes what the capture
//! worker appends to the RAM Trace history.

#[path = "recording_controller/start_buffer.rs"]
mod start_buffer;

#[path = "recording_controller/context_log.rs"]
mod context_log;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::send_engine::xcp::ContextNews;
use canexus_core::{
    can::CanId,
    event::ChannelId,
    ingest::BatchBudget,
    measurement::xcp_replay::{ContextError, XcpDaqDecodeContext, MAX_CONTEXTS},
    recording::{
        bus_events::{BusEventRecorder, BusObservation},
        mdf4::{
            rolling::{RollingMdf4Config, RollingMdf4Recorder},
            Mdf4RecordingConfig, Mdf4Route,
        },
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface,
        },
        QueueOccupancy, RecordingFailure, RecordingPhase, RecordingStatus,
    },
    session::{CaptureBatch, Generation},
    time::{correlation::ClockCalibration, ClockDomainId, TimestampResolution},
    SourceId,
};

/// Virtual capture source and clock; they define the PCAPNG interface table.
const SOURCE: SourceId = SourceId::new(1);
pub(crate) const CLOCK_DOMAIN: ClockDomainId = ClockDomainId::new(1);
/// The virtual fixtures use channels 0 and 1.
pub(crate) const CHANNELS: [u32; 2] = [0, 1];
/// Upper bound for the recorder drain wait on the finalizer thread.
const FINISH_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum batches pinned by prehistory, startup and the live writer.
pub(crate) const RECORDING_HEADROOM_BATCHES: usize = start_buffer::PRE_BATCHES + 64 + 1;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_ns_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_nanos()).ok())
        .unwrap_or(0)
}

/// Hand-off point between the capture worker and the recording controller.
///
/// The capture worker calls [`submit`](Self::submit) and
/// [`note_loss`](Self::note_loss) from its drain loop. Both hold the slot
/// lock only for a bounded in-memory operation; the controller holds it only to
/// install, inspect or remove the recorder, never across I/O.
#[derive(Default)]
pub struct RecordingTap {
    recorder: Mutex<Option<ActiveRecorder>>,
    buffering: Mutex<start_buffer::StartBuffer>,
    generation: Mutex<Option<Generation>>,
    spill_directory: Mutex<Option<PathBuf>>,
    /// Unix nanoseconds of tick 0 of the capture clock; zero when not capturing.
    epoch_unix_ns: AtomicU64,
    /// Last observed monotonic upstream loss total.
    observed_loss: AtomicU64,
    observed_bus_loss: AtomicU64,
    /// A hardware capture runs but has not delivered its first frame, so the
    /// clock is not anchored yet.
    awaiting_first_frame: std::sync::atomic::AtomicBool,
    /// Tick anchor and resolution of the capture clock.
    clock: Mutex<CaptureClock>,
    /// Desktop channels of the running capture (the interface table of
    /// recordings and the disk history); empty means the virtual defaults.
    channels: Mutex<Vec<u32>>,
    /// XCP DAQ decode contexts of this capture, saved with every recording
    /// finalized during it (DEV-DEC-049). Memory only; bounded.
    daq_contexts: Mutex<DaqContexts>,
}

/// Decode contexts noted by the capture worker, or the first capture failure.
#[derive(Clone, Default)]
struct DaqContexts {
    contexts: Vec<Arc<XcpDaqDecodeContext>>,
    error: Option<String>,
}

/// Clock of the running capture: which tick of which resolution sits at the
/// wall-clock epoch. The virtual source uses millisecond ticks from zero;
/// hardware uses the driver's raw ticks anchored at the first frame.
#[derive(Clone, Copy, Debug)]
pub struct CaptureClock {
    /// Tick that corresponds to the epoch.
    pub anchor_ticks: u64,
    /// Duration of one tick.
    pub resolution: TimestampResolution,
}

impl Default for CaptureClock {
    fn default() -> Self {
        Self {
            anchor_ticks: 0,
            resolution: TimestampResolution::new(1_000_000, 1)
                .unwrap_or_else(|| unreachable!("constant resolution is valid")),
        }
    }
}

impl RecordingTap {
    /// Creates an idle tap.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Clears the capture clock mapping (capture not running).
    pub fn reset_epoch(&self) {
        self.epoch_unix_ns.store(0, Ordering::SeqCst);
        *lock(&self.generation) = None;
        lock(&self.buffering).reset();
        *lock(&self.spill_directory) = None;
        self.observed_loss.store(0, Ordering::SeqCst);
        self.observed_bus_loss.store(0, Ordering::SeqCst);
        *lock(&self.clock) = CaptureClock::default();
        lock(&self.channels).clear();
        // The capture may end before the window stops the recording, which then
        // still needs the contexts of its own capture.
        let contexts = std::mem::take(&mut *lock(&self.daq_contexts));
        if let Some(recorder) = lock(&self.recorder).as_mut() {
            recorder.daq_contexts.get_or_insert(contexts);
        }
        self.awaiting_first_frame.store(false, Ordering::SeqCst);
    }

    /// Notes the decode context of a started XCP DAQ acquisition, or why it
    /// could not be captured. Bounded in-memory work on the capture thread.
    pub fn note_daq_context(&self, context: Result<XcpDaqDecodeContext, ContextError>) {
        let mut slot = lock(&self.daq_contexts);
        match context {
            Ok(context) if slot.contexts.len() < MAX_CONTEXTS => {
                slot.contexts.push(Arc::new(context));
            }
            Ok(_) => {
                slot.error
                    .get_or_insert_with(|| "too many XCP DAQ acquisitions in one capture".into());
            }
            Err(error) => {
                slot.error.get_or_insert_with(|| {
                    format!("XCP DAQ decode context unavailable: {error:?}")
                });
            }
        }
    }

    /// Notes what a recording needs of the running XCP acquisition.
    pub(crate) fn note_xcp(&self, news: ContextNews) {
        match news {
            ContextNews::Started(context) => {
                self.note_daq_context(context.map(|context| *context));
            }
            ContextNews::Moved(changes) => {
                let mut slot = lock(&self.daq_contexts);
                // After an error the last context may be of another session,
                // and the recording is incomplete anyway.
                if slot.error.is_none() {
                    if let Some(context) = slot.contexts.last_mut() {
                        Arc::make_mut(context).follow(&changes);
                    }
                }
            }
        }
    }

    fn running_contexts(&self) -> DaqContexts {
        lock(&self.daq_contexts).clone()
    }

    #[cfg(test)]
    pub(crate) fn daq_contexts(&self) -> (Vec<Arc<XcpDaqDecodeContext>>, Option<String>) {
        let contexts = self.running_contexts();
        (contexts.contexts, contexts.error)
    }

    /// Binds subsequent deliveries to the actual capture session.
    pub fn set_generation(&self, generation: Generation) {
        *lock(&self.generation) = Some(generation);
    }

    /// Temporary history destination of this capture, independent of file logging.
    pub fn set_spill_directory(&self, directory: Option<PathBuf>) {
        *lock(&self.spill_directory) = directory;
    }

    /// Declares the desktop channels of the running capture; recordings and
    /// the disk history get one interface per channel.
    pub fn set_channels(&self, channels: Vec<u32>) {
        *lock(&self.channels) = channels;
    }

    /// Desktop channels of the running capture (the virtual pair by default).
    #[must_use]
    pub fn channels(&self) -> Vec<u32> {
        let channels = lock(&self.channels);
        if channels.is_empty() {
            CHANNELS.to_vec()
        } else {
            channels.clone()
        }
    }

    /// Marks a hardware capture that still waits for its first frame.
    pub fn set_awaiting_first_frame(&self, waiting: bool) {
        self.awaiting_first_frame.store(waiting, Ordering::SeqCst);
    }

    /// Whether the clock anchor waits for the first hardware frame.
    #[must_use]
    pub fn is_awaiting_first_frame(&self) -> bool {
        self.awaiting_first_frame.load(Ordering::SeqCst)
    }

    /// Sets the tick anchor and resolution; call before [`Self::set_epoch`].
    pub fn set_clock(&self, clock: CaptureClock) {
        *lock(&self.clock) = clock;
    }

    /// The capture clock mapping.
    #[must_use]
    pub fn clock(&self) -> CaptureClock {
        *lock(&self.clock)
    }

    /// Maps tick 0 of the capture clock to the current wall clock.
    pub fn mark_epoch_now(&self) {
        self.set_epoch(unix_ns_now());
    }

    /// Maps tick 0 of the capture clock to `unix_ns` (zero means unknown).
    pub fn set_epoch(&self, unix_ns: u64) {
        self.epoch_unix_ns.store(unix_ns, Ordering::SeqCst);
    }

    /// Wall-clock anchor of capture tick 0, if a capture is running.
    #[must_use]
    pub fn epoch(&self) -> Option<u64> {
        Some(self.epoch_unix_ns.load(Ordering::SeqCst)).filter(|&epoch| epoch != 0)
    }

    /// Offers one shared batch to the active recorder, if any.
    ///
    /// Never blocks on disk. Admission failure fences the recorder, which the
    /// controller reports; the capture path ignores it by design.
    pub fn submit(&self, delivery: &CaptureBatch) {
        let mut active = lock(&self.recorder);
        if let Some(recorder) = active.as_mut() {
            if recorder.generation == delivery.generation && recorder.accepting {
                recorder.writer.submit(delivery);
            }
        } else {
            lock(&self.buffering).offer(delivery);
        }
    }

    /// Offers a typed bus-state/error observation independently of data frames.
    pub fn submit_bus(&self, generation: Generation, event: BusObservation) {
        let current = lock(&self.generation);
        if *current != Some(generation) {
            return;
        }
        let mut active = lock(&self.recorder);
        if let Some(recorder) = active.as_mut() {
            if recorder.generation == generation && recorder.accepting {
                recorder.submit_bus(event);
            }
        } else {
            lock(&self.buffering).offer_bus(generation, event);
        }
    }

    /// Tracks losses in the separate hardware bus-event queue.
    pub fn note_bus_loss(&self, generation: Generation, total: u64) {
        let current = lock(&self.generation);
        if *current != Some(generation) {
            return;
        }
        let mut active = lock(&self.recorder);
        let previous = self.observed_bus_loss.swap(total, Ordering::SeqCst);
        if total > previous {
            if let Some(recorder) = active.as_mut() {
                if recorder.generation == generation && recorder.accepting {
                    recorder
                        .capture_error
                        .get_or_insert_with(|| "CAN bus events were lost upstream".into());
                }
            } else {
                lock(&self.buffering).note_bus_loss(generation, total - previous);
            }
        }
    }

    /// Reports the monotonic total of events lost upstream of the recorder.
    ///
    /// Only increases observed while a recorder is installed are charged to it.
    pub fn note_loss(&self, generation: Generation, total: u64) {
        let current = lock(&self.generation);
        if *current != Some(generation) {
            return;
        }
        let mut active = lock(&self.recorder);
        let previous = self.observed_loss.swap(total, Ordering::SeqCst);
        if total > previous {
            if let Some(recorder) = active.as_mut() {
                if recorder.generation == generation && recorder.accepting {
                    recorder.writer.report_upstream_loss(total - previous);
                }
            } else if let Some(pending) = &mut lock(&self.buffering).pending {
                if pending.generation == generation && pending.accepting {
                    pending.lost = pending.lost.saturating_add(total - previous);
                }
            }
        }
    }

    /// A failed capture cannot publish a healthy run marker.
    pub fn note_capture_failure(&self, error: &str) {
        let generation = lock(&self.generation);
        if let Some(recorder) = lock(&self.recorder).as_mut() {
            if *generation == Some(recorder.generation)
                && recorder.accepting
                && recorder.capture_error.is_none()
            {
                recorder.capture_error = Some(format!("Capture failed: {error}"));
            }
        }
    }

    fn begin_start(
        &self,
        generation: Generation,
        trigger_at: Option<Duration>,
        queue_batches: usize,
    ) -> Option<(usize, Option<String>)> {
        let current = lock(&self.generation);
        let active = lock(&self.recorder);
        if *current != Some(generation) || active.is_some() {
            return None;
        }
        Some(lock(&self.buffering).begin(generation, trigger_at, queue_batches))
    }

    fn cancel_start(&self) {
        lock(&self.buffering).pending = None;
    }

    fn fence_start(&self) {
        let _active = lock(&self.recorder);
        if let Some(pending) = &mut lock(&self.buffering).pending {
            pending.accepting = false;
        }
    }

    fn install(&self, mut recorder: ActiveRecorder) -> Option<ActiveRecorder> {
        let generation = lock(&self.generation);
        let mut active = lock(&self.recorder);
        let pending = lock(&self.buffering).pending.take();
        if *generation != Some(recorder.generation) || active.is_some() {
            return Some(recorder);
        }
        let Some(pending) = pending.filter(|pending| pending.generation == recorder.generation)
        else {
            return Some(recorder);
        };
        // One lock fences the hand-off from buffered capture to the live
        // recorder. The new writer's queue is sized for this entire prefix.
        // Submission is bounded and never performs disk I/O.
        for delivery in pending.batches {
            recorder.writer.submit(&delivery);
        }
        if pending.lost > 0 {
            recorder.writer.report_upstream_loss(pending.lost);
        }
        for event in pending.bus_events {
            recorder.submit_bus(event);
        }
        if pending.bus_lost > 0 {
            recorder.capture_error.get_or_insert_with(|| {
                "CAN bus events lost during recorder startup or prehistory".into()
            });
        }
        recorder.accepting = pending.accepting;
        *active = Some(recorder);
        None
    }

    /// Whether frames are being recorded right now.
    pub fn is_recording(&self) -> bool {
        lock(&self.recorder)
            .as_ref()
            .is_some_and(|recorder| recorder.accepting)
    }

    fn take(&self) -> Option<ActiveRecorder> {
        lock(&self.recorder).take()
    }

    fn sample(&self) -> Option<(RecordingStatus, Counters)> {
        lock(&self.recorder)
            .as_ref()
            .map(|recorder| Counters::sample_with_status(&recorder.writer))
    }
}

/// File format selected before a recording starts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingFormat {
    /// Preserve original CAN timestamp and source metadata.
    #[default]
    Pcapng,
    /// Native ASAM MDF4 bus logging on the capture's relative clock.
    Mdf4,
}

struct ActiveRecorder {
    accepting: bool,
    generation: Generation,
    writer: Writer,
    bus_events: Option<BusEventRecorder>,
    filter: CanRecordingFilter,
    capture_error: Option<String>,
    /// XCP DAQ contexts of its capture, once that has ended.
    daq_contexts: Option<DaqContexts>,
    /// Taken when the recording ends.
    context_writer: Option<context_log::ContextWriter>,
}

impl ActiveRecorder {
    /// Writes the last XCP contexts. `running` are those of the running
    /// capture, which this recorder has itself if that ended. Blocks on disk.
    fn finish_contexts(&mut self, running: DaqContexts) -> Result<(), String> {
        let contexts = self.daq_contexts.take().unwrap_or(running);
        self.context_writer
            .take()
            .map_or(Ok(()), |writer| writer.finish(contexts))
    }

    fn submit_bus(&mut self, event: BusObservation) {
        // Arbitration ID and CAN format are data-only predicates. Controller
        // state and protocol errors always remain visible on selected channels.
        if self
            .filter
            .source
            .is_some_and(|source| source != event.id.source)
            || self
                .filter
                .channel
                .is_some_and(|channel| channel != event.channel)
        {
            return;
        }
        if self
            .bus_events
            .as_ref()
            .is_some_and(|sink| !sink.try_submit(event))
        {
            self.capture_error.get_or_insert_with(|| {
                "CAN bus event recorder queue is full or disconnected".into()
            });
        }
    }
}

enum Writer {
    Pcapng(RollingRecorder),
    Mdf4(RollingMdf4Recorder),
}

impl Writer {
    fn submit(&mut self, delivery: &CaptureBatch) {
        match self {
            Self::Pcapng(writer) => {
                let _ = writer.try_submit(delivery.batch.clone());
            }
            Self::Mdf4(writer) => {
                let _ = writer.try_submit(CaptureBatch {
                    generation: delivery.generation,
                    batch: delivery.batch.clone(),
                });
            }
        }
    }

    fn report_upstream_loss(&mut self, count: u64) {
        match self {
            Self::Pcapng(writer) => {
                writer.report_upstream_loss(count);
            }
            Self::Mdf4(writer) => {
                writer.report_upstream_loss(count);
            }
        }
    }

    fn status_with_queue(&self) -> (RecordingStatus, QueueOccupancy) {
        match self {
            Self::Pcapng(writer) => writer.status_with_queue(),
            Self::Mdf4(writer) => writer.status_with_queue(),
        }
    }

    fn finish(&mut self, timeout: Duration) -> RecordingStatus {
        match self {
            Self::Pcapng(writer) => writer.finish(timeout),
            Self::Mdf4(writer) => writer.finish(timeout),
        }
    }

    fn publish_completion(&mut self) -> std::io::Result<()> {
        match self {
            Self::Pcapng(writer) => writer.publish_completion(),
            Self::Mdf4(writer) => writer.publish_completion(),
        }
    }
}

/// Recording parameters. The defaults keep the writer queue small so that
/// batches retained for the recorder cannot crowd out the RAM Trace.
#[derive(Clone, Copy, Debug)]
pub struct RecordingSettings {
    /// Segment size and age limits.
    pub rollover: RolloverPolicy,
    /// Maximum queued shared batches.
    pub queue_batches: usize,
    /// Largest accepted batch.
    pub max_events_per_batch: usize,
}

impl Default for RecordingSettings {
    fn default() -> Self {
        Self {
            rollover: RolloverPolicy {
                max_bytes: Some(32 * 1024 * 1024),
                max_duration: Some(Duration::from_secs(600)),
            },
            queue_batches: 64,
            max_events_per_batch: 64,
        }
    }
}

/// Coarse lifecycle shown in the status line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingPhaseView {
    /// Never started or reset.
    Idle,
    /// Output directory and writer are being prepared on a worker thread.
    Starting,
    /// Accepting batches.
    Recording,
    /// Input fenced, queue draining and completion marker being written.
    Finalizing,
    /// Complete marker published.
    Complete,
    /// Not complete; see the error text.
    Failed,
}

/// Counters of one recording run.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counters {
    /// Frames handed to the selected format encoder.
    pub frames: u64,
    /// Frames intentionally excluded by the independent recording filter.
    pub filtered: u64,
    /// Bytes in sealed and active segments.
    pub bytes: u64,
    /// Sealed segments plus the active one.
    pub segments: u64,
    /// Events known to be lost before or at the recorder queue.
    pub lost: u64,
    /// Known upstream loss reported to this recorder, not global acquisition loss.
    pub upstream_lost: u64,
    /// Observations rejected by the recorder's admission failure.
    pub rejected: u64,
    /// Accepted observations not acknowledged by a completed batch write.
    pub pending: u64,
    /// Actual pending-batch occupancy, not the unacknowledged event count.
    pub queue: QueueOccupancy,
}

impl Counters {
    fn sample(recorder: &Writer) -> Self {
        Self::sample_with_status(recorder).1
    }

    fn sample_with_status(recorder: &Writer) -> (RecordingStatus, Self) {
        let (frames, filtered, sealed_bytes, active_bytes, sealed_segments) = match recorder {
            Writer::Pcapng(writer) => {
                let s = writer.segment_status();
                (
                    s.encoded_events,
                    s.filtered_events,
                    s.sealed_bytes,
                    s.active_bytes,
                    s.sealed_segments,
                )
            }
            Writer::Mdf4(writer) => {
                let s = writer.progress();
                (
                    s.recorded_events,
                    s.filtered_events,
                    s.sealed_bytes,
                    s.active_bytes,
                    s.sealed_segments,
                )
            }
        };
        let (status, queue) = recorder.status_with_queue();
        (
            status,
            Self {
                frames,
                filtered,
                bytes: sealed_bytes.saturating_add(active_bytes),
                segments: sealed_segments.saturating_add(u64::from(active_bytes != 0)),
                lost: status
                    .rejected_events
                    .saturating_add(status.upstream_lost_events),
                upstream_lost: status.upstream_lost_events,
                rejected: status.rejected_events,
                pending: status.unacknowledged_events(),
                queue,
            },
        )
    }
}

/// Snapshot for display.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordingView {
    /// Lifecycle phase.
    pub phase: RecordingPhaseView,
    /// Counters of the current or last run.
    pub counters: Counters,
    /// False when no authoritative recorder sample exists.
    pub counters_known: bool,
    /// Monotonic time accepting live batches, excluding startup and finalization.
    pub active_time: Option<Duration>,
    /// Recent encoded-data rate; not a physical disk throughput measurement.
    pub encoded_bytes_per_second: Option<u64>,
    /// Output directory of the current or last run.
    pub directory: Option<PathBuf>,
    /// Explicit failure text.
    pub error: Option<String>,
}

struct Final {
    counters: Counters,
    error: Option<String>,
}

enum State {
    Idle,
    /// Directory creation and recorder start run on a worker thread.
    Starting {
        directory: PathBuf,
        result: Arc<Mutex<Option<Result<ActiveRecorder, String>>>>,
    },
    Recording {
        directory: PathBuf,
    },
    Finalizing {
        directory: PathBuf,
        result: Arc<Mutex<Option<Final>>>,
        last: Counters,
    },
    Done {
        directory: Option<PathBuf>,
        counters: Option<Counters>,
        error: Option<String>,
    },
}

/// Describes why a recording cannot be reported complete.
#[must_use]
pub fn failure_text(failure: RecordingFailure) -> String {
    match failure {
        RecordingFailure::QueueFull => {
            "recorder queue full: the writer cannot keep up, recording is incomplete".into()
        }
        RecordingFailure::BatchTooLarge => "a batch exceeded the recorder limit".into(),
        RecordingFailure::UpstreamLoss => {
            "events were lost before the recorder, recording is incomplete".into()
        }
        RecordingFailure::Write(kind) => format!("write failed: {kind}"),
        RecordingFailure::Finalize(kind) => format!("finalization failed: {kind}"),
        RecordingFailure::WorkerFailed => "recorder worker failed".into(),
        RecordingFailure::StopTimeout => "recorder did not drain in time".into(),
        RecordingFailure::Abandoned => "recording abandoned before completion".into(),
    }
}

fn status_error(status: RecordingStatus) -> Option<String> {
    match status.phase {
        RecordingPhase::Incomplete(failure) => Some(failure_text(failure)),
        _ => None,
    }
}

/// GUI-side telemetry sampled from the existing recorder status poll.
#[derive(Default)]
struct RunTelemetry {
    active_since: Option<Instant>,
    stopped_time: Option<Duration>,
    rate_baseline: Option<(Instant, u64)>,
    rate: Option<u64>,
}

impl RunTelemetry {
    fn start(&mut self, now: Instant) {
        self.active_since = Some(now);
    }

    fn active_time(&self, now: Instant) -> Option<Duration> {
        self.active_since
            .map(|start| now.saturating_duration_since(start))
            .or(self.stopped_time)
    }

    fn stop(&mut self, now: Instant) {
        self.stopped_time = self.active_time(now);
        self.active_since = None;
        self.rate_baseline = None;
        self.rate = None;
    }

    fn sample(&mut self, now: Instant, bytes: u64) {
        let Some((previous, previous_bytes)) = self.rate_baseline else {
            self.rate_baseline = Some((now, bytes));
            return;
        };
        let elapsed = now.saturating_duration_since(previous);
        if elapsed < Duration::from_millis(500) {
            return;
        }
        self.rate = bytes.checked_sub(previous_bytes).map(|delta| {
            let per_second = u128::from(delta) * 1_000_000_000 / elapsed.as_nanos();
            u64::try_from(per_second).unwrap_or(u64::MAX)
        });
        self.rate_baseline = Some((now, bytes));
    }
}

/// Owns recording start/stop and the output-directory text field.
pub struct RecordingController {
    tap: Arc<RecordingTap>,
    /// Editable output base directory (a new subdirectory is created per run).
    pub directory_text: String,
    settings: RecordingSettings,
    pub(crate) format: RecordingFormat,
    pub(crate) filter: CanRecordingFilter,
    pub(crate) filter_id: String,
    pub(crate) extended_id: bool,
    pub(crate) pretrigger_notice: Option<String>,
    state: State,
    telemetry: RunTelemetry,
    runs: u32,
    /// A stop arrived while the recorder was still starting: applied as soon
    /// as it is up.
    stop_when_started: bool,
}

/// Default output base: the OS temp directory, never inside a project.
#[must_use]
pub fn default_directory() -> PathBuf {
    std::env::temp_dir().join("canexus-recordings")
}

/// Parses the exact hexadecimal arbitration ID without consulting a capture.
pub(crate) fn parse_recording_id(text: &str, extended: bool) -> Result<Option<CanId>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    let value = u32::from_str_radix(digits, 16)
        .map_err(|_| "Recording ID must be hexadecimal".to_owned())?;
    let id = if extended {
        CanId::extended(value)
    } else {
        u16::try_from(value).ok().and_then(CanId::standard)
    };
    id.map(Some)
        .ok_or_else(|| "Recording ID exceeds the selected CAN ID width".to_owned())
}

/// Validates the output path's lexical constraints without filesystem access.
pub(crate) fn validate_output_path_syntax(base: &Path) -> Result<(), String> {
    if !base.is_absolute()
        || base
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return Err("Choose an absolute output directory without parent traversal".into());
    }
    Ok(())
}

/// Checks the output before creating any directories. Resolves existing path
/// aliases so changing the recording destination during capture cannot bypass
/// the independent temporary Trace history policy.
fn validate_output_directory(base: &Path, spill: Option<&Path>) -> Result<(), String> {
    use crate::spill_ui::{enclosing_project, resolve_existing_prefix};

    validate_output_path_syntax(base)?;
    let resolved = resolve_existing_prefix(base);
    if enclosing_project(base).is_some() || enclosing_project(&resolved).is_some() {
        return Err("Recording output directory must be outside ECU projects".into());
    }
    if let Some(spill) = spill {
        let spill = resolve_existing_prefix(spill);
        if resolved.starts_with(&spill) || spill.starts_with(&resolved) {
            return Err("Recording output directory must not overlap disk history".into());
        }
    }
    Ok(())
}

/// Immutable inputs to a non-mutating destination check.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DestinationRequest {
    path: PathBuf,
    spill: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DestinationStatus {
    Exists,
    NeedsCreation,
}

impl DestinationRequest {
    /// Checks directory topology and policy without creating or writing files.
    /// Must run off the UI thread; a later start still revalidates the path.
    pub(crate) fn check(&self) -> Result<DestinationStatus, String> {
        validate_output_directory(&self.path, self.spill.as_deref())?;
        for (depth, candidate) in self.path.ancestors().take(64).enumerate() {
            match fs::metadata(candidate) {
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(format!("Not a directory: {}", candidate.display()));
                }
                Ok(_) => {
                    return Ok(if depth == 0 {
                        DestinationStatus::Exists
                    } else {
                        DestinationStatus::NeedsCreation
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // A dangling symlink is not a directory that can be created.
                    if fs::symlink_metadata(candidate).is_ok() {
                        return Err(format!("Unresolvable destination: {}", candidate.display()));
                    }
                }
                Err(error) => {
                    return Err(format!("Cannot inspect {}: {error}", candidate.display()));
                }
            }
        }
        Err("No accessible existing parent directory found".into())
    }
}

impl RecordingController {
    /// Creates a controller feeding from `tap`.
    #[must_use]
    pub fn new(tap: Arc<RecordingTap>) -> Self {
        Self::with_settings(tap, RecordingSettings::default())
    }

    /// Creates a controller with explicit settings.
    #[must_use]
    pub fn with_settings(tap: Arc<RecordingTap>, settings: RecordingSettings) -> Self {
        Self {
            tap,
            directory_text: default_directory().display().to_string(),
            settings,
            format: RecordingFormat::default(),
            filter: CanRecordingFilter::default(),
            filter_id: String::new(),
            extended_id: false,
            pretrigger_notice: None,
            state: State::Idle,
            telemetry: RunTelemetry::default(),
            runs: 0,
            stop_when_started: false,
        }
    }

    /// Captures the current destination and disk-history policy for a worker.
    pub(crate) fn destination_request(&self) -> DestinationRequest {
        DestinationRequest {
            path: PathBuf::from(self.directory_text.trim()),
            spill: lock(&self.tap.spill_directory).clone(),
        }
    }

    /// Available recording channels, independent of Trace view selection.
    pub(crate) fn channels(&self) -> Vec<u32> {
        self.tap.channels()
    }

    /// Requested pre-trigger history duration (zero disables extra history).
    pub(crate) fn pretrigger_seconds(&self) -> u64 {
        lock(&self.tap.buffering).seconds()
    }

    /// Changes the pre-trigger history for future firings only.
    pub(crate) fn set_pretrigger_seconds(&mut self, seconds: u64) {
        if !self.is_busy() {
            lock(&self.tap.buffering).configure(seconds);
        }
    }

    /// The policy for the next run (immutable while recording).
    pub(crate) fn rollover(&self) -> RolloverPolicy {
        self.settings.rollover
    }

    /// Updates the next recording's rollover policy.
    pub(crate) fn set_rollover(&mut self, policy: RolloverPolicy) {
        if !self.is_busy() {
            self.settings.rollover = policy;
        }
    }

    /// Validates the exact ID selection; blank means every ID.
    pub(crate) fn selected_filter(&self) -> Result<CanRecordingFilter, String> {
        let mut filter = self.filter;
        filter.id = parse_recording_id(&self.filter_id, self.extended_id)?;
        if filter
            .channel
            .is_some_and(|channel| !self.channels().contains(&channel.get()))
        {
            return Err("Recording channel is not available in this capture".into());
        }
        Ok(filter)
    }

    /// True while batches are being accepted.
    #[must_use]
    pub fn is_recording(&self) -> bool {
        matches!(self.state, State::Recording { .. })
    }

    /// True while the recorder is starting on its background thread.
    #[must_use]
    pub fn is_starting(&self) -> bool {
        matches!(self.state, State::Starting { .. })
    }

    /// True while a run is active or finalizing (the text field is locked).
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(
            self.state,
            State::Starting { .. } | State::Recording { .. } | State::Finalizing { .. }
        )
    }

    /// Starts a new run in a fresh subdirectory of the chosen base directory.
    ///
    /// Validation is immediate; directory creation and writer start run on a
    /// worker thread (state `Starting`), so the UI thread never touches the
    /// filesystem. Failures end in a failed view; the live capture is never
    /// touched.
    pub fn start(&mut self, budget: BatchBudget) {
        self.start_inner(budget, None);
    }

    /// Triggered start includes the configured retained prehistory and
    /// captures arrivals while the asynchronous writer is being opened.
    pub fn start_triggered(&mut self, budget: BatchBudget, fired_at: Duration) {
        self.start_inner(budget, Some(fired_at));
    }

    fn start_inner(&mut self, budget: BatchBudget, trigger_at: Option<Duration>) {
        if self.is_busy() {
            return;
        }
        self.pretrigger_notice = None;
        self.telemetry = RunTelemetry::default();
        let failed = |message: String| State::Done {
            directory: None,
            counters: None,
            error: Some(message),
        };
        let base = self.directory_text.trim().to_owned();
        if base.is_empty() {
            self.state = failed("Choose an output directory for the recording".into());
            return;
        }
        let Some(anchor_unix_ns) = self.tap.epoch() else {
            self.state = failed(
                if self.tap.is_awaiting_first_frame() {
                    "Waiting for the first hardware frame; start recording once traffic arrives"
                } else {
                    "Start a capture before recording"
                }
                .into(),
            );
            return;
        };
        let Some(generation) = *lock(&self.tap.generation) else {
            self.state = failed("Capture generation is unavailable".into());
            return;
        };
        let filter = match self.selected_filter() {
            Ok(filter) => filter,
            Err(error) => {
                self.state = failed(error);
                return;
            }
        };
        let capture_clock = self.tap.clock();
        self.runs = self.runs.saturating_add(1);
        // Local start time as in Trace exports, so runs are found by date.
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let directory = Path::new(&base).join(format!("recording-{stamp}-{}", self.runs));
        let clock = PcapNgClock {
            domain: CLOCK_DOMAIN,
            resolution: capture_clock.resolution,
            anchor_ticks: capture_clock.anchor_ticks,
            anchor_unix_ns,
        };
        let channels = self.tap.channels();
        let mut settings = self.settings;
        let Some((queue_batches, notice)) =
            self.tap
                .begin_start(generation, trigger_at, settings.queue_batches)
        else {
            self.state = failed("Capture changed before recording start".into());
            return;
        };
        settings.queue_batches = queue_batches;
        self.pretrigger_notice = notice;
        let format = self.format;
        let destination = directory.clone();
        let spill_directory = lock(&self.tap.spill_directory).clone();
        let tap = Arc::downgrade(&self.tap);
        let result = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&result);
        let spawned = thread::Builder::new()
            .name("recording-start".into())
            .spawn(move || {
                let outcome =
                    validate_output_directory(Path::new(&base), spill_directory.as_deref())
                        .and_then(|()| {
                            fs::create_dir_all(&base).map_err(|error| {
                                format!("Cannot use output directory {base}: {error}")
                            })
                        })
                        .and_then(|()| {
                            let place = destination.display().to_string();
                            let bus_directory = destination.clone();
                            let bus_budget = budget.clone();
                            let writer = match format {
                                RecordingFormat::Pcapng => RollingRecorder::start(RollingConfig {
                                    directory: destination,
                                    interfaces: channels
                                        .into_iter()
                                        .map(|channel| PcapNgInterface {
                                            source: SOURCE,
                                            channel: ChannelId::new(channel),
                                            clock,
                                        })
                                        .collect(),
                                    filter,
                                    rollover: settings.rollover,
                                    buffer_budget: budget,
                                    queue_batches: settings.queue_batches,
                                    max_events_per_batch: settings.max_events_per_batch,
                                })
                                .map(Writer::Pcapng),
                                RecordingFormat::Mdf4 => {
                                    // A single native capture clock, not a UTC or
                                    // cross-device synchronization assertion.
                                    let reference = generation.clock_epoch(CLOCK_DOMAIN);
                                    let routes = channels
                                        .into_iter()
                                        .map(|channel| Mdf4Route {
                                            source: SOURCE,
                                            channel: ChannelId::new(channel),
                                            output_channel: ChannelId::new(channel),
                                            calibration: ClockCalibration {
                                                source: reference,
                                                source_resolution: capture_clock.resolution,
                                                reference,
                                                anchor_tick: capture_clock.anchor_ticks,
                                                anchor_ns: 0,
                                                rate: capture_clock.resolution,
                                                valid_ticks: capture_clock.anchor_ticks..=u64::MAX,
                                                uncertainty_ns: 0,
                                            },
                                        })
                                        .collect();
                                    RollingMdf4Recorder::start_with_provenance(RollingMdf4Config {
                                        recording: Mdf4RecordingConfig {
                                            destination,
                                            generation,
                                            reference,
                                            routes,
                                            filter,
                                            buffer_budget: budget,
                                            queue_batches: settings.queue_batches,
                                            max_events_per_batch: settings.max_events_per_batch,
                                        },
                                        rollover: settings.rollover,
                                    })
                                    .map(Writer::Mdf4)
                                }
                            }
                            .map_err(|error| {
                                format!("Cannot start recording in {place}: {error}")
                            })?;
                            let bus_events = BusEventRecorder::start(&bus_directory, &bus_budget)
                                .map_err(|error| {
                                format!("Cannot record CAN bus events: {error}")
                            })?;
                            let context_writer =
                                context_log::ContextWriter::start(tap, generation, &bus_directory)?;
                            Ok(ActiveRecorder {
                                bus_events: Some(bus_events),
                                filter,
                                accepting: true,
                                generation,
                                writer,
                                capture_error: None,
                                daq_contexts: None,
                                context_writer: Some(context_writer),
                            })
                        });
                *lock(&slot) = Some(outcome);
            });
        self.state = match spawned {
            Ok(_) => State::Starting { directory, result },
            Err(error) => {
                self.tap.cancel_start();
                failed(format!("Cannot start recording worker: {error}"))
            }
        };
    }

    /// Fences input and finalizes on a background thread; never blocks.
    ///
    /// A stop while the recorder is still starting is remembered and applied
    /// by [`Self::poll`] as soon as the recorder is up, so it is never lost.
    pub fn stop(&mut self) {
        if self.is_starting() {
            self.tap.fence_start();
            self.stop_when_started = true;
            return;
        }
        let State::Recording { directory } = &self.state else {
            return;
        };
        let directory = directory.clone();
        // Before the recorder: a capture that ends in between gives them to it.
        let contexts = self.tap.running_contexts();
        let recorder = self.tap.take();
        self.telemetry.stop(Instant::now());
        let Some(mut recorder) = recorder else {
            self.state = State::Done {
                directory: Some(directory),
                counters: None,
                error: Some("recorder is no longer attached".into()),
            };
            return;
        };
        let last = Counters::sample(&recorder.writer);
        let result = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&result);
        let spawned = thread::Builder::new()
            .name("recording-finalize".into())
            .spawn(move || {
                let status = recorder.writer.finish(FINISH_TIMEOUT);
                let mut error = status_error(status).or(recorder.capture_error.take());
                if let Some(bus_events) = recorder.bus_events.take() {
                    if let Err(failure) = bus_events.finish(FINISH_TIMEOUT) {
                        error.get_or_insert_with(|| {
                            format!("CAN bus event recording failed: {failure}")
                        });
                    }
                }
                // The raw recording is decodable only with its DAQ contexts
                // (DEV-DEC-049): write them before any completion marker.
                if let Err(failure) = recorder.finish_contexts(contexts) {
                    error.get_or_insert(failure);
                }
                if error.is_none() && status.phase == RecordingPhase::Complete {
                    if let Err(failure) = recorder.writer.publish_completion() {
                        error = Some(format!("completion marker not written: {failure}"));
                    }
                } else if error.is_none() {
                    error = Some("recording did not complete".into());
                }
                let counters = Counters::sample(&recorder.writer);
                *lock(&slot) = Some(Final { counters, error });
            });
        self.state = match spawned {
            Ok(_) => State::Finalizing {
                directory,
                result,
                last,
            },
            Err(error) => State::Done {
                directory: Some(directory),
                counters: Some(last),
                error: Some(format!("Cannot finalize recording: {error}")),
            },
        };
    }

    /// Advances the lifecycle: detects recorder failure and finalizer exit.
    pub fn poll(&mut self) {
        match &self.state {
            State::Starting { directory, result } => {
                let finished = lock(result).take();
                match finished {
                    Some(Ok(recorder)) => {
                        let directory = directory.clone();
                        if let Some(recorder) = self.tap.install(recorder) {
                            let _ = thread::Builder::new()
                                .name("recording-release".into())
                                .spawn(move || drop(recorder));
                            self.stop_when_started = false;
                            self.state = State::Done {
                                directory: Some(directory),
                                counters: None,
                                error: Some(
                                    "Capture ended or changed while starting recording".into(),
                                ),
                            };
                            return;
                        }
                        self.telemetry.start(Instant::now());
                        self.state = State::Recording { directory };
                        if std::mem::take(&mut self.stop_when_started) {
                            self.stop();
                        }
                    }
                    Some(Err(message)) => {
                        self.tap.cancel_start();
                        self.stop_when_started = false;
                        self.state = State::Done {
                            directory: None,
                            counters: None,
                            error: Some(message),
                        };
                    }
                    None => {}
                }
            }
            State::Recording { directory } => {
                let Some((status, counters)) = self.tap.sample() else {
                    self.telemetry.rate_baseline = None;
                    self.telemetry.rate = None;
                    return;
                };
                let now = Instant::now();
                self.telemetry.sample(now, counters.bytes);
                if let Some(error) = status_error(status) {
                    self.telemetry.stop(now);
                    let directory = directory.clone();
                    // The recorder is fenced; release it off the UI and capture threads.
                    let contexts = self.tap.running_contexts();
                    if let Some(mut recorder) = self.tap.take() {
                        let _ = thread::Builder::new()
                            .name("recording-release".into())
                            .spawn(move || {
                                // What was recorded stays readable.
                                let _ = recorder.finish_contexts(contexts);
                                drop(recorder);
                            });
                    }
                    self.state = State::Done {
                        directory: Some(directory),
                        counters: Some(counters),
                        error: Some(error),
                    };
                }
            }
            State::Finalizing {
                directory, result, ..
            } => {
                let finished = lock(result).take();
                if let Some(done) = finished {
                    self.state = State::Done {
                        directory: Some(directory.clone()),
                        counters: Some(done.counters),
                        error: done.error,
                    };
                }
            }
            State::Idle | State::Done { .. } => {}
        }
    }

    /// Current display state (cheap; samples counters under a short lock).
    #[must_use]
    pub fn view(&self) -> RecordingView {
        match &self.state {
            State::Idle => RecordingView {
                phase: RecordingPhaseView::Idle,
                counters: Counters::default(),
                counters_known: false,
                active_time: None,
                encoded_bytes_per_second: None,
                directory: None,
                error: None,
            },
            State::Starting { directory, .. } => RecordingView {
                phase: RecordingPhaseView::Starting,
                counters: Counters::default(),
                counters_known: false,
                active_time: None,
                encoded_bytes_per_second: None,
                directory: Some(directory.clone()),
                error: None,
            },
            State::Recording { directory } => {
                let sampled = self.tap.sample();
                RecordingView {
                    phase: RecordingPhaseView::Recording,
                    counters: sampled.map(|(_, counters)| counters).unwrap_or_default(),
                    counters_known: sampled.is_some(),
                    active_time: self.telemetry.active_time(Instant::now()),
                    encoded_bytes_per_second: self.telemetry.rate,
                    directory: Some(directory.clone()),
                    error: sampled.and_then(|(status, _)| status_error(status)),
                }
            }
            State::Finalizing {
                directory, last, ..
            } => RecordingView {
                phase: RecordingPhaseView::Finalizing,
                counters: *last,
                counters_known: true,
                active_time: self.telemetry.stopped_time,
                encoded_bytes_per_second: None,
                directory: Some(directory.clone()),
                error: None,
            },
            State::Done {
                directory,
                counters,
                error,
            } => RecordingView {
                phase: if error.is_some() {
                    RecordingPhaseView::Failed
                } else {
                    RecordingPhaseView::Complete
                },
                counters: counters.unwrap_or_default(),
                counters_known: counters.is_some(),
                active_time: self.telemetry.stopped_time,
                encoded_bytes_per_second: None,
                directory: directory.clone(),
                error: error.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        capture::{manual_profile, Capture, PageRequests, Snapshot},
        offline_source::{open_recording, OfflinePlayer, Progress, POLL_BATCH},
    };
    use canexus_core::{
        ingest::ResourceManager,
        recording::{
            reader::CancelToken,
            replay::{ReplayState, Speed},
        },
    };
    use std::io;

    const LIMIT: Duration = Duration::from_secs(15);

    fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + LIMIT;
        while !check() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    struct Rig {
        snapshot: Arc<Mutex<Snapshot>>,
        manager: ResourceManager,
        tap: Arc<RecordingTap>,
        capture: Capture,
    }

    fn rig() -> Rig {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let tap = RecordingTap::new();
        let capture = Capture::start(
            Arc::clone(&snapshot),
            manager.clone(),
            Arc::new(Mutex::new(PageRequests::default())),
            Arc::clone(&tap),
            None,
        )
        .unwrap();
        wait_until("capture epoch", || tap.epoch().is_some());
        Rig {
            snapshot,
            manager,
            tap,
            capture,
        }
    }

    impl Rig {
        fn accepted(&self) -> u64 {
            self.snapshot.lock().unwrap().accepted
        }

        fn finish(&mut self) -> Snapshot {
            self.capture.stop();
            wait_until("capture finished", || self.capture.is_finished());
            self.snapshot.lock().unwrap().clone()
        }
    }

    fn start_recording(controller: &mut RecordingController, rig: &Rig) {
        controller.start(rig.manager.recorder_budget());
        wait_until("recording started", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Starting
        });
    }

    fn controller(rig: &Rig, base: &Path, max_bytes: u64) -> RecordingController {
        let mut controller = RecordingController::with_settings(
            Arc::clone(&rig.tap),
            RecordingSettings {
                rollover: RolloverPolicy {
                    max_bytes: Some(max_bytes),
                    max_duration: None,
                },
                ..RecordingSettings::default()
            },
        );
        controller.directory_text = base.display().to_string();
        controller
    }

    #[test]
    fn output_validation_refuses_projects_and_overlapping_cache_before_creation() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("canexus.toml"), "").unwrap();
        let inside = project.join("logs");
        assert!(validate_output_directory(&inside, None).is_err());
        assert!(!inside.exists());
        let cache = temp.path().join("cache");
        fs::create_dir(&cache).unwrap();
        assert!(validate_output_directory(&cache.join("recordings"), Some(&cache)).is_err());
        assert!(validate_output_directory(temp.path(), Some(&cache)).is_err());
        assert!(validate_output_directory(&temp.path().join("logs"), Some(&cache)).is_ok());
        assert!(validate_output_directory(Path::new("relative/logs"), None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn output_validation_resolves_aliases_into_projects_and_cache() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("canexus.toml"), "").unwrap();
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&project, &alias).unwrap();
        assert!(validate_output_directory(&alias.join("new"), None).is_err());
        fs::remove_file(&alias).unwrap();
        let cache = temp.path().join("cache");
        fs::create_dir(&cache).unwrap();
        std::os::unix::fs::symlink(&cache, &alias).unwrap();
        assert!(validate_output_directory(&alias.join("new"), Some(&cache)).is_err());
    }

    #[test]
    fn triggered_start_records_five_seconds_and_buffers_while_opening() {
        use canexus_core::{
            can::{
                bus_event::{CanBusEvent, CanBusState},
                CanFrame, CanFrameFlags,
            },
            event::{EventDirection, Observed, RawEventId},
            ingest::{BoundedIngest, IngestConfig},
            recording::{reader::PcapNgReader, recovery::inspect_run},
            session::{CaptureSession, FlushClock, SessionConfig},
            time::{EventTimestamp, TimestampOrigin, TimestampQuality},
        };

        let temp = tempfile::tempdir().unwrap();
        let tap = RecordingTap::new();
        let mut controller = RecordingController::new(Arc::clone(&tap));
        controller.directory_text = temp.path().display().to_string();
        controller.set_pretrigger_seconds(5);
        let config = IngestConfig::new(1, 4, 1).unwrap();
        let bytes = BoundedIngest::<CanFrame>::batch_bytes(config).unwrap();
        let session = CaptureSession::start(
            SessionConfig {
                ingest: config,
                flush_after: Duration::from_millis(1),
                stop_grace: LIMIT,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(bytes * 32),
            &[SOURCE],
        )
        .unwrap();
        let input = session.input();
        let generation = input.generation();
        tap.set_generation(generation);
        tap.set_epoch(1_700_000_000_000_000_000);
        let resolution = TimestampResolution::new(1, 1).unwrap();
        tap.set_clock(CaptureClock {
            anchor_ticks: 0,
            resolution,
        });
        let receiver = session.subscribe(SOURCE, 4).unwrap();
        let deliver = |n: u64| {
            let frame = Observed {
                id: RawEventId {
                    source: SOURCE,
                    sequence: n,
                },
                channel: ChannelId::new(0),
                timestamp: EventTimestamp::new(
                    n * 1_000_000_000,
                    CLOCK_DOMAIN,
                    resolution,
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                direction: EventDirection::Rx,
                value: CanFrame::new(
                    CanId::standard(0x123).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[n as u8],
                )
                .unwrap(),
            };
            input.submit(generation, frame).unwrap();
            tap.submit(&receiver.recv_timeout(LIMIT).unwrap());
            tap.submit_bus(
                generation,
                Observed {
                    id: RawEventId {
                        source: SOURCE,
                        sequence: n,
                    },
                    channel: ChannelId::new(0),
                    timestamp: EventTimestamp::new(
                        n * 1_000_000_000,
                        CLOCK_DOMAIN,
                        resolution,
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanBusEvent::StateChange {
                        state: CanBusState::ErrorPassive,
                        tec: 128,
                        rec: 0,
                    },
                },
            );
        };
        for n in 0..=6 {
            deliver(n);
        }
        assert_eq!(
            fs::read_dir(temp.path()).unwrap().count(),
            0,
            "armed history writes nothing"
        );
        controller.start_triggered(
            ResourceManager::new(manual_profile(16).unwrap()).recorder_budget(),
            Duration::from_secs(6),
        );
        // No controller poll: these arrivals must enter the startup hand-off.
        deliver(7);
        deliver(8);
        controller.stop();
        deliver(9); // The stop fence must exclude this observation.
        wait_until("triggered recording finalized", || {
            controller.poll();
            matches!(
                controller.view().phase,
                RecordingPhaseView::Complete | RecordingPhaseView::Failed
            )
        });
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Complete, "{:?}", view.error);
        assert!(controller
            .pretrigger_notice
            .as_ref()
            .is_some_and(|notice| !notice.contains("truncated")));
        let directory = view.directory.unwrap();
        let report = inspect_run(&directory, &std::sync::atomic::AtomicBool::new(false)).unwrap();
        assert_eq!(report.sealed_packets, 8);
        assert_eq!(report.marker.unwrap().bus_events, Some(8));
        let mut bus = canexus_core::recording::bus_events::BusEventReader::open(
            &directory.join(canexus_core::recording::bus_events::NAME),
        )
        .unwrap();
        let mut bus_sequences = Vec::new();
        while let Some(event) = bus.next_event().unwrap() {
            bus_sequences.push(event.id.sequence);
        }
        assert_eq!(bus_sequences, (1..=8).collect::<Vec<_>>());
        let mut reader = PcapNgReader::new(
            fs::File::open(directory.join("segment-00000000000000000001.pcapng")).unwrap(),
        );
        let mut sequences = Vec::new();
        while let Some(row) = reader.next_frame().unwrap() {
            sequences.push(row.observed.id.sequence);
        }
        assert_eq!(sequences, (1..=8).collect::<Vec<_>>());
        tap.reset_epoch();
        session.stop();
    }

    #[test]
    fn default_directory_is_outside_any_project() {
        let default = default_directory();
        assert!(default.starts_with(std::env::temp_dir()));
        assert!(RecordingController::new(RecordingTap::new())
            .directory_text
            .contains("canexus-recordings"));
    }

    #[test]
    fn recorded_virtual_frames_reopen_identically_and_set_is_complete() {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 2048);
        start_recording(&mut controller, &rig);
        assert_eq!(controller.view().phase, RecordingPhaseView::Recording);
        wait_until("frames recorded", || {
            controller.poll();
            controller.view().counters.frames >= 14
        });
        controller.stop();
        assert_eq!(controller.view().phase, RecordingPhaseView::Finalizing);
        let ram = rig.finish();
        wait_until("finalized", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Finalizing
        });
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Complete, "{:?}", view.error);
        assert!(view.counters.segments >= 2, "{:?}", view.counters);
        assert_eq!(view.counters.lost, 0);

        // RAM Trace is unaffected by recording.
        assert!(ram.error.is_none());
        assert_eq!(ram.accepted, ram.rows.len() as u64);
        assert_eq!(ram.receiver_loss, 0);

        let directory = view.directory.unwrap();
        let opened = open_recording(
            &directory,
            &CancelToken::new(),
            &Arc::new(Progress::default()),
        )
        .unwrap();
        assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
        assert_eq!(opened.frames, view.counters.frames);
        let mut player = OfflinePlayer::new(opened.source, opened.frames, POLL_BATCH).unwrap();
        player.set_speed(Duration::ZERO, Speed::Unbounded);
        player.play(Duration::ZERO);
        while player.status(Duration::ZERO).state != ReplayState::Finished {
            player.poll(Duration::ZERO);
        }
        let recorded = player.snapshot(PageRequests::default()).rows;
        assert!(recorded.len() >= 14);
        let first = recorded[0].id.sequence;
        let expected: Vec<_> = ram
            .rows
            .iter()
            .filter(|event| event.id.sequence >= first)
            .take(recorded.len())
            .copied()
            .collect();
        assert_eq!(&recorded[..], &expected[..], "frames, order, timestamps");
        assert!(recorded
            .windows(2)
            .all(|pair| pair[0].id.sequence + 1 == pair[1].id.sequence));
    }

    #[test]
    fn stopping_after_capture_exit_keeps_every_delivered_frame() {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 4096);
        start_recording(&mut controller, &rig);
        wait_until("some frames", || {
            controller.poll();
            controller.view().counters.frames >= 4
        });
        // Capture stops first (final drain feeds the recorder), then the
        // recorder is finalized, as `RecordingUi::tick` does.
        let ram = rig.finish();
        controller.stop();
        wait_until("finalized", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Finalizing
        });
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Complete, "{:?}", view.error);
        let opened = open_recording(
            &view.directory.unwrap(),
            &CancelToken::new(),
            &Arc::new(Progress::default()),
        )
        .unwrap();
        assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
        let mut player = OfflinePlayer::new(opened.source, opened.frames, POLL_BATCH).unwrap();
        player.set_speed(Duration::ZERO, Speed::Unbounded);
        player.play(Duration::ZERO);
        while player.status(Duration::ZERO).state != ReplayState::Finished {
            player.poll(Duration::ZERO);
        }
        let recorded = player.snapshot(PageRequests::default()).rows;
        assert_eq!(
            recorded.last().unwrap().id.sequence,
            ram.newest.unwrap(),
            "last delivered frame must be recorded"
        );
    }

    #[test]
    fn unwritable_directory_fails_visibly_while_capture_continues() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("file");
        fs::write(&blocker, b"x").unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, &blocker.join("below"), 4096);
        start_recording(&mut controller, &rig);
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Failed);
        assert!(!view.counters_known);
        assert!(view.error.unwrap().contains("output directory"));
        assert!(!controller.is_busy());
        let seen = rig.accepted();
        wait_until("capture keeps running", || rig.accepted() > seen);
        assert!(!rig.capture.is_finished());
        assert!(rig.snapshot.lock().unwrap().error.is_none());
        rig.finish();
    }

    #[test]
    fn recorder_failure_mid_run_is_reported_and_capture_continues() {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 4096);
        start_recording(&mut controller, &rig);
        // Removing the run directory makes the next segment open fail. The
        // recorder may create a segment while the tree is being removed
        // (ENOTEMPTY), so retry; with 4 KiB rollover a later segment open
        // still fails even if one segment was already open.
        let run = controller.view().directory.unwrap();
        wait_until("run directory removed", || match fs::remove_dir_all(&run) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => false,
            Err(error) => panic!("cannot remove {}: {error}", run.display()),
        });
        wait_until("failure reported", || {
            controller.poll();
            controller.view().phase == RecordingPhaseView::Failed
        });
        let error = controller.view().error.unwrap();
        assert!(error.contains("write failed"), "{error}");
        assert!(!controller.is_busy());
        let seen = rig.accepted();
        wait_until("capture keeps running", || rig.accepted() > seen);
        let ram = rig.finish();
        assert!(ram.error.is_none());
        assert_eq!(ram.receiver_loss, 0);
    }

    #[test]
    fn native_mdf4_filter_reopens_without_conversion() {
        use canexus_core::recording::replay::FrameSource;

        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 64 * 1024);
        controller.format = RecordingFormat::Mdf4;
        controller.filter.channel = Some(ChannelId::new(0));
        start_recording(&mut controller, &rig);
        assert_eq!(
            controller.view().phase,
            RecordingPhaseView::Recording,
            "{:?}",
            controller.view()
        );
        wait_until("filtered MDF4 frames", || {
            controller.poll();
            let counters = controller.view().counters;
            counters.frames >= 8 && counters.filtered >= 1
        });
        controller.stop();
        let ram = rig.finish();
        wait_until("MDF4 finalized", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Finalizing
        });
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Complete, "{:?}", view.error);
        assert_eq!(view.counters.lost, 0);
        assert!(ram.rows.iter().any(|event| event.channel.get() == 1));
        let opened = open_recording(
            &view.directory.unwrap(),
            &CancelToken::new(),
            &Arc::new(Progress::default()),
        )
        .unwrap();
        assert_eq!(opened.frames, view.counters.frames);
        let mut source = opened.source;
        let mut count = 0;
        while let Some(frame) = source.next_frame().unwrap() {
            assert_eq!(frame.observed.channel.get(), 0);
            count += 1;
        }
        assert_eq!(count, view.counters.frames);
    }

    #[test]
    fn capture_failure_does_not_publish_a_complete_marker() {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 4096);
        start_recording(&mut controller, &rig);
        assert_eq!(controller.view().phase, RecordingPhaseView::Recording);
        wait_until("some frames", || controller.view().counters.frames >= 4);
        rig.tap.note_capture_failure("fixture disconnected");
        controller.stop();
        rig.finish();
        wait_until("finalized", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Finalizing
        });
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Failed);
        assert!(view.error.unwrap().contains("fixture disconnected"));
        assert!(!view.directory.unwrap().join("recording.complete").exists());
    }

    #[test]
    fn xcp_daq_contexts_are_written_before_the_completion_marker() {
        use canexus_core::{
            measurement::xcp_replay::load_contexts,
            recording::{mdf4::inventory, recovery},
        };
        let never = std::sync::atomic::AtomicBool::new(false);
        for format in [RecordingFormat::Pcapng, RecordingFormat::Mdf4] {
            let dir = tempfile::tempdir().unwrap();
            let mut rig = rig();
            let mut controller = controller(&rig, dir.path(), 1 << 20);
            controller.format = format;
            start_recording(&mut controller, &rig);
            wait_until("some frames", || controller.view().counters.frames >= 4);
            let context = crate::recording_fixtures::xcp_context(3);
            rig.tap.note_daq_context(Ok(context.clone()));
            controller.stop();
            rig.finish();
            wait_until("finalized", || {
                controller.poll();
                controller.view().phase != RecordingPhaseView::Finalizing
            });
            let view = controller.view();
            assert_eq!(view.phase, RecordingPhaseView::Complete, "{:?}", view.error);
            let directory = view.directory.unwrap();
            assert_eq!(load_contexts(&directory).unwrap(), vec![context]);
            // The file belongs to the recording, which is complete with it.
            match format {
                RecordingFormat::Pcapng => {
                    let report = recovery::inspect_run(&directory, &never).unwrap();
                    assert_eq!(report.state, recovery::RunState::Committed);
                }
                RecordingFormat::Mdf4 => {
                    let report = inventory::inspect_run(&directory, &never).unwrap();
                    assert_eq!(report.state, inventory::RunState::Committed);
                }
            }
            let progress = Arc::new(crate::offline_source::Progress::default());
            let opened =
                crate::offline_source::open_recording(&directory, &CancelToken::new(), &progress)
                    .unwrap();
            assert_eq!(opened.xcp_contexts.len(), 1);
        }
    }

    #[test]
    fn a_recording_that_was_cut_off_opens_with_its_xcp_contexts() {
        for format in [RecordingFormat::Pcapng, RecordingFormat::Mdf4] {
            opens_when_cut_off(format);
        }
    }

    fn opens_when_cut_off(format: RecordingFormat) {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 1 << 20);
        controller.format = format;
        start_recording(&mut controller, &rig);
        let context = crate::recording_fixtures::xcp_context(3);
        rig.tap.note_daq_context(Ok(context.clone()));
        let bus_event = BusObservation {
            id: canexus_core::event::RawEventId {
                source: SOURCE,
                sequence: 1,
            },
            channel: ChannelId::new(0),
            timestamp: canexus_core::time::EventTimestamp::new(
                1,
                CLOCK_DOMAIN,
                CaptureClock::default().resolution,
                canexus_core::time::TimestampOrigin::Synthetic,
                canexus_core::time::TimestampQuality::Uncorrelated,
            ),
            direction: canexus_core::event::EventDirection::Rx,
            value: canexus_core::can::bus_event::CanBusEvent::ErrorFrame {
                kind: canexus_core::can::bus_event::CanErrorKind::Crc,
            },
        };
        let generation = lock(&rig.tap.generation).unwrap();
        rig.tap.submit_bus(generation, bus_event);
        let directory = controller.view().directory.unwrap();
        context_log::wait_for(&directory, 1);
        let bus_events = directory.join(canexus_core::recording::bus_events::PENDING);
        wait_until("the bus event", || {
            fs::metadata(&bus_events).unwrap().len() > 8
        });
        wait_until("some frames", || controller.view().counters.frames >= 4);
        // What a killed process leaves behind.
        let copy = dir.path().join("cut-off");
        context_log::cut_off(&directory, &copy);
        let opened = open_recording(&copy, &CancelToken::new(), &Arc::new(Progress::default()));
        let opened = opened.unwrap();
        assert!(opened.frames >= 4, "{} frames", opened.frames);
        assert_eq!(opened.xcp_contexts, vec![context.clone()]);
        assert_eq!(opened.bus_events.events[..], [bus_event]);
        if format == RecordingFormat::Mdf4 {
            let key = (bus_event.id, bus_event.channel);
            assert!(opened.bus_event_correlations.contains_key(&key));
        }
        let warnings = opened.warnings.join("\n");
        assert!(warnings.contains("did not finish"), "{warnings}");
        assert!(warnings.contains("as far as it was written"), "{warnings}");
        // A missing context would leave later packets to the earlier one.
        rig.tap.note_daq_context(Err(ContextError::Timestamp));
        context_log::wait_for(&directory, 0);
        controller.stop();
        rig.finish();
        wait_until("finalized", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Finalizing
        });
        assert_eq!(controller.view().phase, RecordingPhaseView::Failed);
        assert!(!directory
            .join(canexus_core::measurement::xcp_replay::CONTEXT_FILE)
            .exists());
    }

    /// The capture ends before the window notices it and stops the recording.
    #[test]
    fn a_recording_keeps_its_xcp_contexts_when_the_capture_ends_first() {
        use canexus_core::measurement::xcp_replay::load_contexts;
        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 4096);
        start_recording(&mut controller, &rig);
        wait_until("some frames", || controller.view().counters.frames >= 4);
        let context = crate::recording_fixtures::xcp_context(3);
        rig.tap.note_daq_context(Ok(context.clone()));
        rig.finish();
        rig.tap.reset_epoch();
        // The next capture must not add its own.
        rig.tap.reset_epoch();
        rig.tap
            .note_daq_context(Ok(crate::recording_fixtures::xcp_context(9)));
        rig.tap.reset_epoch();
        controller.stop();
        wait_until("finalized", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Finalizing
        });
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Complete, "{:?}", view.error);
        let directory = view.directory.unwrap();
        assert_eq!(load_contexts(&directory).unwrap(), vec![context]);
    }

    #[test]
    fn missing_xcp_daq_context_fails_the_recording_visibly() {
        let dir = tempfile::tempdir().unwrap();
        let mut rig = rig();
        let mut controller = controller(&rig, dir.path(), 4096);
        start_recording(&mut controller, &rig);
        wait_until("some frames", || controller.view().counters.frames >= 4);
        rig.tap.note_daq_context(Err(ContextError::Timestamp));
        controller.stop();
        rig.finish();
        wait_until("finalized", || {
            controller.poll();
            controller.view().phase != RecordingPhaseView::Finalizing
        });
        let view = controller.view();
        assert_eq!(view.phase, RecordingPhaseView::Failed);
        assert!(view.error.unwrap().contains("XCP DAQ decode context"));
        assert!(!view.directory.unwrap().join("recording.complete").exists());
    }

    #[test]
    fn exact_recording_filter_distinguishes_standard_and_extended_ids() {
        let mut controller = RecordingController::new(RecordingTap::new());
        controller.filter_id = "0x123".into();
        assert_eq!(
            controller.selected_filter().unwrap().id,
            CanId::standard(0x123)
        );
        controller.extended_id = true;
        assert_eq!(
            controller.selected_filter().unwrap().id,
            CanId::extended(0x123)
        );
        controller.filter_id = "20000000".into();
        assert!(controller.selected_filter().is_err());
        controller.filter_id.clear();
        assert_eq!(controller.selected_filter().unwrap().id, None);
        controller.filter.channel = Some(ChannelId::new(99));
        assert!(controller.selected_filter().is_err());
    }

    #[test]
    fn recorder_telemetry_uses_monotonic_active_time_and_encoded_deltas() {
        let mut telemetry = RunTelemetry::default();
        let now = Instant::now();
        let ms = |value| now + Duration::from_millis(value);
        assert_eq!(telemetry.active_time(now), None);
        telemetry.start(now);
        telemetry.sample(now, 10_000);
        telemetry.sample(ms(100), 12_000);
        assert_eq!(telemetry.rate, None);
        telemetry.sample(ms(500), 14_000);
        assert_eq!(telemetry.rate, Some(8_000));
        telemetry.sample(ms(1_000), 14_000);
        assert_eq!(telemetry.rate, Some(0));
        telemetry.sample(ms(1_500), 10);
        assert_eq!(telemetry.rate, None);
        telemetry.stop(ms(2_000));
        assert_eq!(
            telemetry.active_time(ms(9_000)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(telemetry.rate, None);
    }

    #[test]
    fn destination_check_does_not_create_files_and_rejects_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let mut request = DestinationRequest {
            path: base.to_path_buf(),
            spill: None,
        };
        assert_eq!(request.check(), Ok(DestinationStatus::Exists));
        request.path = base.join("new").join("recordings");
        assert_eq!(request.check(), Ok(DestinationStatus::NeedsCreation));
        assert!(!base.join("new").exists());

        let file = base.join("file");
        fs::write(&file, b"file").unwrap();
        request.path = file.join("child");
        assert!(request.check().is_err());
        request.path = file;
        assert!(request.check().is_err());

        request.path = base.join("recordings");
        request.spill = Some(request.path.clone());
        assert!(request.check().unwrap_err().contains("disk history"));
        request.spill = None;
        fs::write(base.join("canexus.toml"), b"").unwrap();
        assert!(request.check().unwrap_err().contains("ECU projects"));
    }

    #[test]
    fn recording_output_path_syntax_requires_no_filesystem_access() {
        let base = std::env::temp_dir();
        assert!(validate_output_path_syntax(&base.join("not-created")).is_ok());
        assert!(validate_output_path_syntax(Path::new("relative")).is_err());
        assert!(validate_output_path_syntax(&base.join("../escape")).is_err());
        assert!(validate_output_path_syntax(Path::new("")).is_err());
    }

    #[test]
    fn recording_requires_a_running_capture_and_a_directory() {
        let tap = RecordingTap::new();
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let mut controller = RecordingController::new(Arc::clone(&tap));
        controller.start(manager.recorder_budget());
        assert!(controller.view().error.unwrap().contains("capture"));
        tap.set_epoch(1_700_000_000_000_000_000);
        controller.directory_text = "  ".into();
        controller.start(manager.recorder_budget());
        assert!(controller.view().error.unwrap().contains("directory"));
    }
}
