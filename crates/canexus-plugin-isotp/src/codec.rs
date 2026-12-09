//! Borrowed ISO-TP PCI decoding for validated CAN/CAN FD frames.

use canexus_core::can::CanFrame;

/// PCI placement for an already selected CAN identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Addressing {
    /// The PCI begins at the first data byte.
    Normal,
    /// The PCI follows an explicitly configured address byte.
    Prefix(u8),
}

/// Flow status as encoded in a flow control frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowStatus {
    ContinueToSend,
    Wait,
    Overflow,
}

/// Separation-time encoding, including reserved values for passive inspection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SeparationTime {
    Milliseconds(u8),
    Microseconds(u16),
    Reserved(u8),
}

impl SeparationTime {
    /// Decodes the wire value without inventing timing for reserved encodings.
    #[must_use]
    pub const fn from_wire(value: u8) -> Self {
        match value {
            0..=0x7f => Self::Milliseconds(value),
            0xf1..=0xf9 => Self::Microseconds((value as u16 - 0xf0) * 100),
            _ => Self::Reserved(value),
        }
    }
}

/// Observed flow control parameters, not authorization to send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FlowControl {
    pub status: FlowStatus,
    /// Zero means no subsequent block-size limit.
    pub block_size: u8,
    pub separation_time: SeparationTime,
}

/// Borrowed protocol data. No payload allocation or copying occurs in decoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pci<'a> {
    /// Exact application payload, excluding trailing padding.
    Single(&'a [u8]),
    /// Complete message length and initial application bytes.
    First {
        total_len: u32,
        data: &'a [u8],
    },
    /// Four-bit sequence number and remaining wire bytes, possibly padded.
    Consecutive {
        sequence: u8,
        data: &'a [u8],
    },
    FlowControl(FlowControl),
}

/// Structural decoding errors.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    RemoteFrame,
    AddressMismatch,
    Truncated,
    InvalidPci(u8),
    InvalidSingleLength,
    InvalidFirstLength,
    InvalidFlowStatus(u8),
}

/// Decodes a data frame with explicit addressing.
///
/// CAN FD frames longer than eight bytes require the escaped single-frame
/// length. A first frame must describe a message that cannot fit in a single
/// frame of the observed wire length. Padding content is not validated.
pub fn decode(frame: &CanFrame, addressing: Addressing) -> Result<Pci<'_>, ParseError> {
    if frame.flags().remote {
        return Err(ParseError::RemoteFrame);
    }
    let wire = frame.data();
    let bytes = match addressing {
        Addressing::Normal => wire,
        Addressing::Prefix(expected) => {
            let (&actual, rest) = wire.split_first().ok_or(ParseError::Truncated)?;
            if actual != expected {
                return Err(ParseError::AddressMismatch);
            }
            rest
        }
    };
    let (&header, rest) = bytes.split_first().ok_or(ParseError::Truncated)?;
    let nibble = header & 0x0f;
    match header >> 4 {
        0 => {
            let (length, data) = if wire.len() > 8 {
                if nibble != 0 {
                    return Err(ParseError::InvalidSingleLength);
                }
                let (&length, data) = rest.split_first().ok_or(ParseError::Truncated)?;
                (usize::from(length), data)
            } else {
                (usize::from(nibble), rest)
            };
            if length == 0 {
                return Err(ParseError::InvalidSingleLength);
            }
            let data = data.get(..length).ok_or(ParseError::InvalidSingleLength)?;
            Ok(Pci::Single(data))
        }
        1 => {
            if wire.len() < 8 {
                return Err(ParseError::InvalidFirstLength);
            }
            let (&low, data) = rest.split_first().ok_or(ParseError::Truncated)?;
            let length = (u32::from(nibble) << 8) | u32::from(low);
            let (total_len, data) = if length == 0 {
                let [a, b, c, d, data @ ..] = data else {
                    return Err(ParseError::Truncated);
                };
                let length = u32::from_be_bytes([*a, *b, *c, *d]);
                if length <= 4095 {
                    return Err(ParseError::InvalidFirstLength);
                }
                (length, data)
            } else {
                (length, data)
            };
            let single_header_len = if wire.len() > 8 { 2 } else { 1 };
            let single_capacity = bytes.len() - single_header_len;
            if total_len <= single_capacity as u32 || data.is_empty() {
                return Err(ParseError::InvalidFirstLength);
            }
            Ok(Pci::First { total_len, data })
        }
        2 => {
            if rest.is_empty() {
                return Err(ParseError::Truncated);
            }
            Ok(Pci::Consecutive {
                sequence: nibble,
                data: rest,
            })
        }
        3 => {
            let [block_size, separation, ..] = rest else {
                return Err(ParseError::Truncated);
            };
            let status = match nibble {
                0 => FlowStatus::ContinueToSend,
                1 => FlowStatus::Wait,
                2 => FlowStatus::Overflow,
                value => return Err(ParseError::InvalidFlowStatus(value)),
            };
            Ok(Pci::FlowControl(FlowControl {
                status,
                block_size: *block_size,
                separation_time: SeparationTime::from_wire(*separation),
            }))
        }
        value => Err(ParseError::InvalidPci(value)),
    }
}
