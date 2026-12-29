//! Reader, index and segment-set tests against the real PCAPNG writer.

use std::{
    fs,
    io::{self, Cursor, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface, PcapNgWriter,
        },
        reader::{
            build_index, CancelToken, FileSource, IndexConfig, IndexError, PcapNgReader,
            ReadErrorKind, ReaderLimits,
        },
        replay::FrameSource,
        segments::{SegmentIssue, SegmentReader, SegmentSet, SetError},
        RecordingPhase, RecordingWriter,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(7);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);
const ANCHOR: u64 = 1_700_000_000_000_000_000;
const STEP_NS: u64 = 1_000;
const WAIT: Duration = Duration::from_secs(5);

fn resolution() -> TimestampResolution {
    TimestampResolution::new(1, 1).unwrap()
}

fn interfaces() -> [PcapNgInterface; 2] {
    [0, 1].map(|channel| PcapNgInterface {
        source: SOURCE,
        channel: ChannelId::new(channel),
        clock: PcapNgClock {
            domain: DOMAIN,
            resolution: resolution(),
            anchor_ticks: 0,
            anchor_unix_ns: ANCHOR,
        },
    })
}

/// Frame `i` has timeline `ANCHOR + i * STEP_NS`.
fn frame(i: u64) -> Observed<CanFrame> {
    let fd = i % 3 == 2;
    let (flags, dlc, payload): (CanFrameFlags, u8, Vec<u8>) = if fd {
        let flags = CanFrameFlags {
            bit_rate_switch: i.is_multiple_of(2),
            error_state_indicator: i.is_multiple_of(4),
            ..CanFrameFlags::FD
        };
        (
            flags,
            9,
            (0..12).map(|b| (i as u8).wrapping_add(b)).collect(),
        )
    } else if i.is_multiple_of(5) {
        (
            CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            },
            4,
            Vec::new(),
        )
    } else {
        (CanFrameFlags::CLASSIC, 3, vec![i as u8, 2, 3])
    };
    let id = if i.is_multiple_of(2) {
        CanId::extended(0x1234_5000 + i as u32).unwrap()
    } else {
        CanId::standard(0x100 + (i as u16 % 0x100)).unwrap()
    };
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence: 1000 + i,
        },
        channel: ChannelId::new((i % 2) as u32),
        timestamp: EventTimestamp::new(
            i * STEP_NS,
            DOMAIN,
            resolution(),
            TimestampOrigin::Hardware,
            TimestampQuality::Synchronized,
        ),
        direction: if i % 4 < 2 {
            EventDirection::Rx
        } else {
            EventDirection::Tx
        },
        value: CanFrame::new(id, flags, dlc, &payload).unwrap(),
    }
}

fn frames(count: u64) -> Vec<Observed<CanFrame>> {
    (0..count).map(frame).collect()
}

fn batch(events: &[Observed<CanFrame>]) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(events.len(), 1, 1).unwrap();
    let budget = BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config).unwrap());
    let mut ingest = BoundedIngest::with_budget(events[0].id.source, config, budget).unwrap();
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for &event in events {
        ingest.push(event).unwrap();
    }
    receiver.recv_timeout(WAIT).unwrap()
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture(count: u64) -> Vec<u8> {
    let sink = Sink::default();
    let mut writer = PcapNgWriter::new(sink.clone(), &interfaces()).unwrap();
    writer.write_batch(&batch(&frames(count))).unwrap();
    writer.finalize().unwrap();
    let bytes = sink.0.lock().unwrap().clone();
    bytes
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

/// Start offsets of every block, using only raw little-endian framing.
fn block_starts(bytes: &[u8]) -> Vec<usize> {
    let mut starts = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        starts.push(at);
        at += le32(&bytes[at + 4..]) as usize;
    }
    starts
}

fn read_all(bytes: Vec<u8>) -> Vec<canexus_core::recording::reader::RecordedFrame> {
    let mut reader = PcapNgReader::new(Cursor::new(bytes));
    let mut out = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        out.push(frame);
    }
    out
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "canexus-reader-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => panic!("temporary directory: {e}"),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn error_of(
    bytes: Vec<u8>,
    limits: ReaderLimits,
) -> (usize, canexus_core::recording::reader::ReadError) {
    let mut reader = PcapNgReader::with_limits(Cursor::new(bytes), limits);
    let mut good = 0;
    loop {
        match reader.next_frame() {
            Ok(Some(_)) => good += 1,
            Ok(None) => panic!("expected an error"),
            Err(error) => {
                assert!(reader.next_frame().unwrap().is_none(), "sticky after fatal");
                return (good, error);
            }
        }
    }
}

#[test]
fn roundtrip_classic_fd_remote_and_provenance() {
    let expected = frames(30);
    let decoded = read_all(capture(30));
    assert_eq!(decoded.len(), expected.len());
    for (i, (got, want)) in decoded.iter().zip(&expected).enumerate() {
        assert_eq!(&got.observed, want, "frame {i}");
        assert_eq!(got.timeline_ns, ANCHOR + i as u64 * STEP_NS);
    }
    assert!(decoded.iter().any(|f| f.observed.value.flags().remote));
    assert!(decoded
        .iter()
        .any(|f| f.observed.value.flags().bit_rate_switch));
    assert!(decoded.windows(2).all(|w| w[0].offset < w[1].offset));
}

