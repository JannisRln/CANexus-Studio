use canexus_core::xcp::{
    AddressGranularity, ByteOrder, CommandKind, Error, Padding, Response, Session, State, Status,
    UnsolicitedKind,
};

fn session(mode: Padding) -> Session {
    Session::new(8, 8, mode).unwrap()
}

fn connected(comm: u8, mode: Padding) -> Session {
    let mut session = session(mode);
    session.connect().unwrap();
    let dto = if comm & 1 == 0 { [8, 0] } else { [0, 8] };
    let packet = [0xff, 0x15, comm, 8, dto[0], dto[1], 1, 1];
    assert!(matches!(
        session.receive(&packet).unwrap(),
        Response::Connected(_)
    ));
    session
}

#[test]
fn normal_session_lifecycle_and_exact_wire_bytes() {
    let mut session = session(Padding::Exact);
    assert_eq!(session.get_status(), Err(Error::NotConnected));
    assert_eq!(session.disconnect(), Err(Error::NotConnected));
    assert_eq!(session.short_upload(0, 0, 1), Err(Error::NotConnected));
    assert_eq!(session.connect().unwrap().as_bytes(), &[0xff, 0]);
    assert_eq!(session.pending_command(), Some(CommandKind::Connect));
    assert_eq!(session.connect(), Err(Error::Busy));
    assert_eq!(session.state(), State::Disconnected);

    let response = session.receive(&[0xff, 0x15, 0x80, 8, 8, 0, 1, 1]).unwrap();
    let Response::Connected(info) = response else {
        panic!("expected CONNECT response");
    };
    assert_eq!(info.resources, 0x15);
    assert_eq!(info.communication_mode, 0x80);
    assert_eq!(info.byte_order, ByteOrder::LittleEndian);
    assert_eq!(info.granularity, AddressGranularity::Byte);
    assert_eq!(info.max_cto, 8);
    assert_eq!(info.max_dto, 8);
    assert_eq!(info.protocol_major, 1);
    assert_eq!(info.transport_major, 1);
    assert_eq!(session.state(), State::Connected(info));
    assert_eq!(session.pending_command(), None);
    assert_eq!(session.connect(), Err(Error::AlreadyConnected));

    assert_eq!(session.get_status().unwrap().as_bytes(), &[0xfd]);
    assert_eq!(
        session.receive(&[0xff, 0x40, 0x01, 7, 0x34, 0x12]),
        Ok(Response::Status(Status {
            session_flags: 0x40,
            protection_flags: 1,
            state_number: 7,
            configuration_id: 0x1234,
        }))
    );
    assert_eq!(
        session.short_upload(0x1234_5678, 3, 2).unwrap().as_bytes(),
        &[0xf4, 2, 0, 3, 0x78, 0x56, 0x34, 0x12]
    );
    let packet = [0xff, 0xaa, 0xbb];
    let response = session.receive(&packet).unwrap();
    assert_eq!(response, Response::Read(&packet[1..]));
    let Response::Read(data) = response else {
        panic!("expected read response");
    };
    assert_eq!(data.as_ptr(), packet[1..].as_ptr());
    assert_eq!(session.disconnect().unwrap().as_bytes(), &[0xfe]);
    assert_eq!(session.state(), State::Connected(info));
    assert_eq!(session.receive(&[0xff]), Ok(Response::Disconnected));
    assert_eq!(session.state(), State::Disconnected);
    assert_eq!(session.pending_command(), None);
    assert_eq!(session.connect().unwrap().as_bytes(), &[0xff, 0]);
}

#[test]
fn endian_and_element_alignment_matrix() {
    for (bits, granularity) in [
        (0, AddressGranularity::Byte),
        (2, AddressGranularity::Word),
        (4, AddressGranularity::Dword),
    ] {
        for order in [0, 1] {
            let mut session = connected(bits | order, Padding::Exact);
            let State::Connected(info) = session.state() else {
                panic!("expected connected session");
            };
            assert_eq!(info.granularity, granularity);
            let width = granularity.bytes();
            let elements = ((8 - width) / width) as u8;
            let expected_bytes = usize::from(elements) * width;
            let address = if order == 0 {
                [0xef, 0xcd, 0xab, 0x89]
            } else {
                [0x89, 0xab, 0xcd, 0xef]
            };
            assert_eq!(session.short_upload(0, 0, 0), Err(Error::ZeroElements));
            assert_eq!(
                session.short_upload(0, 0, elements + 1),
                Err(Error::ReadTooLarge {
                    requested: expected_bytes + width,
                    maximum: 8 - width,
                })
            );
            assert_eq!(session.pending_command(), None);
            let command = session.short_upload(0x89ab_cdef, 9, elements).unwrap();
            assert_eq!(&command.as_bytes()[..4], &[0xf4, elements, 0, 9]);
            assert_eq!(&command.as_bytes()[4..], &address);
            let mut reply = [0x55; 8];
            reply[0] = 0xff;
            let end = width + expected_bytes;
            assert_eq!(
                session.receive(&reply[..end]),
                Ok(Response::Read(&reply[width..end]))
            );
            session.get_status().unwrap();
            let id = if order == 0 {
                [0xcd, 0xab]
            } else {
                [0xab, 0xcd]
            };
            assert_eq!(
                session.receive(&[0xff, 0, 0, 0, id[0], id[1]]),
                Ok(Response::Status(Status {
                    session_flags: 0,
                    protection_flags: 0,
                    state_number: 0,
                    configuration_id: 0xabcd,
                }))
            );
        }
    }
}

