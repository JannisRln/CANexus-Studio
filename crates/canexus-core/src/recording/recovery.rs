//! Offline inspection and non-destructive recovery of native CANexus PCAPNG.
//!
//! This is deliberately a reader for the dialect emitted by our current CAN
//! writer, not a general PCAPNG importer. All counters and offsets are u64;
//! scanning retains no packet list or disk-sized index.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

const BLOCK_BYTES: usize = 512;
const IO_BYTES: usize = 64 * 1024;
const MAX_INTERFACES: u32 = 4096;
const MAX_MARKER_BYTES: usize = 256;

/// Why the structural scan stopped at the reported valid prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScanEnd {
    /// All available bytes form complete supported blocks.
    /// This does not imply a successful recording or durable finalization.
    EndOfFile,
    /// EOF occurred inside a block header, body or trailer.
    Truncated,
    /// A block had inconsistent lengths, fields, options or ordering.
    InvalidBlock,
    /// A format, version or block size outside the native writer dialect.
    Unsupported,
}

/// Summary of a single file's longest consecutive structurally valid prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScanReport {
    /// Bytes in complete validated blocks, including the section and interfaces.
    pub valid_bytes: u64,
    /// Number of complete CAN/CAN FD packet blocks.
    pub packets: u64,
    /// Number of validated interface descriptions.
    pub interfaces: u32,
    /// Why the scan stopped. A damaged block is never counted.
    pub end: ScanEnd,
}

impl ScanReport {
    /// True if the prefix contains a section and at least one valid interface.
    #[must_use]
    pub const fn readable(self) -> bool {
        self.interfaces != 0
    }

    /// True if all available bytes were structurally valid and readable.
    /// This is distinct from a committed or lossless recording.
    #[must_use]
    pub const fn clean_eof(self) -> bool {
        self.readable() && matches!(self.end, ScanEnd::EndOfFile)
    }
}

/// Read-only inspection of a native writer output. The caller must fence any
/// writer first. Cancellation is checked between blocks; it cannot interrupt
/// an already blocked filesystem operation.
pub fn inspect_file(path: &Path, cancel: &AtomicBool) -> io::Result<ScanReport> {
    check_cancel(cancel)?;
    let source = open_regular(path)?;
    scan(
        BufReader::with_capacity(IO_BYTES, source),
        io::sink(),
        cancel,
    )
}

/// Copies only the validated prefix of an inactive file to a new destination.
/// The original is never modified. The destination and its temporary sibling
/// must not already exist. On failure a `.recovering` file may remain, but the
/// final name is published only after sync and successful no-replace linking.
/// A recovered file is a salvage artifact, never a new run-completion marker.
///
/// Requires same-directory hard-link support. File sync does not guarantee
/// power-loss durability of directory entries. Do not recover into an active
/// recording directory or allow concurrent mutation of the input.
pub fn recover_file(
    source: &Path,
    destination: &Path,
    cancel: &AtomicBool,
) -> io::Result<ScanReport> {
    check_cancel(cancel)?;
    let source = open_regular(source)?;
    let name = destination.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "missing destination filename")
    })?;
    if name.to_str().is_some_and(|name| {
        segment_name(name).is_some()
            || matches!(name, "recording.complete" | "recording.complete.partial")
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "recovery destination must not use a reserved recording name",
        ));
    }
    let mut pending_name = name.to_os_string();
    pending_name.push(".recovering");
    let pending = destination.with_file_name(pending_name);
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    let mut output = BufWriter::with_capacity(IO_BYTES, file);
    let report = scan(
        BufReader::with_capacity(IO_BYTES, source),
        &mut output,
        cancel,
    )?;
    if !report.readable() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no readable native PCAPNG prefix",
        ));
    }
    check_cancel(cancel)?;
    output.flush()?;
    output.get_ref().sync_all()?;
    drop(output);
    check_cancel(cancel)?;
    fs::hard_link(&pending, destination)?;
    let _ = fs::remove_file(pending);
    Ok(report)
}

fn open_regular(path: &Path) -> io::Result<File> {
    // Reject links and special files. Caller-owned offline paths are required;
    // this check is not a security sandbox against concurrent replacement.
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected regular file",
        ));
    }
    File::open(path)
}

fn check_cancel(cancel: &AtomicBool) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "recording scan cancelled",
        ));
    }
    Ok(())
}

