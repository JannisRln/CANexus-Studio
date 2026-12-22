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
    /// Containing start byte within the payload.
    pub offset: u8,
    /// Exact least-significant-bit-first position within the payload.
    pub bit_offset: u8,
    /// Metadata for a real entry; None for a supported dummy.
    pub entry: Option<Entry>,
}

/// Compile-time validation of explicitly supplied mapping metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MappingError {
    /// No active mapping entries.
    Empty,
    /// More entries than the configured granularity permits in 64 bits.
    TooManyEntries,
    /// Granularity must be between one and 64 bits.
    InvalidGranularity,
    /// Mapping storage reservation failed.
    AllocationFailed,
    /// Zero, over-64-bit or incompatible with configured granularity.
    InvalidBitLength(u8),
    /// Total mapped length exceeds eight bytes.
    PayloadTooLarge(u8),
    /// Mapping references an unknown OD address.
    UnknownObject(Address),
    /// Object is not eligible for this PDO direction.
    NotMappable(Address),
    /// Declared field length does not equal the complete scalar width or one-bit BOOLEAN.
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

fn extract(payload: u64, field: &Field) -> u64 {
    let mask = u64::MAX >> (64 - u32::from(field.descriptor.bits));
    (payload >> field.bit_offset) & mask
}

fn sample(payload: u64, slot: u8, field: &Field) -> Option<Sample> {
    let entry = field.entry?;
    let raw = extract(payload, field);
    let value = match entry.data_type {
        DataType::Boolean => Value::Boolean(raw != 0),
        DataType::Signed(width) => {
            let shift = 64 - width.bits();
            Value::Signed(((raw << shift) as i64) >> shift)
        }
        DataType::Unsigned(_) => Value::Unsigned(raw),
        DataType::Real32 => Value::Real32Bits(raw as u32),
        DataType::Real64 => Value::Real64Bits(raw),
    };
    Some(Sample { slot, entry, value })
}

/// A complete decoded PDO, with original capture provenance.
///
/// This is a frame observation, not confirmation of a consumer's applied state.
/// The small view borrows the compiled fields and owns the eight-byte payload.
/// Every scalar is validated before publication; iteration materializes only
/// requested samples without allocating or initializing a 64-sample array.
pub struct Decoded<'a> {
    /// Configured route.
    pub route: Route,
    /// Caller-supplied mapping revision.
    pub revision: u64,
    /// Original frame identity, direction, timestamp and caller timeline.
    pub evidence: Evidence<()>,
    payload: u64,
    fields: &'a [Field],
}

impl Decoded<'_> {
    /// Iterates real values in mapping order, skipping dummy fields.
    pub fn samples(&self) -> impl Iterator<Item = Sample> + '_ {
        samples(self.payload, self.fields)
    }
}

fn samples(payload: u64, fields: &[Field]) -> impl Iterator<Item = Sample> + '_ {
    fields
        .iter()
        .enumerate()
        .filter_map(move |(index, field)| sample(payload, (index + 1) as u8, field))
}

/// Pure encoding failure. No frame has been sent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    /// Exactly one value per real mapping field is required.
    Count {
        /// Expected real value count.
        expected: usize,
        /// Actual supplied count.
        actual: usize,
    },
    /// A value does not fit its mapping slot.
    Value {
        /// One-based mapping slot, including dummy slots.
        slot: u8,
        /// Scalar error.
        error: ValueError,
    },
}

/// Encoded fixed-capacity PDO payload, not a transmission request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Encoded {
    bytes: [u8; 8],
    len: u8,
}

impl Encoded {
    /// Exact Classic CAN payload bytes, with zero dummy and tail padding.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

/// Validated, immutable mapping; no lookup or allocation in the frame path.
pub struct Mapping {
    route: Route,
    revision: u64,
    bits: u8,
    fields: Vec<Field>,
}

impl Mapping {
    /// Compiles complete byte-aligned scalar mappings (granularity eight).
    ///
    /// Use only active entries (the count at mapping subindex zero).
    pub fn compile(
        route: Route,
        revision: u64,
        dictionary: &Dictionary,
        words: &[u32],
    ) -> Result<Self, MappingError> {
        Self::compile_with_granularity(route, revision, dictionary, words, 8)
    }

