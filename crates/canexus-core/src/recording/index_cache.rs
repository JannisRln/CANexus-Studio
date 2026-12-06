//! Persisted, versioned index cache with an explicit stale policy.
//!
//! A [`FileIndex`] or [`SetIndex`] can be stored in a caller-supplied cache
//! directory so that reopening a large recording does not rescan it. The
//! core never chooses an operating-system directory and never writes next to
//! a recording or into a project directory; the caller passes `cache_dir`.
//!
//! # Cache file
//!
//! The file name is `index-<hash>.cnxidx`, where `<hash>` is the 64-bit
//! FNV-1a hash (offset basis `0xcbf29ce484222325`, prime `0x100000001b3`) of
//! the entry kind byte followed by the UTF-8 canonical recording path. The
//! full canonical path is also stored in the file, so a hash collision is
//! detected as [`StaleReason::PathMismatch`] rather than trusted.
//!
//! The layout is little-endian: magic `CNXIDX\0\0`, `u32` version
//! ([`CACHE_VERSION`]), `u8` kind, path (`u32` length + bytes), the
//! [`IndexConfig`] the index was built with, the per-file identities, the
//! index payload, and a trailing 64-bit FNV-1a checksum of every preceding
//! byte. Identity per file: segment number, length, modification time (when
//! the platform provides it), and FNV-1a fingerprints of the first and last
//! up to [`FINGERPRINT_BYTES`] bytes.
//!
//! # Policy
//!
//! Any identity or configuration difference yields [`CacheLookup::Stale`].
//! An unknown or newer version, truncated, oversized or corrupt cache yields
//! [`CacheLookup::Invalid`]. Both are cache misses: the caller rebuilds.
//! Decoding is bounded: counts are limited by the requested
//! [`IndexConfig`], [`ReaderLimits`], [`MAX_SEGMENTS`] and
//! [`MAX_SET_INDEX_ENTRIES`] before any allocation, and the file size is
//! capped at [`MAX_CACHE_BYTES`]. Saving writes a unique temporary file in
//! the cache directory and renames it; a failed save is reported and
//! non-fatal. Related requirements: REQ-TRACE-046/047 (Proposed).

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::UNIX_EPOCH,
};

use super::{
    reader::{
        build_index, CancelToken, FileIndex, IndexConfig, IndexEntry, IndexError, InterfaceInfo,
        PcapNgReader, ReaderLimits, TableSnapshot,
    },
    segments::{SegmentSet, SetError, SetIndex, MAX_SEGMENTS, MAX_SET_INDEX_ENTRIES},
};
use crate::{event::ChannelId, SourceId};

/// Current cache format version. Other versions are never trusted.
pub const CACHE_VERSION: u32 = 1;
/// Number of bytes fingerprinted at each end of a file.
pub const FINGERPRINT_BYTES: usize = 64 * 1024;
/// Largest cache file that will be read.
pub const MAX_CACHE_BYTES: u64 = 128 * 1024 * 1024;

const MAGIC: [u8; 8] = *b"CNXIDX\0\0";
const MAX_PATH_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 64;
const ENTRY_BYTES: usize = 28;
const IDENTITY_BYTES: usize = 8 + 8 + 1 + 8 + 4 + 8 + 8;
const INTERFACE_MIN_BYTES: usize = 2 + 8 + 4 + 4 + 1;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// Which kind of index a cache file holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    File = 1,
    Set = 2,
}

/// Incremental 64-bit FNV-1a hash.
struct Fnv(u64);

impl Fnv {
    const fn new() -> Self {
        Self(FNV_OFFSET)
    }

    fn update(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
        }
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    let mut hash = Fnv::new();
    hash.update(bytes);
    hash.0
}

/// Why a cache could not be read or written. Always a cache miss.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheError {
    /// Filesystem failure.
    Io(io::ErrorKind),
    /// The file does not start with the cache magic.
    BadMagic,
    /// Written by an unknown or newer format version.
    UnsupportedVersion(u32),
    /// Ends before the encoded content does.
    Truncated,
    /// Larger than [`MAX_CACHE_BYTES`].
    TooLarge,
    /// Checksum mismatch or a field that violates a bound or invariant.
    Corrupt,
}

