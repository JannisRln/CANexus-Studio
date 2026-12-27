//! DEV-041: trigger condition evaluation, edge/level semantics and re-arm.

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{
        import::{import_dbc, DbcMessage},
        DbcCatalog, DbcChannel, DbcSourceId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trigger::{
        CompareOp, Condition, DataMatch, EngineLimits, FrameCondition, IdMatch, LoggingTargetId,
        RearmPolicy, RequiredAuthorization, ScriptId, SignalCondition, SignalTest, TriggerAction,
        TriggerBuilder, TriggerEngine, TriggerError, TriggerId, TriggerOutput, TxJobRef,
    },
    SourceId,
};

const CH0: ChannelId = ChannelId::new(0);
const CH1: ChannelId = ChannelId::new(1);
const T1: TriggerId = TriggerId(1);

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn obs_with(
    ch: ChannelId,
    dir: EventDirection,
    seq: u64,
    at_ms: u64,
    id: u16,
    data: &[u8],
) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: seq,
        },
        channel: ch,
        timestamp: EventTimestamp::new(
            at_ms,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: dir,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    }
}

fn obs(seq: u64, at_ms: u64, id: u16, data: &[u8]) -> Observed<CanFrame> {
    obs_with(CH0, EventDirection::Rx, seq, at_ms, id, data)
}

fn fires(out: &[TriggerOutput]) -> usize {
    out.iter()
        .filter(|o| matches!(o, TriggerOutput::Fired(_)))
        .count()
}

fn engine_with(cond: Condition, rearm: RearmPolicy) -> TriggerEngine {
    let mut e = TriggerEngine::new(EngineLimits::default());
    e.add(TriggerBuilder::new(T1, cond).rearm(rearm).build())
        .unwrap();
    e
}

fn id_cond(id: u16) -> Condition {
    Condition::frame(FrameCondition::any().with_id(IdMatch::exact(CanId::standard(id).unwrap())))
}

fn speed_message() -> DbcMessage {
    message_with("(1,0)")
}

/// The message with another factor and offset of its signal.
fn message_with(conversion: &str) -> DbcMessage {
    let text = format!("VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\nBO_ 291 Engine: 8 ECU\n SG_ Speed : 0|16@1+ {conversion} [0|1000] \"km/h\" ECU\n");
    let source = import_dbc(DbcSourceId::new(1), true, &text).unwrap().source;
    let catalog = DbcCatalog::new(
        DbcChannel {
            source: SourceId::new(1),
            channel: CH0,
        },
        vec![source],
    )
    .unwrap();
    let probe = obs(0, 0, 291, &[0; 8]);
    let hit = catalog.default_interpretation(&probe).unwrap();
    hit.definition.clone()
}

fn speed(seq: u64, at_ms: u64, value: u16) -> Observed<CanFrame> {
    let b = value.to_le_bytes();
    obs(seq, at_ms, 291, &[b[0], b[1], 0, 0, 0, 0, 0, 0])
}

fn speed_cond(test: SignalTest) -> Condition {
    Condition::signal(
        SignalCondition::new(
            CH0,
            CanId::standard(291).unwrap(),
            &speed_message(),
            "Speed",
            test,
        )
        .unwrap(),
    )
}

