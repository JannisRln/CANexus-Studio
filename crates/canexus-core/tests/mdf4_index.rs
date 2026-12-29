use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    interchange::{
        mdf4::{Mdf4TimeEncoding, Mdf4Writer, Mdf4WriterOptions},
        TimeOrigin,
    },
    recording::{
        mdf4::index::{load_or_build, IndexConfig, IndexError, IndexOrigin, RunIndex},
        reader::CancelToken,
        replay::{FrameSource, ReplayEngine, Speed},
        segments::SegmentIssue,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "canexus-mdf-index-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("temporary directory: {error}"),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn event(ordinal: u64, ticks: u64) -> Observed<CanFrame> {
    let (id, flags, dlc, payload) = match ordinal % 3 {
        0 => (
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            vec![ordinal as u8, 0x34],
        ),
        1 => (
            CanId::extended(0x1abcde).unwrap(),
            CanFrameFlags {
                bit_rate_switch: true,
                error_state_indicator: true,
                ..CanFrameFlags::FD
            },
            15,
            vec![ordinal as u8; 64],
        ),
        _ => (
            CanId::standard(0x456).unwrap(),
            CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            },
            8,
            vec![],
        ),
    };
    Observed {
        id: RawEventId {
            source: SourceId::new(7),
            sequence: ordinal,
        },
        channel: ChannelId::new((ordinal % 5) as u32),
        timestamp: EventTimestamp::new(
            ticks,
            ClockDomainId::new(9),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Estimated,
        ),
        direction: if ordinal.is_multiple_of(2) {
            EventDirection::Rx
        } else {
            EventDirection::Tx
        },
        value: CanFrame::new(id, flags, dlc, &payload).unwrap(),
    }
}

fn segment_path(directory: &Path, number: u64) -> PathBuf {
    directory.join(format!("segment-{number:020}.mf4"))
}

// Actual native encoder output; the marker follows the rolling writer's
// format contract. Vary segment lengths to exercise boundary calculations.
fn fixture(directory: &Path, lengths: &[u64], time: impl Fn(u64) -> u64) {
    fs::create_dir(directory).unwrap();
    let mut ordinal = 0;
    let mut bytes = 0;
    for (index, &count) in lengths.iter().enumerate() {
        let path = segment_path(directory, index as u64 + 1);
        let mut writer = Mdf4Writer::new(
            File::create(&path).unwrap(),
            &Mdf4WriterOptions {
                origin: TimeOrigin::Raw,
                time: Mdf4TimeEncoding::Uint64Nanoseconds,
                ..Mdf4WriterOptions::default()
            },
        )
        .unwrap();
        for _ in 0..count {
            writer.write_frame(&event(ordinal, time(ordinal))).unwrap();
            ordinal += 1;
        }
        writer.finish().unwrap().sync_all().unwrap();
        bytes += fs::metadata(path).unwrap().len();
    }
    fs::write(
        directory.join("mdf4-recording.complete"),
        format!(
            "canexus-mdf4-recording-v1\nsegments={}\nrecorded={ordinal}\nfiltered=0\nbytes={bytes}\n",
            lengths.len()
        ),
    )
    .unwrap();
}

fn config() -> IndexConfig {
    IndexConfig {
        stride: 17,
        max_entries: 2000,
        max_segments: 10,
    }
}

fn verify(frame: &Observed<CanFrame>, ordinal: u64, ticks: u64) {
    let expected = event(ordinal, ticks);
    assert_eq!(frame.id.sequence, ordinal);
    assert_eq!(frame.id.source, SourceId::new(0));
    assert_eq!(frame.timestamp.ticks, ticks);
    assert_eq!(frame.timestamp.origin, TimestampOrigin::Imported);
    assert_eq!(frame.value, expected.value);
    assert_eq!(frame.direction, expected.direction);
    assert_eq!(frame.channel, expected.channel);
}

