//! Simulated XCP ECU on the virtual CAN bus (demo bench, no hardware).
//!
//! The virtual capture hosts one [`SimEcu`] on [`CHANNEL`]. Requests the
//! transmit engine sends to [`MASTER_ID`] are answered on [`SLAVE_ID`], and a
//! started dynamic DAQ list produces DTOs every event period. The ECU memory
//! follows the bundled demo firmware image `assets/demo-firmware/demo_ecu.elf`
//! (TriCore TC3xx layout: data in DSPR0 at 0x7000_0000, constants and the
//! EPK in cached PFLASH at 0x8000_0000, DWARF 2, no GNU build ID, like a
//! HighTec GCC build), so the regular XCP workflow resolves its symbols,
//! verifies the EPK at [`EPK_ADDRESS`] with SHORT_UPLOAD and configures DAQ
//! exactly as it would on a physical ECU. A deterministic engine model
//! updates the measurement variables from the virtual time.
//!
//! Only the in-process virtual bus reaches this simulator. It never opens a
//! device and grants no permission: XCP still needs the armed capture and
//! the explicit route and allocation confirmations.

use std::time::Duration;

use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    event::ChannelId,
    xcp::{
        identity::elf_read_only_bytes,
        sim_ecu::{SimConfig, SimEcu, SimRegion},
        ByteOrder,
    },
};

/// Bundled demo firmware image whose symbols the simulator serves.
pub(crate) const DEMO_ELF: &[u8] = include_bytes!("../assets/demo-firmware/demo_ecu.elf");
/// Virtual channel of the simulated ECU (shown as CAN 1).
pub(crate) const CHANNEL: ChannelId = ChannelId::new(0);
/// XCP request identifier (master to slave), 11 bit.
pub(crate) const MASTER_ID: u16 = 0x7f0;
/// XCP response and DTO identifier (slave to master), 11 bit.
pub(crate) const SLAVE_ID: u16 = 0x7f1;
/// EPK string (`epk`) of the demo firmware in PFLASH (A2L `ADDR_EPK`).
pub(crate) const EPK_ADDRESS: u32 = 0x8000_0014;
/// Size of the `epk` object in bytes (NUL padded).
pub(crate) const EPK_LENGTH: usize = 32;
/// DAQ event channels of the demo ECU: 0 = 10 ms task, 1 = 100 ms task,
/// 2 = 1 ms task (A2L EVENT order of the demo project).
/// DAQ memory of the simulated ECU: as many packets as XCP can tell apart.
const MAX_ODTS: u8 = 252;
pub(crate) const EVENT_PERIODS_MS: &[u8] = &[10, 100, 1];
/// Most DAQ event periods served per worker pass after a stall.
const MAX_EVENTS_PER_PASS: usize = 4;

/// Data scratchpad RAM (DSPR0) of the demo firmware (`.data`, `.bss`,
/// calibration arrays, pointers and axes).
pub(crate) const RAM_BASE: u32 = 0x7000_0000;
pub(crate) const RAM_LEN: usize = 0x152;
/// Program flash with code, `cal_idle_rpm` and the EPK.
const FLASH_BASE: u32 = 0x8000_0000;
const FLASH_LEN: usize = 0x34;

// Addresses of the demo firmware symbols; `symbols_match_the_demo_elf`
// checks them against the bundled image.
const ENGINE_SPEED_RPM: u32 = 0x7000_0000;
const COOLANT_TEMP_DC: u32 = 0x7000_0002;
const THROTTLE_PCT: u32 = 0x7000_0004;
const GEAR: u32 = 0x7000_0005;
const BATTERY_VOLTAGE_V: u32 = 0x7000_0008;
const LAMBDA_PPM: u32 = 0x7000_000c;
pub(crate) const DEFAULT_FAN_ON_C: f64 = 95.0;
const CAL_FAN_ON_TEMP_C: u32 = 0x7000_0010;
const VEHICLE_SPEED_KMH: u32 = 0x7000_0014;
const TASK_COUNTER_10MS: u32 = 0x7000_0018;
const FAN_ACTIVE: u32 = 0x7000_001c;
/// Calibration arrays and their initial values in the firmware.
const CAL_BOOST_CURVE_HPA: u32 = 0x7000_0020;
const BOOST_CURVE_HPA: [u16; 8] = [1000, 1080, 1220, 1410, 1600, 1720, 1680, 1550];
const CAL_IGNITION_MAP_DDEG: u32 = 0x7000_0030;
const IGNITION_MAP_DDEG: [[i16; 8]; 6] = [
    [120, 160, 210, 260, 300, 330, 345, 350],
    [110, 150, 200, 250, 290, 320, 335, 340],
    [90, 130, 180, 225, 265, 295, 310, 315],
    [60, 100, 145, 190, 230, 260, 275, 280],
    [30, 65, 110, 150, 190, 220, 235, 240],
    [-10, 25, 70, 110, 145, 175, 190, 200],
];
const CAL_INJECTOR_TRIM: u32 = 0x7000_0090;
const INJECTOR_TRIM: [f32; 4] = [1.0, 0.98, 1.015, 1.0];
/// Linked list of faults and the pointer to its first entry.
const FAULT_MEMORY: u32 = 0x7000_00a0;
const FAULT_ENTRY_LEN: u32 = 12;
const FAULT_LIST: u32 = 0x7000_00c4;
/// Data of every gear and the pointer to that of the engaged one.
const GEAR_TABLE: u32 = 0x7000_00c8;
const GEAR_DATA_LEN: u32 = 8;
const GEARS: [(f32, u16, u16); 6] = [
    (0.0, 0, 0),
    (3.82, 3200, 0),
    (2.20, 3000, 1400),
    (1.52, 2900, 1500),
    (1.22, 2800, 1600),
    (1.02, 0, 1700),
];
const ACTIVE_GEAR: u32 = 0x7000_00f8;
/// A pointer this variant leaves null, and one to a function.
const KNOCK_MAP: u32 = 0x7000_00fc;
const IDLE_HOOK: u32 = 0x7000_0100;
/// Axes of the calibration arrays.
const CAL_SPEED_AXIS_RPM: u32 = 0x7000_0104;
const SPEED_AXIS_RPM: [u16; 8] = [500, 1000, 1500, 2000, 3000, 4000, 5000, 6500];
const CAL_LOAD_AXIS_PCT: u32 = 0x7000_0114;
const LOAD_AXIS_PCT: [u8; 6] = [10, 25, 40, 60, 80, 100];
/// A map stored together with its axes.
const CAL_TORQUE_MAP: u32 = 0x7000_011a;
const TORQUE_SPEED_RPM: [u16; 5] = [800, 1500, 2500, 4000, 6000];
const TORQUE_LOAD_PCT: [u8; 4] = [10, 40, 70, 100];
const TORQUE_DNM: [[u16; 5]; 4] = [
    [120, 180, 210, 190, 140],
    [480, 640, 720, 690, 560],
    [850, 1120, 1290, 1240, 1010],
    [1100, 1480, 1760, 1690, 1380],
];
const START: u32 = 0x8000_0001;
const CAL_IDLE_RPM: u32 = 0x8000_0010;

