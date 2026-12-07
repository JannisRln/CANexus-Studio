//! Vector-style ASC text log writer and streaming reader.
//!
//! ASC is a de-facto format: the layout implemented here follows the
//! publicly visible conventions of Vector tools, but there is no open formal
//! specification. Only the subset below is produced and understood.
//!
//! # Layout written
//!
//! ```text
//! date Thu Jan 01 12:00:00.000 am 1970
//! base hex  timestamps absolute
//! no internal events logged
//! 0.001000 1 123 Rx d 2 AB CD
//! 0.002000 1 18FF0001x Tx d 8 00 01 02 03 04 05 06 07
//! 0.003000 2 7FF Rx r 4
//! 0.004000 CANFD 1 Rx 1ABCDEF0x 1 0 F 64 00 01 ... 3F 0 0 0 0
//! ```
//!
//! * Identifiers and data bytes are uppercase hexadecimal; a trailing `x`
//!   marks a 29-bit identifier. The channel and DLC fields are decimal
//!   (FD lines carry the DLC code as one hexadecimal digit).
//! * Classic CAN: `<time> <chan> <id>[x] Rx|Tx d <dlc> <bytes>`; remote
//!   frames: `<time> <chan> <id>[x] Rx|Tx r <dlc>`.
//! * CAN FD: `<time> CANFD <chan> Rx|Tx <id>[x] <brs> <esi> <dlc> <len>
//!   <bytes> <duration> <length> <flags> <crc>`. The four trailing fields
//!   (message duration, message length in bits, flags, CRC) are not part of
//!   the typed frame model and are written as the placeholder `0`. No
//!   symbolic message name is written.
//! * Time is in seconds with six decimals (rounded to the nearest
//!   microsecond, so sub-microsecond ticks do not survive a round trip).
//!   The writer always uses `timestamps absolute`; with
//!   [`TimeOrigin::FirstFrame`] the log starts at 0, with [`TimeOrigin::Raw`]
//!   the clock domain's elapsed time is written unchanged. The `date` line is
//!   a fixed placeholder unless set in [`AscWriterOptions`]; no wall-clock
//!   time is invented.
//! * Channels are 1-based, see [`super::interchange_channel`].
//! * The typed model has no error frames, so none are written.
//!
//! # Reader behaviour
//!
//! The reader streams line by line with a hard line-length limit and keeps
//! no more than one line, the bounded diagnostics list and counters in
//! memory. It honours `base hex|dec` and `timestamps absolute|relative`
//! (relative lines accumulate deltas of every timestamped line, including
//! skipped ones). Header lines (`date`, `base`, `//` comments, `Begin
//! TriggerBlock`, `End TriggerBlock`, `no internal events logged`,
//! `internal events logged`) are accepted silently. Other lines that are not
//! classic or FD CAN message lines (error frames, statistics, `TxRq`, etc.)
//! are skipped, counted and reported with their line numbers. A line that
//! unmistakably is a CAN message but is invalid (bad id, DLC, data, length)
//! fails the read with a typed [`AscError`]. In FD lines an optional symbolic
//! name is recognised as "the token after the id that is neither `0` nor
//! `1`"; a name that is literally `0` or `1` is therefore not supported.
//! Trailing fields after the data bytes are ignored. Classic lines with a DLC
//! of 9 to 15 are skipped with a recorded reason (the model keeps classic
//! DLC at most 8). A message-like line (second field `CANFD` or a channel
//! number) whose timestamp is negative, malformed or overflows is an error.
//!
//! The writer deliberately omits the optional symbolic name of FD lines: there
//! is no name in the typed model and a placeholder could not be distinguished
//! from a real name by other tools.

use std::io::{self, BufRead, Write};

use super::{
    channel_from_interchange, direction_name, interchange_channel, seconds_6, TimeBase, TimeOrigin,
};
use crate::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

/// Default longest accepted line in bytes (excluding the line terminator).
pub const DEFAULT_MAX_LINE_BYTES: usize = 4096;
/// Default number of skipped-line diagnostics retained.
pub const DEFAULT_MAX_DIAGNOSTICS: usize = 64;
/// Upper bound of whitespace-separated fields examined per line.
const MAX_FIELDS: usize = 160;
const DEFAULT_DATE: &str = "Thu Jan 01 12:00:00.000 am 1970";

/// Options for [`AscWriter`].
#[derive(Clone, Debug, Default)]
pub struct AscWriterOptions {
    /// Origin of the written timestamps.
    pub origin: TimeOrigin,
    /// Text of the `date` header line; a fixed placeholder when `None`.
    /// Control characters are replaced by spaces.
    pub date: Option<String>,
}

/// Streaming ASC writer. Wrap the destination in a `BufWriter` for files.
pub struct AscWriter<W: Write> {
    out: W,
    time: TimeBase,
    frames: u64,
}

impl<W: Write> AscWriter<W> {
    /// Writes the header lines and returns the writer.
    pub fn new(mut out: W, options: &AscWriterOptions) -> io::Result<Self> {
        let date: String = options
            .date
            .as_deref()
            .unwrap_or(DEFAULT_DATE)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        writeln!(out, "date {date}")?;
        writeln!(out, "base hex  timestamps absolute")?;
        writeln!(out, "no internal events logged")?;
        Ok(Self {
            out,
            time: TimeBase::new(options.origin),
            frames: 0,
        })
    }

