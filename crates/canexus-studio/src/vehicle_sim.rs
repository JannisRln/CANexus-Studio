//! Simulated vehicle network for the "Virtual vehicle" capture source.
//!
//! Periodic Classic CAN messages on CAN 1 and a CAN FD message on CAN 2,
//! described by the bundled `assets/demo-project/demo-vehicle.dbc`. Every
//! signal is a pure function of the virtual capture time and the engine
//! model of [`crate::virtual_xcp`], so the decoded bus signals agree with the
//! values the simulated ECU serves over XCP. The data is fabricated and
//! describes no real vehicle.

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::ChannelId,
};

use crate::virtual_xcp::{model, EngineState};

/// The demo DBC that describes every message of this bus.
pub(crate) const DEMO_VEHICLE_DBC: &str = include_str!("../assets/demo-project/demo-vehicle.dbc");

/// Classic CAN powertrain and body bus.
const CAN1: ChannelId = ChannelId::new(0);
/// CAN FD chassis bus.
const CAN2: ChannelId = ChannelId::new(1);

#[derive(Clone, Copy, Debug)]
enum Message {
    EngineData,
    VehicleSpeed,
    BodyStatus,
    Battery,
    Diagnostics,
    WheelSpeeds,
}

impl Message {
    const ALL: [Self; 6] = [
        Self::EngineData,
        Self::VehicleSpeed,
        Self::BodyStatus,
        Self::Battery,
        Self::Diagnostics,
        Self::WheelSpeeds,
    ];

    const fn period_ms(self) -> u64 {
        match self {
            Self::EngineData => 10,
            Self::VehicleSpeed | Self::WheelSpeeds => 20,
            Self::BodyStatus | Self::Battery => 100,
            Self::Diagnostics => 200,
        }
    }

    /// Phase offset so messages of one period do not share a millisecond.
    const fn offset_ms(self) -> u64 {
        match self {
            Self::EngineData => 0,
            Self::VehicleSpeed => 3,
            Self::BodyStatus => 5,
            Self::Battery => 7,
            Self::Diagnostics => 9,
            Self::WheelSpeeds => 11,
        }
    }
}

/// Most frames produced per call, so a stalled worker catches up gradually.
const MAX_FRAMES_PER_PASS: usize = 64;

/// Schedules and encodes the simulated messages.
#[derive(Debug)]
pub(crate) struct VehicleBus {
    /// Index of the next transmission per message.
    next: [u64; 6],
}

impl VehicleBus {
    pub(crate) const fn new() -> Self {
        Self { next: [0; 6] }
    }

    fn due_ms(&self, index: usize) -> u64 {
        let message = Message::ALL[index];
        self.next[index] * message.period_ms() + message.offset_ms()
    }

    /// Virtual time of the next due message.
    pub(crate) fn next_due(&self) -> Duration {
        let ms = (0..Message::ALL.len())
            .map(|index| self.due_ms(index))
            .min()
            .unwrap_or(0);
        Duration::from_millis(ms)
    }

    /// Emits every message due up to `now` in time order with its virtual
    /// millisecond tick. `fan_on_c` is the ECU's calibrated fan threshold.
    pub(crate) fn poll(
        &mut self,
        now: Duration,
        fan_on_c: f64,
        mut emit: impl FnMut(u64, ChannelId, CanFrame),
    ) {
        let now_ms = u64::try_from(now.as_millis()).unwrap_or(u64::MAX);
        for _ in 0..MAX_FRAMES_PER_PASS {
            let Some(index) = (0..Message::ALL.len())
                .filter(|&index| self.due_ms(index) <= now_ms)
                .min_by_key(|&index| self.due_ms(index))
            else {
                return;
            };
            let at = self.due_ms(index);
            let counter = self.next[index];
            self.next[index] += 1;
            let (channel, frame) = encode(Message::ALL[index], at, counter, fan_on_c);
            emit(at, channel, frame);
        }
    }
}

