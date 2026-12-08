//! Vector BLF (Binary Logging Format) writer and streaming reader for CAN and
//! CAN FD frames.
//!
//! BLF is a proprietary format without an open specification. The subset
//! below follows publicly visible layouts (for example the open-source
//! `python-can` and `vector_blf` projects); the code is written independently.
//! No claim is made that every Vector tool version accepts every file.
//!
//! # File structure
//!
//! * A `LOGG` file header (at least 72 bytes, 144 written) carrying
//!   statistics: file size, uncompressed size, object count and two
//!   `SYSTEMTIME` values (start and stop).
//! * A sequence of `LOBJ` objects with a 16-byte base header (signature,
//!   header size, header version, object size, object type). The file body
//!   consists of `LOG_CONTAINER` objects (type 10) whose payload is a zlib
//!   stream (method 2) or stored data (method 0). The concatenated container
//!   payloads form one object stream; **objects may span container
//!   boundaries**. Every object (including containers) is followed by
//!   `object_size % 4` zero padding bytes, as written by Vector tools and the
//!   open-source implementations; the padding is not part of the object size.
//! * Object header version 1 adds flags (timestamp unit: 1 = 10 us, 2 = 1 ns),
//!   client index, object version and a 64-bit timestamp; version 2 adds a
//!   timestamp status and an original timestamp (read only).
//!
//! # Object types
//!
//! Read: `CAN_MESSAGE` (1), `CAN_MESSAGE2` (86), `CAN_FD_MESSAGE` (100) and
//! `CAN_FD_MESSAGE_64` (101). All other objects (error frames such as
//! `CAN_ERROR_EXT` 73, markers, LIN, statistics, ...) are skipped, counted and
//! reported with a bounded diagnostics list, like ASC. Written: classic
//! frames as `CAN_MESSAGE2` and FD frames as `CAN_FD_MESSAGE_64`, both with
//! nanosecond timestamps.
//!
//! # Mapping and limits
//!
//! * Channels are 1-based in the file ([`super::interchange_channel`]); the
//!   `CAN_FD_MESSAGE_64` channel field is one byte, so FD frames on channels
//!   above 255 cannot be written (an error, not truncation). Channel 0 is an
//!   error on import.
//! * Identifier bit 31 marks a 29-bit identifier. Direction is the Tx flag
//!   (bit 0 of the message flags; any non-zero direction byte in type 101).
//!   Remote frames use flag `0x80` (type 101: `0x10`). FD uses EDL, BRS and
//!   ESI. Classic DLC 9 to 15 and FD remote frames are not representable in
//!   the model: they are skipped with a recorded reason. BRS/ESI bits on a
//!   frame without EDL are ignored.
//! * Imported timestamps are nanosecond ticks relative to the file's
//!   measurement start (the `SYSTEMTIME` values are exposed through
//!   [`BlfReader::header`] but not added), clock domain 0,
//!   [`TimestampOrigin::Imported`] and [`TimestampQuality::Uncorrelated`].
//!   10 us files are converted exactly (`ticks * 10_000`).
//! * The typed model carries no frame length in bits, CRC, bit-timing or error
//!   information; these fields are written as zero and ignored on read. The
//!   writer does not claim a wall-clock time: start/stop `SYSTEMTIME` are zero
//!   unless supplied in [`BlfWriterOptions`].
//!
//! # Bounded reading
//!
//! Memory is bounded by `max_container_bytes` (default 16 MiB uncompressed)
//! plus one partial object (`max_object_bytes`, default 1 MiB). Larger
//! declarations fail with a typed [`BlfError`] carrying the file offset of
//! the structure concerned. Truncated files, corrupt zlib streams, unknown
//! compression methods, bad signatures and malformed frames are errors; none
//! panics.

use std::{
    borrow::Cow,
    io::{self, Read, Seek, SeekFrom, Write},
};

use super::{channel_from_interchange, interchange_channel, TimeBase, TimeOrigin};
use crate::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

/// Object type of a `CAN_MESSAGE`.
pub const OBJ_CAN_MESSAGE: u32 = 1;
/// Object type of a `LOG_CONTAINER`.
pub const OBJ_LOG_CONTAINER: u32 = 10;
/// Object type of a `CAN_ERROR_EXT` (skipped on read).
pub const OBJ_CAN_ERROR_EXT: u32 = 73;
/// Object type of a `CAN_MESSAGE2`.
pub const OBJ_CAN_MESSAGE2: u32 = 86;
/// Object type of a `CAN_FD_MESSAGE`.
pub const OBJ_CAN_FD_MESSAGE: u32 = 100;
/// Object type of a `CAN_FD_MESSAGE_64`.
pub const OBJ_CAN_FD_MESSAGE_64: u32 = 101;

/// Default uncompressed size of written containers (128 KiB).
pub const DEFAULT_CONTAINER_BYTES: usize = 128 * 1024;
/// Default and maximum accepted object size when reading (1 MiB).
pub const DEFAULT_MAX_OBJECT_BYTES: usize = 1024 * 1024;
/// Default and maximum accepted uncompressed container size (16 MiB).
pub const DEFAULT_MAX_CONTAINER_BYTES: usize = 16 * 1024 * 1024;
/// Default number of skipped-object diagnostics retained.
pub const DEFAULT_MAX_DIAGNOSTICS: usize = 64;

const FILE_HEADER_BYTES: usize = 144;
/// Size of the fixed part of the file header that is interpreted.
const FILE_HEADER_FIXED: usize = 72;
const MAX_FILE_HEADER_BYTES: usize = 4096;
const BASE_HEADER: usize = 16;
const V1_HEADER: usize = 32;
const V2_HEADER: usize = 40;
const CONTAINER_HEADER: usize = 32;
const METHOD_STORED: u16 = 0;
const METHOD_ZLIB: u16 = 2;
const ID_EXTENDED: u32 = 0x8000_0000;
const FLAG_TX: u8 = 0x01;
const FLAG_REMOTE: u8 = 0x80;
const FD_EDL: u8 = 0x01;
const FD_BRS: u8 = 0x02;
const FD_ESI: u8 = 0x04;
const FD64_REMOTE: u32 = 0x0010;
const FD64_EDL: u32 = 0x1000;
const FD64_BRS: u32 = 0x2000;
const FD64_ESI: u32 = 0x4000;
const UNIT_10US: u32 = 1;
const UNIT_1NS: u32 = 2;
const ZLIB_LEVEL: u8 = 6;

/// A Windows `SYSTEMTIME` as stored in the BLF file header.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BlfSystemTime {
    /// Year.
    pub year: u16,
    /// Month, 1 to 12.
    pub month: u16,
    /// Day of week, 0 = Sunday.
    pub day_of_week: u16,
    /// Day of month.
    pub day: u16,
    /// Hour.
    pub hour: u16,
    /// Minute.
    pub minute: u16,
    /// Second.
    pub second: u16,
    /// Millisecond.
    pub millisecond: u16,
}

impl BlfSystemTime {
    fn encode(self, out: &mut Vec<u8>) {
        for value in [
            self.year,
            self.month,
            self.day_of_week,
            self.day,
            self.hour,
            self.minute,
            self.second,
            self.millisecond,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }

    /// Nanoseconds since the Unix epoch, reading the fields as UTC.
    ///
    /// Vector tools store the measurement start in UTC. Returns `None` for the
    /// all-zero value of writers that do not know a wall-clock time and for
    /// impossible dates.
    #[must_use]
    pub fn unix_ns_utc(self) -> Option<i128> {
        super::civil_to_unix_ns(
            i32::from(self.year),
            u32::from(self.month),
            u32::from(self.day),
            u32::from(self.hour),
            u32::from(self.minute),
            u32::from(self.second),
            u32::from(self.millisecond),
        )
    }

    fn decode(bytes: &[u8]) -> Self {
        let field = |index: usize| le_u16(bytes, index * 2).unwrap_or(0);
        Self {
            year: field(0),
            month: field(1),
            day_of_week: field(2),
            day: field(3),
            hour: field(4),
            minute: field(5),
            second: field(6),
            millisecond: field(7),
        }
    }
}

/// Statistics stored in the BLF file header (as declared by the producer; not
/// validated against the actual content).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BlfFileHeader {
    /// Declared header size in bytes.
    pub header_size: u32,
    /// Application identifier byte.
    pub application_id: u8,
    /// Declared file size in bytes.
    pub file_size: u64,
    /// Declared uncompressed size in bytes.
    pub uncompressed_size: u64,
    /// Declared number of objects.
    pub object_count: u32,
    /// Measurement start.
    pub start: BlfSystemTime,
    /// Measurement stop.
    pub stop: BlfSystemTime,
}

