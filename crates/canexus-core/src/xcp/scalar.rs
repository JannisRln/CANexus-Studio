//! Exact scalar memory representations and explicit element-addressed maps.
//!
//! Target memory byte order is supplied separately from XCP CTO byte order.
//! No host ABI, floating-point narrowing, pointer traversal or permission is
//! inferred from a symbol's address.

use super::{AddressGranularity, ByteOrder, Command, Session, State, WriteAccess};
use crate::dbc::import::DbcValueEntry;
use canexus_firmware_debug::dwarf::{Catalog, Fact, Kind};
use canexus_firmware_debug::selector::Resolved;
use canexus_firmware_debug::types::{
    BitSlice, IntegerLayout, IntegerValue, LayoutError, TypeGraph,
};

/// Supported integer storage widths in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Width {
    One,
    Two,
    Four,
    Eight,
}

impl Width {
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Four => 4,
            Self::Eight => 8,
        }
    }

    fn from_bytes(bytes: u64) -> Result<Self, CodecError> {
        match bytes {
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            4 => Ok(Self::Four),
            8 => Ok(Self::Eight),
            _ => Err(CodecError::UnsupportedRepresentation),
        }
    }
}

/// Supported target scalar types. Floats are explicitly IEEE-754 binary32/64.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarType {
    Unsigned(Width),
    Signed(Width),
    Float32,
    Float64,
    Bool,
}

impl ScalarType {
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::Unsigned(width) | Self::Signed(width) => width.bytes(),
            Self::Float32 => 4,
            Self::Float64 => 8,
            Self::Bool => 1,
        }
    }
}

impl ScalarType {
    const fn unsigned(self) -> Self {
        match self {
            Self::Signed(width) => Self::Unsigned(width),
            other => other,
        }
    }
}

/// Why typed text is not a value of a scalar type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ParseError {
    Empty,
    /// Not a number, or a fraction for an integer type.
    Syntax,
    /// Outside the range of the target type; nothing is clipped.
    OutOfRange,
}

impl ScalarType {
    /// Reads a value typed by a user: decimal or `0x` hexadecimal for
    /// integers, decimal for floats, and `0`/`1`/`true`/`false` for booleans.
    /// A decimal fraction becomes the nearest value of the float type, which
    /// is what the text means; integers are never rounded or clipped.
    pub fn parse(self, text: &str) -> Result<RawValue, ParseError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(ParseError::Empty);
        }
        match self {
            Self::Unsigned(_) | Self::Signed(_) => {
                let (negative, digits) = match text.strip_prefix('-') {
                    Some(rest) => (true, rest),
                    None => (false, text.strip_prefix('+').unwrap_or(text)),
                };
                let hex = digits.strip_prefix("0x").or(digits.strip_prefix("0X"));
                let (digits, radix) = hex.map_or((digits, 10), |digits| (digits, 16));
                if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                    return Err(ParseError::Syntax);
                }
                let magnitude =
                    i128::from_str_radix(digits, radix).map_err(|_| ParseError::OutOfRange)?;
                let value = if negative { -magnitude } else { magnitude };
                let (min, max) = self.integer_range().ok_or(ParseError::Syntax)?;
                if !(min..=max).contains(&value) {
                    return Err(ParseError::OutOfRange);
                }
                match self {
                    Self::Signed(_) => i64::try_from(value).map(RawValue::Signed),
                    _ => u64::try_from(value).map(RawValue::Unsigned),
                }
                .map_err(|_| ParseError::OutOfRange)
            }
            Self::Float32 => {
                let value: f32 = text.parse().map_err(|_| ParseError::Syntax)?;
                if value.is_finite() {
                    Ok(RawValue::Float32Bits(value.to_bits()))
                } else {
                    Err(ParseError::OutOfRange)
                }
            }
            Self::Float64 => {
                let value: f64 = text.parse().map_err(|_| ParseError::Syntax)?;
                if value.is_finite() {
                    Ok(RawValue::Float64Bits(value.to_bits()))
                } else {
                    Err(ParseError::OutOfRange)
                }
            }
            Self::Bool => match text.to_ascii_lowercase().as_str() {
                "0" | "false" => Ok(RawValue::Bool(false)),
                "1" | "true" => Ok(RawValue::Bool(true)),
                _ => Err(ParseError::Syntax),
            },
        }
    }

    /// Smallest and largest value of an integer type.
    #[must_use]
    pub const fn integer_range(self) -> Option<(i128, i128)> {
        match self {
            Self::Unsigned(width) => Some((0, (1 << (width.bytes() * 8)) - 1)),
            Self::Signed(width) => {
                let half = 1 << (width.bytes() * 8 - 1);
                Some((-half, half - 1))
            }
            _ => None,
        }
    }
}