fn put_u16(data: &mut [u8], at: usize, value: u16) {
    data[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_i16(data: &mut [u8], at: usize, value: i16) {
    data[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn scaled(value: f64, factor: f64) -> f64 {
    (value / factor).round()
}

fn encode(message: Message, at_ms: u64, counter: u64, fan_on_c: f64) -> (ChannelId, CanFrame) {
    let t = at_ms as f64 / 1000.0;
    let state = model(t, fan_on_c);
    let alive = (counter % 16) as u8;
    let classic = |id: u16, data: &[u8]| {
        CanFrame::new(
            CanId::standard(id).expect("11-bit demo ID"),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .expect("valid demo frame")
    };
    match message {
        Message::EngineData => {
            let mut data = [0_u8; 8];
            put_u16(&mut data, 0, state.rpm);
            data[2] = scaled(f64::from(state.throttle), 0.4) as u8;
            data[3] = (f64::from(state.coolant_dc) / 10.0 + 40.0)
                .round()
                .clamp(0.0, 255.0) as u8;
            data[4] = state.gear & 0x0f | u8::from(state.fan) << 4 | u8::from(state.rpm > 0) << 5;
            data[7] = alive;
            (CAN1, classic(0x0c8, &data))
        }
        Message::VehicleSpeed => {
            let mut data = [0_u8; 8];
            put_u16(&mut data, 0, scaled(f64::from(state.speed), 0.01) as u16);
            let accel = acceleration(t, fan_on_c);
            put_i16(
                &mut data,
                2,
                scaled(accel, 0.001).clamp(-32768.0, 32767.0) as i16,
            );
            data[4] = u8::from(accel < -0.5);
            data[7] = alive;
            (CAN1, classic(0x1f0, &data))
        }
        Message::BodyStatus => {
            let cycle = t % 60.0;
            let parked = state.speed < 0.5;
            let door = parked && cycle < 3.0;
            // Left turn signal before the coast-down, blinking at 1.5 Hz.
            let blink = ((t * 3.0) as u64).is_multiple_of(2);
            let turn = if (43.0..47.0).contains(&cycle) && blink {
                1
            } else {
                0
            };
            let lights = if parked { 1 } else { 2 };
            let mode = ((t / 60.0) as u64 % 3) as u8;
            let ambient = 18.0 + 2.0 * (t / 300.0).sin();
            let data = [
                u8::from(door) | lights << 2 | turn << 4,
                mode,
                scaled(ambient + 40.0, 0.5) as u8,
                0,
            ];
            (CAN1, classic(0x2a0, &data))
        }
        Message::Battery => {
            let mut data = [0_u8; 8];
            put_u16(&mut data, 0, scaled(f64::from(state.battery), 0.001) as u16);
            let current = if state.rpm > 1000 { 12.0 } else { -18.0 } + 3.0 * (t * 0.8).sin();
            put_i16(&mut data, 2, scaled(current, 0.1) as i16);
            data[4] = scaled(82.0 - (t / 600.0).min(10.0), 0.5) as u8;
            (CAN1, classic(0x3e8, &data))
        }
        Message::Diagnostics => {
            let mut data = [0_u8; 8];
            let page = (counter % 3) as u8;
            data[0] = page;
            match page {
                0 => {
                    let oil = 1.2 + f64::from(state.rpm) / 6500.0 * 3.5;
                    put_u16(&mut data, 1, scaled(oil, 0.01) as u16);
                }
                1 => data[1] = (f64::from(state.coolant_dc) / 10.0 + 5.0 + 40.0) as u8,
                _ => data[1] = (25.0 + f64::from(state.throttle) * 0.1 + 40.0) as u8,
            }
            (CAN1, classic(0x640, &data))
        }
        Message::WheelSpeeds => (CAN2, wheel_speeds(t, &state)),
    }
}

fn acceleration(t: f64, fan_on_c: f64) -> f64 {
    let before = f64::from(model((t - 0.1).max(0.0), fan_on_c).speed);
    let after = f64::from(model(t + 0.1, fan_on_c).speed);
    (after - before) / 0.2 / 3.6
}

fn wheel_speeds(t: f64, state: &EngineState) -> CanFrame {
    let mut data = [0_u8; 32];
    let speed = f64::from(state.speed);
    let steering = 25.0 * (t * 0.35).sin() * (speed / 110.0);
    let yaw = steering * speed / 400.0;
    for (index, slip) in [1.0, 1.002, 0.998, 1.001].into_iter().enumerate() {
        let side = if index % 2 == 0 { -1.0 } else { 1.0 };
        let wheel = speed * slip * (1.0 + side * yaw / 900.0);
        put_u16(&mut data, index * 2, scaled(wheel.max(0.0), 0.01) as u16);
    }
    put_i16(&mut data, 8, scaled(yaw, 0.01) as i16);
    put_i16(&mut data, 10, scaled(steering, 0.1) as i16);
    let flags = CanFrameFlags {
        bit_rate_switch: true,
        ..CanFrameFlags::FD
    };
    // DLC 13 encodes 32 data bytes.
    CanFrame::new(
        CanId::standard(0x500).expect("11-bit demo ID"),
        flags,
        13,
        &data,
    )
    .expect("valid demo FD frame")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtual_xcp::DEFAULT_FAN_ON_C;

    #[test]
    fn schedule_is_ordered_periodic_and_bounded() {
        let mut bus = VehicleBus::new();
        let mut frames = Vec::new();
        bus.poll(
            Duration::from_millis(100),
            DEFAULT_FAN_ON_C,
            |at, channel, frame| {
                frames.push((at, channel, frame.id().raw()));
            },
        );
        assert!(frames.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        let count = |id| frames.iter().filter(|frame| frame.2 == id).count();
        assert_eq!(count(0x0c8), 11);
        assert_eq!(count(0x1f0), 5);
        assert_eq!(count(0x500), 5);
        assert_eq!(count(0x2a0), 1);
        assert!(frames
            .iter()
            .all(|f| f.1 == if f.2 == 0x500 { CAN2 } else { CAN1 }));
        assert_eq!(bus.next_due(), Duration::from_millis(103));
        let mut late = 0;
        bus.poll(Duration::from_secs(3600), DEFAULT_FAN_ON_C, |_, _, _| {
            late += 1
        });
        assert_eq!(late, MAX_FRAMES_PER_PASS);
    }

    #[test]
    fn every_frame_decodes_with_the_demo_dbc() {
        use crate::dbc_library::{import_text, ChannelScope, DbcSlot};
        use crate::trace_signals::{decode_frame, FrameSignals};
        use canexus_core::{
            dbc::DbcSourceId,
            event::{EventDirection, Observed, RawEventId},
            time::{
                ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality,
                TimestampResolution,
            },
            SourceId,
        };
        let entry = import_text(
            DbcSourceId::new(1),
            "demo-vehicle.dbc".into(),
            None,
            DEMO_VEHICLE_DBC,
            false,
        )
        .expect("demo DBC imports");
        let slots = vec![DbcSlot {
            entry: std::sync::Arc::new(entry),
            scope: ChannelScope::All,
            enabled: true,
        }];
        let mut bus = VehicleBus::new();
        let mut checked = 0;
        let mut decode = |channel: ChannelId, frame: CanFrame| {
            let id = frame.id().raw();
            let event = Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    sequence: 1,
                },
                channel,
                timestamp: EventTimestamp::new(
                    0,
                    ClockDomainId::new(0),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                direction: EventDirection::Rx,
                value: frame,
            };
            match decode_frame(&slots, &event, 64) {
                FrameSignals::Matched {
                    frame_error,
                    entries,
                    ..
                } => {
                    assert!(frame_error.is_none(), "{id:X}: {frame_error:?}");
                    assert!(!entries.is_empty());
                    assert!(
                        entries.iter().all(|entry| entry.outcome.is_ok()),
                        "{id:X}: {entries:?}"
                    );
                    checked += 1;
                }
                FrameSignals::NoMatch => panic!("{id:X} not decoded"),
            }
        };
        // One full drive cycle in 10 ms worker steps.
        for step in 1..=6_000 {
            bus.poll(
                Duration::from_millis(step * 10),
                DEFAULT_FAN_ON_C,
                |_, channel, frame| {
                    decode(channel, frame);
                },
            );
        }
        // Up to t = 60 s: 6001 + 3000 + 3000 + 600 + 600 + 300 messages.
        assert_eq!(checked, 13_501);
    }

    #[test]
    fn bus_signals_follow_the_engine_model() {
        let (_, frame) = encode(Message::EngineData, 35_000, 0, DEFAULT_FAN_ON_C);
        let state = model(35.0, DEFAULT_FAN_ON_C);
        assert_eq!(
            u16::from_le_bytes([frame.data()[0], frame.data()[1]]),
            state.rpm
        );
        let (_, frame) = encode(Message::VehicleSpeed, 35_000, 0, DEFAULT_FAN_ON_C);
        let speed = f64::from(u16::from_le_bytes([frame.data()[0], frame.data()[1]])) * 0.01;
        assert!((speed - f64::from(state.speed)).abs() < 0.01);
    }

    #[test]
    fn virtual_vehicle_capture_streams_both_buses() {
        use crate::{
            capture::{manual_profile, Capture, CaptureSource, PageRequests, Snapshot},
            recording_ui::RecordingUi,
        };
        use canexus_core::ingest::ResourceManager;
        use std::{
            sync::{Arc, Mutex},
            thread,
            time::Instant,
        };
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let mut capture = Capture::start_with_source(
            Arc::clone(&snapshot),
            ResourceManager::new(manual_profile(32).unwrap()),
            Arc::new(Mutex::new(PageRequests::default())),
            RecordingUi::new().tap(),
            None,
            None,
            CaptureSource::VirtualVehicle,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let ids = loop {
            let rows = snapshot.lock().unwrap().rows.clone();
            let ids: Vec<_> = rows
                .iter()
                .map(|row| (row.channel, row.value.id().raw()))
                .collect();
            if ids.contains(&(CAN2, 0x500)) && ids.contains(&(CAN1, 0x1f0)) {
                break ids;
            }
            assert!(Instant::now() < deadline, "no vehicle traffic: {ids:?}");
            thread::sleep(Duration::from_millis(10));
        };
        // The fixed demo fixtures are replaced, not mixed in.
        assert!(ids.iter().all(|(_, id)| *id != 0x123));
        capture.stop();
    }
}