#[test]
fn independent_cto_and_dto_limits_and_large_reads() {
    let mut session = Session::new(255, 1024, Padding::Exact).unwrap();
    session.connect().unwrap();
    let Response::Connected(info) = session.receive(&[0xff, 0x04, 1, 255, 4, 0, 1, 1]).unwrap()
    else {
        panic!("expected negotiated capabilities");
    };
    assert_eq!(info.max_dto, 1024);
    assert_eq!(info.max_cto, 255);
    assert_eq!(
        session.short_upload(0, 0, 255),
        Err(Error::ReadTooLarge {
            requested: 255,
            maximum: 254,
        })
    );
    session.short_upload(1, 0, 254).unwrap();
    let data = [1; 1024];
    assert_eq!(
        session.receive(&data),
        Ok(Response::Unsolicited {
            kind: UnsolicitedKind::Data,
            packet: &data,
        })
    );
    assert_eq!(session.pending_command(), Some(CommandKind::ShortUpload));
    let mut reply = [3; 255];
    reply[0] = 0xff;
    assert_eq!(session.receive(&reply), Ok(Response::Read(&reply[1..])));
}

#[test]
fn padding_policy_never_returns_padding_as_data() {
    let mut padded = connected(2, Padding::AllowTrailing);
    padded.short_upload(0, 0, 1).unwrap();
    let packet = [0xff, 0xcc, 1, 2, 0xcc, 0xcc, 0xcc, 0xcc];
    assert_eq!(padded.receive(&packet), Ok(Response::Read(&[1, 2])));
    padded.disconnect().unwrap();
    assert_eq!(padded.receive(&packet), Ok(Response::Disconnected));

    let mut strict = connected(2, Padding::Exact);
    strict.short_upload(0, 0, 1).unwrap();
    assert_eq!(
        strict.receive(&packet),
        Err(Error::InvalidLength {
            actual: 8,
            minimum: 4,
            maximum: 4,
        })
    );
    assert_eq!(strict.state(), State::RecoveryRequired);
}

#[test]
fn negative_responses_preserve_raw_error_and_command_context() {
    let mut session = session(Padding::Exact);
    session.connect().unwrap();
    assert_eq!(
        session.receive(&[0xfe, 0x10]),
        Ok(Response::Rejected {
            command: CommandKind::Connect,
            code: 0x10,
        })
    );
    assert_eq!(session.state(), State::Disconnected);
    session.connect().unwrap();
    session.receive(&[0xff, 1, 0, 8, 8, 0, 1, 1]).unwrap();
    session.short_upload(0, 0, 1).unwrap();
    assert_eq!(
        session.receive(&[0xfe, 0x25]),
        Ok(Response::Rejected {
            command: CommandKind::ShortUpload,
            code: 0x25,
        })
    );
    assert!(matches!(session.state(), State::Connected(_)));
    session.disconnect().unwrap();
    assert_eq!(
        session.receive(&[0xfe, 0x99, 1]),
        Ok(Response::Rejected {
            command: CommandKind::Disconnect,
            code: 0x99,
        })
    );
    assert!(matches!(session.state(), State::Connected(_)));
    session.get_status().unwrap();
    assert_eq!(
        session.receive(&[0xfe, 0]),
        Ok(Response::Rejected {
            command: CommandKind::GetStatus,
            code: 0,
        })
    );
    assert_eq!(session.state(), State::RecoveryRequired);
}

#[test]
fn unsolicited_packets_do_not_complete_commands() {
    let mut session = connected(0, Padding::Exact);
    session.get_status().unwrap();
    for (kind, packet) in [
        (UnsolicitedKind::Data, &[0x01, 2, 3][..]),
        (UnsolicitedKind::Service, &[0xfc, 0, 1][..]),
        (UnsolicitedKind::Event, &[0xfd, 0x05][..]),
    ] {
        assert_eq!(
            session.receive(packet),
            Ok(Response::Unsolicited { kind, packet })
        );
        assert_eq!(session.pending_command(), Some(CommandKind::GetStatus));
    }
    assert_eq!(session.disconnect(), Err(Error::Busy));
    let terminated = [0xfd, 0x07];
    assert_eq!(
        session.receive(&terminated),
        Ok(Response::Unsolicited {
            kind: UnsolicitedKind::Event,
            packet: &terminated,
        })
    );
    assert_eq!(session.pending_command(), None);
    assert_eq!(session.state(), State::RecoveryRequired);
    assert_eq!(
        session.receive(&[0xff, 0, 0, 0, 0, 0]),
        Err(Error::RecoveryRequired)
    );
}