#[test]
fn frame_condition_matches_channel_id_mask_data_and_direction() {
    let cond = Condition::frame(
        FrameCondition::any()
            .on_channel(CH0)
            .with_id(IdMatch::masked(CanId::standard(0x120).unwrap(), 0x7f0).unwrap())
            .with_data(DataMatch::new(&[0x10], &[0xf0]).unwrap())
            .with_direction(EventDirection::Rx),
    );
    let mut e = engine_with(cond, RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&obs(0, 1, 0x125, &[0x1f, 0]))), 1);
    assert_eq!(fires(&e.on_frame(&obs(1, 2, 0x135, &[0x1f]))), 0, "id");
    assert_eq!(fires(&e.on_frame(&obs(2, 3, 0x125, &[0x2f]))), 0, "data");
    assert_eq!(fires(&e.on_frame(&obs(3, 4, 0x125, &[]))), 0, "short data");
    assert_eq!(
        fires(&e.on_frame(&obs_with(CH1, EventDirection::Rx, 4, 5, 0x125, &[0x10]))),
        0,
        "channel"
    );
    assert_eq!(
        fires(&e.on_frame(&obs_with(CH0, EventDirection::Tx, 5, 6, 0x125, &[0x10]))),
        0,
        "direction"
    );
    // Standard 0x120 must not match an extended frame with the same value.
    let ext = Observed {
        value: CanFrame::new(
            CanId::extended(0x125).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[0x10],
        )
        .unwrap(),
        ..obs(6, 7, 1, &[])
    };
    assert_eq!(fires(&e.on_frame(&ext)), 0, "extended");
    assert_eq!(e.trigger_stats(T1).unwrap().fires, 1);
}

#[test]
fn time_conditions_after_start_absolute_and_periodic() {
    let mut e = engine_with(Condition::after_start(ms(50)), RearmPolicy::Every);
    e.start(ms(100));
    assert_eq!(fires(&e.on_time(ms(120))), 0);
    assert_eq!(fires(&e.on_time(ms(150))), 1);
    assert_eq!(
        fires(&e.on_time(ms(200))),
        0,
        "level stays true: no new edge"
    );

    let mut e = engine_with(Condition::at(ms(30)), RearmPolicy::Every);
    assert_eq!(fires(&e.on_time(ms(10))), 0);
    assert_eq!(fires(&e.on_time(ms(30))), 1);
    assert_eq!(fires(&e.on_time(ms(40))), 0);

    let mut e = engine_with(Condition::periodic(ms(10)), RearmPolicy::Every);
    e.start(ms(0));
    assert_eq!(fires(&e.on_time(ms(5))), 0);
    assert_eq!(fires(&e.on_time(ms(10))), 1);
    assert_eq!(fires(&e.on_time(ms(15))), 0);
    // A long stall yields one pulse, then resyncs to the grid.
    assert_eq!(fires(&e.on_time(ms(57))), 1);
    assert_eq!(fires(&e.on_time(ms(59))), 0);
    assert_eq!(fires(&e.on_time(ms(60))), 1);
}

#[test]
fn frame_time_drives_clock_and_regressions_are_counted() {
    let mut e = engine_with(
        Condition::and(vec![id_cond(0x10), Condition::after_start(ms(20))]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&obs(0, 5, 0x10, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(1, 25, 0x10, &[]))), 1);
    assert_eq!(
        fires(&e.on_frame(&obs(2, 10, 0x10, &[]))),
        1,
        "clamped to 25"
    );
    assert_eq!(e.stats().time_regressions, 1);
}

#[test]
fn and_or_not_compose_levels_and_pulses() {
    // Pulse AND level: each frame fires while the level holds.
    let mut e = engine_with(
        Condition::and(vec![id_cond(1), Condition::after_start(ms(10))]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(1, 10, 1, &[]))), 1);
    assert_eq!(fires(&e.on_frame(&obs(2, 11, 1, &[]))), 1);
    assert_eq!(fires(&e.on_frame(&obs(3, 12, 2, &[]))), 0);

    // OR of two frames.
    let mut e = engine_with(
        Condition::or(vec![id_cond(1), id_cond(2)]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 2, &[]))), 1);
    assert_eq!(fires(&e.on_frame(&obs(1, 1, 3, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(2, 2, 1, &[]))), 1);

    // NOT of a level: fires when the level is false at first evaluation
    // (initial prev is false) and again only after a false->true transition.
    let mut e = engine_with(
        Condition::not(Condition::after_start(ms(10))),
        RearmPolicy::Every,
    );
    e.start(ms(0));
    assert_eq!(fires(&e.on_time(ms(1))), 1);
    assert_eq!(fires(&e.on_time(ms(5))), 0);
    assert_eq!(fires(&e.on_time(ms(10))), 0);

    // AND of two pulses never coincides (documented): needs `within`.
    let mut e = engine_with(
        Condition::and(vec![id_cond(1), id_cond(2)]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(1, 1, 2, &[]))), 0);
    let mut e = engine_with(
        Condition::and(vec![Condition::within(id_cond(1), ms(10)), id_cond(2)]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(1, 5, 2, &[]))), 1);
    assert_eq!(fires(&e.on_frame(&obs(2, 30, 2, &[]))), 0, "window expired");
}

