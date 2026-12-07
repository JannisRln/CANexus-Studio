//! Bus-load **estimate** from observed CAN and CAN FD frames.
//!
//! This is a calculation over frames a channel delivered, not a physical
//! measurement. It
//!
//! * assumes the configured bit rates are the real bus bit rates and is
//!   therefore unavailable (`None`) when a rate is unknown (virtual,
//!   imported or replayed sources);
//! * excludes frames the capture lost (overflow, drops), error frames,
//!   overload frames and frames of other bus participants the controller did
//!   not deliver, so it can under-report on a lossy capture;
//! * estimates stuff bits from the frame *length*, not from the payload
//!   bits, because the exact count needs the bit stream and CRC.
//!
//! # Frame length model
//!
//! Counted bits include the 3-bit inter-frame space. With `n` payload bytes:
//!
//! | Format | Unstuffed bits (incl. IFS) | Stuffed region `g` |
//! |---|---|---|
//! | Classic, 11-bit ID | `47 + 8n` | `34 + 8n` (SOF..CRC) |
//! | Classic, 29-bit ID | `67 + 8n` | `54 + 8n` |
//! | Remote frame | as above with `n = 0` | as above with `n = 0` |
//!
//! The tail (CRC delimiter, ACK slot, ACK delimiter, 7 EOF, 3 IFS) adds 13
//! bits and is not stuffed. The worst-case number of stuff bits of a region
//! of `g` bits is `floor((g - 1) / 4)` (Tindell/Davis). The default
//! [`StuffEstimate::Nominal`] uses **half** of that bound (rounded down): a
//! documented convention between "no stuffing" and the bound, neither of
//! which is typical; real traffic depends on payload bits. The accuracy of
//! this convention is not established: expect the estimate to differ from a
//! reference tool by several percent of the load value, in either direction,
//! depending on the payload bit patterns. The bound variants bracket it.
//!
//! The load of one short window can be bursty (cyclic frames bunch up); only
//! the average over several windows approximates the sustained load. The V4
//! `totalBitCnt` field of the Vector driver is not used (its exact
//! semantics are unverified), so the estimate does not depend on it.
//!
//! CAN FD (ISO 11898-1:2015). Arbitration fields up to and including BRS:
//! 17 bits (11-bit ID) or 36 bits (29-bit ID); ESI + DLC + payload add
//! `5 + 8n` bits; those regions use dynamic stuffing (same estimate over
//! their combined length). The stuff-count and CRC field has fixed stuff
//! bits: 27 bits for payloads up to 16 bytes (CRC17), 32 bits above (CRC21).
//! Without BRS every bit is at the nominal rate. With BRS the data phase is
//! ESI, DLC, payload, the proportional share of dynamic stuff bits, the CRC
//! field and the CRC delimiter; arbitration bits, BRS, ACK (2), EOF (7) and
//! IFS (3) stay at the nominal rate. Switch points inside the BRS and CRC
//! delimiter bits are approximated to whole bits.

use std::time::Duration;

use crate::can::{CanFormat, CanFrame};

/// How stuff bits are estimated.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StuffEstimate {
    /// No stuff bits (lower bound).
    None,
    /// Half of the worst case (see the module documentation).
    #[default]
    Nominal,
    /// Worst case, `floor((g - 1) / 4)` per stuffed region (upper bound).
    WorstCase,
}

impl StuffEstimate {
    fn stuff_bits(self, region: u32) -> u32 {
        let worst = region.saturating_sub(1) / 4;
        match self {
            Self::None => 0,
            Self::Nominal => worst / 2,
            Self::WorstCase => worst,
        }
    }
}

/// Estimated wire bits of one frame, split by the bit rate they run at.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FrameBits {
    /// Bits at the nominal (arbitration) rate.
    pub nominal: u32,
    /// Bits at the data-phase rate (FD frames with BRS only).
    pub data: u32,
}

impl FrameBits {
    /// Estimates the wire bits of `frame`, including inter-frame space.
    #[must_use]
    pub fn of(frame: &CanFrame, stuffing: StuffEstimate) -> Self {
        let extended = frame.id().is_extended();
        let bytes = u32::from(frame.data_len());
        match frame.flags().format {
            CanFormat::Classic => {
                let region = if extended { 54 } else { 34 } + 8 * bytes;
                Self {
                    nominal: region + 13 + stuffing.stuff_bits(region),
                    data: 0,
                }
            }
            CanFormat::Fd => {
                let arbitration = if extended { 36 } else { 17 };
                let payload_region = 5 + 8 * bytes;
                let region = arbitration + payload_region;
                let stuff = stuffing.stuff_bits(region);
                let crc_field = if bytes <= 16 { 27 } else { 32 };
                let tail = 2 + 7 + 3;
                if frame.flags().bit_rate_switch {
                    let stuff_data = stuff * payload_region / region;
                    Self {
                        nominal: arbitration + (stuff - stuff_data) + tail,
                        data: payload_region + stuff_data + crc_field + 1,
                    }
                } else {
                    Self {
                        nominal: region + stuff + crc_field + 1 + tail,
                        data: 0,
                    }
                }
            }
        }
    }
}

