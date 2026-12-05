//! SecurityAccess, RoutineControl and session-timing tests (DEV-037 follow-up).

use std::time::Duration;

use canexus_core::uds::codec::decode_response;
use canexus_core::uds::{
    Authorization, Client, ClientConfig, CodecError, Completed, DidAccess, DidEntry, Nrc, Proposal,
    ProviderError, Request, Response, RoutineConfig, RoutineControlType, SecretBytes,
    SecurityAccess, SecurityConfig, SecurityError, SecurityProvider, SecurityStage, SecurityStep,
    ServerConfig, SessionTiming, SessionType, TimingLimits, UdsError, VirtualServer,
};

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn algo(level: u8, seed: &[u8]) -> Vec<u8> {
    seed.iter().map(|b| b ^ level ^ 0x5a).collect()
}

fn server() -> VirtualServer {
    let mut security = SecurityConfig::new(vec![(1, vec![1, 2, 3, 4])], Box::new(algo));
    security.max_attempts = 2;
    security.delay = ms(1000);
    VirtualServer::new(ServerConfig {
        dids: vec![DidEntry {
            did: 0x0200,
            data: vec![0],
            access: DidAccess::Writable {
                extended_only: false,
            },
        }],
        ..ServerConfig::default()
    })
    .with_security(security)
    .require_security_for_did_write(0x0200, 1)
    .with_routine(RoutineConfig {
        id: 0xff00,
        extended_only: true,
        security_level: Some(1),
        start_status: vec![0xaa],
        stop_status: vec![0xbb],
        results: vec![1, 2, 3],
    })
}

fn auth() -> Authorization {
    Authorization::read_only().with_state_changing()
}

fn client() -> Client {
    Client::new(ClientConfig::default(), ms(0)).unwrap()
}

/// Sends a proposal to the server and completes the client request.
fn exchange(client: &mut Client, server: &mut VirtualServer, p: &Proposal, now: u64) -> Completed {
    client.confirm_sent(ms(now)).unwrap();
    let replies = server.handle_at(&p.bytes, ms(now));
    client.on_message(&replies[0], ms(now)).unwrap().unwrap()
}

fn call(client: &mut Client, server: &mut VirtualServer, req: Request, now: u64) -> Completed {
    let p = client.begin(&auth(), req, ms(now)).unwrap();
    exchange(client, server, &p, now)
}

fn extended(client: &mut Client, server: &mut VirtualServer, now: u64) {
    let done = call(
        client,
        server,
        Request::SessionControl {
            session: SessionType::Extended,
            suppress_positive_response: false,
        },
        now,
    );
    assert!(done.is_positive());
}

fn provider(level: u8, seed: &[u8]) -> Result<SecretBytes, ProviderError> {
    Ok(SecretBytes::new(algo(level, seed)))
}

/// Runs the full helper flow; returns the final step or error.
fn unlock(
    client: &mut Client,
    server: &mut VirtualServer,
    provider: &dyn SecurityProvider,
    now: u64,
) -> Result<SecurityStep, SecurityError> {
    let (mut sa, p) = SecurityAccess::start(client, &auth(), 1, ms(now))?;
    let done = exchange(client, server, &p, now);
    match sa.on_completed(&done, provider, client, &auth(), ms(now))? {
        SecurityStep::SendKey(p) => {
            let done = exchange(client, server, &p, now);
            sa.on_completed(&done, provider, client, &auth(), ms(now))
        }
        other => Ok(other),
    }
}

fn write_did(client: &mut Client, server: &mut VirtualServer, now: u64) -> Completed {
    call(
        client,
        server,
        Request::WriteDataByIdentifier {
            did: 0x0200,
            data: vec![9],
        },
        now,
    )
}

