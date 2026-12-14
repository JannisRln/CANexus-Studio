//! Process-level message timing command acceptance.

use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new(text: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus-message-timing-{}-{}.asc",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, text).unwrap();
        Self(path)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
            .arg("message-timing")
            .arg(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

const ARGS: &[&str] = &["0", "0", "123", "standard", "rx", "classic", "10", "15"];
const LOG: &str = "date x\nbase hex timestamps absolute\n\
0.000 1 123 Rx d 1 01\n\
0.008 1 123 Rx d 1 02\n\
0.009 2 123 Rx d 1 03\n\
0.020 1 123 Rx d 1 04\n\
0.030 1 123 Rx d 1 05\n\
0.046 1 456 Rx d 1 06\n";

fn check(output: Output, expected: i32) -> String {
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert_eq!(
        output.status.code(),
        Some(expected),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    text
}

#[test]
fn offline_periods_and_timeout_with_unrelated_traffic() {
    let fixture = Fixture::new(LOG);
    let text = check(fixture.run(ARGS), 0);
    assert!(text.contains("observations=4 discontinuities=0 skipped=0"));
    assert!(text.contains("periods=3 min_ns=8000000 max_ns=12000000 mean_ns=10000000"));
    assert!(text.contains("jitter_peak_to_peak_ns=4000000"));
    assert!(text.contains("mean_error_ns=0"));
    assert!(text.contains("timeout_at_last_route_frame=Exceeded"));
    assert_eq!(fs::read_to_string(&fixture.0).unwrap(), LOG);
}

#[test]
fn skipped_frame_fences_statistics_and_returns_nonzero() {
    let fixture = Fixture::new(&LOG.replace("0.020 1 123", "0.010 1 123 Rx d 9\n0.020 1 123"));
    let text = check(fixture.run(ARGS), 1);
    assert!(text.contains("observations=4 discontinuities=1 skipped=1"));
    assert!(text.contains("periods=2 min_ns=8000000 max_ns=10000000 mean_ns=9000000"));
}

#[test]
fn invalid_arguments_and_unobserved_stream_are_explicit() {
    let fixture = Fixture::new(LOG);
    check(fixture.run(&[]), 2);
    let mut args = ARGS.to_vec();
    args[2] = "800";
    check(fixture.run(&args), 2);
    args[2] = "999";
    args[3] = "extended";
    let text = check(fixture.run(&args), 1);
    assert!(text.contains("observations=0"));
    assert!(text.contains("periods=0"));
}

const DBC: &str = r#"VERSION ""

NS_ :
	BA_DEF_
	BA_
	BA_DEF_DEF_

BS_:

BU_: ECU

BO_ 291 Status: 1 ECU
 SG_ A : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 1110 Heartbeat: 1 ECU
 SG_ B : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 768 Event: 1 ECU
 SG_ C : 0|8@1+ (1,0) [0|255] "" ECU

BA_DEF_ BO_  "GenMsgCycleTime" INT 0 65535;
BA_DEF_DEF_ "GenMsgCycleTime" 0;
BA_ "GenMsgCycleTime" BO_ 291 10;
BA_ "GenMsgCycleTime" BO_ 1110 20;
"#;

struct DbcFile(PathBuf);

impl DbcFile {
    fn new(text: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus-message-timing-{}-{}.dbc",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, text).unwrap();
        Self(path)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for DbcFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[test]
fn dbc_cycle_times_select_messages_with_an_explicit_timeout_policy() {
    let fixture = Fixture::new(LOG);
    let dbc = DbcFile::new(DBC);
    let text = check(
        fixture.run(&[
            "0",
            "0",
            "rx",
            "--dbc",
            dbc.path(),
            "--timeout-percent",
            "150",
        ]),
        0,
    );
    assert!(text.contains("messages=2 skipped=0"), "{text}");
    let status = text
        .lines()
        .find(|line| line.starts_with("message=Status "))
        .unwrap();
    assert!(status.contains("id=0x123 format=Classic expected_ms=10 timeout_ms=15"));
    assert!(status.contains("observations=4 discontinuities=0 periods=3"));
    assert!(status.contains("mean_error_ns=0"));
    assert!(status.contains("timeout_at_last_route_frame=Exceeded"));
    let heartbeat = text
        .lines()
        .find(|line| line.starts_with("message=Heartbeat "))
        .unwrap();
    assert!(heartbeat.contains("expected_ms=20 timeout_ms=30 observations=1"));
    assert!(heartbeat.contains("periods=0"));
    assert!(
        !text.contains("message=Event"),
        "no cycle time, not selected"
    );
    // Without a policy there is no timeout.
    let text = check(fixture.run(&["0", "0", "rx", "--dbc", dbc.path()]), 0);
    assert!(text.contains("timeout_ms=- "));
    assert!(text.contains("timeout_at_last_route_frame=Disabled"));
}

#[test]
fn dbc_form_rejects_bad_policies_and_dbcs_without_cycle_times() {
    let fixture = Fixture::new(LOG);
    let dbc = DbcFile::new(DBC);
    for args in [
        [
            "0",
            "0",
            "rx",
            "--dbc",
            dbc.path(),
            "--timeout-percent",
            "50",
        ]
        .as_slice(),
        &["0", "0", "rx", "--dbc", dbc.path(), "--timeout-ms", "0"],
        &["0", "0", "both", "--dbc", dbc.path()],
        &["0", "0", "rx", "--dbc", dbc.path(), "--timeout-ms"],
    ] {
        let output = fixture.run(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }
    let plain = DbcFile::new(&DBC.replace("BA_ \"GenMsgCycleTime\"", "CM_ \"\""));
    let output = fixture.run(&["0", "0", "rx", "--dbc", plain.path()]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("NoCycleTimes"));
}
