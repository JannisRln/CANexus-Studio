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