fn read_up_to(input: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut offset = 0;
    while offset < buffer.len() {
        match input.read(&mut buffer[offset..]) {
            Ok(0) => break,
            Ok(count) => offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    Ok(offset)
}

fn scan(
    mut input: impl Read,
    mut output: impl Write,
    cancel: &AtomicBool,
) -> io::Result<ScanReport> {
    let mut report = ScanReport {
        valid_bytes: 0,
        packets: 0,
        interfaces: 0,
        end: ScanEnd::EndOfFile,
    };
    let mut block = [0_u8; BLOCK_BYTES];
    loop {
        check_cancel(cancel)?;
        let header = read_up_to(&mut input, &mut block[..8])?;
        if header == 0 {
            break;
        }
        if header < 8 {
            report.end = ScanEnd::Truncated;
            break;
        }
        let kind = le32(&block);
        // The native dialect must begin with a section header. Its length
        // is little-endian and bounded by the native block capacity.
        if report.valid_bytes == 0 && kind != 0x0a0d_0d0a {
            report.end = ScanEnd::Unsupported;
            break;
        }
        let length = le32(&block[4..]) as usize;
        if length < 12 || !length.is_multiple_of(4) {
            report.end = ScanEnd::InvalidBlock;
            break;
        }
        if length > block.len() {
            report.end = ScanEnd::Unsupported;
            break;
        }
        if read_up_to(&mut input, &mut block[8..length])? != length - 8 {
            report.end = ScanEnd::Truncated;
            break;
        }
        if le32(&block[length - 4..length]) as usize != length {
            report.end = ScanEnd::InvalidBlock;
            break;
        }
        let body = &block[8..length - 4];
        let verdict = match kind {
            0x0a0d_0d0a if report.valid_bytes == 0 => validate_section(body),
            1 if report.valid_bytes != 0
                && report.packets == 0
                && report.interfaces < MAX_INTERFACES =>
            {
                if valid_interface(body) {
                    report.interfaces += 1;
                    Ok(())
                } else {
                    Err(ScanEnd::InvalidBlock)
                }
            }
            6 if report.interfaces != 0 => {
                if valid_packet(body, report.interfaces) {
                    report.packets = checked_add(report.packets, 1)?;
                    Ok(())
                } else {
                    Err(ScanEnd::InvalidBlock)
                }
            }
            1 | 6 => Err(ScanEnd::InvalidBlock),
            _ => Err(ScanEnd::Unsupported),
        };
        if let Err(end) = verdict {
            report.end = end;
            break;
        }
        output.write_all(&block[..length])?;
        report.valid_bytes = checked_add(report.valid_bytes, length as u64)?;
    }
    Ok(report)
}

fn checked_add(left: u64, right: u64) -> io::Result<u64> {
    left.checked_add(right)
        .ok_or_else(|| io::Error::other("recording counter overflow"))
}

fn le16(bytes: &[u8]) -> u16 {
    u16::from_le_bytes(bytes[..2].try_into().expect("validated field length"))
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().expect("validated field length"))
}

fn validate_section(body: &[u8]) -> Result<(), ScanEnd> {
    if body.len() != 16
        || le32(body) != 0x1a2b_3c4d
        || le16(&body[4..]) != 1
        || le16(&body[6..]) != 0
        || body[8..] != [0xff; 8]
    {
        return Err(ScanEnd::Unsupported);
    }
    Ok(())
}

fn option<'a>(input: &mut &'a [u8], code: u16) -> Option<&'a [u8]> {
    if input.len() < 4 || le16(input) != code {
        return None;
    }
    let len = usize::from(le16(&input[2..]));
    let padded = len.next_multiple_of(4);
    let data = input.get(4..4 + padded)?;
    if data[len..].iter().any(|&byte| byte != 0) {
        return None;
    }
    *input = &input[4 + padded..];
    Some(&data[..len])
}

fn end_options(input: &[u8]) -> bool {
    input == [0; 4]
}