    /// Writes one frame line.
    ///
    /// Fails with `InvalidData` if the timestamp cannot be expressed in
    /// nanoseconds.
    pub fn write_frame(&mut self, event: &Observed<CanFrame>) -> io::Result<()> {
        let time = seconds_6(self.time.export_ns(event.timestamp)?);
        let channel = interchange_channel(event.channel);
        let direction = direction_name(event.direction);
        let frame = &event.value;
        let id = frame.id();
        let suffix = if id.is_extended() { "x" } else { "" };
        let flags = frame.flags();
        match flags.format {
            CanFormat::Classic if flags.remote => writeln!(
                self.out,
                "{time} {channel} {:X}{suffix} {direction} r {}",
                id.raw(),
                frame.dlc()
            )?,
            CanFormat::Classic => {
                write!(
                    self.out,
                    "{time} {channel} {:X}{suffix} {direction} d {}",
                    id.raw(),
                    frame.dlc()
                )?;
                self.write_bytes(frame.data())?;
                writeln!(self.out)?;
            }
            CanFormat::Fd => {
                write!(
                    self.out,
                    "{time} CANFD {channel} {direction} {:X}{suffix} {} {} {:X} {}",
                    id.raw(),
                    u8::from(flags.bit_rate_switch),
                    u8::from(flags.error_state_indicator),
                    frame.dlc(),
                    frame.data_len()
                )?;
                self.write_bytes(frame.data())?;
                writeln!(self.out, " 0 0 0 0")?;
            }
        }
        self.frames += 1;
        Ok(())
    }

    fn write_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        for byte in data {
            write!(self.out, " {byte:02X}")?;
        }
        Ok(())
    }

    /// Number of frame lines written so far.
    #[must_use]
    pub const fn frames_written(&self) -> u64 {
        self.frames
    }

    /// Flushes and returns the destination.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.flush()?;
        Ok(self.out)
    }
}

/// Options and resource limits for [`AscReader`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AscReaderOptions {
    /// Source identifier stamped on imported events.
    pub source: SourceId,
    /// Longest accepted line in bytes; longer lines fail the read.
    pub max_line_bytes: usize,
    /// Maximum number of [`SkippedLine`] diagnostics retained (the counter
    /// keeps counting beyond it).
    pub max_diagnostics: usize,
}

impl Default for AscReaderOptions {
    fn default() -> Self {
        Self {
            source: SourceId::new(0),
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_diagnostics: DEFAULT_MAX_DIAGNOSTICS,
        }
    }
}

/// A tolerated line that did not produce a frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SkippedLine {
    /// 1-based line number.
    pub line: u64,
    /// Why the line was skipped.
    pub reason: &'static str,
}

/// Reader counters and bounded diagnostics.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AscStats {
    /// Lines read, including blank and header lines.
    pub lines: u64,
    /// Frames delivered.
    pub frames: u64,
    /// Lines skipped as unsupported or unknown (not blank, not header).
    pub skipped_lines: u64,
    /// The first skipped lines, up to [`AscReaderOptions::max_diagnostics`].
    pub diagnostics: Vec<SkippedLine>,
}

/// What made a CAN message line invalid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MalformedKind {
    /// Timestamp is not a non-negative decimal number or overflows.
    Timestamp,
    /// Channel is 0 or out of range.
    Channel,
    /// Identifier is not valid in the active base.
    Id,
    /// Identifier exceeds its 11/29-bit range.
    IdOutOfRange,
    /// DLC is not valid for the frame format.
    Dlc,
    /// A data byte is not valid in the active base.
    DataByte,
    /// Fewer data bytes than the DLC/length announces.
    MissingData,
    /// BRS/ESI flag is not `0` or `1`.
    FdFlag,
    /// FD data length is not a valid length for the DLC.
    Length,
    /// `base` or `timestamps` header value is unsupported.
    Header,
    /// Accumulated relative time overflows.
    TimeOverflow,
}

/// Failure classification of [`AscError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AscErrorKind {
    /// Underlying I/O failure.
    Io(io::ErrorKind),
    /// A line exceeds [`AscReaderOptions::max_line_bytes`].
    LineTooLong {
        /// The configured limit.
        limit: usize,
    },
    /// A CAN message line is invalid.
    Malformed(MalformedKind),
}

/// A typed read error with its 1-based line number.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AscError {
    /// 1-based line number of the offending line.
    pub line: u64,
    /// What went wrong.
    pub kind: AscErrorKind,
}

impl std::fmt::Display for AscError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ASC line {}: ", self.line)?;
        match self.kind {
            AscErrorKind::Io(kind) => write!(f, "I/O error ({kind})"),
            AscErrorKind::LineTooLong { limit } => write!(f, "line exceeds {limit} bytes"),
            AscErrorKind::Malformed(kind) => write!(f, "malformed CAN message ({kind:?})"),
        }
    }
}

impl std::error::Error for AscError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Base {
    Hex,
    Dec,
}

impl Base {
    const fn radix(self) -> u32 {
        match self {
            Self::Hex => 16,
            Self::Dec => 10,
        }
    }
}

