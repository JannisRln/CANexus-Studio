use std::{
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        pcapng::{PcapNgClock, PcapNgInterface, PcapNgWriter},
        Recorder, RecordingFailure, RecordingPhase, RecordingWriter,
    },
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(7);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);
const ANCHOR: u64 = 1_700_000_000_000_000_000;
const WAIT: Duration = Duration::from_secs(5);

fn clock() -> PcapNgClock {
    PcapNgClock {
        domain: DOMAIN,
        resolution: TimestampResolution::new(125, 2).unwrap(),
        anchor_ticks: 0,
        anchor_unix_ns: ANCHOR,
    }
}

fn interfaces() -> [PcapNgInterface; 2] {
    [0, 1].map(|channel| PcapNgInterface {
        source: SOURCE,
        channel: ChannelId::new(channel),
        clock: clock(),
    })
}

fn observations() -> Vec<Observed<CanFrame>> {
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(SOURCE, DOMAIN, clock().resolution, &script).unwrap();
    adapter.start().unwrap();
    adapter.advance_to(25).unwrap();
    (0..script.len())
        .map(|_| adapter.next_due().unwrap().unwrap())
        .collect()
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

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "canexus-pcapng-{}-{}",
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

fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes[..2].try_into().unwrap())
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

// Independent byte-level fixture reader: no encoder helpers or constants.
fn blocks(mut bytes: &[u8]) -> Vec<(u32, &[u8])> {
    let mut output = Vec::new();
    while !bytes.is_empty() {
        let kind = le32(bytes);
        let len = le32(&bytes[4..]) as usize;
        assert!(len >= 12 && len.is_multiple_of(4) && len <= bytes.len());
        assert_eq!(le32(&bytes[len - 4..]), len as u32);
        output.push((kind, &bytes[8..len - 4]));
        bytes = &bytes[len..];
    }
    output
}

fn options(mut bytes: &[u8]) -> Vec<(u16, &[u8])> {
    let mut output = Vec::new();
    loop {
        let code = le16(bytes);
        let len = usize::from(le16(&bytes[2..]));
        if code == 0 {
            assert_eq!(len, 0);
            assert_eq!(bytes.len(), 4);
            return output;
        }
        let padded = len.next_multiple_of(4);
        assert!(bytes[4 + len..4 + padded].iter().all(|&b| b == 0));
        output.push((code, &bytes[4..4 + len]));
        bytes = &bytes[4 + padded..];
    }
}

fn verify_fixture(bytes: &[u8]) {
    let blocks = blocks(bytes);
    assert_eq!(
        blocks.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
        [0x0a0d_0d0a, 1, 1, 6, 6, 6, 6]
    );
    let section = blocks[0].1;
    assert_eq!(section.len(), 16);
    assert_eq!(le32(section), 0x1a2b_3c4d);
    assert_eq!(le16(&section[4..]), 1);
    assert_eq!(le16(&section[6..]), 0);
    assert_eq!(&section[8..], &[0xff; 8]);
    for (index, (_, body)) in blocks[1..3].iter().enumerate() {
        assert_eq!(le16(body), 227);
        assert_eq!(le16(&body[2..]), 0);
        assert_eq!(le32(&body[4..]), 72);
        let opts = options(&body[8..]);
        let name = format!("source-7/channel-{index}");
        assert_eq!(opts, [(2, name.as_bytes()), (9, &[9])]);
    }

    let expected = [
        (0, 0, 16, 0x0000_0123_u32, 2, 0, 1, 0),
        (1, 625, 72, 0x801a_bcde, 64, 5, 1, 10),
        (0, 625, 16, 0x4000_0456, 8, 0, 2, 10),
        (1, 1562, 16, 0, 0, 0, 1, 25),
    ];
    for (index, ((_, body), expected)) in blocks[3..].iter().zip(expected).enumerate() {
        let (interface, ns, len, id, data_len, fd_flags, direction, ticks) = expected;
        assert_eq!(le32(body), interface);
        assert_eq!(
            (u64::from(le32(&body[4..])) << 32) | u64::from(le32(&body[8..])),
            ANCHOR + ns
        );
        assert_eq!(le32(&body[12..]), len);
        assert_eq!(le32(&body[16..]), len);
        let packet = &body[20..20 + len as usize];
        assert_eq!(&packet[..4], &id.to_be_bytes());
        assert_eq!(packet[4], data_len);
        assert_eq!(packet[5], fd_flags);
        assert_eq!(&packet[6..8], &[0, 0]);
        match index {
            0 => assert_eq!(&packet[8..], &[0x12, 0x34, 0, 0, 0, 0, 0, 0]),
            1 => assert_eq!(&packet[8..], &[0xa5; 64]),
            _ => assert_eq!(&packet[8..], &[0; 8]),
        }
        let opts = options(&body[20 + len as usize..]);
        assert_eq!(opts.len(), 2);
        assert_eq!(opts[0].0, 2);
        assert_eq!(le32(opts[0].1), direction);
        assert_eq!(opts[1].0, 1);
        assert_eq!(
            std::str::from_utf8(opts[1].1).unwrap(),
            format!(
                "canexus-v1 sequence={index} ticks={ticks} domain=9 tick_ns=125/2 origin=Synthetic quality=Uncorrelated"
            )
        );
    }
}

