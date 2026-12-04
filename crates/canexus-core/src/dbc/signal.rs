//! Allocation-free extraction of integer signals from validated CAN frames.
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
pub enum DbcDecodeError {
    /// Integer signal length must be between one and 64 bits.
    InvalidLength,
    /// The signal extends beyond a 64-byte CAN FD payload.
    OutOfFrame,
    /// Remote frames do not contain signal values.
    RemoteFrame,
    /// The observation is shorter than the signal requires.
    TruncatedPayload {
        /// Minimum payload length needed for this layout.
        required: u8,
        /// Actual number of data bytes in the observation.
        actual: u8,
    },
    /// A factor or offset was NaN or infinite.
    NonFiniteConversion,
    /// The raw value and finite scaling parameters overflowed to infinity.
    NonFiniteResult,
}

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
    required_bytes: u8,
}

impl DbcSignalLayout {
    /// Validates a DBC start bit and integer width against the CAN FD limit.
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
        if start_bit >= 512 {
            return Err(DbcDecodeError::OutOfFrame);
        }
        let first_bit = match byte_order {
            DbcByteOrder::Intel => start_bit,
            DbcByteOrder::Motorola => start_bit / 8 * 8 + (7 - start_bit % 8),
        };
        let last_bit = first_bit + u16::from(bit_length) - 1;
        if last_bit >= 512 {
            return Err(DbcDecodeError::OutOfFrame);
        }
        Ok(Self {
            first_bit,
            bit_length,
            byte_order,
            signedness,
            required_bytes: (last_bit / 8 + 1) as u8,
        })
    }

    /// Returns the minimum number of actual payload bytes needed.
    #[must_use]
    pub const fn required_bytes(self) -> u8 {
        self.required_bytes
    }

    /// Extracts an exact integer from an immutable Classic CAN or FD frame.
    ///
    /// This does not perform scaling, multiplex selection or message matching.
    /// The caller must select the applicable signal definition first.
    pub fn decode(self, frame: &CanFrame) -> Result<DbcRawValue, DbcDecodeError> {
        if frame.flags().remote {
            return Err(DbcDecodeError::RemoteFrame);
        }
        if frame.data_len() < self.required_bytes {
            return Err(DbcDecodeError::TruncatedPayload {
                required: self.required_bytes,
                actual: frame.data_len(),
            });
        }

        let data = frame.data();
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

        Ok(match self.signedness {
            DbcSignedness::Unsigned => DbcRawValue::Unsigned(raw),
            DbcSignedness::Signed => {
                let shift = 64 - self.bit_length;
                DbcRawValue::Signed(((raw << shift) as i64) >> shift)
            }
        })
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
                DbcSignalLayout::new(512, 1, order, DbcSignedness::Unsigned),
                Err(DbcDecodeError::OutOfFrame)
            );
        }
        for (start, order) in [(511, DbcByteOrder::Intel), (504, DbcByteOrder::Motorola)] {
            assert_eq!(unsigned(start, 1, order).required_bytes(), 64);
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
