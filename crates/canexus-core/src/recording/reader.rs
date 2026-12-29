//! Bounded streaming PCAPNG reader for CANexus CAN/CAN FD recordings.
//!
//! The reader decodes the SocketCAN (`LINKTYPE_CAN_SOCKETCAN`, 227) enhanced
//! packet blocks emitted by [`super::pcapng::PcapNgWriter`] into the existing
//! typed [`Observed<CanFrame>`] model. Unknown block types are skipped.
//! Memory use is bounded by the configured maximum block size and a fixed
//! interface table; it never grows with file length. Hostile input yields
//! typed errors carrying the byte offset of the offending block and never
//! panics.
//!
//! Framing errors (bad magic, invalid lengths, truncation, I/O) are fatal.
//! Packet-content errors (for example a malformed SocketCAN payload inside a
//! well-framed block) are recoverable: the next call continues after the
//! block. A truncated final block is reported as [`ReadErrorKind::Truncated`]
//! and means an incomplete recording; every preceding frame has already been
//! delivered. Related requirements: REQ-LOG-001 (interoperable standard
//! format) and REQ-TRACE-046/047/048, REQ-CAN-007/010 (offline pages, seek).

use std::{
    fmt,
    io::{self, Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use crate::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    recording::replay::FrameSource,
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const BLOCK_SHB: u32 = 0x0a0d_0d0a;
const BLOCK_IDB: u32 = 1;
const BLOCK_EPB: u32 = 6;
const BYTE_ORDER_MAGIC: u32 = 0x1a2b_3c4d;
const LINKTYPE_CAN_SOCKETCAN: u16 = 227;
const MAX_NAME_BYTES: usize = 64;
const MAX_COMMENT_BYTES: usize = 512;

/// Cooperative cancellation shared between a controlling thread and a
/// long-running index build or replay engine.
#[derive(Clone, Debug, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    /// Creates a token in the not-cancelled state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation. Idempotent and never blocks.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Returns true once cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// The flag, for scans that take one.
    pub(crate) fn flag(&self) -> &AtomicBool {
        &self.0
    }
}

/// Resource limits applied while reading untrusted files.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReaderLimits {
    /// Largest accepted block, including its 12 framing bytes.
    pub max_block_bytes: u32,
    /// Largest accepted interface table per section.
    pub max_interfaces: usize,
}

impl Default for ReaderLimits {
    fn default() -> Self {
        Self {
            max_block_bytes: 1 << 20,
            max_interfaces: 4096,
        }
    }
}

/// Failure classification; see [`ReadError::offset`] for the location.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadErrorKind {
    /// Underlying I/O failure.
    Io(io::ErrorKind),
    /// The stream contains no bytes at all.
    EmptyFile,
    /// The first block is not a PCAPNG section header.
    NotPcapng,
    /// The section header byte-order magic is neither endianness.
    BadByteOrderMagic,
    /// Only PCAPNG major version 1 is supported.
    UnsupportedVersion {
        /// Major version found.
        major: u16,
        /// Minor version found.
        minor: u16,
    },
    /// A block declares a length beyond the configured limit.
    BlockTooLarge {
        /// Declared length.
        length: u32,
        /// Configured limit.
        limit: u32,
    },
    /// A block length is below 12 or not a multiple of four.
    InvalidBlockLength {
        /// Declared length.
        length: u32,
    },
    /// Leading and trailing block lengths differ.
    LengthMismatch {
        /// Leading length.
        leading: u32,
        /// Trailing length.
        trailing: u32,
    },
    /// The stream ended inside a block: the recording is incomplete.
    Truncated,
    /// A block body is structurally invalid.
    InvalidBlock(&'static str),
    /// More interfaces than [`ReaderLimits::max_interfaces`].
    TooManyInterfaces,
    /// A packet references an interface that was not declared.
    UnknownInterface(u32),
    /// A CAN packet payload is malformed (recoverable).
    InvalidPacket(&'static str),
    /// Index or seek requested outside the retained tables.
    InvalidSeek,
    /// The operation was cancelled through its [`CancelToken`].
    Cancelled,
}

/// A typed reader error with the byte offset of the offending block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadError {
    /// Offset of the start of the block (or of the failed operation).
    pub offset: u64,
    /// What went wrong.
    pub kind: ReadErrorKind,
}

