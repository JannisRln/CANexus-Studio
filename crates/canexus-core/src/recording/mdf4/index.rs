//! Sparse index for native integer-master MDF4 runs. That of a committed run
//! can be saved; an interrupted run is indexed as far as it was written.
//!
//! The run must remain inactive and unchanged while an index or cursor is
//! used. Cache identities detect ordinary changes, not malicious tampering.
//! No cache is created inside a recording directory.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    interchange::mdf4::{recovery, Mdf4TimeEncoding, Mdf4Writer},
    recording::{
        index_cache::FileIdentity,
        reader::{CancelToken, ReadError, ReadErrorKind, RecordedFrame},
        replay::FrameSource,
        segments::SegmentIssue,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

use super::inventory::{
    read_marker, segment_name, segment_path, CompletionCounts, MARKER, PENDING_MARKER,
};

const MAGIC: &[u8; 8] = b"CNXMFI01";
const MAX_PATH: usize = 4096;
const BUFFER: usize = 64 * 1024;
const DATA: usize = 86;
const REMOTE: usize = 19;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
/// Hard cap on sparse entries for one run.
pub const MAX_ENTRIES: usize = 1 << 20;
/// Hard cap on the number of segments indexed.
pub const MAX_SEGMENTS: usize = 100_000;

/// Caller-selected resource limits. A full index fails rather than silently
/// discarding seek points. Increase stride to index a longer run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexConfig {
    /// One point per this many records, with a point at every segment start.
    pub stride: u64,
    /// Maximum total retained points.
    pub max_entries: usize,
    /// Maximum number of segments.
    pub max_segments: usize,
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self {
            stride: 4096,
            max_entries: MAX_ENTRIES,
            max_segments: MAX_SEGMENTS,
        }
    }
}

/// Index construction, persistence or navigation error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexError {
    /// Underlying I/O.
    Io(io::ErrorKind),
    /// Invalid or incomplete native run, or invalid frame.
    InvalidRun,
    /// Invalid caller limits, or configured resource limit exceeded.
    Limit,
    /// Cancelled cooperatively.
    Cancelled,
    /// Source identity, marker, path or configuration differs.
    Stale,
    /// Invalid, unsupported or truncated cache.
    InvalidCache,
    /// Ordinal outside the indexed run.
    InvalidSeek,
}

impl From<io::Error> for IndexError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => Self::InvalidRun,
            kind => Self::Io(kind),
        }
    }
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MDF4 index: {self:?}")
    }
}

impl std::error::Error for IndexError {}

type Result<T> = std::result::Result<T, IndexError>;

fn check(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(IndexError::Cancelled)
    } else {
        Ok(())
    }
}

fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or(IndexError::InvalidRun)
}

impl IndexConfig {
    fn validate(self) -> Result<()> {
        if self.stride == 0
            || self.max_entries == 0
            || self.max_entries > MAX_ENTRIES
            || self.max_segments == 0
            || self.max_segments > MAX_SEGMENTS
        {
            return Err(IndexError::Limit);
        }
        Ok(())
    }

