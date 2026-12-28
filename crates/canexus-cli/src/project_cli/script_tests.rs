//! Headless entry point for the shared function-test worker.
//! The caller explicitly trusts a project-relative script and selects Python.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
    event::ChannelId,
    ingest::{BatchBudget, IngestConfig},
    project_path::ProjectPathContext,
    script_engine::{
        service::ScriptService,
        test_runner::{TestLimits, TestSelection},
        LaunchApproval, OutputStream, ScriptEngine, ScriptState, TestLaunch,
    },
    script_ipc::{ScriptAccess, ScriptCanChannel},
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, SessionConfig,
    },
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

pub(super) const HELP: &str = "\
  canexus-cli project test <PROJECT_FILE> <RELATIVE_SCRIPT> --python <ABSOLUTE_PYTHON> [--trust-script]
    [--discover | --case NAME ...] [--virtual-can] [--format json|junit] [--suite-timeout-ms N] [--case-timeout-ms N]
    Explicitly execute trusted Python test_ functions; no implicit package install.
    CANexus opens only virtual fixtures. Python retains OS user privileges.
    --virtual-can supplies the fixed mixed Classic/FD fixture on virtual0 and virtual1.
    --trust-script is mandatory for execution; discovery still needs a trusted local interpreter.
    --discover lists test functions without importing or executing the source (JSON only).
    --case selects exact names, repeatable; execution follows file order.
    Default deadlines: 300000 ms suite, 30000 ms case (case <= suite).
    Reports go to stdout; bounded worker logs go to stderr.
    Exit 0: pass/skip; 1: assertion failure; 2: error/usage; 3: timeout; 4: cancellation.";

const SOURCE: SourceId = SourceId::new(1);
const MAX_LOG_BYTES: usize = 64 * 1024;
const WORKER: u64 = 1;

#[derive(Clone, Copy)]
enum Format {
    Json,
    Junit,
}

struct Options {
    project: PathBuf,
    script: String,
    interpreter: PathBuf,
    limits: TestLimits,
    format: Format,
    virtual_can: bool,
    selection: TestSelection,
}

impl Options {
    fn parse(args: &[OsString]) -> Result<Self, String> {
        let [project, script, flags @ ..] = args else {
            return Err("project file and relative test script are required".into());
        };
        let script = script
            .to_str()
            .ok_or("script path must be Unicode")?
            .to_owned();
        let mut interpreter = None;
        let mut limits = TestLimits::default();
        let mut format = Format::Json;
        let mut trusted = false;
        let mut virtual_can = false;
        let mut discover = false;
        let mut cases = Vec::new();
        let mut seen = BTreeSet::new();
        let mut flags = flags.iter();
        while let Some(flag) = flags.next() {
            let flag = flag.to_str().ok_or("flag must be Unicode")?;
            if flag != "--case" && !seen.insert(flag) {
                return Err(format!("duplicate flag {flag}"));
            }
            match flag {
                "--trust-script" => trusted = true,
                "--virtual-can" => virtual_can = true,
                "--discover" => discover = true,
                "--case" => {
                    let name = flags
                        .next()
                        .and_then(|value| value.to_str())
                        .ok_or("--case requires a test name")?;
                    cases.push(name.to_owned());
                    if cases.len() > 128 {
                        return Err("too many selected tests".into());
                    }
                }
                "--python" => {
                    let path = flags.next().ok_or("--python requires a path")?;
                    interpreter = Some(PathBuf::from(path));
                }
                "--format" => {
                    format = match flags.next().and_then(|value| value.to_str()) {
                        Some("json") => Format::Json,
                        Some("junit") => Format::Junit,
                        _ => return Err("--format must be json or junit".into()),
                    };
                }
                "--suite-timeout-ms" | "--case-timeout-ms" => {
                    let millis = flags
                        .next()
                        .and_then(|value| value.to_str())
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|value| (1..=86_400_000).contains(value))
                        .ok_or("timeout must be 1..86400000 ms")?;
                    let duration = Duration::from_millis(millis);
                    if flag == "--suite-timeout-ms" {
                        limits.suite_timeout = duration;
                    } else {
                        limits.case_timeout = duration;
                    }
                }
                _ => return Err(format!("unknown flag {flag}")),
            }
        }
        let selection = if discover {
            if !cases.is_empty() || virtual_can || !matches!(format, Format::Json) {
                return Err(
                    "--discover is JSON-only and cannot select cases or virtual hardware".into(),
                );
            }
            TestSelection::Discover
        } else {
            if !trusted {
                return Err("explicit --trust-script is required; Python is not sandboxed".into());
            }
            if cases.is_empty() {
                TestSelection::All
            } else {
                TestSelection::Only(cases)
            }
        };
        if !selection.valid() {
            return Err("invalid or duplicate test selection".into());
        }
        if limits.case_timeout > limits.suite_timeout {
            return Err("case timeout must not exceed suite timeout".into());
        }
        let interpreter = interpreter.ok_or("--python is required")?;
        if !interpreter.is_absolute() {
            return Err("--python must be an absolute interpreter path".into());
        }
        Ok(Self {
            project: PathBuf::from(project),
            script,
            interpreter,
            limits,
            format,
            virtual_can,
            selection,
        })
    }
}