impl std::fmt::Display for RawValue {
    /// Shortest decimal text that [`ScalarType::parse`] reads back unchanged.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Unsigned(value) => write!(f, "{value}"),
            Self::Signed(value) => write!(f, "{value}"),
            Self::Float32Bits(bits) => write!(f, "{}", f32::from_bits(bits)),
            Self::Float64Bits(bits) => write!(f, "{}", f64::from_bits(bits)),
            Self::Bool(value) => write!(f, "{}", u8::from(value)),
        }
    }
}

/// Lossless raw value; float bit patterns retain NaN payloads and signed zero.
/// Numeric/physical conversion is a separate, finite-only operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RawValue {
    Unsigned(u64),
    Signed(i64),
    Float32Bits(u32),
    Float64Bits(u64),
    Bool(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodecError {
    UnsupportedRepresentation,
    WrongType,
    WrongLength { expected: usize, actual: usize },
    OutOfRange,
    NonCanonicalBoolean,
    NonFinite,
    Inexact,
}

/// Small owned encoded value, with no allocation or padding in its public view.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Encoded {
    bytes: [u8; 8],
    len: usize,
}

impl Encoded {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Codec {
    kind: ScalarType,
    order: ByteOrder,
    /// Bitfield inside the integer; such a codec only reads.
    bits: Option<BitSlice>,
}

fn integer_error(error: LayoutError) -> CodecError {
    match error {
        LayoutError::WrongLength { expected, actual } => {
            CodecError::WrongLength { expected, actual }
        }
        LayoutError::OutOfRange => CodecError::OutOfRange,
        LayoutError::Conflict => CodecError::WrongType,
        _ => CodecError::UnsupportedRepresentation,
    }
}

/// Enumerator names, strictly ascending by raw value; empty for other types.
/// Of several names with the same value, the first in the source is used.
#[must_use]
pub fn enum_labels(catalog: &Catalog<'_>, resolved: &Resolved<'_, '_>) -> Vec<DbcValueEntry> {
    if resolved.ty().kind != Kind::Enumeration {
        return Vec::new();
    }
    let Ok(layout) = TypeGraph::new(catalog).readable_enum(resolved.ty().id) else {
        return Vec::new();
    };
    let mut labels: Vec<_> = layout
        .variants
        .iter()
        .filter_map(|variant| {
            Some(DbcValueEntry {
                raw: match variant.value {
                    IntegerValue::Signed(value) => value,
                    IntegerValue::Unsigned(value) => i64::try_from(value).ok()?,
                },
                label: String::from_utf8_lossy(variant.name).into_owned(),
            })
        })
        .collect();
    labels.sort_by_key(|entry| entry.raw);
    labels.dedup_by_key(|entry| entry.raw);
    labels
}

impl Codec {
    fn integer_layout(self) -> Result<Option<IntegerLayout>, CodecError> {
        let (width, signed) = match self.kind {
            ScalarType::Unsigned(width) => (width, false),
            ScalarType::Signed(width) => (width, true),
            _ => return Ok(None),
        };
        IntegerLayout::new(width.bytes() as u64, signed, self.order)
            .map(Some)
            .map_err(integer_error)
    }

    #[must_use]
    pub const fn new(kind: ScalarType, order: ByteOrder) -> Self {
        Self {
            kind,
            order,
            bits: None,
        }
    }

    /// Reads only a bitfield of the integer this codec describes, with the
    /// signedness of the integer. Writing would overwrite the neighbouring
    /// bits, so [`Self::encode`] refuses it.
    pub fn with_bits(self, bits: BitSlice) -> Result<Self, CodecError> {
        if !matches!(self.kind, ScalarType::Unsigned(_) | ScalarType::Signed(_))
            || usize::from(bits.shift() + bits.width()) > self.kind.bytes() * 8
        {
            return Err(CodecError::UnsupportedRepresentation);
        }
        Ok(Self {
            bits: Some(bits),
            ..self
        })
    }

