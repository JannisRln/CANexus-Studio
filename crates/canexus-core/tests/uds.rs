use std::time::Duration;

use canexus_core::uds::{
    DtcRecord, Error, Event, Limits, Nrc, Poll, Positive, Request, RequestError, Response,
    ResponseError, Service, SessionTiming, Status, Transaction,
};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn limits() -> Limits {
    Limits {
        send_timeout: ms(20),
        p2: ms(50),
        p2_star: ms(200),
        response_transfer_timeout: ms(100),
        overall_timeout: ms(1000),
        max_pending: 2,
        max_request_bytes: 4096,
        max_response_bytes: 4096,
    }
}

fn started<'a>(request: Request<'a>, bounds: Limits) -> Transaction<'a> {
    let mut tx = Transaction::new(request, bounds, ms(0)).unwrap();
    assert_eq!(tx.poll(ms(0)), Ok(Poll::Request(request.bytes())));
    tx.confirm_sent(ms(0)).unwrap();
    tx
}

fn raw() -> Request<'static> {
    Request::raw(&[0x22, 0xf1, 0x90], &[0xf1, 0x90]).unwrap()
}

fn typed_roundtrip(service: Service<'_>, request: &[u8], response: &[u8]) {
    let mut buf = [0; 32];
    let encoded = service.encode(&mut buf).unwrap();
    assert_eq!(encoded.bytes(), request);
    let mut tx = started(encoded, limits());
    assert!(matches!(
        tx.on_response(response, ms(1)),
        Ok(Event::Complete(Response::Positive { raw, .. })) if raw == response
    ));
    assert_eq!(tx.status(), Status::Complete);
}

#[test]
fn typed_services_have_known_wire_vectors() {
    typed_roundtrip(
        Service::DiagnosticSession(3),
        &[0x10, 3],
        &[0x50, 3, 0, 50, 1, 244],
    );
    typed_roundtrip(Service::TesterPresent, &[0x3e, 0], &[0x7e, 0]);
    typed_roundtrip(
        Service::ReadDid(0xf190),
        &[0x22, 0xf1, 0x90],
        &[0x62, 0xf1, 0x90, 1, 2],
    );
    typed_roundtrip(
        Service::WriteDid {
            did: 0xf190,
            record: &[1, 2],
        },
        &[0x2e, 0xf1, 0x90, 1, 2],
        &[0x6e, 0xf1, 0x90],
    );
    typed_roundtrip(
        Service::ReadDtcCount { status_mask: 0x0f },
        &[0x19, 1, 0x0f],
        &[0x59, 1, 0xff, 1, 0, 2],
    );
    typed_roundtrip(
        Service::ReadDtcList { status_mask: 0xff },
        &[0x19, 2, 0xff],
        &[0x59, 2, 0xff, 1, 2, 3, 8],
    );
    typed_roundtrip(
        Service::ClearDtc { group: 0xffffff },
        &[0x14, 0xff, 0xff, 0xff],
        &[0x54],
    );
}

#[test]
fn invalid_requests_leave_buffer_unchanged() {
    let mut buf = [0xa5; 2];
    assert_eq!(
        Service::ReadDid(1).encode(&mut buf),
        Err(RequestError::Capacity {
            required: 3,
            available: 2
        })
    );
    assert_eq!(buf, [0xa5; 2]);
    for session in [0, 0x80, 0xff] {
        assert_eq!(
            Service::DiagnosticSession(session).encode(&mut buf),
            Err(RequestError::InvalidSession)
        );
    }
    assert_eq!(
        Service::WriteDid {
            did: 1,
            record: &[]
        }
        .encode(&mut buf),
        Err(RequestError::EmptyRecord)
    );
    assert_eq!(
        Service::ClearDtc { group: 0x01000000 }.encode(&mut buf),
        Err(RequestError::InvalidDtcGroup)
    );
    assert_eq!(buf, [0xa5; 2]);
    assert_eq!(Request::raw(&[], &[]), Err(RequestError::Empty));
    for sid in [0, 0x3f, 0x40, 0x7f, 0xbf, 0xff] {
        assert_eq!(
            Request::raw(&[sid], &[]),
            Err(RequestError::InvalidServiceId(sid))
        );
    }
}