enum Outcome {
    Header,
    Skip(&'static str),
    Frame(Observed<CanFrame>),
}

/// Streaming, line-bounded ASC reader.
pub struct AscReader<R> {
    inner: R,
    options: AscReaderOptions,
    buf: Vec<u8>,
    base: Base,
    relative: bool,
    clock_ns: u64,
    sequence: u64,
    stats: AscStats,
    failed: bool,
    resolution: TimestampResolution,
    start_unix_ns: Option<i128>,
    date_seen: bool,
}

/// Parses the fields after `date`: `Thu Jan 01 12:00:00.000 am 1970`
/// (12-hour clock with `am`/`pm`) or `Thu Jan 01 14:00:00.000 1970`.
/// Only English month names are understood; anything else is `None`.
fn parse_date(fields: &[&str]) -> Option<i128> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    // Weekday is optional noise; the month name anchors the layout. Tokens
    // come from untrusted files: compare bytes, never slice at a fixed index
    // (which would split a multi-byte character).
    let month_of = |field: &str| {
        let prefix = field.as_bytes().get(..3)?;
        MONTHS
            .iter()
            .position(|m| prefix.eq_ignore_ascii_case(m.as_bytes()))
    };
    let at = fields.iter().position(|f| month_of(f).is_some())?;
    let month = month_of(fields[at])? as u32 + 1;
    let day: u32 = fields.get(at + 1)?.parse().ok()?;
    let (clock, rest) = fields.get(at + 2..)?.split_first()?;
    let mut parts = clock.split(':');
    let mut hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = parts.next()?.parse().ok()?;
    let seconds = parts.next().unwrap_or("0");
    if parts.next().is_some() {
        return None;
    }
    let (second, fraction) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let second: u32 = second.parse().ok()?;
    let digits: String = fraction.chars().take(3).collect();
    let millisecond: u32 = format!("{digits:0<3}").parse().ok()?;
    let (meridiem, year) = match rest {
        [year] => (None, *year),
        [meridiem, year] => (Some(*meridiem), *year),
        _ => return None,
    };
    if let Some(meridiem) = meridiem {
        let pm = meridiem.eq_ignore_ascii_case("pm");
        if !pm && !meridiem.eq_ignore_ascii_case("am") || !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if pm { 12 } else { 0 };
    }
    let year: i32 = year.parse().ok()?;
    super::civil_to_unix_ns(year, month, day, hour, minute, second, millisecond)
}

impl<R: BufRead> AscReader<R> {
    /// Creates a reader with default limits.
    pub fn new(inner: R) -> Self {
        Self::with_options(inner, AscReaderOptions::default())
    }

    /// Creates a reader with explicit options.
    pub fn with_options(inner: R, options: AscReaderOptions) -> Self {
        Self {
            inner,
            options,
            buf: Vec::new(),
            base: Base::Hex,
            relative: false,
            clock_ns: 0,
            sequence: 0,
            stats: AscStats::default(),
            failed: false,
            resolution: TimestampResolution::new(1, 1).expect("nonzero resolution"),
            start_unix_ns: None,
            date_seen: false,
        }
    }

    /// Start time from the `date` header line, as nanoseconds since the Unix
    /// epoch **reading the written clock fields as UTC**.
    ///
    /// ASC carries no time zone: the text is the local time of the logging
    /// machine, so the value may be offset from true UTC by the unknown zone.
    /// `None` until a parsable `date` line was read (call after the first
    /// frame) and for unsupported layouts. The writer's fixed placeholder
    /// (1970) parses too; callers must reject implausible dates.
    #[must_use]
    pub const fn start_naive_unix_ns(&self) -> Option<i128> {
        self.start_unix_ns
    }

    /// Counters and diagnostics collected so far.
    #[must_use]
    pub const fn stats(&self) -> &AscStats {
        &self.stats
    }

    /// Returns the next frame, or `Ok(None)` at the end of input.
    ///
    /// After an error the reader returns `Ok(None)`.
    pub fn next_frame(&mut self) -> Result<Option<Observed<CanFrame>>, AscError> {
        loop {
            if self.failed {
                return Ok(None);
            }
            match self.read_line() {
                Ok(false) => return Ok(None),
                Ok(true) => {}
                Err(kind) => return Err(self.fail(kind)),
            }
            self.stats.lines += 1;
            let line = std::mem::take(&mut self.buf);
            let outcome = match std::str::from_utf8(&line) {
                Ok(text) => self.parse_line(text).map_err(AscErrorKind::Malformed),
                Err(_) => Ok(Outcome::Skip("line is not valid UTF-8")),
            };
            self.buf = line;
            match outcome {
                Err(kind) => return Err(self.fail(kind)),
                Ok(Outcome::Header) => {}
                Ok(Outcome::Skip(reason)) => {
                    self.stats.skipped_lines += 1;
                    if self.stats.diagnostics.len() < self.options.max_diagnostics {
                        self.stats.diagnostics.push(SkippedLine {
                            line: self.stats.lines,
                            reason,
                        });
                    }
                }
                Ok(Outcome::Frame(frame)) => {
                    self.stats.frames += 1;
                    return Ok(Some(frame));
                }
            }
        }
    }

    fn fail(&mut self, kind: AscErrorKind) -> AscError {
        self.failed = true;
        AscError {
            line: self.stats.lines,
            kind,
        }
    }

