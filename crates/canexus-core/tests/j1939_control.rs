//! Byte-exact fixtures of J1939 control and diagnostic parameter groups.

use canexus_core::{
    can::CanId,
    protocol_plugin::j1939::{
        control::{interpret, Answer, Control, FaultList},
        Dtc, Error, Header, Name, Pgn,
    },
};

fn pgn(value: u32) -> Pgn {
    Pgn::new(value).unwrap()
}

/// Interprets the data of a single frame.
fn single(id: u32, data: &[u8]) -> Result<Control<'_>, Error> {
    interpret_id(id, data, false).expect("known group")
}

fn interpret_id(id: u32, data: &[u8], reassembled: bool) -> Option<Result<Control<'_>, Error>> {
    let header = Header::decode(CanId::extended(id).unwrap()).unwrap();
    interpret(header.pgn, header.source, data, reassembled)
}

#[test]
fn requests_and_their_answers() {
    // Tool 0xF9 asks ECU 0x00 for the vehicle identification.
    assert_eq!(
        single(0x18EA_00F9, &[0xEC, 0xFE, 0x00]),
        Ok(Control::Request(pgn(0xFEEC)))
    );
    // The null address may ask for address claims.
    assert_eq!(
        single(0x18EA_FFFE, &[0x00, 0xEE, 0x00]),
        Ok(Control::Request(pgn(0xEE00)))
    );
    assert_eq!(
        single(0x18EA_00F9, &[0xEC, 0xFE, 0x00, 0xFF]),
        Err(Error::InvalidPayload)
    );
    // A PDU1 group number does not contain the destination.
    assert_eq!(
        single(0x18EA_00F9, &[0x05, 0xEE, 0x00]),
        Err(Error::InvalidPayload)
    );

    for (code, answer) in [
        (0, Answer::Positive),
        (1, Answer::Negative),
        (2, Answer::AccessDenied),
        (3, Answer::CannotRespond),
    ] {
        assert_eq!(
            single(
                0x18E8_FF00,
                &[code, 0xFF, 0xFF, 0xFF, 0xF9, 0xCC, 0xFE, 0x00]
            ),
            Ok(Control::Acknowledgement {
                answer,
                pgn: pgn(0xFECC),
                requester: Some(0xF9),
            })
        );
    }
    let unnamed = [1, 0xFF, 0xFF, 0xFF, 0xFF, 0xCC, 0xFE, 0x00];
    assert!(matches!(
        single(0x18E8_FF00, &unnamed),
        Ok(Control::Acknowledgement {
            requester: None,
            ..
        })
    ));
    let reserved = [4, 0xFF, 0xFF, 0xFF, 0xF9, 0xCC, 0xFE, 0x00];
    assert_eq!(single(0x18E8_FF00, &reserved), Err(Error::InvalidControl));
    assert_eq!(
        single(0x18E8_FF00, &reserved[..7]),
        Err(Error::InvalidPayload)
    );
}

#[test]
fn addresses_are_claimed_refused_and_commanded() {
    let bytes = [0x39, 0x30, 0x40, 0x05, 0x00, 0x00, 0x00, 0x80];
    let name = Name(u64::from_le_bytes(bytes));
    assert_eq!(
        (name.identity_number(), name.manufacturer_code()),
        (12345, 42)
    );
    assert_eq!(
        single(0x18EE_FF21, &bytes),
        Ok(Control::AddressClaimed(name))
    );
    assert_eq!(single(0x18EE_FFFE, &bytes), Ok(Control::CannotClaim(name)));
    assert_eq!(single(0x18EE_FF21, &bytes[..7]), Err(Error::InvalidPayload));

    let mut command = bytes.to_vec();
    command.push(0x33);
    let id = 0x18FE_D8F9;
    assert_eq!(
        interpret_id(id, &command, true),
        Some(Ok(Control::CommandedAddress {
            name,
            address: 0x33
        }))
    );
    command.push(0);
    for wrong in [&command[..], &command[..8], &[]] {
        assert_eq!(
            interpret_id(id, wrong, true),
            Some(Err(Error::InvalidPayload)),
            "{wrong:?}"
        );
    }
}

