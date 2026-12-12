//! Independent CAN recording selection, segment rollover and completion.
//!
//! The existing recorder owns the worker and queue. Rollover is performed
//! only by that worker; submission never performs filesystem operations.

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed},
    ingest::{BatchBudget, SharedBatch},
    recording::{Recorder, RecordingPhase, RecordingStatus, RecordingWriter, SubmitError},
    SourceId,
};

use super::{invalid_input, PcapNgFile, PcapNgInterface, PcapNgWriter};

/// Independent recording selection. All specified predicates must match.
/// The default selects every frame; no Trace or display state is consulted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CanRecordingFilter {
    /// Source identity.
    pub source: Option<SourceId>,
    /// Logical channel.
    pub channel: Option<ChannelId>,
    /// Exact arbitration ID, including standard/extended representation.
    pub id: Option<CanId>,
    /// Classic or FD.
    pub format: Option<CanFormat>,
    /// Receive or transmit.
    pub direction: Option<EventDirection>,
}

impl CanRecordingFilter {
    /// Tests the immutable observation without allocation.
    #[must_use]
    pub fn matches(self, event: &Observed<CanFrame>) -> bool {
        self.source.is_none_or(|value| value == event.id.source)
            && self.channel.is_none_or(|value| value == event.channel)
            && self.id.is_none_or(|value| value == event.value.id())
            && self
                .format
                .is_none_or(|value| value == event.value.flags().format)
            && self.direction.is_none_or(|value| value == event.direction)
    }
}

/// Rollover policy for independently readable PCAPNG segments.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RolloverPolicy {
    /// Hard file size limit including headers and metadata; zero is invalid.
    /// If one selected packet cannot fit with its headers, recording fails.
    pub max_bytes: Option<u64>,
    /// Monotonic writer elapsed time from opening the segment. Rollover
    /// occurs before the next selected frame, not while the stream is idle.
    pub max_duration: Option<Duration>,
}

/// Settings for one explicit, independently selected recording run.
pub struct RollingConfig {
    /// New directory, which must not already exist. Its parent must exist.
    pub directory: PathBuf,
    /// Fixed source/channel interface and timestamp mappings.
    pub interfaces: Vec<PcapNgInterface>,
    /// Independent recording filter.
    pub filter: CanRecordingFilter,
    /// Segment size and age limits.
    pub rollover: RolloverPolicy,
    /// Caller-supplied recorder memory budget for encoder and file buffers.
    pub buffer_budget: BatchBudget,
    /// Maximum queued shared batches, excluding one in flight.
    pub queue_batches: usize,
    /// Maximum observations in a submitted batch.
    pub max_events_per_batch: usize,
}

/// Bounded counters, independent of the number of segments on disk.
///
/// Encoded events have reached the writer buffer, not necessarily durable
/// storage. Filtered events are intentional exclusions, not loss. Sealed
/// segments have completed file sync and publication; they do not prove that
/// the entire recording completed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SegmentStatus {
    /// Observations encoded successfully, including the active segment.
    pub encoded_events: u64,
    /// Observations intentionally excluded by the recording filter.
    pub filtered_events: u64,
    /// Number of successfully published segments.
    pub sealed_segments: u64,
    /// Events in published segments only.
    pub sealed_events: u64,
    /// Encoded bytes in published segments only, including headers.
    pub sealed_bytes: u64,
    /// Encoded bytes in the pending segment, including incomplete output.
    pub active_bytes: u64,
}

struct Segment {
    writer: PcapNgWriter<PcapNgFile>,
    pending: PathBuf,
    final_path: PathBuf,
    opened: Instant,
    header_bytes: u64,
    events: u64,
}

struct RollingWriter {
    directory: PathBuf,
    interfaces: Vec<PcapNgInterface>,
    filter: CanRecordingFilter,
    policy: RolloverPolicy,
    budget: BatchBudget,
    segment: Option<Segment>,
    stats: SegmentStatus,
    shared_stats: Arc<Mutex<SegmentStatus>>,
    failed: bool,
    finalized: bool,
}

impl RollingWriter {
    fn publish_stats(&self) {
        *self.shared_stats.lock().expect("segment status") = self.stats;
    }