fn valid_interface(body: &[u8]) -> bool {
    if body.len() < 8 || le16(body) != 227 || le16(&body[2..]) != 0 || le32(&body[4..]) != 72 {
        return false;
    }
    let mut options = &body[8..];
    let Some(name) = option(&mut options, 2).and_then(|bytes| std::str::from_utf8(bytes).ok())
    else {
        return false;
    };
    let Some((source, channel)) = name
        .strip_prefix("source-")
        .and_then(|name| name.split_once("/channel-"))
    else {
        return false;
    };
    source.parse::<u64>().is_ok()
        && channel.parse::<u32>().is_ok()
        && option(&mut options, 9) == Some(&[9])
        && end_options(options)
}

fn valid_packet(body: &[u8], interfaces: u32) -> bool {
    if body.len() < 20 || le32(body) >= interfaces {
        return false;
    }
    let size = le32(&body[12..]) as usize;
    if !matches!(size, 16 | 72) || le32(&body[16..]) as usize != size {
        return false;
    }
    let Some(packet) = body.get(20..20 + size) else {
        return false;
    };
    let id = u32::from_be_bytes(packet[..4].try_into().expect("CAN ID"));
    let extended = id & 0x8000_0000 != 0;
    let remote = id & 0x4000_0000 != 0;
    let len = usize::from(packet[4]);
    let flags = packet[5];
    if id & 0x2000_0000 != 0 || (!extended && id & 0x1fff_f800 != 0) || packet[6..8] != [0; 2] {
        return false;
    }
    if size == 16 {
        if len > 8 || flags != 0 {
            return false;
        }
    } else if remote
        || flags & !7 != 0
        || flags & 4 == 0
        || !matches!(len, 0..=8 | 12 | 16 | 20 | 24 | 32 | 48 | 64)
    {
        return false;
    }
    let data_len = if remote { 0 } else { len };
    if packet[8 + data_len..].iter().any(|&byte| byte != 0) {
        return false;
    }
    let mut options = &body[20 + size..];
    let direction = option(&mut options, 2);
    if !matches!(direction, Some([1 | 2, 0, 0, 0])) {
        return false;
    }
    let Some(comment) = option(&mut options, 1).and_then(|bytes| std::str::from_utf8(bytes).ok())
    else {
        return false;
    };
    valid_comment(comment) && end_options(options)
}

fn valid_comment(comment: &str) -> bool {
    let mut fields = comment.split_ascii_whitespace();
    if fields.next() != Some("canexus-v1") {
        return false;
    }
    for key in ["sequence=", "ticks=", "domain="] {
        if fields
            .next()
            .and_then(|value| value.strip_prefix(key))
            .and_then(|value| value.parse::<u64>().ok())
            .is_none()
        {
            return false;
        }
    }
    let Some((numerator, denominator)) = fields
        .next()
        .and_then(|value| value.strip_prefix("tick_ns="))
        .and_then(|value| value.split_once('/'))
    else {
        return false;
    };
    numerator.parse::<u64>().is_ok_and(|value| value != 0)
        && denominator.parse::<u64>().is_ok_and(|value| value != 0)
        && matches!(
            fields.next(),
            Some("origin=Hardware" | "origin=Host" | "origin=Synthetic" | "origin=Imported")
        )
        && matches!(
            fields.next(),
            Some("quality=Uncorrelated" | "quality=Estimated" | "quality=Synchronized")
        )
        && fields.next().is_none()
}

/// Counts persisted in the rolling recorder's version-one completion marker.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompletionCounts {
    /// Number of sealed segment files.
    pub segments: u64,
    /// Number of selected observations expected in those files.
    pub recorded: u64,
    /// Number of intentionally excluded input observations, not derivable
    /// from recorded packets.
    pub filtered: u64,
    /// Combined length of sealed segment files, including headers.
    pub bytes: u64,
    /// Number of typed bus events in the companion, if present.
    pub bus_events: Option<u64>,
}

/// Status of a directory created by the rolling recorder.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunState {
    /// The completion marker is absent. Existing segments may be salvageable.
    Incomplete,
    /// A version-one marker matches the contiguous, structurally valid sealed
    /// segment inventory and no pending segment exists.
    /// Not a checksum, proof of no loss, or power-loss durability guarantee.
    Committed,
    /// A marker was present but could not be reconciled with the directory.
    Inconsistent,
}

