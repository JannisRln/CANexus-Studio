//! Headless, explicitly started Python worker sessions.
//!
//! Call this supervisor only from a control worker, never from capture or GUI
//! threads. Process isolation is not a security sandbox: only trusted scripts
//! and locally selected interpreters may be launched. No device API is exposed.

pub mod messages;
pub mod native_jobs;
pub mod preparation;
mod process_control;
pub mod runtime_profile;
pub mod service;
pub mod test_runner;

use crate::app_service::ErrorKind;
use crate::project_path::{ProjectPathContext, ProjectPathError};
use crate::script_ipc::{Binding, Bridge, ScriptAccess, ScriptLoad};
pub use messages::{ScriptMessage, ScriptMessageLevel, ScriptMessageStatus};
use preparation::{PreparationRevision, PreparationStatus, PrepareLaunch};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, TrySendError},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use test_runner::{TestLimits, TestPhase, TestReport, TestRun, TestSelection};

/// Maximum number of retained sessions, including finished sessions.
pub const MAX_SCRIPT_SESSIONS: usize = 16;
/// Type stub (`canexus.pyi`) of the script API for editors.
pub const SDK_STUB: &str = include_str!("script_engine/canexus.pyi");
/// Maximum number of queued chunks per output stream.
pub const OUTPUT_CHUNKS: usize = 64;
/// Maximum bytes in an output chunk.
pub const OUTPUT_CHUNK_BYTES: usize = 1024;

/// Explicit approval from the trusted entry point, never from project data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchApproval {
    Denied,
    TrustedScript,
}

/// Process state observed by the supervisor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptState {
    Running,
    Exited { success: bool, code: Option<i32> },
    Cancelled,
    TimedOut,
}

/// Observed natural process termination; a nonzero exit is not necessarily a crash.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkerExit {
    Success,
    ExitCode(i32),
    UnixSignal(i32),
    WindowsExceptionLike(u32),
    Unknown,
}

fn classify_exit(status: ExitStatus) -> WorkerExit {
    if status.success() {
        return WorkerExit::Success;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return WorkerExit::UnixSignal(signal);
        }
    }
    if let Some(code) = status.code() {
        #[cfg(windows)]
        if (code as u32 & 0xC000_0000) == 0xC000_0000 {
            return WorkerExit::WindowsExceptionLike(code as u32);
        }
        return WorkerExit::ExitCode(code);
    }
    WorkerExit::Unknown
}

/// Why a managed worker was cancelled by its owner or lifecycle fence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptStopReason {
    Owner,
    SessionEnded,
    ProjectOrClientEnded,
    LeaseExpired,
    ServiceUnavailable,
    PreparationTimeout,
}

impl ScriptStopReason {
    fn detail(self) -> &'static str {
        match self {
            Self::Owner => "cancelled by owner",
            Self::SessionEnded => "measurement session ended",
            Self::ProjectOrClientEnded => "project closed or client disconnected",
            Self::LeaseExpired => "script permission lease expired",
            Self::ServiceUnavailable => "application service unavailable",
            Self::PreparationTimeout => "script preparation deadline exceeded",
        }
    }
}

/// Independent, bounded output streams.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Stream counters; bytes dropped on queue saturation are never hidden.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputStatus {
    pub dropped_bytes: u64,
    pub read_failed: bool,
    pub finished: bool,
}

/// Errors returned by the worker supervisor.
#[derive(Debug)]
pub enum ScriptError {
    NotApproved,
    Capacity,
    DuplicateSession,
    UnknownSession,
    StillActive,
    InvalidInterpreter,
    InvalidScript,
    InvalidTestLimits,
    InvalidTestSelection,
    InvalidPreparation,
    ProjectPath(ProjectPathError),
    Service(ErrorKind),
    Io(io::Error),
}

impl From<io::Error> for ScriptError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Default)]
struct StreamCounters {
    dropped: AtomicU64,
    failed: AtomicBool,
}

struct OutputReader {
    receiver: Receiver<Vec<u8>>,
    counters: Arc<StreamCounters>,
    thread: JoinHandle<()>,
}

