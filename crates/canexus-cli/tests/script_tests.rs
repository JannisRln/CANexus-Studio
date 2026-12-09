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