/// Constant-size recovery inventory. No path list grows with segment count.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RunReport {
    /// Completion state, conservative in the presence of unexpected entries.
    pub state: RunState,
    /// Parsed final marker, if valid; its filtered count is not verified.
    pub marker: Option<CompletionCounts>,
    /// Canonically named final segment files.
    pub sealed_segments: u64,
    /// Highest canonical final segment index (zero if there are no segments).
    pub highest_sealed_index: u64,
    /// Number of missing final indices through the highest observed index.
    pub missing_sealed_segments: u64,
    /// Structurally valid packet prefixes in final files, including damaged ones.
    pub sealed_packets: u64,
    /// Total structurally valid prefix bytes in final files.
    pub sealed_valid_bytes: u64,
    /// Sealed files with malformed data, no packets, or incomplete headers.
    pub damaged_segments: u64,
    /// Pending segment artifacts (not counted as sealed).
    pub pending_segments: u64,
    /// Structurally valid packet prefixes in pending files.
    /// May include duplicates of sealed files after interrupted hard-link cleanup.
    pub pending_packets: u64,
    /// Bytes in valid pending prefixes (not part of the sealed total).
    pub pending_valid_bytes: u64,
    /// Pending files with a damaged tail or no readable header.
    pub damaged_pending_segments: u64,
    /// Unexpected entries, including non-regular files.
    pub unexpected_entries: u64,
    /// Whether a pending marker artifact exists.
    pub pending_marker: bool,
}

/// Scans an inactive rolling recording directory in one pass. Each native
/// segment is inspected independently; no sorting, whole-file loading or
/// per-segment allocation is retained. Non-native entries are not traversed.
/// A missing marker is never repaired or inferred from file names.
pub fn inspect_run(directory: &Path, cancel: &AtomicBool) -> io::Result<RunReport> {
    check_cancel(cancel)?;
    if !fs::symlink_metadata(directory)?.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected recording directory",
        ));
    }
    let mut report = RunReport {
        state: RunState::Incomplete,
        marker: None,
        sealed_segments: 0,
        highest_sealed_index: 0,
        missing_sealed_segments: 0,
        sealed_packets: 0,
        sealed_valid_bytes: 0,
        damaged_segments: 0,
        pending_segments: 0,
        pending_packets: 0,
        pending_valid_bytes: 0,
        damaged_pending_segments: 0,
        unexpected_entries: 0,
        pending_marker: false,
    };
    let mut marker_present = false;
    let mut pending_counts = None;
    for entry in fs::read_dir(directory)? {
        check_cancel(cancel)?;
        let entry = entry?;
        let name = entry.file_name();
        let kind = entry.file_type()?;
        let Some(name) = name.to_str() else {
            report.unexpected_entries = checked_add(report.unexpected_entries, 1)?;
            continue;
        };
        if matches!(
            name,
            super::bus_events::NAME
                | super::bus_events::PENDING
                | crate::measurement::xcp_replay::CONTEXT_FILE
        ) && kind.is_file()
        {
            continue;
        }
        if name == "recording.complete" {
            marker_present = true;
            if kind.is_file() {
                report.marker = read_marker(&entry.path())?;
            }
            continue;
        }
        if name == "recording.complete.partial" && kind.is_file() {
            report.pending_marker = true;
            pending_counts = read_marker(&entry.path())?;
            continue;
        }
        let Some((index, pending)) = segment_name(name).filter(|_| kind.is_file()) else {
            report.unexpected_entries = checked_add(report.unexpected_entries, 1)?;
            continue;
        };
        let file = inspect_file(&entry.path(), cancel)?;
        if pending {
            report.pending_segments = checked_add(report.pending_segments, 1)?;
            report.pending_packets = checked_add(report.pending_packets, file.packets)?;
            report.pending_valid_bytes = checked_add(report.pending_valid_bytes, file.valid_bytes)?;
            if !file.clean_eof() {
                report.damaged_pending_segments = checked_add(report.damaged_pending_segments, 1)?;
            }
        } else {
            report.highest_sealed_index = report.highest_sealed_index.max(index);
            report.sealed_segments = checked_add(report.sealed_segments, 1)?;
            report.sealed_packets = checked_add(report.sealed_packets, file.packets)?;
            report.sealed_valid_bytes = checked_add(report.sealed_valid_bytes, file.valid_bytes)?;
            if !file.clean_eof() || file.packets == 0 {
                report.damaged_segments = checked_add(report.damaged_segments, 1)?;
            }
        }
    }
    check_cancel(cancel)?;
    report.missing_sealed_segments = report
        .highest_sealed_index
        .saturating_sub(report.sealed_segments);
    if marker_present {
        let bus_events = super::bus_events::inspect_companion_count(directory, cancel).ok();
        check_cancel(cancel)?;
        let matches = report.marker.is_some_and(|marker| {
            marker.segments == report.sealed_segments
                && marker.recorded == report.sealed_packets
                && marker.bytes == report.sealed_valid_bytes
                && marker.recorded.checked_add(marker.filtered).is_some()
                && report.missing_sealed_segments == 0
                && (!report.pending_marker || pending_counts == Some(marker))
                && report.damaged_segments == 0
                && report.pending_segments == 0
                && report.unexpected_entries == 0
                && bus_events == Some(marker.bus_events)
        });
        report.state = if matches {
            RunState::Committed
        } else {
            RunState::Inconsistent
        };
    }
    Ok(report)
}

