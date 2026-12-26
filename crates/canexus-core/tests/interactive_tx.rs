//! Deterministic interactive transmission regression fixtures.

use std::time::{Duration, Instant};

use canexus_core::{
    app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{import::parse_dbc_source, DbcSourceId},
    event::ChannelId,
    ingest::{BatchBudget, IngestConfig},
    session::{
        provider::{CaptureProviders, ProviderId},
        FlushClock, Generation, SessionConfig,
    },
    time::TimestampOrigin,
    transmit::{
        interactive::{
            GeneratorId, GroupId, InteractiveAction, InteractiveError, InteractiveOutcome,
            InteractiveRequest, InteractiveRuntime, MessageId, MessageKey, MessagePlan,
            MessageState, StartMessage,
        },
        scheduler::FrameUpdateError,
        DisposeReason, TargetKind, TxAuthorization, TxConfig, TxError, TxJobSpec, TxScheduler,
    },
    SourceId,
};

const CHANNEL: ChannelId = ChannelId::new(0);

fn at(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn frame(value: u8) -> CanFrame {
    CanFrame::new(
        CanId::standard(0x123).unwrap(),
        CanFrameFlags::CLASSIC,
        1,
        &[value],
    )
    .unwrap()
}

fn setup(config: TxConfig) -> (TxScheduler, TxAuthorization) {
    let mut scheduler = TxScheduler::new(config).unwrap();
    scheduler
        .register_channel(CHANNEL, TargetKind::Virtual)
        .unwrap();
    (scheduler, TxAuthorization::new([CHANNEL]))
}

fn cyclic(frame: CanFrame, repetitions: Option<u32>) -> TxJobSpec {
    TxJobSpec::Cyclic {
        channel: CHANNEL,
        frame,
        initial_delay: at(5),
        period: at(10),
        repetitions,
    }
}

#[test]
fn literal_updates_keep_phase_count_identity_and_issued_frame() {
    let (mut scheduler, auth) = setup(TxConfig::default());
    let job = scheduler
        .start(cyclic(frame(1), Some(3)), &auth, at(0))
        .unwrap();
    let first = scheduler.poll(at(5)).unwrap()[0];
    assert!(scheduler.update_frame(job, frame(2), at(8)).unwrap());
    assert!(!scheduler.update_frame(job, frame(2), at(9)).unwrap());
    assert_eq!(first.frame, frame(1));
    scheduler.validate_dispatch(&first, &auth).unwrap();
    assert!(scheduler.poll(at(14)).unwrap().is_empty());
    let second = scheduler.poll(at(15)).unwrap()[0];
    assert_eq!(second.job, job);
    assert_eq!(second.frame, frame(2));
    assert_eq!(second.scheduled, at(15));
    let third = scheduler.poll(at(25)).unwrap()[0];
    assert_eq!(third.job, job);
    assert_eq!(third.frame, frame(2));
    assert!(scheduler.active_jobs().is_empty());
    assert!(scheduler.withdraw_job(job));
    assert!(!scheduler.is_request_pending(third.request));
}

#[test]
fn fd_change_mode_is_idle_and_coalesces_until_poll() {
    let (mut scheduler, auth) = setup(TxConfig::default());
    let fd = |value| {
        CanFrame::new(
            CanId::extended(0x12345).unwrap(),
            CanFrameFlags {
                bit_rate_switch: true,
                ..CanFrameFlags::FD
            },
            9,
            &[value; 12],
        )
        .unwrap()
    };
    let job = scheduler
        .start_on_change(CHANNEL, fd(0), &auth, at(0))
        .unwrap();
    assert!(scheduler.is_on_change(job));
    assert_eq!(scheduler.next_due(), None);
    assert!(scheduler.poll(at(5)).unwrap().is_empty());
    assert!(!scheduler.update_frame(job, fd(0), at(6)).unwrap());
    assert!(scheduler.update_frame(job, fd(1), at(7)).unwrap());
    assert!(scheduler.update_frame(job, fd(2), at(8)).unwrap());
    assert_eq!(scheduler.next_due(), Some(at(7)));
    assert_eq!(
        scheduler.update_frame(job, frame(3), at(8)),
        Err(FrameUpdateError::IncompatibleFrame)
    );
    let requests = scheduler.poll(at(9)).unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].job, job);
    assert_eq!(requests[0].frame, fd(2));
    assert_eq!(requests[0].scheduled, at(7));
    assert_eq!(scheduler.stats().late, 1);
    assert_eq!(scheduler.stats().max_late_ns, 2_000_000);
    assert_eq!(scheduler.next_due(), None);
    assert!(scheduler.poll(at(100)).unwrap().is_empty());
    scheduler.stop_all();
    assert_eq!(
        scheduler.update_frame(job, fd(3), at(101)),
        Err(FrameUpdateError::UnknownJob(job))
    );
}

