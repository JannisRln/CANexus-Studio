//! Conservative, non-destructive salvage of CANexus-native unfinalized MDF4.
//!
//! Only the exact single-DT CAN bus-logging header produced by the sibling
//! writer is supported. Foreign or already finalized files are not repaired.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    build_head, invalid_input, le_u16, le_u32, le_u64, Head, Mdf4TimeEncoding, BLOCK_HEADER,
    CG_CYCLES_FIELD, CG_NEXT_FIELD, DATA_RECORD_BYTES, ID_EXTENDED, REMOTE_RECORD_BYTES, RID_DATA,
    RID_REMOTE, UNFIN_FLAGS_OFFSET, UNFIN_PENDING,
};
use crate::can::{payload_len_from_dlc, CanFormat};

const IO_BYTES: usize = 64 * 1024;

/// End condition of the consecutive structurally valid record prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryEnd {
    /// EOF on a complete record boundary. Original finalization is still absent.
    EndOfFile,
    /// EOF inside a record.
    Truncated,
    /// Unknown record ID or invalid native record fields.
    InvalidRecord,
}

/// Offline salvage evidence, not proof of original measurement completeness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryReport {
    /// Master-channel representation used by the original file.
    pub time: Mdf4TimeEncoding,
    /// Number of complete data frames.
    pub data_frames: u64,
    /// Number of complete remote frames.
    pub remote_frames: u64,
    /// Byte offset immediately after the last validated record (or header).
    pub valid_bytes: u64,
    /// Reason scanning stopped.
    pub end: RecoveryEnd,
}

impl RecoveryReport {
    /// Total number of validated frames.
    #[must_use]
    pub const fn frames(self) -> u64 {
        self.data_frames + self.remote_frames
    }
}

/// Inspects a stopped native unfinalized file without modifying it.
///
/// The scan is streaming and cancellable between records. It rejects foreign
/// headers, including finalized MDF4 files, rather than guessing their layout.
pub fn inspect_file(path: &Path, cancel: &AtomicBool) -> io::Result<RecoveryReport> {
    check_cancel(cancel)?;
    let mut input = BufReader::with_capacity(IO_BYTES, open_regular(path)?);
    let (head, time) = read_header(&mut input)?;
    scan(&mut input, io::sink(), &head, time, cancel)
}

/// Salvages consecutive complete native records into an exclusive new MF4.
///
/// The source is never modified. The destination is published only after
/// reconstructing and syncing the header and valid record prefix. Errors or
/// cancellation may leave a sibling `.recovering` file, never a successful
/// final destination. A recovered MDF4 is finalized as a salvage artifact,
/// not an assertion that the original measurement completed.
///
/// Requires a hard-link-capable destination filesystem and an inactive source
/// under caller control. Directory-entry persistence after power loss and
/// concurrent external path replacement are not supported.
pub fn recover_file(
    source: &Path,
    destination: &Path,
    cancel: &AtomicBool,
) -> io::Result<RecoveryReport> {
    check_cancel(cancel)?;
    let mut input = BufReader::with_capacity(IO_BYTES, open_regular(source)?);
    let (head, time) = read_header(&mut input)?;
    let name = destination
        .file_name()
        .ok_or_else(|| invalid_input("missing recovery destination filename"))?;
    let mut pending_name = name.to_os_string();
    pending_name.push(".recovering");
    let pending = destination.with_file_name(pending_name);
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    check_cancel(cancel)?;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    let mut output = BufWriter::with_capacity(IO_BYTES, file);
    output.write_all(&head.bytes)?;
    let report = scan(&mut input, &mut output, &head, time, cancel)?;
    if report.frames() == 0 {
        return Err(invalid_input("no complete native MDF4 records to recover"));
    }
    check_cancel(cancel)?;
    finalize_header(&mut output, head, report)?;
    output.flush()?;
    output.get_ref().sync_all()?;
    drop(output);
    check_cancel(cancel)?;
    fs::hard_link(&pending, destination)?;
    let _ = fs::remove_file(pending);
    Ok(report)
}

fn open_regular(path: &Path) -> io::Result<File> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(invalid_input("expected regular MDF4 file"));
    }
    File::open(path)
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn bad_header() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "not a supported unfinalized CANexus MDF4 header",
    )
}

