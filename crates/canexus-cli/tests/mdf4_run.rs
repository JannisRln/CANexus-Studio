//! Process-level tests of native MDF4 directory inspection and virtual replay.
use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    interchange::{
        mdf4::{Mdf4TimeEncoding, Mdf4Writer, Mdf4WriterOptions},
        TimeOrigin,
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
                "canexus-cli-mdf4-run-{}-{}",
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

fn cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(args)
        .output()
        .expect("CLI starts")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn ok(args: &[&str]) -> String {
    let output = cli(args);
    assert!(output.status.success(), "{args:?}: {}", stderr(&output));
    stdout(&output)
}

fn fail(args: &[&str]) -> Output {
    let output = cli(args);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{args:?}: {}",
        stderr(&output)
    );
    output
}

fn segment_path(directory: &Path, index: u64) -> PathBuf {
    directory.join(format!("segment-{index:020}.mf4"))
}

// Actual integer-master native writer, with two files and a reconciled marker.
fn fixture(directory: &Path, times: [u64; 4]) {
    fs::create_dir(directory).unwrap();
    let mut bytes = 0;
    for segment in 1..=2 {
        let path = segment_path(directory, segment);
        let mut writer = Mdf4Writer::new(
            File::create(&path).unwrap(),
            &Mdf4WriterOptions {
                origin: TimeOrigin::Raw,
                time: Mdf4TimeEncoding::Uint64Nanoseconds,
                ..Mdf4WriterOptions::default()
            },
        )
        .unwrap();
        for ordinal in (segment - 1) * 2..segment * 2 {
            let flags = if ordinal == 1 {
                CanFrameFlags::FD
            } else if ordinal == 2 {
                CanFrameFlags {
                    remote: true,
                    ..CanFrameFlags::CLASSIC
                }
            } else {
                CanFrameFlags::CLASSIC
            };
            let payload = [ordinal as u8; 12];
            let (dlc, data) = if ordinal == 1 {
                (9, &payload[..])
            } else if ordinal == 2 {
                (8, &payload[..0])
            } else {
                (2, &payload[..2])
            };
            let event = Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    sequence: ordinal,
                },
                channel: ChannelId::new((ordinal / 2) as u32),
                timestamp: EventTimestamp::new(
                    times[ordinal as usize],
                    ClockDomainId::new(2),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Estimated,
                ),
                direction: if ordinal == 2 {
                    EventDirection::Tx
                } else {
                    EventDirection::Rx
                },
                value: CanFrame::new(
                    CanId::standard(0x123 + ordinal as u16).unwrap(),
                    flags,
                    dlc,
                    data,
                )
                .unwrap(),
            };
            writer.write_frame(&event).unwrap();
        }
        writer.finish().unwrap().sync_all().unwrap();
        bytes += fs::metadata(path).unwrap().len();
    }
    fs::write(
        directory.join("mdf4-recording.complete"),
        format!("canexus-mdf4-recording-v1\nsegments=2\nrecorded=4\nfiltered=0\nbytes={bytes}\n"),
    )
    .unwrap();
}

const TIMES: [u64; 4] = [1_000_000_000, 1_100_000_000, 1_200_000_000, 1_300_000_000];