    /// Reads one bounded line into `buf` (terminator stripped).
    fn read_line(&mut self) -> Result<bool, AscErrorKind> {
        self.buf.clear();
        let limit = self.options.max_line_bytes;
        let mut any = false;
        loop {
            let chunk = match self.inner.fill_buf() {
                Ok(chunk) => chunk,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(AscErrorKind::Io(error.kind())),
            };
            if chunk.is_empty() {
                break;
            }
            any = true;
            let newline = chunk.iter().position(|byte| *byte == b'\n');
            let content = &chunk[..newline.unwrap_or(chunk.len())];
            if self.buf.len() + content.len() > limit {
                // The line number reported is that of the oversized line.
                self.stats.lines += 1;
                return Err(AscErrorKind::LineTooLong { limit });
            }
            self.buf.extend_from_slice(content);
            let consumed = newline.map_or(chunk.len(), |index| index + 1);
            self.inner.consume(consumed);
            if newline.is_some() {
                break;
            }
        }
        if self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        Ok(any)
    }

    fn parse_line(&mut self, line: &str) -> Result<Outcome, MalformedKind> {
        let mut fields = [""; MAX_FIELDS];
        let mut count = 0;
        for field in line.split_ascii_whitespace().take(MAX_FIELDS) {
            fields[count] = field;
            count += 1;
        }
        let fields = &fields[..count];
        let Some(first) = fields.first().copied() else {
            return Ok(Outcome::Header);
        };
        let Some(time_ns) = parse_seconds_ns(first) else {
            let numeric = first.bytes().any(|b| b.is_ascii_digit())
                && first
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b"+-.".contains(&b));
            let frame_like = fields
                .get(1)
                .is_some_and(|second| second.eq_ignore_ascii_case("CANFD") || is_digits(second));
            if numeric && frame_like {
                return Err(MalformedKind::Timestamp);
            }
            return self.parse_header(fields);
        };
        let time_ns = if self.relative {
            self.clock_ns = self
                .clock_ns
                .checked_add(time_ns)
                .ok_or(MalformedKind::TimeOverflow)?;
            self.clock_ns
        } else {
            time_ns
        };
        let Some(second) = fields.get(1).copied() else {
            return Ok(Outcome::Skip("timestamp without event"));
        };
        let parsed = if second.eq_ignore_ascii_case("CANFD") {
            self.parse_fd(fields)?
        } else {
            self.parse_classic(fields)?
        };
        Ok(match parsed {
            Ok((channel, direction, frame)) => {
                let observed = Observed {
                    id: RawEventId {
                        source: self.options.source,
                        sequence: self.sequence,
                    },
                    channel,
                    timestamp: EventTimestamp::new(
                        time_ns,
                        ClockDomainId::new(0),
                        self.resolution,
                        TimestampOrigin::Imported,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction,
                    value: frame,
                };
                self.sequence += 1;
                Outcome::Frame(observed)
            }
            Err(reason) => Outcome::Skip(reason),
        })
    }

    fn parse_header(&mut self, fields: &[&str]) -> Result<Outcome, MalformedKind> {
        let first = fields[0];
        if first.starts_with("//") {
            return Ok(Outcome::Header);
        }
        let is = |word: &str| first.eq_ignore_ascii_case(word);
        // `base <hex|dec> [timestamps <absolute|relative>]`
        if is("base") {
            match fields.get(1).copied() {
                Some(v) if v.eq_ignore_ascii_case("hex") => self.base = Base::Hex,
                Some(v) if v.eq_ignore_ascii_case("dec") => self.base = Base::Dec,
                _ => return Err(MalformedKind::Header),
            }
            if let Some(word) = fields.get(2).copied() {
                if !word.eq_ignore_ascii_case("timestamps") {
                    return Err(MalformedKind::Header);
                }
                match fields.get(3).copied() {
                    Some(v) if v.eq_ignore_ascii_case("absolute") => self.relative = false,
                    Some(v) if v.eq_ignore_ascii_case("relative") => self.relative = true,
                    _ => return Err(MalformedKind::Header),
                }
            }
            self.clock_ns = 0;
            return Ok(Outcome::Header);
        }
        if is("date") {
            // Only the first `date` line before any frame defines the start.
            if !self.date_seen && self.sequence == 0 {
                self.date_seen = true;
                self.start_unix_ns = parse_date(&fields[1..]);
            }
            return Ok(Outcome::Header);
        }
        if is("begin") || is("end") || is("no") || is("internal") {
            return Ok(Outcome::Header);
        }
        Ok(Outcome::Skip("unrecognized line"))
    }

    #[allow(clippy::type_complexity)]
    fn parse_classic(
        &self,
        fields: &[&str],
    ) -> Result<
        Result<(crate::event::ChannelId, EventDirection, CanFrame), &'static str>,
        MalformedKind,
    > {
        let radix = self.base.radix();
        let (Some(channel), Some(direction), Some(kind)) = (
            fields.get(1).and_then(|f| parse_radix(f, 10, 10)),
            fields.get(3).copied().and_then(parse_direction),
            fields.get(4).copied(),
        ) else {
            return Ok(Err("unsupported or unknown event line"));
        };
        let remote = if kind.eq_ignore_ascii_case("d") {
            false
        } else if kind.eq_ignore_ascii_case("r") {
            true
        } else {
            return Ok(Err("unsupported or unknown event line"));
        };
        let channel = channel_from_interchange(channel).ok_or(MalformedKind::Channel)?;
        let id = parse_id(fields[2], radix)?;
        let dlc_field = fields.get(5).copied();
        if dlc_field
            .and_then(|f| parse_radix(f, 10, 2))
            .is_some_and(|dlc| (9..=15).contains(&dlc))
        {
            return Ok(Err("classic DLC 9..15 is not supported"));
        }
        let (dlc, data_start) = if remote {
            match fields.get(5).copied().filter(|f| is_digits(f)) {
                Some(field) => (parse_dlc(field, 10)?, 6),
                None => (0, 5),
            }
        } else {
            (parse_dlc(fields.get(5).ok_or(MalformedKind::Dlc)?, 10)?, 6)
        };
        let flags = CanFrameFlags {
            remote,
            ..CanFrameFlags::CLASSIC
        };
        let frame = if remote {
            CanFrame::new(id, flags, dlc, &[]).map_err(|_| MalformedKind::Dlc)?
        } else {
            let mut data = [0_u8; 8];
            let data = read_bytes(fields, data_start, usize::from(dlc), radix, &mut data)?;
            CanFrame::new(id, flags, dlc, data).map_err(|_| MalformedKind::Dlc)?
        };
        Ok(Ok((channel, direction, frame)))
    }

