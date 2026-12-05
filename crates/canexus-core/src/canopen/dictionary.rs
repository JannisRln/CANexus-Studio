//! Immutable scalar Object Dictionary metadata and lossless wire values.
//!
//! This is an analysis model, not an ECU's actual Object Dictionary or an
//! authorization service. Variable-length and compound types are not inferred.

/// CANopen Object Dictionary entry address.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Address {
    /// Object index.
    pub index: u16,
    /// Object subindex.
    pub subindex: u8,
}

impl Address {
    /// Constructs an address without imposing a device-specific schema.
    #[must_use]
    pub const fn new(index: u16, subindex: u8) -> Self {
        Self { index, subindex }
    }
}

/// Supported integer wire widths, including CANopen's non-power-of-two sizes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Width {
    /// Eight bits.
    Bits8 = 1,
    /// Sixteen bits.
    Bits16 = 2,
    /// Twenty-four bits.
    Bits24 = 3,
    /// Thirty-two bits.
    Bits32 = 4,
    /// Forty bits.
    Bits40 = 5,
    /// Forty-eight bits.
    Bits48 = 6,
    /// Fifty-six bits.
    Bits56 = 7,
    /// Sixty-four bits.
    Bits64 = 8,
}

impl Width {
    /// Number of bytes on the wire.
    #[must_use]
    pub const fn bytes(self) -> u8 {
        self as u8
    }

    /// Number of bits on the wire.
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.bytes() as u32 * 8
    }
}

/// Supported fixed-size scalar CANopen types.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DataType {
    /// BOOLEAN, represented by one byte (0 or 1).
    Boolean,
    /// Two's-complement little-endian integer.
    Signed(Width),
    /// Unsigned little-endian integer.
    Unsigned(Width),
    /// IEEE-754 single precision; all wire bits are retained.
    Real32,
    /// IEEE-754 double precision; all wire bits are retained.
    Real64,
}

/// Lossless scalar value. Floating-point values preserve even NaN payload bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Value {
    /// Boolean value.
    Boolean(bool),
    /// Signed integer, extended to 64 bits.
    Signed(i64),
    /// Unsigned integer, extended to 64 bits.
    Unsigned(u64),
    /// Raw IEEE-754 binary32 bits (use f32::from_bits for numeric display).
    Real32Bits(u32),
    /// Raw IEEE-754 binary64 bits (use f64::from_bits for numeric display).
    Real64Bits(u64),
}

/// Scalar conversion failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueError {
    /// Input length does not match the declared scalar type.
    Length {
        /// Required byte count.
        expected: usize,
        /// Actual byte count.
        actual: usize,
    },
    /// A BOOLEAN byte other than 0 or 1.
    InvalidBoolean(u8),
    /// The provided value has a different type.
    TypeMismatch,
    /// The integer does not fit the declared wire width.
    OutOfRange,
}

/// Fixed-capacity encoded scalar bytes, not a transmission request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodedValue {
    bytes: [u8; 8],
    len: u8,
}

impl EncodedValue {
    /// Returns exactly the meaningful wire bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }
}

impl DataType {
    /// Resolves supported standardized CANopen datatype indices.
    ///
    /// Strings, domains, time values and other unsupported types return None.
    #[must_use]
    pub const fn from_code(code: u16) -> Option<Self> {
        use Width::*;
        match code {
            0x01 => Some(Self::Boolean),
            0x02 => Some(Self::Signed(Bits8)),
            0x03 => Some(Self::Signed(Bits16)),
            0x04 => Some(Self::Signed(Bits32)),
            0x05 => Some(Self::Unsigned(Bits8)),
            0x06 => Some(Self::Unsigned(Bits16)),
            0x07 => Some(Self::Unsigned(Bits32)),
            0x08 => Some(Self::Real32),
            0x10 => Some(Self::Signed(Bits24)),
            0x11 => Some(Self::Real64),
            0x12 => Some(Self::Signed(Bits40)),
            0x13 => Some(Self::Signed(Bits48)),
            0x14 => Some(Self::Signed(Bits56)),
            0x15 => Some(Self::Signed(Bits64)),
            0x16 => Some(Self::Unsigned(Bits24)),
            0x18 => Some(Self::Unsigned(Bits40)),
            0x19 => Some(Self::Unsigned(Bits48)),
            0x1a => Some(Self::Unsigned(Bits56)),
            0x1b => Some(Self::Unsigned(Bits64)),
            _ => None,
        }
    }

    /// Returns the exact scalar length in bytes.
    #[must_use]
    pub const fn bytes(self) -> u8 {
        match self {
            Self::Boolean => 1,
            Self::Signed(width) | Self::Unsigned(width) => width.bytes(),
            Self::Real32 => 4,
            Self::Real64 => 8,
        }
    }

