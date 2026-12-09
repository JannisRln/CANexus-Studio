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
    let fixture = Fixture::new(&LOG.replace(
        "0.020 1 123",
        "0.010 1 123 Rx d 9\n0.020 1 123",
    ));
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