    #[allow(clippy::type_complexity)]
    fn parse_fd(
        &self,
        fields: &[&str],
    ) -> Result<
        Result<(crate::event::ChannelId, EventDirection, CanFrame), &'static str>,
        MalformedKind,
    > {
        let radix = self.base.radix();
        let Some(direction) = fields.get(3).copied().and_then(parse_direction) else {
            return Ok(Err("unsupported or unknown event line"));
        };
        let channel = fields
            .get(2)
            .and_then(|f| parse_radix(f, 10, 10))
            .and_then(channel_from_interchange)
            .ok_or(MalformedKind::Channel)?;
        let id = parse_id(fields.get(4).ok_or(MalformedKind::Id)?, radix)?;
        let mut index = 5;
        if fields.get(index).is_some_and(|f| *f != "0" && *f != "1") {
            index += 1; // optional symbolic message name
        }
        let flag = |at: usize| match fields.get(at).copied() {
            Some("0") => Ok(false),
            Some("1") => Ok(true),
            _ => Err(MalformedKind::FdFlag),
        };
        let bit_rate_switch = flag(index)?;
        let error_state_indicator = flag(index + 1)?;
        let dlc = fields
            .get(index + 2)
            .and_then(|f| parse_radix(f, 16, 2))
            .and_then(|v| u8::try_from(v).ok())
            .filter(|dlc| *dlc <= 15)
            .ok_or(MalformedKind::Dlc)?;
        let len = fields
            .get(index + 3)
            .and_then(|f| parse_radix(f, 10, 3))
            .and_then(|v| u8::try_from(v).ok())
            .ok_or(MalformedKind::Length)?;
        if payload_len_from_dlc(CanFormat::Fd, dlc) != Some(len) {
            return Err(MalformedKind::Length);
        }
        let mut data = [0_u8; 64];
        let data = read_bytes(fields, index + 4, usize::from(len), radix, &mut data)?;
        let flags = CanFrameFlags {
            bit_rate_switch,
            error_state_indicator,
            ..CanFrameFlags::FD
        };
        let frame = CanFrame::new(id, flags, dlc, data).map_err(|_| MalformedKind::Length)?;
        Ok(Ok((channel, direction, frame)))
    }
}

fn parse_direction(field: &str) -> Option<EventDirection> {
    if field.eq_ignore_ascii_case("rx") {
        Some(EventDirection::Rx)
    } else if field.eq_ignore_ascii_case("tx") {
        Some(EventDirection::Tx)
    } else {
        None
    }
}

fn is_digits(field: &str) -> bool {
    !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit())
}

fn parse_dlc(field: &str, radix: u32) -> Result<u8, MalformedKind> {
    parse_radix(field, radix, 2)
        .and_then(|v| u8::try_from(v).ok())
        .filter(|dlc| *dlc <= 8)
        .ok_or(MalformedKind::Dlc)
}

/// Parses an unsigned number consisting only of valid digits (no sign).
fn parse_radix(field: &str, radix: u32, max_digits: usize) -> Option<u64> {
    if field.is_empty() || field.len() > max_digits || !field.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    u64::from_str_radix(field, radix).ok()
}

fn parse_id(field: &str, radix: u32) -> Result<CanId, MalformedKind> {
    let (digits, extended) = match field.strip_suffix(['x', 'X']) {
        Some(digits) => (digits, true),
        None => (field, false),
    };
    let value = parse_radix(digits, radix, 10).ok_or(MalformedKind::Id)?;
    let value = u32::try_from(value).map_err(|_| MalformedKind::IdOutOfRange)?;
    let id = if extended {
        CanId::extended(value)
    } else {
        u16::try_from(value).ok().and_then(CanId::standard)
    };
    id.ok_or(MalformedKind::IdOutOfRange)
}

fn read_bytes<'a>(
    fields: &[&str],
    start: usize,
    len: usize,
    radix: u32,
    out: &'a mut [u8],
) -> Result<&'a [u8], MalformedKind> {
    let digits = if radix == 16 { 2 } else { 3 };
    for slot in 0..len {
        let field = fields.get(start + slot).ok_or(MalformedKind::MissingData)?;
        let value = parse_radix(field, radix, digits)
            .and_then(|v| u8::try_from(v).ok())
            .ok_or(MalformedKind::DataByte)?;
        *out.get_mut(slot).ok_or(MalformedKind::DataByte)? = value;
    }
    Ok(&out[..len])
}

