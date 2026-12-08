//! Provenance integration across native rolling segments, filters, index
//! seeks and backward compatibility. The native MDF4 files are unchanged.

use std::{fs, path::PathBuf, sync::atomic::AtomicBool, time::Duration};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    recording::{
        mdf4::{
            index::{IndexConfig, RunIndex},
            inventory::{inspect_run, RunState},
            provenance::PROVENANCE_BUFFER_BYTES,
            rolling::{RollingMdf4Config, RollingMdf4Recorder},
            Mdf4RecordingConfig, Mdf4Route, MDF4_RECORDING_BUFFER_BYTES,
        },
        pcapng::rolling::{CanRecordingFilter, RolloverPolicy},
        reader::CancelToken,
        RecordingPhase,
    },
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{
        correlation::ClockCalibration, ClockDomainId, EventTimestamp, TimestampOrigin,
        TimestampQuality, TimestampResolution,
    },
    SourceId,
};

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn original_metadata_survives_filter_rollover_index_cache_and_seek() {
    let root =
        Temp(std::env::temp_dir().join(format!("canexus-provenance-test-{}", std::process::id())));
    fs::create_dir(&root.0).unwrap();
    let directory = root.0.join("run");
    let source = SourceId::new(1 << 40);
    let domain = ClockDomainId::new(1 << 41);
    let channel = ChannelId::new(17);
    let output = ChannelId::new(3);
    let resolution = TimestampResolution::new(125, 2).unwrap();
    let ingest = IngestConfig::new(1, 4, 1).unwrap();
    let budget = BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(ingest).unwrap() * 8);
    let wait = Duration::from_secs(10);
    let session = CaptureSession::start(
        SessionConfig {
            ingest,
            flush_after: Duration::from_millis(1),
            stop_grace: wait,
            clock: FlushClock::Manual,
        },
        budget,
        &[source],
    )
    .unwrap();
    let input = session.input();
    let generation = input.generation();
    let reference = generation.clock_epoch(ClockDomainId::new(42));
    let receiver = session.subscribe(source, 4).unwrap();
    let writer_budget = BatchBudget::new(MDF4_RECORDING_BUFFER_BYTES + PROVENANCE_BUFFER_BYTES);
    let mut recorder = RollingMdf4Recorder::start_with_provenance(RollingMdf4Config {
        recording: Mdf4RecordingConfig {
            destination: directory.clone(),
            generation,
            reference,
            routes: vec![Mdf4Route {
                source,
                channel,
                output_channel: output,
                calibration: ClockCalibration {
                    source: generation.clock_epoch(domain),
                    source_resolution: resolution,
                    reference,
                    anchor_tick: 10,
                    anchor_ns: 100,
                    rate: resolution,
                    valid_ticks: 10..=100,
                    uncertainty_ns: 7,
                },
            }],
            filter: CanRecordingFilter {
                direction: Some(EventDirection::Rx),
                ..CanRecordingFilter::default()
            },
            buffer_budget: writer_budget.clone(),
            queue_batches: 4,
            max_events_per_batch: 1,
        },
        rollover: RolloverPolicy {
            max_bytes: None,
            max_duration: Some(Duration::from_nanos(1)),
        },
    })
    .unwrap();
    let mut expected = Vec::new();
    for n in 0..8 {
        let event = Observed {
            id: RawEventId {
                source,
                sequence: n,
            },
            channel,
            timestamp: EventTimestamp::new(
                10 + n,
                domain,
                resolution,
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: if n % 2 == 0 {
                EventDirection::Rx
            } else {
                EventDirection::Tx
            },
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                1,
                &[n as u8],
            )
            .unwrap(),
        };
        input.submit(generation, event).unwrap();
        recorder
            .try_submit(receiver.recv_timeout(wait).unwrap())
            .unwrap();
        if event.direction == EventDirection::Rx {
            expected.push(event);
        }
        let deadline = std::time::Instant::now() + wait;
        while recorder.status().written_events < n + 1 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(recorder.finish(wait).phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    assert_eq!(writer_budget.live_bytes(), 0);
    assert_eq!(
        writer_budget.peak_bytes(),
        MDF4_RECORDING_BUFFER_BYTES + PROVENANCE_BUFFER_BYTES
    );
    let inventory = inspect_run(&directory, &AtomicBool::new(false)).unwrap();
    assert_eq!(inventory.state, RunState::Committed);
    assert!(inventory.marker.unwrap().provenance);
    assert_eq!(inventory.sealed_frames, 4);
    assert!(inventory.sealed_segments > 1);
    let cancel = CancelToken::new();
    let cache = root.0.join("run.cnxmfi");
    let config = IndexConfig {
        stride: 1,
        ..IndexConfig::default()
    };
    let index = RunIndex::build(&directory, config, &cancel).unwrap();
    index.save(&cache, &cancel).unwrap();
    let index = std::sync::Arc::new(RunIndex::load(&directory, &cache, config, &cancel).unwrap());
    let mut reader = index.cursor(cancel.clone());
    for ordinal in [3, 0, 2, 1] {
        reader.seek_ordinal(ordinal).unwrap();
        let row = reader.read_next().unwrap().unwrap();
        let original = row.provenance.unwrap();
        let expected = expected[ordinal as usize];
        assert_eq!(original.id, expected.id);
        assert_eq!(original.channel, expected.channel);
        assert_eq!(original.timestamp, expected.timestamp);
        assert_eq!(row.frame.observed.value, expected.value);
        assert_eq!(row.frame.observed.channel, output);
        let ns = 100 + i128::from(expected.id.sequence) * 125 / 2;
        assert_eq!(original.reference_bounds_ns, (ns - 7, ns + 7));
    }
    drop(reader);
    let provenance = directory.join("mdf4-provenance.cnxp");
    fs::remove_file(provenance).unwrap();
    assert_ne!(
        inspect_run(&directory, &AtomicBool::new(false))
            .unwrap()
            .state,
        RunState::Committed
    );
    assert!(RunIndex::build(&directory, config, &cancel).is_err());
    session.stop();
}
