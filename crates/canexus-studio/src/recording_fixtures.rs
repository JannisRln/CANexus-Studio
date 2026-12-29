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
    let all: Vec<_> = (0..count).map(frame).collect();
    record_frames(parent, &all, max_bytes)
}

/// Records `all` (source 1, channels 0 and 1) into a new segment set below
/// `parent`; returns the set directory.
pub(crate) fn record_frames(parent: &Path, all: &[Observed<CanFrame>], max_bytes: u64) -> PathBuf {
    let count = all.len() as u64;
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

/// A dynamic DAQ decode context for slave 0x601 on source 1, channel 1:
/// ODT PID 4 carries one u16 little-endian field (0.5 x + 10, "rpm").
pub(crate) fn xcp_context(
    from_sequence: u64,
) -> canexus_core::measurement::xcp_replay::XcpDaqDecodeContext {
    let binding = serde_json::json!({
        "artifact": "firmware", "ecu": "ecu1", "channel": 1,
        "master": 0x600, "slave": 0x601, "extended": false,
        "root": "speed", "unit": "main.c", "scope": []
    });
    serde_json::from_value(serde_json::json!({
        "version": canexus_core::measurement::xcp_replay::CONTEXT_VERSION,
        "source": 1, "channel": 1, "master": 0x600, "slave": 0x601,
        "extended": false, "byte_order": "little", "from_sequence": from_sequence, "timestamp": null,
        "lists": [{"list": 0, "event": 2, "first_pid": 4, "timestamped": false,
                   "odts": [[{"signal": 1, "scalar": "u16", "byte_order": "little",
                              "conversion": {"kind": "linear", "scale": 0.5,
                                             "offset": 10.0}}]]}],
        "signals": [{"binding": binding, "unit": "rpm"}],
        "build_identity": null
    }))
    .unwrap()
}