#[test]
fn level_conditions_are_edge_triggered_and_not_rejects_events() {
    let mut e = engine_with(
        Condition::or(vec![Condition::at(ms(10)), Condition::at(ms(20))]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_time(ms(10))), 1);
    assert_eq!(fires(&e.on_time(ms(25))), 0);

    let mut engine = TriggerEngine::new(EngineLimits::default());
    let err = engine
        .add(TriggerBuilder::new(T1, Condition::not(id_cond(1))).build())
        .unwrap_err();
    assert!(matches!(err, TriggerError::InvalidParameter(_)));
}

#[test]
fn once_holdoff_and_every_rearm_policies() {
    let mut e = engine_with(id_cond(1), RearmPolicy::Once);
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 1);
    assert_eq!(fires(&e.on_frame(&obs(1, 1, 1, &[]))), 0);
    assert_eq!(e.trigger_stats(T1).unwrap().suppressed_once, 1);
    e.rearm(T1).unwrap();
    assert_eq!(fires(&e.on_frame(&obs(2, 2, 1, &[]))), 1);

    let mut e = engine_with(id_cond(1), RearmPolicy::Holdoff(ms(100)));
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 1);
    assert_eq!(fires(&e.on_frame(&obs(1, 99, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(2, 100, 1, &[]))), 1);
    let s = e.trigger_stats(T1).unwrap();
    assert_eq!((s.fires, s.suppressed_holdoff, s.evaluations), (2, 1, 3));

    let mut e = engine_with(id_cond(1), RearmPolicy::Every);
    for i in 0..3 {
        assert_eq!(fires(&e.on_frame(&obs(i, i, 1, &[]))), 1);
    }
}

#[test]
fn count_in_window_fires_on_nth_occurrence_and_resets() {
    let mut e = engine_with(Condition::count(id_cond(1), 3, ms(10)), RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(1, 4, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(2, 8, 1, &[]))), 1);
    // History cleared: three more needed.
    assert_eq!(fires(&e.on_frame(&obs(3, 9, 1, &[]))), 0);
    // Slow occurrences never reach 3 within 10 ms.
    assert_eq!(fires(&e.on_frame(&obs(4, 30, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(5, 60, 1, &[]))), 0);
    assert_eq!(fires(&e.on_frame(&obs(6, 90, 1, &[]))), 0);
}

#[test]
fn signal_level_compare_and_edges_with_dbc_fixture() {
    // Level: fires on false->true only.
    let mut e = engine_with(
        speed_cond(SignalTest::Compare(CompareOp::Gt, 100.0)),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&speed(0, 0, 50))), 0);
    assert_eq!(fires(&e.on_frame(&speed(1, 1, 120))), 1);
    assert_eq!(fires(&e.on_frame(&speed(2, 2, 130))), 0);
    assert_eq!(
        fires(&e.on_frame(&obs(3, 3, 7, &[]))),
        0,
        "unrelated frame keeps level"
    );
    assert_eq!(fires(&e.on_frame(&speed(4, 4, 90))), 0);
    assert_eq!(fires(&e.on_frame(&speed(5, 5, 101))), 1);

    let mut e = engine_with(speed_cond(SignalTest::Rising(100.0)), RearmPolicy::Every);
    assert_eq!(
        fires(&e.on_frame(&speed(0, 0, 150))),
        0,
        "first sample has no edge"
    );
    assert_eq!(fires(&e.on_frame(&speed(1, 1, 90))), 0);
    assert_eq!(fires(&e.on_frame(&speed(2, 2, 100))), 1, "prev < t <= cur");
    assert_eq!(fires(&e.on_frame(&speed(3, 3, 110))), 0);
    assert_eq!(
        fires(&e.on_frame(&speed(4, 4, 90))),
        0,
        "falling is not rising"
    );

    let mut e = engine_with(speed_cond(SignalTest::Falling(100.0)), RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&speed(0, 0, 150))), 0);
    assert_eq!(fires(&e.on_frame(&speed(1, 1, 100))), 0);
    assert_eq!(fires(&e.on_frame(&speed(2, 2, 99))), 1);

    let mut e = engine_with(speed_cond(SignalTest::Crossing(100.0)), RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&speed(0, 0, 50))), 0);
    assert_eq!(fires(&e.on_frame(&speed(1, 1, 150))), 1);
    assert_eq!(fires(&e.on_frame(&speed(2, 2, 160))), 0);
    assert_eq!(fires(&e.on_frame(&speed(3, 3, 10))), 1);

    let mut e = engine_with(speed_cond(SignalTest::Change), RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&speed(0, 0, 5))), 0);
    assert_eq!(fires(&e.on_frame(&speed(1, 1, 5))), 0);
    assert_eq!(fires(&e.on_frame(&speed(2, 2, 6))), 1);
}