    /// The bitfield this codec reads; `None` for a whole value.
    #[must_use]
    pub const fn bits(self) -> Option<BitSlice> {
        self.bits
    }

    /// Converts the supported DWARF base encoding and byte size into a codec.
    /// The caller must establish that float representation is IEEE-754 and
    /// boolean representation is 0/1; target-specific variants are excluded.
    /// Pointer, enum and aggregate semantics are not inferred.
    pub fn from_dwarf_base(
        encoding: u16,
        bytes: u64,
        order: ByteOrder,
    ) -> Result<Self, CodecError> {
        let kind = match encoding {
            0x05 | 0x06 => ScalarType::Signed(Width::from_bytes(bytes)?),
            0x07 | 0x08 => ScalarType::Unsigned(Width::from_bytes(bytes)?),
            0x04 if bytes == 4 => ScalarType::Float32,
            0x04 if bytes == 8 => ScalarType::Float64,
            0x02 if bytes == 1 => ScalarType::Bool,
            _ => return Err(CodecError::UnsupportedRepresentation),
        };
        Ok(Self::new(kind, order))
    }

    /// Codec for reading a resolved base type, enum or bitfield. An enum is
    /// read as its integer storage; its names are separate
    /// (`TypeGraph::readable_enum`). This does not permit writing an enum.
    pub fn for_reading(
        catalog: &Catalog<'_>,
        resolved: &Resolved<'_, '_>,
    ) -> Result<Self, CodecError> {
        let ty = resolved.ty();
        if let Some(bits) = resolved.bits() {
            // The resolver only accepts integers, enums and one-bit booleans.
            let signed = match ty.kind {
                Kind::Enumeration => TypeGraph::new(catalog)
                    .readable_enum(ty.id)
                    .map_err(integer_error)?
                    .storage
                    .is_signed(),
                _ => matches!(ty.encoding, Fact::Value(0x05 | 0x06)),
            };
            let width = Width::from_bytes(resolved.byte_size())?;
            let kind = if signed {
                ScalarType::Signed(width)
            } else {
                ScalarType::Unsigned(width)
            };
            return Self::new(kind, resolved.byte_order()).with_bits(bits);
        }
        match (ty.kind, ty.encoding) {
            (Kind::BaseType, Fact::Value(encoding)) => {
                Self::from_dwarf_base(encoding, resolved.byte_size(), resolved.byte_order())
            }
            (Kind::Enumeration, _) => {
                let storage = TypeGraph::new(catalog)
                    .readable_enum(ty.id)
                    .map_err(integer_error)?
                    .storage;
                if storage.bytes() as u64 != resolved.byte_size() {
                    return Err(CodecError::UnsupportedRepresentation);
                }
                let width = Width::from_bytes(resolved.byte_size())?;
                let kind = if storage.is_signed() {
                    ScalarType::Signed(width)
                } else {
                    ScalarType::Unsigned(width)
                };
                Ok(Self::new(kind, storage.byte_order()))
            }
            _ => Err(CodecError::UnsupportedRepresentation),
        }
    }

    #[must_use]
    pub const fn kind(self) -> ScalarType {
        self.kind
    }

    /// Encoding of a plain pointer: an unsigned address of the program.
    pub fn for_address(catalog: &Catalog<'_>, byte_size: u64) -> Result<Self, CodecError> {
        Ok(Self::new(
            ScalarType::Unsigned(Width::from_bytes(byte_size)?),
            catalog.byte_order(),
        ))
    }

    #[must_use]
    pub const fn order(self) -> ByteOrder {
        self.order
    }

    /// Bytes of a whole value. A bitfield is never written.
    pub fn encode(self, value: RawValue) -> Result<Encoded, CodecError> {
        if self.bits.is_some() {
            return Err(CodecError::UnsupportedRepresentation);
        }
        let len = self.kind.bytes();
        if let Some(layout) = self.integer_layout()? {
            let value = match value {
                RawValue::Unsigned(value) => IntegerValue::Unsigned(value),
                RawValue::Signed(value) => IntegerValue::Signed(value),
                _ => return Err(CodecError::WrongType),
            };
            let encoded = layout.encode(value).map_err(integer_error)?;
            let mut bytes = [0; 8];
            bytes[..len].copy_from_slice(encoded.as_bytes());
            return Ok(Encoded { bytes, len });
        }
        let bits = match (self.kind, value) {
            (ScalarType::Float32, RawValue::Float32Bits(bits)) => u64::from(bits),
            (ScalarType::Float64, RawValue::Float64Bits(bits)) => bits,
            (ScalarType::Bool, RawValue::Bool(value)) => u64::from(value),
            _ => return Err(CodecError::WrongType),
        };
        let mut bytes = [0; 8];
        match self.order {
            ByteOrder::LittleEndian => bytes[..len].copy_from_slice(&bits.to_le_bytes()[..len]),
            ByteOrder::BigEndian => bytes[..len].copy_from_slice(&bits.to_be_bytes()[8 - len..]),
        }
        Ok(Encoded { bytes, len })
    }

