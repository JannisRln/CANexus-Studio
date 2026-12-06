//! DEV-012: TX sequence engine (REQ-TX-001, REQ-TX-004) on virtual targets.

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{
        import::{import_dbc, DbcMessage},
        DbcCatalog, DbcChannel, DbcSourceId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{
        sequence::{
            SequenceDefinition, SequenceError, SequenceEventKind, SequenceFailure, SequenceLimits,
            SequenceRunner, SequenceStatus, SequenceStep, SequenceTimeout,
        },
        TargetKind, TxAuthorization, TxConfig, TxDenial, TxScheduler,
    },
    trigger::{
        CompareOp, Condition, FrameCondition, IdMatch, SignalCondition, SignalTest, TriggerError,
    },
    virtual_can::{VirtualCanAdapter, VirtualCanFixture},
    SourceId,
};

const CH: ChannelId = ChannelId::new(1);

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn frame(id: u16, data: &[u8]) -> CanFrame {
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        u8::try_from(data.len()).unwrap(),
        data,
    )
    .unwrap()
}

fn rx(seq: u64, at_ms: u64, id: u16, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: seq,
        },
        channel: CH,
        timestamp: EventTimestamp::new(
            at_ms,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: frame(id, data),
    }
}

fn send(id: u16) -> SequenceStep {
    SequenceStep::Send {
        channel: CH,
        frame: frame(id, &[1]),
    }
}

fn id_cond(id: u16) -> Condition {
    Condition::frame(FrameCondition::any().with_id(IdMatch::exact(CanId::standard(id).unwrap())))
}

fn wait_for(id: u16, timeout_ms: u64, on_timeout: SequenceTimeout) -> SequenceStep {
    SequenceStep::WaitFor {
        condition: id_cond(id),
        timeout: ms(timeout_ms),
        on_timeout,
    }
}

fn def(steps: Vec<SequenceStep>) -> SequenceDefinition {
    SequenceDefinition::new(steps, &SequenceLimits::default()).unwrap()
}

struct Rig {
    sched: TxScheduler,
    auth: TxAuthorization,
    run: SequenceRunner,
}

fn rig(steps: Vec<SequenceStep>) -> Rig {
    let mut sched = TxScheduler::new(TxConfig::default()).unwrap();
    sched.register_channel(CH, TargetKind::Virtual).unwrap();
    Rig {
        sched,
        auth: TxAuthorization::new([CH]),
        run: SequenceRunner::new(def(steps), SequenceLimits::default()).unwrap(),
    }
}

impl Rig {
    fn start(&mut self, at: u64) {
        assert!(self.run.start(ms(at), &mut self.sched, &self.auth));
    }
    fn time(&mut self, at: u64) {
        self.run.on_time(ms(at), &mut self.sched, &self.auth);
    }
    fn frame(&mut self, o: &Observed<CanFrame>, at: u64) {
        self.run.on_frame(o, ms(at), &mut self.sched, &self.auth);
    }
    fn sent_ids(&mut self, at: u64) -> Vec<u32> {
        self.sched
            .poll(ms(at))
            .unwrap()
            .iter()
            .map(|r| r.frame.id().raw())
            .collect()
    }
}

#[test]
fn send_wait_send_completes_on_timer() {
    let mut r = rig(vec![send(1), SequenceStep::Wait(ms(10)), send(2)]);
    assert_eq!(*r.run.status(), SequenceStatus::Idle);
    r.start(0);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    r.time(9);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    r.time(10);
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(10), vec![1, 2]);
    let kinds: Vec<_> = r
        .run
        .drain_events(100)
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(matches!(kinds[0], SequenceEventKind::Started));
    assert!(matches!(kinds.last(), Some(SequenceEventKind::Completed)));
    assert!(kinds
        .iter()
        .any(|k| matches!(k, SequenceEventKind::WaitElapsed { step: 1 })));
}

#[test]
fn start_is_single_shot_and_idle_runner_ignores_time() {
    let mut r = rig(vec![send(1), SequenceStep::Stop]);
    r.time(5);
    assert_eq!(*r.run.status(), SequenceStatus::Idle);
    assert_eq!(r.sent_ids(5), Vec::<u32>::new());
    r.start(5);
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert!(!r.run.start(ms(6), &mut r.sched, &r.auth));
}