#[test]
fn fault_lists_of_one_frame_and_of_a_transfer() {
    // SPN 0x7_1234 with its upper three bits in the FMI byte.
    let single_frame = [0x04, 0xFF, 0x34, 0x12, 0xE3, 0x05, 0xFF, 0xFF];
    let Ok(Control::ActiveFaults(list)) = single(0x18FE_CA00, &single_frame) else {
        panic!("expected active faults");
    };
    assert_eq!((list.lamps, list.flash), (0x04, 0xFF));
    let fault = Dtc {
        spn: 0x7_1234,
        fmi: 3,
        occurrence_count: Some(5),
    };
    assert_eq!(list.dtcs().collect::<Vec<_>>(), [fault]);

    let none = [0x00, 0xFF, 0, 0, 0, 0, 0xFF, 0xFF];
    let Ok(Control::PreviousFaults(list)) = single(0x18FE_CB00, &none) else {
        panic!("expected previous faults");
    };
    assert_eq!(list.dtcs().count(), 0);

    let two = [0x04, 0xFF, 0x34, 0x12, 0xE3, 0x05, 0x64, 0x00, 0x04, 0x7F];
    let Some(Ok(Control::ActiveFaults(list))) = interpret_id(0x18FE_CA00, &two, true) else {
        panic!("expected active faults");
    };
    let other = Dtc {
        spn: 100,
        fmi: 4,
        occurrence_count: None,
    };
    assert_eq!(list.dtcs().collect::<Vec<_>>(), [fault, other]);

    // Fill bytes belong to a single frame only, records are never cut.
    assert_eq!(
        interpret_id(0x18FE_CA00, &single_frame, true),
        Some(Err(Error::InvalidPayload))
    );
    let mut old = single_frame;
    old[5] |= 0x80;
    assert_eq!(single(0x18FE_CA00, &old), Err(Error::UnsupportedConversion));
}

#[test]
fn single_faults_are_cleared_with_an_answer() {
    let frame = |control, reason| [control, reason, 0xFF, 0xFF, 0xFF, 0x34, 0x12, 0xE3];
    let fault = Dtc {
        spn: 0x7_1234,
        fmi: 3,
        occurrence_count: None,
    };
    for (list, base) in [(FaultList::PreviouslyActive, 0), (FaultList::Active, 16)] {
        assert_eq!(
            single(0x18C3_00F9, &frame(base + 1, 0xFF)),
            Ok(Control::ClearFault { list, fault })
        );
        for (code, reason) in [(2, None), (3, Some(1))] {
            assert_eq!(
                single(0x18C3_F900, &frame(base + code, 1)),
                Ok(Control::ClearFaultAnswer {
                    list,
                    fault,
                    reason
                })
            );
        }
        assert_eq!(
            single(0x18C3_00F9, &frame(base + 4, 0xFF)),
            Err(Error::InvalidControl)
        );
    }
    assert_eq!(
        single(0x18C3_00F9, &frame(0x21, 0xFF)),
        Err(Error::InvalidControl)
    );
}

#[test]
fn transport_frames_describe_themselves() {
    let group = pgn(0xFECA);
    let control = |data: [u8; 5]| {
        let [a, b, c, d, e] = data;
        [a, b, c, d, e, 0xCA, 0xFE, 0x00]
    };
    for (data, expected) in [
        (
            control([0x20, 0x2C, 0x01, 43, 0xFF]),
            Control::Announcement {
                directed: false,
                pgn: group,
                length: 300,
                packets: 43,
            },
        ),
        (
            control([0x10, 10, 0, 2, 2]),
            Control::Announcement {
                directed: true,
                pgn: group,
                length: 10,
                packets: 2,
            },
        ),
        (
            control([0x11, 2, 1, 0xFF, 0xFF]),
            Control::ClearToSend {
                pgn: group,
                packets: 2,
                next: 1,
            },
        ),
        (
            control([0x13, 10, 0, 2, 0xFF]),
            Control::EndOfMessage {
                pgn: group,
                length: 10,
                packets: 2,
            },
        ),
        (
            control([0xFF, 3, 0xFF, 0xFF, 0xFF]),
            Control::Abort {
                pgn: group,
                reason: 3,
            },
        ),
    ] {
        assert_eq!(single(0x1CEC_FF21, &data), Ok(expected));
    }
    assert_eq!(
        single(0x1CEC_FF21, &control([0x42, 0, 0, 0, 0])),
        Err(Error::UnsupportedTransport)
    );
    assert_eq!(single(0x1CEB_FF21, &[2; 8]), Ok(Control::Data(2)));
    for wrong in [&[0; 8][..], &[2; 7], &[]] {
        assert_eq!(
            single(0x1CEB_FF21, wrong),
            Err(Error::InvalidTransport),
            "{wrong:?}"
        );
    }
}

#[test]
fn other_groups_are_left_to_the_dbc() {
    for id in [0x18FE_F100, 0x18FE_EC00, 0x18FE_CC00, 0x18DA_00F9] {
        assert_eq!(interpret_id(id, &[0; 8], false), None);
    }
    // The same group on another data page is a different one.
    assert_eq!(interpret_id(0x19FE_CA00, &[0; 8], false), None);
    assert_eq!(pgn(0xFEEC).standard_name(), Some("Vehicle identification"));
    assert_eq!(pgn(0x1_FECA).standard_name(), None);
    assert_eq!(pgn(0xFEF1).standard_name(), None);
}
