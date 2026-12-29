use canexus_core::xcp::identity::{
    elf_build_id, BuildIdContract, Compatibility, CompleteIdentity, ElfIdentityError, UnknownReason,
};
use canexus_core::xcp::virtual_ecu::{Config, Delivery, LinkError, VirtualEcu, VirtualLink};
use canexus_core::xcp::{
    AddressGranularity, ByteOrder, CommandKind, Error, Identification, Padding, Response, Session,
    State, MAX_IDENTITY_BYTES,
};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(10);
const IMMEDIATE: Delivery = Delivery::ReplyAfter(Duration::ZERO);
const KIND: u8 = 0x80;

fn config() -> Config {
    Config {
        byte_order: ByteOrder::LittleEndian,
        granularity: AddressGranularity::Byte,
        max_cto: 8,
        max_dto: 8,
        calibration_locked: false,
    }
}

fn client(comm: u8, cto: u8, padding: Padding) -> Session {
    let mut session = Session::new(cto, 8, padding).unwrap();
    session.connect().unwrap();
    let dto = if comm & 1 == 0 { [8, 0] } else { [0, 8] };
    session
        .receive(&[0xff, 1, comm, cto, dto[0], dto[1], 1, 1])
        .unwrap();
    session
}

#[test]
fn inline_get_id_golden_response_and_exact_bytes() {
    let mut session = client(1, 16, Padding::Exact);
    assert_eq!(session.get_id(KIND).unwrap().as_bytes(), &[0xfa, KIND]);
    assert_eq!(session.pending_command(), Some(CommandKind::GetId));
    let packet = [0xff, 1, 0, 0, 0, 0, 0, 4, b'a', b'b', b'0', b'1'];
    assert_eq!(
        session.receive(&packet),
        Ok(Response::Identification {
            kind: KIND,
            data: Identification::Inline(b"ab01"),
        })
    );
    assert_eq!(session.identity_remaining(), 0);
    assert_eq!(
        session.upload_identity_chunk(),
        Err(Error::NoIdentityTransfer)
    );
    assert_eq!(session.pending_command(), None);
}

#[test]
fn deferred_transfer_uses_negotiated_elements_and_never_exceeds_length() {
    let mut session = client(3, 8, Padding::Exact);
    session.get_id(KIND).unwrap();
    assert_eq!(
        session.receive(&[0xff, 0, 0, 0, 0, 0, 0, 8]),
        Ok(Response::Identification {
            kind: KIND,
            data: Identification::Deferred { bytes: 8 },
        })
    );
    assert_eq!(session.identity_remaining(), 8);
    assert_eq!(
        session.upload_identity_chunk().unwrap().as_bytes(),
        &[0xf5, 3]
    );
    assert_eq!(session.pending_command(), Some(CommandKind::IdentityUpload));
    assert_eq!(session.get_status(), Err(Error::Busy));
    assert_eq!(
        session.receive(&[0xff, 0, b'0', b'1', b'a', b'b', b'c', b'd']),
        Ok(Response::IdentityChunk {
            data: b"01abcd",
            remaining: 2,
        })
    );
    assert_eq!(
        session.upload_identity_chunk().unwrap().as_bytes(),
        &[0xf5, 1]
    );
    assert_eq!(
        session.receive(&[0xff, 0, b'e', b'f']),
        Ok(Response::IdentityChunk {
            data: b"ef",
            remaining: 0,
        })
    );
    assert_eq!(
        session.upload_identity_chunk(),
        Err(Error::NoIdentityTransfer)
    );
}

#[test]
fn malformed_identity_packets_fail_closed_and_never_allocate() {
    for (packet, expected) in [
        (
            [0xff, 2, 0, 0, 0, 0, 0, 0],
            Error::UnsupportedIdentityMode(2),
        ),
        (
            [0xff, 0, 0, 0, 1, 16, 0, 0],
            Error::InvalidIdentityLength(MAX_IDENTITY_BYTES as u32 + 1),
        ),
        ([0xff, 0, 0, 0, 3, 0, 0, 0], Error::InvalidIdentityLength(3)),
        (
            [0xff, 1, 0, 0, 1, 0, 0, 0],
            Error::InvalidLength {
                actual: 8,
                minimum: 9,
                maximum: 8,
            },
        ),
    ] {
        let mut session = client(2, 8, Padding::Exact);
        session.get_id(KIND).unwrap();
        assert_eq!(session.receive(&packet), Err(expected));
        assert_eq!(session.state(), State::RecoveryRequired);
        assert_eq!(session.identity_remaining(), 0);
    }
    let mut session = client(0, 8, Padding::Exact);
    session.get_id(KIND).unwrap();
    session.receive(&[0xff, 0, 0, 0, 2, 0, 0, 0]).unwrap();
    session.upload_identity_chunk().unwrap();
    assert!(session.receive(&[0xff, 1]).is_err());
    assert_eq!(session.state(), State::RecoveryRequired);
}

