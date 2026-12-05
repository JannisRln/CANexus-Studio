use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn cli(arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(arguments)
        .output()
        .expect("CLI process starts")
}

fn temp(extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "canexus-convert-{}-{}.{extension}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn pcapng_converts_to_asc_and_csv() {
    let pcapng = temp("pcapng");
    let record = cli(&["virtual-record", pcapng.to_str().unwrap()]);
    assert!(record.status.success(), "{}", stderr(&record));

    let asc = temp("asc");
    let output = cli(&["convert", pcapng.to_str().unwrap(), asc.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("complete frames="));
    let text = fs::read_to_string(&asc).unwrap();
    assert!(text.starts_with("date "));
    assert!(text.contains("base hex  timestamps absolute"));
    assert!(text.contains(" CANFD "), "FD fixture frames present");
    assert!(text.lines().any(|line| line.contains(" Rx d ")));

    // The produced ASC can be read back and converted to CSV.
    let csv = temp("csv");
    let output = cli(&["convert", asc.to_str().unwrap(), csv.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let rows = fs::read_to_string(&csv).unwrap();
    assert!(rows.starts_with("time_s,channel,id_hex,"));
    let frame_lines = text
        .lines()
        .filter(|line| line.contains(" Rx ") || line.contains(" Tx "))
        .count();
    assert_eq!(
        rows.split("\r\n").filter(|r| !r.is_empty()).count() - 1,
        frame_lines
    );
    for path in [pcapng, asc, csv] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn asc_to_csv_reports_skipped_lines() {
    let asc = temp("asc");
    fs::write(
        &asc,
        "date x\nbase hex  timestamps absolute\n0.5 1 123 Rx d 2 AA BB\n0.6 1 ErrorFrame\nnonsense\n0.7 CANFD 2 Tx 18FF0001x 1 0 9 12 1 2 3 4 5 6 7 8 9 A B C 0 0 0 0\n",
    )
    .unwrap();
    let csv = temp("csv");
    let output = cli(&["convert", asc.to_str().unwrap(), csv.to_str().unwrap()]);
    let log = stderr(&output);
    assert!(output.status.success(), "{log}");
    assert!(log.contains("skipped_lines=2"), "{log}");
    assert!(log.contains("skipped line 4"), "{log}");
    assert!(log.contains("skipped line 5"), "{log}");
    assert!(log.contains("complete frames=2"), "{log}");
    let rows = fs::read_to_string(&csv).unwrap();
    let lines: Vec<&str> = rows.split("\r\n").collect();
    assert_eq!(lines[1], "0.500000000,1,123,0,classic,Rx,2,2,0,0,0,AABB");
    assert_eq!(
        lines[2],
        "0.700000000,2,18FF0001,1,fd,Tx,9,12,1,0,0,0102030405060708090A0B0C"
    );
    for path in [asc, csv] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn bad_input_fails_and_leaves_no_output() {
    let asc = temp("asc");
    fs::write(&asc, "0.1 1 800 Rx d 0\n").unwrap();
    let csv = temp("csv");
    let output = cli(&["convert", asc.to_str().unwrap(), csv.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("ASC line 1"),
        "{}",
        stderr(&output)
    );
    assert!(!csv.exists(), "partial output is removed");

    let garbage = temp("pcapng");
    fs::write(&garbage, b"this is not pcapng").unwrap();
    let output = cli(&["convert", garbage.to_str().unwrap(), csv.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(!csv.exists());
    for path in [asc, garbage] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn unsupported_arguments_fail_and_existing_output_is_kept() {
    let asc = temp("asc");
    fs::write(&asc, "0.1 1 1 Rx d 0\n").unwrap();
    let existing = temp("csv");
    fs::write(&existing, "keep").unwrap();

    let output = cli(&["convert", asc.to_str().unwrap(), existing.to_str().unwrap()]);
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(&existing).unwrap(), "keep");

    let pcapng_out = temp("pcapng");
    for args in [
        vec![
            "convert",
            asc.to_str().unwrap(),
            pcapng_out.to_str().unwrap(),
        ],
        vec!["convert", "input.blf", "out.csv"],
        vec!["convert", asc.to_str().unwrap()],
        vec!["convert", "/nonexistent/in.asc", "out.csv"],
    ] {
        let output = cli(&args);
        assert!(!output.status.success(), "{args:?}");
    }
    assert!(!pcapng_out.exists());
    for path in [asc, existing] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn output_equal_to_input_or_existing_is_never_touched() {
    let asc = temp("asc");
    let content = "0.1 1 1 Rx d 0\n";
    fs::write(&asc, content).unwrap();
    let output = cli(&["convert", asc.to_str().unwrap(), asc.to_str().unwrap()]);
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(&asc).unwrap(), content);

    let existing = temp("asc");
    fs::write(&existing, "keep").unwrap();
    let output = cli(&["convert", asc.to_str().unwrap(), existing.to_str().unwrap()]);
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(&existing).unwrap(), "keep");
    for path in [asc, existing] {
        let _ = fs::remove_file(path);
    }
}