#[test]
fn a_typed_threshold_equals_the_decoded_value_of_its_raw_step() {
    let id = CanId::standard(291).unwrap();
    let fires_at = |conversion: &str, op, value, raw| {
        let message = message_with(conversion);
        let test = SignalTest::Compare(op, value);
        let condition = SignalCondition::new(CH0, id, &message, "Speed", test).unwrap();
        let mut engine = engine_with(Condition::signal(condition), RearmPolicy::Every);
        fires(&engine.on_frame(&speed(0, 0, raw))) == 1
    };
    assert_ne!(3.0 * 0.1, 0.3, "the reason for this rule");
    for raw in 0..=1000_u16 {
        for (conversion, scale, offset) in [("(0.1,0)", 10, 0), ("(0.01,-40)", 100, 40)] {
            let typed: f64 = (f64::from(raw) / f64::from(scale)) - f64::from(offset);
            let typed: f64 = format!("{typed:.2}").parse().unwrap();
            assert!(fires_at(conversion, CompareOp::Eq, typed, raw), "{typed}");
            assert!(fires_at(conversion, CompareOp::Ge, typed, raw), "{typed}");
            assert!(fires_at(conversion, CompareOp::Le, typed, raw), "{typed}");
            assert!(!fires_at(conversion, CompareOp::Ne, typed, raw), "{typed}");
            assert!(!fires_at(conversion, CompareOp::Gt, typed, raw), "{typed}");
            assert!(
                !fires_at(conversion, CompareOp::Eq, typed, raw + 1),
                "{typed}"
            );
        }
    }
    // A threshold between two steps stays there.
    assert!(!fires_at("(0.1,0)", CompareOp::Ge, 0.35, 3));
    assert!(fires_at("(0.1,0)", CompareOp::Ge, 0.35, 4));
}

#[test]
fn signal_condition_rejects_unknown_signal_and_non_finite_threshold() {
    let msg = speed_message();
    let id = CanId::standard(291).unwrap();
    assert!(matches!(
        SignalCondition::new(CH0, id, &msg, "Nope", SignalTest::Change),
        Err(TriggerError::UnknownSignal { .. })
    ));
    assert!(matches!(
        SignalCondition::new(CH0, id, &msg, "Speed", SignalTest::Rising(f64::NAN)),
        Err(TriggerError::InvalidParameter(_))
    ));
}

#[test]
fn bus_error_conditions_are_unsupported() {
    use canexus_core::trigger::BusErrorKind;
    let mut e = TriggerEngine::new(EngineLimits::default());
    let err = e
        .add(TriggerBuilder::new(T1, Condition::BusError(BusErrorKind::BusOff)).build())
        .unwrap_err();
    assert!(matches!(err, TriggerError::Unsupported(msg) if msg.contains("bus error")));
    // Also when nested.
    let nested = Condition::and(vec![
        id_cond(1),
        Condition::BusError(BusErrorKind::ErrorFrame),
    ]);
    assert!(matches!(
        e.add(TriggerBuilder::new(T1, nested).build()),
        Err(TriggerError::Unsupported(_))
    ));
}

