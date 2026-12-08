use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(args)
        .output()
        .expect("CLI process starts")
}

#[test]
fn demo_arms_transmits_queries_and_refuses_after_disarm() {
    let output = run(&["service", "demo"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "connect origin=Cli");
    assert!(lines[1].starts_with("capture started"));
    assert!(
        lines[2] == "transmit data=00 refused PermissionDenied",
        "{text}"
    );
    assert!(lines[3].starts_with("arm virtual:1"), "{text}");
    assert_eq!(lines[4], "transmit data=11 sent seq=1");
    assert_eq!(lines[5], "transmit data=22 sent seq=2");
    assert_eq!(lines[6], "trace seq=1 kind=1 data=[11]");
    assert_eq!(lines[7], "trace seq=2 kind=1 data=[22]");
    assert!(lines[8].starts_with("disarm virtual:1"), "{text}");
    assert!(
        lines[9] == "transmit data=33 refused PermissionDenied",
        "{text}"
    );
    assert_eq!(lines[10], "capture stopped");
    assert!(lines[11].starts_with("audit commands="), "{text}");
}

#[test]
fn demo_output_is_deterministic_and_bad_usage_exits_nonzero() {
    assert_eq!(
        run(&["service", "demo"]).stdout,
        run(&["service", "demo"]).stdout
    );
    let bad = run(&["service", "nope"]);
    assert_eq!(bad.status.code(), Some(2));
}
