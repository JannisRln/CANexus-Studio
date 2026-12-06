use crate::{recording_controller::RecordingTap, signal_store::SignalFeed};
use canexus_core::{
    can::CanFrame,
    event::Observed,
    ingest::{
        BatchBudget, BoundedIngest, IngestConfig, IngestError, MemoryProfile, ResourceManager,
    },
    session::{CaptureSession, FlushClock, SessionConfig, SessionError, Subscription},
    time::{ClockDomainId, TimestampResolution},
    trace_history::{HistoryLimits, SequenceAnchor, TraceHistory},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};
use std::{
    io,
    num::NonZeroUsize,
    sync::{mpsc, Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

const SOURCE: SourceId = SourceId::new(1);
pub const ROW_LIMIT: usize = 2048;
const PERIOD: Duration = Duration::from_millis(75);
const CAPTURE_QUEUE_BATCHES: usize = 128;
/// Upper bound for waiting on the previous archive before reporting an error.
const RELEASE_WAIT: Duration = Duration::from_secs(30);
const MIB: usize = 1024 * 1024;
const DEFAULT_RAM_MIB: usize = 1024;
const MIN_RAM_MIB: usize = 16;
pub type PageRequests = [SequenceAnchor; 2];

/// Uses an explicit machine-local environment override, or an available-memory
/// estimate on Linux. Windows uses a conservative default pending OS telemetry.
pub fn configured_manager() -> Result<ResourceManager, String> {
    let profile = match std::env::var("CANEXUS_RAM_MIB") {
        Ok(value) => {
            let mib = value
                .parse::<usize>()
                .map_err(|_| "CANEXUS_RAM_MIB must be a positive integer".to_owned())?;
            manual_profile(mib)?
        }
        Err(std::env::VarError::NotPresent) => automatic_profile(available_ram_bytes())?,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("CANEXUS_RAM_MIB is not valid Unicode".to_owned());
        }
    };
    Ok(ResourceManager::new(profile))
}

fn automatic_profile(headroom: Option<usize>) -> Result<MemoryProfile, String> {
    let Some(bytes) = headroom else {
        return manual_profile(DEFAULT_RAM_MIB);
    };
    MemoryProfile::automatic(bytes)
        .filter(|profile| profile.total_bytes() >= MIN_RAM_MIB * MIB)
        .ok_or_else(|| {
            format!(
                "Available headroom ({} MiB) is too small for the minimum {MIN_RAM_MIB} MiB managed RAM profile",
                bytes / MIB
            )
        })
}

pub(crate) fn manual_profile(mib: usize) -> Result<MemoryProfile, String> {
    let total = mib
        .checked_mul(MIB)
        .filter(|_| mib >= MIN_RAM_MIB)
        .ok_or("Managed RAM must be at least 16 MiB and fit the address space")?;
    MemoryProfile::new(total, total / 16, total / 16)
        .ok_or_else(|| "Invalid managed RAM profile".to_owned())
}

#[cfg(target_os = "linux")]
fn available_ram_bytes() -> Option<usize> {
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|meminfo| meminfo_available_bytes(&meminfo));
    match (host, current_cgroup_headroom()) {
        (Some(host), Some(cgroup)) => Some(host.min(cgroup)),
        (Some(host), None) => Some(host),
        (None, Some(cgroup)) => Some(cgroup),
        (None, None) => None,
    }
}

#[cfg(target_os = "linux")]
fn meminfo_available_bytes(meminfo: &str) -> Option<usize> {
    let kib = meminfo.lines().find_map(|line| {
        let value = line.strip_prefix("MemAvailable:")?;
        value.split_whitespace().next()?.parse::<usize>().ok()
    })?;
    kib.checked_mul(1024)
}

#[cfg(target_os = "linux")]
fn current_cgroup_headroom() -> Option<usize> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let relative = cgroup.lines().find_map(|line| {
        let (controllers, path) = line.split_once(':')?.1.split_once(':')?;
        (controllers.is_empty() && path.starts_with('/')).then_some(path)
    })?;
    let (root, mount) = mountinfo.lines().find_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        if !after.starts_with("cgroup2 ") {
            return None;
        }
        let mut fields = before.split_whitespace();
        Some((fields.nth(3)?, fields.next()?))
    })?;
    let root = std::path::Path::new(root);
    let mount = std::path::Path::new(mount);
    let relative_path = std::path::Path::new(relative);
    let suffix = relative_path.strip_prefix(root).ok()?;
    // Components from procfs are untrusted input. Never allow traversal out of
    // the discovered cgroup mount.
    if suffix
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    cgroup_headroom_at(&mount.join(suffix), mount)
}

