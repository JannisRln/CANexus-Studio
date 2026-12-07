//! DEV-030 cross-process evidence: two separate OS processes run a
//! [`TraceSpill`] in the same caller-supplied cache directory.
//!
//! The test binary re-executes itself (child fixture `xproc_child`, selected
//! by environment variables) and is driven over stdin/stdout, one command per
//! line, so every step is a handshake and no assertion depends on sleeps
//! except the bounded wait for a dead directory to age past the injected
//! stale threshold.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant, SystemTime},
};

use super::{
    fault_tests::{clock, config, wait_until, ChildGuard, TempRoot, PER_BATCH, SOURCE, WAIT},
    sweep_stale, sweep_stale_at, SpillQuery, TraceSpill,
};
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    time::{EventTimestamp, TimestampOrigin, TimestampQuality},
};

const ENV_CACHE: &str = "CANEXUS_XPROC_CACHE";
const ENV_MARKER: &str = "CANEXUS_XPROC_MARKER";
const ENV_QUOTA: &str = "CANEXUS_XPROC_QUOTA";
const PREFIX: &str = "XPROC ";
/// Threshold for every sweep that must keep both directories: far above any
/// plausible scheduler stall, so those assertions cannot be timing-flaky.
const KEEP_AGE: Duration = Duration::from_secs(60);
/// Threshold of the one sweep that must remove the dead process' leftover.
/// It runs inside a single child immediately after a write (no IPC in the
/// window), so only an in-process stall above this value could fail it.
const STALE_AGE_TEST: Duration = Duration::from_millis(2000);

/// Event owned by one process: the identifier and first payload byte carry the
/// owner marker so a foreign row is detectable.
fn owned_event(marker: u8, sequence: u64) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            sequence,
            super::fault_tests::DOMAIN,
            clock().resolution,
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x100 + u16::from(marker)).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[marker, sequence as u8],
        )
        .unwrap(),
    }
}

fn owned_batch(marker: u8, index: u64) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(PER_BATCH as usize, 1, 1).unwrap();
    let mut ingest = BoundedIngest::new(SOURCE, config);
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for offset in 0..PER_BATCH {
        ingest
            .push(owned_event(marker, index * PER_BATCH + offset))
            .unwrap();
    }
    receiver.recv_timeout(WAIT).unwrap()
}

fn reply(text: &str) {
    println!("{PREFIX}{text}");
}

