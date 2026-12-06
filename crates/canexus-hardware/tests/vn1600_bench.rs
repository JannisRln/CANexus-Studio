use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use canexus_core::{
    can::CanFrame,
    event::ChannelId,
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{ClockDomainId, TimestampOrigin, TimestampQuality},
    SourceId,
};
use canexus_hardware::vn1600::{
    bench::{self, ClassicTiming, Config, Fault, Firmware, Transport, TransportError},
    protocol::WireError,
    Model, UsbDevice,
};

const SOURCE: SourceId = SourceId::new(1);

fn device() -> UsbDevice {
    UsbDevice {
        model: Model::Vn1640A,
        pid: 0x1073,
        bus: 1,
        address: 7,
        serial: Some("123456".into()),
        product: None,
        bcd_device: Some(0x0101),
        sysfs_path: PathBuf::new(),
    }
}

fn config() -> Config {
    Config {
        physical_channel: 2,
        timing: ClassicTiming {
            bitrate: 500_000,
            brp: 2,
            tseg1: 127,
            tseg2: 32,
            sjw: 16,
        },
        source: SOURCE,
        channel: ChannelId::new(7),
        domain: ClockDomainId::new(9),
        duration: Duration::from_secs(3),
    }
}

fn session() -> CaptureSession {
    let config = SessionConfig {
        ingest: IngestConfig::new(1, 4, 1).unwrap(),
        flush_after: Duration::from_millis(10),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let budget =
        BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap() * 4);
    CaptureSession::start(config, budget, &[SOURCE]).unwrap()
}

fn get32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

struct Mock<'a> {
    commands: Vec<Vec<u8>>,
    fail_command: Option<u32>,
    reject_command: Option<u32>,
    bad_clock: bool,
    reads: usize,
    cancel: &'a AtomicBool,
}

impl<'a> Mock<'a> {
    fn new(cancel: &'a AtomicBool) -> Self {
        Self {
            commands: Vec::new(),
            fail_command: None,
            reject_command: None,
            bad_clock: false,
            reads: 0,
            cancel,
        }
    }

    fn ids(&self) -> Vec<u32> {
        self.commands.iter().map(|bytes| get32(bytes, 4)).collect()
    }
}

fn frame(channel: u8, control: u32, payload: &[u8]) -> Vec<u8> {
    let size = (48 + payload.len()).next_multiple_of(4);
    let mut bytes = vec![0; size];
    bytes[..2].copy_from_slice(&(size as u16).to_le_bytes());
    bytes[2..4].copy_from_slice(&0x0400u16.to_le_bytes());
    bytes[13] = channel;
    put32(&mut bytes, 32, control);
    put32(&mut bytes, 36, 0x123);
    bytes[48..48 + payload.len()].copy_from_slice(payload);
    bytes
}

impl Transport for Mock<'_> {
    fn exchange(&mut self, request: &[u8], response: &mut [u8]) -> Result<usize, TransportError> {
        assert_eq!(get32(request, 0) as usize, request.len());
        assert_eq!(request.len(), response.len());
        let id = get32(request, 4);
        self.commands.push(request.to_vec());
        if self.fail_command == Some(id) {
            return Err(TransportError::Usb(-7));
        }
        let count = if id == 0x30013 { 20 } else { 16 };
        response[..count].fill(0);
        put32(response, 0, count as u32);
        put32(response, 4, id);
        if self.reject_command == Some(id) {
            put32(response, 12, 123);
        }
        if id == 0x30013 && !self.bad_clock {
            put32(response, 16, 160_000_000);
        }
        Ok(count)
    }

    fn read_events(&mut self, response: &mut [u8]) -> Result<usize, TransportError> {
        self.reads += 1;
        let mut bytes = frame(2, 2, &[0xab, 0xcd]);
        bytes.extend(frame(2, (1 << 29) | 1, &[7]));
        bytes.extend(frame(1, 1, &[8]));
        bytes.extend([4, 0, 4, 4]);
        let chunk = match self.reads {
            1 => &[4, 0, 8, 0][..],
            2 => &bytes[..3],
            3 => &bytes[3..],
            _ => {
                self.cancel.store(true, Ordering::Release);
                &[]
            }
        };
        response[..chunk.len()].copy_from_slice(chunk);
        Ok(chunk.len())
    }

    fn settle(&mut self, _: Duration) {}
}

