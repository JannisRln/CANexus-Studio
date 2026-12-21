//! DEV-012: headless transmission scheduler behaviour (virtual targets only).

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
        DataMatch, DisposeReason, InvalidJob, JobId, RxMatch, StopReason, TargetKind,
        TimeoutAction, TxAuthorization, TxConfig, TxDenial, TxError, TxEventKind, TxFailure,
        TxJobKind, TxJobSpec, TxScheduler, TxStep, TxTimestampKind,
    },
    SourceId,
};

const CH0: ChannelId = ChannelId::new(0);
const CH1: ChannelId = ChannelId::new(1);
const CH_PHYS: ChannelId = ChannelId::new(9);

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn frame(id: u16, data: &[u8]) -> CanFrame {
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        data.len() as u8,
        data,
    )
    .unwrap()
}

fn auth() -> TxAuthorization {
    TxAuthorization::new([CH0, CH1])
}

fn scheduler_with(config: TxConfig) -> TxScheduler {
    let mut s = TxScheduler::new(config).unwrap();
    s.register_channel(CH0, TargetKind::Virtual).unwrap();
    s.register_channel(CH1, TargetKind::Virtual).unwrap();
    s.register_channel(CH_PHYS, TargetKind::Physical).unwrap();
    s
}

fn scheduler() -> TxScheduler {
    scheduler_with(TxConfig::default())
}

fn oneshot(id: u16) -> TxJobSpec {
    TxJobSpec::OneShot {
        channel: CH0,
        frame: frame(id, &[1]),
    }
}

fn cyclic(id: u16, delay: u64, period: u64, reps: Option<u32>) -> TxJobSpec {
    TxJobSpec::Cyclic {
        channel: CH0,
        frame: frame(id, &[2]),
        initial_delay: ms(delay),
        period: ms(period),
        repetitions: reps,
    }
}

fn kinds(s: &mut TxScheduler) -> Vec<TxEventKind> {
    s.drain_events(usize::MAX)
        .into_iter()
        .map(|e| e.kind)
        .collect()
}

#[test]
fn nothing_transmits_without_explicit_start() {
    let mut s = scheduler();
    assert!(s.poll(ms(1000)).unwrap().is_empty());
    assert!(s.active_jobs().is_empty());
    assert_eq!(s.next_due(), None);
}

#[test]
fn one_shot_sends_once_and_completes() {
    let mut s = scheduler();
    let job = s.start(oneshot(0x10), &auth(), ms(5)).unwrap();
    let out = s.poll(ms(5)).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].job, job);
    assert_eq!(out[0].frame, frame(0x10, &[1]));
    assert_eq!(out[0].requested_at, ms(5));
    assert!(s.poll(ms(50)).unwrap().is_empty());
    assert!(s.active_jobs().is_empty());
    let events = kinds(&mut s);
    assert!(matches!(events[0], TxEventKind::JobStarted { .. }));
    assert!(matches!(events[1], TxEventKind::Requested { .. }));
    assert!(matches!(events[2], TxEventKind::JobCompleted { .. }));
}

#[test]
fn cyclic_honours_initial_delay_period_and_repetitions() {
    let mut s = scheduler();
    s.start(cyclic(0x20, 10, 20, Some(3)), &auth(), ms(0))
        .unwrap();
    assert!(s.poll(ms(9)).unwrap().is_empty());
    let mut scheduled = Vec::new();
    for t in [10, 29, 30, 50, 70] {
        for r in s.poll(ms(t)).unwrap() {
            scheduled.push(r.scheduled);
        }
    }
    assert_eq!(scheduled, vec![ms(10), ms(30), ms(50)]);
    assert!(s.active_jobs().is_empty());
}

#[test]
fn simultaneous_jobs_are_ordered_by_due_time_then_job_id() {
    let mut s = scheduler();
    let late = s.start(cyclic(0x30, 5, 100, None), &auth(), ms(0)).unwrap();
    let a = s.start(oneshot(0x31), &auth(), ms(0)).unwrap();
    let b = s.start(oneshot(0x32), &auth(), ms(0)).unwrap();
    let order: Vec<JobId> = s.poll(ms(10)).unwrap().iter().map(|r| r.job).collect();
    assert_eq!(order, vec![a, b, late]);
}

