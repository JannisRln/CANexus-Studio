//! Experimental direct MDF4 recording sink for one generation of CAN capture.
//!
//! The standard MDF4 interchange dialect has one time axis and numbered bus
//! channels. Require explicit source-qualified routes and clock calibrations;
//! never silently combine raw ticks from unrelated devices. Original clock
//! provenance, uncertainty and source IDs are not encoded in this dialect.

pub mod index;
pub mod inventory;
pub mod provenance;
pub mod rolling;

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    can::CanFrame,
    event::{ChannelId, Observed},
    ingest::{BatchBudget, MemoryReservation, SharedBatch},
    interchange::{
        mdf4::{Mdf4TimeEncoding, Mdf4Writer, Mdf4WriterOptions, DEFAULT_BUFFER_BYTES},
        TimeOrigin,
    },
    session::{CaptureBatch, Generation},
    time::{
        correlation::{ClockCalibration, ClockCorrelation, ClockEpoch},
        EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
    },
    SourceId,
};

use super::{
    pcapng::rolling::CanRecordingFilter, Recorder, RecordingPhase, RecordingStatus,
    RecordingWriter, SubmitError,
};

const MAX_ROUTES: usize = 4096;

/// Charge for the fixed 64 KiB encoder staging threshold plus the writer's
/// record headroom. There is no separate buffered file writer.
pub const MDF4_RECORDING_BUFFER_BYTES: usize = DEFAULT_BUFFER_BYTES + 128;

/// Source-qualified route to a distinct MDF4 bus channel and calibrated time.
#[derive(Clone, Debug)]
pub struct Mdf4Route {
    /// Capture source.
    pub source: SourceId,
    /// Capture channel.
    pub channel: ChannelId,
    /// Zero-based output channel (written as one-based BusChannel).
    /// Must be unique across routes and no greater than 65534.
    pub output_channel: ChannelId,
    /// Explicit calibration from the session clock epoch to the common
    /// relative reference timeline. Validity and uncertainty are checked.
    pub calibration: ClockCalibration,
}

/// Configuration for one explicit, single-file recording.
pub struct Mdf4RecordingConfig {
    /// Desired new destination. A sibling with ".partial" appended is used
    /// until the owner explicitly publishes a successful recorder outcome.
    pub destination: PathBuf,
    /// The only capture generation accepted by this recorder.
    pub generation: Generation,
    /// Common reference epoch; nanoseconds relative to measurement origin,
    /// not an inferred wall-clock or UTC timestamp.
    pub reference: ClockEpoch,
    /// Fixed nonempty unique source/channel and output-channel mapping.
    pub routes: Vec<Mdf4Route>,
    /// Independent selection, unrelated to Trace display state.
    pub filter: CanRecordingFilter,
    /// Managed encoder buffer budget.
    pub buffer_budget: BatchBudget,
    /// Maximum queued batches (plus one in flight).
    pub queue_batches: usize,
    /// Maximum events per admitted batch.
    pub max_events_per_batch: usize,
}

/// Counts acknowledged by the format writer after a complete batch flush.
/// These describe OS write completion, not storage durability.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Mdf4Progress {
    /// Selected events in acknowledged batches.
    pub recorded_events: u64,
    /// Deliberately excluded events in acknowledged batches.
    pub filtered_events: u64,
    /// File bytes acknowledged at the most recent successful batch flush,
    /// including the initial MDF4 metadata.
    pub written_bytes: u64,
}

/// Rejected submission, including stale data from another capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mdf4SubmitError {
    /// A delivery belongs to another capture generation and was not admitted.
    StaleGeneration,
    /// The common bounded recorder refused admission.
    Recorder(SubmitError),
}

struct Route {
    output: ChannelId,
    epoch: ClockEpoch,
    correlation: ClockCorrelation,
}