fn le_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn le_u64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// Options for [`BlfWriter`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlfWriterOptions {
    /// Origin of the written timestamps.
    pub origin: TimeOrigin,
    /// Uncompressed size of each container (the last one may be smaller);
    /// must be within `1..=16 MiB`. Objects span container boundaries.
    pub container_bytes: usize,
    /// Compress containers with zlib (method 2); otherwise store them
    /// (method 0).
    pub compress: bool,
    /// `SYSTEMTIME` written as measurement start (zero when unknown).
    pub start: BlfSystemTime,
    /// `SYSTEMTIME` written as measurement stop (zero when unknown).
    pub stop: BlfSystemTime,
}

impl Default for BlfWriterOptions {
    fn default() -> Self {
        Self {
            origin: TimeOrigin::Raw,
            container_bytes: DEFAULT_CONTAINER_BYTES,
            compress: true,
            start: BlfSystemTime::default(),
            stop: BlfSystemTime::default(),
        }
    }
}

/// Streaming BLF writer.
///
/// The destination must be seekable because the file header statistics are
/// rewritten by [`BlfWriter::finish`]; it must be positioned at offset 0 when
/// the writer is created. Wrap files in a `BufWriter`.
pub struct BlfWriter<W: Write + Seek> {
    out: W,
    options: BlfWriterOptions,
    time: TimeBase,
    pending: Vec<u8>,
    frames: u64,
    file_size: u64,
    uncompressed_size: u64,
}

impl<W: Write + Seek> BlfWriter<W> {
    /// Writes a placeholder file header and returns the writer.
    ///
    /// Fails with `InvalidInput` if `container_bytes` is zero or above
    /// [`DEFAULT_MAX_CONTAINER_BYTES`].
    pub fn new(mut out: W, options: &BlfWriterOptions) -> io::Result<Self> {
        if options.container_bytes == 0 || options.container_bytes > DEFAULT_MAX_CONTAINER_BYTES {
            return Err(invalid_input("container size must be 1 byte to 16 MiB"));
        }
        out.write_all(&[0; FILE_HEADER_BYTES])?;
        Ok(Self {
            out,
            options: *options,
            time: TimeBase::new(options.origin),
            pending: Vec::with_capacity(options.container_bytes.min(DEFAULT_CONTAINER_BYTES) * 2),
            frames: 0,
            file_size: FILE_HEADER_BYTES as u64,
            uncompressed_size: FILE_HEADER_BYTES as u64,
        })
    }

    /// Writes one frame object.
    ///
    /// Fails with `InvalidData` if the timestamp is not representable and with
    /// `InvalidInput` if the channel does not fit the object layout (FD
    /// frames: channel number above 255; classic: above 65535).
    pub fn write_frame(&mut self, event: &Observed<CanFrame>) -> io::Result<()> {
        let time_ns = self.time.export_ns(event.timestamp)?;
        let channel = interchange_channel(event.channel);
        let frame = &event.value;
        let flags = frame.flags();
        let wire_id = frame.id().raw()
            | if frame.id().is_extended() {
                ID_EXTENDED
            } else {
                0
            };
        let tx = event.direction == EventDirection::Tx;
        let mut body = [0_u8; 40 + 64];
        let (kind, len) = match flags.format {
            CanFormat::Classic => {
                let channel = u16::try_from(channel)
                    .map_err(|_| invalid_input("channel number exceeds 65535"))?;
                body[0..2].copy_from_slice(&channel.to_le_bytes());
                body[2] = (u8::from(tx) * FLAG_TX) | (u8::from(flags.remote) * FLAG_REMOTE);
                body[3] = frame.dlc();
                body[4..8].copy_from_slice(&wire_id.to_le_bytes());
                body[8..8 + frame.data().len()].copy_from_slice(frame.data());
                // Bytes 16..24: frame length, bit count, reserved (zero).
                (OBJ_CAN_MESSAGE2, 24)
            }
            CanFormat::Fd => {
                body[0] = u8::try_from(channel)
                    .map_err(|_| invalid_input("channel number exceeds 255 for CAN FD"))?;
                body[1] = frame.dlc();
                body[2] = frame.data_len();
                body[4..8].copy_from_slice(&wire_id.to_le_bytes());
                let fd_flags = FD64_EDL
                    | (u32::from(flags.bit_rate_switch) * FD64_BRS)
                    | (u32::from(flags.error_state_indicator) * FD64_ESI);
                body[12..16].copy_from_slice(&fd_flags.to_le_bytes());
                body[34] = u8::from(tx);
                let len = 40 + frame.data().len();
                body[40..len].copy_from_slice(frame.data());
                (OBJ_CAN_FD_MESSAGE_64, len)
            }
        };
        let body = &body[..len];
        let size = V1_HEADER + body.len();
        self.pending.extend_from_slice(b"LOBJ");
        self.pending
            .extend_from_slice(&(V1_HEADER as u16).to_le_bytes());
        self.pending.extend_from_slice(&1_u16.to_le_bytes());
        self.pending.extend_from_slice(&(size as u32).to_le_bytes());
        self.pending.extend_from_slice(&kind.to_le_bytes());
        self.pending.extend_from_slice(&UNIT_1NS.to_le_bytes());
        self.pending.extend_from_slice(&[0; 4]); // client index, object version
        self.pending.extend_from_slice(&time_ns.to_le_bytes());
        self.pending.extend_from_slice(body);
        self.pending.resize(self.pending.len() + size % 4, 0);
        self.frames += 1;
        self.flush_full_containers()
    }

    /// Number of frame objects written so far.
    #[must_use]
    pub const fn frames_written(&self) -> u64 {
        self.frames
    }

    fn flush_full_containers(&mut self) -> io::Result<()> {
        let chunk = self.options.container_bytes;
        if self.pending.len() < chunk {
            return Ok(());
        }
        let mut start = 0;
        while self.pending.len() - start >= chunk {
            let data = std::mem::take(&mut self.pending);
            self.write_container(&data[start..start + chunk])?;
            self.pending = data;
            start += chunk;
        }
        self.pending.drain(..start);
        Ok(())
    }

    fn write_container(&mut self, data: &[u8]) -> io::Result<()> {
        let (method, payload): (u16, Cow<'_, [u8]>) = if self.options.compress {
            (
                METHOD_ZLIB,
                Cow::Owned(miniz_oxide::deflate::compress_to_vec_zlib(data, ZLIB_LEVEL)),
            )
        } else {
            (METHOD_STORED, Cow::Borrowed(data))
        };
        let size = CONTAINER_HEADER + payload.len();
        let size32 = u32::try_from(size).map_err(|_| invalid_input("container too large"))?;
        let mut header = Vec::with_capacity(CONTAINER_HEADER);
        header.extend_from_slice(b"LOBJ");
        header.extend_from_slice(&(BASE_HEADER as u16).to_le_bytes());
        header.extend_from_slice(&1_u16.to_le_bytes());
        header.extend_from_slice(&size32.to_le_bytes());
        header.extend_from_slice(&OBJ_LOG_CONTAINER.to_le_bytes());
        header.extend_from_slice(&method.to_le_bytes());
        header.extend_from_slice(&[0; 6]);
        header.extend_from_slice(&(data.len() as u32).to_le_bytes());
        header.extend_from_slice(&[0; 4]);
        self.out.write_all(&header)?;
        self.out.write_all(&payload)?;
        let padding = size % 4;
        self.out.write_all(&[0; 3][..padding])?;
        self.file_size += (size + padding) as u64;
        self.uncompressed_size += (CONTAINER_HEADER + data.len()) as u64;
        Ok(())
    }