impl ReadError {
    /// True for framing failures after which the stream cannot be continued.
    #[must_use]
    pub const fn is_fatal(&self) -> bool {
        !matches!(self.kind, ReadErrorKind::InvalidPacket(_))
    }

    /// True when the file ended inside a block (incomplete recording).
    #[must_use]
    pub const fn is_truncated(&self) -> bool {
        matches!(self.kind, ReadErrorKind::Truncated)
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "pcapng read error at byte {}: {:?}",
            self.offset, self.kind
        )
    }
}

impl std::error::Error for ReadError {}

/// One declared capture interface.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InterfaceInfo {
    /// Pcap link type.
    pub link_type: u16,
    /// Source decoded from the CANexus interface name, or 0 for foreign files.
    pub source: SourceId,
    /// Channel decoded from the name, or the interface index.
    pub channel: ChannelId,
    /// Interface name, truncated to a fixed bound.
    pub name: String,
    ts_units_per_second: Option<u128>,
}

impl InterfaceInfo {
    /// Timestamp ticks per second, when the interface declared a resolution.
    pub(crate) const fn ticks_per_second(&self) -> Option<u128> {
        self.ts_units_per_second
    }

    /// Rebuilds an interface from persisted parts (see `index_cache`).
    pub(crate) const fn from_parts(
        link_type: u16,
        source: SourceId,
        channel: ChannelId,
        name: String,
        ts_units_per_second: Option<u128>,
    ) -> Self {
        Self {
            link_type,
            source,
            channel,
            name,
            ts_units_per_second,
        }
    }
}

impl TableSnapshot {
    /// Byte order and interfaces, for persistence (see `index_cache`).
    pub(crate) fn parts(&self) -> (bool, &[InterfaceInfo]) {
        (self.little_endian, &self.interfaces)
    }

    /// Rebuilds a snapshot from persisted parts.
    pub(crate) fn from_parts(little_endian: bool, interfaces: Vec<InterfaceInfo>) -> Self {
        Self {
            little_endian,
            interfaces: Arc::from(interfaces),
        }
    }
}

/// One decoded recorded frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordedFrame {
    /// The typed observation. Original ticks are preserved when the packet
    /// carries a `canexus-v1` comment; otherwise a synthetic nanosecond
    /// timestamp in clock domain 0 is derived from the block timestamp.
    pub observed: Observed<CanFrame>,
    /// Original MDF4 source metadata when replaying a native indexed run.
    /// Other recording sources leave this unset.
    pub original_provenance: Option<super::mdf4::provenance::OriginalProvenance>,
    /// Replay timeline in nanoseconds (the PCAPNG block timestamp).
    pub timeline_ns: u64,
    /// Byte offset of the block in its file.
    pub offset: u64,
}

/// Counters that describe what was not delivered as a frame.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReaderStats {
    /// Frames delivered.
    pub frames: u64,
    /// Blocks of unknown or unused type that were skipped.
    pub skipped_blocks: u64,
    /// Packets on unsupported link types or CAN error frames.
    pub unsupported_packets: u64,
}

/// Interface table valid at an index position (shared, immutable).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableSnapshot {
    little_endian: bool,
    interfaces: Arc<[InterfaceInfo]>,
}

impl TableSnapshot {
    /// Interfaces declared in this indexed PCAPNG table, not a traffic inventory.
    #[must_use]
    pub fn interfaces(&self) -> &[InterfaceInfo] {
        &self.interfaces
    }
}

/// A bounded streaming PCAPNG reader.
pub struct PcapNgReader<R> {
    inner: R,
    limits: ReaderLimits,
    offset: u64,
    little_endian: bool,
    seen_header: bool,
    interfaces: Vec<InterfaceInfo>,
    body: Vec<u8>,
    ordinal: u64,
    cancel: Option<CancelToken>,
    failed: bool,
    stats: ReaderStats,
    table_version: u64,
}

fn rd16(little: bool, bytes: &[u8]) -> u16 {
    let raw = [bytes[0], bytes[1]];
    if little {
        u16::from_le_bytes(raw)
    } else {
        u16::from_be_bytes(raw)
    }
}

fn rd32(little: bool, bytes: &[u8]) -> u32 {
    let raw = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if little {
        u32::from_le_bytes(raw)
    } else {
        u32::from_be_bytes(raw)
    }
}

