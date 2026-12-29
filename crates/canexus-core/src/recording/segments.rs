//! Ordered sets of rolled PCAPNG segments with completeness verification.
//!
//! A directory written by [`super::pcapng::rolling::RollingRecorder`] holds
//! `segment-<20 digits>.pcapng` files, optionally one `.partial` segment that
//! was never sealed, and a `recording.complete` marker published only after
//! the whole run succeeded. This module opens such a directory, reports what
//! is missing or incomplete, builds a bounded per-segment index, and reads the
//! series as one seekable frame stream. Segment files are opened one at a
//! time; memory does not grow with the number of frames. Related requirements:
//! REQ-LOG-001, REQ-LOG-005 (rollover), REQ-TRACE-046/047/048.

use std::{
    fs::{self, File},
    io::{self, BufReader},
    path::{Path, PathBuf},
};

use super::{
    reader::{
        build_index, CancelToken, FileIndex, IndexConfig, IndexError, PcapNgReader, ReadError,
        ReadErrorKind, ReaderLimits, RecordedFrame,
    },
    replay::FrameSource,
};

pub(super) const MARKER_NAME: &str = "recording.complete";
const MAX_MARKER_BYTES: u64 = 4096;
const MAX_REPORTED_ENTRIES: usize = 64;
/// Largest total number of index entries across a set.
pub const MAX_SET_INDEX_ENTRIES: usize = 1 << 20;
const MARKER_VERSION: &str = "canexus-recording-v1";
/// Largest number of segment files accepted from one directory.
pub const MAX_SEGMENTS: usize = 100_000;

/// A reason a recording cannot be presented as complete.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SegmentIssue {
    /// No `recording.complete` marker: the run did not finish successfully
    /// (or was not yet committed).
    MissingMarker,
    /// The marker exists but cannot be parsed.
    InvalidMarker,
    /// Sealed segment numbers `first..=last` are absent.
    MissingSegments {
        /// First missing number.
        first: u64,
        /// Last missing number.
        last: u64,
    },
    /// An unsealed `.partial` segment exists.
    PendingSegment {
        /// Segment number.
        number: u64,
    },
    /// The marker declares a different number of sealed segments.
    SegmentCountMismatch {
        /// Declared by the marker.
        expected: u64,
        /// Found on disk.
        found: u64,
    },
    /// The marker declares a different total of sealed bytes.
    ByteCountMismatch {
        /// Declared by the marker.
        expected: u64,
        /// Sum of sealed file sizes.
        found: u64,
    },
    /// The marker declares a different number of recorded frames
    /// (checked by [`SegmentSet::verify_frames`]).
    FrameCountMismatch {
        /// Declared by the marker.
        expected: u64,
        /// Frames present in the indexed segments.
        found: u64,
    },
    /// A directory entry named like a segment or marker was ignored because
    /// it is a symlink, not a regular file, or not valid UTF-8 (lossy name).
    UnsupportedEntry {
        /// Entry name (lossy for non-UTF-8).
        name: String,
    },
    /// An unsealed (`.partial`) segment that [`SegmentSet::open_unfinished`]
    /// reads as far as it was written.
    UnfinishedSegment {
        /// Segment number.
        number: u64,
    },
    /// A segment ends in a truncated block.
    TruncatedSegment {
        /// Segment number.
        number: u64,
    },
}

/// Failure of a set operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SetError {
    /// Filesystem failure.
    Io(io::ErrorKind),
    /// More than [`MAX_SEGMENTS`] segments.
    TooManySegments,
    /// A segment could not be indexed or read.
    Segment {
        /// Segment number.
        number: u64,
        /// Cause.
        error: ReadError,
    },
    /// Index construction failed for a non-read reason.
    Index(IndexError),
    /// Cancelled.
    Cancelled,
    /// The set-level index would exceed [`MAX_SET_INDEX_ENTRIES`].
    IndexTooLarge,
    /// The index does not describe the current segment files; rebuild it.
    StaleIndex,
}

/// One segment file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SegmentFile {
    /// One-based segment number from the file name.
    pub number: u64,
    /// File path.
    pub path: PathBuf,
    /// Length in bytes when the directory was scanned.
    pub len: u64,
}

