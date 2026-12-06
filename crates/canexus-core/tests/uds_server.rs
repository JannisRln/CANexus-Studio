use canexus_core::uds::{
    DidAccess, DidEntry, DtcRecord, Nrc, ServerConfig, SessionType, VirtualServer,
};

fn server() -> VirtualServer {
    VirtualServer::new(ServerConfig {
        dids: vec![
            DidEntry {
                did: 0xf190,
                data: b"VIN12345".to_vec(),
                access: DidAccess::ReadOnly,
            },
            DidEntry {
                did: 0x0100,
                data: vec![1, 2],
                access: DidAccess::Writable {
                    extended_only: true,
                },
            },
            DidEntry {
                did: 0x0101,
                data: vec![5],
                access: DidAccess::Writable {
                    extended_only: false,
                },
            },
        ],
        dtcs: vec![
            DtcRecord {
                code: 0x123456,
                status: 0x08,
            },
            DtcRecord {
                code: 0xabcdef,
                status: 0x01,
            },
        ],
        max_response: 40,
        pending: vec![(0x2e, 2)],
        ..ServerConfig::default()
    })
}

fn one(server: &mut VirtualServer, request: &[u8]) -> Vec<u8> {
    let mut replies = server.handle(request);
    assert_eq!(replies.len(), 1, "{replies:?}");
    replies.remove(0)
}

fn nrc(sid: u8, nrc: Nrc) -> Vec<u8> {
    vec![0x7f, sid, nrc.code()]
}