impl<R: Read> PcapNgReader<R> {
    /// Wraps a stream positioned at the start of a PCAPNG file.
    pub fn new(inner: R) -> Self {
        Self::with_limits(inner, ReaderLimits::default())
    }

    /// Wraps a stream with explicit resource limits.
    pub fn with_limits(inner: R, limits: ReaderLimits) -> Self {
        Self {
            inner,
            limits,
            offset: 0,
            little_endian: true,
            seen_header: false,
            interfaces: Vec::new(),
            body: Vec::new(),
            ordinal: 0,
            cancel: None,
            failed: false,
            stats: ReaderStats::default(),
            table_version: 0,
        }
    }

    /// Installs a token checked before every block, so skipping a long run
    /// of unknown blocks is also cancellable. Cancellation is a fatal
    /// [`ReadErrorKind::Cancelled`].
    pub fn set_cancel(&mut self, token: CancelToken) {
        self.cancel = Some(token);
    }

    /// Sets the ordinal assigned to the next frame (used as the fallback
    /// event sequence for files without CANexus comments).
    pub fn set_ordinal(&mut self, ordinal: u64) {
        self.ordinal = ordinal;
    }

    /// Current byte offset of the next block.
    #[must_use]
    pub const fn offset(&self) -> u64 {
        self.offset
    }

    /// Counters for blocks not delivered as frames.
    #[must_use]
    pub const fn stats(&self) -> ReaderStats {
        self.stats
    }

    /// Interfaces of the current section.
    #[must_use]
    pub fn interfaces(&self) -> &[InterfaceInfo] {
        &self.interfaces
    }

    /// Changes whenever the interface table changes (section/interface block).
    #[must_use]
    pub const fn table_version(&self) -> u64 {
        self.table_version
    }

    /// Snapshot of the current table for later [`PcapNgReader::restore`].
    #[must_use]
    pub fn snapshot(&self) -> TableSnapshot {
        TableSnapshot {
            little_endian: self.little_endian,
            interfaces: Arc::from(self.interfaces.clone()),
        }
    }

    fn fail(&mut self, offset: u64, kind: ReadErrorKind) -> ReadError {
        self.failed = true;
        ReadError { offset, kind }
    }

