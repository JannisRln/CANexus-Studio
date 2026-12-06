//! Bounded wire parsing and boot-info command validation.
//!
//! VN1640A offsets and event tags are based on the MIT-licensed jcan
//! reference, revision 6c3a87f1c23b1ddb5b4d4b2acfd2d86f339a5eeb.
//! See the accompanying third-party notice. Unknown fields remain unknown.

use canexus_core::can::{
    payload_len_from_dlc, CanFormat, CanFrame, CanFrameError, CanFrameFlags, CanId,
};

/// Maximum reference event size, including its little-endian header.
pub const MAX_EVENT: usize = 4164;
pub const BOOT_INFO_SIZE: usize = 136;
pub const BOOT_INFO_COMMAND: u32 = 0x10041;
pub const RX_OK: u16 = 0x0400;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    InvalidSize,
    InvalidTag,
    Truncated,
    InvalidId,
    Frame(CanFrameError),
    UnverifiedEsi,
    Poisoned,
    WrongCommand,
    DeviceStatus(u32),
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}

fn le32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Read-only firmware boot-information request. No firmware data is included.
pub fn boot_info_request() -> [u8; BOOT_INFO_SIZE] {
    let mut data = [0; BOOT_INFO_SIZE];
    data[..4].copy_from_slice(&(BOOT_INFO_SIZE as u32).to_le_bytes());
    data[4..8].copy_from_slice(&BOOT_INFO_COMMAND.to_le_bytes());
    data
}

/// Validate the complete response envelope before interpreting its payload.
/// No undocumented boot-info fields are interpreted.
pub fn boot_info_response(data: &[u8]) -> Result<&[u8], WireError> {
    if data.len() < 16 || data.len() > BOOT_INFO_SIZE {
        return Err(WireError::InvalidSize);
    }
    if le32(data, 0) as usize != data.len() || !data.len().is_multiple_of(4) {
        return Err(WireError::InvalidSize);
    }
    if le32(data, 4) != BOOT_INFO_COMMAND {
        return Err(WireError::WrongCommand);
    }
    let status = le32(data, 12);
    if status != 0 {
        return Err(WireError::DeviceStatus(status));
    }
    Ok(&data[16..])
}

/// Decoded candidate RX frame, retaining all original control bits.
/// The reference does not establish hardware timestamp or ESI bit semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RxFrame {
    pub channel: u8,
    pub raw_control: u32,
    pub raw_identifier: u32,
    // Use this only to validate and retain confirmed wire fields.
    frame: CanFrame,
}

impl RxFrame {
    pub const fn id(&self) -> CanId {
        self.frame.id()
    }

    pub const fn format(&self) -> CanFormat {
        self.frame.flags().format
    }

    pub const fn dlc(&self) -> u8 {
        self.frame.dlc()
    }

    pub fn data(&self) -> &[u8] {
        self.frame.data()
    }

    pub const fn remote(&self) -> bool {
        self.frame.flags().remote
    }

    pub const fn brs(&self) -> bool {
        self.frame.flags().bit_rate_switch
    }

    /// Normalize only after the caller establishes ESI for FD observations.
    /// No timestamp is synthesized or assigned by this operation.
    pub fn to_core(&self, esi: Option<bool>) -> Result<CanFrame, WireError> {
        let error_state_indicator = match (self.format(), esi) {
            (CanFormat::Fd, None) => return Err(WireError::UnverifiedEsi),
            (_, Some(value)) => value,
            (CanFormat::Classic, None) => false,
        };
        CanFrame::new(
            self.id(),
            CanFrameFlags {
                error_state_indicator,
                ..self.frame.flags()
            },
            self.dlc(),
            self.data(),
        )
        .map_err(WireError::Frame)
    }
}

/// A record classification. The raw record is separately supplied to the
/// callback, including unknown events and the undecoded timestamp fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Event {
    Receive(RxFrame),
    Other { tag: u16, channel: Option<u8> },
}

fn checked_size(header: &[u8]) -> Result<usize, WireError> {
    let size = usize::from(le16(header, 0));
    if !(4..=MAX_EVENT).contains(&size) || !size.is_multiple_of(4) {
        return Err(WireError::InvalidSize);
    }
    if le16(header, 2) == 0 {
        return Err(WireError::InvalidTag);
    }
    Ok(size)
}

