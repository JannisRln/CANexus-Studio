use std::path::PathBuf;

use canexus_core::{
    event::ChannelId,
    time::{ClockDomainId, TimestampQuality},
    SourceId,
};
use canexus_hardware::{status, Adapter, Error, OpenMode, Poll, Timing, TxOutcome, Vendor};

#[test]
#[ignore = "requires the CMake-built hardware-free fixture; run in native contract CI"]
fn dynamic_driver_lifecycle() {
    let path = PathBuf::from(std::env::var_os("CANEXUS_TEST_SHIM").expect("fixture library path"));
    // SAFETY: CI builds this exact library from the repository's mock.cpp.
    let adapter = unsafe { Adapter::load(&path) }.unwrap();
    assert_eq!(adapter.vendor(), Vendor::Pcan);
    let devices = adapter.discover().unwrap();
    assert_eq!(devices.len(), 1);
    let device = devices[0];
    assert!(device.supports_fd());
    let timing = Timing {
        nominal_bitrate: 500_000,
        ..Timing::default()
    };
    let source = SourceId::new(1);
    let channel = ChannelId::new(2);
    let domain = ClockDomainId::new(3);
    let mut stale = device;
    stale.device_id += 1;
    assert!(matches!(
        adapter.open(stale, timing, source, channel, domain),
        Err(Error::Driver(99))
    ));
    let mut port = adapter
        .open(device, timing, source, channel, domain)
        .unwrap();
    drop(adapter);
    let Poll::Frame(first) = port.poll().unwrap() else {
        panic!("expected Classic frame");
    };
    assert_eq!(first.value.data(), &[0xab, 0xcd]);
    assert_eq!(first.id.source, source);
    assert_eq!(first.id.sequence, 0);
    assert_eq!(first.channel, channel);
    assert_eq!(first.timestamp.elapsed_ns(), Some(100_000));
    assert!(matches!(port.poll(), Ok(Poll::Overflow(64))));
    let Poll::Frame(second) = port.poll().unwrap() else {
        panic!("expected FD frame");
    };
    assert_eq!(second.value.data_len(), 64);
    assert_eq!(second.value.data()[63], 0x42);
    assert_eq!(second.id.sequence, 1);
    assert_eq!(second.timestamp.quality, TimestampQuality::Discontinuous);
    let Poll::Frame(third) = port.poll().unwrap() else {
        panic!("expected frame after clock discontinuity");
    };
    assert_eq!(third.timestamp.quality, TimestampQuality::Discontinuous);
    assert!(matches!(port.poll(), Ok(Poll::BusStatus(8))));
    assert!(port.take_bus_event().is_none());
    assert!(matches!(port.poll(), Ok(Poll::BusStatus(0))));
    let event = port.take_bus_event().expect("typed PCAN error frame");
    assert_eq!(event.channel, channel);
    assert_eq!(event.timestamp.elapsed_ns(), Some(70_000));
    assert_eq!(event.direction, canexus_core::event::EventDirection::Rx);
    assert_eq!(
        event.value,
        canexus_core::can::bus_event::CanBusEvent::ErrorFrame {
            kind: canexus_core::can::bus_event::CanErrorKind::Stuff,
        }
    );
    assert_eq!(port.bus_health().error_frames, 1);
    assert!(port.take_bus_event().is_none());
    assert!(matches!(port.poll(), Ok(Poll::BusStatus(0))));
    assert!(port.take_bus_event().is_none());
    assert_eq!(port.bus_health().error_frames, 1);
    assert!(matches!(port.poll(), Ok(Poll::Empty)));
    assert!(matches!(port.poll(), Err(Error::Driver(99))));
    assert!(matches!(port.poll(), Err(Error::Faulted)));
    assert!(matches!(port.arm_tx(), Err(Error::Faulted)));
    port.close().unwrap();
    port.close().unwrap();
    assert!(matches!(port.poll(), Err(Error::Closed)));
    assert!(matches!(port.arm_tx(), Err(Error::Closed)));
    assert!(!port.is_tx_armed());
}