    /// Writes the last container, rewrites the file header with the final
    /// statistics and returns the destination positioned at the end.
    pub fn finish(mut self) -> io::Result<W> {
        if !self.pending.is_empty() {
            let data = std::mem::take(&mut self.pending);
            self.write_container(&data)?;
        }
        let mut header = Vec::with_capacity(FILE_HEADER_BYTES);
        header.extend_from_slice(b"LOGG");
        header.extend_from_slice(&(FILE_HEADER_BYTES as u32).to_le_bytes());
        // Application id 0 (unknown), application version 0.0.0; binary log
        // version 2.6.8.1 as written by common open-source implementations.
        header.extend_from_slice(&[0, 0, 0, 0, 2, 6, 8, 1]);
        header.extend_from_slice(&self.file_size.to_le_bytes());
        header.extend_from_slice(&self.uncompressed_size.to_le_bytes());
        let objects = u32::try_from(self.frames).unwrap_or(u32::MAX);
        header.extend_from_slice(&objects.to_le_bytes());
        header.extend_from_slice(&0_u32.to_le_bytes()); // objects read (unused)
        self.options.start.encode(&mut header);
        self.options.stop.encode(&mut header);
        header.resize(FILE_HEADER_BYTES, 0);
        self.out.seek(SeekFrom::Start(0))?;
        self.out.write_all(&header)?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()?;
        Ok(self.out)
    }
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// Options and resource limits for [`BlfReader`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlfReaderOptions {
    /// Source identifier stamped on imported events.
    pub source: SourceId,
    /// Largest accepted object (including headers) in bytes.
    pub max_object_bytes: usize,
    /// Largest accepted uncompressed container size in bytes.
    pub max_container_bytes: usize,
    /// Maximum number of [`SkippedObject`] diagnostics retained (the counter
    /// keeps counting beyond it).
    pub max_diagnostics: usize,
}

impl Default for BlfReaderOptions {
    fn default() -> Self {
        Self {
            source: SourceId::new(0),
            max_object_bytes: DEFAULT_MAX_OBJECT_BYTES,
            max_container_bytes: DEFAULT_MAX_CONTAINER_BYTES,
            max_diagnostics: DEFAULT_MAX_DIAGNOSTICS,
        }
    }
}

/// A tolerated object that did not produce a frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SkippedObject {
    /// File offset of the container (or top-level object) that held it.
    pub offset: u64,
    /// 1-based ordinal of the object among all objects seen.
    pub index: u64,
    /// BLF object type.
    pub object_type: u32,
    /// Why the object was skipped.
    pub reason: &'static str,
}

/// Reader counters and bounded diagnostics.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BlfStats {
    /// Containers decoded.
    pub containers: u64,
    /// Objects seen (frames, skipped objects; containers excluded).
    pub objects: u64,
    /// Frames delivered.
    pub frames: u64,
    /// Objects skipped as unsupported or unrepresentable.
    pub skipped_objects: u64,
    /// The first skipped objects, up to [`BlfReaderOptions::max_diagnostics`].
    pub diagnostics: Vec<SkippedObject>,
}

/// What made a frame object invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MalformedKind {
    /// The object body is shorter than its layout requires.
    ObjectBody,
    /// Channel number 0 or out of range.
    Channel,
    /// Identifier exceeds its 11/29-bit range.
    IdOutOfRange,
    /// DLC is not valid for the frame format.
    Dlc,
    /// Valid-data-bytes field is inconsistent with the DLC.
    Length,
    /// Timestamp overflows nanosecond ticks.
    TimeOverflow,
}

/// Failure classification of [`BlfError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlfErrorKind {
    /// Underlying I/O failure.
    Io(io::ErrorKind),
    /// The file ended inside the named structure.
    Truncated,
    /// The file does not start with `LOGG` or the header is implausible.
    BadFileHeader,
    /// An object does not start with `LOBJ`.
    BadObjectSignature,
    /// An object's declared size is smaller than its headers.
    InvalidObjectSize {
        /// Declared object size.
        size: u32,
    },
    /// An object exceeds [`BlfReaderOptions::max_object_bytes`].
    ObjectTooLarge {
        /// Declared object size.
        size: u32,
        /// The configured limit.
        limit: usize,
    },
    /// A container exceeds the configured size limits.
    ContainerTooLarge {
        /// Declared (uncompressed or stored) size.
        size: u64,
        /// The configured limit.
        limit: usize,
    },
    /// A container uses an unknown compression method.
    UnsupportedCompression(u16),
    /// A zlib stream is corrupt or longer than declared.
    Decompress,
    /// A container decompressed to a size other than the declared one.
    ContainerSizeMismatch,
    /// A frame object is invalid.
    Malformed(MalformedKind),
}

/// A typed read error with the file offset of the structure concerned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlfError {
    /// File offset of the offending container, header or top-level object.
    pub offset: u64,
    /// What went wrong.
    pub kind: BlfErrorKind,
}

impl std::fmt::Display for BlfError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "BLF offset {}: ", self.offset)?;
        match self.kind {
            BlfErrorKind::Io(kind) => write!(f, "I/O error ({kind})"),
            BlfErrorKind::Truncated => write!(f, "file is truncated"),
            BlfErrorKind::BadFileHeader => write!(f, "not a BLF file (bad LOGG header)"),
            BlfErrorKind::BadObjectSignature => write!(f, "object does not start with LOBJ"),
            BlfErrorKind::InvalidObjectSize { size } => write!(f, "invalid object size {size}"),
            BlfErrorKind::ObjectTooLarge { size, limit } => {
                write!(f, "object of {size} bytes exceeds the {limit} byte limit")
            }
            BlfErrorKind::ContainerTooLarge { size, limit } => {
                write!(
                    f,
                    "container of {size} bytes exceeds the {limit} byte limit"
                )
            }
            BlfErrorKind::UnsupportedCompression(method) => {
                write!(f, "unsupported container compression method {method}")
            }
            BlfErrorKind::Decompress => write!(f, "corrupt or oversized zlib stream"),
            BlfErrorKind::ContainerSizeMismatch => {
                write!(f, "container size differs from its declaration")
            }
            BlfErrorKind::Malformed(kind) => write!(f, "malformed CAN frame ({kind:?})"),
        }
    }
}

impl std::error::Error for BlfError {}

enum Decoded {
    Frame(ChannelId, EventDirection, CanFrame),
    Skip(&'static str),
}

/// Streaming BLF reader with bounded memory.
pub struct BlfReader<R> {
    inner: R,
    options: BlfReaderOptions,
    header: BlfFileHeader,
    /// File offset of the next top-level object.
    file_offset: u64,
    /// File offset of the container whose data is at the buffer start.
    container_offset: u64,
    /// Top-level padding bytes still to skip.
    top_pad: usize,
    /// Object stream: concatenated container payloads not yet consumed.
    buf: Vec<u8>,
    pos: usize,
    /// Object padding bytes still to skip in the stream.
    pad_owed: usize,
    sequence: u64,
    stats: BlfStats,
    failed: bool,
    resolution: TimestampResolution,
}

impl<R: Read> BlfReader<R> {
    /// Reads and validates the file header; default limits.
    pub fn new(inner: R) -> Result<Self, BlfError> {
        Self::with_options(inner, BlfReaderOptions::default())
    }

    /// Reads and validates the file header with explicit options.
    pub fn with_options(mut inner: R, options: BlfReaderOptions) -> Result<Self, BlfError> {
        let mut fixed = [0_u8; FILE_HEADER_FIXED];
        let got = read_up_to(&mut inner, &mut fixed).map_err(|kind| header_error(0, kind))?;
        if got < 4 || &fixed[..4] != b"LOGG" {
            return Err(header_error(0, BlfErrorKind::BadFileHeader));
        }
        if got < FILE_HEADER_FIXED {
            return Err(header_error(got as u64, BlfErrorKind::Truncated));
        }
        let header_size = le_u32(&fixed, 4).unwrap_or(0) as usize;
        if !(FILE_HEADER_FIXED..=MAX_FILE_HEADER_BYTES).contains(&header_size) {
            return Err(header_error(4, BlfErrorKind::BadFileHeader));
        }
        // Skip the unused remainder of the header without buffering it.
        let rest = (header_size - FILE_HEADER_FIXED) as u64;
        let skipped = discard(&mut inner, rest).map_err(|kind| header_error(72, kind))?;
        if skipped < rest {
            return Err(header_error(
                FILE_HEADER_FIXED as u64 + skipped,
                BlfErrorKind::Truncated,
            ));
        }
        let header = BlfFileHeader {
            header_size: header_size as u32,
            application_id: fixed[8],
            file_size: le_u64(&fixed, 16).unwrap_or(0),
            uncompressed_size: le_u64(&fixed, 24).unwrap_or(0),
            object_count: le_u32(&fixed, 32).unwrap_or(0),
            start: BlfSystemTime::decode(&fixed[40..56]),
            stop: BlfSystemTime::decode(&fixed[56..72]),
        };
        Ok(Self {
            inner,
            options,
            header,
            file_offset: header_size as u64,
            container_offset: header_size as u64,
            top_pad: 0,
            buf: Vec::new(),
            pos: 0,
            pad_owed: 0,
            sequence: 0,
            stats: BlfStats::default(),
            failed: false,
            resolution: TimestampResolution::new(1, 1).expect("nonzero resolution"),
        })
    }