type Routes = HashMap<(SourceId, ChannelId), Route>;

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn prepare(config: &Mdf4RecordingConfig) -> io::Result<Routes> {
    if config.routes.is_empty() || config.routes.len() > MAX_ROUTES {
        return Err(invalid_input("invalid MDF4 route count"));
    }
    if config.queue_batches == 0
        || config.max_events_per_batch == 0
        || config
            .queue_batches
            .checked_add(1)
            .and_then(|batches| batches.checked_mul(config.max_events_per_batch))
            .is_none()
    {
        return Err(invalid_input("invalid MDF4 recorder queue limits"));
    }
    let mut routes = HashMap::with_capacity(config.routes.len());
    let mut outputs = HashSet::with_capacity(config.routes.len());
    for route in &config.routes {
        let c = &route.calibration;
        let epoch = config.generation.clock_epoch(c.source.domain);
        if c.source != epoch || c.reference != config.reference {
            return Err(invalid_input("MDF4 route uses an incompatible clock epoch"));
        }
        if route.output_channel.get() >= u32::from(u16::MAX)
            || !outputs.insert(route.output_channel)
        {
            return Err(invalid_input(
                "duplicate or unrepresentable MDF4 output channel",
            ));
        }
        let correlation = ClockCorrelation::new(c.clone())
            .map_err(|_| invalid_input("invalid MDF4 route calibration"))?;
        if routes
            .insert(
                (route.source, route.channel),
                Route {
                    output: route.output_channel,
                    epoch,
                    correlation,
                },
            )
            .is_some()
        {
            return Err(invalid_input("duplicate MDF4 source/channel route"));
        }
    }
    Ok(routes)
}

fn map_event(
    routes: &Routes,
    reference: ClockEpoch,
    event: &Observed<CanFrame>,
) -> io::Result<Observed<CanFrame>> {
    let route = routes
        .get(&(event.id.source, event.channel))
        .ok_or_else(|| invalid_data("unknown MDF4 recording route"))?;
    let correlated = route
        .correlation
        .map(route.epoch, event.timestamp)
        .map_err(|_| invalid_data("incompatible MDF4 recording clock"))?;
    let (lower, upper) = correlated.bounds_ns();
    let lower = u64::try_from(lower)
        .map_err(|_| invalid_data("MDF4 relative clock bounds out of range"))?;
    let upper = u64::try_from(upper)
        .map_err(|_| invalid_data("MDF4 relative clock bounds out of range"))?;
    // Integer midpoint, rounded toward the earlier nanosecond.
    // This represents a calibrated estimate, not the uncertainty
    // interval or original counter; neither is serialized by MDF4.
    let ns = lower + (upper - lower) / 2;
    let mut mapped = *event;
    mapped.channel = route.output;
    mapped.timestamp = EventTimestamp::new(
        ns,
        reference.domain,
        TimestampResolution::new(1, 1).expect("positive resolution"),
        TimestampOrigin::Synthetic,
        TimestampQuality::Estimated,
    );
    Ok(mapped)
}

struct Writer {
    writer: Option<Mdf4Writer<File>>,
    routes: Routes,
    reference: ClockEpoch,
    filter: CanRecordingFilter,
    progress: Arc<Mutex<Mdf4Progress>>,
    _reservation: MemoryReservation,
}

impl RecordingWriter<CanFrame> for Writer {
    fn write_batch(&mut self, batch: &SharedBatch<CanFrame>) -> io::Result<()> {
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| io::Error::other("MDF4 writer closed"))?;
        let mut recorded = 0;
        let mut filtered = 0;
        for event in batch.events() {
            if !self.filter.matches(event) {
                filtered += 1;
                continue;
            }
            let mapped = map_event(&self.routes, self.reference, event)?;
            writer.write_frame(&mapped)?;
            recorded += 1;
        }
        let written_bytes = writer.flush_recording_batch()?;
        let mut progress = self.progress.lock().expect("MDF4 progress");
        progress.recorded_events += recorded;
        progress.filtered_events += filtered;
        progress.written_bytes = written_bytes;
        Ok(())
    }

    fn finalize(&mut self) -> io::Result<()> {
        let writer = self
            .writer
            .take()
            .ok_or_else(|| io::Error::other("MDF4 writer closed"))?;
        let file = writer.finish()?;
        file.sync_all()
    }
}

/// Owner of one explicitly started direct MDF4 recording.
///
/// Route actual capture deliveries through this object. The owner must report
/// subscription/source loss, fence upstream input before stop, and start a
/// new recording if a device counter resets within the capture generation.
/// No physical transmission, GUI work, or implicit capture subscription occurs.
pub struct Mdf4Recorder {
    recorder: Recorder<CanFrame>,
    generation: Generation,
    progress: Arc<Mutex<Mdf4Progress>>,
    pending: PathBuf,
    destination: PathBuf,
    published: bool,
}