    /// Reads until `buf` is full or EOF; returns bytes read.
    fn read_up_to(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut filled = 0;
        while filled < buf.len() {
            match self.inner.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(filled)
    }

    /// Reads the next block body into `self.body`. Returns the block type and
    /// start offset, or `None` at a clean end of stream.
    fn read_block(&mut self) -> Result<Option<(u32, u64)>, ReadError> {
        let start = self.offset;
        let mut header = [0_u8; 8];
        let got = self
            .read_up_to(&mut header)
            .map_err(|e| self.fail(start, ReadErrorKind::Io(e.kind())))?;
        if got == 0 {
            if self.seen_header {
                return Ok(None);
            }
            return Err(self.fail(start, ReadErrorKind::EmptyFile));
        }
        if !self.seen_header && got >= 4 && header[..4] != BLOCK_SHB.to_le_bytes() {
            return Err(self.fail(start, ReadErrorKind::NotPcapng));
        }
        if got < 8 {
            return Err(self.fail(start, ReadErrorKind::Truncated));
        }
        let is_shb = header[..4] == BLOCK_SHB.to_le_bytes();
        let mut prefix = Vec::new();
        if is_shb {
            let mut magic = [0_u8; 4];
            let got = self
                .read_up_to(&mut magic)
                .map_err(|e| self.fail(start, ReadErrorKind::Io(e.kind())))?;
            if got < 4 {
                return Err(self.fail(start, ReadErrorKind::Truncated));
            }
            self.little_endian = match u32::from_le_bytes(magic) {
                BYTE_ORDER_MAGIC => true,
                0x4d3c_2b1a => false,
                _ => return Err(self.fail(start, ReadErrorKind::BadByteOrderMagic)),
            };
            prefix.extend_from_slice(&magic);
        }
        let little = self.little_endian;
        let kind = rd32(little, &header[..4]);
        let length = rd32(little, &header[4..8]);
        if length < 12 || !length.is_multiple_of(4) || (is_shb && length < 28) {
            return Err(self.fail(start, ReadErrorKind::InvalidBlockLength { length }));
        }
        if length > self.limits.max_block_bytes {
            return Err(self.fail(
                start,
                ReadErrorKind::BlockTooLarge {
                    length,
                    limit: self.limits.max_block_bytes,
                },
            ));
        }
        let remaining = u64::from(length) - 12 - prefix.len() as u64;
        self.body.clear();
        self.body.extend_from_slice(&prefix);
        // `take` + `read_to_end` grows only as data actually arrives, so a
        // hostile length on a short file allocates nothing beyond the file.
        let mut limited = (&mut self.inner).take(remaining);
        let read = limited.read_to_end(&mut self.body).map_err(|e| ReadError {
            offset: start,
            kind: ReadErrorKind::Io(e.kind()),
        });
        let read = match read {
            Ok(n) => n as u64,
            Err(e) => {
                self.failed = true;
                return Err(e);
            }
        };
        if read < remaining {
            return Err(self.fail(start, ReadErrorKind::Truncated));
        }
        let mut trailing = [0_u8; 4];
        let got = self
            .read_up_to(&mut trailing)
            .map_err(|e| self.fail(start, ReadErrorKind::Io(e.kind())))?;
        if got < 4 {
            return Err(self.fail(start, ReadErrorKind::Truncated));
        }
        let trailing = rd32(little, &trailing);
        if trailing != length {
            return Err(self.fail(
                start,
                ReadErrorKind::LengthMismatch {
                    leading: length,
                    trailing,
                },
            ));
        }
        self.seen_header = true;
        self.offset = start + u64::from(length);
        Ok(Some((kind, start)))
    }

    fn parse_section(&mut self, start: u64) -> Result<(), ReadError> {
        // Body: magic(4) major(2) minor(2) section length(8) options.
        let little = self.little_endian;
        if self.body.len() < 16 {
            return Err(self.fail(start, ReadErrorKind::InvalidBlock("short section header")));
        }
        let major = rd16(little, &self.body[4..]);
        let minor = rd16(little, &self.body[6..]);
        if major != 1 {
            return Err(self.fail(start, ReadErrorKind::UnsupportedVersion { major, minor }));
        }
        self.interfaces.clear();
        self.table_version += 1;
        Ok(())
    }

    fn parse_interface(&mut self, start: u64) -> Result<(), ReadError> {
        let little = self.little_endian;
        if self.body.len() < 8 {
            return Err(self.fail(start, ReadErrorKind::InvalidBlock("short interface block")));
        }
        if self.interfaces.len() >= self.limits.max_interfaces {
            return Err(self.fail(start, ReadErrorKind::TooManyInterfaces));
        }
        let link_type = rd16(little, &self.body);
        let index = self.interfaces.len() as u32;
        let mut name = String::new();
        let mut resolution: u8 = 6; // PCAPNG default: microseconds.
        let mut bad = None;
        let walked = walk_options(little, &self.body[8..], |code, value| match code {
            2 => {
                let cut = &value[..value.len().min(MAX_NAME_BYTES)];
                name = String::from_utf8_lossy(cut).into_owned();
            }
            9 => match value {
                [byte] => resolution = *byte,
                _ => bad = Some("invalid timestamp resolution option"),
            },
            _ => {}
        });
        if let Err(message) = walked {
            return Err(self.fail(start, ReadErrorKind::InvalidBlock(message)));
        }
        if let Some(message) = bad {
            return Err(self.fail(start, ReadErrorKind::InvalidBlock(message)));
        }
        let units = if resolution & 0x80 == 0 {
            (resolution <= 30).then(|| 10_u128.pow(u32::from(resolution)))
        } else {
            let shift = resolution & 0x7f;
            (shift <= 64).then(|| 1_u128 << shift)
        };
        let (source, channel) =
            parse_interface_name(&name).unwrap_or((SourceId::new(0), ChannelId::new(index)));
        self.interfaces.push(InterfaceInfo {
            link_type,
            source,
            channel,
            name,
            ts_units_per_second: units,
        });
        self.table_version += 1;
        Ok(())
    }

    /// Returns the next decoded frame, `Ok(None)` at a clean end of stream.
    ///
    /// After a fatal error the reader returns `Ok(None)`.
    pub fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        loop {
            if self.failed {
                return Ok(None);
            }
            if self.cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                let offset = self.offset;
                return Err(self.fail(offset, ReadErrorKind::Cancelled));
            }
            let Some((kind, start)) = self.read_block()? else {
                return Ok(None);
            };
            match kind {
                BLOCK_SHB => self.parse_section(start)?,
                BLOCK_IDB => self.parse_interface(start)?,
                BLOCK_EPB => {
                    if let Some(frame) = self.decode_packet(start)? {
                        self.stats.frames += 1;
                        return Ok(Some(frame));
                    }
                }
                _ => self.stats.skipped_blocks += 1,
            }
        }
    }

    fn decode_packet(&mut self, start: u64) -> Result<Option<RecordedFrame>, ReadError> {
        let little = self.little_endian;
        let recoverable = |kind| ReadError {
            offset: start,
            kind,
        };
        if self.body.len() < 20 {
            return Err(self.fail(start, ReadErrorKind::InvalidBlock("short packet block")));
        }
        let interface_id = rd32(little, &self.body);
        let ticks = (u64::from(rd32(little, &self.body[4..])) << 32)
            | u64::from(rd32(little, &self.body[8..]));
        let captured = rd32(little, &self.body[12..]);
        let padded = u64::from(captured).next_multiple_of(4);
        if padded > (self.body.len() - 20) as u64 {
            return Err(self.fail(
                start,
                ReadErrorKind::InvalidBlock("captured length exceeds block"),
            ));
        }
        let data_end = 20 + captured as usize;
        let options_start = 20 + padded as usize;
        let Some(interface) = self.interfaces.get(interface_id as usize) else {
            return Err(self.fail(start, ReadErrorKind::UnknownInterface(interface_id)));
        };
        if interface.link_type != LINKTYPE_CAN_SOCKETCAN {
            self.stats.unsupported_packets += 1;
            return Ok(None);
        }
        let (source, channel) = (interface.source, interface.channel);
        let Some(units) = interface.ts_units_per_second else {
            return Err(recoverable(ReadErrorKind::InvalidPacket(
                "unsupported timestamp resolution",
            )));
        };
        let Some(timeline_ns) = ticks_to_ns(ticks, units) else {
            return Err(recoverable(ReadErrorKind::InvalidPacket(
                "timestamp out of range",
            )));
        };
        let mut direction = EventDirection::Rx;
        let mut comment = [0_u8; MAX_COMMENT_BYTES];
        let mut comment_len = None;
        let walked = walk_options(
            little,
            &self.body[options_start..],
            |code, value| match code {
                1 if comment_len.is_none() && value.len() <= MAX_COMMENT_BYTES => {
                    comment[..value.len()].copy_from_slice(value);
                    comment_len = Some(value.len());
                }
                2 if value.len() == 4 && rd32(little, value) & 3 == 2 => {
                    direction = EventDirection::Tx;
                }
                _ => {}
            },
        );
        if let Err(message) = walked {
            return Err(self.fail(start, ReadErrorKind::InvalidBlock(message)));
        }
        let packet = &self.body[20..data_end];
        let frame = match decode_socketcan(packet) {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                self.stats.unsupported_packets += 1;
                return Ok(None);
            }
            Err(message) => return Err(recoverable(ReadErrorKind::InvalidPacket(message))),
        };
        let ordinal = self.ordinal;
        self.ordinal += 1;
        let parsed = match comment_len {
            Some(len) => parse_comment(&comment[..len]),
            None => Ok(None),
        };
        let (sequence, timestamp) = match parsed {
            Ok(Some(parsed)) => parsed,
            Ok(None) => (
                ordinal,
                EventTimestamp::new(
                    timeline_ns,
                    ClockDomainId::new(0),
                    TimestampResolution::new(1, 1).expect("nonzero resolution"),
                    TimestampOrigin::Imported,
                    TimestampQuality::Uncorrelated,
                ),
            ),
            Err(message) => return Err(recoverable(ReadErrorKind::InvalidPacket(message))),
        };
        Ok(Some(RecordedFrame {
            observed: Observed {
                id: RawEventId { source, sequence },
                channel,
                timestamp,
                direction,
                value: frame,
            },
            original_provenance: None,
            timeline_ns,
            offset: start,
        }))
    }
}