#[test]
fn firmware_chunks_silent_configuration_and_capture_are_ordered() {
    let stop = AtomicBool::new(false);
    let mut mock = Mock::new(&stop);
    let session = session();
    let receiver = session.subscribe(SOURCE, 4).unwrap();
    let main = vec![0xa5; 973];
    let fpga = [0x5a; 7];
    let firmware = Firmware {
        serial: "123456",
        bcd_device: 0x0101,
        main: &main,
        fpga: &fpga,
    };
    let result = bench::run(
        &mut mock,
        &device(),
        &firmware,
        config(),
        &session.input(),
        &stop,
    );
    assert_eq!(result.fault, None);
    assert_eq!(result.deactivate_fault, None);
    assert_eq!(
        mock.ids(),
        [
            0x10041, 0x10040, 0x10040, 0x20002, 0x20001, 0x20002, 0x20007, 0x2002e, 0x2002b,
            0x30013, 0x30016, 0x30003, 0x30010, 0x1e0001, 0x30001, 0x30002,
        ]
    );
    let first = &mock.commands[1];
    let last = &mock.commands[2];
    let fpga = &mock.commands[4];
    assert_eq!(
        (get32(first, 16), get32(first, 20), get32(first, 24)),
        (0, 0, 972)
    );
    assert_eq!(&first[28..], &main[..972]);
    assert_eq!(
        (get32(last, 16), get32(last, 20), get32(last, 24)),
        (1, 972, 1)
    );
    assert_eq!(&last[28..], &[0xa5, 0, 0, 0]);
    assert_eq!(
        (get32(fpga, 16), get32(fpga, 20), get32(fpga, 24)),
        (1, 0, 7)
    );
    assert_eq!(&fpga[28..], &[0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0x5a, 0]);
    assert_eq!(get32(&mock.commands[11], 20), 2);
    assert_eq!(get32(&mock.commands[12], 20), 500_000);
    assert_eq!(get32(&mock.commands[12], 64), 1);
    assert_eq!(result.stats.main_bytes, 973);
    assert_eq!(result.stats.fpga_bytes, 7);
    assert_eq!(result.stats.clock_hz, Some(160_000_000));
    assert_eq!(result.stats.submitted, 1);
    assert_eq!(result.stats.unverified_fd, 1);
    assert_eq!(result.stats.other_channels, 1);
    assert_eq!(result.stats.other_events, 1);
    assert_eq!(result.stats.last_other_tag, Some(0x0404));
    let batch = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
    let event = batch.batch.events()[0];
    assert_eq!(event.value.data(), &[0xab, 0xcd]);
    assert_eq!(event.id.sequence, 0);
    assert_eq!(event.channel, ChannelId::new(7));
    assert_eq!(event.timestamp.domain, ClockDomainId::new(9));
    assert_eq!(event.timestamp.origin, TimestampOrigin::Host);
    assert_eq!(event.timestamp.quality, TimestampQuality::Uncorrelated);
    assert_eq!(session.stop().sources[0].ingest.accepted_events, 1);
}

#[test]
fn unsupported_model_identity_invalid_image_and_timing_fail_before_usb() {
    let stop = AtomicBool::new(false);
    let mut mock = Mock::new(&stop);
    let session = session();
    let input = session.input();
    let firmware = Firmware {
        serial: "123456",
        bcd_device: 0x0101,
        main: &[1],
        fpga: &[2],
    };
    let mut other = device();
    other.model = Model::Vn1630;
    other.pid = 0x1060;
    assert_eq!(
        bench::run(&mut mock, &other, &firmware, config(), &input, &stop)
            .fault
            .unwrap()
            .fault,
        Fault::UnsupportedDevice
    );
    other = device();
    other.serial = None;
    assert_eq!(
        bench::run(&mut mock, &other, &firmware, config(), &input, &stop)
            .fault
            .unwrap()
            .fault,
        Fault::FirmwareIdentity
    );
    let empty = Firmware {
        main: &[],
        ..firmware
    };
    assert_eq!(
        bench::run(&mut mock, &device(), &empty, config(), &input, &stop)
            .fault
            .unwrap()
            .fault,
        Fault::InvalidImage
    );
    let mut invalid = config();
    invalid.physical_channel = 4;
    assert_eq!(
        bench::run(&mut mock, &device(), &firmware, invalid, &input, &stop)
            .fault
            .unwrap()
            .fault,
        Fault::InvalidConfig
    );
    assert!(mock.commands.is_empty());
    assert!(!ClassicTiming {
        bitrate: u32::MAX,
        brp: u32::MAX,
        tseg1: u32::MAX,
        tseg2: u32::MAX,
        sjw: 1,
    }
    .valid(160_000_000));
}

