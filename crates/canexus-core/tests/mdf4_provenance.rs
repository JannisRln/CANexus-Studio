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
            provenance::{
                salvage_companion, ProvenanceReader, SalvageEnd, PROVENANCE_BUFFER_BYTES,
            },
            rolling::{RollingMdf4Config, RollingMdf4Recorder},
            Mdf4RecordingConfig, Mdf4Route, MDF4_RECORDING_BUFFER_BYTES,
        },
        pcapng::rolling::{CanRecordingFilter, RolloverPolicy},
        reader::CancelToken,
        replay::FrameSource,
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
    let provenance = ProvenanceReader::open(&directory, inventory.sealed_frames).unwrap();
    let companion = directory.join("mdf4-provenance.cnxp");
    let companion_bytes = fs::read(&companion).unwrap();
    // An interrupted run whose companion lost its last record.
    let interrupted = root.0.join("interrupted");
    fs::create_dir(&interrupted).unwrap();
    for entry in fs::read_dir(&directory).unwrap() {
        let path = entry.unwrap().path();
        fs::copy(&path, interrupted.join(path.file_name().unwrap())).unwrap();
    }
    fs::remove_file(interrupted.join("mdf4-recording.complete")).unwrap();
    fs::remove_file(interrupted.join("mdf4-provenance.cnxp")).unwrap();
    fs::write(
        interrupted.join("mdf4-provenance.cnxp.partial"),
        &companion_bytes[..companion_bytes.len() - 1],
    )
    .unwrap();
    let cancel = CancelToken::new();
    let index = RunIndex::build_unfinished(&interrupted, IndexConfig::default(), &cancel).unwrap();
    let mut reader = std::sync::Arc::new(index).cursor(cancel);
    let mut originals = Vec::new();
    while let Some(frame) = FrameSource::next_frame(&mut reader).unwrap() {
        originals.push(frame.original_provenance.map(|original| original.id));
    }
    let mut recorded: Vec<_> = expected.iter().map(|event| Some(event.id)).collect();
    *recorded.last_mut().unwrap() = None;
    assert_eq!(originals, recorded);
    let truncated = root.0.join("truncated.cnxp");
    let truncated_destination = root.0.join("prefix.salvaged.cnxp");
    let mut truncated_bytes = companion_bytes.clone();
    truncated_bytes.push(0xaa);
    fs::write(&truncated, &truncated_bytes).unwrap();
    let salvaged =
        salvage_companion(&truncated, &truncated_destination, &CancelToken::new()).unwrap();
    assert_eq!(salvaged.records, inventory.sealed_frames);
    assert_eq!(salvaged.end, SalvageEnd::TruncatedRecord);
    assert_eq!(fs::read(&truncated).unwrap(), truncated_bytes);
    let artifact = fs::read(&truncated_destination).unwrap();
    assert_eq!(&artifact[..8], b"CNXMPS01");
    assert_eq!(artifact.len() as u64, salvaged.valid_bytes);
    let artifact_directory = root.0.join("salvage-artifact");
    fs::create_dir(&artifact_directory).unwrap();
    fs::copy(
        &truncated_destination,
        artifact_directory.join("mdf4-provenance.cnxp"),
    )
    .unwrap();
    assert!(ProvenanceReader::open(&artifact_directory, salvaged.records).is_err());
    assert_eq!(
        salvage_companion(&truncated, &truncated_destination, &CancelToken::new())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    #[cfg(unix)]
    {
        let linked_source = root.0.join("linked.cnxp");
        std::os::unix::fs::symlink(&truncated, &linked_source).unwrap();
        assert_eq!(
            salvage_companion(
                &linked_source,
                &root.0.join("linked.salvaged.cnxp"),
                &CancelToken::new()
            )
            .unwrap_err()
            .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    let record_start = 12 + u32::from_le_bytes(companion_bytes[8..12].try_into().unwrap()) as usize;
    let corrupt = root.0.join("corrupt.cnxp");
    let corrupt_destination = root.0.join("corrupt-prefix.salvaged.cnxp");
    let mut corrupt_bytes = companion_bytes.clone();
    corrupt_bytes[record_start + 32..record_start + 36].copy_from_slice(&u32::MAX.to_le_bytes());
    fs::write(&corrupt, &corrupt_bytes).unwrap();
    let salvaged = salvage_companion(&corrupt, &corrupt_destination, &CancelToken::new()).unwrap();
    assert_eq!(salvaged.records, 1);
    assert_eq!(salvaged.end, SalvageEnd::InvalidRecord);

    let cancelled = root.0.join("cancelled.salvaged.cnxp");
    let cancel = CancelToken::new();
    cancel.cancel();
    assert_eq!(
        salvage_companion(&companion, &cancelled, &cancel)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Interrupted
    );
    assert!(!cancelled.exists());

    let event_time = EventTimestamp::new(
        12,
        domain,
        resolution,
        TimestampOrigin::Hardware,
        TimestampQuality::Uncorrelated,
    );
    let mapped = provenance
        .correlate_timestamp(source, channel, event_time)
        .unwrap();
    assert_eq!(mapped.reference().domain, reference.domain);
    assert_eq!(mapped.bounds_ns(), (218, 232));
    assert_eq!(
        provenance
            .correlate_timestamp(SourceId::new(999), channel, event_time)
            .unwrap_err(),
        canexus_core::time::correlation::CorrelationError::SourceMismatch
    );
    let outside = EventTimestamp::new(
        101,
        domain,
        resolution,
        TimestampOrigin::Hardware,
        TimestampQuality::Synchronized,
    );
    assert_eq!(
        provenance
            .correlate_timestamp(source, channel, outside)
            .unwrap_err(),
        canexus_core::time::correlation::CorrelationError::OutsideValidity
    );
    let discontinuous = EventTimestamp::new(
        12,
        domain,
        resolution,
        TimestampOrigin::Hardware,
        TimestampQuality::Discontinuous,
    );
    assert_eq!(
        provenance
            .correlate_timestamp(source, channel, discontinuous)
            .unwrap_err(),
        canexus_core::time::correlation::CorrelationError::Discontinuous
    );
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
    let mut replay = index.cursor(cancel.clone());
    let replayed = FrameSource::next_frame(&mut replay).unwrap().unwrap();
    assert_eq!(
        replayed.original_provenance.unwrap().id,
        expected[0].id,
        "the replay FrameSource must retain indexed provenance"
    );
    fs::remove_file(directory.join("mdf4-provenance.cnxp")).unwrap();
    assert_ne!(
        inspect_run(&directory, &AtomicBool::new(false))
            .unwrap()
            .state,
        RunState::Committed
    );
    assert!(RunIndex::build(&directory, config, &cancel).is_err());
    session.stop();
}
