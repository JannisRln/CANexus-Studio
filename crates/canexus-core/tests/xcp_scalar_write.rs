use canexus_core::xcp::identity::{Compatibility, UnknownReason};
use canexus_core::xcp::scalar::{
    Codec, CodecError, ElementMap, MapError, RawValue, ScalarType, Width,
};
use canexus_core::xcp::virtual_ecu::{
    Config, ConfigError, Delivery, LinkError, MemoryRegion, ReadAccess, ScalarLinkError,
    VirtualEcu, VirtualLink,
};
use canexus_core::xcp::{
    AddressGranularity, ByteOrder, CommandKind, Error, Padding, Response, Session, State,
    WriteAccess,
};
use std::time::Duration;

const MATCH: WriteAccess = WriteAccess {
    transmit_armed: true,
    context_revision: 1,
    compatibility: Compatibility::Match,
    mismatch_acknowledged: false,
};
const UNKNOWN: WriteAccess = WriteAccess {
    transmit_armed: true,
    context_revision: 1,
    compatibility: Compatibility::Unknown(UnknownReason::MissingEcuIdentity),
    mismatch_acknowledged: false,
};
const MISMATCH: WriteAccess = WriteAccess {
    transmit_armed: true,
    context_revision: 1,
    compatibility: Compatibility::Mismatch,
    mismatch_acknowledged: false,
};
const DISARMED: WriteAccess = WriteAccess {
    transmit_armed: false,
    ..MATCH
};
const NOW: Delivery = Delivery::ReplyAfter(Duration::ZERO);
const TIMEOUT: Duration = Duration::from_millis(10);

fn session(
    order: ByteOrder,
    granularity: AddressGranularity,
    max_cto: u8,
    resources: u8,
    padding: Padding,
) -> Session {
    let mut session = Session::new(max_cto, 64, padding).unwrap();
    session.connect().unwrap();
    let (endian, dto) = match order {
        ByteOrder::LittleEndian => (0, [64, 0]),
        ByteOrder::BigEndian => (1, [0, 64]),
    };
    let ag = match granularity {
        AddressGranularity::Byte => 0,
        AddressGranularity::Word => 2,
        AddressGranularity::Dword => 4,
    };
    assert!(matches!(
        session.receive(&[0xff, resources, ag | endian, max_cto, dto[0], dto[1], 1, 1]),
        Ok(Response::Connected(_))
    ));
    session
}

fn byte_session() -> Session {
    session(
        ByteOrder::LittleEndian,
        AddressGranularity::Byte,
        8,
        1,
        Padding::Exact,
    )
}

fn config(order: ByteOrder, granularity: AddressGranularity, locked: bool) -> Config {
    Config {
        byte_order: order,
        granularity,
        max_cto: 16,
        max_dto: 16,
        calibration_locked: locked,
    }
}