impl<R: Read + Seek> PcapNgReader<R> {
    /// Repositions at a block boundary previously reported as a frame offset,
    /// restoring the interface table that was valid there and the frame
    /// ordinal (an [`IndexEntry::ordinal`], plus any caller base).
    pub fn restore(
        &mut self,
        snapshot: &TableSnapshot,
        offset: u64,
        ordinal: u64,
    ) -> Result<(), ReadError> {
        self.inner
            .seek(SeekFrom::Start(offset))
            .map_err(|e| ReadError {
                offset,
                kind: ReadErrorKind::Io(e.kind()),
            })?;
        self.offset = offset;
        self.ordinal = ordinal;
        self.little_endian = snapshot.little_endian;
        self.interfaces = snapshot.interfaces.to_vec();
        self.table_version += 1;
        self.seen_header = true;
        self.failed = false;
        Ok(())
    }
}

type OptionResult = Result<(), &'static str>;

/// Walks a PCAPNG option list; stops at `opt_endofopt` or the slice end.
fn walk_options<'a>(
    little: bool,
    mut bytes: &'a [u8],
    mut visit: impl FnMut(u16, &'a [u8]),
) -> OptionResult {
    while bytes.len() >= 4 {
        let code = rd16(little, bytes);
        let length = usize::from(rd16(little, &bytes[2..]));
        if code == 0 {
            return Ok(());
        }
        let padded = length.next_multiple_of(4);
        if bytes.len() < 4 + padded {
            return Err("option exceeds block");
        }
        visit(code, &bytes[4..4 + length]);
        bytes = &bytes[4 + padded..];
    }
    if bytes.is_empty() {
        Ok(())
    } else {
        Err("trailing option bytes")
    }
}