/// Match every byte except fields the writer may have started patching during
/// finish. The expected DT and CG offsets come from the writer, never from
/// untrusted file pointers. This also covers a crash partway through finish.
fn read_header(input: &mut impl Read) -> io::Result<(Head, Mdf4TimeEncoding)> {
    let float = build_head(Mdf4TimeEncoding::Float64Seconds);
    let integer = build_head(Mdf4TimeEncoding::Uint64Nanoseconds);
    debug_assert_eq!(float.bytes.len(), integer.bytes.len());
    let mut actual = vec![0; float.bytes.len()];
    input.read_exact(&mut actual)?;
    if le_u16(&actual, UNFIN_FLAGS_OFFSET as usize) != Some(UNFIN_PENDING) {
        return Err(bad_header());
    }
    for (head, time) in [
        (float, Mdf4TimeEncoding::Float64Seconds),
        (integer, Mdf4TimeEncoding::Uint64Nanoseconds),
    ] {
        let mut normalized = actual.clone();
        let next = (head.cg_data + CG_NEXT_FIELD) as usize;
        // The only link modified at finish is the data group's next CG.
        if le_u64(&actual, next) != Some(0) && le_u64(&actual, next) != Some(head.cg_remote) {
            continue;
        }
        for at in [
            head.dt_offset + 8,
            head.cg_data + CG_CYCLES_FIELD,
            head.cg_remote + CG_CYCLES_FIELD,
            head.cg_data + CG_NEXT_FIELD,
        ] {
            let at = at as usize;
            normalized[at..at + 8].copy_from_slice(&head.bytes[at..at + 8]);
        }
        if normalized == head.bytes {
            return Ok((head, time));
        }
    }
    Err(bad_header())
}

fn scan(
    input: &mut impl Read,
    mut output: impl Write,
    head: &Head,
    time: Mdf4TimeEncoding,
    cancel: &AtomicBool,
) -> io::Result<RecoveryReport> {
    let mut report = RecoveryReport {
        time,
        data_frames: 0,
        remote_frames: 0,
        valid_bytes: head.bytes.len() as u64,
        end: RecoveryEnd::EndOfFile,
    };
    let mut record = [0_u8; DATA_RECORD_BYTES + 1];
    loop {
        check_cancel(cancel)?;
        match input.read_exact(&mut record[..1]) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        let length = match record[0] {
            RID_DATA => DATA_RECORD_BYTES + 1,
            RID_REMOTE => REMOTE_RECORD_BYTES + 1,
            _ => {
                report.end = RecoveryEnd::InvalidRecord;
                break;
            }
        };
        match input.read_exact(&mut record[1..length]) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                report.end = RecoveryEnd::Truncated;
                break;
            }
            Err(error) => return Err(error),
        }
        if !valid_record(&record[..length], time) {
            report.end = RecoveryEnd::InvalidRecord;
            break;
        }
        let next = report
            .valid_bytes
            .checked_add(length as u64)
            .ok_or_else(|| io::Error::other("MDF4 recovery byte count overflow"))?;
        output.write_all(&record[..length])?;
        report.valid_bytes = next;
        if record[0] == RID_DATA {
            report.data_frames += 1;
        } else {
            report.remote_frames += 1;
        }
    }
    Ok(report)
}

fn valid_record(record: &[u8], time: Mdf4TimeEncoding) -> bool {
    if time == Mdf4TimeEncoding::Float64Seconds {
        let seconds = f64::from_le_bytes(record[1..9].try_into().expect("timestamp"));
        let ns = (seconds * 1e9).round();
        if !ns.is_finite() || seconds < 0.0 || ns >= 18_446_744_073_709_551_616.0 {
            return false;
        }
    }
    let body = &record[9..];
    let id = le_u32(body, 2).expect("native ID");
    let extended = id & ID_EXTENDED != 0;
    if le_u16(body, 0) == Some(0)
        || id & 0x6000_0000 != 0
        || (!extended && id > 0x7ff)
        || body[6] != u8::from(extended)
    {
        return false;
    }
    let dlc = body[7];
    if record[0] == RID_REMOTE {
        return dlc <= 8 && body[8] == dlc && body[9] <= 1;
    }
    let flags = &body[73..77];
    if flags.iter().any(|&value| value > 1) || (flags[1] == 0 && (flags[2] != 0 || flags[3] != 0)) {
        return false;
    }
    let format = if flags[1] == 0 {
        CanFormat::Classic
    } else {
        CanFormat::Fd
    };
    let length = body[8];
    payload_len_from_dlc(format, dlc) == Some(length)
        && body[9 + usize::from(length)..73]
            .iter()
            .all(|&byte| byte == 0)
}