#[test]
fn missed_deadlines_are_counted_and_not_burst_sent() {
    let mut s = scheduler();
    s.start(cyclic(0x40, 0, 10, None), &auth(), ms(0)).unwrap();
    assert_eq!(s.poll(ms(0)).unwrap().len(), 1);
    // Host stalls until t=100: default max_catch_up=1.
    let out = s.poll(ms(100)).unwrap();
    let scheduled: Vec<_> = out.iter().map(|r| r.scheduled).collect();
    assert_eq!(scheduled, vec![ms(90), ms(100)]);
    let stats = s.stats();
    assert_eq!(stats.missed_slots, 8);
    assert_eq!(stats.late, 1);
    assert_eq!(stats.max_late_ns, 10_000_000);
    assert!(kinds(&mut s)
        .iter()
        .any(|k| matches!(k, TxEventKind::SlotsSkipped { count: 8, .. })));

    let mut strict = scheduler_with(TxConfig {
        max_catch_up: 0,
        ..TxConfig::default()
    });
    strict
        .start(cyclic(0x41, 0, 10, None), &auth(), ms(0))
        .unwrap();
    strict.poll(ms(0)).unwrap();
    let out = strict.poll(ms(100)).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].scheduled, ms(100));
}

#[test]
fn skipping_never_swallows_the_final_repetition() {
    let mut s = scheduler_with(TxConfig {
        max_catch_up: 0,
        ..TxConfig::default()
    });
    s.start(cyclic(0x42, 0, 10, Some(3)), &auth(), ms(0))
        .unwrap();
    let out = s.poll(ms(1000)).unwrap();
    assert_eq!(out.len(), 1);
    assert!(s.active_jobs().is_empty());
}

#[test]
fn poll_batches_are_bounded_and_leave_work_due() {
    let mut s = scheduler_with(TxConfig {
        max_batch: 2,
        ..TxConfig::default()
    });
    for i in 0..5 {
        s.start(oneshot(0x50 + i), &auth(), ms(0)).unwrap();
    }
    let sizes: Vec<usize> = (0..3).map(|_| s.poll(ms(1)).unwrap().len()).collect();
    assert_eq!(sizes, vec![2, 2, 1]);
}

fn response_match(timeout_ms: u64, on_timeout: TimeoutAction) -> TxStep {
    TxStep::WaitForRx {
        rx: RxMatch {
            channel: CH1,
            id: CanId::standard(0x7e8).unwrap(),
            id_mask: 0x7ff,
            data: Some(DataMatch {
                value: vec![0x62],
                mask: vec![0xff],
            }),
        },
        timeout: ms(timeout_ms),
        on_timeout,
    }
}

fn sequence(on_timeout: TimeoutAction) -> TxJobSpec {
    TxJobSpec::Sequence {
        steps: vec![
            TxStep::SendFrame {
                channel: CH0,
                frame: frame(0x7e0, &[0x22]),
            },
            TxStep::Wait(ms(10)),
            response_match(50, on_timeout),
            TxStep::SendFrame {
                channel: CH0,
                frame: frame(0x7e1, &[0x01]),
            },
        ],
    }
}

#[test]
fn sequence_continues_after_matching_response() {
    let mut s = scheduler();
    s.start(sequence(TimeoutAction::Fail), &auth(), ms(0))
        .unwrap();
    assert_eq!(s.poll(ms(0)).unwrap().len(), 1);
    assert!(s.poll(ms(10)).unwrap().is_empty());
    // Wrong payload, wrong channel and wrong id are ignored.
    s.on_rx(ms(15), CH1, &frame(0x7e8, &[0x7f])).unwrap();
    s.on_rx(ms(16), CH0, &frame(0x7e8, &[0x62])).unwrap();
    s.on_rx(ms(17), CH1, &frame(0x7e9, &[0x62])).unwrap();
    assert!(s.poll(ms(18)).unwrap().is_empty());
    s.on_rx(ms(20), CH1, &frame(0x7e8, &[0x62, 0xaa])).unwrap();
    let out = s.poll(ms(20)).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].frame, frame(0x7e1, &[0x01]));
    assert!(s.active_jobs().is_empty());
}