/// Parses `seconds[.fraction]` into nanoseconds without floating point.
///
/// Digits beyond the ninth fractional digit are truncated.
fn parse_seconds_ns(field: &str) -> Option<u64> {
    let (whole, fraction) = field.split_once('.').unwrap_or((field, ""));
    if whole.is_empty() && fraction.is_empty() {
        return None;
    }
    if !whole.bytes().all(|b| b.is_ascii_digit()) || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let seconds = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().ok()?
    };
    let mut nanos = 0_u64;
    let mut digits = fraction.bytes().take(9);
    for _ in 0..9 {
        nanos = nanos * 10 + digits.next().map_or(0, |b| u64::from(b - b'0'));
    }
    seconds.checked_mul(1_000_000_000)?.checked_add(nanos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::ChannelId;

    #[allow(clippy::too_many_arguments)]
    fn event(
        sequence: u64,
        ticks: u64,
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
                ticks,
                ClockDomainId::new(0),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Imported,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value: CanFrame::new(id, flags, dlc, data).unwrap(),
        }
    }

    fn sample() -> Vec<Observed<CanFrame>> {
        let fd_data: Vec<u8> = (0..64).collect();
        vec![
            event(
                0,
                1_000_000,
                0,
                EventDirection::Rx,
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                2,
                &[0xab, 0xcd],
            ),
            event(
                1,
                2_000_000,
                1,
                EventDirection::Tx,
                CanId::extended(0x18ff_0001).unwrap(),
                CanFrameFlags::CLASSIC,
                8,
                &[0, 1, 2, 3, 4, 5, 6, 7],
            ),
            event(
                2,
                3_000_000,
                0,
                EventDirection::Rx,
                CanId::standard(0x7ff).unwrap(),
                CanFrameFlags {
                    remote: true,
                    ..CanFrameFlags::CLASSIC
                },
                4,
                &[],
            ),
            event(
                3,
                4_000_000,
                2,
                EventDirection::Tx,
                CanId::extended(0x1abc_def0).unwrap(),
                CanFrameFlags {
                    bit_rate_switch: true,
                    error_state_indicator: true,
                    ..CanFrameFlags::FD
                },
                15,
                &fd_data,
            ),
            event(
                4,
                5_000_000,
                0,
                EventDirection::Rx,
                CanId::standard(1).unwrap(),
                CanFrameFlags::FD,
                0,
                &[],
            ),
        ]
    }

    fn read_all(text: &str) -> (Vec<Observed<CanFrame>>, AscStats) {
        let mut reader = AscReader::new(text.as_bytes());
        let mut frames = Vec::new();
        while let Some(frame) = reader.next_frame().unwrap() {
            frames.push(frame);
        }
        (frames, reader.stats().clone())
    }

    fn start_of(date_line: &str) -> Option<i128> {
        let text = format!("{date_line}\nbase hex  timestamps absolute\n");
        let mut reader = AscReader::new(text.as_bytes());
        while reader.next_frame().unwrap().is_some() {}
        reader.start_naive_unix_ns()
    }

    #[test]
    fn date_line_gives_the_start_time_or_nothing() {
        let expect = crate::interchange::civil_to_unix_ns;
        assert_eq!(
            start_of("date Mon Dec 07 02:03:21.123 pm 2026"),
            expect(2026, 12, 7, 14, 3, 21, 123)
        );
        assert_eq!(
            start_of("date Mon Dec 07 12:00:00 am 2026"),
            expect(2026, 12, 7, 0, 0, 0, 0)
        );
        assert_eq!(
            start_of("date Mon Dec 07 12:00:00.5 pm 2026"),
            expect(2026, 12, 7, 12, 0, 0, 500)
        );
        assert_eq!(
            start_of("date Mon Dec 07 14:03:21.123 2026"),
            expect(2026, 12, 7, 14, 3, 21, 123)
        );
        // The writer's placeholder parses; plausibility is the caller's job.
        assert_eq!(start_of("date Thu Jan 01 12:00:00.000 am 1970"), Some(0));
        for bad in [
            "date",
            "date custom date",
            "date Mi Mrz 04 14:15:30.000 2024",
            "date Mon Dec 32 02:03:21 pm 2026",
            "date Mon Dec 07 13:03:21 pm 2026",
            "date Mon Dec 07 02:03 xm 2026",
        ] {
            assert_eq!(start_of(bad), None, "{bad}");
        }
        assert_eq!(start_of("base hex"), None);
    }

    #[test]
    fn hostile_date_lines_never_panic() {
        for bad in [
            "date Mon éé 07 02:03:21 pm 2026",
            "date Mon é 07 02:03:21 pm 2026",
            "date é\u{301}c 07 02:03:21 2026",
            "date Dеc 07 02:03:21 pm 2026",
            "date Dec",
            "date Dec 07",
            "date Dec 07 :",
            "date Dec 07 ::: 2026",
            "date Dec 07 02:03:21:00 2026",
            "date Dec 07 02:03:21.é 2026",
            "date Dec 07 02:03:99 pm 2026",
            "date Dec 07 02:03:21 pm 99999999999999999999",
            "date Dec -7 02:03:21 pm 2026",
            "date Dec 07 02:03:21 pm 2026 extra",
            "date \u{1F600}\u{1F600}\u{1F600} 07 02:03:21 2026",
            "date Dec 0x7 02:03:21 2026",
        ] {
            assert_eq!(start_of(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_the_first_date_line_before_any_frame_counts() {
        let text = "date Mon Dec 07 12:00:00 am 2026\ndate Mon Jan 01 12:00:00 am 2030\n\
                    base hex  timestamps absolute\n";
        let mut reader = AscReader::new(text.as_bytes());
        while reader.next_frame().unwrap().is_some() {}
        assert_eq!(
            reader.start_naive_unix_ns(),
            crate::interchange::civil_to_unix_ns(2026, 12, 7, 0, 0, 0, 0)
        );
        // A later unparsable first date is not replaced by a second one.
        assert_eq!(
            start_of("date nonsense\ndate Mon Dec 07 12:00:00 am 2026"),
            None
        );
    }

    #[test]
    fn write_then_read_is_identical() {
        let frames = sample();
        let mut writer = AscWriter::new(Vec::new(), &AscWriterOptions::default()).unwrap();
        for frame in &frames {
            writer.write_frame(frame).unwrap();
        }
        assert_eq!(writer.frames_written(), 5);
        let bytes = writer.finish().unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.contains("base hex  timestamps absolute"));
        assert!(text.contains("0.002000 2 18FF0001x Tx d 8 00 01 02 03 04 05 06 07"));
        assert!(text.contains("0.003000 1 7FF Rx r 4"));
        assert!(text.contains("0.004000 CANFD 3 Tx 1ABCDEF0x 1 1 F 64 00 01"));
        let (read, stats) = read_all(&text);
        assert_eq!(read, frames);
        assert_eq!(stats.skipped_lines, 0);
        assert_eq!(stats.frames, 5);
    }

    #[test]
    fn import_stamps_frames_as_imported_and_uncorrelated() {
        let (read, _) = read_all("0.001000 1 123 Rx d 1 AA\n");
        assert_eq!(read.len(), 1);
        let stamp = read[0].timestamp;
        assert_eq!(stamp.origin, TimestampOrigin::Imported);
        assert_eq!(stamp.quality, TimestampQuality::Uncorrelated);
    }

    #[test]
    fn first_frame_origin_rebases_time() {
        let mut frames = sample();
        for frame in &mut frames {
            frame.timestamp.ticks += 1_000_000_000;
        }
        let options = AscWriterOptions {
            origin: TimeOrigin::FirstFrame,
            date: Some("custom\ndate".into()),
        };
        let mut writer = AscWriter::new(Vec::new(), &options).unwrap();
        for frame in &frames {
            writer.write_frame(frame).unwrap();
        }
        let text = String::from_utf8(writer.finish().unwrap()).unwrap();
        assert!(text.starts_with("date custom date\n"));
        assert!(text.contains("\n0.000000 1 123 Rx d 2 AB CD\n"));
        assert!(text.contains("\n0.001000 2 18FF0001x"));
    }

    #[test]
    fn parses_hex_and_dec_base_fixtures() {
        let hex = "date x\nbase hex  timestamps absolute\n// comment\n\
                   Begin TriggerBlock Mon Jan 01 00:00:00.000 am 2024\n\
                   0.015 1 1A2 Rx d 3 0A 0b FF Length = 123 BitCount = 9\n\
                   End TriggerBlock\n";
        let (frames, stats) = read_all(hex);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].value.id().raw(), 0x1a2);
        assert_eq!(frames[0].value.data(), &[0x0a, 0x0b, 0xff]);
        assert_eq!(frames[0].timestamp.ticks, 15_000_000);
        assert_eq!(stats.skipped_lines, 0);

        let dec = "base dec  timestamps absolute\n\
                   1.5 2 419x Tx d 2 10 255\n\
                   2.0 CANFD 1 Rx 100 SomeName 0 1 9 12 1 2 3 4 5 6 7 8 9 10 11 12 0 0 0 0\n";
        let (frames, _) = read_all(dec);
        assert_eq!(frames[0].value.id(), CanId::extended(419).unwrap());
        assert_eq!(frames[0].value.data(), &[10, 255]);
        assert_eq!(frames[0].channel, ChannelId::new(1));
        assert_eq!(frames[0].direction, EventDirection::Tx);
        assert_eq!(frames[1].value.id(), CanId::standard(100).unwrap());
        assert_eq!(frames[1].value.dlc(), 9);
        assert!(frames[1].value.flags().error_state_indicator);
        assert!(!frames[1].value.flags().bit_rate_switch);
        assert_eq!(frames[1].value.data().len(), 12);
    }

    #[test]
    fn relative_timestamps_accumulate_including_skipped_lines() {
        let text = "base hex  timestamps relative\n\
                    0.100000 1 1 Rx d 0\n\
                    0.050000 1 ErrorFrame\n\
                    0.200000 1 2 Rx d 0\n";
        let (frames, stats) = read_all(text);
        assert_eq!(frames[0].timestamp.ticks, 100_000_000);
        assert_eq!(frames[1].timestamp.ticks, 350_000_000);
        assert_eq!(stats.skipped_lines, 1);
    }

    #[test]
    fn unknown_lines_are_counted_with_line_numbers() {
        let text = "garbage here\n0.1 1 ErrorFrame\n0.2 1 5 Rx d 0\n0.3 Statistic: D 1 R 0\n\n";
        let (frames, stats) = read_all(text);
        assert_eq!(frames.len(), 1);
        assert_eq!(stats.skipped_lines, 3);
        let lines: Vec<u64> = stats.diagnostics.iter().map(|d| d.line).collect();
        assert_eq!(lines, [1, 2, 4]);
        assert_eq!(stats.lines, 5);
    }

    #[test]
    fn classic_dlc_above_eight_is_skipped_not_fatal() {
        let text = "0.1 1 1 Rx d 9 1 2 3 4 5 6 7 8 9\n0.2 1 2 Rx r 15\n0.3 1 3 Rx d 0\n";
        let (frames, stats) = read_all(text);
        assert_eq!(frames.len(), 1);
        assert_eq!(stats.skipped_lines, 2);
        assert_eq!(
            stats.diagnostics[0].reason,
            "classic DLC 9..15 is not supported"
        );
    }

    #[test]
    fn diagnostics_are_bounded_but_counting_continues() {
        let text = "junk\n".repeat(10);
        let mut reader = AscReader::with_options(
            text.as_bytes(),
            AscReaderOptions {
                max_diagnostics: 3,
                ..AscReaderOptions::default()
            },
        );
        assert!(reader.next_frame().unwrap().is_none());
        assert_eq!(reader.stats().skipped_lines, 10);
        assert_eq!(reader.stats().diagnostics.len(), 3);
    }

    fn first_error(text: &str) -> AscError {
        let mut reader = AscReader::new(text.as_bytes());
        let error = loop {
            match reader.next_frame() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("expected an error"),
                Err(error) => break error,
            }
        };
        assert_eq!(reader.next_frame(), Ok(None), "reader stops after error");
        error
    }

    #[test]
    fn malformed_messages_report_line_and_kind() {
        let cases = [
            ("0.1 1 800 Rx d 0\n", MalformedKind::IdOutOfRange),
            ("0.1 1 20000000x Rx d 0\n", MalformedKind::IdOutOfRange),
            ("0.1 1 zz Rx d 0\n", MalformedKind::Id),
            ("0.1 0 1 Rx d 0\n", MalformedKind::Channel),
            ("0.1 1 1 Rx d 99\n", MalformedKind::Dlc),
            ("-0.1 1 1 Rx d 0\n", MalformedKind::Timestamp),
            (
                "99999999999999999999.5 1 1 Rx d 0\n",
                MalformedKind::Timestamp,
            ),
            ("-1 CANFD 1 Rx 1 0 0 0 0\n", MalformedKind::Timestamp),
            ("0.1 1 1 Rx d\n", MalformedKind::Dlc),
            ("0.1 1 1 Rx d 3 01 02\n", MalformedKind::MissingData),
            ("0.1 1 1 Rx d 1 GG\n", MalformedKind::DataByte),
            ("0.1 1 1 Rx d 1 100\n", MalformedKind::DataByte),
            ("0.1 CANFD 1 Rx 1 0 2 0 0\n", MalformedKind::FdFlag),
            ("0.1 CANFD 1 Rx 1 0 0 G 0\n", MalformedKind::Dlc),
            ("0.1 CANFD 1 Rx 1 0 0 10 0\n", MalformedKind::Dlc),
            ("0.1 CANFD 1 Rx 1 0 0 9 10\n", MalformedKind::Length),
            ("0.1 CANFD 1 Rx 1 0 0 8 7\n", MalformedKind::Length),
            ("0.1 CANFD 0 Rx 1 0 0 0 0\n", MalformedKind::Channel),
            ("base octal\n", MalformedKind::Header),
        ];
        for (text, kind) in cases {
            let input = format!("// header\n{text}");
            let error = first_error(&input);
            assert_eq!(
                error,
                AscError {
                    line: 2,
                    kind: AscErrorKind::Malformed(kind)
                },
                "{text}"
            );
        }
    }

    #[test]
    fn oversized_lines_fail_without_buffering_them() {
        let long = format!("0.1 1 1 Rx d 0 {}\n", "A ".repeat(4000));
        let error = first_error(&format!("junk\n{long}"));
        assert_eq!(error.line, 2);
        assert_eq!(error.kind, AscErrorKind::LineTooLong { limit: 4096 });
        // A final unterminated line is accepted when within the limit.
        let (frames, _) = read_all("0.1 1 1 Rx d 0");
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let inputs: [&[u8]; 6] = [
            b"\xff\xfe\x00\n0.1 \xc3\x28 1\n",
            b"99999999999999999999.5 1 1 Rx d 0\n",
            b"base hex timestamps relative\n18446744073.709551615 1 1 Rx d 0\n18446744073 1 1 Rx d 0\n",
            b".5 1 1 Rx d 0\n5. 1 1 Rx d 0\n..5 1 1 Rx d 0\n-1 1 1 Rx d 0\n",
            b"0.1 CANFD\n0.1\n0.1 CANFD 1 Rx\n",
            b"\r\n\r\n   \t\n",
        ];
        for input in inputs {
            let mut reader = AscReader::new(input);
            while let Ok(Some(_)) = reader.next_frame() {}
        }
    }

    #[test]
    fn seconds_parser_truncates_and_rejects() {
        assert_eq!(parse_seconds_ns("1.5"), Some(1_500_000_000));
        assert_eq!(parse_seconds_ns("0.0000000019"), Some(1));
        assert_eq!(parse_seconds_ns(".5"), Some(500_000_000));
        assert_eq!(parse_seconds_ns("7"), Some(7_000_000_000));
        assert_eq!(parse_seconds_ns("."), None);
        assert_eq!(parse_seconds_ns("-1"), None);
        assert_eq!(parse_seconds_ns("1e3"), None);
        assert_eq!(parse_seconds_ns("18446744074"), None);
    }
}