#[test]
fn padding_is_not_part_of_the_identity() {
    let mut session = client(0, 16, Padding::AllowTrailing);
    session.get_id(0).unwrap();
    assert_eq!(
        session.receive(&[0xff, 1, 0, 0, 2, 0, 0, 0, b'A', b'B', 0xcc, 0xcc]),
        Ok(Response::Identification {
            kind: 0,
            data: Identification::Inline(b"AB"),
        })
    );
}

#[test]
fn other_commands_and_rejected_upload_invalidate_the_identity_cursor() {
    let mut session = client(0, 8, Padding::Exact);
    for kind in [1, 2, 3, 4, 5, 127] {
        assert_eq!(
            session.get_id(kind),
            Err(Error::UnsupportedIdentityKind(kind))
        );
    }
    session.get_id(KIND).unwrap();
    session.receive(&[0xff, 0, 0, 0, 8, 0, 0, 0]).unwrap();
    session.get_status().unwrap();
    session.receive(&[0xff, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(
        session.upload_identity_chunk(),
        Err(Error::NoIdentityTransfer)
    );
    session.get_id(KIND).unwrap();
    session.receive(&[0xff, 0, 0, 0, 8, 0, 0, 0]).unwrap();
    session.upload_identity_chunk().unwrap();
    assert_eq!(
        session.receive(&[0xfe, 0x24]),
        Ok(Response::Rejected {
            command: CommandKind::IdentityUpload,
            code: 0x24,
        })
    );
    assert_eq!(session.identity_remaining(), 0);
    assert!(matches!(session.state(), State::Connected(_)));
}

#[test]
fn virtual_ecu_raw_get_id_upload_and_cursor_boundaries() {
    let mut ecu = VirtualEcu::new(config(), &[])
        .unwrap()
        .with_identity(KIND, b"0123456789abcdef")
        .unwrap();
    ecu.process(&[0xff, 0]).unwrap();
    assert_eq!(
        ecu.process(&[0xfa, KIND]).unwrap().as_bytes(),
        &[0xff, 0, 0, 0, 16, 0, 0, 0]
    );
    assert_eq!(ecu.process(&[0xf5, 7]).unwrap().as_bytes(), b"\xff0123456");
    assert_eq!(ecu.process(&[0xf5, 7]).unwrap().as_bytes(), b"\xff789abcd");
    assert_eq!(ecu.process(&[0xf5, 2]).unwrap().as_bytes(), b"\xffef");
    assert_eq!(ecu.process(&[0xf5, 1]).unwrap().as_bytes(), &[0xfe, 0x24]);
    ecu.process(&[0xfa, KIND]).unwrap();
    ecu.process(&[0xfd]).unwrap();
    assert_eq!(ecu.process(&[0xf5, 1]).unwrap().as_bytes(), &[0xfe, 0x24]);
    ecu.process(&[0xfa, KIND]).unwrap();
    assert_eq!(ecu.process(&[0xf5, 8]).unwrap().as_bytes(), &[0xfe, 0x22]);
    assert_eq!(ecu.process(&[0xf5, 1]).unwrap().as_bytes(), &[0xfe, 0x24]);
}

fn put(bytes: &mut [u8], at: usize, size: usize, value: u64, big: bool) {
    let encoded = if big {
        value.to_be_bytes()
    } else {
        value.to_le_bytes()
    };
    let source = if big {
        &encoded[8 - size..]
    } else {
        &encoded[..size]
    };
    bytes[at..at + size].copy_from_slice(source);
}

fn note(bytes: &mut [u8], at: usize, id: &[u8; 4], big: bool) {
    put(bytes, at, 4, 4, big);
    put(bytes, at + 4, 4, 4, big);
    put(bytes, at + 8, 4, 3, big);
    bytes[at + 12..at + 16].copy_from_slice(b"GNU\0");
    bytes[at + 16..at + 20].copy_from_slice(id);
}

fn elf_fixture(wide: bool, big: bool, program: bool, section: bool) -> [u8; 512] {
    let mut bytes = [0; 512];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = if wide { 2 } else { 1 };
    bytes[5] = if big { 2 } else { 1 };
    bytes[6] = 1;
    put(&mut bytes, 20, 4, 1, big);
    let (width, header, phoff, shoff, ehsize, phsize, phnum, shsize, shnum, pe, se) = if wide {
        (8, 64, 32, 40, 52, 54, 56, 58, 60, 56, 64)
    } else {
        (4, 52, 28, 32, 40, 42, 44, 46, 48, 32, 40)
    };
    put(&mut bytes, ehsize, 2, header, big);
    put(&mut bytes, phsize, 2, pe as u64, big);
    put(&mut bytes, shsize, 2, se as u64, big);
    if program {
        put(&mut bytes, phoff, width, 64, big);
        put(&mut bytes, phnum, 2, 1, big);
        put(&mut bytes, 64, 4, 4, big);
        let (offset, size, align) = if wide { (8, 32, 48) } else { (4, 16, 28) };
        put(&mut bytes, 64 + offset, width, 320, big);
        put(&mut bytes, 64 + size, width, 20, big);
        put(&mut bytes, 64 + align, width, 4, big);
    }
    if section {
        put(&mut bytes, shoff, width, 128, big);
        put(&mut bytes, shnum, 2, 2, big);
        let entry = 128 + se;
        put(&mut bytes, entry + 4, 4, 7, big);
        let (offset, size, align) = if wide { (24, 32, 48) } else { (16, 20, 32) };
        put(&mut bytes, entry + offset, width, 320, big);
        put(&mut bytes, entry + size, width, 20, big);
        put(&mut bytes, entry + align, width, 4, big);
    }
    note(&mut bytes, 320, &[0x01, 0xab, 0xcd, 0xef], big);
    bytes
}

#[test]
fn elf_build_id_from_program_and_section_notes_in_all_four_formats() {
    for wide in [false, true] {
        for big in [false, true] {
            for (program, section) in [(true, false), (false, true), (true, true)] {
                let bytes = elf_fixture(wide, big, program, section);
                assert_eq!(
                    elf_build_id(&bytes),
                    Ok(Some(&[0x01, 0xab, 0xcd, 0xef][..]))
                );
            }
            let bytes = elf_fixture(wide, big, false, false);
            assert_eq!(elf_build_id(&bytes), Ok(None));
        }
    }
}

#[test]
fn elf_malformed_tables_notes_and_conflicting_ids_are_rejected() {
    assert_eq!(elf_build_id(b"not an elf"), Err(ElfIdentityError::NotElf));
    let bytes = elf_fixture(true, false, true, true);
    assert_eq!(
        elf_build_id(&bytes[..100]),
        Err(ElfIdentityError::InvalidTable)
    );
    let mut malformed = bytes;
    put(&mut malformed, 324, 4, u64::from(u32::MAX), false);
    assert_eq!(elf_build_id(&malformed), Err(ElfIdentityError::InvalidNote));
    let mut conflicting = bytes;
    put(&mut conflicting, 192 + 24, 8, 384, false);
    note(&mut conflicting, 384, &[1, 2, 3, 4], false);
    assert_eq!(
        elf_build_id(&conflicting),
        Err(ElfIdentityError::ConflictingBuildIds)
    );
    let mut unsupported = bytes;
    put(&mut unsupported, 56, 2, u64::from(u16::MAX), false);
    assert_eq!(
        elf_build_id(&unsupported),
        Err(ElfIdentityError::UnsupportedExtendedNumbering)
    );
}

#[test]
fn explicit_contract_distinguishes_match_mismatch_and_unknown() {
    assert_eq!(BuildIdContract::new(0), None);
    assert_eq!(BuildIdContract::new(4), None);
    let contract = BuildIdContract::new(KIND).unwrap();
    let expected = [0x01, 0xab, 0xcd, 0xef];
    for (kind, bytes, result) in [
        (KIND, &b"01ABCDef"[..], Compatibility::Match),
        (KIND, &b"01abcdef"[..], Compatibility::Match),
        (KIND, &b"01abcdee"[..], Compatibility::Mismatch),
        (KIND, &b"0102"[..], Compatibility::Mismatch),
        (
            0,
            &b"01abcdef"[..],
            Compatibility::Unknown(UnknownReason::DifferentIdentityKind),
        ),
        (
            KIND,
            &b"01abcdef "[..],
            Compatibility::Unknown(UnknownReason::MalformedEcuIdentity),
        ),
        (
            KIND,
            &b"xyz0"[..],
            Compatibility::Unknown(UnknownReason::MalformedEcuIdentity),
        ),
        (
            KIND,
            &b""[..],
            Compatibility::Unknown(UnknownReason::MalformedEcuIdentity),
        ),
    ] {
        assert_eq!(
            contract.compare(Some(&expected), Some(CompleteIdentity { kind, bytes })),
            result
        );
    }
    assert_eq!(
        contract.compare(Some(&expected), None),
        Compatibility::Unknown(UnknownReason::MissingEcuIdentity)
    );
    assert_eq!(
        contract.compare(None, None),
        Compatibility::Unknown(UnknownReason::MissingArtifactIdentity)
    );
}

fn virtual_identity<'a>(cfg: Config, bytes: &'a [u8]) -> VirtualLink<'a> {
    let ecu = VirtualEcu::new(cfg, &[])
        .unwrap()
        .with_identity(KIND, bytes)
        .unwrap();
    let mut link = VirtualLink::new(ecu);
    link.connect(IMMEDIATE, TIMEOUT).unwrap();
    link
}