#[test]
fn competing_jobs_preserve_order_under_backpressure_and_stop() {
    let (mut scheduler, auth) = setup(TxConfig {
        max_jobs: 2,
        max_batch: 1,
        max_pending: 1,
        ..TxConfig::default()
    });
    let first = scheduler
        .start_on_change(CHANNEL, frame(0), &auth, at(0))
        .unwrap();
    let second = scheduler
        .start_on_change(CHANNEL, frame(0), &auth, at(0))
        .unwrap();
    assert_eq!(
        scheduler.start_on_change(CHANNEL, frame(0), &auth, at(0)),
        Err(TxError::TooManyJobs)
    );
    scheduler.update_frame(second, frame(2), at(1)).unwrap();
    scheduler.update_frame(first, frame(1), at(1)).unwrap();
    let mut batch = Vec::with_capacity(1);
    scheduler.poll_into(at(1), &mut batch).unwrap();
    assert_eq!(batch[0].job, first);
    let request = batch[0].request;
    scheduler.poll_into(at(2), &mut batch).unwrap();
    assert!(batch.is_empty());
    assert_eq!(scheduler.stats().backpressure_polls, 1);
    scheduler
        .confirm(request, at(2), TimestampOrigin::Synthetic)
        .unwrap();
    scheduler.poll_into(at(2), &mut batch).unwrap();
    assert_eq!(batch[0].job, second);
    let pending = batch[0];
    scheduler.dispose(DisposeReason::ProjectClosed);
    assert!(!scheduler.is_request_pending(pending.request));
    assert!(scheduler.validate_dispatch(&pending, &auth).is_err());
    assert_eq!(
        scheduler.start_on_change(CHANNEL, frame(0), &auth, at(3)),
        Err(TxError::Disposed)
    );
}

#[test]
fn dbc_active_set_update_is_atomic_even_after_missed_slots() {
    let (mut scheduler, auth) = setup(TxConfig {
        max_catch_up: 0,
        ..TxConfig::default()
    });
    let id = CanId::standard(123).unwrap();
    let dbc = "BO_ 123 Mux: 2 ECU\n SG_ Mode M : 0|8@1+ (1,0) [0|255] \"\" ECU\n SG_ A m1 : 8|8@1+ (1,0) [0|255] \"\" ECU\n SG_ B m2 : 8|8@1+ (1,0) [0|255] \"\" ECU\n";
    let source = parse_dbc_source(DbcSourceId::new(1), true, dbc).unwrap();
    let job = scheduler
        .start(
            TxJobSpec::SignalDriven {
                channel: CHANNEL,
                id,
                flags: CanFrameFlags::CLASSIC,
                message: source.message(id).unwrap().clone(),
                values: vec![("Mode".into(), 1.0), ("A".into(), 10.0)],
                initial_delay: at(0),
                period: at(10),
                repetitions: Some(5),
            },
            &auth,
            at(0),
        )
        .unwrap();
    assert_eq!(scheduler.poll(at(0)).unwrap()[0].frame.data(), &[1, 10]);
    assert_eq!(scheduler.poll(at(30)).unwrap()[0].frame.data(), &[1, 10]);
    assert_eq!(scheduler.stats().missed_slots, 2);
    assert!(scheduler
        .replace_signals(job, vec![("Mode".into(), 2.0), ("B".into(), 999.0)])
        .is_err());
    scheduler
        .replace_signals(job, vec![("Mode".into(), 2.0), ("B".into(), 42.0)])
        .unwrap();
    assert!(scheduler
        .replace_signals(job, vec![("Mode".into(), 1.0), ("A".into(), 999.0)])
        .is_err());
    assert!(scheduler.poll(at(39)).unwrap().is_empty());
    let last = scheduler.poll(at(40)).unwrap();
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].job, job);
    assert_eq!(last[0].frame.data(), &[2, 42]);
    assert!(scheduler.active_jobs().is_empty());
}

