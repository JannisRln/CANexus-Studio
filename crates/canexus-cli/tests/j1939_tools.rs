//! Process-level offline J1939 monitoring and failure behavior.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus-j1939-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["j1939", "monitor"])
        .arg(path)
        .args(args)
        .output()
        .unwrap()
}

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

const LOG: &str = "date x\nbase hex timestamps absolute\n\
0.00 1 18EEFF01x Rx d 8 2A 00 00 00 00 00 00 00\n\
0.01 1 18FECA01x Rx d 8 40 FF B8 04 03 0A FF FF\n\
0.02 1 18FECB01x Rx d 8 00 FF B9 04 04 01 FF FF\n\
0.03 2 18EEFF02x Rx d 8 2B 00 00 00 00 00 00 00\n\
0.04 1 18ECFF01x Rx d 8 20 0A 00 02 FF 04 F0 00\n\
0.09 1 18EBFF01x Rx d 8 01 01 02 03 04 05 06 07\n\
0.14 1 18EBFF01x Rx d 8 02 08 09 0A FF FF FF FF\n";

const ROUTE: &[&str] = &["--source", "0", "--channel", "0"];

#[test]
fn offline_analysis_reports_name_dm1_dm2_and_reassembled_signals() {
    let dir = Dir::new();
    let log = dir.write("capture.asc", LOG);
    let definition = format!(
        "BO_ {} Example: 10 ECU\n SG_ Value : 64|8@1+ (0.5,1) [0|128] \"\" ECU\n",
        0x98f00480_u32
    );
    let dbc = dir.write("signals.dbc", &definition);
    let mut args = ROUTE.to_vec();
    args.extend(["--dbc", dbc.to_str().unwrap()]);
    let text = check(run(&log, &args), 0);
    assert!(text.contains("plugin=org.canexus.j1939"));
    assert!(text.contains("dtc kind=DM1 sa=1 spn=1208 fmi=3"));
    assert!(text.contains("dtc kind=DM2 sa=1 spn=1209 fmi=4"));
    assert!(text.contains("signal pgn=0x0F004 sa=1 name=\"Value\" raw=9 physical=5.5"));
    assert!(text.contains("claim sa=1 name=0x000000000000002A"));
    assert!(
        text.contains("diagnostic-snapshot sa=1 kind=Active name=Some(42) count=1 uncertain=false")
    );
    assert!(text.contains(
        "diagnostic-snapshot sa=1 kind=PreviouslyActive name=Some(42) count=1 uncertain=false"
    ));
    assert!(!text.contains("claim sa=2 "));
    assert!(text.contains("summary selected=6 messages=4 invalid=0 skipped=0"));
    assert_eq!(fs::read_to_string(log).unwrap(), LOG);
    assert_eq!(fs::read_to_string(dbc).unwrap(), definition);
}

#[test]
fn missing_route_and_invalid_arguments_are_not_success() {
    let dir = Dir::new();
    let log = dir.write("capture.asc", LOG);
    check(run(&log, &[]), 2);
    check(run(&log, &["--source", "0", "--channel", "9"]), 1);
    check(
        run(&log, &["--source", "0", "--channel", "0", "--channel", "1"]),
        2,
    );
}

#[test]
fn incomplete_transport_does_not_publish_a_message() {
    let dir = Dir::new();
    let log = dir.write(
        "partial.asc",
        LOG.lines().take(8).collect::<Vec<_>>().join("\n").as_str(),
    );
    let text = check(run(&log, ROUTE), 1);
    assert!(!text.contains("message pgn=0x0F004"));
    assert!(text.contains("incomplete=1"));
}

#[test]
fn skipped_input_between_packets_invalidates_transport() {
    let dir = Dir::new();
    let data = LOG.replace(
        "0.14 1 18EBFF01x",
        "0.12 1 123 Rx d 9\n0.14 1 18EBFF01x",
    );
    let log = dir.write("loss.asc", &data);
    let text = check(run(&log, ROUTE), 1);
    assert!(!text.contains("message pgn=0x0F004"));
    assert!(text.contains("uncertain=true"));
    assert!(text.contains("skipped=1"));
}

#[test]
fn fatal_reader_error_never_publishes_partial_transport() {
    let dir = Dir::new();
    let data = LOG.replace(
        "0.14 1 18EBFF01x",
        "0.12 1 NOTHEX Rx d 1 01\n0.14 1 18EBFF01x",
    );
    let log = dir.write("fatal.asc", &data);
    let output = run(&log, ROUTE);
    assert!(!output.stderr.is_empty());
    let text = check(output, 1);
    assert!(!text.contains("message pgn=0x0F004"));
    assert!(!text.contains("summary "));
}