    pub fn decode(self, bytes: &[u8]) -> Result<RawValue, CodecError> {
        if let Some(bits) = self.bits {
            let loaded = Self::new(self.kind.unsigned(), self.order).decode(bytes)?;
            let RawValue::Unsigned(loaded) = loaded else {
                return Err(CodecError::UnsupportedRepresentation);
            };
            let value = bits.extract(loaded);
            return Ok(if matches!(self.kind, ScalarType::Signed(_)) {
                let unused = 64 - u32::from(bits.width());
                RawValue::Signed(((value << unused) as i64) >> unused)
            } else {
                RawValue::Unsigned(value)
            });
        }
        if let Some(layout) = self.integer_layout()? {
            return layout
                .decode(bytes)
                .map_err(integer_error)
                .map(|value| match value {
                    IntegerValue::Signed(value) => RawValue::Signed(value),
                    IntegerValue::Unsigned(value) => RawValue::Unsigned(value),
                });
        }
        let len = self.kind.bytes();
        if bytes.len() != len {
            return Err(CodecError::WrongLength {
                expected: len,
                actual: bytes.len(),
            });
        }
        let mut storage = [0; 8];
        let bits = match self.order {
            ByteOrder::LittleEndian => {
                storage[..len].copy_from_slice(bytes);
                u64::from_le_bytes(storage)
            }
            ByteOrder::BigEndian => {
                storage[8 - len..].copy_from_slice(bytes);
                u64::from_be_bytes(storage)
            }
        };
        Ok(match self.kind {
            ScalarType::Unsigned(_) | ScalarType::Signed(_) => {
                return Err(CodecError::UnsupportedRepresentation);
            }
            ScalarType::Float32 => RawValue::Float32Bits(bits as u32),
            ScalarType::Float64 => RawValue::Float64Bits(bits),
            ScalarType::Bool => match bits {
                0 => RawValue::Bool(false),
                1 => RawValue::Bool(true),
                _ => return Err(CodecError::NonCanonicalBoolean),
            },
        })
    }

    /// Produces an exactly representable finite number for semantic conversion.
    /// Large integers that cannot survive f64 conversion are rejected.
    pub fn exact_number(self, value: RawValue) -> Result<f64, CodecError> {
        match (self.bits, self.kind, value) {
            (None, ..) => {
                self.encode(value)?;
            }
            // What `decode` returns for a bitfield.
            (_, ScalarType::Unsigned(_), RawValue::Unsigned(_))
            | (_, ScalarType::Signed(_), RawValue::Signed(_)) => {}
            _ => return Err(CodecError::WrongType),
        }
        let number = match value {
            RawValue::Unsigned(value) => {
                let number = value as f64;
                if number as u128 != u128::from(value) {
                    return Err(CodecError::Inexact);
                }
                number
            }
            RawValue::Signed(value) => {
                let number = value as f64;
                if number as i128 != i128::from(value) {
                    return Err(CodecError::Inexact);
                }
                number
            }
            RawValue::Float32Bits(bits) => f64::from(f32::from_bits(bits)),
            RawValue::Float64Bits(bits) => f64::from_bits(bits),
            RawValue::Bool(value) => f64::from(u8::from(value)),
        };
        if !number.is_finite() {
            return Err(CodecError::NonFinite);
        }
        Ok(number)
    }