    /// The declared file header statistics.
    #[must_use]
    pub const fn header(&self) -> &BlfFileHeader {
        &self.header
    }

    /// Counters and diagnostics collected so far.
    #[must_use]
    pub const fn stats(&self) -> &BlfStats {
        &self.stats
    }

    /// Returns the next frame, or `Ok(None)` at the end of the file.
    ///
    /// After an error the reader returns `Ok(None)`.
    pub fn next_frame(&mut self) -> Result<Option<Observed<CanFrame>>, BlfError> {
        if self.failed {
            return Ok(None);
        }
        let result = self.next_object();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn error(&self, kind: BlfErrorKind) -> BlfError {
        BlfError {
            offset: self.container_offset,
            kind,
        }
    }

    fn next_object(&mut self) -> Result<Option<Observed<CanFrame>>, BlfError> {
        loop {
            let skip = self.pad_owed.min(self.buf.len() - self.pos);
            self.pos += skip;
            self.pad_owed -= skip;
            let avail = self.buf.len() - self.pos;
            let window = &self.buf[self.pos..];
            if avail >= 4 && &window[..4] != b"LOBJ" {
                return Err(self.error(BlfErrorKind::BadObjectSignature));
            }
            if avail < BASE_HEADER {
                if self.load_container()? {
                    continue;
                }
                return if avail == 0 {
                    Ok(None)
                } else {
                    Err(BlfError {
                        offset: self.file_offset,
                        kind: BlfErrorKind::Truncated,
                    })
                };
            }
            let header_size = usize::from(le_u16(window, 4).unwrap_or(0));
            let version = le_u16(window, 6).unwrap_or(0);
            let size = le_u32(window, 8).unwrap_or(0);
            let object_type = le_u32(window, 12).unwrap_or(0);
            if (size as usize) < BASE_HEADER || header_size > size as usize {
                return Err(self.error(BlfErrorKind::InvalidObjectSize { size }));
            }
            if size as usize > self.options.max_object_bytes {
                return Err(self.error(BlfErrorKind::ObjectTooLarge {
                    size,
                    limit: self.options.max_object_bytes,
                }));
            }
            let size = size as usize;
            if avail < size {
                if self.load_container()? {
                    continue;
                }
                return Err(BlfError {
                    offset: self.file_offset,
                    kind: BlfErrorKind::Truncated,
                });
            }
            let object = &window[..size];
            let decoded = self.decode_object(object, version, object_type);
            self.pos += size;
            self.pad_owed = size % 4;
            self.stats.objects += 1;
            match decoded.map_err(|kind| self.error(BlfErrorKind::Malformed(kind)))? {
                DecodedTimed::Skip(reason) => self.skip(object_type, reason),
                DecodedTimed::Frame(channel, direction, frame, ns) => {
                    self.stats.frames += 1;
                    let observed = Observed {
                        id: RawEventId {
                            source: self.options.source,
                            sequence: self.sequence,
                        },
                        channel,
                        timestamp: EventTimestamp::new(
                            ns,
                            ClockDomainId::new(0),
                            self.resolution,
                            TimestampOrigin::Imported,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction,
                        value: frame,
                    };
                    self.sequence += 1;
                    return Ok(Some(observed));
                }
            }
        }
    }

    fn skip(&mut self, object_type: u32, reason: &'static str) {
        self.stats.skipped_objects += 1;
        if self.stats.diagnostics.len() < self.options.max_diagnostics {
            self.stats.diagnostics.push(SkippedObject {
                offset: self.container_offset,
                index: self.stats.objects,
                object_type,
                reason,
            });
        }
    }

    fn decode_object(
        &self,
        object: &[u8],
        version: u16,
        object_type: u32,
    ) -> Result<DecodedTimed, MalformedKind> {
        let layout = match object_type {
            OBJ_CAN_MESSAGE | OBJ_CAN_MESSAGE2 | OBJ_CAN_FD_MESSAGE | OBJ_CAN_FD_MESSAGE_64 => {
                object_type
            }
            _ => return Ok(DecodedTimed::Skip("unsupported object type")),
        };
        let header_len = match version {
            1 => V1_HEADER,
            2 => V2_HEADER,
            _ => return Ok(DecodedTimed::Skip("unknown object header version")),
        };
        let flags = le_u32(object, BASE_HEADER).ok_or(MalformedKind::ObjectBody)?;
        let ticks = le_u64(object, BASE_HEADER + 8).ok_or(MalformedKind::ObjectBody)?;
        let unit_ns: u64 = match flags & 0x3 {
            UNIT_10US => 10_000,
            UNIT_1NS => 1,
            _ => return Ok(DecodedTimed::Skip("unknown timestamp unit")),
        };
        let ns = ticks
            .checked_mul(unit_ns)
            .ok_or(MalformedKind::TimeOverflow)?;
        let body = object.get(header_len..).ok_or(MalformedKind::ObjectBody)?;
        let decoded = match layout {
            OBJ_CAN_MESSAGE | OBJ_CAN_MESSAGE2 => decode_can_message(body)?,
            OBJ_CAN_FD_MESSAGE => decode_fd_message(body)?,
            _ => decode_fd_message_64(body)?,
        };
        Ok(match decoded {
            Decoded::Frame(channel, direction, frame) => {
                DecodedTimed::Frame(channel, direction, frame, ns)
            }
            Decoded::Skip(reason) => DecodedTimed::Skip(reason),
        })
    }

    /// Loads the next container into the object stream. Returns `false` at a
    /// clean end of file.
    fn load_container(&mut self) -> Result<bool, BlfError> {
        loop {
            let offset = self.file_offset;
            let fail = |kind| BlfError { offset, kind };
            if self.top_pad > 0 {
                let want = self.top_pad as u64;
                let got = discard(&mut self.inner, want).map_err(fail)?;
                self.file_offset += got;
                self.top_pad = 0;
                if got < want {
                    return Ok(false);
                }
            }
            let offset = self.file_offset;
            let fail = |kind| BlfError { offset, kind };
            let mut base = [0_u8; BASE_HEADER];
            let got = read_up_to(&mut self.inner, &mut base).map_err(fail)?;
            if got == 0 {
                return Ok(false);
            }
            if got < BASE_HEADER {
                return Err(fail(BlfErrorKind::Truncated));
            }
            if &base[..4] != b"LOBJ" {
                return Err(fail(BlfErrorKind::BadObjectSignature));
            }
            let size = le_u32(&base, 8).unwrap_or(0);
            let object_type = le_u32(&base, 12).unwrap_or(0);
            if (size as usize) < BASE_HEADER {
                return Err(fail(BlfErrorKind::InvalidObjectSize { size }));
            }
            self.file_offset += BASE_HEADER as u64;
            self.top_pad = size as usize % 4;
            let payload = u64::from(size) - BASE_HEADER as u64;
            if object_type != OBJ_LOG_CONTAINER {
                // Not part of the frame stream: skip it without buffering.
                let got = discard(&mut self.inner, payload).map_err(fail)?;
                self.file_offset += got;
                if got < payload {
                    return Err(fail(BlfErrorKind::Truncated));
                }
                self.stats.objects += 1;
                self.container_offset = offset;
                self.skip(object_type, "unsupported top-level object");
                continue;
            }
            return self.read_container(offset, payload).map(|()| true);
        }
    }

    fn read_container(&mut self, offset: u64, payload: u64) -> Result<(), BlfError> {
        let fail = |kind| BlfError { offset, kind };
        let limit = self.options.max_container_bytes;
        if payload < (CONTAINER_HEADER - BASE_HEADER) as u64 {
            return Err(fail(BlfErrorKind::InvalidObjectSize {
                size: (payload + BASE_HEADER as u64)
                    .try_into()
                    .unwrap_or(u32::MAX),
            }));
        }
        let mut head = [0_u8; CONTAINER_HEADER - BASE_HEADER];
        let got = read_up_to(&mut self.inner, &mut head).map_err(fail)?;
        self.file_offset += got as u64;
        if got < head.len() {
            return Err(fail(BlfErrorKind::Truncated));
        }
        let method = le_u16(&head, 0).unwrap_or(0);
        let declared = u64::from(le_u32(&head, 8).unwrap_or(0));
        let data_len = payload - head.len() as u64;
        if declared > limit as u64 {
            return Err(fail(BlfErrorKind::ContainerTooLarge {
                size: declared,
                limit,
            }));
        }
        let stored_limit = limit as u64 + limit as u64 / 64 + 1024;
        if data_len > stored_limit {
            return Err(fail(BlfErrorKind::ContainerTooLarge {
                size: data_len,
                limit: stored_limit as usize,
            }));
        }
        if !matches!(method, METHOD_STORED | METHOD_ZLIB) {
            return Err(fail(BlfErrorKind::UnsupportedCompression(method)));
        }
        let mut data = Vec::new();
        let read = (&mut self.inner)
            .take(data_len)
            .read_to_end(&mut data)
            .map_err(|error| fail(BlfErrorKind::Io(error.kind())))?;
        self.file_offset += read as u64;
        if (read as u64) < data_len {
            return Err(fail(BlfErrorKind::Truncated));
        }
        let data = if method == METHOD_ZLIB {
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&data, declared as usize)
                .map_err(|_| fail(BlfErrorKind::Decompress))?
        } else {
            data
        };
        if data.len() as u64 != declared {
            return Err(fail(BlfErrorKind::ContainerSizeMismatch));
        }
        self.buf.drain(..self.pos);
        self.pos = 0;
        self.buf.extend_from_slice(&data);
        self.container_offset = offset;
        self.stats.containers += 1;
        Ok(())
    }
}

enum DecodedTimed {
    Frame(ChannelId, EventDirection, CanFrame, u64),
    Skip(&'static str),
}

fn header_error(offset: u64, kind: BlfErrorKind) -> BlfError {
    BlfError { offset, kind }
}

/// Reads until `buf` is full or EOF; returns the byte count.
fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize, BlfErrorKind> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(BlfErrorKind::Io(error.kind())),
        }
    }
    Ok(filled)
}

