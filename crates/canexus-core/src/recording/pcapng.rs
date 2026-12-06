//! Direct PCAPNG 1.0 CAN/CAN FD recording candidate (LINKTYPE_CAN_SOCKETCAN).
//!
//! A section contains one fixed interface per source-qualified logical channel.
//! The caller supplies explicit UTC anchors; raw clock provenance is retained
//! in packet comments. No proprietary intermediate file is required.

pub mod rolling;

use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, BufWriter, Write},
    path::Path,
};

use crate::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, EventDirection, Observed},
    ingest::{BatchBudget, MemoryReservation, SharedBatch},
    recording::RecordingWriter,
    time::{ClockDomainId, EventTimestamp, TimestampQuality, TimestampResolution},
    SourceId,
};

const LINKTYPE_CAN_SOCKETCAN: u16 = 227;
const MAX_INTERFACES: usize = 4096;
const BUFFER_BYTES: usize = 64 * 1024;
const BLOCK_BYTES: usize = 512;

/// Explicit mapping from a continuous raw counter to Unix nanoseconds.
///
/// The owner is responsible for calibration accuracy and for starting a new
/// recording when the clock epoch changes. No synchronization is inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcapNgClock {
    /// Raw counter identity.
    pub domain: ClockDomainId,
    /// Exact tick duration.
    pub resolution: TimestampResolution,
    /// Tick at the supplied UTC anchor.
    pub anchor_ticks: u64,
    /// Unix nanoseconds at the anchor; may be synthetic in test fixtures.
    pub anchor_unix_ns: u64,
}

impl PcapNgClock {
    /// Converts to PCAPNG nanoseconds, rounding toward earlier time.
    /// Rejects different domains/resolutions, discontinuities and overflow.
    pub fn unix_ns(self, stamp: EventTimestamp) -> io::Result<u64> {
        if stamp.domain != self.domain
            || stamp.resolution != self.resolution
            || stamp.quality == TimestampQuality::Discontinuous
        {
            return Err(invalid_data("incompatible recording clock"));
        }
        let delta = stamp.ticks.abs_diff(self.anchor_ticks);
        let numerator = u128::from(delta) * u128::from(self.resolution.numerator_ns());
        let denominator = u128::from(self.resolution.denominator());
        let forward = stamp.ticks >= self.anchor_ticks;
        let magnitude = if forward {
            numerator / denominator
        } else {
            numerator.div_ceil(denominator)
        };
        let magnitude =
            u64::try_from(magnitude).map_err(|_| invalid_data("recording timestamp overflow"))?;
        let result = if forward {
            self.anchor_unix_ns.checked_add(magnitude)
        } else {
            self.anchor_unix_ns.checked_sub(magnitude)
        };
        result.ok_or_else(|| invalid_data("recording timestamp out of range"))
    }
}

/// One explicitly configured PCAPNG interface and clock mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcapNgInterface {
    /// Source qualification prevents identical channel numbers from colliding.
    pub source: SourceId,
    /// Logical channel within this source.
    pub channel: ChannelId,
    /// UTC mapping for observations on this interface.
    pub clock: PcapNgClock,
}

type Interfaces = HashMap<(SourceId, ChannelId), (u32, PcapNgClock)>;

fn prepare(interfaces: &[PcapNgInterface]) -> io::Result<Interfaces> {
    if interfaces.is_empty() || interfaces.len() > MAX_INTERFACES {
        return Err(invalid_input("invalid PCAPNG interface count"));
    }
    let mut lookup = HashMap::with_capacity(interfaces.len());
    for (index, interface) in interfaces.iter().enumerate() {
        let key = (interface.source, interface.channel);
        if lookup
            .insert(key, (index as u32, interface.clock))
            .is_some()
        {
            return Err(invalid_input("duplicate PCAPNG interface"));
        }
    }
    Ok(lookup)
}

/// Bounded direct PCAPNG encoder for use with the asynchronous recorder.
///
/// The fixed interface table and reusable block buffer do not grow with
/// recording duration. A writer error is sticky; the file may retain a
/// readable prefix and a partial final block. There is no completion marker
/// in PCAPNG, so the owning recorder's outcome must be tracked separately.
pub struct PcapNgWriter<W> {
    output: W,
    interfaces: Interfaces,
    block: Vec<u8>,
    finalize_output: fn(&mut W) -> io::Result<()>,
    failed: bool,
    finalized: bool,
    bytes_written: u64,
    _block_reservation: Option<MemoryReservation>,
}

impl<W: Write> PcapNgWriter<W> {
    /// Writes a new little-endian section and all configured interfaces.
    ///
    /// The output must be positioned at the start of an empty destination.
    /// No implicit time origin or interface creation is performed.
    pub fn new(output: W, interfaces: &[PcapNgInterface]) -> io::Result<Self> {
        Self::with_lookup(output, interfaces, prepare(interfaces)?, W::flush, None)
    }