/// Which identity or configuration check failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StaleReason {
    /// The stored canonical path differs (hash collision or moved file).
    PathMismatch,
    /// File index versus set index.
    KindMismatch,
    /// Built with a different [`IndexConfig`].
    ConfigMismatch,
    /// The number of indexed files differs.
    FileCount,
    /// Segment number differs at this position.
    SegmentNumber,
    /// File length differs.
    Length,
    /// Modification time differs.
    ModifiedTime,
    /// Fingerprint of the first bytes differs.
    HeadFingerprint,
    /// Fingerprint of the last bytes differs.
    TailFingerprint,
}

/// Result of consulting the cache.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheLookup<T> {
    /// A valid, current index.
    Hit(T),
    /// No cache file exists.
    Miss,
    /// A cache exists but no longer describes the recording.
    Stale(StaleReason),
    /// The cache file is unusable.
    Invalid(CacheError),
}

/// Why [`load_or_rebuild_file`] or [`load_or_rebuild_set`] built an index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RebuildReason {
    /// No cache file existed.
    Missing,
    /// The cache was stale.
    Stale(StaleReason),
    /// The cache was unusable.
    Invalid(CacheError),
}

/// Where a loaded index came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexOrigin {
    /// Loaded from a valid cache.
    Cache,
    /// Built from the recording.
    Rebuilt(RebuildReason),
}

/// An index together with how it was obtained.
#[derive(Clone, Debug)]
pub struct Loaded<T> {
    /// The index.
    pub index: T,
    /// Cache hit or the reason for rebuilding.
    pub origin: IndexOrigin,
    /// Failure to save a rebuilt index; never fatal.
    pub save_error: Option<CacheError>,
}

/// Failure to produce an index at all.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RebuildError {
    /// Filesystem failure on the recording.
    Io(io::ErrorKind),
    /// Single-file index construction failed (including cancellation).
    Index(IndexError),
    /// Segment-set index construction failed (including cancellation).
    Set(SetError),
}

/// Identity of one file used to decide staleness.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileIdentity {
    /// Segment number, or 0 for a single recording file.
    pub number: u64,
    /// File length in bytes.
    pub len: u64,
    /// Modification time as seconds and nanoseconds since the Unix epoch.
    pub modified: Option<(u64, u32)>,
    /// FNV-1a of the first up to [`FINGERPRINT_BYTES`] bytes.
    pub head: u64,
    /// FNV-1a of the last up to [`FINGERPRINT_BYTES`] bytes.
    pub tail: u64,
}

impl FileIdentity {
    /// Reads the identity of `path`. Reads at most twice
    /// [`FINGERPRINT_BYTES`].
    pub fn capture(path: &Path, number: u64) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let meta = file.metadata()?;
        let len = meta.len();
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos()));
        let span = len.min(FINGERPRINT_BYTES as u64);
        let mut buf = vec![0_u8; span as usize];
        file.read_exact(&mut buf)?;
        let head = fnv(&buf);
        file.seek(SeekFrom::Start(len - span))?;
        file.read_exact(&mut buf)?;
        Ok(Self {
            number,
            len,
            modified,
            head,
            tail: fnv(&buf),
        })
    }

    fn stale_against(&self, current: &Self) -> Option<StaleReason> {
        if self.number != current.number {
            Some(StaleReason::SegmentNumber)
        } else if self.len != current.len {
            Some(StaleReason::Length)
        } else if self.modified != current.modified {
            Some(StaleReason::ModifiedTime)
        } else if self.head != current.head {
            Some(StaleReason::HeadFingerprint)
        } else if self.tail != current.tail {
            Some(StaleReason::TailFingerprint)
        } else {
            None
        }
    }
}

/// Canonical text of `path` used for the key; bounded.
fn canonical_key(path: &Path) -> io::Result<String> {
    let text = fs::canonicalize(path)?.to_string_lossy().into_owned();
    if text.len() > MAX_PATH_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(text)
}

fn cache_name(kind: Kind, key: &str) -> String {
    let mut hash = Fnv::new();
    hash.update(&[kind as u8]);
    hash.update(key.as_bytes());
    format!("index-{:016x}.cnxidx", hash.0)
}