#[cfg(test)]
thread_local! {
    /// DAQ memory of the ECU in captures that this test thread starts.
    pub(crate) static DAQ_ROOM: std::cell::Cell<u8> = const { std::cell::Cell::new(MAX_ODTS) };
}

fn daq_room() -> u8 {
    #[cfg(test)]
    return DAQ_ROOM.get();
    #[cfg(not(test))]
    MAX_ODTS
}

/// One simulated ECU and its CAN route.
#[derive(Debug)]
pub(crate) struct VirtualXcpEcu {
    sim: SimEcu,
    master: CanId,
    slave: CanId,
}

impl VirtualXcpEcu {
    /// Builds the simulator from the bundled firmware image.
    pub(crate) fn new() -> Result<Self, String> {
        // Flash holds exactly the ELF's read-only bytes, so the EPK and
        // `cal_idle_rpm` the ECU reports match the bundled image.
        let mut flash = Vec::with_capacity(FLASH_LEN);
        for (address, length) in [(FLASH_BASE, 0x10), (CAL_IDLE_RPM, FLASH_LEN - 0x10)] {
            let bytes = elf_read_only_bytes(DEMO_ELF, u64::from(address), length)
                .map_err(|error| format!("Demo firmware: {error:?}"))?
                .ok_or("Demo firmware flash layout changed")?;
            flash.extend_from_slice(bytes);
        }
        let sim = SimEcu::new(
            SimConfig {
                byte_order: ByteOrder::LittleEndian,
                max_cto: 8,
                max_dto: 8,
                event_periods_ms: EVENT_PERIODS_MS,
                max_odts: daq_room(),
            },
            vec![
                SimRegion {
                    extension: 0,
                    base: FLASH_BASE,
                    data: flash,
                    writable: false,
                },
                SimRegion {
                    extension: 0,
                    base: RAM_BASE,
                    data: vec![0; RAM_LEN],
                    writable: true,
                },
            ],
        )
        .map_err(|error| format!("Virtual XCP ECU: {error:?}"))?;
        let mut ecu = Self {
            sim,
            master: CanId::standard(MASTER_ID).ok_or("Invalid XCP master ID")?,
            slave: CanId::standard(SLAVE_ID).ok_or("Invalid XCP slave ID")?,
        };
        ecu.sim.write(0, CAL_FAN_ON_TEMP_C, &95.0_f32.to_le_bytes());
        for (address, bytes) in calibration_arrays().into_iter().chain(pointer_data()) {
            ecu.sim.write(0, address, &bytes);
        }
        ecu.update(Duration::ZERO);
        Ok(ecu)
    }

    /// Answers one transmitted frame addressed to the ECU.
    pub(crate) fn on_tx(
        &mut self,
        channel: ChannelId,
        frame: &CanFrame,
        now: Duration,
    ) -> Option<CanFrame> {
        if channel != CHANNEL
            || frame.id() != self.master
            || frame.flags().format != CanFormat::Classic
        {
            return None;
        }
        self.update(now);
        let response = self.sim.process(frame.data(), micros(now))?;
        self.frame(&response)
    }

    /// Emits the DTOs of every DAQ event due up to `now`.
    pub(crate) fn tick(&mut self, now: Duration, mut emit: impl FnMut(CanFrame)) {
        if self.sim.next_event().is_none_or(|due| micros(now) < due) {
            return;
        }
        self.update(now);
        let mut frames = Vec::new();
        self.sim.tick(micros(now), MAX_EVENTS_PER_PASS, |dto| {
            frames.push(dto.to_vec())
        });
        for dto in frames {
            if let Some(frame) = self.frame(&dto) {
                emit(frame);
            }
        }
    }

    /// Fan threshold currently calibrated in ECU memory (`cal_fan_on_temp_c`).
    pub(crate) fn fan_on_c(&self) -> f64 {
        self.sim
            .read(0, CAL_FAN_ON_TEMP_C, 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(|bytes: [u8; 4]| f64::from(f32::from_le_bytes(bytes)))
            .filter(|value| value.is_finite())
            .unwrap_or(DEFAULT_FAN_ON_C)
    }

    /// Next DAQ event while a list runs.
    pub(crate) fn next_wake(&self) -> Option<Duration> {
        self.sim.next_event().map(Duration::from_micros)
    }

    fn frame(&self, bytes: &[u8]) -> Option<CanFrame> {
        CanFrame::new(self.slave, CanFrameFlags::CLASSIC, bytes.len() as u8, bytes).ok()
    }

    /// Writes the engine model for virtual time `now` into ECU memory. The
    /// fan threshold is read back from memory, so a calibration write to
    /// `cal_fan_on_temp_c` changes the simulated behavior.
    fn update(&mut self, now: Duration) {
        let state = model(now.as_secs_f64(), self.fan_on_c());
        let sim = &mut self.sim;
        sim.write(0, ENGINE_SPEED_RPM, &state.rpm.to_le_bytes());
        sim.write(0, COOLANT_TEMP_DC, &state.coolant_dc.to_le_bytes());
        sim.write(0, THROTTLE_PCT, &[state.throttle]);
        sim.write(0, GEAR, &[state.gear]);
        sim.write(0, BATTERY_VOLTAGE_V, &state.battery.to_le_bytes());
        sim.write(0, LAMBDA_PPM, &state.lambda_ppm.to_le_bytes());
        sim.write(0, VEHICLE_SPEED_KMH, &state.speed.to_le_bytes());
        sim.write(0, TASK_COUNTER_10MS, &state.counter.to_le_bytes());
        sim.write(0, FAN_ACTIVE, &[u8::from(state.fan)]);
        let gear = GEAR_TABLE + GEAR_DATA_LEN * u32::from(state.gear);
        sim.write(0, ACTIVE_GEAR, &gear.to_le_bytes());
    }
}

fn micros(now: Duration) -> u64 {
    u64::try_from(now.as_micros()).unwrap_or(u64::MAX)
}

/// Simulated engine state at one instant, shared with the virtual vehicle
/// bus ([`crate::vehicle_sim`]) so bus signals and XCP measurements agree.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EngineState {
    pub(crate) rpm: u16,
    pub(crate) coolant_dc: i16,
    pub(crate) throttle: u8,
    pub(crate) gear: u8,
    pub(crate) battery: f32,
    pub(crate) lambda_ppm: i32,
    pub(crate) speed: f32,
    pub(crate) counter: u32,
    pub(crate) fan: bool,
}