impl Mdf4Recorder {
    /// Validates routes, reserves bounded staging and exclusively creates the
    /// pending file. Call on a control thread, not from a GUI/capture hot path.
    /// No final destination is created until successful publication.
    pub fn start(config: Mdf4RecordingConfig) -> io::Result<Self> {
        let routes = prepare(&config)?;
        let name = config
            .destination
            .file_name()
            .ok_or_else(|| invalid_input("missing MDF4 destination filename"))?;
        let mut pending_name = name.to_os_string();
        pending_name.push(".partial");
        let pending = config.destination.with_file_name(pending_name);
        match fs::symlink_metadata(&config.destination) {
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let reservation = config
            .buffer_budget
            .try_reserve_bytes(MDF4_RECORDING_BUFFER_BYTES)
            .ok_or_else(|| io::Error::other("MDF4 recording buffer budget exhausted"))?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let mut writer = Mdf4Writer::new(
            file,
            &Mdf4WriterOptions {
                origin: TimeOrigin::Raw,
                time: Mdf4TimeEncoding::Uint64Nanoseconds,
                buffer_bytes: DEFAULT_BUFFER_BYTES,
            },
        )?;
        if writer.recording_buffer_capacity() != MDF4_RECORDING_BUFFER_BYTES {
            return Err(io::Error::other("unexpected MDF4 buffer capacity"));
        }
        let progress = Arc::new(Mutex::new(Mdf4Progress {
            written_bytes: writer.flush_recording_batch()?,
            ..Mdf4Progress::default()
        }));
        let recorder = Recorder::start(
            Writer {
                writer: Some(writer),
                routes,
                reference: config.reference,
                filter: config.filter,
                progress: Arc::clone(&progress),
                _reservation: reservation,
            },
            config.queue_batches,
            config.max_events_per_batch,
        )?;
        Ok(Self {
            recorder,
            generation: config.generation,
            progress,
            pending,
            destination: config.destination,
            published: false,
        })
    }

    /// Attempts admission of an actual generation-qualified capture delivery.
    /// No file I/O or event payload allocation occurs on the submission thread.
    pub fn try_submit(&mut self, delivery: CaptureBatch) -> Result<(), Mdf4SubmitError> {
        if delivery.generation != self.generation {
            return Err(Mdf4SubmitError::StaleGeneration);
        }
        self.recorder
            .try_submit(delivery.batch)
            .map_err(Mdf4SubmitError::Recorder)
    }

    /// Reports known upstream loss before input is fenced.
    pub fn report_upstream_loss(&mut self, count: u64) -> bool {
        self.recorder.report_upstream_loss(count)
    }

    /// Nonblocking recorder health.
    #[must_use]
    pub fn status(&self) -> RecordingStatus {
        self.recorder.status()
    }

    /// Most recent acknowledged format counters. During a write they may lag
    /// the actual file length; a failed batch may have written a prefix.
    #[must_use]
    pub fn progress(&self) -> Mdf4Progress {
        *self.progress.lock().expect("MDF4 progress")
    }

    /// Path retaining incomplete or not-yet-published output.
    #[must_use]
    pub fn pending_path(&self) -> &Path {
        &self.pending
    }

    /// Desired published file path.
    #[must_use]
    pub fn destination(&self) -> &Path {
        &self.destination
    }

    /// Requests asynchronous drain after the owner has fenced upstream input.
    pub fn request_finish(&mut self) {
        self.recorder.request_finish();
    }

    /// Waits for the worker within the given stop budget. Timeout is sticky.
    pub fn finish(&mut self, timeout: Duration) -> RecordingStatus {
        self.recorder.finish(timeout)
    }

    /// Publishes a synced finalized file only after the recorder is complete.
    /// Requires same-directory hard links, does not overwrite existing output,
    /// and is idempotent on this owner. Directory durability is not guaranteed.
    /// A timeout or failed recording can never be promoted by late worker exit.
    pub fn publish_completion(&mut self) -> io::Result<()> {
        if self.published {
            return Ok(());
        }
        let status = self.status();
        let progress = self.progress();
        if status.phase != RecordingPhase::Complete
            || !status.worker_exited
            || status.accepted_events != status.written_events
            || progress
                .recorded_events
                .checked_add(progress.filtered_events)
                != Some(status.written_events)
        {
            return Err(io::Error::other("MDF4 recording is not complete"));
        }
        fs::hard_link(&self.pending, &self.destination)?;
        self.published = true;
        let _ = fs::remove_file(&self.pending);
        Ok(())
    }
}