#[test]
fn on_change_admission_does_not_inherit_physical_authority() {
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(CHANNEL, TargetKind::Physical)
        .unwrap();
    assert!(scheduler
        .start_on_change(CHANNEL, frame(0), &TxAuthorization::new([CHANNEL]), at(0))
        .is_err());
    assert!(scheduler
        .start_on_change(CHANNEL, frame(0), &TxAuthorization::new([]), at(0))
        .is_err());
    assert!(scheduler.poll(at(10)).unwrap().is_empty());
}

fn generation() -> Generation {
    let mut host = AppService::new(
        CaptureProviders::new(false),
        SessionConfig {
            ingest: IngestConfig::new(1, 4, 2).unwrap(),
            flush_after: at(10),
            stop_grace: Duration::ZERO,
            clock: FlushClock::Manual,
        },
        BatchBudget::new(64 * 1024),
    );
    let project = host.open_project(&[SourceId::new(1)]).unwrap();
    let client = host
        .connect(
            project,
            Origin::Gui,
            Instant::now() + Duration::from_secs(60),
        )
        .unwrap();
    host.grant(
        client,
        Scope::Project(project),
        Permission::StartCapture(ProviderId::VirtualCan),
    )
    .unwrap();
    let Reply::Started(session) = host
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::StartCapture {
                project,
                provider: ProviderId::VirtualCan,
            },
        )
        .unwrap()
    else {
        panic!("expected virtual measurement");
    };
    session.generation()
}

fn key(generator: u64) -> MessageKey {
    MessageKey {
        generator: GeneratorId(generator),
        message: MessageId(1),
    }
}

fn start(generator: u64) -> StartMessage {
    StartMessage {
        key: key(generator),
        group: Some(GroupId(1)),
        enabled: true,
        plan: MessagePlan::Scheduled(cyclic(frame(generator as u8), None)),
        source_address: None,
    }
}

fn request(generation: Generation, action: InteractiveAction) -> InteractiveRequest {
    InteractiveRequest {
        generation,
        serial: 1,
        action,
    }
}

fn observe(runtime: &mut InteractiveRuntime, scheduler: &mut TxScheduler) {
    for event in scheduler.drain_events(1024) {
        runtime.observe(&event, Duration::ZERO);
    }
    runtime.reconcile(scheduler);
}