pub(super) fn run(args: &[OsString]) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let result = Options::parse(args).and_then(execute);
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("canexus-cli: {error}\n{HELP}");
            ExitCode::from(2)
        }
    }
}

fn execute(options: Options) -> Result<u8, String> {
    let path = super::absolute_argument(&options.project).map_err(|error| error.to_string())?;
    let loaded = canexus_project::load(&path).map_err(|error| error.to_string())?;
    if loaded
        .diagnostics
        .iter()
        .any(|diagnostic| diagnostic.severity == canexus_project::Severity::Error)
    {
        return Err("project has validation errors; run project check first".into());
    }
    let context = ProjectPathContext::new(&path).map_err(debug)?;
    let expiry = Instant::now() + options.limits.suite_timeout + Duration::from_secs(60);
    let mut host = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(4, 1, 2).map_err(debug)?,
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = host.open_project(&[SOURCE]).map_err(debug)?;
    let session = if options.virtual_can {
        let owner = host.connect(project, Origin::Cli, expiry).map_err(debug)?;
        host.grant(
            owner,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .map_err(debug)?;
        let Reply::Started(session) = host
            .dispatch(
                owner,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .map_err(debug)?
        else {
            return Err("unexpected virtual capture reply".into());
        };
        Some(session)
    } else {
        None
    };
    let channels = if session.is_some() {
        (0..2)
            .map(|channel| ScriptCanChannel {
                name: format!("virtual{channel}"),
                source: SOURCE,
                channel: ChannelId::new(channel),
                dbc: None,
                transmit: None,
            })
            .collect()
    } else {
        Vec::new()
    };
    let service = Arc::new(Mutex::new(host));
    let mut scripts = ScriptService::new(project, Arc::clone(&service));
    scripts
        .start_tests(
            WORKER,
            &context,
            &options.script,
            &options.interpreter,
            LaunchApproval::TrustedScript,
            TestLaunch {
                access: ScriptAccess {
                    service: Arc::clone(&service),
                    project,
                    session,
                    expires_at: expiry,
                    project_info: false,
                    trace: false,
                    can_channels: channels,
                    queue_batches: 1,
                    status: None,
                    transmit: None,
                },
                limits: options.limits,
                selection: options.selection,
            },
        )
        .map_err(debug)?;

    // The worker is subscribed before the deterministic fixture is admitted.
    // No script operation can select physical hardware or arm transmission.
    if let Some(session) = session {
        let input = {
            let host = service.lock().map_err(debug)?;
            let Some(StartedProvider::Can(capture)) = host.capture(session) else {
                return Err("virtual capture missing".into());
            };
            capture.input()
        };
        let frames = fixtures::mixed_classic_fd();
        let mut adapter = VirtualCanAdapter::new(
            SOURCE,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).ok_or("invalid fixture clock")?,
            &frames,
        )
        .map_err(debug)?;
        adapter.start().map_err(debug)?;
        while input
            .poll_virtual(session.generation(), &mut adapter, 25)
            .map_err(debug)?
        {}
    }

    let mut logs = Vec::new();
    let mut discarded = 0u64;
    loop {
        drain_logs(scripts.engine(), &mut logs, &mut discarded)?;
        if scripts.poll(WORKER).map_err(debug)? != ScriptState::Running {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    // A descendant may retain the pipe; don't let log collection hold the CLI
    // forever. The direct worker has already been reaped.
    let grace = Instant::now();
    loop {
        drain_logs(scripts.engine(), &mut logs, &mut discarded)?;
        if scripts
            .engine()
            .output_status(WORKER, OutputStream::Stderr)
            .map_err(debug)?
            .finished
            || grace.elapsed() >= Duration::from_millis(250)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    drain_logs(scripts.engine(), &mut logs, &mut discarded)?;
    let output = scripts
        .engine()
        .output_status(WORKER, OutputStream::Stderr)
        .map_err(debug)?;
    discarded = discarded.saturating_add(output.dropped_bytes);
    io::stderr()
        .lock()
        .write_all(&logs)
        .map_err(|error| error.to_string())?;
    let dropped = scripts
        .engine()
        .message_status(WORKER)
        .map_err(debug)?
        .dropped;
    if dropped != 0 {
        eprintln!("canexus-cli: {dropped} script messages dropped (queue full)");
    }
    if discarded != 0 || !output.finished || output.read_failed {
        eprintln!("\ncanexus-cli: incomplete worker output: {discarded} bytes discarded; finished={}; read_failed={}", output.finished, output.read_failed);
    }
    let report = scripts
        .engine()
        .test_report(WORKER)
        .map_err(debug)?
        .ok_or("test report missing")?;
    let code = report.exit_code().ok_or("test report not terminal")?;
    let document = match options.format {
        Format::Json => report.json().map_err(debug)? + "\n",
        Format::Junit => report.junit_xml().ok_or("JUnit report not terminal")?,
    };
    if let Some(session) = session {
        service
            .lock()
            .map_err(debug)?
            .stop_capture(session)
            .map_err(debug)?;
    }
    io::stdout()
        .lock()
        .write_all(document.as_bytes())
        .map_err(|error| error.to_string())?;
    u8::try_from(code).map_err(debug)
}

fn drain_logs(
    engine: &ScriptEngine,
    logs: &mut Vec<u8>,
    discarded: &mut u64,
) -> Result<(), String> {
    // Limit work per control tick even when a worker prints continuously.
    for _ in 0..64 {
        let Some(chunk) = engine
            .read_output(WORKER, OutputStream::Stderr)
            .map_err(debug)?
        else {
            break;
        };
        let retain = chunk.len().min(MAX_LOG_BYTES.saturating_sub(logs.len()));
        logs.extend_from_slice(&chunk[..retain]);
        *discarded = discarded.saturating_add((chunk.len() - retain) as u64);
    }
    // `canexus.write` messages share the log; stdout is reserved for the report.
    for message in engine.read_messages(WORKER, 64).map_err(debug)? {
        let line = format!("[{}] {}\n", message.level.label(), message.text);
        let retain = line.len().min(MAX_LOG_BYTES.saturating_sub(logs.len()));
        logs.extend_from_slice(&line.as_bytes()[..retain]);
        *discarded = discarded.saturating_add((line.len() - retain) as u64);
    }
    Ok(())
}

fn debug(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}
