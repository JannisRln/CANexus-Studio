//! Compiled, passive CANopen CC PDO decoding.
//!
//! A PDO has no self-describing payload. Apply only an explicitly configured
//! route and mapping revision, never infer a device schema from CAN-ID alone.

use super::{
    dictionary::{Address, DataType, Dictionary, Entry, Value, ValueError},
    Evidence, NodeId,
};
use crate::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, Observed},
    SourceId,
};
use std::time::Duration;

/// PDO direction from the configured device's perspective, not adapter RX/TX.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    /// Device produces the PDO.
    Transmit,
    /// Device consumes the PDO.
    Receive,
}

/// PDO ordinal within its direction, 1 through 512.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Number(u16);

impl Number {
    /// Validates a PDO ordinal.
    #[must_use]
    pub const fn new(raw: u16) -> Option<Self> {
        match raw {
            1..=512 => Some(Self(raw)),
            _ => None,
        }
    }

    /// Returns the ordinal.
    #[must_use]
    pub const fn get(self) -> u16 {
        self.0
    }

    /// Returns the Object Dictionary index of the mapping parameter.
    #[must_use]
    pub const fn mapping_index(self, kind: Kind) -> u16 {
        let base = match kind {
            Kind::Transmit => 0x1a00,
            Kind::Receive => 0x1600,
        };
        base + self.0 - 1
    }
}

/// Explicit binding of a PDO definition to an observed CAN channel and device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Route {
    /// Source identity.
    pub source: SourceId,
    /// Logical channel.
    pub channel: ChannelId,
    /// Configured device, producer or consumer depending on kind.
    pub node: NodeId,
    /// PDO direction.
    pub kind: Kind,
    /// PDO ordinal.
    pub number: Number,
    /// Exact configured standard or extended arbitration identifier.
    pub id: CanId,
    /// Whether this route is enabled for passive decoding.
    pub enabled: bool,
}

impl Route {
    /// Creates a route using the predefined connection set for PDOs 1 to 4.
    ///
    /// Other ordinals require an explicitly configured identifier.
    #[must_use]
    pub fn predefined(
        source: SourceId,
        channel: ChannelId,
        node: NodeId,
        kind: Kind,
        number: Number,
    ) -> Option<Self> {
        if number.get() > 4 {
            return None;
        }
        let base = match kind {
            Kind::Transmit => 0x180,
            Kind::Receive => 0x200,
        };
        let raw = base + (number.get() - 1) * 0x100 + u16::from(node.get());
        Some(Self {
            source,
            channel,
            node,
            kind,
            number,
            id: CanId::standard(raw)?,
            enabled: true,
        })
    }
}

/// Interpreted 32-bit mapping descriptor, in Object Dictionary order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Descriptor {
    /// Index and subindex of mapped entry or dummy type.
    pub address: Address,
    /// Mapped bit length.
    pub bits: u8,
}

impl Descriptor {
    /// Interprets an OD mapping word; validation occurs during compilation.
    #[must_use]
    pub const fn from_word(word: u32) -> Self {
        Self {
            address: Address::new((word >> 16) as u16, (word >> 8) as u8),
            bits: word as u8,
        }
    }
}

/// A compiled PDO field, including dummy slots that do not yield values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Field {
    /// Original mapping descriptor.
    pub descriptor: Descriptor,
    /// Start byte within the payload.
    pub offset: u8,
    /// Metadata for a real entry; None for a supported dummy.
    pub entry: Option<Entry>,
}

/// Compile-time validation of explicitly supplied mapping metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MappingError {
    /// No active mapping entries.
    Empty,
    /// Byte-aligned CAN CC cannot accommodate more than eight entries.
    TooManyEntries,
    /// Zero, over-64-bit or non-byte-aligned mapping.
    InvalidBitLength(u8),
    /// Total mapped length exceeds eight bytes.
    PayloadTooLarge(u8),
    /// Mapping references an unknown OD address.
    UnknownObject(Address),
    /// Object is not eligible for this PDO direction.
    NotMappable(Address),
    /// Declared field length does not equal the complete scalar width.
    SizeMismatch(Address),
    /// Dummy mapping is not supported for this direction/type/subindex.
    UnsupportedDummy(Address),
}

/// Decode failure for an otherwise matching frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeError {
    /// Actual DLC differs from the configured PDO size.
    Length {
        /// Required byte count.
        expected: u8,
        /// Observed byte count.
        actual: u8,
    },
    /// Invalid scalar encoding in the specified mapping slot (one-based).
    Value {
        /// Mapping slot.
        slot: u8,
        /// Scalar error.
        error: ValueError,
    },
}

/// Decoded scalar associated with a precise mapping slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sample {
    /// One-based mapping slot, including preceding dummy slots.
    pub slot: u8,
    /// Exact entry metadata.
    pub entry: Entry,
    /// Decoded value, retaining raw floating-point bits.
    pub value: Value,
}