/// Discards up to `count` bytes; returns how many were available.
fn discard<R: Read>(reader: &mut R, count: u64) -> Result<u64, BlfErrorKind> {
    let mut scratch = [0_u8; 4096];
    let mut left = count;
    while left > 0 {
        let want = scratch
            .len()
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        match reader.read(&mut scratch[..want]) {
            Ok(0) => break,
            Ok(n) => left -= n as u64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(BlfErrorKind::Io(error.kind())),
        }
    }
    Ok(count - left)
}

fn wire_id(raw: u32) -> Result<CanId, MalformedKind> {
    let id = if raw & ID_EXTENDED != 0 {
        CanId::extended(raw & !ID_EXTENDED)
    } else {
        u16::try_from(raw).ok().and_then(CanId::standard)
    };
    id.ok_or(MalformedKind::IdOutOfRange)
}

#[allow(clippy::too_many_arguments)]
fn classic_frame(
    channel: u32,
    tx: bool,
    remote: bool,
    dlc: u8,
    raw_id: u32,
    data: &[u8],
) -> Result<Decoded, MalformedKind> {
    let channel = channel_from_interchange(u64::from(channel)).ok_or(MalformedKind::Channel)?;
    let id = wire_id(raw_id)?;
    if dlc > 15 {
        return Err(MalformedKind::Dlc);
    }
    if dlc > 8 {
        return Ok(Decoded::Skip("classic DLC 9..15 is not supported"));
    }
    let flags = CanFrameFlags {
        remote,
        ..CanFrameFlags::CLASSIC
    };
    let payload: &[u8] = if remote {
        &[]
    } else {
        data.get(..usize::from(dlc)).ok_or(MalformedKind::Length)?
    };
    let frame = CanFrame::new(id, flags, dlc, payload).map_err(|_| MalformedKind::Dlc)?;
    Ok(Decoded::Frame(channel, direction(tx), frame))
}

struct FdFields<'a> {
    channel: u32,
    tx: bool,
    remote: bool,
    edl: bool,
    brs: bool,
    esi: bool,
    dlc: u8,
    raw_id: u32,
    valid: usize,
    data: &'a [u8],
}

fn fd_frame(fields: &FdFields<'_>) -> Result<Decoded, MalformedKind> {
    let data = fields
        .data
        .get(..fields.valid)
        .ok_or(MalformedKind::ObjectBody)?;
    if !fields.edl {
        return classic_frame(
            fields.channel,
            fields.tx,
            fields.remote,
            fields.dlc,
            fields.raw_id,
            data,
        );
    }
    let channel =
        channel_from_interchange(u64::from(fields.channel)).ok_or(MalformedKind::Channel)?;
    let id = wire_id(fields.raw_id)?;
    if fields.remote {
        return Ok(Decoded::Skip("CAN FD remote frame is not supported"));
    }
    if fields.dlc > 15 {
        return Err(MalformedKind::Dlc);
    }
    if payload_len_from_dlc(CanFormat::Fd, fields.dlc).map(usize::from) != Some(fields.valid) {
        return Err(MalformedKind::Length);
    }
    let flags = CanFrameFlags {
        bit_rate_switch: fields.brs,
        error_state_indicator: fields.esi,
        ..CanFrameFlags::FD
    };
    let frame = CanFrame::new(id, flags, fields.dlc, data).map_err(|_| MalformedKind::Length)?;
    Ok(Decoded::Frame(channel, direction(fields.tx), frame))
}

const fn direction(tx: bool) -> EventDirection {
    if tx {
        EventDirection::Tx
    } else {
        EventDirection::Rx
    }
}

/// `CAN_MESSAGE` / `CAN_MESSAGE2`: the first 16 body bytes are identical.
fn decode_can_message(body: &[u8]) -> Result<Decoded, MalformedKind> {
    let channel = u32::from(le_u16(body, 0).ok_or(MalformedKind::ObjectBody)?);
    let flags = *body.get(2).ok_or(MalformedKind::ObjectBody)?;
    let dlc = *body.get(3).ok_or(MalformedKind::ObjectBody)?;
    let raw_id = le_u32(body, 4).ok_or(MalformedKind::ObjectBody)?;
    let data = body.get(8..16).ok_or(MalformedKind::ObjectBody)?;
    classic_frame(
        channel,
        flags & FLAG_TX != 0,
        flags & FLAG_REMOTE != 0,
        dlc,
        raw_id,
        data,
    )
}

/// `CAN_FD_MESSAGE`: 20 fixed bytes followed by up to 64 data bytes.
fn decode_fd_message(body: &[u8]) -> Result<Decoded, MalformedKind> {
    let channel = u32::from(le_u16(body, 0).ok_or(MalformedKind::ObjectBody)?);
    let flags = *body.get(2).ok_or(MalformedKind::ObjectBody)?;
    let dlc = *body.get(3).ok_or(MalformedKind::ObjectBody)?;
    let raw_id = le_u32(body, 4).ok_or(MalformedKind::ObjectBody)?;
    let fd_flags = *body.get(13).ok_or(MalformedKind::ObjectBody)?;
    let valid = usize::from(*body.get(14).ok_or(MalformedKind::ObjectBody)?);
    if valid > 64 {
        return Err(MalformedKind::Length);
    }
    let data = body.get(20..).ok_or(MalformedKind::ObjectBody)?;
    fd_frame(&FdFields {
        channel,
        tx: flags & FLAG_TX != 0,
        remote: flags & FLAG_REMOTE != 0,
        edl: fd_flags & FD_EDL != 0,
        brs: fd_flags & FD_BRS != 0,
        esi: fd_flags & FD_ESI != 0,
        dlc,
        raw_id,
        valid,
        data,
    })
}

