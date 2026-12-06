use canexus_core::can::{CanFormat, CanFrameError};
use canexus_hardware::vn1600::{
    protocol::{
        boot_info_request, boot_info_response, decode, Decoder, Event, WireError, BOOT_INFO_SIZE,
    },
    Model,
};

fn record(tag: u16, control: u32, identifier: u32, payload: &[u8]) -> Vec<u8> {
    let size = (0x30 + payload.len()).next_multiple_of(4);
    let mut bytes = vec![0; size];
    bytes[..2].copy_from_slice(&(size as u16).to_le_bytes());
    bytes[2..4].copy_from_slice(&tag.to_le_bytes());
    bytes[13] = 3;
    bytes[0x20..0x24].copy_from_slice(&control.to_le_bytes());
    bytes[0x24..0x28].copy_from_slice(&identifier.to_le_bytes());
    bytes[0x30..0x30 + payload.len()].copy_from_slice(payload);
    bytes
}

#[test]
fn original_and_a_models_are_not_interchangeable() {
    assert_eq!(Model::from_pid(0x1060), Model::Vn1630);
    assert_eq!(Model::from_pid(0x1061), Model::Vn1630A);
    assert_eq!(Model::from_pid(0x1062), Model::Vn1630A);
    assert_eq!(Model::from_pid(0x1072), Model::Ambiguous(0x1072));
    assert!(!Model::from_pid(0x1072).has_reference_protocol());
    assert_eq!(Model::from_pid(0x1073), Model::Vn1640A);
    assert!(!Model::Vn1630.has_reference_protocol());
    assert!(!Model::Vn1630A.has_reference_protocol());
    assert!(Model::Vn1640A.has_reference_protocol());
    assert_eq!(Model::from_pid(0x1071), Model::Other(0x1071));
}