#[test]
fn session_timing_and_did_response_preserve_raw_data() {
    let mut buf = [0; 8];
    let req = Service::DiagnosticSession(3).encode(&mut buf).unwrap();
    let mut tx = started(req, limits());
    let bytes = [0x50, 3, 0, 50, 1, 244];
    assert_eq!(
        tx.on_response(&bytes, ms(1)),
        Ok(Event::Complete(Response::Positive {
            raw: &bytes,
            detail: Positive::Session {
                session: 3,
                timing: SessionTiming {
                    p2: ms(50),
                    p2_star: ms(5000),
                },
            },
        }))
    );
    let req = Service::ReadDid(0xf190).encode(&mut buf).unwrap();
    let mut tx = started(req, limits());
    let bytes = [0x62, 0xf1, 0x90, 0x41, 0x42];
    assert_eq!(
        tx.on_response(&bytes, ms(1)),
        Ok(Event::Complete(Response::Positive {
            raw: &bytes,
            detail: Positive::ReadDid {
                did: 0xf190,
                record: &[0x41, 0x42],
            },
        }))
    );
}

#[test]
fn dtc_count_and_list_are_typed_and_bounded() {
    let mut buf = [0; 8];
    let req = Service::ReadDtcCount { status_mask: 0xff }
        .encode(&mut buf)
        .unwrap();
    let mut tx = started(req, limits());
    let bytes = [0x59, 1, 0xaa, 1, 0, 2];
    assert_eq!(
        tx.on_response(&bytes, ms(1)),
        Ok(Event::Complete(Response::Positive {
            raw: &bytes,
            detail: Positive::DtcCount {
                status_availability_mask: 0xaa,
                format: 1,
                count: 2,
            },
        }))
    );
    let req = Service::ReadDtcList { status_mask: 0xff }
        .encode(&mut buf)
        .unwrap();
    let mut tx = started(req, limits());
    let bytes = [0x59, 2, 0xaa, 1, 2, 3, 8, 0xab, 0xcd, 0xef, 1];
    let Event::Complete(Response::Positive {
        detail: Positive::DtcList(list),
        raw,
    }) = tx.on_response(&bytes, ms(1)).unwrap()
    else {
        panic!("expected DTC list");
    };
    assert_eq!(raw, &bytes);
    assert_eq!(list.status_availability_mask, 0xaa);
    let mut records = list.records();
    assert_eq!(records.len(), 2);
    assert_eq!(
        records.next(),
        Some(DtcRecord {
            code: 0x010203,
            status: 8
        })
    );
    assert_eq!(
        records.next(),
        Some(DtcRecord {
            code: 0xabcdef,
            status: 1
        })
    );
    assert_eq!(records.next(), None);
    let mut tx = started(req, limits());
    assert_eq!(
        tx.on_response(&[0x59, 2, 0xff, 1], ms(1)),
        Err(Error::InvalidResponse(ResponseError::Malformed))
    );
}

#[test]
fn p2_starts_only_after_full_request_confirmation() {
    let mut tx = Transaction::new(raw(), limits(), ms(0)).unwrap();
    assert_eq!(tx.confirm_sent(ms(1)), Err(Error::NoPendingRequest));
    assert_eq!(tx.poll(ms(2)), Ok(Poll::Request(raw().bytes())));
    assert_eq!(tx.poll(ms(3)), Ok(Poll::Pending));
    assert_eq!(
        tx.on_response(&[0x62, 0xf1, 0x90, 1], ms(4)),
        Ok(Event::Ignored)
    );
    tx.confirm_sent(ms(21)).unwrap();
    assert_eq!(tx.confirm_sent(ms(22)), Err(Error::NoPendingRequest));
    assert_eq!(tx.status(), Status::WaitingP2);
    assert_eq!(tx.tick(ms(70)), Ok(()));
    assert_eq!(tx.tick(ms(71)), Err(Error::P2Timeout));
    assert_eq!(tx.poll(ms(72)), Err(Error::P2Timeout));
}

