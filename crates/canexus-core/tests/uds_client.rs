use std::time::Duration;

use canexus_core::uds::{
    Authorization, Client, ClientConfig, CodecError, Completed, KeepAlive, KeepAliveAction, Nrc,
    ReadDtc, Request, Response, SessionType, Status, Tick, UdsError,
};

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn config() -> ClientConfig {
    ClientConfig {
        p2: ms(50),
        p2_star: ms(500),
        confirmation_timeout: ms(20),
        max_pending: 3,
        max_payload: 64,
        did_lengths: vec![],
    }
}

fn client() -> Client {
    Client::new(config(), ms(0)).unwrap()
}

fn auth() -> Authorization {
    Authorization::read_only().with_state_changing().with_raw()
}

fn read_did() -> Request {
    Request::ReadDataByIdentifier { dids: vec![0xf190] }
}

/// Starts a request and confirms transmission at t=0.
fn start(client: &mut Client, request: Request) {
    client.begin(&auth(), request, ms(0)).unwrap();
    client.confirm_sent(ms(0)).unwrap();
}

fn done(result: Result<Option<Completed>, UdsError>) -> Completed {
    result.unwrap().expect("completion")
}

#[test]
fn authorization_is_required_and_scoped() {
    let mut c = client();
    let write = Request::WriteDataByIdentifier {
        did: 1,
        data: vec![1],
    };
    assert_eq!(
        c.begin(&Authorization::read_only(), write.clone(), ms(0)),
        Err(UdsError::NotAuthorized { sid: 0x2e })
    );
    assert_eq!(
        c.begin(
            &Authorization::read_only(),
            Request::Raw {
                sid: 0x85,
                data: vec![]
            },
            ms(0)
        ),
        Err(UdsError::NotAuthorized { sid: 0x85 })
    );
    assert_eq!(
        c.begin(
            &Authorization::read_only(),
            Request::EcuReset {
                reset: canexus_core::uds::ResetType::Hard,
                suppress_positive_response: false
            },
            ms(0)
        ),
        Err(UdsError::NotAuthorized { sid: 0x11 })
    );
    assert_eq!(c.status(), Status::Idle);
    assert!(c
        .begin(&Authorization::read_only(), read_did(), ms(0))
        .is_ok());
    assert!(c
        .begin(
            &Authorization::read_only().with_state_changing(),
            write,
            ms(0)
        )
        .is_err());
}

#[test]
fn raw_and_decoded_are_kept_together() {
    let mut c = client();
    let proposal = c.begin(&auth(), read_did(), ms(1)).unwrap();
    assert_eq!(proposal.bytes, [0x22, 0xf1, 0x90]);
    assert_eq!(c.status(), Status::WaitingConfirmation);
    c.confirm_sent(ms(2)).unwrap();
    assert_eq!(
        c.status(),
        Status::WaitingResponse {
            deadline: ms(52),
            pending: 0
        }
    );
    let result = done(c.on_message(&[0x62, 0xf1, 0x90, 7], ms(10)));
    assert_eq!(result.request_bytes, [0x22, 0xf1, 0x90]);
    assert_eq!(result.response_bytes, [0x62, 0xf1, 0x90, 7]);
    assert!(matches!(
        result.response,
        Some(Response::ReadDataByIdentifier { .. })
    ));
    assert!(result.is_positive());
    assert_eq!(result.elapsed, ms(8));
    assert_eq!(c.status(), Status::Idle);
}

#[test]
fn single_outstanding_request() {
    let mut c = client();
    start(&mut c, read_did());
    assert_eq!(c.begin(&auth(), read_did(), ms(1)), Err(UdsError::Busy));
    assert!(c.cancel());
    assert!(!c.cancel());
    assert!(c.begin(&auth(), read_did(), ms(1)).is_ok());
}

#[test]
fn p2_timeout_is_inclusive_and_ends_request() {
    let mut c = client();
    start(&mut c, read_did());
    assert_eq!(c.tick(ms(49)), Ok(Tick::Waiting { deadline: ms(50) }));
    assert_eq!(c.tick(ms(50)), Err(UdsError::P2Timeout));
    assert_eq!(c.status(), Status::Idle);
    // A late response is not accepted.
    assert_eq!(
        c.on_message(&[0x62, 0xf1, 0x90, 1], ms(51)),
        Err(UdsError::NoRequest)
    );
    start_again(&mut c, 100);
    assert_eq!(
        c.on_message(&[0x62, 0xf1, 0x90, 1], ms(150)),
        Err(UdsError::P2Timeout)
    );
}