/// Path of the cache file for a recording file or segment directory.
///
/// The name depends only on the entry kind and the canonical path, so a
/// changed recording overwrites its own cache instead of accumulating files.
pub fn cache_file_path(cache_dir: &Path, recording: &Path, is_set: bool) -> io::Result<PathBuf> {
    let kind = if is_set { Kind::Set } else { Kind::File };
    Ok(cache_dir.join(cache_name(kind, &canonical_key(recording)?)))
}

// ---------------------------------------------------------------- encoding

#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u128(&mut self, v: u128) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn len(&mut self, v: usize) -> Result<(), CacheError> {
        self.u32(u32::try_from(v).map_err(|_| CacheError::Corrupt)?);
        Ok(())
    }
    fn bounds(&mut self, b: Option<(u64, u64)>) {
        match b {
            Some((lo, hi)) => {
                self.u8(1);
                self.u64(lo);
                self.u64(hi);
            }
            None => self.u8(0),
        }
    }
}

fn encode_file_index(out: &mut Out, index: &FileIndex) -> Result<(), CacheError> {
    out.u64(index.frames);
    out.bounds(index.bounds);
    out.u8(u8::from(index.ordered) | (u8::from(index.truncated) << 1));
    out.u64(index.invalid_packets);
    out.u64(index.file_len);
    out.u64(index.stride);
    out.len(index.entries.len())?;
    for e in &index.entries {
        out.u64(e.ordinal);
        out.u64(e.timeline_ns);
        out.u64(e.offset);
        out.u32(e.table);
    }
    out.len(index.tables.len())?;
    for table in &index.tables {
        let (little, interfaces) = table.parts();
        out.u8(u8::from(little));
        out.len(interfaces.len())?;
        for i in interfaces {
            out.u16(i.link_type);
            out.u64(i.source.get());
            out.u32(i.channel.get());
            out.len(i.name.len())?;
            out.0.extend_from_slice(i.name.as_bytes());
            match i.ticks_per_second() {
                Some(t) => {
                    out.u8(1);
                    out.u128(t);
                }
                None => out.u8(0),
            }
        }
    }
    Ok(())
}

fn encode(
    kind: Kind,
    key: &str,
    config: IndexConfig,
    identities: &[FileIdentity],
    payload: impl FnOnce(&mut Out) -> Result<(), CacheError>,
) -> Result<Vec<u8>, CacheError> {
    let mut out = Out::default();
    out.0.extend_from_slice(&MAGIC);
    out.u32(CACHE_VERSION);
    out.u8(kind as u8);
    out.len(key.len())?;
    out.0.extend_from_slice(key.as_bytes());
    out.u64(config.stride);
    out.u64(config.max_entries as u64);
    out.u64(config.max_tables as u64);
    out.len(identities.len())?;
    for id in identities {
        out.u64(id.number);
        out.u64(id.len);
        match id.modified {
            Some((s, n)) => {
                out.u8(1);
                out.u64(s);
                out.u32(n);
            }
            None => {
                out.u8(0);
                out.u64(0);
                out.u32(0);
            }
        }
        out.u64(id.head);
        out.u64(id.tail);
    }
    payload(&mut out)?;
    let sum = fnv(&out.0);
    out.u64(sum);
    if out.0.len() as u64 > MAX_CACHE_BYTES {
        return Err(CacheError::TooLarge);
    }
    Ok(out.0)
}

// ---------------------------------------------------------------- decoding