#[test]
fn rx_arriving_before_poll_entered_the_wait_still_matches() {
    let mut s = scheduler();
    s.start(sequence(TimeoutAction::Fail), &auth(), ms(0))
        .unwrap();
    s.poll(ms(0)).unwrap();
    // No poll between t=0 and the response at t=12 (wait began at t=10).
    s.on_rx(ms(12), CH1, &frame(0x7e8, &[0x62])).unwrap();
    assert_eq!(s.poll(ms(12)).unwrap().len(), 1);
}

#[test]
fn sequence_timeout_fail_stops_job_without_further_frames() {
    let mut s = scheduler();
    let job = s
        .start(sequence(TimeoutAction::Fail), &auth(), ms(0))
        .unwrap();
    s.poll(ms(0)).unwrap();
    s.poll(ms(10)).unwrap();
    // A response after the deadline (10 + 50) must not rescue the job.
    s.on_rx(ms(61), CH1, &frame(0x7e8, &[0x62])).unwrap();
    assert!(s.poll(ms(61)).unwrap().is_empty());
    assert!(s.active_jobs().is_empty());
    let events = kinds(&mut s);
    assert!(events.contains(&TxEventKind::JobTimeout {
        job,
        step: 2,
        action: TimeoutAction::Fail
    }));
    assert!(events.contains(&TxEventKind::JobStopped {
        job,
        reason: StopReason::SequenceTimeout
    }));
}

#[test]
fn sequence_timeout_continue_runs_remaining_steps_at_deadline() {
    let mut s = scheduler();
    s.start(sequence(TimeoutAction::Continue), &auth(), ms(0))
        .unwrap();
    s.poll(ms(0)).unwrap();
    s.poll(ms(10)).unwrap();
    let out = s.poll(ms(60)).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].scheduled, ms(60));
    assert!(s.active_jobs().is_empty());
}

fn speed_message() -> DbcMessage {
    let text = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\nBO_ 291 Engine: 8 ECU\n SG_ Speed : 0|16@1+ (0.1,-40) [0|1000] \"km/h\" ECU\n";
    let source = import_dbc(DbcSourceId::new(1), true, text).unwrap().source;
    let channel = DbcChannel {
        source: SourceId::new(1),
        channel: CH0,
    };
    let catalog = DbcCatalog::new(channel, vec![source]).unwrap();
    let observed = Observed {
        id: RawEventId {
            source: channel.source,
            sequence: 0,
        },
        channel: CH0,
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(291).unwrap(),
            CanFrameFlags::CLASSIC,
            0,
            &[],
        )
        .unwrap(),
    };
    catalog
        .default_interpretation(&observed)
        .unwrap()
        .definition
        .clone()
}

fn signal_job(speed: f64) -> TxJobSpec {
    TxJobSpec::SignalDriven {
        channel: CH0,
        id: CanId::standard(0x123).unwrap(),
        flags: CanFrameFlags::CLASSIC,
        message: speed_message(),
        values: vec![("Speed".into(), speed)],
        initial_delay: ms(0),
        period: ms(10),
        repetitions: None,
    }
}

#[test]
fn signal_driven_job_encodes_and_re_encodes_on_update() {
    let mut s = scheduler();
    let job = s.start(signal_job(60.0), &auth(), ms(0)).unwrap();
    // 60 km/h -> raw (60+40)/0.1 = 1000 = 0x03e8, little endian.
    assert_eq!(&s.poll(ms(0)).unwrap()[0].frame.data()[..2], &[0xe8, 0x03]);
    s.update_signal(job, "Speed", 100.0).unwrap();
    let out = s.poll(ms(10)).unwrap();
    assert_eq!(&out[0].frame.data()[..2], &[0x78, 0x05]);

    // A rejected update keeps the last good frame and emits an event.
    assert!(matches!(
        s.update_signal(job, "Missing", 1.0),
        Err(TxError::Encode(_))
    ));
    let out = s.poll(ms(20)).unwrap();
    assert_eq!(&out[0].frame.data()[..2], &[0x78, 0x05]);
    assert!(kinds(&mut s)
        .iter()
        .any(|k| matches!(k, TxEventKind::Rejected { job: Some(j), .. } if *j == job)));
    assert!(s.is_signal_driven(job));
}

