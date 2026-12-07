//! ASAM MDF 4.1 writer and bounded reader for CAN and CAN FD frames, following
//! the "ASAM MDF bus logging" `CAN_DataFrame` / `CAN_RemoteFrame` convention.
//!
//! The goal is that asammdf/CANape-class tools can open CANexus logs and that
//! CANexus can read bus-logging files written by asammdf. Only the subset
//! below is implemented; the code is written independently from the public
//! ASAM MDF 4.1 and bus-logging descriptions and the layouts produced by
//! asammdf. Compatibility with every vendor tool is not claimed.
//!
//! # File layout written
//!
//! ```text
//! ##ID  64 bytes (MDF 4.10, "CANexus " program id, unfinalized flags set
//!                 until finish)
//! ##HD  -> ##FH (+ ##MD comment), ##MD comment, one ##DG
//! ##DG  record id size 1 (unsorted, so data and remote frames interleave)
//!   ##CG #1 (record id 1) "CAN_DataFrame": bus event + plain bus event flags,
//!     ##SI (bus type CAN), channels:
//!       Timestamp      master/time channel, f64 seconds (default) or u64
//!                      nanoseconds with a linear conversion (factor 1e-9)
//!       CAN_DataFrame  structure (byte array), composed of
//!         CAN_DataFrame.BusChannel u16, .ID u32 (bit 31 = extended),
//!         .IDE u8, .DLC u8, .DataLength u8, .DataBytes [u8; 64],
//!         .Dir u8, .EDL u8, .BRS u8, .ESI u8
//!   ##CG #2 (record id 2) "CAN_RemoteFrame": Timestamp and
//!         CAN_RemoteFrame.{BusChannel, ID, IDE, DLC, DataLength, Dir}
//!         (unlinked again at finish when no remote frame was written)
//! ##DT  one data block (no compression), records `[record id][record]`
//! ```
//!
//! `DataBytes` is a fixed 64-byte array with the valid length in
//! `DataLength`, rather than a variable-length (VLSD) channel: no signal-data
//! blocks, constant record size, and asammdf exposes it as an `(n, 64)` array.
//! All integer fields are little-endian; flag fields use a full byte holding
//! 0 or 1. Child channels carry full names (`CAN_DataFrame.ID`) and byte
//! offsets relative to the start of the record, like asammdf.
//!
//! # Streaming and finalization
//!
//! The destination must be seekable and positioned at offset 0. Header blocks
//! are written first with placeholders. Frames are buffered (default 64 KiB)
//! and appended to the single `##DT`. [`Mdf4Writer::finish`] seeks back to
//! patch the DT length and both cycle counters and finally clears the
//! "unfinalized" flags in `##ID`. A file that was never finished keeps those
//! flags and is rejected by [`Mdf4Reader`] with [`Mdf4ErrorKind::Unfinalized`]
//! (see [`recovery`] for explicit salvage of native unfinalized files).
//!
//! # Time
//!
//! `HD` start time is 0 (1970-01-01, a placeholder: no wall-clock time is
//! invented); channel times are seconds relative to the measurement start.
//! The `f64` encoding is exact for nanosecond values below 10^15 ns (11.5
//! days); beyond that it may be off by a few nanoseconds. The `u64` encoding
//! is exact for the whole `u64` range, but a tool that ignores the linear
//! conversion of the master channel would show nanoseconds.
//!
//! # Reader
//!
//! Reads files with a `Read + Seek` source: `##ID`, `##HD`, the `##DG` /
//! `##CG` / `##CN` structure, data in `##DT`, `##DL` lists (also behind
//! `##HL`). Sorted and unsorted (record id 1/2/4/8) groups, `f64`/`f32`
//! seconds or unsigned-integer times with a linear conversion, `uint`
//! members of any width up to 64 bits, fixed-size `DataBytes`. Groups
//! without a `CAN_DataFrame`/`CAN_RemoteFrame` channel (error frames, other
//! buses, signals) are skipped and reported. Frames of different data groups
//! are delivered group after group; no merge by time is performed.
//!
//! Not supported (typed [`Mdf4ErrorKind::Unsupported`]): compressed `##DZ`
//! blocks, `##DV`/`##LD` data, VLSD `DataBytes`, big-endian or non-integer
//! members, non-linear time conversions. Invalidation bits are ignored.
//!
//! # Bounded reading
//!
//! Every block address must lie inside the file, every size is checked before
//! allocation, and counts of data groups, channel groups, channels, data
//! blocks and list entries are limited ([`Mdf4ReaderOptions`]). Memory is one
//! metadata block, the channel list of one group and a data window of about
//! 64 KiB plus one record. Corrupt input produces a typed [`Mdf4Error`] with
//! the file offset of the structure concerned (record-level problems report
//! the offset of the channel group block); nothing panics.

pub mod recovery;

use std::{
    collections::VecDeque,
    io::{self, Read, Seek, SeekFrom, Write},
};

use super::{channel_from_interchange, interchange_channel, TimeBase, TimeOrigin};
use crate::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

/// Default size of the writer's frame buffer (64 KiB).
pub const DEFAULT_BUFFER_BYTES: usize = 64 * 1024;
/// Largest accepted writer buffer (16 MiB).
pub const MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;
/// Default number of skipped-item diagnostics retained.
pub const DEFAULT_MAX_DIAGNOSTICS: usize = 64;

const ID_BYTES: usize = 64;
const HD_OFFSET: u64 = 64;
const HD_BYTES: usize = 104;
const BLOCK_HEADER: usize = 24;
const CG_CYCLES_FIELD: u64 = 24 + 6 * 8 + 8;
const CG_NEXT_FIELD: u64 = 24;
const UNFIN_FLAGS_OFFSET: u64 = 60;
/// `ID` unfinalized flags: cycle counters and last DT length need an update.
const UNFIN_PENDING: u16 = 0b11;
const FLAG_BUS_EVENT: u16 = 0x2;
const FLAG_PLAIN_BUS_EVENT: u16 = 0x4;
const FLAG_VLSD: u16 = 0x1;
const PATH_SEPARATOR: u16 = b'.' as u16;
const ID_EXTENDED: u32 = 0x8000_0000;
const ID_MASK_29: u64 = 0x1fff_ffff;
const MAX_BUS_CHANNEL: u64 = 0xffff;

const DT_DATA: u8 = 10; // byte array
const DT_UINT_LE: u8 = 0;
const DT_REAL_LE: u8 = 4;
const CN_FIXED: u8 = 0;
const CN_MASTER: u8 = 2;
const SYNC_TIME: u8 = 1;

// Record layout shared by writer and tests (offsets without record id).
const TS_BYTES: usize = 8;
const DATA_STRUCT_AT: usize = TS_BYTES;
const DATA_RECORD_BYTES: usize = 85;
const REMOTE_RECORD_BYTES: usize = 18;
const RID_DATA: u8 = 1;
const RID_REMOTE: u8 = 2;

fn le_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn le_u64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

// ---------------------------------------------------------------------------
// Block encoding helpers (writer, tests)
// ---------------------------------------------------------------------------

/// Appends a block to `buf` (whose index 0 is file offset 0), padded with
/// zeros to 8 bytes, and returns its file offset.
fn put_block(buf: &mut Vec<u8>, id: &[u8; 4], links: &[u64], data: &[u8]) -> u64 {
    let offset = buf.len() as u64;
    let length = (BLOCK_HEADER + 8 * links.len() + data.len()) as u64;
    buf.extend_from_slice(id);
    buf.extend_from_slice(&[0; 4]);
    buf.extend_from_slice(&length.to_le_bytes());
    buf.extend_from_slice(&(links.len() as u64).to_le_bytes());
    for link in links {
        buf.extend_from_slice(&link.to_le_bytes());
    }
    buf.extend_from_slice(data);
    buf.resize(buf.len().next_multiple_of(8), 0);
    offset
}

/// Appends a `##TX` (or `##MD`) block with NUL-terminated UTF-8 text.
fn put_text(buf: &mut Vec<u8>, id: &[u8; 4], text: &str) -> u64 {
    let mut data = Vec::with_capacity(text.len() + 1);
    data.extend_from_slice(text.as_bytes());
    data.push(0);
    put_block(buf, id, &[], &data)
}

/// Data of a `##CN` block (everything after the links).
fn cn_data(cn_type: u8, sync: u8, data_type: u8, byte_offset: u32, bit_count: u32) -> Vec<u8> {
    let mut data = Vec::with_capacity(72);
    data.extend_from_slice(&[cn_type, sync, data_type, 0]);
    data.extend_from_slice(&byte_offset.to_le_bytes());
    data.extend_from_slice(&bit_count.to_le_bytes());
    data.extend_from_slice(&[0; 4]); // flags
    data.extend_from_slice(&[0; 4]); // invalidation bit position
    data.extend_from_slice(&[0; 4]); // precision, reserved, attachment count
    data.resize(72, 0); // value range and limits (all zero, not valid)
    data
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// How the master (time) channel stores the nanosecond timestamps.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mdf4TimeEncoding {
    /// IEEE-754 `f64` seconds without conversion: the most widely supported
    /// form. Exact for values below 10^15 ns.
    #[default]
    Float64Seconds,
    /// Unsigned 64-bit nanoseconds with a linear conversion
    /// (`seconds = 1e-9 * raw`): lossless for the whole range.
    Uint64Nanoseconds,
}

/// Options for [`Mdf4Writer`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mdf4WriterOptions {
    /// Origin of the written timestamps.
    pub origin: TimeOrigin,
    /// Encoding of the master channel.
    pub time: Mdf4TimeEncoding,
    /// Frame buffer flushed to the destination when it reaches this size;
    /// must be within `1..=16 MiB`.
    pub buffer_bytes: usize,
}

impl Default for Mdf4WriterOptions {
    fn default() -> Self {
        Self {
            origin: TimeOrigin::Raw,
            time: Mdf4TimeEncoding::default(),
            buffer_bytes: DEFAULT_BUFFER_BYTES,
        }
    }
}

/// Streaming MDF 4.1 bus-logging writer.
///
/// The destination must be seekable and positioned at offset 0; wrap files in
/// a `BufWriter`. Memory is bounded by the configured buffer.
pub struct Mdf4Writer<W: Write + Seek> {
    out: W,
    options: Mdf4WriterOptions,
    time: TimeBase,
    pending: Vec<u8>,
    data_bytes: u64,
    data_frames: u64,
    remote_frames: u64,
    dt_offset: u64,
    cg_data: u64,
    cg_remote: u64,
}

impl<W: Write + Seek> Mdf4Writer<W> {
    /// Writes the header blocks (with placeholders) and returns the writer.
    ///
    /// Fails with `InvalidInput` if `buffer_bytes` is zero or above
    /// [`MAX_BUFFER_BYTES`].
    pub fn new(mut out: W, options: &Mdf4WriterOptions) -> io::Result<Self> {
        if options.buffer_bytes == 0 || options.buffer_bytes > MAX_BUFFER_BYTES {
            return Err(invalid_input("buffer size must be 1 byte to 16 MiB"));
        }
        let head = build_head(options.time);
        out.write_all(&head.bytes)?;
        Ok(Self {
            out,
            options: *options,
            time: TimeBase::new(options.origin),
            pending: Vec::with_capacity(options.buffer_bytes.min(DEFAULT_BUFFER_BYTES) + 128),
            data_bytes: 0,
            data_frames: 0,
            remote_frames: 0,
            dt_offset: head.dt_offset,
            cg_data: head.cg_data,
            cg_remote: head.cg_remote,
        })
    }

    /// Writes one frame record.
    ///
    /// Fails with `InvalidData` if the timestamp is not representable and
    /// with `InvalidInput` if the channel number exceeds 65535.
    pub fn write_frame(&mut self, event: &Observed<CanFrame>) -> io::Result<()> {
        let time_ns = self.time.export_ns(event.timestamp)?;
        let channel = u16::try_from(interchange_channel(event.channel))
            .map_err(|_| invalid_input("channel number exceeds 65535"))?;
        let frame = &event.value;
        let flags = frame.flags();
        let wire_id = frame.id().raw()
            | if frame.id().is_extended() {
                ID_EXTENDED
            } else {
                0
            };
        let ide = u8::from(frame.id().is_extended());
        let tx = u8::from(event.direction == EventDirection::Tx);
        let mut record = [0_u8; 1 + DATA_RECORD_BYTES];
        let time_bytes = match self.options.time {
            Mdf4TimeEncoding::Float64Seconds => (time_ns as f64 / 1e9).to_le_bytes(),
            Mdf4TimeEncoding::Uint64Nanoseconds => time_ns.to_le_bytes(),
        };
        record[1..1 + TS_BYTES].copy_from_slice(&time_bytes);
        let body = &mut record[1 + DATA_STRUCT_AT..];
        body[0..2].copy_from_slice(&channel.to_le_bytes());
        body[2..6].copy_from_slice(&wire_id.to_le_bytes());
        body[6] = ide;
        body[7] = frame.dlc();
        let used = if flags.remote {
            record[0] = RID_REMOTE;
            // The requested length of a remote frame equals its DLC (0..=8).
            record[1 + DATA_STRUCT_AT + 8] = frame.dlc();
            record[1 + DATA_STRUCT_AT + 9] = tx;
            self.remote_frames += 1;
            1 + REMOTE_RECORD_BYTES
        } else {
            record[0] = RID_DATA;
            let body = &mut record[1 + DATA_STRUCT_AT..];
            body[8] = frame.data_len();
            body[9..9 + frame.data().len()].copy_from_slice(frame.data());
            body[73] = tx;
            body[74] = u8::from(flags.format == CanFormat::Fd);
            body[75] = u8::from(flags.bit_rate_switch);
            body[76] = u8::from(flags.error_state_indicator);
            self.data_frames += 1;
            1 + DATA_RECORD_BYTES
        };
        self.pending.extend_from_slice(&record[..used]);
        if self.pending.len() >= self.options.buffer_bytes {
            self.flush_pending()?;
        }
        Ok(())
    }