#[test]
fn codec_roundtrip_and_validation() {
    let seed = Request::SecurityAccessRequestSeed {
        level: 1,
        data: vec![7],
    };
    assert_eq!(seed.encode(16).unwrap(), vec![0x27, 1, 7]);
    let key = Request::SecurityAccessSendKey {
        level: 2,
        key: vec![9, 8].into(),
    };
    assert_eq!(key.encode(16).unwrap(), vec![0x27, 2, 9, 8]);
    for bad in [
        Request::SecurityAccessRequestSeed {
            level: 2,
            data: vec![],
        },
        Request::SecurityAccessRequestSeed {
            level: 0x7f,
            data: vec![],
        },
        Request::SecurityAccessSendKey {
            level: 1,
            key: vec![1].into(),
        },
        Request::SecurityAccessSendKey {
            level: 2,
            key: vec![].into(),
        },
        Request::RoutineControl {
            control: RoutineControlType::Other(9),
            routine_id: 1,
            option: vec![],
        },
    ] {
        assert_eq!(bad.encode(16), Err(CodecError::InvalidField));
    }
    assert!(matches!(
        seed.encode(2),
        Err(CodecError::TooLong { len: 3, max: 2 })
    ));
    assert_eq!(
        decode_response(&seed, &[0x67, 1, 5, 6], &[]),
        Ok(Response::SecurityAccessSeed {
            level: 1,
            seed: vec![5, 6].into()
        })
    );
    assert_eq!(
        decode_response(&seed, &[0x67, 3, 5], &[]),
        Err(CodecError::EchoMismatch)
    );
    assert_eq!(
        decode_response(&seed, &[0x67, 1], &[]),
        Err(CodecError::BadLength)
    );
    assert_eq!(
        decode_response(&key, &[0x67, 2], &[]),
        Ok(Response::SecurityAccessKeyAccepted { level: 2 })
    );
    assert_eq!(
        decode_response(&key, &[0x67, 2, 0], &[]),
        Err(CodecError::BadLength)
    );
    let routine = Request::RoutineControl {
        control: RoutineControlType::Start,
        routine_id: 0x1234,
        option: vec![5],
    };
    assert_eq!(routine.encode(16).unwrap(), vec![0x31, 1, 0x12, 0x34, 5]);
    assert_eq!(
        decode_response(&routine, &[0x71, 1, 0x12, 0x34, 0xaa], &[]),
        Ok(Response::RoutineControl {
            control: RoutineControlType::Start,
            routine_id: 0x1234,
            status: vec![0xaa]
        })
    );
    assert_eq!(
        decode_response(&routine, &[0x71, 2, 0x12, 0x34], &[]),
        Err(CodecError::EchoMismatch)
    );
    assert_eq!(
        decode_response(&routine, &[0x71, 1, 0x12], &[]),
        Err(CodecError::BadLength)
    );
    assert_eq!(
        decode_response(&seed, &[0x7f, 0x27, 0x35], &[]),
        Ok(Response::Negative {
            sid: 0x27,
            nrc: Nrc::InvalidKey
        })
    );
}

#[test]
fn security_and_routine_need_state_changing_authorization() {
    let mut c = client();
    let ro = Authorization::read_only();
    for req in [
        Request::SecurityAccessRequestSeed {
            level: 1,
            data: vec![],
        },
        Request::RoutineControl {
            control: RoutineControlType::Start,
            routine_id: 1,
            option: vec![],
        },
    ] {
        assert_eq!(
            c.begin(&ro, req.clone(), ms(0)),
            Err(UdsError::NotAuthorized { sid: req.sid() })
        );
    }
    assert!(matches!(
        SecurityAccess::start(&mut c, &ro, 1, ms(0)),
        Err(SecurityError::Uds(UdsError::NotAuthorized { sid: 0x27 }))
    ));
    assert!(matches!(
        SecurityAccess::start(&mut c, &auth(), 2, ms(0)),
        Err(SecurityError::InvalidLevel)
    ));
}