/// Parses one complete wire record, rejecting truncation and malformed IDs.
/// Status and TX acknowledgement records never become ordinary RX frames.
pub fn decode(record: &[u8]) -> Result<Event, WireError> {
    if record.len() < 4 {
        return Err(WireError::Truncated);
    }
    let size = checked_size(record)?;
    if size != record.len() {
        return Err(WireError::InvalidSize);
    }
    let tag = le16(record, 2);
    if tag != RX_OK {
        return Ok(Event::Other {
            tag,
            channel: record.get(13).copied(),
        });
    }
    if record.len() < 0x30 {
        return Err(WireError::Truncated);
    }

    let channel = record[13];
    let raw_control = le32(record, 0x20);
    let raw_identifier = le32(record, 0x24);
    let extended = raw_identifier & (1 << 29) != 0;
    let numeric_id = raw_identifier & 0x1fff_ffff;
    let id = if extended {
        CanId::extended(numeric_id)
    } else {
        u16::try_from(numeric_id).ok().and_then(CanId::standard)
    }
    .ok_or(WireError::InvalidId)?;
    let format = if raw_control & (1 << 29) != 0 {
        CanFormat::Fd
    } else {
        CanFormat::Classic
    };
    let flags = CanFrameFlags {
        format,
        bit_rate_switch: raw_control & (1 << 30) != 0,
        error_state_indicator: false,
        remote: raw_control & (1 << 4) != 0,
    };
    let dlc = (raw_control & 0xf) as u8;
    let wire_len =
        payload_len_from_dlc(format, dlc).ok_or(WireError::Frame(CanFrameError::InvalidDlc))?;
    let length = if flags.remote {
        0
    } else {
        usize::from(wire_len)
    };
    let payload = record
        .get(0x30..0x30 + length)
        .ok_or(WireError::Truncated)?;
    let frame = CanFrame::new(id, flags, dlc, payload).map_err(WireError::Frame)?;
    Ok(Event::Receive(RxFrame {
        channel,
        raw_control,
        raw_identifier,
        frame,
    }))
}

/// Allocation-free stream decoder for arbitrary USB transfer fragmentation.
/// Malformed record boundaries poison the stream until the caller explicitly
/// starts a new decoder; silently guessing alignment could fabricate frames.
pub struct Decoder {
    buffer: [u8; MAX_EVENT],
    used: usize,
    expected: usize,
    poisoned: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            buffer: [0; MAX_EVENT],
            used: 0,
            expected: 4,
            poisoned: false,
        }
    }
}

impl Decoder {
    /// Emits all complete records in input order without allocating or queuing.
    /// The raw slice is valid only during the callback.
    pub fn feed(
        &mut self,
        mut bytes: &[u8],
        mut emit: impl FnMut(Event, &[u8]),
    ) -> Result<(), WireError> {
        if self.poisoned {
            return Err(WireError::Poisoned);
        }
        while !bytes.is_empty() {
            let count = (self.expected - self.used).min(bytes.len());
            self.buffer[self.used..self.used + count].copy_from_slice(&bytes[..count]);
            self.used += count;
            bytes = &bytes[count..];
            if self.used < self.expected {
                continue;
            }
            if self.expected == 4 {
                match checked_size(&self.buffer[..4]) {
                    Ok(size) => self.expected = size,
                    Err(error) => {
                        self.poisoned = true;
                        return Err(error);
                    }
                }
            }
            if self.used == self.expected {
                let record = &self.buffer[..self.used];
                match decode(record) {
                    Ok(event) => emit(event, record),
                    Err(error) => {
                        self.poisoned = true;
                        return Err(error);
                    }
                }
                self.used = 0;
                self.expected = 4;
            }
        }
        Ok(())
    }

    /// Checks that a recorded stream ended at a complete record boundary.
    pub fn finish(&self) -> Result<(), WireError> {
        if self.poisoned {
            Err(WireError::Poisoned)
        } else if self.used != 0 {
            Err(WireError::Truncated)
        } else {
            Ok(())
        }
    }
}
