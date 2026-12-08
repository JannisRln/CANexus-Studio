use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, EventDirection, Observed},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    recording::{
        pcapng::{
            rolling::{CanRecordingFilter, RollingConfig, RollingRecorder, RolloverPolicy},
            PcapNgClock, PcapNgInterface, PcapNgWriter,
        },
        recovery::{inspect_file, inspect_run, recover_file, CompletionCounts, RunState, ScanEnd},
        Recorder, RecordingPhase,
    },
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(7);
const DOMAIN: ClockDomainId = ClockDomainId::new(9);
const ANCHOR: u64 = 1_700_000_000_000_000_000;
const WAIT: Duration = Duration::from_secs(10);
static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);
const CHILD_DIR: &str = "CANEXUS_RECOVERY_CHILD_DIR";

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "canexus-recovery-{}-{}",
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

fn interfaces() -> [PcapNgInterface; 2] {
    [0, 1].map(|channel| PcapNgInterface {
        source: SOURCE,
        channel: ChannelId::new(channel),
        clock: PcapNgClock {
            domain: DOMAIN,
            resolution: TimestampResolution::new(125, 2).unwrap(),
            anchor_ticks: 0,
            anchor_unix_ns: ANCHOR,
        },
    })
}

fn observations() -> Vec<Observed<CanFrame>> {
    let script = fixtures::mixed_classic_fd();
    let mut adapter =
        VirtualCanAdapter::new(SOURCE, DOMAIN, interfaces()[0].clock.resolution, &script).unwrap();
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

fn write_capture(path: &Path) {
    let writer = PcapNgWriter::create_new(path, &interfaces()).unwrap();
    let mut recorder = Recorder::start(writer, 1, 4).unwrap();
    recorder.try_submit(batch(&observations())).unwrap();
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
}

fn reference(temp: &TempDir) -> Vec<u8> {
    let path = temp.0.join("reference.pcapng");
    write_capture(&path);
    fs::read(path).unwrap()
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

// Independent block boundary inventory for the small deterministic fixture.
fn ends(bytes: &[u8]) -> Vec<(usize, u32)> {
    let mut result = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let kind = le32(&bytes[pos..]);
        let len = le32(&bytes[pos + 4..]) as usize;
        assert!(len >= 12 && pos + len <= bytes.len());
        pos += len;
        result.push((pos, kind));
    }
    result
}

fn segment_path(directory: &Path, index: u64, pending: bool) -> PathBuf {
    let suffix = if pending { ".partial" } else { "" };
    directory.join(format!("segment-{index:020}.pcapng{suffix}"))
}

fn marker(directory: &Path, segments: u64, recorded: u64, filtered: u64, bytes: u64) {
    fs::write(
        directory.join("recording.complete"),
        format!(
            "canexus-recording-v1\nsegments={segments}\nrecorded={recorded}\nfiltered={filtered}\nbytes={bytes}\n"
        ),
    )
    .unwrap();
}

#[test]
fn every_truncated_byte_boundary_returns_only_whole_native_blocks() {
    let temp = TempDir::new();
    let full = reference(&temp);
    let boundaries = ends(&full);
    assert_eq!(boundaries.len(), 7);
    let path = temp.0.join("truncated.pcapng.partial");

    for cut in 0..=full.len() {
        fs::write(&path, &full[..cut]).unwrap();
        let report = inspect_file(&path, &NOT_CANCELLED).unwrap();
        let valid = boundaries.iter().filter(|(end, _)| *end <= cut);
        let last = valid.clone().next_back().map_or(0, |(end, _)| *end);
        let packets = valid.clone().filter(|(_, kind)| *kind == 6).count();
        let interfaces = valid.filter(|(_, kind)| *kind == 1).count();
        assert_eq!(report.valid_bytes, last as u64, "cut {cut}");
        assert_eq!(report.packets, packets as u64, "cut {cut}");
        assert_eq!(report.interfaces, interfaces as u32, "cut {cut}");
        assert_eq!(
            report.end,
            if last == cut {
                ScanEnd::EndOfFile
            } else {
                ScanEnd::Truncated
            },
            "cut {cut}"
        );
        assert_eq!(report.readable(), interfaces != 0);
    }
}

#[test]
fn recovery_copies_exact_prefix_without_mutating_source_or_existing_destination() {
    let temp = TempDir::new();
    let full = reference(&temp);
    let prefix = ends(&full)[5].0; // Three complete packets.
    let cut = prefix + 13;
    let input = temp.0.join("broken.pcapng.partial");
    let output = temp.0.join("recovered.pcapng");
    fs::write(&input, &full[..cut]).unwrap();

    let report = recover_file(&input, &output, &NOT_CANCELLED).unwrap();
    assert_eq!(report.end, ScanEnd::Truncated);
    assert_eq!(report.packets, 3);
    assert_eq!(report.valid_bytes, prefix as u64);
    assert_eq!(fs::read(&input).unwrap(), full[..cut]);
    assert_eq!(fs::read(&output).unwrap(), full[..prefix]);
    assert!(inspect_file(&output, &NOT_CANCELLED).unwrap().clean_eof());
    assert!(!temp.0.join("recovered.pcapng.recovering").exists());
    assert_eq!(
        recover_file(&input, &output, &NOT_CANCELLED)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        recover_file(&input, &input, &NOT_CANCELLED)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&output).unwrap(), full[..prefix]);
    assert_eq!(fs::read(&input).unwrap(), full[..cut]);

    let blocked = temp.0.join("blocked.pcapng");
    let pending = temp.0.join("blocked.pcapng.recovering");
    fs::write(&pending, b"preserve").unwrap();
    assert_eq!(
        recover_file(&input, &blocked, &NOT_CANCELLED)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(pending).unwrap(), b"preserve");
    assert!(!blocked.exists());
    let reserved = segment_path(&temp.0, 1, false);
    assert_eq!(
        recover_file(&input, &reserved, &NOT_CANCELLED)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(!reserved.exists());
}

#[test]
fn malformed_blocks_are_not_resynchronized_or_counted() {
    let temp = TempDir::new();
    let full = reference(&temp);
    let boundaries = ends(&full);
    let second_packet = boundaries[3].0;
    let second_end = boundaries[4].0;
    let path = temp.0.join("malformed.pcapng.partial");
    let cases: [(usize, &[u8], ScanEnd); 8] = [
        (second_end - 4, &[0, 0, 0, 0], ScanEnd::InvalidBlock),
        (second_packet + 8, &[9, 0, 0, 0], ScanEnd::InvalidBlock),
        (second_packet + 24, &[16, 0, 0, 0], ScanEnd::InvalidBlock),
        (second_packet + 28 + 5, &[0x80], ScanEnd::InvalidBlock),
        (second_packet + 28 + 6, &[1], ScanEnd::InvalidBlock),
        (
            second_packet + 28 + 72 + 2,
            &[0xff, 0xff],
            ScanEnd::InvalidBlock,
        ),
        (second_packet, &[0x77, 0, 0, 0], ScanEnd::Unsupported),
        (
            second_packet + 4,
            &[0xfc, 0xff, 0xff, 0xff],
            ScanEnd::Unsupported,
        ),
    ];
    for (offset, replacement, expected) in cases {
        let mut bytes = full.clone();
        bytes[offset..offset + replacement.len()].copy_from_slice(replacement);
        fs::write(&path, bytes).unwrap();
        let report = inspect_file(&path, &NOT_CANCELLED).unwrap();
        assert_eq!(report.end, expected, "mutation at {offset}");
        assert_eq!(report.valid_bytes, second_packet as u64);
        assert_eq!(report.packets, 1);
    }

    let mut foreign = full;
    foreign[8..12].copy_from_slice(&0x1a2b_3c4d_u32.to_be_bytes());
    fs::write(&path, foreign).unwrap();
    let report = inspect_file(&path, &NOT_CANCELLED).unwrap();
    assert_eq!(report.end, ScanEnd::Unsupported);
    assert_eq!(report.valid_bytes, 0);
    assert!(!report.readable());
}

#[test]
fn unreadable_or_cancelled_input_never_publishes_final_destination() {
    let temp = TempDir::new();
    let bad = temp.0.join("bad.pcapng");
    fs::write(&bad, b"not a capture").unwrap();
    let output = temp.0.join("bad-recovery.pcapng");
    assert_eq!(
        recover_file(&bad, &output, &NOT_CANCELLED)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(!output.exists());

    let source = temp.0.join("complete.pcapng");
    write_capture(&source);
    let cancelled = AtomicBool::new(true);
    let output = temp.0.join("cancelled.pcapng");
    assert_eq!(
        inspect_file(&source, &cancelled).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(
        recover_file(&source, &output, &cancelled)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(
        inspect_run(&temp.0, &cancelled).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert!(!output.exists());
    assert!(!temp.0.join("cancelled.pcapng.recovering").exists());
    assert_eq!(
        inspect_file(&temp.0, &NOT_CANCELLED).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
}

#[test]
fn committed_inventory_requires_exact_marker_counts_and_contiguous_segment_names() {
    let temp = TempDir::new();
    let full = reference(&temp);
    let dir = temp.0.join("run");
    fs::create_dir(&dir).unwrap();
    fs::write(segment_path(&dir, 1, false), &full).unwrap();
    fs::write(segment_path(&dir, 2, false), &full).unwrap();

    let absent = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(absent.state, RunState::Incomplete);
    assert_eq!(absent.sealed_packets, 8);
    assert_eq!(absent.sealed_segments, 2);
    assert_eq!(absent.highest_sealed_index, 2);
    assert_eq!(absent.missing_sealed_segments, 0);

    let bytes = full.len() as u64 * 2;
    marker(&dir, 2, 8, 3, bytes);
    let committed = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(committed.state, RunState::Committed);
    assert_eq!(
        committed.marker,
        Some(CompletionCounts {
            bus_events: None,
            segments: 2,
            recorded: 8,
            filtered: 3,
            bytes,
        })
    );
    assert_eq!(committed.sealed_valid_bytes, bytes);

    marker(&dir, 2, 9, 3, bytes);
    assert_eq!(
        inspect_run(&dir, &NOT_CANCELLED).unwrap().state,
        RunState::Inconsistent
    );
    marker(&dir, 2, 8, 3, bytes + 1);
    assert_eq!(
        inspect_run(&dir, &NOT_CANCELLED).unwrap().state,
        RunState::Inconsistent
    );
    marker(&dir, 2, 8, 3, bytes);
    fs::rename(segment_path(&dir, 2, false), segment_path(&dir, 3, false)).unwrap();
    let gap = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(gap.state, RunState::Inconsistent);
    assert_eq!(gap.highest_sealed_index, 3);
    assert_eq!(gap.missing_sealed_segments, 1);
}

#[test]
fn run_inspection_preserves_damaged_and_pending_artifacts_without_double_counting() {
    let temp = TempDir::new();
    let full = reference(&temp);
    let dir = temp.0.join("run");
    fs::create_dir(&dir).unwrap();
    let sealed = segment_path(&dir, 1, false);
    let pending = segment_path(&dir, 1, true);
    fs::write(&sealed, &full).unwrap();
    fs::hard_link(&sealed, &pending).unwrap();
    marker(&dir, 1, 4, 0, full.len() as u64);
    let duplicate = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(duplicate.state, RunState::Inconsistent);
    assert_eq!(duplicate.sealed_packets, 4);
    assert_eq!(duplicate.pending_packets, 4);
    assert_eq!(duplicate.pending_segments, 1);
    fs::remove_file(pending).unwrap();

    let cut = ends(&full)[5].0 + 1;
    let pending = segment_path(&dir, 2, true);
    fs::write(&pending, &full[..cut]).unwrap();
    fs::write(&sealed, &full[..cut]).unwrap();
    let damage = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(damage.state, RunState::Inconsistent);
    assert_eq!(damage.damaged_segments, 1);
    assert_eq!(damage.damaged_pending_segments, 1);
    assert_eq!(damage.sealed_packets, 3);
    assert_eq!(damage.pending_packets, 3);
    assert_eq!(damage.pending_valid_bytes, ends(&full)[5].0 as u64);
    assert_eq!(fs::read(sealed).unwrap(), full[..cut]);
    assert_eq!(fs::read(pending).unwrap(), full[..cut]);
    fs::remove_file(dir.join("recording.complete")).unwrap();
    assert_eq!(
        inspect_run(&dir, &NOT_CANCELLED).unwrap().state,
        RunState::Incomplete
    );
}

#[test]
fn empty_run_and_marker_corruption_are_distinguished() {
    let temp = TempDir::new();
    let dir = temp.0.join("empty");
    fs::create_dir(&dir).unwrap();
    assert_eq!(
        inspect_run(&dir, &NOT_CANCELLED).unwrap().state,
        RunState::Incomplete
    );
    marker(&dir, 0, 0, 12, 0);
    assert_eq!(
        inspect_run(&dir, &NOT_CANCELLED).unwrap().state,
        RunState::Committed
    );
    let final_marker = dir.join("recording.complete");
    let pending_marker = dir.join("recording.complete.partial");
    fs::hard_link(&final_marker, &pending_marker).unwrap();
    let duplicate = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(duplicate.state, RunState::Committed);
    assert!(duplicate.pending_marker);
    fs::remove_file(&pending_marker).unwrap();
    fs::write(&pending_marker, b"bad").unwrap();
    assert_eq!(
        inspect_run(&dir, &NOT_CANCELLED).unwrap().state,
        RunState::Inconsistent
    );
    fs::remove_file(pending_marker).unwrap();
    for contents in [
        b"canexus-recording-v2\nsegments=0\nrecorded=0\nfiltered=0\nbytes=0\n".as_slice(),
        b"canexus-recording-v1\nsegments=0\nrecorded=0\nfiltered=0\nbytes=0",
        b"canexus-recording-v1\nsegments=0\nrecorded=0\nfiltered=0\nbytes=0\nextra=1\n",
        &[b'x'; 257],
    ] {
        fs::write(&final_marker, contents).unwrap();
        let report = inspect_run(&dir, &NOT_CANCELLED).unwrap();
        assert_eq!(report.state, RunState::Inconsistent);
        assert!(report.marker.is_none());
    }
    marker(&dir, 0, 0, 0, 0);
    fs::create_dir(segment_path(&dir, 1, false)).unwrap();
    let report = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(report.state, RunState::Inconsistent);
    assert_eq!(report.unexpected_entries, 1);
}

#[test]
fn scanner_crosses_many_io_buffers_without_losing_packet_boundaries() {
    use std::io::Write;

    let temp = TempDir::new();
    let full = reference(&temp);
    let header_end = ends(&full)[2].0;
    let path = temp.0.join("large.pcapng");
    let mut file = fs::File::create(&path).unwrap();
    file.write_all(&full[..header_end]).unwrap();
    for _ in 0..1000 {
        file.write_all(&full[header_end..]).unwrap();
    }
    drop(file);
    let expected_bytes = header_end + (full.len() - header_end) * 1000;
    let report = inspect_file(&path, &NOT_CANCELLED).unwrap();
    assert!(report.clean_eof());
    assert_eq!(report.packets, 4000);
    assert_eq!(report.valid_bytes, expected_bytes as u64);
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "child process fixture invoked by the interruption test"]
fn interrupted_writer_child_fixture() {
    let Some(directory) = std::env::var_os(CHILD_DIR).map(PathBuf::from) else {
        return;
    };
    let run = directory.join("run");
    let writer = PcapNgWriter::create_new(&segment_path(&run, 1, true), &interfaces()).unwrap();
    let mut recorder = Recorder::start(writer, 1, 4).unwrap();
    recorder.try_submit(batch(&observations())).unwrap();
    let started = Instant::now();
    loop {
        let status = recorder.status();
        if status.written_events == 4 {
            break;
        }
        assert_eq!(status.phase, RecordingPhase::Recording);
        assert!(started.elapsed() < WAIT);
        thread::yield_now();
    }
    // A real recorder remains alive and has flushed its batch, but neither
    // finish nor file finalization nor run marker publication has occurred.
    fs::write(directory.join("ready"), b"ready").unwrap();
    loop {
        assert_eq!(recorder.status().phase, RecordingPhase::Recording);
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn killed_writer_is_incomplete_and_its_flushed_prefix_remains_recoverable() {
    let temp = TempDir::new();
    let run = temp.0.join("run");
    fs::create_dir(&run).unwrap();
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "interrupted_writer_child_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_DIR, &temp.0)
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let started = Instant::now();
    while !temp.0.join("ready").exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "child exited before writing"
        );
        assert!(
            started.elapsed() < WAIT,
            "child did not publish its ready file"
        );
        thread::sleep(Duration::from_millis(10));
    }
    child.0.kill().unwrap();
    assert!(!child.0.wait().unwrap().success());

    let report = inspect_run(&run, &NOT_CANCELLED).unwrap();
    assert_eq!(report.state, RunState::Incomplete);
    assert_eq!(report.pending_segments, 1);
    assert_eq!(report.pending_packets, 4);
    assert_eq!(report.sealed_segments, 0);
    assert!(!run.join("recording.complete").exists());

    let source = segment_path(&run, 1, true);
    let original = fs::read(&source).unwrap();
    let output = temp.0.join("recovered.pcapng");
    let result = recover_file(&source, &output, &NOT_CANCELLED).unwrap();
    assert!(result.clean_eof());
    assert_eq!(result.packets, 4);
    assert_eq!(fs::read(output).unwrap(), original);
    assert_eq!(fs::read(source).unwrap(), original);
    assert!(!run.join("recording.complete").exists());
}

#[test]
#[ignore = "requires Wireshark TShark on PATH"]
fn third_party_reader_opens_salvaged_prefix() {
    let temp = TempDir::new();
    let full = reference(&temp);
    let cut = ends(&full)[5].0 + 13;
    let input = temp.0.join("broken.pcapng.partial");
    let recovered = temp.0.join("recovered.pcapng");
    fs::write(&input, &full[..cut]).unwrap();
    let report = recover_file(&input, &recovered, &NOT_CANCELLED).unwrap();
    assert_eq!(report.packets, 3);

    let output = Command::new("tshark")
        .arg("-r")
        .arg(recovered)
        .args([
            "-T",
            "fields",
            "-e",
            "frame.time_epoch",
            "-e",
            "frame.interface_id",
            "-e",
            "frame.cap_len",
        ])
        .output()
        .expect("install TShark");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        [
            "1700000000.000000000\t0\t16",
            "1700000000.000000625\t1\t72",
            "1700000000.000000625\t0\t16",
        ]
    );
}

#[test]
fn actual_rolling_recording_and_completion_marker_reconcile_after_stop() {
    let temp = TempDir::new();
    let full = reference(&temp);
    let boundaries = ends(&full);
    let header = boundaries[2].0;
    let largest = boundaries[2..]
        .windows(2)
        .map(|pair| pair[1].0 - pair[0].0)
        .max()
        .unwrap();
    let dir = temp.0.join("rolling");
    let mut recorder = RollingRecorder::start(RollingConfig {
        directory: dir.clone(),
        interfaces: interfaces().to_vec(),
        filter: CanRecordingFilter {
            direction: Some(EventDirection::Rx),
            ..CanRecordingFilter::default()
        },
        rollover: RolloverPolicy {
            max_bytes: Some((header + largest) as u64),
            max_duration: None,
        },
        buffer_budget: BatchBudget::new(64 * 1024 + 512),
        queue_batches: 2,
        max_events_per_batch: 4,
    })
    .unwrap();
    recorder.try_submit(batch(&observations())).unwrap();
    assert_eq!(recorder.finish(WAIT).phase, RecordingPhase::Complete);
    let stats = recorder.segment_status();
    assert!(stats.sealed_segments > 1);
    assert_eq!(stats.sealed_events, 3);
    assert_eq!(stats.filtered_events, 1);
    let uncommitted = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(uncommitted.state, RunState::Incomplete);
    assert_eq!(uncommitted.sealed_packets, 3);
    recorder.publish_completion().unwrap();
    let committed = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(committed.state, RunState::Committed);
    assert_eq!(
        committed.marker,
        Some(CompletionCounts {
            bus_events: None,
            segments: stats.sealed_segments,
            recorded: 3,
            filtered: 1,
            bytes: stats.sealed_bytes,
        })
    );

    // Removing a finalized segment cannot leave a run marked committed.
    fs::remove_file(segment_path(&dir, 1, false)).unwrap();
    let missing = inspect_run(&dir, &NOT_CANCELLED).unwrap();
    assert_eq!(missing.state, RunState::Inconsistent);
    assert_eq!(missing.missing_sealed_segments, 1);
}