#[test]
fn virtual_session_records_real_file_and_preserves_independent_trace() {
    let temp = TempDir::new();
    let path = temp.0.join("fixture.pcapng.partial");
    let writer = PcapNgWriter::create_new(&path, &interfaces()).unwrap();
    let initial_size = fs::metadata(&path).unwrap().len();
    assert!(initial_size > 0);
    let mut recorder = Recorder::start(writer, 2, 2).unwrap();

    let config = SessionConfig {
        ingest: IngestConfig::new(2, 2, 3).unwrap(),
        flush_after: Duration::from_millis(1),
        stop_grace: WAIT,
        clock: FlushClock::Manual,
    };
    let charge = BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap();
    let budget = BatchBudget::new(charge * 4);
    let session = CaptureSession::start(config, budget, &[SOURCE]).unwrap();
    let trace = session.subscribe(SOURCE, 2).unwrap();
    let routing = session.subscribe(SOURCE, 2).unwrap();
    let script = fixtures::mixed_classic_fd();
    let mut adapter = VirtualCanAdapter::new(SOURCE, DOMAIN, clock().resolution, &script).unwrap();
    adapter.start().unwrap();
    let input = session.input();

    // Publish a sparse first batch before further input.
    assert!(input
        .poll_virtual(input.generation(), &mut adapter, 0)
        .unwrap());
    session.advance_clock(config.flush_after).unwrap();
    let delivery = routing.recv_timeout(WAIT).unwrap();
    let displayed = trace.recv_timeout(WAIT).unwrap();
    assert!(delivery.batch.shares_storage_with(&displayed.batch));
    recorder.try_submit(delivery.batch).unwrap();
    drop(displayed);

    let started = Instant::now();
    while recorder.status().written_events == 0 {
        assert!(started.elapsed() < WAIT);
        thread::yield_now();
    }
    assert!(fs::metadata(&path).unwrap().len() > initial_size);

    for _ in 0..3 {
        assert!(input
            .poll_virtual(input.generation(), &mut adapter, 25)
            .unwrap());
    }
    session.advance_clock(config.flush_after * 2).unwrap();

    for count in [2, 1] {
        let delivery = routing.recv_timeout(WAIT).unwrap();
        let displayed = trace.recv_timeout(WAIT).unwrap();
        assert_eq!(delivery.batch.len(), count);
        assert!(delivery.batch.shares_storage_with(&displayed.batch));
        recorder.try_submit(delivery.batch).unwrap();
    }
    let stopped = session.stop();
    assert!(!stopped.incomplete_delivery);
    assert_eq!(stopped.sources[0].ingest.accepted_events, 4);
    assert_eq!(stopped.sources[0].ingest.rejected_events, 0);
    let done = recorder.finish(WAIT);
    assert_eq!(done.phase, RecordingPhase::Complete);
    assert_eq!(done.written_events, 4);
    verify_fixture(&fs::read(&path).unwrap());
}

