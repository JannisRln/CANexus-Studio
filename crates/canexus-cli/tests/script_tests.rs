use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "canexus-cli-tests-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("canexus.toml"),
            "schema_version = 1\n[project]\nname = \"tests\"\n",
        )
        .unwrap();
        Self(dir)
    }

    fn run(&self, script: &str, extra: &[&str]) -> Output {
        let python = Command::new("python")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("Python fixture runtime");
        assert!(python.status.success());
        let python = String::from_utf8(python.stdout).unwrap();
        Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
            .args(["project", "test"])
            .arg(self.0.join("canexus.toml"))
            .args([script, "--python", python.trim()])
            .args(extra)
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn project_test_requires_explicit_trust_before_execution() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("tests.py"),
        "from pathlib import Path\nPath('executed').touch()\ndef test_one(): pass\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["project", "test"])
        .arg(fixture.0.join("canexus.toml"))
        .arg("tests.py")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--trust-script"));
    assert!(!fixture.0.join("executed").exists());
    assert!(output.stdout.is_empty());
}

#[test]
#[ignore = "requires Python; executed by script-engine CI"]
fn project_tests_use_virtual_fixture_and_emit_json_and_junit() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("tests.py"),
        r#"import time

def test_virtual(canexus):
    assert [c["name"] for c in canexus.channels()] == ["virtual0", "virtual1"]
    for name in ("virtual0", "virtual1"):
        frames = []
        until = time.monotonic() + 5
        while len(frames) < 2 and time.monotonic() < until:
            try:
                page = canexus.poll_can(channel=name)
            except canexus.ScriptApiError as error:
                if error.code not in ("unavailable", "rate_limited"):
                    raise
            else:
                assert page["overflow_events"] == 0
                frames.extend(page["frames"])
            time.sleep(0.02)
        assert len(frames) == 2, frames
        assert all(frame["logical_channel"] == name for frame in frames)
        if name == "virtual0":
            assert frames[0]["data"] == [0x12, 0x34]
            assert frames[1]["remote"]
        else:
            assert frames[0]["fd"] and frames[0]["extended"]
            assert len(frames[0]["data"]) == 64
    print("virtual fixture complete")

def test_failure():
    assert False, "expected <failure>&"

def test_skip(canexus):
    canexus.skip("fixture skip")
