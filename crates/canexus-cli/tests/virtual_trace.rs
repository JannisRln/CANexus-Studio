use std::process::Command;
#[cfg(unix)]
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

fn cli(arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(arguments)
        .output()
        .expect("CLI process starts")
}

fn dbc_path() -> String {
    format!(
        "{}/tests/fixtures/virtual_signals.dbc",
        env!("CARGO_MANIFEST_DIR")
    )
}

#[test]
fn virtual_signals_imports_dbc_and_prints_raw_and_scaled_values() {
    let path = dbc_path();
    let output = cli(&["virtual-signals", &path, "0"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = stdout.lines().collect();
    assert_eq!(
        rows[0],
        "event_source\tevent_seq\tchannel\tframe_id\tmessage\tsignal\traw\tphysical\tunit"
    );
    assert_eq!(rows[1], "1\t0\t0\t123\tEngine\tSpeed\t13330\t1293\tkm/h");
    assert_eq!(rows.len(), 2);
}

#[test]
fn virtual_signals_returns_header_for_channels_without_matching_definitions() {
    let path = dbc_path();
    for channel in ["1", "4294967295"] {
        let output = cli(&["virtual-signals", &path, channel]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().lines().count(), 1);
    }
}

#[test]
fn virtual_signals_reports_read_and_import_errors_before_capture() {
    let missing = cli(&["virtual-signals", "/definitely/missing/canexus.dbc", "0"]);
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8(missing.stderr)
        .unwrap()
        .contains("cannot read DBC file"));

    let path = std::env::temp_dir().join(format!("canexus-invalid-{}.dbc", std::process::id()));
    std::fs::write(&path, "BO_ invalid\n").unwrap();
    let path_text = path.to_str().unwrap();
    let invalid = cli(&["virtual-signals", path_text, "0"]);
    std::fs::write(
        &path,
        b"BO_ 291 Engine: 8 ECU\n SG_ Temp : 0|8@1+ (1,0) [0|1] \"\xb0C\" ECU\n",
    )
    .unwrap();
    let windows_1252 = cli(&["virtual-signals", path_text, "0"]);
    let _ = std::fs::remove_file(path);
    assert!(windows_1252.status.success());
    assert!(String::from_utf8(windows_1252.stdout)
        .unwrap()
        .contains("°C"));
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert!(String::from_utf8(invalid.stderr)
        .unwrap()
        .contains("DBC import failed"));
}

#[test]
fn virtual_signals_distinguishes_decode_errors_and_enforces_input_limit() {
    let decode_path =
        std::env::temp_dir().join(format!("canexus-decode-{}.dbc", std::process::id()));
    std::fs::write(
        &decode_path,
        "BO_ 291 Engine: 8 ECU\n SG_ TooLong : 0|24@1+ (1,0) [0|1] \"\" ECU\n",
    )
    .unwrap();
    let decode_output = cli(&["virtual-signals", decode_path.to_str().unwrap(), "0"]);
    let _ = std::fs::remove_file(decode_path);
    // A signal that cannot be decoded is reported as unavailable per signal.
    assert!(decode_output.status.success());
    let stdout = String::from_utf8(decode_output.stdout).unwrap();
    assert!(
        stdout.contains("\tTooLong\tunavailable:TruncatedPayload"),
        "{stdout}"
    );

    let large_path = std::env::temp_dir().join(format!("canexus-large-{}.dbc", std::process::id()));
    std::fs::write(&large_path, vec![b' '; 16 * 1024 * 1024 + 1]).unwrap();
    let large_output = cli(&["virtual-signals", large_path.to_str().unwrap(), "0"]);
    let _ = std::fs::remove_file(large_path);
    assert!(!large_output.status.success());
    assert!(large_output.stdout.is_empty());
    assert!(String::from_utf8(large_output.stderr)
        .unwrap()
        .contains("16 MiB input limit"));
}

#[test]
fn virtual_trace_prints_classic_and_fd_frames_with_clean_delivery() {
    let output = cli(&["virtual-trace"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = stdout.lines().collect();

    assert_eq!(
        rows[0],
        "seq\ttick_us\tchannel\tdirection\tid\tformat\tflags\tdlc\tdata"
    );
    assert_eq!(rows[1], "0\t0\t0\trx\t123\tclassic\t-\t2\t12 34");
    assert_eq!(
        rows[2],
        format!(
            "1\t10\t1\trx\t001ABCDE\tfd\tbrs\t15\t{}",
            (0..64).map(|_| "A5").collect::<Vec<_>>().join(" ")
        )
    );
    assert_eq!(rows[3], "2\t10\t0\ttx\t456\tclassic\trtr\t8\t");
    assert_eq!(rows[4], "3\t25\t1\trx\t000\tclassic\t-\t0\t");
    assert_eq!(
        rows[5],
        "summary\taccepted=4\treceived=4\tretained=4\tdropped=0\tevicted=0"
    );
}

#[test]
fn invalid_command_fails_with_usage() {
    let output = cli(&["unknown"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("unknown command `unknown`"));
    assert!(stderr.contains("Usage:"));
}

#[test]
fn trailing_arguments_report_the_unexpected_value() {
    for arguments in [["virtual-trace", "extra"], ["--help", "extra"]] {
        let output = cli(&arguments);
        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("unexpected argument `extra`"));
        assert!(stderr.contains("Usage:"));
    }
}

#[test]
#[cfg(unix)]
fn non_unicode_argument_fails_with_usage_instead_of_panicking() {
    let output = Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .arg(OsString::from_vec(vec![0xff]))
        .output()
        .expect("CLI process starts");
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("arguments must be valid Unicode"));
    assert!(stderr.contains("Usage:"));
}

#[test]
fn help_and_existing_bootstrap_are_available() {
    let help = cli(&["--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout)
        .unwrap()
        .contains("virtual-trace"));

    let bootstrap = cli(&[]);
    assert!(bootstrap.status.success());
    assert_eq!(
        String::from_utf8(bootstrap.stdout).unwrap(),
        "CANexus-Studio bootstrap (source 0)\n"
    );
}

#[test]
fn filters_only_the_trace_projection_and_preserves_capture_counts() {
    let output = cli(&[
        "virtual-trace",
        "--channel",
        "0",
        "--format",
        "classic",
        "--direction",
        "tx",
    ]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let rows: Vec<_> = stdout.lines().collect();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[1], "2\t10\t0\ttx\t456\tclassic\trtr\t8\t");
    assert_eq!(
        rows[2],
        "summary\taccepted=4\treceived=4\tretained=4\tdropped=0\tevicted=0"
    );
    assert_eq!(rows[3], "selection\tmatched=1");
}

#[test]
fn individual_filters_and_empty_results_are_supported() {
    for (option, value, expected_sequences) in [
        ("--channel", "1", vec![1, 3]),
        ("--format", "fd", vec![1]),
        ("--direction", "rx", vec![0, 1, 3]),
        ("--channel", "4294967295", vec![]),
    ] {
        let output = cli(&["virtual-trace", option, value]);
        assert!(output.status.success());
        let stdout = String::from_utf8(output.stdout).unwrap();
        let rows: Vec<_> = stdout.lines().collect();
        let actual: Vec<u64> = rows[1..rows.len() - 2]
            .iter()
            .map(|row| row.split('\t').next().unwrap().parse().unwrap())
            .collect();
        assert_eq!(actual, expected_sequences);
        assert_eq!(
            rows[rows.len() - 2],
            "summary\taccepted=4\treceived=4\tretained=4\tdropped=0\tevicted=0"
        );
        assert_eq!(
            rows[rows.len() - 1],
            format!("selection\tmatched={}", actual.len())
        );
    }
}

#[test]
fn invalid_filter_options_fail_before_capture() {
    let cases: &[(&[&str], &str)] = &[
        (&["--channel"], "missing value"),
        (&["--channel", "-1"], "invalid channel"),
        (&["--channel", "4294967296"], "invalid channel"),
        (&["--format", "can"], "invalid format"),
        (&["--direction", "both"], "invalid direction"),
        (
            &["--format", "fd", "--format", "classic"],
            "duplicate option",
        ),
        (&["--unknown"], "unexpected argument"),
    ];
    for &(options, diagnostic) in cases {
        let mut arguments = vec!["virtual-trace"];
        arguments.extend_from_slice(options);
        let output = cli(&arguments);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(diagnostic), "{stderr}");
        assert!(stderr.contains("Usage:"));
    }
}

#[test]
fn virtual_signals_fails_on_error_diagnostics_but_still_prints_valid_signals() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"));
    let path = dir.join("virtual_signals_error.dbc");
    std::fs::write(
        &path,
        "BO_ 291 Engine: 8 ECU\n SG_ Speed : 0|16@1+ (0.1,-40) [0|1000] \"km/h\" ECU\n SG_ Beyond : 56|16@1+ (1,0) [0|1] \"\" ECU\n",
    )
    .unwrap();
    let output = cli(&["virtual-signals", path.to_str().unwrap(), "0"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("SignalOutOfMessage"), "{stderr}");
    assert!(stderr.contains("error diagnostic"), "{stderr}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("\tSpeed\t"), "{stdout}");
    assert!(!stdout.contains("Beyond"), "{stdout}");
}
