use std::process::Command;

fn cli(arguments: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(arguments)
        .output()
        .expect("CLI process starts")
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
        "seq\ttick\tchannel\tdirection\tid\tformat\tdlc\tdata"
    );
    assert_eq!(rows[1], "0\t0\t0\trx\t123\tclassic\t2\t12 34");
    assert_eq!(
        rows[2],
        format!(
            "1\t10\t1\trx\t001ABCDE\tfd\t15\t{}",
            (0..64).map(|_| "A5").collect::<Vec<_>>().join(" ")
        )
    );
    assert_eq!(rows[3], "2\t10\t0\ttx\t456\tclassic\t8\t");
    assert_eq!(rows[4], "3\t25\t1\trx\t000\tclassic\t0\t");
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
    assert!(stderr.contains("unknown command or argument `unknown`"));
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
        "CANexus-Studio bootstrap (source 1)\n"
    );
}