/// Deterministic 60 s drive cycle: idle, acceleration through the gears,
/// cruise and coast-down. A pure function of time and the fan threshold.
pub(crate) fn model(t: f64, fan_on_c: f64) -> EngineState {
    let cycle = t % 60.0;
    let throttle = if cycle < 5.0 {
        0.0
    } else if cycle < 25.0 {
        35.0 + 30.0 * ((cycle - 5.0) / 20.0 * std::f64::consts::PI).sin()
    } else if cycle < 45.0 {
        22.0 + 4.0 * (cycle * 0.7).sin()
    } else {
        0.0
    };
    let speed = if cycle < 5.0 {
        0.0
    } else if cycle < 25.0 {
        110.0 * (cycle - 5.0) / 20.0
    } else if cycle < 45.0 {
        110.0 + 3.0 * (cycle * 0.4).sin()
    } else {
        110.0 * (1.0 - (cycle - 45.0) / 15.0)
    };
    let gear: u8 = match speed {
        s if s < 1.0 => 0,
        s if s < 20.0 => 1,
        s if s < 40.0 => 2,
        s if s < 60.0 => 3,
        s if s < 85.0 => 4,
        _ => 5,
    };
    let ratio = [0.0, 115.0, 70.0, 48.0, 37.0, 30.0][usize::from(gear)];
    let rpm = (800.0 + speed * ratio * 0.35 + throttle * 12.0).clamp(800.0, 6500.0);
    // Warm-up towards 100 °C; above the fan threshold the fan pulls the
    // temperature back towards it.
    let warm = 20.0 + 80.0 * (1.0 - (-t / 120.0).exp());
    let fan = warm > fan_on_c;
    let coolant = if fan {
        fan_on_c + (warm - fan_on_c) * 0.3
    } else {
        warm
    };
    let battery = if rpm > 1000.0 { 14.1 } else { 12.6 } + 0.05 * (t * 9.0).sin();
    let lambda = 1.0 + 0.03 * (t * 6.0).sin() - throttle * 0.0008;
    EngineState {
        rpm: rpm.round() as u16,
        coolant_dc: (coolant * 10.0).round() as i16,
        throttle: throttle.round().clamp(0.0, 100.0) as u8,
        gear,
        battery: battery as f32,
        lambda_ppm: (lambda * 1_000_000.0).round() as i32,
        speed: speed.max(0.0) as f32,
        counter: (t * 100.0) as u32,
        fan,
    }
}

/// Address and initial content of the calibration arrays.
fn calibration_arrays() -> [(u32, Vec<u8>); 6] {
    let words = |words: &[u16]| -> Vec<u8> {
        let bytes = words.iter().flat_map(|value| value.to_le_bytes());
        bytes.collect()
    };
    let torque = [
        vec![5, 4],
        words(&TORQUE_SPEED_RPM),
        TORQUE_LOAD_PCT.into(),
        words(TORQUE_DNM.as_flattened()),
    ];
    [
        (
            CAL_BOOST_CURVE_HPA,
            BOOST_CURVE_HPA
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        ),
        (
            CAL_IGNITION_MAP_DDEG,
            IGNITION_MAP_DDEG
                .iter()
                .flatten()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        ),
        (
            CAL_INJECTOR_TRIM,
            INJECTOR_TRIM
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        ),
        (
            CAL_SPEED_AXIS_RPM,
            SPEED_AXIS_RPM
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect(),
        ),
        (CAL_LOAD_AXIS_PCT, LOAD_AXIS_PCT.into()),
        (CAL_TORQUE_MAP, torque.concat()),
    ]
}

