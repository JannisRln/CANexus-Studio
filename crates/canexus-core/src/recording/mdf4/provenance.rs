//! Lossless original clock and source metadata for a native rolling MDF4 run.
//!
//! The standard MDF4 segments retain their calibrated nanosecond timeline.
//! A versioned, fixed-record companion stores the original observations'
//! identity and clock metadata by run-local ordinal. Epoch labels are local
//! to this run, not global process identities. A v2 completion marker
//! requires the companion; a v1 run has no such provenance claim.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::*;
use crate::recording::reader::CancelToken;
use crate::time::ClockDomainId;

pub(super) const NAME: &str = "mdf4-provenance.cnxp";
pub(super) const PENDING: &str = "mdf4-provenance.cnxp.partial";
const MAGIC: &[u8; 8] = b"CNXMPR01";
const SALVAGED_MAGIC: &[u8; 8] = b"CNXMPS01";
const MAX_HEADER: usize = 2 * 1024 * 1024;
const RECORD: u64 = 32;

/// Additional managed writer buffer for lossless provenance recording.
pub const PROVENANCE_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRoute {
    source: u64,
    channel: u32,
    output: u32,
    domain: u64,
    resolution: [u64; 2],
    reference_domain: u64,
    anchor_tick: u64,
    anchor_ns: i128,
    rate: [u64; 2],
    valid_ticks: [u64; 2],
    uncertainty_ns: u64,
}

fn ratio(resolution: TimestampResolution) -> [u64; 2] {
    [resolution.numerator_ns(), resolution.denominator()]
}

fn resolution(ratio: [u64; 2]) -> io::Result<TimestampResolution> {
    TimestampResolution::new(ratio[0], ratio[1])
        .ok_or_else(|| invalid_data("invalid provenance resolution"))
}

impl From<&Mdf4Route> for StoredRoute {
    fn from(route: &Mdf4Route) -> Self {
        let c = &route.calibration;
        Self {
            source: route.source.get(),
            channel: route.channel.get(),
            output: route.output_channel.get(),
            domain: c.source.domain.get(),
            resolution: ratio(c.source_resolution),
            reference_domain: c.reference.domain.get(),
            anchor_tick: c.anchor_tick,
            anchor_ns: c.anchor_ns,
            rate: ratio(c.rate),
            valid_ticks: [*c.valid_ticks.start(), *c.valid_ticks.end()],
            uncertainty_ns: c.uncertainty_ns,
        }
    }
}

impl StoredRoute {
    fn calibration(&self) -> io::Result<ClockCalibration> {
        Ok(ClockCalibration {
            source: ClockEpoch {
                domain: ClockDomainId::new(self.domain),
                generation: 1,
            },
            source_resolution: resolution(self.resolution)?,
            reference: ClockEpoch {
                domain: ClockDomainId::new(self.reference_domain),
                generation: 1,
            },
            anchor_tick: self.anchor_tick,
            anchor_ns: self.anchor_ns,
            rate: resolution(self.rate)?,
            valid_ticks: self.valid_ticks[0]..=self.valid_ticks[1],
            uncertainty_ns: self.uncertainty_ns,
        })
    }
}

/// Exact original observation metadata and the calibrated uncertainty bounds.
/// Original source and channel are run-local labels, not live device handles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OriginalProvenance {
    /// Original source-local sequence identity.
    pub id: crate::event::RawEventId,
    /// Original logical channel.
    pub channel: ChannelId,
    /// Original timestamp including rational resolution and origin/quality.
    pub timestamp: EventTimestamp,
    /// Reference clock epoch used by the persisted calibration.
    pub reference: ClockEpoch,
    /// Inclusive calibrated reference nanosecond bounds.
    pub reference_bounds_ns: (i128, i128),
}

/// End condition while validating a provenance companion prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SalvageEnd {
    /// The file ended on a complete record boundary.
    EndOfFile,
    /// The file ended inside a fixed-size record.
    TruncatedRecord,
    /// A complete record failed route, timestamp, or field validation.
    InvalidRecord,
}