#[test]
#[ignore = "requires the CMake-built hardware-free fixture; run in native contract CI"]
fn worker_routes_frames_and_reports_driver_loss_out_of_band() {
    use std::time::Duration;

    use canexus_core::{
        can::CanFrame,
        ingest::{BatchBudget, BoundedIngest, IngestConfig},
        session::{CaptureSession, FlushClock, SessionConfig},
    };
    use canexus_hardware::worker::{CaptureWorker, Fault, Phase, WorkerConfig};

    let path = PathBuf::from(std::env::var_os("CANEXUS_TEST_SHIM").expect("fixture library path"));
    // SAFETY: CI builds this exact library from the repository's mock.cpp.
    let adapter = unsafe { Adapter::load(&path) }.unwrap();
    let device = adapter.discover().unwrap()[0];
    let source = SourceId::new(5);
    let config = SessionConfig {
        ingest: IngestConfig::new(1, 4, 1).unwrap(),
        flush_after: Duration::from_millis(10),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let budget =
        BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap() * 4);
    let session = CaptureSession::start(config, budget, &[source]).unwrap();
    let receiver = session.subscribe(source, 4).unwrap();
    let mut worker = CaptureWorker::start(
        adapter,
        WorkerConfig {
            device,
            timing: Timing {
                nominal_bitrate: 500_000,
                ..Timing::default()
            },
            mode: OpenMode::ListenOnly,
            source,
            channel: ChannelId::new(1),
            domain: ClockDomainId::new(1),
        },
        session.input(),
    )
    .unwrap();
    // The deterministic fixture ends with a fatal driver error.
    for sequence in 0..3 {
        let batch = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(batch.batch.events()[0].id.sequence, sequence);
    }
    worker.join().unwrap();
    let health = worker.health();
    assert_eq!(health.phase, Phase::Faulted);
    assert_eq!(health.received_frames, 3);
    assert_eq!(health.submitted_frames, 3);
    assert_eq!(health.driver_overflow_reports, 1);
    assert_eq!(health.bus_status_reports, 3);
    assert_eq!(health.bus.error_frames, 1);
    let mut seen = 0;
    worker.drain_bus_events(16, |_| seen += 1);
    assert_eq!((seen, worker.bus_events_dropped()), (1, 0));
    assert_eq!(health.fault, Some(Fault::Driver(99)));
    assert_eq!(health.close_fault, None);
    assert_eq!(session.stop().sources[0].ingest.accepted_events, 3);
}

fn load() -> Adapter {
    let path = PathBuf::from(std::env::var_os("CANEXUS_TEST_SHIM").expect("fixture library path"));
    // SAFETY: CI builds this exact library from the repository's mock.cpp.
    unsafe { Adapter::load(&path) }.unwrap()
}

fn classic(id: u16, data: &[u8]) -> canexus_core::can::CanFrame {
    use canexus_core::can::{CanFrame, CanFrameFlags, CanId};
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        u8::try_from(data.len()).unwrap(),
        data,
    )
    .unwrap()
}

#[test]
#[ignore = "requires the CMake-built hardware-free fixture; run in native contract CI"]
fn transmit_needs_transmit_mode_and_an_explicit_arm() {
    use canexus_core::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::EventDirection,
    };

    let adapter = load();
    let device = adapter.discover().unwrap()[0];
    let timing = Timing {
        nominal_bitrate: 500_000,
        ..Timing::default()
    };
    let open = |mode, timing| {
        adapter.open_with_mode(
            device,
            timing,
            mode,
            SourceId::new(1),
            ChannelId::new(1),
            ClockDomainId::new(1),
        )
    };
    // Listen-only can never transmit, not even when armed.
    let mut listen = open(OpenMode::ListenOnly, timing).unwrap();
    assert!(!listen.caps().transmit);
    assert!(matches!(listen.arm_tx(), Err(Error::TxUnavailable)));
    assert!(matches!(
        listen.transmit(&classic(0x100, &[1])),
        Err(Error::TxUnavailable)
    ));
    drop(listen);

    let mut port = open(OpenMode::Transmit, timing).unwrap();
    assert!(port.caps().transmit && !port.caps().shared_without_init);
    // Opening never arms.
    assert!(!port.is_tx_armed());
    assert!(matches!(
        port.transmit(&classic(0x100, &[1])),
        Err(Error::TxDisarmed)
    ));
    port.arm_tx().unwrap();
    assert_eq!(
        port.transmit(&classic(0x100, &[1, 2, 3])).unwrap(),
        TxOutcome::Accepted
    );
    let extended = CanFrame::new(
        CanId::extended(0x1abc_def0).unwrap(),
        CanFrameFlags::CLASSIC,
        1,
        &[0x55],
    )
    .unwrap();
    assert_eq!(port.transmit(&extended).unwrap(), TxOutcome::Accepted);
    // The driver echo comes back as a Tx-direction frame.
    let Poll::Frame(echo) = port.poll().unwrap() else {
        panic!("expected echo");
    };
    assert_eq!(echo.direction, EventDirection::Tx);
    assert_eq!(echo.value.data(), &[1, 2, 3]);
    assert_eq!(echo.timestamp.elapsed_ns(), Some(1_000_000));
    let Poll::Frame(echo) = port.poll().unwrap() else {
        panic!("expected echo");
    };
    assert!(echo.value.id().is_extended());
    assert_eq!(echo.value.id().raw(), 0x1abc_def0);
    assert!(matches!(port.poll(), Ok(Poll::Empty)));
    // Driver error paths are explicit and non-fatal.
    assert_eq!(
        port.transmit(&classic(0x7ff, &[])).unwrap(),
        TxOutcome::QueueFull
    );
    assert!(matches!(
        port.transmit(&classic(0x7fe, &[])),
        Err(Error::Driver(77))
    ));
    // A Classic channel refuses FD frames before reaching the driver.
    let fd = CanFrame::new(CanId::standard(1).unwrap(), CanFrameFlags::FD, 0, &[]).unwrap();
    assert!(matches!(port.transmit(&fd), Err(Error::FrameNotSupported)));
    port.disarm_tx();
    assert!(matches!(
        port.transmit(&classic(0x100, &[1])),
        Err(Error::TxDisarmed)
    ));
    port.arm_tx().unwrap();
    assert!(matches!(
        port.transmit(&classic(0x7fd, &[])),
        Err(Error::Driver(status::BUS_OFF))
    ));
    assert!(matches!(port.poll(), Ok(Poll::Empty)));
    assert!(!port.is_tx_armed());
    assert!(matches!(port.arm_tx(), Err(Error::Driver(status::BUS_OFF))));
    assert!(matches!(
        port.transmit(&classic(0x100, &[1])),
        Err(Error::Driver(status::BUS_OFF))
    ));
    port.close().unwrap();
    let mut fresh = open(OpenMode::Transmit, timing).unwrap();
    assert!(!fresh.is_tx_armed());
    fresh.arm_tx().unwrap();
    assert_eq!(
        fresh.transmit(&classic(0x100, &[1])).unwrap(),
        TxOutcome::Accepted
    );
    fresh.close().unwrap();
    assert!(!fresh.is_tx_armed());
    assert!(matches!(fresh.arm_tx(), Err(Error::Closed)));
}

