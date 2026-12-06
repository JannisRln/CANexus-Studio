use std::time::Duration;

use canexus_core::uds::codec::{decode_response, parse_negative};
use canexus_core::uds::{
    CodecError, DataRecord, DtcRecord, DtcReport, Nrc, ReadDtc, Request, ResetType, Response,
    SessionType,
};

#[test]
fn encodes_all_typed_requests() {
    let cases: Vec<(Request, Vec<u8>)> = vec![
        (
            Request::SessionControl {
                session: SessionType::Extended,
                suppress_positive_response: false,
            },
            vec![0x10, 3],
        ),
        (
            Request::EcuReset {
                reset: ResetType::Soft,
                suppress_positive_response: true,
            },
            vec![0x11, 0x83],
        ),
        (
            Request::TesterPresent {
                suppress_positive_response: true,
            },
            vec![0x3e, 0x80],
        ),
        (
            Request::ReadDataByIdentifier {
                dids: vec![0xf190, 0x0102],
            },
            vec![0x22, 0xf1, 0x90, 1, 2],
        ),
        (
            Request::WriteDataByIdentifier {
                did: 0xf187,
                data: vec![9, 8],
            },
            vec![0x2e, 0xf1, 0x87, 9, 8],
        ),
        (
            Request::ReadDtcInformation(ReadDtc::NumberByStatusMask { mask: 0x08 }),
            vec![0x19, 1, 8],
        ),
        (
            Request::ReadDtcInformation(ReadDtc::ByStatusMask { mask: 0xff }),
            vec![0x19, 2, 0xff],
        ),
        (
            Request::ReadDtcInformation(ReadDtc::SupportedDtcs),
            vec![0x19, 0x0a],
        ),
        (
            Request::ClearDiagnosticInformation { group: 0xffffff },
            vec![0x14, 0xff, 0xff, 0xff],
        ),
        (
            Request::Raw {
                sid: 0x85,
                data: vec![1],
            },
            vec![0x85, 1],
        ),
    ];
    for (request, bytes) in cases {
        assert_eq!(request.encode(4095).unwrap(), bytes, "{request:?}");
    }
}

#[test]
fn rejects_invalid_requests() {
    assert_eq!(
        Request::ReadDataByIdentifier { dids: vec![] }.encode(10),
        Err(CodecError::NoIdentifiers)
    );
    assert_eq!(
        Request::ClearDiagnosticInformation { group: 0x1000000 }.encode(10),
        Err(CodecError::InvalidGroup)
    );
    assert_eq!(
        Request::Raw {
            sid: 0x7f,
            data: vec![]
        }
        .encode(10),
        Err(CodecError::InvalidField)
    );
    assert_eq!(
        Request::SessionControl {
            session: SessionType::Other(0x90),
            suppress_positive_response: false
        }
        .encode(10),
        Err(CodecError::InvalidField)
    );
    assert_eq!(
        Request::WriteDataByIdentifier {
            did: 1,
            data: vec![0; 4093]
        }
        .encode(4095),
        Err(CodecError::TooLong {
            len: 4096,
            max: 4095
        })
    );
    assert!(Request::WriteDataByIdentifier {
        did: 1,
        data: vec![0; 4092]
    }
    .encode(4095)
    .is_ok());
    assert!(matches!(
        Request::Raw {
            sid: 1,
            data: vec![0; 10]
        }
        .encode(5),
        Err(CodecError::TooLong { .. })
    ));
}

#[test]
fn nrc_round_trips_and_preserves_unknown() {
    for code in 0..=255u8 {
        let nrc = Nrc::from_code(code);
        assert_eq!(nrc.code(), code);
        if let Nrc::Unknown(value) = nrc {
            assert_eq!(value, code);
        }
    }
    assert_eq!(Nrc::from_code(0x78), Nrc::ResponsePending);
    assert_eq!(Nrc::from_code(0x55), Nrc::Unknown(0x55));
}