#[test]
fn scalar_codec_preserves_target_bytes_and_all_integer_boundaries() {
    for order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
        for (width, unsigned, min, max) in [
            (
                Width::One,
                u64::from(u8::MAX),
                i64::from(i8::MIN),
                i64::from(i8::MAX),
            ),
            (
                Width::Two,
                u64::from(u16::MAX),
                i64::from(i16::MIN),
                i64::from(i16::MAX),
            ),
            (
                Width::Four,
                u64::from(u32::MAX),
                i64::from(i32::MIN),
                i64::from(i32::MAX),
            ),
            (Width::Eight, u64::MAX, i64::MIN, i64::MAX),
        ] {
            let codec = Codec::new(ScalarType::Unsigned(width), order);
            let encoded = codec.encode(RawValue::Unsigned(unsigned)).unwrap();
            assert_eq!(encoded.as_bytes().len(), width.bytes());
            assert!(encoded.as_bytes().iter().all(|&b| b == 0xff));
            assert_eq!(
                codec.decode(encoded.as_bytes()),
                Ok(RawValue::Unsigned(unsigned))
            );
            if let Some(too_large) = unsigned.checked_add(1) {
                assert_eq!(
                    codec.encode(RawValue::Unsigned(too_large)),
                    Err(CodecError::OutOfRange)
                );
            }
            assert_eq!(
                codec.encode(RawValue::Signed(0)),
                Err(CodecError::WrongType)
            );
            let signed = Codec::new(ScalarType::Signed(width), order);
            for n in [min, max, -1, 0] {
                let value = RawValue::Signed(n);
                let bytes = signed.encode(value).unwrap();
                assert_eq!(signed.decode(bytes.as_bytes()), Ok(value));
            }
            if let Some(too_large) = max.checked_add(1) {
                assert_eq!(
                    signed.encode(RawValue::Signed(too_large)),
                    Err(CodecError::OutOfRange)
                );
            }
            if let Some(too_small) = min.checked_sub(1) {
                assert_eq!(
                    signed.encode(RawValue::Signed(too_small)),
                    Err(CodecError::OutOfRange)
                );
            }
        }
        let codec = Codec::from_dwarf_base(7, 4, order).unwrap();
        let data = codec.encode(RawValue::Unsigned(0x1234_5678)).unwrap();
        let expected = match order {
            ByteOrder::LittleEndian => [0x78, 0x56, 0x34, 0x12],
            ByteOrder::BigEndian => [0x12, 0x34, 0x56, 0x78],
        };
        assert_eq!(data.as_bytes(), &expected);
        assert_eq!(
            codec.decode(&expected[..3]),
            Err(CodecError::WrongLength {
                expected: 4,
                actual: 3
            })
        );
        let boolean = Codec::from_dwarf_base(2, 1, order).unwrap();
        assert_eq!(boolean.decode(&[2]), Err(CodecError::NonCanonicalBoolean));
        assert_eq!(boolean.decode(&[0]), Ok(RawValue::Bool(false)));
        assert_eq!(
            boolean.encode(RawValue::Bool(true)).unwrap().as_bytes(),
            &[1]
        );
    }
    assert_eq!(
        Codec::from_dwarf_base(4, 16, ByteOrder::LittleEndian),
        Err(CodecError::UnsupportedRepresentation)
    );
    assert_eq!(
        Codec::from_dwarf_base(1, 4, ByteOrder::LittleEndian),
        Err(CodecError::UnsupportedRepresentation)
    );
}

#[test]
fn raw_float_bits_and_exact_numeric_conversion_are_separate() {
    for order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
        let single = Codec::new(ScalarType::Float32, order);
        for bits in [0x8000_0000, 0x7fc0_1234, 0x7f80_0000, 0x3f80_0000, 1] {
            let value = RawValue::Float32Bits(bits);
            assert_eq!(
                single.decode(single.encode(value).unwrap().as_bytes()),
                Ok(value)
            );
        }
        assert_eq!(
            single.exact_number(RawValue::Float32Bits(0x7fc0_1234)),
            Err(CodecError::NonFinite)
        );
        assert_eq!(single.from_exact_number(0.1), Err(CodecError::Inexact));
        assert_eq!(
            single.from_exact_number(1.25),
            Ok(RawValue::Float32Bits(1.25f32.to_bits()))
        );
        assert_eq!(
            single.from_exact_number(-0.0),
            Ok(RawValue::Float32Bits(0x8000_0000))
        );
        let double = Codec::new(ScalarType::Float64, order);
        let value = RawValue::Float64Bits(0x7ff8_0000_0000_1234);
        assert_eq!(
            double.decode(double.encode(value).unwrap().as_bytes()),
            Ok(value)
        );
        assert_eq!(
            double.from_exact_number(f64::INFINITY),
            Err(CodecError::NonFinite)
        );
        let unsigned = Codec::new(ScalarType::Unsigned(Width::Eight), order);
        assert_eq!(
            unsigned.exact_number(RawValue::Unsigned((1u64 << 53) + 1)),
            Err(CodecError::Inexact)
        );
        assert_eq!(
            unsigned.exact_number(RawValue::Unsigned(u64::MAX)),
            Err(CodecError::Inexact)
        );
        assert_eq!(
            unsigned.exact_number(RawValue::Unsigned(1u64 << 63)),
            Ok(9223372036854775808.0)
        );
        assert_eq!(
            unsigned.from_exact_number(18446744073709551616.0),
            Err(CodecError::OutOfRange)
        );
        assert_eq!(unsigned.from_exact_number(1.5), Err(CodecError::Inexact));
        let signed = Codec::new(ScalarType::Signed(Width::Eight), order);
        assert_eq!(
            signed.exact_number(RawValue::Signed(i64::MAX)),
            Err(CodecError::Inexact)
        );
        assert_eq!(
            signed.from_exact_number(-9223372036854775808.0),
            Ok(RawValue::Signed(i64::MIN))
        );
        assert_eq!(
            signed.from_exact_number(9223372036854775808.0),
            Err(CodecError::OutOfRange)
        );
    }
}