    /// Decodes exactly one scalar without allocation or implicit conversion.
    pub fn decode(self, bytes: &[u8]) -> Result<Value, ValueError> {
        let expected = usize::from(self.bytes());
        if bytes.len() != expected {
            return Err(ValueError::Length {
                expected,
                actual: bytes.len(),
            });
        }
        let mut storage = [0; 8];
        storage[..expected].copy_from_slice(bytes);
        let raw = u64::from_le_bytes(storage);
        match self {
            Self::Boolean => match raw {
                0 => Ok(Value::Boolean(false)),
                1 => Ok(Value::Boolean(true)),
                _ => Err(ValueError::InvalidBoolean(bytes[0])),
            },
            Self::Unsigned(_) => Ok(Value::Unsigned(raw)),
            Self::Signed(width) => {
                let shift = 64 - width.bits();
                Ok(Value::Signed(((raw << shift) as i64) >> shift))
            }
            Self::Real32 => Ok(Value::Real32Bits(raw as u32)),
            Self::Real64 => Ok(Value::Real64Bits(raw)),
        }
    }

    /// Serializes a scalar, rejecting type mismatches and integer truncation.
    ///
    /// Serialization alone never authorizes or performs a device write.
    pub fn encode(self, value: Value) -> Result<EncodedValue, ValueError> {
        let raw = match (self, value) {
            (Self::Boolean, Value::Boolean(value)) => u64::from(value),
            (Self::Unsigned(width), Value::Unsigned(value)) => {
                let shift = 64 - width.bits();
                if (value << shift) >> shift != value {
                    return Err(ValueError::OutOfRange);
                }
                value
            }
            (Self::Signed(width), Value::Signed(value)) => {
                let shift = 64 - width.bits();
                if (value << shift) >> shift != value {
                    return Err(ValueError::OutOfRange);
                }
                value as u64
            }
            (Self::Real32, Value::Real32Bits(bits)) => u64::from(bits),
            (Self::Real64, Value::Real64Bits(bits)) => bits,
            _ => return Err(ValueError::TypeMismatch),
        };
        Ok(EncodedValue {
            bytes: raw.to_le_bytes(),
            len: self.bytes(),
        })
    }
}

/// Descriptive SDO access metadata, never a permission grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// Read-only object.
    ReadOnly,
    /// Write-only object.
    WriteOnly,
    /// Readable and writable object.
    ReadWrite,
    /// Constant object.
    Constant,
}

/// Configured PDO eligibility, independent of SDO access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PdoAccess {
    /// Object is not PDO-mappable.
    None,
    /// Eligible for a TPDO.
    Transmit,
    /// Eligible for an RPDO.
    Receive,
    /// Eligible in either direction.
    Both,
}

impl PdoAccess {
    /// Whether a TPDO mapping is allowed by this metadata.
    #[must_use]
    pub const fn transmit(self) -> bool {
        matches!(self, Self::Transmit | Self::Both)
    }

    /// Whether an RPDO mapping is allowed by this metadata.
    #[must_use]
    pub const fn receive(self) -> bool {
        matches!(self, Self::Receive | Self::Both)
    }
}

/// Scalar metadata for a single Object Dictionary subentry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry {
    /// Index and subindex.
    pub address: Address,
    /// Wire type.
    pub data_type: DataType,
    /// Descriptive SDO access.
    pub access: Access,
    /// Explicit PDO eligibility.
    pub pdo: PdoAccess,
}

/// Invalid Object Dictionary definition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DictionaryError {
    /// More entries than the caller's configured bound.
    CapacityExceeded,
    /// The same address was defined more than once.
    Duplicate(Address),
    /// Index zero does not identify a real Object Dictionary entry.
    InvalidIndex(Address),
}

/// Immutable, sorted scalar metadata for one device description.
///
/// Construction consumes the caller's vector and validates the bound and
/// uniqueness. Lookup uses binary search; no allocation occurs during lookup.
pub struct Dictionary {
    entries: Vec<Entry>,
}

impl Dictionary {
    /// Validates and sorts a device description without duplicating entries.
    pub fn new(mut entries: Vec<Entry>, max_entries: usize) -> Result<Self, DictionaryError> {
        if entries.len() > max_entries {
            return Err(DictionaryError::CapacityExceeded);
        }
        entries.sort_unstable_by_key(|entry| entry.address);
        if let Some(first) = entries.first() {
            if first.address.index == 0 {
                return Err(DictionaryError::InvalidIndex(first.address));
            }
        }
        for pair in entries.windows(2) {
            if pair[0].address == pair[1].address {
                return Err(DictionaryError::Duplicate(pair[0].address));
            }
        }
        Ok(Self { entries })
    }

    /// Returns entries in stable index/subindex order.
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Finds the exact index/subindex, with no fallback to another subentry.
    #[must_use]
    pub fn get(&self, address: Address) -> Option<&Entry> {
        let index = self
            .entries
            .binary_search_by_key(&address, |entry| entry.address)
            .ok()?;
        self.entries.get(index)
    }
}