#[test]
fn truncated_final_block_is_distinct_and_prefix_is_readable() {
    let bytes = capture(10);
    let starts = block_starts(&bytes);
    let last = *starts.last().unwrap();
    for cut in [bytes.len() - 1, bytes.len() - 4, last + 9, last + 1] {
        let (good, error) = error_of(bytes[..cut].to_vec(), ReaderLimits::default());
        assert_eq!(good, 9, "cut {cut}");
        assert_eq!(error.kind, ReadErrorKind::Truncated);
        assert_eq!(error.offset, last as u64);
        assert!(error.is_truncated() && error.is_fatal());
    }
    // A cut exactly at a block boundary is a clean (shorter) file.
    assert_eq!(read_all(bytes[..last].to_vec()).len(), 9);
    // Truncation inside the headers.
    let (good, error) = error_of(bytes[..20].to_vec(), ReaderLimits::default());
    assert_eq!(
        (good, error.kind, error.offset),
        (0, ReadErrorKind::Truncated, 0)
    );
}

#[test]
fn corrupted_lengths_and_oversize_blocks_are_typed() {
    let bytes = capture(6);
    let starts = block_starts(&bytes);
    let victim = starts[3 + 2]; // third frame
    let length = le32(&bytes[victim + 4..]);

    let mut trailing = bytes.clone();
    let end = victim + length as usize - 4;
    trailing[end..end + 4].copy_from_slice(&(length + 4).to_le_bytes());
    let (good, error) = error_of(trailing, ReaderLimits::default());
    assert_eq!(good, 2);
    assert_eq!(error.offset, victim as u64);
    assert_eq!(
        error.kind,
        ReadErrorKind::LengthMismatch {
            leading: length,
            trailing: length + 4
        }
    );

    let mut unaligned = bytes.clone();
    unaligned[victim + 4..victim + 8].copy_from_slice(&(length + 1).to_le_bytes());
    let (_, error) = error_of(unaligned, ReaderLimits::default());
    assert_eq!(
        error.kind,
        ReadErrorKind::InvalidBlockLength { length: length + 1 }
    );

    let mut tiny = bytes.clone();
    tiny[victim + 4..victim + 8].copy_from_slice(&8_u32.to_le_bytes());
    let (_, error) = error_of(tiny, ReaderLimits::default());
    assert_eq!(error.kind, ReadErrorKind::InvalidBlockLength { length: 8 });

    let mut huge = bytes.clone();
    huge[victim + 4..victim + 8].copy_from_slice(&0xffff_fff0_u32.to_le_bytes());
    let (good, error) = error_of(huge, ReaderLimits::default());
    assert_eq!(good, 2);
    assert!(matches!(
        error.kind,
        ReadErrorKind::BlockTooLarge {
            length: 0xffff_fff0,
            ..
        }
    ));

    let limits = ReaderLimits {
        max_block_bytes: length - 4,
        ..ReaderLimits::default()
    };
    let (good, error) = error_of(bytes, limits);
    assert_eq!(good, 2);
    assert!(matches!(error.kind, ReadErrorKind::BlockTooLarge { .. }));
}

#[test]
fn wrong_magic_empty_and_bad_byte_order() {
    let bytes = capture(2);
    let (_, error) = error_of(Vec::new(), ReaderLimits::default());
    assert_eq!((error.kind, error.offset), (ReadErrorKind::EmptyFile, 0));

    let mut wrong = bytes.clone();
    wrong[0] ^= 0xff;
    let (_, error) = error_of(wrong, ReaderLimits::default());
    assert_eq!(error.kind, ReadErrorKind::NotPcapng);
    let (_, error) = error_of(b"GIF89a-not-a-capture".to_vec(), ReaderLimits::default());
    assert_eq!(error.kind, ReadErrorKind::NotPcapng);

    let mut order = bytes.clone();
    order[8..12].copy_from_slice(&0xdead_beef_u32.to_le_bytes());
    let (_, error) = error_of(order, ReaderLimits::default());
    assert_eq!(error.kind, ReadErrorKind::BadByteOrderMagic);

    let mut version = bytes;
    version[12..14].copy_from_slice(&2_u16.to_le_bytes());
    let (_, error) = error_of(version, ReaderLimits::default());
    assert_eq!(
        error.kind,
        ReadErrorKind::UnsupportedVersion { major: 2, minor: 0 }
    );
}

#[test]
fn unknown_blocks_are_skipped() {
    let bytes = capture(4);
    let starts = block_starts(&bytes);
    let at = starts[3 + 2];
    let mut unknown = Vec::new();
    unknown.extend_from_slice(&0x4000_0bad_u32.to_le_bytes());
    unknown.extend_from_slice(&20_u32.to_le_bytes());
    unknown.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    unknown.extend_from_slice(&20_u32.to_le_bytes());
    let mut patched = bytes[..at].to_vec();
    patched.extend_from_slice(&unknown);
    patched.extend_from_slice(&unknown);
    patched.extend_from_slice(&bytes[at..]);
    let mut reader = PcapNgReader::new(Cursor::new(patched));
    let mut count = 0;
    while reader.next_frame().unwrap().is_some() {
        count += 1;
    }
    assert_eq!(count, 4);
    assert_eq!(reader.stats().skipped_blocks, 2);
}