#[test]
fn rejected_firmware_clock_and_activation_are_fail_closed() {
    let stop = AtomicBool::new(false);
    let session = session();
    let input = session.input();
    let firmware = Firmware {
        serial: "123456",
        bcd_device: 0x0101,
        main: &[1],
        fpga: &[2],
    };
    let mut mock = Mock::new(&stop);
    mock.reject_command = Some(0x10040);
    let result = bench::run(&mut mock, &device(), &firmware, config(), &input, &stop);
    assert_eq!(
        result.fault.unwrap().fault,
        Fault::Protocol(WireError::DeviceStatus(123))
    );
    assert_eq!(result.stats.main_bytes, 0);
    assert_eq!(mock.ids(), [0x10041, 0x10040]);
    let mut mock = Mock::new(&stop);
    mock.bad_clock = true;
    let result = bench::run(&mut mock, &device(), &firmware, config(), &input, &stop);
    assert_eq!(result.fault.unwrap().fault, Fault::ClockUnavailable);
    assert_eq!(mock.ids().last(), Some(&0x30013));
    let mut mock = Mock::new(&stop);
    mock.fail_command = Some(0x30001);
    mock.reject_command = Some(0x30002);
    let result = bench::run(&mut mock, &device(), &firmware, config(), &input, &stop);
    assert_eq!(
        result.fault.unwrap().fault,
        Fault::Transport(TransportError::Usb(-7))
    );
    assert_eq!(
        result.deactivate_fault.unwrap().fault,
        Fault::Protocol(WireError::DeviceStatus(123))
    );
    assert!(mock.ids().ends_with(&[0x30001, 0x30002]));
    stop.store(true, Ordering::Release);
    let mut mock = Mock::new(&stop);
    let result = bench::run(&mut mock, &device(), &firmware, config(), &input, &stop);
    assert_eq!(result.fault.unwrap().fault, Fault::Cancelled);
    assert!(mock.commands.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the CMake-built libusb test fixture"]
fn actual_libusb_abi_preserves_partial_timeout_and_deactivates_on_failure() {
    use canexus_hardware::vn1600::usb::run_bench;
    use libloading::Library;

    let path =
        PathBuf::from(std::env::var_os("CANEXUS_TEST_LIBUSB").expect("fixture library path"));
    // SAFETY: this exact fixture is built in CI; it cannot access hardware.
    let library = unsafe { Library::new(&path) }.unwrap();
    // SAFETY: all three function signatures match the test fixture.
    let (mode, state, commands) = unsafe {
        (
            library
                .get::<unsafe extern "C" fn(u32)>(b"cx_mock_mode\0")
                .unwrap(),
            library
                .get::<unsafe extern "C" fn() -> u32>(b"cx_mock_state\0")
                .unwrap(),
            library
                .get::<unsafe extern "C" fn() -> u32>(b"cx_mock_commands\0")
                .unwrap(),
        )
    };
    let firmware = Firmware {
        serial: "123456",
        bcd_device: 0x0101,
        main: &[1],
        fpga: &[2],
    };
    for scenario in [20, 21] {
        let session = session();
        let receiver = session.subscribe(SOURCE, 4).unwrap();
        // SAFETY: only this test process accesses its fixture state.
        unsafe { mode(scenario) };
        let stop = AtomicBool::new(false);
        // SAFETY: this is an isolated fake USB library, not physical hardware.
        let result = unsafe {
            run_bench(
                &path,
                &device(),
                &firmware,
                config(),
                &session.input(),
                &stop,
            )
        }
        .unwrap();
        assert_eq!(result.deactivate_fault, None);
        if scenario == 20 {
            assert_eq!(result.stats.submitted, 1);
            let batch = receiver.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(batch.batch.events()[0].value.data(), &[0xab, 0xcd]);
            assert_eq!(
                result.fault.unwrap().fault,
                Fault::Transport(TransportError::Usb(-4))
            );
        } else {
            assert_eq!(result.stats.submitted, 0);
            assert_eq!(
                result.fault.unwrap().fault,
                Fault::Transport(TransportError::Usb(-7))
            );
        }
        // SAFETY: library remains loaded and these are read-only fixture counters.
        assert_eq!(unsafe { state() }, 0);
        // SAFETY: library remains loaded.
        assert_eq!(unsafe { commands() }, 15);
        session.stop();
    }
}