#[test]
fn wait_for_frame_ignores_other_and_stale_frames() {
    let mut r = rig(vec![
        send(1),
        wait_for(0x7e8, 50, SequenceTimeout::Fail),
        send(2),
    ]);
    r.time(0);
    r.start(10);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    r.frame(&rx(0, 12, 0x100, &[0]), 12);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    // Stamped before the wait began: never matches.
    r.frame(&rx(1, 5, 0x7e8, &[0]), 13);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    r.frame(&rx(2, 20, 0x7e8, &[0]), 20);
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(20), vec![1, 2]);
}

#[test]
fn timeout_fail_reports_failure_and_event() {
    let mut r = rig(vec![wait_for(0x7e8, 20, SequenceTimeout::Fail), send(2)]);
    r.start(0);
    r.time(19);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 0 });
    r.time(20);
    assert_eq!(
        *r.run.status(),
        SequenceStatus::Failed(SequenceFailure::Timeout { step: 0 })
    );
    assert_eq!(r.sent_ids(20), Vec::<u32>::new());
    let events = r.run.drain_events(100);
    assert!(events.iter().any(|e| matches!(
        e.kind,
        SequenceEventKind::TimedOut {
            step: 0,
            action: SequenceTimeout::Fail
        }
    )));
    assert!(matches!(
        events.last().unwrap().kind,
        SequenceEventKind::Failed(_)
    ));
}

#[test]
fn timeout_wins_over_frame_in_the_same_call() {
    let mut r = rig(vec![wait_for(0x7e8, 20, SequenceTimeout::Fail)]);
    r.start(0);
    r.frame(&rx(0, 20, 0x7e8, &[0]), 20);
    assert!(matches!(r.run.status(), SequenceStatus::Failed(_)));
}

#[test]
fn timeout_continue_goes_to_next_step() {
    let mut r = rig(vec![
        wait_for(0x7e8, 20, SequenceTimeout::Continue),
        send(2),
    ]);
    r.start(0);
    r.time(20);
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(20), vec![2]);
}

#[test]
fn timeout_goto_retries_then_fails() {
    // Step 0 sends the request, step 1 waits; two retries, then error branch.
    // The host polls the scheduler between ticks (failure withdraws queued sends).
    let mut r = rig(vec![
        send(1),
        wait_for(
            0x7e8,
            10,
            SequenceTimeout::Goto {
                target: 0,
                max_retries: 2,
            },
        ),
    ]);
    let mut sent = Vec::new();
    r.start(0);
    sent.extend(r.sent_ids(0));
    r.time(10);
    sent.extend(r.sent_ids(10));
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    r.time(20);
    sent.extend(r.sent_ids(20));
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    r.time(30);
    assert_eq!(
        *r.run.status(),
        SequenceStatus::Failed(SequenceFailure::Timeout { step: 1 })
    );
    assert_eq!(sent, vec![1, 1, 1]);
}

#[test]
fn timeout_goto_can_succeed_on_retry() {
    let mut r = rig(vec![
        send(1),
        wait_for(
            0x7e8,
            10,
            SequenceTimeout::Goto {
                target: 0,
                max_retries: 3,
            },
        ),
    ]);
    r.start(0);
    r.time(10);
    r.frame(&rx(0, 12, 0x7e8, &[0]), 12);
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(12), vec![1, 1]);
}

#[test]
fn signal_condition_wait() {
    let text = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\nBO_ 291 Engine: 8 ECU\n SG_ Speed : 0|16@1+ (1,0) [0|1000] \"km/h\" ECU\n";
    let source = import_dbc(DbcSourceId::new(1), true, text).unwrap().source;
    let catalog = DbcCatalog::new(
        DbcChannel {
            source: SourceId::new(1),
            channel: CH,
        },
        vec![source],
    )
    .unwrap();
    let message: DbcMessage = catalog
        .default_interpretation(&rx(0, 0, 291, &[0; 8]))
        .unwrap()
        .definition
        .clone();
    let cond = Condition::signal(
        SignalCondition::new(
            CH,
            CanId::standard(291).unwrap(),
            &message,
            "Speed",
            SignalTest::Compare(CompareOp::Ge, 100.0),
        )
        .unwrap(),
    );
    let mut r = rig(vec![
        SequenceStep::WaitFor {
            condition: cond,
            timeout: ms(100),
            on_timeout: SequenceTimeout::Fail,
        },
        send(2),
    ]);
    r.start(0);
    let speed = |seq, at, v: u16| {
        let b = v.to_le_bytes();
        rx(seq, at, 291, &[b[0], b[1], 0, 0, 0, 0, 0, 0])
    };
    r.frame(&speed(0, 10, 50), 10);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 0 });
    r.frame(&speed(1, 20, 120), 20);
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(20), vec![2]);
}