fn block(kind: u32, body: &[u8], big: bool) -> Vec<u8> {
    let length = (body.len() + 12) as u32;
    let enc = |v: u32| {
        if big {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        }
    };
    let mut out = Vec::new();
    out.extend_from_slice(&enc(kind));
    out.extend_from_slice(&enc(length));
    out.extend_from_slice(body);
    out.extend_from_slice(&enc(length));
    out
}

fn epb(interface: u32, ticks: u64, packet: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    for field in [
        interface,
        (ticks >> 32) as u32,
        ticks as u32,
        packet.len() as u32,
        packet.len() as u32,
    ] {
        body.extend_from_slice(&field.to_be_bytes());
    }
    body.extend_from_slice(packet);
    body.resize(body.len().next_multiple_of(4), 0);
    block(6, &body, true)
}

fn big_endian_header() -> Vec<u8> {
    let mut shb = Vec::new();
    shb.extend_from_slice(&0x1a2b_3c4d_u32.to_be_bytes());
    shb.extend_from_slice(&1_u16.to_be_bytes());
    shb.extend_from_slice(&0_u16.to_be_bytes());
    shb.extend_from_slice(&u64::MAX.to_be_bytes());
    let mut idb = Vec::new();
    idb.extend_from_slice(&227_u16.to_be_bytes());
    idb.extend_from_slice(&[0, 0]);
    idb.extend_from_slice(&72_u32.to_be_bytes());
    let mut out = block(0x0a0d_0d0a, &shb, true);
    out.extend_from_slice(&block(1, &idb, true));
    out
}

fn classic_packet(id: u32, data: &[u8]) -> Vec<u8> {
    let mut packet = vec![0; 16];
    packet[..4].copy_from_slice(&id.to_be_bytes());
    packet[4] = data.len() as u8;
    packet[8..8 + data.len()].copy_from_slice(data);
    packet
}

#[test]
fn big_endian_foreign_file_uses_default_microsecond_resolution() {
    let mut bytes = big_endian_header();
    bytes.extend_from_slice(&epb(0, 1_500_000, &classic_packet(0x123, &[9, 8])));
    // Error frame is not representable and is counted, not decoded.
    bytes.extend_from_slice(&epb(0, 1_500_001, &classic_packet(0x2000_0001, &[])));
    // Malformed payload is recoverable.
    bytes.extend_from_slice(&epb(0, 1_500_002, &classic_packet(0x80, &[1; 4])[..10]));
    bytes.extend_from_slice(&epb(0, 2_000_000, &classic_packet(0x8000_0001, &[7])));
    let mut reader = PcapNgReader::new(Cursor::new(bytes));
    let first = reader.next_frame().unwrap().unwrap();
    assert_eq!(first.timeline_ns, 1_500_000_000);
    assert_eq!(first.observed.value.id(), CanId::standard(0x123).unwrap());
    assert_eq!(first.observed.value.data(), &[9, 8]);
    assert_eq!(first.observed.id.source, SourceId::new(0));
    assert_eq!(first.observed.channel, ChannelId::new(0));
    assert_eq!(first.observed.timestamp.origin, TimestampOrigin::Imported);
    let error = reader.next_frame().unwrap_err();
    assert!(!error.is_fatal());
    assert!(matches!(error.kind, ReadErrorKind::InvalidPacket(_)));
    let second = reader.next_frame().unwrap().unwrap();
    assert_eq!(second.timeline_ns, 2_000_000_000);
    assert!(second.observed.value.id().is_extended());
    assert_eq!(second.observed.id.sequence, 1);
    assert!(reader.next_frame().unwrap().is_none());
    assert_eq!(reader.stats().unsupported_packets, 1);
}

#[test]
fn unknown_interface_is_fatal_with_offset() {
    let mut bytes = big_endian_header();
    let at = bytes.len() as u64;
    bytes.extend_from_slice(&epb(5, 1, &classic_packet(1, &[])));
    let (_, error) = error_of(bytes, ReaderLimits::default());
    assert_eq!(
        (error.kind, error.offset),
        (ReadErrorKind::UnknownInterface(5), at)
    );
}

#[test]
fn every_single_byte_corruption_terminates_without_panic() {
    let bytes = capture(8);
    for position in 0..bytes.len() {
        for value in [0x00, 0x7f, 0xff] {
            let mut mutated = bytes.clone();
            mutated[position] = value;
            let mut reader = PcapNgReader::with_limits(
                Cursor::new(mutated),
                ReaderLimits {
                    max_block_bytes: 4096,
                    max_interfaces: 16,
                },
            );
            let mut steps = 0;
            loop {
                steps += 1;
                assert!(steps < 1000, "reader must terminate");
                match reader.next_frame() {
                    Ok(None) => break,
                    Ok(Some(_)) => {}
                    Err(error) if !error.is_fatal() => {}
                    Err(_) => {
                        assert!(reader.next_frame().unwrap().is_none());
                        break;
                    }
                }
            }
        }
    }
}