    fn with_lookup(
        output: W,
        interfaces: &[PcapNgInterface],
        lookup: Interfaces,
        finalize_output: fn(&mut W) -> io::Result<()>,
        block_reservation: Option<MemoryReservation>,
    ) -> io::Result<Self> {
        let budgeted = block_reservation.is_some();
        let mut writer = Self {
            output,
            interfaces: lookup,
            block: Vec::with_capacity(BLOCK_BYTES),
            finalize_output,
            failed: false,
            finalized: false,
            bytes_written: 0,
            _block_reservation: block_reservation,
        };
        if budgeted && writer.block.capacity() != BLOCK_BYTES {
            return Err(io::Error::other("unexpected PCAPNG block buffer capacity"));
        }
        writer.begin_block(0x0a0d_0d0a);
        writer
            .block
            .extend_from_slice(&0x1a2b_3c4d_u32.to_le_bytes());
        writer.block.extend_from_slice(&1_u16.to_le_bytes());
        writer.block.extend_from_slice(&0_u16.to_le_bytes());
        writer.block.extend_from_slice(&u64::MAX.to_le_bytes());
        writer.end_block()?;

        for interface in interfaces {
            writer.begin_block(1);
            writer
                .block
                .extend_from_slice(&LINKTYPE_CAN_SOCKETCAN.to_le_bytes());
            writer.block.extend_from_slice(&0_u16.to_le_bytes());
            writer.block.extend_from_slice(&72_u32.to_le_bytes());
            let name = format!(
                "source-{}/channel-{}",
                interface.source.get(),
                interface.channel.get()
            );
            writer.option(2, name.as_bytes());
            writer.option(9, &[9]); // Decimal nanosecond resolution.
            writer.option(0, &[]);
            writer.end_block()?;
        }
        writer.output.flush()?;
        Ok(writer)
    }

    fn begin_block(&mut self, kind: u32) {
        self.block.clear();
        self.block.extend_from_slice(&kind.to_le_bytes());
        self.block.extend_from_slice(&[0; 4]);
    }

    fn option(&mut self, code: u16, value: &[u8]) {
        self.block.extend_from_slice(&code.to_le_bytes());
        self.block
            .extend_from_slice(&(value.len() as u16).to_le_bytes());
        self.block.extend_from_slice(value);
        self.pad_block();
    }

    fn pad_block(&mut self) {
        self.block.resize(self.block.len().next_multiple_of(4), 0);
    }

    fn finish_block(&mut self) {
        let length = ((self.block.len() + 4) as u32).to_le_bytes();
        self.block[4..8].copy_from_slice(&length);
        self.block.extend_from_slice(&length);
    }

    fn write_prepared(&mut self) -> io::Result<()> {
        let next = self
            .bytes_written
            .checked_add(self.block.len() as u64)
            .ok_or_else(|| invalid_data("PCAPNG byte count overflow"))?;
        self.output.write_all(&self.block)?;
        self.bytes_written = next;
        Ok(())
    }

    fn end_block(&mut self) -> io::Result<()> {
        self.finish_block();
        self.write_prepared()
    }

    fn prepare_observation(&mut self, event: &Observed<CanFrame>) -> io::Result<()> {
        let &(interface, clock) = self
            .interfaces
            .get(&(event.id.source, event.channel))
            .ok_or_else(|| invalid_data("unconfigured PCAPNG interface"))?;
        let ns = clock.unix_ns(event.timestamp)?;
        let frame = &event.value;
        let flags = frame.flags();
        let mut packet = [0_u8; 72];
        let mut id = frame.id().raw();
        if frame.id().is_extended() {
            id |= 0x8000_0000;
        }
        if flags.remote {
            id |= 0x4000_0000;
        }
        packet[..4].copy_from_slice(&id.to_be_bytes());
        packet[4] = if flags.remote {
            frame.dlc()
        } else {
            frame.data_len()
        };
        let length = match flags.format {
            CanFormat::Classic => 16_u32,
            CanFormat::Fd => {
                packet[5] = 4
                    | u8::from(flags.bit_rate_switch)
                    | (u8::from(flags.error_state_indicator) << 1);
                72
            }
        };
        packet[8..8 + frame.data().len()].copy_from_slice(frame.data());

        self.begin_block(6);
        for field in [interface, (ns >> 32) as u32, ns as u32, length, length] {
            self.block.extend_from_slice(&field.to_le_bytes());
        }
        self.block.extend_from_slice(&packet[..length as usize]);
        let direction = match event.direction {
            EventDirection::Rx => 1_u32,
            EventDirection::Tx => 2,
        };
        self.option(2, &direction.to_le_bytes());

        // Preserve the original timestamp and source sequence in a standard
        // UTF-8 packet comment, using the existing block buffer.
        let start = self.block.len();
        self.block.extend_from_slice(&1_u16.to_le_bytes());
        self.block.extend_from_slice(&[0; 2]);
        let stamp = event.timestamp;
        write!(
            self.block,
            "canexus-v1 sequence={} ticks={} domain={} tick_ns={}/{} origin={} quality={:?}",
            event.id.sequence,
            stamp.ticks,
            stamp.domain.get(),
            stamp.resolution.numerator_ns(),
            stamp.resolution.denominator(),
            stamp.origin.as_str(),
            stamp.quality
        )?;
        let len = (self.block.len() - start - 4) as u16;
        self.block[start + 2..start + 4].copy_from_slice(&len.to_le_bytes());
        self.pad_block();
        self.option(0, &[]);
        self.finish_block();
        Ok(())
    }