#[test]
fn explicit_map_checks_ranges_and_keeps_memory_and_wire_byte_order_separate() {
    let codec = Codec::new(ScalarType::Unsigned(Width::Four), ByteOrder::BigEndian);
    let mapping = ElementMap::new(0x8000_0000, 16, 5, 0x100, AddressGranularity::Word).unwrap();
    let mapped = mapping.map(0x8000_0004, codec).unwrap();
    assert_eq!(
        (mapped.address(), mapped.extension(), mapped.elements()),
        (0x102, 5, 2)
    );
    assert_eq!(mapping.map(0x8000_0001, codec), Err(MapError::Misaligned));
    assert_eq!(mapping.map(0x8000_000e, codec), Err(MapError::OutsideRange));
    assert_eq!(mapping.map(0x7fff_fffc, codec), Err(MapError::OutsideRange));
    assert_eq!(
        ElementMap::new(0, 0, 0, 0, AddressGranularity::Byte),
        Err(MapError::InvalidRange)
    );
    assert_eq!(
        ElementMap::new(u64::MAX - 1, 3, 0, 0, AddressGranularity::Byte),
        Err(MapError::AddressOverflow)
    );
    assert_eq!(
        ElementMap::new(0, 8, 0, u32::MAX, AddressGranularity::Dword),
        Err(MapError::AddressOverflow)
    );
    assert!(ElementMap::new(u64::MAX, 1, 0, u32::MAX, AddressGranularity::Byte).is_ok());
    let mut session = session(
        ByteOrder::LittleEndian,
        AddressGranularity::Word,
        16,
        1,
        Padding::Exact,
    );
    assert_eq!(
        mapped.read(&mut session).unwrap().as_bytes(),
        &[0xf4, 2, 0, 5, 2, 1, 0, 0]
    );
    let Response::Read(data) = session.receive(&[0xff, 0, 0x12, 0x34, 0x56, 0x78]).unwrap() else {
        panic!("expected read");
    };
    assert_eq!(
        mapped.codec().decode(data),
        Ok(RawValue::Unsigned(0x1234_5678))
    );
    assert_eq!(
        mapped
            .prepare_write(&mut session, RawValue::Unsigned(0xabcdef01), MATCH)
            .unwrap()
            .as_bytes(),
        &[0xf6, 0, 0, 5, 2, 1, 0, 0]
    );
    assert_eq!(session.receive(&[0xff]), Ok(Response::WritePrepared));
    assert_eq!(
        session.download_prepared(MATCH).unwrap().as_bytes(),
        &[0xf0, 2, 0xab, 0xcd, 0xef, 1]
    );
    assert_eq!(session.receive(&[0xff]), Ok(Response::Written));
    assert_eq!(
        mapped.read(&mut byte_session()),
        Err(MapError::GranularityChanged)
    );
}

#[test]
fn two_phase_wire_layout_matrix_and_cto_bounds() {
    for order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
        for granularity in [
            AddressGranularity::Byte,
            AddressGranularity::Word,
            AddressGranularity::Dword,
        ] {
            let mut s = session(order, granularity, 16, 1, Padding::Exact);
            let width = granularity.bytes();
            let header = width.max(2);
            let data = [1, 2, 3, 4, 5, 6, 7, 8];
            let address = match order {
                ByteOrder::LittleEndian => [0x78, 0x56, 0x34, 0x12],
                ByteOrder::BigEndian => [0x12, 0x34, 0x56, 0x78],
            };
            let command = s.prepare_write(0x1234_5678, 9, &data, MATCH).unwrap();
            assert_eq!(&command.as_bytes()[..4], &[0xf6, 0, 0, 9]);
            assert_eq!(&command.as_bytes()[4..], &address);
            assert_eq!(s.pending_command(), Some(CommandKind::SetMta));
            assert_eq!(s.download_prepared(MATCH), Err(Error::Busy));
            assert!(matches!(
                s.receive(&[0xfd, 1]),
                Ok(Response::Unsolicited { .. })
            ));
            assert_eq!(s.receive(&[0xff]), Ok(Response::WritePrepared));
            let command = s.download_prepared(MATCH).unwrap();
            assert_eq!(&command.as_bytes()[..2], &[0xf0, (8 / width) as u8]);
            assert!(command.as_bytes()[2..header].iter().all(|&b| b == 0));
            assert_eq!(&command.as_bytes()[header..], &data);
            assert_eq!(s.receive(&[0xff]), Ok(Response::Written));
            assert_eq!(s.download_prepared(MATCH), Err(Error::NoPreparedWrite));
            let mut narrow = session(order, granularity, 8, 1, Padding::Exact);
            let maximum = (8 - header) / width * width;
            assert_eq!(
                narrow.prepare_write(0, 0, &data, MATCH),
                Err(Error::WriteTooLarge {
                    requested: 8,
                    maximum
                })
            );
            assert_eq!(
                narrow.prepare_write(0, 0, &[], MATCH),
                Err(Error::MisalignedWrite)
            );
            if width > 1 {
                assert_eq!(
                    narrow.prepare_write(0, 0, &[1], MATCH),
                    Err(Error::MisalignedWrite)
                );
            }
            assert_eq!(narrow.pending_command(), None);
        }
    }
}