#[test]
fn index_is_bounded_and_seek_hits_exact_boundaries() {
    let bytes = capture(100);
    let len = bytes.len() as u64;
    let config = IndexConfig {
        stride: 2,
        max_entries: 8,
        max_tables: 4,
    };
    let mut reader = PcapNgReader::new(Cursor::new(bytes.clone()));
    let index = build_index(&mut reader, config, len, &CancelToken::new()).unwrap();
    assert_eq!(index.frames, 100);
    assert!(index.entries.len() <= 8 && index.entries.len() >= 4);
    assert!(index.stride > 2);
    assert!(index.ordered && !index.truncated);
    assert_eq!(index.bounds, Some((ANCHOR, ANCHOR + 99 * STEP_NS)));

    let mut source = FileSource::new(PcapNgReader::new(Cursor::new(bytes)), index);
    let next_ns = |source: &mut FileSource<Cursor<Vec<u8>>>| {
        source.next_frame().unwrap().map(|f| f.timeline_ns)
    };
    // Before start.
    source.seek_to_time(0).unwrap();
    assert_eq!(next_ns(&mut source), Some(ANCHOR));
    // Exact boundary, between entries, and just after a frame.
    for (target, want) in [
        (ANCHOR + 37 * STEP_NS, Some(ANCHOR + 37 * STEP_NS)),
        (ANCHOR + 37 * STEP_NS + 1, Some(ANCHOR + 38 * STEP_NS)),
        (ANCHOR + 99 * STEP_NS, Some(ANCHOR + 99 * STEP_NS)),
        (ANCHOR + 99 * STEP_NS + 1, None),
        (u64::MAX, None),
        (ANCHOR + 5 * STEP_NS, Some(ANCHOR + 5 * STEP_NS)),
    ] {
        source.seek_to_time(target).unwrap();
        assert_eq!(next_ns(&mut source), want, "target {target}");
    }
    // Reading continues in order after a seek.
    source.seek_to_time(ANCHOR + 60 * STEP_NS).unwrap();
    let rest: Vec<_> = std::iter::from_fn(|| next_ns(&mut source)).collect();
    assert_eq!(rest.len(), 40);
}

#[test]
fn index_build_reports_truncation_and_honors_cancellation() {
    let bytes = capture(20);
    let cut = bytes[..bytes.len() - 3].to_vec();
    let mut reader = PcapNgReader::new(Cursor::new(cut));
    let index = build_index(&mut reader, IndexConfig::default(), 0, &CancelToken::new()).unwrap();
    assert!(index.truncated);
    assert_eq!(index.frames, 19);

    let token = CancelToken::new();
    token.cancel();
    let mut reader = PcapNgReader::new(Cursor::new(bytes));
    assert_eq!(
        build_index(&mut reader, IndexConfig::default(), 0, &token).unwrap_err(),
        IndexError::Cancelled
    );
    let mut reader = PcapNgReader::new(Cursor::new(Vec::<u8>::new()));
    let bad = IndexConfig {
        stride: 0,
        ..IndexConfig::default()
    };
    assert_eq!(
        build_index(&mut reader, bad, 0, &CancelToken::new()).unwrap_err(),
        IndexError::InvalidConfig
    );
}