#[test]
fn goto_loop_is_counted() {
    // Sends 3 times: the initial pass plus two jumps.
    let mut r = rig(vec![
        send(1),
        SequenceStep::Wait(ms(5)),
        SequenceStep::Goto {
            target: 0,
            max_iterations: 2,
        },
        send(9),
    ]);
    r.start(0);
    for t in [5, 10, 15] {
        r.time(t);
    }
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(15), vec![1, 1, 1, 9]);
}

#[test]
fn nested_loops_rearm_inner_counter() {
    // Outer runs twice (1 jump), inner twice per pass (1 jump): 4 sends of 1.
    let mut r = rig(vec![
        send(1),
        SequenceStep::Wait(ms(1)),
        SequenceStep::Goto {
            target: 0,
            max_iterations: 1,
        },
        SequenceStep::Goto {
            target: 0,
            max_iterations: 1,
        },
    ]);
    for t in 0..20 {
        if t == 0 {
            r.start(0);
        } else {
            r.time(t);
        }
    }
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(20), vec![1, 1, 1, 1]);
}

#[test]
fn cancel_mid_wait_is_immediate_idempotent_and_stops_queued_send() {
    let mut r = rig(vec![send(1), SequenceStep::Wait(ms(100)), send(2)]);
    r.start(0);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 1 });
    r.run.cancel(ms(10), &mut r.sched);
    assert_eq!(*r.run.status(), SequenceStatus::Cancelled);
    r.run.cancel(ms(11), &mut r.sched);
    r.time(200);
    r.frame(&rx(0, 200, 1, &[0]), 200);
    assert_eq!(*r.run.status(), SequenceStatus::Cancelled);
    // The not yet polled send was withdrawn and step 2 never ran.
    assert_eq!(r.sent_ids(200), Vec::<u32>::new());
    let cancelled = r
        .run
        .drain_events(100)
        .into_iter()
        .filter(|e| matches!(e.kind, SequenceEventKind::Cancelled))
        .count();
    assert_eq!(cancelled, 1);
}

#[test]
fn unauthorized_send_fails_sequence_visibly() {
    let mut r = rig(vec![send(1), send(2)]);
    r.auth = TxAuthorization::new([]);
    r.start(0);
    assert_eq!(
        *r.run.status(),
        SequenceStatus::Failed(SequenceFailure::Unauthorized {
            step: 0,
            denial: TxDenial::ChannelNotAuthorized(CH)
        })
    );
    assert_eq!(r.sent_ids(0), Vec::<u32>::new());
    assert!(r
        .run
        .drain_events(10)
        .iter()
        .any(|e| matches!(e.kind, SequenceEventKind::Failed(_))));
}

#[test]
fn physical_channel_needs_confirmation_and_unknown_channel_is_denied() {
    let mut r = rig(vec![send(1)]);
    let phys = ChannelId::new(7);
    r.sched
        .register_channel(phys, TargetKind::Physical)
        .unwrap();
    r.run = SequenceRunner::new(
        def(vec![SequenceStep::Send {
            channel: phys,
            frame: frame(1, &[1]),
        }]),
        SequenceLimits::default(),
    )
    .unwrap();
    r.auth = TxAuthorization::new([phys]);
    r.start(0);
    assert_eq!(
        *r.run.status(),
        SequenceStatus::Failed(SequenceFailure::Unauthorized {
            step: 0,
            denial: TxDenial::PhysicalNotConfirmed(phys)
        })
    );

    let mut r = rig(vec![SequenceStep::Send {
        channel: ChannelId::new(9),
        frame: frame(1, &[1]),
    }]);
    r.auth = TxAuthorization::new([ChannelId::new(9)]);
    r.start(0);
    assert!(matches!(
        r.run.status(),
        SequenceStatus::Failed(SequenceFailure::Unauthorized {
            denial: TxDenial::UnknownChannel(_),
            ..
        })
    ));
}