/// `CAN_FD_MESSAGE_64`: 40 fixed bytes followed by the data bytes.
fn decode_fd_message_64(body: &[u8]) -> Result<Decoded, MalformedKind> {
    let channel = u32::from(*body.first().ok_or(MalformedKind::ObjectBody)?);
    let dlc = *body.get(1).ok_or(MalformedKind::ObjectBody)?;
    let valid = usize::from(*body.get(2).ok_or(MalformedKind::ObjectBody)?);
    let raw_id = le_u32(body, 4).ok_or(MalformedKind::ObjectBody)?;
    let flags = le_u32(body, 12).ok_or(MalformedKind::ObjectBody)?;
    let dir = *body.get(34).ok_or(MalformedKind::ObjectBody)?;
    if valid > 64 {
        return Err(MalformedKind::Length);
    }
    let data = body.get(40..).ok_or(MalformedKind::ObjectBody)?;
    fd_frame(&FdFields {
        channel,
        tx: dir != 0,
        remote: flags & FD64_REMOTE != 0,
        edl: flags & FD64_EDL != 0,
        brs: flags & FD64_BRS != 0,
        esi: flags & FD64_ESI != 0,
        dlc,
        raw_id,
        valid,
        data,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn event(
        sequence: u64,
        ns: u64,
        channel: u32,
        direction: EventDirection,
        id: CanId,
        flags: CanFrameFlags,
        dlc: u8,
        data: &[u8],
    ) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence,
            },
            channel: ChannelId::new(channel),
            timestamp: EventTimestamp::new(
                ns,
                ClockDomainId::new(0),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Imported,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value: CanFrame::new(id, flags, dlc, data).unwrap(),
        }
    }

    const FD_LEN: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];

    /// Every classic DLC (data and remote), standard/extended, Rx/Tx, three
    /// channels, and every FD DLC with all BRS/ESI combinations.
    fn sample() -> Vec<Observed<CanFrame>> {
        let mut frames = Vec::new();
        let mut push =
            |channel: u32, tx: bool, id: CanId, flags: CanFrameFlags, dlc: u8, len: u8| {
                let sequence = frames.len() as u64;
                let data: Vec<u8> = (0..len)
                    .map(|i| i.wrapping_mul(7).wrapping_add(sequence as u8))
                    .collect();
                let direction = if tx {
                    EventDirection::Tx
                } else {
                    EventDirection::Rx
                };
                let payload: &[u8] = if flags.remote { &[] } else { &data };
                frames.push(event(
                    sequence,
                    1_000 + sequence * 1_234_567_891,
                    channel,
                    direction,
                    id,
                    flags,
                    dlc,
                    payload,
                ));
            };
        for dlc in 0..=8_u8 {
            let std = CanId::standard(0x7ff - u16::from(dlc)).unwrap();
            let ext = CanId::extended(0x1fff_ffff - u32::from(dlc)).unwrap();
            push(
                u32::from(dlc) % 3,
                dlc % 2 == 0,
                std,
                CanFrameFlags::CLASSIC,
                dlc,
                dlc,
            );
            push(
                u32::from(dlc) % 3,
                dlc % 2 == 1,
                ext,
                CanFrameFlags::CLASSIC,
                dlc,
                dlc,
            );
            let remote = CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            };
            push(1, dlc % 2 == 0, std, remote, dlc, 0);
            push(2, dlc % 2 == 1, ext, remote, dlc, 0);
        }
        for (dlc, len) in FD_LEN.iter().enumerate() {
            for variant in 0..4_u8 {
                let flags = CanFrameFlags {
                    bit_rate_switch: variant & 1 != 0,
                    error_state_indicator: variant & 2 != 0,
                    ..CanFrameFlags::FD
                };
                let id = if variant % 2 == 0 {
                    CanId::standard(0x100 + dlc as u16).unwrap()
                } else {
                    CanId::extended(0x18ff_0000 + dlc as u32).unwrap()
                };
                push(
                    (dlc as u32 + u32::from(variant)) % 3,
                    variant >= 2,
                    id,
                    flags,
                    dlc as u8,
                    *len,
                );
            }
        }
        frames
    }

    fn write(frames: &[Observed<CanFrame>], options: &BlfWriterOptions) -> Vec<u8> {
        let mut writer = BlfWriter::new(Cursor::new(Vec::new()), options).unwrap();
        for frame in frames {
            writer.write_frame(frame).unwrap();
        }
        assert_eq!(writer.frames_written(), frames.len() as u64);
        writer.finish().unwrap().into_inner()
    }

    fn read_all(bytes: &[u8]) -> (Vec<Observed<CanFrame>>, BlfStats, BlfFileHeader) {
        let mut reader = BlfReader::new(bytes).unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = reader.next_frame().unwrap() {
            frames.push(frame);
        }
        (frames, reader.stats().clone(), *reader.header())
    }

    #[test]
    fn write_then_read_is_identical_for_all_frame_kinds() {
        let frames = sample();
        let bytes = write(&frames, &BlfWriterOptions::default());
        let (read, stats, _) = read_all(&bytes);
        assert_eq!(read, frames);
        assert_eq!(stats.frames, frames.len() as u64);
        assert_eq!(stats.skipped_objects, 0);
        assert_eq!(stats.containers, 1);
    }

    #[test]
    fn objects_span_small_container_boundaries() {
        let frames = sample();
        for container_bytes in [1, 7, 64, 100, 1024] {
            for compress in [true, false] {
                let options = BlfWriterOptions {
                    container_bytes,
                    compress,
                    ..BlfWriterOptions::default()
                };
                let bytes = write(&frames, &options);
                let (read, stats, _) = read_all(&bytes);
                assert_eq!(
                    read, frames,
                    "container {container_bytes} compress {compress}"
                );
                assert!(container_bytes > 1024 || stats.containers > 1);
            }
        }
    }

    #[test]
    fn uncompressed_container_uses_method_zero() {
        let frames = &sample()[..3];
        let bytes = write(
            frames,
            &BlfWriterOptions {
                compress: false,
                ..BlfWriterOptions::default()
            },
        );
        assert_eq!(&bytes[..4], b"LOGG");
        assert_eq!(&bytes[144..148], b"LOBJ");
        assert_eq!(le_u32(&bytes, 144 + 12), Some(OBJ_LOG_CONTAINER));
        assert_eq!(le_u16(&bytes, 144 + 16), Some(METHOD_STORED));
        assert_eq!(read_all(&bytes).0, frames);
    }

    #[test]
    fn header_statistics_are_final() {
        let frames = sample();
        let start = BlfSystemTime {
            year: 2026,
            month: 12,
            day_of_week: 0,
            day: 6,
            hour: 1,
            minute: 2,
            second: 3,
            millisecond: 4,
        };
        let options = BlfWriterOptions {
            container_bytes: 512,
            start,
            ..BlfWriterOptions::default()
        };
        let bytes = write(&frames, &options);
        let (_, stats, header) = read_all(&bytes);
        assert_eq!(header.header_size, 144);
        assert_eq!(header.file_size, bytes.len() as u64);
        assert_eq!(header.object_count as usize, frames.len());
        assert_eq!(header.start, start);
        // 2026-12-07 is a Monday; fields are read as UTC (day 6 here).
        assert_eq!(
            start.unix_ns_utc(),
            super::super::civil_to_unix_ns(2026, 12, 6, 1, 2, 3, 4)
        );
        assert_eq!(BlfSystemTime::default().unix_ns_utc(), None);
        assert_eq!(header.stop, BlfSystemTime::default());
        // Uncompressed size: file header plus every container as if stored.
        let payload: u64 = frames
            .iter()
            .map(|f| {
                let body = if f.value.flags().format == CanFormat::Fd {
                    40 + u64::from(f.value.data_len())
                } else {
                    24
                };
                let size = 32 + body;
                size + size % 4
            })
            .sum();
        assert_eq!(
            header.uncompressed_size,
            144 + payload + 32 * stats.containers
        );
    }

    #[test]
    fn first_frame_origin_rebases_time() {
        let frames = vec![
            event(
                0,
                5_000,
                0,
                EventDirection::Rx,
                CanId::standard(1).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            ),
            event(
                1,
                7_500,
                0,
                EventDirection::Rx,
                CanId::standard(1).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            ),
        ];
        let bytes = write(
            &frames,
            &BlfWriterOptions {
                origin: TimeOrigin::FirstFrame,
                ..BlfWriterOptions::default()
            },
        );
        let ticks: Vec<_> = read_all(&bytes)
            .0
            .iter()
            .map(|f| f.timestamp.elapsed_ns().unwrap())
            .collect();
        assert_eq!(ticks, [0, 2_500]);
    }

    #[test]
    fn writer_rejects_unrepresentable_input() {
        let options = BlfWriterOptions::default();
        for bad in [0, DEFAULT_MAX_CONTAINER_BYTES + 1] {
            let result = BlfWriter::new(
                Cursor::new(Vec::new()),
                &BlfWriterOptions {
                    container_bytes: bad,
                    ..options
                },
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
        }
        let mut writer = BlfWriter::new(Cursor::new(Vec::new()), &options).unwrap();
        let fd = event(
            0,
            0,
            255,
            EventDirection::Rx,
            CanId::standard(1).unwrap(),
            CanFrameFlags::FD,
            0,
            &[],
        );
        assert_eq!(
            writer.write_frame(&fd).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let fd_ok = event(
            0,
            0,
            254,
            EventDirection::Rx,
            CanId::standard(1).unwrap(),
            CanFrameFlags::FD,
            0,
            &[],
        );
        writer.write_frame(&fd_ok).unwrap();
        let classic = event(
            0,
            0,
            65_535,
            EventDirection::Rx,
            CanId::standard(1).unwrap(),
            CanFrameFlags::CLASSIC,
            0,
            &[],
        );
        assert_eq!(
            writer.write_frame(&classic).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    /// Builds a complete BLF file from raw stream bytes (one container).
    fn file_with_container(stream: &[u8], method: u16, declared: u32) -> Vec<u8> {
        let payload: Vec<u8> = if method == METHOD_ZLIB {
            miniz_oxide::deflate::compress_to_vec_zlib(stream, 6)
        } else {
            stream.to_vec()
        };
        let mut out = vec![0_u8; 144];
        out[..4].copy_from_slice(b"LOGG");
        out[4..8].copy_from_slice(&144_u32.to_le_bytes());
        let size = 32 + payload.len();
        out.extend_from_slice(b"LOBJ");
        out.extend_from_slice(&16_u16.to_le_bytes());
        out.extend_from_slice(&1_u16.to_le_bytes());
        out.extend_from_slice(&(size as u32).to_le_bytes());
        out.extend_from_slice(&OBJ_LOG_CONTAINER.to_le_bytes());
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0; 6]);
        out.extend_from_slice(&declared.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&payload);
        out.resize(out.len() + size % 4, 0);
        out
    }

    fn object(object_type: u32, version: u16, unit: u32, ticks: u64, body: &[u8]) -> Vec<u8> {
        let header = if version == 2 { V2_HEADER } else { V1_HEADER };
        let size = header + body.len();
        let mut out = Vec::new();
        out.extend_from_slice(b"LOBJ");
        out.extend_from_slice(&(header as u16).to_le_bytes());
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&(size as u32).to_le_bytes());
        out.extend_from_slice(&object_type.to_le_bytes());
        out.extend_from_slice(&unit.to_le_bytes());
        out.extend_from_slice(&[0; 4]); // client/status, object version
        out.extend_from_slice(&ticks.to_le_bytes());
        if version == 2 {
            out.extend_from_slice(&[0; 8]);
        }
        out.extend_from_slice(body);
        out.resize(out.len() + size % 4, 0);
        out
    }

    fn can_body(channel: u16, flags: u8, dlc: u8, id: u32, data: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&channel.to_le_bytes());
        body.extend_from_slice(&[flags, dlc]);
        body.extend_from_slice(&id.to_le_bytes());
        let mut padded = [0_u8; 8];
        padded[..data.len()].copy_from_slice(data);
        body.extend_from_slice(&padded);
        body
    }

    #[test]
    fn foreign_objects_versions_and_units_are_handled() {
        let mut stream = Vec::new();
        // 10 us unit, CAN_MESSAGE (type 1): 1500 ticks = 15 ms.
        stream.extend(object(
            OBJ_CAN_MESSAGE,
            1,
            UNIT_10US,
            1500,
            &can_body(1, 0, 2, 0x123, &[1, 2]),
        ));
        // Error frame (unsupported), a v2 header message, unknown version, unit.
        stream.extend(object(OBJ_CAN_ERROR_EXT, 1, UNIT_1NS, 9, &[0; 24]));
        stream.extend(object(
            OBJ_CAN_MESSAGE2,
            2,
            UNIT_1NS,
            77,
            &can_body(2, 1, 1, ID_EXTENDED | 5, &[9]),
        ));
        stream.extend(object(
            OBJ_CAN_MESSAGE,
            3,
            UNIT_1NS,
            1,
            &can_body(1, 0, 0, 1, &[]),
        ));
        stream.extend(object(OBJ_CAN_MESSAGE, 1, 0, 1, &can_body(1, 0, 0, 1, &[])));
        // Classic DLC 9 is not representable.
        stream.extend(object(
            OBJ_CAN_MESSAGE,
            1,
            UNIT_1NS,
            1,
            &can_body(1, 0, 9, 1, &[]),
        ));
        let bytes = file_with_container(&stream, METHOD_ZLIB, stream.len() as u32);
        let (frames, stats, _) = read_all(&bytes);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].timestamp.elapsed_ns(), Some(15_000_000));
        assert_eq!(frames[0].value.data(), [1, 2]);
        assert_eq!(frames[1].timestamp.elapsed_ns(), Some(77));
        assert_eq!(frames[1].direction, EventDirection::Tx);
        assert_eq!(frames[1].channel, ChannelId::new(1));
        assert!(frames[1].value.id().is_extended());
        assert_eq!(stats.skipped_objects, 4);
        assert_eq!(stats.diagnostics[0].object_type, OBJ_CAN_ERROR_EXT);
        assert_eq!(stats.diagnostics[0].index, 2);
        assert_eq!(
            stats.diagnostics[3].reason,
            "classic DLC 9..15 is not supported"
        );
    }

    #[test]
    fn top_level_non_container_objects_are_skipped() {
        let mut bytes = file_with_container(&[], METHOD_STORED, 0);
        bytes.extend(object(OBJ_CAN_ERROR_EXT, 1, UNIT_1NS, 0, &[0; 5]));
        let stream = object(OBJ_CAN_MESSAGE, 1, UNIT_1NS, 3, &can_body(1, 0, 0, 1, &[]));
        let second = file_with_container(&stream, METHOD_STORED, stream.len() as u32);
        bytes.extend_from_slice(&second[144..]);
        let (frames, stats, _) = read_all(&bytes);
        assert_eq!(frames.len(), 1);
        assert_eq!(stats.skipped_objects, 1);
        assert_eq!(stats.containers, 2);
    }

    #[test]
    fn diagnostics_are_bounded_but_counting_continues() {
        let stream: Vec<u8> = (0..10)
            .flat_map(|_| object(OBJ_CAN_ERROR_EXT, 1, UNIT_1NS, 0, &[0; 4]))
            .collect();
        let bytes = file_with_container(&stream, METHOD_ZLIB, stream.len() as u32);
        let mut reader = BlfReader::with_options(
            &bytes[..],
            BlfReaderOptions {
                max_diagnostics: 3,
                ..BlfReaderOptions::default()
            },
        )
        .unwrap();
        assert!(reader.next_frame().unwrap().is_none());
        assert_eq!(reader.stats().skipped_objects, 10);
        assert_eq!(reader.stats().diagnostics.len(), 3);
    }

    #[test]
    fn malformed_frames_are_typed_errors() {
        let cases: [(Vec<u8>, MalformedKind); 5] = [
            (can_body(0, 0, 0, 1, &[]), MalformedKind::Channel),
            (can_body(1, 0, 0, 0x800, &[]), MalformedKind::IdOutOfRange),
            (
                can_body(1, 0, 0, ID_EXTENDED | 0x2000_0000, &[]),
                MalformedKind::IdOutOfRange,
            ),
            (can_body(1, 0, 16, 1, &[]), MalformedKind::Dlc),
            (vec![0; 7], MalformedKind::ObjectBody),
        ];
        for (body, expected) in cases {
            let stream = object(OBJ_CAN_MESSAGE, 1, UNIT_1NS, 0, &body);
            let bytes = file_with_container(&stream, METHOD_STORED, stream.len() as u32);
            let mut reader = BlfReader::new(&bytes[..]).unwrap();
            let error = reader.next_frame().unwrap_err();
            assert_eq!(error.kind, BlfErrorKind::Malformed(expected));
            assert_eq!(error.offset, 144);
            assert!(
                reader.next_frame().unwrap().is_none(),
                "reader stops after an error"
            );
        }
        // Time overflow with 10 us ticks.
        let stream = object(
            OBJ_CAN_MESSAGE,
            1,
            UNIT_10US,
            u64::MAX,
            &can_body(1, 0, 0, 1, &[]),
        );
        let bytes = file_with_container(&stream, METHOD_STORED, stream.len() as u32);
        let error = BlfReader::new(&bytes[..])
            .unwrap()
            .next_frame()
            .unwrap_err();
        assert_eq!(
            error.kind,
            BlfErrorKind::Malformed(MalformedKind::TimeOverflow)
        );
    }

    #[test]
    fn fd_object_consistency_is_checked() {
        let mut body = vec![0_u8; 40 + 8];
        body[0] = 1; // channel
        body[1] = 9; // dlc code 9 = 12 bytes
        body[2] = 8; // valid bytes disagree
        body[12..16].copy_from_slice(&FD64_EDL.to_le_bytes());
        let stream = object(OBJ_CAN_FD_MESSAGE_64, 1, UNIT_1NS, 0, &body);
        let bytes = file_with_container(&stream, METHOD_STORED, stream.len() as u32);
        let error = BlfReader::new(&bytes[..])
            .unwrap()
            .next_frame()
            .unwrap_err();
        assert_eq!(error.kind, BlfErrorKind::Malformed(MalformedKind::Length));
        // FD remote frames are skipped, not errors.
        body[12..16].copy_from_slice(&(FD64_EDL | FD64_REMOTE).to_le_bytes());
        let stream = object(OBJ_CAN_FD_MESSAGE_64, 1, UNIT_1NS, 0, &body);
        let bytes = file_with_container(&stream, METHOD_STORED, stream.len() as u32);
        let mut reader = BlfReader::new(&bytes[..]).unwrap();
        assert!(reader.next_frame().unwrap().is_none());
        assert_eq!(reader.stats().skipped_objects, 1);
    }

    #[test]
    fn legacy_fd_message_object_is_read() {
        let mut body = vec![0_u8; 84];
        body[0..2].copy_from_slice(&2_u16.to_le_bytes());
        body[2] = FLAG_TX;
        body[3] = 9; // 12 bytes
        body[4..8].copy_from_slice(&(ID_EXTENDED | 0x1234).to_le_bytes());
        body[13] = FD_EDL | FD_BRS;
        body[14] = 12;
        for (i, byte) in body[20..32].iter_mut().enumerate() {
            *byte = i as u8;
        }
        let stream = object(OBJ_CAN_FD_MESSAGE, 1, UNIT_1NS, 42, &body);
        let bytes = file_with_container(&stream, METHOD_ZLIB, stream.len() as u32);
        let (frames, _, _) = read_all(&bytes);
        assert_eq!(frames.len(), 1);
        let flags = frames[0].value.flags();
        assert!(flags.bit_rate_switch && !flags.error_state_indicator);
        assert_eq!(frames[0].value.data_len(), 12);
        assert_eq!(frames[0].direction, EventDirection::Tx);
        assert_eq!(frames[0].channel, ChannelId::new(1));
    }

    #[test]
    fn corrupt_headers_and_containers_fail_with_offsets() {
        let frames = &sample()[..4];
        let good = write(frames, &BlfWriterOptions::default());
        assert!(BlfReader::new(&b"nope"[..]).is_err());
        assert_eq!(
            BlfReader::new(&b""[..]).err().unwrap().kind,
            BlfErrorKind::BadFileHeader
        );
        assert_eq!(
            BlfReader::new(&good[..60]).err().unwrap().kind,
            BlfErrorKind::Truncated
        );
        let mut bad_size = good.clone();
        bad_size[4..8].copy_from_slice(&10_u32.to_le_bytes());
        assert_eq!(
            BlfReader::new(&bad_size[..]).err().unwrap().kind,
            BlfErrorKind::BadFileHeader
        );

        let first_error = |bytes: &[u8]| {
            let mut reader = BlfReader::new(bytes).unwrap();
            loop {
                match reader.next_frame() {
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("expected an error"),
                    Err(error) => return error,
                }
            }
        };
        let mut sig = good.clone();
        sig[144] = b'X';
        assert_eq!(
            first_error(&sig),
            BlfError {
                offset: 144,
                kind: BlfErrorKind::BadObjectSignature
            }
        );

        let mut method = good.clone();
        method[144 + 16] = 7;
        assert_eq!(
            first_error(&method).kind,
            BlfErrorKind::UnsupportedCompression(7)
        );

        let mut huge = good.clone();
        huge[144 + 24..144 + 28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            first_error(&huge).kind,
            BlfErrorKind::ContainerTooLarge { .. }
        ));

        let mut mismatch = good.clone();
        mismatch[144 + 24] = mismatch[144 + 24].wrapping_add(1);
        assert_eq!(
            first_error(&mismatch).kind,
            BlfErrorKind::ContainerSizeMismatch
        );

        let mut oversized = good.clone();
        oversized[144 + 24] = oversized[144 + 24].wrapping_sub(1);
        assert_eq!(first_error(&oversized).kind, BlfErrorKind::Decompress);

        let mut garbage = good.clone();
        let len = garbage.len();
        for byte in &mut garbage[144 + 34..len.min(144 + 60)] {
            *byte ^= 0xA5;
        }
        assert_eq!(first_error(&garbage).kind, BlfErrorKind::Decompress);

        let mut tiny = good.clone();
        tiny[144 + 8..144 + 12].copy_from_slice(&20_u32.to_le_bytes());
        assert!(matches!(
            first_error(&tiny).kind,
            BlfErrorKind::InvalidObjectSize { .. }
        ));

        // Stored container whose payload is shorter than declared.
        let stream = object(OBJ_CAN_MESSAGE, 1, UNIT_1NS, 0, &can_body(1, 0, 0, 1, &[]));
        let short = file_with_container(&stream, METHOD_STORED, stream.len() as u32 + 8);
        assert_eq!(
            first_error(&short).kind,
            BlfErrorKind::ContainerSizeMismatch
        );
    }

    #[test]
    fn size_limits_are_enforced() {
        let stream = object(OBJ_CAN_ERROR_EXT, 1, UNIT_1NS, 0, &[0; 64]);
        let bytes = file_with_container(&stream, METHOD_STORED, stream.len() as u32);
        let mut reader = BlfReader::with_options(
            &bytes[..],
            BlfReaderOptions {
                max_object_bytes: 64,
                ..BlfReaderOptions::default()
            },
        )
        .unwrap();
        assert!(matches!(
            reader.next_frame().unwrap_err().kind,
            BlfErrorKind::ObjectTooLarge {
                size: 96,
                limit: 64
            }
        ));
        let mut reader = BlfReader::with_options(
            &bytes[..],
            BlfReaderOptions {
                max_container_bytes: 50,
                ..BlfReaderOptions::default()
            },
        )
        .unwrap();
        assert!(matches!(
            reader.next_frame().unwrap_err().kind,
            BlfErrorKind::ContainerTooLarge {
                size: 96,
                limit: 50
            }
        ));
    }

    #[test]
    fn truncation_at_every_length_is_an_error_or_a_clean_prefix() {
        let frames = sample();
        let bytes = write(
            &frames[..12],
            &BlfWriterOptions {
                container_bytes: 150,
                ..BlfWriterOptions::default()
            },
        );
        let full = read_all(&bytes).0;
        for cut in 0..bytes.len() {
            let Ok(mut reader) = BlfReader::new(&bytes[..cut]) else {
                assert!(cut < 144, "header cut at {cut}");
                continue;
            };
            let mut count = 0;
            let outcome = loop {
                match reader.next_frame() {
                    Ok(Some(frame)) => {
                        assert_eq!(frame, full[count]);
                        count += 1;
                    }
                    Ok(None) => break None,
                    Err(error) => break Some(error),
                }
            };
            if let Some(error) = outcome {
                assert!(
                    error.offset <= cut as u64,
                    "offset {} at cut {cut}",
                    error.offset
                );
            } else {
                // A cut on a container boundary (ignoring padding) is a clean end.
                assert!(count <= full.len());
            }
        }
        let cut = bytes.len() - 5;
        let mut reader = BlfReader::new(&bytes[..cut]).unwrap();
        let error = loop {
            match reader.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("truncated container must fail"),
                Err(error) => break error,
            }
        };
        assert_eq!(error.kind, BlfErrorKind::Truncated);
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let frames = sample();
        let seeds = [
            write(
                &frames[..20],
                &BlfWriterOptions {
                    container_bytes: 200,
                    ..BlfWriterOptions::default()
                },
            ),
            write(
                &frames[..20],
                &BlfWriterOptions {
                    container_bytes: 200,
                    compress: false,
                    ..BlfWriterOptions::default()
                },
            ),
        ];
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let options = BlfReaderOptions {
            max_container_bytes: 1 << 20,
            ..BlfReaderOptions::default()
        };
        for round in 0..1500 {
            let mut bytes = seeds[round % 2].clone();
            for _ in 0..=(next() % 6) {
                let at = (next() % bytes.len() as u64) as usize;
                match next() % 3 {
                    0 => bytes[at] ^= 1 << (next() % 8),
                    1 => bytes[at] = next() as u8,
                    _ => bytes.truncate(at.max(1)),
                }
            }
            let Ok(mut reader) = BlfReader::with_options(&bytes[..], options) else {
                continue;
            };
            let mut guard = 0;
            while let Ok(Some(_)) = reader.next_frame() {
                guard += 1;
                assert!(guard < 100_000);
            }
        }
        for input in [&b""[..], b"LOGG", &[0xff; 200][..], &[0; 200][..]] {
            if let Ok(mut reader) = BlfReader::new(input) {
                while let Ok(Some(_)) = reader.next_frame() {}
            }
        }
    }
}