struct Cur<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], CacheError> {
        let end = self.pos.checked_add(n).ok_or(CacheError::Truncated)?;
        let slice = self.buf.get(self.pos..end).ok_or(CacheError::Truncated)?;
        self.pos = end;
        Ok(slice)
    }
    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
    fn u8(&mut self) -> Result<u8, CacheError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, CacheError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32, CacheError> {
        let mut b = [0; 4];
        b.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(b))
    }
    fn u64(&mut self) -> Result<u64, CacheError> {
        let mut b = [0; 8];
        b.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(b))
    }
    fn u128(&mut self) -> Result<u128, CacheError> {
        let mut b = [0; 16];
        b.copy_from_slice(self.take(16)?);
        Ok(u128::from_le_bytes(b))
    }
    fn flag(&mut self) -> Result<bool, CacheError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(CacheError::Corrupt),
        }
    }
    /// Reads a count and checks that `count * item_min` bytes remain and
    /// that it does not exceed `limit`, before anything is allocated.
    fn count(&mut self, limit: usize, item_min: usize) -> Result<usize, CacheError> {
        let n = self.u32()? as usize;
        if n > limit {
            return Err(CacheError::Corrupt);
        }
        if n.saturating_mul(item_min) > self.remaining() {
            return Err(CacheError::Truncated);
        }
        Ok(n)
    }
    fn bounds(&mut self) -> Result<Option<(u64, u64)>, CacheError> {
        if !self.flag()? {
            return Ok(None);
        }
        let (lo, hi) = (self.u64()?, self.u64()?);
        if lo > hi {
            return Err(CacheError::Corrupt);
        }
        Ok(Some((lo, hi)))
    }
}

fn decode_file_index(
    cur: &mut Cur<'_>,
    config: IndexConfig,
    limits: ReaderLimits,
    expected_len: u64,
) -> Result<FileIndex, CacheError> {
    let frames = cur.u64()?;
    let bounds = cur.bounds()?;
    let flags = cur.u8()?;
    if flags > 3 {
        return Err(CacheError::Corrupt);
    }
    let invalid_packets = cur.u64()?;
    let file_len = cur.u64()?;
    if file_len != expected_len {
        return Err(CacheError::Corrupt);
    }
    let stride = cur.u64()?;
    if stride < config.stride {
        return Err(CacheError::Corrupt);
    }
    let count = cur.count(config.max_entries, ENTRY_BYTES)?;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        entries.push(IndexEntry {
            ordinal: cur.u64()?,
            timeline_ns: cur.u64()?,
            offset: cur.u64()?,
            table: cur.u32()?,
        });
    }
    let table_count = cur.count(config.max_tables, 1 + 4)?;
    let mut tables = Vec::with_capacity(table_count);
    for _ in 0..table_count {
        let little = cur.flag()?;
        let n = cur.count(limits.max_interfaces, INTERFACE_MIN_BYTES)?;
        let mut interfaces = Vec::with_capacity(n);
        for _ in 0..n {
            let link_type = cur.u16()?;
            let source = SourceId::new(cur.u64()?);
            let channel = ChannelId::new(cur.u32()?);
            let name_len = cur.u32()? as usize;
            if name_len > MAX_NAME_BYTES {
                return Err(CacheError::Corrupt);
            }
            let name = std::str::from_utf8(cur.take(name_len)?)
                .map_err(|_| CacheError::Corrupt)?
                .to_owned();
            let ticks = if cur.flag()? { Some(cur.u128()?) } else { None };
            interfaces.push(InterfaceInfo::from_parts(
                link_type, source, channel, name, ticks,
            ));
        }
        tables.push(TableSnapshot::from_parts(little, interfaces));
    }
    let ordered = flags & 1 != 0;
    let mut previous: Option<&IndexEntry> = None;
    for e in &entries {
        let bad_order = previous.is_some_and(|p| {
            p.ordinal >= e.ordinal
                || p.offset >= e.offset
                || (ordered && p.timeline_ns > e.timeline_ns)
        });
        if e.table as usize >= tables.len()
            || e.ordinal >= frames
            || e.offset >= file_len
            || bad_order
        {
            return Err(CacheError::Corrupt);
        }
        previous = Some(e);
    }
    Ok(FileIndex {
        entries,
        tables,
        frames,
        bounds,
        ordered,
        invalid_packets,
        truncated: flags & 2 != 0,
        file_len,
        stride,
    })
}

