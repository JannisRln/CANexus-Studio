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
        vec!["convert", "input.mf4", "out.csv"],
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

/// Builds a BLF file with one stored container holding the given objects.
fn blf_file(objects: &[Vec<u8>]) -> Vec<u8> {
    let stream: Vec<u8> = objects.concat();
    let mut out = vec![0_u8; 144];
    out[..4].copy_from_slice(b"LOGG");
    out[4..8].copy_from_slice(&144_u32.to_le_bytes());
    let size = 32 + stream.len();
    out.extend_from_slice(b"LOBJ");
    out.extend_from_slice(&16_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&10_u32.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&(stream.len() as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&stream);
    out.resize(out.len() + size % 4, 0);
    out
}

fn blf_object(object_type: u32, ns: u64, body: &[u8]) -> Vec<u8> {
    let size = 32 + body.len();
    let mut out = b"LOBJ".to_vec();
    out.extend_from_slice(&32_u16.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes());
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&object_type.to_le_bytes());
    out.extend_from_slice(&2_u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&ns.to_le_bytes());
    out.extend_from_slice(body);
    out.resize(out.len() + size % 4, 0);
    out
}

fn blf_can(channel: u16, flags: u8, dlc: u8, id: u32, data: &[u8]) -> Vec<u8> {
    let mut body = channel.to_le_bytes().to_vec();
    body.extend_from_slice(&[flags, dlc]);
    body.extend_from_slice(&id.to_le_bytes());
    let mut padded = [0_u8; 16];
    padded[..data.len()].copy_from_slice(data);
    body.extend_from_slice(&padded[..8]);
    body.extend_from_slice(&[0; 8]);
    body
}