#[test]
fn condition_bounds_are_enforced() {
    let limits = EngineLimits {
        max_depth: 3,
        max_nodes: 5,
        ..EngineLimits::default()
    };
    let mut e = TriggerEngine::new(limits);
    let deep = Condition::or(vec![Condition::or(vec![Condition::or(vec![id_cond(1)])])]);
    assert_eq!(
        e.add(TriggerBuilder::new(T1, deep).build()),
        Err(TriggerError::TooDeep)
    );
    let wide = Condition::or((0..6).map(id_cond).collect());
    assert_eq!(
        e.add(TriggerBuilder::new(T1, wide).build()),
        Err(TriggerError::TooManyNodes)
    );
    let ok = Condition::or((0..4).map(id_cond).collect());
    e.add(TriggerBuilder::new(T1, ok).build()).unwrap();
    assert_eq!(
        e.add(TriggerBuilder::new(T1, id_cond(1)).build()),
        Err(TriggerError::DuplicateTrigger(T1))
    );
    assert!(matches!(
        e.add(TriggerBuilder::new(TriggerId(2), Condition::and(vec![])).build()),
        Err(TriggerError::InvalidParameter(_))
    ));
    assert!(matches!(
        e.add(TriggerBuilder::new(TriggerId(2), Condition::count(id_cond(1), 0, ms(1))).build()),
        Err(TriggerError::InvalidParameter(_))
    ));
}

#[test]
fn trigger_count_and_action_bounds_are_enforced() {
    let limits = EngineLimits {
        max_triggers: 1,
        max_actions: 2,
        max_text_bytes: 4,
        ..EngineLimits::default()
    };
    let mut e = TriggerEngine::new(limits);
    let long = TriggerBuilder::new(T1, id_cond(1))
        .action(TriggerAction::notify("too long"))
        .build();
    assert_eq!(e.add(long), Err(TriggerError::ActionLimit));
    let many = (0..3).fold(TriggerBuilder::new(T1, id_cond(1)), |b, i| {
        b.action(TriggerAction::StartLogging {
            target: LoggingTargetId(i),
        })
    });
    assert_eq!(e.add(many.build()), Err(TriggerError::ActionLimit));
    e.add(TriggerBuilder::new(T1, id_cond(1)).build()).unwrap();
    assert_eq!(
        e.add(TriggerBuilder::new(TriggerId(2), id_cond(1)).build()),
        Err(TriggerError::TooManyTriggers)
    );
}

#[test]
fn actions_are_emitted_in_order_and_gated_ones_carry_requirements() {
    let mut e = TriggerEngine::new(EngineLimits::default());
    e.add(
        TriggerBuilder::new(T1, id_cond(1))
            .action(TriggerAction::bookmark("mark"))
            .action(TriggerAction::notify("hello"))
            .action(TriggerAction::StartLogging {
                target: LoggingTargetId(3),
            })
            .action(TriggerAction::StopLogging {
                target: LoggingTargetId(3),
            })
            .action(TriggerAction::start_tx(TxJobRef(9)))
            .action(TriggerAction::StopTx { job: TxJobRef(9) })
            .action(TriggerAction::invoke_script(ScriptId(5)))
            .build(),
    )
    .unwrap();
    let out = e.on_frame(&obs(0, 0, 1, &[]));
    let TriggerOutput::Fired(f) = &out[0] else {
        panic!("expected firing");
    };
    assert_eq!(f.actions.len(), 7);
    let gates: Vec<_> = f
        .actions
        .iter()
        .map(|a| a.required_authorization())
        .collect();
    assert_eq!(
        gates,
        [
            None,
            None,
            None,
            None,
            Some(RequiredAuthorization::TxStart),
            None,
            Some(RequiredAuthorization::ScriptInvocation)
        ]
    );
    assert_eq!(f.event, Some(obs(0, 0, 1, &[]).id));
}

