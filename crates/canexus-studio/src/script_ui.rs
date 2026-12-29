//! Project-wide script manager. Widgets are views, never worker owners.
//! Only the control thread launches, polls, cancels and reaps Python workers.

use canexus_core::{
    app_service::{AppService, ProjectHandle},
    ingest::{BatchBudget, IngestConfig},
    project_path::ProjectPathContext,
    script_engine::{
        service::ScriptService,
        test_runner::{TestLimits, TestOutcome, TestReport, TestSelection},
        LaunchApproval, OutputStream, ScriptEngine, ScriptMessage, ScriptMessageLevel, ScriptState,
        ScriptStopReason, TestLaunch, MAX_SCRIPT_SESSIONS,
    },
    script_ipc::{ScriptAccess, ScriptLoad},
    session::{provider::CaptureProviders, FlushClock, SessionConfig},
    SourceId,
};
use canexus_project::{
    LoadedProject, ProjectInput, ResourceKind, MAX_RESOURCES_PER_KIND, MAX_RESOURCE_LEN,
};
use canexus_studio::design_system::{
    self,
    components::{self, ButtonKind, ChromeKind, StatusKind},
    Spacing,
};
use eframe::egui;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, PoisonError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::file_picker::{browse_button, project_relative, FileFilter, FilePicker};
use crate::service_link::{LiveService, ScriptChannels};
use crate::trigger_host::ScriptOutcome;
use crate::write_console::{RunLines, Severity};

mod load;
mod preferences;
use preferences::Preferences;
pub(crate) mod stub;
mod usage;
use usage::{Usage, UsageMonitor};

/// Python scripts only; the chosen file must lie inside the project folder.
const PYTHON_FILTER: FileFilter = FileFilter {
    extensions: &["py"],
};

const QUEUE: usize = 16;
const LOG_BYTES: usize = 32 * 1024;
const TICK: Duration = Duration::from_millis(50);
/// Quiet time before changed local settings are stored.
const PREFERENCE_DELAY: Duration = Duration::from_millis(500);
/// Lease of a run without measurement.
const LEASE: Duration = Duration::from_secs(3600);
/// Lease of a run in a measurement. The end of the measurement ends the
/// script; the lease only bounds a lost owner.
const LIVE_LEASE: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RunView {
    busy: bool,
    state: String,
    pid: Option<u32>,
    usage: Option<Usage>,
    load: Option<ScriptLoad>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    dropped: [u64; 2],
    read_failed: [bool; 2],
    evicted: [u64; 2],
    report: Option<TestReport>,
}

#[derive(Clone)]
struct Ticket {
    cancel: Arc<AtomicBool>,
    view: Arc<Mutex<Arc<RunView>>>,
    live: bool,
}

impl Ticket {
    fn new(live: bool) -> Self {
        Self {
            cancel: Arc::new(AtomicBool::new(false)),
            view: Arc::new(Mutex::new(Arc::new(RunView {
                busy: true,
                state: "Queued".into(),
                ..RunView::default()
            }))),
            live,
        }
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    fn snapshot(&self) -> Option<Arc<RunView>> {
        self.view.try_lock().ok().map(|view| Arc::clone(&view))
    }

    fn busy(&self) -> bool {
        self.snapshot().is_none_or(|view| view.busy)
    }

    fn publish(&self, view: &RunView) {
        let mut current = self.view.lock().unwrap_or_else(PoisonError::into_inner);
        if current.as_ref() != view {
            *current = Arc::new(view.clone());
        }
    }

    fn fail(&self, message: impl Into<String>) {
        self.publish(&RunView {
            state: message.into(),
            ..RunView::default()
        });
    }
}

struct Start {
    id: u64,
    context: ProjectPathContext,
    input: ProjectInput,
    relative: String,
    interpreter: PathBuf,
    live: Option<(LiveService, ScriptChannels)>,
    tests: Option<TestSelection>,
    limits: TestLimits,
    ticket: Ticket,
    project_open: Arc<AtomicBool>,
}

struct Edit {
    /// Folder of the project configuration.
    project: PathBuf,
    input: ProjectInput,
    editor: PathBuf,
    project_open: Arc<AtomicBool>,
    ticket: Arc<Mutex<String>>,
}

enum PreferenceAction {
    Load,
    Save(Preferences),
}

type PreferenceResult = Result<Option<Preferences>, String>;

struct PreferenceRequest {
    directory: PathBuf,
    project: PathBuf,
    project_open: Arc<AtomicBool>,
    action: PreferenceAction,
    reply: mpsc::SyncSender<PreferenceResult>,
}

enum Request {
    Start(Box<Start>),
    Edit(Edit),
    /// Places `canexus.pyi` next to these project scripts.
    Stubs(Arc<AtomicBool>, PathBuf, Vec<ProjectInput>),
    Preferences(PreferenceRequest),
}

struct Running {
    ticket: Ticket,
    /// The measurement of a live run; its end is no script failure.
    live: Option<LiveService>,
    view: RunView,
    /// Write Console source name, `Script: <file>`.
    source: String,
    lines: RunLines,
    end_reported: bool,
    /// `canexus.write` drops already reported to the Write Console.
    messages_dropped: u64,
}

/// Maximum Write Console messages queued between GUI frames.
const CONSOLE_QUEUE: usize = 512;

#[derive(Default)]
struct OutboxInner {
    queue: std::collections::VecDeque<(Severity, String, String)>,
    dropped: u64,
}

/// Bounded hand-off of script output lines from the control worker to the GUI
/// thread, which alone writes into the Write Console.
#[derive(Default)]
pub(crate) struct ConsoleOutbox {
    inner: Mutex<OutboxInner>,
    /// Opt-in mirroring of script stdout/stderr; off means nothing is queued.
    mirror: AtomicBool,
}

impl ConsoleOutbox {
    pub(crate) fn set_mirror(&self, on: bool) {
        self.mirror.store(on, Ordering::Relaxed);
    }

    fn mirroring(&self) -> bool {
        self.mirror.load(Ordering::Relaxed)
    }

    fn push(&self, severity: Severity, source: &str, text: String, must_keep: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.queue.len() >= CONSOLE_QUEUE && !must_keep {
            inner.dropped += 1;
        } else {
            inner.queue.push_back((severity, source.to_owned(), text));
        }
    }

    /// Hands every queued message to `emit` (GUI thread).
    pub(crate) fn drain(&self, emit: &mut dyn FnMut(Severity, String, String)) {
        let (queue, dropped) = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            (
                std::mem::take(&mut inner.queue),
                std::mem::take(&mut inner.dropped),
            )
        };
        for (severity, source, text) in queue {
            emit(severity, source, text);
        }
        if dropped != 0 {
            emit(
                Severity::Warning,
                "Script".into(),
                format!("{dropped} script output lines not shown in Write Console (queue full)"),
            );
        }
    }
}

/// Forwards run completion and the flood summary once.
fn report_end(run: &mut Running, outbox: &ConsoleOutbox, failure: Option<(Severity, String)>) {
    let source = run.source.clone();
    let suppressed = run.lines.finish(&mut |severity, text| {
        outbox.push(severity, &source, text, true);
    });
    if suppressed != 0 {
        let name = source.strip_prefix("Script: ").unwrap_or(&source);
        outbox.push(
            Severity::Warning,
            &source,
            format!(
                "{suppressed} lines from {name} not shown in Write Console (see Script Manager)"
            ),
            true,
        );
    }
    if let Some((severity, text)) = failure {
        if !run.end_reported {
            outbox.push(severity, &source, text, true);
        }
    }
    run.end_reported = true;
}

fn offline_scope() -> Result<(Arc<Mutex<AppService>>, ProjectHandle), String> {
    let source = SourceId::new(1);
    let mut service = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(4, 1, 2).map_err(|error| format!("{error:?}"))?,
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = service
        .open_project(&[source])
        .map_err(|error| format!("{error:?}"))?;
    Ok((Arc::new(Mutex::new(service)), project))
}

struct ControllerScope {
    project_open: Arc<AtomicBool>,
    application: Arc<Mutex<AppService>>,
    project: ProjectHandle,
    scripts: ScriptService,
}

impl ControllerScope {
    fn new(project_open: Arc<AtomicBool>) -> Result<Self, String> {
        let (application, project) = offline_scope()?;
        let scripts = ScriptService::new(project, Arc::clone(&application));
        Ok(Self {
            project_open,
            application,
            project,
            scripts,
        })
    }

    fn offline_access(&self) -> ScriptAccess {
        ScriptAccess {
            service: Arc::clone(&self.application),
            project: self.project,
            session: None,
            expires_at: Instant::now() + LEASE,
            project_info: false,
            trace: false,
            can_channels: Vec::new(),
            queue_batches: 1,
            status: None,
            transmit: None,
        }
    }
}

fn launch(scope: &mut ControllerScope, start: Start) -> Result<Running, String> {
    if start.ticket.stopped() || !start.project_open.load(Ordering::Acquire) {
        return Err("Cancelled before launch".into());
    }
    // Revalidate the actual project input on the control worker, including
    // symlinks/reparse points, immediately before core path validation.
    start.input.open().map_err(|error| error.to_string())?;
    let live = start.live.as_ref().map(|(live, _)| live.clone());
    let access = match &start.live {
        Some((live, channels)) => live
            .script_access(Instant::now() + LIVE_LEASE, channels)
            .map_err(|error| format!("Live measurement: {error:?}"))?,
        None => scope.offline_access(),
    };
    if start.ticket.stopped() || !start.project_open.load(Ordering::Acquire) {
        return Err("Cancelled before launch".into());
    }
    if start.live.is_some() {
        scope
            .scripts
            .bind_manual_measurement(&access)
            .map_err(|error| format!("Live measurement binding: {error:?}"))?;
    }
    let pid = match start.tests {
        Some(selection) => scope.scripts.start_tests(
            start.id,
            &start.context,
            &start.relative,
            &start.interpreter,
            LaunchApproval::TrustedScript,
            TestLaunch {
                access,
                limits: start.limits,
                selection,
            },
        ),
        None => scope.scripts.start_sdk(
            start.id,
            &start.context,
            &start.relative,
            &start.interpreter,
            LaunchApproval::TrustedScript,
            access,
        ),
    }
    .map_err(|error| format!("{error:?}"))?;
    let view = RunView {
        busy: true,
        state: "Running".into(),
        pid: Some(pid),
        ..RunView::default()
    };
    start.ticket.publish(&view);
    Ok(Running {
        ticket: start.ticket,
        live,
        view,
        source: script_source(&start.relative),
        lines: RunLines::default(),
        end_reported: false,
        messages_dropped: 0,
    })
}

/// Write Console source name of a script.
fn script_source(relative: &str) -> String {
    let name = relative.rsplit(['/', '\\']).next().unwrap_or(relative);
    format!("Script: {name}")
}

fn append_tail(buffer: &mut Vec<u8>, chunk: &[u8], evicted: &mut u64) {
    if chunk.len() >= LOG_BYTES {
        *evicted = evicted.saturating_add((buffer.len() + chunk.len() - LOG_BYTES) as u64);
        buffer.clear();
        buffer.extend_from_slice(&chunk[chunk.len() - LOG_BYTES..]);
        return;
    }
    let excess = (buffer.len() + chunk.len()).saturating_sub(LOG_BYTES);
    if excess != 0 {
        buffer.drain(..excess);
        *evicted = evicted.saturating_add(excess as u64);
    }
    buffer.extend_from_slice(chunk);
}

fn drain(engine: &ScriptEngine, id: u64, view: &mut RunView, sink: &mut dyn FnMut(usize, &[u8])) {
    for (index, stream) in [OutputStream::Stdout, OutputStream::Stderr]
        .into_iter()
        .enumerate()
    {
        let buffer = if index == 0 {
            &mut view.stdout
        } else {
            &mut view.stderr
        };
        // Bounded work per pass, even if a script floods output.
        for _ in 0..64 {
            let Ok(Some(chunk)) = engine.read_output(id, stream) else {
                break;
            };
            append_tail(buffer, &chunk, &mut view.evicted[index]);
            sink(index, &chunk);
        }
        if let Ok(status) = engine.output_status(id, stream) {
            view.dropped[index] = status.dropped_bytes;
            view.read_failed[index] = status.read_failed;
        }
    }
}

/// Messages drained from `canexus.write` per pass and run; the rest waits.
const SCRIPT_MESSAGES_PER_PASS: usize = 256;

fn drain_run(engine: &ScriptEngine, id: u64, run: &mut Running, outbox: &ConsoleOutbox) {
    let source = run.source.clone();
    let lines = &mut run.lines;
    let mirror = outbox.mirroring();
    drain(engine, id, &mut run.view, &mut |stream, chunk| {
        if !mirror {
            return;
        }
        lines.feed(stream, chunk, &mut |severity, text| {
            outbox.push(severity, &source, text, false);
        });
    });
    // Explicit `canexus.write` messages are shown whatever the mirror toggle.
    let messages = engine
        .read_messages(id, SCRIPT_MESSAGES_PER_PASS)
        .unwrap_or_default();
    let dropped = engine
        .message_status(id)
        .map_or(run.messages_dropped, |status| status.dropped);
    forward_script_messages(run, messages, dropped, outbox);
}

/// Queues explicit script messages and one note per newly dropped batch.
fn forward_script_messages(
    run: &mut Running,
    messages: Vec<ScriptMessage>,
    dropped: u64,
    outbox: &ConsoleOutbox,
) {
    for message in messages {
        let severity = match message.level {
            ScriptMessageLevel::Info => Severity::Info,
            ScriptMessageLevel::Warning => Severity::Warning,
            ScriptMessageLevel::Error => Severity::Error,
        };
        outbox.push(severity, &run.source, message.text, false);
    }
    if dropped > run.messages_dropped {
        let name = run.source.strip_prefix("Script: ").unwrap_or(&run.source);
        outbox.push(
            Severity::Warning,
            &run.source,
            format!(
                "{} canexus.write messages from {name} dropped (script message queue full)",
                dropped - run.messages_dropped
            ),
            true,
        );
        run.messages_dropped = dropped;
    }
}