#[test]
fn sparse_ordinal_and_time_seek_across_mixed_records_and_segments() {
    let temp = TempDir::new();
    let directory = temp.0.join("run");
    fixture(&directory, &[333, 4097, 5570], |n| n / 3 + 100);
    let cancel = CancelToken::new();
    let index = std::sync::Arc::new(RunIndex::build(&directory, config(), &cancel).unwrap());
    assert_eq!(index.frames(), 10_000);
    assert_eq!(
        index.point_count(),
        333_usize.div_ceil(17) + 4097_usize.div_ceil(17) + 5570_usize.div_ceil(17)
    );
    assert!(index.ordered());
    assert_eq!(index.bounds(), Some((100, 3433)));
    let mut first = index.cursor(cancel.clone());
    let mut second = index.cursor(cancel.clone());
    for ordinal in [0, 16, 17, 332, 333, 334, 4429, 4430, 9999, 42] {
        first.seek_ordinal(ordinal).unwrap();
        let actual = first.read_next().unwrap().unwrap();
        verify(&actual.frame.observed, ordinal, ordinal / 3 + 100);
        assert_eq!(
            actual.segment,
            if ordinal < 333 {
                1
            } else if ordinal < 4430 {
                2
            } else {
                3
            }
        );
    }
    verify(&second.read_next().unwrap().unwrap().frame.observed, 0, 100);
    // Duplicate timestamps straddle segment 2/3 at ordinal 4428..4430.
    for (target, ordinal) in [(0, 0), (100, 0), (211, 333), (1576, 4428), (3433, 9999)] {
        first.seek_time(target).unwrap();
        verify(
            &first.read_next().unwrap().unwrap().frame.observed,
            ordinal,
            ordinal / 3 + 100,
        );
    }
    first.seek_time(3434).unwrap();
    assert!(first.read_next().unwrap().is_none());
    first.seek_ordinal(10_000).unwrap();
    assert!(first.read_next().unwrap().is_none());
    assert_eq!(first.seek_ordinal(10_001), Err(IndexError::InvalidSeek));
    first.seek_ordinal(1).unwrap();
    verify(&first.read_next().unwrap().unwrap().frame.observed, 1, 100);
}

#[test]
fn an_interrupted_run_is_read_as_far_as_it_was_written() {
    let temp = TempDir::new();
    let directory = temp.0.join("run");
    let time = |n: u64| n / 3 + 100;
    fixture(&directory, &[40, 60], time);
    let cancel = CancelToken::new();
    let build = |directory: &Path| RunIndex::build_unfinished(directory, config(), &cancel);
    assert!(build(&directory).is_err(), "it is complete");
    fs::remove_file(directory.join("mdf4-recording.complete")).unwrap();
    assert!(RunIndex::build(&directory, config(), &cancel).is_err());
    assert_eq!(
        build(&directory).unwrap().issues(),
        [SegmentIssue::MissingMarker]
    );

    // The third segment was being written, and its last record is torn.
    let partial = |number: u64| directory.join(format!("segment-{number:020}.mf4.partial"));
    let mut writer = Mdf4Writer::new(
        File::create(partial(3)).unwrap(),
        &Mdf4WriterOptions {
            origin: TimeOrigin::Raw,
            time: Mdf4TimeEncoding::Uint64Nanoseconds,
            buffer_bytes: 1,
        },
    )
    .unwrap();
    for ordinal in 100..150 {
        writer.write_frame(&event(ordinal, time(ordinal))).unwrap();
    }
    drop(writer);
    let written = fs::read(partial(3)).unwrap();
    fs::write(partial(3), &written[..written.len() - 1]).unwrap();
    // A segment that had both names when the process ended.
    fs::copy(segment_path(&directory, 2), partial(2)).unwrap();

    let index = std::sync::Arc::new(build(&directory).unwrap());
    assert_eq!(index.frames(), 149);
    assert!(index.ordered());
    assert_eq!(
        index.issues(),
        [
            SegmentIssue::MissingMarker,
            SegmentIssue::UnfinishedSegment { number: 3 },
            SegmentIssue::TruncatedSegment { number: 3 },
        ]
    );
    assert!(index.save(&temp.0.join("run.cnxmfi"), &cancel).is_err());
    let mut reader = index.cursor(cancel.clone());
    for ordinal in 0..149 {
        let frame = reader.read_next().unwrap().unwrap().frame;
        verify(&frame.observed, ordinal, time(ordinal));
    }
    assert!(reader.read_next().unwrap().is_none());
    reader.seek_time(time(144)).unwrap();
    let frame = reader.read_next().unwrap().unwrap().frame;
    verify(&frame.observed, 144, time(144));
    // The recorder goes on writing.
    fs::write(partial(3), &written).unwrap();
    let mut reader = index.cursor(cancel.clone());
    assert_eq!(reader.seek_ordinal(120), Err(IndexError::Stale));

    // Finalized, but not renamed.
    fs::copy(segment_path(&directory, 1), partial(3)).unwrap();
    assert_eq!(build(&directory).unwrap().frames(), 140);
    // Without a frame, and behind a gap.
    fs::write(partial(3), b"").unwrap();
    let index = build(&directory).unwrap();
    assert_eq!(index.frames(), 100);
    assert_eq!(
        index.issues()[1..],
        [SegmentIssue::PendingSegment { number: 3 }]
    );
    fs::remove_file(partial(3)).unwrap();
    fs::copy(segment_path(&directory, 2), segment_path(&directory, 5)).unwrap();
    let index = build(&directory).unwrap();
    assert_eq!(index.frames(), 100);
    assert_eq!(
        index.issues()[1..],
        [SegmentIssue::MissingSegments { first: 3, last: 5 }]
    );
}