#[test]
fn validation_errors_are_typed() {
    let l = SequenceLimits::default();
    let v = |steps| SequenceDefinition::new(steps, &l).unwrap_err();
    assert_eq!(v(vec![]), SequenceError::Empty);
    assert_eq!(
        v(vec![SequenceStep::Stop; 257]),
        SequenceError::TooManySteps { len: 257, max: 256 }
    );
    assert_eq!(
        v(vec![SequenceStep::Goto {
            target: 5,
            max_iterations: 1
        }]),
        SequenceError::TargetOutOfRange { step: 0, target: 5 }
    );
    assert_eq!(
        v(vec![SequenceStep::Wait(Duration::ZERO)]),
        SequenceError::ZeroDuration { step: 0 }
    );
    assert_eq!(
        v(vec![wait_for(1, 0, SequenceTimeout::Fail)]),
        SequenceError::ZeroDuration { step: 0 }
    );
    assert_eq!(
        v(vec![
            send(1),
            SequenceStep::Goto {
                target: 0,
                max_iterations: 0
            }
        ]),
        SequenceError::BadIterations { step: 1 }
    );
    assert_eq!(
        v(vec![
            send(1),
            SequenceStep::Goto {
                target: 0,
                max_iterations: 10_001
            }
        ]),
        SequenceError::BadIterations { step: 1 }
    );
    // Unconditional spin: loop body without any wait.
    assert_eq!(
        v(vec![
            send(1),
            SequenceStep::Goto {
                target: 0,
                max_iterations: 5
            }
        ]),
        SequenceError::LoopWithoutWait { step: 1 }
    );
    assert_eq!(
        v(vec![SequenceStep::Goto {
            target: 0,
            max_iterations: 5
        }]),
        SequenceError::LoopWithoutWait { step: 0 }
    );
    assert_eq!(
        v(vec![SequenceStep::WaitFor {
            condition: Condition::after_start(ms(1)),
            timeout: ms(1),
            on_timeout: SequenceTimeout::Fail
        }]),
        SequenceError::TimeConditionNotAllowed { step: 0 }
    );
    assert_eq!(
        v(vec![wait_for(
            1,
            1,
            SequenceTimeout::Goto {
                target: 3,
                max_retries: 1
            }
        )]),
        SequenceError::TargetOutOfRange { step: 0, target: 3 }
    );
    assert!(matches!(
        v(vec![SequenceStep::WaitFor {
            condition: Condition::count(id_cond(1), 0, ms(1)),
            timeout: ms(1),
            on_timeout: SequenceTimeout::Fail
        }]),
        SequenceError::Condition {
            step: 0,
            error: TriggerError::InvalidParameter(_)
        }
    ));
}

#[test]
fn work_per_call_is_bounded_and_resumes() {
    let limits = SequenceLimits {
        max_steps_per_call: 3,
        ..SequenceLimits::default()
    };
    let steps: Vec<_> = (1..=8).map(send).collect();
    let mut r = rig(vec![send(1)]);
    r.run = SequenceRunner::new(SequenceDefinition::new(steps, &limits).unwrap(), limits).unwrap();
    r.start(0);
    assert_eq!(*r.run.status(), SequenceStatus::Running { step: 3 });
    r.time(0);
    assert_eq!(*r.run.status(), SequenceStatus::Running { step: 6 });
    r.time(0);
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(0), (1..=8).collect::<Vec<u32>>());
}

#[test]
fn event_queue_is_bounded_and_gaps_are_visible() {
    let limits = SequenceLimits {
        max_events: 3,
        ..SequenceLimits::default()
    };
    let steps: Vec<_> = (1..=6).map(send).collect();
    let mut r = rig(vec![send(1)]);
    r.run = SequenceRunner::new(SequenceDefinition::new(steps, &limits).unwrap(), limits).unwrap();
    r.start(0);
    assert!(r.run.events_dropped() > 0);
    let events = r.run.drain_events(100);
    assert_eq!(events.len(), 3);
    // Newest ordinary events were dropped; the terminal event evicts the oldest.
    assert_eq!(events[0].seq, 1);
    assert_eq!(events[2].seq, 7);
    assert!(matches!(events[2].kind, SequenceEventKind::Completed));
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
}

