//! Allocation-free extraction and insertion of integer and IEEE-754 float
//! signals in validated CAN frames.
//!
//! DBC start bits use sawtooth numbering: bit zero is the least significant
//! bit of byte zero. Intel starts at the least significant signal bit;
//! Motorola starts at the most significant signal bit.

use crate::can::CanFrame;

/// Byte order of an integer signal as described by a DBC definition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbcByteOrder {
    /// Little endian (DBC @1).
    Intel,
    /// Big endian with DBC sawtooth bit numbering (DBC @0).
    Motorola,
}

/// Interpretation of the extracted integer's sign.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbcSignedness {
    /// Unsigned binary integer.
    Unsigned,
    /// Signed two's-complement integer.
    Signed,
}

/// Exact integer value, before scaling or value-table interpretation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbcRawValue {
    /// An unsigned value, including the complete 64-bit range.
    Unsigned(u64),
    /// A signed, sign-extended value.
    Signed(i64),
}

/// Storage type of a signal as declared by `SIG_VALTYPE_`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbcValueType {
    /// Plain integer, optionally signed (DBC default, `SIG_VALTYPE_` 0).
    Integer,
    /// IEEE-754 binary32 (`SIG_VALTYPE_` 1); the signal must be 32 bits wide.
    Float32,
    /// IEEE-754 binary64 (`SIG_VALTYPE_` 2); the signal must be 64 bits wide.
    Float64,
}

/// Raw signal content before scaling: an exact integer or a float.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DbcSignalRaw {
    /// Exact integer extraction.
    Integer(DbcRawValue),
    /// Float extracted from a float32 or float64 signal, widened to f64.
    Float(f64),
}

/// Validated affine conversion from a raw integer to a physical value.
///
/// The exact raw integer remains available alongside the approximate f64 result.
/// Values wider than 53 significant bits may be rounded during conversion.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DbcPhysicalConversion {
    factor: f64,
    offset: f64,
}

impl DbcPhysicalConversion {
    /// Validates a finite factor and offset.
    ///
    /// A zero factor is valid and produces the constant value `offset`, which
    /// is useful for signals whose physical value does not vary with the raw
    /// encoding.
    pub fn new(factor: f64, offset: f64) -> Result<Self, DbcDecodeError> {
        if !factor.is_finite() || !offset.is_finite() {
            return Err(DbcDecodeError::NonFiniteConversion);
        }
        Ok(Self { factor, offset })
    }

    /// Physical change per raw step.
    #[must_use]
    pub const fn factor(self) -> f64 {
        self.factor
    }

    /// Physical value of raw zero.
    #[must_use]
    pub const fn offset(self) -> f64 {
        self.offset
    }

    /// Converts the raw integer using `raw * factor + offset`.
    ///
    /// The original integer is retained in the result. Raw integers beyond
    /// f64's exact precision can be rounded in `physical`. A non-finite result
    /// from arithmetic overflow is reported as an error.
    pub fn convert(self, raw: DbcRawValue) -> Result<DbcPhysicalValue, DbcDecodeError> {
        let raw_float = match raw {
            DbcRawValue::Unsigned(value) => value as f64,
            DbcRawValue::Signed(value) => value as f64,
        };
        let physical = raw_float.mul_add(self.factor, self.offset);
        if !physical.is_finite() {
            return Err(DbcDecodeError::NonFiniteResult);
        }
        Ok(DbcPhysicalValue { raw, physical })
    }

    /// Applies `value * factor + offset` to a float raw value.
    ///
    /// The result can be non-finite for extreme factors; callers must check.
    #[must_use]
    pub fn convert_float(self, value: f64) -> f64 {
        value.mul_add(self.factor, self.offset)
    }

    /// Inverts the conversion, returning the unrounded raw value.
    ///
    /// A zero factor cannot be inverted. The result must be finite.
    pub fn to_raw_float(self, physical: f64) -> Result<f64, DbcEncodeError> {
        if !physical.is_finite() {
            return Err(DbcEncodeError::NonFiniteValue);
        }
        if self.factor == 0.0 {
            return Err(DbcEncodeError::ZeroFactor);
        }
        let raw = (physical - self.offset) / self.factor;
        if raw.is_finite() {
            Ok(raw)
        } else {
            Err(DbcEncodeError::OutOfRange)
        }
    }
}