#[test]
fn write_authorization_is_rechecked_and_any_intervening_command_discards_plan() {
    let mut s = byte_session();
    assert_eq!(
        s.prepare_write(0, 0, &[1], DISARMED),
        Err(Error::WriteNotArmed)
    );
    assert_eq!(
        s.prepare_write(0, 0, &[1], MISMATCH),
        Err(Error::MismatchNotAcknowledged)
    );
    let mut unavailable = session(
        ByteOrder::LittleEndian,
        AddressGranularity::Byte,
        8,
        4,
        Padding::Exact,
    );
    assert_eq!(
        unavailable.prepare_write(0, 0, &[1], MATCH),
        Err(Error::CalibrationUnavailable)
    );
    let acknowledged = WriteAccess {
        mismatch_acknowledged: true,
        ..MISMATCH
    };
    s.prepare_write(0, 0, &[1], acknowledged).unwrap();
    s.receive(&[0xff]).unwrap();
    assert_eq!(
        s.download_prepared(MISMATCH),
        Err(Error::MismatchNotAcknowledged)
    );
    assert_eq!(
        s.download_prepared(acknowledged),
        Err(Error::NoPreparedWrite)
    );
    s.prepare_write(0, 0, &[1], MATCH).unwrap();
    s.receive(&[0xff]).unwrap();
    assert_eq!(s.download_prepared(DISARMED), Err(Error::WriteNotArmed));
    assert_eq!(s.download_prepared(MATCH), Err(Error::NoPreparedWrite));
    s.prepare_write(0, 0, &[1], MATCH).unwrap();
    s.receive(&[0xff]).unwrap();
    assert_eq!(
        s.download_prepared(UNKNOWN),
        Err(Error::WriteContextChanged)
    );
    s.prepare_write(0, 0, &[1], MATCH).unwrap();
    s.receive(&[0xff]).unwrap();
    let replaced = WriteAccess {
        context_revision: 2,
        ..MATCH
    };
    assert_eq!(
        s.download_prepared(replaced),
        Err(Error::WriteContextChanged)
    );
    assert_eq!(s.download_prepared(MATCH), Err(Error::NoPreparedWrite));
    s.prepare_write(0, 0, &[1], UNKNOWN).unwrap();
    s.receive(&[0xff]).unwrap();
    s.get_status().unwrap();
    s.receive(&[0xff, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(s.download_prepared(UNKNOWN), Err(Error::NoPreparedWrite));
    s.prepare_write(0, 0, &[1], UNKNOWN).unwrap();
    s.receive(&[0xff]).unwrap();
    s.discard_prepared_write().unwrap();
    assert_eq!(s.download_prepared(UNKNOWN), Err(Error::NoPreparedWrite));
    s.prepare_write(0, 0, &[1], UNKNOWN).unwrap();
    s.receive(&[0xff]).unwrap();
    s.download_prepared(UNKNOWN).unwrap();
    assert_eq!(s.receive(&[0xff]), Ok(Response::Written));
}

#[test]
fn negative_malformed_and_termination_responses_do_not_leave_stale_write_plans() {
    let mut s = byte_session();
    s.prepare_write(0, 0, &[1], MATCH).unwrap();
    assert_eq!(
        s.receive(&[0xfe, 0x25]),
        Ok(Response::Rejected {
            command: CommandKind::SetMta,
            code: 0x25
        })
    );
    assert_eq!(s.download_prepared(MATCH), Err(Error::NoPreparedWrite));
    s.prepare_write(0, 0, &[1], MATCH).unwrap();
    s.receive(&[0xff]).unwrap();
    s.download_prepared(MATCH).unwrap();
    assert_eq!(
        s.receive(&[0xfe, 0x24]),
        Ok(Response::Rejected {
            command: CommandKind::Download,
            code: 0x24
        })
    );
    assert_eq!(s.download_prepared(MATCH), Err(Error::NoPreparedWrite));
    s.prepare_write(0, 0, &[1], MATCH).unwrap();
    assert!(matches!(
        s.receive(&[0xff, 0]),
        Err(Error::InvalidLength { .. })
    ));
    assert_eq!(s.state(), State::RecoveryRequired);
    assert_eq!(s.download_prepared(MATCH), Err(Error::RecoveryRequired));

    let mut s = byte_session();
    s.prepare_write(0, 0, &[1], MATCH).unwrap();
    s.receive(&[0xff]).unwrap();
    s.receive(&[0xfd, 7]).unwrap();
    assert_eq!(s.state(), State::RecoveryRequired);
    assert_eq!(s.download_prepared(MATCH), Err(Error::RecoveryRequired));

    let mut padded = session(
        ByteOrder::LittleEndian,
        AddressGranularity::Byte,
        8,
        1,
        Padding::AllowTrailing,
    );
    padded.prepare_write(0, 0, &[1], MATCH).unwrap();
    assert_eq!(padded.receive(&[0xff, 0, 0]), Ok(Response::WritePrepared));
    padded.download_prepared(MATCH).unwrap();
    assert_eq!(padded.receive(&[0xff, 0, 0]), Ok(Response::Written));
}

#[test]
fn virtual_writes_are_opt_in_bounded_and_round_trip_exact_target_scalars() {
    let original = [0u8; 16];
    let fixture = [MemoryRegion {
        extension: 7,
        base: 0x1000,
        data: &original,
        access: ReadAccess::Allowed,
    }];
    for order in [ByteOrder::LittleEndian, ByteOrder::BigEndian] {
        for granularity in [
            AddressGranularity::Byte,
            AddressGranularity::Word,
            AddressGranularity::Dword,
        ] {
            let cfg = config(order, granularity, false);
            let ecu = VirtualEcu::new(cfg, &fixture).unwrap();
            assert_eq!(
                ecu.with_writable_regions(&[0], 15).unwrap_err(),
                ConfigError::WritableMemoryLimit
            );
            let ecu = VirtualEcu::new(cfg, &fixture).unwrap();
            assert_eq!(
                ecu.with_writable_regions(&[1], 16).unwrap_err(),
                ConfigError::InvalidWritableRegion { index: 1 }
            );
            let ecu = VirtualEcu::new(cfg, &fixture).unwrap();
            assert_eq!(
                ecu.with_writable_regions(&[0, 0], 32).unwrap_err(),
                ConfigError::DuplicateWritableRegion { index: 0 }
            );
            let mut readonly = VirtualLink::new(VirtualEcu::new(cfg, &fixture).unwrap());
            readonly.connect(NOW, TIMEOUT).unwrap();
            assert_eq!(
                readonly.prepare_write(0x1000, 7, &[1, 2, 3, 4], MATCH, NOW, TIMEOUT),
                Ok(Response::Rejected {
                    command: CommandKind::SetMta,
                    code: 0x20
                })
            );
            let ecu = VirtualEcu::new(cfg, &fixture)
                .unwrap()
                .with_writable_regions(&[0], 16)
                .unwrap();
            let mut link = VirtualLink::new(ecu);
            link.connect(NOW, TIMEOUT).unwrap();
            let codec = Codec::new(ScalarType::Unsigned(Width::Eight), order);
            let mapping = ElementMap::new(0x2000, 16, 7, 0x1000, granularity).unwrap();
            let mapped = mapping.map(0x2008, codec).unwrap();
            let value = RawValue::Unsigned(0x1234_5678_9abc_def0);
            let bytes = codec.encode(value).unwrap();
            assert_eq!(
                link.prepare_write(
                    mapped.address(),
                    mapped.extension(),
                    bytes.as_bytes(),
                    MATCH,
                    NOW,
                    TIMEOUT
                ),
                Ok(Response::WritePrepared)
            );
            assert_eq!(
                link.download_prepared(MATCH, NOW, TIMEOUT),
                Ok(Response::Written)
            );
            let Response::Read(read) = link
                .short_upload(
                    mapped.address(),
                    mapped.extension(),
                    mapped.elements(),
                    NOW,
                    TIMEOUT,
                )
                .unwrap()
            else {
                panic!("expected read");
            };
            assert_eq!(codec.decode(read), Ok(value));
            link.recover();
            link.connect(NOW, TIMEOUT).unwrap();
            let Response::Read(read) = link
                .short_upload(
                    mapped.address(),
                    mapped.extension(),
                    mapped.elements(),
                    NOW,
                    TIMEOUT,
                )
                .unwrap()
            else {
                panic!("expected read after reconnect");
            };
            assert_eq!(codec.decode(read), Ok(value));
            assert_eq!(original, [0; 16]);
        }
    }
}

#[test]
fn virtual_server_rejects_protected_readonly_cross_region_and_malformed_writes() {
    let fixture = [
        MemoryRegion {
            extension: 0,
            base: 0x1000,
            data: &[1, 2, 3, 4],
            access: ReadAccess::Allowed,
        },
        MemoryRegion {
            extension: 0,
            base: 0x1004,
            data: &[5, 6, 7, 8],
            access: ReadAccess::Allowed,
        },
    ];
    let cfg = config(ByteOrder::LittleEndian, AddressGranularity::Byte, false);
    let ecu = VirtualEcu::new(
        Config {
            calibration_locked: true,
            ..cfg
        },
        &fixture,
    )
    .unwrap()
    .with_writable_regions(&[0], 4)
    .unwrap();
    let mut locked = VirtualLink::new(ecu);
    locked.connect(NOW, TIMEOUT).unwrap();
    assert_eq!(
        locked.prepare_write(0x1000, 0, &[9], MATCH, NOW, TIMEOUT),
        Ok(Response::Rejected {
            command: CommandKind::SetMta,
            code: 0x25
        })
    );

    let ecu = VirtualEcu::new(cfg, &fixture)
        .unwrap()
        .with_writable_regions(&[0], 4)
        .unwrap();
    let mut link = VirtualLink::new(ecu);
    link.connect(NOW, TIMEOUT).unwrap();
    assert_eq!(
        link.prepare_write(0x1004, 0, &[9], MATCH, NOW, TIMEOUT),
        Ok(Response::Rejected {
            command: CommandKind::SetMta,
            code: 0x24
        })
    );
    assert_eq!(
        link.prepare_write(0x1002, 0, &[9; 4], MATCH, NOW, TIMEOUT),
        Ok(Response::WritePrepared)
    );
    assert_eq!(
        link.download_prepared(MATCH, NOW, TIMEOUT),
        Ok(Response::Rejected {
            command: CommandKind::Download,
            code: 0x22
        })
    );
    assert_eq!(
        link.short_upload(0x1000, 0, 4, NOW, TIMEOUT),
        Ok(Response::Read(&[1, 2, 3, 4]))
    );
    assert_eq!(
        link.short_upload(0x1004, 0, 4, NOW, TIMEOUT),
        Ok(Response::Read(&[5, 6, 7, 8]))
    );

    let mut ecu = VirtualEcu::new(cfg, &fixture)
        .unwrap()
        .with_writable_regions(&[0], 4)
        .unwrap();
    ecu.process(&[0xff, 0]).unwrap();
    assert_eq!(
        ecu.process(&[0xf0, 1, 99]).unwrap().as_bytes(),
        &[0xfe, 0x24]
    );
    let mta = [0xf6, 0, 0, 0, 0, 0x10, 0, 0];
    assert_eq!(ecu.process(&mta).unwrap().as_bytes(), &[0xff]);
    assert_eq!(
        ecu.process(&[0xf0, 2, 9]).unwrap().as_bytes(),
        &[0xfe, 0x21]
    );
    assert_eq!(
        ecu.process(&[0xf0, 1, 9]).unwrap().as_bytes(),
        &[0xfe, 0x24]
    );
    ecu.process(&mta).unwrap();
    ecu.process(&[0xfd]).unwrap();
    assert_eq!(
        ecu.process(&[0xf0, 1, 9]).unwrap().as_bytes(),
        &[0xfe, 0x24]
    );
    assert_eq!(
        ecu.process(&[0xf4, 4, 0, 0, 0, 0x10, 0, 0])
            .unwrap()
            .as_bytes(),
        &[0xff, 1, 2, 3, 4]
    );
}

#[test]
fn uncertain_write_delivery_is_not_retried_and_memory_is_observed_after_recovery() {
    for (delivery, expected) in [
        (Delivery::DropRequest, [1, 2]),
        (Delivery::DropResponse, [9, 8]),
        (Delivery::ReplyAfter(Duration::from_millis(11)), [9, 8]),
        (Delivery::Disconnect, [1, 2]),
    ] {
        let fixture = [MemoryRegion {
            extension: 0,
            base: 0,
            data: &[1, 2],
            access: ReadAccess::Allowed,
        }];
        let ecu = VirtualEcu::new(
            config(ByteOrder::LittleEndian, AddressGranularity::Byte, false),
            &fixture,
        )
        .unwrap()
        .with_writable_regions(&[0], 2)
        .unwrap();
        let mut link = VirtualLink::new(ecu);
        link.connect(NOW, TIMEOUT).unwrap();
        link.prepare_write(0, 0, &[9, 8], MATCH, NOW, TIMEOUT)
            .unwrap();
        let error = if delivery == Delivery::Disconnect {
            LinkError::Disconnected
        } else {
            LinkError::Timeout
        };
        assert_eq!(link.download_prepared(MATCH, delivery, TIMEOUT), Err(error));
        assert_eq!(link.state(), State::RecoveryRequired);
        assert_eq!(
            link.download_prepared(MATCH, NOW, TIMEOUT),
            Err(LinkError::Protocol(Error::RecoveryRequired))
        );
        link.recover();
        link.connect(NOW, TIMEOUT).unwrap();
        assert_eq!(
            link.download_prepared(MATCH, NOW, TIMEOUT),
            Err(LinkError::Protocol(Error::NoPreparedWrite))
        );
        assert_eq!(
            link.short_upload(0, 0, 2, NOW, TIMEOUT),
            Ok(Response::Read(&expected))
        );
    }
}

#[test]
fn lost_set_mta_ack_does_not_change_memory_or_enable_retry() {
    let fixture = [MemoryRegion {
        extension: 0,
        base: 0,
        data: &[1],
        access: ReadAccess::Allowed,
    }];
    let ecu = VirtualEcu::new(
        config(ByteOrder::LittleEndian, AddressGranularity::Byte, false),
        &fixture,
    )
    .unwrap()
    .with_writable_regions(&[0], 1)
    .unwrap();
    let mut link = VirtualLink::new(ecu);
    link.connect(NOW, TIMEOUT).unwrap();
    assert_eq!(
        link.prepare_write(0, 0, &[2], MATCH, Delivery::DropResponse, TIMEOUT),
        Err(LinkError::Timeout)
    );
    assert_eq!(
        link.download_prepared(MATCH, NOW, TIMEOUT),
        Err(LinkError::Protocol(Error::RecoveryRequired))
    );
    link.recover();
    link.connect(NOW, TIMEOUT).unwrap();
    assert_eq!(
        link.short_upload(0, 0, 1, NOW, TIMEOUT),
        Ok(Response::Read(&[1]))
    );
}

#[test]
fn typed_virtual_exchange_keeps_rejection_and_failed_replacement_distinct() {
    let fixture = [MemoryRegion {
        extension: 0,
        base: 0,
        data: &[1, 2, 3, 4],
        access: ReadAccess::Allowed,
    }];
    let cfg = config(ByteOrder::LittleEndian, AddressGranularity::Byte, false);
    let codec = Codec::new(ScalarType::Unsigned(Width::Two), ByteOrder::BigEndian);
    let map = ElementMap::new(0x2000, 4, 0, 0, AddressGranularity::Byte).unwrap();
    let mapped = map.map(0x2000, codec).unwrap();
    let mut readonly = VirtualLink::new(VirtualEcu::new(cfg, &fixture).unwrap());
    readonly.connect(NOW, TIMEOUT).unwrap();
    assert_eq!(
        readonly.read_scalar(mapped, NOW, TIMEOUT),
        Ok(RawValue::Unsigned(0x0102))
    );
    assert_eq!(
        readonly.prepare_scalar_write(mapped, RawValue::Unsigned(0x1234), MATCH, NOW, TIMEOUT),
        Err(ScalarLinkError::Rejected {
            command: CommandKind::SetMta,
            code: 0x20
        })
    );
    let mut link = VirtualLink::new(
        VirtualEcu::new(cfg, &fixture)
            .unwrap()
            .with_writable_regions(&[0], 4)
            .unwrap(),
    );
    link.connect(NOW, TIMEOUT).unwrap();
    assert_eq!(
        link.prepare_scalar_write(mapped, RawValue::Unsigned(0x1234), MATCH, NOW, TIMEOUT),
        Ok(())
    );
    assert_eq!(
        link.prepare_scalar_write(mapped, RawValue::Unsigned(0x10000), MATCH, NOW, TIMEOUT),
        Err(ScalarLinkError::Mapping(MapError::Codec(
            CodecError::OutOfRange
        )))
    );
    assert_eq!(
        link.commit_scalar_write(MATCH, NOW, TIMEOUT),
        Err(ScalarLinkError::Link(LinkError::Protocol(
            Error::NoPreparedWrite
        )))
    );
    assert_eq!(
        link.read_scalar(mapped, NOW, TIMEOUT),
        Ok(RawValue::Unsigned(0x0102))
    );
    assert_eq!(
        link.prepare_scalar_write(mapped, RawValue::Unsigned(0x1234), MATCH, NOW, TIMEOUT),
        Ok(())
    );
    assert_eq!(link.commit_scalar_write(MATCH, NOW, TIMEOUT), Ok(()));
    assert_eq!(
        link.read_scalar(mapped, NOW, TIMEOUT),
        Ok(RawValue::Unsigned(0x1234))
    );
}

#[test]
fn writable_fixtures_are_isolated_and_read_permissions_remain_independent() {
    let source = [1, 2];
    let fixture = [
        MemoryRegion {
            extension: 0,
            base: 0,
            data: &source,
            access: ReadAccess::Allowed,
        },
        MemoryRegion {
            extension: 1,
            base: 0,
            data: &source,
            access: ReadAccess::Denied,
        },
    ];
    let cfg = config(ByteOrder::LittleEndian, AddressGranularity::Byte, false);
    let build = || {
        VirtualLink::new(
            VirtualEcu::new(cfg, &fixture)
                .unwrap()
                .with_writable_regions(&[0, 1], 4)
                .unwrap(),
        )
    };
    let mut first = build();
    let mut second = build();
    first.connect(NOW, TIMEOUT).unwrap();
    second.connect(NOW, TIMEOUT).unwrap();
    let codec = Codec::new(ScalarType::Unsigned(Width::Two), ByteOrder::LittleEndian);
    let mapped = ElementMap::new(0, 2, 0, 0, AddressGranularity::Byte)
        .unwrap()
        .map(0, codec)
        .unwrap();
    let denied = ElementMap::new(0, 2, 1, 0, AddressGranularity::Byte)
        .unwrap()
        .map(0, codec)
        .unwrap();
    first
        .prepare_scalar_write(mapped, RawValue::Unsigned(0x5678), MATCH, NOW, TIMEOUT)
        .unwrap();
    first.commit_scalar_write(MATCH, NOW, TIMEOUT).unwrap();
    assert_eq!(
        first.read_scalar(mapped, NOW, TIMEOUT),
        Ok(RawValue::Unsigned(0x5678))
    );
    assert_eq!(
        second.read_scalar(mapped, NOW, TIMEOUT),
        Ok(RawValue::Unsigned(0x0201))
    );
    first
        .prepare_scalar_write(denied, RawValue::Unsigned(0xabcd), MATCH, NOW, TIMEOUT)
        .unwrap();
    first.commit_scalar_write(MATCH, NOW, TIMEOUT).unwrap();
    assert_eq!(
        first.read_scalar(denied, NOW, TIMEOUT),
        Err(ScalarLinkError::Rejected {
            command: CommandKind::ShortUpload,
            code: 0x24,
        })
    );
    assert_eq!(source, [1, 2]);
    assert_eq!(
        first.read_scalar(mapped, Delivery::DropResponse, TIMEOUT),
        Err(ScalarLinkError::Link(LinkError::Timeout))
    );
    assert_eq!(
        first.read_scalar(mapped, NOW, TIMEOUT),
        Err(ScalarLinkError::Mapping(MapError::Protocol(
            Error::RecoveryRequired
        )))
    );
}