    /// Converts a finite numeric candidate into an exact target value.
    /// There is no implicit quantization, clipping or saturation.
    pub fn from_exact_number(self, number: f64) -> Result<RawValue, CodecError> {
        if !number.is_finite() {
            return Err(CodecError::NonFinite);
        }
        let raw = match self.kind {
            ScalarType::Unsigned(_) => {
                if !(0.0..18446744073709551616.0).contains(&number) {
                    return Err(CodecError::OutOfRange);
                }
                if number.fract() != 0.0 {
                    return Err(CodecError::Inexact);
                }
                RawValue::Unsigned(number as u64)
            }
            ScalarType::Signed(_) => {
                if !(-9223372036854775808.0..9223372036854775808.0).contains(&number) {
                    return Err(CodecError::OutOfRange);
                }
                if number.fract() != 0.0 {
                    return Err(CodecError::Inexact);
                }
                RawValue::Signed(number as i64)
            }
            ScalarType::Float32 => {
                let narrow = number as f32;
                if !narrow.is_finite() {
                    return Err(CodecError::OutOfRange);
                }
                if f64::from(narrow) != number {
                    return Err(CodecError::Inexact);
                }
                RawValue::Float32Bits(narrow.to_bits())
            }
            ScalarType::Float64 => RawValue::Float64Bits(number.to_bits()),
            ScalarType::Bool => match number {
                0.0 => RawValue::Bool(false),
                1.0 => RawValue::Bool(true),
                _ => return Err(CodecError::OutOfRange),
            },
        };
        self.encode(raw)?;
        Ok(raw)
    }
}

/// Explicit map from ELF byte addresses into one ECU element-addressed range.
/// A wire address increment advances one negotiated element. Other ECU mapping
/// conventions require their own mapping adapter, not an implicit conversion.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ElementMap {
    elf_start: u64,
    byte_len: u64,
    extension: u8,
    wire_start: u32,
    granularity: AddressGranularity,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MapError {
    InvalidRange,
    AddressOverflow,
    OutsideRange,
    Misaligned,
    GranularityChanged,
    NotConnected,
    Codec(CodecError),
    Protocol(super::Error),
}

impl From<CodecError> for MapError {
    fn from(value: CodecError) -> Self {
        Self::Codec(value)
    }
}

impl From<super::Error> for MapError {
    fn from(value: super::Error) -> Self {
        Self::Protocol(value)
    }
}

impl ElementMap {
    /// Rejects empty, partial-element and overflowing mappings at construction.
    pub fn new(
        elf_start: u64,
        byte_len: u64,
        extension: u8,
        wire_start: u32,
        granularity: AddressGranularity,
    ) -> Result<Self, MapError> {
        let width = granularity.bytes() as u64;
        if byte_len == 0 || !byte_len.is_multiple_of(width) || !elf_start.is_multiple_of(width) {
            return Err(MapError::InvalidRange);
        }
        elf_start
            .checked_add(byte_len - 1)
            .ok_or(MapError::AddressOverflow)?;
        if u64::from(wire_start)
            .checked_add(byte_len / width - 1)
            .is_none_or(|last| last > u64::from(u32::MAX))
        {
            return Err(MapError::AddressOverflow);
        }
        Ok(Self {
            elf_start,
            byte_len,
            extension,
            wire_start,
            granularity,
        })
    }

    /// Inclusive ranges; construction already proves arithmetic fits.
    pub(super) fn overlaps(self, other: Self) -> bool {
        let elf_overlap = self.elf_start <= other.elf_start + (other.byte_len - 1)
            && other.elf_start <= self.elf_start + (self.byte_len - 1);
        let wire_end =
            u64::from(self.wire_start) + (self.byte_len / self.granularity.bytes() as u64 - 1);
        let other_end =
            u64::from(other.wire_start) + (other.byte_len / other.granularity.bytes() as u64 - 1);
        elf_overlap
            || (self.extension == other.extension
                && u64::from(self.wire_start) <= other_end
                && u64::from(other.wire_start) <= wire_end)
    }

    /// Resolves one complete scalar, never a partial or cross-range object.
    pub fn map(self, elf_address: u64, codec: Codec) -> Result<MappedScalar, MapError> {
        let size = codec.kind.bytes() as u64;
        let width = self.granularity.bytes() as u64;
        let offset = elf_address
            .checked_sub(self.elf_start)
            .ok_or(MapError::OutsideRange)?;
        if offset
            .checked_add(size)
            .is_none_or(|end| end > self.byte_len)
        {
            return Err(MapError::OutsideRange);
        }
        if !offset.is_multiple_of(width) || !size.is_multiple_of(width) {
            return Err(MapError::Misaligned);
        }
        let address = u64::from(self.wire_start) + offset / width;
        Ok(MappedScalar {
            codec,
            address: address as u32,
            extension: self.extension,
            granularity: self.granularity,
        })
    }
}

/// Validated mapping candidate. It grants no permissions and must be rebuilt
/// from the selected artifact/map on relevant lifecycle changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MappedScalar {
    codec: Codec,
    address: u32,
    extension: u8,
    granularity: AddressGranularity,
}