#[test]
fn pcapng_converts_to_blf_and_back_losslessly() {
    let pcapng = temp("pcapng");
    let record = cli(&["virtual-record", pcapng.to_str().unwrap()]);
    assert!(record.status.success(), "{}", stderr(&record));

    let blf = temp("blf");
    let output = cli(&["convert", pcapng.to_str().unwrap(), blf.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let bytes = fs::read(&blf).unwrap();
    assert_eq!(&bytes[..4], b"LOGG");
    assert_eq!(
        u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
        bytes.len() as u64,
        "header file size is final"
    );

    // PCAPNG -> CSV directly and PCAPNG -> BLF -> CSV must agree exactly.
    let direct = temp("csv");
    let via = temp("csv");
    assert!(cli(&[
        "convert",
        pcapng.to_str().unwrap(),
        direct.to_str().unwrap()
    ])
    .status
    .success());
    let output = cli(&["convert", blf.to_str().unwrap(), via.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("blf containers=1"),
        "{}",
        stderr(&output)
    );
    let direct_rows = fs::read_to_string(&direct).unwrap();
    assert!(direct_rows.lines().count() > 1);
    assert_eq!(direct_rows, fs::read_to_string(&via).unwrap());
    for path in [pcapng, blf, direct, via] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn asc_to_blf_to_asc_round_trips_and_blf_skips_are_reported() {
    let asc = temp("asc");
    fs::write(
        &asc,
        "date x\nbase hex  timestamps absolute\n0.5 1 123 Rx d 2 AA BB\n0.7 CANFD 2 Tx 18FF0001x 1 1 9 12 1 2 3 4 5 6 7 8 9 A B C 0 0 0 0\n0.8 3 7FF Tx r 4\n",
    )
    .unwrap();
    let blf = temp("blf");
    let output = cli(&["convert", asc.to_str().unwrap(), blf.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let back = temp("asc");
    let output = cli(&["convert", blf.to_str().unwrap(), back.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let lines: Vec<String> = fs::read_to_string(&back)
        .unwrap()
        .lines()
        .skip(3)
        .map(str::to_owned)
        .collect();
    assert_eq!(lines[0], "0.500000 1 123 Rx d 2 AA BB");
    assert_eq!(
        lines[1],
        "0.700000 CANFD 2 Tx 18FF0001x 1 1 9 12 01 02 03 04 05 06 07 08 09 0A 0B 0C 0 0 0 0"
    );
    assert_eq!(lines[2], "0.800000 3 7FF Tx r 4");

    // Foreign BLF with an error frame object: skipped, counted and listed.
    let foreign = temp("blf");
    fs::write(
        &foreign,
        blf_file(&[
            blf_object(1, 1_000, &blf_can(1, 0, 1, 0x10, &[7])),
            blf_object(73, 2_000, &[0; 24]),
            blf_object(86, 3_000, &blf_can(2, 1, 0, 0x8000_0001, &[])),
        ]),
    )
    .unwrap();
    let csv = temp("csv");
    let output = cli(&["convert", foreign.to_str().unwrap(), csv.to_str().unwrap()]);
    let log = stderr(&output);
    assert!(output.status.success(), "{log}");
    assert!(log.contains("skipped_objects=1"), "{log}");
    assert!(log.contains("skipped object 2 (type 73"), "{log}");
    assert!(log.contains("complete frames=2"), "{log}");
    let rows = fs::read_to_string(&csv).unwrap();
    let rows: Vec<&str> = rows.split("\r\n").collect();
    assert_eq!(rows[1], "0.000001000,1,010,0,classic,Rx,1,1,0,0,0,07");
    assert_eq!(rows[2], "0.000003000,2,00000001,1,classic,Tx,0,0,0,0,0,");
    for path in [asc, blf, back, foreign, csv] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn bad_or_truncated_blf_fails_and_leaves_no_output() {
    let csv = temp("csv");
    let garbage = temp("blf");
    fs::write(&garbage, b"this is not a BLF file").unwrap();
    let output = cli(&["convert", garbage.to_str().unwrap(), csv.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("BLF offset"),
        "{}",
        stderr(&output)
    );
    assert!(!csv.exists());

    let mut bytes = blf_file(&[blf_object(1, 1_000, &blf_can(1, 0, 1, 0x10, &[7]))]);
    bytes.truncate(bytes.len() - 6);
    let truncated = temp("blf");
    fs::write(&truncated, &bytes).unwrap();
    let output = cli(&[
        "convert",
        truncated.to_str().unwrap(),
        csv.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("truncated"), "{}", stderr(&output));
    assert!(!csv.exists(), "partial output is removed");

    let empty = temp("blf");
    fs::write(&empty, blf_file(&[blf_object(73, 0, &[0; 8])])).unwrap();
    let output = cli(&["convert", empty.to_str().unwrap(), csv.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(!csv.exists());
    for path in [garbage, truncated, empty] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn pcapng_converts_to_mf4_and_back_losslessly() {
    let pcapng = temp("pcapng");
    let record = cli(&["virtual-record", pcapng.to_str().unwrap()]);
    assert!(record.status.success(), "{}", stderr(&record));

    let mf4 = temp("mf4");
    let output = cli(&["convert", pcapng.to_str().unwrap(), mf4.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let bytes = fs::read(&mf4).unwrap();
    assert_eq!(&bytes[..8], b"MDF     ");
    assert_eq!(&bytes[8..16], b"4.10    ");
    assert_eq!(
        u16::from_le_bytes(bytes[60..62].try_into().unwrap()),
        0,
        "file is finalized"
    );

    // PCAPNG -> CSV directly and PCAPNG -> MF4 -> CSV must agree exactly.
    let direct = temp("csv");
    let via = temp("csv");
    assert!(cli(&[
        "convert",
        pcapng.to_str().unwrap(),
        direct.to_str().unwrap()
    ])
    .status
    .success());
    let output = cli(&["convert", mf4.to_str().unwrap(), via.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("mf4 data_groups=1 channel_groups="),
        "{}",
        stderr(&output)
    );
    let direct_rows = fs::read_to_string(&direct).unwrap();
    assert!(direct_rows.lines().count() > 1);
    assert_eq!(direct_rows, fs::read_to_string(&via).unwrap());
    for path in [pcapng, mf4, direct, via] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn asc_to_mf4_to_asc_round_trips_including_remote_frames() {
    let asc = temp("asc");
    fs::write(
        &asc,
        "date x\nbase hex  timestamps absolute\n0.5 1 123 Rx d 2 AA BB\n0.7 CANFD 2 Tx 18FF0001x 1 1 9 12 1 2 3 4 5 6 7 8 9 A B C 0 0 0 0\n0.8 3 7FF Tx r 4\n0.9 2 18FF0002x Rx r 0\n",
    )
    .unwrap();
    let mf4 = temp("mf4");
    let output = cli(&["convert", asc.to_str().unwrap(), mf4.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let back = temp("asc");
    let output = cli(&["convert", mf4.to_str().unwrap(), back.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("channel_groups=2"),
        "{}",
        stderr(&output)
    );
    let lines: Vec<String> = fs::read_to_string(&back)
        .unwrap()
        .lines()
        .skip(3)
        .map(str::to_owned)
        .collect();
    assert_eq!(lines[0], "0.500000 1 123 Rx d 2 AA BB");
    assert_eq!(
        lines[1],
        "0.700000 CANFD 2 Tx 18FF0001x 1 1 9 12 01 02 03 04 05 06 07 08 09 0A 0B 0C 0 0 0 0"
    );
    assert_eq!(lines[2], "0.800000 3 7FF Tx r 4");
    assert_eq!(lines[3], "0.900000 2 18FF0002x Rx r 0");
    // MF4 -> MF4 keeps times (no rebasing) and is stable.
    let again = temp("mf4");
    let output = cli(&["convert", mf4.to_str().unwrap(), again.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(fs::read(&mf4).unwrap(), fs::read(&again).unwrap());
    for path in [asc, mf4, back, again] {
        let _ = fs::remove_file(path);
    }
}

#[test]
fn bad_or_truncated_mf4_fails_and_leaves_no_output() {
    let csv = temp("csv");
    let garbage = temp("mf4");
    fs::write(&garbage, b"this is not an MDF file").unwrap();
    let output = cli(&["convert", garbage.to_str().unwrap(), csv.to_str().unwrap()]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("MDF4 offset"),
        "{}",
        stderr(&output)
    );
    assert!(!csv.exists());

    let source = temp("asc");
    fs::write(
        &source,
        "date x\nbase hex  timestamps absolute\n0.5 1 123 Rx d 2 AA BB\n0.6 1 124 Rx d 1 AA\n",
    )
    .unwrap();
    let good = temp("mf4");
    assert!(
        cli(&["convert", source.to_str().unwrap(), good.to_str().unwrap()])
            .status
            .success()
    );
    let bytes = fs::read(&good).unwrap();

    let truncated = temp("mf4");
    fs::write(&truncated, &bytes[..bytes.len() - 10]).unwrap();
    let output = cli(&[
        "convert",
        truncated.to_str().unwrap(),
        csv.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("truncated"), "{}", stderr(&output));
    assert!(!csv.exists(), "partial output is removed");

    // A file that was never finalized (as after a crashed writer).
    let mut unfinalized = bytes.clone();
    unfinalized[60] = 3;
    let unfinalized_path = temp("mf4");
    fs::write(&unfinalized_path, &unfinalized).unwrap();
    let output = cli(&[
        "convert",
        unfinalized_path.to_str().unwrap(),
        csv.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("not finalized"),
        "{}",
        stderr(&output)
    );
    assert!(!csv.exists());

    // Existing outputs and the input itself are never overwritten.
    let output = cli(&["convert", good.to_str().unwrap(), good.to_str().unwrap()]);
    assert!(!output.status.success());
    assert_eq!(fs::read(&good).unwrap(), bytes);
    for path in [garbage, source, good, truncated, unfinalized_path] {
        let _ = fs::remove_file(path);
    }
}