fn decode_set_index(
    cur: &mut Cur<'_>,
    identities: &[FileIdentity],
    config: IndexConfig,
    limits: ReaderLimits,
) -> Result<SetIndex, CacheError> {
    let files = identities.len();
    let frames = cur.u64()?;
    let bounds = cur.bounds()?;
    let ordered = cur.flag()?;
    let truncated_count = cur.count(files, 8)?;
    let mut truncated = Vec::with_capacity(truncated_count);
    for _ in 0..truncated_count {
        let number = cur.u64()?;
        if !identities.iter().any(|id| id.number == number)
            || truncated.last().is_some_and(|&p| p >= number)
        {
            return Err(CacheError::Corrupt);
        }
        truncated.push(number);
    }
    let mut total = 0_usize;
    let mut indexes = Vec::with_capacity(files);
    let mut frame_sum = 0_u64;
    for id in identities {
        let index = decode_file_index(cur, config, limits, id.len)?;
        frame_sum = frame_sum
            .checked_add(index.frames)
            .ok_or(CacheError::Corrupt)?;
        total = total
            .saturating_add(index.entries.len())
            .saturating_add(index.tables.len());
        if total > MAX_SET_INDEX_ENTRIES {
            return Err(CacheError::Corrupt);
        }
        indexes.push(index);
    }
    if frame_sum != frames {
        return Err(CacheError::Corrupt);
    }
    Ok(SetIndex {
        files: indexes,
        frames,
        bounds,
        truncated,
        ordered,
    })
}

/// Validates framing, version, checksum and header, then decodes the payload.
fn decode<T>(
    bytes: &[u8],
    kind: Kind,
    key: &str,
    config: IndexConfig,
    current: &[FileIdentity],
    payload: impl FnOnce(&mut Cur<'_>, &[FileIdentity]) -> Result<T, CacheError>,
) -> CacheLookup<T> {
    let run = || -> Result<Result<T, StaleReason>, CacheError> {
        let mut cur = Cur { buf: bytes, pos: 0 };
        if cur.take(MAGIC.len())? != MAGIC {
            return Err(CacheError::BadMagic);
        }
        let version = cur.u32()?;
        if version != CACHE_VERSION {
            return Err(CacheError::UnsupportedVersion(version));
        }
        let body_len = bytes.len().checked_sub(8).ok_or(CacheError::Truncated)?;
        if body_len < cur.pos {
            return Err(CacheError::Truncated);
        }
        let (body, trailer) = bytes.split_at(body_len);
        let mut sum = [0; 8];
        sum.copy_from_slice(trailer);
        if fnv(body) != u64::from_le_bytes(sum) {
            return Err(CacheError::Corrupt);
        }
        let mut cur = Cur {
            buf: body,
            pos: cur.pos,
        };
        if cur.u8()? != kind as u8 {
            return Ok(Err(StaleReason::KindMismatch));
        }
        let key_len = cur.count(MAX_PATH_BYTES, 1)?;
        if cur.take(key_len)? != key.as_bytes() {
            return Ok(Err(StaleReason::PathMismatch));
        }
        let stored = IndexConfig {
            stride: cur.u64()?,
            max_entries: usize::try_from(cur.u64()?).map_err(|_| CacheError::Corrupt)?,
            max_tables: usize::try_from(cur.u64()?).map_err(|_| CacheError::Corrupt)?,
        };
        if stored != config {
            return Ok(Err(StaleReason::ConfigMismatch));
        }
        let files = cur.count(MAX_SEGMENTS, IDENTITY_BYTES)?;
        if files != current.len() {
            return Ok(Err(StaleReason::FileCount));
        }
        let mut stale = None;
        for now in current {
            let number = cur.u64()?;
            let len = cur.u64()?;
            let has_time = cur.flag()?;
            let (secs, nanos) = (cur.u64()?, cur.u32()?);
            let stored = FileIdentity {
                number,
                len,
                modified: has_time.then_some((secs, nanos)),
                head: cur.u64()?,
                tail: cur.u64()?,
            };
            stale = stale.or_else(|| stored.stale_against(now));
        }
        if let Some(reason) = stale {
            return Ok(Err(reason));
        }
        let value = payload(&mut cur, current)?;
        if cur.remaining() != 0 {
            return Err(CacheError::Corrupt);
        }
        Ok(Ok(value))
    };
    match run() {
        Ok(Ok(value)) => CacheLookup::Hit(value),
        Ok(Err(reason)) => CacheLookup::Stale(reason),
        Err(error) => CacheLookup::Invalid(error),
    }
}

fn read_cache(path: &Path) -> Result<Option<Vec<u8>>, CacheError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CacheError::Io(e.kind())),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| CacheError::Io(e.kind()))?;
    if bytes.len() as u64 > MAX_CACHE_BYTES {
        return Err(CacheError::TooLarge);
    }
    Ok(Some(bytes))
}