impl MappedScalar {
    #[must_use]
    pub const fn codec(self) -> Codec {
        self.codec
    }

    #[must_use]
    pub const fn address(self) -> u32 {
        self.address
    }

    #[must_use]
    pub const fn extension(self) -> u8 {
        self.extension
    }

    #[must_use]
    pub fn elements(self) -> u8 {
        (self.codec.kind.bytes() / self.granularity.bytes()) as u8
    }

    pub(super) fn check_session(self, session: &Session) -> Result<(), MapError> {
        match session.state() {
            State::Connected(info) if info.granularity == self.granularity => Ok(()),
            State::Connected(_) => Err(MapError::GranularityChanged),
            State::Disconnected => Err(MapError::NotConnected),
            State::RecoveryRequired => Err(MapError::Protocol(super::Error::RecoveryRequired)),
        }
    }

    /// Builds a bounded read request, keeping the target representation intact.
    pub fn read(self, session: &mut Session) -> Result<Command, MapError> {
        self.check_session(session)?;
        Ok(session.short_upload(self.address, self.extension, self.elements())?)
    }

    /// Stages an exact write through the session's two-phase transaction.
    pub fn prepare_write(
        self,
        session: &mut Session,
        value: RawValue,
        access: WriteAccess,
    ) -> Result<Command, MapError> {
        session.discard_prepared_write()?;
        self.check_session(session)?;
        let encoded = self.codec.encode(value)?;
        Ok(session.prepare_write(self.address, self.extension, encoded.as_bytes(), access)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_text_becomes_an_exact_value_or_is_refused() {
        let byte = ScalarType::Unsigned(Width::One);
        let signed = ScalarType::Signed(Width::Two);
        assert_eq!(byte.parse(" 255 "), Ok(RawValue::Unsigned(255)));
        assert_eq!(byte.parse("0xfF"), Ok(RawValue::Unsigned(255)));
        assert_eq!(byte.parse("256"), Err(ParseError::OutOfRange));
        assert_eq!(byte.parse("-1"), Err(ParseError::OutOfRange));
        assert_eq!(signed.parse("-32768"), Ok(RawValue::Signed(-32768)));
        assert_eq!(signed.parse("32768"), Err(ParseError::OutOfRange));
        for text in ["1.5", "1e3", "0x", "+-1", "--1", "1 2", "FF"] {
            assert_eq!(byte.parse(text), Err(ParseError::Syntax), "{text}");
        }
        assert_eq!(byte.parse("  "), Err(ParseError::Empty));
        let wide = ScalarType::Unsigned(Width::Eight);
        let max = RawValue::Unsigned(u64::MAX);
        assert_eq!(wide.parse(&max.to_string()), Ok(max));
        assert_eq!(wide.parse(&"9".repeat(60)), Err(ParseError::OutOfRange));
        let min = RawValue::Signed(i64::MIN);
        assert_eq!(
            ScalarType::Signed(Width::Eight).parse(&min.to_string()),
            Ok(min)
        );
        assert_eq!(ScalarType::Bool.parse("TRUE"), Ok(RawValue::Bool(true)));
        assert_eq!(ScalarType::Bool.parse("2"), Err(ParseError::Syntax));
    }

    #[test]
    fn typed_floats_are_finite_and_round_trip() {
        for value in [0.1_f32, -95.5, f32::MIN_POSITIVE, f32::MAX] {
            let raw = RawValue::Float32Bits(value.to_bits());
            assert_eq!(ScalarType::Float32.parse(&raw.to_string()), Ok(raw));
        }
        for text in ["nan", "inf", "1e39"] {
            assert_eq!(
                ScalarType::Float32.parse(text),
                Err(ParseError::OutOfRange),
                "{text}"
            );
        }
        assert_eq!(ScalarType::Float64.parse("95,5"), Err(ParseError::Syntax));
    }
}