    fn max_cache_bytes(self) -> u64 {
        // Fixed path/marker/config overhead, identities and segment records,
        // followed by exactly 16 bytes per point and a trailing checksum.
        (MAX_PATH + 256 + self.max_segments * 128 + self.max_entries * 16) as u64
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Identity {
    file: FileIdentity,
    data: u64,
    remote: u64,
    /// Offset after the last valid record.
    end: u64,
    /// The file has its pending name.
    pending: bool,
}

impl Identity {
    fn frames(self) -> Result<u64> {
        add(self.data, self.remote)
    }

    fn capture(path: &Path, number: u64) -> Result<Self> {
        if !fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(IndexError::InvalidRun);
        }
        let file = FileIdentity::capture(path, number)?;
        let mut input = BufReader::with_capacity(BUFFER, File::open(path)?);
        let (data, remote, len) = Mdf4Writer::<File>::validate_recording_file(&mut input)?;
        if len != file.len || add(data, remote)? == 0 {
            return Err(IndexError::InvalidRun);
        }
        Ok(Self {
            file,
            data,
            remote,
            end: len,
            pending: false,
        })
    }

    /// The segment that an interrupted recording was writing. `None` if it
    /// has no readable frame.
    fn capture_pending(
        directory: &Path,
        number: u64,
        cancel: &CancelToken,
    ) -> Result<Option<Self>> {
        let path = pending_path(directory, number);
        if !fs::symlink_metadata(&path)?.file_type().is_file() {
            return Ok(None);
        }
        // It may have been finalized, but not renamed.
        if let Ok(sealed) = Self::capture(&path, number) {
            return Ok(Some(Self {
                pending: true,
                ..sealed
            }));
        }
        let file = FileIdentity::capture(&path, number)?;
        let Ok(report) = recovery::inspect_file(&path, cancel.flag()) else {
            check(cancel)?;
            return Ok(None);
        };
        if report.frames() == 0 || report.time != Mdf4TimeEncoding::Uint64Nanoseconds {
            return Ok(None);
        }
        Ok(Some(Self {
            file,
            data: report.data_frames,
            remote: report.remote_frames,
            end: report.valid_bytes,
            pending: true,
        }))
    }

    fn path(&self, directory: &Path) -> PathBuf {
        if self.pending {
            pending_path(directory, self.file.number)
        } else {
            segment_path(directory, self.file.number)
        }
    }
}

fn pending_path(directory: &Path, number: u64) -> PathBuf {
    let mut path = segment_path(directory, number).into_os_string();
    path.push(".partial");
    path.into()
}

#[derive(Debug, Eq, PartialEq)]
struct Snapshot {
    directory: PathBuf,
    marker: CompletionCounts,
    identities: Vec<Identity>,
    provenance: Option<FileIdentity>,
    /// Empty for a committed run.
    issues: Vec<SegmentIssue>,
}

/// Snapshot of a run without a completion marker: its segments up to the
/// first gap. The counts are those of the files.
fn unfinished_snapshot(
    directory: &Path,
    config: IndexConfig,
    cancel: &CancelToken,
) -> Result<Snapshot> {
    config.validate()?;
    check(cancel)?;
    let directory = fs::canonicalize(directory)?;
    if directory.join(MARKER).try_exists()? {
        return Err(IndexError::InvalidRun);
    }
    let (mut sealed, mut pending) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(&directory)? {
        check(cancel)?;
        let entry = entry?;
        let name = entry.file_name();
        let Some((number, is_pending)) = name.to_str().and_then(segment_name) else {
            continue;
        };
        let list = if is_pending {
            &mut pending
        } else {
            &mut sealed
        };
        if list.len() >= config.max_segments {
            return Err(IndexError::Limit);
        }
        list.push(number);
    }
    // While a segment is sealed it has both names.
    sealed.sort_unstable();
    pending.retain(|number| sealed.binary_search(number).is_err());
    let mut numbers = [sealed.as_slice(), pending.as_slice()].concat();
    numbers.sort_unstable();
    let mut issues = vec![SegmentIssue::MissingMarker];
    let mut identities = Vec::with_capacity(numbers.len());
    for (&number, expected) in numbers.iter().zip(1..) {
        check(cancel)?;
        if number != expected {
            issues.push(SegmentIssue::MissingSegments {
                first: expected,
                last: numbers.last().copied().unwrap_or(number),
            });
            break;
        }
        if !pending.contains(&number) {
            identities.push(Identity::capture(
                &segment_path(&directory, number),
                number,
            )?);
            continue;
        }
        let Some(identity) = Identity::capture_pending(&directory, number, cancel)? else {
            issues.push(SegmentIssue::PendingSegment { number });
            break;
        };
        issues.push(SegmentIssue::UnfinishedSegment { number });
        if identity.end < identity.file.len {
            issues.push(SegmentIssue::TruncatedSegment { number });
        }
        identities.push(identity);
    }
    let (mut frames, mut bytes) = (0, 0);
    for identity in &identities {
        frames = add(frames, identity.frames()?)?;
        bytes = add(bytes, identity.end)?;
    }
    let provenance = super::provenance::ProvenanceReader::unfinished_path(&directory)
        .map(|path| FileIdentity::capture(&path, 0))
        .transpose()?;
    Ok(Snapshot {
        directory,
        marker: CompletionCounts {
            segments: identities.len() as u64,
            recorded: frames,
            filtered: 0,
            bytes,
            provenance: provenance.is_some(),
            bus_events: None,
        },
        identities,
        provenance,
        issues,
    })
}

fn snapshot(directory: &Path, config: IndexConfig, cancel: &CancelToken) -> Result<Snapshot> {
    config.validate()?;
    check(cancel)?;
    if !fs::symlink_metadata(directory)?.file_type().is_dir() {
        return Err(IndexError::InvalidRun);
    }
    let directory = fs::canonicalize(directory)?;
    if directory.to_str().is_none_or(|key| key.len() > MAX_PATH) {
        return Err(IndexError::Limit);
    }
    let marker_path = directory.join(MARKER);
    if !fs::symlink_metadata(&marker_path)?.file_type().is_file() {
        return Err(IndexError::InvalidRun);
    }
    let marker = read_marker(&marker_path)?.ok_or(IndexError::InvalidRun)?;
    if marker.segments > config.max_segments as u64 {
        return Err(IndexError::Limit);
    }
    if crate::recording::bus_events::companion_count(&directory)? != marker.bus_events {
        return Err(IndexError::InvalidRun);
    }
    let mut found = 0_u64;
    let mut provenance = None;
    for entry in fs::read_dir(&directory)? {
        check(cancel)?;
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or(IndexError::InvalidRun)?;
        if !entry.file_type()?.is_file() {
            return Err(IndexError::InvalidRun);
        }
        if name == super::provenance::NAME && marker.provenance {
            super::provenance::ProvenanceReader::open(&directory, marker.recorded)?;
            provenance = Some(FileIdentity::capture(&entry.path(), 0)?);
            continue;
        }
        if name == crate::recording::bus_events::NAME && marker.bus_events.is_some() {
            continue;
        }
        if name == MARKER || name == crate::measurement::xcp_replay::CONTEXT_FILE {
            continue;
        }
        if name == PENDING_MARKER {
            if read_marker(&entry.path())? != Some(marker) {
                return Err(IndexError::InvalidRun);
            }
            continue;
        }
        let (number, pending) = segment_name(name).ok_or(IndexError::InvalidRun)?;
        if pending || number > marker.segments {
            return Err(IndexError::InvalidRun);
        }
        found = add(found, 1)?;
    }
    if found != marker.segments || provenance.is_some() != marker.provenance {
        return Err(IndexError::InvalidRun);
    }
    let mut identities = Vec::with_capacity(found as usize);
    let mut frames = 0;
    let mut bytes = 0;
    for number in 1..=found {
        check(cancel)?;
        let identity = Identity::capture(&segment_path(&directory, number), number)?;
        frames = add(frames, identity.frames()?)?;
        bytes = add(bytes, identity.file.len)?;
        identities.push(identity);
    }
    if frames != marker.recorded || bytes != marker.bytes {
        return Err(IndexError::InvalidRun);
    }
    Ok(Snapshot {
        directory,
        marker,
        identities,
        provenance,
        issues: Vec::new(),
    })
}

#[derive(Clone, Copy, Debug)]
struct Point {
    offset: u64,
    ns: u64,
}

#[derive(Debug)]
struct Segment {
    identity: Identity,
    first: u64,
    frames: u64,
    min: u64,
    max: u64,
    ordered: bool,
    points: Vec<Point>,
}

/// Bounded index over a native MDF4 directory. All offsets
/// are local to the numbered segment, and all ordinals are run-local.
#[derive(Debug)]
pub struct RunIndex {
    directory: PathBuf,
    config: IndexConfig,
    marker: CompletionCounts,
    provenance: Option<FileIdentity>,
    issues: Vec<SegmentIssue>,
    header: u64,
    segments: Vec<Segment>,
    bounds: Option<(u64, u64)>,
    ordered: bool,
    points: usize,
}

fn invalid_record<T>() -> Result<T> {
    Err(IndexError::InvalidRun)
}

// Strict canonical record decoder. This path is used only after exact native
// integer-master header validation, never for a foreign MDF4 dialect.
fn decode(input: &mut impl Read, ordinal: u64) -> Result<(Observed<CanFrame>, u64)> {
    let mut record = [0_u8; DATA];
    input.read_exact(&mut record[..1])?;
    let remote = match record[0] {
        1 => false,
        2 => true,
        _ => return invalid_record(),
    };
    let used = if remote { REMOTE } else { DATA };
    input.read_exact(&mut record[1..used])?;
    let ns = u64::from_le_bytes(record[1..9].try_into().expect("fixed time"));
    let bus = u16::from_le_bytes(record[9..11].try_into().expect("fixed bus"));
    let raw = u32::from_le_bytes(record[11..15].try_into().expect("fixed id"));
    let ide = record[15];
    let dlc = record[16];
    let length = usize::from(record[17]);
    if bus == 0 || ide > 1 || raw & 0x6000_0000 != 0 || (raw >> 31) != u32::from(ide) {
        return invalid_record();
    }
    let id = if ide == 1 {
        CanId::extended(raw & 0x1fff_ffff)
    } else {
        u16::try_from(raw).ok().and_then(CanId::standard)
    }
    .ok_or(IndexError::InvalidRun)?;
    let (flags, payload, dir) = if remote {
        if dlc > 8 || length != usize::from(dlc) {
            return invalid_record();
        }
        (
            CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            },
            &record[..0],
            record[18],
        )
    } else {
        if length > 64
            || record[18 + length..82].iter().any(|&byte| byte != 0)
            || record[83..86].iter().any(|&byte| byte > 1)
        {
            return invalid_record();
        }
        let mut flags = if record[83] == 1 {
            CanFrameFlags::FD
        } else {
            CanFrameFlags::CLASSIC
        };
        flags.bit_rate_switch = record[84] == 1;
        flags.error_state_indicator = record[85] == 1;
        (flags, &record[18..18 + length], record[82])
    };
    if dir > 1 {
        return invalid_record();
    }
    let value = CanFrame::new(id, flags, dlc, payload).map_err(|_| IndexError::InvalidRun)?;
    Ok((
        Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence: ordinal,
            },
            channel: ChannelId::new(u32::from(bus) - 1),
            timestamp: EventTimestamp::new(
                ns,
                ClockDomainId::new(0),
                TimestampResolution::new(1, 1).expect("positive resolution"),
                TimestampOrigin::Imported,
                TimestampQuality::Uncorrelated,
            ),
            direction: if dir == 1 {
                EventDirection::Tx
            } else {
                EventDirection::Rx
            },
            value,
        },
        used as u64,
    ))
}

