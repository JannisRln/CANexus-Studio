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

fn output_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "canexus-record-{}-{}.pcapng",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

#[test]
fn virtual_record_writes_complete_classic_and_fd_packet_blocks() {
    let path = output_path();
    let output = cli(&["virtual-record", path.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("complete\tpath="));
    let bytes = fs::read(&path).unwrap();
    let _ = fs::remove_file(path);

    let mut offset = 0;
    let mut section = 0;
    let mut interfaces = 0;
    let mut packets = 0;
    let mut classic = 0;
    let mut fd = 0;
    while offset < bytes.len() {
        let kind = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let length = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize;
        assert!(length >= 12 && offset + length <= bytes.len());
        match kind {
            0x0a0d0d0a => section += 1,
            1 => interfaces += 1,
            6 => {
                packets += 1;
                let captured =
                    u32::from_le_bytes(bytes[offset + 20..offset + 24].try_into().unwrap())
                        as usize;
                match captured {
                    16 => classic += 1,
                    72 => fd += 1,
                    other => panic!("unexpected CAN packet length {other}"),
                }
            }
            _ => panic!("unexpected PCAPNG block type {kind:#x}"),
        }
        offset += length;
    }
    assert_eq!(offset, bytes.len());
    assert_eq!(section, 1);
    assert_eq!(interfaces, 2);
    assert_eq!(packets, 4);
    assert!(classic > 0);
    assert!(fd > 0);
}

#[test]
fn virtual_record_checks_syntax_and_never_overwrites_existing_file() {
    let missing = cli(&["virtual-record"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("requires a PCAPNG output path"));

    let path = output_path();
    fs::write(&path, b"preserve me").unwrap();
    let output = cli(&["virtual-record", path.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot create recording"));
    assert_eq!(fs::read(&path).unwrap(), b"preserve me");
    let _ = fs::remove_file(path);
}
