//! DEV-046, REQ-J1939-009: frame and classification of a PGN request.

use canexus_core::{
    can::CanId,
    protocol_plugin::j1939::{
        control::{interpret, Control},
        request::{Request, RequestEffect, RequestError, GLOBAL_ADDRESS, NULL_ADDRESS},
        Header, Pgn,
    },
};

fn pgn(raw: u32) -> Pgn {
    Pgn::new(raw).unwrap()
}

fn request(raw: u32) -> Request {
    Request {
        pgn: pgn(raw),
        source: 0xF9,
        destination: 0x00,
        priority: 6,
    }
}

#[test]
fn the_frame_has_the_addresses_in_the_identifier_and_the_group_in_three_bytes() {
    let vin = request(65_260);
    let frame = vin.frame().unwrap();
    assert_eq!(frame.id(), CanId::extended(0x18EA_00F9).unwrap());
    assert_eq!(frame.data(), [0xEC, 0xFE, 0x00]);
    assert!(!frame.flags().remote);

    let global = Request {
        destination: GLOBAL_ADDRESS,
        priority: 3,
        ..request(0x1_F004)
    };
    let frame = global.frame().unwrap();
    assert_eq!(frame.id().raw(), 0x0CEA_FFF9);
    assert_eq!(frame.data(), [0x04, 0xF0, 0x01], "data page 1");

    // An ECU reads the same request from the frame.
    for sent in [vin, global] {
        let frame = sent.frame().unwrap();
        let header = Header::decode(frame.id()).unwrap();
        assert_eq!(
            interpret(header.pgn, header.source, frame.data(), false),
            Some(Ok(Control::Request(sent.pgn)))
        );
        assert_eq!(Request::from_id(frame.id(), sent.pgn), Some(sent));
    }
}

#[test]
fn impossible_addresses_and_priorities_are_refused() {
    let vin = request(65_260);
    let check = |request: Request| request.frame().map(|_| ());
    assert_eq!(
        check(Request { priority: 8, ..vin }),
        Err(RequestError::Priority(8))
    );
    for source in [GLOBAL_ADDRESS, NULL_ADDRESS] {
        assert_eq!(
            check(Request { source, ..vin }),
            Err(RequestError::Source(source))
        );
    }
    for destination in [NULL_ADDRESS, vin.source] {
        assert_eq!(
            check(Request { destination, ..vin }),
            Err(RequestError::Destination(destination))
        );
    }
    // Without an address only the address claims may be requested.
    let claims = Request {
        source: NULL_ADDRESS,
        destination: GLOBAL_ADDRESS,
        ..request(0xEE00)
    };
    assert_eq!(claims.frame().unwrap().id().raw(), 0x18EA_FFFE);
}

#[test]
fn only_the_identifier_of_a_request_is_read_as_one() {
    let read = |id: CanId| Request::from_id(id, pgn(65_260));
    let extended = |raw| CanId::extended(raw).unwrap();
    assert!(read(extended(0x18EA_00F9)).is_some());
    assert_eq!(read(extended(0x18EB_00F9)), None, "another group");
    assert_eq!(read(extended(0x19EA_00F9)), None, "another data page");
    assert_eq!(read(extended(0x1AEA_00F9)), None, "extended data page");
    assert_eq!(read(extended(0x18EA_F9F9)), None, "to itself");
    assert_eq!(read(CanId::standard(0xEA).unwrap()), None);
}

#[test]
fn unknown_groups_are_never_assumed_to_be_read_only() {
    for clearing in [0xFECC, 0xFED3, 0xC300] {
        assert_eq!(pgn(clearing).request_effect(), RequestEffect::ClearsFaults);
    }
    for unknown in [0xFF10, 0xEF00, 0xF004, 0xFED8, 0xEA00] {
        assert_eq!(pgn(unknown).request_effect(), RequestEffect::Unknown);
    }
    let read_only: Vec<_> = Pgn::read_only_groups().collect();
    assert_eq!(read_only.len(), 14);
    for group in read_only {
        assert_eq!(group.request_effect(), RequestEffect::ReadOnly);
        assert!(group.standard_name().is_some(), "0x{:X}", group.raw());
    }
}