fn lookup<T>(
    cache_dir: &Path,
    kind: Kind,
    key: &str,
    config: IndexConfig,
    current: &[FileIdentity],
    payload: impl FnOnce(&mut Cur<'_>, &[FileIdentity]) -> Result<T, CacheError>,
) -> CacheLookup<T> {
    match read_cache(&cache_dir.join(cache_name(kind, key))) {
        Ok(None) => CacheLookup::Miss,
        Err(error) => CacheLookup::Invalid(error),
        Ok(Some(bytes)) => decode(&bytes, kind, key, config, current, payload),
    }
}

// ------------------------------------------------------------------ saving

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Writes `bytes` to a unique temporary file in `cache_dir`, then renames it
/// over the final name. The temporary file is removed on failure.
fn publish(cache_dir: &Path, name: &str, bytes: &[u8]) -> Result<(), CacheError> {
    let io_err = |e: io::Error| CacheError::Io(e.kind());
    fs::create_dir_all(cache_dir).map_err(io_err)?;
    let temp = cache_dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let write = || -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, cache_dir.join(name))
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&temp);
        io_err(e)
    })
}

// -------------------------------------------------------------- public API

/// Looks up a persisted [`FileIndex`] for `recording`.
///
/// `limits` bound decoded interface tables. Never panics on a hostile cache.
pub fn load_file_index(
    cache_dir: &Path,
    recording: &Path,
    config: IndexConfig,
    limits: ReaderLimits,
) -> Result<CacheLookup<FileIndex>, io::Error> {
    let key = canonical_key(recording)?;
    let identity = FileIdentity::capture(recording, 0)?;
    Ok(lookup_file(cache_dir, &key, config, limits, identity))
}

fn lookup_file(
    cache_dir: &Path,
    key: &str,
    config: IndexConfig,
    limits: ReaderLimits,
    identity: FileIdentity,
) -> CacheLookup<FileIndex> {
    lookup(
        cache_dir,
        Kind::File,
        key,
        config,
        &[identity],
        |cur, ids| decode_file_index(cur, config, limits, ids[0].len),
    )
}

/// Saves `index`, built from a file whose identity was captured with
/// [`FileIdentity::capture`] before the build, atomically.
pub fn save_file_index(
    cache_dir: &Path,
    recording: &Path,
    config: IndexConfig,
    identity: FileIdentity,
    index: &FileIndex,
) -> Result<(), CacheError> {
    let key = canonical_key(recording).map_err(|e| CacheError::Io(e.kind()))?;
    save_file(cache_dir, &key, config, identity, index)
}

fn save_file(
    cache_dir: &Path,
    key: &str,
    config: IndexConfig,
    identity: FileIdentity,
    index: &FileIndex,
) -> Result<(), CacheError> {
    let bytes = encode(Kind::File, key, config, &[identity], |out| {
        encode_file_index(out, index)
    })?;
    publish(cache_dir, &cache_name(Kind::File, key), &bytes)
}

fn set_identities(set: &SegmentSet) -> io::Result<Vec<FileIdentity>> {
    set.segments()
        .iter()
        .map(|s| FileIdentity::capture(&s.path, s.number))
        .collect()
}

/// Looks up a persisted [`SetIndex`] for the sealed segments of `set`.
///
/// `directory` is the segment directory the set was opened from.
pub fn load_set_index(
    cache_dir: &Path,
    directory: &Path,
    set: &SegmentSet,
    config: IndexConfig,
    limits: ReaderLimits,
) -> Result<CacheLookup<SetIndex>, io::Error> {
    let key = canonical_key(directory)?;
    let identities = set_identities(set)?;
    Ok(lookup_set(cache_dir, &key, config, limits, &identities))
}