fn parse_interface_name(name: &str) -> Option<(SourceId, ChannelId)> {
    let rest = name.strip_prefix("source-")?;
    let (source, channel) = rest.split_once("/channel-")?;
    Some((
        SourceId::new(source.parse().ok()?),
        ChannelId::new(channel.parse().ok()?),
    ))
}

fn ticks_to_ns(ticks: u64, units_per_second: u128) -> Option<u64> {
    let ns = u128::from(ticks).checked_mul(1_000_000_000)? / units_per_second;
    u64::try_from(ns).ok()
}

/// Decodes a SocketCAN packet; `Ok(None)` for CAN error frames.
fn decode_socketcan(packet: &[u8]) -> Result<Option<CanFrame>, &'static str> {
    let fd = match packet.len() {
        16 => false,
        72 => true,
        _ => return Err("unexpected SocketCAN packet length"),
    };
    let raw = u32::from_be_bytes([packet[0], packet[1], packet[2], packet[3]]);
    if raw & 0x2000_0000 != 0 {
        return Ok(None);
    }
    let extended = raw & 0x8000_0000 != 0;
    let remote = raw & 0x4000_0000 != 0;
    let id = if extended {
        CanId::extended(raw & 0x1fff_ffff)
    } else if raw & 0x1fff_f800 != 0 {
        None
    } else {
        CanId::standard((raw & 0x7ff) as u16)
    }
    .ok_or("invalid CAN identifier")?;
    let length = packet[4];
    let (flags, dlc, payload): (CanFrameFlags, u8, &[u8]) = if fd {
        if remote {
            return Err("remote CAN FD frame");
        }
        let dlc = (0..=15_u8)
            .find(|&dlc| payload_len_from_dlc(CanFormat::Fd, dlc) == Some(length))
            .ok_or("invalid CAN FD length")?;
        let flags = CanFrameFlags {
            format: CanFormat::Fd,
            bit_rate_switch: packet[5] & 1 != 0,
            error_state_indicator: packet[5] & 2 != 0,
            remote: false,
        };
        (flags, dlc, &packet[8..8 + usize::from(length)])
    } else {
        if length > 8 {
            return Err("invalid classic CAN length");
        }
        let flags = CanFrameFlags {
            remote,
            ..CanFrameFlags::CLASSIC
        };
        let payload = if remote {
            &packet[8..8]
        } else {
            &packet[8..8 + usize::from(length)]
        };
        (flags, length, payload)
    };
    CanFrame::new(id, flags, dlc, payload)
        .map(Some)
        .map_err(|_| "inconsistent CAN frame")
}

type ParsedComment = (u64, EventTimestamp);