    fn open_segment(&mut self, now: Instant) -> io::Result<()> {
        let index = self
            .stats
            .sealed_segments
            .checked_add(1)
            .ok_or_else(|| io::Error::other("segment index overflow"))?;
        let name = format!("segment-{index:020}.pcapng");
        let pending = self.directory.join(format!("{name}.partial"));
        let final_path = self.directory.join(name);
        let writer = PcapNgWriter::create_new_budgeted(&pending, &self.interfaces, &self.budget)?;
        let header_bytes = writer.bytes_written;
        self.stats.active_bytes = header_bytes;
        self.segment = Some(Segment {
            writer,
            pending,
            final_path,
            opened: now,
            header_bytes,
            events: 0,
        });
        Ok(())
    }

    fn seal_segment(&mut self) -> io::Result<()> {
        let Some(mut segment) = self.segment.take() else {
            return Ok(());
        };
        segment.writer.finalize()?;
        let bytes = segment.writer.bytes_written;
        drop(segment.writer);
        // Same-directory hard link is atomic and never replaces an existing
        // destination. Unsupported filesystems fail closed; no unsafe
        // check-then-rename fallback is used.
        fs::hard_link(&segment.pending, &segment.final_path)?;
        self.stats.sealed_segments += 1;
        self.stats.sealed_events += segment.events;
        self.stats.sealed_bytes = self.stats.sealed_bytes.saturating_add(bytes);
        self.stats.active_bytes = 0;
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
                self.stats.filtered_events = self.stats.filtered_events.saturating_add(1);
                continue;
            }
            let time = now();
            if self.segment.is_none() {
                self.open_segment(time)?;
            }
            let segment = self.segment.as_mut().expect("open segment");
            segment.writer.prepare_observation(event)?;
            let packet_bytes = segment.writer.block.len() as u64;
            let single_size = segment
                .header_bytes
                .checked_add(packet_bytes)
                .ok_or_else(|| io::Error::other("segment size overflow"))?;
            if self
                .policy
                .max_bytes
                .is_some_and(|limit| single_size > limit)
            {
                return Err(invalid_input("packet and headers exceed segment limit"));
            }
            let next_size = segment
                .writer
                .bytes_written
                .checked_add(packet_bytes)
                .ok_or_else(|| io::Error::other("segment size overflow"))?;
            let rollover = segment.events != 0
                && (self.policy.max_bytes.is_some_and(|limit| next_size > limit)
                    || self.policy.max_duration.is_some_and(|limit| {
                        time.saturating_duration_since(segment.opened) >= limit
                    }));
            if rollover {
                self.seal_segment()?;
                self.open_segment(now())?;
                self.segment
                    .as_mut()
                    .expect("open segment")
                    .writer
                    .prepare_observation(event)?;
            }
            let segment = self.segment.as_mut().expect("open segment");
            segment.writer.write_prepared()?;
            segment.events += 1;
            self.stats.encoded_events = self.stats.encoded_events.saturating_add(1);
            self.stats.active_bytes = segment.writer.bytes_written;
        }
        if let Some(segment) = &mut self.segment {
            segment.writer.output.flush()?;
        }
        Ok(())
    }

    fn ensure_writable(&self) -> io::Result<()> {
        if self.failed || self.finalized {
            return Err(io::Error::other("rolling recorder is closed"));
        }
        Ok(())
    }
}

impl RecordingWriter<CanFrame> for RollingWriter {
    fn write_batch(&mut self, batch: &SharedBatch<CanFrame>) -> io::Result<()> {
        self.ensure_writable()?;
        let result = self.process(batch, Instant::now);
        self.failed = result.is_err();
        self.publish_stats();
        result
    }

    fn finalize(&mut self) -> io::Result<()> {
        self.ensure_writable()?;
        let result = self.seal_segment();
        self.failed = result.is_err();
        self.finalized = result.is_ok();
        self.publish_stats();
        result
    }
}

/// Explicit recording owner for a selected PCAPNG directory.
///
/// The capture/routing owner still controls session generation, subscription,
/// detach/drain and upstream-loss reporting. This handle cannot infer gaps.
/// A new run never overwrites an existing directory or segment.
pub struct RollingRecorder {
    recorder: Recorder<CanFrame>,
    directory: PathBuf,
    stats: Arc<Mutex<SegmentStatus>>,
    completion_published: bool,
}