/// Child fixture: runs one spill in the shared cache and serves commands from
/// stdin. Invoked by the parent test only (ignored otherwise).
#[test]
#[ignore = "child process fixture invoked by the cross-process test"]
fn xproc_child() {
    let (Some(cache), Some(marker), Some(quota)) = (
        std::env::var_os(ENV_CACHE).map(PathBuf::from),
        std::env::var(ENV_MARKER)
            .ok()
            .and_then(|v| v.parse::<u8>().ok()),
        std::env::var(ENV_QUOTA)
            .ok()
            .and_then(|v| v.parse::<u64>().ok()),
    ) else {
        return;
    };
    let mut cfg = config(&cache);
    cfg.quota_bytes = quota;
    cfg.segment_bytes = 4096;
    let spill = TraceSpill::start(cfg).unwrap();
    let sink = spill.sink();
    let mut next_batch = 0_u64;
    reply(&format!("ready {}", spill.directory().display()));
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let mut words = line.split_whitespace();
        match (words.next(), words.next()) {
            (Some("write"), Some(count)) => {
                for _ in 0..count.parse::<u64>().unwrap() {
                    sink.submit(owned_batch(marker, next_batch)).unwrap();
                    next_batch += 1;
                    let target = next_batch;
                    wait_until(|| spill.stats().written_batches == target);
                }
                reply("wrote");
            }
            (Some("sweep"), Some(millis)) => {
                sweep_stale(&cache, Duration::from_millis(millis.parse().unwrap()));
                reply("swept");
            }
            (Some("touch_sweep"), Some(millis)) => {
                // Write one batch (flushed to the segment, refreshing its
                // mtime), then sweep in-process with nothing in between.
                sink.submit(owned_batch(marker, next_batch)).unwrap();
                next_batch += 1;
                let target = next_batch;
                wait_until(|| spill.stats().written_batches == target);
                sweep_stale_at(
                    &cache,
                    Duration::from_millis(millis.parse().unwrap()),
                    std::time::SystemTime::now(),
                );
                reply("swept");
            }
            (Some("verify"), _) => {
                let total = next_batch * PER_BATCH;
                let stats = spill.stats();
                assert_eq!(stats.write_errors, 0);
                assert_eq!(stats.dropped_batches, 0);
                assert!(stats.bytes <= quota, "quota exceeded: {}", stats.bytes);
                let mut rows = Vec::new();
                let mut gaps = Vec::new();
                let mut from = 0;
                loop {
                    let page = spill
                        .query(&SpillQuery {
                            first_sequence: from,
                            last_sequence: u64::MAX,
                            limit: 256,
                            filter: None,
                            cancel: None,
                        })
                        .unwrap();
                    rows.extend(page.rows);
                    gaps.extend(page.gaps);
                    match page.next_sequence {
                        Some(next) => from = next,
                        None => break,
                    }
                }
                // Only this process' data, in order, bit-exact.
                for row in &rows {
                    assert_eq!(row, &owned_event(marker, row.id.sequence));
                }
                assert!(rows.windows(2).all(|w| w[0].id.sequence < w[1].id.sequence));
                // Every sequence is a row or inside a reported gap.
                for sequence in 0..total {
                    assert!(
                        rows.iter().any(|row| row.id.sequence == sequence)
                            || gaps.iter().any(|gap| gap.first_sequence <= sequence
                                && sequence <= gap.last_sequence),
                        "sequence {sequence} neither served nor reported"
                    );
                }
                reply(&format!(
                    "verified rows={} evicted={} bytes={} total={total}",
                    rows.len(),
                    stats.quota_evicted_events,
                    stats.bytes
                ));
            }
            (Some("quit"), _) => {
                spill.stop(WAIT);
                drop(spill);
                reply("bye");
                return;
            }
            other => panic!("unknown command {other:?}"),
        }
    }
}

/// A child process driven over pipes.
struct Peer {
    guard: ChildGuard,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Peer {
    fn spawn(cache: &Path, marker: u8, quota: u64) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "trace_spill::cross_process_tests::xproc_child",
                "--ignored",
                "--nocapture",
            ])
            .env(ENV_CACHE, cache)
            .env(ENV_MARKER, marker.to_string())
            .env(ENV_QUOTA, quota.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        // Reader thread: ends when the child exits. libtest's own lines lack
        // the prefix and are dropped.
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(text) = line.strip_prefix(PREFIX) {
                    if sender.send(text.to_owned()).is_err() {
                        return;
                    }
                }
            }
        });
        Self {
            guard: ChildGuard(child),
            stdin,
            lines,
        }
    }

    fn send(&mut self, command: &str) {
        writeln!(self.stdin, "{command}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn expect(&self, prefix: &str) -> String {
        let line = self
            .lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|error| panic!("no reply for {prefix:?}: {error}"));
        assert!(
            line.starts_with(prefix),
            "expected {prefix:?}, got {line:?}"
        );
        line[prefix.len()..].trim().to_owned()
    }

    fn ask(&mut self, command: &str, prefix: &str) -> String {
        self.send(command);
        self.expect(prefix)
    }
}

fn field(line: &str, name: &str) -> u64 {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(&format!("{name}=")))
        .unwrap_or_else(|| panic!("no {name} in {line:?}"))
        .parse()
        .unwrap()
}

fn session_dirs(cache: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = fs::read_dir(cache)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    dirs
}

/// Newest activity of a session directory, as the sweep judges it.
fn newest_activity(dir: &Path) -> SystemTime {
    let mut newest = fs::metadata(dir).unwrap().modified().unwrap();
    for child in fs::read_dir(dir).unwrap().flatten() {
        newest = newest.max(child.metadata().unwrap().modified().unwrap());
    }
    newest
}