fn rolling_config(directory: PathBuf, max_bytes: u64) -> RollingConfig {
    RollingConfig {
        directory,
        interfaces: interfaces().to_vec(),
        filter: CanRecordingFilter::default(),
        rollover: RolloverPolicy {
            max_bytes: Some(max_bytes),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(64 * 1024 + 512),
        queue_batches: 16,
        max_events_per_batch: 8,
    }
}

/// Records `count` frames into several segments and publishes the marker.
fn record_segments(root: &Path, count: u64) -> PathBuf {
    // Segment limit: headers plus roughly thirteen of the largest packets.
    let reference = capture(count.min(12));
    let starts = block_starts(&reference);
    let headers = starts[3];
    let largest = starts[3..].windows(2).map(|w| w[1] - w[0]).max().unwrap();
    let limit = (headers + 13 * largest) as u64;
    let mut recorder = RollingRecorder::start(rolling_config(root.join("rec"), limit)).unwrap();
    let all = frames(count);
    for chunk in all.chunks(8) {
        recorder.try_submit(batch(chunk)).unwrap();
    }
    recorder.request_finish();
    let status = recorder.finish(WAIT);
    assert_eq!(status.phase, RecordingPhase::Complete);
    recorder.publish_completion().unwrap();
    recorder.directory().to_path_buf()
}

#[test]
fn multi_segment_rollover_roundtrips_in_order() {
    let temp = TempDir::new();
    let directory = record_segments(&temp.0, 40);
    let set = SegmentSet::open(&directory).unwrap();
    assert!(set.segments().len() >= 3, "{}", set.segments().len());
    assert!(set.is_complete(), "{:?}", set.issues());
    assert!(set.pending().is_empty());

    let config = IndexConfig {
        stride: 3,
        max_entries: 4,
        max_tables: 4,
    };
    let index = set
        .build_index(config, ReaderLimits::default(), &CancelToken::new())
        .unwrap();
    assert_eq!(index.frames, 40);
    assert_eq!(set.verify_frames(&index), None);
    assert!(index.files.iter().all(|f| f.entries.len() <= 4));
    assert!(!set.is_stale(&index));

    let mut reader = SegmentReader::new(&set, index.clone(), ReaderLimits::default()).unwrap();
    let mut decoded = Vec::new();
    while let Some(frame) = reader.next_frame().unwrap() {
        decoded.push(frame.observed);
    }
    assert_eq!(decoded, frames(40));

    // Seek exactly onto the first frame of the second segment and across.
    let second_first = index.files[1].bounds.unwrap().0;
    reader.seek_to_time(second_first).unwrap();
    assert_eq!(
        reader.next_frame().unwrap().unwrap().timeline_ns,
        second_first
    );
    reader.seek_to_time(second_first - 1).unwrap();
    assert_eq!(
        reader.next_frame().unwrap().unwrap().timeline_ns,
        second_first
    );
    reader.seek_to_time(0).unwrap();
    assert_eq!(reader.next_frame().unwrap().unwrap().timeline_ns, ANCHOR);
    reader.seek_to_time(u64::MAX).unwrap();
    assert!(reader.next_frame().unwrap().is_none());
}

#[test]
fn incomplete_sets_report_issues_and_stale_indexes_are_rejected() {
    let temp = TempDir::new();
    let directory = record_segments(&temp.0, 40);
    let set = SegmentSet::open(&directory).unwrap();
    let count = set.segments().len() as u64;
    let index = set
        .build_index(
            IndexConfig::default(),
            ReaderLimits::default(),
            &CancelToken::new(),
        )
        .unwrap();

    // Stale: a sealed file grows after indexing.
    let victim = set.segments()[0].path.clone();
    let mut bytes = fs::read(&victim).unwrap();
    bytes.extend_from_slice(&[1, 2, 3]);
    fs::write(&victim, &bytes).unwrap();
    assert!(set.is_stale(&index));
    assert!(matches!(
        SegmentReader::new(&set, index, ReaderLimits::default()),
        Err(SetError::StaleIndex)
    ));
    // Rebuild fixes it; the junk tail is a truncated block, not data loss.
    let rescan = SegmentSet::open(&directory).unwrap();
    let rebuilt = rescan
        .build_index(
            IndexConfig::default(),
            ReaderLimits::default(),
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(rebuilt.truncated, vec![1]);
    assert!(rescan.issues().contains(&SegmentIssue::ByteCountMismatch {
        expected: rescan
            .issues()
            .iter()
            .find_map(|i| match i {
                SegmentIssue::ByteCountMismatch { expected, .. } => Some(*expected),
                _ => None,
            })
            .unwrap(),
        found: rescan.segments().iter().map(|s| s.len).sum(),
    }));
    fs::write(&victim, &bytes[..bytes.len() - 3]).unwrap();

    // Missing middle segment.
    let middle = &set.segments()[1];
    fs::remove_file(&middle.path).unwrap();
    let gap = SegmentSet::open(&directory).unwrap();
    assert!(!gap.is_complete());
    assert!(gap
        .issues()
        .contains(&SegmentIssue::MissingSegments { first: 2, last: 2 }));
    assert!(gap.issues().contains(&SegmentIssue::SegmentCountMismatch {
        expected: count,
        found: count - 1
    }));

    // Missing trailing segment, marker removed, pending file present.
    fs::remove_file(set.segments().last().unwrap().path.clone()).unwrap();
    fs::remove_file(directory.join("recording.complete")).unwrap();
    fs::write(
        directory.join(format!("segment-{:020}.pcapng.partial", count + 1)),
        b"",
    )
    .unwrap();
    let broken = SegmentSet::open(&directory).unwrap();
    assert!(broken.issues().contains(&SegmentIssue::MissingMarker));
    assert!(broken
        .issues()
        .contains(&SegmentIssue::PendingSegment { number: count + 1 }));
    assert_eq!(broken.pending().len(), 1);
}

#[test]
fn unfinished_segments_are_read_only_on_request_and_without_a_marker() {
    let temp = TempDir::new();
    let directory = record_segments(&temp.0, 40);
    let set = SegmentSet::open(&directory).unwrap();
    let last = set.segments().last().unwrap().clone();
    let partial = |number: u64| directory.join(format!("segment-{number:020}.pcapng.partial"));
    fs::rename(&last.path, partial(last.number)).unwrap();
    // One that was sealed as well, and one without a frame.
    fs::copy(&set.segments()[0].path, partial(1)).unwrap();
    fs::write(partial(last.number + 1), b"").unwrap();

    let marked = SegmentSet::open_unfinished(&directory).unwrap();
    assert_eq!(marked.segments().len(), set.segments().len() - 1);
    assert_eq!(marked.pending().len(), 3);

    fs::remove_file(directory.join("recording.complete")).unwrap();
    let sealed = SegmentSet::open(&directory).unwrap();
    assert_eq!(sealed.segments().len(), set.segments().len() - 1);
    // The process ended within a write.
    let bytes = fs::read(partial(last.number)).unwrap();
    fs::write(partial(last.number), &bytes[..bytes.len() - 5]).unwrap();
    let unfinished = SegmentSet::open_unfinished(&directory).unwrap();
    assert_eq!(unfinished.segments().len(), set.segments().len());
    assert_eq!(
        unfinished.issues(),
        [
            SegmentIssue::UnfinishedSegment {
                number: last.number
            },
            SegmentIssue::MissingMarker,
            SegmentIssue::PendingSegment { number: 1 },
            SegmentIssue::PendingSegment {
                number: last.number + 1
            },
        ]
    );
    let config = IndexConfig::default();
    let limits = ReaderLimits::default();
    let index = unfinished
        .build_index(config, limits, &CancelToken::new())
        .unwrap();
    assert_eq!(index.truncated, [last.number]);
    let mut reader = SegmentReader::new(&unfinished, index, limits).unwrap();
    let mut decoded = Vec::new();
    while let Ok(Some(frame)) = reader.next_frame() {
        decoded.push(frame.observed);
    }
    assert_eq!(decoded, frames(40)[..39]);
}

#[test]
fn trailing_missing_segment_and_bad_marker() {
    let temp = TempDir::new();
    let directory = record_segments(&temp.0, 40);
    let set = SegmentSet::open(&directory).unwrap();
    let count = set.segments().len() as u64;
    fs::remove_file(&set.segments().last().unwrap().path).unwrap();
    let trailing = SegmentSet::open(&directory).unwrap();
    assert!(trailing.issues().contains(&SegmentIssue::MissingSegments {
        first: count,
        last: count
    }));
    fs::write(directory.join("recording.complete"), "garbage").unwrap();
    let invalid = SegmentSet::open(&directory).unwrap();
    assert!(invalid.issues().contains(&SegmentIssue::InvalidMarker));
    assert!(SegmentSet::open(&directory.join("absent")).is_err());
}

#[test]
fn truncated_middle_segment_is_reported_and_reading_continues() {
    let temp = TempDir::new();
    let directory = record_segments(&temp.0, 40);
    let set = SegmentSet::open(&directory).unwrap();
    let path = set.segments()[0].path.clone();
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() - 2]).unwrap();
    let set = SegmentSet::open(&directory).unwrap();
    let index = set
        .build_index(
            IndexConfig::default(),
            ReaderLimits::default(),
            &CancelToken::new(),
        )
        .unwrap();
    assert_eq!(index.truncated, vec![1]);
    let mut reader = SegmentReader::new(&set, index.clone(), ReaderLimits::default()).unwrap();
    let mut total = 0;
    while reader.next_frame().unwrap().is_some() {
        total += 1;
    }
    assert_eq!(total, index.frames);
    assert_eq!(reader.truncated_segments(), &[1]);
    assert_eq!(set.verify_frames(&index).map(|_| ()), Some(()));
}

