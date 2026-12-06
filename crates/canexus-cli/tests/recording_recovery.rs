use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "canexus-cli-recovery-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("temporary directory: {error}"),
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(arguments)
        .output()
        .expect("CLI process starts")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn record(path: &Path) -> Vec<u8> {
    let output = cli(&["virtual-record", path.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::read(path).unwrap()
}

#[test]
fn cli_recovers_truncated_capture_and_reports_structural_state_without_claiming_completion() {
    let temp = TempDir::new();
    let source = temp.0.join("original.pcapng");
    let full = record(&source);
    let inspect = cli(&["recording-inspect", source.to_str().unwrap()]);
    assert!(inspect.status.success());
    assert!(stdout(&inspect).contains("inspection\tend=EndOfFile\treadable=true"));
    assert!(stdout(&inspect).contains("packets=4\tinterfaces=2"));

    let last_length = u32::from_le_bytes(full[full.len() - 4..].try_into().unwrap()) as usize;
    let prefix = full.len() - last_length;
    let broken = temp.0.join("broken.pcapng.partial");
    let cut = full.len() - 7;
    fs::write(&broken, &full[..cut]).unwrap();
    let inspect = cli(&["recording-inspect", broken.to_str().unwrap()]);
    assert!(!inspect.status.success());
    assert!(stdout(&inspect).contains("inspection\tend=Truncated\treadable=true"));
    assert!(stdout(&inspect).contains("packets=3\tinterfaces=2"));

    let destination = temp.0.join("salvaged.pcapng");
    let args = [
        "recording-recover",
        broken.to_str().unwrap(),
        destination.to_str().unwrap(),
    ];
    let recovered = cli(&args);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert!(stdout(&recovered).contains("recovered\tend=Truncated"));
    assert_eq!(fs::read(&destination).unwrap(), full[..prefix]);
    assert_eq!(fs::read(&broken).unwrap(), full[..cut]);
    assert!(!cli(&args).status.success());
    assert_eq!(fs::read(&destination).unwrap(), full[..prefix]);
}

#[test]
fn cli_checks_run_marker_and_returns_failure_for_uncommitted_or_missing_segments() {
    let temp = TempDir::new();
    let directory = temp.0.join("run");
    fs::create_dir(&directory).unwrap();
    let segment = directory.join("segment-00000000000000000001.pcapng");
    let bytes = record(&segment).len();
    let args = ["recording-inspect-run", directory.to_str().unwrap()];
    let incomplete = cli(&args);
    assert!(!incomplete.status.success());
    assert!(stdout(&incomplete).contains("run\tstate=Incomplete\tsealed_segments=1"));
    assert!(!directory.join("recording.complete").exists());

    fs::write(
        directory.join("recording.complete"),
        format!("canexus-recording-v1\nsegments=1\nrecorded=4\nfiltered=0\nbytes={bytes}\n"),
    )
    .unwrap();
    let committed = cli(&args);
    assert!(committed.status.success());
    assert!(stdout(&committed).contains("run\tstate=Committed\tsealed_segments=1"));
    assert!(stdout(&committed).contains("marker\tsegments=1\trecorded=4\tfiltered=0"));

    fs::remove_file(segment).unwrap();
    let missing = cli(&args);
    assert!(!missing.status.success());
    assert!(stdout(&missing).contains("run\tstate=Inconsistent\tsealed_segments=0"));
}

#[test]
fn cli_rejects_bad_syntax_and_unreadable_source_without_final_artifact() {
    let temp = TempDir::new();
    for args in [
        vec!["recording-inspect"],
        vec!["recording-inspect-run", "a", "b"],
        vec!["recording-recover", "a"],
    ] {
        let output = cli(&args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("invalid arguments"));
    }
    let input = temp.0.join("invalid.pcapng");
    let destination = temp.0.join("salvaged.pcapng");
    fs::write(&input, b"invalid").unwrap();
    let output = cli(&[
        "recording-recover",
        input.to_str().unwrap(),
        destination.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(!destination.exists());
    assert_eq!(fs::read(input).unwrap(), b"invalid");
}