#[test]
fn signal_driven_start_fails_on_unencodable_value_and_plain_jobs_reject_updates() {
    let mut s = scheduler();
    assert!(matches!(
        s.start(signal_job(1.0e9), &auth(), ms(0)),
        Err(TxError::Encode(_))
    ));
    let plain = s.start(cyclic(0x60, 0, 10, None), &auth(), ms(0)).unwrap();
    assert_eq!(
        s.update_signal(plain, "Speed", 1.0),
        Err(TxError::NotSignalDriven(plain))
    );
    let gone = s.start(oneshot(0x61), &auth(), ms(0)).unwrap();
    s.stop(gone).unwrap();
    assert_eq!(
        s.update_signal(gone, "Speed", 1.0),
        Err(TxError::UnknownJob(gone))
    );
}

#[test]
fn authorization_denies_unauthorized_unknown_and_unconfirmed_physical_targets() {
    let mut s = scheduler();
    let only_ch0 = TxAuthorization::new([CH0]);
    let spec = TxJobSpec::OneShot {
        channel: CH1,
        frame: frame(1, &[]),
    };
    assert_eq!(
        s.start(spec, &only_ch0, ms(0)),
        Err(TxError::Denied(TxDenial::ChannelNotAuthorized(CH1)))
    );
    // A sequence is denied as a whole when any transmit channel is not covered.
    let mixed = TxJobSpec::Sequence {
        steps: vec![
            TxStep::SendFrame {
                channel: CH0,
                frame: frame(1, &[]),
            },
            TxStep::SendFrame {
                channel: CH1,
                frame: frame(2, &[]),
            },
        ],
    };
    assert!(s.start(mixed, &only_ch0, ms(0)).is_err());
    let unknown = TxJobSpec::OneShot {
        channel: ChannelId::new(77),
        frame: frame(1, &[]),
    };
    assert_eq!(
        s.start(unknown, &TxAuthorization::new([ChannelId::new(77)]), ms(0)),
        Err(TxError::Denied(TxDenial::UnknownChannel(ChannelId::new(
            77
        ))))
    );
    let physical = TxJobSpec::OneShot {
        channel: CH_PHYS,
        frame: frame(1, &[]),
    };
    let phys_auth = TxAuthorization::new([CH_PHYS]);
    assert_eq!(
        s.start(physical.clone(), &phys_auth, ms(0)),
        Err(TxError::Denied(TxDenial::PhysicalNotConfirmed(CH_PHYS)))
    );
    assert!(s.active_jobs().is_empty());
    assert!(s.poll(ms(10)).unwrap().is_empty());
    assert_eq!(
        kinds(&mut s)
            .iter()
            .filter(|k| matches!(k, TxEventKind::Rejected { .. }))
            .count(),
        4
    );
    let job = s
        .start(physical, &phys_auth.with_allow_physical(true), ms(10))
        .unwrap();
    let listing = s.active_jobs();
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].id, job);
    assert!(listing[0].physical);
    assert_eq!(listing[0].kind, TxJobKind::OneShot);
}

#[test]
fn channel_kind_cannot_be_downgraded_after_registration() {
    let mut s = scheduler();
    assert_eq!(
        s.register_channel(CH_PHYS, TargetKind::Virtual),
        Err(TxError::ChannelKindConflict(CH_PHYS))
    );
}