#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    remaining: Option<usize>,
    flushes: usize,
    fail_flush_at: Option<usize>,
}

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Output>>);

impl Write for Sink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut output = self.0.lock().unwrap();
        let count = output
            .remaining
            .map_or(data.len(), |left| left.min(data.len()));
        if count == 0 && !data.is_empty() {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        output.bytes.extend_from_slice(&data[..count]);
        if let Some(remaining) = &mut output.remaining {
            *remaining -= count;
        }
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut output = self.0.lock().unwrap();
        output.flushes += 1;
        if output.fail_flush_at == Some(output.flushes) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        Ok(())
    }
}

#[test]
fn write_and_finalize_failures_never_report_complete() {
    for fail_write in [true, false] {
        let sink = Sink::default();
        let writer = PcapNgWriter::new(sink.clone(), &interfaces()).unwrap();
        if fail_write {
            // Simulate partial OS writes followed by a full destination.
            sink.0.lock().unwrap().remaining = Some(7);
        } else {
            sink.0.lock().unwrap().fail_flush_at = Some(3);
        }
        let mut recorder = Recorder::start(writer, 1, 4).unwrap();
        recorder.try_submit(batch(&observations())).unwrap();
        let done = recorder.finish(WAIT);
        let expected = if fail_write {
            RecordingFailure::Write(io::ErrorKind::StorageFull)
        } else {
            RecordingFailure::Finalize(io::ErrorKind::PermissionDenied)
        };
        assert_eq!(done.phase, RecordingPhase::Incomplete(expected));
        assert_eq!(done.written_events, if fail_write { 0 } else { 4 });
    }
}

#[test]
fn unknown_interface_and_discontinuous_clock_fail_closed() {
    for unknown_channel in [true, false] {
        let sink = Sink::default();
        let mut writer = PcapNgWriter::new(sink.clone(), &interfaces()).unwrap();
        let initial_size = sink.0.lock().unwrap().bytes.len();
        let mut event = observations()[0];
        if unknown_channel {
            event.channel = ChannelId::new(99);
        } else {
            event.timestamp.quality = TimestampQuality::Discontinuous;
        }
        assert_eq!(
            writer.write_batch(&batch(&[event])).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(writer.write_batch(&batch(&observations())).is_err());
        assert!(writer.finalize().is_err());
        assert_eq!(sink.0.lock().unwrap().bytes.len(), initial_size);
    }
}

#[test]
fn invalid_configuration_does_not_create_or_overwrite_files() {
    let temp = TempDir::new();
    let path = temp.0.join("recording.pcapng.partial");
    let interface = interfaces()[0];
    assert!(PcapNgWriter::create_new(&path, &[]).is_err());
    assert!(PcapNgWriter::create_new(&path, &[interface; 2]).is_err());
    assert!(PcapNgWriter::create_new(&path, &vec![interface; 4097]).is_err());
    assert!(!path.exists());
    fs::write(&path, b"existing").unwrap();
    let error = PcapNgWriter::create_new(&path, &interfaces())
        .err()
        .unwrap();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap(), b"existing");
}