#[test]
fn request_then_response_over_virtual_adapter() {
    let mut r = rig(vec![
        send(0x7e0),
        wait_for(0x7e8, 50, SequenceTimeout::Fail),
        send(0x7e1),
    ]);
    let fixtures = [
        // Unrelated traffic, then the response at 5 ms.
        VirtualCanFixture {
            at_tick: 2_000_000,
            channel: CH,
            direction: EventDirection::Rx,
            frame: frame(0x100, &[0]),
        },
        VirtualCanFixture {
            at_tick: 5_000_000,
            channel: CH,
            direction: EventDirection::Rx,
            frame: frame(0x7e8, &[0x50]),
        },
    ];
    let mut adapter = VirtualCanAdapter::new(
        SourceId::new(2),
        ClockDomainId::new(1),
        TimestampResolution::new(1, 1).unwrap(),
        &fixtures,
    )
    .unwrap();
    adapter.start().unwrap();
    r.start(0);
    let first = r.sched.poll(Duration::ZERO).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].frame.id().raw(), 0x7e0);
    adapter.advance_to(10_000_000).unwrap();
    while let Some(event) = adapter.next_due().unwrap() {
        let now = Duration::from_nanos(event.timestamp.ticks);
        r.frame(&event, now.as_millis().try_into().unwrap());
    }
    assert_eq!(*r.run.status(), SequenceStatus::Completed);
    assert_eq!(r.sent_ids(5), vec![0x7e1]);
}

#[test]
fn spin_cycle_bypassing_the_wait_is_rejected() {
    let l = SequenceLimits::default();
    let g = |target| SequenceStep::Goto {
        target,
        max_iterations: 10_000,
    };
    // 0 -> 2 skips the wait; 3 -> 0 closes a loop with no wait on that path.
    let steps = vec![g(2), SequenceStep::Wait(ms(10)), send(1), g(0)];
    assert_eq!(
        SequenceDefinition::new(steps, &l).unwrap_err(),
        SequenceError::LoopWithoutWait { step: 3 }
    );
    // Reached via a timeout edge: the wait at 0 is left through Goto(2), and
    // the cycle 2 -> 3 -> 2 holds no wait.
    let steps = vec![
        wait_for(
            1,
            5,
            SequenceTimeout::Goto {
                target: 2,
                max_retries: 3,
            },
        ),
        SequenceStep::Wait(ms(1)),
        send(1),
        g(2),
    ];
    assert!(matches!(
        SequenceDefinition::new(steps, &l),
        Err(SequenceError::LoopWithoutWait { .. })
    ));
    // A loop that always passes a wait stays valid, including timeout retries.
    let ok = vec![
        send(1),
        SequenceStep::Wait(ms(1)),
        g(0),
        wait_for(
            1,
            5,
            SequenceTimeout::Goto {
                target: 0,
                max_retries: 3,
            },
        ),
    ];
    assert!(SequenceDefinition::new(ok, &l).is_ok());
}

#[test]
fn terminal_event_survives_full_queue() {
    let limits = SequenceLimits {
        max_events: 2,
        ..SequenceLimits::default()
    };
    let mut r = rig(vec![send(1)]);
    r.run = SequenceRunner::new(
        SequenceDefinition::new(
            vec![send(1), send(2), SequenceStep::Wait(ms(5)), send(3)],
            &limits,
        )
        .unwrap(),
        limits,
    )
    .unwrap();
    r.start(0);
    r.run.cancel(ms(1), &mut r.sched);
    let events = r.run.drain_events(10);
    assert!(matches!(
        events.last().unwrap().kind,
        SequenceEventKind::Cancelled
    ));
    assert!(r.run.events_dropped() > 0);
}

#[test]
fn frame_without_elapsed_time_is_ignored_during_wait() {
    let mut r = rig(vec![wait_for(0x7e8, 50, SequenceTimeout::Fail)]);
    r.start(0);
    let mut o = rx(0, 10, 0x7e8, &[0]);
    o.timestamp.ticks = u64::MAX;
    o.timestamp.resolution = TimestampResolution::new(u32::MAX.into(), 1).unwrap();
    assert!(o.timestamp.elapsed_ns().is_none());
    r.frame(&o, 10);
    assert_eq!(*r.run.status(), SequenceStatus::Waiting { step: 0 });
}