/// Evidence for a companion recovery artifact; this does not assert that the
/// source recording completed or that its MDF4 data files are intact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SalvageReport {
    /// Number of complete, validated records in the salvaged prefix.
    pub records: u64,
    /// Bytes through the last validated record, including the route header.
    pub valid_bytes: u64,
    /// Why scanning stopped.
    pub end: SalvageEnd,
}

type RouteTable = HashMap<u32, (StoredRoute, ClockCorrelation)>;
type RouteInputs = HashMap<(u64, u32), u32>;

fn read_route_header(input: &mut impl Read) -> io::Result<(Vec<u8>, RouteTable, RouteInputs)> {
    let mut fixed = [0; 12];
    input.read_exact(&mut fixed)?;
    if &fixed[..8] != MAGIC {
        return Err(invalid_data("unknown MDF4 provenance version"));
    }
    let len = u32::from_le_bytes(fixed[8..].try_into().expect("header length")) as usize;
    if len == 0 || len > MAX_HEADER {
        return Err(invalid_data("invalid MDF4 provenance header length"));
    }
    let mut data = vec![0; len];
    input.read_exact(&mut data)?;
    let stored: Vec<StoredRoute> = serde_json::from_slice(&data).map_err(io::Error::other)?;
    if stored.is_empty() || stored.len() > MAX_ROUTES {
        return Err(invalid_data("invalid MDF4 provenance route count"));
    }
    let reference = stored[0].reference_domain;
    let mut routes = HashMap::with_capacity(stored.len());
    let mut route_inputs = HashMap::with_capacity(stored.len());
    for route in stored {
        if route.output >= u32::from(u16::MAX)
            || route.reference_domain != reference
            || route_inputs
                .insert((route.source, route.channel), route.output)
                .is_some()
        {
            return Err(invalid_data("invalid MDF4 provenance route"));
        }
        let correlation = ClockCorrelation::new(route.calibration()?)
            .map_err(|_| invalid_data("invalid MDF4 provenance calibration"))?;
        if routes.insert(route.output, (route, correlation)).is_some() {
            return Err(invalid_data("duplicate MDF4 provenance output"));
        }
    }
    let mut header = Vec::with_capacity(fixed.len() + data.len());
    header.extend_from_slice(&fixed);
    header.extend_from_slice(&data);
    Ok((header, routes, route_inputs))
}

fn validate_record(bytes: &[u8; RECORD as usize], routes: &RouteTable) -> io::Result<()> {
    let output = u32::from_le_bytes(bytes[..4].try_into().expect("output channel"));
    if bytes[6..8] != [0, 0] {
        return Err(invalid_data("invalid MDF4 provenance reserved bytes"));
    }
    let (route, correlation) = routes
        .get(&output)
        .ok_or_else(|| invalid_data("unknown MDF4 provenance route"))?;
    let origin = match bytes[4] {
        0 => TimestampOrigin::Hardware,
        1 => TimestampOrigin::Host,
        2 => TimestampOrigin::Synthetic,
        _ => return Err(invalid_data("invalid MDF4 provenance origin")),
    };
    let quality = match bytes[5] {
        0 => TimestampQuality::Uncorrelated,
        1 => TimestampQuality::Estimated,
        2 => TimestampQuality::Synchronized,
        _ => return Err(invalid_data("invalid MDF4 provenance quality")),
    };
    let timestamp = EventTimestamp::new(
        read_u64(&bytes[16..24]),
        ClockDomainId::new(route.domain),
        resolution(route.resolution)?,
        origin,
        quality,
    );
    let mapped = correlation
        .map(
            ClockEpoch {
                domain: timestamp.domain,
                generation: 1,
            },
            timestamp,
        )
        .map_err(|_| invalid_data("invalid MDF4 provenance clock"))?;
    let (lower, upper) = mapped.bounds_ns();
    let center = lower
        .checked_add(
            upper
                .checked_sub(lower)
                .ok_or_else(|| invalid_data("invalid MDF4 provenance bounds"))?
                / 2,
        )
        .and_then(|center| u64::try_from(center).ok())
        .ok_or_else(|| invalid_data("invalid MDF4 provenance bounds"))?;
    if center != read_u64(&bytes[24..32]) {
        return Err(invalid_data("MDF4 provenance calibration mismatch"));
    }
    Ok(())
}