#[test]
fn per_job_stop_and_stop_all_prevent_later_transmissions() {
    let mut s = scheduler();
    let a = s.start(cyclic(0x70, 0, 10, None), &auth(), ms(0)).unwrap();
    let b = s.start(cyclic(0x71, 0, 10, None), &auth(), ms(0)).unwrap();
    assert_eq!(s.poll(ms(0)).unwrap().len(), 2);
    s.stop(a).unwrap();
    assert_eq!(s.stop(a), Err(TxError::UnknownJob(a)));
    let out = s.poll(ms(10)).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].job, b);
    assert_eq!(s.stop_all(), 1);
    assert!(s.poll(ms(1000)).unwrap().is_empty());
    assert!(s.active_jobs().is_empty());
    assert!(kinds(&mut s).contains(&TxEventKind::JobStopped {
        job: b,
        reason: StopReason::StopAll
    }));
}

#[test]
fn dispose_stops_jobs_emits_events_and_refuses_new_starts() {
    let mut s = scheduler();
    let job = s.start(cyclic(0x80, 0, 10, None), &auth(), ms(0)).unwrap();
    let req = s.poll(ms(0)).unwrap()[0].request;
    s.drain_events(usize::MAX);
    assert_eq!(s.dispose(DisposeReason::AdapterDisconnected), 1);
    assert_eq!(s.dispose(DisposeReason::ProjectClosed), 0);
    assert_eq!(s.start(oneshot(1), &auth(), ms(1)), Err(TxError::Disposed));
    assert!(s.poll(ms(100)).unwrap().is_empty());
    // Unreported requests were cancelled by disposal and cannot be resolved.
    assert_eq!(s.drain_cancelled(), vec![req]);
    assert_eq!(
        s.fail(req, TxFailure::Disconnected),
        Err(TxError::UnknownRequest(req))
    );
    let events = kinds(&mut s);
    assert!(events.contains(&TxEventKind::JobStopped {
        job,
        reason: StopReason::Dispose(DisposeReason::AdapterDisconnected)
    }));
    assert!(events.contains(&TxEventKind::Disposed {
        reason: DisposeReason::AdapterDisconnected
    }));
    assert!(events
        .iter()
        .any(|k| matches!(k, TxEventKind::Cancelled { request, .. } if *request == req)));
}

#[test]
fn confirmation_and_failure_events_state_which_timestamp_they_carry() {
    let mut s = scheduler();
    s.start(cyclic(0x90, 0, 10, Some(2)), &auth(), ms(0))
        .unwrap();
    let first = s.poll(ms(0)).unwrap()[0].request;
    let second = s.poll(ms(10)).unwrap()[0].request;
    s.confirm(first, Duration::from_micros(250), TimestampOrigin::Hardware)
        .unwrap();
    s.fail(second, TxFailure::BusError).unwrap();
    assert_eq!(
        s.confirm(first, ms(1), TimestampOrigin::Host),
        Err(TxError::UnknownRequest(first))
    );
    let events = s.drain_events(usize::MAX);
    let requested = events
        .iter()
        .find(|e| matches!(e.kind, TxEventKind::Requested { .. }))
        .unwrap();
    assert_eq!(requested.timestamp, TxTimestampKind::Request);
    let confirmed = events
        .iter()
        .find(|e| matches!(e.kind, TxEventKind::Confirmed { .. }))
        .unwrap();
    assert_eq!(
        confirmed.timestamp,
        TxTimestampKind::Confirmation(TimestampOrigin::Hardware)
    );
    assert_eq!(confirmed.at, Duration::from_micros(250));
    assert!(events.windows(2).all(|w| w[1].seq == w[0].seq + 1));
    assert_eq!(s.pending_requests(), 0);
}