/// Parses the writer's `canexus-v1` packet comment. `Ok(None)` when the
/// comment belongs to another tool.
fn parse_comment(bytes: &[u8]) -> Result<Option<ParsedComment>, &'static str> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(None);
    };
    let Some(rest) = text.strip_prefix("canexus-v1 ") else {
        return Ok(None);
    };
    const BAD: &str = "malformed canexus-v1 comment";
    let (mut sequence, mut ticks, mut domain, mut tick_ns) = (None, None, None, None);
    let (mut origin, mut quality) = (None, None);
    for field in rest.split(' ') {
        let (key, value) = field.split_once('=').ok_or(BAD)?;
        match key {
            "sequence" => sequence = value.parse::<u64>().ok(),
            "ticks" => ticks = value.parse::<u64>().ok(),
            "domain" => domain = value.parse::<u64>().ok(),
            "tick_ns" => {
                tick_ns = value
                    .split_once('/')
                    .and_then(|(n, d)| TimestampResolution::new(n.parse().ok()?, d.parse().ok()?));
            }
            "origin" => {
                origin = TimestampOrigin::from_name(value);
            }
            "quality" => {
                quality = match value {
                    "Uncorrelated" => Some(TimestampQuality::Uncorrelated),
                    "Estimated" => Some(TimestampQuality::Estimated),
                    "Synchronized" => Some(TimestampQuality::Synchronized),
                    "Discontinuous" => Some(TimestampQuality::Discontinuous),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    match (sequence, ticks, domain, tick_ns, origin, quality) {
        (Some(s), Some(t), Some(d), Some(r), Some(o), Some(q)) => Ok(Some((
            s,
            EventTimestamp::new(t, ClockDomainId::new(d), r, o, q),
        ))),
        _ => Err(BAD),
    }
}

/// Parameters of the sparse index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexConfig {
    /// Initial number of frames between entries; doubles on decimation.
    pub stride: u64,
    /// Maximum retained entries per file (at least 2).
    pub max_entries: usize,
    /// Maximum distinct interface-table snapshots per file (default 16).
    /// A snapshot is taken when an indexed frame follows a section or
    /// interface block; a file exceeding the limit fails with
    /// [`IndexError::TooManyTables`] instead of using unbounded memory.
    pub max_tables: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            stride: 1024,
            max_entries: 4096,
            max_tables: 16,
        }
    }
}

/// One sparse index point: a frame's timeline value and block offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexEntry {
    /// Zero-based ordinal of the frame within the file.
    pub ordinal: u64,
    /// Timeline of that frame.
    pub timeline_ns: u64,
    /// Byte offset of its block.
    pub offset: u64,
    /// Index into [`FileIndex::tables`].
    pub table: u32,
}

/// Bounded sparse index of one file, built in a single pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileIndex {
    /// Retained entries in file order.
    pub entries: Vec<IndexEntry>,
    /// Interface tables referenced by entries.
    pub tables: Vec<TableSnapshot>,
    /// Frames decoded.
    pub frames: u64,
    /// Smallest and largest timeline seen.
    pub bounds: Option<(u64, u64)>,
    /// True when timelines never decreased (seek is then exact).
    pub ordered: bool,
    /// Recoverable packet errors skipped while indexing.
    pub invalid_packets: u64,
    /// True when the final block was truncated (incomplete recording).
    pub truncated: bool,
    /// File length when indexed, used to detect stale indexes.
    pub file_len: u64,
    /// Effective stride after decimation.
    pub stride: u64,
}

impl FileIndex {
    /// Entry from which a forward scan reaches the first frame at or after
    /// `timeline_ns`. Always the last entry strictly earlier than the target.
    #[must_use]
    pub fn locate(&self, timeline_ns: u64) -> Option<&IndexEntry> {
        let after = self
            .entries
            .partition_point(|e| e.timeline_ns < timeline_ns);
        self.entries.get(after.saturating_sub(1))
    }
}

/// Failure while building an index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexError {
    /// Fatal read failure (truncation is not an error here).
    Read(ReadError),
    /// More table snapshots than allowed.
    TooManyTables,
    /// Invalid configuration.
    InvalidConfig,
    /// Cancelled by token.
    Cancelled,
}