#[test]
fn discovery_distinguishes_models_without_opening_usb() {
    use std::{fs, time::SystemTime};

    let root = std::env::temp_dir().join(format!(
        "canexus-vn1600-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fs::create_dir(&root).unwrap();
    let _cleanup = Cleanup(root.clone());
    for (name, vid, pid, address) in [
        ("1-1", "1248", "1073", "7"),
        ("1-2", "1248", "1060", "2"),
        ("1-3", "1248", "1061", "5"),
        ("1-5", "1248", "1072", "9"),
        ("1-4", "abcd", "1073", "1"),
    ] {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        for (key, value) in [
            ("idVendor", vid),
            ("idProduct", pid),
            ("busnum", "1"),
            ("devnum", address),
            ("bcdDevice", "0101"),
        ] {
            fs::write(path.join(key), format!("{value}\n")).unwrap();
        }
    }
    fs::write(root.join("1-1/serial"), "123456\n").unwrap();
    fs::create_dir(root.join("interface-without-vendor")).unwrap();
    #[cfg(target_os = "linux")]
    fs::create_dir(root.join("1-1:1.0")).unwrap();
    let found = canexus_hardware::vn1600::discover_at(&root).unwrap();
    assert_eq!(found.len(), 4);
    assert_eq!(found[0].model, Model::Vn1630);
    assert_eq!(found[1].model, Model::Vn1630A);
    assert_eq!(found[2].model, Model::Vn1640A);
    assert_eq!(found[3].model, Model::Ambiguous(0x1072));
    assert_eq!(found[2].serial.as_deref(), Some("123456"));
    assert_eq!(found[2].bcd_device, Some(0x0101));
    fs::write(root.join("1-1/devnum"), "bad").unwrap();
    assert!(canexus_hardware::vn1600::discover_at(&root).is_err());
}

#[test]
fn every_fragment_boundary_and_multiple_records_preserve_order() {
    let classic = record(0x0400, 3, 0x123, &[1, 2, 3]);
    let other = record(0x0404, 0, 0, &[]);
    let fd = record(0x0400, (1 << 29) | (1 << 30) | 15, (1 << 29) | 7, &[42; 64]);
    let combined = [classic.as_slice(), other.as_slice(), fd.as_slice()].concat();
    let expected = vec![
        decode(&classic).unwrap(),
        decode(&other).unwrap(),
        decode(&fd).unwrap(),
    ];
    for split in 0..=combined.len() {
        let mut decoder = Decoder::default();
        let mut output = Vec::new();
        decoder
            .feed(&combined[..split], |event, raw| {
                output.push((event, raw.to_vec()));
            })
            .unwrap();
        decoder
            .feed(&combined[split..], |event, raw| {
                output.push((event, raw.to_vec()));
            })
            .unwrap();
        decoder.finish().unwrap();
        assert_eq!(
            output.iter().map(|(event, _)| *event).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(output[0].1, classic);
        assert_eq!(output[1].1, other);
        assert_eq!(output[2].1, fd);
    }
    let mut decoder = Decoder::default();
    let mut count = 0;
    for byte in combined {
        decoder.feed(&[byte], |_, _| count += 1).unwrap();
    }
    assert_eq!(count, 3);
    decoder.finish().unwrap();
}

#[test]
fn can_fd_all_dlc_and_explicit_esi_validation() {
    use canexus_core::can::payload_len_from_dlc;

    for dlc in 0..16 {
        let length = payload_len_from_dlc(CanFormat::Fd, dlc).unwrap();
        let bytes = record(
            0x0400,
            (1 << 29) | (1 << 30) | u32::from(dlc),
            (1 << 29) | 0x1fff_ffff,
            &vec![0xab; usize::from(length)],
        );
        let Event::Receive(frame) = decode(&bytes).unwrap() else {
            panic!("expected RX");
        };
        assert_eq!(frame.channel, 3);
        assert!(frame.id().is_extended());
        assert_eq!(frame.dlc(), dlc);
        assert!(frame.brs());
        assert_eq!(frame.data().len(), usize::from(length));
        assert_eq!(frame.to_core(None), Err(WireError::UnverifiedEsi));
        assert!(
            frame
                .to_core(Some(true))
                .unwrap()
                .flags()
                .error_state_indicator
        );
    }
}

#[test]
fn remote_frames_status_and_corruption_are_not_fabricated() {
    let remote = record(0x0400, (1 << 4) | 8, 0x123, &[]);
    let Event::Receive(frame) = decode(&remote).unwrap() else {
        panic!("expected RX");
    };
    assert!(frame.remote());
    assert!(frame.data().is_empty());
    assert_eq!(frame.to_core(None).unwrap().dlc(), 8);
    assert_eq!(
        decode(&record(0x0400, 0, 0x800, &[])),
        Err(WireError::InvalidId)
    );
    assert_eq!(
        decode(&record(0x0400, 9, 0x123, &[])),
        Err(WireError::Frame(CanFrameError::InvalidDlc))
    );
    assert_eq!(
        decode(&record(0x0400, (1 << 29) | 15, 0x123, &[0; 8])),
        Err(WireError::Truncated)
    );
    assert!(matches!(
        decode(&record(0x0402, 0, 0, &[])),
        Ok(Event::Other { tag: 0x0402, .. })
    ));
    let mut decoder = Decoder::default();
    assert_eq!(
        decoder.feed(&[3, 0, 1, 0], |_, _| {}),
        Err(WireError::InvalidSize)
    );
    assert_eq!(decoder.feed(&remote, |_, _| {}), Err(WireError::Poisoned));
    let mut decoder = Decoder::default();
    decoder.feed(&remote[..3], |_, _| {}).unwrap();
    assert_eq!(decoder.finish(), Err(WireError::Truncated));
}

#[test]
fn boot_response_requires_matching_length_command_and_success_status() {
    let mut response = boot_info_request();
    assert_eq!(response.len(), BOOT_INFO_SIZE);
    assert_eq!(
        boot_info_response(&response).unwrap().len(),
        BOOT_INFO_SIZE - 16
    );
    assert_eq!(
        boot_info_response(&response[..15]),
        Err(WireError::InvalidSize)
    );
    response[4] ^= 1;
    assert_eq!(boot_info_response(&response), Err(WireError::WrongCommand));
    response[4] ^= 1;
    response[12] = 7;
    assert_eq!(
        boot_info_response(&response),
        Err(WireError::DeviceStatus(7))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn probe_rejects_vn1630_before_loading_any_library() {
    use canexus_hardware::vn1600::{
        usb::{probe_boot_info, ProbeError},
        UsbDevice,
    };

    let device = UsbDevice {
        model: Model::Vn1630,
        pid: 0x1060,
        bus: 1,
        address: 2,
        serial: None,
        product: None,
        bcd_device: None,
        sysfs_path: std::path::PathBuf::new(),
    };
    // SAFETY: the unsupported model is rejected before loading or USB access.
    let result = unsafe { probe_boot_info(std::path::Path::new("/missing.so"), &device) };
    assert!(matches!(
        result,
        Err(ProbeError::UnsupportedModel(Model::Vn1630))
    ));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires the CMake-built libusb test fixture"]
fn libusb_probe_validates_identity_transfers_status_and_cleanup() {
    use std::path::PathBuf;

    use canexus_hardware::vn1600::{
        usb::{probe_boot_info, ProbeError},
        UsbDevice,
    };
    use libloading::Library;

    let path =
        PathBuf::from(std::env::var_os("CANEXUS_TEST_LIBUSB").expect("fixture library path"));
    let device = UsbDevice {
        model: Model::Vn1640A,
        pid: 0x1073,
        bus: 1,
        address: 7,
        serial: Some("123456".into()),
        product: None,
        bcd_device: Some(0x0101),
        sysfs_path: PathBuf::new(),
    };
    // SAFETY: this is the exact fixture built in CI, not a physical USB library.
    let library = unsafe { Library::new(&path) }.unwrap();
    // SAFETY: the test fixture exports these exact signatures.
    let state = unsafe {
        library
            .get::<unsafe extern "C" fn() -> u32>(b"cx_mock_state\0")
            .unwrap()
    };
    // SAFETY: the test fixture exports these exact signatures.
    let transfers = unsafe {
        library
            .get::<unsafe extern "C" fn() -> u32>(b"cx_mock_transfers\0")
            .unwrap()
    };
    // SAFETY: the test fixture exports these exact signatures.
    let mode = unsafe {
        library
            .get::<unsafe extern "C" fn(u32)>(b"cx_mock_mode\0")
            .unwrap()
    };
    for scenario in 0..=8 {
        // SAFETY: the fixture is held live and this test owns its state.
        unsafe { mode(scenario) };
        // SAFETY: the fixture has no hardware access.
        let result = unsafe { probe_boot_info(&path, &device) };
        match scenario {
            0 => assert_eq!(result.unwrap()[16], 0x42),
            1 | 3 => assert!(matches!(result, Err(ProbeError::IdentityChanged))),
            2 => assert!(matches!(result, Err(ProbeError::InterfaceBusy))),
            4 => assert!(matches!(result, Err(ProbeError::ShortTransfer))),
            5 => assert!(matches!(
                result,
                Err(ProbeError::Wire(WireError::WrongCommand))
            )),
            6 => assert!(matches!(
                result,
                Err(ProbeError::Wire(WireError::DeviceStatus(123)))
            )),
            7 => assert!(matches!(result, Err(ProbeError::Usb(-1)))),
            8 => assert!(matches!(result, Err(ProbeError::Usb(-7)))),
            _ => unreachable!(),
        }
        // SAFETY: fixture is live; counters have no side effects.
        assert_eq!(
            unsafe { state() },
            0,
            "scenario {scenario} leaked a USB resource"
        );
        let expected = match scenario {
            1..=3 => 0,
            4 => 1,
            _ => 2,
        };
        // SAFETY: fixture is live; counters have no side effects.
        assert_eq!(unsafe { transfers() }, expected);
    }
}