    fn write_observation(&mut self, event: &Observed<CanFrame>) -> io::Result<()> {
        self.prepare_observation(event)?;
        self.write_prepared()
    }

    fn ensure_writable(&self) -> io::Result<()> {
        if self.failed || self.finalized {
            return Err(io::Error::other("PCAPNG writer is closed"));
        }
        Ok(())
    }
}

impl<W: Write + Send + 'static> RecordingWriter<CanFrame> for PcapNgWriter<W> {
    fn write_batch(&mut self, batch: &SharedBatch<CanFrame>) -> io::Result<()> {
        self.ensure_writable()?;
        for event in batch.events() {
            if let Err(error) = self.write_observation(event) {
                self.failed = true;
                return Err(error);
            }
        }
        // Flush each published batch so sparse traffic reaches the file
        // without waiting for the fixed-size file buffer to fill.
        if let Err(error) = self.output.flush() {
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }

    fn finalize(&mut self) -> io::Result<()> {
        self.ensure_writable()?;
        if let Err(error) = (self.finalize_output)(&mut self.output) {
            self.failed = true;
            return Err(error);
        }
        self.finalized = true;
        Ok(())
    }
}

/// Fixed-size buffered file destination. Finalization synchronizes file data.
///
/// Dropping without successful finalization discards unwritten buffered bytes
/// rather than silently attempting more I/O. Previously written bytes remain.
pub struct PcapNgFile {
    buffer: Option<BufWriter<File>>,
    _reservation: Option<MemoryReservation>,
}

impl Write for PcapNgFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.as_mut().expect("open file").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.buffer.as_mut().expect("open file").flush()
    }
}

impl PcapNgFile {
    fn sync(&mut self) -> io::Result<()> {
        let buffer = self.buffer.as_mut().expect("open file");
        buffer.flush()?;
        buffer.get_ref().sync_all()
    }
}

impl Drop for PcapNgFile {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            drop(buffer.into_parts());
        }
    }
}

impl PcapNgWriter<PcapNgFile> {
    /// Creates a new file without overwriting an existing destination.
    ///
    /// Configuration is validated before file creation. Use a pending name
    /// until the owner observes a complete recorder outcome. The file is not
    /// automatically renamed or deleted after failure; recovery is explicit.
    pub fn create_new(path: &Path, interfaces: &[PcapNgInterface]) -> io::Result<Self> {
        Self::open(path, interfaces, None)
    }

    /// Creates a new file with the encoder and file buffers charged to a
    /// caller-supplied managed recorder budget for their full lifetime.
    /// A denied reservation does not create a file.
    pub fn create_new_budgeted(
        path: &Path,
        interfaces: &[PcapNgInterface],
        budget: &BatchBudget,
    ) -> io::Result<Self> {
        Self::open(path, interfaces, Some(budget))
    }

    fn open(
        path: &Path,
        interfaces: &[PcapNgInterface],
        budget: Option<&BatchBudget>,
    ) -> io::Result<Self> {
        let lookup = prepare(interfaces)?;
        let reserve = |bytes| {
            budget
                .map(|budget| {
                    budget
                        .try_reserve_bytes(bytes)
                        .ok_or_else(|| io::Error::other("recording buffer budget exhausted"))
                })
                .transpose()
        };
        let file_reservation = reserve(BUFFER_BYTES)?;
        let block_reservation = reserve(BLOCK_BYTES)?;
        let file = OpenOptions::new().write(true).create_new(true).open(path)?;
        let buffer = BufWriter::with_capacity(BUFFER_BYTES, file);
        if file_reservation.is_some() && buffer.capacity() != BUFFER_BYTES {
            return Err(io::Error::other("unexpected PCAPNG file buffer capacity"));
        }
        let output = PcapNgFile {
            buffer: Some(buffer),
            _reservation: file_reservation,
        };
        Self::with_lookup(
            output,
            interfaces,
            lookup,
            PcapNgFile::sync,
            block_reservation,
        )
    }
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