#[test]
fn independent_generators_and_group_stop_preserve_other_work() {
    let generation = generation();
    let (mut scheduler, auth) = setup(TxConfig::default());
    let mut runtime = InteractiveRuntime::new(generation);
    let InteractiveOutcome::Started(runs) = runtime
        .apply(
            &mut scheduler,
            request(
                generation,
                InteractiveAction::StartGroup(vec![start(1), start(2)]),
            ),
            &auth,
            at(0),
        )
        .unwrap()
    else {
        panic!("expected two runs");
    };
    let batch = scheduler.poll(at(5)).unwrap();
    assert_eq!(
        batch.iter().map(|r| r.job).collect::<Vec<_>>(),
        vec![runs[0].job, runs[1].job]
    );
    assert_eq!(
        runtime
            .apply(
                &mut scheduler,
                request(
                    generation,
                    InteractiveAction::StopGroup {
                        generator: GeneratorId(1),
                        group: GroupId(1)
                    }
                ),
                &auth,
                at(5),
            )
            .unwrap(),
        InteractiveOutcome::Stopped(1)
    );
    assert!(!scheduler.is_request_pending(batch[0].request));
    assert!(scheduler.is_request_pending(batch[1].request));
    scheduler
        .confirm(batch[1].request, at(5), TimestampOrigin::Host)
        .unwrap();
    observe(&mut runtime, &mut scheduler);
    let snapshot = runtime.snapshot(&scheduler);
    assert_eq!(snapshot.messages[&key(1)].state, MessageState::Stopped);
    assert_eq!(snapshot.messages[&key(2)].counters.host_accepted, 1);
    assert_eq!(snapshot.messages[&key(2)].counters.hardware_confirmed, 0);
    let next = scheduler.poll(at(18)).unwrap();
    assert_eq!(next.len(), 1);
    scheduler
        .confirm(next[0].request, at(18), TimestampOrigin::Hardware)
        .unwrap();
    observe(&mut runtime, &mut scheduler);
    let counters = runtime.snapshot(&scheduler).messages[&key(2)].counters;
    assert_eq!(counters.hardware_confirmed, 1);
    assert_eq!(counters.deadline_misses, 1);
    assert_eq!(counters.max_request_jitter, at(3));
    runtime.close(&mut scheduler);
    assert!(scheduler.poll(at(100)).unwrap().is_empty());
    assert!(runtime.snapshot(&scheduler).closed);
}

#[test]
fn group_admission_rolls_back_and_rejects_stale_measurement() {
    let current = generation();
    let stale = generation();
    let (mut scheduler, auth) = setup(TxConfig {
        max_jobs: 1,
        ..TxConfig::default()
    });
    let mut runtime = InteractiveRuntime::new(current);
    assert_eq!(
        runtime.apply(
            &mut scheduler,
            request(stale, InteractiveAction::Start(start(1))),
            &auth,
            at(0)
        ),
        Err(InteractiveError::StaleGeneration)
    );
    assert!(runtime
        .apply(
            &mut scheduler,
            request(current, InteractiveAction::Start(start(1))),
            &TxAuthorization::new([]),
            at(0)
        )
        .is_err());
    assert!(runtime
        .apply(
            &mut scheduler,
            request(
                current,
                InteractiveAction::StartGroup(vec![start(1), start(2)])
            ),
            &auth,
            at(0)
        )
        .is_err());
    assert!(scheduler.poll(at(5)).unwrap().is_empty());
    assert!(runtime.snapshot(&scheduler).messages.is_empty());
    assert!(runtime
        .apply(
            &mut scheduler,
            request(current, InteractiveAction::Start(start(1))),
            &auth,
            at(5)
        )
        .is_ok());
}

#[test]
fn disabled_message_cannot_restart_and_old_run_cannot_edit_new_run() {
    let generation = generation();
    let (mut scheduler, auth) = setup(TxConfig::default());
    let mut runtime = InteractiveRuntime::new(generation);
    let InteractiveOutcome::Started(old) = runtime
        .apply(
            &mut scheduler,
            request(generation, InteractiveAction::Start(start(1))),
            &auth,
            at(0),
        )
        .unwrap()
    else {
        panic!("expected run");
    };
    let pending = scheduler.poll(at(5)).unwrap()[0];
    runtime
        .apply(
            &mut scheduler,
            request(
                generation,
                InteractiveAction::SetEnabled {
                    key: key(1),
                    enabled: false,
                },
            ),
            &auth,
            at(5),
        )
        .unwrap();
    assert!(!scheduler.is_request_pending(pending.request));
    assert_eq!(
        runtime.apply(
            &mut scheduler,
            request(generation, InteractiveAction::Start(start(1))),
            &auth,
            at(5)
        ),
        Err(InteractiveError::Disabled(key(1)))
    );
    runtime
        .apply(
            &mut scheduler,
            request(
                generation,
                InteractiveAction::SetEnabled {
                    key: key(1),
                    enabled: true,
                },
            ),
            &auth,
            at(5),
        )
        .unwrap();
    assert!(scheduler.poll(at(20)).unwrap().is_empty());
    runtime
        .apply(
            &mut scheduler,
            request(generation, InteractiveAction::Start(start(1))),
            &auth,
            at(20),
        )
        .unwrap();
    assert_eq!(
        runtime.apply(
            &mut scheduler,
            request(
                generation,
                InteractiveAction::UpdateFrame {
                    run: old[0],
                    frame: frame(9)
                }
            ),
            &auth,
            at(20)
        ),
        Err(InteractiveError::StaleRun(old[0]))
    );
    assert_eq!(scheduler.poll(at(25)).unwrap()[0].frame, frame(1));
}

