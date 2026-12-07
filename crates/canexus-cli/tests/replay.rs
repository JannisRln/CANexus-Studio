use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn cli(arguments: &[&str]) -> std::process::Output {
    cli_in(arguments, None)
}

fn cli_in(arguments: &[&str], tmpdir: Option<&Path>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_canexus-cli"));
    command.args(arguments);
    if let Some(dir) = tmpdir {
        command.env("TMPDIR", dir).env("TEMP", dir).env("TMP", dir);
    }
    command.output().expect("CLI process starts")
}

fn temp(extension: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "canexus-replay-{}-{}.{extension}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Extracts an unsigned integer field of the flat JSON summary.
fn field(json: &str, name: &str) -> u64 {
    let key = format!("\"{name}\":");
    let start = json
        .find(&key)
        .unwrap_or_else(|| panic!("{name} in {json}"))
        + key.len();
    json[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .unwrap()
}

fn float_field(json: &str, name: &str) -> f64 {
    let key = format!("\"{name}\":");
    let start = json.find(&key).unwrap() + key.len();
    json[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect::<String>()
        .parse()
        .unwrap()
}

const ASC: &str = "date x\nbase hex  timestamps absolute\n\
0.000000 1 123 Rx d 2 AA BB\n\
0.100000 1 124 Rx d 1 01\n\
0.200000 2 125 Tx d 1 02\n\
0.300000 2 126 Rx d 1 03\n";

fn write_asc() -> PathBuf {
    let asc = temp("asc");
    fs::write(&asc, ASC).unwrap();
    asc
}

fn replay_json(args: &[&str]) -> String {
    let output = cli(args);
    assert!(output.status.success(), "{}", stderr(&output));
    stdout(&output)
}

#[test]
fn pcapng_replays_with_max_and_json_counts() {
    let pcapng = temp("pcapng");
    assert!(cli(&["virtual-record", pcapng.to_str().unwrap()])
        .status
        .success());
    let output = cli(&["replay", pcapng.to_str().unwrap(), "--max", "--json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let json = stdout(&output);
    assert_eq!(field(&json, "frames_emitted"), 4);
    assert_eq!(field(&json, "loop_iterations"), 1);
    assert_eq!(field(&json, "late_frames"), 0);
    assert!(json.contains("\"per_channel\":{\"0\":"), "{json}");
    assert!(stderr(&output).contains("replay: complete frames=4"));
    fs::remove_file(pcapng).unwrap();
}

#[test]
fn interchange_formats_replay_with_matching_counts() {
    let asc = write_asc();
    let mut inputs = vec![asc.clone()];
    for extension in ["blf", "mf4"] {
        let converted = temp(extension);
        let output = cli(&[
            "convert",
            asc.to_str().unwrap(),
            converted.to_str().unwrap(),
        ]);
        assert!(output.status.success(), "{}", stderr(&output));
        inputs.push(converted);
    }
    for input in &inputs {
        let json = replay_json(&["replay", input.to_str().unwrap(), "--max", "--json"]);
        assert_eq!(field(&json, "frames_emitted"), 4, "{input:?}: {json}");
        assert_eq!(field(&json, "skipped"), 0);
    }
    for input in inputs {
        fs::remove_file(input).unwrap();
    }
}

#[test]
fn skipped_lines_are_reported_and_channels_mapped() {
    let asc = temp("asc");
    fs::write(&asc, format!("{ASC}nonsense\n")).unwrap();
    let json = replay_json(&[
        "replay",
        asc.to_str().unwrap(),
        "--max",
        "--json",
        "--channel-map",
        "0=7",
        "1=8",
    ]);
    assert_eq!(field(&json, "skipped"), 1);
    assert_eq!(field(&json, "frames_emitted"), 4);
    assert!(
        json.contains("\"7\":2") && json.contains("\"8\":2"),
        "{json}"
    );
    fs::remove_file(asc).unwrap();
}

#[test]
fn channel_map_before_the_input_does_not_swallow_it() {
    let asc = temp("asc");
    fs::write(&asc, ASC).unwrap();
    let json = replay_json(&[
        "replay",
        "--channel-map",
        "0=7",
        asc.to_str().unwrap(),
        "--max",
        "--json",
    ]);
    assert_eq!(field(&json, "frames_emitted"), 4);
    assert!(json.contains("\"7\":2"), "{json}");
    fs::remove_file(asc).unwrap();
}

#[test]
fn range_and_loop_counts() {
    let asc = write_asc();
    let path = asc.to_str().unwrap();
    // Frames at 0.1 s and 0.2 s (inclusive) per iteration.
    let json = replay_json(&[
        "replay", path, "--max", "--range", "0.1", "0.2", "--loop", "3", "--json",
    ]);
    assert_eq!(field(&json, "frames_emitted"), 6, "{json}");
    assert_eq!(field(&json, "loop_iterations"), 3);
    // Whole-file loop.
    let json = replay_json(&["replay", path, "--max", "--loop", "2", "--json"]);
    assert_eq!(field(&json, "frames_emitted"), 8, "{json}");
    fs::remove_file(asc).unwrap();
}

#[test]
fn speed_scales_wall_time() {
    let asc = write_asc();
    let path = asc.to_str().unwrap();
    let json = replay_json(&["replay", path, "--speed", "10", "--json"]);
    assert_eq!(field(&json, "frames_emitted"), 4);
    let wall = float_field(&json, "wall_time_s");
    assert!((0.02..0.25).contains(&wall), "0.3 s at 10x took {wall}");
    fs::remove_file(asc).unwrap();
}

#[test]
fn bad_arguments_exit_two() {
    let asc = write_asc();
    let path = asc.to_str().unwrap();
    let cases: &[&[&str]] = &[
        &["replay"],
        &["replay", path, "--speed", "0"],
        &["replay", path, "--speed", "1000"],
        &["replay", path, "--speed", "2", "--max"],
        &["replay", path, "--loop", "0"],
        &["replay", path, "--range", "2", "1"],
        &["replay", path, "--range", "1"],
        &["replay", path, "--channel-map", "abc"],
        &["replay", path, "--channel-map", "1=2", "1=3"],
        &["replay", path, "--bogus"],
        &["replay", path, "extra.asc"],
        &["replay", path, "--max", "--range", "50", "60"],
    ];
    for case in cases {
        let output = cli(case);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{case:?}: {}",
            stderr(&output)
        );
    }
    fs::remove_file(asc).unwrap();
}

#[test]
fn missing_or_corrupt_input_exits_one_without_temp_files() {
    let scratch = std::env::temp_dir().join(format!("canexus-replay-tmp-{}", std::process::id()));
    fs::create_dir_all(&scratch).unwrap();
    let corrupt_pcapng = scratch.join("bad.pcapng");
    fs::write(&corrupt_pcapng, b"this is not a pcapng file at all").unwrap();
    let corrupt_blf = scratch.join("bad.blf");
    fs::write(&corrupt_blf, b"garbage").unwrap();
    let missing = scratch.join("missing.mf4");
    let empty = scratch.join("empty.asc");
    fs::write(&empty, "date x\n").unwrap();
    let before = fs::read_dir(&scratch).unwrap().count();
    for input in [&corrupt_pcapng, &corrupt_blf, &missing, &empty] {
        let output = cli_in(
            &["replay", input.to_str().unwrap(), "--max"],
            Some(&scratch),
        );
        assert_eq!(
            output.status.code(),
            Some(1),
            "{input:?}: {}",
            stderr(&output)
        );
    }
    assert_eq!(fs::read_dir(&scratch).unwrap().count(), before);
    fs::remove_dir_all(scratch).unwrap();
}

#[test]
fn recording_directory_replays_with_marker() {
    let dir = std::env::temp_dir().join(format!("canexus-replay-dir-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let segment = dir.join("segment-00000000000000000001.pcapng");
    assert!(cli(&["virtual-record", segment.to_str().unwrap()])
        .status
        .success());
    let bytes = fs::metadata(&segment).unwrap().len();
    fs::write(
        dir.join("recording.complete"),
        format!("canexus-recording-v1\nsegments=1\nrecorded=4\nfiltered=0\nbytes={bytes}\n"),
    )
    .unwrap();
    let json = replay_json(&["replay", dir.to_str().unwrap(), "--max", "--json"]);
    assert_eq!(field(&json, "frames_emitted"), 4, "{json}");
    assert!(json.contains("\"issues\":[]"), "{json}");
    fs::remove_dir_all(dir).unwrap();
}

/// Data lines of an ASC log: `time channel id dir ...`.
fn asc_frames(path: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| l.contains(" Rx ") || l.contains(" Tx "))
        .map(|l| l.split_whitespace().map(str::to_owned).collect())
        .collect()
}

#[test]
fn output_file_matches_input_frames_for_range_and_loop() {
    let asc = write_asc();
    let out = temp("asc");
    let json = replay_json(&[
        "replay",
        asc.to_str().unwrap(),
        "--max",
        "--range",
        "0.1",
        "0.2",
        "--loop",
        "3",
        "--output",
        out.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(field(&json, "frames_emitted"), 6);
    let input = asc_frames(&asc);
    let expected: Vec<_> = input[1..3].to_vec();
    let written = asc_frames(&out);
    assert_eq!(written.len(), 6);
    for (i, frame) in written.iter().enumerate() {
        // Looped iterations repeat the source timestamps unchanged.
        assert_eq!(frame, &expected[i % 2], "frame {i}");
    }
    // Existing outputs are never overwritten; the file is left untouched.
    let again = cli(&[
        "replay",
        asc.to_str().unwrap(),
        "--max",
        "--output",
        out.to_str().unwrap(),
    ]);
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(asc_frames(&out).len(), 6);
    // Unsupported output extension is a usage error.
    let bad = cli(&["replay", asc.to_str().unwrap(), "--output", "x.pcapng"]);
    assert_eq!(bad.status.code(), Some(2));
    for p in [asc, out] {
        fs::remove_file(p).unwrap();
    }
}
