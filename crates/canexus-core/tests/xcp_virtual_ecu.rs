use canexus_core::xcp::virtual_ecu::{
    Config, ConfigError, Delivery, LinkError, MemoryRegion, ReadAccess, VirtualEcu, VirtualLink,
};
use canexus_core::xcp::{
    AddressGranularity, ByteOrder, CommandKind, Error, Response, State, Status,
};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(10);
const IMMEDIATE: Delivery = Delivery::ReplyAfter(Duration::ZERO);

fn config() -> Config {
    Config {
        byte_order: ByteOrder::LittleEndian,
        granularity: AddressGranularity::Byte,
        max_cto: 8,
        max_dto: 8,
        calibration_locked: false,
    }
}

fn region(base: u32, data: &[u8]) -> MemoryRegion<'_> {
    MemoryRegion {
        extension: 0,
        base,
        data,
        access: ReadAccess::Allowed,
    }
}

fn connected<'a>(config: Config, regions: &'a [MemoryRegion<'a>]) -> VirtualLink<'a> {
    let mut link = VirtualLink::new(VirtualEcu::new(config, regions).unwrap());
    assert!(matches!(
        link.connect(IMMEDIATE, TIMEOUT),
        Ok(Response::Connected(_))
    ));
    link
}

#[test]
fn raw_server_golden_packets() {
    let regions = [region(0x1234, &[0x11, 0x22, 0x33, 0x44])];
    let mut ecu = VirtualEcu::new(config(), &regions).unwrap();
    assert_eq!(ecu.process(&[]), None);
    assert_eq!(ecu.process(&[0xfd]), None);
    assert_eq!(ecu.process(&[0xfe]), None);
    assert_eq!(ecu.process(&[0xff, 1]).unwrap().as_bytes(), &[0xfe, 0x22]);
    assert!(!ecu.is_connected());
    assert_eq!(
        ecu.process(&[0xff, 0]).unwrap().as_bytes(),
        &[0xff, 1, 0, 8, 8, 0, 1, 1]
    );
    assert!(ecu.is_connected());
    assert_eq!(
        ecu.process(&[0xfd]).unwrap().as_bytes(),
        &[0xff, 0, 0, 0, 0, 0]
    );
    assert_eq!(
        ecu.process(&[0xf4, 2, 0, 0, 0x35, 0x12, 0, 0])
            .unwrap()
            .as_bytes(),
        &[0xff, 0x22, 0x33]
    );
    assert_eq!(ecu.process(&[0xfe]).unwrap().as_bytes(), &[0xff]);
    assert!(!ecu.is_connected());
    assert_eq!(ecu.process(&[0xfd]), None);
}

#[test]
fn raw_big_endian_dword_wire_layout() {
    let regions = [MemoryRegion {
        extension: 9,
        ..region(0x1234_5678, &[1, 2, 3, 4, 5, 6, 7, 8])
    }];
    let mut ecu = VirtualEcu::new(
        Config {
            byte_order: ByteOrder::BigEndian,
            granularity: AddressGranularity::Dword,
            max_cto: 16,
            max_dto: 0x1234,
            ..config()
        },
        &regions,
    )
    .unwrap();
    assert_eq!(
        ecu.process(&[0xff, 0]).unwrap().as_bytes(),
        &[0xff, 1, 5, 16, 0x12, 0x34, 1, 1]
    );
    assert_eq!(
        ecu.process(&[0xf4, 1, 0, 9, 0x12, 0x34, 0x56, 0x79])
            .unwrap()
            .as_bytes(),
        &[0xff, 0, 0, 0, 5, 6, 7, 8]
    );
}

#[test]
fn client_server_matrix_and_reconnect() {
    let bytes = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
    let regions = [region(0x100, &bytes)];
    for byte_order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
        for granularity in [
            AddressGranularity::Byte,
            AddressGranularity::Word,
            AddressGranularity::Dword,
        ] {
            let width = granularity.bytes();
            let mut link = connected(
                Config {
                    byte_order,
                    granularity,
                    ..config()
                },
                &regions,
            );
            assert_eq!(
                link.short_upload(0x101, 0, 1, IMMEDIATE, TIMEOUT),
                Ok(Response::Read(&bytes[width..2 * width]))
            );
            assert_eq!(
                link.get_status(IMMEDIATE, TIMEOUT),
                Ok(Response::Status(Status {
                    session_flags: 0,
                    protection_flags: 0,
                    state_number: 0,
                    configuration_id: 0,
                }))
            );
            assert_eq!(
                link.disconnect(IMMEDIATE, TIMEOUT),
                Ok(Response::Disconnected)
            );
            assert_eq!(link.state(), State::Disconnected);
            assert!(!link.ecu_connected());
            assert!(matches!(
                link.connect(IMMEDIATE, TIMEOUT),
                Ok(Response::Connected(_))
            ));
        }
    }
}