    /// Number of frame records written so far.
    #[must_use]
    pub const fn frames_written(&self) -> u64 {
        self.data_frames + self.remote_frames
    }

    /// Flushes a live recorder batch and reports bytes passed to the destination.
    /// This is not a storage durability guarantee.
    pub(crate) fn flush_recording_batch(&mut self) -> io::Result<u64> {
        self.flush_pending()?;
        self.out.flush()?;
        Ok(self.dt_offset + BLOCK_HEADER as u64 + self.data_bytes)
    }

    pub(crate) fn recording_header_bytes() -> u64 {
        build_head(Mdf4TimeEncoding::Uint64Nanoseconds).bytes.len() as u64
    }

    pub(crate) fn recording_record_bytes(frame: &CanFrame) -> u64 {
        (1 + if frame.flags().remote {
            REMOTE_RECORD_BYTES
        } else {
            DATA_RECORD_BYTES
        }) as u64
    }

    /// Checks the exact finalized native integer-master header and file length.
    /// No pointers or allocation sizes are derived from the supplied header.
    /// Returns declared data/remote counts and total file bytes.
    pub(crate) fn validate_recording_file(
        input: &mut (impl Read + Seek),
    ) -> io::Result<(u64, u64, u64)> {
        let mut head = build_head(Mdf4TimeEncoding::Uint64Nanoseconds);
        let mut actual = vec![0; head.bytes.len()];
        input.seek(SeekFrom::Start(0))?;
        input.read_exact(&mut actual)?;
        let data = le_u64(&actual, (head.cg_data + CG_CYCLES_FIELD) as usize)
            .expect("canonical data counter");
        let remote = le_u64(&actual, (head.cg_remote + CG_CYCLES_FIELD) as usize)
            .expect("canonical remote counter");
        let bad = || io::Error::new(io::ErrorKind::InvalidData, "invalid native MDF4 segment");
        let payload = data
            .checked_mul((DATA_RECORD_BYTES + 1) as u64)
            .and_then(|bytes| {
                remote
                    .checked_mul((REMOTE_RECORD_BYTES + 1) as u64)
                    .and_then(|other| bytes.checked_add(other))
            })
            .ok_or_else(bad)?;
        let length = (head.bytes.len() as u64)
            .checked_add(payload)
            .ok_or_else(bad)?;
        for (at, value) in [
            (head.dt_offset + 8, length - head.dt_offset),
            (head.cg_data + CG_CYCLES_FIELD, data),
            (head.cg_remote + CG_CYCLES_FIELD, remote),
            (
                head.cg_data + CG_NEXT_FIELD,
                if remote == 0 { 0 } else { head.cg_remote },
            ),
        ] {
            let at = at as usize;
            head.bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        let at = UNFIN_FLAGS_OFFSET as usize;
        head.bytes[at..at + 2].copy_from_slice(&0_u16.to_le_bytes());
        if actual != head.bytes || input.seek(SeekFrom::End(0))? != length {
            return Err(bad());
        }
        input.seek(SeekFrom::Start(0))?;
        Ok((data, remote, length))
    }

    pub(crate) fn recording_buffer_capacity(&self) -> usize {
        self.pending.capacity()
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        self.out.write_all(&self.pending)?;
        self.data_bytes += self.pending.len() as u64;
        self.pending.clear();
        Ok(())
    }

    fn patch(&mut self, at: u64, bytes: &[u8]) -> io::Result<()> {
        self.out.seek(SeekFrom::Start(at))?;
        self.out.write_all(bytes)
    }

    /// Flushes the buffer, patches the data block length and cycle counters,
    /// clears the "unfinalized" flags and returns the destination positioned
    /// at the end.
    pub fn finish(mut self) -> io::Result<W> {
        self.flush_pending()?;
        self.out.flush()?;
        let dt_length = BLOCK_HEADER as u64 + self.data_bytes;
        self.patch(self.dt_offset + 8, &dt_length.to_le_bytes())?;
        self.patch(
            self.cg_data + CG_CYCLES_FIELD,
            &self.data_frames.to_le_bytes(),
        )?;
        if self.remote_frames == 0 {
            // Unlink the unused remote-frame group; its blocks stay as
            // unreferenced bytes.
            self.patch(self.cg_data + CG_NEXT_FIELD, &0_u64.to_le_bytes())?;
        } else {
            self.patch(
                self.cg_remote + CG_CYCLES_FIELD,
                &self.remote_frames.to_le_bytes(),
            )?;
        }
        self.patch(UNFIN_FLAGS_OFFSET, &0_u16.to_le_bytes())?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()?;
        Ok(self.out)
    }
}

struct Head {
    bytes: Vec<u8>,
    dt_offset: u64,
    cg_data: u64,
    cg_remote: u64,
}

/// One member of a composed channel: name, byte offset, bit count, data type.
type Member = (&'static str, u32, u32, u8);

const DATA_MEMBERS: [Member; 10] = [
    ("CAN_DataFrame.BusChannel", 8, 16, DT_UINT_LE),
    ("CAN_DataFrame.ID", 10, 32, DT_UINT_LE),
    ("CAN_DataFrame.IDE", 14, 8, DT_UINT_LE),
    ("CAN_DataFrame.DLC", 15, 8, DT_UINT_LE),
    ("CAN_DataFrame.DataLength", 16, 8, DT_UINT_LE),
    ("CAN_DataFrame.DataBytes", 17, 64 * 8, DT_DATA),
    ("CAN_DataFrame.Dir", 81, 8, DT_UINT_LE),
    ("CAN_DataFrame.EDL", 82, 8, DT_UINT_LE),
    ("CAN_DataFrame.BRS", 83, 8, DT_UINT_LE),
    ("CAN_DataFrame.ESI", 84, 8, DT_UINT_LE),
];

const REMOTE_MEMBERS: [Member; 6] = [
    ("CAN_RemoteFrame.BusChannel", 8, 16, DT_UINT_LE),
    ("CAN_RemoteFrame.ID", 10, 32, DT_UINT_LE),
    ("CAN_RemoteFrame.IDE", 14, 8, DT_UINT_LE),
    ("CAN_RemoteFrame.DLC", 15, 8, DT_UINT_LE),
    ("CAN_RemoteFrame.DataLength", 16, 8, DT_UINT_LE),
    ("CAN_RemoteFrame.Dir", 17, 8, DT_UINT_LE),
];

struct GroupSpec<'a> {
    structure: &'a str,
    members: &'a [Member],
    record_id: u64,
    data_bytes: u32,
    next_cg: u64,
    si: u64,
    master_conversion: u64,
    unit: u64,
    time: Mdf4TimeEncoding,
}

/// Appends the channels and the channel group block; returns the CG offset.
fn put_group(buf: &mut Vec<u8>, spec: &GroupSpec<'_>) -> u64 {
    let mut next = 0;
    for &(name, byte_offset, bits, data_type) in spec.members.iter().rev() {
        let name = put_text(buf, b"##TX", name);
        next = put_block(
            buf,
            b"##CN",
            &[next, 0, name, 0, 0, 0, 0, 0],
            &cn_data(CN_FIXED, 0, data_type, byte_offset, bits),
        );
    }
    let structure_bits = (spec.data_bytes - DATA_STRUCT_AT as u32) * 8;
    let name = put_text(buf, b"##TX", spec.structure);
    let structure = put_block(
        buf,
        b"##CN",
        &[0, next, name, spec.si, 0, 0, 0, 0],
        &cn_data(CN_FIXED, 0, DT_DATA, DATA_STRUCT_AT as u32, structure_bits),
    );
    let name = put_text(buf, b"##TX", "Timestamp");
    let (time_type, conversion) = match spec.time {
        Mdf4TimeEncoding::Float64Seconds => (DT_REAL_LE, 0),
        Mdf4TimeEncoding::Uint64Nanoseconds => (DT_UINT_LE, spec.master_conversion),
    };
    let master = put_block(
        buf,
        b"##CN",
        &[structure, 0, name, 0, conversion, 0, spec.unit, 0],
        &cn_data(CN_MASTER, SYNC_TIME, time_type, 0, 64),
    );
    let name = put_text(buf, b"##TX", spec.structure);
    let mut data = Vec::with_capacity(32);
    data.extend_from_slice(&spec.record_id.to_le_bytes());
    data.extend_from_slice(&0_u64.to_le_bytes()); // cycle count, patched
    data.extend_from_slice(&(FLAG_BUS_EVENT | FLAG_PLAIN_BUS_EVENT).to_le_bytes());
    data.extend_from_slice(&PATH_SEPARATOR.to_le_bytes());
    data.extend_from_slice(&[0; 4]);
    data.extend_from_slice(&spec.data_bytes.to_le_bytes());
    data.extend_from_slice(&0_u32.to_le_bytes()); // invalidation bytes
    put_block(
        buf,
        b"##CG",
        &[spec.next_cg, master, name, spec.si, 0, 0],
        &data,
    )
}

fn build_head(time: Mdf4TimeEncoding) -> Head {
    let mut buf = vec![0_u8; ID_BYTES + HD_BYTES];
    buf[0..8].copy_from_slice(b"MDF     ");
    buf[8..16].copy_from_slice(b"4.10    ");
    buf[16..24].copy_from_slice(b"CANexus ");
    buf[28..30].copy_from_slice(&410_u16.to_le_bytes());
    buf[60..62].copy_from_slice(&UNFIN_PENDING.to_le_bytes());

    let fh_comment = put_text(
        &mut buf,
        b"##MD",
        "<FHcomment><TX>created</TX><tool_id>CANexus</tool_id>\
         <tool_vendor>CANexus-Studio</tool_vendor><tool_version>1</tool_version></FHcomment>",
    );
    let fh = put_block(&mut buf, b"##FH", &[0, fh_comment], &[0; 16]);
    let hd_comment = put_text(
        &mut buf,
        b"##MD",
        "<HDcomment><TX>CANexus CAN bus log; start time is a placeholder (epoch)</TX></HDcomment>",
    );
    let bus_name = put_text(&mut buf, b"##TX", "CAN");
    let si = put_block(
        &mut buf,
        b"##SI",
        &[bus_name, bus_name, 0],
        &[2, 2, 0, 0, 0, 0, 0, 0], // type bus, bus type CAN
    );
    let unit = put_text(&mut buf, b"##TX", "s");
    // Linear conversion: physical = 0 + 1e-9 * raw (used by the u64 encoding).
    let mut cc = vec![1, 0, 0, 0, 0, 0, 2, 0];
    cc.extend_from_slice(&[0; 16]); // physical range (not valid)
    cc.extend_from_slice(&0.0_f64.to_le_bytes());
    cc.extend_from_slice(&1e-9_f64.to_le_bytes());
    let conversion = put_block(&mut buf, b"##CC", &[0, unit, 0, 0], &cc);

    let remote = put_group(
        &mut buf,
        &GroupSpec {
            structure: "CAN_RemoteFrame",
            members: &REMOTE_MEMBERS,
            record_id: u64::from(RID_REMOTE),
            data_bytes: REMOTE_RECORD_BYTES as u32,
            next_cg: 0,
            si,
            master_conversion: conversion,
            unit,
            time,
        },
    );
    let data = put_group(
        &mut buf,
        &GroupSpec {
            structure: "CAN_DataFrame",
            members: &DATA_MEMBERS,
            record_id: u64::from(RID_DATA),
            data_bytes: DATA_RECORD_BYTES as u32,
            next_cg: remote,
            si,
            master_conversion: conversion,
            unit,
            time,
        },
    );
    // Data group block (64 bytes), then the DT block directly after it.
    let dt_offset = buf.len() as u64 + 64;
    let dg = put_block(
        &mut buf,
        b"##DG",
        &[0, data, dt_offset, 0],
        &[1, 0, 0, 0, 0, 0, 0, 0],
    );
    let dt = put_block(&mut buf, b"##DT", &[], &[]);
    debug_assert_eq!(dt, dt_offset);

    // Fill the placeholder header block.
    let mut hd = Vec::with_capacity(HD_BYTES);
    put_block(
        &mut hd,
        b"##HD",
        &[dg, fh, 0, 0, 0, hd_comment],
        &[0; 32], // start time 0, no offsets, no angle/distance
    );
    buf[HD_OFFSET as usize..HD_OFFSET as usize + HD_BYTES].copy_from_slice(&hd);
    Head {
        bytes: buf,
        dt_offset,
        cg_data: data,
        cg_remote: remote,
    }
}

// ---------------------------------------------------------------------------
// Reader types
// ---------------------------------------------------------------------------

/// Options and resource limits for [`Mdf4Reader`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mdf4ReaderOptions {
    /// Source identifier stamped on imported events.
    pub source: SourceId,
    /// Largest accepted metadata or list block in bytes.
    pub max_block_bytes: usize,
    /// Largest accepted name text in bytes.
    pub max_text_bytes: usize,
    /// Largest accepted record (data plus invalidation bytes) in bytes.
    pub max_record_bytes: usize,
    /// Maximum number of data groups visited.
    pub max_data_groups: usize,
    /// Maximum number of channel groups per data group.
    pub max_channel_groups: usize,
    /// Maximum number of channels per channel group (compositions included).
    pub max_channels: usize,
    /// Maximum number of data blocks visited in one data group.
    pub max_data_blocks: usize,
    /// Maximum number of diagnostics retained per kind (counters keep
    /// counting beyond it).
    pub max_diagnostics: usize,
}