    /// Compiles explicit mappings with the device's declared bit granularity.
    ///
    /// Full scalar widths and one-bit BOOLEAN are supported, including
    /// non-byte-aligned starts. Shortened integer/float mappings are rejected.
    /// RPDO dummy types 0x0001 through 0x0007, subindex zero, consume bits
    /// without producing a value. The total must fit a Classic CAN payload.
    pub fn compile_with_granularity(
        route: Route,
        revision: u64,
        dictionary: &Dictionary,
        words: &[u32],
        granularity: u8,
    ) -> Result<Self, MappingError> {
        if !(1..=64).contains(&granularity) {
            return Err(MappingError::InvalidGranularity);
        }
        if words.is_empty() {
            return Err(MappingError::Empty);
        }
        if words.len() > usize::from(64 / granularity) {
            return Err(MappingError::TooManyEntries);
        }
        let mut fields = Vec::new();
        fields
            .try_reserve_exact(words.len())
            .map_err(|_| MappingError::AllocationFailed)?;
        let mut bits = 0;
        for (index, word) in words.iter().enumerate() {
            let descriptor = Descriptor::from_word(*word);
            let slot = (index + 1) as u8;
            if descriptor.bits == 0
                || descriptor.bits > 64
                || !descriptor.bits.is_multiple_of(granularity)
            {
                return Err(MappingError::InvalidBitLength(slot));
            }
            if bits + descriptor.bits > 64 {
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
            let full = descriptor.bits == data_type.bytes() * 8;
            let bit_boolean = data_type == DataType::Boolean && descriptor.bits == 1;
            if !full && !bit_boolean {
                return Err(MappingError::SizeMismatch(address));
            }
            fields.push(Field {
                descriptor,
                offset: bits / 8,
                bit_offset: bits,
                entry,
            });
            bits += descriptor.bits;
        }
        Ok(Self {
            route,
            revision,
            bits,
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

    /// Exact mapped bit count, excluding tail padding.
    #[must_use]
    pub const fn payload_bits(&self) -> u8 {
        self.bits
    }

    /// Exact expected Classic CAN payload size, rounded up to whole bytes.
    #[must_use]
    pub const fn payload_len(&self) -> u8 {
        self.bits.div_ceil(8)
    }

    /// Iterates all configured fields including dummy fields, in wire order.
    pub fn fields(&self) -> impl Iterator<Item = &Field> {
        self.fields.iter()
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
    ) -> Result<Option<Decoded<'_>>, DecodeError> {
        if observation.id.source != self.route.source || observation.channel != self.route.channel {
            return Ok(None);
        }
        Ok(self.payload(&observation.value)?.map(|payload| Decoded {
            route: self.route,
            revision: self.revision,
            evidence: Evidence::new(observation, at, ()),
            payload,
            fields: &self.fields,
        }))
    }

    /// Decodes the values of a frame whose source and channel the caller has
    /// already matched. The rules of [`decode`](Self::decode) apply otherwise.
    pub fn decode_frame(
        &self,
        frame: &CanFrame,
    ) -> Result<Option<impl Iterator<Item = Sample> + '_>, DecodeError> {
        Ok(self
            .payload(frame)?
            .map(|payload| samples(payload, &self.fields)))
    }

    /// The validated payload of a matching frame.
    fn payload(&self, frame: &CanFrame) -> Result<Option<u64>, DecodeError> {
        if !self.route.enabled
            || frame.id() != self.route.id
            || frame.flags().format != CanFormat::Classic
            || frame.flags().remote
        {
            return Ok(None);
        }
        if frame.data_len() != self.payload_len() {
            return Err(DecodeError::Length {
                expected: self.payload_len(),
                actual: frame.data_len(),
            });
        }
        let mut bytes = [0; 8];
        bytes[..usize::from(frame.data_len())].copy_from_slice(frame.data());
        let payload = u64::from_le_bytes(bytes);
        for (index, field) in self.fields().enumerate() {
            // Complete scalar integers and IEEE-754 values accept every bit
            // pattern. Only full-byte BOOLEAN has invalid encodings.
            if field
                .entry
                .is_some_and(|entry| entry.data_type == DataType::Boolean)
            {
                let raw = extract(payload, field);
                if raw > 1 {
                    return Err(DecodeError::Value {
                        slot: (index + 1) as u8,
                        error: ValueError::InvalidBoolean(raw as u8),
                    });
                }
            }
        }
        Ok(Some(payload))
    }

    /// Encodes exactly one value for every real slot, in mapping order.
    ///
    /// Dummy bits and unused high bits are zero-filled. This is pure payload
    /// encoding; actual PDO transmission requires the owning TX service.
    pub fn encode(&self, values: &[Value]) -> Result<Encoded, EncodeError> {
        let expected = self
            .fields
            .iter()
            .filter(|field| field.entry.is_some())
            .count();
        if values.len() != expected {
            return Err(EncodeError::Count {
                expected,
                actual: values.len(),
            });
        }
        let mut payload = 0_u64;
        let mut values = values.iter().copied();
        for (index, field) in self.fields().enumerate() {
            let Some(entry) = field.entry else {
                continue;
            };
            let value = values.next().ok_or(EncodeError::Count {
                expected,
                actual: index,
            })?;
            let encoded = entry
                .data_type
                .encode(value)
                .map_err(|error| EncodeError::Value {
                    slot: (index + 1) as u8,
                    error,
                })?;
            let mut bytes = [0; 8];
            bytes[..encoded.bytes().len()].copy_from_slice(encoded.bytes());
            payload |= u64::from_le_bytes(bytes) << field.bit_offset;
        }
        Ok(Encoded {
            bytes: payload.to_le_bytes(),
            len: self.payload_len(),
        })
    }
}