impl RollingRecorder {
    /// Starts a writer worker. Directory creation happens on the caller's
    /// control thread; this must not be invoked from a capture hot path.
    /// No segment is opened until a selected observation is received.
    pub fn start(config: RollingConfig) -> io::Result<Self> {
        let headers = PcapNgWriter::new(io::sink(), &config.interfaces)?.bytes_written;
        if config
            .rollover
            .max_bytes
            .is_some_and(|limit| limit < headers)
            || config.rollover.max_duration == Some(Duration::ZERO)
            || config.queue_batches == 0
            || config.max_events_per_batch == 0
            || config
                .queue_batches
                .checked_add(1)
                .and_then(|batches| batches.checked_mul(config.max_events_per_batch))
                .is_none()
        {
            return Err(invalid_input("invalid recording limits"));
        }
        fs::create_dir(&config.directory)?;
        let stats = Arc::new(Mutex::new(SegmentStatus::default()));
        let writer = RollingWriter {
            directory: config.directory.clone(),
            interfaces: config.interfaces,
            filter: config.filter,
            policy: config.rollover,
            budget: config.buffer_budget,
            segment: None,
            stats: SegmentStatus::default(),
            shared_stats: Arc::clone(&stats),
            failed: false,
            finalized: false,
        };
        let recorder = Recorder::start(writer, config.queue_batches, config.max_events_per_batch)?;
        Ok(Self {
            recorder,
            directory: config.directory,
            stats,
            completion_published: false,
        })
    }

    /// The explicitly selected output directory.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Attempts admission of the original shared batch without disk I/O.
    pub fn try_submit(&mut self, batch: SharedBatch<CanFrame>) -> Result<(), SubmitError> {
        self.recorder.try_submit(batch)
    }

    /// Reports known upstream loss before fencing input.
    /// Loss is conservative even if a recording filter is active.
    pub fn report_upstream_loss(&mut self, count: u64) -> bool {
        self.recorder.report_upstream_loss(count)
    }

    /// Input queue status. Written events here count processed input,
    /// including intentional filter exclusions; use segment_status for output.
    #[must_use]
    pub fn status(&self) -> RecordingStatus {
        self.recorder.status()
    }

    /// Samples the writer's pending-batch queue and status without file I/O.
    #[must_use]
    pub fn status_with_queue(&self) -> (RecordingStatus, crate::recording::QueueOccupancy) {
        self.recorder.status_with_queue()
    }

    /// Output counters; sampled independently from input queue status.
    #[must_use]
    pub fn segment_status(&self) -> SegmentStatus {
        *self.stats.lock().expect("segment status")
    }

    /// Fences submissions and requests asynchronous drain.
    /// The routing owner must fence upstream and report loss first.
    pub fn request_finish(&mut self) {
        self.recorder.request_finish();
    }

    /// Waits at most the specified interval for the recorder worker.
    /// No completion marker is written here; a timeout remains incomplete.
    pub fn finish(&mut self, timeout: Duration) -> RecordingStatus {
        self.recorder.finish(timeout)
    }

    /// Publishes a run-level completion marker only after successful worker
    /// exit. This is explicit filesystem I/O on the control thread, not
    /// part of the bounded drain timeout. An absent marker means incomplete
    /// or not yet committed, even if some individual segments are sealed.
    ///
    /// The directory and segment files are not an authentication mechanism;
    /// concurrent external mutation is not supported. File data is synced,
    /// but directory-entry durability after power loss is not guaranteed.
    pub fn publish_completion(&mut self) -> io::Result<()> {
        if self.completion_published {
            return Ok(());
        }
        let status = self.recorder.status();
        let segments = self.segment_status();
        if status.phase != RecordingPhase::Complete
            || !status.worker_exited
            || status.accepted_events != status.written_events
            || segments.encoded_events != segments.sealed_events
            || segments.sealed_events.checked_add(segments.filtered_events)
                != Some(status.accepted_events)
            || segments.active_bytes != 0
        {
            return Err(io::Error::other("recording has not completed successfully"));
        }
        let bus_events = crate::recording::bus_events::companion_count(&self.directory)?;
        let pending = self.directory.join("recording.complete.partial");
        let marker = self.directory.join("recording.complete");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        let version = if bus_events.is_some() {
            "canexus-recording-v2"
        } else {
            "canexus-recording-v1"
        };
        writeln!(
            file,
            "{version}\nsegments={}\nrecorded={}\nfiltered={}\nbytes={}",
            segments.sealed_segments,
            segments.sealed_events,
            segments.filtered_events,
            segments.sealed_bytes
        )?;
        if let Some(count) = bus_events {
            writeln!(file, "bus_events={count}")?;
        }
        file.sync_all()?;
        drop(file);
        fs::hard_link(&pending, marker)?;
        self.completion_published = true;
        // Publication already succeeded; the duplicate pending link is
        // harmless if external deletion permissions changed in the meantime.
        let _ = fs::remove_file(pending);
        Ok(())
    }
}