// ---- Review follow-ups ----

fn be_idb(options: &[u8]) -> Vec<u8> {
    let mut idb = Vec::new();
    idb.extend_from_slice(&227_u16.to_be_bytes());
    idb.extend_from_slice(&[0, 0]);
    idb.extend_from_slice(&72_u32.to_be_bytes());
    idb.extend_from_slice(options);
    block(1, &idb, true)
}

fn be_shb() -> Vec<u8> {
    let mut shb = Vec::new();
    shb.extend_from_slice(&0x1a2b_3c4d_u32.to_be_bytes());
    shb.extend_from_slice(&1_u16.to_be_bytes());
    shb.extend_from_slice(&0_u16.to_be_bytes());
    shb.extend_from_slice(&u64::MAX.to_be_bytes());
    block(0x0a0d_0d0a, &shb, true)
}

fn tsresol_option(len: u16, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&9_u16.to_be_bytes());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(value);
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend_from_slice(&[0; 4]);
    out
}

fn capture_with(options: &[u8], ticks: u64) -> Vec<u8> {
    let mut bytes = be_shb();
    bytes.extend_from_slice(&be_idb(options));
    bytes.extend_from_slice(&epb(0, ticks, &classic_packet(0x10, &[1])));
    bytes
}

#[test]
fn timestamp_resolution_base2_and_exponent_limits() {
    // 2^-10 s per tick: 2048 ticks = 2 s.
    let bytes = capture_with(&tsresol_option(1, &[0x8a]), 2048);
    assert_eq!(read_all(bytes)[0].timeline_ns, 2_000_000_000);
    // Decimal 10^-12 s (ps): 3_000_000_000_000 ticks = 3 s.
    let bytes = capture_with(&tsresol_option(1, &[12]), 3_000_000_000_000);
    assert_eq!(read_all(bytes)[0].timeline_ns, 3_000_000_000);
    // Exponents beyond the supported range are a recoverable packet error.
    for value in [31_u8, 0x80 | 65] {
        let bytes = capture_with(&tsresol_option(1, &[value]), 1);
        let mut reader = PcapNgReader::new(Cursor::new(bytes));
        let error = reader.next_frame().unwrap_err();
        assert!(!error.is_fatal(), "{value}");
        assert!(matches!(error.kind, ReadErrorKind::InvalidPacket(_)));
        assert!(reader.next_frame().unwrap().is_none());
    }
}