#[derive(Clone, Copy, Debug)]
struct Marker {
    segments: u64,
    recorded: u64,
    bytes: u64,
    bus_events: Option<u64>,
}

/// An ordered view of a rolled recording directory.
#[derive(Clone, Debug)]
pub struct SegmentSet {
    sealed: Vec<SegmentFile>,
    pending: Vec<SegmentFile>,
    marker: Option<Marker>,
    issues: Vec<SegmentIssue>,
}

fn parse_segment_name(name: &str) -> Option<(u64, bool)> {
    let rest = name.strip_prefix("segment-")?;
    let (digits, pending) = if let Some(digits) = rest.strip_suffix(".pcapng.partial") {
        (digits, true)
    } else {
        (rest.strip_suffix(".pcapng")?, false)
    };
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse::<u64>().ok()?;
    (number != 0).then_some((number, pending))
}

/// Reads at most [`MAX_MARKER_BYTES`]; larger or non-UTF-8 content is invalid.
fn read_marker(path: &Path) -> Result<String, io::ErrorKind> {
    use io::Read;
    let file = File::open(path).map_err(|e| e.kind())?;
    let mut text = Vec::new();
    file.take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut text)
        .map_err(|e| e.kind())?;
    if text.len() as u64 > MAX_MARKER_BYTES {
        return Err(io::ErrorKind::InvalidData);
    }
    String::from_utf8(text).map_err(|_| io::ErrorKind::InvalidData)
}

fn parse_marker(text: &str) -> Option<Marker> {
    let mut lines = text.lines();
    let has_bus_events = match lines.next()? {
        MARKER_VERSION => false,
        "canexus-recording-v2" => true,
        _ => return None,
    };
    let mut bus_events = None;
    let (mut segments, mut recorded, mut bytes) = (None, None, None);
    for line in lines {
        let (key, value) = line.split_once('=')?;
        let value = value.parse::<u64>().ok()?;
        match key {
            "segments" => segments = Some(value),
            "recorded" => recorded = Some(value),
            "bytes" => bytes = Some(value),
            "bus_events" if has_bus_events && bus_events.is_none() => bus_events = Some(value),
            _ => {}
        }
    }
    if has_bus_events != bus_events.is_some() {
        return None;
    }
    Some(Marker {
        bus_events,
        segments: segments?,
        recorded: recorded?,
        bytes: bytes?,
    })
}

fn has_frame(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let mut reader = PcapNgReader::new(BufReader::new(file));
    matches!(reader.next_frame(), Ok(Some(_)))
}

impl SegmentSet {
    /// Scans `directory` without reading segment contents.
    ///
    /// A missing marker, gaps, pending segments and count/byte mismatches
    /// are reported through [`SegmentSet::issues`], not as errors, so a
    /// partially written recording remains readable.
    pub fn open(directory: &Path) -> Result<Self, SetError> {
        Self::scan(directory, false)
    }

    /// Like [`Self::open`], but the unsealed segments of a recording without
    /// a completion marker are segments like the others, if they hold at
    /// least one frame. Files are only read. The recorder may still write to
    /// them, which makes an index stale.
    pub fn open_unfinished(directory: &Path) -> Result<Self, SetError> {
        Self::scan(directory, true)
    }