#[test]
fn response_pending_restarts_p2_star_but_is_bounded() {
    let mut tx = started(raw(), limits());
    let pending = [0x7f, 0x22, 0x78];
    assert_eq!(
        tx.on_response(&pending, ms(49)),
        Ok(Event::Pending { count: 1 })
    );
    assert_eq!(tx.status(), Status::WaitingP2Star);
    assert_eq!(
        tx.on_response(&pending, ms(248)),
        Ok(Event::Pending { count: 2 })
    );
    assert_eq!(tx.pending_count(), 2);
    assert_eq!(tx.on_response(&pending, ms(249)), Err(Error::PendingLimit));
    let mut tx = started(raw(), limits());
    tx.on_response(&pending, ms(49)).unwrap();
    assert_eq!(tx.tick(ms(248)), Ok(()));
    assert_eq!(tx.on_response(&pending, ms(249)), Err(Error::P2StarTimeout));
    let mut tx = started(raw(), limits());
    tx.on_response(&pending, ms(49)).unwrap();
    let final_pdu = [0x62, 0xf1, 0x90, 1];
    assert_eq!(
        tx.on_response(&final_pdu, ms(100)),
        Ok(Event::Complete(Response::Positive {
            raw: &final_pdu,
            detail: Positive::Raw(&final_pdu[1..]),
        }))
    );
    assert_eq!(tx.poll(ms(101)), Ok(Poll::Complete));
    assert_eq!(tx.on_response(&pending, ms(102)), Ok(Event::Ignored));
}

#[test]
fn final_negative_codes_are_not_transport_errors_or_retries() {
    for code in [0x21, 0x31, 0x33, 0xf1] {
        let mut tx = started(raw(), limits());
        let bytes = [0x7f, 0x22, code];
        assert_eq!(
            tx.on_response(&bytes, ms(1)),
            Ok(Event::Complete(Response::Negative {
                raw: &bytes,
                sid: 0x22,
                nrc: Nrc(code),
            }))
        );
        assert_eq!(tx.status(), Status::Complete);
        assert_eq!(tx.poll(ms(2)), Ok(Poll::Complete));
    }
    assert_eq!(Nrc(0xf1).name(), None);
    assert_eq!(Nrc(0x31).name(), Some("requestOutOfRange"));
}

#[test]
fn unrelated_sid_and_negative_response_do_not_extend_deadlines() {
    let mut tx = started(raw(), limits());
    assert_eq!(tx.on_response(&[0x50, 1], ms(20)), Ok(Event::Ignored));
    assert_eq!(
        tx.on_response(&[0x7f, 0x10, 0x78], ms(30)),
        Ok(Event::Ignored)
    );
    assert_eq!(tx.response_started(&[0x6e, 0xf1], ms(49)), Ok(false));
    assert_eq!(tx.tick(ms(50)), Err(Error::P2Timeout));
}

#[test]
fn malformed_matching_responses_and_wrong_echo_fail_closed() {
    for (bytes, error) in [
        (&[][..], ResponseError::Malformed),
        (&[0x7f][..], ResponseError::Malformed),
        (&[0x7f, 0x22][..], ResponseError::Malformed),
        (&[0x7f, 0x22, 0][..], ResponseError::Malformed),
        (&[0x7f, 0x22, 0x78, 0][..], ResponseError::Malformed),
        (&[0x62, 0xf1, 0x91, 1][..], ResponseError::EchoMismatch),
    ] {
        let mut tx = started(raw(), limits());
        assert_eq!(
            tx.on_response(bytes, ms(1)),
            Err(Error::InvalidResponse(error))
        );
        assert_eq!(tx.status(), Status::Failed(Error::InvalidResponse(error)));
    }
}