/// Exact raw signal integer and its scaled physical value.
///
/// The physical value uses f64 and may round raw integers wider than 53
/// significant bits. Keep `raw` when exact encoded-value provenance matters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DbcPhysicalValue {
    /// Original exact integer extraction.
    pub raw: DbcRawValue,
    /// Affine physical value, `raw * factor + offset`.
    pub physical: f64,
}

/// Invalid signal geometry or an incompatible observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DbcDecodeError {
    /// Integer signal length must be between one and 64 bits.
    InvalidLength,
    /// The signal extends beyond [`MAX_DBC_PAYLOAD_BYTES`].
    OutOfFrame,
    /// Remote frames do not contain signal values.
    RemoteFrame,
    /// The observation is shorter than the signal requires.
    TruncatedPayload {
        /// Minimum payload length needed for this layout.
        required: u16,
        /// Actual number of data bytes in the observation.
        actual: u16,
    },
    /// A factor or offset was NaN or infinite.
    NonFiniteConversion,
    /// The raw value and finite scaling parameters overflowed to infinity.
    NonFiniteResult,
    /// An integer extraction was requested for a float layout.
    NotInteger,
    /// A float extraction was requested for an integer layout.
    NotFloat,
}

/// Failure to convert a physical value to raw bits or to write it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum DbcEncodeError {
    /// The physical value was NaN or infinite.
    NonFiniteValue,
    /// A zero factor makes the physical value non-invertible.
    ZeroFactor,
    /// The raw value does not fit the signal's width, sign or float range.
    OutOfRange,
    /// The destination payload is shorter than the signal requires.
    PayloadTooShort,
    /// The raw value kind does not match the layout's value type.
    WrongValueType,
}

/// Longest logical payload of a DBC message: a J1939 transport message. Longer
/// than one CAN frame.
pub const MAX_DBC_PAYLOAD_BYTES: u16 = 1785;

/// Validated integer signal geometry, independent of a particular DBC parser.
///
/// Validation takes place at construction. Extraction only reads the frame's
/// actual payload, requires no heap allocation and does not change the frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DbcSignalLayout {
    first_bit: u16,
    bit_length: u8,
    byte_order: DbcByteOrder,
    signedness: DbcSignedness,
    value_type: DbcValueType,
    required_bytes: u16,
}

impl DbcSignalLayout {
    /// Validates a DBC start bit and integer width against
    /// [`MAX_DBC_PAYLOAD_BYTES`].
    ///
    /// For Motorola, the start bit is converted to a linear MSB-first index;
    /// following bits cross byte boundaries towards increasing byte indices.
    pub fn new(
        start_bit: u16,
        bit_length: u8,
        byte_order: DbcByteOrder,
        signedness: DbcSignedness,
    ) -> Result<Self, DbcDecodeError> {
        if !(1..=64).contains(&bit_length) {
            return Err(DbcDecodeError::InvalidLength);
        }
        if start_bit >= MAX_DBC_PAYLOAD_BYTES * 8 {
            return Err(DbcDecodeError::OutOfFrame);
        }
        let first_bit = match byte_order {
            DbcByteOrder::Intel => start_bit,
            DbcByteOrder::Motorola => start_bit / 8 * 8 + (7 - start_bit % 8),
        };
        let last_bit = first_bit + u16::from(bit_length) - 1;
        if last_bit >= MAX_DBC_PAYLOAD_BYTES * 8 {
            return Err(DbcDecodeError::OutOfFrame);
        }
        Ok(Self {
            first_bit,
            bit_length,
            byte_order,
            signedness,
            value_type: DbcValueType::Integer,
            required_bytes: last_bit / 8 + 1,
        })
    }

    /// Reinterprets the same bits as a float or integer signal.
    ///
    /// `Float32` requires a 32-bit and `Float64` a 64-bit signal.
    pub fn with_value_type(self, value_type: DbcValueType) -> Result<Self, DbcDecodeError> {
        let valid = match value_type {
            DbcValueType::Integer => true,
            DbcValueType::Float32 => self.bit_length == 32,
            DbcValueType::Float64 => self.bit_length == 64,
        };
        if !valid {
            return Err(DbcDecodeError::InvalidLength);
        }
        Ok(Self { value_type, ..self })
    }