fn j1939_id(source: u8) -> CanId {
    CanId::extended(0x18F0_0400 | u32::from(source)).unwrap()
}

/// A start that claims a J1939 source address (REQ-J1939-009).
fn start_from(generator: u64, address: u8) -> StartMessage {
    StartMessage {
        source_address: Some(address),
        ..start(generator)
    }
}

#[test]
fn an_address_used_by_another_node_refuses_the_whole_start() {
    let generation = generation();
    let (mut scheduler, auth) = setup(TxConfig::default());
    let mut runtime = InteractiveRuntime::new(generation);
    assert!(!runtime.observe_received(&mut scheduler, CHANNEL, j1939_id(0xF9)));
    let mut apply = |starts| {
        runtime.apply(
            &mut scheduler,
            request(generation, InteractiveAction::StartGroup(starts)),
            &auth,
            at(0),
        )
    };
    assert_eq!(
        apply(vec![start(1), start_from(2, 0xF9)]),
        Err(InteractiveError::AddressInUse {
            key: key(2),
            address: 0xF9
        })
    );
    // Another address and frames without an address are not affected.
    assert!(apply(vec![start(1), start_from(2, 0xFA)]).is_ok());
    assert!(scheduler
        .poll(at(5))
        .unwrap()
        .iter()
        .all(|request| request.channel == CHANNEL));
}

#[test]
fn a_running_message_stops_when_another_node_uses_its_address() {
    let generation = generation();
    let (mut scheduler, auth) = setup(TxConfig::default());
    let mut runtime = InteractiveRuntime::new(generation);
    let starts = vec![start_from(1, 0xF9), start_from(2, 0xFA), start(3)];
    let action = InteractiveAction::StartGroup(starts);
    runtime
        .apply(&mut scheduler, request(generation, action), &auth, at(0))
        .unwrap();
    assert_eq!(scheduler.poll(at(5)).unwrap().len(), 3);

    // Another channel, 11-bit identifiers and other protocols do not count.
    let other = ChannelId::new(1);
    assert!(!runtime.observe_received(&mut scheduler, other, j1939_id(0xF9)));
    let standard = CanId::standard(0xF9).unwrap();
    assert!(!runtime.observe_received(&mut scheduler, CHANNEL, standard));
    let extended_page = CanId::extended(0x1AF0_04F9).unwrap();
    assert!(!runtime.observe_received(&mut scheduler, CHANNEL, extended_page));
    observe(&mut runtime, &mut scheduler);
    let snapshot = runtime.snapshot(&scheduler);
    assert!(snapshot.messages.values().all(|m| !m.address_conflict));

    assert!(runtime.observe_received(&mut scheduler, CHANNEL, j1939_id(0xF9)));
    observe(&mut runtime, &mut scheduler);
    let snapshot = runtime.snapshot(&scheduler);
    let stopped = &snapshot.messages[&key(1)];
    assert_eq!(stopped.state, MessageState::Stopped);
    assert!(stopped.address_conflict);
    for running in [2, 3] {
        let status = &snapshot.messages[&key(running)];
        assert_eq!(status.state, MessageState::Running);
        assert!(!status.address_conflict);
    }
    assert_eq!(scheduler.poll(at(15)).unwrap().len(), 2);
}
