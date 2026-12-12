//! Native MDF4 segmented recording. Every sealed segment is independently
//! readable and uses the same calibrated reference axis.

use std::{io::Write, time::Instant};

use super::*;
use crate::recording::pcapng::rolling::RolloverPolicy;

/// Configuration for a new segmented recording directory.
pub struct RollingMdf4Config {
    /// Common recorder configuration. Destination names a new directory,
    /// not a file. All segments use its routes, clock reference and filter.
    pub recording: Mdf4RecordingConfig,
    /// Strict size cap including the native MDF4 header and/or maximum
    /// writer-monotonic segment age. Age is evaluated on selected frames.
    pub rollover: RolloverPolicy,
}

/// Rolling output counters. Sealed bytes are synced and published; active
/// bytes include encoder staging. None imply whole-run completion.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RollingMdf4Progress {
    /// Successfully encoded selected records, including the active segment.
    pub recorded_events: u64,
    /// Deliberate filter exclusions.
    pub filtered_events: u64,
    /// Number of synced and published files.
    pub sealed_segments: u64,
    /// Number of records in sealed files.
    pub sealed_events: u64,
    /// Total bytes in sealed files.
    pub sealed_bytes: u64,
    /// Encoded length of the current pending segment.
    pub active_bytes: u64,
    /// Last successfully flushed size of the active segment.
    pub active_flushed_bytes: u64,
}

struct Segment {
    writer: Mdf4Writer<File>,
    pending: PathBuf,
    final_path: PathBuf,
    opened: Instant,
    events: u64,
    bytes: u64,
}

struct RollingWriter {
    directory: PathBuf,
    routes: Routes,
    reference: ClockEpoch,
    filter: CanRecordingFilter,
    policy: RolloverPolicy,
    header: u64,
    segment: Option<Segment>,
    provenance: Option<provenance::ProvenanceWriter>,
    stats: RollingMdf4Progress,
    progress: Arc<Mutex<RollingMdf4Progress>>,
    _reservation: MemoryReservation,
}

fn add(a: u64, b: u64) -> io::Result<u64> {
    a.checked_add(b)
        .ok_or_else(|| io::Error::other("MDF4 rolling counter overflow"))
}

impl RollingWriter {
    fn publish_stats(&self) {
        *self.progress.lock().expect("MDF4 rolling progress") = self.stats;
    }

