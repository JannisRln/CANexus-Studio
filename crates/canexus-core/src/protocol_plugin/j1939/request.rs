//! Request for a parameter group (PGN 59904, 0xEA00).
//!
//! This module only builds and classifies the frame. It grants no permission
//! to transmit and does not claim an address.

use super::{Header, Pgn, ADDRESS_CLAIM, DM1, DM2, REQUEST};
use crate::can::{CanFrame, CanFrameFlags, CanId};

/// Destination address that every ECU listens to.
pub const GLOBAL_ADDRESS: u8 = 0xff;
/// Source address of an ECU without an address of its own.
pub const NULL_ADDRESS: u8 = 0xfe;
/// Priority that J1939 recommends for a request.
pub const DEFAULT_PRIORITY: u8 = 6;

const DM3: u32 = 0xfecc;
const DM11: u32 = 0xfed3;
const DM22: u32 = 0xc300;

/// What an ECU does when a parameter group is requested from it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestEffect {
    /// J1939 defines that the ECU only sends the group.
    ReadOnly,
    /// J1939 defines that the ECU clears diagnostic information.
    ClearsFaults,
    /// Nothing is known, for example for a proprietary group.
    Unknown,
}

impl Pgn {
    /// Effect of requesting this group. Only groups known to be harmless are
    /// [`ReadOnly`](RequestEffect::ReadOnly); everything else is not assumed
    /// to be.
    #[must_use]
    pub const fn request_effect(self) -> RequestEffect {
        match self.raw() {
            DM3 | DM11 | DM22 => RequestEffect::ClearsFaults,
            ADDRESS_CLAIM | DM1 | DM2 => RequestEffect::ReadOnly,
            raw => {
                let mut index = 0;
                while index < READ_ONLY.len() {
                    if READ_ONLY[index] == raw {
                        return RequestEffect::ReadOnly;
                    }
                    index += 1;
                }
                RequestEffect::Unknown
            }
        }
    }

    /// Groups that may be requested repeatedly, most common first.
    pub fn read_only_groups() -> impl Iterator<Item = Self> {
        [ADDRESS_CLAIM, DM1, DM2]
            .into_iter()
            .chain(READ_ONLY)
            .filter_map(Self::new)
    }
}

/// Identification and operating data that J1939 defines as plain information.
const READ_ONLY: [u32; 11] = [
    0xfeec, // Vehicle identification
    0xfeeb, // Component identification
    0xfeda, // Software identification
    0xfdc5, // ECU identification
    0xfece, // DM5
    0xfecf, // DM6
    0xfed4, // DM12
    0xfee5, // Engine hours
    0xfee9, // Fuel consumption
    0xfee0, // Vehicle distance
    0xfee6, // Time and date
];

/// Why a request cannot be encoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestError {
    /// Priorities are 0 to 7.
    Priority(u8),
    /// The address cannot send this request. The null address may only ask
    /// for address claims.
    Source(u8),
    /// No ECU can have this address, or it is the source address.
    Destination(u8),
}

/// One request with everything its frame contains.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Request {
    /// The group the ECU is asked to send.
    pub pgn: Pgn,
    pub source: u8,
    /// Address of one ECU or [`GLOBAL_ADDRESS`].
    pub destination: u8,
    pub priority: u8,
}

impl Request {
    /// Reads the addresses and the priority from the identifier of a request.
    /// `None` if the identifier is not that of a valid request.
    #[must_use]
    pub fn from_id(id: CanId, pgn: Pgn) -> Option<Self> {
        let header = Header::decode(id).filter(|header| header.pgn.raw() == REQUEST)?;
        let request = Self {
            pgn,
            source: header.source,
            destination: header.destination?,
            priority: header.priority,
        };
        request.validate().is_ok().then_some(request)
    }

    pub fn validate(&self) -> Result<(), RequestError> {
        if self.priority > 7 {
            return Err(RequestError::Priority(self.priority));
        }
        let null_allowed = self.pgn.raw() == ADDRESS_CLAIM;
        if self.source == GLOBAL_ADDRESS || (self.source == NULL_ADDRESS && !null_allowed) {
            return Err(RequestError::Source(self.source));
        }
        if self.destination == NULL_ADDRESS || self.destination == self.source {
            return Err(RequestError::Destination(self.destination));
        }
        Ok(())
    }

    pub fn id(&self) -> Result<CanId, RequestError> {
        self.validate()?;
        let header = Header {
            priority: self.priority,
            pgn: Pgn(REQUEST),
            source: self.source,
            destination: Some(self.destination),
        };
        header.encode().ok_or(RequestError::Priority(self.priority))
    }

    /// The requested group, least significant byte first.
    #[must_use]
    pub const fn payload(&self) -> [u8; 3] {
        let [low, middle, high, _] = self.pgn.raw().to_le_bytes();
        [low, middle, high]
    }

    /// The Classic CAN frame. Building it does not authorize sending it.
    pub fn frame(&self) -> Result<CanFrame, RequestError> {
        let payload = self.payload();
        Ok(
            CanFrame::new(self.id()?, CanFrameFlags::CLASSIC, 3, &payload)
                .expect("three bytes fit a classic frame"),
        )
    }
}