/// Validates the consecutive companion prefix and publishes it as a distinct
/// salvage artifact. The input is never modified, and the output uses a
/// different magic so it cannot be mistaken for a committed companion.
///
/// The destination must end in `.salvaged.cnxp` and must not exist. A failed
/// attempt can leave a sibling `.salvaging` file; it never creates the final
/// destination unless the prefix was synced successfully.
pub fn salvage_companion(
    source: &Path,
    destination: &Path,
    cancel: &CancelToken,
) -> io::Result<SalvageReport> {
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if !fs::symlink_metadata(source)?.file_type().is_file() {
        return Err(invalid_input("expected regular MDF4 provenance file"));
    }
    let mut input = BufReader::with_capacity(PROVENANCE_BUFFER_BYTES, File::open(source)?);
    let (mut header, routes, _) = read_route_header(&mut input)?;
    header[..8].copy_from_slice(SALVAGED_MAGIC);
    let header_bytes = header.len() as u64;
    let source_len = input.get_ref().metadata()?.len();
    if source_len < header_bytes {
        return Err(invalid_data("truncated MDF4 provenance header"));
    }
    let data_bytes = source_len - header_bytes;
    let complete_records = data_bytes / RECORD;
    let has_partial_record = !data_bytes.is_multiple_of(RECORD);
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid_input("missing recovery destination filename"))?;
    if !name.ends_with(".salvaged.cnxp") || name == NAME || name == PENDING {
        return Err(invalid_input(
            "recovery destination must end in .salvaged.cnxp",
        ));
    }
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut pending_name = destination
        .file_name()
        .expect("validated destination filename")
        .to_os_string();
    pending_name.push(".salvaging");
    let pending = destination.with_file_name(pending_name);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&pending)?;
    let mut output = BufWriter::with_capacity(PROVENANCE_BUFFER_BYTES, file);
    output.write_all(&header)?;
    let mut report = SalvageReport {
        records: 0,
        valid_bytes: header_bytes,
        end: if has_partial_record {
            SalvageEnd::TruncatedRecord
        } else {
            SalvageEnd::EndOfFile
        },
    };
    for _ in 0..complete_records {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let mut bytes = [0; RECORD as usize];
        input.read_exact(&mut bytes)?;
        if validate_record(&bytes, &routes).is_err() {
            report.end = SalvageEnd::InvalidRecord;
            break;
        }
        output.write_all(&bytes)?;
        report.records = report.records.saturating_add(1);
        report.valid_bytes = report.valid_bytes.saturating_add(RECORD);
    }
    if report.records == 0 {
        return Err(invalid_data(
            "no complete MDF4 provenance record to salvage",
        ));
    }
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    output.flush()?;
    output.get_ref().sync_all()?;
    drop(output);
    if cancel.is_cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    fs::hard_link(&pending, destination)?;
    let _ = fs::remove_file(pending);
    Ok(report)
}

pub(super) struct ProvenanceWriter {
    file: BufWriter<File>,
    pending: PathBuf,
    destination: PathBuf,
    _reservation: MemoryReservation,
}