    fn open_segment(&mut self, now: Instant) -> io::Result<()> {
        let index = add(self.stats.sealed_segments, 1)?;
        let name = format!("segment-{index:020}.mf4");
        let pending = self.directory.join(format!("{name}.partial"));
        let final_path = self.directory.join(name);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let writer = Mdf4Writer::new(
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
        self.stats.active_bytes = self.header;
        self.stats.active_flushed_bytes = self.header;
        self.segment = Some(Segment {
            writer,
            pending,
            final_path,
            opened: now,
            events: 0,
            bytes: self.header,
        });
        Ok(())
    }

    fn seal(&mut self) -> io::Result<()> {
        let Some(segment) = self.segment.take() else {
            return Ok(());
        };
        let segments = add(self.stats.sealed_segments, 1)?;
        let events = add(self.stats.sealed_events, segment.events)?;
        let bytes = add(self.stats.sealed_bytes, segment.bytes)?;
        let file = segment.writer.finish()?;
        file.sync_all()?;
        if file.metadata()?.len() != segment.bytes {
            return Err(io::Error::other("MDF4 segment length mismatch"));
        }
        drop(file);
        fs::hard_link(&segment.pending, &segment.final_path)?;
        self.stats.sealed_segments = segments;
        self.stats.sealed_events = events;
        self.stats.sealed_bytes = bytes;
        self.stats.active_bytes = 0;
        self.stats.active_flushed_bytes = 0;
        self.publish_stats();
        fs::remove_file(segment.pending)
    }

    fn process(
        &mut self,
        batch: &SharedBatch<CanFrame>,
        mut now: impl FnMut() -> Instant,
    ) -> io::Result<()> {
        for event in batch.events() {
            if !self.filter.matches(event) {
                self.stats.filtered_events = add(self.stats.filtered_events, 1)?;
                continue;
            }
            let mapped = map_event(&self.routes, self.reference, event)?;
            let record = Mdf4Writer::<File>::recording_record_bytes(&mapped.value);
            let minimum = add(self.header, record)?;
            if self.policy.max_bytes.is_some_and(|limit| minimum > limit) {
                return Err(invalid_input("MDF4 record and header exceed segment limit"));
            }
            let time = now();
            if let Some(segment) = &self.segment {
                let next = add(segment.bytes, record)?;
                if self.policy.max_bytes.is_some_and(|limit| next > limit)
                    || self.policy.max_duration.is_some_and(|limit| {
                        time.saturating_duration_since(segment.opened) >= limit
                    })
                {
                    self.seal()?;
                }
            }
            if self.segment.is_none() {
                self.open_segment(now())?;
            }
            let segment = self.segment.as_mut().expect("open MDF4 segment");
            let next = add(segment.bytes, record)?;
            let events = add(segment.events, 1)?;
            let recorded = add(self.stats.recorded_events, 1)?;
            segment.writer.write_frame(&mapped)?;
            if let Some(provenance) = &mut self.provenance {
                provenance.write(event, &mapped)?;
            }
            segment.events = events;
            segment.bytes = next;
            self.stats.recorded_events = recorded;
            self.stats.active_bytes = next;
        }
        if let Some(segment) = &mut self.segment {
            let bytes = segment.writer.flush_recording_batch()?;
            if bytes != segment.bytes {
                return Err(io::Error::other("MDF4 segment length mismatch"));
            }
            self.stats.active_flushed_bytes = bytes;
        }
        if let Some(provenance) = &mut self.provenance {
            provenance.flush()?;
        }
        Ok(())
    }
}

impl RecordingWriter<CanFrame> for RollingWriter {
    fn write_batch(&mut self, batch: &SharedBatch<CanFrame>) -> io::Result<()> {
        let result = self.process(batch, Instant::now);
        self.publish_stats();
        result
    }

    fn finalize(&mut self) -> io::Result<()> {
        let result = self.seal().and_then(|()| {
            if let Some(provenance) = self.provenance.take() {
                provenance.finish()?;
            }
            Ok(())
        });
        self.publish_stats();
        result
    }
}

/// Owner of one rolling MDF4 run. No intermediate PCAPNG is created.
/// The routing owner must fence upstream and report loss before stop.
/// Device resets within a generation require a new run.
pub struct RollingMdf4Recorder {
    recorder: Recorder<CanFrame>,
    generation: Generation,
    directory: PathBuf,
    progress: Arc<Mutex<RollingMdf4Progress>>,
    published: bool,
    has_provenance: bool,
}

impl RollingMdf4Recorder {
    /// Validates configuration and reserves one fixed encoder buffer before
    /// creating an exclusive run directory. Opens segments lazily, only on
    /// selected frames. The byte limit includes the native header.
    pub fn start(config: RollingMdf4Config) -> io::Result<Self> {
        Self::start_inner(config, false)
    }

    /// Starts a native MDF4 run with a lossless original-provenance companion.
    /// The caller must budget the extra fixed provenance writer buffer.
    pub fn start_with_provenance(config: RollingMdf4Config) -> io::Result<Self> {
        Self::start_inner(config, true)
    }

