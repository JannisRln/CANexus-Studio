//! Allocation-free inspection of captured Ethernet MAC frames.
//!
//! The caller owns the bytes and chooses whether an FCS is present. Parsing
//! never validates physical link size or copies the variable-length payload.

pub mod synthetic;

/// Maximum supported nesting of standard customer/service VLAN tags.
pub const MAX_VLAN_TAGS: usize = 2;

const MAC_HEADER_LEN: usize = 14;
const FCS_LEN: usize = 4;
const VLAN_TAG_LEN: usize = 4;
const TYPE_OFFSET: usize = 12;

/// Six-octet MAC address in capture byte order.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MacAddress([u8; 6]);

impl MacAddress {
    /// Returns the address bytes.
    #[must_use]
    pub const fn octets(self) -> [u8; 6] {
        self.0
    }

    /// Reports whether the group-address bit is set (including broadcast).
    #[must_use]
    pub const fn is_group(self) -> bool {
        self.0[0] & 1 != 0
    }

    /// Reports whether the locally administered bit is set.
    #[must_use]
    pub const fn is_locally_administered(self) -> bool {
        self.0[0] & 2 != 0
    }

    /// Reports whether every address octet is 0xff.
    #[must_use]
    pub fn is_broadcast(self) -> bool {
        self.0 == [0xff; 6]
    }
}

/// Interpretation of the innermost Ethernet type/length field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TypeOrLength {
    /// Ethernet II EtherType (0x0600 or higher).
    EtherType(u16),
    /// IEEE 802.3 declared client-data length (0 through 1500 bytes).
    Length(u16),
}

/// Explicit information supplied by the capture source about the FCS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FcsPresence {
    /// No FCS is included in the supplied bytes.
    Absent,
    /// The last four supplied bytes contain the captured FCS.
    Present,
}

/// Outcome of an optional CRC-32 verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FcsStatus {
    /// No FCS was supplied.
    NotCaptured,
    /// The captured FCS matches the preceding MAC bytes.
    Valid,
    /// The captured FCS does not match the preceding MAC bytes.
    Invalid,
}

/// A standard 802.1Q customer or 802.1ad service VLAN tag.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VlanTag {
    tpid: u16,
    tci: u16,
}

impl VlanTag {
    /// Returns the original tag protocol identifier (0x8100 or 0x88a8).
    #[must_use]
    pub const fn tpid(self) -> u16 {
        self.tpid
    }

    /// Returns the original tag control information, including reserved IDs.
    #[must_use]
    pub const fn tci(self) -> u16 {
        self.tci
    }

    /// Returns the three-bit priority code point.
    #[must_use]
    pub const fn priority(self) -> u8 {
        (self.tci >> 13) as u8
    }

    /// Reports whether the drop-eligible indicator is set.
    #[must_use]
    pub const fn drop_eligible(self) -> bool {
        self.tci & 0x1000 != 0
    }

    /// Returns the twelve-bit VLAN identifier without normalizing it.
    #[must_use]
    pub const fn vlan_id(self) -> u16 {
        self.tci & 0x0fff
    }
}

/// Structural failures of captured Ethernet frame inspection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EthernetFrameError {
    /// The caller declared an FCS, but fewer than four bytes were supplied.
    MissingFcs,
    /// The MAC header or a VLAN extension is incomplete.
    TruncatedHeader {
        /// Bytes required for the currently recognized header.
        required: usize,
        /// Available bytes, excluding any explicitly supplied FCS.
        available: usize,
    },
    /// A further recognized VLAN tag exceeds the supported nesting limit.
    TooManyVlanTags,
    /// Values 1501 through 1535 have no length/type interpretation here.
    ReservedTypeLength(u16),
    /// The 802.3 length exceeds the captured client-data area.
    TruncatedPayload {
        /// Length declared by the innermost length field.
        declared: u16,
        /// Available bytes after the header, excluding FCS.
        available: usize,
    },
}

/// Validated, borrowed link-layer view of captured MAC bytes.
///
/// Parsing is bounded by the fixed VLAN nesting limit and does not allocate.
/// The original capture bytes remain available, including padding and FCS.
/// Ethernet II does not describe client-data length; its payload therefore
/// includes any padding. The view does not enforce minimum wire size, MTU,
/// or original capture length, and does not infer a missing FCS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EthernetFrame<'a> {
    bytes: &'a [u8],
    kind: TypeOrLength,
    payload_start: usize,
    payload_end: usize,
    frame_end: usize,
}