impl ProvenanceWriter {
    pub(super) fn start(config: &Mdf4RecordingConfig) -> io::Result<Self> {
        let reservation = config
            .buffer_budget
            .try_reserve_bytes(PROVENANCE_BUFFER_BYTES)
            .ok_or_else(|| io::Error::other("MDF4 provenance buffer budget exhausted"))?;
        let routes: Vec<_> = config.routes.iter().map(StoredRoute::from).collect();
        let data = serde_json::to_vec(&routes).map_err(io::Error::other)?;
        if data.len() > MAX_HEADER {
            return Err(invalid_input("MDF4 provenance header too large"));
        }
        let pending = config.destination.join(PENDING);
        let destination = config.destination.join(NAME);
        let mut file = BufWriter::with_capacity(
            PROVENANCE_BUFFER_BYTES,
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&pending)?,
        );
        file.write_all(MAGIC)?;
        file.write_all(&(data.len() as u32).to_le_bytes())?;
        file.write_all(&data)?;
        file.flush()?;
        Ok(Self {
            file,
            pending,
            destination,
            _reservation: reservation,
        })
    }

    pub(super) fn write(
        &mut self,
        original: &Observed<CanFrame>,
        mapped: &Observed<CanFrame>,
    ) -> io::Result<()> {
        let mut bytes = [0; RECORD as usize];
        bytes[..4].copy_from_slice(&mapped.channel.get().to_le_bytes());
        bytes[4] = match original.timestamp.origin {
            TimestampOrigin::Hardware => 0,
            TimestampOrigin::Host => 1,
            TimestampOrigin::Synthetic => 2,
            TimestampOrigin::Imported => 3,
        };
        bytes[5] = match original.timestamp.quality {
            TimestampQuality::Uncorrelated => 0,
            TimestampQuality::Estimated => 1,
            TimestampQuality::Synchronized => 2,
            TimestampQuality::Discontinuous => 3,
        };
        bytes[8..16].copy_from_slice(&original.id.sequence.to_le_bytes());
        bytes[16..24].copy_from_slice(&original.timestamp.ticks.to_le_bytes());
        bytes[24..32].copy_from_slice(&mapped.timestamp.ticks.to_le_bytes());
        self.file.write_all(&bytes)
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        drop(self.file);
        fs::hard_link(&self.pending, &self.destination)?;
        fs::remove_file(&self.pending)
    }
}

/// Bounded, seekable reader of a committed run's original metadata. Reads one
/// fixed record at a time; it does not allocate in proportion to file length.
pub struct ProvenanceReader {
    input: BufReader<File>,
    data_start: u64,
    records: u64,
    next: u64,
    routes: HashMap<u32, (StoredRoute, ClockCorrelation)>,
    route_inputs: HashMap<(u64, u32), u32>,
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("fixed u64 field"))
}

impl ProvenanceReader {
    /// Opens a regular companion and validates its bounded route table and
    /// exact length against the committed MDF4 record count.
    pub fn open(directory: &Path, records: u64) -> io::Result<Self> {
        let (reader, rest) = Self::open_file(&directory.join(NAME))?;
        if rest != 0 || reader.records != records {
            return Err(invalid_data("MDF4 provenance record count mismatch"));
        }
        Ok(reader)
    }

    /// Opens the companion of an interrupted run. It may have more or fewer
    /// records than the segments have frames ([`Self::records`]).
    pub fn open_unfinished(directory: &Path) -> io::Result<Self> {
        let path = Self::unfinished_path(directory).ok_or(io::ErrorKind::NotFound)?;
        Ok(Self::open_file(&path)?.0)
    }

    /// The companion of an interrupted run, which may be sealed already.
    pub(super) fn unfinished_path(directory: &Path) -> Option<PathBuf> {
        [NAME, PENDING]
            .map(|name| directory.join(name))
            .into_iter()
            .find(|path| path.is_file())
    }