#[test]
fn unlock_flow_gates_did_write_and_session_change_relocks() {
    let (mut c, mut s) = (client(), server());
    extended(&mut c, &mut s, 0);
    let denied = write_did(&mut c, &mut s, 1);
    assert_eq!(
        denied.response.unwrap().nrc(),
        Some(Nrc::SecurityAccessDenied)
    );
    assert_eq!(s.did_data(0x0200), Some(&[0][..]));

    let step = unlock(&mut c, &mut s, &provider, 2).unwrap();
    assert_eq!(
        step,
        SecurityStep::Unlocked {
            already_unlocked: false
        }
    );
    assert_eq!(s.security_unlocked(), Some(1));
    assert!(write_did(&mut c, &mut s, 3).is_positive());
    assert_eq!(s.did_data(0x0200), Some(&[9][..]));

    // Zero seed: already unlocked, no sendKey needed.
    let step = unlock(&mut c, &mut s, &provider, 4).unwrap();
    assert_eq!(
        step,
        SecurityStep::Unlocked {
            already_unlocked: true
        }
    );

    // Session change relocks.
    call(
        &mut c,
        &mut s,
        Request::SessionControl {
            session: SessionType::Default,
            suppress_positive_response: false,
        },
        5,
    );
    assert_eq!(s.security_unlocked(), None);
    extended(&mut c, &mut s, 6);
    assert_eq!(
        write_did(&mut c, &mut s, 7).response.unwrap().nrc(),
        Some(Nrc::SecurityAccessDenied)
    );
}

#[test]
fn invalid_key_then_lockout_then_delay() {
    let (mut c, mut s) = (client(), server());
    extended(&mut c, &mut s, 0);
    let bad = |_: u8, _: &[u8]| Ok(SecretBytes::new(vec![0, 0, 0, 0]));
    assert_eq!(
        unlock(&mut c, &mut s, &bad, 1),
        Err(SecurityError::Rejected {
            stage: SecurityStage::SendKey,
            nrc: Nrc::InvalidKey
        })
    );
    assert_eq!(
        unlock(&mut c, &mut s, &bad, 2),
        Err(SecurityError::Rejected {
            stage: SecurityStage::SendKey,
            nrc: Nrc::ExceededNumberOfAttempts
        })
    );
    // Inside the delay even a seed request is refused.
    assert_eq!(
        unlock(&mut c, &mut s, &provider, 500),
        Err(SecurityError::Rejected {
            stage: SecurityStage::RequestSeed,
            nrc: Nrc::RequiredTimeDelayNotExpired
        })
    );
    // Delay (1000 ms from t=2) not yet over at 1001, over at 1002.
    assert!(unlock(&mut c, &mut s, &provider, 1001).is_err());
    assert_eq!(
        unlock(&mut c, &mut s, &provider, 1002),
        Ok(SecurityStep::Unlocked {
            already_unlocked: false
        })
    );
}

#[test]
fn send_key_without_seed_and_unknown_level() {
    let (mut c, mut s) = (client(), server());
    extended(&mut c, &mut s, 0);
    let done = call(
        &mut c,
        &mut s,
        Request::SecurityAccessSendKey {
            level: 2,
            key: vec![1].into(),
        },
        1,
    );
    assert_eq!(
        done.response.unwrap().nrc(),
        Some(Nrc::RequestSequenceError)
    );
    let done = call(
        &mut c,
        &mut s,
        Request::SecurityAccessRequestSeed {
            level: 3,
            data: vec![],
        },
        2,
    );
    assert_eq!(
        done.response.unwrap().nrc(),
        Some(Nrc::SubFunctionNotSupported)
    );
    // Default session is refused unless configured.
    let (mut c, mut s) = (client(), server());
    let done = call(
        &mut c,
        &mut s,
        Request::SecurityAccessRequestSeed {
            level: 1,
            data: vec![],
        },
        0,
    );
    assert_eq!(
        done.response.unwrap().nrc(),
        Some(Nrc::ServiceNotSupportedInActiveSession)
    );
}

#[test]
fn provider_error_path_sends_no_key() {
    let (mut c, mut s) = (client(), server());
    extended(&mut c, &mut s, 0);
    let failing = |_: u8, _: &[u8]| Err(ProviderError::Unavailable);
    assert_eq!(
        unlock(&mut c, &mut s, &failing, 1),
        Err(SecurityError::Provider(ProviderError::Unavailable))
    );
    // The client is idle again and nothing was unlocked.
    assert_eq!(s.security_unlocked(), None);
    assert!(c
        .begin(
            &auth(),
            Request::TesterPresent {
                suppress_positive_response: false
            },
            ms(2)
        )
        .is_ok());
}