#[test]
fn timeout_and_transport_loss_reject_late_responses() {
    let mut session = connected(0, Padding::Exact);
    session.short_upload(0, 0, 1).unwrap();
    session.invalidate();
    assert_eq!(session.pending_command(), None);
    assert_eq!(session.state(), State::RecoveryRequired);
    assert_eq!(session.receive(&[0xff, 1]), Err(Error::RecoveryRequired));
    assert_eq!(session.connect(), Err(Error::RecoveryRequired));
    assert_eq!(session.get_status(), Err(Error::RecoveryRequired));
    assert_eq!(session.disconnect(), Err(Error::RecoveryRequired));
    assert_eq!(session.short_upload(0, 0, 1), Err(Error::RecoveryRequired));
    session.invalidate();
    assert_eq!(session.state(), State::RecoveryRequired);
}

#[test]
fn rejects_invalid_transport_and_negotiated_parameters() {
    assert_eq!(
        Session::new(7, 8, Padding::Exact).unwrap_err(),
        Error::InvalidTransportLimits
    );
    assert_eq!(
        Session::new(8, 0, Padding::Exact).unwrap_err(),
        Error::InvalidTransportLimits
    );
    for (packet, expected) in [
        ([0xff, 1, 6, 8, 8, 0, 1, 1], Error::ReservedGranularity),
        (
            [0xff, 1, 0, 7, 8, 0, 1, 1],
            Error::InvalidNegotiatedLimits {
                max_cto: 7,
                max_dto: 8,
            },
        ),
        (
            [0xff, 1, 0, 9, 8, 0, 1, 1],
            Error::InvalidNegotiatedLimits {
                max_cto: 9,
                max_dto: 8,
            },
        ),
        (
            [0xff, 1, 0, 8, 9, 0, 1, 1],
            Error::InvalidNegotiatedLimits {
                max_cto: 8,
                max_dto: 9,
            },
        ),
        (
            [0xff, 1, 0, 8, 0, 0, 1, 1],
            Error::InvalidNegotiatedLimits {
                max_cto: 8,
                max_dto: 0,
            },
        ),
        ([0xff, 1, 0, 8, 8, 0, 2, 1], Error::UnsupportedProtocol(2)),
    ] {
        let mut session = session(Padding::Exact);
        session.connect().unwrap();
        assert_eq!(session.receive(&packet), Err(expected));
        assert_eq!(session.state(), State::RecoveryRequired);
        assert_eq!(session.pending_command(), None);
    }
}

#[test]
fn truncated_and_overlong_packets_fail_closed() {
    let packet = [0xff, 1, 0, 8, 8, 0, 1, 1, 0];
    for len in 0..=9 {
        if len == 8 {
            continue;
        }
        let mut session = session(Padding::Exact);
        session.connect().unwrap();
        assert!(session.receive(&packet[..len]).is_err());
        assert_eq!(session.pending_command(), None);
        assert_eq!(session.state(), State::RecoveryRequired);
    }
    for packet in [&[0xfe][..], &[0xfd][..], &[0xfc][..], &[1; 9][..]] {
        let mut session = connected(0, Padding::Exact);
        session.get_status().unwrap();
        assert!(session.receive(packet).is_err());
        assert_eq!(session.state(), State::RecoveryRequired);
    }
    let mut session = connected(4, Padding::Exact);
    session.short_upload(0, 0, 1).unwrap();
    assert!(session.receive(&[0xff, 0, 0, 0, 1, 2, 3]).is_err());
    assert_eq!(session.state(), State::RecoveryRequired);
}

#[test]
fn unexpected_response_is_not_reused_for_another_command() {
    let mut session = session(Padding::Exact);
    assert_eq!(session.receive(&[0xff]), Err(Error::UnexpectedResponse));
    assert_eq!(session.state(), State::RecoveryRequired);
    assert_eq!(session.connect(), Err(Error::RecoveryRequired));
}

#[test]
fn two_routed_sessions_keep_state_and_errors_independent() {
    let mut first = connected(0, Padding::Exact);
    let mut second = connected(3, Padding::Exact);
    first.short_upload(0x1234, 0, 1).unwrap();
    second.short_upload(0x1234, 0, 1).unwrap();
    first.invalidate();
    assert_eq!(
        second.receive(&[0xff, 0, 0x12, 0x34]),
        Ok(Response::Read(&[0x12, 0x34]))
    );
    assert_eq!(first.state(), State::RecoveryRequired);
    assert!(matches!(second.state(), State::Connected(_)));
}