    /// Also gives the number of bytes after the last complete record.
    fn open_file(path: &Path) -> io::Result<(Self, u64)> {
        if !fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(invalid_data("MDF4 provenance is not a regular file"));
        }
        let mut input = BufReader::with_capacity(PROVENANCE_BUFFER_BYTES, File::open(path)?);
        let (header, routes, route_inputs) = read_route_header(&mut input)?;
        let data_start = header.len() as u64;
        let bytes = input.get_ref().metadata()?.len();
        let bytes = bytes
            .checked_sub(data_start)
            .ok_or_else(|| invalid_data("MDF4 provenance is too short"))?;
        let reader = Self {
            input,
            data_start,
            records: bytes / RECORD,
            next: 0,
            routes,
            route_inputs,
        };
        Ok((reader, bytes % RECORD))
    }

    /// Number of frames with original metadata.
    #[must_use]
    pub const fn records(&self) -> u64 {
        self.records
    }

    /// Correlates a recorded sidecar event using the same persisted route
    /// calibration as the MDF4 frames. Out-of-route, discontinuous, imported
    /// or out-of-validity timestamps are rejected rather than extrapolated.
    pub fn correlate_timestamp(
        &self,
        source: SourceId,
        channel: ChannelId,
        timestamp: EventTimestamp,
    ) -> Result<
        crate::time::correlation::CorrelatedTimestamp,
        crate::time::correlation::CorrelationError,
    > {
        let output = self
            .route_inputs
            .get(&(source.get(), channel.get()))
            .ok_or(crate::time::correlation::CorrelationError::SourceMismatch)?;
        let (_, correlation) = self
            .routes
            .get(output)
            .ok_or(crate::time::correlation::CorrelationError::SourceMismatch)?;
        correlation.map(
            ClockEpoch {
                domain: timestamp.domain,
                generation: 1,
            },
            timestamp,
        )
    }

    /// Reads an ordinal's metadata and checks the companion's output channel
    /// and calibrated time against the actual native frame. A stale/mismatched
    /// record is rejected, never silently applied to another observation.
    pub fn read_for(
        &mut self,
        ordinal: u64,
        output: ChannelId,
        timeline_ns: u64,
    ) -> io::Result<OriginalProvenance> {
        if ordinal >= self.records {
            return Err(invalid_data("MDF4 provenance ordinal out of range"));
        }
        if self.next != ordinal {
            self.input
                .seek(SeekFrom::Start(self.data_start + ordinal * RECORD))?;
        }
        // A failed read must seek explicitly on the next attempt.
        self.next = u64::MAX;
        let mut bytes = [0; RECORD as usize];
        self.input.read_exact(&mut bytes)?;
        let channel = u32::from_le_bytes(bytes[..4].try_into().expect("output channel"));
        if channel != output.get()
            || bytes[6..8] != [0, 0]
            || read_u64(&bytes[24..32]) != timeline_ns
        {
            return Err(invalid_data("MDF4 provenance does not match native record"));
        }
        let (route, correlation) = self
            .routes
            .get(&channel)
            .ok_or_else(|| invalid_data("unknown MDF4 provenance route"))?;
        let origin = match bytes[4] {
            0 => TimestampOrigin::Hardware,
            1 => TimestampOrigin::Host,
            2 => TimestampOrigin::Synthetic,
            _ => return Err(invalid_data("invalid MDF4 provenance origin")),
        };
        let quality = match bytes[5] {
            0 => TimestampQuality::Uncorrelated,
            1 => TimestampQuality::Estimated,
            2 => TimestampQuality::Synchronized,
            _ => return Err(invalid_data("invalid MDF4 provenance quality")),
        };
        let timestamp = EventTimestamp::new(
            read_u64(&bytes[16..24]),
            ClockDomainId::new(route.domain),
            resolution(route.resolution)?,
            origin,
            quality,
        );
        let mapped = correlation
            .map(
                ClockEpoch {
                    domain: timestamp.domain,
                    generation: 1,
                },
                timestamp,
            )
            .map_err(|_| invalid_data("invalid MDF4 provenance clock"))?;
        let (lo, hi) = mapped.bounds_ns();
        let lower = u64::try_from(lo).map_err(|_| invalid_data("invalid lower clock bound"))?;
        let upper = u64::try_from(hi).map_err(|_| invalid_data("invalid upper clock bound"))?;
        if lower + (upper - lower) / 2 != timeline_ns {
            return Err(invalid_data("MDF4 provenance calibration mismatch"));
        }
        self.next = ordinal + 1;
        Ok(OriginalProvenance {
            id: crate::event::RawEventId {
                source: SourceId::new(route.source),
                sequence: read_u64(&bytes[8..16]),
            },
            channel: ChannelId::new(route.channel),
            timestamp,
            reference: mapped.reference(),
            reference_bounds_ns: (lo, hi),
        })
    }
}