/// State of a script that did not end by itself.
fn stopped_state(reason: Option<ScriptStopReason>, measurement_ended: bool) -> &'static str {
    match reason {
        Some(ScriptStopReason::SessionEnded) => "Stopped (measurement ended)",
        None | Some(ScriptStopReason::Owner) if measurement_ended => "Stopped (measurement ended)",
        None | Some(ScriptStopReason::Owner) => "Stopped",
        Some(ScriptStopReason::ProjectOrClientEnded) => "Stopped (project closed)",
        Some(ScriptStopReason::LeaseExpired) => "Stopped (permission expired)",
        Some(ScriptStopReason::ServiceUnavailable) => "Stopped (service unavailable)",
        Some(ScriptStopReason::PreparationTimeout) => "Stopped (preparation took too long)",
    }
}

fn update_run(
    scripts: &mut ScriptService,
    id: u64,
    run: &mut Running,
    outbox: &ConsoleOutbox,
) -> bool {
    let state = if run.ticket.stopped() {
        scripts.stop(id)
    } else {
        scripts.poll(id)
    };
    let engine = scripts.engine();
    drain_run(engine, id, run, outbox);
    if let Ok(report) = engine.test_report(id) {
        run.view.report = report;
    }
    match state {
        Ok(ScriptState::Running) => {
            run.view.state = "Running".into();
        }
        Ok(state) => {
            run.view.state = match state {
                ScriptState::Exited { success: true, .. } => "Finished".into(),
                ScriptState::Exited { .. }
                    if run.live.as_ref().is_some_and(|live| !live.is_alive()) =>
                {
                    "Stopped (measurement ended)".into()
                }
                ScriptState::Exited {
                    code: Some(code), ..
                } => format!("Failed (exit code {code})"),
                // On Linux a signal ends a process without an exit code.
                ScriptState::Exited { code: None, .. } => "Failed (no exit code)".into(),
                ScriptState::Cancelled => stopped_state(
                    engine.stop_reason(id).ok().flatten(),
                    run.live.as_ref().is_some_and(|live| !live.is_alive()),
                )
                .into(),
                ScriptState::TimedOut => "Timed out".into(),
                ScriptState::Running => unreachable!(),
            };
            // Do not recycle an engine slot until its readers/IPC are done.
            // Retain a visible busy state if a descendant holds a pipe open.
            let streams_finished = [OutputStream::Stdout, OutputStream::Stderr]
                .into_iter()
                .all(|stream| {
                    engine
                        .output_status(id, stream)
                        .is_ok_and(|status| status.finished)
                });
            if streams_finished {
                drain_run(engine, id, run, outbox);
            }
            let final_load = engine
                .load(id)
                .ok()
                .flatten()
                .and_then(|load| load.callbacks);
            if streams_finished && scripts.remove_manual(id).is_ok() {
                let failure = match &run.view.state[..] {
                    state if state.starts_with("Failed") || state.starts_with("Timed out") => {
                        Some((
                            Severity::Error,
                            format!("{}: {state}", run.source.replacen("Script: ", "", 1)),
                        ))
                    }
                    state if state.starts_with("Stopped") => Some((
                        Severity::Warning,
                        format!("{} stopped", run.source.replacen("Script: ", "", 1)),
                    )),
                    _ => None,
                };
                report_end(run, outbox, failure);
                run.view.busy = false;
                run.view.usage = None;
                // The times of the run stay; nothing waits for it any more.
                run.view.load = final_load.map(|callbacks| ScriptLoad {
                    queue: None,
                    callbacks: Some(callbacks),
                });
            } else {
                run.view.state.push_str(" · cleaning up");
            }
        }
        Err(error) => {
            run.view.state = format!("Worker error: {error:?}");
            run.ticket.stop();
        }
    }
    run.ticket.publish(&run.view);
    !run.view.busy
}

/// Gives editors the script API. Failing only costs completion.
fn install_stub(project: &Path, input: &ProjectInput, outbox: &ConsoleOutbox) {
    // The same containment check as a launch: never follow a link outside.
    if input.open().is_err() {
        return;
    }
    let folder = input.path().parent();
    if let Some(Err(error)) = folder.map(|folder| stub::install(project, folder)) {
        let text = format!("Editor information (canexus.pyi) not written: {error}");
        outbox.push(Severity::Warning, "Script", text, true);
    }
}