"#,
    )
    .unwrap();
    let output = fixture.run("tests.py", &["--trust-script", "--virtual-can"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = String::from_utf8(output.stdout).unwrap();
    assert!(json.contains("\"file\":\"tests.py\""), "{json}");
    assert!(json.contains("\"outcome\":\"passed\""), "{json}");
    assert!(json.contains("\"outcome\":\"failed\""), "{json}");
    assert!(json.contains("\"outcome\":\"skipped\""), "{json}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("virtual fixture complete"));
    let output = fixture.run(
        "tests.py",
        &["--trust-script", "--virtual-can", "--format", "junit"],
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let xml = String::from_utf8(output.stdout).unwrap();
    assert!(xml.contains("failures=\"1\""), "{xml}");
    assert!(xml.contains("errors=\"0\""), "{xml}");
    assert!(xml.contains("skipped=\"1\""), "{xml}");
    assert!(xml.contains("expected &lt;failure&gt;&amp;"), "{xml}");
}

#[test]
#[ignore = "requires Python; executed by script-engine CI"]
fn discovery_and_case_selection_do_not_execute_unrequested_functions() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("selection.py"),
        r#"from pathlib import Path
Path("imported").touch()
def test_one(): Path("one").touch()
def test_two(): Path("two").touch()
"#,
    )
    .unwrap();
    let output = fixture.run("selection.py", &["--discover"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = String::from_utf8(output.stdout).unwrap();
    assert!(json.contains("\"phase\":\"discovered\""), "{json}");
    assert!(json.contains("\"name\":\"test_one\""), "{json}");
    assert!(json.contains("\"name\":\"test_two\""), "{json}");
    assert!(!fixture.0.join("imported").exists());

    let output = fixture.run(
        "selection.py",
        &["--trust-script", "--case", "test_missing"],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(!fixture.0.join("imported").exists());
    let output = fixture.run("selection.py", &["--trust-script", "--case", "test_two"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = String::from_utf8(output.stdout).unwrap();
    assert!(json.contains("\"name\":\"test_two\""), "{json}");
    assert!(!json.contains("\"name\":\"test_one\""), "{json}");
    assert!(fixture.0.join("imported").exists());
    assert!(fixture.0.join("two").exists());
    assert!(!fixture.0.join("one").exists());
}

/// Compare the portable report contract, not elapsed wall-clock durations.
#[test]
#[ignore = "requires Python; executed by script-engine CI"]
fn qualification_core_cli_parity_across_checkouts_and_repeated_runs() {
    use canexus_core::{
        app_service::AppService,
        ingest::{BatchBudget, IngestConfig},
        project_path::ProjectPathContext,
        script_engine::{
            test_runner::{TestLimits, TestOutcome, TestSelection},
            LaunchApproval, ScriptEngine, ScriptState, TestLaunch,
        },
        script_ipc::ScriptAccess,
        session::{provider::CaptureProviders, FlushClock, SessionConfig},
        SourceId,
    };
    use std::{
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    let first = Fixture::new();
    let second = Fixture::new();
    let source = r#"from pathlib import Path
import canexus
Path("executed").touch()
counter = 0

def test_pass():
    global counter
    assert counter == 0
    counter += 1

def test_unselected():
    raise AssertionError("selection failed")

def test_skip():
    canexus.skip("not available")
"#;
    for fixture in [&first, &second] {
        fs::write(
            fixture.0.join("canexus.toml"),
            "schema_version = 1\n[project]\nname = \"tests\"\n[resources]\nscripts = [\"suite.py\"]\n",
        )
        .unwrap();
        fs::write(fixture.0.join("suite.py"), source).unwrap();
        let checked = Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
            .args(["project", "check"])
            .arg(fixture.0.join("canexus.toml"))
            .output()
            .unwrap();
        assert!(checked.status.success(), "{checked:?}");
        assert!(!fixture.0.join("executed").exists());
    }
    let discovery = first.run("suite.py", &["--discover"]);
    assert_eq!(discovery.status.code(), Some(0), "{discovery:?}");
    assert!(!first.0.join("executed").exists());

    let interpreter = Command::new("python")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(interpreter.status.success());
    let interpreter = String::from_utf8(interpreter.stdout).unwrap();
    let interpreter = PathBuf::from(interpreter.trim());
    let service = Arc::new(Mutex::new(AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    )));
    let project = service
        .lock()
        .unwrap()
        .open_project(&[SourceId::new(1)])
        .unwrap();
    let context = ProjectPathContext::new(&first.0.join("canexus.toml")).unwrap();
    let mut engine = ScriptEngine::default();
    for id in 1..=2 {
        engine
            .start_tests(
                id,
                &context,
                "suite.py",
                &interpreter,
                LaunchApproval::TrustedScript,
                TestLaunch {
                    access: ScriptAccess {
                        service: Arc::clone(&service),
                        project,
                        session: None,
                        expires_at: Instant::now() + Duration::from_secs(60),
                        project_info: false,
                        trace: false,
                        can_channels: Vec::new(),
                        queue_batches: 1,
                        status: None,
                        transmit: None,
                    },
                    limits: TestLimits::default(),
                    selection: TestSelection::Only(vec!["test_skip".into(), "test_pass".into()]),
                },
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while engine.poll(id).unwrap() == ScriptState::Running {
            assert!(Instant::now() < deadline, "core test worker did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        let report = engine.test_report(id).unwrap().unwrap();
        assert_eq!(report.exit_code(), Some(0), "{report:?}");
        assert_eq!(report.cases[0].outcome, TestOutcome::Passed);
        assert_eq!(report.cases[1].outcome, TestOutcome::Skipped);
        fs::write(
            first.0.join(format!("core-{id}.json")),
            report.json().unwrap(),
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match engine.remove(id) {
                Ok(()) => break,
                Err(canexus_core::script_engine::ScriptError::StillActive) => {
                    assert!(Instant::now() < deadline, "worker resources not released");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("worker cleanup failed: {error:?}"),
            }
        }
        assert!(service.lock().unwrap().client_summaries().is_empty());
    }
    for id in 1..=2 {
        let output = second.run(
            "suite.py",
            &[
                "--trust-script",
                "--case",
                "test_skip",
                "--case",
                "test_pass",
            ],
        );
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        fs::write(first.0.join(format!("cli-{id}.json")), output.stdout).unwrap();
    }
    let output = Command::new(&interpreter)
        .args([
            "-I",
            "-c",
            r#"import json
from pathlib import Path
expected = [('test_pass', 6, 'passed'), ('test_skip', 14, 'skipped')]
for name in ('core-1', 'core-2', 'cli-1', 'cli-2'):
    report = json.loads(Path(name + '.json').read_text(encoding='utf-8'))
    assert report['file'] == 'suite.py', report
    assert report['phase'] == 'finished' and not report['discovery_only'], report
    assert report['diagnostic'] == '', report
    actual = [(c['name'], c['line'], c['outcome']) for c in report['cases']]
    assert actual == expected, (name, actual)
"#,
        ])
        .current_dir(&first.0)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(first.0.join("executed").exists());
    assert!(second.0.join("executed").exists());
}

#[test]
#[ignore = "requires Python; executed by script-engine CI"]
fn qualification_cli_reports_crash_timeout_and_missing_dependency() {
    let fixture = Fixture::new();
    fs::write(
        fixture.0.join("crash.py"),
        "import os\ndef test_exit(): os._exit(0)\ndef test_later(): pass\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("timeout.py"),
        "import time\ndef test_wait():\n    while True: time.sleep(0.1)\ndef test_later(): pass\n",
    )
    .unwrap();
    fs::write(
        fixture.0.join("dependency.py"),
        "import _canexus_qualification_missing_dependency_9c43\ndef test_later(): pass\n",
    )
    .unwrap();
    for (script, code, phase, outcome) in [
        ("crash.py", 2, "worker_error", "error"),
        ("timeout.py", 3, "timed_out", "timed_out"),
        ("dependency.py", 2, "worker_error", "not_run"),
    ] {
        let output = fixture.run(
            script,
            &[
                "--trust-script",
                "--case-timeout-ms",
                "500",
                "--suite-timeout-ms",
                "15000",
            ],
        );
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(
            report.contains(&format!("\"phase\":\"{phase}\"")),
            "{report}"
        );
        assert!(
            report.contains(&format!("\"outcome\":\"{outcome}\"")),
            "{report}"
        );
        assert!(report.contains("\"outcome\":\"not_run\""), "{report}");
        if script == "dependency.py" {
            assert!(
                report.contains("_canexus_qualification_missing_dependency_9c43"),
                "{report}"
            );
        }
    }
    let output = fixture.run("crash.py", &["--trust-script", "--format", "junit"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    fs::write(fixture.0.join("report.xml"), output.stdout).unwrap();
    let parsed = Command::new("python")
        .args([
            "-I",
            "-c",
            r#"import xml.etree.ElementTree as ET
suite = ET.parse('report.xml').getroot()
cases = suite.findall('testcase')
assert suite.tag == 'testsuite'
assert int(suite.attrib['tests']) == len(cases)
assert int(suite.attrib['errors']) == sum(c.find('error') is not None for c in cases)
assert int(suite.attrib['skipped']) == sum(c.find('skipped') is not None for c in cases)
assert next(c for c in cases if c.attrib['name'] == 'test_exit').find('error') is not None
assert next(c for c in cases if c.attrib['name'] == 'test_later').find('skipped') is not None
"#,
        ])
        .current_dir(&fixture.0)
        .output()
        .unwrap();
    assert!(parsed.status.success(), "{parsed:?}");
}

#[test]
#[ignore = "requires Python; executed by script-engine CI"]
fn qualification_worker_crash_and_slow_consumer_do_not_interrupt_recording() {
    use canexus_core::{
        app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
        can::{CanFrame, CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, Observed, RawEventId},
        ingest::{BatchBudget, IngestConfig},
        project_path::ProjectPathContext,
        recording::{
            pcapng::{PcapNgClock, PcapNgInterface, PcapNgWriter},
            reader::PcapNgReader,
            Recorder, RecordingPhase,
        },
        script_engine::{LaunchApproval, ScriptEngine, ScriptError, ScriptState},
        script_ipc::{ScriptAccess, ScriptCanChannel},
        session::{
            provider::{CaptureProviders, ProviderId, StartedProvider},
            FlushClock, SessionConfig,
        },
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use std::{
        io::BufReader,
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    const COUNT: u64 = 12;
    let fixture = Fixture::new();
    let receive = r#"import canexus
from pathlib import Path
import time
def receive():
    while True:
        try:
            page = canexus.wait_can(timeout_ms=1000)
        except canexus.ScriptApiError as error:
            if error.code not in ("unavailable", "rate_limited"):
                raise
            time.sleep(0.01)
            continue
        if page["frames"]:
            return page
"#;
    for (name, script) in [
        (
            "slow.py",
            r#"page = receive()
assert page["frames"][0]["sequence"] == 0
Path("slow-entered").touch()
while not Path("release-slow").exists():
    time.sleep(0.01)
page = receive()
assert page["overflow_events"] > 0, page
Path("slow-loss-observed").touch()
"#,
        ),
        (
            "crash.py",
            r#"import os
assert receive()["frames"][0]["sequence"] == 0
os._exit(7)
"#,
        ),
        (
            "survivor.py",
            r#"for expected in range(12):
    page = receive()
    assert page["overflow_events"] == 0, page
    assert [frame["sequence"] for frame in page["frames"]] == [expected], page
    Path(f"seen-{expected}").touch()
"#,
        ),
    ] {
        fs::write(fixture.0.join(name), format!("{receive}{script}")).unwrap();
    }

    // All workers and the disk recorder subscribe to the same capture session.
    let source = SourceId::new(1);
    let channel = ChannelId::new(1);
    let domain = ClockDomainId::new(1);
    let resolution = TimestampResolution::new(1, 1).unwrap();
    let expiry = Instant::now() + Duration::from_secs(120);
    let service = Arc::new(Mutex::new(AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            // One recorder subscription and three independent script consumers.
            ingest: IngestConfig::new(1, 4, 4).unwrap(),
            flush_after: Duration::from_millis(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    )));
    let (project, owner, session, input, receiver) = {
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
            owner,
            session,
            capture.input(),
            capture.subscribe(source, 1).unwrap(),
        )
    };
    let path = fixture.0.join("qualification.pcapng");
    let writer = PcapNgWriter::create_new(
        &path,
        &[PcapNgInterface {
            source,
            channel,
            clock: PcapNgClock {
                domain,
                resolution,
                anchor_ticks: 0,
                anchor_unix_ns: 0,
            },
        }],
    )
    .unwrap();
    let mut recorder = Recorder::start(writer, COUNT as usize, 1).unwrap();
    let interpreter = std::process::Command::new("python")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(interpreter.status.success());
    let interpreter = String::from_utf8(interpreter.stdout).unwrap();
    let interpreter = PathBuf::from(interpreter.trim());
    let context = ProjectPathContext::new(&fixture.0.join("canexus.toml")).unwrap();
    let mut engine = ScriptEngine::default();
    for (id, name) in [(1, "slow.py"), (2, "crash.py"), (3, "survivor.py")] {
        engine
            .start_sdk(
                id,
                &context,
                name,
                &interpreter,
                LaunchApproval::TrustedScript,
                ScriptAccess {
                    service: Arc::clone(&service),
                    project,
                    session: Some(session),
                    expires_at: expiry,
                    project_info: false,
                    trace: false,
                    can_channels: vec![ScriptCanChannel {
                        name: "virtual1".into(),
                        source,
                        channel,
                        dbc: None,
                        transmit: None,
                    }],
                    queue_batches: 1,
                    status: None,
                    transmit: None,
                },
            )
            .unwrap();
    }

    let wait = |name: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !fixture.0.join(name).exists() {
            assert!(Instant::now() < deadline, "missing worker marker {name}");
            thread::sleep(Duration::from_millis(10));
        }
    };
    for sequence in 0..COUNT {
        let flags = if sequence % 2 == 0 {
            CanFrameFlags::CLASSIC
        } else {
            CanFrameFlags::FD
        };
        let payload = [sequence as u8; 8];
        input
            .submit(
                session.generation(),
                Observed {
                    id: RawEventId { source, sequence },
                    channel,
                    timestamp: EventTimestamp::new(
                        sequence,
                        domain,
                        resolution,
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanFrame::new(CanId::standard(0x123).unwrap(), flags, 8, &payload)
                        .unwrap(),
                },
            )
            .unwrap();
        let delivered = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(delivered.batch.events()[0].id.sequence, sequence);
        recorder.try_submit(delivered.batch).unwrap();
        assert_eq!(recorder.status().phase, RecordingPhase::Recording);
        wait(&format!("seen-{sequence}"));
        if sequence == 0 {
            wait("slow-entered");
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match engine.poll(2).unwrap() {
                    ScriptState::Running => {
                        assert!(Instant::now() < deadline, "crash worker did not exit");
                        thread::sleep(Duration::from_millis(10));
                    }
                    ScriptState::Exited {
                        success: false,
                        code: Some(7),
                    } => break,
                    state => panic!("unexpected crash worker state {state:?}"),
                }
            }
        }
        assert_eq!(engine.poll(1).unwrap(), ScriptState::Running);
    }
    assert_eq!(receiver.status().unwrap().overflow_events, 0);
    assert_eq!(recorder.status().accepted_events, COUNT);
    fs::write(fixture.0.join("release-slow"), "").unwrap();
    wait("slow-loss-observed");

    for id in [1, 3] {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match engine.poll(id).unwrap() {
                ScriptState::Running => {
                    assert!(Instant::now() < deadline, "worker {id} did not exit");
                    thread::sleep(Duration::from_millis(10));
                }
                ScriptState::Exited { success: true, .. } => break,
                state => panic!("worker {id} failed: {state:?}"),
            }
        }
    }
    for id in 1..=3 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match engine.remove(id) {
                Ok(()) => break,
                Err(ScriptError::StillActive) => {
                    assert!(Instant::now() < deadline, "worker {id} leaked resources");
                    thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("worker cleanup failed: {error:?}"),
            }
        }
    }
    let mut host = service.lock().unwrap();
    assert_eq!(host.client_summaries().len(), 1);
    host.stop_capture(session).unwrap();
    host.disconnect(owner);
    assert!(host.client_summaries().is_empty());
    drop(host);
    let status = recorder.finish(Duration::from_secs(5));
    assert_eq!(status.phase, RecordingPhase::Complete);
    assert_eq!(status.written_events, COUNT);
    assert_eq!(status.rejected_events, 0);
    assert_eq!(status.upstream_lost_events, 0);
    let mut reader = PcapNgReader::new(BufReader::new(fs::File::open(path).unwrap()));
    for sequence in 0..COUNT {
        let frame = reader.next_frame().unwrap().unwrap().observed;
        assert_eq!(frame.id.sequence, sequence);
        assert_eq!(frame.value.data(), &[sequence as u8; 8]);
        assert_eq!(
            frame.value.flags().format,
            if sequence % 2 == 0 {
                canexus_core::can::CanFormat::Classic
            } else {
                canexus_core::can::CanFormat::Fd
            }
        );
    }
    assert!(reader.next_frame().unwrap().is_none());
}