#[test]
fn address_extensions_bounds_and_region_permissions() {
    let regions = [
        region(0, &[1, 2]),
        region(2, &[3, 4]),
        MemoryRegion {
            access: ReadAccess::Denied,
            ..region(10, &[5, 6])
        },
        MemoryRegion {
            extension: 1,
            ..region(0, &[7, 8])
        },
        MemoryRegion {
            extension: 255,
            ..region(u32::MAX, &[9])
        },
    ];
    let mut link = connected(config(), &regions);
    for (address, extension, expected) in [(0, 0, 1), (2, 0, 3), (0, 1, 7), (u32::MAX, 255, 9)] {
        assert_eq!(
            link.short_upload(address, extension, 1, IMMEDIATE, TIMEOUT),
            Ok(Response::Read(&[expected]))
        );
    }
    for (address, extension, count, code) in [
        (1, 0, 2, 0x22),
        (4, 0, 1, 0x22),
        (0, 2, 1, 0x22),
        (10, 0, 1, 0x24),
        (u32::MAX, 255, 2, 0x22),
    ] {
        assert_eq!(
            link.short_upload(address, extension, count, IMMEDIATE, TIMEOUT),
            Ok(Response::Rejected {
                command: CommandKind::ShortUpload,
                code,
            })
        );
        assert!(matches!(link.state(), State::Connected(_)));
    }
}

#[test]
fn locked_ecu_advertises_protection_and_refuses_reads() {
    let regions = [region(0, &[1, 2])];
    let mut link = connected(
        Config {
            calibration_locked: true,
            ..config()
        },
        &regions,
    );
    let Response::Status(status) = link.get_status(IMMEDIATE, TIMEOUT).unwrap() else {
        panic!("expected GET_STATUS");
    };
    assert_eq!(status.protection_flags, 1);
    assert_eq!(
        link.short_upload(0, 0, 1, IMMEDIATE, TIMEOUT),
        Ok(Response::Rejected {
            command: CommandKind::ShortUpload,
            code: 0x25,
        })
    );
}

#[test]
fn malformed_and_unsupported_commands_cannot_modify_state_or_memory() {
    let regions = [region(0, &[0x11, 0x22])];
    let mut ecu = VirtualEcu::new(config(), &regions).unwrap();
    ecu.process(&[0xff, 0]).unwrap();
    for request in [
        &[0xff][..],
        &[0xfe, 0][..],
        &[0xfd, 0][..],
        &[0xf5][..],
        &[0xfa][..],
        &[0xf4, 1, 0, 0, 0, 0, 0][..],
        &[0xf4, 1, 0, 0, 0, 0, 0, 0, 0][..],
    ] {
        assert_eq!(ecu.process(request).unwrap().as_bytes(), &[0xfe, 0x21]);
        assert!(ecu.is_connected());
    }
    for count in [0, 8, 255] {
        assert_eq!(
            ecu.process(&[0xf4, count, 0, 0, 0, 0, 0, 0])
                .unwrap()
                .as_bytes(),
            &[0xfe, 0x22]
        );
    }
    for pid in [0xf0, 0xef, 0xf6, 0xf8, 0x00] {
        assert_eq!(ecu.process(&[pid]).unwrap().as_bytes(), &[0xfe, 0x20]);
    }
    assert_eq!(
        ecu.process(&[0xf4, 2, 0, 0, 0, 0, 0, 0])
            .unwrap()
            .as_bytes(),
        &[0xff, 0x11, 0x22]
    );
}

#[test]
fn invalid_region_configurations_fail_before_connect() {
    let cfg = Config {
        granularity: AddressGranularity::Word,
        ..config()
    };
    for (regions, expected) in [
        (
            [region(0, &[1, 2]), region(1, &[])],
            ConfigError::EmptyOrMisalignedRegion { index: 1 },
        ),
        (
            [region(0, &[1, 2]), region(1, &[3])],
            ConfigError::EmptyOrMisalignedRegion { index: 1 },
        ),
        (
            [region(0, &[1, 2]), region(u32::MAX, &[1, 2, 3, 4])],
            ConfigError::AddressOverflow { index: 1 },
        ),
        (
            [region(0, &[1, 2, 3, 4]), region(1, &[5, 6])],
            ConfigError::UnsortedOrOverlappingRegion { index: 1 },
        ),
        (
            [region(4, &[1, 2]), region(0, &[3, 4])],
            ConfigError::UnsortedOrOverlappingRegion { index: 1 },
        ),
    ] {
        assert_eq!(VirtualEcu::new(cfg, &regions).unwrap_err(), expected);
    }
    let too_many = [region(0, &[0]); 257];
    assert_eq!(
        VirtualEcu::new(config(), &too_many).unwrap_err(),
        ConfigError::TooManyRegions
    );
    assert_eq!(
        VirtualEcu::new(
            Config {
                max_cto: 7,
                ..config()
            },
            &[]
        )
        .unwrap_err(),
        ConfigError::InvalidPacketLimits
    );
    assert_eq!(
        VirtualEcu::new(
            Config {
                max_dto: 0,
                ..config()
            },
            &[]
        )
        .unwrap_err(),
        ConfigError::InvalidPacketLimits
    );
}