#[test]
fn committed_mdf4_run_replay_reuses_cache_and_supports_segment_crossing_range_loop() {
    let temp = TempDir::new();
    let directory = temp.0.join("recording");
    fixture(&directory, TIMES);
    let path = directory.to_str().unwrap();
    let marker = fs::read(directory.join("mdf4-recording.complete")).unwrap();
    let before = fs::read(segment_path(&directory, 1)).unwrap();
    let inspected = ok(&["recording-inspect-mdf4-run", path]);
    assert!(inspected.contains("format=MDF4\tstate=Committed"));
    assert!(inspected.contains("sealed_segments=2\tsealed_frames=4"));

    let direct = ok(&["replay", path, "--max", "--json"]);
    assert!(direct.contains("\"frames_emitted\":4"));
    assert!(direct.contains("\"index_origin\":\"built\""));
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);

    let cache = temp.0.join("run.cnxmfi");
    let cache_path = cache.to_str().unwrap();
    let args = [
        "replay",
        path,
        "--max",
        "--json",
        "--mdf4-index-cache",
        cache_path,
    ];
    assert!(ok(&args).contains("\"index_origin\":\"rebuilt\""));
    let cached = ok(&args);
    assert!(cached.contains("\"index_origin\":\"cache\""));
    assert!(cached.contains("\"frames_emitted\":4"));
    fs::write(&cache, b"broken index").unwrap();
    assert!(ok(&args).contains("\"index_origin\":\"rebuilt\""));

    let output = temp.0.join("selected.csv");
    let json = ok(&[
        "replay",
        path,
        "--max",
        "--json",
        "--mdf4-index-cache",
        cache_path,
        "--range",
        "0.1",
        "0.2",
        "--loop",
        "3",
        "--channel-map",
        "0=7",
        "1=8",
        "--output",
        output.to_str().unwrap(),
    ]);
    assert!(json.contains("\"frames_emitted\":6"));
    assert!(json.contains("\"loop_iterations\":3"));
    assert!(json.contains("\"7\":3") && json.contains("\"8\":3"));
    assert!(json.contains("\"index_origin\":\"cache\""));
    let exported = fs::read_to_string(&output).unwrap();
    let rows: Vec<_> = exported.lines().skip(1).collect();
    let expected = [
        "1.100000000,8,124,0,fd,Rx,9,12,0,0,0,010101010101010101010101",
        "1.200000000,9,125,0,classic,Tx,8,0,0,0,1,",
    ];
    assert_eq!(rows, expected.repeat(3));
    assert_eq!(fs::read(segment_path(&directory, 1)).unwrap(), before);
    assert_eq!(
        fs::read(directory.join("mdf4-recording.complete")).unwrap(),
        marker
    );
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);
}

#[test]
fn incomplete_and_mixed_mdf4_runs_fail_closed_without_output() {
    let temp = TempDir::new();
    let directory = temp.0.join("recording");
    fixture(&directory, TIMES);
    let path = directory.to_str().unwrap();
    let marker = directory.join("mdf4-recording.complete");
    let marker_bytes = fs::read(&marker).unwrap();
    fs::remove_file(&marker).unwrap();
    let inspection = fail(&["recording-inspect-mdf4-run", path]);
    assert!(stdout(&inspection).contains("state=Incomplete"));
    assert!(stdout(&inspection).contains("readable_prefix_segments=2"));
    let output = temp.0.join("forbidden.csv");
    let args = [
        "replay",
        path,
        "--max",
        "--output",
        output.to_str().unwrap(),
    ];
    assert!(stderr(&fail(&args)).contains("cannot index MDF4 run"));
    assert!(!output.exists());
    fs::write(&marker, marker_bytes).unwrap();
    fs::write(
        directory.join("segment-00000000000000000003.mf4.partial"),
        b"broken",
    )
    .unwrap();
    let inspection = fail(&["recording-inspect-mdf4-run", path]);
    assert!(stdout(&inspection).contains("state=Inconsistent"));
    assert!(stdout(&inspection).contains("pending_segments=1"));
    fail(&args);
    assert!(!output.exists());
    fs::remove_file(directory.join("segment-00000000000000000003.mf4.partial")).unwrap();
    fs::write(
        directory.join("segment-00000000000000000003.pcapng"),
        b"mixed",
    )
    .unwrap();
    fail(&args);
    assert!(!output.exists());
}

#[test]
fn replay_rejects_source_directory_mutation_and_unordered_time() {
    let temp = TempDir::new();
    let directory = temp.0.join("recording");
    fixture(&directory, TIMES);
    let path = directory.to_str().unwrap();
    let output = directory.join("output.csv");
    assert!(stderr(&fail(&[
        "replay",
        path,
        "--max",
        "--output",
        output.to_str().unwrap()
    ]))
    .contains("outside the recording directory"));
    let cache = directory.join("run.cnxmfi");
    fail(&[
        "replay",
        path,
        "--max",
        "--mdf4-index-cache",
        cache.to_str().unwrap(),
    ]);
    assert!(!output.exists() && !cache.exists());
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 3);

    let unordered = temp.0.join("unordered");
    fixture(&unordered, [TIMES[0], TIMES[2], TIMES[1], TIMES[3]]);
    assert!(
        stderr(&fail(&["replay", unordered.to_str().unwrap(), "--max"]))
            .contains("unordered timestamps")
    );

    let single = segment_path(&directory, 1);
    let external = temp.0.join("single.cnxmfi");
    assert!(stderr(&fail(&[
        "replay",
        single.to_str().unwrap(),
        "--max",
        "--mdf4-index-cache",
        external.to_str().unwrap()
    ]))
    .contains("only for native MDF4 recording directories"));
    assert!(!external.exists());
    let usage = cli(&["replay", path, "--mdf4-index-cache", "invalid.mf4"]);
    assert_eq!(usage.status.code(), Some(2));
}
