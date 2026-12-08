//! Test-only helpers: deterministic frames recorded through the real PCAPNG writer.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::pcapng::{
        rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
        PcapNgClock, PcapNgInterface,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

pub(crate) const ANCHOR: u64 = 1_700_000_000_000_000_000;
/// Frame `i` is one millisecond after frame `i - 1`.
pub(crate) const STEP_NS: u64 = 1_000_000;
const SOURCE: SourceId = SourceId::new(1);
const DOMAIN: ClockDomainId = ClockDomainId::new(1);
const WAIT: Duration = Duration::from_secs(5);

fn resolution() -> TimestampResolution {
    TimestampResolution::new(1_000_000, 1).unwrap()
}

pub(crate) fn frame(i: u64) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence: i,
        },
        channel: ChannelId::new((i % 2) as u32),
        timestamp: EventTimestamp::new(
            i,
            DOMAIN,
            resolution(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x100 + (i % 0x100) as u16).unwrap(),
            CanFrameFlags::CLASSIC,
            3,
            &[i as u8, 2, 3],
        )
        .unwrap(),
    }
}

fn batch(events: &[Observed<CanFrame>]) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(events.len(), 1, 1).unwrap();
    let budget = BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config).unwrap());
    let mut ingest = BoundedIngest::with_budget(SOURCE, config, budget).unwrap();
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for &event in events {
        ingest.push(event).unwrap();
    }
    receiver.recv_timeout(WAIT).unwrap()
}

/// Records frames `0..count` into a new segment set below `parent`; returns
/// the set directory. `max_bytes` forces rollover.
pub(crate) fn record(parent: &Path, count: u64, max_bytes: u64) -> PathBuf {
    let directory = parent.join("set");
    let clock = PcapNgClock {
        domain: DOMAIN,
        resolution: resolution(),
        anchor_ticks: 0,
        anchor_unix_ns: ANCHOR,
    };
    let mut recorder = RollingRecorder::start(RollingConfig {
        directory: directory.clone(),
        interfaces: [0, 1]
            .map(|channel| PcapNgInterface {
                source: SOURCE,
                channel: ChannelId::new(channel),
                clock,
            })
            .to_vec(),
        filter: CanRecordingFilter::default(),
        rollover: RolloverPolicy {
            max_bytes: Some(max_bytes),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(64 * 1024 + 512),
        queue_batches: 64,
        max_events_per_batch: 8,
    })
    .unwrap();
    let all: Vec<_> = (0..count).map(frame).collect();
    for chunk in all.chunks(8) {
        // Retry while the bounded queue is full would fail the recording, so
        // pace submissions by waiting for the writer to catch up.
        loop {
            let status = recorder.status();
            if status.accepted_events - status.written_events < 32 {
                break;
            }
            std::thread::yield_now();
        }
        recorder.try_submit(batch(chunk)).unwrap();
    }
    let status = recorder.finish(WAIT);
    assert_eq!(status.written_events, count);
    recorder.publish_completion().unwrap();
    directory
}

/// Path of the first sealed segment.
pub(crate) fn first_segment(directory: &Path) -> PathBuf {
    let mut names: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pcapng"))
        .collect();
    names.sort();
    names.remove(0)
}