#[test]
fn matching_segmented_response_start_closes_p2_once() {
    let mut c = client();
    start(&mut c, read_did());
    assert_eq!(
        c.on_response_start(&[0x62, 0xf1], ms(40), ms(100)),
        Ok(false)
    );
    assert_eq!(
        c.on_response_start(&[0x50, 1, 2], ms(40), ms(100)),
        Ok(false)
    );
    assert_eq!(
        c.status(),
        Status::WaitingResponse {
            deadline: ms(50),
            pending: 0
        }
    );
    assert_eq!(
        c.on_response_start(&[0x62, 0xf1, 0x90], ms(40), ms(100)),
        Ok(true)
    );
    assert_eq!(
        c.status(),
        Status::WaitingResponse {
            deadline: ms(140),
            pending: 0
        }
    );
    assert_eq!(
        c.on_response_start(&[0x62, 0xf1, 0x90], ms(80), ms(500)),
        Ok(false)
    );
    assert_eq!(c.tick(ms(139)), Ok(Tick::Waiting { deadline: ms(140) }));
    assert_eq!(c.tick(ms(140)), Err(UdsError::P2Timeout));
}

#[test]
fn transaction_ceiling_caps_transfer_and_pending_and_client_reuses_after_expiry() {
    let mut c = client();
    c.begin_with_timeout(&auth(), read_did(), ms(0), ms(100))
        .unwrap();
    c.confirm_sent(ms(0)).unwrap();
    assert_eq!(
        c.on_response_start(&[0x62, 0xf1, 0x90], ms(40), ms(200)),
        Ok(true)
    );
    // The segmented PDU finishes with responsePending; P2* is longer than
    // the remaining request-wide budget.
    assert_eq!(c.on_message(&[0x7f, 0x22, 0x78], ms(70)), Ok(None));
    assert_eq!(
        c.on_response_start(&[0x62, 0xf1, 0x90], ms(80), ms(200)),
        Ok(true)
    );
    assert_eq!(
        c.status(),
        Status::WaitingResponse {
            deadline: ms(100),
            pending: 1
        }
    );
    assert_eq!(c.tick(ms(99)), Ok(Tick::Waiting { deadline: ms(100) }));
    assert_eq!(c.tick(ms(100)), Err(UdsError::TransactionTimeout));
    assert_eq!(c.status(), Status::Idle);

    // Failure clears the ceiling and request state; a fresh ordinary request
    // can complete normally at the next monotonic timestamp.
    start_again(&mut c, 100);
    let result = done(c.on_message(&[0x62, 0xf1, 0x90, 7], ms(101)));
    assert_eq!(result.response_bytes, [0x62, 0xf1, 0x90, 7]);
}

#[test]
fn transaction_ceiling_covers_confirmation_and_suppression_tie() {
    let mut c = client();
    let request = Request::TesterPresent {
        suppress_positive_response: true,
    };
    c.begin_with_timeout(&auth(), request, ms(0), ms(10))
        .unwrap();
    // Transaction deadline wins a tie with confirmation timeout.
    assert_eq!(c.tick(ms(10)), Err(UdsError::TransactionTimeout));

    c.begin_with_timeout(
        &auth(),
        Request::TesterPresent {
            suppress_positive_response: true,
        },
        ms(10),
        ms(50),
    )
    .unwrap();
    c.confirm_sent(ms(11)).unwrap();
    assert_eq!(c.tick(ms(60)), Err(UdsError::TransactionTimeout));
}

fn start_again_with(c: &mut Client, request: Request, at: u64) {
    c.begin(&auth(), request, ms(at)).unwrap();
    c.confirm_sent(ms(at)).unwrap();
}

fn start_again(c: &mut Client, at: u64) {
    c.begin(&auth(), read_did(), ms(at)).unwrap();
    c.confirm_sent(ms(at)).unwrap();
}

#[test]
fn confirmation_timeout() {
    let mut c = client();
    c.begin(&auth(), read_did(), ms(0)).unwrap();
    assert_eq!(c.tick(ms(20)), Err(UdsError::ConfirmationTimeout));
    c.begin(&auth(), read_did(), ms(30)).unwrap();
    assert_eq!(
        c.on_message(&[0x62], ms(31)),
        Err(UdsError::UnexpectedConfirmation)
    );
    assert_eq!(c.confirm_sent(ms(32)), Err(UdsError::NoRequest));
    assert_eq!(c.confirm_sent(ms(32)), Err(UdsError::NoRequest));
}

#[test]
fn response_pending_chain_extends_to_p2_star() {
    let mut c = client();
    start(&mut c, read_did());
    assert_eq!(c.on_message(&[0x7f, 0x22, 0x78], ms(40)), Ok(None));
    assert_eq!(
        c.status(),
        Status::WaitingResponse {
            deadline: ms(540),
            pending: 1
        }
    );
    assert_eq!(c.on_message(&[0x7f, 0x22, 0x78], ms(300)), Ok(None));
    assert_eq!(c.on_message(&[0x7f, 0x22, 0x78], ms(700)), Ok(None));
    let result = done(c.on_message(&[0x62, 0xf1, 0x90, 9], ms(900)));
    assert_eq!(result.pending_count, 3);
    assert_eq!(result.elapsed, ms(900));
}

