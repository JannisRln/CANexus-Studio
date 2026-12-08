//! Lossless original clock and source metadata for a native rolling MDF4 run.
//!
//! The standard MDF4 segments retain their calibrated nanosecond timeline.
//! A versioned, fixed-record companion stores the original observations'
//! identity and clock metadata by run-local ordinal. Epoch labels are local
//! to this run, not global process identities. A v2 completion marker
//! requires the companion; a v1 run has no such provenance claim.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::*;
use crate::time::ClockDomainId;

pub(super) const NAME: &str = "mdf4-provenance.cnxp";
pub(super) const PENDING: &str = "mdf4-provenance.cnxp.partial";
const MAGIC: &[u8; 8] = b"CNXMPR01";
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
    /// Inclusive calibrated reference nanosecond bounds.
    pub reference_bounds_ns: (i128, i128),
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
}

fn read_u64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes.try_into().expect("fixed u64 field"))
}

impl ProvenanceReader {
    /// Opens a regular companion and validates its bounded route table and
    /// exact length against the committed MDF4 record count.
    pub fn open(directory: &Path, records: u64) -> io::Result<Self> {
        let path = directory.join(NAME);
        if !fs::symlink_metadata(&path)?.file_type().is_file() {
            return Err(invalid_data("MDF4 provenance is not a regular file"));
        }
        let mut input = BufReader::with_capacity(PROVENANCE_BUFFER_BYTES, File::open(path)?);
        let mut header = [0; 12];
        input.read_exact(&mut header)?;
        if &header[..8] != MAGIC {
            return Err(invalid_data("unknown MDF4 provenance version"));
        }
        let len = u32::from_le_bytes(header[8..].try_into().expect("header length")) as usize;
        if len == 0 || len > MAX_HEADER {
            return Err(invalid_data("invalid MDF4 provenance header length"));
        }
        let data_start = 12 + len as u64;
        let expected = records
            .checked_mul(RECORD)
            .and_then(|bytes| bytes.checked_add(data_start))
            .ok_or_else(|| invalid_data("MDF4 provenance length overflow"))?;
        if input.get_ref().metadata()?.len() != expected {
            return Err(invalid_data("MDF4 provenance record count mismatch"));
        }
        let mut data = vec![0; len];
        input.read_exact(&mut data)?;
        let stored: Vec<StoredRoute> = serde_json::from_slice(&data).map_err(io::Error::other)?;
        if stored.is_empty() || stored.len() > MAX_ROUTES {
            return Err(invalid_data("invalid MDF4 provenance route count"));
        }
        let reference = stored[0].reference_domain;
        let mut routes = HashMap::with_capacity(stored.len());
        let mut inputs = HashSet::with_capacity(stored.len());
        for route in stored {
            if route.output >= u32::from(u16::MAX)
                || route.reference_domain != reference
                || !inputs.insert((route.source, route.channel))
            {
                return Err(invalid_data("invalid MDF4 provenance route"));
            }
            let correlation = ClockCorrelation::new(route.calibration()?)
                .map_err(|_| invalid_data("invalid MDF4 provenance calibration"))?;
            if routes.insert(route.output, (route, correlation)).is_some() {
                return Err(invalid_data("duplicate MDF4 provenance output"));
            }
        }
        Ok(Self {
            input,
            data_start,
            records,
            next: 0,
            routes,
        })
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
            reference_bounds_ns: (lo, hi),
        })
    }
}