fn segment_name(name: &str) -> Option<(u64, bool)> {
    let name = name.strip_prefix("segment-")?;
    let (digits, pending) = if let Some(digits) = name.strip_suffix(".pcapng.partial") {
        (digits, true)
    } else {
        (name.strip_suffix(".pcapng")?, false)
    };
    if digits.len() != 20 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index = digits.parse::<u64>().ok()?;
    (index != 0).then_some((index, pending))
}

fn read_marker(path: &Path) -> io::Result<Option<CompletionCounts>> {
    let mut bytes = [0_u8; MAX_MARKER_BYTES + 1];
    let count = read_up_to(&mut open_regular(path)?, &mut bytes)?;
    if count > MAX_MARKER_BYTES {
        return Ok(None);
    }
    let Ok(text) = std::str::from_utf8(&bytes[..count]) else {
        return Ok(None);
    };
    Ok(parse_marker(text))
}

fn parse_marker(text: &str) -> Option<CompletionCounts> {
    let mut lines = text.strip_suffix('\n')?.split('\n');
    let has_bus_events = match lines.next()? {
        "canexus-recording-v1" => false,
        "canexus-recording-v2" => true,
        _ => return None,
    };
    let mut read = |key| -> Option<u64> {
        let value = lines.next()?.strip_prefix(key)?;
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    };
    let counts = CompletionCounts {
        segments: read("segments=")?,
        recorded: read("recorded=")?,
        filtered: read("filtered=")?,
        bytes: read("bytes=")?,
        bus_events: if has_bus_events {
            Some(read("bus_events=")?)
        } else {
            None
        },
    };
    lines.next().is_none().then_some(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const SECTION: [u8; 28] = [
        0x0a, 0x0d, 0x0d, 0x0a, 28, 0, 0, 0, 0x4d, 0x3c, 0x2b, 0x1a, 1, 0, 0, 0, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0xff, 0xff, 28, 0, 0, 0,
    ];

    struct ReadFault {
        prefix: Cursor<&'static [u8]>,
        kind: io::ErrorKind,
    }

    impl Read for ReadFault {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.prefix.read(buffer)?;
            if count == 0 {
                Err(self.kind.into())
            } else {
                Ok(count)
            }
        }
    }

    #[test]
    fn read_failure_is_not_misclassified_as_truncated_eof() {
        let input = ReadFault {
            prefix: Cursor::new(&SECTION[..13]),
            kind: io::ErrorKind::PermissionDenied,
        };
        let mut output = Vec::new();
        let error = scan(input, &mut output, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(output.is_empty());
    }

    struct WriteFault;

    impl Write for WriteFault {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::StorageFull.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn salvage_write_failure_is_not_reported_as_success() {
        let error = scan(Cursor::new(SECTION), WriteFault, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    }

    struct CancellingReader<'a> {
        input: Cursor<[u8; 28]>,
        cancel: &'a AtomicBool,
    }

    impl Read for CancellingReader<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.input.read(buffer)?;
            if self.input.position() == 28 {
                self.cancel.store(true, Ordering::Relaxed);
            }
            Ok(count)
        }
    }

    #[test]
    fn mid_scan_cancellation_is_observed_before_next_block() {
        let cancel = AtomicBool::new(false);
        let mut output = Vec::new();
        let error = scan(
            CancellingReader {
                input: Cursor::new(SECTION),
                cancel: &cancel,
            },
            &mut output,
            &cancel,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(output, SECTION);
    }
}