impl Default for Mdf4ReaderOptions {
    fn default() -> Self {
        Self {
            source: SourceId::new(0),
            max_block_bytes: 1024 * 1024,
            max_text_bytes: 4096,
            max_record_bytes: 64 * 1024,
            max_data_groups: 65_536,
            max_channel_groups: 256,
            max_channels: 1024,
            max_data_blocks: 1 << 20,
            max_diagnostics: DEFAULT_MAX_DIAGNOSTICS,
        }
    }
}

/// Header information of an MDF file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mdf4Header {
    /// Format version, for example 410.
    pub version: u16,
    /// Program identifier bytes of the producer.
    pub program_id: [u8; 8],
    /// Declared absolute start time (ns since 1970); not added to frame
    /// times.
    pub start_time_ns: u64,
    /// `hd_tz_offset_min`: time zone offset in minutes (HD data byte 8). Only
    /// meaningful with [`MDF4_TIME_OFFSETS_VALID`].
    pub tz_offset_min: i16,
    /// `hd_dst_offset_min`: daylight saving offset in minutes (byte 10).
    pub dst_offset_min: i16,
    /// `hd_time_flags` (byte 12): bit 0 local time, bit 1 offsets valid.
    pub time_flags: u8,
}

/// `hd_time_flags` bit 0: the start time is local time, not UTC.
pub const MDF4_TIME_LOCAL: u8 = 1;
/// `hd_time_flags` bit 1: the time zone and DST offsets are valid.
pub const MDF4_TIME_OFFSETS_VALID: u8 = 2;

/// Start time of an MDF4 file as a Unix-epoch value, with its zone knowledge.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mdf4StartTime {
    /// Nanoseconds since the Unix epoch in UTC (converted from local time
    /// with the file's valid offsets where necessary).
    Utc(i128),
    /// Local time of the recorder with no usable zone: the clock fields read
    /// as if UTC. Must not be presented as true UTC.
    LocalUnknownZone(i128),
}

impl Mdf4Header {
    /// Declared start time, or `None` when the producer wrote zero (unknown).
    ///
    /// Without the local-time flag the value is UTC. With it and valid
    /// offsets, UTC is `value - (tz + dst) minutes`. With it and no valid
    /// offsets the zone is unknown.
    #[must_use]
    pub fn start_time(&self) -> Option<Mdf4StartTime> {
        if self.start_time_ns == 0 {
            return None;
        }
        let ns = i128::from(self.start_time_ns);
        if self.time_flags & MDF4_TIME_LOCAL == 0 {
            Some(Mdf4StartTime::Utc(ns))
        } else if self.time_flags & MDF4_TIME_OFFSETS_VALID != 0 {
            let minutes = i128::from(self.tz_offset_min) + i128::from(self.dst_offset_min);
            Some(Mdf4StartTime::Utc(ns - minutes * 60 * 1_000_000_000))
        } else {
            Some(Mdf4StartTime::LocalUnknownZone(ns))
        }
    }
}

/// A channel group that was not read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SkippedGroup {
    /// File offset of the channel group block.
    pub offset: u64,
    /// Declared number of records.
    pub records: u64,
    /// Why the group was skipped.
    pub reason: &'static str,
}

/// A record that is valid but cannot be represented in the typed model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SkippedRecord {
    /// File offset of the channel group block.
    pub offset: u64,
    /// 1-based ordinal among all decoded records.
    pub index: u64,
    /// Why the record was skipped.
    pub reason: &'static str,
}

/// Reader counters and bounded diagnostics.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Mdf4Stats {
    /// Data groups visited.
    pub data_groups: u64,
    /// Channel groups visited.
    pub channel_groups: u64,
    /// Frame records decoded (frames plus skipped records).
    pub records: u64,
    /// Frames delivered.
    pub frames: u64,
    /// Channel groups skipped as not CAN data/remote frames.
    pub skipped_groups: u64,
    /// Records skipped as unrepresentable.
    pub skipped_records: u64,
    /// The first skipped groups.
    pub group_diagnostics: Vec<SkippedGroup>,
    /// The first skipped records.
    pub record_diagnostics: Vec<SkippedRecord>,
}

/// What made a frame record invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MalformedKind {
    /// A channel lies outside its record or has an impossible width.
    RecordLayout,
    /// Bus channel 0 or out of range.
    Channel,
    /// Identifier exceeds its 11/29-bit range.
    IdOutOfRange,
    /// DLC is not valid for the frame format.
    Dlc,
    /// `DataLength` is inconsistent with the DLC or the data capacity.
    Length,
    /// Timestamp is negative, not finite or overflows nanosecond ticks.
    Time,
    /// Record id size of a data group is not 0, 1, 2, 4 or 8.
    RecordIdSize,
    /// Group structure is inconsistent (for example several groups without
    /// record ids).
    GroupStructure,
}

/// Failure classification of [`Mdf4Error`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mdf4ErrorKind {
    /// Underlying I/O failure.
    Io(io::ErrorKind),
    /// The file ends inside or before the structure concerned.
    Truncated,
    /// The file does not start with an MDF identification block.
    BadFileHeader,
    /// The MDF version is not 4.x.
    UnsupportedVersion(u16),
    /// The file was not finalized (the writer never finished).
    Unfinalized {
        /// The unfinalized flags of the identification block.
        flags: u16,
    },
    /// A block has the wrong type or an invalid address.
    BadBlock {
        /// The block type that was expected.
        expected: &'static str,
    },
    /// A block's declared length is smaller than its headers.
    InvalidBlockSize {
        /// Declared length.
        length: u64,
    },
    /// A configured resource limit was exceeded.
    LimitExceeded(&'static str),
    /// A valid feature outside the supported subset.
    Unsupported(&'static str),
    /// A mandatory member channel is missing.
    MissingMember(&'static str),
    /// An unsorted data group contains an unknown record id.
    UnknownRecordId(u64),
    /// A group's record count differs from its declared cycle count.
    CycleCountMismatch {
        /// Declared cycle count.
        declared: u64,
        /// Records found.
        found: u64,
    },
    /// A frame record is invalid.
    Malformed(MalformedKind),
}

/// A typed read error with the file offset of the structure concerned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mdf4Error {
    /// File offset of the offending block (channel group for records).
    pub offset: u64,
    /// What went wrong.
    pub kind: Mdf4ErrorKind,
}

impl std::fmt::Display for Mdf4Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MDF4 offset {}: ", self.offset)?;
        match self.kind {
            Mdf4ErrorKind::Io(kind) => write!(f, "I/O error ({kind})"),
            Mdf4ErrorKind::Truncated => write!(f, "file is truncated"),
            Mdf4ErrorKind::BadFileHeader => write!(f, "not an MDF file (bad ##ID block)"),
            Mdf4ErrorKind::UnsupportedVersion(version) => {
                write!(f, "unsupported MDF version {version}")
            }
            Mdf4ErrorKind::Unfinalized { flags } => {
                write!(f, "file is not finalized (flags {flags:#x})")
            }
            Mdf4ErrorKind::BadBlock { expected } => {
                write!(f, "expected a {expected} block or valid address")
            }
            Mdf4ErrorKind::InvalidBlockSize { length } => {
                write!(f, "invalid block length {length}")
            }
            Mdf4ErrorKind::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Mdf4ErrorKind::Unsupported(what) => write!(f, "unsupported: {what}"),
            Mdf4ErrorKind::MissingMember(name) => write!(f, "missing member channel {name}"),
            Mdf4ErrorKind::UnknownRecordId(id) => write!(f, "unknown record id {id}"),
            Mdf4ErrorKind::CycleCountMismatch { declared, found } => {
                write!(f, "group declares {declared} records but holds {found}")
            }
            Mdf4ErrorKind::Malformed(kind) => write!(f, "malformed CAN frame ({kind:?})"),
        }
    }
}

impl std::error::Error for Mdf4Error {}

// ---------------------------------------------------------------------------
// Block access
// ---------------------------------------------------------------------------

struct Block {
    links: Vec<u64>,
    data: Vec<u8>,
}

struct Source<R> {
    inner: R,
    file_len: u64,
    max_block: u64,
    max_text: u64,
    /// Remaining metadata block accesses (amplification guard).
    block_budget: u64,
    /// Remaining data bytes that may be referenced (amplification guard).
    data_budget: u64,
}

fn io_error(offset: u64, error: &io::Error) -> Mdf4Error {
    Mdf4Error {
        offset,
        kind: if error.kind() == io::ErrorKind::UnexpectedEof {
            Mdf4ErrorKind::Truncated
        } else {
            Mdf4ErrorKind::Io(error.kind())
        },
    }
}

const fn fail(offset: u64, kind: Mdf4ErrorKind) -> Mdf4Error {
    Mdf4Error { offset, kind }
}

impl<R: Read + Seek> Source<R> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), Mdf4Error> {
        self.inner
            .seek(SeekFrom::Start(offset))
            .map_err(|error| io_error(offset, &error))?;
        self.inner
            .read_exact(buf)
            .map_err(|error| io_error(offset, &error))
    }

    /// Validates a block address and returns `(id, length, link_count)`.
    fn header(&mut self, offset: u64) -> Result<([u8; 4], u64, u64), Mdf4Error> {
        let bad = |expected| fail(offset, Mdf4ErrorKind::BadBlock { expected });
        if offset < ID_BYTES as u64 || !offset.is_multiple_of(8) {
            return Err(bad("block address"));
        }
        if offset
            .checked_add(BLOCK_HEADER as u64)
            .is_none_or(|end| end > self.file_len)
        {
            return Err(fail(offset, Mdf4ErrorKind::Truncated));
        }
        self.block_budget = self.block_budget.checked_sub(1).ok_or_else(|| {
            fail(
                offset,
                Mdf4ErrorKind::LimitExceeded("metadata blocks relative to file size"),
            )
        })?;
        let mut head = [0_u8; BLOCK_HEADER];
        self.read_at(offset, &mut head)?;
        let id: [u8; 4] = [head[0], head[1], head[2], head[3]];
        let length = le_u64(&head, 8).unwrap_or(0);
        let links = le_u64(&head, 16).unwrap_or(0);
        if &id[..2] != b"##" {
            return Err(bad("block"));
        }
        let min = links
            .checked_mul(8)
            .and_then(|links| links.checked_add(BLOCK_HEADER as u64));
        if min.is_none_or(|min| length < min) {
            return Err(fail(offset, Mdf4ErrorKind::InvalidBlockSize { length }));
        }
        Ok((id, length, links))
    }

    fn read_block(
        &mut self,
        offset: u64,
        expected: &'static str,
        min_links: usize,
        min_data: usize,
    ) -> Result<Block, Mdf4Error> {
        let (id, length, links) = self.header(offset)?;
        if id != expected.as_bytes() {
            return Err(fail(offset, Mdf4ErrorKind::BadBlock { expected }));
        }
        self.read_body(offset, length, links, min_links, min_data)
    }

    fn read_body(
        &mut self,
        offset: u64,
        length: u64,
        links: u64,
        min_links: usize,
        min_data: usize,
    ) -> Result<Block, Mdf4Error> {
        if length > self.max_block {
            return Err(fail(offset, Mdf4ErrorKind::LimitExceeded("block size")));
        }
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.file_len)
        {
            return Err(fail(offset, Mdf4ErrorKind::Truncated));
        }
        let body_len = (length - BLOCK_HEADER as u64) as usize;
        let mut body = vec![0_u8; body_len];
        self.read_at(offset + BLOCK_HEADER as u64, &mut body)?;
        let link_bytes = links as usize * 8;
        let data = body.split_off(link_bytes);
        let links: Vec<u64> = (0..links as usize)
            .map(|index| le_u64(&body, index * 8).unwrap_or(0))
            .collect();
        if links.len() < min_links || data.len() < min_data {
            return Err(fail(offset, Mdf4ErrorKind::InvalidBlockSize { length }));
        }
        Ok(Block { links, data })
    }

    /// Reads a `##TX`/`##MD` text; 0 yields an empty string.
    fn read_text(&mut self, offset: u64) -> Result<String, Mdf4Error> {
        if offset == 0 {
            return Ok(String::new());
        }
        let (id, length, links) = self.header(offset)?;
        if id != *b"##TX" && id != *b"##MD" {
            return Err(fail(offset, Mdf4ErrorKind::BadBlock { expected: "##TX" }));
        }
        if links != 0 {
            return Err(fail(offset, Mdf4ErrorKind::InvalidBlockSize { length }));
        }
        if length - BLOCK_HEADER as u64 > self.max_text {
            return Err(fail(offset, Mdf4ErrorKind::LimitExceeded("text size")));
        }
        let block = self.read_body(offset, length, links, 0, 0)?;
        let end = block
            .data
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(block.data.len());
        Ok(String::from_utf8_lossy(&block.data[..end]).into_owned())
    }
}

// ---------------------------------------------------------------------------
// Channel layouts
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Channel {
    offset: u64,
    name: String,
    parent: Option<usize>,
    composition: u64,
    conversion: u64,
    cn_type: u8,
    sync: u8,
    data_type: u8,
    bit_offset: u8,
    byte_offset: u32,
    bit_count: u32,
}