fn control_loop(receiver: &mpsc::Receiver<Request>, shutdown: &AtomicBool, outbox: &ConsoleOutbox) {
    let mut scope: Option<ControllerScope> = None;
    let mut runs = BTreeMap::<u64, Running>::new();
    let mut editors: Vec<Child> = Vec::new();
    let mut monitor = UsageMonitor::default();
    while !shutdown.load(Ordering::Acquire) {
        match receiver.recv_timeout(TICK) {
            Ok(Request::Start(start)) => {
                let ticket = start.ticket.clone();
                let id = start.id;
                let source = script_source(&start.relative);
                if runs.len() >= MAX_SCRIPT_SESSIONS {
                    ticket.fail("Worker limit reached (16); stop another script");
                } else {
                    let result = (|| {
                        if !start.project_open.load(Ordering::Acquire) || ticket.stopped() {
                            return Err("Cancelled before launch".into());
                        }
                        if scope.as_ref().is_none_or(|current| {
                            !Arc::ptr_eq(&current.project_open, &start.project_open)
                        }) {
                            if !runs.is_empty() {
                                return Err("Previous project scripts are still cleaning up".into());
                            }
                            scope = Some(ControllerScope::new(Arc::clone(&start.project_open))?);
                        }
                        launch(scope.as_mut().expect("project scope initialized"), *start)
                    })();
                    match result {
                        Ok(run) => {
                            runs.insert(id, run);
                        }
                        Err(error) => {
                            if !ticket.stopped() {
                                let text = format!("Not started: {error}");
                                outbox.push(Severity::Error, &source, text, true);
                            }
                            ticket.fail(error);
                        }
                    }
                }
            }
            Ok(Request::Edit(edit)) => {
                let result = if !edit.project_open.load(Ordering::Acquire) {
                    Err("Project was closed before editor launch".into())
                } else if editors.len() >= 8 {
                    Err("External editor launch limit reached".into())
                } else {
                    edit.input
                        .open()
                        .map_err(|error| error.to_string())
                        .and_then(|_| {
                            if !edit.editor.is_absolute() || !edit.editor.is_file() {
                                return Err("Choose an absolute editor executable".into());
                            }
                            if !edit.project_open.load(Ordering::Acquire) {
                                return Err("Project was closed before editor launch".into());
                            }
                            install_stub(&edit.project, &edit.input, outbox);
                            Command::new(&edit.editor)
                                .arg(edit.input.path())
                                .spawn()
                                .map_err(|error| error.to_string())
                        })
                };
                let notice = match result {
                    Ok(child) => {
                        editors.push(child);
                        "Opened external editor".into()
                    }
                    Err(error) => format!("Editor: {error}"),
                };
                *edit.ticket.lock().unwrap_or_else(PoisonError::into_inner) = notice;
            }
            Ok(Request::Stubs(project_open, project, inputs)) => {
                for input in inputs {
                    if project_open.load(Ordering::Acquire) {
                        install_stub(&project, &input, outbox);
                    }
                }
            }
            Ok(Request::Preferences(request)) => {
                let result = if !request.project_open.load(Ordering::Acquire) {
                    Err("Project changed before preference operation".into())
                } else {
                    match request.action {
                        PreferenceAction::Load => {
                            preferences::load(&request.directory, &request.project)
                                .map_err(|error| error.to_string())
                        }
                        PreferenceAction::Save(value) => {
                            preferences::save(&request.directory, &request.project, &value)
                                .map(|()| Some(value))
                                .map_err(|error| error.to_string())
                        }
                    }
                };
                let _ = request.reply.send(result);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if monitor.is_due(!runs.is_empty()) {
            let pids: Vec<u32> = runs.values().filter_map(|run| run.view.pid).collect();
            let usage = monitor.read(&pids);
            for run in runs.values_mut() {
                run.view.usage = run.view.pid.and_then(|pid| usage.get(&pid).copied());
            }
            if let Some(current) = &mut scope {
                let engine = current.scripts.engine();
                for (id, run) in &mut runs {
                    run.view.load = engine.load(*id).ok().flatten();
                }
            }
        }
        if let Some(current) = &mut scope {
            if !current.project_open.load(Ordering::Acquire) {
                for run in runs.values() {
                    run.ticket.stop();
                }
            }
            runs.retain(|id, run| !update_run(&mut current.scripts, *id, run, outbox));
            if runs.is_empty() && !current.project_open.load(Ordering::Acquire) {
                scope = None;
            }
        }
        editors.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
    // A project/widget change cannot create another engine or orphan its jobs.
    for run in runs.values() {
        run.ticket.stop();
    }
    if let Some(mut current) = scope {
        let _ = current.scripts.stop_all();
    }
}

struct Worker {
    sender: mpsc::SyncSender<Request>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn new(outbox: Arc<ConsoleOutbox>) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE);
        let shutdown = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&shutdown);
        let thread = thread::Builder::new()
            .name("desktop-script-control".into())
            .spawn(move || control_loop(&receiver, &stopping, &outbox))?;
        Ok(Self {
            sender,
            shutdown,
            thread: Some(thread),
        })
    }

    fn send(&self, request: Request) -> Result<(), String> {
        self.sender.try_send(request).map_err(|error| match error {
            mpsc::TrySendError::Full(_) => "Script command queue is full".into(),
            mpsc::TrySendError::Disconnected(_) => "Script control worker stopped".into(),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // This controller lives for the application lifetime; only app
        // shutdown (or an already finished thread) drops it. Join to ensure
        // the direct Python children are stopped before process exit.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Row {
    expression: String,
    input: Option<ProjectInput>,
    relative: Option<String>,
    enabled: bool,
    run: Option<Ticket>,
    cases: BTreeSet<String>,
}

impl Row {
    fn runnable(&self) -> bool {
        self.input.is_some() && self.relative.is_some()
    }

    fn busy(&self) -> bool {
        self.run.as_ref().is_some_and(Ticket::busy)
    }

    fn stop(&self) {
        if let Some(run) = &self.run {
            run.stop();
        }
    }

    fn enable(&mut self, enabled: bool) {
        self.enabled = enabled && self.runnable();
        if !self.enabled {
            self.stop();
        }
    }
}

/// One controller per opened project, shared by every Script Manager widget.
/// The worker survives widget closure and is polled independently of rendering.
#[derive(Default)]
pub(crate) struct ScriptUi {
    context: Option<ProjectPathContext>,
    project_file: Option<PathBuf>,
    preferences_dir: Option<PathBuf>,
    preference_job: Option<(bool, mpsc::Receiver<PreferenceResult>)>,
    /// Last loaded or stored state; `None` until the record was read, so an
    /// unreadable record is never replaced.
    saved_preferences: Option<Preferences>,
    /// A change waiting to settle before it is stored.
    changed_preferences: Option<(Preferences, Instant)>,
    rows: Vec<Row>,
    selected: Option<usize>,
    filter: String,
    new_reference: String,
    /// Native file picker for the Python source field.
    file_picker: FilePicker,
    interpreter_picker: crate::file_picker::FilePicker,
    browse_error: Option<String>,
    pending_references: Option<Vec<String>>,
    saving_references: bool,
    measurement_active: bool,
    project_open: Arc<AtomicBool>,
    interpreter: String,
    editor: String,
    editor_picker: crate::file_picker::FilePicker,
    live: Option<LiveService>,
    /// Names and DBCs of the measurement channels.
    channels: ScriptChannels,
    /// Scripts still to start with the current measurement.
    autostart: BTreeSet<String>,
    blocked_live: Option<LiveService>,
    /// "Run scripts during replay" (off by default).
    replay_enabled: bool,
    worker: Option<Worker>,
    console: Arc<ConsoleOutbox>,
    next_id: u64,
    notice: String,
    editor_notice: Option<Arc<Mutex<String>>>,
}

impl ScriptUi {
    pub(crate) fn with_store(directory: Option<PathBuf>) -> Self {
        let mut controller = Self::default();
        controller.preferences_dir = directory;
        controller
    }

    pub(crate) fn set_project(&mut self, project: Option<&LoadedProject>) {
        self.stop_all();
        self.project_open.store(false, Ordering::Release);
        self.project_open = Arc::new(AtomicBool::new(project.is_some()));
        self.pending_references = None;
        self.saving_references = false;
        self.filter.clear();
        self.new_reference.clear();
        self.file_picker = Default::default();
        self.interpreter_picker = Default::default();
        self.editor_picker = Default::default();
        self.browse_error = None;
        self.blocked_live = self.live.take().or(self.blocked_live.take());
        self.autostart.clear();
        self.selected = None;
        self.notice.clear();
        self.editor_notice = None;
        self.preference_job = None;
        self.saved_preferences = None;
        self.changed_preferences = None;
        self.interpreter.clear();
        self.editor.clear();
        self.project_file = project.map(|project| project.instance.project_file().to_path_buf());
        self.context = project.map(|project| project.instance.context().clone());
        self.rows = Self::project_rows(project);
        if !self.rows.is_empty() {
            self.selected = Some(0);
        }
        if project.is_some() && self.preferences_dir.is_some() {
            if let Err(error) = self.request_preferences(PreferenceAction::Load) {
                self.notice = error;
            }
        }
    }

    fn project_rows(project: Option<&LoadedProject>) -> Vec<Row> {
        let mut rows = Vec::new();
        if let Some(project) = project {
            if let Some(scripts) = project.definition.resources.get(&ResourceKind::Scripts) {
                for expression in scripts {
                    let input = project.instance.input(expression).ok();
                    let relative = input.as_ref().and_then(|input| {
                        let path = input
                            .path()
                            .strip_prefix(project.instance.context().project_dir())
                            .ok()?;
                        if path.extension()?.to_str()? != "py" {
                            return None;
                        }
                        let parts: Option<Vec<_>> = path
                            .components()
                            .map(|part| part.as_os_str().to_str())
                            .collect();
                        Some(parts?.join("/"))
                    });
                    let input_ok = input.is_some() && relative.is_some();
                    rows.push(Row {
                        expression: expression.clone(),
                        input,
                        relative,
                        // Listing a script in canexus.toml approves it.
                        enabled: input_ok,
                        run: None,
                        cases: BTreeSet::new(),
                    });
                }
            }
        }
        rows
    }

    pub(crate) fn pending_reference_edit(&self) -> bool {
        self.pending_references.is_some()
    }

    pub(crate) fn take_reference_edit(&mut self) -> Option<Vec<String>> {
        self.pending_references.take()
    }

    pub(crate) fn reference_edit_failed(&mut self, error: String) {
        self.saving_references = false;
        self.notice = format!("Script references: {error}");
    }

    pub(crate) fn references_saved(&mut self, project: &LoadedProject, notice: String) {
        let selected = self
            .selected
            .and_then(|index| self.rows.get(index))
            .map(|row| row.expression.clone());
        let mut previous = std::mem::take(&mut self.rows);
        self.rows = Self::project_rows(Some(project));
        for row in &mut self.rows {
            if let Some(index) = previous.iter().position(|old| {
                old.expression == row.expression
                    && old.input == row.input
                    && old.relative == row.relative
            }) {
                // All runs are terminal before reference editing. Preserve
                // enable selection and results only for retained sources.
                let old = previous.swap_remove(index);
                row.enabled = old.enabled;
                row.run = old.run;
                row.cases = old.cases;
            }
        }
        self.selected = selected
            .and_then(|selected| self.rows.iter().position(|row| row.expression == selected));
        if self.selected.is_none() && !self.rows.is_empty() {
            self.selected = Some(0);
        }
        self.new_reference.clear();
        self.saving_references = false;
        self.notice = notice;
        let inputs: Vec<_> = self
            .rows
            .iter()
            .filter(|row| row.runnable())
            .filter_map(|row| row.input.clone())
            .collect();
        if !inputs.is_empty() {
            let request = Request::Stubs(
                Arc::clone(&self.project_open),
                project.instance.context().project_dir().to_path_buf(),
                inputs,
            );
            if let Err(error) = self.worker().and_then(|worker| worker.send(request)) {
                self.notice = error;
            }
        }
    }

    fn queue_references(&mut self, references: Vec<String>) {
        self.pending_references = Some(references);
        self.saving_references = true;
        self.notice =
            "Unsaved script references — use Save Project or Discard Project Changes".into();
    }

    pub(crate) fn set_measurement_active(&mut self, active: bool) {
        self.measurement_active = active;
    }

    /// Whether scripts run with the replay of a recording.
    pub(crate) const fn replay_enabled(&self) -> bool {
        self.replay_enabled
    }

    pub(crate) fn set_live(&mut self, live: Option<LiveService>) {
        let live = live.filter(LiveService::is_alive);
        if self
            .blocked_live
            .as_ref()
            .is_some_and(|blocked| live.as_ref().is_some_and(|live| blocked.same_session(live)))
        {
            return;
        }
        self.blocked_live = None;
        let same = match (&self.live, &live) {
            (Some(old), Some(new)) => old.same_session(new),
            (None, None) => true,
            _ => false,
        };
        if !same {
            for row in &self.rows {
                if let Some(ticket) = &row.run {
                    if ticket.live {
                        ticket.stop();
                    }
                }
            }
            // Scripts run with the measurement, like CAPL nodes.
            self.autostart = if live.is_some() {
                self.enabled_expressions()
            } else {
                BTreeSet::new()
            };
            self.live = live;
        }
    }

    pub(crate) fn set_channels(&mut self, channels: ScriptChannels) {
        self.channels = channels;
    }

    fn enabled_expressions(&self) -> BTreeSet<String> {
        self.rows
            .iter()
            .filter(|row| row.enabled)
            .map(|row| row.expression.clone())
            .collect()
    }

    /// Starts the enabled scripts of a new measurement once the local
    /// preferences are known and workers of the previous one are gone.
    fn poll_autostart(&mut self, ctx: &egui::Context) {
        if self.autostart.is_empty() {
            return;
        }
        let loading = self.preference_job.as_ref().is_some_and(|job| job.0);
        let ending = self
            .rows
            .iter()
            .filter_map(|row| row.run.as_ref())
            .any(|run| run.stopped() && run.busy());
        // Handlers for PDO values need the device descriptions.
        if loading || ending || self.channels.loading || self.saving_references {
            ctx.request_repaint_after(TICK);
            return;
        }
        for expression in std::mem::take(&mut self.autostart) {
            let Some(index) = self
                .rows
                .iter()
                .position(|row| row.expression == expression && row.enabled)
            else {
                continue;
            };
            let result = if self.rows[index].busy() {
                Err("already running without the measurement; run it again".into())
            } else {
                self.start(index, None)
            };
            if let Err(error) = result {
                let text = format!("Not started with the measurement: {error}");
                self.console
                    .push(Severity::Error, &script_source(&expression), text, true);
                self.notice = format!("{expression}: {error}");
            }
        }
    }

    fn current_preferences(&self) -> Preferences {
        Preferences {
            disabled: self
                .rows
                .iter()
                .filter(|row| row.runnable() && !row.enabled)
                .map(|row| row.expression.clone())
                .collect(),
            interpreter: self.interpreter.trim().into(),
            editor: self.editor.trim().into(),
        }
    }

    fn request_preferences(&mut self, action: PreferenceAction) -> Result<(), String> {
        if self.preference_job.is_some() {
            return Err("A local preference operation is already in progress".into());
        }
        let directory = self
            .preferences_dir
            .clone()
            .ok_or("No local state directory")?;
        let project = self.project_file.clone().ok_or("Open a project first")?;
        let loading = matches!(&action, PreferenceAction::Load);
        let (reply, receiver) = mpsc::sync_channel(1);
        let request = Request::Preferences(PreferenceRequest {
            directory,
            project,
            project_open: Arc::clone(&self.project_open),
            action,
            reply,
        });
        self.worker()?.send(request)?;
        self.preference_job = Some((loading, receiver));
        Ok(())
    }

    fn poll_preferences(&mut self, ctx: &egui::Context) {
        let Some((loading, receiver)) = &self.preference_job else {
            return;
        };
        let loading = *loading;
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(TICK);
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("Preference worker stopped".into()),
        };
        self.preference_job = None;
        match result {
            Ok(value) if loading => {
                if let Some(value) = &value {
                    self.interpreter.clone_from(&value.interpreter);
                    self.editor.clone_from(&value.editor);
                    for row in &mut self.rows {
                        row.enable(!value.disabled.contains(&row.expression));
                    }
                }
                self.saved_preferences = Some(value.unwrap_or_default());
            }
            Ok(value) => self.saved_preferences = value,
            Err(error) => self.notice = format!("Script preferences: {error}"),
        }
    }

    /// Stores local changes by themselves shortly after the last edit.
    fn save_changed_preferences(&mut self, ctx: &egui::Context) {
        let Some(saved) = &self.saved_preferences else {
            return;
        };
        if self.preference_job.is_some() {
            return;
        }
        let current = self.current_preferences();
        if current == *saved {
            self.changed_preferences = None;
            return;
        }
        match &self.changed_preferences {
            Some((changed, since)) if *changed == current => {
                let settled = since.elapsed();
                if settled < PREFERENCE_DELAY {
                    ctx.request_repaint_after(PREFERENCE_DELAY - settled);
                    return;
                }
                self.changed_preferences = None;
                // One attempt per change; a failure is shown, not repeated.
                self.saved_preferences = Some(current.clone());
                if let Err(error) = self.request_preferences(PreferenceAction::Save(current)) {
                    self.notice = format!("Script preferences: {error}");
                }
            }
            _ => {
                self.changed_preferences = Some((current, Instant::now()));
                ctx.request_repaint_after(PREFERENCE_DELAY);
            }
        }
    }

    /// Queue of script output lines for the Write Console.
    pub(crate) fn console(&self) -> &ConsoleOutbox {
        &self.console
    }

    pub(crate) fn poll(&mut self, ctx: &egui::Context) {
        self.poll_preferences(ctx);
        self.save_changed_preferences(ctx);
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.thread.as_ref().is_some_and(JoinHandle::is_finished))
        {
            self.worker = None;
            for row in &self.rows {
                if let Some(ticket) = &row.run {
                    if ticket.busy() {
                        ticket.fail("Script control worker stopped");
                    }
                }
            }
        }
        if self.rows.iter().any(Row::busy) {
            ctx.request_repaint_after(TICK);
        }
        self.poll_autostart(ctx);
        if let Some(notice) = &self.editor_notice {
            let ready = notice
                .try_lock()
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| value.clone());
            if let Some(ready) = ready {
                self.notice = ready;
                self.editor_notice = None;
            } else {
                ctx.request_repaint_after(TICK);
            }
        }
    }

    fn stop_all(&self) {
        for row in &self.rows {
            row.stop();
        }
    }

    fn worker(&mut self) -> Result<&Worker, String> {
        if self.worker.is_none() {
            self.worker =
                Some(Worker::new(Arc::clone(&self.console)).map_err(|error| error.to_string())?);
        }
        Ok(self.worker.as_ref().expect("initialized worker"))
    }

    fn start(&mut self, index: usize, tests: Option<TestSelection>) -> Result<(), String> {
        let row = self.rows.get(index).ok_or("Select a script")?;
        if self.saving_references
            || self
                .preference_job
                .as_ref()
                .is_some_and(|(loading, _)| *loading)
        {
            return Err("Script settings are still being loaded or saved".into());
        }
        if !row.enabled {
            return Err("The script is disabled".into());
        }
        if row.busy() {
            return Err("The script is already running".into());
        }
        let interpreter = PathBuf::from(self.interpreter.trim());
        if !interpreter.is_absolute() {
            return Err(
                "Choose the CPython executable (absolute path) in the Script Manager".into(),
            );
        }
        let discovery = matches!(&tests, Some(TestSelection::Discover));
        // Every run uses the running measurement; without one it is offline.
        let live = self
            .live
            .clone()
            .filter(|_| !discovery)
            .map(|live| (live, self.channels.clone()));
        let ticket = Ticket::new(live.is_some());
        let id = self.next_id.checked_add(1).ok_or("Script ID exhausted")?;
        let request = Request::Start(Box::new(Start {
            id,
            context: self.context.clone().ok_or("Open a project first")?,
            input: row.input.clone().ok_or("Invalid project script path")?,
            relative: row
                .relative
                .clone()
                .ok_or("Expected a project-local .py file")?,
            interpreter,
            live,
            tests,
            limits: TestLimits::default(),
            ticket: ticket.clone(),
            project_open: Arc::clone(&self.project_open),
        }));
        self.worker()?.send(request)?;
        self.next_id = id;
        self.rows[index].run = Some(ticket);
        Ok(())
    }

    /// Script expressions of the open project, in `canexus.toml` order.
    pub(crate) fn expressions(&self) -> Vec<String> {
        self.rows.iter().map(|row| row.expression.clone()).collect()
    }

    /// Starts a project script for a trigger action (DEV-041). Uses exactly
    /// the gates and run semantics of the manager's own Run: the row must be
    /// enabled and the interpreter set. A running script
    /// is not started twice.
    pub(crate) fn start_for_trigger(&mut self, expression: &str) -> ScriptOutcome {
        let Some(index) = self
            .rows
            .iter()
            .position(|row| row.expression == expression)
        else {
            return ScriptOutcome::NotFound;
        };
        let name = self.rows[index]
            .relative
            .clone()
            .unwrap_or_else(|| expression.to_owned());
        if self.rows[index].busy() {
            return ScriptOutcome::AlreadyRunning(name);
        }
        match self.start(index, None) {
            Ok(()) => ScriptOutcome::Started(name),
            Err(reason) => ScriptOutcome::Refused(name, reason),
        }
    }

    fn open_editor(&mut self, index: usize) -> Result<(), String> {
        let row = self.rows.get(index).ok_or("Select a script")?;
        let editor = PathBuf::from(self.editor.trim());
        if !editor.is_absolute() {
            return Err("Choose an absolute external editor executable".into());
        }
        let notice = Arc::new(Mutex::new(String::new()));
        let context = self.context.as_ref().ok_or("Open a project first")?;
        let request = Request::Edit(Edit {
            project: context.project_dir().to_path_buf(),
            input: row
                .input
                .clone()
                .filter(|_| row.runnable())
                .ok_or("Invalid script")?,
            editor,
            project_open: Arc::clone(&self.project_open),
            ticket: Arc::clone(&notice),
        });
        self.worker()?.send(request)?;
        self.editor_notice = Some(notice);
        Ok(())
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        project_edit_allowed: bool,
        draft_references: Option<&[String]>,
    ) {
        design_system::native_scope(ui, |ui| {
            self.show_contents(ui, project_edit_allowed, draft_references);
        });
    }

    fn show_contents(
        &mut self,
        ui: &mut egui::Ui,
        project_edit_allowed: bool,
        draft_references: Option<&[String]>,
    ) {
        components::status(
            ui,
            StatusKind::Info,
            "Scripts listed in canexus.toml start and stop with the measurement and may send on its transmit channels.",
        )
        .on_hover_text(
            "Scripts are ordinary Python with your user rights, not a sandbox. Opening a project starts nothing. Stop all TX also ends sending of running scripts.",
        );
        if self.context.is_none() {
            components::empty_state(ui, "Open a project to manage its scripts.");
            return;
        }
        if self
            .preference_job
            .as_ref()
            .is_some_and(|(loading, _)| *loading)
        {
            components::status(ui, StatusKind::Info, "Loading local script preferences…");
            return;
        }
        let can_edit =
            project_edit_allowed && !self.measurement_active && !self.rows.iter().any(Row::busy);
        let committed: Vec<_> = self.rows.iter().map(|row| row.expression.clone()).collect();
        let mut references = draft_references.map_or_else(|| committed.clone(), <[String]>::to_vec);
        let mut edited = false;
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            components::text_field(
                ui,
                "Python source",
                egui::TextEdit::singleline(&mut self.new_reference)
                    .char_limit(MAX_RESOURCE_LEN)
                    .hint_text("scripts/my_test.py"),
                false,
            );
            if browse_button(ui, "Browse Python files…") {
                self.browse_error = None;
                let project_dir = self.context.as_ref().map(|c| c.project_dir().to_path_buf());
                self.file_picker.open(
                    ui,
                    "Choose a Python file",
                    PYTHON_FILTER,
                    &self.new_reference,
                    project_dir.as_deref(),
                );
            }
            let expression = self.new_reference.trim();
            let valid = !expression.is_empty()
                && expression.len() <= MAX_RESOURCE_LEN
                && !references.iter().any(|reference| reference == expression)
                && references.len() < MAX_RESOURCES_PER_KIND;
            if components::button(
                ui,
                ButtonKind::Secondary,
                "Add reference",
                can_edit && valid,
            )
            .clicked()
            {
                canexus_project::insert_reference(&mut references, expression.into());
                self.new_reference.clear();
                edited = true;
            }
            let selected = self
                .selected
                .and_then(|index| self.rows.get(index))
                .and_then(|row| {
                    references
                        .iter()
                        .position(|reference| reference == &row.expression)
                });
            let removable = can_edit && selected.is_some();
            if components::button(
                ui,
                if removable {
                    ButtonKind::Destructive
                } else {
                    ButtonKind::Quiet
                },
                "Remove selected reference",
                removable,
            )
            .on_hover_text("Remove from canexus.toml only; the Python file is not deleted")
            .clicked()
            {
                if let Some(index) = selected {
                    references.remove(index);
                    edited = true;
                }
            }
        });
        if let Some(file) = self.file_picker.ui(ui) {
            // The text field is filled only; Add reference keeps its validation.
            let anchor = self.file_picker.anchor().map(Path::to_path_buf);
            match anchor
                .as_deref()
                .ok_or_else(|| "Open a project first.".to_owned())
                .and_then(|dir| project_relative(dir, &file))
            {
                Ok(relative) => {
                    self.new_reference = relative;
                    self.browse_error = None;
                }
                Err(error) => self.browse_error = Some(error),
            }
        }
        if let Some(error) = &self.browse_error {
            components::status(ui, StatusKind::Error, error);
        }
        if draft_references.is_some() || edited {
            components::status(
                ui,
                StatusKind::Warning,
                "Unsaved script references; execution uses only committed configuration.",
            );
            ui.horizontal_wrapped(|ui| {
                let id = ui.scope_id().with("staged-script-reference");
                let mut selected = ui.data_mut(|data| data.get_temp::<String>(id));
                if selected
                    .as_ref()
                    .is_none_or(|reference| !references.contains(reference))
                {
                    selected = references.first().cloned();
                }
                let label = selected.clone().unwrap_or_else(|| "No references".into());
                components::combo(ui, id, "Draft reference", &label, |ui| {
                    for reference in &references {
                        ui.selectable_value(&mut selected, Some(reference.clone()), reference);
                    }
                });
                if components::button(
                    ui,
                    ButtonKind::Destructive,
                    "Remove draft reference",
                    can_edit && selected.is_some(),
                )
                .clicked()
                {
                    if let Some(reference) = selected.take() {
                        references.retain(|candidate| candidate != &reference);
                        edited = true;
                    }
                }
                if let Some(reference) = selected {
                    ui.data_mut(|data| data.insert_temp(id, reference));
                } else {
                    ui.data_mut(|data| data.remove::<String>(id));
                }
                if components::button(
                    ui,
                    ButtonKind::Secondary,
                    "Discard script reference edits",
                    can_edit,
                )
                .clicked()
                {
                    references.clone_from(&committed);
                    edited = true;
                }
            });
        }
        if edited {
            self.queue_references(references);
        }
        if !can_edit {
            ui.small("Stop scripts and measurement and finish project saves before changing source references.");
        }
        if self.rows.is_empty() {
            show_empty_scripts(ui);
            if !self.notice.is_empty() {
                ui.label(&self.notice);
            }
            return;
        }
        components::toolbar_group(ui, |ui| {
            components::text_field(
                ui,
                "CPython executable",
                egui::TextEdit::singleline(&mut self.interpreter)
                    .char_limit(4096)
                    .hint_text("Absolute path to python / python.exe"),
                false,
            );
            self.interpreter_picker.browse(
                ui,
                &mut self.interpreter,
                "Choose CPython executable",
                craft_dialogs::FileDialog::open,
            );
        });
        components::toolbar_group(ui, |ui| {
            components::text_field(
                ui,
                "External editor executable",
                egui::TextEdit::singleline(&mut self.editor)
                    .char_limit(4096)
                    .hint_text("Absolute path to Code / VS Code"),
                false,
            );
            self.editor_picker.browse(
                ui,
                &mut self.editor,
                "Choose external editor executable",
                craft_dialogs::FileDialog::open,
            );
        });
        components::checkbox(ui, &mut self.replay_enabled, "Run scripts during replay")
            .on_hover_text(
            "Off by default. When on, an open recording runs the enabled scripts and gives them \
             its messages, protocol events, measured values and channel states; timers follow \
             the recorded time. A measurement takes precedence. Scripts cannot send in a \
             replay. A fast replay waits for slow scripts, up to one second.",
        );
        ui.small(match &self.live {
            Some(live) if live.replay => {
                "Replay open: scripts receive its messages and cannot send."
            }
            Some(_) => "Measurement running: scripts use its channels, DBCs and transmit channels.",
            None => "No measurement: Run starts a script without CAN channels.",
        });
        let enabled = self.rows.iter().filter(|row| row.enabled).count();
        let busy = self.rows.iter().filter(|row| row.busy()).count();
        components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            ui.strong(format!("{enabled} enabled · {busy} active"));
            if components::button(ui, ButtonKind::Secondary, "Enable all", true).clicked() {
                for row in &mut self.rows {
                    row.enable(true);
                }
            }
            if components::button(ui, ButtonKind::Secondary, "Disable all", true).clicked() {
                for row in &mut self.rows {
                    row.enable(false);
                }
            }
            if components::button(ui, ButtonKind::Destructive, "Stop all scripts", busy != 0)
                .clicked()
            {
                self.stop_all();
            }
        });
        let can_launch =
            !self.saving_references && PathBuf::from(self.interpreter.trim()).is_absolute();
        if components::button(
            ui,
            ButtonKind::Primary,
            "Run enabled scripts",
            can_launch && enabled > 0,
        )
        .clicked()
        {
            let indices: Vec<_> = self
                .rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| (row.enabled && !row.busy()).then_some(index))
                .collect();
            let mut started = 0;
            let mut errors = Vec::new();
            for index in indices {
                match self.start(index, None) {
                    Ok(()) => started += 1,
                    Err(error) => errors.push(error),
                }
            }
            self.notice = format!(
                "{started} queued; {} refused{}",
                errors.len(),
                errors
                    .first()
                    .map_or_else(String::new, |error| format!(": {error}"))
            );
        }
        ui.separator();
        components::search_field_with_limit(
            ui,
            "script-filter",
            "Filter scripts",
            &mut self.filter,
            "Script name or path",
            256,
        );
        let filter = self.filter.to_lowercase();
        egui::ScrollArea::vertical()
            .id_salt("scripts-list")
            .max_height(240.0)
            .show(ui, |ui| {
                let mut matched = false;
                for (index, row) in self.rows.iter_mut().enumerate() {
                    if !row.expression.to_lowercase().contains(&filter) {
                        continue;
                    }
                    matched = true;
                    ui.push_id(index, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let mut enabled = row.enabled;
                            if ui
                                .add_enabled(
                                    row.runnable(),
                                    egui::Checkbox::new(&mut enabled, "Enabled"),
                                )
                                .changed()
                            {
                                row.enable(enabled);
                            }
                            if components::toggle_button(
                                ui,
                                self.selected == Some(index),
                                &row.expression,
                                true,
                            )
                            .clicked()
                            {
                                self.selected = Some(index);
                            }
                            let status = row.run.as_ref().and_then(Ticket::snapshot);
                            if !row.runnable() {
                                components::status(ui, StatusKind::Error, "Invalid path");
                            } else if let Some(status) = status {
                                components::status(ui, StatusKind::Neutral, &status.state);
                                if let Some(usage) = status.usage {
                                    usage_label(ui, usage);
                                }
                                if let Some(load) = &status.load {
                                    load::show_loss(ui, load);
                                }
                            } else {
                                components::status(
                                    ui,
                                    StatusKind::Neutral,
                                    if row.enabled { "Enabled" } else { "Disabled" },
                                );
                            }
                        });
                    });
                }
                if !matched && !filter.is_empty() {
                    components::empty_state(ui, "No scripts match the filter.");
                }
            });
        ui.separator();
        let Some(index) = self.selected.filter(|index| *index < self.rows.len()) else {
            return;
        };
        let mut launch = None;
        let mut edit = false;
        {
            let row = &mut self.rows[index];
            let busy = row.busy();
            let view = row.run.as_ref().and_then(Ticket::snapshot);
            ui.strong(&row.expression);
            if let Some(input) = &row.input {
                ui.small(input.path().display().to_string());
            }
            components::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
                let ready = can_launch && row.enabled && !busy;
                if components::button(ui, ButtonKind::Primary, "Run script", ready).clicked() {
                    launch = Some(None);
                }
                if components::button(ui, ButtonKind::Secondary, "Discover tests", ready).clicked()
                {
                    launch = Some(Some(TestSelection::Discover));
                }
                if components::button(ui, ButtonKind::Secondary, "Run all tests", ready).clicked() {
                    launch = Some(Some(TestSelection::All));
                }
                if components::button(ui, ButtonKind::Destructive, "Stop script", busy).clicked() {
                    row.stop();
                }
                if components::button(
                    ui,
                    ButtonKind::Secondary,
                    "Open in editor",
                    row.runnable() && !busy && self.editor_notice.is_none(),
                )
                .clicked()
                {
                    edit = true;
                }
            });
            if let Some(view) = view {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "{}{}",
                        view.state,
                        view.pid
                            .map_or_else(String::new, |pid| format!(" · PID {pid}"))
                    ));
                    if let Some(usage) = view.usage {
                        ui.label("·");
                        usage_label(ui, usage);
                    }
                });
                if let Some(load) = &view.load {
                    load::show(ui, load);
                }
                if let Some(report) = &view.report {
                    ui.separator();
                    ui.strong(format!("Test results · {:?}", report.phase));
                    if !report.diagnostic.is_empty() {
                        ui.label(&report.diagnostic);
                    }
                    egui::ScrollArea::both()
                        .id_salt("script-test-cases")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            components::table(ui, "script-test-results", true, |ui| {
                                for header in ["Test case", "Line", "Result", "Duration", "Detail"]
                                {
                                    components::table_header(ui, header);
                                }
                                ui.end_row();
                                for case in &report.cases {
                                    let mut selected = row.cases.contains(&case.name);
                                    let changed = ui
                                        .push_id(&case.name, |ui| {
                                            components::checkbox(ui, &mut selected, &case.name)
                                                .changed()
                                        })
                                        .inner;
                                    if changed {
                                        if selected {
                                            row.cases.insert(case.name.clone());
                                        } else {
                                            row.cases.remove(&case.name);
                                        }
                                    }
                                    ui.monospace(case.line.to_string());
                                    let (kind, label) = test_outcome_status(case.outcome);
                                    components::status(ui, kind, label);
                                    if matches!(
                                        case.outcome,
                                        TestOutcome::Pending | TestOutcome::NotRun
                                    ) {
                                        ui.monospace("—");
                                    } else {
                                        ui.monospace(format!("{} ms", case.duration_ms));
                                    }
                                    ui.label(&case.detail);
                                    ui.end_row();
                                }
                            });
                        });
                    ui.horizontal_wrapped(|ui| {
                        let names: Vec<_> = report
                            .cases
                            .iter()
                            .filter(|case| row.cases.contains(&case.name))
                            .map(|case| case.name.clone())
                            .collect();
                        if components::button(
                            ui,
                            ButtonKind::Primary,
                            "Run selected tests",
                            can_launch && row.enabled && !busy && !names.is_empty(),
                        )
                        .clicked()
                        {
                            launch = Some(Some(TestSelection::Only(names)));
                        }
                        if components::button(ui, ButtonKind::Secondary, "Copy JSON report", true)
                            .clicked()
                        {
                            if let Ok(json) = report.json() {
                                ui.ctx().copy_text(json);
                            }
                        }
                        if let Some(xml) = report.junit_xml() {
                            if components::button(ui, ButtonKind::Secondary, "Copy JUnit XML", true)
                                .clicked()
                            {
                                ui.ctx().copy_text(xml);
                            }
                        }
                    });
                }
                ui.separator();
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Output (bounded tail)");
                    if view.read_failed.iter().any(|failed| *failed) {
                        components::status(
                            ui,
                            StatusKind::Warning,
                            "Output reader failed; output may be incomplete",
                        );
                    }
                    let dropped = view
                        .dropped
                        .iter()
                        .fold(0u64, |sum, value| sum.saturating_add(*value));
                    let trimmed = view
                        .evicted
                        .iter()
                        .fold(0u64, |sum, value| sum.saturating_add(*value));
                    components::status(
                        ui,
                        if dropped != 0 {
                            StatusKind::Warning
                        } else {
                            StatusKind::Neutral
                        },
                        &format!("{dropped} bytes dropped · {trimmed} bytes trimmed"),
                    );
                    if components::button(ui, ButtonKind::Secondary, "Copy output", true).clicked()
                    {
                        ui.ctx().copy_text(format!(
                            "{}\n{}",
                            String::from_utf8_lossy(&view.stdout),
                            String::from_utf8_lossy(&view.stderr)
                        ));
                    }
                });
                egui::ScrollArea::vertical()
                    .id_salt("script-output")
                    .max_height(240.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if !view.stdout.is_empty() {
                            ui.monospace(String::from_utf8_lossy(&view.stdout).as_ref());
                        }
                        if !view.stderr.is_empty() {
                            ui.monospace(String::from_utf8_lossy(&view.stderr).as_ref());
                        }
                    });
            }
        }
        if let Some(tests) = launch {
            self.notice = match self.start(index, tests) {
                Ok(()) => "Script queued".into(),
                Err(error) => error,
            };
        }
        if edit {
            self.notice = match self.open_editor(index) {
                Ok(()) => "Opening external editor…".into(),
                Err(error) => error,
            };
        }
        if !self.notice.is_empty() {
            ui.label(&self.notice);
        }
    }
}