#[test]
fn routines_gated_and_return_results() {
    let (mut c, mut s) = (client(), server());
    let routine = |control| Request::RoutineControl {
        control,
        routine_id: 0xff00,
        option: vec![],
    };
    // Default session: wrong session.
    assert_eq!(
        call(&mut c, &mut s, routine(RoutineControlType::Start), 0)
            .response
            .unwrap()
            .nrc(),
        Some(Nrc::ServiceNotSupportedInActiveSession)
    );
    extended(&mut c, &mut s, 1);
    assert_eq!(
        call(&mut c, &mut s, routine(RoutineControlType::Start), 2)
            .response
            .unwrap()
            .nrc(),
        Some(Nrc::SecurityAccessDenied)
    );
    unlock(&mut c, &mut s, &provider, 3).unwrap();
    assert_eq!(
        call(
            &mut c,
            &mut s,
            routine(RoutineControlType::RequestResults),
            4
        )
        .response
        .unwrap()
        .nrc(),
        Some(Nrc::RequestSequenceError)
    );
    let start = call(&mut c, &mut s, routine(RoutineControlType::Start), 5);
    assert_eq!(
        start.response,
        Some(Response::RoutineControl {
            control: RoutineControlType::Start,
            routine_id: 0xff00,
            status: vec![0xaa]
        })
    );
    let results = call(
        &mut c,
        &mut s,
        routine(RoutineControlType::RequestResults),
        6,
    );
    assert!(matches!(
        results.response,
        Some(Response::RoutineControl { ref status, .. }) if status == &[1, 2, 3]
    ));
    let stop = call(&mut c, &mut s, routine(RoutineControlType::Stop), 7);
    assert!(matches!(
        stop.response,
        Some(Response::RoutineControl { ref status, .. }) if status == &[0xbb]
    ));
    assert_eq!(
        call(&mut c, &mut s, routine(RoutineControlType::Stop), 8)
            .response
            .unwrap()
            .nrc(),
        Some(Nrc::RequestSequenceError)
    );
    // Unknown routine, unknown sub-function, short message.
    assert_eq!(s.handle(&[0x31, 1, 0, 1]), vec![vec![0x7f, 0x31, 0x31]]);
    assert_eq!(s.handle(&[0x31, 9, 0xff, 0]), vec![vec![0x7f, 0x31, 0x12]]);
    assert_eq!(s.handle(&[0x31, 1, 0xff]), vec![vec![0x7f, 0x31, 0x13]]);
}

#[test]
fn session_timing_parse_clamp_apply() {
    let mut c = client();
    let mut s = VirtualServer::new(ServerConfig {
        p2: ms(30),
        p2_star: ms(2000),
        ..ServerConfig::default()
    });
    let done = call(
        &mut c,
        &mut s,
        Request::SessionControl {
            session: SessionType::Extended,
            suppress_positive_response: false,
        },
        0,
    );
    let timing = done.session_timing().unwrap();
    assert_eq!(
        timing,
        SessionTiming {
            p2: ms(30),
            p2_star: ms(2000)
        }
    );
    // Not applied implicitly.
    assert_eq!(c.config().p2, ms(50));
    let applied = c
        .apply_session_timing(timing, &TimingLimits::default())
        .unwrap();
    assert_eq!(applied, timing);
    assert_eq!((c.config().p2, c.config().p2_star), (ms(30), ms(2000)));

    // Clamping: huge and zero values, and P2* never below P2.
    let limits = TimingLimits::default();
    let big = SessionTiming {
        p2: Duration::from_secs(600),
        p2_star: Duration::from_secs(9999),
    };
    let clamped = big.clamped(&limits);
    assert_eq!(
        (clamped.p2, clamped.p2_star),
        (limits.max_p2, limits.max_p2_star)
    );
    let zero = SessionTiming {
        p2: Duration::ZERO,
        p2_star: Duration::ZERO,
    }
    .clamped(&limits);
    assert_eq!((zero.p2, zero.p2_star), (limits.min_p2, limits.min_p2_star));
    let low_star = SessionTiming {
        p2: ms(100),
        p2_star: ms(20),
    }
    .clamped(&limits);
    assert_eq!(low_star.p2_star, ms(100));

    // Other responses carry no timing; busy client refuses to apply.
    let tp = call(
        &mut c,
        &mut s,
        Request::TesterPresent {
            suppress_positive_response: false,
        },
        1,
    );
    assert_eq!(tp.session_timing(), None);
    c.begin(
        &auth(),
        Request::TesterPresent {
            suppress_positive_response: false,
        },
        ms(2),
    )
    .unwrap();
    assert_eq!(c.apply_session_timing(timing, &limits), Err(UdsError::Busy));
}