#[test]
fn forged_authorization_requirement_is_rejected() {
    let mut e = TriggerEngine::new(EngineLimits::default());
    let forged = TriggerAction::StartTx {
        job: TxJobRef(1),
        requires: RequiredAuthorization::ScriptInvocation,
    };
    assert_eq!(
        e.add(TriggerBuilder::new(T1, id_cond(1)).action(forged).build()),
        Err(TriggerError::ActionAuthorizationMismatch)
    );
}

#[test]
fn evaluation_order_is_insertion_order_and_disabled_triggers_are_skipped() {
    let mut e = TriggerEngine::new(EngineLimits::default());
    for id in [5, 2, 9] {
        e.add(TriggerBuilder::new(TriggerId(id), id_cond(1)).build())
            .unwrap();
    }
    let order = |out: Vec<TriggerOutput>| -> Vec<u32> {
        out.into_iter()
            .filter_map(|o| match o {
                TriggerOutput::Fired(f) => Some(f.trigger.0),
                _ => None,
            })
            .collect()
    };
    assert_eq!(order(e.on_frame(&obs(0, 0, 1, &[]))), [5, 2, 9]);
    e.set_enabled(TriggerId(2), false).unwrap();
    assert_eq!(order(e.on_frame(&obs(1, 1, 1, &[]))), [5, 9]);
    assert_eq!(
        e.set_enabled(TriggerId(77), true),
        Err(TriggerError::UnknownTrigger(TriggerId(77)))
    );
}

fn foreign(mut o: Observed<CanFrame>, domain: u64) -> Observed<CanFrame> {
    o.timestamp = EventTimestamp {
        domain: ClockDomainId::new(domain),
        ..o.timestamp
    };
    o
}

#[test]
fn foreign_clock_frames_are_skipped_and_never_move_time_or_epoch() {
    let mut e = engine_with(
        Condition::and(vec![id_cond(1), Condition::after_start(ms(100))]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 0);
    // A foreign frame far in the future must not satisfy after_start.
    assert_eq!(fires(&e.on_frame(&foreign(obs(1, 10_000, 1, &[]), 2))), 0);
    assert_eq!(e.stats().foreign_clock_frames, 1);
    assert_eq!(e.trigger_stats(T1).unwrap().evaluations, 1);
    assert_eq!(fires(&e.on_frame(&obs(2, 100, 1, &[]))), 1);
}

#[test]
fn compare_is_invalidated_by_decode_errors_and_recovery_has_no_edge() {
    let mut e = engine_with(
        speed_cond(SignalTest::Compare(CompareOp::Gt, 100.0)),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&speed(0, 0, 120))), 1);
    // Truncated payload: Speed (16 bit) cannot be decoded.
    assert_eq!(fires(&e.on_frame(&obs(1, 1, 291, &[0x01]))), 0);
    assert_eq!(e.trigger_stats(T1).unwrap().signal_decode_errors, 1);
    // The level was invalidated, so a valid high sample is a new edge.
    assert_eq!(fires(&e.on_frame(&speed(2, 2, 130))), 1);

    let mut e = engine_with(speed_cond(SignalTest::Rising(100.0)), RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&speed(0, 0, 50))), 0);
    assert_eq!(fires(&e.on_frame(&obs(1, 1, 291, &[0x01]))), 0);
    assert_eq!(
        fires(&e.on_frame(&speed(2, 2, 150))),
        0,
        "first valid sample after an error forms no edge"
    );
    assert_eq!(fires(&e.on_frame(&speed(3, 3, 50))), 0);
    assert_eq!(fires(&e.on_frame(&speed(4, 4, 150))), 1);
}