fn open_provenance(
    directory: &Path,
    marker: CompletionCounts,
    issues: &[SegmentIssue],
) -> Result<Option<super::provenance::ProvenanceReader>> {
    use super::provenance::ProvenanceReader;
    Ok(match (marker.provenance, issues.is_empty()) {
        (false, _) => None,
        (true, true) => Some(ProvenanceReader::open(directory, marker.recorded)?),
        (true, false) => Some(ProvenanceReader::open_unfinished(directory)?),
    })
}

fn points_required(identity: Identity, stride: u64) -> Result<usize> {
    usize::try_from(identity.frames()?.div_ceil(stride)).map_err(|_| IndexError::Limit)
}

fn open_at(directory: &Path, identity: Identity, offset: u64) -> Result<BufReader<File>> {
    let path = identity.path(directory);
    let current = if identity.pending {
        // Its records were scanned for the index.
        FileIdentity::capture(&path, identity.file.number)? == identity.file
    } else {
        Identity::capture(&path, identity.file.number)? == identity
    };
    if !current {
        return Err(IndexError::Stale);
    }
    let mut file = BufReader::with_capacity(BUFFER, File::open(path)?);
    file.seek(SeekFrom::Start(offset))?;
    Ok(file)
}

impl RunIndex {
    /// Validates and scans all records once, retaining at most the configured
    /// sparse points and segment metadata. No file-sized allocation.
    pub fn build(directory: &Path, config: IndexConfig, cancel: &CancelToken) -> Result<Self> {
        Self::scan(directory, config, cancel, snapshot)
    }

