//! Deterministic signal values for the virtual demo traffic.
//!
//! Only the 64-byte CAN FD frame `0x1ABCDE` varies. The Classic frame `0x123`
//! stays `12 34` and bytes 0..2 / 7.. of the FD frame stay `A5`, because the
//! trace data filters and packaging checks depend on those patterns. The
//! varying bytes are kept away from the `12 34` window so that data filter
//! never matches the FD frame. The matching signal definitions live in
//! `assets/demo.dbc`. Every value is a pure function of the virtual tick
//! (milliseconds), so identical times give identical frames.

use canexus_core::{
    can::{CanFormat, CanFrame},
    virtual_can::VirtualCanFixture,
};

/// Extended identifier of the varying FD frame.
const FD_ID: u32 = 0x1abcde;
/// Sine period of `FdWord` in virtual milliseconds.
const WORD_PERIOD_MS: u64 = 20_000;
/// Triangle period of `FdTriangle` in virtual milliseconds.
const TRIANGLE_PERIOD_MS: u64 = 12_000;
/// Nominal FD frame period; one counter step per frame.
const FRAME_PERIOD_MS: u64 = 300;
/// Frames per `FdFlag` half period.
const FLAG_FRAMES: u64 = 4;

/// Builds the 64-byte FD payload for virtual time `tick_ms`.
///
/// Layout: `A5 A5`, `FdWord` (u16 LE, sine, 0x5000..=0xB000), `FdCounter`
/// (rolling u8), `FdFlag` (bit 0, toggles), `FdTriangle` (u8), then `A5`.
#[must_use]
pub fn fd_payload(tick_ms: u64) -> [u8; 64] {
    let mut data = [0xa5_u8; 64];
    let phase = (tick_ms % WORD_PERIOD_MS) as f64 / WORD_PERIOD_MS as f64;
    let wave = (phase * std::f64::consts::TAU).sin();
    let word = (0x8000_i32 + (f64::from(0x3000_i32) * wave).round() as i32) as u16;
    data[2..4].copy_from_slice(&word.to_le_bytes());
    let frame = tick_ms / FRAME_PERIOD_MS;
    data[4] = frame as u8;
    data[5] = u8::from((frame / FLAG_FRAMES) % 2 == 1);
    let ramp = tick_ms % TRIANGLE_PERIOD_MS;
    let half = TRIANGLE_PERIOD_MS / 2;
    let level = if ramp < half {
        ramp
    } else {
        TRIANGLE_PERIOD_MS - ramp
    };
    data[6] = (level * 255 / half) as u8;
    data
}

/// Replaces the payload of the demo FD frame by its time-dependent value;
/// every other fixture, and the frame's ID, flags and DLC, stay unchanged.
#[must_use]
pub fn animate(mut fixture: VirtualCanFixture) -> VirtualCanFixture {
    let frame = fixture.frame;
    let flags = frame.flags();
    if frame.id().raw() == FD_ID && flags.format == CanFormat::Fd {
        if let Ok(varied) =
            CanFrame::new(frame.id(), flags, frame.dlc(), &fd_payload(fixture.at_tick))
        {
            fixture.frame = varied;
        }
    }
    fixture
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbc_library::{import_text, ChannelScope, DbcLibrary, DEMO_DBC};
    use canexus_core::virtual_can::fixtures;

    fn fd_fixture(tick: u64) -> VirtualCanFixture {
        let mut fixture = fixtures::mixed_classic_fd()[1];
        fixture.at_tick = tick;
        animate(fixture)
    }

    #[test]
    fn frames_are_deterministic_and_keep_identity_and_shape() {
        let base = fixtures::mixed_classic_fd()[1];
        for tick in [0, 75, 375, 9_975, 123_456] {
            let (a, b) = (fd_fixture(tick), fd_fixture(tick));
            assert_eq!(a.frame, b.frame);
            assert_eq!(a.frame.id(), base.frame.id());
            assert_eq!(a.frame.flags(), base.frame.flags());
            assert_eq!(a.frame.dlc(), 15);
            assert_eq!(a.frame.data().len(), 64);
            assert_eq!(&a.frame.data()[..2], &[0xa5, 0xa5]);
            assert!(a.frame.data()[7..].iter().all(|&b| b == 0xa5));
        }
    }

    #[test]
    fn other_fixtures_are_unchanged() {
        for fixture in fixtures::mixed_classic_fd() {
            if fixture.frame.id().raw() != FD_ID {
                assert_eq!(animate(fixture).frame, fixture.frame);
            }
        }
    }

    #[test]
    fn payload_never_contains_the_classic_data_pattern() {
        for tick in (0..60_000).step_by(75) {
            let data = fd_payload(tick);
            assert!(!data.windows(2).any(|w| w == [0x12, 0x34]), "tick {tick}");
        }
    }

    #[test]
    fn demo_dbc_decodes_varying_signals() {
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        let entry = import_text(id, "demo".into(), None, DEMO_DBC, false).unwrap();
        library.add(entry, ChannelScope::All).unwrap();
        let message = &library.slots()[0]
            .entry
            .messages
            .iter()
            .find(|m| m.message.name == "FdSensorBlock")
            .expect("FD message")
            .message;
        let mut seen: std::collections::BTreeMap<String, Vec<f64>> = Default::default();
        for step in 0..200_u64 {
            let frame = fd_fixture(75 + step * 300).frame;
            for signal in message.decode(&frame).expect("decodes") {
                seen.entry(signal.signal.name.clone())
                    .or_default()
                    .push(signal.physical);
            }
        }
        for name in ["FdWord", "FdCounter", "FdFlag", "FdTriangle"] {
            let (min, max) = seen[name]
                .iter()
                .fold((f64::MAX, f64::MIN), |(lo, hi), &v| (lo.min(v), hi.max(v)));
            assert!(max > min, "{name} is flat");
        }
        assert!(seen["FdWord"].iter().all(|v| (2048.0..=4506.0).contains(v)));
        assert!(seen["FdTemp"].iter().all(|&v| (v - 125.0).abs() < 1e-9));
    }
}