    /// Returns the declared storage type.
    #[must_use]
    pub const fn value_type(self) -> DbcValueType {
        self.value_type
    }

    /// Returns the signal width in bits.
    #[must_use]
    pub const fn bit_length(self) -> u8 {
        self.bit_length
    }

    /// Returns the start bit in DBC notation, as passed to [`Self::new`].
    #[must_use]
    pub const fn start_bit(self) -> u16 {
        match self.byte_order {
            DbcByteOrder::Intel => self.first_bit,
            DbcByteOrder::Motorola => self.first_bit / 8 * 8 + (7 - self.first_bit % 8),
        }
    }

    /// Signedness of an integer signal.
    #[must_use]
    pub const fn signedness(self) -> DbcSignedness {
        self.signedness
    }

    /// Returns the declared byte order.
    #[must_use]
    pub const fn byte_order(self) -> DbcByteOrder {
        self.byte_order
    }

    /// Reports whether both signals use a common payload bit.
    #[must_use]
    pub fn overlaps(self, other: Self) -> bool {
        let first = self.first_byte().max(other.first_byte());
        let last = self.required_bytes.min(other.required_bytes);
        (first..last).any(|byte| self.bits_in_byte(byte) & other.bits_in_byte(byte) != 0)
    }

    const fn first_byte(self) -> u16 {
        self.first_bit / 8
    }

    /// Occupied bits of one payload byte in wire bit order.
    fn bits_in_byte(self, byte: u16) -> u8 {
        let end = self.first_bit + u16::from(self.bit_length);
        let low = self.first_bit.max(byte * 8);
        let high = end.min(byte * 8 + 8);
        (low..high).fold(0, |bits, position| {
            bits | match self.byte_order {
                DbcByteOrder::Intel => 1 << (position % 8),
                DbcByteOrder::Motorola => 0x80 >> (position % 8),
            }
        })
    }

    /// Returns a bitmap of the payload bits occupied within one CAN frame of up
    /// to 64 bytes; bit `n` of byte `b` is index `b * 8 + n` (wire bit order,
    /// independent of byte order). Bits beyond are not included.
    #[must_use]
    pub fn occupied_bits(self) -> [u64; 8] {
        let mut map = [0u64; 8];
        for offset in 0..u16::from(self.bit_length) {
            let position = self.first_bit + offset;
            let bit = match self.byte_order {
                DbcByteOrder::Intel => position,
                DbcByteOrder::Motorola => position / 8 * 8 + (7 - position % 8),
            };
            if let Some(word) = map.get_mut(usize::from(bit / 64)) {
                *word |= 1 << (bit % 64);
            }
        }
        map
    }

    /// Returns the minimum number of actual payload bytes needed.
    #[must_use]
    pub const fn required_bytes(self) -> u16 {
        self.required_bytes
    }

    /// Extracts an exact integer from an immutable Classic CAN or FD frame.
    ///
    /// This does not perform scaling, multiplex selection or message matching.
    /// The caller must select the applicable signal definition first. Float
    /// layouts return [`DbcDecodeError::NotInteger`]; use [`Self::decode_signal`].
    pub fn decode(self, frame: &CanFrame) -> Result<DbcRawValue, DbcDecodeError> {
        if self.value_type != DbcValueType::Integer {
            return Err(DbcDecodeError::NotInteger);
        }
        if frame.flags().remote {
            return Err(DbcDecodeError::RemoteFrame);
        }
        self.decode_payload(frame.data())
    }

    /// Extracts an integer from a logical message payload, without a CAN frame.
    pub fn decode_payload(self, data: &[u8]) -> Result<DbcRawValue, DbcDecodeError> {
        if self.value_type != DbcValueType::Integer {
            return Err(DbcDecodeError::NotInteger);
        }
        let raw = self.extract_bits(data)?;
        Ok(match self.signedness {
            DbcSignedness::Unsigned => DbcRawValue::Unsigned(raw),
            DbcSignedness::Signed => {
                let shift = 64 - self.bit_length;
                DbcRawValue::Signed(((raw << shift) as i64) >> shift)
            }
        })
    }