#[test]
fn malformed_options_and_lengths_are_fatal_block_errors() {
    // if_tsresol with a two byte value.
    let bytes = capture_with(&tsresol_option(2, &[9, 9]), 1);
    let (_, error) = error_of(bytes, ReaderLimits::default());
    assert!(matches!(error.kind, ReadErrorKind::InvalidBlock(_)));
    // Option claims more bytes than the block holds.
    let mut overrun = Vec::new();
    overrun.extend_from_slice(&9_u16.to_be_bytes());
    overrun.extend_from_slice(&200_u16.to_be_bytes());
    overrun.extend_from_slice(&[9, 0, 0, 0]);
    let (_, error) = error_of(capture_with(&overrun, 1), ReaderLimits::default());
    assert!(matches!(error.kind, ReadErrorKind::InvalidBlock(_)));

    // EPB captured length larger than the block.
    let mut bytes = be_shb();
    bytes.extend_from_slice(&be_idb(&[]));
    let at = bytes.len() as u64;
    let mut body = Vec::new();
    for field in [0_u32, 0, 1, 4096, 4096] {
        body.extend_from_slice(&field.to_be_bytes());
    }
    body.extend_from_slice(&[0; 16]);
    bytes.extend_from_slice(&block(6, &body, true));
    let (_, error) = error_of(bytes, ReaderLimits::default());
    assert_eq!(error.offset, at);
    assert!(matches!(error.kind, ReadErrorKind::InvalidBlock(_)));

    // EPB option list overruns the block.
    let mut bytes = be_shb();
    bytes.extend_from_slice(&be_idb(&[]));
    let mut body = Vec::new();
    for field in [0_u32, 0, 1, 16, 16] {
        body.extend_from_slice(&field.to_be_bytes());
    }
    body.extend_from_slice(&classic_packet(1, &[]));
    body.extend_from_slice(&1_u16.to_be_bytes());
    body.extend_from_slice(&900_u16.to_be_bytes());
    body.extend_from_slice(&[0; 4]);
    bytes.extend_from_slice(&block(6, &body, true));
    let (_, error) = error_of(bytes, ReaderLimits::default());
    assert!(matches!(error.kind, ReadErrorKind::InvalidBlock(_)));
}

#[test]
fn cancellation_interrupts_skipping_of_unknown_blocks() {
    let mut bytes = be_shb();
    bytes.extend_from_slice(&be_idb(&[]));
    for _ in 0..2000 {
        bytes.extend_from_slice(&block(0x4000_0bad, &[0; 4], true));
    }
    let token = CancelToken::new();
    token.cancel();
    let mut reader = PcapNgReader::new(Cursor::new(bytes.clone()));
    reader.set_cancel(token.clone());
    assert_eq!(
        reader.next_frame().unwrap_err().kind,
        ReadErrorKind::Cancelled
    );
    let mut reader = PcapNgReader::new(Cursor::new(bytes));
    assert_eq!(
        build_index(&mut reader, IndexConfig::default(), 0, &token).unwrap_err(),
        IndexError::Cancelled
    );
}

#[test]
fn unordered_file_seek_scans_from_start() {
    let order_ms = [100_u64, 200, 300, 50, 60, 70, 400];
    let mut bytes = be_shb();
    bytes.extend_from_slice(&be_idb(&[]));
    for ms in order_ms {
        bytes.extend_from_slice(&epb(0, ms * 1000, &classic_packet(0x10, &[1])));
    }
    let len = bytes.len() as u64;
    let config = IndexConfig {
        stride: 1,
        ..IndexConfig::default()
    };
    let mut reader = PcapNgReader::new(Cursor::new(bytes.clone()));
    let index = build_index(&mut reader, config, len, &CancelToken::new()).unwrap();
    assert!(!index.ordered);
    let mut source = FileSource::new(PcapNgReader::new(Cursor::new(bytes)), index);
    for (target_ms, want_ms) in [(250, 300), (60, 100), (401, 0), (0, 100), (350, 400)] {
        source.seek_to_time(target_ms * 1_000_000).unwrap();
        let got = source
            .next_frame()
            .unwrap()
            .map(|f| f.timeline_ns / 1_000_000);
        assert_eq!(got.unwrap_or(0), want_ms, "target {target_ms}");
    }
}

#[test]
fn oversized_or_irregular_marker_is_invalid() {
    let temp = TempDir::new();
    let directory = record_segments(&temp.0, 20);
    let marker = directory.join("recording.complete");
    assert!(SegmentSet::open(&directory).unwrap().is_complete());
    fs::write(&marker, vec![b'a'; 1 << 20]).unwrap();
    let set = SegmentSet::open(&directory).unwrap();
    assert!(set.issues().contains(&SegmentIssue::InvalidMarker));
    fs::remove_file(&marker).unwrap();
    fs::create_dir(&marker).unwrap();
    let set = SegmentSet::open(&directory).unwrap();
    assert!(set.issues().contains(&SegmentIssue::InvalidMarker));
}