impl OutputReader {
    fn spawn(mut pipe: impl Read + Send + 'static) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(OUTPUT_CHUNKS);
        let counters = Arc::new(StreamCounters::default());
        let writer_counters = Arc::clone(&counters);
        let thread = thread::Builder::new()
            .name("canexus-script-output".into())
            .spawn(move || {
                let mut buffer = [0; OUTPUT_CHUNK_BYTES];
                loop {
                    match pipe.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => match sender.try_send(buffer[..count].to_vec()) {
                            Ok(()) => {}
                            Err(TrySendError::Full(bytes)) => {
                                writer_counters
                                    .dropped
                                    .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                            }
                            Err(TrySendError::Disconnected(_)) => break,
                        },
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(_) => {
                            writer_counters.failed.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            receiver,
            counters,
            thread,
        })
    }

    fn status(&self) -> OutputStatus {
        OutputStatus {
            dropped_bytes: self.counters.dropped.load(Ordering::Relaxed),
            read_failed: self.counters.failed.load(Ordering::Relaxed),
            finished: self.thread.is_finished(),
        }
    }
}

struct ScriptWorker {
    child: Child,
    state: ScriptState,
    stdout: OutputReader,
    stderr: OutputReader,
    bridge: Option<Bridge>,
    tests: Option<Arc<Mutex<TestRun>>>,
    stop_reason: Option<ScriptStopReason>,
    natural_exit: Option<WorkerExit>,
    compile_deadline: Option<Instant>,
}

fn exited(status: ExitStatus) -> ScriptState {
    ScriptState::Exited {
        success: status.success(),
        code: status.code(),
    }
}

impl ScriptWorker {
    fn poll(&mut self) -> io::Result<ScriptState> {
        if self.state == ScriptState::Running {
            if let Some(status) = process_control::try_wait(&mut self.child)? {
                self.state = exited(status);
                self.natural_exit = Some(classify_exit(status));
                self.test_exit(status.success());
            } else if self
                .compile_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
                || self
                    .tests
                    .as_ref()
                    .is_some_and(|tests| tests.lock().is_ok_and(|tests| tests.expired()))
            {
                return self.terminate(ScriptState::TimedOut, None);
            } else if let Some(reason) = self.bridge.as_ref().and_then(Bridge::scope_end) {
                return self.terminate(ScriptState::Cancelled, Some(reason));
            }
        }
        if self.state != ScriptState::Running {
            if let Some(bridge) = &self.bridge {
                bridge.close();
            }
        }
        Ok(self.state)
    }

    fn test_exit(&self, success: bool) {
        if let Some(tests) = &self.tests {
            if let Ok(mut tests) = tests.lock() {
                tests.process_exit(success);
            }
        }
    }

    fn terminate(
        &mut self,
        state: ScriptState,
        reason: Option<ScriptStopReason>,
    ) -> io::Result<ScriptState> {
        if let Err(error) = process_control::kill(&mut self.child) {
            if let Some(status) = process_control::try_wait(&mut self.child)? {
                self.state = exited(status);
                self.natural_exit = Some(classify_exit(status));
                self.test_exit(status.success());
            } else {
                return Err(error);
            }
        } else {
            self.child.wait()?;
            self.state = state;
            self.stop_reason = reason;
            if let Some(tests) = &self.tests {
                if let Ok(mut tests) = tests.lock() {
                    let (phase, detail) = if state == ScriptState::TimedOut {
                        (TestPhase::TimedOut, "test deadline exceeded")
                    } else {
                        (
                            TestPhase::Cancelled,
                            reason.unwrap_or(ScriptStopReason::Owner).detail(),
                        )
                    };
                    tests.interrupt(phase, detail);
                }
            }
        }
        if let Some(bridge) = &self.bridge {
            bridge.close();
        }
        Ok(self.state)
    }

    fn stop(&mut self) -> io::Result<ScriptState> {
        if self.poll()? == ScriptState::Running {
            return self.terminate(ScriptState::Cancelled, Some(ScriptStopReason::Owner));
        }
        Ok(self.state)
    }

    fn output(&self, stream: OutputStream) -> &OutputReader {
        match stream {
            OutputStream::Stdout => &self.stdout,
            OutputStream::Stderr => &self.stderr,
        }
    }
}

impl Drop for ScriptWorker {
    fn drop(&mut self) {
        if self.stop().is_err() && self.state == ScriptState::Running {
            // Last-resort direct-child cleanup if containment failed. Stop's
            // explicit error is authoritative; Drop cannot return it.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // Do not join a pipe reader here: an escaped descendant may hold it.
        // Dropping its receiver makes the reader exit on its next successful read.
    }
}

enum LaunchMode {
    CompileOnly(Duration),
    Plain,
    Managed(ScriptAccess),
    Tests(TestLaunch),
    Prepared(PrepareLaunch),
}

/// Owner-selected permissions and deadlines for a function-test worker.
pub struct TestLaunch {
    pub access: ScriptAccess,
    pub limits: TestLimits,
    pub selection: TestSelection,
}

/// Bounded collection of independently owned Python processes.
///
/// Construction is inert. Start requires explicit trusted-owner approval for
/// every execution session. Linux workers use a dedicated process group;
/// other platforms currently guarantee direct-child cleanup only.
/// This is an internal API, not a public plugin ABI.
#[derive(Default)]
pub struct ScriptEngine {
    sessions: BTreeMap<u64, ScriptWorker>,
}

impl ScriptEngine {
    /// Launches a project-relative script using an absolute local interpreter.
    ///
    /// The caller must select the interpreter independently of project data.
    /// No shell, package installation, implicit auto-run or device access is
    /// provided. A symlinked script outside the project root is rejected.
    pub fn start(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
    ) -> Result<u32, ScriptError> {
        self.start_inner(
            id,
            project,
            script,
            interpreter,
            approval,
            LaunchMode::Plain,
        )
    }

    /// Compiles a bounded project source without importing or executing it.
    ///
    /// The interpreter must be selected by the trusted host. Site initialization
    /// is disabled for this operation. Poll on the control worker to enforce the
    /// deadline; read the bounded JSON diagnostic from stdout after completion.
    /// No script-execution approval, service binding or on-disk artifact is used.
    pub fn start_compile(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        timeout: Duration,
    ) -> Result<u32, ScriptError> {
        self.start_inner(
            id,
            project,
            script,
            interpreter,
            LaunchApproval::Denied,
            LaunchMode::CompileOnly(timeout),
        )
    }

    /// Starts a trusted script with a host-owned, read-only Python API.
    /// The caller must not hold the application service mutex. All user
    /// output is redirected to stderr; stdout is reserved for IPC.
    pub fn start_sdk(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
        access: ScriptAccess,
    ) -> Result<u32, ScriptError> {
        self.start_inner(
            id,
            project,
            script,
            interpreter,
            approval,
            LaunchMode::Managed(access),
        )
    }

    /// Starts an explicitly approved file of Python test functions with the
    /// same scoped SDK as ordinary scripts. Poll regularly on a control worker
    /// to enforce the host-selected deadlines and reap the process.
    pub fn start_tests(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
        launch: TestLaunch,
    ) -> Result<u32, ScriptError> {
        self.start_inner(
            id,
            project,
            script,
            interpreter,
            approval,
            LaunchMode::Tests(launch),
        )
    }

    /// Starts authorized initialization before measurement activation.
    /// No session or live grants are allowed in the preparation binding.
    pub fn prepare(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
        launch: PrepareLaunch,
    ) -> Result<u32, ScriptError> {
        self.start_inner(
            id,
            project,
            script,
            interpreter,
            approval,
            LaunchMode::Prepared(launch),
        )
    }

    /// Returns preparation state separately from process state.
    pub fn preparation_status(&self, id: u64) -> Result<Option<PreparationStatus>, ScriptError> {
        let worker = self.sessions.get(&id).ok_or(ScriptError::UnknownSession)?;
        Ok(worker.bridge.as_ref().and_then(Bridge::preparation_status))
    }

    /// Bind an already prepared worker to an exact live session. Call on the
    /// control worker, before releasing the measurement's first-event barrier.
    pub fn activate_prepared(
        &mut self,
        id: u64,
        revision: PreparationRevision,
        access: ScriptAccess,
    ) -> Result<(), ScriptError> {
        let worker = self
            .sessions
            .get_mut(&id)
            .ok_or(ScriptError::UnknownSession)?;
        if worker.poll()? != ScriptState::Running {
            return Err(ScriptError::InvalidPreparation);
        }
        worker
            .bridge
            .as_ref()
            .ok_or(ScriptError::InvalidPreparation)?
            .activate_prepared(revision, access)
    }

    /// Stage all prepared bindings before releasing any worker. The caller
    /// must keep the existing measurement ingress gate closed until success.
    /// This does not open capture or grant active operation permissions.
    fn activate_prepared_group(
        &mut self,
        mut requests: Vec<service::PreparedActivation>,
    ) -> Result<(), service::GroupActivationError> {
        use service::GroupActivationError;

        let Some(first) = requests.first() else {
            return Ok(());
        };
        let Some(session) = first.access.session else {
            return Err(GroupActivationError::InvalidGroup);
        };
        if requests.len() > MAX_SCRIPT_SESSIONS
            || requests.iter().enumerate().any(|(index, request)| {
                request.access.session != Some(session)
                    || request.access.project != session.project()
                    || !Arc::ptr_eq(&first.access.service, &request.access.service)
                    || requests[..index].iter().any(|prior| prior.id == request.id)
            })
        {
            return Err(GroupActivationError::InvalidGroup);
        }

        requests.sort_unstable_by_key(|request| request.id);
        let ids: Vec<_> = requests.iter().map(|request| request.id).collect();
        let activation = Arc::new(AtomicBool::new(false));
        let result = (|| {
            for request in requests {
                let id = request.id;
                let stage = (|| {
                    let worker = self
                        .sessions
                        .get_mut(&id)
                        .ok_or(ScriptError::UnknownSession)?;
                    if worker.poll()? != ScriptState::Running {
                        return Err(ScriptError::InvalidPreparation);
                    }
                    worker
                        .bridge
                        .as_ref()
                        .ok_or(ScriptError::InvalidPreparation)?
                        .stage_prepared(request.revision, request.access, Arc::clone(&activation))
                })();
                stage.map_err(|error| (id, error))?;
            }
            // Detect a worker that died or lost its lease during staging.
            for &id in &ids {
                let check = (|| {
                    if self.poll(id)? != ScriptState::Running
                        || self.preparation_status(id)?.is_none_or(|status| {
                            status.phase != preparation::PreparationPhase::Ready
                        })
                    {
                        return Err(ScriptError::InvalidPreparation);
                    }
                    Ok(())
                })();
                check.map_err(|error| (id, error))?;
            }
            Ok(())
        })();
        if let Err((id, error)) = result {
            let cleanup = ids
                .into_iter()
                .filter_map(|id| self.stop(id).err().map(|error| (id, error)))
                .collect();
            return Err(GroupActivationError::Worker { id, error, cleanup });
        }
        // Every subscription exists before any worker can observe activation.
        activation.store(true, Ordering::Release);
        for id in ids {
            if let Some(bridge) = self
                .sessions
                .get(&id)
                .and_then(|worker| worker.bridge.as_ref())
            {
                bridge.wake_activation();
            }
        }
        Ok(())
    }

    /// Stop every retained worker independently on the control worker.
    pub fn stop_all(&mut self) -> Vec<(u64, Result<ScriptState, ScriptError>)> {
        self.sessions
            .iter_mut()
            .map(|(&id, worker)| (id, worker.stop().map_err(ScriptError::from)))
            .collect()
    }

    fn start_inner(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
        mode: LaunchMode,
    ) -> Result<u32, ScriptError> {
        if approval != LaunchApproval::TrustedScript && !matches!(&mode, LaunchMode::CompileOnly(_))
        {
            return Err(ScriptError::NotApproved);
        }
        if self.sessions.contains_key(&id) {
            return Err(ScriptError::DuplicateSession);
        }
        if self.sessions.len() >= MAX_SCRIPT_SESSIONS {
            return Err(ScriptError::Capacity);
        }
        if !interpreter.is_absolute() || !interpreter.is_file() {
            return Err(ScriptError::InvalidInterpreter);
        }
        let root = project.project_dir().canonicalize()?;
        // Project-relative, but may live outside the project folder (DEV-DEC-052).
        let source_path = project
            .resolve_literal(script)
            .map_err(ScriptError::ProjectPath)?;
        let path = source_path.canonicalize()?;
        if !path.is_file() {
            return Err(ScriptError::InvalidScript);
        }

        let mut prepared = None;
        let mut compile_only = None;
        let (access, tests) = match mode {
            LaunchMode::CompileOnly(timeout) => {
                if timeout.is_zero() || timeout > Duration::from_secs(300) {
                    return Err(ScriptError::InvalidPreparation);
                }
                compile_only = Some((preparation::source_digest(&path)?, Instant::now() + timeout));
                (None, None)
            }
            LaunchMode::Plain => (None, None),
            LaunchMode::Managed(access) => (Some(access), None),
            LaunchMode::Prepared(launch) => {
                if launch.access.session.is_some()
                    || launch.access.project_info
                    || launch.access.trace
                    || !launch.access.can_channels.is_empty()
                    || launch.timeout.is_zero()
                    || launch.timeout > Duration::from_secs(300)
                {
                    return Err(ScriptError::InvalidPreparation);
                }
                let digest = preparation::source_digest(&path)?;
                prepared = Some(crate::script_ipc::PreparedControl::new(
                    source_path,
                    path.clone(),
                    digest,
                    launch.revision,
                    launch.timeout,
                    launch.warmup,
                ));
                (Some(launch.access), None)
            }
            LaunchMode::Tests(launch) => {
                let TestLaunch {
                    access,
                    limits,
                    selection,
                } = launch;
                if !selection.valid() {
                    return Err(ScriptError::InvalidTestSelection);
                }
                if selection == TestSelection::Discover
                    && (access.session.is_some()
                        || access.project_info
                        || access.trace
                        || !access.can_channels.is_empty())
                {
                    return Err(ScriptError::Service(ErrorKind::InvalidScope));
                }
                if !limits.valid() {
                    return Err(ScriptError::InvalidTestLimits);
                }
                // Scripts outside the project folder keep their saved reference.
                let relative = match path.strip_prefix(&root) {
                    Ok(inside) => inside
                        .to_str()
                        .ok_or(ScriptError::InvalidScript)?
                        .replace(std::path::MAIN_SEPARATOR, "/"),
                    Err(_) => script.to_owned(),
                };
                let tests = Arc::new(Mutex::new(TestRun::new(relative, limits, selection)));
                (Some(access), Some(tests))
            }
        };

        // Preserve the supplied interpreter path, including venv symlinks.
        let binding = access
            .map(|access| Binding::connect_prepared(access, tests.clone(), prepared))
            .transpose()
            .map_err(ScriptError::Service)?;
        let is_prepared = binding.as_ref().is_some_and(Binding::is_prepared);
        let mut command = Command::new(interpreter);
        command.args(["-E", "-B", "-u"]);
        let bootstrap = if compile_only.is_some() {
            command.args([
                "-I",
                "-S",
                "-c",
                include_str!("script_engine/compile_worker.py"),
            ]);
            command.stdin(Stdio::null());
            None
        } else if binding.is_some() {
            let bootstrap = if tests.is_some() {
                concat!(
                    include_str!("script_engine/runtime_worker.py"),
                    "\n",
                    include_str!("script_engine/worker.py"),
                    "\n",
                    include_str!("script_engine/test_worker.py")
                )
            } else if is_prepared {
                concat!(
                    include_str!("script_engine/runtime_worker.py"),
                    "\n",
                    include_str!("script_engine/worker.py"),
                    "\n",
                    include_str!("script_engine/prepare_worker.py")
                )
            } else {
                concat!(
                    include_str!("script_engine/runtime_worker.py"),
                    "\n",
                    include_str!("script_engine/worker.py")
                )
            };
            // Windows limits the full process command line to 32,767 UTF-16
            // units. Transfer the trusted embedded code before the IPC bridge
            // starts, using the same buffered stdin that the worker will use.
            command.args([
                "-I",
                "-c",
                "import sys; exec(compile(sys.stdin.buffer.read(int(sys.argv.pop(1))), '<canexus-worker>', 'exec'))",
            ]);
            command.arg(bootstrap.len().to_string());
            command.stdin(Stdio::piped());
            Some(bootstrap)
        } else {
            command.args(["-I", "-c", include_str!("script_engine/plain_worker.py")]);
            command.stdin(Stdio::null());
            None
        };
        command.arg(path);
        if let Some((digest, _)) = &compile_only {
            command.arg(digest);
        } else if tests.is_some() {
            command.arg("--canexus-tests");
        } else if is_prepared {
            command.arg("--canexus-prepare");
        }
        command
            .current_dir(root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process_control::spawn(&mut command)?;
        let readers = (|| {
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing script stdout pipe"))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| io::Error::other("missing script stderr pipe"))?;
            let stderr = OutputReader::spawn(stderr)?;
            let (stdout, bridge) = if let Some(binding) = binding {
                let mut input = child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("missing script stdin pipe"))?;
                if let Some(bootstrap) = bootstrap {
                    input.write_all(bootstrap.as_bytes())?;
                }
                let bridge = Bridge::spawn(stdout, input, binding)?;
                (OutputReader::spawn(io::empty())?, Some(bridge))
            } else {
                (OutputReader::spawn(stdout)?, None)
            };
            Ok::<_, io::Error>((stdout, stderr, bridge))
        })();
        let (stdout, stderr, bridge) = match readers {
            Ok(readers) => readers,
            Err(error) => {
                if process_control::kill(&mut child).is_err() {
                    let _ = child.kill();
                }
                let _ = child.wait();
                return Err(error.into());
            }
        };
        let pid = child.id();
        let _ = self.sessions.insert(
            id,
            ScriptWorker {
                child,
                state: ScriptState::Running,
                stdout,
                stderr,
                bridge,
                tests,
                stop_reason: None,
                natural_exit: None,
                compile_deadline: compile_only.map(|(_, deadline)| deadline),
            },
        );
        Ok(pid)
    }

    /// Polls completion; an expired test deadline kills and reaps its child.
    /// Call on the control worker, never on a GUI or capture thread.
    pub fn poll(&mut self, id: u64) -> Result<ScriptState, ScriptError> {
        Ok(self
            .sessions
            .get_mut(&id)
            .ok_or(ScriptError::UnknownSession)?
            .poll()?)
    }

    /// Drives all retained sessions on the script-control worker. Each result
    /// is independent, so one worker error cannot prevent another lifecycle tick.
    pub fn poll_all(&mut self) -> Vec<(u64, Result<ScriptState, ScriptError>)> {
        self.sessions
            .iter_mut()
            .map(|(&id, worker)| (id, worker.poll().map_err(ScriptError::from)))
            .collect()
    }

    /// Returns the observed natural termination, including OS-specific details.
    /// Explicit cancellation and supervisor timeouts do not masquerade as crashes.
    pub fn natural_exit(&self, id: u64) -> Result<Option<WorkerExit>, ScriptError> {
        Ok(self
            .sessions
            .get(&id)
            .ok_or(ScriptError::UnknownSession)?
            .natural_exit)
    }

    /// Returns the reason for a cancelled session (None for natural exit/timeouts).
    pub fn stop_reason(&self, id: u64) -> Result<Option<ScriptStopReason>, ScriptError> {
        Ok(self
            .sessions
            .get(&id)
            .ok_or(ScriptError::UnknownSession)?
            .stop_reason)
    }

    /// Cancels the worker and reaps its direct child; safe to repeat.
    /// Linux also signals the worker's original process group.
    ///
    /// This operation may wait for the OS and belongs on a control worker.
    pub fn stop(&mut self, id: u64) -> Result<ScriptState, ScriptError> {
        Ok(self
            .sessions
            .get_mut(&id)
            .ok_or(ScriptError::UnknownSession)?
            .stop()?)
    }

    /// Takes one bounded chunk without waiting. Output is raw bytes because
    /// UTF-8 code points and lines may cross chunk boundaries.
    pub fn read_output(
        &self,
        id: u64,
        stream: OutputStream,
    ) -> Result<Option<Vec<u8>>, ScriptError> {
        let reader = self
            .sessions
            .get(&id)
            .ok_or(ScriptError::UnknownSession)?
            .output(stream);
        Ok(reader.receiver.try_recv().ok())
    }

    /// Returns the current stream loss, read failure and completion state.
    pub fn output_status(
        &self,
        id: u64,
        stream: OutputStream,
    ) -> Result<OutputStatus, ScriptError> {
        Ok(self
            .sessions
            .get(&id)
            .ok_or(ScriptError::UnknownSession)?
            .output(stream)
            .status())
    }

    /// Drains up to `max` queued `canexus.write` messages in write order.
    /// Never blocks; plain workers without an SDK binding yield none.
    pub fn read_messages(&self, id: u64, max: usize) -> Result<Vec<ScriptMessage>, ScriptError> {
        let worker = self.sessions.get(&id).ok_or(ScriptError::UnknownSession)?;
        Ok(worker
            .bridge
            .as_ref()
            .map(|bridge| bridge.read_messages(max))
            .unwrap_or_default())
    }

    /// Returns the pending count and the number of dropped messages.
    pub fn message_status(&self, id: u64) -> Result<ScriptMessageStatus, ScriptError> {
        let worker = self.sessions.get(&id).ok_or(ScriptError::UnknownSession)?;
        Ok(worker
            .bridge
            .as_ref()
            .map(Bridge::message_status)
            .unwrap_or_default())
    }

    /// Returns what waits for the script and how long its handlers take.
    /// Never waits for the script; `None` for a plain worker.
    pub fn load(&self, id: u64) -> Result<Option<ScriptLoad>, ScriptError> {
        let worker = self.sessions.get(&id).ok_or(ScriptError::UnknownSession)?;
        Ok(worker.bridge.as_ref().map(Bridge::load))
    }

    /// Returns a structured test snapshot, or None for an ordinary script.
    pub fn test_report(&self, id: u64) -> Result<Option<TestReport>, ScriptError> {
        let worker = self.sessions.get(&id).ok_or(ScriptError::UnknownSession)?;
        worker
            .tests
            .as_ref()
            .map(|tests| {
                tests
                    .lock()
                    .map(|tests| tests.snapshot())
                    .map_err(|_| ScriptError::Io(io::Error::other("test report poisoned")))
            })
            .transpose()
    }

    /// Returns whether IPC failed, or None for a plain worker.
    pub fn ipc_failed(&self, id: u64) -> Result<Option<bool>, ScriptError> {
        let worker = self.sessions.get(&id).ok_or(ScriptError::UnknownSession)?;
        Ok(worker.bridge.as_ref().map(Bridge::failed))
    }

    /// Releases a finished session, discarding any unread output.
    ///
    /// A slot cannot be reused until both readers have finished, bounding
    /// the number of readers even if a script's descendants keep pipes open.
    pub fn remove(&mut self, id: u64) -> Result<(), ScriptError> {
        let worker = self
            .sessions
            .get_mut(&id)
            .ok_or(ScriptError::UnknownSession)?;
        if worker.poll()? == ScriptState::Running
            || !worker.stdout.thread.is_finished()
            || !worker.stderr.thread.is_finished()
            || worker
                .bridge
                .as_ref()
                .is_some_and(|bridge| !bridge.finished())
        {
            return Err(ScriptError::StillActive);
        }
        let _ = self.sessions.remove(&id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let sequence = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "canexus-script-test-{}-{sequence}",
                std::process::id()
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn project(&self) -> ProjectPathContext {
            ProjectPathContext::new(&self.0.join("canexus.toml")).unwrap()
        }

        fn write(&self, name: &str, content: &str) {
            fs::write(self.0.join(name), content).unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn python() -> PathBuf {
        let result = Command::new("python")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("script-engine integration tests require Python on PATH");
        assert!(result.status.success());
        PathBuf::from(String::from_utf8(result.stdout).unwrap().trim())
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready() {
            assert!(Instant::now() < deadline, "script fixture timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn finished(engine: &mut ScriptEngine, id: u64) {
        wait_until(|| {
            engine.poll(id).unwrap() != ScriptState::Running
                && engine
                    .output_status(id, OutputStream::Stdout)
                    .unwrap()
                    .finished
                && engine
                    .output_status(id, OutputStream::Stderr)
                    .unwrap()
                    .finished
        });
    }

    #[test]
    fn denied_start_is_inert() {
        let fixture = Fixture::new();
        let mut engine = ScriptEngine::default();
        assert!(matches!(
            engine.start(
                1,
                &fixture.project(),
                "missing.py",
                Path::new("missing"),
                LaunchApproval::Denied,
            ),
            Err(ScriptError::NotApproved)
        ));
        assert!(matches!(engine.poll(1), Err(ScriptError::UnknownSession)));
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn compile_only_is_inert_and_reports_original_syntax_location() {
        let fixture = Fixture::new();
        fixture.write(
            "valid.py",
            "from pathlib import Path\nPath('sentinel').touch()\nimport missing_fixture_package\n",
        );
        fixture.write("broken.py", "# first line\ndef broken(:\n");
        fixture.write(
            "sitecustomize.py",
            "raise RuntimeError('must not import')\n",
        );
        let interpreter = python();
        let mut engine = ScriptEngine::default();
        for (id, name, success) in [(1, "valid.py", true), (2, "broken.py", false)] {
            engine
                .start_compile(
                    id,
                    &fixture.project(),
                    name,
                    &interpreter,
                    Duration::from_secs(10),
                )
                .unwrap();
            finished(&mut engine, id);
            assert_eq!(
                engine.natural_exit(id).unwrap(),
                Some(if success {
                    WorkerExit::Success
                } else {
                    WorkerExit::ExitCode(1)
                })
            );
            let mut output = Vec::new();
            while let Some(chunk) = engine.read_output(id, OutputStream::Stdout).unwrap() {
                output.extend(chunk);
            }
            let report: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(report["ok"], success);
            assert!(report["source"].as_str().unwrap().ends_with(name));
            if !success {
                assert_eq!(report["line"], 2);
                assert_eq!(report["kind"], "SyntaxError");
            }
            engine.remove(id).unwrap();
        }
        assert!(!fixture.0.join("sentinel").exists());
        assert!(!fixture.0.join("__pycache__").exists());
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn natural_signal_exit_is_distinct_from_supervisor_cancellation() {
        let fixture = Fixture::new();
        fixture.write(
            "signal_exit.py",
            "import os, signal\nos.kill(os.getpid(), signal.SIGKILL)\n",
        );
        let mut engine = ScriptEngine::default();
        engine
            .start(
                1,
                &fixture.project(),
                "signal_exit.py",
                &python(),
                LaunchApproval::TrustedScript,
            )
            .unwrap();
        finished(&mut engine, 1);
        assert_eq!(
            engine.natural_exit(1).unwrap(),
            Some(WorkerExit::UnixSignal(9))
        );
        engine.remove(1).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn linux_worker_group_releases_inherited_pipes_on_exit_and_stop() {
        let fixture = Fixture::new();
        let interpreter = python();
        let mut engine = ScriptEngine::default();
        for (id, stop) in [(1, false), (2, true)] {
            let marker = format!("child-{id}");
            let source = format!(
                "import subprocess, sys, time\nfrom pathlib import Path\nsubprocess.Popen([sys.executable, '-c', \"from pathlib import Path; import time; Path('{marker}').touch(); time.sleep(60)\"])\nwhile not Path('{marker}').exists(): time.sleep(0.01)\n{}\n",
                if stop { "time.sleep(60)" } else { "pass" }
            );
            fixture.write("tree.py", &source);
            engine
                .start(
                    id,
                    &fixture.project(),
                    "tree.py",
                    &interpreter,
                    LaunchApproval::TrustedScript,
                )
                .unwrap();
            wait_until(|| fixture.0.join(&marker).exists());
            if stop {
                assert_eq!(engine.stop(id).unwrap(), ScriptState::Cancelled);
                assert_eq!(engine.stop(id).unwrap(), ScriptState::Cancelled);
            }
            // The descendant holds both output pipes. Without group teardown,
            // finished() times out before its 60-second lifetime expires.
            finished(&mut engine, id);
            engine.remove(id).unwrap();
        }
    }

    #[test]
    fn bounded_reader_reports_every_discarded_byte() {
        let bytes = OUTPUT_CHUNK_BYTES * (OUTPUT_CHUNKS + 5);
        let reader = OutputReader::spawn(io::Cursor::new(vec![b'x'; bytes])).unwrap();
        wait_until(|| reader.thread.is_finished());
        let retained: usize = reader.receiver.try_iter().map(|chunk| chunk.len()).sum();
        assert_eq!(retained, OUTPUT_CHUNK_BYTES * OUTPUT_CHUNKS);
        assert_eq!(reader.status().dropped_bytes as usize + retained, bytes);
        assert!(!reader.status().read_failed);
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn independent_sessions_survive_failure_and_cancel() {
        let fixture = Fixture::new();
        fixture.write("fail.py", "raise RuntimeError('fixture failure')\n");
        fixture.write("wait.py", "import time\nwhile True: time.sleep(1)\n");
        let python = python();
        let mut engine = ScriptEngine::default();
        let project = fixture.project();
        let first = engine
            .start(
                1,
                &project,
                "fail.py",
                &python,
                LaunchApproval::TrustedScript,
            )
            .unwrap();
        let second = engine
            .start(
                2,
                &project,
                "wait.py",
                &python,
                LaunchApproval::TrustedScript,
            )
            .unwrap();
        assert_ne!(first, second);
        finished(&mut engine, 1);
        assert_eq!(
            engine.poll(1).unwrap(),
            ScriptState::Exited {
                success: false,
                code: Some(1),
            }
        );
        let mut stderr = Vec::new();
        while let Some(chunk) = engine.read_output(1, OutputStream::Stderr).unwrap() {
            stderr.extend(chunk);
        }
        assert!(String::from_utf8_lossy(&stderr).contains("fixture failure"));
        assert_eq!(engine.poll(2).unwrap(), ScriptState::Running);
        assert!(matches!(engine.remove(2), Err(ScriptError::StillActive)));
        assert_eq!(engine.stop(2).unwrap(), ScriptState::Cancelled);
        assert_eq!(engine.stop(2).unwrap(), ScriptState::Cancelled);
        finished(&mut engine, 2);
        engine.remove(1).unwrap();
        engine.remove(2).unwrap();
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn script_output_is_bounded_and_project_relative() {
        let fixture = Fixture::new();
        fixture.write("local.txt", "local");
        fixture.write(
            "run.py",
            "assert open('local.txt').read() == 'local'\nimport sys\nsys.stdout.write('x' * 262144)\n",
        );
        let mut engine = ScriptEngine::default();
        engine
            .start(
                3,
                &fixture.project(),
                "run.py",
                &python(),
                LaunchApproval::TrustedScript,
            )
            .unwrap();
        finished(&mut engine, 3);
        assert_eq!(
            engine.poll(3).unwrap(),
            ScriptState::Exited {
                success: true,
                code: Some(0),
            }
        );
        let mut retained = 0;
        while let Some(chunk) = engine.read_output(3, OutputStream::Stdout).unwrap() {
            retained += chunk.len() as u64;
        }
        let status = engine.output_status(3, OutputStream::Stdout).unwrap();
        assert!(status.dropped_bytes > 0);
        assert_eq!(retained + status.dropped_bytes, 262144);
        assert!(!status.read_failed);
    }

    fn service() -> Arc<std::sync::Mutex<crate::app_service::AppService>> {
        use crate::app_service::AppService;
        use crate::ingest::{BatchBudget, IngestConfig};
        use crate::session::{provider::CaptureProviders, FlushClock, SessionConfig};

        Arc::new(std::sync::Mutex::new(AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        )))
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn sdk_round_trip_uses_exact_read_grants_and_disconnects() {
        use crate::app_service::{
            AuditAction, Command, HostError, Origin, Permission, ProjectDetails, ProjectHandle,
            ProjectInfoProvider, Reply, Scope, SessionHandle, TraceProvider, TraceQuery, TraceRow,
            SERVICE_VERSION,
        };
        use crate::session::provider::ProviderId;
        use crate::SourceId;

        struct Project;
        impl ProjectInfoProvider for Project {
            fn project_info(&self, _: ProjectHandle) -> Result<ProjectDetails, HostError> {
                Ok(ProjectDetails {
                    name: "fixture".into(),
                    resources: Vec::new(),
                })
            }
        }

        struct Trace;
        impl TraceProvider for Trace {
            fn query(
                &self,
                _: SessionHandle,
                _: TraceQuery,
                _: usize,
            ) -> Result<Vec<TraceRow>, HostError> {
                Ok(vec![TraceRow {
                    sequence: 12,
                    source: SourceId::new(1),
                    timestamp_ns: 1234,
                    kind: 1,
                    data: vec![0, 255],
                    truncated: false,
                }])
            }
        }

        let service = service();
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session, owner) = {
            let mut host = service.lock().unwrap();
            host.set_project_info_provider(Box::new(Project));
            host.set_trace_provider(Box::new(Trace));
            let project = host.open_project(&[SourceId::new(1)]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected capture");
            };
            (project, session, owner)
        };

        let fixture = Fixture::new();
        fixture.write(
            "sdk.py",
            r#"import canexus
import time

# The host deliberately refuses a busy service lock rather than blocking capture.
# Retry only read-only fixture requests, not authorization or transport errors.
def read_with_backpressure(call):
    deadline = time.monotonic() + 2.0
    while True:
        try:
            return call()
        except canexus.ScriptApiError as error:
            if error.code != "unavailable" or time.monotonic() >= deadline:
                raise
            time.sleep(0.01)

assert canexus.ping() == {"ipc_version": 1}
try:
    read_with_backpressure(canexus.poll_signals)
except canexus.ScriptApiError as error:
    assert error.code == "permission_denied"
else:
    raise AssertionError("unexpected DBC catalog")
assert read_with_backpressure(canexus.project_info)["name"] == "fixture"
page = read_with_backpressure(lambda: canexus.trace(1))
assert page["rows"][0]["data"] == [0, 255]
assert page["rows"][0]["sequence"] == 12
print("sdk success")
"#,
        );
        fixture.write(
            "denied.py",
            r#"import canexus
import time

# The host deliberately refuses a busy service lock rather than blocking capture.
# Retry only read-only fixture requests, not authorization or transport errors.
def read_with_backpressure(call):
    deadline = time.monotonic() + 2.0
    while True:
        try:
            return call()
        except canexus.ScriptApiError as error:
            if error.code != "unavailable" or time.monotonic() >= deadline:
                raise
            time.sleep(0.01)

for call in (canexus.project_info, canexus.trace, canexus.poll_can):
    try:
        read_with_backpressure(call)
    except canexus.ScriptApiError as error:
        assert error.code == "permission_denied"
    else:
        raise AssertionError("unexpected permission")
print("denial success")
"#,
        );
        let mut engine = ScriptEngine::default();
        for (id, name, approved) in [(1, "sdk.py", true), (2, "denied.py", false)] {
            engine
                .start_sdk(
                    id,
                    &fixture.project(),
                    name,
                    &python(),
                    LaunchApproval::TrustedScript,
                    ScriptAccess {
                        service: Arc::clone(&service),
                        project,
                        session: Some(session),
                        expires_at: expiry,
                        project_info: approved,
                        trace: approved,
                        can_channels: Vec::new(),
                        queue_batches: 1,
                        status: None,
                        transmit: None,
                    },
                )
                .unwrap();
            finished(&mut engine, id);
            let state = engine.poll(id).unwrap();
            let mut output = Vec::new();
            while let Some(chunk) = engine.read_output(id, OutputStream::Stderr).unwrap() {
                output.extend(chunk);
            }
            let diagnostic = String::from_utf8_lossy(&output);
            assert_eq!(
                state,
                ScriptState::Exited {
                    success: true,
                    code: Some(0),
                },
                "{name}: {diagnostic}"
            );
            assert!(diagnostic.contains("success"), "{name}: {diagnostic}");
            assert!(engine
                .read_output(id, OutputStream::Stdout)
                .unwrap()
                .is_none());
            assert_eq!(engine.ipc_failed(id).unwrap(), Some(false));
            wait_until(|| match engine.remove(id) {
                Ok(()) => true,
                Err(ScriptError::StillActive) => false,
                Err(error) => panic!("unexpected removal error: {error:?}"),
            });
        }
        let mut host = service.lock().unwrap();
        assert_eq!(host.client_summaries().len(), 1);
        assert!(host.audit().any(|entry| {
            entry.origin == Some(Origin::Script) && entry.action == AuditAction::Disconnect
        }));
        host.stop_capture(session).unwrap();
        host.disconnect(owner);
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn sdk_write_delivers_bounded_ordered_messages() {
        use crate::SourceId;

        let service = service();
        let expiry = Instant::now() + Duration::from_secs(60);
        let project = service
            .lock()
            .unwrap()
            .open_project(&[SourceId::new(1)])
            .unwrap();
        let fixture = Fixture::new();
        fixture.write(
            "write.py",
            r#"import canexus

canexus.write("first")
canexus.write(42, "warning")
canexus.write("bad", level="error")
for level in ("INFO", "debug", "", None, 3):
    try:
        canexus.write("x", level)
    except ValueError:
        pass
    else:
        raise AssertionError("invalid level accepted")
canexus.write("é" * 5000)
for index in range(1100):
    canexus.write(str(index))
print("write done")
"#,
        );
        let mut engine = ScriptEngine::default();
        engine
            .start_sdk(
                1,
                &fixture.project(),
                "write.py",
                &python(),
                LaunchApproval::TrustedScript,
                ScriptAccess {
                    service: Arc::clone(&service),
                    project,
                    session: None,
                    expires_at: expiry,
                    project_info: false,
                    trace: false,
                    can_channels: Vec::new(),
                    queue_batches: 1,
                    status: None,
                    transmit: None,
                },
            )
            .unwrap();
        finished(&mut engine, 1);
        let mut output = Vec::new();
        while let Some(chunk) = engine.read_output(1, OutputStream::Stderr).unwrap() {
            output.extend(chunk);
        }
        assert_eq!(
            engine.poll(1).unwrap(),
            ScriptState::Exited {
                success: true,
                code: Some(0)
            },
            "{}",
            String::from_utf8_lossy(&output)
        );
        // 1024 retained of 3 + 1 + 1100 writes; the newest 80 were dropped.
        let status = engine.message_status(1).unwrap();
        assert_eq!(status.pending, messages::MAX_QUEUED_MESSAGES);
        assert_eq!(status.dropped, 3 + 1 + 1100 - 1024);
        let head = engine.read_messages(1, 4).unwrap();
        assert_eq!(
            head.iter()
                .map(|m| (m.level, m.text.as_str(), m.seq))
                .collect::<Vec<_>>(),
            vec![
                (ScriptMessageLevel::Info, "first", 0),
                (ScriptMessageLevel::Warning, "42", 1),
                (ScriptMessageLevel::Error, "bad", 2),
                (ScriptMessageLevel::Info, head[3].text.as_str(), 3),
            ]
        );
        assert!(head[3].text.len() <= messages::MAX_MESSAGE_BYTES);
        assert!(head[3].text.starts_with('é'));
        assert!(head[3].text.ends_with(messages::TRUNCATION_MARKER));
        let rest = engine.read_messages(1, usize::MAX).unwrap();
        assert_eq!(rest.len(), messages::MAX_QUEUED_MESSAGES - 4);
        assert!(rest.windows(2).all(|w| w[0].seq < w[1].seq));
        assert_eq!(rest[0].text, "0");
        assert!(engine.read_messages(1, 10).unwrap().is_empty());
        assert_eq!(engine.message_status(1).unwrap().pending, 0);
        assert!(matches!(
            engine.read_messages(9, 1),
            Err(ScriptError::UnknownSession)
        ));
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn sdk_can_callbacks_report_overflow_and_revoke() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::can::{CanFrame, CanFrameFlags, CanId};
        use crate::dbc::{import::parse_dbc_source, DbcCatalog, DbcChannel, DbcSourceId};
        use crate::event::{ChannelId, EventDirection, Observed, RawEventId};
        use crate::script_ipc::ScriptCanChannel;
        use crate::session::provider::{ProviderId, StartedProvider};
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };
        use crate::SourceId;

        let service = service();
        let expiry = Instant::now() + Duration::from_secs(60);
        let source = SourceId::new(1);
        let secondary = SourceId::new(2);
        let (project, session, input, independent) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[source, secondary]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected capture");
            };
            let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                panic!("expected CAN capture");
            };
            (
                project,
                session,
                capture.input(),
                capture.subscribe(source, 1).unwrap(),
            )
        };

        let definition = r#"BO_ 291 Engine: 1 ECU
 SG_ Speed : 0|8@1+ (0.5,1) [0|128.5] "km/h" ECU
VAL_ 291 Speed 42 "Running" ;
"#;
        let dbc = Arc::new(
            DbcCatalog::new(
                DbcChannel {
                    source,
                    channel: ChannelId::new(1),
                },
                vec![parse_dbc_source(DbcSourceId::new(7), true, definition).unwrap()],
            )
            .unwrap(),
        );
        let fixture = Fixture::new();
        fixture.write(
            "events.py",
            r#"import canexus
import pathlib
import time
while not pathlib.Path("published").exists():
    time.sleep(0.01)
assert [c["name"] for c in canexus.channels()] == ["powertrain", "body"]
power_stats = canexus.subscription_stats(channel="powertrain")
body_stats = canexus.subscription_stats(channel="body")
assert power_stats["subscription_id"] != body_stats["subscription_id"]
assert power_stats["pending_events"] == 1
assert power_stats["overflow_events"] == 2
assert body_stats["pending_events"] == 1 and body_stats["overflow_events"] == 0
for call, code in (
    (canexus.poll_can, "channel_required"),
    (lambda: canexus.poll_can(channel="missing"), "unknown_channel"),
    (lambda: canexus.poll_signals(channel="body"), "missing_dbc"),
):
    try:
        call()
    except canexus.ScriptApiError as error:
        assert error.code == code, error.code
    else:
        raise AssertionError(code)
try:
    canexus.poll_can(channel="body", max_bytes=2559)
except ValueError:
    pass
else:
    raise AssertionError("undersize raw snapshot budget accepted")
assert canexus.subscription_stats(channel="body")["pending_events"] == 1
body = canexus.poll_can(channel="body", max_bytes=2560)
assert body["logical_channel"] == "body"
assert body["frames"][0]["source"] == 2
assert body["frames"][0]["logical_channel"] == "body"
assert body["frames"][0]["data"] == [99]
speed = canexus.signal_key(0x123, "Speed")
cache = canexus.SignalCache([speed], channel="powertrain")
assert cache.get(speed) is None
try:
    cache.refresh(max_bytes=16383)
except ValueError:
    pass
else:
    raise AssertionError("undersize cache snapshot budget accepted")
assert canexus.subscription_stats(channel="powertrain")["pending_events"] == 1
try:
    canexus.poll_signals(channel="powertrain",
                         signals=[canexus.signal_key(0x123, "Unknown")])
except canexus.ScriptApiError as error:
    assert error.code == "unknown_signal", error.code
else:
    raise AssertionError("unknown signal was accepted")
frames, losses, timers, signals = [], [], [], []
canexus.run(on_frame=frames.append, on_loss=losses.append, cache=cache,
            on_signal=lambda signal, frame: signals.append((signal, frame)),
            on_timer=lambda: timers.append(1), interval_ms=10,
            stop=lambda: bool(frames and timers and signals))
assert frames[0]["can_id"] == 0x123
assert frames[0]["data"] == [42]
assert frames[0]["source"] == 1
assert frames[0]["direction"] == "rx"
assert frames[0]["logical_channel"] == "powertrain"
assert frames[0]["timestamp_origin"] == "Synthetic"
assert losses == [2], losses
signal, frame = signals[0]
assert signal["name"] == "Speed"
assert signal["message"] == "Engine"
assert signal["raw"] == 42
assert signal["raw_kind"] == "unsigned"
assert signal["physical"] == 22
assert signal["unit"] == "km/h"
assert signal["label"] == "Running"
assert signal["dbc_source"] == 7
assert frame["signals_omitted"] == 0
sample = cache.get(speed)
assert sample["signal"]["physical"] == 22
assert sample["frame"]["sequence"] == frames[0]["sequence"]
assert sample["incomplete"] is True
assert sample["overflow_events"] == 2
assert sample["age_ms"] >= 0
sample["signal"]["physical"] = -1
assert cache.get(speed)["signal"]["physical"] == 22
pathlib.Path("received").touch()
while not pathlib.Path("updated").exists():
    time.sleep(0.01)
while True:
    try:
        body = canexus.poll_can(channel="body")
    except canexus.ScriptApiError as error:
        if error.code not in ("unavailable", "rate_limited"):
            raise
        time.sleep(0.02)
    else:
        break
assert body["frames"] == [] and body["pending_events"] == 0
assert body["overflow_events"] == 0
body_stats = canexus.subscription_stats(channel="body")
assert body_stats["received_events"] == 1 and body_stats["overflow_events"] == 0
assert body_stats["pending_events"] == 0 and body_stats["peak_pending_batches"] == 1
# A signal callback requests stop while a frame callback is still pending.
# The decoded sample remains available, but no later callback may run.
stopped_signals, late_frames = [], []
canexus.run(cache=cache,
            on_signal=lambda signal, frame: stopped_signals.append(signal),
            on_frame=late_frames.append,
            stop=lambda: bool(stopped_signals))
assert len(stopped_signals) == 1
assert "error" in stopped_signals[0]
assert late_frames == [], late_frames
sample = cache.get(speed)
assert sample["frame"]["sequence"] == 3
assert "error" in sample["signal"] and "physical" not in sample["signal"]
assert sample["incomplete"] is True
# Both real IPC paths must respect cancellation before reporting an old
# cumulative loss count, even when the wait returns an empty page.
for dispatch in (
    lambda batch, loss, stop: canexus.run(
        on_batch=batch, on_loss=loss, stop=stop, channel="powertrain"),
    lambda batch, loss, stop: canexus.run_can_batches(
        batch, on_loss=loss, stop=stop, channel="powertrain", stop_check_ms=20),
):
    late = []
    checks = iter((False, True))
    dispatch(late.append, late.append, lambda: next(checks, True))
    assert late == [], late
    # Positive control: the loss remains visible when not already stopped.
    reported = []
    dispatch(late.append, reported.append, lambda: bool(reported))
    assert reported == [2], reported
    assert late == [], late
    assert canexus.subscription_stats(channel="powertrain")["overflow_events"] == 2
while True:
    try:
        snapshot = cache.refresh(max_bytes=16384)
    except canexus.ScriptApiError as error:
        if error.code not in ("unavailable", "rate_limited"):
            raise
        time.sleep(0.02)
    else:
        break
assert not snapshot["frames"] and snapshot["pending_events"] == 0
assert cache.get(speed)["frame"]["sequence"] == 3
pathlib.Path("checked").touch()
while not pathlib.Path("revoked").exists():
    time.sleep(0.01)
while True:
    try:
        cache.refresh()
    except canexus.ScriptApiError as error:
        if error.code == "unavailable":
            time.sleep(0.02)
            continue
        assert error.code == "permission_denied", error.code
        assert cache.get(speed) is None
        assert [c["name"] for c in canexus.channels()] == ["body"]
        try:
            canexus.poll_can()
        except canexus.ScriptApiError as missing_channel:
            assert missing_channel.code == "channel_required"
        else:
            raise AssertionError("implicit channel switched after revocation")
        break
    else:
        raise AssertionError("subscription still authorized")
print("event success")
"#,
        );
        let mut engine = ScriptEngine::default();
        engine
            .start_sdk(
                1,
                &fixture.project(),
                "events.py",
                &python(),
                LaunchApproval::TrustedScript,
                ScriptAccess {
                    service: Arc::clone(&service),
                    project,
                    session: Some(session),
                    expires_at: expiry,
                    project_info: false,
                    trace: false,
                    can_channels: vec![
                        ScriptCanChannel {
                            name: "powertrain".into(),
                            source,
                            channel: ChannelId::new(1),
                            dbc: Some(dbc),
                            transmit: None,
                        },
                        ScriptCanChannel {
                            name: "body".into(),
                            source: secondary,
                            channel: ChannelId::new(2),
                            dbc: None,
                            transmit: None,
                        },
                    ],
                    queue_batches: 1,
                    status: None,
                    transmit: None,
                },
            )
            .unwrap();
        for sequence in 0..3 {
            input
                .submit(
                    session.generation(),
                    Observed {
                        id: RawEventId { source, sequence },
                        channel: ChannelId::new(1),
                        timestamp: EventTimestamp::new(
                            sequence,
                            ClockDomainId::new(1),
                            TimestampResolution::new(1, 1).unwrap(),
                            TimestampOrigin::Synthetic,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction: EventDirection::Rx,
                        value: CanFrame::new(
                            CanId::standard(0x123).unwrap(),
                            CanFrameFlags::CLASSIC,
                            1,
                            &[42],
                        )
                        .unwrap(),
                    },
                )
                .unwrap();
            let received = independent.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(received.batch.events()[0].id.sequence, sequence);
        }
        input
            .submit(
                session.generation(),
                Observed {
                    id: RawEventId {
                        source: secondary,
                        sequence: 0,
                    },
                    channel: ChannelId::new(2),
                    timestamp: EventTimestamp::new(
                        0,
                        ClockDomainId::new(2),
                        TimestampResolution::new(1, 1).unwrap(),
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanFrame::new(
                        CanId::standard(0x123).unwrap(),
                        CanFrameFlags::CLASSIC,
                        1,
                        &[99],
                    )
                    .unwrap(),
                },
            )
            .unwrap();
        fixture.write("published", "");
        wait_until(|| fixture.0.join("received").exists());
        input
            .submit(
                session.generation(),
                Observed {
                    id: RawEventId {
                        source,
                        sequence: 3,
                    },
                    channel: ChannelId::new(1),
                    timestamp: EventTimestamp::new(
                        3,
                        ClockDomainId::new(1),
                        TimestampResolution::new(1, 1).unwrap(),
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanFrame::new(
                        CanId::standard(0x123).unwrap(),
                        CanFrameFlags::CLASSIC,
                        0,
                        &[],
                    )
                    .unwrap(),
                },
            )
            .unwrap();
        let received = independent.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(received.batch.events()[0].id.sequence, 3);
        input
            .submit(
                session.generation(),
                Observed {
                    id: RawEventId {
                        source: secondary,
                        sequence: 1,
                    },
                    channel: ChannelId::new(1),
                    timestamp: EventTimestamp::new(
                        1,
                        ClockDomainId::new(2),
                        TimestampResolution::new(1, 1).unwrap(),
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanFrame::new(
                        CanId::standard(0x123).unwrap(),
                        CanFrameFlags::CLASSIC,
                        1,
                        &[77],
                    )
                    .unwrap(),
                },
            )
            .unwrap();
        fixture.write("updated", "");
        wait_until(|| fixture.0.join("checked").exists());
        {
            let mut host = service.lock().unwrap();
            let client = host
                .client_summaries()
                .into_iter()
                .find(|client| client.origin == Origin::Script)
                .unwrap()
                .client;
            host.revoke(
                client,
                Scope::Session(session),
                Permission::ReceiveCapture(source),
            );
        }
        fixture.write("revoked", "");
        finished(&mut engine, 1);
        let mut output = Vec::new();
        while let Some(chunk) = engine.read_output(1, OutputStream::Stderr).unwrap() {
            output.extend(chunk);
        }
        assert_eq!(
            engine.poll(1).unwrap(),
            ScriptState::Exited {
                success: true,
                code: Some(0),
            },
            "{}",
            String::from_utf8_lossy(&output)
        );
        assert!(String::from_utf8_lossy(&output).contains("event success"));
        assert_eq!(independent.status().unwrap().overflow_events, 0);
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    fn test_access(
        service: &Arc<Mutex<crate::app_service::AppService>>,
        project: crate::app_service::ProjectHandle,
    ) -> ScriptAccess {
        ScriptAccess {
            service: Arc::clone(service),
            project,
            session: None,
            expires_at: Instant::now() + Duration::from_secs(60),
            project_info: false,
            trace: false,
            can_channels: Vec::new(),
            queue_batches: 1,
            status: None,
            transmit: None,
        }
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn function_tests_discover_and_report_all_outcomes() {
        use crate::SourceId;
        use test_runner::TestOutcome;

        let fixture = Fixture::new();
        fixture.write(
            "tests.py",
            r#"import canexus
from unittest import skip as imported_helper

def helper():
    raise RuntimeError("not a test")

def test_pass(canexus):
    assert canexus.ping() == {"ipc_version": 1}

def test_assertion():
    assert False, "<expected>&"

def test_skip():
    canexus.skip("not available")

def test_error():
    raise RuntimeError("test error")

def test_bad_fixture(other):
    pass

async def test_async():
    pass

if __name__ == "__main__":
    raise RuntimeError("main guard must not run")
"#,
        );
        let service = service();
        let project = service
            .lock()
            .unwrap()
            .open_project(&[SourceId::new(1)])
            .unwrap();
        let mut engine = ScriptEngine::default();
        engine
            .start_tests(
                1,
                &fixture.project(),
                "tests.py",
                &python(),
                LaunchApproval::TrustedScript,
                TestLaunch {
                    access: test_access(&service, project),
                    limits: TestLimits::default(),
                    selection: TestSelection::All,
                },
            )
            .unwrap();
        finished(&mut engine, 1);
        let report = engine.test_report(1).unwrap().unwrap();
        assert_eq!(report.phase, TestPhase::Finished);
        assert_eq!(report.file, "tests.py");
        assert_eq!(report.exit_code(), Some(2));
        assert_eq!(
            report
                .cases
                .iter()
                .map(|case| case.outcome)
                .collect::<Vec<_>>(),
            [
                TestOutcome::Passed,
                TestOutcome::Failed,
                TestOutcome::Skipped,
                TestOutcome::Error,
                TestOutcome::Error,
                TestOutcome::Error,
            ]
        );
        assert_eq!(report.cases[0].name, "test_pass");
        assert_eq!(report.cases[0].line, 7);
        let xml = report.junit_xml().unwrap();
        assert!(xml.contains("failures=\"1\""));
        assert!(xml.contains("errors=\"3\""));
        assert!(xml.contains("skipped=\"1\""));
        assert!(xml.contains("&lt;expected&gt;&amp;"));
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["cases"][1]["outcome"], "failed");
        wait_until(|| match engine.remove(1) {
            Ok(()) => true,
            Err(ScriptError::StillActive) => false,
            Err(error) => panic!("unexpected removal error: {error:?}"),
        });
        assert!(service.lock().unwrap().client_summaries().is_empty());
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn function_tests_timeout_cancel_and_worker_crash_are_not_passes() {
        use crate::SourceId;
        use test_runner::TestOutcome;

        let fixture = Fixture::new();
        fixture.write(
            "wait.py",
            "import time\ndef test_wait():\n    while True: time.sleep(0.1)\ndef test_later(): pass\n",
        );
        fixture.write("crash.py", "import os\ndef test_crash(): os._exit(0)\n");
        fixture.write(
            "import_error.py",
            "raise RuntimeError('import failed')\ndef test_later(): pass\n",
        );
        let service = service();
        let project = service
            .lock()
            .unwrap()
            .open_project(&[SourceId::new(1)])
            .unwrap();
        let mut engine = ScriptEngine::default();
        let interpreter = python();
        for (id, name, limits) in [
            (
                1,
                "wait.py",
                TestLimits {
                    suite_timeout: Duration::from_secs(12),
                    case_timeout: Duration::from_millis(300),
                },
            ),
            (2, "wait.py", TestLimits::default()),
            (3, "crash.py", TestLimits::default()),
            (4, "import_error.py", TestLimits::default()),
        ] {
            engine
                .start_tests(
                    id,
                    &fixture.project(),
                    name,
                    &interpreter,
                    LaunchApproval::TrustedScript,
                    TestLaunch {
                        access: test_access(&service, project),
                        limits,
                        selection: TestSelection::All,
                    },
                )
                .unwrap();
        }
        wait_until(|| {
            engine
                .test_report(2)
                .unwrap()
                .unwrap()
                .cases
                .first()
                .is_some_and(|case| case.outcome == TestOutcome::Running)
        });
        assert_eq!(engine.stop(2).unwrap(), ScriptState::Cancelled);
        for id in 1..=4 {
            finished(&mut engine, id);
        }
        assert_eq!(engine.poll(1).unwrap(), ScriptState::TimedOut);
        let timed = engine.test_report(1).unwrap().unwrap();
        assert_eq!(timed.exit_code(), Some(3));
        assert_eq!(timed.cases[0].outcome, TestOutcome::TimedOut);
        assert_eq!(timed.cases[1].outcome, TestOutcome::NotRun);
        let cancelled = engine.test_report(2).unwrap().unwrap();
        assert_eq!(cancelled.exit_code(), Some(4));
        assert_eq!(cancelled.cases[0].outcome, TestOutcome::Cancelled);
        assert_eq!(cancelled.cases[1].outcome, TestOutcome::NotRun);
        let crash = engine.test_report(3).unwrap().unwrap();
        assert_eq!(crash.exit_code(), Some(2));
        assert_eq!(crash.cases[0].outcome, TestOutcome::Error);
        let import = engine.test_report(4).unwrap().unwrap();
        assert_eq!(import.exit_code(), Some(2));
        assert_eq!(import.cases[0].outcome, TestOutcome::NotRun);
        assert!(import.diagnostic.contains("import failed"));
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn discovery_is_inert_and_selection_checks_all_names_before_import() {
        use crate::SourceId;
        use test_runner::TestOutcome;

        let fixture = Fixture::new();
        fixture.write(
            "selection.py",
            r#"from pathlib import Path
Path("imported").touch()

def test_first():
    Path("first").touch()

def test_second():
    Path("second").touch()

def test_unselected():
    raise AssertionError("not selected")
"#,
        );
        let service = service();
        let project = service
            .lock()
            .unwrap()
            .open_project(&[SourceId::new(1)])
            .unwrap();
        let mut engine = ScriptEngine::default();
        let interpreter = python();
        for (id, selection) in [
            (1, TestSelection::Discover),
            (2, TestSelection::Only(vec!["test_missing".into()])),
            (
                3,
                TestSelection::Only(vec!["test_second".into(), "test_first".into()]),
            ),
        ] {
            engine
                .start_tests(
                    id,
                    &fixture.project(),
                    "selection.py",
                    &interpreter,
                    LaunchApproval::TrustedScript,
                    TestLaunch {
                        access: test_access(&service, project),
                        limits: TestLimits::default(),
                        selection,
                    },
                )
                .unwrap();
            finished(&mut engine, id);
            let report = engine.test_report(id).unwrap().unwrap();
            match id {
                1 => {
                    assert_eq!(report.phase, TestPhase::Discovered);
                    assert!(report.discovery_only);
                    assert_eq!(report.exit_code(), Some(0));
                    assert_eq!(report.cases.len(), 3);
                    assert!(report
                        .cases
                        .iter()
                        .all(|case| case.outcome == TestOutcome::Pending));
                    assert!(report.junit_xml().is_none());
                    assert!(!fixture.0.join("imported").exists());
                }
                2 => {
                    assert_eq!(report.exit_code(), Some(2));
                    assert!(report.diagnostic.contains("test_missing"));
                    assert!(!fixture.0.join("imported").exists());
                }
                3 => {
                    assert_eq!(report.exit_code(), Some(0));
                    assert_eq!(report.cases.len(), 2);
                    assert_eq!(report.cases[0].name, "test_first");
                    assert_eq!(report.cases[1].name, "test_second");
                    assert!(fixture.0.join("first").exists());
                    assert!(fixture.0.join("second").exists());
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn managed_workers_follow_exact_session_project_and_lease_lifetime() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::session::provider::ProviderId;
        use crate::SourceId;

        let fixture = Fixture::new();
        fixture.write("idle.py", "import time\nwhile True: time.sleep(0.1)\n");
        let service = service();
        let (project, other, session) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[SourceId::new(1)]).unwrap();
            let other = host.open_project(&[SourceId::new(2)]).unwrap();
            let owner = host
                .connect(
                    project,
                    Origin::Gui,
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected capture");
            };
            (project, other, session)
        };
        let mut engine = ScriptEngine::default();
        let interpreter = python();
        let mut measurement = test_access(&service, project);
        measurement.session = Some(session);
        for (id, access) in [(1, measurement), (2, test_access(&service, other))] {
            engine
                .start_sdk(
                    id,
                    &fixture.project(),
                    "idle.py",
                    &interpreter,
                    LaunchApproval::TrustedScript,
                    access,
                )
                .unwrap();
        }
        service.lock().unwrap().stop_capture(session).unwrap();
        let states = engine.poll_all();
        assert_eq!(states[0].1.as_ref().unwrap(), &ScriptState::Cancelled);
        assert_eq!(states[1].1.as_ref().unwrap(), &ScriptState::Running);
        assert_eq!(
            engine.stop_reason(1).unwrap(),
            Some(ScriptStopReason::SessionEnded)
        );
        let mut stale = test_access(&service, project);
        stale.session = Some(session);
        assert!(matches!(
            engine.start_sdk(
                3,
                &fixture.project(),
                "idle.py",
                &interpreter,
                LaunchApproval::TrustedScript,
                stale,
            ),
            Err(ScriptError::Service(ErrorKind::StaleHandle))
        ));
        service.lock().unwrap().close_project(other);
        assert_eq!(engine.poll(2).unwrap(), ScriptState::Cancelled);
        assert_eq!(
            engine.stop_reason(2).unwrap(),
            Some(ScriptStopReason::ProjectOrClientEnded)
        );

        let mut expiring = test_access(&service, project);
        expiring.expires_at = Instant::now() + Duration::from_secs(1);
        engine
            .start_sdk(
                3,
                &fixture.project(),
                "idle.py",
                &interpreter,
                LaunchApproval::TrustedScript,
                expiring,
            )
            .unwrap();
        wait_until(|| engine.poll(3).unwrap() == ScriptState::Cancelled);
        assert_eq!(
            engine.stop_reason(3).unwrap(),
            Some(ScriptStopReason::LeaseExpired)
        );
    }

    fn prepare_fixture(
        service: &Arc<Mutex<crate::app_service::AppService>>,
        project: crate::app_service::ProjectHandle,
        warmup: bool,
    ) -> PrepareLaunch {
        PrepareLaunch {
            access: test_access(service, project),
            revision: PreparationRevision {
                configuration: 7,
                environment: 3,
            },
            timeout: Duration::from_secs(10),
            warmup,
        }
    }

    fn wait_preparation(engine: &mut ScriptEngine, id: u64) -> PreparationStatus {
        wait_until(|| {
            engine.poll(id).unwrap();
            engine.preparation_status(id).unwrap().unwrap().phase
                != preparation::PreparationPhase::Preparing
        });
        engine.preparation_status(id).unwrap().unwrap()
    }

    #[test]
    fn script_service_manual_measurement_requires_explicit_exact_scope() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::session::provider::ProviderId;
        use service::{ScriptService, ScriptServiceError};

        let application = service();
        let other = service();
        let source = crate::SourceId::new(1);
        let project = application.lock().unwrap().open_project(&[source]).unwrap();
        let live_project = other.lock().unwrap().open_project(&[source]).unwrap();
        let mut scripts = ScriptService::new(project, Arc::clone(&application));
        let fixture = Fixture::new();
        let make_access = |session| {
            let mut access = test_access(&other, live_project);
            access.session = session;
            access
        };
        assert!(matches!(
            scripts.bind_manual_measurement(&make_access(None)),
            Err(ScriptServiceError::InvalidScope)
        ));
        let session = {
            let mut host = other.lock().unwrap();
            let owner = host
                .connect(
                    live_project,
                    Origin::Gui,
                    Instant::now() + Duration::from_secs(30),
                )
                .unwrap();
            host.grant(
                owner,
                Scope::Project(live_project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project: live_project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual capture");
            };
            session
        };
        let attempt = |scripts: &mut ScriptService, access| {
            scripts.start_sdk(
                1,
                &fixture.project(),
                "not-executed.py",
                Path::new("not-executed"),
                LaunchApproval::Denied,
                access,
            )
        };
        assert!(matches!(
            attempt(&mut scripts, make_access(Some(session))),
            Err(ScriptServiceError::InvalidScope)
        ));
        scripts
            .bind_manual_measurement(&make_access(Some(session)))
            .unwrap();
        assert!(matches!(
            attempt(&mut scripts, make_access(Some(session))),
            Err(ScriptServiceError::Worker(ScriptError::NotApproved))
        ));
        assert!(matches!(
            attempt(&mut scripts, test_access(&application, project)),
            Err(ScriptServiceError::Worker(ScriptError::NotApproved))
        ));
        assert!(matches!(
            attempt(&mut scripts, make_access(None)),
            Err(ScriptServiceError::InvalidScope)
        ));
        other.lock().unwrap().stop_capture(session).unwrap();
        assert!(matches!(
            scripts.bind_manual_measurement(&make_access(Some(session))),
            Err(ScriptServiceError::InvalidScope)
        ));
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn script_service_manual_live_scope_cannot_bypass_preparation_or_reclamation() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::session::provider::ProviderId;
        use service::{ScriptPolicy, ScriptService, ScriptServiceError};

        let application = service();
        let source = crate::SourceId::new(1);
        let project = application.lock().unwrap().open_project(&[source]).unwrap();
        let owner = {
            let mut host = application.lock().unwrap();
            let owner = host
                .connect(
                    project,
                    Origin::Gui,
                    Instant::now() + Duration::from_secs(60),
                )
                .unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            owner
        };
        let start = || {
            let Reply::Started(session) = application
                .lock()
                .unwrap()
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual capture");
            };
            session
        };
        let access = |session| {
            let mut access = test_access(&application, project);
            access.session = Some(session);
            access
        };
        let session = start();
        let fixture = Fixture::new();
        fixture.write("idle.py", "import time\nwhile True: time.sleep(0.1)\n");
        let interpreter = python();
        let mut scripts = ScriptService::new(project, Arc::clone(&application));
        let launch = |scripts: &mut ScriptService, id, access, approval| {
            scripts.start_sdk(
                id,
                &fixture.project(),
                "idle.py",
                &interpreter,
                approval,
                access,
            )
        };

        scripts.register(1, ScriptPolicy::Required).unwrap();
        assert!(matches!(
            launch(
                &mut scripts,
                2,
                access(session),
                LaunchApproval::TrustedScript
            ),
            Err(ScriptServiceError::InvalidState)
        ));
        assert!(matches!(
            launch(
                &mut scripts,
                2,
                test_access(&application, project),
                LaunchApproval::Denied
            ),
            Err(ScriptServiceError::Worker(ScriptError::NotApproved))
        ));
        assert!(scripts.stop_all().is_empty());
        scripts.reset().unwrap();

        launch(
            &mut scripts,
            2,
            access(session),
            LaunchApproval::TrustedScript,
        )
        .unwrap();
        assert!(matches!(
            scripts.register(1, ScriptPolicy::Required),
            Err(ScriptServiceError::InvalidState)
        ));
        application.lock().unwrap().stop_capture(session).unwrap();
        assert_eq!(scripts.poll(2).unwrap(), ScriptState::Cancelled);
        let next = start();
        assert_ne!(session, next);
        assert!(matches!(
            launch(&mut scripts, 3, access(next), LaunchApproval::Denied),
            Err(ScriptServiceError::InvalidScope)
        ));
        wait_until(|| match scripts.remove_manual(2) {
            Ok(()) => true,
            Err(ScriptServiceError::Worker(ScriptError::StillActive)) => false,
            Err(error) => panic!("unexpected removal failure: {error:?}"),
        });
        assert!(matches!(
            launch(&mut scripts, 3, access(next), LaunchApproval::Denied),
            Err(ScriptServiceError::Worker(ScriptError::NotApproved))
        ));
        application.lock().unwrap().stop_capture(next).unwrap();
    }

    #[test]
    fn project_script_service_denies_wrong_scope_and_reserves_capacity() {
        use service::{Readiness, ScriptPolicy, ScriptService, ScriptServiceError};

        let application = service();
        let other_application = service();
        let source = crate::SourceId::new(1);
        let project = application.lock().unwrap().open_project(&[source]).unwrap();
        let other_project = other_application
            .lock()
            .unwrap()
            .open_project(&[source])
            .unwrap();
        let fixture = Fixture::new();
        let mut scripts = ScriptService::new(project, Arc::clone(&application));
        scripts.register(1, ScriptPolicy::Required).unwrap();
        scripts.register(2, ScriptPolicy::Optional).unwrap();
        assert!(matches!(
            scripts.prepare(
                1,
                &fixture.project(),
                "not-executed.py",
                Path::new("not-executed"),
                LaunchApproval::Denied,
                prepare_fixture(&other_application, other_project, false),
            ),
            Err(ScriptServiceError::InvalidScope)
        ));
        assert!(matches!(
            scripts.prepare(
                1,
                &fixture.project(),
                "not-executed.py",
                Path::new("not-executed"),
                LaunchApproval::Denied,
                prepare_fixture(&application, project, false),
            ),
            Err(ScriptServiceError::Worker(ScriptError::NotApproved))
        ));
        assert_eq!(
            scripts.readiness(),
            vec![(1, Readiness::Failed), (2, Readiness::Pending)]
        );
        assert!(matches!(
            scripts.disable_optional(1),
            Err(ScriptServiceError::Required)
        ));
        scripts.disable_optional(2).unwrap();
        for id in 3..=MAX_SCRIPT_SESSIONS as u64 {
            scripts.register(id, ScriptPolicy::Optional).unwrap();
        }
        assert!(matches!(
            scripts.start_sdk(
                100,
                &fixture.project(),
                "not-executed.py",
                Path::new("not-executed"),
                LaunchApproval::TrustedScript,
                test_access(&application, project),
            ),
            Err(ScriptServiceError::Capacity)
        ));
        assert!(scripts.stop_all().is_empty());
        scripts.reset().unwrap();
        assert!(scripts.readiness().is_empty());
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn project_script_group_releases_all_bindings_or_none() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::can::{CanFrame, CanFrameFlags, CanId};
        use crate::event::{ChannelId, EventDirection, Observed, RawEventId};
        use crate::script_ipc::ScriptCanChannel;
        use crate::session::provider::{ProviderId, StartedProvider};
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };
        use crate::SourceId;
        use service::{
            GroupActivationError, PreparedActivation, Readiness, ScriptPolicy, ScriptService,
            ScriptServiceError,
        };

        for fail in [true, false] {
            let fixture = Fixture::new();
            for id in [1, 2] {
                fixture.write(
                    &format!("script{id}.py"),
                    &format!(
                        r#"import canexus
from canexus import measurement
from pathlib import Path
@measurement.on_start
def start():
    Path("started{id}").touch()
    batches = []
    canexus.run(on_batch=batches.append, batch_size=1, stop=lambda: bool(batches))
    assert batches[0]["frames"][0]["sequence"] == 0
    assert batches[0]["frames"][0]["data"] == [42]
    Path("received{id}").touch()
"#
                    ),
                );
            }
            let application = service();
            let source = SourceId::new(1);
            let project = application.lock().unwrap().open_project(&[source]).unwrap();
            let mut scripts = ScriptService::new(project, Arc::clone(&application));
            scripts.register(1, ScriptPolicy::Required).unwrap();
            scripts.register(2, ScriptPolicy::Required).unwrap();
            scripts.register(3, ScriptPolicy::Optional).unwrap();
            assert!(matches!(
                scripts.disable_optional(1),
                Err(ScriptServiceError::Required)
            ));
            let mut launches = Vec::new();
            for id in [1, 2] {
                let launch = prepare_fixture(&application, project, false);
                launches.push((id, launch.revision, launch.access.expires_at));
                scripts
                    .prepare(
                        id,
                        &fixture.project(),
                        &format!("script{id}.py"),
                        &python(),
                        LaunchApproval::TrustedScript,
                        launch,
                    )
                    .unwrap();
            }
            wait_until(|| {
                scripts.readiness()
                    == vec![
                        (1, Readiness::Ready),
                        (2, Readiness::Ready),
                        (3, Readiness::Pending),
                    ]
            });
            let (session, input) = {
                let mut host = application.lock().unwrap();
                let owner = host.connect(project, Origin::Gui, launches[0].2).unwrap();
                host.grant(
                    owner,
                    Scope::Project(project),
                    Permission::StartCapture(ProviderId::VirtualCan),
                )
                .unwrap();
                let Reply::Started(session) = host
                    .dispatch(
                        owner,
                        SERVICE_VERSION,
                        Command::StartCapture {
                            project,
                            provider: ProviderId::VirtualCan,
                        },
                    )
                    .unwrap()
                else {
                    panic!("expected virtual capture");
                };
                let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                    panic!("expected CAN capture");
                };
                (session, capture.input())
            };
            assert!(matches!(
                scripts.activate(session, Vec::new()),
                Err(ScriptServiceError::NotReady(ids)) if ids == vec![3]
            ));
            scripts.disable_optional(3).unwrap();
            let requests = launches
                .into_iter()
                .map(|(id, mut revision, expiry)| {
                    if fail && id == 2 {
                        revision.configuration += 1;
                    }
                    let mut access = test_access(&application, project);
                    access.expires_at = expiry;
                    access.session = Some(session);
                    access.can_channels.push(ScriptCanChannel {
                        name: "powertrain".into(),
                        source,
                        channel: ChannelId::new(1),
                        dbc: None,
                        transmit: None,
                    });
                    PreparedActivation {
                        id,
                        revision,
                        access,
                    }
                })
                .collect();
            let result = scripts.activate(session, requests);
            if fail {
                assert!(matches!(
                    result,
                    Err(ScriptServiceError::Activation(GroupActivationError::Worker {
                        id: 2,
                        cleanup,
                        ..
                    })) if cleanup.is_empty()
                ));
                assert!(!fixture.0.join("started1").exists());
                assert!(!fixture.0.join("started2").exists());
            } else {
                result.unwrap();
                // The test producer is explicitly held until all subscriptions
                // have been staged. No application-wide ingress gate is claimed.
                input
                    .submit(
                        session.generation(),
                        Observed {
                            id: RawEventId {
                                source,
                                sequence: 0,
                            },
                            channel: ChannelId::new(1),
                            timestamp: EventTimestamp::new(
                                0,
                                ClockDomainId::new(1),
                                TimestampResolution::new(1, 1).unwrap(),
                                TimestampOrigin::Synthetic,
                                TimestampQuality::Uncorrelated,
                            ),
                            direction: EventDirection::Rx,
                            value: CanFrame::new(
                                CanId::standard(0x123).unwrap(),
                                CanFrameFlags::CLASSIC,
                                1,
                                &[42],
                            )
                            .unwrap(),
                        },
                    )
                    .unwrap();
                wait_until(|| {
                    let _ = scripts.poll_all();
                    fixture.0.join("received1").exists() && fixture.0.join("received2").exists()
                });
            }
            assert!(scripts
                .stop_all()
                .into_iter()
                .all(|(_, result)| result.is_ok()));
            // The project-wide script service must not stop acquisition.
            assert!(application.lock().unwrap().capture(session).is_some());
            application.lock().unwrap().stop_capture(session).unwrap();
            wait_until(|| scripts.reset().is_ok());
        }
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn measured_values_and_module_events_reach_their_handlers() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::event::ChannelId;
        use crate::script_ipc::values::{test_acquisition, test_batch};
        use crate::script_ipc::{ScriptCanChannel, ScriptStatus};
        use crate::session::provider::ProviderId;
        use crate::SourceId;
        use serde_json::{json, Value};

        let fixture = Fixture::new();
        fixture.write(
            "values.py",
            r#"import canexus
from pathlib import Path

assert canexus.values() == []
assert canexus.value("speed") is None
seen = []

@canexus.on_value("speed", ecu="Motor")
def speed(sample):
    if not seen:
        assert sample == {
            "name": "speed", "ecu": "Motor", "file": "src/motor.c", "channel": "Drive",
            "unit": "rpm", "value": 1.0, "raw": 2, "label": "Running", "timestamp_ns": 2,
        }, sample
    seen.append(sample["raw"])
    if len(seen) == 3000:
        assert canexus.value("speed", ecu="Motor")["raw"] == 2**64 - 1
        try:
            canexus.value("speed")
        except canexus.ScriptApiError as error:
            assert error.code == "ambiguous_value"
        else:
            raise AssertionError("two ECUs have this value")
        everything = canexus.values()
        assert len(everything) == 2002, len(everything)
        assert everything[1]["ecu"] == "Gear" and everything[1]["value"] is None

@canexus.on_value("sped")
def misspelled(sample):
    raise AssertionError(sample)

@canexus.on_timer(interval_ms=10)
def listening():
    Path("listening").touch()

answers = []

@canexus.on_uds(service=0x22)
def answered(exchange):
    assert exchange["channel"] == "Drive" and exchange["request"] is None, exchange
    answers.append((exchange["index"], len(exchange["response"])))

canexus.run(stop=lambda: len(seen) >= 3000 and len(answers) >= 40)
assert answers == [(index, 8000) for index in range(40)], answers
assert seen == [*range(2, 3001), 2**64 - 1]
Path("done").touch()

@canexus.on_value("speed")
def unclear(sample):
    pass

try:
    canexus.run()
except canexus.ScriptApiError as error:
    assert error.code == "ambiguous_value"
else:
    raise AssertionError("two ECUs have this value")
Path("refused").touch()
"#,
        );
        let service = service();
        let source = SourceId::new(1);
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[source]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected capture");
            };
            (project, session)
        };
        let status = Arc::new(ScriptStatus::default());
        let mut access = test_access(&service, project);
        access.expires_at = expiry;
        access.session = Some(session);
        access.status = Some(Arc::clone(&status));
        access.can_channels.push(ScriptCanChannel {
            name: "Drive".into(),
            source,
            channel: ChannelId::new(1),
            dbc: None,
            transmit: None,
        });
        let mut engine = ScriptEngine::default();
        engine
            .start_sdk(
                1,
                &fixture.project(),
                "values.py",
                &python(),
                LaunchApproval::TrustedScript,
                access,
            )
            .unwrap();
        wait_until(|| fixture.0.join("listening").exists());
        let other: Vec<String> = (0..2000).map(|index| format!("value_{index}")).collect();
        let mut names = vec![
            ("speed", "Motor", "src/motor.c"),
            ("speed", "Gear", "src/gear.c"),
        ];
        names.extend(
            other
                .iter()
                .map(|name| (name.as_str(), "Gear", "src/gear.c")),
        );
        // The channel in the name is the one of the script.
        let acquisition = test_acquisition(1, ChannelId::new(1), &names);
        // More than one answer holds, next to values nobody asked for.
        let mut readings = Vec::new();
        for raw in 2..=3000 {
            readings.extend([(0, raw), (2, raw)]);
        }
        readings.push((0, u64::MAX));
        for part in readings.chunks(500) {
            status.push_values(&test_batch(&acquisition, part, 0));
        }
        // Several answers full of module events; those of a channel without
        // approval stay away.
        for index in 0..40 {
            for channel in [2, 1] {
                let Value::Object(event) = json!({
                    "service": 0x22,
                    "index": index,
                    "request": null,
                    "response": "ab".repeat(8000),
                }) else {
                    unreachable!()
                };
                assert!(status.push_module_event(ChannelId::new(channel), "uds", event));
            }
        }
        let refused = fixture.0.join("refused");
        wait_until(|| fixture.0.join("done").exists());
        let warnings = engine.read_messages(1, 10).unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].text.starts_with("sped is not part of"));
        wait_until(|| {
            status.push_values(&test_batch(&acquisition, &[(0, 1)], 0));
            refused.exists() || engine.poll(1).unwrap() != ScriptState::Running
        });
        finished(&mut engine, 1);
        let errors = engine
            .read_output(1, OutputStream::Stderr)
            .unwrap()
            .unwrap_or_default();
        let errors = String::from_utf8_lossy(&errors);
        assert!(refused.exists(), "{errors}");
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn script_values_reach_the_signal_store_with_the_time_of_the_event() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::measurement::runtime::{script::tests as store, FeedOrigin, SignalHub};
        use crate::script_ipc::values::{test_acquisition, test_batch};
        use crate::script_ipc::{ScriptCanChannel, ScriptStatus};
        use crate::{event::ChannelId, session::provider::ProviderId, SourceId};
        let fixture = Fixture::new();
        fixture.write(
            "power.py",
            r#"import canexus
from pathlib import Path

def refused(code, *args, **more):
    try:
        canexus.set_signal(*args, **more)
    except canexus.ScriptApiError as error:
        assert error.code == code, error.code
    else:
        raise AssertionError(code)

refused("unknown_signal", "Power", 1)
refused("signal_has_formula", "Double", 1)
assert canexus.value("Power") is None
listed = {entry["name"]: entry for entry in canexus.values()}
assert listed.keys() == {"Battery power", "Double"}, listed
# Nothing shows this signal, so it is not computed yet.
double = canexus.value("Double")
assert (double["value"], double["unit"], double["ecu"]) == (None, "W", None), double
canexus.set_signal("Battery power", 1.5, timestamp_ns=120_000_000)
canexus.set_signal("Battery power", float("nan"), timestamp_ns=130_000_000)
seen = []

@canexus.on_value("speed")
def speed(sample):
    canexus.set_signal("Battery power", sample["raw"] * 2)
    seen.append(sample)

@canexus.on_timer(interval_ms=10)
def listening():
    if not seen:
        Path("listening").touch()

canexus.run(stop=lambda: len(seen) >= 1)
heard = []

@canexus.on_value("Double")
def doubled(sample):
    if sample["value"] == 14:
        assert (sample["raw"], sample["unit"], sample["channel"]) == (14, "W", "Drive")
        assert sample["timestamp_ns"] == 150_000_000
        assert canexus.value("Double") == sample
        Path("heard").touch()

canexus.set_signal("Battery power", 7)
Path("done").touch()

@canexus.on_timer(interval_ms=10)
def wait():
    pass

canexus.run(stop=lambda: Path("end").exists())
"#,
        );
        let service = service();
        let source = SourceId::new(1);
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[source]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            let provider = ProviderId::VirtualCan;
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(provider),
            )
            .unwrap();
            let start = Command::StartCapture { project, provider };
            let Reply::Started(session) = host.dispatch(owner, SERVICE_VERSION, start).unwrap()
            else {
                panic!("expected capture");
            };
            (project, session)
        };
        let hub = SignalHub::with_capacity(100).unwrap();
        store::define(&hub, "W");
        hub.with_state(|state| state.select(store::meta("power", "W")).unwrap());
        let feed = hub.feed(FeedOrigin::Live).bind_live(session).unwrap();
        feed.submit(&[store::frame(100), store::frame(150)]);
        let status = Arc::new(ScriptStatus::default());
        status.set_signal_output(feed, source, ChannelId::new(1), 0);
        let access = || {
            let mut access = test_access(&service, project);
            access.expires_at = expiry;
            access.session = Some(session);
            access.status = Some(Arc::clone(&status));
            access.can_channels.push(ScriptCanChannel {
                name: "Drive".into(),
                source,
                channel: ChannelId::new(1),
                dbc: None,
                transmit: None,
            });
            access
        };
        let mut engine = ScriptEngine::default();
        let start = |engine: &mut ScriptEngine, id, file: &str| {
            let approval = LaunchApproval::TrustedScript;
            let root = fixture.project();
            engine
                .start_sdk(id, &root, file, &python(), approval, access())
                .unwrap();
        };
        start(&mut engine, 1, "power.py");
        wait_until(|| fixture.0.join("listening").exists());
        let acquisition = test_acquisition(1, ChannelId::new(1), &[("speed", "Motor", "m.c")]);
        // This sample has the timestamp 2 ns, before the measurement.
        status.push_values(&test_batch(&acquisition, &[(0, 21)], 0));
        wait_until(|| fixture.0.join("done").exists());
        store::wait("three values", || store::values(&hub, "power").len() == 3);
        let values = store::values(&hub, "power");
        assert_eq!((values[0], values[2]), ((20, 1.5), (50, 7.0)));
        assert!(values[1].1.is_nan());
        assert_eq!(hub.counters().out_of_order, 1);
        // Another script cannot set the signal until this one ended.
        fixture.write(
            "other.py",
            "import canexus\ncanexus.set_signal('Battery power', 8)\n",
        );
        start(&mut engine, 2, "other.py");
        wait_until(|| engine.poll(2).unwrap() != ScriptState::Running);
        let mut errors = String::new();
        while let Some(part) = engine.read_output(2, OutputStream::Stderr).unwrap() {
            errors += &String::from_utf8_lossy(&part);
        }
        assert!(errors.contains("signal_in_use"), "{errors}");
        wait_until(|| fixture.0.join("heard").exists());
        assert!(status.reads_computed());
        std::fs::write(fixture.0.join("end"), "").unwrap();
        finished(&mut engine, 1);
        wait_until(|| !status.reads_computed());
        // An ECU variable with the name of a computed signal.
        let acquisition = test_acquisition(2, ChannelId::new(1), &[("Double", "Motor", "m.c")]);
        status.push_values(&test_batch(&acquisition, &[(0, 21)], 0));
        fixture.write(
            "mixed.py",
            r#"import canexus

@canexus.on_value("Double")
def double(sample):
    pass

for read in (lambda: canexus.value("Double"), canexus.run):
    try:
        read()
    except canexus.ScriptApiError as error:
        assert error.code == "ambiguous_value", error.code
    else:
        raise AssertionError("two signals mixed up")
assert canexus.value("Double", ecu="Motor")["raw"] == 21
"#,
        );
        start(&mut engine, 4, "mixed.py");
        // Only new samples tell that there are two.
        wait_until(|| {
            status.push_values(&test_batch(&acquisition, &[(0, 21)], 0));
            engine.poll(4).unwrap() != ScriptState::Running
        });
        finished(&mut engine, 4);
        start(&mut engine, 3, "other.py");
        finished(&mut engine, 3);
        store::wait("the other script", || {
            store::values(&hub, "power").last() == Some(&(50, 8.0))
        });
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn load_names_the_slow_handler_and_counts_only_wanted_channels() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::can::{CanFrame, CanFrameFlags, CanId};
        use crate::event::{ChannelId, EventDirection, Observed, RawEventId};
        use crate::script_ipc::ScriptCanChannel;
        use crate::session::provider::{ProviderId, StartedProvider};
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };
        use crate::SourceId;

        let fixture = Fixture::new();
        fixture.write(
            "slow.py",
            r#"import canexus
import gc
import pathlib
import time

done = pathlib.Path("done")

@canexus.on_message(can_id=0x123, channel="wanted")
def slow(frame):
    gc.collect()
    time.sleep(0.15)
    pathlib.Path("inside").touch()
    while not pathlib.Path("continue").exists():
        time.sleep(0.01)

@canexus.on_timer(interval_ms=10)
def quick():
    if pathlib.Path("continue").exists():
        done.touch()

canexus.write("ready")
canexus.run(stop=lambda: pathlib.Path("stop").exists())
"#,
        );
        let service = service();
        let sources = [SourceId::new(1), SourceId::new(2)];
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session, input, independent) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&sources).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected capture");
            };
            let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                panic!("expected CAN capture");
            };
            (
                project,
                session,
                capture.input(),
                sources.map(|source| capture.subscribe(source, 1).unwrap()),
            )
        };
        let mut access = test_access(&service, project);
        access.expires_at = expiry;
        access.session = Some(session);
        access.queue_batches = 2;
        for (name, source) in ["wanted", "other"].into_iter().zip(sources) {
            access.can_channels.push(ScriptCanChannel {
                name: name.into(),
                source,
                channel: ChannelId::new(1),
                dbc: None,
                transmit: None,
            });
        }
        // One batch per frame: each one is seen before the next is submitted.
        let publish = |index: usize, sequence| {
            input
                .submit(
                    session.generation(),
                    Observed {
                        id: RawEventId {
                            source: sources[index],
                            sequence,
                        },
                        channel: ChannelId::new(1),
                        timestamp: EventTimestamp::new(
                            sequence,
                            ClockDomainId::new(1),
                            TimestampResolution::new(1, 1).unwrap(),
                            TimestampOrigin::Synthetic,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction: EventDirection::Rx,
                        value: CanFrame::new(
                            CanId::standard(0x123).unwrap(),
                            CanFrameFlags::CLASSIC,
                            1,
                            &[1],
                        )
                        .unwrap(),
                    },
                )
                .unwrap();
            independent[index]
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        };
        let mut engine = ScriptEngine::default();
        engine
            .start_sdk(
                1,
                &fixture.project(),
                "slow.py",
                &python(),
                LaunchApproval::TrustedScript,
                access,
            )
            .unwrap();
        assert!(matches!(engine.load(9), Err(ScriptError::UnknownSession)));
        // Wait until the event loop asks for data.
        wait_until(|| engine.load(1).unwrap().unwrap().queue.is_some());
        publish(0, 1);
        wait_until(|| fixture.0.join("inside").exists());
        // The handler does not return, but the host sees what it causes. The
        // channel nobody listens to loses events as well; that is no loss.
        for sequence in 2..7 {
            publish(0, sequence);
            publish(1, sequence);
        }
        let queue = |engine: &ScriptEngine| engine.load(1).unwrap().unwrap().queue.unwrap();
        wait_until(|| queue(&engine).lost_events == 3);
        let stuck = queue(&engine);
        assert_eq!(stuck.waiting_events, 2);
        assert_eq!((stuck.peak_batches, stuck.capacity_batches), (2, 2));
        assert!(stuck.away.unwrap() >= Duration::from_millis(100));
        fs::write(fixture.0.join("continue"), "").unwrap();
        wait_until(|| fixture.0.join("done").exists());
        wait_until(|| {
            queue(&engine).waiting_events == 0
                && engine.load(1).unwrap().unwrap().callbacks.is_some()
        });
        fs::write(fixture.0.join("stop"), "").unwrap();
        finished(&mut engine, 1);
        let load = engine.load(1).unwrap().unwrap();
        assert_eq!(load.queue, None);
        let callbacks = load.callbacks.unwrap();
        assert_eq!(callbacks.longest_name, "slow");
        assert!(callbacks.longest >= Duration::from_millis(150));
        assert!(!callbacks.longest_collection.is_zero());
        assert!(callbacks.longest_collection < callbacks.longest);
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn prepared_worker_initializes_before_capture_and_activates_existing_process() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::event::ChannelId;
        use crate::script_ipc::ScriptCanChannel;
        use crate::session::provider::ProviderId;
        use crate::SourceId;
        use preparation::PreparationPhase;

        let fixture = Fixture::new();
        fixture.write("local.py", "VALUE = 42\n");
        fixture.write(
            "prepare.py",
            r#"import canexus
from canexus import measurement
from pathlib import Path
from local import VALUE
import os

assert VALUE == 42
Path("initialized").write_text(str(os.getpid()))
@measurement.on_prepare
def prepare():
    try:
        canexus.channels()
    except canexus.ScriptApiError as error:
        assert error.code == "not_activated", error.code
    else:
        raise AssertionError("live access during prepare")
    Path("prepared").touch()

@measurement.on_warmup
def warm():
    Path("warm").touch()

@measurement.on_start
def start():
    assert [row["name"] for row in canexus.channels()] == ["powertrain"]
    assert Path("initialized").read_text() == str(os.getpid())
    Path("activated").touch()
"#,
        );
        let service = service();
        let source = SourceId::new(1);
        let project = service.lock().unwrap().open_project(&[source]).unwrap();
        let mut engine = ScriptEngine::default();
        let launch = prepare_fixture(&service, project, true);
        let revision = launch.revision;
        let expiry = launch.access.expires_at;
        let pid = engine
            .prepare(
                1,
                &fixture.project(),
                "prepare.py",
                &python(),
                LaunchApproval::TrustedScript,
                launch,
            )
            .unwrap();
        let status = wait_preparation(&mut engine, 1);
        assert_eq!(status.phase, PreparationPhase::Ready, "{status:?}");
        assert_eq!(status.runtime.unwrap().implementation, "cpython");
        assert!(status.preparation_ms.is_some());
        assert_eq!(
            fs::read_to_string(fixture.0.join("initialized")).unwrap(),
            pid.to_string()
        );
        assert!(fixture.0.join("prepared").exists());
        assert!(fixture.0.join("warm").exists());
        assert!(!fixture.0.join("activated").exists());
        assert!(!fixture.0.join("__pycache__").exists());

        let session = {
            let mut host = service.lock().unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual session");
            };
            session
        };
        let mut access = test_access(&service, project);
        access.expires_at = expiry;
        access.session = Some(session);
        access.can_channels.push(ScriptCanChannel {
            name: "powertrain".into(),
            source,
            channel: ChannelId::new(1),
            dbc: None,
            transmit: None,
        });
        engine.activate_prepared(1, revision, access).unwrap();
        finished(&mut engine, 1);
        assert_eq!(
            engine.poll(1).unwrap(),
            ScriptState::Exited {
                success: true,
                code: Some(0)
            }
        );
        assert!(fixture.0.join("activated").exists());
        assert_eq!(
            engine.preparation_status(1).unwrap().unwrap().phase,
            PreparationPhase::Stopped
        );
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn preparation_failures_are_reported_and_ready_workers_cancel_without_start() {
        use crate::SourceId;
        use preparation::PreparationPhase;

        let fixture = Fixture::new();
        fixture.write("syntax.py", "def broken(:\n");
        fixture.write(
            "async_start.py",
            "from canexus import measurement\n@measurement.on_start\nasync def start(): pass\n",
        );
        fixture.write(
            "deferred.py",
            "from canexus import measurement\n@measurement.on_prepare\ndef prepare(): return iter_work()\ndef iter_work(): yield 1\n",
        );
        fixture.write(
            "dependency.py",
            "import canexus_missing_fixture_dependency\n",
        );
        fixture.write(
            "ready.py",
            r#"from canexus import measurement
from pathlib import Path
@measurement.on_warmup
def warm():
    Path("warm").touch()
@measurement.on_start
def start():
    Path("activated").touch()
"#,
        );
        let service = service();
        let project = service
            .lock()
            .unwrap()
            .open_project(&[SourceId::new(1)])
            .unwrap();
        let mut engine = ScriptEngine::default();
        let interpreter = python();
        assert!(matches!(
            engine.prepare(
                9,
                &fixture.project(),
                "ready.py",
                &interpreter,
                LaunchApproval::Denied,
                prepare_fixture(&service, project, false),
            ),
            Err(ScriptError::NotApproved)
        ));
        for (id, name, expected) in [
            (1, "syntax.py", "SyntaxError"),
            (2, "dependency.py", "ModuleNotFoundError"),
            (4, "async_start.py", "synchronous"),
            (5, "deferred.py", "deferred execution"),
        ] {
            engine
                .prepare(
                    id,
                    &fixture.project(),
                    name,
                    &interpreter,
                    LaunchApproval::TrustedScript,
                    prepare_fixture(&service, project, false),
                )
                .unwrap();
            finished(&mut engine, id);
            let status = engine.preparation_status(id).unwrap().unwrap();
            assert_eq!(status.phase, PreparationPhase::Failed);
            assert!(status.diagnostic.contains(expected), "{status:?}");
            assert!(status.diagnostic.contains(name), "{status:?}");
        }
        engine
            .prepare(
                3,
                &fixture.project(),
                "ready.py",
                &interpreter,
                LaunchApproval::TrustedScript,
                prepare_fixture(&service, project, false),
            )
            .unwrap();
        assert_eq!(
            wait_preparation(&mut engine, 3).phase,
            PreparationPhase::Ready
        );
        assert_eq!(engine.stop(3).unwrap(), ScriptState::Cancelled);
        assert!(!fixture.0.join("warm").exists());
        assert!(!fixture.0.join("activated").exists());
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn source_change_during_preparation_never_reaches_ready() {
        use crate::SourceId;
        use preparation::PreparationPhase;

        let fixture = Fixture::new();
        fixture.write(
            "changed.py",
            "from pathlib import Path\nfrom canexus import measurement\n@measurement.on_prepare\ndef prepare():\n    Path(__file__).write_text('# replaced')\n",
        );
        let service = service();
        let project = service
            .lock()
            .unwrap()
            .open_project(&[SourceId::new(1)])
            .unwrap();
        let mut engine = ScriptEngine::default();
        engine
            .prepare(
                1,
                &fixture.project(),
                "changed.py",
                &python(),
                LaunchApproval::TrustedScript,
                prepare_fixture(&service, project, false),
            )
            .unwrap();
        finished(&mut engine, 1);
        let status = engine.preparation_status(1).unwrap().unwrap();
        assert_eq!(status.phase, PreparationPhase::Failed);
        assert!(status.diagnostic.contains("source changed"), "{status:?}");
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn prepared_activation_rejects_source_and_configuration_changes() {
        use crate::app_service::{Command, Origin, Permission, Reply, Scope, SERVICE_VERSION};
        use crate::session::provider::ProviderId;
        use crate::SourceId;
        use preparation::PreparationPhase;

        let fixture = Fixture::new();
        let original = "from canexus import measurement\nfrom pathlib import Path\n@measurement.on_start\ndef start(): Path('activated').touch()\n";
        fixture.write("check.py", original);
        let service = service();
        let (project, session, expiry) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[SourceId::new(1)]).unwrap();
            let expiry = Instant::now() + Duration::from_secs(60);
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual session");
            };
            (project, session, expiry)
        };
        let mut engine = ScriptEngine::default();
        let interpreter = python();
        for (id, changed_source) in [(1, true), (2, false)] {
            fixture.write("check.py", original);
            let mut launch = prepare_fixture(&service, project, false);
            launch.access.expires_at = expiry;
            let mut revision = launch.revision;
            engine
                .prepare(
                    id,
                    &fixture.project(),
                    "check.py",
                    &interpreter,
                    LaunchApproval::TrustedScript,
                    launch,
                )
                .unwrap();
            assert_eq!(
                wait_preparation(&mut engine, id).phase,
                PreparationPhase::Ready
            );
            if changed_source {
                fixture.write("check.py", &format!("{original}\n# edited\n"));
            } else {
                revision.configuration += 1;
            }
            let mut access = test_access(&service, project);
            access.session = Some(session);
            access.expires_at = expiry;
            assert!(matches!(
                engine.activate_prepared(id, revision, access),
                Err(ScriptError::InvalidPreparation)
            ));
            finished(&mut engine, id);
            let status = engine.preparation_status(id).unwrap().unwrap();
            assert_eq!(status.phase, PreparationPhase::Failed);
            assert!(status.diagnostic.contains(if changed_source {
                "source changed"
            } else {
                "revision changed"
            }));
            assert!(!fixture.0.join("activated").exists());
        }
        service.lock().unwrap().stop_capture(session).unwrap();
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn event_wait_batches_sparse_delivery_and_stop_do_not_block_capture() {
        use crate::app_service::{
            AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION,
        };
        use crate::can::{CanFrame, CanFrameFlags, CanId};
        use crate::event::{ChannelId, EventDirection, Observed, RawEventId};
        use crate::ingest::{BatchBudget, IngestConfig};
        use crate::script_ipc::ScriptCanChannel;
        use crate::session::{
            provider::{CaptureProviders, ProviderId, StartedProvider},
            FlushClock, SessionConfig,
        };
        use crate::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };
        use crate::SourceId;

        let fixture = Fixture::new();
        fixture.write(
            "wait.py",
            r#"import canexus
from pathlib import Path
import threading
import time

assert canexus.transport_info() == {
    "control": "inherited_pipe_json_v1", "data": "loopback_json_v1"}
assert canexus.transport_capabilities() == {
    "can_buffer": "can_le_v1", "event_wait": "lease_v1"}
# A control request must complete while a separate live-data wait is pending.
started = threading.Event()
results = []
def receive_empty():
    started.set()
    results.append(canexus.wait_can(timeout_ms=1000, max_bytes=4096))
worker = threading.Thread(target=receive_empty)
worker.start()
assert started.wait(1)
time.sleep(0.05)
assert canexus.ping() == {"ipc_version": 1}
assert worker.is_alive(), "control request was serialized behind data wait"
stats = canexus.subscription_stats()
assert stats["pending_events"] == 0 and stats["overflow_events"] == 0
assert stats["queue_capacity_batches"] == 1
assert worker.is_alive(), "consumer diagnostics blocked behind data wait"
worker.join(3)
assert not worker.is_alive()
assert len(results) == 1 and not results[0]["frames"], results
Path("waiting").touch()
batches = []
def receive(page):
    assert page["generation"] > 0
    assert len(page["frames"]) == 1
    assert page["frames"][0]["sequence"] == 0
    assert page["frames"][0]["data"] == [42]
    batches.append(page)
canexus.run(on_batch=receive, batch_size=1, max_bytes=4096, stop=lambda: bool(batches))
assert canexus.buffer_capabilities() == {"can": "can_le_v1", "read_only": True}
empty = canexus.wait_can_buffer(timeout_ms=20)
assert len(empty) == 0 and len(empty.buffer) == 0
try:
    canexus.wait_can_buffer(max_bytes=1167)
except ValueError:
    pass
else:
    raise AssertionError("undersize byte budget accepted")
Path("binary_ready").touch()
# The two encodings use one cursor; retain the immutable first view
# while receiving a later batch into a distinct Python allocation.
typed = []
canexus.run_can_batches(typed.append, batch_size=128, max_bytes=1168,
                         stop=lambda: bool(typed))
first = typed.pop()
assert len(first) == 1
assert first.generation == batches[0]["generation"]
assert first.logical_channel == "powertrain"
assert first.buffer.readonly and len(first.buffer) == 144
frame = first.frame(0)
assert frame["sequence"] == 1 and frame["can_id"] == 0x123
assert frame["fd"] and frame["brs"] and frame["extended"] is False
assert frame["data"].readonly and bytes(frame["data"]) == bytes(range(64))
assert frame["timestamp_ns"] == 3 and frame["ticks"] == 3
assert frame["timestamp_origin"] == "Synthetic"
held = first.buffer
try:
    held[80] = 9
except TypeError:
    pass
else:
    raise AssertionError("writable buffer")
import os
try:
    array = first.as_numpy()
except ImportError:
    assert not os.environ.get("CANEXUS_REQUIRE_NUMPY"), "required NumPy missing"
else:
    assert not array.flags.writeable
    assert array.dtype.itemsize == 144 and array["sequence"][0] == 1
    assert array["data"][0, 63] == 63
    try:
        array.setflags(write=True)
    except ValueError:
        pass
    else:
        raise AssertionError("writable NumPy view")
del first
Path("binary_first").touch()
second = canexus.wait_can_buffer(timeout_ms=None)
assert len(second) == 1 and second.frame(0)["sequence"] == 2
assert bytes(second.frame(0)["data"]) == b"\x99"
assert held[80:144].tobytes() == bytes(range(64))
assert not canexus.wait_can(timeout_ms=20)["frames"]
Path("received").touch()
# The lease-bounded wait must remain pending beyond the legacy 1 s
# deadline while control diagnostics stay available. Stop fences the wait.
started.clear()
def wait_until_stopped():
    started.set()
    while True:
        try:
            canexus.wait_can_buffer(timeout_ms=None)
        except canexus.ScriptApiError as error:
            if error.code == "unavailable":
                continue
            return
        else:
            raise AssertionError("event-only wait returned an empty page")
worker = threading.Thread(target=wait_until_stopped)
worker.start()
assert started.wait(1)
time.sleep(1.1)
assert worker.is_alive()
assert canexus.subscription_stats()["pending_events"] == 0
Path("stopping").touch()
worker.join(5)
assert not worker.is_alive()
"#,
        );
        let service = Arc::new(Mutex::new(AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(4, 4, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::RealTime,
            },
            BatchBudget::new(64 * 1024),
        )));
        let source = SourceId::new(1);
        let expiry = Instant::now() + Duration::from_secs(60);
        let (project, session, input, independent) = {
            let mut host = service.lock().unwrap();
            let project = host.open_project(&[source]).unwrap();
            let owner = host.connect(project, Origin::Gui, expiry).unwrap();
            host.grant(
                owner,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
            let Reply::Started(session) = host
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture {
                        project,
                        provider: ProviderId::VirtualCan,
                    },
                )
                .unwrap()
            else {
                panic!("expected virtual capture");
            };
            let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                panic!("expected CAN capture");
            };
            (
                project,
                session,
                capture.input(),
                capture.subscribe(source, 1).unwrap(),
            )
        };
        let mut engine = ScriptEngine::default();
        engine
            .start_sdk(
                1,
                &fixture.project(),
                "wait.py",
                &python(),
                LaunchApproval::TrustedScript,
                ScriptAccess {
                    service: Arc::clone(&service),
                    project,
                    session: Some(session),
                    expires_at: expiry,
                    project_info: false,
                    trace: false,
                    can_channels: vec![ScriptCanChannel {
                        name: "powertrain".into(),
                        source,
                        channel: ChannelId::new(1),
                        dbc: None,
                        transmit: None,
                    }],
                    queue_batches: 1,
                    status: None,
                    transmit: None,
                },
            )
            .unwrap();
        wait_until(|| fixture.0.join("waiting").exists());
        input
            .submit(
                session.generation(),
                Observed {
                    id: RawEventId {
                        source,
                        sequence: 0,
                    },
                    channel: ChannelId::new(1),
                    timestamp: EventTimestamp::new(
                        0,
                        ClockDomainId::new(1),
                        TimestampResolution::new(1, 1).unwrap(),
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanFrame::new(
                        CanId::standard(0x123).unwrap(),
                        CanFrameFlags::CLASSIC,
                        1,
                        &[42],
                    )
                    .unwrap(),
                },
            )
            .unwrap();
        // Sparse input never fills the four-frame capture batch; both
        // consumers must wake from the capture-owned flush deadline.
        let received = independent.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(received.batch.events()[0].id.sequence, 0);
        wait_until(|| fixture.0.join("binary_ready").exists());
        for sequence in 1..=2 {
            let frame = if sequence == 1 {
                CanFrame::new(
                    CanId::standard(0x123).unwrap(),
                    CanFrameFlags {
                        bit_rate_switch: true,
                        ..CanFrameFlags::FD
                    },
                    15,
                    &std::array::from_fn::<_, 64, _>(|index| index as u8),
                )
                .unwrap()
            } else {
                CanFrame::new(
                    CanId::standard(0x123).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[0x99],
                )
                .unwrap()
            };
            input
                .submit(
                    session.generation(),
                    Observed {
                        id: RawEventId { source, sequence },
                        channel: ChannelId::new(1),
                        timestamp: EventTimestamp::new(
                            sequence * 3,
                            ClockDomainId::new(1),
                            TimestampResolution::new(1, 1).unwrap(),
                            TimestampOrigin::Synthetic,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction: EventDirection::Rx,
                        value: frame,
                    },
                )
                .unwrap();
            let received = independent.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(received.batch.events()[0].id.sequence, sequence);
            if sequence == 1 {
                wait_until(|| fixture.0.join("binary_first").exists());
            }
        }
        wait_until(|| fixture.0.join("stopping").exists());
        assert!(fixture.0.join("received").exists());
        service.lock().unwrap().stop_capture(session).unwrap();
        finished(&mut engine, 1);
        assert_ne!(engine.poll(1).unwrap(), ScriptState::Running);
        assert_eq!(independent.status().unwrap().overflow_events, 0);
    }
}