/// An unsigned little-endian integer field of a record.
#[derive(Clone, Copy, Debug)]
struct UintField {
    byte: usize,
    bit: u32,
    bits: u32,
}

impl UintField {
    fn get(self, record: &[u8]) -> u64 {
        let bytes = (self.bit + self.bits).div_ceil(8) as usize;
        let mut raw = [0_u8; 8];
        let source = record.get(self.byte..self.byte + bytes).unwrap_or(&[]);
        raw[..source.len()].copy_from_slice(source);
        let value = u64::from_le_bytes(raw) >> self.bit;
        if self.bits >= 64 {
            value
        } else {
            value & ((1_u64 << self.bits) - 1)
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ByteField {
    byte: usize,
    capacity: usize,
}

#[derive(Clone, Copy, Debug)]
enum TimeKind {
    F64(usize),
    F32(usize),
    Uint(UintField),
}

#[derive(Clone, Copy, Debug)]
struct TimeField {
    kind: TimeKind,
    offset: f64,
    factor: f64,
}

impl TimeField {
    fn nanoseconds(self, record: &[u8]) -> Result<u64, MalformedKind> {
        let raw = match self.kind {
            TimeKind::Uint(field) => {
                let raw = field.get(record);
                if self.offset == 0.0 && self.factor == 1e-9 {
                    return Ok(raw);
                }
                raw as f64
            }
            TimeKind::F64(at) => f64::from_le_bytes(
                record
                    .get(at..at + 8)
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or(MalformedKind::RecordLayout)?,
            ),
            TimeKind::F32(at) => f64::from(f32::from_le_bytes(
                record
                    .get(at..at + 4)
                    .and_then(|bytes| bytes.try_into().ok())
                    .ok_or(MalformedKind::RecordLayout)?,
            )),
        };
        let seconds = self.offset + self.factor * raw;
        let ns = (seconds * 1e9).round();
        if !ns.is_finite() || ns < 0.0 || ns >= 18_446_744_073_709_551_616.0 {
            return Err(MalformedKind::Time);
        }
        Ok(ns as u64)
    }
}

#[derive(Clone, Copy, Debug)]
struct FrameFields {
    time: TimeField,
    bus: UintField,
    id: UintField,
    ide: Option<UintField>,
    dlc: UintField,
    length: UintField,
    data: Option<ByteField>,
    dir: Option<UintField>,
    edl: Option<UintField>,
    brs: Option<UintField>,
    esi: Option<UintField>,
}

/// Decode plan, remote flag and skip reason of a channel group.
type Classified = (Option<Box<FrameFields>>, bool, Option<&'static str>);

enum Decoded {
    Frame(u64, ChannelId, EventDirection, CanFrame),
    Skip(&'static str),
}

const fn direction(tx: bool) -> EventDirection {
    if tx {
        EventDirection::Tx
    } else {
        EventDirection::Rx
    }
}

impl FrameFields {
    fn decode(&self, record: &[u8], remote: bool) -> Result<Decoded, MalformedKind> {
        let ns = self.time.nanoseconds(record)?;
        let bus = self.bus.get(record);
        let channel = channel_from_interchange(bus)
            .filter(|_| bus <= MAX_BUS_CHANNEL)
            .ok_or(MalformedKind::Channel)?;
        let raw_id = self.id.get(record);
        let extended = raw_id & u64::from(ID_EXTENDED) != 0
            || self.ide.is_some_and(|ide| ide.get(record) != 0);
        let value = raw_id & ID_MASK_29;
        let id = if extended {
            CanId::extended(value as u32)
        } else {
            u16::try_from(value).ok().and_then(CanId::standard)
        }
        .ok_or(MalformedKind::IdOutOfRange)?;
        let dlc = self.dlc.get(record);
        if dlc > 15 {
            return Err(MalformedKind::Dlc);
        }
        let dlc = dlc as u8;
        let tx = self.dir.is_some_and(|dir| dir.get(record) != 0);
        if remote {
            if dlc > 8 {
                return Ok(Decoded::Skip("remote frame DLC 9..15 is not supported"));
            }
            let flags = CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            };
            let frame = CanFrame::new(id, flags, dlc, &[]).map_err(|_| MalformedKind::Dlc)?;
            return Ok(Decoded::Frame(ns, channel, direction(tx), frame));
        }
        let length = self.length.get(record);
        let edl = self.edl.is_some_and(|edl| edl.get(record) != 0);
        if !edl && dlc > 8 {
            return Ok(Decoded::Skip("classic DLC 9..15 is not supported"));
        }
        let format = if edl {
            CanFormat::Fd
        } else {
            CanFormat::Classic
        };
        if payload_len_from_dlc(format, dlc).map(u64::from) != Some(length) {
            return Err(MalformedKind::Length);
        }
        let length = length as usize;
        let payload = match self.data {
            Some(field) if length <= field.capacity => record
                .get(field.byte..field.byte + length)
                .ok_or(MalformedKind::RecordLayout)?,
            _ => return Err(MalformedKind::Length),
        };
        let flags = if edl {
            CanFrameFlags {
                bit_rate_switch: self.brs.is_some_and(|brs| brs.get(record) != 0),
                error_state_indicator: self.esi.is_some_and(|esi| esi.get(record) != 0),
                ..CanFrameFlags::FD
            }
        } else {
            CanFrameFlags::CLASSIC
        };
        let frame = CanFrame::new(id, flags, dlc, payload).map_err(|_| MalformedKind::Length)?;
        Ok(Decoded::Frame(ns, channel, direction(tx), frame))
    }
}

fn uint_field(channel: &Channel, record_bytes: usize) -> Result<UintField, Mdf4Error> {
    if channel.cn_type != CN_FIXED || channel.data_type != DT_UINT_LE {
        return Err(fail(
            channel.offset,
            Mdf4ErrorKind::Unsupported("member is not a fixed-size unsigned little-endian integer"),
        ));
    }
    uint_layout(channel, record_bytes)
}

/// Validates the bit position and width of an unsigned integer channel.
fn uint_layout(channel: &Channel, record_bytes: usize) -> Result<UintField, Mdf4Error> {
    let bit = u32::from(channel.bit_offset);
    let bits = channel.bit_count;
    let layout = || {
        fail(
            channel.offset,
            Mdf4ErrorKind::Malformed(MalformedKind::RecordLayout),
        )
    };
    if bits == 0 || bits > 64 || bit > 7 {
        return Err(layout());
    }
    let bytes = (bit + bits).div_ceil(8) as usize;
    if bytes > 8 || channel.byte_offset as usize + bytes > record_bytes {
        return Err(layout());
    }
    Ok(UintField {
        byte: channel.byte_offset as usize,
        bit,
        bits,
    })
}

fn byte_field(channel: &Channel, record_bytes: usize) -> Result<ByteField, Mdf4Error> {
    if channel.cn_type != CN_FIXED {
        return Err(fail(
            channel.offset,
            Mdf4ErrorKind::Unsupported("variable-length (VLSD) DataBytes"),
        ));
    }
    let layout = || {
        fail(
            channel.offset,
            Mdf4ErrorKind::Malformed(MalformedKind::RecordLayout),
        )
    };
    if channel.data_type != DT_DATA {
        return Err(fail(
            channel.offset,
            Mdf4ErrorKind::Unsupported("DataBytes is not a byte array"),
        ));
    }
    if channel.bit_offset != 0 || channel.bit_count == 0 || !channel.bit_count.is_multiple_of(8) {
        return Err(layout());
    }
    let capacity = (channel.bit_count / 8) as usize;
    if channel.byte_offset as usize + capacity > record_bytes {
        return Err(layout());
    }
    Ok(ByteField {
        byte: channel.byte_offset as usize,
        capacity,
    })
}

// ---------------------------------------------------------------------------
// Data stream
// ---------------------------------------------------------------------------

const READ_CHUNK: u64 = 64 * 1024;

/// Lazily walks the data blocks of a data group as one byte stream.
struct DataStream {
    current: Option<(u64, u64)>,
    pending: VecDeque<u64>,
    next_list: u64,
    blocks_seen: usize,
}

impl DataStream {
    fn open<R: Read + Seek>(source: &mut Source<R>, offset: u64) -> Result<Self, Mdf4Error> {
        let mut stream = Self {
            current: None,
            pending: VecDeque::new(),
            next_list: 0,
            blocks_seen: 0,
        };
        if offset == 0 {
            return Ok(stream);
        }
        let (id, _, _) = source.header(offset)?;
        match &id {
            b"##DT" => stream.pending.push_back(offset),
            b"##DL" => stream.next_list = offset,
            b"##HL" => {
                let block = source.read_block(offset, "##HL", 1, 0)?;
                stream.next_list = block.links[0];
            }
            b"##DZ" => {
                return Err(fail(
                    offset,
                    Mdf4ErrorKind::Unsupported("compressed data block (##DZ)"),
                ))
            }
            _ => {
                return Err(fail(
                    offset,
                    Mdf4ErrorKind::Unsupported("data block type (only ##DT, ##DL, ##HL)"),
                ))
            }
        }
        Ok(stream)
    }

    /// Appends the next chunk of stream data to `buf`; `false` at the end.
    fn fill<R: Read + Seek>(
        &mut self,
        source: &mut Source<R>,
        options: &Mdf4ReaderOptions,
        buf: &mut Vec<u8>,
    ) -> Result<bool, Mdf4Error> {
        loop {
            if let Some((offset, remaining)) = self.current {
                if remaining == 0 {
                    self.current = None;
                    continue;
                }
                let n = remaining.min(READ_CHUNK) as usize;
                let start = buf.len();
                buf.resize(start + n, 0);
                source.read_at(offset, &mut buf[start..])?;
                self.current = Some((offset + n as u64, remaining - n as u64));
                return Ok(true);
            }
            if let Some(offset) = self.pending.pop_front() {
                self.blocks_seen += 1;
                if self.blocks_seen > options.max_data_blocks {
                    return Err(fail(offset, Mdf4ErrorKind::LimitExceeded("data blocks")));
                }
                let (id, length, _) = source.header(offset)?;
                match &id {
                    b"##DT" => {}
                    b"##DZ" => {
                        return Err(fail(
                            offset,
                            Mdf4ErrorKind::Unsupported("compressed data block (##DZ)"),
                        ))
                    }
                    _ => return Err(fail(offset, Mdf4ErrorKind::BadBlock { expected: "##DT" })),
                }
                if offset
                    .checked_add(length)
                    .is_none_or(|end| end > source.file_len)
                {
                    return Err(fail(offset, Mdf4ErrorKind::Truncated));
                }
                let data_len = length - BLOCK_HEADER as u64;
                source.data_budget = source.data_budget.checked_sub(data_len).ok_or_else(|| {
                    fail(
                        offset,
                        Mdf4ErrorKind::LimitExceeded("referenced data exceeds file size"),
                    )
                })?;
                self.current = Some((offset + BLOCK_HEADER as u64, data_len));
                continue;
            }
            if self.next_list != 0 {
                let offset = self.next_list;
                self.blocks_seen += 1;
                if self.blocks_seen > options.max_data_blocks {
                    return Err(fail(offset, Mdf4ErrorKind::LimitExceeded("data blocks")));
                }
                let list = source.read_block(offset, "##DL", 1, 8)?;
                self.next_list = list.links[0];
                for &link in &list.links[1..] {
                    if link == 0 {
                        return Err(fail(offset, Mdf4ErrorKind::BadBlock { expected: "##DT" }));
                    }
                    self.pending.push_back(link);
                }
                continue;
            }
            return Ok(false);
        }
    }
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

struct Group {
    offset: u64,
    record_id: u64,
    cycles: u64,
    record_bytes: usize,
    vlsd: bool,
    seen: u64,
    remote: bool,
    /// Decode plan; `None` for skipped groups.
    decode: Option<Box<FrameFields>>,
}

struct DataGroup {
    offset: u64,
    rid_size: usize,
    groups: Vec<Group>,
    stream: DataStream,
    buf: Vec<u8>,
    pos: usize,
}

impl DataGroup {
    const fn available(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Makes at least `n` bytes available; `false` if the stream ends first.
    fn ensure<R: Read + Seek>(
        &mut self,
        source: &mut Source<R>,
        options: &Mdf4ReaderOptions,
        n: usize,
    ) -> Result<bool, Mdf4Error> {
        while self.available() < n {
            self.buf.drain(..self.pos);
            self.pos = 0;
            if !self.stream.fill(source, options, &mut self.buf)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

enum Step {
    Frame(Observed<CanFrame>),
    Finished,
}

/// Streaming MDF 4 bus-logging reader with bounded memory.
pub struct Mdf4Reader<R> {
    source: Source<R>,
    options: Mdf4ReaderOptions,
    header: Mdf4Header,
    next_group: u64,
    current: Option<DataGroup>,
    sequence: u64,
    stats: Mdf4Stats,
    failed: bool,
    resolution: TimestampResolution,
}

impl<R: Read + Seek> Mdf4Reader<R> {
    /// Reads and validates the identification and header blocks; default
    /// limits.
    pub fn new(inner: R) -> Result<Self, Mdf4Error> {
        Self::with_options(inner, Mdf4ReaderOptions::default())
    }

    /// Reads and validates the identification and header blocks.
    pub fn with_options(mut inner: R, options: Mdf4ReaderOptions) -> Result<Self, Mdf4Error> {
        let file_len = inner
            .seek(SeekFrom::End(0))
            .map_err(|error| io_error(0, &error))?;
        let mut source = Source {
            inner,
            file_len,
            max_block: options.max_block_bytes as u64,
            max_text: options.max_text_bytes as u64,
            block_budget: file_len / 8 + 1024,
            data_budget: file_len.saturating_add(64 * 1024),
        };
        let mut id = [0_u8; ID_BYTES];
        if file_len < 8 {
            return Err(fail(0, Mdf4ErrorKind::BadFileHeader));
        }
        let mut magic = [0_u8; 8];
        source.read_at(0, &mut magic)?;
        if &magic == b"UnFinMF " {
            return Err(fail(0, Mdf4ErrorKind::Unfinalized { flags: 0xffff }));
        }
        if &magic != b"MDF     " {
            return Err(fail(0, Mdf4ErrorKind::BadFileHeader));
        }
        if file_len < ID_BYTES as u64 {
            return Err(fail(file_len, Mdf4ErrorKind::Truncated));
        }
        source.read_at(0, &mut id)?;
        let version = le_u16(&id, 28).unwrap_or(0);
        if !(400..500).contains(&version) {
            return Err(fail(28, Mdf4ErrorKind::UnsupportedVersion(version)));
        }
        let flags = le_u16(&id, 60).unwrap_or(0);
        if flags != 0 {
            return Err(fail(60, Mdf4ErrorKind::Unfinalized { flags }));
        }
        let hd = source.read_block(HD_OFFSET, "##HD", 6, 32)?;
        let mut program_id = [0_u8; 8];
        program_id.copy_from_slice(&id[16..24]);
        Ok(Self {
            source,
            options,
            header: Mdf4Header {
                version,
                program_id,
                start_time_ns: le_u64(&hd.data, 0).unwrap_or(0),
                tz_offset_min: le_u16(&hd.data, 8).unwrap_or(0) as i16,
                dst_offset_min: le_u16(&hd.data, 10).unwrap_or(0) as i16,
                time_flags: hd.data.get(12).copied().unwrap_or(0),
            },
            next_group: hd.links[0],
            current: None,
            sequence: 0,
            stats: Mdf4Stats::default(),
            failed: false,
            resolution: TimestampResolution::new(1, 1).expect("nonzero resolution"),
        })
    }

    /// The header information.
    #[must_use]
    pub const fn header(&self) -> &Mdf4Header {
        &self.header
    }

    /// Counters and diagnostics collected so far.
    #[must_use]
    pub const fn stats(&self) -> &Mdf4Stats {
        &self.stats
    }

    /// Returns the next frame, or `Ok(None)` at the end of the file.
    ///
    /// After an error the reader returns `Ok(None)`.
    pub fn next_frame(&mut self) -> Result<Option<Observed<CanFrame>>, Mdf4Error> {
        if self.failed {
            return Ok(None);
        }
        let result = self.advance();
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn advance(&mut self) -> Result<Option<Observed<CanFrame>>, Mdf4Error> {
        loop {
            let mut group = match self.current.take() {
                Some(group) => group,
                None => {
                    if self.next_group == 0 {
                        return Ok(None);
                    }
                    self.load_data_group()?
                }
            };
            match self.step(&mut group)? {
                Step::Frame(frame) => {
                    self.current = Some(group);
                    return Ok(Some(frame));
                }
                Step::Finished => {}
            }
        }
    }

    fn load_data_group(&mut self) -> Result<DataGroup, Mdf4Error> {
        let offset = self.next_group;
        if self.stats.data_groups >= self.options.max_data_groups as u64 {
            return Err(fail(offset, Mdf4ErrorKind::LimitExceeded("data groups")));
        }
        let block = self.source.read_block(offset, "##DG", 4, 1)?;
        self.stats.data_groups += 1;
        self.next_group = block.links[0];
        let rid_size = usize::from(block.data[0]);
        if !matches!(rid_size, 0 | 1 | 2 | 4 | 8) {
            return Err(fail(
                offset,
                Mdf4ErrorKind::Malformed(MalformedKind::RecordIdSize),
            ));
        }
        let mut groups = Vec::new();
        let mut cg = block.links[1];
        while cg != 0 {
            if groups.len() >= self.options.max_channel_groups {
                return Err(fail(cg, Mdf4ErrorKind::LimitExceeded("channel groups")));
            }
            let (group, next) = self.load_channel_group(cg)?;
            groups.push(group);
            cg = next;
        }
        if rid_size == 0
            && groups
                .iter()
                .any(|group| group.record_bytes == 0 && !group.vlsd)
        {
            // Zero-size records would let a huge cycle count spin without I/O.
            return Err(fail(
                offset,
                Mdf4ErrorKind::Malformed(MalformedKind::GroupStructure),
            ));
        }
        if rid_size == 0 && groups.len() > 1 {
            return Err(fail(
                offset,
                Mdf4ErrorKind::Malformed(MalformedKind::GroupStructure),
            ));
        }
        let stream = DataStream::open(&mut self.source, block.links[2])?;
        Ok(DataGroup {
            offset: block.links[2],
            rid_size,
            groups,
            stream,
            buf: Vec::new(),
            pos: 0,
        })
    }

    fn load_channel_group(&mut self, offset: u64) -> Result<(Group, u64), Mdf4Error> {
        let block = self.source.read_block(offset, "##CG", 6, 32)?;
        self.stats.channel_groups += 1;
        let record_id = le_u64(&block.data, 0).unwrap_or(0);
        let cycles = le_u64(&block.data, 8).unwrap_or(0);
        let flags = le_u16(&block.data, 16).unwrap_or(0);
        let data_bytes = u64::from(le_u32(&block.data, 24).unwrap_or(0));
        let inval_bytes = u64::from(le_u32(&block.data, 28).unwrap_or(0));
        let record_bytes = data_bytes + inval_bytes;
        if record_bytes > self.options.max_record_bytes as u64 {
            return Err(fail(offset, Mdf4ErrorKind::LimitExceeded("record size")));
        }
        let mut channels = Vec::new();
        self.read_channels(block.links[1], None, 0, &mut channels)?;
        let (decode, remote, reason) = self.classify(&channels, data_bytes as usize)?;
        if let Some(reason) = reason {
            self.stats.skipped_groups += 1;
            if self.stats.group_diagnostics.len() < self.options.max_diagnostics {
                self.stats.group_diagnostics.push(SkippedGroup {
                    offset,
                    records: cycles,
                    reason,
                });
            }
        }
        Ok((
            Group {
                offset,
                record_id,
                cycles,
                record_bytes: record_bytes as usize,
                vlsd: flags & FLAG_VLSD != 0,
                seen: 0,
                remote,
                decode,
            },
            block.links[0],
        ))
    }

    fn read_channels(
        &mut self,
        first: u64,
        parent: Option<usize>,
        depth: u8,
        out: &mut Vec<Channel>,
    ) -> Result<(), Mdf4Error> {
        let mut offset = first;
        while offset != 0 {
            if out.len() >= self.options.max_channels {
                return Err(fail(offset, Mdf4ErrorKind::LimitExceeded("channels")));
            }
            let block = self.source.read_block(offset, "##CN", 8, 24)?;
            let name = self.source.read_text(block.links[2])?;
            let data = &block.data;
            let channel = Channel {
                offset,
                name,
                parent,
                composition: block.links[1],
                conversion: block.links[4],
                cn_type: data[0],
                sync: data[1],
                data_type: data[2],
                bit_offset: data[3],
                byte_offset: le_u32(data, 4).unwrap_or(0),
                bit_count: le_u32(data, 8).unwrap_or(0),
            };
            let index = out.len();
            let composition = channel.composition;
            out.push(channel);
            if composition != 0 {
                let (id, _, _) = self.source.header(composition)?;
                if &id == b"##CN" {
                    if depth >= 4 {
                        return Err(fail(composition, Mdf4ErrorKind::LimitExceeded("nesting")));
                    }
                    self.read_channels(composition, Some(index), depth + 1, out)?;
                }
            }
            offset = block.links[0];
        }
        Ok(())
    }

    /// Returns the decode plan, whether it is a remote group and, for skipped
    /// groups, the reason.
    fn classify(
        &mut self,
        channels: &[Channel],
        record_bytes: usize,
    ) -> Result<Classified, Mdf4Error> {
        let find = |name: &str| channels.iter().position(|channel| channel.name == name);
        let (structure, name, remote) = if let Some(index) = find("CAN_DataFrame") {
            (index, "CAN_DataFrame", false)
        } else if let Some(index) = find("CAN_RemoteFrame") {
            (index, "CAN_RemoteFrame", true)
        } else {
            let reason = if find("CAN_ErrorFrame").is_some() {
                "CAN_ErrorFrame group is not supported"
            } else if find("CAN_OverloadFrame").is_some() {
                "CAN_OverloadFrame group is not supported"
            } else {
                "not a CAN_DataFrame or CAN_RemoteFrame group"
            };
            return Ok((None, false, Some(reason)));
        };
        let member = |member: &str| {
            let full = format!("{name}.{member}");
            channels.iter().find(|channel| {
                channel.name == full
                    || (channel.parent == Some(structure) && channel.name == member)
            })
        };
        let required = |label: &'static str| {
            member(label).ok_or_else(|| {
                fail(
                    channels[structure].offset,
                    Mdf4ErrorKind::MissingMember(label),
                )
            })
        };
        let master = channels
            .iter()
            .find(|channel| channel.parent.is_none() && channel.cn_type == CN_MASTER)
            .ok_or_else(|| {
                fail(
                    channels[structure].offset,
                    Mdf4ErrorKind::MissingMember("time master channel"),
                )
            })?;
        let time = self.time_field(master, record_bytes)?;
        let optional = |label: &str| -> Result<Option<UintField>, Mdf4Error> {
            member(label).map_or(Ok(None), |ch| uint_field(ch, record_bytes).map(Some))
        };
        let fields = FrameFields {
            time,
            bus: uint_field(required("BusChannel")?, record_bytes)?,
            id: uint_field(required("ID")?, record_bytes)?,
            ide: optional("IDE")?,
            dlc: uint_field(required("DLC")?, record_bytes)?,
            length: uint_field(required("DataLength")?, record_bytes)?,
            data: if remote {
                None
            } else {
                Some(byte_field(required("DataBytes")?, record_bytes)?)
            },
            dir: optional("Dir")?,
            edl: if remote { None } else { optional("EDL")? },
            brs: if remote { None } else { optional("BRS")? },
            esi: if remote { None } else { optional("ESI")? },
        };
        Ok((Some(Box::new(fields)), remote, None))
    }

    fn time_field(
        &mut self,
        master: &Channel,
        record_bytes: usize,
    ) -> Result<TimeField, Mdf4Error> {
        if master.sync != SYNC_TIME {
            return Err(fail(
                master.offset,
                Mdf4ErrorKind::Unsupported("master channel is not a time channel"),
            ));
        }
        let layout = || {
            fail(
                master.offset,
                Mdf4ErrorKind::Malformed(MalformedKind::RecordLayout),
            )
        };
        let (offset, factor) = self.linear_conversion(master.conversion)?;
        let at = master.byte_offset as usize;
        let kind = match (master.data_type, master.bit_count) {
            (DT_REAL_LE, 64) if master.bit_offset == 0 => {
                if at + 8 > record_bytes {
                    return Err(layout());
                }
                TimeKind::F64(at)
            }
            (DT_REAL_LE, 32) if master.bit_offset == 0 => {
                if at + 4 > record_bytes {
                    return Err(layout());
                }
                TimeKind::F32(at)
            }
            (DT_UINT_LE, _) => TimeKind::Uint(uint_layout(master, record_bytes)?),
            _ => {
                return Err(fail(
                    master.offset,
                    Mdf4ErrorKind::Unsupported("time channel data type"),
                ))
            }
        };
        Ok(TimeField {
            kind,
            offset,
            factor,
        })
    }

    /// Returns `(offset, factor)` of an identity or linear conversion.
    fn linear_conversion(&mut self, address: u64) -> Result<(f64, f64), Mdf4Error> {
        if address == 0 {
            return Ok((0.0, 1.0));
        }
        let block = self.source.read_block(address, "##CC", 4, 24)?;
        let unsupported = || {
            fail(
                address,
                Mdf4ErrorKind::Unsupported("time conversion other than identity or linear"),
            )
        };
        match block.data[0] {
            0 => Ok((0.0, 1.0)),
            1 => {
                let count = usize::from(le_u16(&block.data, 6).unwrap_or(0));
                if count < 2 || block.data.len() < 24 + 16 {
                    return Err(unsupported());
                }
                let value = |at: usize| le_u64(&block.data, at).map_or(0.0, f64::from_bits);
                Ok((value(24), value(32)))
            }
            _ => Err(unsupported()),
        }
    }

    fn step(&mut self, dg: &mut DataGroup) -> Result<Step, Mdf4Error> {
        loop {
            let sorted = dg.rid_size == 0;
            if sorted
                && dg
                    .groups
                    .first()
                    .is_none_or(|group| group.seen >= group.cycles)
            {
                return Ok(Step::Finished);
            }
            let head = dg.rid_size;
            if !dg.ensure(&mut self.source, &self.options, head)? {
                if dg.available() == 0 && !sorted {
                    return Self::verify_counts(dg).map(|()| Step::Finished);
                }
                return Err(fail(dg.offset, Mdf4ErrorKind::Truncated));
            }
            let rid = {
                let mut raw = [0_u8; 8];
                raw[..head].copy_from_slice(&dg.buf[dg.pos..dg.pos + head]);
                u64::from_le_bytes(raw)
            };
            let Some(index) = dg
                .groups
                .iter()
                .position(|group| sorted || group.record_id == rid)
            else {
                return Err(fail(dg.offset, Mdf4ErrorKind::UnknownRecordId(rid)));
            };
            let (body, vlsd) = (dg.groups[index].record_bytes, dg.groups[index].vlsd);
            let (skip, total) = if vlsd {
                if !dg.ensure(&mut self.source, &self.options, head + 4)? {
                    return Err(fail(dg.offset, Mdf4ErrorKind::Truncated));
                }
                let length = le_u32(&dg.buf, dg.pos + head).unwrap_or(0) as usize;
                if length > self.options.max_record_bytes {
                    return Err(fail(dg.offset, Mdf4ErrorKind::LimitExceeded("record size")));
                }
                (true, head + 4 + length)
            } else {
                (false, head + body)
            };
            if !dg.ensure(&mut self.source, &self.options, total)? {
                return Err(fail(dg.offset, Mdf4ErrorKind::Truncated));
            }
            let group = &mut dg.groups[index];
            group.seen += 1;
            let record = &dg.buf[dg.pos + head..dg.pos + total];
            let decoded = match &group.decode {
                Some(fields) if !skip => Some(
                    fields
                        .decode(record, group.remote)
                        .map_err(|kind| fail(group.offset, Mdf4ErrorKind::Malformed(kind)))?,
                ),
                _ => None,
            };
            dg.pos += total;
            let Some(decoded) = decoded else { continue };
            self.stats.records += 1;
            match decoded {
                Decoded::Skip(reason) => {
                    self.stats.skipped_records += 1;
                    if self.stats.record_diagnostics.len() < self.options.max_diagnostics {
                        self.stats.record_diagnostics.push(SkippedRecord {
                            offset: dg.groups[index].offset,
                            index: self.stats.records,
                            reason,
                        });
                    }
                }
                Decoded::Frame(ns, channel, direction, frame) => {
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
                    return Ok(Step::Frame(observed));
                }
            }
        }
    }

    fn verify_counts(dg: &DataGroup) -> Result<(), Mdf4Error> {
        for group in &dg.groups {
            if group.seen != group.cycles {
                return Err(fail(
                    group.offset,
                    Mdf4ErrorKind::CycleCountMismatch {
                        declared: group.cycles,
                        found: group.seen,
                    },
                ));
            }
        }
        Ok(())
    }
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
            let remote = CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            };
            let tx = dlc % 2 == 0;
            push(
                u32::from(dlc) % 3,
                tx,
                std,
                CanFrameFlags::CLASSIC,
                dlc,
                dlc,
            );
            push(
                u32::from(dlc) % 3,
                !tx,
                ext,
                CanFrameFlags::CLASSIC,
                dlc,
                dlc,
            );
            push(1, tx, std, remote, dlc, 0);
            push(2, !tx, ext, remote, dlc, 0);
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

    fn write(frames: &[Observed<CanFrame>], options: &Mdf4WriterOptions) -> Vec<u8> {
        let mut writer = Mdf4Writer::new(Cursor::new(Vec::new()), options).unwrap();
        for frame in frames {
            writer.write_frame(frame).unwrap();
        }
        assert_eq!(writer.frames_written(), frames.len() as u64);
        writer.finish().unwrap().into_inner()
    }

    fn read_all(bytes: &[u8]) -> (Vec<Observed<CanFrame>>, Mdf4Stats) {
        let mut reader = Mdf4Reader::new(Cursor::new(bytes)).unwrap();
        let mut frames = Vec::new();
        while let Some(frame) = reader.next_frame().unwrap() {
            frames.push(frame);
        }
        (frames, reader.stats().clone())
    }

    fn read_error(bytes: &[u8]) -> Mdf4Error {
        let mut reader = match Mdf4Reader::new(Cursor::new(bytes)) {
            Ok(reader) => reader,
            Err(error) => return error,
        };
        loop {
            match reader.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("expected an error"),
                Err(error) => return error,
            }
        }
    }

    #[test]
    fn write_then_read_is_identical_for_all_frame_kinds() {
        let frames = sample();
        for time in [
            Mdf4TimeEncoding::Float64Seconds,
            Mdf4TimeEncoding::Uint64Nanoseconds,
        ] {
            let bytes = write(
                &frames,
                &Mdf4WriterOptions {
                    time,
                    ..Mdf4WriterOptions::default()
                },
            );
            let (read, stats) = read_all(&bytes);
            assert_eq!(read, frames, "{time:?}");
            assert_eq!(stats.frames, frames.len() as u64);
            assert_eq!(stats.skipped_groups, 0);
            assert_eq!(stats.skipped_records, 0);
            assert_eq!(stats.channel_groups, 2);
        }
    }

    #[test]
    fn data_only_files_unlink_the_remote_group() {
        let mut data: Vec<_> = sample()
            .into_iter()
            .filter(|frame| !frame.value.flags().remote)
            .collect();
        for (index, frame) in data.iter_mut().enumerate() {
            frame.id.sequence = index as u64;
        }
        let bytes = write(&data, &Mdf4WriterOptions::default());
        let (read, stats) = read_all(&bytes);
        assert_eq!(read, data);
        assert_eq!(stats.channel_groups, 1);
        let empty = write(&[], &Mdf4WriterOptions::default());
        let (read, stats) = read_all(&empty);
        assert!(read.is_empty());
        assert_eq!(stats.channel_groups, 1);
    }

    fn with_hd(start: u64, tz: i16, dst: i16, flags: u8) -> Mdf4Header {
        let mut bytes = write(&sample(), &Mdf4WriterOptions::default());
        // ##HD data follows the 24-byte block header and its six links.
        let at = HD_OFFSET as usize + 24 + 6 * 8;
        bytes[at..at + 8].copy_from_slice(&start.to_le_bytes());
        bytes[at + 8..at + 10].copy_from_slice(&tz.to_le_bytes());
        bytes[at + 10..at + 12].copy_from_slice(&dst.to_le_bytes());
        bytes[at + 12] = flags;
        *Mdf4Reader::new(Cursor::new(&bytes[..])).unwrap().header()
    }

    #[test]
    fn declared_start_time_is_exposed_and_zero_means_unknown() {
        let bytes = write(&sample(), &Mdf4WriterOptions::default());
        let reader = Mdf4Reader::new(Cursor::new(&bytes[..])).unwrap();
        assert_eq!(reader.header().start_time(), None);
        let start = 1_796_652_201_123_456_789_u64;
        assert_eq!(
            with_hd(start, 0, 0, 0).start_time(),
            Some(Mdf4StartTime::Utc(i128::from(start)))
        );
        // Offsets without the local flag do not change a UTC value.
        assert_eq!(
            with_hd(start, 60, 60, MDF4_TIME_OFFSETS_VALID).start_time(),
            Some(Mdf4StartTime::Utc(i128::from(start)))
        );
    }

    #[test]
    fn local_start_times_use_valid_offsets_or_report_an_unknown_zone() {
        let hour = 3_600_000_000_000_i128;
        let start = 1_796_652_201_000_000_000_u64;
        let local = MDF4_TIME_LOCAL | MDF4_TIME_OFFSETS_VALID;
        // CEST: +60 zone, +60 DST: UTC is two hours earlier.
        assert_eq!(
            with_hd(start, 60, 60, local).start_time(),
            Some(Mdf4StartTime::Utc(i128::from(start) - 2 * hour))
        );
        // Negative zone (UTC-05:30).
        assert_eq!(
            with_hd(start, -330, 0, local).start_time(),
            Some(Mdf4StartTime::Utc(i128::from(start) + hour * 11 / 2))
        );
        assert_eq!(
            with_hd(start, 60, 60, MDF4_TIME_LOCAL).start_time(),
            Some(Mdf4StartTime::LocalUnknownZone(i128::from(start)))
        );
        assert_eq!(with_hd(0, 60, 60, local).start_time(), None);
    }

    #[test]
    fn header_and_block_fields_are_final() {
        let frames = sample();
        let bytes = write(&frames, &Mdf4WriterOptions::default());
        assert_eq!(&bytes[..8], b"MDF     ");
        assert_eq!(&bytes[8..16], b"4.10    ");
        assert_eq!(le_u16(&bytes, 28), Some(410));
        assert_eq!(le_u16(&bytes, 60), Some(0), "finalized");
        let reader = Mdf4Reader::new(Cursor::new(&bytes[..])).unwrap();
        assert_eq!(reader.header().version, 410);
        assert_eq!(reader.header().start_time_ns, 0);
        assert_eq!(&reader.header().program_id, b"CANexus ");
        // The DT is the last block: its length reaches the end of the file.
        let dt = bytes
            .windows(4)
            .position(|window| window == b"##DT")
            .unwrap();
        assert_eq!(
            le_u64(&bytes, dt + 8),
            Some((bytes.len() - dt) as u64),
            "DT length is patched"
        );
        let remote = frames.iter().filter(|f| f.value.flags().remote).count() as u64;
        let cg: Vec<_> = (0..bytes.len() - 4)
            .filter(|&at| &bytes[at..at + 4] == b"##CG")
            .collect();
        assert_eq!(cg.len(), 2);
        let cycles: Vec<u64> = cg
            .iter()
            .map(|&at| le_u64(&bytes, at + CG_CYCLES_FIELD as usize).unwrap())
            .collect();
        assert_eq!(cycles, [remote, frames.len() as u64 - remote]);
    }

    #[test]
    fn buffer_size_does_not_change_the_output() {
        let frames = sample();
        let reference = write(&frames, &Mdf4WriterOptions::default());
        for buffer_bytes in [1, 7, 100, 4096] {
            let bytes = write(
                &frames,
                &Mdf4WriterOptions {
                    buffer_bytes,
                    ..Mdf4WriterOptions::default()
                },
            );
            assert_eq!(bytes, reference, "buffer {buffer_bytes}");
        }
    }

    #[test]
    fn first_frame_origin_rebases_time() {
        let frame = |sequence, ns| {
            event(
                sequence,
                ns,
                0,
                EventDirection::Rx,
                CanId::standard(1).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
        };
        let bytes = write(
            &[frame(0, 5_000), frame(1, 7_500)],
            &Mdf4WriterOptions {
                origin: TimeOrigin::FirstFrame,
                ..Mdf4WriterOptions::default()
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
    fn nanosecond_precision_is_documented_and_exact_where_claimed() {
        let frame = |ns| {
            event(
                0,
                ns,
                0,
                EventDirection::Rx,
                CanId::standard(1).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
        };
        let read_ns = |time, ns| {
            let bytes = write(
                &[frame(ns)],
                &Mdf4WriterOptions {
                    time,
                    ..Mdf4WriterOptions::default()
                },
            );
            read_all(&bytes).0[0].timestamp.elapsed_ns().unwrap()
        };
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..2000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let ns = state % 1_000_000_000_000_000;
            assert_eq!(read_ns(Mdf4TimeEncoding::Float64Seconds, ns), ns);
        }
        for ns in [0, 1, 999_999_999_999_999, u64::MAX, u64::MAX - 1, 1 << 63] {
            assert_eq!(read_ns(Mdf4TimeEncoding::Uint64Nanoseconds, ns), ns);
        }
        // Beyond 10^15 ns the f64 encoding is only approximate.
        let ns = 123_456_789_012_345_678;
        let back = read_ns(Mdf4TimeEncoding::Float64Seconds, ns);
        assert!(back.abs_diff(ns) < 100, "{back} vs {ns}");
    }

    #[test]
    fn writer_rejects_unrepresentable_input() {
        for bad in [0, MAX_BUFFER_BYTES + 1] {
            let result = Mdf4Writer::new(
                Cursor::new(Vec::new()),
                &Mdf4WriterOptions {
                    buffer_bytes: bad,
                    ..Mdf4WriterOptions::default()
                },
            );
            assert_eq!(result.err().unwrap().kind(), io::ErrorKind::InvalidInput);
        }
        let mut writer =
            Mdf4Writer::new(Cursor::new(Vec::new()), &Mdf4WriterOptions::default()).unwrap();
        let frame = |channel| {
            event(
                0,
                0,
                channel,
                EventDirection::Rx,
                CanId::standard(1).unwrap(),
                CanFrameFlags::CLASSIC,
                0,
                &[],
            )
        };
        writer.write_frame(&frame(65_534)).unwrap();
        assert_eq!(
            writer.write_frame(&frame(65_535)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    // ---------------------------------------------------------------------
    // Foreign files (asammdf-like layouts built by hand)
    // ---------------------------------------------------------------------

    /// One record of the asammdf-style layout: time f64 at 0, `BusChannel`
    /// u8 at 8, `ID` u32 at 9, `IDE` 13, `DLC` 14, `DataLength` 15,
    /// `DataBytes[8]` 16, `Dir` 24, `EDL` 25, `BRS` 26, `ESI` 27.
    #[derive(Clone, Copy)]
    struct Rec {
        time: f64,
        bus: u8,
        id: u32,
        ide: u8,
        dlc: u8,
        len: u8,
        data: [u8; 8],
        dir: u8,
    }

    impl Rec {
        fn bytes(self) -> Vec<u8> {
            let mut out = Vec::with_capacity(28);
            out.extend_from_slice(&self.time.to_le_bytes());
            out.push(self.bus);
            out.extend_from_slice(&self.id.to_le_bytes());
            out.extend_from_slice(&[self.ide, self.dlc, self.len]);
            out.extend_from_slice(&self.data);
            out.extend_from_slice(&[self.dir, 0, 0, 0]);
            out
        }
    }

    fn recs() -> Vec<Rec> {
        (0..40_u8)
            .map(|i| Rec {
                time: 1.0 + f64::from(i) * 0.25,
                bus: 1 + i % 3,
                id: if i % 2 == 0 {
                    0x100 + u32::from(i)
                } else {
                    0x8000_0000 | (0x1234_0000 + u32::from(i))
                },
                ide: i % 2,
                dlc: i % 9,
                len: i % 9,
                data: [i, i + 1, i + 2, i + 3, i + 4, i + 5, i + 6, i + 7],
                dir: i % 2,
            })
            .collect()
    }

    fn expected(rec: Rec) -> Observed<CanFrame> {
        let id = if rec.ide != 0 {
            CanId::extended(rec.id & 0x1fff_ffff).unwrap()
        } else {
            CanId::standard(rec.id as u16).unwrap()
        };
        event(
            0,
            (rec.time * 1e9).round() as u64,
            u32::from(rec.bus) - 1,
            if rec.dir != 0 {
                EventDirection::Tx
            } else {
                EventDirection::Rx
            },
            id,
            CanFrameFlags::CLASSIC,
            rec.dlc,
            &rec.data[..usize::from(rec.len)],
        )
    }

    #[derive(Clone, Copy)]
    enum Layout {
        Dt,
        List(usize),
        HeaderList(usize),
    }

    #[derive(Clone, Copy)]
    struct Foreign {
        layout: Layout,
        /// Time channel: 0 = f64 seconds, 1 = u64 ns with linear conversion,
        /// 2 = u64 ticks of 10 us with a linear conversion.
        time: u8,
        /// Append a second data group holding error-frame records.
        error_group: bool,
        record_id_size: u8,
    }

    const PLAIN: Foreign = Foreign {
        layout: Layout::Dt,
        time: 0,
        error_group: false,
        record_id_size: 0,
    };

    fn cn(
        buf: &mut Vec<u8>,
        next: u64,
        comp: u64,
        name: &str,
        cc: u64,
        kind: (u8, u8, u8, u32, u32),
    ) -> u64 {
        let name = put_text(buf, b"##TX", name);
        put_block(
            buf,
            b"##CN",
            &[next, comp, name, 0, cc, 0, 0, 0],
            &cn_data(kind.0, kind.1, kind.2, kind.3, kind.4),
        )
    }

    fn foreign_file(records: &[Rec], options: Foreign) -> Vec<u8> {
        let mut buf = vec![0_u8; ID_BYTES + HD_BYTES];
        buf[0..8].copy_from_slice(b"MDF     ");
        buf[8..16].copy_from_slice(b"4.10    ");
        buf[16..24].copy_from_slice(b"asammdf ");
        buf[28..30].copy_from_slice(&410_u16.to_le_bytes());
        let members = [
            ("CAN_DataFrame.BusChannel", 8, 8, DT_UINT_LE),
            ("CAN_DataFrame.ID", 9, 32, DT_UINT_LE),
            ("CAN_DataFrame.IDE", 13, 8, DT_UINT_LE),
            ("CAN_DataFrame.DLC", 14, 8, DT_UINT_LE),
            ("CAN_DataFrame.DataLength", 15, 8, DT_UINT_LE),
            ("CAN_DataFrame.DataBytes", 16, 64, DT_DATA),
            ("CAN_DataFrame.Dir", 24, 8, DT_UINT_LE),
            ("CAN_DataFrame.EDL", 25, 8, DT_UINT_LE),
            ("CAN_DataFrame.BRS", 26, 8, DT_UINT_LE),
            ("CAN_DataFrame.ESI", 27, 8, DT_UINT_LE),
        ];
        let mut next = 0;
        for (name, at, bits, data_type) in members.iter().rev() {
            next = cn(&mut buf, next, 0, name, 0, (0, 0, *data_type, *at, *bits));
        }
        let structure = cn(
            &mut buf,
            0,
            next,
            "CAN_DataFrame",
            0,
            (0, 0, DT_DATA, 8, 160),
        );
        let (time_type, conversion) = match options.time {
            0 => (DT_REAL_LE, 0),
            factor => {
                let mut cc = vec![1, 0, 0, 0, 0, 0, 2, 0];
                cc.extend_from_slice(&[0; 16]);
                cc.extend_from_slice(&0.0_f64.to_le_bytes());
                let factor = if factor == 1 { 1e-9 } else { 1e-5 };
                cc.extend_from_slice(&f64::to_le_bytes(factor));
                (DT_UINT_LE, put_block(&mut buf, b"##CC", &[0, 0, 0, 0], &cc))
            }
        };
        let master = cn(
            &mut buf,
            structure,
            0,
            "time",
            conversion,
            (CN_MASTER, SYNC_TIME, time_type, 0, 64),
        );
        let mut cg_data = Vec::new();
        cg_data.extend_from_slice(&1_u64.to_le_bytes());
        cg_data.extend_from_slice(&(records.len() as u64).to_le_bytes());
        cg_data.extend_from_slice(&6_u16.to_le_bytes());
        cg_data.extend_from_slice(&46_u16.to_le_bytes());
        cg_data.extend_from_slice(&[0; 4]);
        cg_data.extend_from_slice(&28_u32.to_le_bytes());
        cg_data.extend_from_slice(&0_u32.to_le_bytes());
        let cg = put_block(&mut buf, b"##CG", &[0, master, 0, 0, 0, 0], &cg_data);

        let rid = usize::from(options.record_id_size);
        let mut stream = Vec::new();
        for rec in records {
            let mut bytes = rec.bytes();
            match options.time {
                1 => bytes[..8].copy_from_slice(&((rec.time * 1e9).round() as u64).to_le_bytes()),
                2 => bytes[..8].copy_from_slice(&((rec.time * 1e5).round() as u64).to_le_bytes()),
                _ => {}
            }
            stream.extend_from_slice(&[1, 0, 0, 0][..rid]);
            stream.extend_from_slice(&bytes);
        }
        let dg_data = put_data(&mut buf, &stream, options.layout);
        let dg_next = if options.error_group {
            let name = cn(&mut buf, 0, 0, "CAN_ErrorFrame", 0, (0, 0, DT_DATA, 8, 16));
            let master = cn(
                &mut buf,
                name,
                0,
                "time",
                0,
                (CN_MASTER, SYNC_TIME, DT_REAL_LE, 0, 64),
            );
            let mut data = Vec::new();
            data.extend_from_slice(&1_u64.to_le_bytes());
            data.extend_from_slice(&2_u64.to_le_bytes());
            data.extend_from_slice(&6_u16.to_le_bytes());
            data.extend_from_slice(&46_u16.to_le_bytes());
            data.extend_from_slice(&[0; 4]);
            data.extend_from_slice(&10_u32.to_le_bytes());
            data.extend_from_slice(&0_u32.to_le_bytes());
            let cg = put_block(&mut buf, b"##CG", &[0, master, 0, 0, 0, 0], &data);
            let dt = put_block(&mut buf, b"##DT", &[], &[0; 20]);
            put_block(&mut buf, b"##DG", &[0, cg, dt, 0], &[0; 8])
        } else {
            0
        };
        let mut dg_flags = [0_u8; 8];
        dg_flags[0] = options.record_id_size;
        let dg = put_block(&mut buf, b"##DG", &[dg_next, cg, dg_data, 0], &dg_flags);
        let mut hd = Vec::new();
        put_block(&mut hd, b"##HD", &[dg, 0, 0, 0, 0, 0], &[0; 32]);
        buf[64..64 + HD_BYTES].copy_from_slice(&hd);
        buf
    }

    fn put_data(buf: &mut Vec<u8>, stream: &[u8], layout: Layout) -> u64 {
        let (chunk, header_list) = match layout {
            Layout::Dt => return put_block(buf, b"##DT", &[], stream),
            Layout::List(chunk) => (chunk, false),
            Layout::HeaderList(chunk) => (chunk, true),
        };
        let blocks: Vec<u64> = stream
            .chunks(chunk)
            .map(|part| put_block(buf, b"##DT", &[], part))
            .collect();
        let mut links = vec![0];
        links.extend_from_slice(&blocks);
        let mut data = vec![0, 0, 0, 0];
        data.extend_from_slice(&(blocks.len() as u32).to_le_bytes());
        for index in 0..blocks.len() {
            data.extend_from_slice(&((index * chunk) as u64).to_le_bytes());
        }
        let list = put_block(buf, b"##DL", &links, &data);
        if header_list {
            put_block(buf, b"##HL", &[list], &[0; 8])
        } else {
            list
        }
    }

    #[test]
    fn asammdf_style_layouts_are_read() {
        let records = recs();
        let want: Vec<_> = records
            .iter()
            .copied()
            .enumerate()
            .map(|(index, rec)| {
                let mut frame = expected(rec);
                frame.id.sequence = index as u64;
                frame
            })
            .collect();
        let cases = [
            PLAIN,
            Foreign {
                layout: Layout::List(100),
                ..PLAIN
            },
            Foreign {
                layout: Layout::List(1),
                ..PLAIN
            },
            Foreign {
                layout: Layout::HeaderList(333),
                ..PLAIN
            },
            Foreign {
                layout: Layout::List(57),
                record_id_size: 1,
                ..PLAIN
            },
            Foreign {
                record_id_size: 4,
                ..PLAIN
            },
            Foreign { time: 1, ..PLAIN },
            Foreign { time: 2, ..PLAIN },
        ];
        for options in cases {
            let bytes = foreign_file(&records, options);
            let (read, stats) = read_all(&bytes);
            assert_eq!(
                read, want,
                "time {} rid {}",
                options.time, options.record_id_size
            );
            assert_eq!(stats.skipped_groups, 0);
        }
    }

    #[test]
    fn non_frame_groups_are_skipped_and_reported() {
        let records = recs();
        let bytes = foreign_file(
            &records,
            Foreign {
                error_group: true,
                ..PLAIN
            },
        );
        let (read, stats) = read_all(&bytes);
        assert_eq!(read.len(), records.len());
        assert_eq!(stats.data_groups, 2);
        assert_eq!(stats.skipped_groups, 1);
        assert_eq!(stats.group_diagnostics.len(), 1);
        assert_eq!(stats.group_diagnostics[0].records, 2);
        assert_eq!(
            stats.group_diagnostics[0].reason,
            "CAN_ErrorFrame group is not supported"
        );
    }

    #[test]
    fn unrepresentable_records_are_skipped_with_a_reason() {
        let mut records = recs();
        records[3].dlc = 12; // classic DLC 9..15 (DataLength 8 as Vector writes)
        records[3].len = 8;
        let (read, stats) = read_all(&foreign_file(&records, PLAIN));
        assert_eq!(read.len(), records.len() - 1);
        assert_eq!(stats.skipped_records, 1);
        assert_eq!(stats.record_diagnostics[0].index, 4);
        assert_eq!(
            stats.record_diagnostics[0].reason,
            "classic DLC 9..15 is not supported"
        );
    }

    #[test]
    fn malformed_records_are_typed_errors() {
        let kind = |mutate: &dyn Fn(&mut Rec)| {
            let mut records = recs();
            mutate(&mut records[2]);
            let error = read_error(&foreign_file(&records, PLAIN));
            let Mdf4ErrorKind::Malformed(kind) = error.kind else {
                panic!("unexpected {error}");
            };
            kind
        };
        assert_eq!(kind(&|r| r.bus = 0), MalformedKind::Channel);
        assert_eq!(
            kind(&|r| {
                r.ide = 0;
                r.id = 0x800
            }),
            MalformedKind::IdOutOfRange
        );
        assert_eq!(kind(&|r| r.dlc = 16), MalformedKind::Dlc);
        assert_eq!(
            kind(&|r| {
                r.dlc = 3;
                r.len = 4
            }),
            MalformedKind::Length
        );
        assert_eq!(kind(&|r| r.time = -1.0), MalformedKind::Time);
        assert_eq!(kind(&|r| r.time = f64::NAN), MalformedKind::Time);
        assert_eq!(kind(&|r| r.time = 1e30), MalformedKind::Time);
        let error = read_error(&foreign_file(
            &{
                let mut r = recs();
                r[0].bus = 0;
                r
            },
            PLAIN,
        ));
        assert!(error.offset >= 168, "offset names the channel group");
    }

    #[test]
    fn unfinalized_and_unsupported_files_fail_with_typed_errors() {
        let good = write(&sample(), &Mdf4WriterOptions::default());
        let mut bytes = good.clone();
        bytes[60] = 1;
        assert_eq!(
            read_error(&bytes),
            Mdf4Error {
                offset: 60,
                kind: Mdf4ErrorKind::Unfinalized { flags: 1 }
            }
        );
        bytes[..8].copy_from_slice(b"UnFinMF ");
        assert!(matches!(
            read_error(&bytes).kind,
            Mdf4ErrorKind::Unfinalized { .. }
        ));
        let mut bytes = good.clone();
        bytes[28] = 0x0a; // version 3.x
        bytes[29] = 0x01;
        assert_eq!(
            read_error(&bytes).kind,
            Mdf4ErrorKind::UnsupportedVersion(0x010a)
        );
        assert_eq!(read_error(b"").kind, Mdf4ErrorKind::BadFileHeader);
        assert_eq!(
            read_error(b"not an mdf file at all, definitely not").kind,
            Mdf4ErrorKind::BadFileHeader
        );

        // A compressed data block and an unknown data block type.
        let mut bytes = foreign_file(&recs(), PLAIN);
        let dt = bytes.windows(4).position(|w| w == b"##DT").unwrap();
        bytes[dt + 2] = b'D';
        bytes[dt + 3] = b'Z';
        let error = read_error(&bytes);
        assert_eq!(error.offset, dt as u64);
        assert!(matches!(error.kind, Mdf4ErrorKind::Unsupported(text) if text.contains("##DZ")));
        bytes[dt + 3] = b'V';
        assert!(matches!(
            read_error(&bytes).kind,
            Mdf4ErrorKind::Unsupported(_)
        ));

        // VLSD DataBytes.
        let mut bytes = foreign_file(&recs(), PLAIN);
        let at = bytes
            .windows(23)
            .position(|w| w == b"CAN_DataFrame.DataBytes")
            .unwrap();
        // The ##CN block follows its name text: its first data byte is cn_type.
        let cn = bytes[at..]
            .windows(4)
            .position(|w| w == b"##CN")
            .map(|p| at + p)
            .unwrap();
        bytes[cn + 24 + 64] = 1;
        assert!(matches!(
            read_error(&bytes).kind,
            Mdf4ErrorKind::Unsupported(text) if text.contains("VLSD")
        ));
    }

    #[test]
    fn structure_errors_report_offsets() {
        let bytes = foreign_file(&recs(), PLAIN);
        // Truncated data: cycle count promises more records than the DT holds.
        let mut short = bytes.clone();
        let dt = short.windows(4).position(|w| w == b"##DT").unwrap();
        let length = le_u64(&short, dt + 8).unwrap();
        short[dt + 8..dt + 16].copy_from_slice(&(length - 28 * 3).to_le_bytes());
        let error = read_error(&short);
        assert_eq!(error.kind, Mdf4ErrorKind::Truncated);
        assert_eq!(error.offset, dt as u64);
        // A block length past the end of the file.
        let mut long = bytes.clone();
        long[dt + 8..dt + 16].copy_from_slice(&(1_u64 << 40).to_le_bytes());
        assert_eq!(read_error(&long).kind, Mdf4ErrorKind::Truncated);
        // Wrong block type behind a link.
        let mut wrong = bytes.clone();
        let hd_dg = le_u64(&wrong, 64 + 24).unwrap() as usize;
        wrong[hd_dg + 2] = b'X';
        assert_eq!(
            read_error(&wrong),
            Mdf4Error {
                offset: hd_dg as u64,
                kind: Mdf4ErrorKind::BadBlock { expected: "##DG" }
            }
        );
        // Record id size 3 is invalid.
        let mut rid = bytes.clone();
        rid[hd_dg + 24 + 32] = 3;
        assert_eq!(
            read_error(&rid).kind,
            Mdf4ErrorKind::Malformed(MalformedKind::RecordIdSize)
        );
        // Unsorted group with an unknown record id and a wrong cycle count.
        let unsorted = foreign_file(
            &recs(),
            Foreign {
                record_id_size: 1,
                ..PLAIN
            },
        );
        let mut unknown = unsorted.clone();
        let dt = unknown.windows(4).position(|w| w == b"##DT").unwrap();
        unknown[dt + 24 + 29 * 3] = 9;
        assert_eq!(read_error(&unknown).kind, Mdf4ErrorKind::UnknownRecordId(9));
        let mut count = unsorted.clone();
        let cg = count.windows(4).position(|w| w == b"##CG").unwrap();
        count[cg + 24 + 48 + 8..cg + 24 + 48 + 16].copy_from_slice(&41_u64.to_le_bytes());
        assert_eq!(
            read_error(&count).kind,
            Mdf4ErrorKind::CycleCountMismatch {
                declared: 41,
                found: 40
            }
        );
    }

    #[test]
    fn cyclic_and_oversized_structures_hit_limits() {
        let bytes = foreign_file(&recs(), PLAIN);
        // The data group links to itself.
        let mut looped = bytes.clone();
        let dg = le_u64(&looped, 64 + 24).unwrap() as usize;
        looped[dg + 24..dg + 32].copy_from_slice(&(dg as u64).to_le_bytes());
        let mut reader = Mdf4Reader::with_options(
            Cursor::new(&looped[..]),
            Mdf4ReaderOptions {
                max_data_groups: 50,
                ..Mdf4ReaderOptions::default()
            },
        )
        .unwrap();
        let error = loop {
            match reader.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("loop must be detected"),
                Err(error) => break error,
            }
        };
        assert_eq!(error.kind, Mdf4ErrorKind::LimitExceeded("data groups"));
        assert_eq!(
            reader.next_frame().unwrap(),
            None,
            "failed reader stays at the end"
        );
        // A channel chain that loops back.
        let mut chain = bytes.clone();
        let cn = chain.windows(4).position(|w| w == b"##CN").unwrap();
        chain[cn + 24..cn + 32].copy_from_slice(&(cn as u64).to_le_bytes());
        assert!(matches!(
            read_error(&chain).kind,
            Mdf4ErrorKind::LimitExceeded("channels" | "metadata blocks relative to file size")
        ));
        // A self-referencing data list.
        let list = foreign_file(
            &recs(),
            Foreign {
                layout: Layout::List(100),
                ..PLAIN
            },
        );
        let mut cyc = list.clone();
        let dl = cyc.windows(4).position(|w| w == b"##DL").unwrap();
        cyc[dl + 24..dl + 32].copy_from_slice(&(dl as u64).to_le_bytes());
        // 40 records fit well inside the blocks; the cycle count stops reading
        // before the list loops, so force more records to be requested.
        let cg = cyc.windows(4).position(|w| w == b"##CG").unwrap();
        cyc[cg + 24 + 48 + 8..cg + 24 + 48 + 16].copy_from_slice(&1_000_000_u64.to_le_bytes());
        let mut reader2 = Mdf4Reader::with_options(
            Cursor::new(&cyc[..]),
            Mdf4ReaderOptions {
                max_data_blocks: 20,
                ..Mdf4ReaderOptions::default()
            },
        )
        .unwrap();
        let error = loop {
            match reader2.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("loop must be detected"),
                Err(error) => break error,
            }
        };
        assert_eq!(error.kind, Mdf4ErrorKind::LimitExceeded("data blocks"));
        // Size limits.
        let tiny = Mdf4ReaderOptions {
            max_block_bytes: 100,
            ..Mdf4ReaderOptions::default()
        };
        let error = Mdf4Reader::with_options(Cursor::new(&bytes[..]), tiny)
            .err()
            .unwrap();
        assert_eq!(error.kind, Mdf4ErrorKind::LimitExceeded("block size"));
        let small_record = Mdf4ReaderOptions {
            max_record_bytes: 27,
            ..Mdf4ReaderOptions::default()
        };
        let mut reader = Mdf4Reader::with_options(Cursor::new(&bytes[..]), small_record).unwrap();
        assert_eq!(
            reader.next_frame().unwrap_err().kind,
            Mdf4ErrorKind::LimitExceeded("record size")
        );
    }

    #[test]
    fn hostile_amplification_is_rejected() {
        // Sorted group of zero-size records with a huge cycle count.
        let mut bytes = foreign_file(
            &recs(),
            Foreign {
                error_group: true,
                ..PLAIN
            },
        );
        let cg = bytes.windows(4).rposition(|w| w == b"##CG").unwrap();
        let base = cg + 24 + 48;
        bytes[base + 8..base + 16].copy_from_slice(&u64::MAX.to_le_bytes());
        bytes[base + 24..base + 32].fill(0); // data and invalidation bytes
        assert_eq!(
            read_error(&bytes).kind,
            Mdf4ErrorKind::Malformed(MalformedKind::GroupStructure)
        );
        // One data block listed many times in a data list.
        let mut buf = foreign_file(&recs(), PLAIN);
        let dt = buf.windows(4).position(|w| w == b"##DT").unwrap() as u64;
        let mut links = vec![0];
        links.extend(std::iter::repeat_n(dt, 5000));
        let mut data = vec![0, 0, 0, 0];
        data.extend_from_slice(&5000_u32.to_le_bytes());
        data.resize(8 + 5000 * 8, 0);
        let mut tail = buf.split_off(buf.len());
        let dl = put_block(&mut buf, b"##DL", &links, &data);
        tail.clear();
        let dg = le_u64(&buf, 64 + 24).unwrap() as usize;
        buf[dg + 24 + 16..dg + 24 + 24].copy_from_slice(&dl.to_le_bytes());
        let cg = buf.windows(4).position(|w| w == b"##CG").unwrap();
        buf[cg + 24 + 48 + 8..cg + 24 + 48 + 16].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            read_error(&buf).kind,
            Mdf4ErrorKind::LimitExceeded("referenced data exceeds file size")
        );
        // Many data groups sharing one channel group chain.
        let mut shared = foreign_file(&recs(), PLAIN);
        let dg = le_u64(&shared, 64 + 24).unwrap() as usize;
        shared[dg..dg + 4].copy_from_slice(b"##DG");
        shared[dg + 24..dg + 32].copy_from_slice(&(dg as u64).to_le_bytes());
        let error = read_error(&shared);
        assert!(matches!(
            error.kind,
            Mdf4ErrorKind::LimitExceeded("metadata blocks relative to file size")
                | Mdf4ErrorKind::LimitExceeded("data groups")
        ));
    }

    #[test]
    fn diagnostics_are_bounded_but_counting_continues() {
        let mut records = recs();
        for rec in &mut records {
            rec.dlc = 9;
            rec.len = 8;
        }
        let mut reader = Mdf4Reader::with_options(
            Cursor::new(foreign_file(&records, PLAIN)),
            Mdf4ReaderOptions {
                max_diagnostics: 3,
                ..Mdf4ReaderOptions::default()
            },
        )
        .unwrap();
        assert_eq!(reader.next_frame().unwrap(), None);
        assert_eq!(reader.stats().skipped_records, 40);
        assert_eq!(reader.stats().record_diagnostics.len(), 3);
    }

    #[test]
    fn truncation_at_every_length_is_an_error_or_a_clean_prefix() {
        let frames = sample();
        let bytes = write(&frames[..14], &Mdf4WriterOptions::default());
        let full = read_all(&bytes).0;
        for cut in 0..bytes.len() {
            // A cut file keeps the patched fields only if the cut is at the
            // end; everything shorter must fail, never panic.
            let slice = &bytes[..cut];
            let outcome = match Mdf4Reader::new(Cursor::new(slice)) {
                Err(error) => Some(error),
                Ok(mut reader) => {
                    let mut count = 0;
                    loop {
                        match reader.next_frame() {
                            Ok(Some(frame)) => {
                                assert_eq!(frame, full[count]);
                                count += 1;
                            }
                            Ok(None) => break None,
                            Err(error) => break Some(error),
                        }
                    }
                }
            };
            let error = outcome.unwrap_or_else(|| panic!("cut {cut} must fail"));
            assert!(error.offset <= bytes.len() as u64, "cut {cut}: {error}");
        }
        // Cut inside the data of an otherwise finalized foreign file.
        let foreign = foreign_file(&recs(), PLAIN);
        for cut in 168..foreign.len() {
            let error = read_error(&foreign[..cut]);
            assert!(
                matches!(
                    error.kind,
                    Mdf4ErrorKind::Truncated | Mdf4ErrorKind::BadBlock { .. }
                ),
                "cut {cut}: {error}"
            );
        }
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let frames = sample();
        let seeds = [
            write(&frames[..30], &Mdf4WriterOptions::default()),
            write(
                &frames[..30],
                &Mdf4WriterOptions {
                    time: Mdf4TimeEncoding::Uint64Nanoseconds,
                    ..Mdf4WriterOptions::default()
                },
            ),
            foreign_file(
                &recs(),
                Foreign {
                    layout: Layout::List(90),
                    error_group: true,
                    ..PLAIN
                },
            ),
            foreign_file(
                &recs(),
                Foreign {
                    layout: Layout::HeaderList(200),
                    record_id_size: 2,
                    time: 1,
                    ..PLAIN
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
        let options = Mdf4ReaderOptions {
            max_block_bytes: 1 << 16,
            max_data_blocks: 1000,
            max_data_groups: 100,
            ..Mdf4ReaderOptions::default()
        };
        for round in 0..3000 {
            let mut bytes = seeds[round % seeds.len()].clone();
            for _ in 0..=(next() % 6) {
                let at = (next() % bytes.len() as u64) as usize;
                match next() % 4 {
                    0 => bytes[at] ^= 1 << (next() % 8),
                    1 => bytes[at] = next() as u8,
                    2 => bytes.truncate(at.max(1)),
                    _ => {
                        let at = at & !7;
                        if at + 8 <= bytes.len() {
                            bytes[at..at + 8].copy_from_slice(&next().to_le_bytes());
                        }
                    }
                }
            }
            let Ok(mut reader) = Mdf4Reader::with_options(Cursor::new(&bytes[..]), options) else {
                continue;
            };
            let mut guard = 0;
            while let Ok(Some(_)) = reader.next_frame() {
                guard += 1;
                assert!(guard < 1_000_000);
            }
        }
        for input in [&b""[..], b"MDF     ", &[0xff; 300][..], &[0; 300][..]] {
            if let Ok(mut reader) = Mdf4Reader::new(Cursor::new(input)) {
                while let Ok(Some(_)) = reader.next_frame() {}
            }
        }
    }
}