#[cfg(unix)]
#[test]
fn symlinked_and_non_utf8_entries_are_reported() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let temp = TempDir::new();
    let directory = record_segments(&temp.0, 20);
    let set = SegmentSet::open(&directory).unwrap();
    let target = set.segments()[0].path.clone();
    let link = format!("segment-{:020}.pcapng", 99);
    std::os::unix::fs::symlink(&target, directory.join(&link)).unwrap();
    fs::write(
        directory.join(OsStr::from_bytes(b"segment-\xff\xfe.pcapng")),
        b"",
    )
    .unwrap();
    let set = SegmentSet::open(&directory).unwrap();
    let names: Vec<_> = set
        .issues()
        .iter()
        .filter_map(|issue| match issue {
            SegmentIssue::UnsupportedEntry { name } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&link));
    assert!(!set.is_complete());
}

fn write_be_segments(directory: &Path, groups: &[&[u64]]) {
    for (i, group) in groups.iter().enumerate() {
        let mut bytes = big_endian_header();
        for ms in *group {
            bytes.extend_from_slice(&epb(0, ms * 1000, &classic_packet(0x10, &[1])));
        }
        fs::write(
            directory.join(format!("segment-{:020}.pcapng", i + 1)),
            bytes,
        )
        .unwrap();
    }
}

#[test]
fn fallback_sequence_is_set_global_and_stable_across_seek() {
    let temp = TempDir::new();
    write_be_segments(&temp.0, &[&[1, 2, 3], &[4, 5], &[6, 7, 8]]);
    let set = SegmentSet::open(&temp.0).unwrap();
    let config = IndexConfig {
        stride: 2,
        ..IndexConfig::default()
    };
    let index = set
        .build_index(config, ReaderLimits::default(), &CancelToken::new())
        .unwrap();
    let mut reader = SegmentReader::new(&set, index, ReaderLimits::default()).unwrap();
    let mut all = Vec::new();
    while let Some(f) = reader.next_frame().unwrap() {
        all.push((f.timeline_ns / 1_000_000, f.observed.id.sequence));
    }
    assert_eq!(
        all.iter().map(|f| f.1).collect::<Vec<_>>(),
        (0..8).collect::<Vec<_>>()
    );
    for (target, want) in [(5_u64, (5, 4)), (7, (7, 6)), (3, (3, 2)), (4, (4, 3))] {
        reader.seek_to_time(target * 1_000_000).unwrap();
        let f = reader.next_frame().unwrap().unwrap();
        assert_eq!((f.timeline_ns / 1_000_000, f.observed.id.sequence), want);
    }
}

#[test]
fn fatal_error_mid_set_does_not_skip_to_next_segment() {
    let temp = TempDir::new();
    write_be_segments(&temp.0, &[&[1, 2, 3], &[4, 5, 6], &[7, 8, 9]]);
    let set = SegmentSet::open(&temp.0).unwrap();
    let index = set
        .build_index(
            IndexConfig::default(),
            ReaderLimits::default(),
            &CancelToken::new(),
        )
        .unwrap();
    // Same-length corruption after indexing: break the trailing length of
    // the second frame of segment 2.
    let path = &set.segments()[1].path;
    let mut bytes = fs::read(path).unwrap();
    let header = big_endian_header().len();
    let frame_len = epb(0, 0, &classic_packet(0x10, &[1])).len();
    let end = header + 2 * frame_len;
    bytes[end - 1] ^= 0x40;
    fs::write(path, bytes).unwrap();
    let mut reader = SegmentReader::new(&set, index, ReaderLimits::default()).unwrap();
    let mut got = Vec::new();
    let error = loop {
        match reader.next_frame() {
            Ok(Some(f)) => got.push(f.timeline_ns / 1_000_000),
            Ok(None) => panic!("error expected"),
            Err(error) => break error,
        }
    };
    assert!(matches!(error.kind, ReadErrorKind::LengthMismatch { .. }));
    assert_eq!(got, vec![1, 2, 3, 4]);
    assert!(reader.next_frame().unwrap().is_none());
    assert!(reader.next_frame().unwrap().is_none());
    assert_eq!(reader.current_segment(), None);
}

#[test]
fn imported_origin_round_trips_through_pcapng_metadata() {
    let mut event = frame(0);
    event.timestamp.origin = TimestampOrigin::Imported;
    event.timestamp.quality = TimestampQuality::Uncorrelated;
    let sink = Sink::default();
    let mut writer = PcapNgWriter::new(sink.clone(), &interfaces()).unwrap();
    writer.write_batch(&batch(&[event])).unwrap();
    writer.finalize().unwrap();
    let bytes = sink.0.lock().unwrap().clone();
    let read = read_all(bytes.clone());
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].observed.timestamp, event.timestamp);

    // An unknown origin name is rejected, not guessed.
    let mut patched = bytes;
    let at = patched
        .windows(15)
        .position(|w| w == b"origin=Imported")
        .unwrap();
    patched[at + 11..at + 15].copy_from_slice(b"ortx");
    let mut reader = PcapNgReader::new(Cursor::new(patched));
    let error = reader.next_frame().unwrap_err();
    assert!(
        matches!(error.kind, ReadErrorKind::InvalidPacket(_)),
        "{error:?}"
    );
    assert!(!error.is_fatal());
}