#[test]
fn limits_are_enforced_with_explicit_errors() {
    let mut s = scheduler_with(TxConfig {
        max_jobs: 2,
        max_sequence_steps: 2,
        ..TxConfig::default()
    });
    s.start(oneshot(1), &auth(), ms(0)).unwrap();
    s.start(oneshot(2), &auth(), ms(0)).unwrap();
    assert_eq!(
        s.start(oneshot(3), &auth(), ms(0)),
        Err(TxError::TooManyJobs)
    );
    s.stop_all();

    let step = || TxStep::Wait(ms(1));
    let invalid = |spec| {
        let mut s = TxScheduler::new(TxConfig {
            max_sequence_steps: 2,
            ..TxConfig::default()
        })
        .unwrap();
        s.register_channel(CH0, TargetKind::Virtual).unwrap();
        s.start(spec, &TxAuthorization::new([CH0]), ms(0))
    };
    assert_eq!(
        invalid(TxJobSpec::Sequence { steps: vec![] }),
        Err(TxError::InvalidJob(InvalidJob::EmptySequence))
    );
    assert_eq!(
        invalid(TxJobSpec::Sequence {
            steps: vec![step(), step(), step()]
        }),
        Err(TxError::InvalidJob(InvalidJob::SequenceTooLong {
            len: 3,
            max: 2
        }))
    );
    assert_eq!(
        invalid(cyclic(1, 0, 0, None)),
        Err(TxError::InvalidJob(InvalidJob::ZeroPeriod))
    );
    assert_eq!(
        invalid(cyclic(1, 0, 5, Some(0))),
        Err(TxError::InvalidJob(InvalidJob::ZeroRepetitions))
    );
    let bad_match = TxStep::WaitForRx {
        rx: RxMatch {
            channel: CH0,
            id: CanId::standard(1).unwrap(),
            id_mask: 0,
            data: Some(DataMatch {
                value: vec![1, 2],
                mask: vec![1],
            }),
        },
        timeout: ms(1),
        on_timeout: TimeoutAction::Fail,
    };
    assert_eq!(
        invalid(TxJobSpec::Sequence {
            steps: vec![bad_match]
        }),
        Err(TxError::InvalidJob(InvalidJob::BadDataMatch))
    );
    assert!(matches!(
        TxScheduler::new(TxConfig {
            max_batch: 0,
            ..TxConfig::default()
        }),
        Err(TxError::InvalidConfig)
    ));
}

#[test]
fn channel_registry_and_clock_are_bounded_and_monotonic() {
    let mut s = TxScheduler::new(TxConfig {
        max_channels: 1,
        ..TxConfig::default()
    })
    .unwrap();
    s.register_channel(CH0, TargetKind::Virtual).unwrap();
    s.register_channel(CH0, TargetKind::Virtual).unwrap();
    assert_eq!(
        s.register_channel(CH1, TargetKind::Virtual),
        Err(TxError::TooManyChannels)
    );
    s.poll(ms(10)).unwrap();
    assert_eq!(s.poll(ms(9)), Err(TxError::ClockMovedBackwards));
}

#[test]
fn event_queue_is_bounded_and_overflow_is_counted_with_sequence_gaps() {
    let mut s = scheduler_with(TxConfig {
        max_events: 3,
        safety_reserve: 0,
        ..TxConfig::default()
    });
    for i in 0..4 {
        s.start(oneshot(0xa0 + i), &auth(), ms(0)).unwrap();
    }
    s.poll(ms(0)).unwrap();
    let kept = s.drain_events(usize::MAX);
    assert_eq!(kept.len(), 3);
    assert!(s.stats().events_dropped > 0);
    // Events after draining carry a sequence number beyond the dropped ones.
    s.start(oneshot(0xb0), &auth(), ms(1)).unwrap();
    let next = s.drain_events(usize::MAX);
    assert!(next[0].seq > kept[2].seq + 1);
}

#[test]
fn pending_table_applies_backpressure_until_adapter_reports() {
    let mut s = scheduler_with(TxConfig {
        max_pending: 2,
        ..TxConfig::default()
    });
    s.start(cyclic(0xc0, 0, 10, None), &auth(), ms(0)).unwrap();
    let first = s.poll(ms(0)).unwrap();
    assert_eq!(first.len(), 1);
    let second = s.poll(ms(10)).unwrap();
    assert_eq!(second.len(), 1);
    assert!(s.poll(ms(20)).unwrap().is_empty());
    assert_eq!(s.stats().backpressure_polls, 1);
    s.confirm(first[0].request, ms(20), TimestampOrigin::Synthetic)
        .unwrap();
    assert_eq!(s.poll(ms(20)).unwrap().len(), 1);
}