impl<'a> EthernetFrame<'a> {
    /// Parses MAC addresses, standard VLAN tags and the final type/length.
    ///
    /// FCS presence must be supplied explicitly; CRC validation is separate.
    /// The input starts at the destination MAC, not the preamble.
    pub fn parse(bytes: &'a [u8], fcs: FcsPresence) -> Result<Self, EthernetFrameError> {
        let frame_end = match fcs {
            FcsPresence::Absent => bytes.len(),
            FcsPresence::Present => bytes
                .len()
                .checked_sub(FCS_LEN)
                .ok_or(EthernetFrameError::MissingFcs)?,
        };
        let data = &bytes[..frame_end];
        require_header(data, MAC_HEADER_LEN)?;

        let mut field_offset = TYPE_OFFSET;
        let mut field = read_u16(data, field_offset);
        let mut tags = 0;
        while matches!(field, 0x8100 | 0x88a8) {
            if tags == MAX_VLAN_TAGS {
                return Err(EthernetFrameError::TooManyVlanTags);
            }
            field_offset += VLAN_TAG_LEN;
            require_header(data, field_offset + 2)?;
            field = read_u16(data, field_offset);
            tags += 1;
        }

        let payload_start = field_offset + 2;
        let (kind, payload_end) = match field {
            0..=1500 => {
                let available = frame_end - payload_start;
                if usize::from(field) > available {
                    return Err(EthernetFrameError::TruncatedPayload {
                        declared: field,
                        available,
                    });
                }
                let payload_end = payload_start + usize::from(field);
                (TypeOrLength::Length(field), payload_end)
            }
            1501..=1535 => return Err(EthernetFrameError::ReservedTypeLength(field)),
            _ => (TypeOrLength::EtherType(field), frame_end),
        };

        Ok(Self {
            bytes,
            kind,
            payload_start,
            payload_end,
            frame_end,
        })
    }

    /// Returns the destination MAC address.
    #[must_use]
    pub fn destination(&self) -> MacAddress {
        let mut address = [0; 6];
        address.copy_from_slice(&self.bytes[..6]);
        MacAddress(address)
    }

    /// Returns the source MAC address.
    #[must_use]
    pub fn source(&self) -> MacAddress {
        let mut address = [0; 6];
        address.copy_from_slice(&self.bytes[6..12]);
        MacAddress(address)
    }

    /// Returns the inner type/length classification.
    #[must_use]
    pub const fn type_or_length(&self) -> TypeOrLength {
        self.kind
    }

    /// Iterates standard VLAN tags from outermost to innermost.
    ///
    /// The iterator is bounded, borrows the original bytes and allocates nothing.
    pub fn vlan_tags(&self) -> impl ExactSizeIterator<Item = VlanTag> + 'a {
        self.bytes[TYPE_OFFSET..self.payload_start - 2]
            .as_chunks::<VLAN_TAG_LEN>()
            .0
            .iter()
            .map(|tag| VlanTag {
                tpid: read_u16(tag, 0),
                tci: read_u16(tag, 2),
            })
    }

    /// Returns the full MAC header, including the final type/length field.
    #[must_use]
    pub fn header(&self) -> &'a [u8] {
        &self.bytes[..self.payload_start]
    }

    /// Returns client data, excluding known padding and explicit FCS.
    #[must_use]
    pub fn payload(&self) -> &'a [u8] {
        &self.bytes[self.payload_start..self.payload_end]
    }

    /// Returns trailing padding for 802.3, or None for Ethernet II.
    #[must_use]
    pub fn padding(&self) -> Option<&'a [u8]> {
        match self.kind {
            TypeOrLength::Length(_) => Some(&self.bytes[self.payload_end..self.frame_end]),
            TypeOrLength::EtherType(_) => None,
        }
    }

    /// Returns the original captured FCS octets, if explicitly present.
    #[must_use]
    pub fn fcs(&self) -> Option<&'a [u8]> {
        if self.frame_end == self.bytes.len() {
            None
        } else {
            Some(&self.bytes[self.frame_end..])
        }
    }

    /// Verifies the captured Ethernet CRC-32 (least significant octet first).
    ///
    /// This optional O(frame length) operation covers all MAC bytes before
    /// the FCS, including VLAN tags and padding. Parsing does not call it.
    #[must_use]
    pub fn verify_fcs(&self) -> FcsStatus {
        let Some(fcs) = self.fcs() else {
            return FcsStatus::NotCaptured;
        };
        let expected = u32::from_le_bytes([fcs[0], fcs[1], fcs[2], fcs[3]]);
        if ethernet_crc32(&self.bytes[..self.frame_end]) == expected {
            FcsStatus::Valid
        } else {
            FcsStatus::Invalid
        }
    }

    /// Returns all input bytes unchanged, including any explicitly supplied FCS.
    #[must_use]
    pub const fn raw_bytes(&self) -> &'a [u8] {
        self.bytes
    }
}

fn require_header(bytes: &[u8], required: usize) -> Result<(), EthernetFrameError> {
    if bytes.len() < required {
        Err(EthernetFrameError::TruncatedHeader {
            required,
            available: bytes.len(),
        })
    } else {
        Ok(())
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn ethernet_crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0xedb8_8320
            };
        }
    }
    !crc
}