    /// Like [`Self::build`] for a run without a completion marker: its sealed
    /// segments and the valid records of the one that was being written, up
    /// to the first gap. [`Self::issues`] names what is missing. Files are
    /// only read. Fails with [`IndexError::Stale`] while a recorder writes.
    pub fn build_unfinished(
        directory: &Path,
        config: IndexConfig,
        cancel: &CancelToken,
    ) -> Result<Self> {
        Self::scan(directory, config, cancel, unfinished_snapshot)
    }

    fn scan(
        directory: &Path,
        config: IndexConfig,
        cancel: &CancelToken,
        snapshot: fn(&Path, IndexConfig, &CancelToken) -> Result<Snapshot>,
    ) -> Result<Self> {
        let snap = snapshot(directory, config, cancel)?;
        let mut provenance = open_provenance(&snap.directory, snap.marker, &snap.issues)?;
        let header = Mdf4Writer::<File>::recording_header_bytes();
        let mut segments = Vec::with_capacity(snap.identities.len());
        let mut total_points = 0_usize;
        let mut first = 0;
        for &identity in &snap.identities {
            check(cancel)?;
            let frames = identity.frames()?;
            let count = points_required(identity, config.stride)?;
            total_points = total_points
                .checked_add(count)
                .filter(|&n| n <= config.max_entries)
                .ok_or(IndexError::Limit)?;
            let mut points = Vec::with_capacity(count);
            let mut file = open_at(&snap.directory, identity, header)?;
            let mut offset = header;
            let (mut min, mut max) = (u64::MAX, 0);
            let mut previous = None;
            let mut ordered = true;
            let mut remote = 0;
            for local in 0..frames {
                check(cancel)?;
                let (event, used) = decode(&mut file, add(first, local)?)?;
                let ns = event.timestamp.ticks;
                let ordinal = add(first, local)?;
                if let Some(provenance) = provenance.as_mut().filter(|p| ordinal < p.records()) {
                    provenance.read_for(ordinal, event.channel, ns)?;
                }
                if local.is_multiple_of(config.stride) {
                    points.push(Point { offset, ns });
                }
                min = min.min(ns);
                max = max.max(ns);
                ordered &= previous.is_none_or(|last| last <= ns);
                previous = Some(ns);
                remote += u64::from(event.value.flags().remote);
                offset = add(offset, used)?;
            }
            if remote != identity.remote || offset != identity.end {
                return Err(IndexError::InvalidRun);
            }
            segments.push(Segment {
                identity,
                first,
                frames,
                min,
                max,
                ordered,
                points,
            });
            first = add(first, frames)?;
        }
        // Detect ordinary changes during construction, including marker or
        // directory membership changes. Concurrent mutation is unsupported.
        if snapshot(&snap.directory, config, cancel)? != snap {
            return Err(IndexError::Stale);
        }
        Ok(Self::assemble(snap, config, header, segments, total_points))
    }