/// A complete decoded PDO, with original capture provenance.
///
/// This is a frame observation, not confirmation of a consumer's applied state.
pub struct Decoded {
    /// Configured route.
    pub route: Route,
    /// Caller-supplied mapping revision.
    pub revision: u64,
    /// Original frame identity, direction, timestamp and caller timeline.
    pub evidence: Evidence<()>,
    samples: [Option<Sample>; 8],
}

impl Decoded {
    /// Iterates real values in mapping order, skipping dummy fields.
    pub fn samples(&self) -> impl Iterator<Item = &Sample> {
        self.samples.iter().flatten()
    }
}

/// Validated, immutable mapping; no lookup or allocation in the frame path.
pub struct Mapping {
    route: Route,
    revision: u64,
    len: u8,
    fields: [Option<Field>; 8],
}

impl Mapping {
    /// Compiles byte-aligned complete scalar mappings from OD mapping words.
    ///
    /// Use only active entries (the count at mapping subindex zero). Dummy
    /// types 0x0001 through 0x0007, subindex zero, are supported for RPDOs.
    /// Bit-level/partial-object mapping and other dummy types are not inferred.
    pub fn compile(
        route: Route,
        revision: u64,
        dictionary: &Dictionary,
        words: &[u32],
    ) -> Result<Self, MappingError> {
        if words.is_empty() {
            return Err(MappingError::Empty);
        }
        if words.len() > 8 {
            return Err(MappingError::TooManyEntries);
        }
        let mut fields = [None; 8];
        let mut len = 0;
        for (index, word) in words.iter().enumerate() {
            let descriptor = Descriptor::from_word(*word);
            let slot = (index + 1) as u8;
            if descriptor.bits == 0 || descriptor.bits > 64 || !descriptor.bits.is_multiple_of(8) {
                return Err(MappingError::InvalidBitLength(slot));
            }
            let bytes = descriptor.bits / 8;
            if len + bytes > 8 {
                return Err(MappingError::PayloadTooLarge(slot));
            }
            let address = descriptor.address;
            let (entry, data_type) = if address.index < 0x1000 {
                if route.kind != Kind::Receive
                    || address.subindex != 0
                    || !(1..=7).contains(&address.index)
                {
                    return Err(MappingError::UnsupportedDummy(address));
                }
                let data_type = DataType::from_code(address.index)
                    .ok_or(MappingError::UnsupportedDummy(address))?;
                (None, data_type)
            } else {
                let entry = *dictionary
                    .get(address)
                    .ok_or(MappingError::UnknownObject(address))?;
                let eligible = match route.kind {
                    Kind::Transmit => entry.pdo.transmit(),
                    Kind::Receive => entry.pdo.receive(),
                };
                if !eligible {
                    return Err(MappingError::NotMappable(address));
                }
                (Some(entry), entry.data_type)
            };
            if bytes != data_type.bytes() {
                return Err(MappingError::SizeMismatch(address));
            }
            fields[index] = Some(Field {
                descriptor,
                offset: len,
                entry,
            });
            len += bytes;
        }
        Ok(Self {
            route,
            revision,
            len,
            fields,
        })
    }

    /// Route to which this mapping is bound.
    #[must_use]
    pub const fn route(&self) -> Route {
        self.route
    }

    /// Mapping revision used for provenance.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Exact expected payload size.
    #[must_use]
    pub const fn payload_len(&self) -> u8 {
        self.len
    }

    /// Iterates all configured fields including dummy fields, in wire order.
    pub fn fields(&self) -> impl Iterator<Item = &Field> {
        self.fields.iter().flatten()
    }

    /// Decodes a matching Classic CAN data frame without allocation.
    ///
    /// Foreign source/channel/ID, disabled routes, CAN FD and RTR are ignored.
    /// The entire PDO must be valid; no partial sample list is published.
    /// A frame may match several independently configured consumer routes.
    pub fn decode(
        &self,
        observation: &Observed<CanFrame>,
        at: Duration,
    ) -> Result<Option<Decoded>, DecodeError> {
        let frame = &observation.value;
        if !self.route.enabled
            || observation.id.source != self.route.source
            || observation.channel != self.route.channel
            || frame.id() != self.route.id
            || frame.flags().format != CanFormat::Classic
            || frame.flags().remote
        {
            return Ok(None);
        }
        if frame.data_len() != self.len {
            return Err(DecodeError::Length {
                expected: self.len,
                actual: frame.data_len(),
            });
        }
        let mut samples = [None; 8];
        for (index, field) in self.fields().enumerate() {
            let Some(entry) = field.entry else {
                continue;
            };
            let slot = (index + 1) as u8;
            let start = usize::from(field.offset);
            let end = start + usize::from(entry.data_type.bytes());
            let value = entry
                .data_type
                .decode(&frame.data()[start..end])
                .map_err(|error| DecodeError::Value { slot, error })?;
            samples[index] = Some(Sample { slot, entry, value });
        }
        Ok(Some(Decoded {
            route: self.route,
            revision: self.revision,
            evidence: Evidence::new(observation, at, ()),
            samples,
        }))
    }
}
