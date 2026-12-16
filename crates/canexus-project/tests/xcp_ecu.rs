//! REQ-XCP-UX-002/010/011, REQ-GIT-011/012: typed ECU objects from real
//! modular discovery roots, offline and without changing any file.

use std::fs;

use canexus_project::{
    load,
    xcp_ecu::{ecu_definitions, ConnectionMode, Detection, EcuErrorReason},
};

#[test]
fn discovered_ecu_objects_parse_independently_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("canexus.toml"),
        "schema_version = 1\n[project]\nname = \"Powertrain\"\n[discovery]\necus = [\"canexus/ecus\", \"supplier/controllers\"]\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("canexus/ecus")).unwrap();
    fs::create_dir_all(root.join("supplier/controllers")).unwrap();
    let motor = "schema_version = 1\nid = \"motor\"\nname = \"Motor ECU\"\n# comment kept\n[transport]\nkind = \"xcp_can\"\nchannel = \"can1\"\nmaster_id = 1792\nslave_id = 1793\n[connection]\nmode = \"auto\"\ndetection = \"active\"\n";
    let battery = "schema_version = 1\nid = \"battery\"\nname = \"Battery\"\n";
    let gateway = "schema_version = 1\nid = \"gateway\"\n[transport]\nkind = \"xcp_eth\"\nhost = \"10.0.0.2\"\n";
    fs::write(root.join("canexus/ecus/motor.toml"), motor).unwrap();
    fs::write(root.join("supplier/controllers/battery.toml"), battery).unwrap();
    fs::write(root.join("canexus/ecus/gateway.toml"), gateway).unwrap();

    let loaded = load(&root.join("canexus.toml")).unwrap();
    let ecus = ecu_definitions(&loaded.objects);
    assert_eq!(ecus.len(), 3, "deterministic identity order, no truncation");
    let battery_ecu = ecus[0].as_ref().unwrap();
    assert_eq!(battery_ecu.id, "battery");
    assert_eq!(battery_ecu.transport, None);
    let gateway_error = ecus[1].as_ref().unwrap_err();
    assert_eq!(gateway_error.id, "gateway");
    assert_eq!(gateway_error.reason, EcuErrorReason::UnsupportedTransport);
    let motor_ecu = ecus[2].as_ref().unwrap();
    assert_eq!(motor_ecu.connection.mode, ConnectionMode::Auto);
    assert_eq!(motor_ecu.connection.detection, Detection::Active);
    assert!(
        motor_ecu
            .connection
            .policy(motor_ecu.transport.as_ref())
            .auto_connect
    );
    assert_eq!(motor_ecu.transport.as_ref().unwrap().channel, "can1");

    // Reading is offline: files are byte-identical, nothing is created.
    assert_eq!(
        fs::read_to_string(root.join("canexus/ecus/motor.toml")).unwrap(),
        motor
    );
    assert_eq!(fs::read_dir(root.join("canexus/ecus")).unwrap().count(), 2);
}