    /// Extracts an integer or IEEE-754 float according to the value type.
    ///
    /// A NaN or infinite float is reported as [`DbcDecodeError::NonFiniteResult`].
    pub fn decode_signal(self, frame: &CanFrame) -> Result<DbcSignalRaw, DbcDecodeError> {
        if frame.flags().remote {
            return Err(DbcDecodeError::RemoteFrame);
        }
        self.decode_signal_payload(frame.data())
    }

    /// Extracts a typed signal from a logical message payload.
    pub fn decode_signal_payload(self, data: &[u8]) -> Result<DbcSignalRaw, DbcDecodeError> {
        match self.value_type {
            DbcValueType::Integer => self.decode_payload(data).map(DbcSignalRaw::Integer),
            DbcValueType::Float32 => {
                let bits = self.extract_bits(data)?;
                let value = f64::from(f32::from_bits(bits as u32));
                if value.is_finite() {
                    Ok(DbcSignalRaw::Float(value))
                } else {
                    Err(DbcDecodeError::NonFiniteResult)
                }
            }
            DbcValueType::Float64 => {
                let value = f64::from_bits(self.extract_bits(data)?);
                if value.is_finite() {
                    Ok(DbcSignalRaw::Float(value))
                } else {
                    Err(DbcDecodeError::NonFiniteResult)
                }
            }
        }
    }

    pub(crate) fn extract_bits(self, data: &[u8]) -> Result<u64, DbcDecodeError> {
        if data.len() < usize::from(self.required_bytes) {
            return Err(DbcDecodeError::TruncatedPayload {
                required: self.required_bytes,
                actual: u16::try_from(data.len()).unwrap_or(u16::MAX),
            });
        }

        let mut raw = 0u64;
        for offset in 0..u16::from(self.bit_length) {
            let position = self.first_bit + offset;
            let byte = data[usize::from(position / 8)];
            match self.byte_order {
                DbcByteOrder::Intel => {
                    let bit = (byte >> (position % 8)) & 1;
                    raw |= u64::from(bit) << offset;
                }
                DbcByteOrder::Motorola => {
                    let bit = (byte >> (7 - position % 8)) & 1;
                    raw = (raw << 1) | u64::from(bit);
                }
            }
        }
        Ok(raw)
    }

    /// Converts a physical value to validated raw content for this layout.
    ///
    /// Integers are rounded to nearest (ties away from zero) and must fit the
    /// signal width and signedness; floats must be finite in the target type.
    pub fn physical_to_raw(
        self,
        conversion: DbcPhysicalConversion,
        physical: f64,
    ) -> Result<DbcSignalRaw, DbcEncodeError> {
        let raw = conversion.to_raw_float(physical)?;
        match self.value_type {
            DbcValueType::Float32 => {
                let narrowed = raw as f32;
                if narrowed.is_finite() {
                    Ok(DbcSignalRaw::Float(f64::from(narrowed)))
                } else {
                    Err(DbcEncodeError::OutOfRange)
                }
            }
            DbcValueType::Float64 => Ok(DbcSignalRaw::Float(raw)),
            DbcValueType::Integer => {
                let rounded = raw.round();
                let bits = i32::from(self.bit_length);
                match self.signedness {
                    DbcSignedness::Unsigned => {
                        if rounded < 0.0 || rounded >= 2f64.powi(bits) {
                            return Err(DbcEncodeError::OutOfRange);
                        }
                        Ok(DbcSignalRaw::Integer(DbcRawValue::Unsigned(rounded as u64)))
                    }
                    DbcSignedness::Signed => {
                        let limit = 2f64.powi(bits - 1);
                        if rounded < -limit || rounded >= limit {
                            return Err(DbcEncodeError::OutOfRange);
                        }
                        Ok(DbcSignalRaw::Integer(DbcRawValue::Signed(rounded as i64)))
                    }
                }
            }
        }
    }