#[test]
fn session_control_and_reset() {
    let mut s = server();
    assert_eq!(one(&mut s, &[0x10, 3]), [0x50, 3, 0, 50, 1, 0xf4]);
    assert_eq!(s.session(), SessionType::Extended);
    assert!(s.handle(&[0x10, 0x81]).is_empty());
    assert_eq!(s.session(), SessionType::Default);
    assert_eq!(
        one(&mut s, &[0x10, 9]),
        nrc(0x10, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        one(&mut s, &[0x10]),
        nrc(0x10, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    s.handle(&[0x10, 3]);
    assert_eq!(one(&mut s, &[0x11, 1]), [0x51, 1]);
    assert_eq!(s.session(), SessionType::Default);
    assert_eq!(s.reset_count(), 1);
    assert_eq!(
        one(&mut s, &[0x11, 0x7f]),
        nrc(0x11, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        one(&mut s, &[0x11, 1, 1]),
        nrc(0x11, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn tester_present_paths() {
    let mut s = server();
    assert_eq!(one(&mut s, &[0x3e, 0]), [0x7e, 0]);
    assert!(s.handle(&[0x3e, 0x80]).is_empty());
    assert_eq!(
        one(&mut s, &[0x3e, 1]),
        nrc(0x3e, Nrc::SubFunctionNotSupported)
    );
    // The negative response is not suppressed.
    assert_eq!(
        one(&mut s, &[0x3e, 0x81]),
        nrc(0x3e, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        one(&mut s, &[0x3e]),
        nrc(0x3e, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn read_did_paths() {
    let mut s = server();
    assert_eq!(
        one(&mut s, &[0x22, 0xf1, 0x90]),
        [&[0x62, 0xf1, 0x90][..], b"VIN12345"].concat()
    );
    assert_eq!(
        one(&mut s, &[0x22, 0x01, 0x01, 0xf1, 0x90])[..4],
        [0x62, 0x01, 0x01, 5]
    );
    assert_eq!(
        one(&mut s, &[0x22, 0x99, 0x99]),
        nrc(0x22, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        one(&mut s, &[0x22, 0xf1, 0x90, 0x99, 0x99]),
        nrc(0x22, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        one(&mut s, &[0x22]),
        nrc(0x22, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        one(&mut s, &[0x22, 0xf1]),
        nrc(0x22, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    // Response larger than max_response (40) is refused.
    let many = [0x22, 0xf1, 0x90, 0xf1, 0x90, 0xf1, 0x90, 0xf1, 0x90];
    assert_eq!(one(&mut s, &many), nrc(0x22, Nrc::ResponseTooLong));
}

#[test]
fn write_did_gating_and_pending() {
    let mut s = server();
    // responsePending chain precedes the final answer.
    let replies = s.handle(&[0x2e, 0x01, 0x01, 9]);
    assert_eq!(
        replies,
        vec![
            nrc(0x2e, Nrc::ResponsePending),
            nrc(0x2e, Nrc::ResponsePending),
            vec![0x6e, 1, 1]
        ]
    );
    assert_eq!(s.did_data(0x0101), Some(&[9][..]));
    let last = |r: Vec<Vec<u8>>| r.last().cloned().unwrap();
    assert_eq!(
        last(s.handle(&[0x2e, 0x01, 0x00, 1, 2])),
        nrc(0x2e, Nrc::ServiceNotSupportedInActiveSession)
    );
    s.handle(&[0x10, 3]);
    assert_eq!(last(s.handle(&[0x2e, 0x01, 0x00, 7, 8])), [0x6e, 1, 0]);
    assert_eq!(s.did_data(0x0100), Some(&[7, 8][..]));
    assert_eq!(
        last(s.handle(&[0x2e, 0x01, 0x00, 7])),
        nrc(0x2e, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        last(s.handle(&[0x2e, 0xf1, 0x90, 1])),
        nrc(0x2e, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        last(s.handle(&[0x2e, 0x77, 0x77, 1])),
        nrc(0x2e, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        last(s.handle(&[0x2e, 0x01, 0x00])),
        nrc(0x2e, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        last(s.handle(&[0x2e, 0x01])),
        nrc(0x2e, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn dtc_services() {
    let mut s = server();
    assert_eq!(one(&mut s, &[0x19, 1, 0x08]), [0x59, 1, 0xff, 1, 0, 1]);
    assert_eq!(
        one(&mut s, &[0x19, 2, 0xff]),
        [0x59, 2, 0xff, 0x12, 0x34, 0x56, 8, 0xab, 0xcd, 0xef, 1]
    );
    assert_eq!(
        one(&mut s, &[0x19, 0x0a]),
        [0x59, 0x0a, 0xff, 0x12, 0x34, 0x56, 8, 0xab, 0xcd, 0xef, 1]
    );
    assert_eq!(
        one(&mut s, &[0x19, 5]),
        nrc(0x19, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        one(&mut s, &[0x19, 2]),
        nrc(0x19, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(
        one(&mut s, &[0x19]),
        nrc(0x19, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(one(&mut s, &[0x14, 0x12, 0x34, 0x56]), [0x54]);
    assert_eq!(s.dtcs().len(), 1);
    assert_eq!(
        one(&mut s, &[0x14, 0x12, 0x34, 0x56]),
        nrc(0x14, Nrc::RequestOutOfRange)
    );
    assert_eq!(
        one(&mut s, &[0x14, 0x12]),
        nrc(0x14, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
    assert_eq!(one(&mut s, &[0x14, 0xff, 0xff, 0xff]), [0x54]);
    assert!(s.dtcs().is_empty());
}

#[test]
fn unknown_service_and_empty_input() {
    let mut s = server();
    assert_eq!(one(&mut s, &[0x85, 1]), nrc(0x85, Nrc::ServiceNotSupported));
    assert!(s.handle(&[]).is_empty());
}

#[test]
fn sub_function_checked_before_length() {
    let mut s = server();
    assert_eq!(
        one(&mut s, &[0x10, 0x09, 0x00]),
        nrc(0x10, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        one(&mut s, &[0x11, 0x09, 0x00]),
        nrc(0x11, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        one(&mut s, &[0x3e, 0x05, 0x00]),
        nrc(0x3e, Nrc::SubFunctionNotSupported)
    );
    assert_eq!(
        one(&mut s, &[0x10, 0x01, 0x00]),
        nrc(0x10, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn suppressed_request_still_gets_nrc_and_pending_forces_final() {
    let mut s = VirtualServer::new(ServerConfig {
        pending: vec![(0x3e, 2), (0x85, 3)],
        ..ServerConfig::default()
    });
    // Suppressed but failing: NRC is sent.
    assert_eq!(
        one(&mut s, &[0x3e, 0x85]),
        nrc(0x3e, Nrc::SubFunctionNotSupported)
    );
    // Pending chain then mandatory positive response despite suppress bit.
    assert_eq!(
        s.handle(&[0x3e, 0x80]),
        vec![
            nrc(0x3e, Nrc::ResponsePending),
            nrc(0x3e, Nrc::ResponsePending),
            vec![0x7e, 0]
        ]
    );
    // Unsupported service is rejected directly, without a pending chain.
    assert_eq!(one(&mut s, &[0x85, 1]), nrc(0x85, Nrc::ServiceNotSupported));
    // Invalid format is not delayed either.
    assert_eq!(
        one(&mut s, &[0x3e]),
        nrc(0x3e, Nrc::IncorrectMessageLengthOrInvalidFormat)
    );
}

#[test]
fn dtc_status_mask_is_limited_by_availability_mask() {
    let mut s = VirtualServer::new(ServerConfig {
        dtcs: vec![DtcRecord {
            code: 0x000001,
            status: 0x88,
        }],
        status_availability_mask: 0x08,
        ..ServerConfig::default()
    });
    assert_eq!(one(&mut s, &[0x19, 1, 0x80]), [0x59, 1, 0x08, 1, 0, 0]);
    assert_eq!(one(&mut s, &[0x19, 2, 0x80]), [0x59, 2, 0x08]);
    assert_eq!(one(&mut s, &[0x19, 1, 0x88]), [0x59, 1, 0x08, 1, 0, 1]);
}
