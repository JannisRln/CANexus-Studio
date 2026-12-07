//! Process-level CANopen tool behavior and exit status.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

const EDS: &str = include_str!("../../canexus-core/tests/fixtures/virtual_canopen.eds");
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus-open-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, contents).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(sub: &str, path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["canopen", sub])
        .arg(path)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn status(output: &Output, expected: i32) {
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{}{}",
        stdout(output),
        stderr(output)
    );
}

#[test]
fn inspect_lists_values_and_unsupported_types_without_touching_input() {
    let dir = Dir::new();
    let file = dir.write("description with spaces.EDS", EDS);
    let result = run("inspect", &file, &["--node", "3"]);
    status(&result, 0);
    let text = stdout(&result);
    assert!(text.contains("source=description-not-live"));
    assert!(text.contains("2000:00\t0x0010\tReadWrite"));
    assert!(text.contains("warning") && text.contains("Unsupported"));
    assert!(text.contains("errors=0 warnings=1"));
    assert_eq!(fs::read_to_string(file).unwrap(), EDS);
}

#[test]
fn inspect_reports_invalid_values_and_unresolved_node_expressions() {
    let dir = Dir::new();
    let file = dir.write(
        "invalid.eds",
        &EDS.replace("HighLimit=100", "HighLimit=-10"),
    );
    let result = run("inspect", &file, &["--node", "3"]);
    status(&result, 1);
    assert!(stdout(&result).contains("OutOfRange"));
    let file = dir.write("unbound.eds", EDS);
    let result = run("inspect", &file, &[]);
    status(&result, 1);
    assert!(stdout(&result).contains("InvalidValue"));
}

#[test]
fn pdo_tool_decodes_non_byte_aligned_values() {
    let dir = Dir::new();
    let file = dir.write("pdo.eds", EDS);
    let result = run(
        "pdo",
        &file,
        &[
            "--node", "3", "--kind", "tx", "--number", "1", "--data", "FDFFFF01",
        ],
    );
    status(&result, 0);
    let text = stdout(&result);
    assert!(text.contains("id=0x183 extended=false bits=25 bytes=4"));
    assert!(text.contains("slot=2 address=2000:00 bit=1 width=24"));
    assert!(text.contains("value slot=1 address=2001:00 value=true"));
    assert!(text.contains("value slot=2 address=2000:00 value=-2"));
    let bad = run(
        "pdo",
        &file,
        &[
            "--node", "3", "--kind", "tx", "--number", "1", "--data", "FF",
        ],
    );
    status(&bad, 1);
    assert!(stderr(&bad).contains("Length"));
}

#[test]
fn disabled_pdo_does_not_decode_and_missing_mapping_is_error() {
    let dir = Dir::new();
    let file = dir.write("disabled.eds", &EDS.replace("$NODEID+0x180", "0x80000183"));
    let args = ["--node", "3", "--kind", "tx", "--number", "1"];
    let result = run("pdo", &file, &args);
    status(&result, 0);
    assert!(stdout(&result).contains("disabled or unmapped"));
    let result = run(
        "pdo",
        &file,
        &[
            "--node", "3", "--kind", "tx", "--number", "1", "--data", "00",
        ],
    );
    status(&result, 1);
    let result = run(
        "pdo",
        &file,
        &["--node", "3", "--kind", "tx", "--number", "2"],
    );
    status(&result, 1);
    assert!(stderr(&result).contains("MissingPdoValue"));
}

#[test]
fn simulate_reads_writes_and_never_modifies_the_dcf() {
    let dir = Dir::new();
    let input = format!("{EDS}\n[DeviceComissioning]\nNodeID=5\n");
    let file = dir.write("device.dcf", &input);
    let result = run("simulate", &file, &["--object", "2000:0", "--write", "-15"]);
    status(&result, 0);
    assert!(stdout(&result).contains("virtual-only before=42 requested=-15 verified=-15"));
    assert_eq!(fs::read_to_string(&file).unwrap(), input);
    let result = run("simulate", &file, &["--node", "6", "--object", "2000:0"]);
    status(&result, 1);
    assert!(stderr(&result).contains("NodeMismatch"));
}

#[test]
fn simulate_errors_never_print_verified_success() {
    let dir = Dir::new();
    let file = dir.write("device.eds", EDS);
    for (extra, expected) in [
        (vec!["--write", "101"], "OutOfRange"),
        (vec!["--write", "1", "--fault", "disconnect"], "Cancelled"),
        (
            vec!["--write", "1", "--fault", "lost-ack"],
            "ResponseTimeout",
        ),
    ] {
        let mut args = vec!["--node", "3", "--object", "2000:0"];
        args.extend(extra);
        let result = run("simulate", &file, &args);
        status(&result, 1);
        assert!(stdout(&result).is_empty());
        assert!(stderr(&result).contains(expected));
        assert!(stderr(&result).contains("no successful write verified"));
    }
}

#[test]
fn malformed_options_and_files_are_rejected() {
    let dir = Dir::new();
    let file = dir.write("valid.eds", EDS);
    for args in [
        vec!["--node", "0"],
        vec!["--node", "3", "--node", "4"],
        vec!["--node"],
        vec!["--write", "1"],
    ] {
        status(&run("inspect", &file, &args), 2);
    }
    status(&run("simulate", &file, &["--object", "0:0"]), 2);
    status(
        &run(
            "simulate",
            &file,
            &["--object", "2000:0", "--fault", "lost-ack"],
        ),
        2,
    );
    status(&run("pdo", &file, &["--kind", "tx", "--number", "513"]), 2);
    status(
        &run(
            "pdo",
            &file,
            &["--kind", "tx", "--number", "1", "--data", "aé"],
        ),
        2,
    );
    status(&run("inspect", &dir.0.join("missing.eds"), &[]), 1);
    let bad = dir.write("bad.eds", "[broken");
    status(&run("inspect", &bad, &[]), 1);
    let huge = dir.write("huge.eds", &" ".repeat(4 * 1024 * 1024 + 1));
    status(&run("inspect", &huge, &[]), 1);
}