#[test]
fn response_pending_bounded_and_p2_star_timeout() {
    let mut c = client();
    start(&mut c, read_did());
    for step in 1..=3 {
        assert_eq!(c.on_message(&[0x7f, 0x22, 0x78], ms(step)), Ok(None));
    }
    assert_eq!(
        c.on_message(&[0x7f, 0x22, 0x78], ms(4)),
        Err(UdsError::PendingLimit)
    );
    start_again(&mut c, 10);
    assert_eq!(c.on_message(&[0x7f, 0x22, 0x78], ms(20)), Ok(None));
    assert_eq!(c.tick(ms(519)), Ok(Tick::Waiting { deadline: ms(520) }));
    assert_eq!(c.tick(ms(520)), Err(UdsError::P2StarTimeout));
}

#[test]
fn every_nrc_completes_as_negative_response() {
    for code in 0..=255u8 {
        if code == 0x78 {
            continue;
        }
        let mut c = client();
        start(&mut c, read_did());
        let result = done(c.on_message(&[0x7f, 0x22, code], ms(1)));
        assert_eq!(
            result.response,
            Some(Response::Negative {
                sid: 0x22,
                nrc: Nrc::from_code(code)
            })
        );
        assert!(!result.is_positive());
        assert_eq!(result.response_bytes, [0x7f, 0x22, code]);
    }
}

#[test]
fn mismatch_malformed_and_oversize() {
    let mut c = client();
    start(&mut c, read_did());
    assert_eq!(
        c.on_message(&[0x7f, 0x10, 0x11], ms(1)),
        Err(UdsError::Mismatch {
            expected_sid: 0x22,
            raw: vec![0x7f, 0x10, 0x11]
        })
    );
    start_again(&mut c, 2);
    assert_eq!(
        c.on_message(&[0x50, 1], ms(3)),
        Err(UdsError::Mismatch {
            expected_sid: 0x22,
            raw: vec![0x50, 1]
        })
    );
    start_again(&mut c, 4);
    assert_eq!(
        c.on_message(&[0x62, 0xf1, 0x91, 1], ms(5)),
        Err(UdsError::Malformed {
            error: CodecError::EchoMismatch,
            raw: vec![0x62, 0xf1, 0x91, 1]
        })
    );
    start_again(&mut c, 6);
    assert!(matches!(
        c.on_message(&[0x62], ms(7)),
        Err(UdsError::Malformed {
            error: CodecError::Truncated,
            ..
        })
    ));
    start_again(&mut c, 8);
    assert!(matches!(
        c.on_message(&[], ms(9)),
        Err(UdsError::Malformed {
            error: CodecError::Empty,
            ..
        })
    ));
    start_again(&mut c, 10);
    assert_eq!(
        c.on_message(&[0x7f, 0x22], ms(11)),
        Err(UdsError::Malformed {
            error: CodecError::BadLength,
            raw: vec![0x7f, 0x22]
        })
    );
    start_again(&mut c, 12);
    let mut big = vec![0x62, 0xf1, 0x90];
    big.resize(65, 0);
    assert_eq!(
        c.on_message(&big, ms(13)),
        Err(UdsError::ResponseTooLong { len: 65, max: 64 })
    );
    assert_eq!(c.status(), Status::Idle);
}

#[test]
fn oversize_request_rejected_without_state_change() {
    let mut c = client();
    let request = Request::WriteDataByIdentifier {
        did: 1,
        data: vec![0; 62],
    };
    assert!(matches!(
        c.begin(&auth(), request, ms(0)),
        Err(UdsError::Encode(CodecError::TooLong { len: 65, max: 64 }))
    ));
    assert_eq!(c.status(), Status::Idle);
}

#[test]
fn suppressed_positive_response() {
    let request = Request::TesterPresent {
        suppress_positive_response: true,
    };
    // No response: completes at P2 without error.
    let mut c = client();
    start(&mut c, request.clone());
    assert_eq!(c.tick(ms(49)), Ok(Tick::Waiting { deadline: ms(50) }));
    let Ok(Tick::Done(result)) = c.tick(ms(50)) else {
        panic!("expected completion");
    };
    assert_eq!(result.request_bytes, [0x3e, 0x80]);
    assert_eq!(result.response, None);
    assert!(result.response_bytes.is_empty());
    assert!(result.is_positive());
    assert_eq!(c.status(), Status::Idle);
    // A negative response is still reported.
    start_again_with(&mut c, request.clone(), 100);
    let result = done(c.on_message(&[0x7f, 0x3e, 0x22], ms(105)));
    assert_eq!(
        result.response.unwrap().nrc(),
        Some(Nrc::ConditionsNotCorrect)
    );
    // Without suppression a missing response is a timeout.
    let plain = Request::TesterPresent {
        suppress_positive_response: false,
    };
    start_again_with(&mut c, plain, 200);
    assert_eq!(c.tick(ms(250)), Err(UdsError::P2Timeout));
}