#[test]
fn elf_to_virtual_ecu_end_to_end_and_independent_identity_results() {
    let elf = elf_fixture(false, false, true, false);
    let expected = elf_build_id(&elf).unwrap();
    let contract = BuildIdContract::new(KIND).unwrap();
    let mut first = virtual_identity(config(), b"01abcdef");
    let mut second = virtual_identity(
        Config {
            max_cto: 16,
            byte_order: ByteOrder::BigEndian,
            ..config()
        },
        b"01020304",
    );
    assert_eq!(
        first.get_id(contract.kind(), IMMEDIATE, TIMEOUT),
        Ok(Response::Identification {
            kind: KIND,
            data: Identification::Deferred { bytes: 8 },
        })
    );
    let Response::Identification {
        kind,
        data: Identification::Inline(bytes),
    } = second.get_id(contract.kind(), IMMEDIATE, TIMEOUT).unwrap()
    else {
        panic!("expected inline ID");
    };
    assert_eq!(
        contract.compare(expected, Some(CompleteIdentity { kind, bytes })),
        Compatibility::Mismatch
    );
    let mut output = [0; 8];
    let mut written = 0;
    loop {
        let Response::IdentityChunk { data, remaining } =
            first.upload_identity_chunk(IMMEDIATE, TIMEOUT).unwrap()
        else {
            panic!("expected identity chunk");
        };
        output[written..written + data.len()].copy_from_slice(data);
        written += data.len();
        if remaining == 0 {
            break;
        }
    }
    assert_eq!(written, output.len());
    assert_eq!(
        contract.compare(
            expected,
            Some(CompleteIdentity {
                kind: contract.kind(),
                bytes: &output,
            }),
        ),
        Compatibility::Match
    );
}

