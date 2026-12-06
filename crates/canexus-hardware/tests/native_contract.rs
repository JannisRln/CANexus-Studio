use std::path::PathBuf;

use canexus_core::{
    event::ChannelId,
    time::{ClockDomainId, TimestampQuality},
    SourceId,
};
use canexus_hardware::{Adapter, Error, Poll, Timing, Vendor};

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
    assert!(matches!(port.poll(), Ok(Poll::Empty)));
    assert!(matches!(port.poll(), Err(Error::Driver(99))));
    assert!(matches!(port.poll(), Err(Error::Faulted)));
    port.close().unwrap();
    port.close().unwrap();
    assert!(matches!(port.poll(), Err(Error::Closed)));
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
    assert_eq!(health.bus_status_reports, 1);
    assert_eq!(health.fault, Some(Fault::Driver(99)));
    assert_eq!(health.close_fault, None);
    assert_eq!(session.stop().sources[0].ingest.accepted_events, 3);
}