/// Builds a [`FileIndex`] in one pass using constant memory per entry.
///
/// `file_len` is recorded verbatim for stale detection.
pub fn build_index<R: Read>(
    reader: &mut PcapNgReader<R>,
    config: IndexConfig,
    file_len: u64,
    cancel: &CancelToken,
) -> Result<FileIndex, IndexError> {
    if config.stride == 0 || config.max_entries < 2 || config.max_tables == 0 {
        return Err(IndexError::InvalidConfig);
    }
    let mut index = FileIndex {
        entries: Vec::new(),
        tables: Vec::new(),
        frames: 0,
        bounds: None,
        ordered: true,
        invalid_packets: 0,
        truncated: false,
        file_len,
        stride: config.stride,
    };
    reader.set_cancel(cancel.clone());
    let mut table_version = None;
    let mut last = 0_u64;
    loop {
        if cancel.is_cancelled() {
            return Err(IndexError::Cancelled);
        }
        let frame = match reader.next_frame() {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(error) if error.is_truncated() => {
                index.truncated = true;
                break;
            }
            Err(error) if error.kind == ReadErrorKind::Cancelled => {
                return Err(IndexError::Cancelled);
            }
            Err(error) if !error.is_fatal() => {
                index.invalid_packets += 1;
                continue;
            }
            Err(error) => return Err(IndexError::Read(error)),
        };
        let ordinal = index.frames;
        index.frames += 1;
        let ts = frame.timeline_ns;
        if ordinal > 0 && ts < last {
            index.ordered = false;
        }
        last = ts;
        index.bounds = Some(match index.bounds {
            None => (ts, ts),
            Some((lo, hi)) => (lo.min(ts), hi.max(ts)),
        });
        if ordinal.is_multiple_of(index.stride) {
            if table_version != Some(reader.table_version()) {
                if index.tables.len() >= config.max_tables {
                    return Err(IndexError::TooManyTables);
                }
                index.tables.push(reader.snapshot());
                table_version = Some(reader.table_version());
            }
            if index.entries.len() >= config.max_entries {
                let mut keep = 0_usize;
                index.entries.retain(|_| {
                    keep += 1;
                    keep % 2 == 1
                });
                index.stride = index.stride.saturating_mul(2);
            }
            if ordinal.is_multiple_of(index.stride) {
                index.entries.push(IndexEntry {
                    ordinal,
                    timeline_ns: ts,
                    offset: frame.offset,
                    table: (index.tables.len() - 1) as u32,
                });
            }
        }
    }
    Ok(index)
}

/// A seekable single-file frame source backed by a [`FileIndex`].
pub struct FileSource<R> {
    reader: PcapNgReader<R>,
    index: FileIndex,
    stash: Option<RecordedFrame>,
}

impl<R: Read + Seek> FileSource<R> {
    /// Pairs a reader with an index built from the same file.
    pub fn new(reader: PcapNgReader<R>, index: FileIndex) -> Self {
        Self {
            reader,
            index,
            stash: None,
        }
    }

    /// Installs a token that cancels seeks and reads.
    pub fn set_cancel(&mut self, token: CancelToken) {
        self.reader.set_cancel(token);
    }

    /// The index in use.
    #[must_use]
    pub const fn index(&self) -> &FileIndex {
        &self.index
    }

    /// Underlying reader counters.
    #[must_use]
    pub const fn stats(&self) -> ReaderStats {
        self.reader.stats()
    }
}

impl<R: Read + Seek> FrameSource for FileSource<R> {
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        if let Some(frame) = self.stash.take() {
            return Ok(Some(frame));
        }
        self.reader.next_frame()
    }

    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
        self.stash = None;
        // Unordered timelines cannot be bisected: scan from the first frame.
        let entry = if self.index.ordered {
            self.index.locate(timeline_ns)
        } else {
            self.index.entries.first()
        };
        let Some(entry) = entry.copied() else {
            // Empty index: nothing to position.
            return Ok(());
        };
        let table = self
            .index
            .tables
            .get(entry.table as usize)
            .ok_or(ReadError {
                offset: entry.offset,
                kind: ReadErrorKind::InvalidSeek,
            })?
            .clone();
        self.reader.restore(&table, entry.offset, entry.ordinal)?;
        loop {
            match self.reader.next_frame() {
                Ok(Some(frame)) if frame.timeline_ns < timeline_ns => {}
                Ok(Some(frame)) => {
                    self.stash = Some(frame);
                    return Ok(());
                }
                Ok(None) => return Ok(()),
                Err(error) if !error.is_fatal() => {}
                Err(error) if error.is_truncated() => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    }

    fn bounds(&self) -> Option<(u64, u64)> {
        self.index.bounds
    }
}