#[test]
fn identity_loss_cannot_be_resumed_after_recovery() {
    let mut link = virtual_identity(config(), b"01abcdef");
    link.get_id(KIND, IMMEDIATE, TIMEOUT).unwrap();
    assert_eq!(
        link.upload_identity_chunk(Delivery::DropResponse, TIMEOUT),
        Err(LinkError::Timeout)
    );
    assert_eq!(link.state(), State::RecoveryRequired);
    link.recover();
    link.connect(IMMEDIATE, TIMEOUT).unwrap();
    assert_eq!(
        link.upload_identity_chunk(IMMEDIATE, TIMEOUT),
        Err(LinkError::Protocol(Error::NoIdentityTransfer))
    );
    assert_eq!(
        link.get_id(0, IMMEDIATE, TIMEOUT),
        Ok(Response::Rejected {
            command: CommandKind::GetId,
            code: 0x22,
        })
    );
}

#[test]
fn epk_candidate_is_found_in_read_only_flash_of_the_tricore_demo_elf() {
    let elf = include_bytes!("../../canexus-studio/assets/demo-firmware/demo_ecu.elf");
    let candidate = canexus_core::xcp::identity::find_epk_candidate(elf).expect("EPK symbol");
    assert_eq!(candidate.name, "epk");
    assert_eq!(candidate.address, 0x8000_0014);
    assert_eq!(candidate.bytes.len(), 32);
    assert!(candidate.bytes.starts_with(b"CANEXUS-DEMO-TC3XX 1.0.0"));
    assert!(canexus_core::xcp::identity::find_epk_candidate(b"not an elf").is_none());
    let automatic = canexus_core::xcp::identity::automatic_epk;
    assert_eq!(automatic(elf), Ok(candidate));
    assert!(automatic(b"not an elf").is_err());
}