#[test]
fn clock_regression_fails_request() {
    let mut c = client();
    c.begin(&auth(), read_did(), ms(10)).unwrap();
    assert_eq!(c.confirm_sent(ms(5)), Err(UdsError::ClockRegressed));
    assert_eq!(c.status(), Status::Idle);
    assert_eq!(
        c.begin(&auth(), read_did(), ms(4)),
        Err(UdsError::ClockRegressed)
    );
    assert_eq!(c.tick(ms(1)), Err(UdsError::ClockRegressed));
}

#[test]
fn invalid_config_rejected() {
    for mutate in [
        |c: &mut ClientConfig| c.p2 = Duration::ZERO,
        |c: &mut ClientConfig| c.p2_star = Duration::ZERO,
        |c: &mut ClientConfig| c.confirmation_timeout = Duration::ZERO,
        |c: &mut ClientConfig| c.max_payload = 0,
    ] {
        let mut cfg = config();
        mutate(&mut cfg);
        assert!(matches!(
            Client::new(cfg, ms(0)),
            Err(UdsError::InvalidConfig)
        ));
    }
}

#[test]
fn multi_did_uses_configured_lengths() {
    let mut cfg = config();
    cfg.did_lengths = vec![(1, 1)];
    let mut c = Client::new(cfg, ms(0)).unwrap();
    start(&mut c, Request::ReadDataByIdentifier { dids: vec![1, 2] });
    let result = done(c.on_message(&[0x62, 0, 1, 0xaa, 0, 2, 1, 2, 3], ms(1)));
    let Some(Response::ReadDataByIdentifier { records }) = result.response else {
        panic!()
    };
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].data, [1, 2, 3]);
}

#[test]
fn keepalive_planning() {
    let mut k = KeepAlive::new(ms(2000));
    assert_eq!(k.poll(ms(0)), KeepAliveAction::Inactive);
    k.session_changed(SessionType::Extended, ms(100));
    assert_eq!(
        k.poll(ms(1000)),
        KeepAliveAction::WaitUntil { due: ms(2100) }
    );
    assert_eq!(k.poll(ms(2100)), KeepAliveAction::Due);
    k.note_activity(ms(2100));
    assert_eq!(
        k.poll(ms(2101)),
        KeepAliveAction::WaitUntil { due: ms(4100) }
    );
    k.note_activity(ms(50)); // stale activity never moves time backwards
    assert_eq!(
        k.poll(ms(2101)),
        KeepAliveAction::WaitUntil { due: ms(4100) }
    );
    k.session_changed(SessionType::Default, ms(3000));
    assert_eq!(k.poll(ms(9000)), KeepAliveAction::Inactive);
    assert!(KeepAlive::request().suppresses_positive_response());
    let _ = ReadDtc::SupportedDtcs;
}

#[test]
fn session_control_authorization_is_scoped() {
    let ro = Authorization::read_only();
    let session = |session| Request::SessionControl {
        session,
        suppress_positive_response: false,
    };
    assert!(ro.permits(&session(SessionType::Default)));
    for denied in [
        SessionType::Programming,
        SessionType::Extended,
        SessionType::Other(0x40),
    ] {
        assert!(!ro.permits(&session(denied)));
        assert!(ro.clone().with_state_changing().permits(&session(denied)));
    }
    let mut c = client();
    assert_eq!(
        c.begin(&ro, session(SessionType::Extended), ms(0)),
        Err(UdsError::NotAuthorized { sid: 0x10 })
    );
}

#[test]
fn suppressed_request_after_pending_requires_final_response() {
    let request = Request::TesterPresent {
        suppress_positive_response: true,
    };
    let mut c = client();
    start(&mut c, request.clone());
    assert_eq!(c.on_message(&[0x7f, 0x3e, 0x78], ms(10)), Ok(None));
    // Silence after 0x78 is a P2* timeout, not a suppressed completion.
    assert_eq!(c.tick(ms(510)), Err(UdsError::P2StarTimeout));
    start_again_with(&mut c, request, 600);
    assert_eq!(c.on_message(&[0x7f, 0x3e, 0x78], ms(610)), Ok(None));
    let result = done(c.on_message(&[0x7e, 0], ms(700)));
    assert_eq!(result.pending_count, 1);
    assert_eq!(result.response, Some(Response::TesterPresent));
}