#[test]
fn stop_after_poll_cancels_unexecuted_requests_and_rejects_late_confirmation() {
    let mut s = scheduler();
    let a = s.start(cyclic(0xd0, 0, 10, None), &auth(), ms(0)).unwrap();
    let b = s.start(cyclic(0xd1, 0, 10, None), &auth(), ms(0)).unwrap();
    let out = s.poll(ms(0)).unwrap();
    assert_eq!(s.pending_requests(), 2);
    s.stop(a).unwrap();
    let cancelled = s.drain_cancelled();
    assert_eq!(cancelled, vec![out[0].request]);
    assert_eq!(s.pending_requests(), 1);
    assert_eq!(
        s.confirm(out[0].request, ms(1), TimestampOrigin::Host),
        Err(TxError::UnknownRequest(out[0].request))
    );
    s.confirm(out[1].request, ms(1), TimestampOrigin::Host)
        .unwrap();
    let events = kinds(&mut s);
    assert!(events
        .iter()
        .any(|k| matches!(k, TxEventKind::Cancelled { job, .. } if *job == a)));
    assert!(events.iter().any(|k| matches!(
        k,
        TxEventKind::Rejected {
            error: TxError::UnknownRequest(_),
            ..
        }
    )));
    assert!(s.active_jobs().iter().all(|j| j.id == b));
}

#[test]
fn never_confirmed_pending_cannot_stall_polling_after_stop_all_or_expiry() {
    let mut s = scheduler_with(TxConfig {
        max_pending: 1,
        max_pending_age: ms(100),
        ..TxConfig::default()
    });
    s.start(cyclic(0xe0, 0, 10, None), &auth(), ms(0)).unwrap();
    assert_eq!(s.poll(ms(0)).unwrap().len(), 1);
    assert!(s.poll(ms(10)).unwrap().is_empty());
    // Expiry frees the slot and reports a timeout failure.
    assert_eq!(s.expire_pending(ms(50)).unwrap(), 0);
    assert_eq!(s.expire_pending(ms(101)).unwrap(), 1);
    assert_eq!(s.stats().expired, 1);
    // The expired id is published so a lagging adapter discards it.
    assert_eq!(s.drain_cancelled().len(), 1);
    assert!(kinds(&mut s).iter().any(|k| matches!(
        k,
        TxEventKind::Failed {
            error: TxFailure::AdapterTimeout,
            ..
        }
    )));
    assert_eq!(s.poll(ms(101)).unwrap().len(), 1);
    // stop_all clears the never-confirmed request too.
    s.stop_all();
    assert_eq!(s.pending_requests(), 0);
    assert_eq!(s.drain_cancelled().len(), 1);
    s.start(oneshot(0xe1), &auth(), ms(102)).unwrap();
    assert_eq!(s.poll(ms(102)).unwrap().len(), 1);
}

#[test]
fn long_stall_re_anchors_a_sequence_instead_of_bursting_its_timeline() {
    let mut s = scheduler_with(TxConfig {
        max_sequence_lag: ms(50),
        ..TxConfig::default()
    });
    let send = |id| TxStep::SendFrame {
        channel: CH0,
        frame: frame(id, &[]),
    };
    let job = s
        .start(
            TxJobSpec::Sequence {
                steps: vec![
                    send(1),
                    TxStep::Wait(ms(10)),
                    send(2),
                    TxStep::Wait(ms(10)),
                    send(3),
                ],
            },
            &auth(),
            ms(0),
        )
        .unwrap();
    assert_eq!(s.poll(ms(0)).unwrap().len(), 1);
    let out = s.poll(ms(10_000)).unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].scheduled, ms(10_000));
    assert_eq!(s.stats().sequence_resyncs, 1);
    assert!(kinds(&mut s)
        .iter()
        .any(|k| matches!(k, TxEventKind::SequenceResync { job: j, .. } if *j == job)));
    assert_eq!(s.poll(ms(10_010)).unwrap().len(), 1);
}