#[test]
fn response_start_separates_p2_from_transport_completion() {
    let mut tx = started(raw(), limits());
    assert_eq!(tx.response_started(&[0x62, 0xf1], ms(49)), Ok(true));
    assert_eq!(tx.status(), Status::Receiving);
    assert_eq!(tx.tick(ms(148)), Ok(()));
    let bytes = [0x62, 0xf1, 0x90, 1, 2, 3];
    assert!(matches!(
        tx.on_response(&bytes, ms(148)),
        Ok(Event::Complete(_))
    ));
    let mut tx = started(raw(), limits());
    tx.response_started(&[0x62], ms(49)).unwrap();
    assert_eq!(
        tx.on_response(&bytes, ms(149)),
        Err(Error::ResponseTransferTimeout)
    );
    let mut tx = started(raw(), limits());
    tx.response_started(&[0x62], ms(1)).unwrap();
    assert_eq!(
        tx.response_started(&[0x62], ms(2)),
        Err(Error::UnexpectedResponseStart)
    );
    let mut tx = started(raw(), limits());
    tx.response_started(&[0x62], ms(1)).unwrap();
    assert_eq!(
        tx.on_response(&[0x50, 1], ms(2)),
        Err(Error::InvalidResponse(ResponseError::EchoMismatch))
    );
}

#[test]
fn send_overall_and_size_limits_are_enforced() {
    let mut tx = Transaction::new(raw(), limits(), ms(0)).unwrap();
    tx.poll(ms(0)).unwrap();
    assert_eq!(tx.confirm_sent(ms(20)), Err(Error::SendTimeout));
    let bounds = Limits {
        overall_timeout: ms(100),
        ..limits()
    };
    let mut tx = started(raw(), bounds);
    tx.on_response(&[0x7f, 0x22, 0x78], ms(49)).unwrap();
    assert_eq!(tx.tick(ms(100)), Err(Error::OverallTimeout));
    assert!(matches!(
        Transaction::new(
            raw(),
            Limits {
                max_request_bytes: 2,
                ..limits()
            },
            ms(0)
        ),
        Err(Error::RequestTooLarge)
    ));
    let mut tx = started(
        raw(),
        Limits {
            max_response_bytes: 3,
            ..limits()
        },
    );
    assert_eq!(
        tx.on_response(&[0x62, 0xf1, 0x90, 1], ms(1)),
        Err(Error::ResponseTooLarge)
    );
    assert!(matches!(
        Transaction::new(
            raw(),
            Limits {
                p2: Duration::ZERO,
                ..limits()
            },
            ms(0)
        ),
        Err(Error::InvalidLimits)
    ));
    let mut tx = started(
        raw(),
        Limits {
            max_pending: 0,
            ..limits()
        },
    );
    assert_eq!(
        tx.on_response(&[0x7f, 0x22, 0x78], ms(1)),
        Err(Error::PendingLimit)
    );
}

#[test]
fn cancellation_gap_transport_failure_and_clock_regression_are_terminal() {
    let mut tx = started(raw(), limits());
    tx.cancel();
    assert_eq!(tx.poll(ms(1)), Err(Error::Cancelled));
    tx.transport_failed();
    assert_eq!(tx.status(), Status::Failed(Error::Cancelled));
    let mut tx = started(raw(), limits());
    tx.abort_gap();
    assert_eq!(
        tx.on_response(&[0x62, 0xf1, 0x90, 1], ms(1)),
        Err(Error::CaptureGap)
    );
    let mut tx = started(raw(), limits());
    tx.transport_failed();
    assert_eq!(tx.tick(ms(1)), Err(Error::TransportFailure));
    let mut tx = started(raw(), limits());
    tx.tick(ms(2)).unwrap();
    assert_eq!(tx.tick(ms(1)), Err(Error::ClockRegressed));
}

#[test]
fn raw_high_sid_and_long_response_are_supported_without_copying() {
    let req = Request::raw(&[0x83, 1], &[1]).unwrap();
    let mut tx = started(req, limits());
    let mut bytes = [0x55; 4096];
    bytes[..2].copy_from_slice(&[0xc3, 1]);
    tx.response_started(&bytes[..2], ms(49)).unwrap();
    let event = tx.on_response(&bytes, ms(100)).unwrap();
    let Event::Complete(Response::Positive {
        raw,
        detail: Positive::Raw(data),
    }) = event
    else {
        panic!("expected raw response");
    };
    assert_eq!(raw.as_ptr(), bytes.as_ptr());
    assert_eq!(data.as_ptr(), bytes[1..].as_ptr());
    assert_eq!(data.len(), 4095);
}