    fn assemble(
        snap: Snapshot,
        config: IndexConfig,
        header: u64,
        segments: Vec<Segment>,
        points: usize,
    ) -> Self {
        let mut bounds = None::<(u64, u64)>;
        let mut ordered = true;
        for segment in &segments {
            ordered &= segment.ordered && bounds.is_none_or(|(_, hi)| hi <= segment.min);
            bounds = Some(bounds.map_or((segment.min, segment.max), |(lo, hi)| {
                (lo.min(segment.min), hi.max(segment.max))
            }));
        }
        Self {
            directory: snap.directory,
            config,
            marker: snap.marker,
            provenance: snap.provenance,
            issues: snap.issues,
            header,
            segments,
            bounds,
            ordered,
            points,
        }
    }

    /// Total frames.
    #[must_use]
    pub const fn frames(&self) -> u64 {
        self.marker.recorded
    }

    /// Completion counts reconciled against the indexed native segment files.
    #[must_use]
    pub const fn completion_counts(&self) -> CompletionCounts {
        self.marker
    }

    /// What an interrupted run lacks; empty for a committed one.
    #[must_use]
    pub fn issues(&self) -> &[SegmentIssue] {
        &self.issues
    }

    /// Number of retained sparse points.
    #[must_use]
    pub const fn point_count(&self) -> usize {
        self.points
    }

    /// Minimum and maximum calibrated time, if any.
    #[must_use]
    pub const fn bounds(&self) -> Option<(u64, u64)> {
        self.bounds
    }

    /// Whether timestamps are nondecreasing across the complete run.
    #[must_use]
    pub const fn ordered(&self) -> bool {
        self.ordered
    }