    fn scan(directory: &Path, unfinished: bool) -> Result<Self, SetError> {
        let io_err = |e: io::Error| SetError::Io(e.kind());
        let mut sealed = Vec::new();
        let mut pending = Vec::new();
        let mut marker_text = None;
        let mut skipped = Vec::new();
        for entry in fs::read_dir(directory).map_err(io_err)? {
            let entry = entry.map_err(io_err)?;
            let os_name = entry.file_name();
            let Some(name) = os_name.to_str() else {
                let lossy = os_name.to_string_lossy();
                if lossy.starts_with("segment-") || lossy.starts_with(MARKER_NAME) {
                    skipped.push(lossy.into_owned());
                }
                continue;
            };
            // `DirEntry::metadata` does not follow symlinks.
            let metadata = entry.metadata().map_err(io_err)?;
            if name == MARKER_NAME {
                marker_text = Some(if metadata.is_file() {
                    read_marker(&entry.path())
                } else {
                    Err(io::ErrorKind::InvalidInput)
                });
                continue;
            }
            let Some((number, is_pending)) = parse_segment_name(name) else {
                continue;
            };
            if !metadata.is_file() {
                skipped.push(name.to_owned());
                continue;
            }
            let file = SegmentFile {
                number,
                path: entry.path(),
                len: metadata.len(),
            };
            let list = if is_pending {
                &mut pending
            } else {
                &mut sealed
            };
            if list.len() >= MAX_SEGMENTS {
                return Err(SetError::TooManySegments);
            }
            list.push(file);
        }
        sealed.sort_by_key(|file| file.number);
        let mut issues = Vec::new();
        if unfinished && marker_text.is_none() {
            // A sealed segment may still have its pending name as well.
            let numbers: Vec<_> = sealed.iter().map(|file| file.number).collect();
            pending.retain(|file| {
                let include = numbers.binary_search(&file.number).is_err()
                    && sealed.len() < MAX_SEGMENTS
                    && has_frame(&file.path);
                if include {
                    issues.push(SegmentIssue::UnfinishedSegment {
                        number: file.number,
                    });
                    sealed.push(file.clone());
                }
                !include
            });
            sealed.sort_by_key(|file| file.number);
        }
        pending.sort_by_key(|file| file.number);
        let marker = match marker_text {
            None => {
                issues.push(SegmentIssue::MissingMarker);
                None
            }
            Some(Err(_)) => {
                issues.push(SegmentIssue::InvalidMarker);
                None
            }
            Some(Ok(text)) => {
                let parsed = parse_marker(&text);
                if parsed.is_none() {
                    issues.push(SegmentIssue::InvalidMarker);
                }
                parsed
            }
        };
        for name in skipped.into_iter().take(MAX_REPORTED_ENTRIES) {
            issues.push(SegmentIssue::UnsupportedEntry { name });
        }
        let mut expected = 1_u64;
        for file in &sealed {
            if file.number > expected {
                issues.push(SegmentIssue::MissingSegments {
                    first: expected,
                    last: file.number - 1,
                });
            }
            expected = file.number.saturating_add(1);
        }
        for file in &pending {
            issues.push(SegmentIssue::PendingSegment {
                number: file.number,
            });
        }
        if let Some(marker) = marker {
            if super::bus_events::companion_count(directory).ok() != Some(marker.bus_events) {
                issues.push(SegmentIssue::UnsupportedEntry {
                    name: super::bus_events::NAME.into(),
                });
            }
            let found = sealed.len() as u64;
            if marker.segments >= expected {
                // Trailing segments after the highest present number.
                issues.push(SegmentIssue::MissingSegments {
                    first: expected,
                    last: marker.segments,
                });
            }
            if marker.segments != found {
                issues.push(SegmentIssue::SegmentCountMismatch {
                    expected: marker.segments,
                    found,
                });
            }
            let bytes = sealed
                .iter()
                .fold(0_u64, |sum, f| sum.saturating_add(f.len));
            if marker.bytes != bytes {
                issues.push(SegmentIssue::ByteCountMismatch {
                    expected: marker.bytes,
                    found: bytes,
                });
            }
        }
        Ok(Self {
            sealed,
            pending,
            marker,
            issues,
        })
    }

    /// Sealed segments, and unfinished ones if asked for, in playback order.
    #[must_use]
    pub fn segments(&self) -> &[SegmentFile] {
        &self.sealed
    }

    /// Unsealed `.partial` segments (readable only on request).
    #[must_use]
    pub fn pending(&self) -> &[SegmentFile] {
        &self.pending
    }

    /// Everything that prevents presenting the recording as complete.
    #[must_use]
    pub fn issues(&self) -> &[SegmentIssue] {
        &self.issues
    }