/// Address and initial content of the pointers and what they refer to.
fn pointer_data() -> [(u32, Vec<u8>); 5] {
    // Code, count, flags (active in bit 0, severity in bits 1 to 3), value.
    let faults: [(u16, u8, u8, f32); 3] = [
        (0x0117, 2, 1 | 3 << 1, 98.5),
        (0x0562, 1, 1 << 1, 10.9),
        (0x0300, 7, 5 << 1, 2250.0),
    ];
    let mut memory = Vec::new();
    for (index, (code, count, flags, value)) in (1..).zip(faults) {
        let next = if index == 3 {
            0
        } else {
            FAULT_MEMORY + FAULT_ENTRY_LEN * index
        };
        memory.extend(code.to_le_bytes());
        memory.extend([count, flags]);
        memory.extend(value.to_le_bytes());
        memory.extend(next.to_le_bytes());
    }
    let gears = GEARS
        .iter()
        .flat_map(|(ratio, up, down)| {
            let [a, b, c, d] = ratio.to_le_bytes();
            let ([e, f], [g, h]) = (up.to_le_bytes(), down.to_le_bytes());
            [a, b, c, d, e, f, g, h]
        })
        .collect();
    [
        (FAULT_MEMORY, memory),
        (FAULT_LIST, FAULT_MEMORY.to_le_bytes().into()),
        (GEAR_TABLE, gears),
        (KNOCK_MAP, vec![0; 4]),
        (IDLE_HOOK, START.to_le_bytes().into()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_offline::Recorded;
    use canexus_core::xcp::symbols::{Catalog, Limits};

    #[test]
    fn symbols_match_the_demo_elf() {
        let catalog = Catalog::parse(DEMO_ELF, Limits::default()).expect("demo ELF symbols");
        for (name, address) in [
            (&b"engine"[..], ENGINE_SPEED_RPM),
            (b"battery_voltage_v", BATTERY_VOLTAGE_V),
            (b"lambda_ppm", LAMBDA_PPM),
            (b"cal_fan_on_temp_c", CAL_FAN_ON_TEMP_C),
            (b"vehicle_speed_kmh", VEHICLE_SPEED_KMH),
            (b"task_counter_10ms", TASK_COUNTER_10MS),
            (b"fan_active", FAN_ACTIVE),
            (b"cal_idle_rpm", CAL_IDLE_RPM),
            (b"cal_boost_curve_hpa", CAL_BOOST_CURVE_HPA),
            (b"cal_ignition_map_ddeg", CAL_IGNITION_MAP_DDEG),
            (b"cal_injector_trim", CAL_INJECTOR_TRIM),
            (b"cal_speed_axis_rpm", CAL_SPEED_AXIS_RPM),
            (b"cal_load_axis_pct", CAL_LOAD_AXIS_PCT),
            (b"cal_torque_map", CAL_TORQUE_MAP),
            (b"fault_memory", FAULT_MEMORY),
            (b"fault_list", FAULT_LIST),
            (b"gear_table", GEAR_TABLE),
            (b"active_gear", ACTIVE_GEAR),
            (b"knock_map", KNOCK_MAP),
            (b"idle_hook", IDLE_HOOK),
            (b"_start", START),
        ] {
            let symbol = catalog.resolve(name).expect("demo symbol");
            assert_eq!(symbol.value, u64::from(address), "{name:?}");
        }
        assert!(u64::from(RAM_BASE) + RAM_LEN as u64 > u64::from(FAN_ACTIVE));
        // They start with the values the firmware has in its image.
        for (address, bytes) in calibration_arrays().into_iter().chain(pointer_data()) {
            assert!(address as usize + bytes.len() <= RAM_BASE as usize + RAM_LEN);
            assert!(
                DEMO_ELF.windows(bytes.len()).any(|window| window == bytes),
                "{address:#x}"
            );
        }
        let _ = (COOLANT_TEMP_DC, THROTTLE_PCT, GEAR);
    }

    #[test]
    fn model_is_deterministic_and_reacts_to_the_fan_calibration() {
        assert_eq!(model(12.3, 95.0), model(12.3, 95.0));
        let idle = model(1.0, 95.0);
        assert_eq!((idle.rpm, idle.gear, idle.throttle), (800, 0, 0));
        let cruise = model(35.0, 95.0);
        assert_eq!(cruise.gear, 5);
        assert!(cruise.rpm > 2000);
        // Warm engine: the fan threshold decides the coolant temperature.
        let hot = model(600.0, 95.0);
        let cooler = model(600.0, 85.0);
        assert!(hot.fan && cooler.fan);
        assert!(cooler.coolant_dc < hot.coolant_dc);
        assert!(!model(600.0, 120.0).fan);
    }

    #[test]
    fn answers_only_its_route_and_streams_after_start() {
        let mut ecu = VirtualXcpEcu::new().unwrap();
        let master = CanId::standard(MASTER_ID).unwrap();
        let request = |bytes: &[u8]| {
            CanFrame::new(master, CanFrameFlags::CLASSIC, bytes.len() as u8, bytes).unwrap()
        };
        let other = CanFrame::new(
            CanId::standard(0x123).unwrap(),
            CanFrameFlags::CLASSIC,
            2,
            &[0xff, 0],
        )
        .unwrap();
        assert!(ecu.on_tx(CHANNEL, &other, Duration::ZERO).is_none());
        assert!(ecu
            .on_tx(ChannelId::new(1), &request(&[0xff, 0]), Duration::ZERO)
            .is_none());
        let connect = ecu
            .on_tx(CHANNEL, &request(&[0xff, 0]), Duration::ZERO)
            .unwrap();
        assert_eq!(connect.id().raw(), u32::from(SLAVE_ID));
        assert_eq!(connect.data()[..2], [0xff, 0x05]);
        // SHORT_UPLOAD of the EPK returns the ELF's flash bytes.
        let epk = ecu
            .on_tx(
                CHANNEL,
                &request(&[0xf4, 7, 0, 0, 0x14, 0x00, 0x00, 0x80]),
                Duration::ZERO,
            )
            .unwrap();
        assert_eq!(epk.data(), b"\xffCANEXUS");
        // engine.engine_speed_rpm (u16) through one dynamic list.
        for step in [
            &[0xd6][..],
            &[0xd5, 0, 1, 0],
            &[0xd4, 0, 0, 0, 1],
            &[0xd3, 0, 0, 0, 0, 1],
            &[0xe2, 0, 0, 0, 0, 0],
            &[0xe1, 0xff, 2, 0, 0x00, 0x00, 0x00, 0x70],
            &[0xe0, 0, 0, 0, 0, 0, 1, 0],
            &[0xde, 1, 0, 0],
        ] {
            let reply = ecu.on_tx(CHANNEL, &request(step), Duration::ZERO).unwrap();
            assert_eq!(reply.data()[0], 0xff, "{step:02x?}");
        }
        assert_eq!(ecu.next_wake(), Some(Duration::from_millis(10)));
        let mut dtos = Vec::new();
        ecu.tick(Duration::from_millis(35), |frame| dtos.push(frame));
        assert_eq!(dtos.len(), 3);
        let rpm = u16::from_le_bytes([dtos[0].data()[1], dtos[0].data()[2]]);
        assert_eq!(rpm, model(0.035, 95.0).rpm);
    }

    /// Full product path without hardware: a virtual capture hosts the
    /// simulated ECU, the authorized dynamic DAQ workflow verifies the EPK
    /// of the demo ELF with SHORT_UPLOAD, configures DAQ for two ELF symbols and decodes the
    /// streamed DTOs into measurement samples.
    #[test]
    fn virtual_capture_runs_dynamic_daq_against_the_demo_elf() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            true,
            Layout::Single,
        );
    }

    /// The explicitly accepted unverified mode measures without reading the
    /// EPK and never reports a compatibility result.
    #[test]
    fn unverified_dynamic_daq_measures_without_identity_evidence() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            false,
            Layout::Single,
        );
    }

    /// The busy demo vehicle bus must not hold the drain barrier open.
    #[test]
    fn virtual_vehicle_capture_runs_dynamic_daq_against_the_demo_elf() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::VirtualVehicle,
            true,
            Layout::Single,
        );
    }

    /// Arrays need no measured variable; writing them needs the EPK check.
    #[test]
    fn arrays_are_transferred_in_a_session_without_signals() {
        for epk in [true, false] {
            dynamic_daq_against_the_demo_elf(
                crate::capture::CaptureSource::Virtual,
                epk,
                Layout::Arrays,
            );
        }
    }

    /// Values behind pointers are measured by DAQ at the address read before
    /// the start, and polled once their pointer changed.
    #[test]
    fn pointer_targets_are_measured_and_followed() {
        for layout in [Layout::Pointers, Layout::NullPointer] {
            dynamic_daq_against_the_demo_elf(crate::capture::CaptureSource::Virtual, true, layout);
        }
    }

    /// One DAQ list per rate: the float on the 10 ms event (alone it cannot
    /// carry the 4-byte timestamp in an 8-byte DTO, so its list runs
    /// without one) and the engine speed on the 100 ms event.
    #[test]
    fn dynamic_daq_measures_each_rate_in_its_own_list() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            true,
            Layout::Split,
        );
    }

    /// An ECU with DAQ memory for one packet measures the faster list. The
    /// signal of the other one is read by polling, live and in a replay.
    #[test]
    fn a_signal_without_room_in_the_ecu_is_polled_next_to_daq() {
        DAQ_ROOM.set(1);
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            true,
            Layout::NoRoom(1),
        );
    }

    /// Without any DAQ memory the measurement runs on polling alone.
    #[test]
    fn an_ecu_without_daq_memory_is_polled() {
        DAQ_ROOM.set(0);
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            true,
            Layout::NoRoom(2),
        );
    }

    /// A variable without a rate is read by polling next to the DAQ list.
    #[test]
    fn a_variable_without_a_rate_is_polled_next_to_daq() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            true,
            Layout::Mixed,
        );
    }

    /// A calibration write is verified by readback next to running DAQ.
    #[test]
    fn a_parameter_is_written_and_read_back_while_daq_runs() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::VirtualVehicle,
            true,
            Layout::Calibrated,
        );
    }

    /// The generator and Transmit send before and during an XCP session, also
    /// on its channel. Only a frame on its request ID ends it (DEV-DEC-083).
    #[test]
    fn xcp_measures_and_writes_while_other_frames_are_sent() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            true,
            Layout::Loaded,
        );
    }

    /// Without an identity check, measuring works but writing does not.
    #[test]
    fn an_unverified_ecu_is_never_written() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            false,
            Layout::Calibrated,
        );
    }

    /// Without any rate the session polls and configures no DAQ list.
    #[test]
    fn variables_without_any_rate_are_only_polled() {
        dynamic_daq_against_the_demo_elf(
            crate::capture::CaptureSource::Virtual,
            true,
            Layout::Polled,
        );
    }

    /// How the two demo variables are measured.
    #[derive(Clone, Copy, PartialEq)]
    enum Layout {
        Single,
        Split,
        /// `Split` on an ECU with room for all signals but this many.
        NoRoom(usize),
        /// The first variable in a DAQ list, the second polled.
        Mixed,
        Polled,
        /// One DAQ list plus a polled parameter that is written.
        Calibrated,
        /// Only arrays, no measured variable.
        Arrays,
        /// Values behind pointers next to ordinary ones.
        Pointers,
        /// Only a value behind a pointer that is null.
        NullPointer,
        /// `Calibrated` while six rows send every millisecond.
        Loaded,
    }

    /// Whether every answer in `rows` names the command before it, and their
    /// number.
    fn answers_follow_their_commands(
        rows: &[canexus_core::event::Observed<CanFrame>],
        snapshot: &std::sync::Mutex<crate::capture::Snapshot>,
    ) -> (bool, usize) {
        let routes = [crate::xcp_names::Route {
            ecu: "demo_ecu".into(),
            channel: CHANNEL,
            master: CanId::standard(MASTER_ID).unwrap(),
            slave: CanId::standard(SLAVE_ID).unwrap(),
            symbols: Default::default(),
        }];
        let transfers = snapshot.lock().unwrap().transfers.clone();
        let view = crate::trace_format::ViewContext {
            xcp: &routes,
            transfers: Some(&transfers),
            ..Default::default()
        };
        let (mut command, mut all, mut count) = (None, true, 0);
        for row in rows.iter().filter(|row| row.channel == CHANNEL) {
            let id = row.value.id();
            let pid = row.value.data().first().copied();
            if id == routes[0].master {
                command = pid.map(crate::xcp_names::command_name);
            } else if id == routes[0].slave && matches!(pid, Some(0xfe | 0xff)) {
                let text = crate::trace_observers::detail(&view, row).unwrap_or_default();
                let named = command.map(|command| format!("For {command}"));
                all &= named.is_some_and(|named| text.starts_with(&named));
                count += 1;
            }
        }
        (all, count)
    }

    fn dynamic_daq_against_the_demo_elf(
        source: crate::capture::CaptureSource,
        epk: bool,
        layout: Layout,
    ) {
        let loaded = layout == Layout::Loaded;
        let layout = if loaded { Layout::Calibrated } else { layout };
        use crate::{
            capture::{manual_profile, Capture, PageRequests, Snapshot},
            send_engine::{
                xcp::{DynamicPlan, Expected, Mode, Phase, Probe},
                RowJob, RowState, Schedule, TxCommand,
            },
        };
        use canexus_core::{
            ingest::ResourceManager,
            measurement::xcp::{XcpSignalDescriptor, XcpSignalKey},
            xcp::{
                calibration::{CalibrationSession, Config, MemoryMap},
                daq::ListSpec,
                dynamic_daq::{ListRequest, Signal},
                identity::DaqIdentity,
                metadata::{Definitions, Step, SymbolKey, SymbolRef},
                scalar::ElementMap,
                AddressGranularity, Padding,
            },
        };
        use std::{
            sync::{Arc, Mutex},
            thread,
            time::Instant,
        };

        let wait = |what: &str, mut condition: Box<dyn FnMut() -> bool + '_>| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !condition() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                thread::sleep(Duration::from_millis(5));
            }
        };
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let mut recorded = Recorded::new();
        let tap = recorded.tap();
        let manager = ResourceManager::new(manual_profile(32).unwrap());
        let mut capture = Capture::start_with_source(
            Arc::clone(&snapshot),
            manager.clone(),
            Arc::new(Mutex::new(PageRequests::default())),
            Arc::clone(&tap),
            Some(recorded.feed()),
            None,
            source,
        )
        .unwrap();
        let link = capture.tx();
        wait(
            "armed, published virtual capture",
            Box::new(|| link.probe_status().0 && snapshot.lock().unwrap().epoch != 0),
        );
        let generation = snapshot.lock().unwrap().epoch;
        let send_row = |row: u64, channel: u32, id: u16, schedule| {
            let frame = CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                8,
                &[0xfe; 8],
            )
            .unwrap();
            link.send(TxCommand::Start {
                row,
                job: RowJob::Frame {
                    channel: ChannelId::new(channel),
                    frame,
                    schedule,
                },
            })
            .unwrap();
        };
        let confirmed = |row: u64| {
            let status = link.status();
            let row = &status.rows[&row];
            assert_eq!(row.state, RowState::Running, "{row:?}");
            row.confirmed
        };
        if loaded {
            for row in 0..6u16 {
                let schedule = Schedule::Cyclic {
                    initial_delay: Duration::ZERO,
                    period: Duration::from_millis(1),
                    repetitions: None,
                };
                send_row(u64::from(row), u32::from(row / 5), 0x200 + row, schedule);
            }
            wait(
                "frames before XCP",
                Box::new(|| {
                    let status = link.status();
                    (0..6).all(|row| status.rows.get(&row).is_some_and(|r| r.confirmed > 20))
                }),
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let manifest = dir.path().join("canexus.toml");
        std::fs::write(
            &manifest,
            "schema_version = 1\n[project]\nname = \"demo\"\n[resources]\nelf = [\"demo_ecu.elf\"]\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("demo_ecu.elf"), DEMO_ELF).unwrap();
        let project = canexus_project::load(&manifest).unwrap();
        let artifact =
            canexus_project::ElfArtifact::load(&project, 0, canexus_project::MAX_ELF_BYTES)
                .unwrap();
        let maps = [MemoryMap {
            mapping: ElementMap::new(
                u64::from(RAM_BASE),
                RAM_LEN as u64,
                0,
                RAM_BASE,
                AddressGranularity::Byte,
            )
            .unwrap(),
            readable: true,
            writable: true,
        }];
        let session = CalibrationSession::new(
            artifact.bytes(),
            Definitions::load(&[], Default::default()).unwrap(),
            Config {
                endpoint: generation,
                maps: &maps,
                identity_contract: None,
                max_cto: 8,
                max_dto: 8,
                padding: Padding::AllowTrailing,
                dwarf_limits: Default::default(),
                ieee754_and_canonical_bool: true,
            },
        )
        .unwrap();
        // A float first: it does not fit next to the timestamp in the first
        // 8-byte DTO, so the packer must lead with the 16-bit value.
        let mut keys = vec![
            SymbolKey {
                root: "vehicle_speed_kmh".into(),
                unit: Some("demo_ecu.c".into()),
                scope: Some(vec![]),
                steps: vec![],
            },
            SymbolKey {
                root: "engine".into(),
                unit: Some("demo_ecu.c".into()),
                scope: Some(vec![]),
                steps: vec![Step::Member {
                    name: "engine_speed_rpm".into(),
                }],
            },
        ];
        if layout == Layout::Calibrated {
            keys.push(SymbolKey {
                root: "cal_fan_on_temp_c".into(),
                unit: Some("demo_ecu.c".into()),
                scope: Some(vec![]),
                steps: vec![],
            });
        }
        match layout {
            Layout::Arrays => keys.clear(),
            Layout::Pointers => keys.extend(pointer_keys()),
            Layout::NullPointer => keys = vec![pointer_keys()[2].clone()],
            _ => {}
        }
        let symbols: Vec<_> = keys
            .iter()
            .map(|key| SymbolRef::Direct {
                selector: key.clone(),
            })
            .collect();
        let signals: Vec<_> = symbols
            .iter()
            .enumerate()
            .map(|(i, symbol)| Signal {
                id: i as u64 + 1,
                symbol,
            })
            .collect();
        let prepared = session
            .prepare_daq_with(
                &signals,
                if epk {
                    DaqIdentity::Epk {
                        address: EPK_ADDRESS,
                        extension: 0,
                        length: EPK_LENGTH as u8,
                    }
                } else {
                    DaqIdentity::Unverified
                },
                artifact.bytes(),
            )
            .unwrap();
        let spec = ListSpec {
            list: 0,
            event: 0,
            prescaler: 1,
            timestamp: true,
        };
        let route = Probe {
            mode: if matches!(layout, Layout::Polled | Layout::Arrays) {
                Mode::Poll(0)
            } else {
                Mode::Daq(spec)
            },
            identity: if epk {
                Expected::epk(EPK_ADDRESS, 0, EPK_LENGTH)
            } else {
                Some(Expected::Unverified)
            },
            generation,
            source: crate::capture::SOURCE,
            channel: CHANNEL,
            master: CanId::standard(MASTER_ID).unwrap(),
            slave: CanId::standard(SLAVE_ID).unwrap(),
            exclusive_confirmed: false,
            allocation_confirmed: false,
        };
        let descriptors: Vec<_> = keys
            .iter()
            .map(|key| XcpSignalDescriptor {
                key: XcpSignalKey::new(
                    "demo_ecu.elf".into(),
                    None,
                    route.channel,
                    route.master,
                    route.slave,
                    key.clone(),
                )
                .unwrap(),
                unit: String::new(),
                labels: Vec::new(),
                meaning: None,
            })
            .collect();
        let prepared = match layout {
            Layout::Mixed => prepared.with_polled(vec![2], 8).unwrap(),
            Layout::Calibrated => prepared.with_polled(vec![3], 8).unwrap(),
            Layout::Polled => prepared.with_polled(vec![1, 2], 8).unwrap(),
            Layout::Arrays => prepared
                .with_blocks(
                    [
                        "cal_ignition_map_ddeg",
                        "cal_injector_trim",
                        "no_such_array",
                        "cal_idle_rpm",
                    ]
                    .map(|name| {
                        let key = SymbolKey {
                            root: name.into(),
                            unit: Some("demo_ecu.c".into()),
                            scope: Some(vec![]),
                            steps: vec![],
                        };
                        session.prepare_block(&key, artifact.bytes())
                    })
                    .into(),
                )
                .with_polled(vec![], 8)
                .unwrap(),
            _ => prepared,
        };
        let compared = matches!(
            layout,
            Layout::Split
                | Layout::NoRoom(_)
                | Layout::Mixed
                | Layout::Polled
                | Layout::Pointers
                | Layout::NullPointer
        );
        if compared {
            recorded.select(&descriptors);
            if matches!(layout, Layout::Mixed | Layout::Pointers) {
                recorded.set_format(crate::recording_controller::RecordingFormat::Mdf4);
            }
            recorded.start(manager.recorder_budget());
        }
        let polled = matches!(layout, Layout::Polled | Layout::Arrays);
        let pointers = matches!(layout, Layout::Pointers | Layout::NullPointer);
        let plan = if polled {
            DynamicPlan::grouped(route, prepared, artifact.monitor(), descriptors, Vec::new())
        } else if layout == Layout::Mixed {
            let lists = vec![ListRequest {
                spec,
                signals: vec![1],
            }];
            DynamicPlan::grouped(route, prepared, artifact.monitor(), descriptors, lists)
        } else if layout == Layout::Calibrated {
            let lists = vec![ListRequest {
                spec,
                signals: vec![1, 2],
            }];
            DynamicPlan::grouped(route, prepared, artifact.monitor(), descriptors, lists)
        } else if matches!(layout, Layout::Split | Layout::NoRoom(_)) {
            let lists = vec![
                ListRequest {
                    spec,
                    signals: vec![1],
                },
                ListRequest {
                    spec: ListSpec {
                        list: 1,
                        event: 1,
                        ..spec
                    },
                    signals: vec![2],
                },
            ];
            DynamicPlan::grouped(route, prepared, artifact.monitor(), descriptors, lists)
        } else {
            DynamicPlan::new(route, prepared, artifact.monitor(), descriptors)
        };
        let target = Probe {
            mode: if polled {
                Mode::Poll(plan.id)
            } else {
                Mode::Dynamic(spec, plan.id)
            },
            exclusive_confirmed: true,
            allocation_confirmed: !polled,
            ..route
        };
        link.send(TxCommand::XcpDynamic(target, plan.clone()))
            .unwrap();
        wait(
            "decoded DAQ samples",
            Box::new(|| {
                let (_, status) = link.probe_status();
                assert!(
                    !matches!(status.phase, Phase::Failed(_)),
                    "{:?} {:?}",
                    status.phase,
                    status.reason
                );
                let null = |name: &str| pointers && name == "*knock_map";
                matches!(status.phase, Phase::Measuring { packets, .. }
                    if packets >= 5 || polled || layout == Layout::NoRoom(2) || layout == Layout::NullPointer)
                    && status
                        .signals
                        .iter()
                        .all(|(name, value)| value.is_some() || null(name))
            }),
        );
        let (_, status) = link.probe_status();
        assert_eq!(
            status.compatibility,
            epk.then_some(canexus_core::xcp::identity::Compatibility::Match)
        );
        if layout == Layout::Arrays {
            arrays_are_read_and_written(&link, target, &plan, epk);
            link.send(TxCommand::XcpEnd(target)).unwrap();
            wait(
                "stop after the transfers",
                Box::new(|| matches!(link.probe_status().1.phase, Phase::Verified(_))),
            );
            capture.stop();
            wait("capture end", Box::new(|| capture.is_finished()));
            return;
        }
        if pointers {
            if layout == Layout::Pointers {
                pointers_are_followed_and_watched(&link, &tap);
                values_behind_pointers_are_written(&link, target, &plan);
            } else {
                assert_eq!(status.pointers.len(), 1);
                assert!(tap.daq_contexts().0[0].lists.is_empty());
            }
            link.send(TxCommand::XcpEnd(target)).unwrap();
            wait(
                "stop of the pointer session",
                Box::new(|| matches!(link.probe_status().1.phase, Phase::Verified(_))),
            );
            recorded.finish();
            capture.stop();
            wait("capture end", Box::new(|| capture.is_finished()));
            return;
        }
        let rpm = status.signals[1].1.unwrap();
        assert!((800.0..=6500.0).contains(&rpm), "{rpm}");
        // DTOs are ordinary virtual frames on the slave ID in the Trace.
        let rows = snapshot.lock().unwrap().rows.clone();
        assert!(rows
            .iter()
            .any(|row| row.channel == CHANNEL && row.value.id().raw() == u32::from(SLAVE_ID)));
        if layout == Layout::Single && epk {
            // The answer to CONNECT gave the byte order of the addresses.
            let routes = [crate::xcp_names::Route {
                ecu: "demo_ecu".into(),
                channel: CHANNEL,
                master: route.master,
                slave: route.slave,
                symbols: Default::default(),
            }];
            let transfers = snapshot.lock().unwrap().transfers.clone();
            let view = crate::trace_format::ViewContext {
                xcp: &routes,
                transfers: Some(&transfers),
                ..Default::default()
            };
            let mut uploads = rows.iter().filter(|row| {
                row.value.id() == route.master && row.value.data().first() == Some(&0xf4)
            });
            let text = uploads
                .next()
                .and_then(|row| crate::trace_observers::detail(&view, row));
            assert!(
                text.as_deref()
                    .is_some_and(|text| text.ends_with(&format!("from 0x{EPK_ADDRESS:08X}"))),
                "{text:?}"
            );
        }
        if layout == Layout::Single && epk {
            let (expected, count) = answers_follow_their_commands(&rows, &snapshot);
            assert!(count > 10 && expected, "{count} answers");
        }
        if layout == Layout::Split {
            // List 1 follows the single ODT of list 0 with absolute PID 1.
            assert!(rows
                .iter()
                .any(|row| row.value.id().raw() == u32::from(SLAVE_ID)
                    && row.value.data().first() == Some(&1)
                    && row.value.data().len() == 7));
        }
        let without_room = match layout {
            Layout::NoRoom(count) => count,
            _ => 0,
        };
        assert_eq!(link.probe_status().1.without_room, without_room);
        if matches!(layout, Layout::Mixed | Layout::Polled | Layout::NoRoom(_)) {
            // The engine model changes the speed, so later rounds read a new
            // value: polling repeats.
            wait(
                "a second polled value",
                Box::new(|| {
                    let (_, status) = link.probe_status();
                    assert!(status.busy(), "{:?} {:?}", status.phase, status.reason);
                    status.refused == 0
                        && status.signals[1].1.is_some_and(|v| (v - rpm).abs() > 0.5)
                }),
            );
        }
        if layout == Layout::Calibrated {
            use crate::send_engine::xcp::{WriteRequest, WriteState};
            use canexus_core::xcp::scalar::{RawValue, ScalarType};
            let request = |signal, value: f32, token| WriteRequest {
                plan: plan.id,
                signal,
                value: RawValue::Float32Bits(value.to_bits()),
                token,
            };
            let result = |signal, token| {
                let mut state = WriteState::Queued;
                wait(
                    "write result",
                    Box::new(|| {
                        let (_, status) = link.probe_status();
                        assert!(status.busy(), "{:?}", status.phase);
                        match status.writes.get(&signal) {
                            Some((request, now)) if request.token == token => state = *now,
                            _ => return false,
                        }
                        state.finished()
                    }),
                );
                state
            };
            if epk {
                assert_eq!(plan.write_type(3), Some(Ok(ScalarType::Float32)));
                link.send(TxCommand::XcpWrite(target, request(3, 87.5, 1)))
                    .unwrap();
                assert_eq!(result(3, 1), WriteState::Verified);
                // The polled value follows, and DAQ keeps running.
                let Phase::Measuring { packets, .. } = link.probe_status().1.phase else {
                    panic!("DAQ ended with the write");
                };
                wait(
                    "written value and further DAQ packets",
                    Box::new(|| {
                        let (_, status) = link.probe_status();
                        status.signals[2].1 == Some(87.5)
                            && matches!(status.phase, Phase::Measuring { packets: now, .. }
                                if now > packets + 5)
                    }),
                );
                // The engine model overwrites the speed after every write.
                link.send(TxCommand::XcpWrite(target, request(1, 999.0, 2)))
                    .unwrap();
                assert!(matches!(
                    result(1, 2),
                    WriteState::Differs(_) | WriteState::Verified
                ));
            } else {
                assert!(matches!(plan.write_type(3), Some(Err(_))));
            }
            // A write of another type or plan is refused without a command.
            link.send(TxCommand::XcpWrite(
                target,
                WriteRequest {
                    value: RawValue::Unsigned(1),
                    ..request(3, 0.0, 3)
                },
            ))
            .unwrap();
            assert!(matches!(result(3, 3), WriteState::NotSent(_)));
            link.send(TxCommand::XcpWrite(
                target,
                WriteRequest {
                    plan: plan.id + 1000,
                    ..request(3, 80.0, 4)
                },
            ))
            .unwrap();
            assert!(matches!(result(3, 4), WriteState::NotSent(_)));
            assert_eq!(
                link.probe_status().1.signals[2].1,
                Some(if epk { 87.5 } else { 95.0 })
            );
        }
        if loaded {
            let before: Vec<_> = (0..6).map(confirmed).collect();
            wait(
                "more frames during XCP",
                Box::new(|| (0..6).all(|row| confirmed(row) > before[row as usize] + 20)),
            );
            assert!(link.probe_status().1.busy());
            send_row(9, CHANNEL.get(), MASTER_ID, Schedule::OneShot);
            wait(
                "the disturbed session to end",
                Box::new(|| {
                    matches!(&link.probe_status().1.phase, Phase::Failed(reason)
                        if reason.contains("Another sender"))
                }),
            );
            let before = confirmed(0);
            wait("frames after XCP", Box::new(|| confirmed(0) > before + 20));
            assert!(link.probe_status().0, "sending stays authorized");
            // The ECU still sends its lists; the next session stops them.
            link.send(TxCommand::XcpDynamic(target, plan.clone()))
                .unwrap();
            wait(
                "a new session on the same route",
                Box::new(|| {
                    let phase = link.probe_status().1.phase;
                    matches!(phase, Phase::Measuring { packets, .. } if packets >= 5)
                }),
            );
            capture.stop();
            wait("capture end", Box::new(|| capture.is_finished()));
            return;
        }
        link.send(TxCommand::XcpEnd(target)).unwrap();
        wait(
            "verified stop and disconnect",
            Box::new(|| matches!(link.probe_status().1.phase, Phase::Verified(_))),
        );
        if compared {
            recorded.finish();
        }
        capture.stop();
        wait("capture end", Box::new(|| capture.is_finished()));
    }

    /// The session with every signal behind pointers of [`pointer_keys`].
    fn pointers_are_followed_and_watched(
        link: &crate::capture::TxLink,
        tap: &crate::recording_controller::RecordingTap,
    ) {
        use crate::send_engine::xcp::{Phase, PointerNote};
        use canexus_core::{measurement::xcp_replay::ContextPlace, xcp::calibration::PointerFault};
        let note = |name: &str| {
            let (_, status) = link.probe_status();
            assert!(status.busy(), "{:?} {:?}", status.phase, status.reason);
            let note = status.pointers.iter().find(|(known, _)| known == name);
            note.map(|(_, note)| *note)
        };
        let value = |index: usize| link.probe_status().1.signals[index].1;
        assert_eq!(
            note("*knock_map"),
            Some(PointerNote::Fault(PointerFault::Null))
        );
        assert_eq!(value(4), None);
        assert_eq!(note("fault_list->next->value"), None);
        assert!((value(2).unwrap() - 10.9).abs() < 1e-6);
        // The pointer follows the gear. Its value then comes from the new
        // object, while DAQ and the other signals continue.
        let end = std::time::Instant::now() + Duration::from_secs(20);
        let first = value(5).unwrap();
        while note("active_gear->ratio") != Some(PointerNote::Polled) {
            assert!(std::time::Instant::now() < end, "the gear never changed");
            std::thread::sleep(Duration::from_millis(5));
        }
        let Phase::Measuring { packets, .. } = link.probe_status().1.phase else {
            panic!("DAQ ended with the changed pointer");
        };
        loop {
            let (_, status) = link.probe_status();
            let (ratio, gear) = (status.signals[3].1.unwrap(), status.signals[5].1.unwrap());
            let engaged = (gear - f64::from(GEAR_TABLE)) / f64::from(GEAR_DATA_LEN);
            if gear != first
                && ratio == f64::from(GEARS[engaged as usize].0)
                && matches!(status.phase, Phase::Measuring { packets: now, .. } if now > packets + 20)
            {
                break;
            }
            assert!(std::time::Instant::now() < end, "{ratio} in gear {engaged}");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(note("fault_list->next->value"), None);
        // A recording knows from which frame on the old address is stale, and
        // where the value is since then.
        let (contexts, error) = tap.daq_contexts();
        assert_eq!((contexts.len(), error), (1, None));
        let moved: Vec<_> = contexts[0]
            .changes
            .iter()
            .filter(|change| change.sequence > contexts[0].from_sequence)
            .collect();
        assert!(!moved.is_empty());
        assert!(moved
            .iter()
            .all(|change| change.signal == 4 && matches!(change.place, ContextPlace::At(_, 0))));
    }

    /// Writes in the session of [`pointer_keys`] while DAQ runs.
    fn values_behind_pointers_are_written(
        link: &crate::capture::TxLink,
        target: crate::send_engine::xcp::Probe,
        plan: &crate::send_engine::xcp::DynamicPlan,
    ) {
        use crate::send_engine::{
            xcp::{WriteRequest, WriteState},
            TxCommand,
        };
        use canexus_core::xcp::scalar::RawValue;
        let end = std::time::Instant::now() + Duration::from_secs(20);
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            while !done() {
                assert!(std::time::Instant::now() < end, "timed out: {what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let write = |signal, value: f32, token| {
            let request = WriteRequest {
                plan: plan.id,
                signal,
                value: RawValue::Float32Bits(value.to_bits()),
                token,
            };
            link.send(TxCommand::XcpWrite(target, request)).unwrap();
            let state = || {
                let (_, status) = link.probe_status();
                assert!(status.busy(), "{:?} {:?}", status.phase, status.reason);
                let (request, state) = *status.writes.get(&signal)?;
                (request.token == token && state.finished()).then_some(state)
            };
            wait("write result", &|| state().is_some());
            state().unwrap()
        };
        for (value, token) in [(42.5, 1), (-7.25, 2)] {
            assert_eq!(write(3, value, token), WriteState::Verified);
            // DAQ shows the written value.
            wait("the written value", &|| {
                link.probe_status().1.signals[2].1 == Some(f64::from(value))
            });
        }
        // Nothing is sent to where a null pointer leads, nor into a pointer.
        assert!(matches!(write(5, 1.0, 3), WriteState::NotSent(_)));
        assert!(matches!(plan.write_type(6), Some(Err(_))));
        assert!(matches!(write(6, 1.0, 4), WriteState::NotSent(_)));
    }

    /// `fault_list->next->value`, `active_gear->ratio`, `*knock_map` and
    /// `active_gear` itself.
    fn pointer_keys() -> [canexus_core::xcp::metadata::SymbolKey; 4] {
        use canexus_core::xcp::metadata::{Step, SymbolKey};
        let target = || Step::Target { as_type: None };
        let member = |name: &str| Step::Member { name: name.into() };
        [
            (
                "fault_list",
                vec![target(), member("next"), target(), member("value")],
            ),
            ("active_gear", vec![target(), member("ratio")]),
            ("knock_map", vec![target()]),
            ("active_gear", vec![]),
        ]
        .map(|(root, steps)| SymbolKey {
            root: root.into(),
            unit: Some("demo_ecu.c".into()),
            scope: Some(vec![]),
            steps,
        })
    }

    /// Reads, writes and refuses arrays in a running session without signals.
    fn arrays_are_read_and_written(
        link: &crate::capture::TxLink,
        target: crate::send_engine::xcp::Probe,
        plan: &crate::send_engine::xcp::DynamicPlan,
        epk: bool,
    ) {
        use crate::send_engine::{
            xcp::{BlockAction, BlockRequest, BlockState, WriteState},
            TxCommand,
        };
        use canexus_core::xcp::{
            calibration::WriteBlock,
            scalar::{RawValue, ScalarType, Width},
        };
        let transfer = |block, token, plan, action| {
            link.send(TxCommand::XcpBlock(
                target,
                BlockRequest {
                    plan,
                    block,
                    token,
                    action,
                },
            ))
            .unwrap();
            let end = std::time::Instant::now() + Duration::from_secs(20);
            loop {
                let (_, status) = link.probe_status();
                assert!(status.busy(), "{:?} {:?}", status.phase, status.reason);
                match status.blocks.get(&block) {
                    Some((known, state)) if *known == token && state.finished() => {
                        return state.clone()
                    }
                    _ => {}
                }
                assert!(std::time::Instant::now() < end, "transfer {token} hangs");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let read = |block, token| match transfer(block, token, plan.id, BlockAction::Read) {
            BlockState::Read(values) => values.to_vec(),
            other => panic!("{other:?}"),
        };
        let blocks = plan.blocks();
        let map = blocks[0].as_ref().unwrap();
        assert_eq!(map.kind(), ScalarType::Signed(Width::Two));
        assert_eq!(&map.dimensions()[..], [6, 8]);
        // One unusable array does not affect the others.
        assert!(blocks[2].is_err());

        let mut expected: Vec<_> = IGNITION_MAP_DDEG
            .iter()
            .flatten()
            .map(|&value| RawValue::Signed(value.into()))
            .collect();
        assert_eq!(read(0, 1), expected);
        // Elements that are apart, next to each other and at both ends.
        let changes: Vec<_> = [(0, -5), (7, 7), (8, 8), (9, 9), (10, 10), (47, 200 - 1)]
            .map(|(index, value)| (index, RawValue::Signed(value)))
            .into();
        let written = transfer(0, 2, plan.id, BlockAction::Write(changes.clone().into()));
        let BlockState::Written(states) = written else {
            panic!("{written:?}");
        };
        assert_eq!(states.len(), changes.len());
        if epk {
            assert!(states.iter().all(|(_, s)| *s == WriteState::Verified));
            for (index, value) in changes {
                expected[index as usize] = value;
            }
        } else {
            assert_eq!(map.write(), Err(WriteBlock::IdentityUnchecked));
            assert!(states
                .iter()
                .all(|(_, s)| matches!(s, WriteState::NotSent(_))));
        }
        // Nothing beside the changed elements was touched.
        assert_eq!(read(0, 3), expected);
        let trim = INJECTOR_TRIM.map(|value| RawValue::Float32Bits(value.to_bits()));
        assert_eq!(read(1, 4), trim);

        // Another type, an element outside and another plan send nothing.
        let one = |index, value| BlockAction::Write([(index, value)].into());
        for (token, plan, action) in [
            (5, plan.id, one(0, RawValue::Unsigned(1))),
            (6, plan.id, one(48, RawValue::Signed(1))),
            (7, plan.id + 1000, one(0, RawValue::Signed(1))),
        ] {
            let BlockState::Written(states) = transfer(0, token, plan, action) else {
                panic!("a write ends with its results");
            };
            assert!(matches!(states[0].1, WriteState::NotSent(_)), "{states:?}");
        }
        assert!(matches!(
            transfer(2, 8, plan.id, BlockAction::Read),
            BlockState::NotRead(_)
        ));
        assert_eq!(read(0, 9), expected);
    }
}