    /// Independent cursor sharing the immutable index.
    #[must_use]
    pub fn cursor(self: &Arc<Self>, cancel: CancelToken) -> IndexedReader {
        IndexedReader {
            index: Arc::clone(self),
            cancel,
            ordinal: 0,
            segment: 0,
            offset: self.header,
            input: None,
            provenance: None,
            pending: None,
            failed: false,
        }
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

fn put(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

// A cache identity prefix includes exact path, configuration, marker and
// each current file identity. Compare it before decoding variable counts.
fn prefix(snap: &Snapshot, config: IndexConfig) -> Vec<u8> {
    let key = snap
        .directory
        .to_str()
        .expect("validated canonical path")
        .as_bytes();
    let mut out = MAGIC.to_vec();
    put(&mut out, key.len() as u64);
    out.extend_from_slice(key);
    for value in [
        config.stride,
        config.max_entries as u64,
        config.max_segments as u64,
        snap.marker.segments,
        snap.marker.recorded,
        snap.marker.filtered,
        snap.marker.bytes,
    ] {
        put(&mut out, value);
    }
    // Keep old v1 cache identities unchanged; v2 additionally binds the
    // companion's ordinary file identity.
    if let Some(file) = snap.provenance {
        let (sec, nanos) = file.modified.unwrap_or((0, 0));
        for value in [
            file.len,
            u64::from(file.modified.is_some()),
            sec,
            u64::from(nanos),
            file.head,
            file.tail,
        ] {
            put(&mut out, value);
        }
    }
    for identity in &snap.identities {
        let file = identity.file;
        let (sec, nanos) = file.modified.unwrap_or((0, 0));
        for value in [
            file.number,
            file.len,
            u64::from(file.modified.is_some()),
            sec,
            u64::from(nanos),
            file.head,
            file.tail,
            identity.data,
            identity.remote,
        ] {
            put(&mut out, value);
        }
    }
    out
}

fn take(input: &mut &[u8]) -> Result<u64> {
    let (value, rest) = input.split_at_checked(8).ok_or(IndexError::InvalidCache)?;
    *input = rest;
    Ok(u64::from_le_bytes(value.try_into().expect("eight bytes")))
}

fn valid_span(bytes: u64, frames: u64) -> bool {
    let min = u128::from(frames) * REMOTE as u128;
    let max = u128::from(frames) * DATA as u128;
    let bytes = u128::from(bytes);
    bytes >= min && bytes <= max && (bytes - min).is_multiple_of((DATA - REMOTE) as u128)
}

impl RunIndex {
    /// Loads a versioned cache from a caller-selected file outside the run.
    /// Only metadata and the first/last 64 KiB of each segment are read,
    /// not the entire frame stream. Stale/invalid caches must be rebuilt.
    pub fn load(
        directory: &Path,
        cache: &Path,
        config: IndexConfig,
        cancel: &CancelToken,
    ) -> Result<Self> {
        let snap = snapshot(directory, config, cancel)?;
        let cache = checked_cache_path(&snap.directory, cache)?;
        if !fs::symlink_metadata(&cache)?.file_type().is_file() {
            return Err(IndexError::InvalidCache);
        }
        let mut bytes = Vec::new();
        File::open(cache)?
            .take(config.max_cache_bytes() + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > config.max_cache_bytes() || bytes.len() < 16 {
            return Err(IndexError::InvalidCache);
        }
        let (body, checksum) = bytes.split_at(bytes.len() - 8);
        if &body[..8] != MAGIC || fnv(body).to_le_bytes() != checksum {
            return Err(IndexError::InvalidCache);
        }
        let identity_prefix = prefix(&snap, config);
        let mut body = body
            .strip_prefix(identity_prefix.as_slice())
            .ok_or(IndexError::Stale)?;
        let header = Mdf4Writer::<File>::recording_header_bytes();
        let mut segments = Vec::with_capacity(snap.identities.len());
        let mut first = 0;
        let mut total = 0_usize;
        for &identity in &snap.identities {
            check(cancel)?;
            let min = take(&mut body)?;
            let max = take(&mut body)?;
            let ordered = match take(&mut body)? {
                0 => false,
                1 => true,
                _ => return Err(IndexError::InvalidCache),
            };
            let frames = identity.frames()?;
            let count = points_required(identity, config.stride)?;
            total = total
                .checked_add(count)
                .filter(|&n| n <= config.max_entries)
                .ok_or(IndexError::Limit)?;
            if min > max || body.len() / 16 < count {
                return Err(IndexError::InvalidCache);
            }
            let mut points = Vec::with_capacity(count);
            let mut previous = None::<Point>;
            for _ in 0..count {
                let point = Point {
                    offset: take(&mut body)?,
                    ns: take(&mut body)?,
                };
                if point.ns < min || point.ns > max || point.offset >= identity.file.len {
                    return Err(IndexError::InvalidCache);
                }
                if let Some(last) = previous {
                    if !point
                        .offset
                        .checked_sub(last.offset)
                        .is_some_and(|span| valid_span(span, config.stride))
                        || (ordered && point.ns < last.ns)
                    {
                        return Err(IndexError::InvalidCache);
                    }
                } else if point.offset != header || (ordered && point.ns != min) {
                    return Err(IndexError::InvalidCache);
                }
                previous = Some(point);
                points.push(point);
            }
            let last = previous.ok_or(IndexError::InvalidCache)?;
            let tail_frames = frames - (count as u64 - 1) * config.stride;
            if !valid_span(identity.file.len - last.offset, tail_frames) {
                return Err(IndexError::InvalidCache);
            }
            segments.push(Segment {
                identity,
                first,
                frames,
                min,
                max,
                ordered,
                points,
            });
            first = add(first, frames)?;
        }
        if !body.is_empty() {
            return Err(IndexError::InvalidCache);
        }
        check(cancel)?;
        Ok(Self::assemble(snap, config, header, segments, total))
    }

    /// Saves an index to an explicitly selected .cnxmfi cache file. Its parent must
    /// exist outside the run. Writes a unique sibling, syncs and renames.
    /// Existing regular cache files may be replaced; the run is never edited.
    pub fn save(&self, cache: &Path, cancel: &CancelToken) -> Result<()> {
        let snap = snapshot(&self.directory, self.config, cancel)?;
        if snap.marker != self.marker
            || snap.provenance != self.provenance
            || !snap
                .identities
                .iter()
                .copied()
                .eq(self.segments.iter().map(|segment| segment.identity))
        {
            return Err(IndexError::Stale);
        }
        let cache = checked_cache_path(&self.directory, cache)?;
        match fs::symlink_metadata(&cache) {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(IndexError::InvalidCache);
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut bytes = prefix(&snap, self.config);
        for segment in &self.segments {
            check(cancel)?;
            put(&mut bytes, segment.min);
            put(&mut bytes, segment.max);
            put(&mut bytes, u64::from(segment.ordered));
            for point in &segment.points {
                put(&mut bytes, point.offset);
                put(&mut bytes, point.ns);
            }
        }
        let checksum = fnv(&bytes);
        put(&mut bytes, checksum);
        if bytes.len() as u64 > self.config.max_cache_bytes() {
            return Err(IndexError::Limit);
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (temp, mut file) = loop {
            let path = cache.with_file_name(format!(
                ".cnx-mdf4-index-{}-{}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => break (path, file),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        };
        let result = (|| {
            for chunk in bytes.chunks(BUFFER) {
                check(cancel)?;
                file.write_all(chunk)?;
            }
            file.sync_all()?;
            drop(file);
            check(cancel)?;
            fs::rename(&temp, &cache)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

fn checked_cache_path(directory: &Path, cache: &Path) -> Result<PathBuf> {
    if cache.extension().and_then(|ext| ext.to_str()) != Some("cnxmfi") {
        return Err(IndexError::InvalidCache);
    }
    let name = cache.file_name().ok_or(IndexError::InvalidCache)?;
    let parent = cache
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = fs::canonicalize(parent)?;
    if parent.starts_with(directory) {
        return Err(IndexError::InvalidCache);
    }
    Ok(parent.join(name))
}

/// How the index was obtained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexOrigin {
    /// Cache identity and checksum matched.
    Cache,
    /// Missing, stale or invalid cache was rebuilt.
    Rebuilt(IndexError),
}

/// Index load/build result. Saving a cache is optional and nonfatal.
pub struct LoadedIndex {
    /// Immutable shareable index.
    pub index: Arc<RunIndex>,
    /// Cache origin.
    pub origin: IndexOrigin,
    /// Cache save failure after a successful rebuild.
    pub save_error: Option<IndexError>,
}

/// Uses a valid cache or rebuilds on a miss, stale identity or invalid cache.
/// Source errors and cancellation propagate. No fallback to incomplete input.
pub fn load_or_build(
    directory: &Path,
    cache: &Path,
    config: IndexConfig,
    cancel: &CancelToken,
) -> Result<LoadedIndex> {
    let reason = match RunIndex::load(directory, cache, config, cancel) {
        Ok(index) => {
            return Ok(LoadedIndex {
                index: Arc::new(index),
                origin: IndexOrigin::Cache,
                save_error: None,
            })
        }
        Err(
            error @ (IndexError::Stale
            | IndexError::InvalidCache
            | IndexError::Io(io::ErrorKind::NotFound)),
        ) => error,
        Err(error) => return Err(error),
    };
    let index = RunIndex::build(directory, config, cancel)?;
    let save_error = index.save(cache, cancel).err();
    check(cancel)?;
    Ok(LoadedIndex {
        index: Arc::new(index),
        origin: IndexOrigin::Rebuilt(reason),
        save_error,
    })
}

/// One indexed record and its segment-local byte offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexedFrame {
    /// One-based segment number.
    pub segment: u64,
    /// Native record offset and observation.
    pub frame: RecordedFrame,
    /// Original run-local observation metadata when a v2 companion exists.
    pub provenance: Option<super::provenance::OriginalProvenance>,
}

/// Independent ordered file cursor. Holds at most one segment input buffer.
/// Seek by ordinal scans fewer than stride records after the nearest point.
/// Time seek uses binary search for nondecreasing time; unordered runs use
/// a cancellable linear scan, never invent a timestamp ordering.
pub struct IndexedReader {
    index: Arc<RunIndex>,
    cancel: CancelToken,
    ordinal: u64,
    segment: usize,
    offset: u64,
    input: Option<BufReader<File>>,
    provenance: Option<super::provenance::ProvenanceReader>,
    pending: Option<IndexedFrame>,
    failed: bool,
}

impl IndexedReader {
    fn guard(&self) -> Result<()> {
        check(&self.cancel)?;
        if self.failed {
            Err(IndexError::InvalidRun)
        } else {
            Ok(())
        }
    }

    fn raw_next(&mut self) -> Result<Option<IndexedFrame>> {
        self.guard()?;
        if self.ordinal == self.index.frames() {
            return Ok(None);
        }
        let segment = &self.index.segments[self.segment];
        if self.input.is_none() {
            self.input = Some(open_at(
                &self.index.directory,
                segment.identity,
                self.offset,
            )?);
        }
        let offset = self.offset;
        let (observed, used) = decode(self.input.as_mut().expect("open input"), self.ordinal)?;
        if self.index.marker.provenance && self.provenance.is_none() {
            let index = &self.index;
            self.provenance = open_provenance(&index.directory, index.marker, &index.issues)?;
        }
        let provenance = self
            .provenance
            .as_mut()
            // An interruption may lose the last records of the companion.
            .filter(|reader| self.ordinal < reader.records())
            .map(|reader| reader.read_for(self.ordinal, observed.channel, observed.timestamp.ticks))
            .transpose()?;
        self.offset = add(self.offset, used)?;
        self.ordinal = add(self.ordinal, 1)?;
        let frame = IndexedFrame {
            provenance,
            segment: segment.identity.file.number,
            frame: RecordedFrame {
                original_provenance: None,
                timeline_ns: observed.timestamp.ticks,
                observed,
                offset,
            },
        };
        if self.ordinal == add(segment.first, segment.frames)? {
            if self.offset != segment.identity.end {
                return Err(IndexError::InvalidRun);
            }
            self.segment += 1;
            self.offset = self.index.header;
            self.input = None;
        }
        Ok(Some(frame))
    }

    /// Read next record in file order. Errors are terminal until a new
    /// cursor is created; invalid seek requests do not poison a healthy one.
    pub fn read_next(&mut self) -> Result<Option<IndexedFrame>> {
        let result = self.guard().and_then(|()| {
            if let Some(frame) = self.pending.take() {
                Ok(Some(frame))
            } else {
                self.raw_next()
            }
        });
        self.failed |= result.is_err();
        result
    }

    fn position(&mut self, ordinal: u64) -> Result<()> {
        self.pending = None;
        self.input = None;
        if ordinal == self.index.frames() {
            self.ordinal = ordinal;
            self.segment = self.index.segments.len();
            return Ok(());
        }
        self.segment = self
            .index
            .segments
            .partition_point(|segment| segment.first + segment.frames <= ordinal);
        let segment = &self.index.segments[self.segment];
        let point = (ordinal - segment.first) / self.index.config.stride;
        self.ordinal = segment.first + point * self.index.config.stride;
        self.offset = segment.points[point as usize].offset;
        while self.ordinal < ordinal {
            self.raw_next()?.ok_or(IndexError::InvalidRun)?;
        }
        Ok(())
    }

    /// Positions the next record at a run-local ordinal (frame count means EOF).
    pub fn seek_ordinal(&mut self, ordinal: u64) -> Result<()> {
        self.guard()?;
        if ordinal > self.index.frames() {
            return Err(IndexError::InvalidSeek);
        }
        let result = self.position(ordinal);
        self.failed |= result.is_err();
        result
    }

    /// Positions the next record at the first file-order timestamp >= target.
    pub fn seek_time(&mut self, target: u64) -> Result<()> {
        self.guard()?;
        let start = if self.index.bounds().is_none_or(|(_, hi)| target > hi) {
            self.index.frames()
        } else if self.index.ordered {
            let segment = &self.index.segments[self
                .index
                .segments
                .partition_point(|segment| segment.max < target)];
            let point = segment
                .points
                .partition_point(|point| point.ns < target)
                .saturating_sub(1);
            segment.first + point as u64 * self.index.config.stride
        } else {
            0
        };
        self.seek_ordinal(start)?;
        loop {
            match self.read_next()? {
                Some(frame) if frame.frame.timeline_ns >= target => {
                    self.pending = Some(frame);
                    return Ok(());
                }
                Some(_) => {}
                None => return Ok(()),
            }
        }
    }
}

fn replay_error(error: IndexError) -> ReadError {
    ReadError {
        offset: 0,
        kind: match error {
            IndexError::Cancelled => ReadErrorKind::Cancelled,
            IndexError::Io(kind) => ReadErrorKind::Io(kind),
            IndexError::InvalidSeek => ReadErrorKind::InvalidSeek,
            _ => ReadErrorKind::InvalidBlock("native MDF4 indexed run"),
        },
    }
}

impl FrameSource for IndexedReader {
    fn next_frame(&mut self) -> std::result::Result<Option<RecordedFrame>, ReadError> {
        self.read_next()
            .map(|frame| {
                frame.map(|mut frame| {
                    frame.frame.original_provenance = frame.provenance;
                    frame.frame
                })
            })
            .map_err(replay_error)
    }

    fn seek_to_time(&mut self, timeline_ns: u64) -> std::result::Result<(), ReadError> {
        self.seek_time(timeline_ns).map_err(replay_error)
    }

    fn bounds(&self) -> Option<(u64, u64)> {
        self.index.bounds()
    }
}