#[test]
fn secrets_are_not_in_debug_output() {
    let seed = SecretBytes::new(vec![0xde, 0xad, 0xbe, 0xef]);
    assert!(!format!("{seed:?}").to_lowercase().contains("dead"));
    let (mut c, mut s) = (client(), server());
    extended(&mut c, &mut s, 0);
    let (mut sa, p) = SecurityAccess::start(&mut c, &auth(), 1, ms(1)).unwrap();
    let seed_done = exchange(&mut c, &mut s, &p, 1);
    let SecurityStep::SendKey(p) = sa
        .on_completed(&seed_done, &provider, &mut c, &auth(), ms(1))
        .unwrap()
    else {
        panic!("expected sendKey");
    };
    let key_done = exchange(&mut c, &mut s, &p, 1);
    let key_request = format!("{:?}", key_done.request);
    let key = algo(1, &[1, 2, 3, 4]);
    for text in [
        format!("{seed_done:?}"),
        format!("{key_done:?}"),
        key_request,
        format!("{sa:?}"),
        format!(
            "{:?}",
            SecurityConfig::new(vec![(1, vec![1, 2, 3, 4])], Box::new(algo))
        ),
    ] {
        assert!(
            text.contains("redacted")
                || text.contains("SecurityAccess")
                || text.contains("SecurityConfig"),
            "{text}"
        );
        assert!(!text.contains(&format!("{key:?}")), "{text}");
        assert!(!text.contains("[1, 2, 3, 4]"), "{text}");
    }
    // Request bytes stay available for the audit trail (REQ-DIAG-004).
    assert_eq!(key_done.request_bytes[..2], [0x27, 2]);
}

#[test]
fn debug_redacts_raw_proposal_and_seed_data() {
    let raw = Request::Raw {
        sid: 0x27,
        data: vec![0xc0, 0xff, 0xee],
    };
    let resp = Response::Raw {
        sid: 0x27,
        data: vec![0xc0, 0xff, 0xee],
    };
    let seed_req = Request::SecurityAccessRequestSeed {
        level: 1,
        data: vec![0xc0, 0xff, 0xee],
    };
    let proposal = Proposal {
        bytes: vec![0x27, 2, 0xc0, 0xff, 0xee],
    };
    for text in [
        format!("{raw:?}"),
        format!("{resp:?}"),
        format!("{seed_req:?}"),
        format!("{proposal:?}"),
    ] {
        assert!(text.contains("redacted"), "{text}");
        assert!(!text.contains("192") && !text.contains("0xc0"), "{text}");
        assert!(!text.contains("255") && !text.contains("238"), "{text}");
    }
    // Other services stay readable.
    let other = Request::Raw {
        sid: 0x85,
        data: vec![7],
    };
    assert!(format!("{other:?}").contains('7'));
    let p = Proposal {
        bytes: vec![0x22, 1],
    };
    assert!(format!("{p:?}").contains("34"));
}

#[test]
fn secret_bytes_clone_is_independent_and_server_rejects_suppress_bit() {
    let a = SecretBytes::new(vec![1, 2]);
    let b = a.clone();
    drop(a);
    assert_eq!(b.expose(), &[1, 2]);
    let (mut c, mut s) = (client(), server());
    extended(&mut c, &mut s, 0);
    assert_eq!(s.handle(&[0x27, 0x81]), vec![vec![0x7f, 0x27, 0x12]]);
    assert_eq!(s.handle(&[0x27, 0x82, 1]), vec![vec![0x7f, 0x27, 0x12]]);
}