fn finalize_header(
    output: &mut (impl Write + Seek),
    mut head: Head,
    report: RecoveryReport,
) -> io::Result<()> {
    let dt_length = report.valid_bytes - head.dt_offset;
    debug_assert!(dt_length >= BLOCK_HEADER as u64);
    for (at, value) in [
        (head.dt_offset + 8, dt_length),
        (head.cg_data + CG_CYCLES_FIELD, report.data_frames),
        (head.cg_remote + CG_CYCLES_FIELD, report.remote_frames),
        (
            head.cg_data + CG_NEXT_FIELD,
            if report.remote_frames == 0 {
                0
            } else {
                head.cg_remote
            },
        ),
    ] {
        let at = at as usize;
        head.bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    // Keep the unfinalized flag set while updating metadata; clear it last.
    output.seek(SeekFrom::Start(0))?;
    output.write_all(&head.bytes)?;
    output.flush()?;
    output.seek(SeekFrom::Start(UNFIN_FLAGS_OFFSET))?;
    output.write_all(&0_u16.to_le_bytes())?;
    output.seek(SeekFrom::End(0))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        path::PathBuf,
        process::{Child, Command, Stdio},
        sync::atomic::AtomicU64,
        thread,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{
        can::CanFrame,
        event::Observed,
        interchange::mdf4::{Mdf4Reader, Mdf4Writer, Mdf4WriterOptions},
        time::{ClockDomainId, TimestampResolution},
        virtual_can::{fixtures, VirtualCanAdapter},
        SourceId,
    };

    static CANCEL: AtomicBool = AtomicBool::new(false);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let path = std::env::temp_dir().join(format!(
                    "canexus-mdffix-{}-{}",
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

    fn events() -> Vec<Observed<CanFrame>> {
        let script = fixtures::mixed_classic_fd();
        let mut adapter = VirtualCanAdapter::new(
            SourceId::new(0),
            ClockDomainId::new(0),
            TimestampResolution::new(1_000, 1).unwrap(),
            &script,
        )
        .unwrap();
        adapter.start().unwrap();
        adapter.advance_to(25).unwrap();
        (0..script.len())
            .map(|_| adapter.next_due().unwrap().unwrap())
            .collect()
    }

    fn options(time: Mdf4TimeEncoding) -> Mdf4WriterOptions {
        Mdf4WriterOptions {
            time,
            buffer_bytes: 1,
            ..Mdf4WriterOptions::default()
        }
    }

    fn unfinished(time: Mdf4TimeEncoding, frames: &[Observed<CanFrame>]) -> Vec<u8> {
        let mut writer = Mdf4Writer::new(Cursor::new(Vec::new()), &options(time)).unwrap();
        for frame in frames {
            writer.write_frame(frame).unwrap();
        }
        writer.out.into_inner()
    }

    fn inspect_bytes(bytes: &[u8]) -> io::Result<RecoveryReport> {
        let mut input = Cursor::new(bytes);
        let (head, time) = read_header(&mut input)?;
        scan(&mut input, io::sink(), &head, time, &CANCEL)
    }

    #[test]
    fn all_record_truncation_boundaries_are_conservative() {
        let frames = events();
        for time in [
            Mdf4TimeEncoding::Float64Seconds,
            Mdf4TimeEncoding::Uint64Nanoseconds,
        ] {
            let full = unfinished(time, &frames);
            let header = build_head(time).bytes.len();
            assert!(inspect_bytes(&full[..header - 1]).is_err());
            let mut offsets = vec![header];
            for frame in &frames {
                let size = if frame.value.flags().remote {
                    REMOTE_RECORD_BYTES + 1
                } else {
                    DATA_RECORD_BYTES + 1
                };
                offsets.push(offsets.last().unwrap() + size);
            }
            assert_eq!(offsets.last().copied(), Some(full.len()));
            for cut in header..=full.len() {
                let count = offsets.partition_point(|&offset| offset <= cut) - 1;
                let report = inspect_bytes(&full[..cut]).unwrap();
                assert_eq!(report.frames(), count as u64, "{time:?}, cut {cut}");
                assert_eq!(report.valid_bytes, offsets[count] as u64);
                assert_eq!(report.time, time);
                assert_eq!(
                    report.end,
                    if cut == offsets[count] {
                        RecoveryEnd::EndOfFile
                    } else {
                        RecoveryEnd::Truncated
                    }
                );
            }
        }
    }

    #[test]
    fn validates_native_header_and_stops_before_malformed_records() {
        let time = Mdf4TimeEncoding::Float64Seconds;
        let head = build_head(time);
        let full = unfinished(time, &events());
        let header = head.bytes.len();
        let second = header + DATA_RECORD_BYTES + 1;
        for (offset, value) in [
            (second, 3),          // unknown record id
            (second + 9, 0),      // bus channel 0 (fixture channel 1 -> use both bytes)
            (second + 15, 2),     // invalid IDE
            (second + 16, 16),    // invalid DLC
            (second + 9 + 74, 2), // invalid FD flag
            (second + 9 + 75, 2), // invalid BRS
        ] {
            let mut damaged = full.clone();
            damaged[offset] = value;
            let report = inspect_bytes(&damaged).unwrap();
            assert_eq!(report.end, RecoveryEnd::InvalidRecord, "offset {offset}");
            assert_eq!(report.frames(), 1);
            assert_eq!(report.valid_bytes, second as u64);
        }
        let mut damaged = full.clone();
        damaged[second + 1..second + 9].copy_from_slice(&f64::NAN.to_le_bytes());
        assert_eq!(inspect_bytes(&damaged).unwrap().frames(), 1);
        let mut foreign = full.clone();
        foreign[16] = b'X';
        assert_eq!(
            inspect_bytes(&foreign).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut finalized = full.clone();
        finalized[60..62].copy_from_slice(&0_u16.to_le_bytes());
        assert_eq!(
            inspect_bytes(&finalized).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let mut stale = full;
        for at in [
            head.dt_offset + 8,
            head.cg_data + CG_CYCLES_FIELD,
            head.cg_remote + CG_CYCLES_FIELD,
        ] {
            stale[at as usize..at as usize + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        }
        assert_eq!(inspect_bytes(&stale).unwrap().frames(), 4);
    }

    #[test]
    fn real_unfinished_file_is_recovered_without_overwriting_or_reencoding() {
        let temp = TempDir::new();
        let frames = events();
        for (index, time) in [
            Mdf4TimeEncoding::Float64Seconds,
            Mdf4TimeEncoding::Uint64Nanoseconds,
        ]
        .into_iter()
        .enumerate()
        {
            let input = temp.0.join(format!("input-{index}.mf4"));
            let destination = temp.0.join(format!("recovered-{index}.mf4"));
            let mut writer =
                Mdf4Writer::new(File::create(&input).unwrap(), &options(time)).unwrap();
            for frame in &frames {
                writer.write_frame(frame).unwrap();
            }
            drop(writer); // No finish: actual unfinalized native file.
            let mut original = fs::read(&input).unwrap();
            original.truncate(original.len() - 3);
            fs::write(&input, &original).unwrap();
            assert!(Mdf4Reader::new(File::open(&input).unwrap()).is_err());
            let inspected = inspect_file(&input, &CANCEL).unwrap();
            assert_eq!(inspected.frames(), 3);
            let report = recover_file(&input, &destination, &CANCEL).unwrap();
            assert_eq!(report, inspected);
            assert_eq!(report.end, RecoveryEnd::Truncated);
            assert_eq!(fs::read(&input).unwrap(), original);
            let header = build_head(time).bytes.len();
            let recovered = fs::read(&destination).unwrap();
            assert_eq!(recovered.len() as u64, report.valid_bytes);
            assert_eq!(&recovered[header..], &original[header..recovered.len()]);
            let mut reader = Mdf4Reader::new(Cursor::new(recovered.clone())).unwrap();
            for expected in &frames[..3] {
                let frame = reader.next_frame().unwrap().unwrap();
                assert_eq!(frame.channel, expected.channel);
                assert_eq!(frame.direction, expected.direction);
                assert_eq!(frame.value, expected.value);
                assert_eq!(
                    frame.timestamp.elapsed_ns(),
                    expected.timestamp.elapsed_ns()
                );
            }
            assert!(reader.next_frame().unwrap().is_none());
            assert_eq!(
                recover_file(&input, &destination, &CANCEL)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(fs::read(destination).unwrap(), recovered);
        }
    }

    #[test]
    fn data_only_salvage_unlinks_remote_group_and_cancels_safely() {
        let temp = TempDir::new();
        let input = temp.0.join("data.mf4");
        let output = temp.0.join("recovered.mf4");
        let frames: Vec<_> = events()
            .into_iter()
            .filter(|frame| !frame.value.flags().remote)
            .collect();
        fs::write(
            &input,
            unfinished(Mdf4TimeEncoding::Float64Seconds, &frames),
        )
        .unwrap();
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            recover_file(&input, &output, &cancelled)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!output.exists());
        assert!(!temp.0.join("recovered.mf4.recovering").exists());
        let report = recover_file(&input, &output, &CANCEL).unwrap();
        assert_eq!(report.frames(), frames.len() as u64);
        assert_eq!(report.remote_frames, 0);
        assert_eq!(report.end, RecoveryEnd::EndOfFile);
        let mut reader = Mdf4Reader::new(File::open(output).unwrap()).unwrap();
        while reader.next_frame().unwrap().is_some() {}
        assert_eq!(reader.stats().channel_groups, 1);
        assert_eq!(reader.stats().frames, frames.len() as u64);
    }

    #[test]
    fn no_complete_records_or_existing_pending_destination_are_not_published() {
        let temp = TempDir::new();
        let input = temp.0.join("empty.mf4");
        let output = temp.0.join("empty-recovered.mf4");
        fs::write(&input, unfinished(Mdf4TimeEncoding::Float64Seconds, &[])).unwrap();
        assert_eq!(inspect_file(&input, &CANCEL).unwrap().frames(), 0);
        assert!(recover_file(&input, &output, &CANCEL).is_err());
        assert!(!output.exists());

        let valid = temp.0.join("valid.mf4");
        fs::write(
            &valid,
            unfinished(Mdf4TimeEncoding::Float64Seconds, &events()),
        )
        .unwrap();
        let output = temp.0.join("blocked.mf4");
        let pending = temp.0.join("blocked.mf4.recovering");
        fs::write(&pending, b"preserve").unwrap();
        assert_eq!(
            recover_file(&valid, &output, &CANCEL).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(!output.exists());
        assert_eq!(fs::read(pending).unwrap(), b"preserve");
        assert_eq!(
            recover_file(&valid, &valid, &CANCEL).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    const CHILD_PATH: &str = "CANEXUS_MDF4_RECOVERY_CHILD";

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "child process fixture invoked by killed_mdf4_writer"]
    fn unfinished_mdf4_child_fixture() {
        let Some(directory) = std::env::var_os(CHILD_PATH).map(PathBuf::from) else {
            return;
        };
        let mut writer = Mdf4Writer::new(
            File::create(directory.join("active.mf4")).unwrap(),
            &options(Mdf4TimeEncoding::Uint64Nanoseconds),
        )
        .unwrap();
        for frame in events() {
            writer.write_frame(&frame).unwrap();
        }
        // The writer is deliberately not finalized. Records have reached
        // the OS because its buffer threshold is one byte.
        fs::write(directory.join("ready"), b"ready").unwrap();
        loop {
            assert_eq!(writer.frames_written(), 4);
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn killed_mdf4_writer_retains_recoverable_native_records() {
        let temp = TempDir::new();
        let mut child = ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "interchange::mdf4::recovery::tests::unfinished_mdf4_child_fixture",
                    "--ignored",
                    "--nocapture",
                ])
                .env(CHILD_PATH, &temp.0)
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let started = Instant::now();
        while !temp.0.join("ready").exists() {
            assert!(child.0.try_wait().unwrap().is_none());
            assert!(started.elapsed() < Duration::from_secs(10));
            thread::sleep(Duration::from_millis(10));
        }
        child.0.kill().unwrap();
        assert!(!child.0.wait().unwrap().success());
        let source = temp.0.join("active.mf4");
        let target = temp.0.join("salvaged.mf4");
        let original = fs::read(&source).unwrap();
        assert!(Mdf4Reader::new(Cursor::new(&original[..])).is_err());
        let report = recover_file(&source, &target, &CANCEL).unwrap();
        assert_eq!(report.frames(), 4);
        assert_eq!(report.end, RecoveryEnd::EndOfFile);
        assert_eq!(fs::read(source).unwrap(), original);
        let mut reader = Mdf4Reader::new(File::open(target).unwrap()).unwrap();
        for expected in events() {
            let actual = reader.next_frame().unwrap().unwrap();
            assert_eq!(actual.value, expected.value);
            assert_eq!(actual.channel, expected.channel);
            assert_eq!(actual.direction, expected.direction);
            assert_eq!(
                actual.timestamp.elapsed_ns(),
                expected.timestamp.elapsed_ns()
            );
        }
        assert!(reader.next_frame().unwrap().is_none());
    }

}