#[cfg(target_os = "linux")]
fn cgroup_headroom_at(current: &std::path::Path, mount: &std::path::Path) -> Option<usize> {
    let mut path = current;
    let mut minimum = None;
    loop {
        if let (Ok(limit), Ok(usage)) = (
            std::fs::read_to_string(path.join("memory.max")),
            std::fs::read_to_string(path.join("memory.current")),
        ) {
            if let (Ok(limit), Ok(usage)) =
                (limit.trim().parse::<usize>(), usage.trim().parse::<usize>())
            {
                let headroom = limit.saturating_sub(usage);
                minimum = Some(minimum.map_or(headroom, |value: usize| value.min(headroom)));
            }
        }
        if path == mount {
            break;
        }
        path = path.parent()?;
        if !path.starts_with(mount) {
            return None;
        }
    }
    minimum
}

#[cfg(not(target_os = "linux"))]
fn available_ram_bytes() -> Option<usize> {
    None
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub rows: Arc<[Observed<CanFrame>]>,
    pub(crate) comparison_rows: Arc<[Observed<CanFrame>]>,
    pub anchors: PageRequests,
    pub retained: usize,
    pub oldest: Option<u64>,
    pub newest: Option<u64>,
    pub(crate) archive: Option<Arc<StoppedHistory>>,
    pub accepted: u64,
    pub rejected: u64,
    pub receiver_loss: u64,
    pub evicted: u64,
    /// Capture queue and shared backing high-water marks from the worker.
    pub pressure: Option<CapturePressure>,
    pub error: Option<String>,
    /// Set while a new capture waits for the previous archive's memory release.
    pub waiting_for_release: bool,
}

impl Snapshot {
    pub fn comparison_view(&self) -> Self {
        Self {
            rows: Arc::clone(&self.comparison_rows),
            ..self.clone()
        }
    }

    /// The stopped history is immutable. A bounded indexed page does not
    /// scan the complete archive or wait for a capture worker.
    pub fn refresh_archive_pages(&mut self, anchors: PageRequests) -> Result<bool, String> {
        if self.anchors == anchors {
            return Ok(false);
        }
        let Some(history) = &self.archive else {
            return Ok(false);
        };
        (self.rows, self.comparison_rows) = project_pages(history.history(), anchors)?;
        self.anchors = anchors;
        Ok(true)
    }
}

/// Owns the stopped measurement. Free large histories away from the GUI
/// when the last snapshot owner releases the archive.
pub(crate) struct StoppedHistory {
    history: Option<TraceHistory<CanFrame>>,
}

impl StoppedHistory {
    fn history(&self) -> &TraceHistory<CanFrame> {
        self.history.as_ref().expect("live archive")
    }
}