#[test]
fn delivery_deadline_and_loss_require_explicit_recovery() {
    for (delivery, ecu_connected) in [
        (Delivery::DropRequest, false),
        (Delivery::DropResponse, true),
        (
            Delivery::ReplyAfter(TIMEOUT + Duration::from_nanos(1)),
            true,
        ),
    ] {
        let mut link = VirtualLink::new(VirtualEcu::new(config(), &[]).unwrap());
        assert_eq!(link.connect(delivery, TIMEOUT), Err(LinkError::Timeout));
        assert_eq!(link.ecu_connected(), ecu_connected);
        assert_eq!(link.state(), State::RecoveryRequired);
        assert_eq!(
            link.connect(IMMEDIATE, TIMEOUT),
            Err(LinkError::Protocol(Error::RecoveryRequired))
        );
        link.recover();
        assert_eq!(link.state(), State::Disconnected);
        assert!(!link.ecu_connected());
        assert!(matches!(
            link.connect(Delivery::ReplyAfter(TIMEOUT), TIMEOUT),
            Ok(Response::Connected(_))
        ));
    }
}

#[test]
fn lost_disconnect_response_and_transport_disconnect_are_distinct() {
    let mut link = connected(config(), &[]);
    assert_eq!(
        link.disconnect(Delivery::DropResponse, TIMEOUT),
        Err(LinkError::Timeout)
    );
    assert!(!link.ecu_connected());
    assert_eq!(link.state(), State::RecoveryRequired);
    link.recover();
    link.connect(IMMEDIATE, TIMEOUT).unwrap();
    assert_eq!(
        link.get_status(Delivery::Disconnect, TIMEOUT),
        Err(LinkError::Disconnected)
    );
    assert!(!link.ecu_connected());
    assert_eq!(link.state(), State::RecoveryRequired);
}

#[test]
fn client_validation_does_not_send_or_invalidate() {
    let regions = [region(0, &[1])];
    let mut link = connected(config(), &regions);
    assert_eq!(
        link.short_upload(0, 0, 0, Delivery::Disconnect, TIMEOUT),
        Err(LinkError::Protocol(Error::ZeroElements))
    );
    assert!(link.ecu_connected());
    assert_eq!(
        link.short_upload(0, 0, 1, IMMEDIATE, Duration::ZERO),
        Ok(Response::Read(&[1]))
    );
}

#[test]
fn independent_endpoints_cannot_share_fixture_or_recovery_state() {
    let first = [region(0, &[1, 2])];
    let second = [region(0, &[3, 4])];
    let mut first = connected(config(), &first);
    let mut second = connected(config(), &second);
    assert_eq!(
        first.short_upload(0, 0, 1, Delivery::DropResponse, TIMEOUT),
        Err(LinkError::Timeout)
    );
    assert_eq!(
        second.short_upload(0, 0, 2, IMMEDIATE, TIMEOUT),
        Ok(Response::Read(&[3, 4]))
    );
    first.recover();
    first.connect(IMMEDIATE, TIMEOUT).unwrap();
    assert_eq!(
        first.short_upload(0, 0, 2, IMMEDIATE, TIMEOUT),
        Ok(Response::Read(&[1, 2]))
    );
    assert!(matches!(second.state(), State::Connected(_)));
}

#[test]
fn maximum_cto_read_is_bounded_and_exact() {
    let data = [0x55; 254];
    let regions = [region(0, &data)];
    let mut link = connected(
        Config {
            max_cto: 255,
            max_dto: 1024,
            ..config()
        },
        &regions,
    );
    assert_eq!(
        link.short_upload(0, 0, 254, IMMEDIATE, TIMEOUT),
        Ok(Response::Read(&data))
    );
    assert_eq!(
        link.short_upload(0, 0, 255, IMMEDIATE, TIMEOUT),
        Err(LinkError::Protocol(Error::ReadTooLarge {
            requested: 255,
            maximum: 254,
        }))
    );
}