    fn start_inner(config: RollingMdf4Config, has_provenance: bool) -> io::Result<Self> {
        let c = config.recording;
        let routes = prepare(&c)?;
        let header = Mdf4Writer::<File>::recording_header_bytes();
        if config
            .rollover
            .max_bytes
            .is_some_and(|limit| limit <= header)
            || config
                .rollover
                .max_duration
                .is_some_and(|limit| limit.is_zero())
        {
            return Err(invalid_input("invalid MDF4 rollover limits"));
        }
        let reservation = c
            .buffer_budget
            .try_reserve_bytes(MDF4_RECORDING_BUFFER_BYTES)
            .ok_or_else(|| io::Error::other("MDF4 recording buffer budget exhausted"))?;
        fs::create_dir(&c.destination)?;
        let provenance = if has_provenance {
            Some(provenance::ProvenanceWriter::start(&c)?)
        } else {
            None
        };
        let progress = Arc::new(Mutex::new(RollingMdf4Progress::default()));
        let recorder = Recorder::start(
            RollingWriter {
                directory: c.destination.clone(),
                routes,
                reference: c.reference,
                filter: c.filter,
                policy: config.rollover,
                header,
                segment: None,
                provenance,
                stats: RollingMdf4Progress::default(),
                progress: Arc::clone(&progress),
                _reservation: reservation,
            },
            c.queue_batches,
            c.max_events_per_batch,
        )?;
        Ok(Self {
            recorder,
            generation: c.generation,
            directory: c.destination,
            progress,
            published: false,
            has_provenance,
        })
    }

    /// Attempts admission without disk I/O, rejecting stale generations.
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

    /// Nonblocking input queue health.
    #[must_use]
    pub fn status(&self) -> RecordingStatus {
        self.recorder.status()
    }

    /// Samples the writer's pending-batch queue and status without file I/O.
    #[must_use]
    pub fn status_with_queue(&self) -> (RecordingStatus, crate::recording::QueueOccupancy) {
        self.recorder.status_with_queue()
    }

    /// Nonblocking output counters. Sampled independently of queue health.
    #[must_use]
    pub fn progress(&self) -> RollingMdf4Progress {
        *self.progress.lock().expect("MDF4 rolling progress")
    }

    /// Run directory.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Fences submissions and requests asynchronous drain.
    pub fn request_finish(&mut self) {
        self.recorder.request_finish();
    }

    /// Waits at most the specified interval. A timeout is sticky.
    pub fn finish(&mut self, timeout: Duration) -> RecordingStatus {
        self.recorder.finish(timeout)
    }

    /// Explicitly publishes a format-specific completion marker after a
    /// successful worker exit. Sealed files alone never prove run completion.
    /// No replacement; requires same-directory hard links. Directory entry
    /// durability after power loss and concurrent mutation are unsupported.
    pub fn publish_completion(&mut self) -> io::Result<()> {
        if self.published {
            return Ok(());
        }
        let status = self.status();
        let stats = self.progress();
        if status.phase != RecordingPhase::Complete
            || !status.worker_exited
            || status.accepted_events != status.written_events
            || stats.recorded_events != stats.sealed_events
            || stats.sealed_events.checked_add(stats.filtered_events) != Some(status.written_events)
            || stats.active_bytes != 0
            || stats.active_flushed_bytes != 0
        {
            return Err(io::Error::other("MDF4 rolling recording is not complete"));
        }
        let pending = self.directory.join("mdf4-recording.complete.partial");
        let final_path = self.directory.join("mdf4-recording.complete");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let bus_events = crate::recording::bus_events::companion_count(&self.directory)?;
        let version = if bus_events.is_some() && self.has_provenance {
            "canexus-mdf4-recording-v3"
        } else if bus_events.is_some() {
            "canexus-mdf4-recording-v4"
        } else if self.has_provenance {
            "canexus-mdf4-recording-v2"
        } else {
            "canexus-mdf4-recording-v1"
        };
        if self.has_provenance {
            provenance::ProvenanceReader::open(&self.directory, stats.sealed_events)?;
        }
        writeln!(
            file,
            "{version}\nsegments={}\nrecorded={}\nfiltered={}\nbytes={}",
            stats.sealed_segments, stats.sealed_events, stats.filtered_events, stats.sealed_bytes
        )?;
        if let Some(count) = bus_events {
            writeln!(file, "bus_events={count}")?;
        }
        file.sync_all()?;
        drop(file);
        fs::hard_link(&pending, final_path)?;
        self.published = true;
        let _ = fs::remove_file(pending);
        Ok(())
    }
}