#[test]
fn persistent_cache_reopens_then_rebuilds_for_config_corruption_and_source_change() {
    let temp = TempDir::new();
    let directory = temp.0.join("run");
    fixture(&directory, &[100, 100], |n| n);
    let cache = temp.0.join("run.cnxmfi");
    let cancel = CancelToken::new();
    let first = load_or_build(&directory, &cache, config(), &cancel).unwrap();
    assert_eq!(
        first.origin,
        IndexOrigin::Rebuilt(IndexError::Io(io::ErrorKind::NotFound))
    );
    assert!(first.save_error.is_none());
    let second = load_or_build(&directory, &cache, config(), &cancel).unwrap();
    assert_eq!(second.origin, IndexOrigin::Cache);
    let mut reader = second.index.cursor(cancel.clone());
    reader.seek_ordinal(199).unwrap();
    verify(
        &reader.read_next().unwrap().unwrap().frame.observed,
        199,
        199,
    );
    let different = IndexConfig {
        stride: 5,
        ..config()
    };
    let third = load_or_build(&directory, &cache, different, &cancel).unwrap();
    assert_eq!(third.origin, IndexOrigin::Rebuilt(IndexError::Stale));
    assert_eq!(third.index.point_count(), 40);

    let mut bytes = fs::read(&cache).unwrap();
    bytes[0] ^= 1;
    fs::write(&cache, bytes).unwrap();
    assert_eq!(
        load_or_build(&directory, &cache, different, &cancel)
            .unwrap()
            .origin,
        IndexOrigin::Rebuilt(IndexError::InvalidCache)
    );

    // Valid payload edit in a data frame, retaining length and native header.
    let path = segment_path(&directory, 2);
    let mut reader = third.index.cursor(cancel.clone());
    reader.seek_ordinal(199).unwrap();
    let offset = reader.read_next().unwrap().unwrap().frame.offset;
    drop(reader);
    let mut file = OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(offset + 18)).unwrap();
    file.write_all(&[0x5a]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let changed = load_or_build(&directory, &cache, different, &cancel).unwrap();
    assert_eq!(changed.origin, IndexOrigin::Rebuilt(IndexError::Stale));
    let mut reader = changed.index.cursor(cancel.clone());
    reader.seek_ordinal(199).unwrap();
    assert_eq!(
        reader
            .read_next()
            .unwrap()
            .unwrap()
            .frame
            .observed
            .value
            .data()[0],
        0x5a
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);
    assert_eq!(
        changed
            .index
            .save(&directory.join("forbidden.cnxmfi"), &cancel),
        Err(IndexError::InvalidCache)
    );
    let unrelated = temp.0.join("other.mf4");
    fs::write(&unrelated, b"preserve").unwrap();
    assert_eq!(
        changed.index.save(&unrelated, &cancel),
        Err(IndexError::InvalidCache)
    );
    assert_eq!(fs::read(unrelated).unwrap(), b"preserve");
}

#[test]
fn unordered_time_seek_uses_first_matching_file_order_and_cancel_is_terminal() {
    let temp = TempDir::new();
    let directory = temp.0.join("unordered");
    let times = [10, 100, 20, 200, 30, 200];
    fixture(&directory, &[3, 3], |n| times[n as usize]);
    let cancel = CancelToken::new();
    let index = std::sync::Arc::new(
        RunIndex::build(
            &directory,
            IndexConfig {
                stride: 2,
                ..config()
            },
            &cancel,
        )
        .unwrap(),
    );
    assert!(!index.ordered());
    let mut cursor = index.cursor(cancel.clone());
    cursor.seek_time(15).unwrap();
    verify(&cursor.read_next().unwrap().unwrap().frame.observed, 1, 100);
    cursor.seek_time(101).unwrap();
    verify(&cursor.read_next().unwrap().unwrap().frame.observed, 3, 200);
    cursor.seek_time(201).unwrap();
    assert!(cursor.read_next().unwrap().is_none());
    cancel.cancel();
    assert_eq!(cursor.seek_ordinal(0), Err(IndexError::Cancelled));
    assert_eq!(cursor.read_next(), Err(IndexError::Cancelled));
}