/// Bit rates of a channel; absent when unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BusBitrates {
    /// Nominal (arbitration) bit rate in bit/s.
    pub nominal: u32,
    /// Data-phase bit rate in bit/s for FD channels.
    pub data: Option<u32>,
}

/// Bounded (fixed-size) accumulator of estimated bits over an interval.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BusLoadAccumulator {
    nominal_bits: u64,
    data_bits: u64,
}

impl BusLoadAccumulator {
    /// Adds one observed frame; counters saturate.
    pub fn add(&mut self, bits: FrameBits) {
        self.nominal_bits = self.nominal_bits.saturating_add(u64::from(bits.nominal));
        self.data_bits = self.data_bits.saturating_add(u64::from(bits.data));
    }

    /// Returns the accumulated bits and clears the accumulator.
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }

    /// Accumulated (nominal, data) bits.
    #[must_use]
    pub const fn bits(&self) -> (u64, u64) {
        (self.nominal_bits, self.data_bits)
    }

    /// Estimated load in percent of the bus capacity over `elapsed`, capped
    /// at 100 (an estimate above 100 means the bit rate or stuffing model
    /// does not fit the traffic).
    ///
    /// `None` when the interval is empty, the nominal rate is zero, or data
    /// phase bits were observed but no data rate is known.
    #[must_use]
    pub fn load_percent(&self, elapsed: Duration, rates: BusBitrates) -> Option<f64> {
        if elapsed.is_zero() || rates.nominal == 0 {
            return None;
        }
        let mut busy = self.nominal_bits as f64 / f64::from(rates.nominal);
        if self.data_bits > 0 {
            let data = rates.data.filter(|rate| *rate != 0)?;
            busy += self.data_bits as f64 / f64::from(data);
        }
        Some((busy / elapsed.as_secs_f64() * 100.0).min(100.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::can::{CanFrameFlags, CanId};

    fn classic(id: CanId, bytes: usize, remote: bool) -> CanFrame {
        let flags = CanFrameFlags {
            remote,
            ..CanFrameFlags::CLASSIC
        };
        let payload = vec![0; if remote { 0 } else { bytes }];
        CanFrame::new(id, flags, bytes as u8, &payload).unwrap()
    }

    fn fd(id: CanId, dlc: u8, bytes: usize, brs: bool) -> CanFrame {
        let flags = CanFrameFlags {
            bit_rate_switch: brs,
            ..CanFrameFlags::FD
        };
        CanFrame::new(id, flags, dlc, &vec![0; bytes]).unwrap()
    }

    fn bits(frame: &CanFrame, stuffing: StuffEstimate) -> (u32, u32) {
        let bits = FrameBits::of(frame, stuffing);
        (bits.nominal, bits.data)
    }

    #[test]
    fn classic_lengths_match_published_values() {
        let std = CanId::standard(0x123).unwrap();
        let ext = CanId::extended(0x123).unwrap();
        // Worst case with IFS: 135 (8 B std), 160 (8 B ext), 55 (0 B std), 80 (0 B ext).
        assert_eq!(
            bits(&classic(std, 8, false), StuffEstimate::WorstCase).0,
            135
        );
        assert_eq!(
            bits(&classic(ext, 8, false), StuffEstimate::WorstCase).0,
            160
        );
        assert_eq!(
            bits(&classic(std, 0, false), StuffEstimate::WorstCase).0,
            55
        );
        assert_eq!(
            bits(&classic(ext, 0, false), StuffEstimate::WorstCase).0,
            80
        );
        // Unstuffed: 47 + 8n and 67 + 8n.
        assert_eq!(bits(&classic(std, 8, false), StuffEstimate::None).0, 111);
        assert_eq!(bits(&classic(ext, 3, false), StuffEstimate::None).0, 91);
        // Nominal: half the worst-case stuffing (12 of 24, 4 of 8).
        assert_eq!(bits(&classic(std, 8, false), StuffEstimate::Nominal).0, 123);
        assert_eq!(
            bits(&classic(std, 0, false), StuffEstimate::default()).0,
            51
        );
    }

    #[test]
    fn remote_frames_carry_no_payload_bits() {
        let std = CanId::standard(1).unwrap();
        assert_eq!(
            bits(&classic(std, 8, true), StuffEstimate::None),
            bits(&classic(std, 0, false), StuffEstimate::None)
        );
    }

    #[test]
    fn fd_frame_with_brs_splits_phases() {
        // 11-bit ID, 8 B, BRS. Arbitration region 17, payload region 69,
        // g = 86, worst 21, nominal 10; data share 10 * 69 / 86 = 8.
        // nominal = 17 + 2 + 12 = 31; data = 69 + 8 + 27 + 1 = 105.
        let frame = fd(CanId::standard(1).unwrap(), 8, 8, true);
        assert_eq!(bits(&frame, StuffEstimate::Nominal), (31, 105));
        // No stuffing: 17 + 12 = 29 and 69 + 27 + 1 = 97.
        assert_eq!(bits(&frame, StuffEstimate::None), (29, 97));
    }

    #[test]
    fn fd_without_brs_is_all_nominal_and_crc21_starts_above_16_bytes() {
        let small = fd(CanId::standard(1).unwrap(), 8, 8, false);
        // 86 region + 0 stuff + 27 + 1 + 12 = 126.
        assert_eq!(bits(&small, StuffEstimate::None), (126, 0));
        // 29-bit ID, 64 B, BRS, no stuffing: nominal 36 + 12 = 48;
        // data 5 + 512 + 32 + 1 = 550.
        let big = fd(CanId::extended(1).unwrap(), 15, 64, true);
        assert_eq!(bits(&big, StuffEstimate::None), (48, 550));
        // 16 B still uses CRC17, 20 B uses CRC21.
        let sixteen = fd(CanId::standard(1).unwrap(), 10, 16, true);
        assert_eq!(bits(&sixteen, StuffEstimate::None).1, 5 + 128 + 27 + 1);
        let twenty = fd(CanId::standard(1).unwrap(), 11, 20, true);
        assert_eq!(bits(&twenty, StuffEstimate::None).1, 5 + 160 + 32 + 1);
    }

    #[test]
    fn classic_load_over_one_second() {
        let frame = classic(CanId::standard(1).unwrap(), 8, false);
        let mut accumulator = BusLoadAccumulator::default();
        for _ in 0..1000 {
            accumulator.add(FrameBits::of(&frame, StuffEstimate::Nominal));
        }
        let rates = BusBitrates {
            nominal: 500_000,
            data: None,
        };
        // 1000 * 123 bits / 500 kbit/s = 24.6 %.
        let load = accumulator.load_percent(Duration::from_secs(1), rates);
        assert!((load.unwrap() - 24.6).abs() < 1e-9);
        // The same bits over half a second are twice the load.
        let load = accumulator.load_percent(Duration::from_millis(500), rates);
        assert!((load.unwrap() - 49.2).abs() < 1e-9);
    }

    #[test]
    fn fd_load_uses_both_rates_and_needs_the_data_rate() {
        let frame = fd(CanId::standard(1).unwrap(), 8, 8, true);
        let mut accumulator = BusLoadAccumulator::default();
        for _ in 0..1000 {
            accumulator.add(FrameBits::of(&frame, StuffEstimate::Nominal));
        }
        let rates = BusBitrates {
            nominal: 500_000,
            data: Some(2_000_000),
        };
        // 1000 * (31 / 500k + 105 / 2M) = 0.1145 s per second.
        let load = accumulator
            .load_percent(Duration::from_secs(1), rates)
            .unwrap();
        assert!((load - 11.45).abs() < 1e-9);
        let no_data_rate = BusBitrates {
            data: None,
            ..rates
        };
        assert_eq!(
            accumulator.load_percent(Duration::from_secs(1), no_data_rate),
            None
        );
    }

    #[test]
    fn unavailable_or_capped_cases() {
        let mut accumulator = BusLoadAccumulator::default();
        let frame = classic(CanId::standard(1).unwrap(), 8, false);
        for _ in 0..10_000 {
            accumulator.add(FrameBits::of(&frame, StuffEstimate::WorstCase));
        }
        let rates = BusBitrates {
            nominal: 500_000,
            data: None,
        };
        assert_eq!(accumulator.load_percent(Duration::ZERO, rates), None);
        let zero = BusBitrates {
            nominal: 0,
            ..rates
        };
        assert_eq!(accumulator.load_percent(Duration::from_secs(1), zero), None);
        // 1.35 Mbit in one second on a 500 kbit/s bus is capped.
        assert_eq!(
            accumulator.load_percent(Duration::from_secs(1), rates),
            Some(100.0)
        );
        assert_eq!(accumulator.take().bits(), (1_350_000, 0));
        assert_eq!(accumulator.bits(), (0, 0));
    }
}