fn lookup_set(
    cache_dir: &Path,
    key: &str,
    config: IndexConfig,
    limits: ReaderLimits,
    identities: &[FileIdentity],
) -> CacheLookup<SetIndex> {
    lookup(cache_dir, Kind::Set, key, config, identities, |cur, ids| {
        decode_set_index(cur, ids, config, limits)
    })
}

fn save_set(
    cache_dir: &Path,
    key: &str,
    config: IndexConfig,
    identities: &[FileIdentity],
    index: &SetIndex,
) -> Result<(), CacheError> {
    if index.files.len() != identities.len() {
        return Err(CacheError::Corrupt);
    }
    let bytes = encode(Kind::Set, key, config, identities, |out| {
        out.u64(index.frames);
        out.bounds(index.bounds);
        out.u8(u8::from(index.ordered));
        out.len(index.truncated.len())?;
        for &n in &index.truncated {
            out.u64(n);
        }
        index
            .files
            .iter()
            .try_for_each(|file| encode_file_index(out, file))
    })?;
    publish(cache_dir, &cache_name(Kind::Set, key), &bytes)
}

fn reason(lookup: &CacheLookup<impl Sized>) -> RebuildReason {
    match lookup {
        CacheLookup::Stale(r) => RebuildReason::Stale(*r),
        CacheLookup::Invalid(e) => RebuildReason::Invalid(*e),
        _ => RebuildReason::Missing,
    }
}

/// Loads the cached [`FileIndex`] of `recording` or rebuilds and saves it.
///
/// The identity is captured before the build, so a recording that grows
/// during the build is detected as stale on the next load. A cancelled
/// build returns [`IndexError::Cancelled`] and writes nothing. A save
/// failure is reported in [`Loaded::save_error`].
pub fn load_or_rebuild_file(
    cache_dir: &Path,
    recording: &Path,
    config: IndexConfig,
    limits: ReaderLimits,
    cancel: &CancelToken,
) -> Result<Loaded<FileIndex>, RebuildError> {
    let io_err = |e: io::Error| RebuildError::Io(e.kind());
    let key = canonical_key(recording).map_err(io_err)?;
    let identity = FileIdentity::capture(recording, 0).map_err(io_err)?;
    let found = lookup_file(cache_dir, &key, config, limits, identity);
    let why = reason(&found);
    if let CacheLookup::Hit(index) = found {
        return Ok(Loaded {
            index,
            origin: IndexOrigin::Cache,
            save_error: None,
        });
    }
    let file = File::open(recording).map_err(io_err)?;
    let len = file.metadata().map_err(io_err)?.len();
    let mut reader = PcapNgReader::with_limits(io::BufReader::new(file), limits);
    let index = build_index(&mut reader, config, len, cancel).map_err(RebuildError::Index)?;
    let save_error = save_file(cache_dir, &key, config, identity, &index).err();
    Ok(Loaded {
        index,
        origin: IndexOrigin::Rebuilt(why),
        save_error,
    })
}

/// Loads the cached [`SetIndex`] of a segment directory or rebuilds and
/// saves it. Semantics match [`load_or_rebuild_file`].
pub fn load_or_rebuild_set(
    cache_dir: &Path,
    directory: &Path,
    set: &SegmentSet,
    config: IndexConfig,
    limits: ReaderLimits,
    cancel: &CancelToken,
) -> Result<Loaded<SetIndex>, RebuildError> {
    let io_err = |e: io::Error| RebuildError::Io(e.kind());
    let key = canonical_key(directory).map_err(io_err)?;
    let identities = set_identities(set).map_err(io_err)?;
    let found = lookup_set(cache_dir, &key, config, limits, &identities);
    let why = reason(&found);
    if let CacheLookup::Hit(index) = found {
        return Ok(Loaded {
            index,
            origin: IndexOrigin::Cache,
            save_error: None,
        });
    }
    let index = set
        .build_index(config, limits, cancel)
        .map_err(RebuildError::Set)?;
    let save_error = save_set(cache_dir, &key, config, &identities, &index).err();
    Ok(Loaded {
        index,
        origin: IndexOrigin::Rebuilt(why),
        save_error,
    })
}