    /// Writes raw content into `payload`, replacing only this signal's bits.
    ///
    /// Integer values must be representable in the signal width and
    /// signedness; the payload must hold at least `required_bytes()` bytes.
    pub fn write(self, payload: &mut [u8], raw: DbcSignalRaw) -> Result<(), DbcEncodeError> {
        if payload.len() < usize::from(self.required_bytes) {
            return Err(DbcEncodeError::PayloadTooShort);
        }
        let bits = match (self.value_type, raw) {
            (DbcValueType::Integer, DbcSignalRaw::Integer(value)) => {
                let wide = match value {
                    DbcRawValue::Unsigned(value) => i128::from(value),
                    DbcRawValue::Signed(value) => i128::from(value),
                };
                let width = u32::from(self.bit_length);
                let (low, high) = match self.signedness {
                    DbcSignedness::Unsigned => (0i128, (1i128 << width) - 1),
                    DbcSignedness::Signed => (-(1i128 << (width - 1)), (1i128 << (width - 1)) - 1),
                };
                if wide < low || wide > high {
                    return Err(DbcEncodeError::OutOfRange);
                }
                let mask = if width == 64 {
                    u64::MAX
                } else {
                    (1u64 << width) - 1
                };
                (wide as u64) & mask
            }
            (DbcValueType::Float32, DbcSignalRaw::Float(value)) => {
                let narrowed = value as f32;
                if !narrowed.is_finite() {
                    return Err(DbcEncodeError::OutOfRange);
                }
                u64::from(narrowed.to_bits())
            }
            (DbcValueType::Float64, DbcSignalRaw::Float(value)) => {
                if !value.is_finite() {
                    return Err(DbcEncodeError::OutOfRange);
                }
                value.to_bits()
            }
            _ => return Err(DbcEncodeError::WrongValueType),
        };
        for offset in 0..u16::from(self.bit_length) {
            let position = self.first_bit + offset;
            let (index, shift, bit) = match self.byte_order {
                DbcByteOrder::Intel => (position / 8, position % 8, (bits >> offset) & 1),
                DbcByteOrder::Motorola => (
                    position / 8,
                    7 - position % 8,
                    (bits >> (u16::from(self.bit_length) - 1 - offset)) & 1,
                ),
            };
            let byte = &mut payload[usize::from(index)];
            *byte = (*byte & !(1 << shift)) | ((bit as u8) << shift);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::can::{CanFrameFlags, CanId};

    fn frame(flags: CanFrameFlags, dlc: u8, data: &[u8]) -> CanFrame {
        CanFrame::new(CanId::standard(0x123).unwrap(), flags, dlc, data).unwrap()
    }

    fn unsigned(start: u16, length: u8, order: DbcByteOrder) -> DbcSignalLayout {
        DbcSignalLayout::new(start, length, order, DbcSignedness::Unsigned).unwrap()
    }

    #[test]
    fn intel_and_motorola_cross_byte_vectors() {
        let frame = frame(CanFrameFlags::CLASSIC, 2, &[0xab, 0xcd]);
        let intel = unsigned(4, 8, DbcByteOrder::Intel);
        let motorola = unsigned(3, 8, DbcByteOrder::Motorola);
        assert_eq!(intel.required_bytes(), 2);
        assert_eq!(motorola.required_bytes(), 2);
        assert_eq!(intel.decode(&frame), Ok(DbcRawValue::Unsigned(0xda)));
        assert_eq!(motorola.decode(&frame), Ok(DbcRawValue::Unsigned(0xbc)));
        assert_eq!(
            unsigned(0, 16, DbcByteOrder::Intel).decode(&frame),
            Ok(DbcRawValue::Unsigned(0xcdab))
        );
        assert_eq!(
            unsigned(7, 16, DbcByteOrder::Motorola).decode(&frame),
            Ok(DbcRawValue::Unsigned(0xabcd))
        );
        assert_eq!(frame.data(), &[0xab, 0xcd]);
    }

    #[test]
    fn signed_values_are_extended_at_the_signal_width() {
        let frame = frame(CanFrameFlags::CLASSIC, 2, &[0x80, 0x07]);
        for (start, order) in [(7, DbcByteOrder::Motorola), (7, DbcByteOrder::Intel)] {
            let layout = DbcSignalLayout::new(start, 1, order, DbcSignedness::Signed).unwrap();
            assert_eq!(layout.decode(&frame), Ok(DbcRawValue::Signed(-1)));
        }
        let layout =
            DbcSignalLayout::new(8, 3, DbcByteOrder::Intel, DbcSignedness::Signed).unwrap();
        assert_eq!(layout.decode(&frame), Ok(DbcRawValue::Signed(-1)));
        let layout =
            DbcSignalLayout::new(8, 4, DbcByteOrder::Intel, DbcSignedness::Signed).unwrap();
        assert_eq!(layout.decode(&frame), Ok(DbcRawValue::Signed(7)));
    }

    #[test]
    fn affine_conversion_preserves_raw_integer_and_applies_signed_factor_offset() {
        let conversion = DbcPhysicalConversion::new(-0.5, 10.0).unwrap();
        assert_eq!(
            conversion.convert(DbcRawValue::Signed(-12)).unwrap(),
            DbcPhysicalValue {
                raw: DbcRawValue::Signed(-12),
                physical: 16.0,
            }
        );
        assert_eq!(
            DbcPhysicalConversion::new(0.0, -3.25)
                .unwrap()
                .convert(DbcRawValue::Unsigned(u64::MAX))
                .unwrap(),
            DbcPhysicalValue {
                raw: DbcRawValue::Unsigned(u64::MAX),
                physical: -3.25,
            }
        );
    }

    #[test]
    fn conversion_rejects_non_finite_parameters_and_arithmetic_results() {
        for (factor, offset) in [
            (f64::NAN, 0.0),
            (f64::INFINITY, 0.0),
            (1.0, f64::NEG_INFINITY),
        ] {
            assert_eq!(
                DbcPhysicalConversion::new(factor, offset),
                Err(DbcDecodeError::NonFiniteConversion)
            );
        }
        let conversion = DbcPhysicalConversion::new(f64::MAX, 0.0).unwrap();
        assert_eq!(
            conversion.convert(DbcRawValue::Unsigned(u64::MAX)),
            Err(DbcDecodeError::NonFiniteResult)
        );
    }

    #[test]
    fn physical_conversion_retains_exact_wide_raw_value() {
        let raw = DbcRawValue::Unsigned(9_007_199_254_740_993);
        let value = DbcPhysicalConversion::new(1.0, 0.0)
            .unwrap()
            .convert(raw)
            .unwrap();
        assert_eq!(value.raw, raw);
        assert_eq!(value.physical, 9_007_199_254_740_992.0);
    }

    #[test]
    fn full_width_signed_and_unsigned_values_are_exact() {
        let maximum = frame(CanFrameFlags::CLASSIC, 8, &[0xff; 8]);
        let intel_minimum = frame(CanFrameFlags::CLASSIC, 8, &i64::MIN.to_le_bytes());
        let motorola_minimum = frame(CanFrameFlags::CLASSIC, 8, &i64::MIN.to_be_bytes());
        for (start, order, minimum) in [
            (0, DbcByteOrder::Intel, intel_minimum),
            (7, DbcByteOrder::Motorola, motorola_minimum),
        ] {
            assert_eq!(
                unsigned(start, 64, order).decode(&maximum),
                Ok(DbcRawValue::Unsigned(u64::MAX))
            );
            let signed = DbcSignalLayout::new(start, 64, order, DbcSignedness::Signed).unwrap();
            assert_eq!(signed.decode(&minimum), Ok(DbcRawValue::Signed(i64::MIN)));
            assert_eq!(signed.decode(&maximum), Ok(DbcRawValue::Signed(-1)));
        }
    }

    #[test]
    fn every_single_bit_position_in_can_fd_matches_wire_numbering() {
        for position in 0..512u16 {
            let mut data = [0; 64];
            data[usize::from(position / 8)] = 1 << (position % 8);
            let frame = frame(CanFrameFlags::FD, 15, &data);
            for order in [DbcByteOrder::Intel, DbcByteOrder::Motorola] {
                assert_eq!(
                    unsigned(position, 1, order).decode(&frame),
                    Ok(DbcRawValue::Unsigned(1))
                );
                assert_eq!(
                    unsigned(position ^ 1, 1, order).decode(&frame),
                    Ok(DbcRawValue::Unsigned(0))
                );
            }
        }
    }

    #[test]
    fn validates_geometry_and_last_byte_boundaries() {
        for order in [DbcByteOrder::Intel, DbcByteOrder::Motorola] {
            for length in [0, 65, 255] {
                assert_eq!(
                    DbcSignalLayout::new(0, length, order, DbcSignedness::Unsigned),
                    Err(DbcDecodeError::InvalidLength)
                );
            }
            assert_eq!(
                DbcSignalLayout::new(14_280, 1, order, DbcSignedness::Unsigned),
                Err(DbcDecodeError::OutOfFrame)
            );
        }
        for (start, order) in [
            (14_279, DbcByteOrder::Intel),
            (14_272, DbcByteOrder::Motorola),
        ] {
            assert_eq!(unsigned(start, 1, order).required_bytes(), 1785);
            assert_eq!(
                DbcSignalLayout::new(start, 2, order, DbcSignedness::Unsigned),
                Err(DbcDecodeError::OutOfFrame)
            );
        }
        let frame = frame(CanFrameFlags::FD, 15, &[0xff; 64]);
        assert_eq!(
            unsigned(448, 64, DbcByteOrder::Intel).decode(&frame),
            Ok(DbcRawValue::Unsigned(u64::MAX))
        );
        assert_eq!(
            unsigned(455, 64, DbcByteOrder::Motorola).decode(&frame),
            Ok(DbcRawValue::Unsigned(u64::MAX))
        );
    }

    #[test]
    fn overlap_agrees_with_the_occupied_bits_and_works_beyond_a_frame() {
        let orders = [DbcByteOrder::Intel, DbcByteOrder::Motorola];
        let layouts: Vec<_> = (0..40)
            .flat_map(|start| [1, 3, 8, 13].map(|length| (start, length)))
            .flat_map(|(start, length)| orders.map(|order| unsigned(start, length, order)))
            .collect();
        for a in &layouts {
            for b in &layouts {
                let common = a.occupied_bits()[0] & b.occupied_bits()[0] != 0;
                assert_eq!(a.overlaps(*b), common, "{a:?} {b:?}");
            }
        }
        // The same bits, 1000 bytes later.
        let far = unsigned(8003, 8, DbcByteOrder::Motorola);
        assert_eq!(far.occupied_bits(), [0; 8]);
        assert!(far.overlaps(unsigned(8000, 4, DbcByteOrder::Intel)));
        assert!(!far.overlaps(unsigned(8004, 4, DbcByteOrder::Intel)));
    }

    #[test]
    fn reads_and_writes_the_last_bytes_of_a_transport_message() {
        for (start, order) in [
            (14_264, DbcByteOrder::Intel),
            (14_271, DbcByteOrder::Motorola),
        ] {
            let layout = unsigned(start, 16, order);
            let mut payload = [0; 1785];
            let raw = DbcRawValue::Unsigned(0x1234);
            layout
                .write(&mut payload, DbcSignalRaw::Integer(raw))
                .unwrap();
            assert_eq!(payload.iter().filter(|byte| **byte != 0).count(), 2);
            assert_eq!(layout.decode_payload(&payload), Ok(raw));
            assert_eq!(
                layout.decode_payload(&payload[..300]),
                Err(DbcDecodeError::TruncatedPayload {
                    required: 1785,
                    actual: 300,
                })
            );
        }
    }

    #[test]
    fn rejects_truncated_and_remote_observations() {
        let layout = unsigned(7, 16, DbcByteOrder::Motorola);
        let short = frame(CanFrameFlags::CLASSIC, 1, &[0xff]);
        assert_eq!(
            layout.decode(&short),
            Err(DbcDecodeError::TruncatedPayload {
                required: 2,
                actual: 1,
            })
        );
        let empty = frame(CanFrameFlags::CLASSIC, 0, &[]);
        assert_eq!(
            layout.decode(&empty),
            Err(DbcDecodeError::TruncatedPayload {
                required: 2,
                actual: 0,
            })
        );
        let remote = frame(
            CanFrameFlags {
                remote: true,
                ..CanFrameFlags::CLASSIC
            },
            8,
            &[],
        );
        assert_eq!(layout.decode(&remote), Err(DbcDecodeError::RemoteFrame));
    }
}