/// Shows the resource use of a running script.
fn usage_label(ui: &mut egui::Ui, usage: Usage) {
    ui.label(usage.label()).on_hover_text(
        "Python process with the programs it started, read every two seconds. 100 % is one processor core.",
    );
}

/// Maps actual runner outcomes without inferring success from a pending case.
fn test_outcome_status(outcome: TestOutcome) -> (StatusKind, &'static str) {
    match outcome {
        TestOutcome::Pending => (StatusKind::Neutral, "Pending"),
        TestOutcome::Running => (StatusKind::Info, "Running"),
        TestOutcome::Passed => (StatusKind::Success, "Passed"),
        TestOutcome::Failed => (StatusKind::Error, "Failed"),
        TestOutcome::Skipped => (StatusKind::Neutral, "Skipped"),
        TestOutcome::Error => (StatusKind::Error, "Error"),
        TestOutcome::TimedOut => (StatusKind::Error, "Timed out"),
        TestOutcome::Cancelled => (StatusKind::Warning, "Cancelled"),
        TestOutcome::NotRun => (StatusKind::Neutral, "Not run"),
    }
}

impl Drop for ScriptUi {
    fn drop(&mut self) {
        self.project_open.store(false, Ordering::Release);
        self.stop_all();
    }
}

/// Centered call to action shown when the project references no scripts.
fn show_empty_scripts(ui: &mut egui::Ui) {
    ui.add_space(Spacing::GutterLg.points());
    ui.vertical_centered(|ui| {
        ui.strong("No scripts configured");
        components::empty_state(
            ui,
            "Add an existing Python file: enter its path relative to canexus.toml in Python source, then choose Add reference.",
        );
        components::empty_state(
            ui,
            "Referenced files stay where they are and remain externally editable.",
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{can::CanFrame, event::Observed};

    fn running(name: &str) -> Running {
        Running {
            ticket: Ticket::new(false),
            live: None,
            view: RunView::default(),
            source: format!("Script: {name}"),
            lines: RunLines::default(),
            end_reported: false,
            messages_dropped: 0,
        }
    }

    fn drained(outbox: &ConsoleOutbox) -> Vec<(Severity, String, String)> {
        let mut out = Vec::new();
        outbox.drain(&mut |severity, source, text| out.push((severity, source, text)));
        out
    }

    #[test]
    fn script_flood_yields_one_summary_and_failure_is_an_error() {
        let outbox = ConsoleOutbox::default();
        let mut run = running("flood.py");
        for i in 0..300 {
            let source = run.source.clone();
            run.lines
                .feed(0, format!("l{i}\n").as_bytes(), &mut |severity, text| {
                    outbox.push(severity, &source, text, false);
                });
        }
        report_end(
            &mut run,
            &outbox,
            Some((Severity::Error, "flood.py: Failed (exit code 1)".into())),
        );
        let messages = drained(&outbox);
        assert_eq!(messages.len(), 200 + 2);
        assert!(messages[200]
            .2
            .starts_with("100 lines from flood.py not shown in Write Console"));
        assert_eq!(messages[201].0, Severity::Error);
        assert!(messages.iter().all(|m| m.1 == "Script: flood.py"));
        // A second report adds nothing.
        report_end(&mut run, &outbox, Some((Severity::Error, "again".into())));
        assert!(drained(&outbox).is_empty());
    }

    #[test]
    fn explicit_script_messages_ignore_the_mirror_and_report_drops_once() {
        let outbox = ConsoleOutbox::default();
        assert!(!outbox.mirroring());
        let mut run = running("write.py");
        let message = |level, text: &str, seq| ScriptMessage {
            level,
            text: text.into(),
            seq,
        };
        forward_script_messages(
            &mut run,
            vec![
                message(ScriptMessageLevel::Info, "hello", 0),
                message(ScriptMessageLevel::Warning, "careful", 1),
                message(ScriptMessageLevel::Error, "broken", 2),
            ],
            5,
            &outbox,
        );
        let messages = drained(&outbox);
        let levels: Vec<_> = messages.iter().map(|m| (m.0, m.2.as_str())).collect();
        assert_eq!(
            levels[..3],
            [
                (Severity::Info, "hello"),
                (Severity::Warning, "careful"),
                (Severity::Error, "broken"),
            ]
        );
        assert!(messages[3]
            .2
            .starts_with("5 canexus.write messages from write.py dropped"));
        assert!(messages.iter().all(|m| m.1 == "Script: write.py"));
        // An unchanged drop count adds no further note.
        forward_script_messages(&mut run, Vec::new(), 5, &outbox);
        assert!(drained(&outbox).is_empty());
    }

    #[test]
    fn outbox_is_bounded_and_reports_dropped_lines() {
        let outbox = ConsoleOutbox::default();
        for i in 0..CONSOLE_QUEUE + 7 {
            outbox.push(Severity::Info, "Script: a.py", i.to_string(), false);
        }
        let messages = drained(&outbox);
        assert_eq!(messages.len(), CONSOLE_QUEUE + 1);
        assert!(messages[CONSOLE_QUEUE]
            .2
            .starts_with("7 script output lines"));
    }

    #[test]
    fn script_partial_line_is_flushed_when_the_run_ends() {
        let outbox = ConsoleOutbox::default();
        let mut run = running("p.py");
        let source = run.source.clone();
        run.lines.feed(1, b"no newline", &mut |severity, text| {
            outbox.push(severity, &source, text, false);
        });
        assert!(drained(&outbox).is_empty());
        report_end(&mut run, &outbox, None);
        let messages = drained(&outbox);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].0, Severity::Warning);
    }

    #[test]
    fn test_outcomes_keep_distinct_labels_and_semantics() {
        for (outcome, kind, label) in [
            (TestOutcome::Pending, StatusKind::Neutral, "Pending"),
            (TestOutcome::Running, StatusKind::Info, "Running"),
            (TestOutcome::Passed, StatusKind::Success, "Passed"),
            (TestOutcome::Failed, StatusKind::Error, "Failed"),
            (TestOutcome::Skipped, StatusKind::Neutral, "Skipped"),
            (TestOutcome::Error, StatusKind::Error, "Error"),
            (TestOutcome::TimedOut, StatusKind::Error, "Timed out"),
            (TestOutcome::Cancelled, StatusKind::Warning, "Cancelled"),
            (TestOutcome::NotRun, StatusKind::Neutral, "Not run"),
        ] {
            assert_eq!(test_outcome_status(outcome), (kind, label));
        }
    }

    #[test]
    fn a_stopped_script_says_why_in_words() {
        let owner = Some(ScriptStopReason::Owner);
        assert_eq!(stopped_state(owner, false), "Stopped");
        assert_eq!(stopped_state(owner, true), "Stopped (measurement ended)");
        assert_eq!(
            stopped_state(Some(ScriptStopReason::LeaseExpired), true),
            "Stopped (permission expired)"
        );
    }

    #[test]
    fn rendering_script_report_is_passive_in_all_profiles() {
        use canexus_core::script_engine::test_runner::{TestCase, TestPhase};
        use design_system::Density;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(
            &file,
            "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"tests.py\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("tests.py"), "def test_fixture(): pass\n").unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut panel = ScriptUi::default();
        panel.set_project(Some(&project));
        panel.rows[0].enable(true);
        panel.rows[0].cases.insert("test_fixture".into());
        let ticket = Ticket::new(false);
        ticket.publish(&RunView {
            state: "Finished".into(),
            usage: Some(Usage {
                cpu_percent: Some(12),
                memory_bytes: 30 << 20,
            }),
            load: Some(ScriptLoad {
                queue: Some(canexus_core::script_ipc::ScriptQueue {
                    lost_events: 3,
                    ..Default::default()
                }),
                callbacks: None,
            }),
            report: Some(TestReport {
                file: "tests.py".into(),
                discovery_only: false,
                phase: TestPhase::Finished,
                cases: vec![TestCase {
                    name: "test_fixture".into(),
                    line: 1,
                    outcome: TestOutcome::Failed,
                    duration_ms: 12,
                    detail: "Fixture assertion".into(),
                }],
                diagnostic: String::new(),
            }),
            ..RunView::default()
        });
        panel.rows[0].run = Some(ticket.clone());
        let ctx = egui::Context::default();
        design_system::legacy_host::configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            for density in [Density::Compact, Density::Comfortable] {
                design_system::configure_density(&ctx, density);
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let parent_fill = ui.visuals().panel_fill;
                    panel.show(ui, true, None);
                    assert_eq!(ui.visuals().panel_fill, parent_fill);
                });
                output.textures_delta.clear();
                assert!(panel.worker.is_none());
                assert!(panel.pending_references.is_none());
                assert!(panel.rows[0].enabled);
                assert!(panel.rows[0].cases.contains("test_fixture"));
                assert!(!ticket.stopped());
            }
        }
    }

    #[test]
    fn empty_script_state_renders_headless() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Empty\"\n").unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut panel = ScriptUi::default();
        panel.set_project(Some(&project));
        assert!(panel.rows.is_empty());
        let ctx = egui::Context::default();
        design_system::legacy_host::configure_theme(&ctx);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            ctx.set_theme(theme);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| panel.show(ui, true, None));
            output.textures_delta.clear();
        }
        assert!(panel.worker.is_none());
    }

    #[test]
    fn bounded_output_keeps_only_tail_and_counts_evictions() {
        let mut buffer = vec![1; LOG_BYTES - 1];
        let mut evicted = 0;
        append_tail(&mut buffer, &[2, 3, 4], &mut evicted);
        assert_eq!(buffer.len(), LOG_BYTES);
        assert_eq!(&buffer[LOG_BYTES - 3..], &[2, 3, 4]);
        assert_eq!(evicted, 2);
        append_tail(&mut buffer, &vec![5; LOG_BYTES + 2], &mut evicted);
        assert_eq!(buffer, vec![5; LOG_BYTES]);
        assert_eq!(evicted, LOG_BYTES as u64 + 4);
    }

    #[test]
    fn project_open_is_inert_and_disable_fences_queued_start() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"test.py\"]\n").unwrap();
        std::fs::write(
            dir.path().join("test.py"),
            "raise RuntimeError('must not run')",
        )
        .unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut ui = ScriptUi::default();
        ui.set_project(Some(&project));
        assert_eq!(ui.rows.len(), 1);
        // Listing the script approves it, but opening starts nothing.
        assert!(ui.rows[0].enabled);
        ui.poll(&egui::Context::default());
        assert!(ui.rows[0].run.is_none());
        assert!(ui.worker.is_none());
        // No interpreter is configured.
        assert!(ui.start(0, None).is_err());
        let ticket = Ticket::new(false);
        ui.rows[0].run = Some(ticket.clone());
        ui.rows[0].enable(false);
        assert!(ticket.stopped());
        ui.set_project(None);
        assert!(ui.rows.is_empty());
        assert!(ui.worker.is_none());
    }

    #[test]
    fn trigger_starts_use_the_manager_gates() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"test.py\"]\n").unwrap();
        std::fs::write(
            dir.path().join("test.py"),
            "raise RuntimeError('must not run')",
        )
        .unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut ui = ScriptUi::default();
        ui.set_project(Some(&project));
        assert_eq!(ui.expressions(), vec!["test.py".to_owned()]);
        assert_eq!(ui.start_for_trigger("other.py"), ScriptOutcome::NotFound);
        // Switched off: refused, no worker is created.
        ui.rows[0].enable(false);
        assert!(matches!(
            ui.start_for_trigger("test.py"),
            ScriptOutcome::Refused(name, _) if name == "test.py"
        ));
        ui.rows[0].enable(true);
        assert!(matches!(
            ui.start_for_trigger("test.py"),
            ScriptOutcome::Refused(..)
        ));
        assert!(ui.worker.is_none());
        // A run still in progress is not started twice.
        ui.rows[0].run = Some(Ticket::new(false));
        assert_eq!(
            ui.start_for_trigger("test.py"),
            ScriptOutcome::AlreadyRunning("test.py".to_owned())
        );
        ui.set_project(None);
        assert_eq!(ui.start_for_trigger("test.py"), ScriptOutcome::NotFound);
    }

    fn wait_for(ticket: &Ticket, predicate: impl Fn(&RunView) -> bool) -> Arc<RunView> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(view) = ticket.snapshot() {
                if predicate(&view) {
                    return view;
                }
                assert!(
                    Instant::now() < deadline,
                    "worker did not complete: {view:?}"
                );
            }
            assert!(Instant::now() < deadline, "worker snapshot unavailable");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    #[ignore = "requires CPython on PATH; exercised by the desktop workflow"]
    fn real_python_write_reaches_the_console_without_mirroring_print() {
        let python = Command::new("python")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("CPython is installed in desktop CI");
        assert!(python.status.success());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"hello.py\"]\n").unwrap();
        std::fs::write(
            dir.path().join("hello.py"),
            "import canexus\nprint('plain print')\ncanexus.write('hello console')\ncanexus.write('careful', level='warning')\n",
        )
        .unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut ui = ScriptUi::default();
        ui.set_project(Some(&project));
        ui.interpreter = String::from_utf8(python.stdout).unwrap().trim().into();
        ui.rows[0].enable(true);
        ui.start(0, None).unwrap();
        let view = wait_for(ui.rows[0].run.as_ref().unwrap(), |view| !view.busy);
        assert_eq!(view.state, "Finished", "{view:?}");
        let messages = drained(&ui.console);
        let shown: Vec<_> = messages
            .iter()
            .map(|(severity, source, text)| (*severity, source.as_str(), text.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (Severity::Info, "Script: hello.py", "hello console"),
                (Severity::Warning, "Script: hello.py", "careful"),
            ]
        );
        ui.set_project(None);
    }

    #[test]
    #[ignore = "requires CPython on PATH; exercised by the desktop workflow"]
    fn real_python_discovery_selection_and_disable_lifecycle() {
        use canexus_core::script_engine::test_runner::{TestOutcome, TestPhase};
        let python = Command::new("python")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("CPython is installed in desktop CI");
        assert!(python.status.success());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"tests.py\", \"loop.py\"]\n").unwrap();
        std::fs::write(dir.path().join("tests.py"), "from pathlib import Path\nPath('imported').touch()\ndef test_pass(canexus):\n    print('selected test passed')\ndef test_fail(canexus):\n    raise AssertionError('not selected')\n").unwrap();
        std::fs::write(dir.path().join("loop.py"), "import time\nfrom pathlib import Path\nPath('running').touch()\nwhile True:\n    time.sleep(0.01)\n").unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut ui = ScriptUi::default();
        ui.set_project(Some(&project));
        ui.interpreter = String::from_utf8(python.stdout).unwrap().trim().into();
        ui.start(0, Some(TestSelection::Discover)).unwrap();
        let ticket = ui.rows[0].run.as_ref().unwrap().clone();
        let view = wait_for(&ticket, |view| !view.busy);
        let report = view.report.as_ref().expect("discovery report");
        assert_eq!(report.phase, TestPhase::Discovered);
        assert_eq!(report.cases.len(), 2);
        assert!(!dir.path().join("imported").exists());
        ui.start(0, Some(TestSelection::Only(vec!["test_pass".into()])))
            .unwrap();
        let view = wait_for(ui.rows[0].run.as_ref().unwrap(), |view| !view.busy);
        let report = view.report.as_ref().expect("test report");
        assert_eq!(report.phase, TestPhase::Finished);
        assert_eq!(report.exit_code(), Some(0));
        assert!(report
            .cases
            .iter()
            .any(|case| case.name == "test_pass" && case.outcome == TestOutcome::Passed));
        assert!(dir.path().join("imported").exists());
        ui.rows[1].enable(true);
        ui.start(1, None).unwrap();
        let ticket = ui.rows[1].run.as_ref().unwrap().clone();
        wait_for(&ticket, |view| {
            view.pid.is_some() && dir.path().join("running").exists()
        });
        ui.rows[1].enable(false);
        let view = wait_for(&ticket, |view| !view.busy);
        assert!(view.state.starts_with("Stopped"), "{view:?}");
        ui.set_project(None);
        assert!(ui.rows.is_empty());
    }

    #[test]
    fn local_switches_survive_and_new_scripts_run_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"a.py\", \"b.py\"]\n").unwrap();
        for name in ["a.py", "b.py"] {
            std::fs::write(dir.path().join(name), "pass\n").unwrap();
        }
        let project = canexus_project::load(&file).unwrap();
        let mut ui = ScriptUi::default();
        ui.set_project(Some(&project));
        assert!(ui.current_preferences().disabled.is_empty());
        ui.rows[1].enable(false);
        assert_eq!(ui.current_preferences().disabled, ["b.py"]);
        assert_eq!(
            ui.enabled_expressions().into_iter().collect::<Vec<_>>(),
            ["a.py"]
        );
        // A measurement without a configured interpreter says so, once.
        ui.autostart = ui.enabled_expressions();
        ui.poll(&egui::Context::default());
        ui.poll(&egui::Context::default());
        let messages = drained(&ui.console);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0].0, Severity::Error);
        assert!(messages[0].2.contains("CPython executable"));
    }

    #[test]
    #[ignore = "requires CPython on PATH; exercised by the desktop workflow"]
    fn real_python_script_runs_with_the_measurement_and_sends_until_stop_all() {
        use crate::capture::{Capture, PageRequests, Snapshot};
        let python = Command::new("python")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("CPython is installed in desktop CI");
        assert!(python.status.success());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"node.py\", \"restbus.py\", \"diagnosis.py\"]\n[channels.Body]\ntype = 'can'\nbitrate = 500000\n[channels.Chassis]\ntype = 'can'\nbitrate = 500000\n").unwrap();
        std::fs::write(
            dir.path().join("node.py"),
            r#"import canexus

canexus.write("channels " + ",".join(c["name"] for c in canexus.channels()))
seen = set()

@canexus.on_message(can_id=0x7A5, direction="tx")
def confirmed(frame):
    text = f"sent on {frame['logical_channel']}: {bytes(frame['data']).hex()}"
    if text not in seen:
        seen.add(text)
        canexus.write(text)

@canexus.on_timer(interval_ms=20)
def cyclic():
    try:
        canexus.send(0x7A5, [1, 2, 3], channel="Chassis")
    except canexus.ScriptApiError as error:
        if error.code == "tx_stopped" and error.code not in seen:
            seen.add(error.code)
            canexus.write(error.code)

canexus.run()
"#,
        )
        .unwrap();
        // The simulated ECU answers in several frames; the script gets the
        // whole exchange.
        std::fs::write(
            dir.path().join("diagnosis.py"),
            r#"import canexus

requests = [[3, 0x22, 0xF1, 0x90], [2, 0x27, 0x01], [3, 0x22, 0x12, 0x34]]
# A CANopen node; its emergency comes before the bus is known as CANopen.
node = [(0x705, [0]), (0x085, [0x10, 0x42, 9, 1, 2, 3, 4, 5]), (0x705, [5]), (0x705, [5]),
        (0x605, [0x40, 0x18, 0x10, 1, 0, 0, 0, 0]), (0x585, [0x43, 0x18, 0x10, 1, 0x4F, 1, 0, 0]),
        (0x185, [0xFE, 0xFF]), (0x185, [1]),
        (0x605, [0x2B, 0x17, 0x10, 0, 0xF4, 1, 0, 0]), (0x585, [0x80, 0x17, 0x10, 0, 2, 0, 1, 6])]

@canexus.on_timer(interval_ms=200)
def ask():
    if requests:
        canexus.send(0x7E0, requests.pop(0), channel="Body")
        if not requests:
            canexus.send(0x7DF, [2, 0x3E, 0], channel="Body")
            canexus.send(0x7E3, [3, 0x22, 0xF1, 0x90], channel="Body")
            canexus.send(0x7E3, [2, 0x3E, 0x80], channel="Body")
            canexus.send(0x7E3, [2, 0x10, 0x83], channel="Body")
    if node:
        canexus.send(*node.pop(0), channel="Chassis")
        if not node:
            read()

def sequences():
    ask = canexus.SendSequence(channel="Body")
    ask.wait(5).send(0x7E0, [2, 0x3E, 0, 0, 0, 0, 0, 0]).expect(0x7E8, [2, 0x7E])
    canexus.write(f"sequence {ask.state} {ask.start(repeat=3).join()} {ask.state}")
    ask.expect(0x7E9, timeout_ms=20).start().join()
    canexus.write(f"sequence {ask.state}: {ask.error}")
    try:
        canexus.SendSequence(channel="Body").send(1).start(repeat=2)
    except canexus.ScriptApiError as error:
        canexus.write(error.code)

def read():
    sequences()
    canexus.write(f"read {canexus.read_did(0xF190, channel='Body')}")
    canexus.write(f"codes {canexus.read_dtcs(channel='Body')}")
    for arguments in ({"did": 0x1234}, {"did": 0xF190, "request_id": 0x7E5, "timeout_ms": 50}):
        try:
            canexus.read_did(**arguments, channel="Body")
        except canexus.UdsError as error:
            canexus.write(f"{error.nrc} {error}")

@canexus.on_canopen_state(node=5, channel="Chassis")
def node_state(change):
    canexus.write(f"node {change['node']}: {change['old']} to {change['new']}")

@canexus.on_canopen_emergency()
def emergency(event):
    canexus.write(f"{event['code']:04X} {event['name']} {event['data'].hex()} {event['channel']}")

@canexus.on_canopen_sdo(node=5, index=0x1018, subindex=1)
def vendor(transfer):
    assert transfer["abort"] is None and transfer["duration_ns"] >= 0, transfer
    canexus.write(f"{transfer['operation']} vendor {int.from_bytes(transfer['data'], 'little'):X}")

@canexus.on_canopen_pdo(node=5, index=0x2000)
def speed(sample):
    assert sample["subindex"] == 0 and sample["direction"] == "tx", sample
    canexus.write(f"{sample['pdo']} {sample['name']} {sample['value']} on {sample['channel']}")

@canexus.on_canopen_sdo(channel="Chassis")
def refused_transfer(transfer):
    if transfer["abort"] is not None:
        canexus.write(f"{transfer['operation']} {transfer['index']:04X}: {transfer['error']} ({transfer['aborted_by']})")

@canexus.on_message(can_id=0x7E8, channel="Body")
def flow_control(frame):
    if frame["data"][0] >> 4 == 1:
        canexus.send(0x7E0, [0x30, 0, 0], channel="Body")

@canexus.on_uds(did=0xF190)
def vin(exchange):
    assert exchange["request"] == bytes([0x22, 0xF1, 0x90]), exchange
    assert exchange["request_id"] == 0x7E0 and exchange["response_id"] == 0x7E8
    assert exchange["nrc"] is None and exchange["duration_ns"] >= 0
    canexus.write(f"VIN of {len(exchange['response']) - 3} on {exchange['channel']}")

@canexus.on_uds(channel="Body")
def every(exchange):
    secret = exchange["request"] is None and exchange["response"] is None
    canexus.write(f"{exchange['name']} {exchange['nrc'] is None} {secret}")

@canexus.on_uds(service=0x3E)
def alive(exchange):
    canexus.write(f"{exchange['request_id']:03X} answered by {exchange['response_id']:03X}")

@canexus.on_uds_unanswered(channel="Body")
def silent(request):
    assert request["response"] is None and request["duration_ns"] is None, request
    canexus.write(f"{request['request_id']:03X} {request['name']} {request['request'].hex()} stays open")

@canexus.on_uds(did=0x1234)
def refused(exchange):
    canexus.write(f"{exchange['nrc']:02X} {exchange['error']}")

@canexus.on_uds(channel="Chassis")
def other(exchange):
    raise AssertionError(exchange)

canexus.run()
"#,
        )
        .unwrap();
        // The application sends for a script that only waits.
        std::fs::write(
            dir.path().join("restbus.py"),
            r#"import time
import canexus

counted = canexus.send_cyclic(0x7A6, [7], period_ms=10, count=3, channel="Body")
while counted.state in ("starting", "running"):
    time.sleep(0.01)
canexus.write("counted " + counted.state)
message = canexus.send_cyclic(0x7A5, [1], period_ms=20, channel="Body")
message.update([9])

@canexus.on_recording()
def recording(active):
    canexus.write(f"recording {active}")

@canexus.on_channel_state(channel="Chassis")
def state(channel, old, new):
    canexus.write(f"{channel}: {old} to {new}")
    canexus.write("now " + canexus.channels()[1]["state"])

canexus.write("waiting")
canexus.run()
"#,
        )
        .unwrap();
        let project = canexus_project::load(&file).unwrap();
        let mut ui = ScriptUi::default();
        ui.set_project(Some(&project));
        ui.interpreter = String::from_utf8(python.stdout).unwrap().trim().into();
        // TPDO1 of node 5 on Chassis carries the object 2000h, `Speed`.
        let devices = crate::canopen_sources::tests::project();
        let device = crate::canopen_description::binding::DeviceBinding {
            channel: 1,
            node: 5,
            path: "drive.eds".into(),
        };
        let mut loader = crate::canopen_sources::CanopenSources::default();
        crate::canopen_sources::tests::finish(&mut loader, devices.path(), &[device]);
        ui.set_channels(ScriptChannels {
            logical: project.definition.channels.keys().cloned().collect(),
            pdos: loader.loaded(),
            ..ScriptChannels::default()
        });
        let manager =
            canexus_core::ingest::ResourceManager::new(crate::capture::manual_profile(16).unwrap());
        let budget = manager.recorder_budget();
        let tap = crate::recording_controller::RecordingTap::new();
        let mut capture = Capture::start(
            Arc::new(Mutex::new(Snapshot::default())),
            manager,
            Arc::new(Mutex::new(PageRequests::default())),
            Arc::clone(&tap),
            None,
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut log: Vec<String> = Vec::new();
        let mut wait_line = |ui: &mut ScriptUi, live: Option<LiveService>, line: &str| {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !log.iter().any(|text| text == line) {
                assert!(Instant::now() < deadline, "no `{line}` in {log:?}");
                ui.set_live(live.clone());
                ui.poll(&ctx);
                log.extend(drained(&ui.console).into_iter().map(|entry| entry.2));
                thread::sleep(Duration::from_millis(10));
            }
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while capture.live_service().is_none() {
            assert!(Instant::now() < deadline, "measurement did not start");
            thread::sleep(Duration::from_millis(5));
        }
        // Nobody presses Run: the measurement starts the script.
        let live = capture.live_service();
        wait_line(&mut ui, live.clone(), "channels Body,Chassis");
        wait_line(&mut ui, live.clone(), "sent on Chassis: 010203");
        wait_line(&mut ui, live.clone(), "counted finished");
        wait_line(&mut ui, live.clone(), "sent on Body: 09");
        for line in [
            "VIN of 17 on Body",
            "ReadDataByIdentifier True False",
            "SecurityAccess False True",
            "31 RequestOutOfRange",
            "7DF answered by 7E8",
            "7E3 ReadDataByIdentifier 22f190 stays open",
            "read vendor 14F",
            "read b'WCNX0DEMO00000001'",
            "sequence new True finished",
            "sequence failed: step 4: wait timed out",
            "invalid_sequence",
            "codes [(74565, 9), (196608, 8), (12648488, 47)]",
            "49 the ECU refused: 31 RequestOutOfRange",
            "None The ECU did not answer in time",
            "TPDO1 Speed -2 on Chassis",
            "TPDO1 Speed None on Chassis",
            "write 1017: Write of read-only object (node)",
            "node 5: None to boot_up",
            "4210 Device temperature 0102030405 Chassis",
            "node 5: boot_up to operational",
        ] {
            wait_line(&mut ui, live.clone(), line);
        }
        // Channel and recording state reach the script as events.
        wait_line(&mut ui, live.clone(), "waiting");
        let mut recording = crate::recording_controller::RecordingController::new(tap);
        // Recordings are refused inside a project folder.
        let recordings = tempfile::tempdir().unwrap();
        recording.directory_text = recordings.path().display().to_string();
        recording.start(budget);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !recording.is_recording() {
            assert!(
                Instant::now() < deadline,
                "recording did not start: {:?}",
                recording.view()
            );
            recording.poll();
            thread::sleep(Duration::from_millis(5));
        }
        wait_line(&mut ui, live.clone(), "recording True");
        recording.stop();
        wait_line(&mut ui, live.clone(), "recording False");
        // A virtual bus has no error states, so the report is made here.
        let port = live.as_ref().unwrap().scripts.clone().unwrap();
        port.status.set_channel(
            canexus_core::event::ChannelId::new(port.channels[1].0),
            canexus_core::can::bus_event::CanBusState::BusOff,
        );
        wait_line(&mut ui, live.clone(), "Chassis: error_active to bus_off");
        wait_line(&mut ui, live.clone(), "now bus_off");
        // Two readings of the process list give the resource use.
        let run = ui.rows[1].run.as_ref().unwrap().clone();
        let deadline = Instant::now() + Duration::from_secs(20);
        while run
            .snapshot()
            .is_none_or(|view| view.usage.is_none_or(|usage| usage.cpu_percent.is_none()))
        {
            assert!(Instant::now() < deadline, "no resource use");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(run.snapshot().unwrap().usage.unwrap().memory_bytes > 1 << 20);
        // The script with a timer reports its handlers.
        let run = ui.rows[0].run.as_ref().unwrap().clone();
        while run.snapshot().is_none_or(|view| {
            view.load.as_ref().is_none_or(|load| {
                load.queue.is_none()
                    || load
                        .callbacks
                        .as_ref()
                        .is_none_or(|callbacks| callbacks.longest_name.is_empty())
            })
        }) {
            assert!(Instant::now() < deadline, "no load: {:?}", run.snapshot());
            thread::sleep(Duration::from_millis(20));
        }
        capture.tx().request_stop_all();
        wait_line(&mut ui, live.clone(), "tx_stopped");
        // The end of the measurement ends the script.
        let ticket = ui.rows[0].run.as_ref().unwrap().clone();
        assert!(ticket.busy());
        capture.stop();
        ui.set_live(None);
        let view = wait_for(&ticket, |view| !view.busy);
        assert!(
            view.state == "Finished" || view.state.starts_with("Stopped"),
            "{view:?}"
        );
        let errors = drained(&ui.console);
        let texts: Vec<_> = ui
            .rows
            .iter()
            .filter_map(|row| row.run.as_ref()?.snapshot())
            .map(|view| String::from_utf8_lossy(&view.stderr).into_owned())
            .collect();
        assert!(
            errors.iter().all(|entry| entry.0 != Severity::Error),
            "{errors:?}\n{}",
            texts.concat()
        );
        ui.set_project(None);
    }

    /// A project with one script and an open recording of `frames`.
    struct ReplayRig {
        ui: ScriptUi,
        replay: Option<crate::offline_source::OfflineSession>,
        seen: Vec<(Severity, String, String)>,
        hub: crate::signal_store::SignalHub,
        _dir: tempfile::TempDir,
    }

    impl ReplayRig {
        fn new(script: &str, frames: &[Observed<CanFrame>], prepare: impl FnOnce(&Path)) -> Self {
            let python = std::process::Command::new("python")
                .args(["-I", "-S", "-c", "import sys; print(sys.executable)"])
                .output()
                .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("canexus.toml");
            std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"check.py\"]\n[channels.Body]\ntype = 'can'\nbitrate = 500000\n[channels.Chassis]\ntype = 'can'\nbitrate = 500000\n").unwrap();
            std::fs::write(dir.path().join("check.py"), script).unwrap();
            let project = canexus_project::load(&file).unwrap();
            let mut ui = ScriptUi::default();
            ui.set_project(Some(&project));
            ui.interpreter = String::from_utf8(python.stdout).unwrap().trim().into();
            ui.set_channels(ScriptChannels {
                logical: project.definition.channels.keys().cloned().collect(),
                ..ScriptChannels::default()
            });
            let set = crate::recording_fixtures::record_frames(dir.path(), frames, 1 << 26);
            prepare(&set);
            let opened = crate::offline_source::open_recording(
                &set,
                &Default::default(),
                &Default::default(),
            )
            .unwrap();
            let hub = crate::signal_store::SignalHub::with_capacity(1000).unwrap();
            let replay = crate::offline_source::OfflineSession::start_with_signals(
                opened,
                Some(hub.feed(crate::signal_store::FeedOrigin::Replay)),
            )
            .unwrap();
            assert!(replay.scripts(false).is_none());
            Self {
                ui,
                replay: Some(replay),
                seen: Vec::new(),
                hub,
                _dir: dir,
            }
        }

        fn wait_line(&mut self, line: &str) {
            let ctx = egui::Context::default();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !self.seen.iter().any(|entry| entry.2 == line) {
                let seen = &self.seen;
                assert!(Instant::now() < deadline, "missing {line}: {seen:?}");
                self.ui
                    .set_live(self.replay.as_ref().unwrap().scripts(true));
                self.ui.poll(&ctx);
                self.seen.extend(drained(&self.ui.console));
                thread::sleep(Duration::from_millis(10));
            }
            let seen = &self.seen;
            assert!(
                seen.iter()
                    .all(|entry| entry.0 == Severity::Info || !entry.1.contains("check.py")),
                "{seen:?}"
            );
        }

        /// Plays everything at full speed once the script reads.
        fn play(&mut self, ready: &str) {
            self.wait_line(ready);
            // The script reads its channel shortly after this line.
            thread::sleep(Duration::from_millis(500));
            let replay = self.replay.as_ref().unwrap();
            replay.set_speed(canexus_core::recording::replay::Speed::Unbounded);
            replay.play();
        }

        fn close(mut self) {
            let run = self.ui.rows[0].run.as_ref().unwrap().clone();
            assert!(run.busy(), "the script stays with the open recording");
            drop(self.replay.take());
            self.ui.set_live(None);
            let view = wait_for(&run, |view| !view.busy);
            assert!(
                view.state == "Finished" || view.state.starts_with("Stopped"),
                "{view:?}"
            );
            self.ui.set_project(None);
        }
    }

    #[test]
    #[ignore = "requires a local CPython"]
    fn real_python_script_gets_every_message_of_a_fast_replay_and_cannot_send() {
        let frames: Vec<_> = (0..20_000).map(crate::recording_fixtures::frame).collect();
        let mut rig = ReplayRig::new(
            r#"import canexus

seen = 0

@canexus.on_message(can_id=0x110, channel="Body")
def message(frame):
    global seen
    # The recorded time, one message with this identifier every 256 ms.
    if frame["timestamp_ns"] != (16 + 256 * seen) * 1_000_000:
        canexus.write(f"unexpected {frame['timestamp_ns']} after {seen}", level="error")
    seen += 1
    if seen == 78:
        canexus.write("all messages")
    elif seen == 1:
        try:
            canexus.send(0x123, [1], channel="Body")
        except canexus.ScriptApiError as error:
            canexus.write(f"send: {error.code}")

canexus.write(f"channels {[c['name'] for c in canexus.channels()]}")
canexus.run(on_loss=lambda *lost: canexus.write(f"lost {lost}", level="error"))
"#,
            &frames,
            |_| {},
        );
        rig.play("channels ['Body', 'Chassis']");
        rig.wait_line("send: receive_only_channel");
        rig.wait_line("all messages");
        rig.close();
    }

    #[test]
    #[ignore = "requires a local CPython"]
    fn real_python_signal_has_the_recorded_times_at_any_speed_and_again_after_a_jump() {
        use canexus_core::measurement::runtime::computed::{ComputedSet, ComputedSignal};
        let frames: Vec<_> = (0..20_000).map(crate::recording_fixtures::frame).collect();
        let mut rig = ReplayRig::new(
            r#"import canexus

@canexus.on_message(can_id=0x110, channel="Body")
def message(frame):
    canexus.set_signal("Message", frame["timestamp_ns"] / 1e6)
    if frame["timestamp_ns"] == (16 + 256 * 78) * 1_000_000:
        canexus.write("all messages")

ticks = 0

@canexus.on_timer(interval_ms=100)
def timer():
    global ticks
    ticks += 1
    canexus.set_signal("Timer", ticks)

canexus.write("ready")
canexus.run()
"#,
            &frames,
            |_| {},
        );
        let signals = ["Message", "Timer"].map(|name| ComputedSignal {
            meta: crate::computed_signals::meta(name, ""),
            name: name.to_owned(),
            formula: None,
            inputs: Vec::new(),
        });
        rig.hub
            .set_active_origin(crate::signal_store::FeedOrigin::Replay);
        rig.hub.with_state(|state| {
            for signal in &signals {
                state.select(signal.meta.clone()).unwrap();
            }
            state.set_computed(Arc::new(ComputedSet::new(signals.to_vec()).0));
        });
        // Time in milliseconds and value.
        let samples = |rig: &ReplayRig, index: usize| {
            rig.hub.with_state(|state| {
                let key = &signals[index].meta.key;
                let mut series = state.series().iter();
                let series = series.find(|series| series.meta.key == *key);
                let samples = series.into_iter().flat_map(|series| series.samples());
                samples
                    .map(|sample| {
                        let value = sample.observation.reading.physical().unwrap().as_f64();
                        ((sample.t * 1e3).round() as u64, value.round() as u64)
                    })
                    .collect::<Vec<_>>()
            })
        };
        let messages: Vec<_> = (0..79).map(|n| (16 + 256 * n, 16 + 256 * n)).collect();
        let complete = |rig: &ReplayRig| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while samples(rig, 0).len() < messages.len() || samples(rig, 1).len() < 199 {
                let found = (samples(rig, 0), samples(rig, 1));
                assert!(Instant::now() < deadline, "{found:?}");
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(samples(rig, 0), messages);
            samples(rig, 1)
        };
        rig.play("ready");
        rig.wait_line("all messages");
        let first = complete(&rig);
        let expected: Vec<_> = (1..=199).map(|tick| (100 * tick, tick)).collect();
        assert_eq!(first, expected);
        rig.seen.clear();
        rig.replay.as_ref().unwrap().play();
        rig.wait_line("all messages");
        let times: Vec<_> = complete(&rig).iter().map(|(time, _)| *time).collect();
        let expected: Vec<_> = expected.iter().map(|(time, _)| *time).collect();
        assert_eq!(times, expected);
        rig.close();
    }

    #[test]
    #[ignore = "requires a local CPython"]
    fn real_python_script_reads_the_computed_signals_of_a_fast_replay() {
        use crate::dbc_library::{import_text, ChannelScope, DbcSlot};
        use canexus_core::{
            can::CanId,
            measurement::{
                formula::Formula,
                runtime::{
                    computed::{ComputedSet, ComputedSignal},
                    SeriesMeta,
                },
            },
        };
        // Every message on Body carries the number of its frame.
        let id = CanId::standard(0x100).unwrap();
        let frames: Vec<_> = (0..20_000)
            .map(|index| {
                let mut frame = crate::recording_fixtures::frame(index);
                if index % 2 == 0 {
                    let flags = canexus_core::can::CanFrameFlags::CLASSIC;
                    let data = u16::try_from(index).unwrap().to_le_bytes();
                    frame.value = CanFrame::new(id, flags, 2, &data).unwrap();
                }
                frame
            })
            .collect();
        let mut rig = ReplayRig::new(
            r#"import canexus

count = 0

@canexus.on_value("Half")
def half(sample):
    global count
    # One frame every millisecond, and every second one on Body.
    wanted = (count * 2 * 1_000_000, count, "Body")
    found = (sample["timestamp_ns"], sample["value"], sample["channel"])
    if found != wanted:
        canexus.write(f"{found} instead of {wanted}", level="error")
    count += 1
    if count == 10_000:
        canexus.write("all values")
        count = 0

canexus.write("ready")
canexus.run()
"#,
            &frames,
            |_| {},
        );
        let dbc = "BO_ 256 M: 2 X\n SG_ Number : 0|16@1+ (1,0) [0|65535] \"\" X\n";
        let source = canexus_core::dbc::DbcSourceId::new(1);
        let entry = import_text(source, "m".into(), None, dbc, false).unwrap();
        let slot = DbcSlot {
            entry: Arc::new(entry),
            enabled: true,
            scope: ChannelScope::Channel(0),
        };
        let message = slot.entry.message(id).unwrap();
        let number = &message.message.signals[0];
        let half = ComputedSignal {
            meta: crate::computed_signals::meta("half", ""),
            name: "Half".into(),
            formula: Some(Formula::parse("Number / 2").unwrap()),
            inputs: vec![SeriesMeta::new(source.get(), id, &message.message, number)],
        };
        rig.hub
            .set_active_origin(crate::signal_store::FeedOrigin::Replay);
        rig.hub.with_state(|state| {
            state.set_dbc(Arc::new(vec![slot.clone()]));
            state.set_computed(Arc::new(ComputedSet::new(vec![half]).0));
        });
        // Twice, so that a value from before the start would be found.
        rig.play("ready");
        rig.wait_line("all values");
        rig.seen.clear();
        rig.replay.as_ref().unwrap().play();
        rig.wait_line("all values");
        rig.close();
    }

    #[test]
    #[ignore = "requires a local CPython"]
    fn real_python_script_gets_the_controller_states_of_a_replay() {
        use canexus_core::can::bus_event::{CanBusEvent, CanBusState};
        let frames: Vec<_> = (0..20_000).map(crate::recording_fixtures::frame).collect();
        // Every 16 ms another state of Body, more than the host keeps.
        let states: Vec<_> = (0..1_200)
            .map(|index| Observed {
                id: canexus_core::event::RawEventId {
                    source: frames[0].id.source,
                    sequence: index,
                },
                channel: frames[0].channel,
                // The last one comes after the last message.
                timestamp: crate::recording_fixtures::frame(match index {
                    1_199 => 20_500,
                    _ => 16 * index + 8,
                })
                .timestamp,
                direction: frames[0].direction,
                value: CanBusEvent::StateChange {
                    state: if index % 2 == 0 {
                        CanBusState::BusOff
                    } else {
                        CanBusState::ErrorActive
                    },
                    tec: 0,
                    rec: 0,
                },
            })
            .collect();
        let mut rig = ReplayRig::new(
            r#"import canexus

changes = 0

@canexus.on_channel_state()
def state(channel, old, new):
    global changes
    changes += 1
    wanted = "bus_off" if changes % 2 else "error_active"
    if (channel, new) != ("Body", wanted):
        canexus.write(f"unexpected {channel} {new} after {changes}", level="error")
    if changes == 1200:
        canexus.write("all changes")

canexus.write("ready")
canexus.run()
"#,
            &frames,
            |set| {
                let budget = canexus_core::ingest::BatchBudget::new(1 << 20);
                let recorder =
                    canexus_core::recording::bus_events::BusEventRecorder::start(set, &budget)
                        .unwrap();
                for state in &states {
                    while !recorder.try_submit(*state) {
                        thread::sleep(Duration::from_millis(1));
                    }
                }
                recorder.finish(Duration::from_secs(5)).unwrap();
            },
        );
        rig.play("ready");
        rig.wait_line("all changes");
        rig.close();
    }

    #[test]
    #[ignore = "requires a local CPython"]
    fn real_python_timer_of_run_fits_the_signals_of_a_fast_replay() {
        use crate::dbc_library::{import_text, ChannelScope, DbcSlot};
        let frames: Vec<_> = (0..20_000).map(crate::recording_fixtures::frame).collect();
        // 0x110 comes every 256 ms, first after 16 ms.
        let dbc = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\
                   BO_ 272 Ticker: 3 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" Vector__XXX\n";
        let slot = DbcSlot {
            entry: Arc::new(
                import_text(
                    canexus_core::dbc::DbcSourceId::new(1),
                    "ticker".into(),
                    None,
                    dbc,
                    false,
                )
                .unwrap(),
            ),
            enabled: true,
            scope: ChannelScope::Channel(0),
        };
        let head = r#"import canexus

key = canexus.signal_key(0x110, "A")
time = ticks = 0

def check(slack):
    global ticks
    ticks += 1
    if not ticks * 100 - 256 <= time <= ticks * 100 + slack:
        canexus.write(f"tick {ticks} after {time}", level="error")
    if ticks == 199:
        canexus.write("199 ticks")
    elif ticks > 199:
        canexus.write("too many ticks", level="error")
"#;
        for tail in [
            r#"
def signal(value, frame):
    global time
    time = frame["timestamp_ns"] // 1_000_000

canexus.write("ready")
canexus.run(on_signal=signal, signals=[key], on_timer=lambda: check(0), channel="Body")
"#,
            // The cache already holds the whole page of up to four messages.
            r#"
cache = canexus.SignalCache([key], channel="Body")

def tick():
    global time
    sample = cache.get(key)
    time = sample["frame"]["timestamp_ns"] // 1_000_000 if sample else 0
    check(4 * 256)

canexus.write("ready")
canexus.run(cache=cache, on_timer=tick)
"#,
        ] {
            let mut rig = ReplayRig::new(&format!("{head}{tail}"), &frames, |_| {});
            rig.ui.set_channels(ScriptChannels {
                logical: vec!["Body".into(), "Chassis".into()],
                dbcs: Arc::new(vec![slot.clone()]),
                ..ScriptChannels::default()
            });
            rig.play("ready");
            rig.wait_line("199 ticks");
            thread::sleep(Duration::from_millis(300));
            rig.wait_line("199 ticks");
            rig.close();
        }
    }

    #[test]
    #[ignore = "requires a local CPython"]
    fn real_python_timers_follow_the_time_of_a_fast_replay() {
        // 20 s; 0x110 comes every 256 ms on Body. Chassis is silent after 5 s.
        let frames: Vec<_> = (0..20_000)
            .map(crate::recording_fixtures::frame)
            .filter(|event| event.channel.get() == 0 || event.id.sequence < 5_000)
            .collect();
        for (script, line) in [
            (
                r#"import canexus

time = ticks = silent = 0

@canexus.on_message(can_id=0x110, channel="Body")
def message(frame):
    global time
    time = frame["timestamp_ns"] // 1_000_000

@canexus.on_timer(interval_ms=1000)
def tick():
    global ticks
    ticks += 1
    if not ticks * 1000 - 256 <= time <= ticks * 1000:
        canexus.write(f"tick {ticks} after {time}", level="error")
    if ticks == 19:
        canexus.write(f"19 ticks, silent {silent}")
    elif ticks > 19:
        canexus.write("too many ticks", level="error")

@canexus.on_message_timeout(can_id=0x110, channel="Body", timeout_ms=200)
def absent():
    global silent
    silent += 1

canexus.write("ready")
canexus.run()
"#,
                "19 ticks, silent 74",
            ),
            (
                r#"import canexus

ticks = 0

@canexus.on_timer(interval_ms=10)
def tick():
    global ticks
    ticks += 1
    if ticks == 1999:
        canexus.write("all ticks")
    elif ticks > 1999:
        canexus.write("too many ticks", level="error")

canexus.write("ready")
canexus.run()
"#,
                "all ticks",
            ),
            (
                r#"import canexus

time = ticks = 0

def message(frame):
    global time
    time = frame["timestamp_ns"] // 1_000_000

def tick():
    global ticks
    ticks += 1
    if not ticks * 100 - 2 <= time <= ticks * 100:
        canexus.write(f"tick {ticks} after {time}", level="error")
    if ticks == 199:
        canexus.write("199 ticks")
    elif ticks > 199:
        canexus.write("too many ticks", level="error")

canexus.write("ready")
canexus.run(on_frame=message, on_timer=tick, channel="Body")
"#,
                "199 ticks",
            ),
        ] {
            let mut rig = ReplayRig::new(script, &frames, |_| {});
            rig.play("ready");
            rig.wait_line(line);
            thread::sleep(Duration::from_millis(300));
            rig.wait_line(line);
            rig.close();
        }
    }

    #[test]
    #[ignore = "requires a local CPython"]
    fn real_python_script_gets_the_protocol_events_and_values_of_a_replay() {
        use canexus_core::can::{CanFrameFlags, CanId};
        // Every four milliseconds a request, its answer, one XCP packet and
        // one heartbeat. The requests alone exceed the list of the host.
        const ROUNDS: u64 = 3_000;
        let frames: Vec<_> = (0..4 * ROUNDS)
            .map(|index| {
                let round = index / 4;
                let state = if round < ROUNDS / 2 { 0x7f } else { 0x05 };
                let (channel, id, data) = match index {
                    // The start of the XCP measurement.
                    2 => (1, 0x601, vec![0xff, 4]),
                    _ => match index % 4 {
                        0 => (0, 0x7e0, vec![3, 0x22, 0xf1, 0x90]),
                        1 => {
                            let [high, low] = (round as u16).to_be_bytes();
                            (0, 0x7e8, vec![5, 0x62, 0xf1, 0x90, high, low])
                        }
                        2 => (1, 0x601, vec![4, round as u8, 0]),
                        _ => (0, 0x705, vec![state]),
                    },
                };
                let mut event = crate::recording_fixtures::frame(index);
                event.channel = canexus_core::event::ChannelId::new(channel);
                event.value = CanFrame::new(
                    CanId::standard(id).unwrap(),
                    CanFrameFlags::CLASSIC,
                    data.len() as u8,
                    &data,
                )
                .unwrap();
                event
            })
            .collect();
        let mut rig = ReplayRig::new(
            r#"import canexus

exchanges = values = 0

@canexus.on_uds(service=0x22, did=0xF190, channel="Body")
def answered(event):
    global exchanges
    if int.from_bytes(event["response"][3:], "big") != exchanges:
        canexus.write(f"unexpected answer {event} after {exchanges}", level="error")
    if event["timestamp_ns"] != (4 * exchanges + 1) * 1_000_000:
        canexus.write(f"unexpected time {event}", level="error")
    exchanges += 1
    if exchanges == 3000:
        canexus.write("all exchanges")

@canexus.on_canopen_state(node=5)
def state(event):
    canexus.write(f"{event['old']} to {event['new']} at {event['timestamp_ns'] // 1_000_000}")

@canexus.on_value("speed")
def value(sample):
    global values
    values += 1
    if values == 2999:
        canexus.write(f"all values, last {sample['value']}")

canexus.write("ready")
canexus.run()
"#,
            &frames,
            |set| {
                let context = crate::recording_fixtures::xcp_context(0);
                canexus_core::measurement::xcp_replay::ContextLog::new(set)
                    .sync(&[std::sync::Arc::new(context)])
                    .unwrap();
            },
        );
        rig.play("ready");
        rig.wait_line("all exchanges");
        rig.wait_line("pre_operational to operational at 6003");
        // Raw 2999 & 0xff = 183, 0.5 x + 10.
        rig.wait_line("all values, last 101.5");
        rig.close();
    }

    #[test]
    fn local_settings_are_stored_without_a_save_action() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        std::fs::write(&file, "schema_version = 1\n[project]\nname = \"Scripts\"\n[resources]\nscripts = [\"a.py\"]\n").unwrap();
        std::fs::write(dir.path().join("a.py"), "pass\n").unwrap();
        let local = tempfile::tempdir().unwrap();
        let store = local.path().join("scripts");
        let project = canexus_project::load(&file).unwrap();
        let ctx = egui::Context::default();
        let settle = |ui: &mut ScriptUi, done: &dyn Fn(&ScriptUi) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(ui) {
                assert!(Instant::now() < deadline, "{}", ui.notice);
                ui.poll(&ctx);
                thread::sleep(Duration::from_millis(10));
            }
        };
        let mut ui = ScriptUi::with_store(Some(store.clone()));
        ui.set_project(Some(&project));
        settle(&mut ui, &|ui| ui.saved_preferences.is_some());
        assert!(!store.exists(), "opening a project stores nothing");
        // Only the path form matters; it differs per platform.
        let interpreter = local.path().join("python").display().to_string();
        ui.interpreter.clone_from(&interpreter);
        ui.rows[0].enable(false);
        settle(&mut ui, &|ui| {
            ui.preference_job.is_none()
                && ui.changed_preferences.is_none()
                && ui.saved_preferences.as_ref() == Some(&ui.current_preferences())
        });
        let mut again = ScriptUi::with_store(Some(store));
        again.set_project(Some(&project));
        settle(&mut again, &|ui| ui.saved_preferences.is_some());
        assert_eq!(again.interpreter, interpreter);
        assert!(!again.rows[0].enabled);
    }
}