#[test]
fn negative_response_parsing() {
    let request = Request::TesterPresent {
        suppress_positive_response: false,
    };
    assert_eq!(
        decode_response(&request, &[0x7f, 0x3e, 0x12], &[]),
        Ok(Response::Negative {
            sid: 0x3e,
            nrc: Nrc::SubFunctionNotSupported
        })
    );
    assert_eq!(
        decode_response(&request, &[0x7f, 0x3e], &[]),
        Err(CodecError::BadLength)
    );
    assert_eq!(
        decode_response(&request, &[0x7f, 0x3e, 0x12, 0], &[]),
        Err(CodecError::BadLength)
    );
    assert!(parse_negative(&[0x50]).is_none());
}

#[test]
fn decodes_session_and_reset_responses() {
    let request = Request::SessionControl {
        session: SessionType::Extended,
        suppress_positive_response: false,
    };
    assert_eq!(
        decode_response(&request, &[0x50, 3, 0, 50, 1, 0xf4], &[]),
        Ok(Response::SessionControl {
            session: SessionType::Extended,
            p2: Duration::from_millis(50),
            p2_star: Duration::from_millis(5000),
        })
    );
    assert_eq!(
        decode_response(&request, &[0x50, 2, 0, 50, 1, 0xf4], &[]),
        Err(CodecError::EchoMismatch)
    );
    assert_eq!(
        decode_response(&request, &[0x50, 3, 0, 50], &[]),
        Err(CodecError::BadLength)
    );
    assert_eq!(
        decode_response(&request, &[0x51, 3, 0, 50, 1, 0xf4], &[]),
        Err(CodecError::WrongSid {
            expected: 0x50,
            actual: 0x51
        })
    );
    let reset = Request::EcuReset {
        reset: ResetType::Hard,
        suppress_positive_response: false,
    };
    assert_eq!(
        decode_response(&reset, &[0x51, 1], &[]),
        Ok(Response::EcuReset {
            reset: ResetType::Hard,
            power_down_time: None
        })
    );
    assert_eq!(
        decode_response(&reset, &[0x51, 1, 5], &[]),
        Ok(Response::EcuReset {
            reset: ResetType::Hard,
            power_down_time: Some(5)
        })
    );
    assert_eq!(decode_response(&reset, &[], &[]), Err(CodecError::Empty));
}

#[test]
fn decodes_read_did_single_and_multi() {
    let single = Request::ReadDataByIdentifier { dids: vec![0xf190] };
    assert_eq!(
        decode_response(&single, &[0x62, 0xf1, 0x90, 1, 2, 3], &[]),
        Ok(Response::ReadDataByIdentifier {
            records: vec![DataRecord {
                did: 0xf190,
                data: vec![1, 2, 3]
            }]
        })
    );
    assert_eq!(
        decode_response(&single, &[0x62, 0xf1, 0x91, 1], &[]),
        Err(CodecError::EchoMismatch)
    );
    assert_eq!(
        decode_response(&single, &[0x62, 0xf1], &[]),
        Err(CodecError::Truncated)
    );
    // Known length that disagrees with the remaining bytes.
    assert_eq!(
        decode_response(&single, &[0x62, 0xf1, 0x90, 1, 2, 3], &[(0xf190, 2)]),
        Err(CodecError::BadLength)
    );
    assert_eq!(
        decode_response(&single, &[0x62, 0xf1, 0x90, 1], &[(0xf190, 2)]),
        Err(CodecError::Truncated)
    );
    let multi = Request::ReadDataByIdentifier {
        dids: vec![1, 2, 3],
    };
    let bytes = [0x62, 0, 1, 0xaa, 0, 2, 0xbb, 0xcc, 0, 3, 0xdd];
    assert_eq!(
        decode_response(&multi, &bytes, &[]),
        Err(CodecError::UnknownDidLength(1))
    );
    assert_eq!(
        decode_response(&multi, &bytes, &[(1, 1), (2, 2)]),
        Ok(Response::ReadDataByIdentifier {
            records: vec![
                DataRecord {
                    did: 1,
                    data: vec![0xaa]
                },
                DataRecord {
                    did: 2,
                    data: vec![0xbb, 0xcc]
                },
                DataRecord {
                    did: 3,
                    data: vec![0xdd]
                },
            ]
        })
    );
}