#[test]
fn safety_events_use_reserved_queue_capacity() {
    let mut s = scheduler_with(TxConfig {
        max_events: 4,
        safety_reserve: 2,
        ..TxConfig::default()
    });
    for i in 0..4 {
        s.start(oneshot(0xf0 + i), &auth(), ms(0)).unwrap();
    }
    assert_eq!(s.stats().events_dropped, 2);
    assert_eq!(s.stop_all(), 4);
    let events = kinds(&mut s);
    let stopped = events
        .iter()
        .filter(|k| matches!(k, TxEventKind::JobStopped { .. }))
        .count();
    assert_eq!(stopped, 2);
    assert_eq!(events.len(), 4);
}

#[test]
fn huge_durations_saturate_instead_of_overflowing() {
    let mut s = scheduler();
    let spec = TxJobSpec::Cyclic {
        channel: CH0,
        frame: frame(0x99, &[]),
        initial_delay: Duration::MAX,
        period: Duration::MAX,
        repetitions: None,
    };
    let job = s.start(spec, &auth(), ms(5)).unwrap();
    assert!(s.poll(ms(1_000_000)).unwrap().is_empty());
    let listed = s.active_jobs();
    assert_eq!(listed[0].next_due, Duration::from_nanos(u64::MAX));
    s.stop(job).unwrap();
    let seq = TxJobSpec::Sequence {
        steps: vec![
            TxStep::Wait(Duration::MAX),
            TxStep::SendFrame {
                channel: CH0,
                frame: frame(1, &[]),
            },
        ],
    };
    s.start(seq, &auth(), ms(2_000_000)).unwrap();
    assert!(s.poll(ms(2_000_001)).unwrap().is_empty());
}

#[test]
fn generator_shares_due_order_and_preserves_request_identity_after_completion() {
    use canexus_core::{
        dbc::import::parse_dbc_source,
        transmit::generator::{
            CompiledGenerator, GeneratorRun, GeneratorTarget, SignalWaveform, Waveform,
        },
    };
    let source = parse_dbc_source(
        DbcSourceId::new(1),
        true,
        "BO_ 123 Test: 1 ECU\n SG_ A : 0|8@1+ (1,0) [0|255] \"\" ECU\n",
    )
    .unwrap();
    let id = CanId::standard(123).unwrap();
    let program = CompiledGenerator::compile(
        GeneratorTarget {
            channel: CH0,
            id,
            flags: CanFrameFlags::CLASSIC,
            message: source.message(id).unwrap(),
        },
        ms(10),
        1,
        &[SignalWaveform {
            name: "A".into(),
            waveform: Waveform::Constant(3.0),
            phase_slots: 0,
        }],
    )
    .unwrap();
    let mut s = scheduler();
    let cyclic_job = s.start(cyclic(123, 0, 10, None), &auth(), ms(0)).unwrap();
    let generated = s
        .start_generator(
            program,
            GeneratorRun {
                initial_delay: ms(0),
                cycles: std::num::NonZeroU32::new(2),
            },
            &auth(),
            ms(0),
        )
        .unwrap();
    let manual = s.start(oneshot(123), &auth(), ms(0)).unwrap();
    let first = s.poll(ms(0)).unwrap();
    assert_eq!(
        first.iter().map(|r| r.job).collect::<Vec<_>>(),
        [cyclic_job, generated, manual]
    );
    assert_eq!(
        first.iter().map(|r| r.frame.data()[0]).collect::<Vec<_>>(),
        [2, 3, 1]
    );
    let second = s.poll(ms(10)).unwrap();
    assert_eq!(second.len(), 2);
    let last = second[1];
    assert_eq!(last.job, generated);
    assert!(!s.is_generator(generated));
    s.fail(last.request, TxFailure::Rejected).unwrap();
    let events = kinds(&mut s);
    let slots: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            TxEventKind::Requested { generator_slot, .. } => Some(*generator_slot),
            _ => None,
        })
        .collect();
    assert_eq!(slots, [None, Some(0), None, None, Some(1)]);
    assert!(events.iter().any(|e| matches!(e, TxEventKind::Failed {job, request, ..} if *job == generated && *request == last.request)));
}