#[test]
fn rejects_limits_noncanonical_data_missing_segments_and_incomplete_runs() {
    let temp = TempDir::new();
    let directory = temp.0.join("run");
    fixture(&directory, &[20, 20], |n| n);
    let cancel = CancelToken::new();
    assert_eq!(
        RunIndex::build(
            &directory,
            IndexConfig {
                max_entries: 1,
                ..config()
            },
            &cancel
        )
        .unwrap_err(),
        IndexError::Limit
    );
    assert_eq!(
        RunIndex::build(
            &directory,
            IndexConfig {
                max_segments: 1,
                ..config()
            },
            &cancel
        )
        .unwrap_err(),
        IndexError::Limit
    );
    let index = std::sync::Arc::new(RunIndex::build(&directory, config(), &cancel).unwrap());
    let mut cursor = index.cursor(cancel.clone());
    let offset = cursor.read_next().unwrap().unwrap().frame.offset;
    drop(cursor);
    // Noncanonical direction value; generic interchange may accept a
    // nonzero flag, but this native index must fail closed.
    let path = segment_path(&directory, 1);
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    file.seek(SeekFrom::Start(offset + 82)).unwrap();
    file.write_all(&[2]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert_eq!(
        RunIndex::build(&directory, config(), &cancel).unwrap_err(),
        IndexError::InvalidRun
    );
    fs::remove_file(path).unwrap();
    assert_eq!(
        RunIndex::build(&directory, config(), &cancel).unwrap_err(),
        IndexError::InvalidRun
    );
    fs::remove_file(directory.join("mdf4-recording.complete")).unwrap();
    assert!(RunIndex::build(&directory, config(), &cancel).is_err());
    cancel.cancel();
    assert_eq!(
        RunIndex::build(&directory, config(), &cancel).unwrap_err(),
        IndexError::Cancelled
    );
}

#[test]
fn empty_committed_run_and_virtual_replay_source() {
    let temp = TempDir::new();
    let empty = temp.0.join("empty");
    fixture(&empty, &[], |n| n);
    let cancel = CancelToken::new();
    let cache = temp.0.join("empty.cnxmfi");
    let index = load_or_build(&empty, &cache, config(), &cancel)
        .unwrap()
        .index;
    assert_eq!(index.frames(), 0);
    assert_eq!(index.bounds(), None);
    let mut cursor = index.cursor(cancel.clone());
    cursor.seek_ordinal(0).unwrap();
    assert!(cursor.read_next().unwrap().is_none());
    assert_eq!(
        load_or_build(&empty, &cache, config(), &cancel)
            .unwrap()
            .origin,
        IndexOrigin::Cache
    );

    let run = temp.0.join("replay");
    fixture(&run, &[2, 4], |n| n * 1000);
    let index = std::sync::Arc::new(RunIndex::build(&run, config(), &cancel).unwrap());
    let mut cursor = index.cursor(cancel.clone());
    FrameSource::seek_to_time(&mut cursor, 2000).unwrap();
    assert_eq!(
        FrameSource::next_frame(&mut cursor)
            .unwrap()
            .unwrap()
            .timeline_ns,
        2000
    );
    let mut replay = ReplayEngine::new(index.cursor(cancel), 2).unwrap();
    replay.set_speed(Duration::ZERO, Speed::Unbounded).unwrap();
    replay.play(Duration::ZERO).unwrap();
    let mut actual = Vec::new();
    while actual.len() < 6 {
        let status = replay.poll(Duration::ZERO, &mut actual).unwrap();
        assert!(status.emitted > 0 && status.emitted <= 2);
    }
    assert_eq!(
        actual
            .iter()
            .map(|frame| frame.timeline_ns)
            .collect::<Vec<_>>(),
        [0, 1000, 2000, 3000, 4000, 5000]
    );
}