#[test]
fn decodes_write_clear_tester_present_and_raw() {
    let write = Request::WriteDataByIdentifier {
        did: 0xf187,
        data: vec![1],
    };
    assert_eq!(
        decode_response(&write, &[0x6e, 0xf1, 0x87], &[]),
        Ok(Response::WriteDataByIdentifier { did: 0xf187 })
    );
    assert_eq!(
        decode_response(&write, &[0x6e, 0xf1, 0x88], &[]),
        Err(CodecError::EchoMismatch)
    );
    assert_eq!(
        decode_response(&write, &[0x6e, 0xf1], &[]),
        Err(CodecError::BadLength)
    );
    let clear = Request::ClearDiagnosticInformation { group: 0xffffff };
    assert_eq!(
        decode_response(&clear, &[0x54], &[]),
        Ok(Response::ClearDiagnosticInformation)
    );
    assert_eq!(
        decode_response(&clear, &[0x54, 0], &[]),
        Err(CodecError::BadLength)
    );
    let tp = Request::TesterPresent {
        suppress_positive_response: false,
    };
    assert_eq!(
        decode_response(&tp, &[0x7e, 0], &[]),
        Ok(Response::TesterPresent)
    );
    assert_eq!(
        decode_response(&tp, &[0x7e, 1], &[]),
        Err(CodecError::EchoMismatch)
    );
    assert_eq!(
        decode_response(&tp, &[0x7e], &[]),
        Err(CodecError::BadLength)
    );
    let raw = Request::Raw {
        sid: 0x85,
        data: vec![],
    };
    assert_eq!(
        decode_response(&raw, &[0xc5, 1, 2], &[]),
        Ok(Response::Raw {
            sid: 0x85,
            data: vec![1, 2]
        })
    );
}

#[test]
fn decodes_dtc_reports() {
    let count = Request::ReadDtcInformation(ReadDtc::NumberByStatusMask { mask: 8 });
    assert_eq!(
        decode_response(&count, &[0x59, 1, 0xff, 1, 0, 3], &[]),
        Ok(Response::ReadDtcInformation(DtcReport::Count {
            status_availability_mask: 0xff,
            format_identifier: 1,
            count: 3
        }))
    );
    assert_eq!(
        decode_response(&count, &[0x59, 1, 0xff, 1, 0], &[]),
        Err(CodecError::BadLength)
    );
    let list = Request::ReadDtcInformation(ReadDtc::ByStatusMask { mask: 8 });
    assert_eq!(
        decode_response(&list, &[0x59, 2, 0xff, 0x12, 0x34, 0x56, 0x08], &[]),
        Ok(Response::ReadDtcInformation(DtcReport::List {
            status_availability_mask: 0xff,
            dtcs: vec![DtcRecord {
                code: 0x123456,
                status: 8
            }]
        }))
    );
    assert_eq!(
        decode_response(&list, &[0x59, 2, 0xff, 0x12, 0x34], &[]),
        Err(CodecError::BadLength)
    );
    assert_eq!(
        decode_response(&list, &[0x59, 0x0a, 0xff], &[]),
        Err(CodecError::EchoMismatch)
    );
    assert_eq!(
        decode_response(&list, &[0x59], &[]),
        Err(CodecError::BadLength)
    );
}

#[test]
fn decoder_never_panics_on_prefixes_and_garbage() {
    let requests = [
        Request::SessionControl {
            session: SessionType::Default,
            suppress_positive_response: false,
        },
        Request::ReadDataByIdentifier {
            dids: vec![1, 2, 3],
        },
        Request::ReadDtcInformation(ReadDtc::SupportedDtcs),
    ];
    let mut state = 0x1234_5678u32;
    for request in &requests {
        for len in 0..40 {
            let mut bytes = vec![request.sid() + 0x40];
            for _ in 0..len {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                bytes.push((state >> 24) as u8 % 4);
            }
            let _ = decode_response(request, &bytes, &[(1, 1)]);
            bytes[0] = 0x7f;
            let _ = decode_response(request, &bytes, &[]);
        }
    }
}