#[test]
#[ignore = "requires the CMake-built hardware-free fixture; run in native contract CI"]
fn channel_owned_by_another_application_is_shared_for_listening_only() {
    let adapter = load();
    let device = adapter.discover().unwrap()[0];
    let shared = Timing {
        nominal_bitrate: 111_111,
        ..Timing::default()
    };
    let open = |mode| {
        adapter.open_with_mode(
            device,
            shared,
            mode,
            SourceId::new(1),
            ChannelId::new(1),
            ClockDomainId::new(1),
        )
    };
    let port = open(OpenMode::ListenOnly).unwrap();
    assert!(port.caps().shared_without_init && !port.caps().transmit);
    drop(port);
    assert!(matches!(
        open(OpenMode::Transmit),
        Err(Error::Driver(status::NO_INIT_ACCESS))
    ));
    assert!(status::describe(status::NO_INIT_ACCESS).is_some());
}

#[test]
#[ignore = "requires the CMake-built hardware-free fixture; run in native contract CI"]
fn scheduler_drives_the_worker_only_after_arming() {
    use std::time::{Duration, Instant};

    use canexus_core::{
        can::CanFrame,
        event::EventDirection,
        ingest::{BatchBudget, BoundedIngest, IngestConfig},
        session::{CaptureSession, FlushClock, SessionConfig},
        time::TimestampOrigin,
        transmit::{TargetKind, TxAuthorization, TxConfig, TxFailure, TxJobSpec, TxScheduler},
    };
    use canexus_hardware::worker::{CaptureWorker, Phase, TxFault, WorkerConfig};

    let adapter = load();
    let device = adapter.discover().unwrap()[0];
    let source = SourceId::new(7);
    let config = SessionConfig {
        ingest: IngestConfig::new(1, 4, 1).unwrap(),
        flush_after: Duration::from_millis(10),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let budget =
        BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap() * 4);
    let session = CaptureSession::start(config, budget, &[source]).unwrap();
    let receiver = session.subscribe(source, 4).unwrap();
    let logical = ChannelId::new(1);
    let mut worker = CaptureWorker::start(
        adapter,
        WorkerConfig {
            device,
            timing: Timing {
                nominal_bitrate: 500_000,
                ..Timing::default()
            },
            mode: OpenMode::Transmit,
            source,
            channel: logical,
            domain: ClockDomainId::new(1),
        },
        session.input(),
    )
    .unwrap();
    let tx = worker.tx();
    assert!(!tx.is_armed());

    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(logical, TargetKind::Physical)
        .unwrap();
    let auth = TxAuthorization::new([logical]).with_allow_physical(true);
    let start = |scheduler: &mut TxScheduler, id: u16| {
        scheduler
            .start(
                TxJobSpec::OneShot {
                    channel: logical,
                    frame: classic(id, &[id as u8]),
                },
                &auth,
                Duration::ZERO,
            )
            .unwrap();
        scheduler.poll(Duration::ZERO).unwrap()
    };

    // Disarmed: the host layer refuses and the scheduler records the failure.
    let request = start(&mut scheduler, 0x10).remove(0);
    assert_eq!(
        tx.submit(request.request, request.frame),
        Err(TxFault::Disarmed)
    );
    scheduler
        .fail(request.request, TxFault::Disarmed.failure())
        .unwrap();

    tx.arm().unwrap();
    assert!(tx.is_armed());
    let ok = start(&mut scheduler, 0x11).remove(0);
    let queue_full = start(&mut scheduler, 0x7ff).remove(0);
    tx.submit(ok.request, ok.frame).unwrap();
    tx.submit(queue_full.request, queue_full.frame).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut reports = Vec::new();
    while reports.len() < 2 && Instant::now() < deadline {
        reports.extend(tx.take_reports(8));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].request, ok.request);
    assert!(reports[0].result.is_ok());
    assert_eq!(reports[1].result, Err(TxFault::QueueFull));
    scheduler
        .confirm(ok.request, Duration::ZERO, TimestampOrigin::Host)
        .unwrap();
    scheduler
        .fail(queue_full.request, reports[1].result.unwrap_err().failure())
        .unwrap();
    assert_eq!(TxFault::BusOff.failure(), TxFailure::BusError);
    assert_eq!(scheduler.pending_requests(), 0);

    // The bus-level echo arrives through the normal capture path.
    let batch = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
    let event = &batch.batch.events()[0];
    assert_eq!(event.direction, EventDirection::Tx);
    assert_eq!(event.value.id().raw(), 0x11);

    // Disarm wins over anything submitted afterwards.
    tx.disarm();
    assert_eq!(tx.submit(ok.request, ok.frame), Err(TxFault::Disarmed));
    let health = worker.health();
    assert_eq!(health.phase, Phase::Running);
    assert!(!health.tx_armed);
    assert_eq!((health.tx_accepted, health.tx_queue_full), (1, 1));
    assert!(health.caps.unwrap().transmit);

    // The real worker must revoke TX at the driver boundary, without waiting
    // for the UI or scheduler to process the fault report.
    tx.arm().unwrap();
    let bus_off = start(&mut scheduler, 0x7fd).remove(0);
    tx.submit(bus_off.request, bus_off.frame).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut reports = Vec::new();
    while reports.is_empty() && Instant::now() < deadline {
        reports.extend(tx.take_reports(8));
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].request, bus_off.request);
    assert_eq!(reports[0].result, Err(TxFault::BusOff));
    scheduler
        .fail(bus_off.request, TxFault::BusOff.failure())
        .unwrap();
    assert!(!tx.is_armed());
    assert_eq!(tx.arm(), Err(TxFault::BusOff));
    assert_eq!(tx.submit(ok.request, ok.frame), Err(TxFault::BusOff));
    assert_eq!(worker.health().phase, Phase::Running);
    worker.stop().unwrap();
    assert_eq!(tx.arm(), Err(TxFault::Disconnected));
    session.stop();
}