#[test]
fn equal_channels_from_distinct_sources_and_small_fd_frames_remain_distinct() {
    let sink = Sink::default();
    let first = interfaces()[0];
    let second = PcapNgInterface {
        source: SourceId::new(8),
        ..first
    };
    let mut writer = PcapNgWriter::new(sink.clone(), &[first, second]).unwrap();
    let mut event = observations()[0];
    event.value = CanFrame::new(
        CanId::extended(0x123).unwrap(),
        CanFrameFlags {
            error_state_indicator: true,
            ..CanFrameFlags::FD
        },
        0,
        &[],
    )
    .unwrap();
    writer.write_batch(&batch(&[event])).unwrap();
    event.id = RawEventId {
        source: second.source,
        sequence: 0,
    };
    event.direction = EventDirection::Tx;
    writer.write_batch(&batch(&[event])).unwrap();
    writer.finalize().unwrap();

    let output = sink.0.lock().unwrap();
    let blocks = blocks(&output.bytes);
    assert_eq!(blocks.len(), 5);
    for (interface, (_, packet)) in blocks[3..].iter().enumerate() {
        assert_eq!(le32(packet), interface as u32);
        assert_eq!(le32(&packet[12..]), 72);
        assert_eq!(&packet[20..24], &[0x80, 0, 1, 0x23]);
        assert_eq!(&packet[24..28], &[0, 6, 0, 0]);
        assert_eq!(le32(options(&packet[92..])[0].1), interface as u32 + 1);
    }
}

#[test]
fn clock_mapping_handles_fractional_negative_offsets_and_overflow() {
    let mapping = PcapNgClock {
        anchor_ticks: 10,
        anchor_unix_ns: 1000,
        ..clock()
    };
    let stamp = EventTimestamp::new(
        9,
        DOMAIN,
        mapping.resolution,
        TimestampOrigin::Hardware,
        TimestampQuality::Estimated,
    );
    assert_eq!(mapping.unix_ns(stamp).unwrap(), 937);
    assert_eq!(
        mapping
            .unix_ns(EventTimestamp { ticks: 11, ..stamp })
            .unwrap(),
        1062
    );
    assert!(mapping
        .unix_ns(EventTimestamp {
            domain: ClockDomainId::new(10),
            ..stamp
        })
        .is_err());
    assert!(mapping
        .unix_ns(EventTimestamp {
            resolution: TimestampResolution::new(1, 1).unwrap(),
            ..stamp
        })
        .is_err());
    assert!(PcapNgClock {
        anchor_unix_ns: 0,
        ..mapping
    }
    .unix_ns(stamp)
    .is_err());
    assert!(PcapNgClock {
        anchor_unix_ns: u64::MAX,
        ..mapping
    }
    .unix_ns(EventTimestamp { ticks: 11, ..stamp })
    .is_err());
    assert!(mapping
        .unix_ns(EventTimestamp {
            ticks: u64::MAX,
            ..stamp
        })
        .is_err());
}

#[test]
#[ignore = "requires a recent Wireshark TShark executable on PATH"]
fn third_party_reader_opens_capture_with_expected_timestamps_and_interfaces() {
    let temp = TempDir::new();
    let path = temp.0.join("external.pcapng");
    let writer = PcapNgWriter::create_new(&path, &interfaces()).unwrap();
    let mut recorder = Recorder::start(writer, 1, 4).unwrap();
    recorder.try_submit(batch(&observations())).unwrap();
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);

    let output = std::process::Command::new("tshark")
        .arg("-r")
        .arg(&path)
        .args([
            "-T",
            "fields",
            "-e",
            "frame.interface_id",
            "-e",
            "frame.time_epoch",
            "-e",
            "frame.cap_len",
            "-e",
            "frame.protocols",
        ])
        .output()
        .expect("install TShark to run the independent-reader test");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<_> = stdout.lines().collect();
    let expected = [
        ["0", "1700000000.000000000", "16"],
        ["1", "1700000000.000000625", "72"],
        ["0", "1700000000.000000625", "16"],
        ["1", "1700000000.000001562", "16"],
    ];
    assert_eq!(lines.len(), expected.len());
    for (line, expected) in lines.into_iter().zip(expected) {
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(&fields[..3], &expected);
        assert!(fields[3].contains("can"));
        assert!(!fields[3].contains("malformed"));
    }
}
