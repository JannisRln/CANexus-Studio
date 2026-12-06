use std::process::Command;

fn run(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(args)
        .output()
        .expect("CLI process starts")
}

#[test]
fn defaults_to_virtual_can_and_reports_fixture_capabilities() {
    let output = run(&["capture-providers"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "provider\ttransport\tcontract_version\tcapture\tphysical_transmit\tphysical_device\tsynthetic_timestamps\tloss_reporting\nvirtual-can\tcan\t1\ttrue\tfalse\tfalse\ttrue\ttrue\n"
    );
}

#[test]
fn synthetic_ethernet_is_listed_only_when_opted_in() {
    let output = run(&["capture-providers", "--include-synthetic-ethernet"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "provider\ttransport\tcontract_version\tcapture\tphysical_transmit\tphysical_device\tsynthetic_timestamps\tloss_reporting\nvirtual-can\tcan\t1\ttrue\tfalse\tfalse\ttrue\ttrue\nsynthetic-ethernet\tethernet\t1\ttrue\tfalse\tfalse\ttrue\ttrue\n"
    );
}

#[test]
fn malformed_provider_arguments_use_cli_usage_error() {
    for args in [
        &["capture-providers", "--unknown"][..],
        &["capture-providers", "--include-synthetic-ethernet", "extra"][..],
    ] {
        let output = run(args);
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("invalid arguments for `capture-providers`"));
        assert!(stderr.contains("capture-providers [--include-synthetic-ethernet]"));
        assert!(output.stdout.is_empty());
    }
}