#[test]
#[ignore = "requires the CMake-built hardware-free fixture; run in native contract CI"]
fn listen_only_worker_refuses_arming() {
    use canexus_core::ingest::{BatchBudget, BoundedIngest, IngestConfig};
    use canexus_core::session::{CaptureSession, FlushClock, SessionConfig};
    use canexus_hardware::worker::{CaptureWorker, TxFault, WorkerConfig};
    use std::time::Duration;

    let adapter = load();
    let device = adapter.discover().unwrap()[0];
    let config = SessionConfig {
        ingest: IngestConfig::new(1, 4, 1).unwrap(),
        flush_after: Duration::from_millis(10),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let budget = BatchBudget::new(
        BoundedIngest::<canexus_core::can::CanFrame>::batch_bytes(config.ingest).unwrap() * 4,
    );
    let session = CaptureSession::start(config, budget, &[SourceId::new(9)]).unwrap();
    let mut worker = CaptureWorker::start(
        adapter,
        WorkerConfig {
            device,
            timing: Timing {
                nominal_bitrate: 500_000,
                ..Timing::default()
            },
            mode: OpenMode::ListenOnly,
            source: SourceId::new(9),
            channel: ChannelId::new(1),
            domain: ClockDomainId::new(1),
        },
        session.input(),
    )
    .unwrap();
    assert_eq!(worker.tx().arm(), Err(TxFault::RxOnly));
    assert!(!worker.tx().is_available());
    worker.stop().unwrap();
    session.stop();
}