impl Drop for StoppedHistory {
    fn drop(&mut self) {
        if let Some(history) = self.history.take() {
            // If spawning fails, Rust drops the moved closure and its history.
            let _ = thread::Builder::new()
                .name("trace-release".into())
                .spawn(move || drop(history));
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CapturePressure {
    pub queue_peak_batches: usize,
    pub queue_capacity_batches: usize,
    pub shared_batch_target_bytes: usize,
    pub shared_batch_limit_bytes: usize,
    pub shared_batch_peak_bytes: usize,
}

pub struct Capture {
    stop: Option<mpsc::SyncSender<()>>,
    thread: JoinHandle<()>,
}

impl Capture {
    pub fn start(
        output: Arc<Mutex<Snapshot>>,
        manager: ResourceManager,
        pages: Arc<Mutex<PageRequests>>,
        tap: Arc<RecordingTap>,
        signals: Option<SignalFeed>,
    ) -> io::Result<Self> {
        let (stop, command) = mpsc::sync_channel(1);
        tap.reset_epoch();
        let thread = thread::Builder::new()
            .name("virtual-can".into())
            .spawn(move || {
                let result = run(&command, &output, &manager, &pages, &tap, signals.as_ref());
                tap.reset_epoch();
                if let Err(error) = result {
                    output.lock().expect("trace snapshot").error = Some(error);
                }
            })?;
        Ok(Self {
            stop: Some(stop),
            thread,
        })
    }

    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.try_send(());
        }
    }

    pub fn is_stopping(&self) -> bool {
        self.stop.is_none()
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(
    command: &mpsc::Receiver<()>,
    output: &Mutex<Snapshot>,
    manager: &ResourceManager,
    pages: &Mutex<PageRequests>,
    tap: &RecordingTap,
    signals: Option<&SignalFeed>,
) -> Result<(), String> {
    let config = SessionConfig {
        ingest: IngestConfig::new(4, CAPTURE_QUEUE_BATCHES, 1).expect("fixed ingest limits"),
        flush_after: Duration::from_millis(15),
        stop_grace: Duration::from_millis(300),
        clock: FlushClock::RealTime,
    };
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config.ingest)
        .map_err(|error| format!("Cannot size capture queue: {error:?}"))?;
    let budget = manager.capture_budget();
    // The preview has one capture session. A previous stopped archive can
    // still be releasing its leases after the GUI has replaced the snapshot.
    // Do not admit new capture work until that domain has been drained.
    if !wait_for_release(command, output, || budget.live_bytes(), RELEASE_WAIT)? {
        return Ok(());
    }
    let headroom = (CAPTURE_QUEUE_BATCHES + 2)
        .checked_mul(batch_bytes)
        .ok_or("Capture queue headroom overflow")?;
    let retention_bytes = budget
        .target_bytes()
        .checked_sub(headroom)
        .ok_or("Managed RAM profile cannot cover capture headroom")?;
    let session = CaptureSession::start(config, budget.clone(), &[SOURCE])
        .map_err(|error| format!("Cannot start capture: {error:?}"))?;
    let receiver = session
        .subscribe(SOURCE, CAPTURE_QUEUE_BATCHES)
        .expect("fixed subscriber");
    let limits =
        HistoryLimits::from_ingest_budget::<CanFrame>(retention_bytes, config.ingest, ROW_LIMIT)
            .map_err(|error| format!("Cannot size Trace retention: {error:?}"))?;
    let mut history = TraceHistory::new(SOURCE, limits);
    let fixtures = fixtures::mixed_classic_fd();
    let input = session.input();
    let mut sequence = 0_u64;
    // Tick 0 of the synthetic clock maps to this instant in recordings.
    tap.mark_epoch_now();
    loop {
        let mut fixture = fixtures[(sequence % fixtures.len() as u64) as usize];
        // Millisecond ticks in the synthetic domain are independent of OS scheduling.
        fixture.at_tick = sequence
            .checked_mul(PERIOD.as_millis() as u64)
            .ok_or("Virtual clock exhausted")?;
        let mut adapter = VirtualCanAdapter::new(
            SOURCE,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).expect("millisecond resolution"),
            std::slice::from_ref(&fixture),
        )
        .expect("single fixture");
        adapter.start().expect("new adapter");
        adapter.advance_to(fixture.at_tick).expect("monotonic tick");
        let mut event = adapter
            .next_due()
            .expect("running adapter")
            .expect("due event");
        event.id.sequence = sequence;
        match input.submit(input.generation(), event) {
            Ok(()) | Err(SessionError::Ingest(IngestError::BatchBudgetExhausted)) => {}
            Err(error) => return Err(format!("Capture input failed: {error:?}")),
        }
        sequence = sequence
            .checked_add(1)
            .ok_or("Virtual sequence exhausted")?;
        match command.recv_timeout(PERIOD) {
            Err(mpsc::RecvTimeoutError::Timeout) => {
                while let Ok(delivery) = receiver.recv_timeout(Duration::ZERO) {
                    tap.submit(&delivery.batch);
                    submit_signals(signals, &delivery.batch);
                    append(&mut history, delivery.batch)?;
                }
                tap.note_loss(upstream_loss(&session, &receiver));
                history
                    .trim_for_headroom(
                        &budget,
                        headroom,
                        NonZeroUsize::new(CAPTURE_QUEUE_BATCHES).expect("positive queue limit"),
                    )
                    .map_err(|error| format!("Trace pressure relief: {error:?}"))?;
                publish(output, &history, &session, &receiver, &budget, pages)?;
            }
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    thread::scope(|scope| {
        scope.spawn(|| session.stop());
        while let Ok(delivery) = receiver.recv_timeout(config.stop_grace) {
            tap.submit(&delivery.batch);
            submit_signals(signals, &delivery.batch);
            append(&mut history, delivery.batch)?;
        }
        Ok::<(), String>(())
    })?;
    publish(output, &history, &session, &receiver, &budget, pages)?;
    output.lock().expect("trace snapshot").archive = Some(Arc::new(StoppedHistory {
        history: Some(history),
    }));
    Ok(())
}

/// Offers a delivered batch to the signal decoder without ever blocking.
fn submit_signals(
    signals: Option<&SignalFeed>,
    batch: &canexus_core::ingest::SharedBatch<CanFrame>,
) {
    if let Some(feed) = signals {
        feed.submit(batch.events());
    }
}

/// Events lost before they reached a recorder: ingest rejections plus
/// receiver queue drops (monotonic totals).
fn upstream_loss(session: &CaptureSession, receiver: &Subscription) -> u64 {
    let rejected = session
        .status()
        .sources
        .first()
        .map_or(0, |source| source.ingest.rejected_events);
    let dropped = receiver
        .status()
        .map_or(0, |status| status.delivery.dropped_events);
    rejected.saturating_add(dropped)
}

/// Waits until `live_bytes` is zero, publishing `waiting_for_release` meanwhile.
/// Returns `Ok(false)` if stopped first, and an error once `limit` elapses.
fn wait_for_release(
    command: &mpsc::Receiver<()>,
    output: &Mutex<Snapshot>,
    live_bytes: impl Fn() -> usize,
    limit: Duration,
) -> Result<bool, String> {
    if live_bytes() == 0 {
        return Ok(true);
    }
    output.lock().expect("trace snapshot").waiting_for_release = true;
    let began = std::time::Instant::now();
    let result = loop {
        match command.recv_timeout(Duration::from_millis(10)) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(false),
        }
        if live_bytes() == 0 {
            break Ok(true);
        }
        if began.elapsed() >= limit {
            break Err("Previous capture memory was not released in time".to_owned());
        }
    };
    output.lock().expect("trace snapshot").waiting_for_release = false;
    result
}

fn append(
    history: &mut TraceHistory<CanFrame>,
    batch: canexus_core::ingest::SharedBatch<CanFrame>,
) -> Result<(), String> {
    history
        .append(batch)
        .map_err(|error| format!("Trace history: {error:?}"))?;
    Ok(())
}

fn publish(
    output: &Mutex<Snapshot>,
    history: &TraceHistory<CanFrame>,
    session: &CaptureSession,
    receiver: &Subscription,
    budget: &BatchBudget,
    pages: &Mutex<PageRequests>,
) -> Result<(), String> {
    let status = session.status();
    let receiver_status = receiver.status().expect("attached receiver");
    let anchors = *pages.lock().expect("Trace page requests");
    let (rows, comparison_rows) = project_pages(history, anchors)?;
    *output.lock().expect("trace snapshot") = Snapshot {
        rows,
        comparison_rows,
        anchors,
        retained: history.stats().retained_events,
        oldest: history.oldest().map(|id| id.sequence),
        newest: history.newest().map(|id| id.sequence),
        archive: None,
        accepted: status.sources[0].ingest.accepted_events,
        rejected: status.sources[0].ingest.rejected_events,
        receiver_loss: receiver_status.delivery.dropped_events,
        evicted: history.stats().evicted_events,
        pressure: Some(CapturePressure {
            queue_peak_batches: receiver_status.peak_pending_batches,
            queue_capacity_batches: CAPTURE_QUEUE_BATCHES,
            shared_batch_target_bytes: budget.target_bytes(),
            shared_batch_limit_bytes: budget.limit_bytes(),
            shared_batch_peak_bytes: budget.peak_bytes(),
        }),
        error: None,
        waiting_for_release: false,
    };
    Ok(())
}

type ProjectedRows = Arc<[Observed<CanFrame>]>;

fn project_pages(
    history: &TraceHistory<CanFrame>,
    anchors: PageRequests,
) -> Result<(ProjectedRows, ProjectedRows), String> {
    let page = |anchor| -> Result<ProjectedRows, String> {
        Ok(history
            .sequence_page(anchor, ROW_LIMIT)
            .map_err(|error| format!("Trace page: {error:?}"))?
            .into_iter()
            .copied()
            .collect())
    };
    let primary = page(anchors[0])?;
    let comparison = if anchors[0] == anchors[1] {
        Arc::clone(&primary)
    } else {
        page(anchors[1])?
    };
    Ok((primary, comparison))
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::can::CanFormat;
    #[cfg(target_os = "linux")]
    use std::fs;
    use std::time::Instant;

    #[test]
    fn release_wait_publishes_status_and_honours_stop_and_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let output = Mutex::new(Snapshot::default());
        let (stop, command) = mpsc::sync_channel(1);
        let live = AtomicUsize::new(0);
        assert_eq!(
            wait_for_release(
                &command,
                &output,
                || live.load(Ordering::SeqCst),
                RELEASE_WAIT
            ),
            Ok(true)
        );
        live.store(8, Ordering::SeqCst);
        let command = thread::scope(|scope| {
            let (output, live, command) = (&output, &live, command);
            let waiter = scope.spawn(move || {
                let result = wait_for_release(
                    &command,
                    output,
                    || live.load(Ordering::SeqCst),
                    RELEASE_WAIT,
                );
                (result, command)
            });
            let began = Instant::now();
            while !output.lock().unwrap().waiting_for_release {
                assert!(began.elapsed() < Duration::from_secs(5));
                thread::yield_now();
            }
            live.store(0, Ordering::SeqCst);
            let (result, returned) = waiter.join().unwrap();
            assert_eq!(result, Ok(true));
            returned
        });
        assert!(!output.lock().unwrap().waiting_for_release);
        live.store(8, Ordering::SeqCst);
        stop.send(()).unwrap();
        assert_eq!(
            wait_for_release(
                &command,
                &output,
                || live.load(Ordering::SeqCst),
                RELEASE_WAIT
            ),
            Ok(false)
        );
        assert_eq!(
            wait_for_release(
                &command,
                &output,
                || live.load(Ordering::SeqCst),
                Duration::ZERO
            )
            .unwrap_err(),
            "Previous capture memory was not released in time"
        );
        assert!(!output.lock().unwrap().waiting_for_release);
    }

    #[cfg(target_os = "linux")]
    fn write_cgroup(path: &std::path::Path, limit: &str, usage: &str) {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("memory.max"), limit).unwrap();
        fs::write(path.join("memory.current"), usage).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom_uses_finite_current_and_tightest_parent() {
        let root = std::env::temp_dir().join(format!("canexus-cgroup-{}", std::process::id()));
        let mount = root.join("mount");
        let parent = mount.join("parent");
        let child = parent.join("child");
        write_cgroup(&mount, "1000", "350");
        write_cgroup(&parent, "550", "300");
        write_cgroup(&child, "500", "150");
        assert_eq!(cgroup_headroom_at(&child, &mount), Some(250));
        write_cgroup(&child, "200", "150");
        assert_eq!(cgroup_headroom_at(&child, &mount), Some(50));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_max_and_missing_or_invalid_files_are_ignored() {
        let root = std::env::temp_dir().join(format!("canexus-cgroup-max-{}", std::process::id()));
        let mount = root.join("mount");
        write_cgroup(&mount, "max", "0");
        write_cgroup(&mount.join("child"), "not-a-limit", "not-usage");
        assert_eq!(cgroup_headroom_at(&mount.join("child"), &mount), None);
        write_cgroup(&mount.join("child"), "max", "0");
        assert_eq!(cgroup_headroom_at(&mount.join("child"), &mount), None);
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn known_exhausted_limit_is_zero_headroom() {
        let root = std::env::temp_dir().join(format!("canexus-cgroup-zero-{}", std::process::id()));
        let mount = root.join("mount");
        write_cgroup(&mount, "100", "100");
        assert_eq!(cgroup_headroom_at(&mount, &mount), Some(0));
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn meminfo_parser_uses_available_and_valid_units() {
        assert_eq!(
            meminfo_available_bytes("MemTotal: 42 kB\nMemAvailable: 8 kB\n"),
            Some(8192)
        );
        assert_eq!(meminfo_available_bytes("MemAvailable: invalid kB"), None);
    }

    #[test]
    fn automatic_profile_falls_back_only_without_telemetry() {
        assert_eq!(
            automatic_profile(None).unwrap().total_bytes(),
            DEFAULT_RAM_MIB * MIB
        );
        let minimum_headroom = 2 * MIN_RAM_MIB * MIB;
        let error = automatic_profile(Some(minimum_headroom - 1)).unwrap_err();
        assert!(error.contains("minimum 16 MiB"));
        assert_eq!(
            automatic_profile(Some(minimum_headroom))
                .unwrap()
                .total_bytes(),
            MIN_RAM_MIB * MIB
        );
    }

    #[test]
    fn running_worker_publishes_classic_and_fd_then_drains() {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let manager = ResourceManager::new(manual_profile(16).unwrap());
        let pages = Arc::new(Mutex::new(PageRequests::default()));
        let mut capture = Capture::start(
            Arc::clone(&snapshot),
            manager.clone(),
            Arc::clone(&pages),
            RecordingTap::new(),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let current = snapshot.lock().unwrap().clone();
            assert!(current.error.is_none(), "{:?}", current.error);
            if current
                .rows
                .iter()
                .any(|event| event.value.flags().format == CanFormat::Fd)
            {
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        capture.stop();
        while !capture.is_finished() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        let result = snapshot.lock().unwrap();
        assert!(result.error.is_none());
        assert!(result
            .rows
            .iter()
            .any(|event| event.value.flags().format == CanFormat::Classic));
        assert_eq!(result.accepted, result.rows.len() as u64);
        assert_eq!(result.receiver_loss, 0);
        assert_eq!(result.retained, result.rows.len());
        assert!(result.archive.is_some());
        assert!(manager.capture_budget().live_bytes() > 0);
        assert!(Arc::ptr_eq(&result.rows, &result.comparison_rows));
        let pressure = result
            .pressure
            .expect("worker publishes pressure diagnostics");
        assert!(pressure.queue_capacity_batches > 0);
        assert!(pressure.queue_peak_batches > 0);
        assert!(pressure.queue_peak_batches <= pressure.queue_capacity_batches);
        assert!(pressure.shared_batch_target_bytes > 0);
        assert!(pressure.shared_batch_target_bytes <= pressure.shared_batch_limit_bytes);
        assert!(pressure.shared_batch_peak_bytes > 0);
        assert!(pressure.shared_batch_peak_bytes <= pressure.shared_batch_limit_bytes);
        assert!(result
            .rows
            .windows(2)
            .all(|pair| pair[0].id.sequence + 1 == pair[1].id.sequence));
        let newest = result.newest.unwrap();
        let mut earlier = result.clone();
        assert!(earlier
            .refresh_archive_pages([SequenceAnchor::Before(newest), SequenceAnchor::Latest])
            .unwrap());
        assert_eq!(earlier.rows.last().unwrap().id.sequence, newest - 1);
        assert_eq!(
            earlier.comparison_view().rows.last().unwrap().id.sequence,
            newest
        );
        assert_eq!(earlier.retained, result.retained);
        drop(result);
        drop((earlier, snapshot));
        let release_deadline = Instant::now() + Duration::from_secs(3);
        while manager.usage().live_bytes() != 0 {
            assert!(Instant::now() < release_deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn manual_profiles_validate_units_and_address_space() {
        assert!(manual_profile(15).is_err());
        assert!(manual_profile(usize::MAX).is_err());
        let profile = manual_profile(1024).unwrap();
        assert_eq!(profile.total_bytes(), 1024 * MIB);
        assert_eq!(profile.capture_reserve_bytes(), 64 * MIB);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(manual_profile(65536).unwrap().total_bytes(), 65536 * MIB);
    }
}