fn mux_message() -> DbcMessage {
    let text = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\nBO_ 292 Mux: 4 ECU\n SG_ Mode M : 0|8@1+ (1,0) [0|255] \"\" ECU\n SG_ Val m1 : 8|16@1+ (1,0) [0|1000] \"\" ECU\n";
    let source = import_dbc(DbcSourceId::new(3), true, text).unwrap().source;
    let catalog = DbcCatalog::new(
        DbcChannel {
            source: SourceId::new(1),
            channel: CH0,
        },
        vec![source],
    )
    .unwrap();
    let probe = obs(0, 0, 292, &[0; 4]);
    catalog
        .default_interpretation(&probe)
        .unwrap()
        .definition
        .clone()
}

#[test]
fn multiplexed_out_signal_is_invalidated_so_reactivation_has_no_spurious_edge() {
    let cond = Condition::signal(
        SignalCondition::new(
            CH0,
            CanId::standard(292).unwrap(),
            &mux_message(),
            "Val",
            SignalTest::Rising(100.0),
        )
        .unwrap(),
    );
    let mut e = engine_with(cond, RearmPolicy::Every);
    let m = |seq, mode: u8, val: u16| {
        let v = val.to_le_bytes();
        obs(seq, seq, 292, &[mode, v[0], v[1], 0])
    };
    assert_eq!(fires(&e.on_frame(&m(0, 1, 50))), 0);
    assert_eq!(fires(&e.on_frame(&m(1, 2, 999))), 0, "Val inactive");
    assert_eq!(
        fires(&e.on_frame(&m(2, 1, 150))),
        0,
        "reactivation must not compare against the stale 50"
    );
    assert_eq!(fires(&e.on_frame(&m(3, 1, 60))), 0);
    assert_eq!(fires(&e.on_frame(&m(4, 1, 150))), 1);
}

#[test]
fn shared_message_is_decoded_for_multiple_conditions() {
    let msg = std::sync::Arc::new(speed_message());
    let mk = |t| {
        Condition::signal(
            SignalCondition::new_shared(
                CH0,
                CanId::standard(291).unwrap(),
                msg.clone(),
                "Speed",
                t,
            )
            .unwrap(),
        )
    };
    let mut e = engine_with(
        Condition::or(vec![
            mk(SignalTest::Compare(CompareOp::Gt, 100.0)),
            mk(SignalTest::Change),
        ]),
        RearmPolicy::Every,
    );
    assert_eq!(fires(&e.on_frame(&speed(0, 0, 120))), 1);
    assert_eq!(fires(&e.on_frame(&speed(1, 1, 90))), 1, "change pulse");
}

#[test]
fn within_expires_and_refires_after_expiry() {
    let mut e = engine_with(Condition::within(id_cond(1), ms(10)), RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&obs(0, 0, 1, &[]))), 1);
    assert_eq!(
        fires(&e.on_frame(&obs(1, 5, 1, &[]))),
        0,
        "refresh, still high"
    );
    assert_eq!(fires(&e.on_time(ms(14))), 0);
    assert_eq!(fires(&e.on_time(ms(16))), 0, "expired: level falls");
    assert_eq!(fires(&e.on_frame(&obs(2, 40, 1, &[]))), 1, "re-fires");
}

#[test]
fn count_window_uses_clamped_time_after_regression() {
    let mut e = engine_with(Condition::count(id_cond(1), 2, ms(10)), RearmPolicy::Every);
    assert_eq!(fires(&e.on_frame(&obs(0, 20, 1, &[]))), 0);
    // Timestamp goes back to 5; clamped to 20, so both hits share the window.
    assert_eq!(fires(&e.on_frame(&obs(1, 5, 1, &[]))), 1);
    assert_eq!(e.stats().time_regressions, 1);
}

#[test]
fn depth_limit_is_clamped_to_the_hard_ceiling() {
    let limits = EngineLimits {
        max_depth: usize::MAX,
        max_nodes: usize::MAX,
        ..EngineLimits::default()
    };
    let mut e = TriggerEngine::new(limits);
    let mut c = id_cond(1);
    for _ in 0..canexus_core::trigger::MAX_DEPTH_CEILING {
        c = Condition::or(vec![c]);
    }
    assert_eq!(
        e.add(TriggerBuilder::new(T1, c).build()),
        Err(TriggerError::TooDeep)
    );
}