    /// True only with a valid marker, no gaps, no pending segment and
    /// matching counts. Frame totals additionally need
    /// [`SegmentSet::verify_frames`].
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.issues.is_empty()
    }

    /// Compares the marker's recorded-frame count with an index total.
    #[must_use]
    pub fn verify_frames(&self, index: &SetIndex) -> Option<SegmentIssue> {
        let marker = self.marker?;
        (marker.recorded != index.frames).then_some(SegmentIssue::FrameCountMismatch {
            expected: marker.recorded,
            found: index.frames,
        })
    }

    /// True when any segment's length differs from the indexed length or the
    /// segment list changed; the index must be rebuilt.
    #[must_use]
    pub fn is_stale(&self, index: &SetIndex) -> bool {
        index.files.len() != self.sealed.len()
            || self.sealed.iter().zip(&index.files).any(|(segment, file)| {
                fs::metadata(&segment.path).map_or(true, |m| m.len() != file.file_len)
            })
    }

    /// Builds the bounded index in one sequential pass, cancellable.
    pub fn build_index(
        &self,
        config: IndexConfig,
        limits: ReaderLimits,
        cancel: &CancelToken,
    ) -> Result<SetIndex, SetError> {
        let mut files = Vec::with_capacity(self.sealed.len());
        let (mut frames, mut bounds) = (0_u64, None::<(u64, u64)>);
        let mut truncated = Vec::new();
        let (mut ordered, mut entries_total, mut previous_last) = (true, 0_usize, 0_u64);
        for segment in &self.sealed {
            let file = File::open(&segment.path).map_err(|e| SetError::Io(e.kind()))?;
            let len = file.metadata().map_err(|e| SetError::Io(e.kind()))?.len();
            let mut reader = PcapNgReader::with_limits(BufReader::new(file), limits);
            let index = build_index(&mut reader, config, len, cancel).map_err(|e| match e {
                IndexError::Cancelled => SetError::Cancelled,
                IndexError::Read(error) => SetError::Segment {
                    number: segment.number,
                    error,
                },
                other => SetError::Index(other),
            })?;
            if index.truncated {
                truncated.push(segment.number);
            }
            entries_total = entries_total
                .saturating_add(index.entries.len())
                .saturating_add(index.tables.len());
            if entries_total > MAX_SET_INDEX_ENTRIES {
                return Err(SetError::IndexTooLarge);
            }
            ordered &= index.ordered;
            if let Some((first, last)) = index.bounds {
                ordered &= first >= previous_last;
                previous_last = last;
            }
            frames += index.frames;
            bounds = match (bounds, index.bounds) {
                (None, b) | (b, None) => b,
                (Some((a, b)), Some((c, d))) => Some((a.min(c), b.max(d))),
            };
            files.push(index);
        }
        Ok(SetIndex {
            files,
            frames,
            bounds,
            truncated,
            ordered,
        })
    }
}

/// Per-segment indexes and their totals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetIndex {
    /// One index per sealed segment, in playback order.
    pub files: Vec<FileIndex>,
    /// Total frames across segments.
    pub frames: u64,
    /// Timeline bounds across segments.
    pub bounds: Option<(u64, u64)>,
    /// Numbers of segments that ended in a truncated block.
    pub truncated: Vec<u64>,
    /// True when every segment is ordered and segments do not overlap in
    /// time; otherwise seeks scan from the start.
    pub ordered: bool,
}

/// Reads a segment series as one continuous, seekable frame stream.
pub struct SegmentReader {
    segments: Vec<SegmentFile>,
    index: SetIndex,
    limits: ReaderLimits,
    current: Option<(usize, PcapNgReader<BufReader<File>>)>,
    next_segment: usize,
    stash: Option<RecordedFrame>,
    truncated_segments: Vec<u64>,
    bases: Vec<u64>,
    cancel: Option<CancelToken>,
    failed: bool,
}

impl SegmentReader {
    /// Opens the series for reading. Fails with [`SetError::StaleIndex`] if
    /// the index does not match the files on disk.
    pub fn new(set: &SegmentSet, index: SetIndex, limits: ReaderLimits) -> Result<Self, SetError> {
        if set.is_stale(&index) {
            return Err(SetError::StaleIndex);
        }
        let mut bases = Vec::with_capacity(index.files.len());
        let mut total = 0_u64;
        for file in &index.files {
            bases.push(total);
            total = total.saturating_add(file.frames);
        }
        Ok(Self {
            bases,
            cancel: None,
            failed: false,
            segments: set.sealed.clone(),
            index,
            limits,
            current: None,
            next_segment: 0,
            stash: None,
            truncated_segments: Vec::new(),
        })
    }

