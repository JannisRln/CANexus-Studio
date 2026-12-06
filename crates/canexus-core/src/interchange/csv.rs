//! CSV export of CAN and CAN FD frames (RFC 4180).
//!
//! One header row and one row per frame, CRLF line endings, fields quoted
//! only when they contain a comma, double quote, CR or LF (quotes doubled).
//!
//! # Columns (stable order)
//!
//! | # | Column     | Content |
//! |---|------------|---------|
//! | 1 | `time_s`   | Seconds with nine decimals (lossless nanoseconds) |
//! | 2 | `channel`  | 1-based channel, see [`super::interchange_channel`] |
//! | 3 | `id_hex`   | Uppercase hex ID, 3 digits (11-bit) or 8 digits (29-bit) |
//! | 4 | `extended` | `1` for a 29-bit ID, else `0` |
//! | 5 | `format`   | `classic` or `fd` |
//! | 6 | `dir`      | `Rx` or `Tx` |
//! | 7 | `dlc`      | Wire DLC code, decimal |
//! | 8 | `len`      | Number of data bytes carried (0 for remote frames) |
//! | 9 | `brs`      | Bit rate switch, `0`/`1` |
//! | 10 | `esi`     | Error state indicator, `0`/`1` |
//! | 11 | `remote`  | Remote frame, `0`/`1` |
//! | 12 | `data_hex`| Contiguous uppercase hex payload, empty if none |
//!
//! CSV is export-only; there is no reader.

use std::io::{self, Write};

use super::{direction_name, interchange_channel, seconds_9, TimeBase, TimeOrigin};
use crate::{
    can::{CanFormat, CanFrame},
    event::Observed,
};

/// Column names in output order.
pub const COLUMNS: [&str; 12] = [
    "time_s", "channel", "id_hex", "extended", "format", "dir", "dlc", "len", "brs", "esi",
    "remote", "data_hex",
];

const HEX: &[u8; 16] = b"0123456789ABCDEF";

/// Streaming CSV writer. Wrap the destination in a `BufWriter` for files.
pub struct CsvWriter<W: Write> {
    out: W,
    time: TimeBase,
    rows: u64,
}

impl<W: Write> CsvWriter<W> {
    /// Writes the header row and returns the writer.
    pub fn new(mut out: W, origin: TimeOrigin) -> io::Result<Self> {
        write_row(&mut out, COLUMNS.iter().copied())?;
        Ok(Self {
            out,
            time: TimeBase::new(origin),
            rows: 0,
        })
    }

    /// Writes one frame row.
    ///
    /// Fails with `InvalidData` if the timestamp cannot be expressed in
    /// nanoseconds.
    pub fn write_frame(&mut self, event: &Observed<CanFrame>) -> io::Result<()> {
        let frame = &event.value;
        let flags = frame.flags();
        let id = frame.id();
        let width = if id.is_extended() { 8 } else { 3 };
        let time = seconds_9(self.time.export_ns(event.timestamp)?);
        let channel = interchange_channel(event.channel).to_string();
        let id_hex = format!("{:0width$X}", id.raw());
        let format = match flags.format {
            CanFormat::Classic => "classic",
            CanFormat::Fd => "fd",
        };
        let bit = |value: bool| if value { "1" } else { "0" };
        let mut data = String::with_capacity(frame.data().len() * 2);
        for byte in frame.data() {
            data.push(char::from(HEX[usize::from(byte >> 4)]));
            data.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        write_row(
            &mut self.out,
            [
                time.as_str(),
                &channel,
                &id_hex,
                bit(id.is_extended()),
                format,
                direction_name(event.direction),
                &frame.dlc().to_string(),
                &frame.data_len().to_string(),
                bit(flags.bit_rate_switch),
                bit(flags.error_state_indicator),
                bit(flags.remote),
                &data,
            ],
        )?;
        self.rows += 1;
        Ok(())
    }

    /// Number of frame rows written (excluding the header).
    #[must_use]
    pub const fn rows_written(&self) -> u64 {
        self.rows
    }

    /// Flushes and returns the destination.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.flush()?;
        Ok(self.out)
    }
}

/// Writes one RFC 4180 record terminated by CRLF.
pub fn write_row<'a, W: Write>(
    out: &mut W,
    fields: impl IntoIterator<Item = &'a str>,
) -> io::Result<()> {
    for (index, field) in fields.into_iter().enumerate() {
        if index > 0 {
            out.write_all(b",")?;
        }
        if field.contains([',', '"', '\r', '\n']) {
            out.write_all(b"\"")?;
            out.write_all(field.replace('"', "\"\"").as_bytes())?;
            out.write_all(b"\"")?;
        } else {
            out.write_all(field.as_bytes())?;
        }
    }
    out.write_all(b"\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn observed(
        ticks: u64,
        id: CanId,
        flags: CanFrameFlags,
        dlc: u8,
        data: &[u8],
    ) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence: 0,
            },
            channel: ChannelId::new(1),
            timestamp: EventTimestamp::new(
                ticks,
                ClockDomainId::new(0),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Tx,
            value: CanFrame::new(id, flags, dlc, data).unwrap(),
        }
    }

    #[test]
    fn rows_follow_documented_columns() {
        let mut writer = CsvWriter::new(Vec::new(), TimeOrigin::Raw).unwrap();
        writer
            .write_frame(&observed(
                1_500_000_001,
                CanId::standard(0x12).unwrap(),
                CanFrameFlags::CLASSIC,
                2,
                &[0xde, 0xad],
            ))
            .unwrap();
        writer
            .write_frame(&observed(
                2,
                CanId::extended(0x1abc_def0).unwrap(),
                CanFrameFlags {
                    bit_rate_switch: true,
                    ..CanFrameFlags::FD
                },
                9,
                &[7; 12],
            ))
            .unwrap();
        writer
            .write_frame(&observed(
                3,
                CanId::standard(1).unwrap(),
                CanFrameFlags {
                    remote: true,
                    ..CanFrameFlags::CLASSIC
                },
                4,
                &[],
            ))
            .unwrap();
        assert_eq!(writer.rows_written(), 3);
        let text = String::from_utf8(writer.finish().unwrap()).unwrap();
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(
            lines[0],
            "time_s,channel,id_hex,extended,format,dir,dlc,len,brs,esi,remote,data_hex"
        );
        assert_eq!(lines[1], "1.500000001,2,012,0,classic,Tx,2,2,0,0,0,DEAD");
        assert_eq!(
            lines[2],
            "0.000000002,2,1ABCDEF0,1,fd,Tx,9,12,1,0,0,070707070707070707070707"
        );
        assert_eq!(lines[3], "0.000000003,2,001,0,classic,Tx,4,0,0,0,1,");
        assert_eq!(lines[4], "");
    }

    #[test]
    fn fields_are_quoted_per_rfc4180() {
        let mut out = Vec::new();
        write_row(&mut out, ["plain", "a,b", "say \"hi\"", "line\nbreak", ""]).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "plain,\"a,b\",\"say \"\"hi\"\"\",\"line\nbreak\",\r\n"
        );
    }
}