#[test]
fn two_processes_share_one_cache_directory_and_only_the_stale_one_is_swept() {
    let root = TempRoot::new();
    let cache = root.0.join("cache");
    fs::create_dir(&cache).unwrap();
    // Process A has a tight quota and must evict; B's quota is generous.
    let (quota_a, quota_b) = (12 * 1024, 1 << 20);
    let mut a = Peer::spawn(&cache, 1, quota_a);
    let mut b = Peer::spawn(&cache, 2, quota_b);
    let dir_a = PathBuf::from(a.expect("ready "));
    let dir_b = PathBuf::from(b.expect("ready "));

    // Each instance owns a private directory directly inside the cache.
    assert_ne!(dir_a, dir_b);
    assert_eq!(dir_a.parent(), Some(cache.as_path()));
    assert_eq!(dir_b.parent(), Some(cache.as_path()));
    assert!(dir_a.is_dir() && dir_b.is_dir());
    assert_eq!(session_dirs(&cache).len(), 2);

    // Both write concurrently: commands go out before either reply is read.
    a.send("write 60");
    b.send("write 60");
    a.expect("wrote");
    b.expect("wrote");

    // Each process sweeps the shared cache while the other is alive: neither
    // live directory is removed (both were just written).
    a.send(&format!("sweep {}", KEEP_AGE.as_millis()));
    b.send(&format!("sweep {}", KEEP_AGE.as_millis()));
    a.expect("swept");
    b.expect("swept");
    assert!(dir_a.is_dir() && dir_b.is_dir());

    // Quotas are independent: A evicted, B did not; each served only its own
    // rows (marker check inside the child) and every sequence is accounted.
    let verified_a = a.ask("verify", "verified ");
    let verified_b = b.ask("verify", "verified ");
    assert!(field(&verified_a, "evicted") > 0, "{verified_a}");
    assert!(field(&verified_a, "bytes") <= quota_a, "{verified_a}");
    assert_eq!(field(&verified_b, "evicted"), 0, "{verified_b}");
    assert_eq!(field(&verified_b, "rows"), 60 * PER_BATCH, "{verified_b}");
    assert!(field(&verified_b, "bytes") > quota_a, "{verified_b}");

    // A is killed mid-run: no cleanup runs, the directory stays behind.
    a.guard.0.kill().unwrap();
    assert!(!a.guard.0.wait().unwrap().success());
    assert!(dir_a.is_dir());
    assert!(fs::read_dir(&dir_a).unwrap().count() > 0);

    // B sweeps right away: the leftover is younger than the threshold and is
    // kept; B's own directory is untouched.
    b.ask(&format!("sweep {}", KEEP_AGE.as_millis()), "swept");
    assert!(dir_a.is_dir() && dir_b.is_dir());

    // Wait (bounded) until the leftover is older than the threshold, as the
    // sweep measures it.
    let started = Instant::now();
    while newest_activity(&dir_a).elapsed().unwrap_or_default()
        < STALE_AGE_TEST + Duration::from_millis(200)
    {
        assert!(started.elapsed() < WAIT, "leftover never aged");
        thread::sleep(Duration::from_millis(20));
    }
    // B was idle for the same time, so its files are as old as the leftover's.
    // A live writer must refresh activity: B writes one more batch and sweeps with the
    // same threshold in one command (flush touches its segment).
    b.ask(
        &format!("touch_sweep {}", STALE_AGE_TEST.as_millis()),
        "swept",
    );
    assert!(!dir_a.exists(), "stale leftover was not swept");
    assert!(dir_b.is_dir(), "live writer's directory was swept");

    // B still serves all of its own data (60 + 1 batches), none of A's.
    let verified_b = b.ask("verify", "verified ");
    assert_eq!(field(&verified_b, "rows"), 61 * PER_BATCH, "{verified_b}");
    assert_eq!(field(&verified_b, "evicted"), 0, "{verified_b}");

    // Orderly shutdown removes B's directory; the cache is empty again.
    b.ask("quit", "bye");
    let started = Instant::now();
    while dir_b.exists() {
        assert!(started.elapsed() < WAIT, "B's directory was not removed");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(session_dirs(&cache).is_empty());
}