    /// Installs a token that cancels reads and seeks.
    pub fn set_cancel(&mut self, token: CancelToken) {
        self.cancel = Some(token);
    }

    /// Segments found truncated while reading (also in the index).
    #[must_use]
    pub fn truncated_segments(&self) -> &[u64] {
        &self.truncated_segments
    }

    /// Number of the segment currently being read, if any.
    #[must_use]
    pub fn current_segment(&self) -> Option<u64> {
        self.current
            .as_ref()
            .map(|(index, _)| self.segments[*index].number)
    }

    fn open_segment(
        &mut self,
        position: usize,
    ) -> Result<PcapNgReader<BufReader<File>>, ReadError> {
        let segment = &self.segments[position];
        let file = File::open(&segment.path).map_err(|e| ReadError {
            offset: 0,
            kind: ReadErrorKind::Io(e.kind()),
        })?;
        let mut reader = PcapNgReader::with_limits(BufReader::new(file), self.limits);
        // Set-global ordinal: fallback sequences continue across segments.
        reader.set_ordinal(self.bases[position]);
        if let Some(token) = &self.cancel {
            reader.set_cancel(token.clone());
        }
        Ok(reader)
    }

    fn advance(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        if self.failed {
            return Ok(None);
        }
        let result = self.advance_inner();
        if matches!(&result, Err(error) if error.is_fatal() && !error.is_truncated()) {
            // A fatal error ends the series; never continue with the next
            // segment and silently skip data.
            self.failed = true;
            self.current = None;
        }
        result
    }

    fn advance_inner(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        loop {
            if self.current.is_none() {
                if self.next_segment >= self.segments.len() {
                    return Ok(None);
                }
                let position = self.next_segment;
                self.next_segment += 1;
                let reader = self.open_segment(position)?;
                self.current = Some((position, reader));
            }
            let Some((position, reader)) = self.current.as_mut() else {
                continue;
            };
            let position = *position;
            match reader.next_frame() {
                Ok(Some(frame)) => return Ok(Some(frame)),
                Ok(None) => self.current = None,
                Err(error) if error.is_truncated() => {
                    self.truncated_segments.push(self.segments[position].number);
                    self.current = None;
                    if self.next_segment >= self.segments.len() {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
}

impl FrameSource for SegmentReader {
    fn next_frame(&mut self) -> Result<Option<RecordedFrame>, ReadError> {
        if let Some(frame) = self.stash.take() {
            return Ok(Some(frame));
        }
        self.advance()
    }

    fn seek_to_time(&mut self, timeline_ns: u64) -> Result<(), ReadError> {
        self.stash = None;
        self.current = None;
        self.failed = false;
        self.truncated_segments.clear();
        // Last segment starting strictly before the target (or the first).
        let after = self
            .index
            .files
            .partition_point(|file| file.bounds.is_none_or(|(first, _)| first < timeline_ns));
        let start = if self.index.ordered {
            after.saturating_sub(1)
        } else {
            0
        };
        // Skip leading empty segments for an in-segment entry lookup.
        let Some(file) = self.index.files.get(start) else {
            self.next_segment = self.segments.len();
            return Ok(());
        };
        let entry = if self.index.ordered {
            file.locate(timeline_ns)
        } else {
            file.entries.first()
        };
        if let Some(entry) = entry.copied() {
            let table = file
                .tables
                .get(entry.table as usize)
                .cloned()
                .ok_or(ReadError {
                    offset: entry.offset,
                    kind: ReadErrorKind::InvalidSeek,
                })?;
            let mut reader = self.open_segment(start)?;
            reader.restore(&table, entry.offset, self.bases[start] + entry.ordinal)?;
            self.current = Some((start, reader));
            self.next_segment = start + 1;
        } else {
            // Entry-less (empty) segment: scan from the next segment on.
            self.next_segment = start;
        }
        loop {
            match self.advance() {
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
