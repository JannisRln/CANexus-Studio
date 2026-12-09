//! Deterministic interactive transmission regression fixtures.

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{import::parse_dbc_source, DbcSourceId},
    event::ChannelId,
    time::TimestampOrigin,
    transmit::{
        scheduler::FrameUpdateError, DisposeReason, TargetKind, TxAuthorization, TxConfig,
        TxError, TxJobSpec, TxScheduler,
    },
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
