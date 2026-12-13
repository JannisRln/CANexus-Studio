//! Fake-driver tests: the XL function table is implemented by Rust functions
//! over a global scripted state, so the whole backend logic runs without the
//! Vector driver on any platform. Tests are serialised by `SERIAL` because
//! plain function pointers cannot carry per-test state.
#![allow(clippy::too_many_lines)]

use std::collections::VecDeque;
use std::ffi::{c_char, c_uint, c_void};
use std::sync::{Arc, Mutex, MutexGuard};

use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection},
    time::ClockDomainId,
    SourceId,
};

use super::*;
use crate::{Adapter, Channel, Poll, TxOutcome};

static SERIAL: Mutex<()> = Mutex::new(());
static FAKE: Mutex<Fake> = Mutex::new(Fake::new());

struct FakeChannel {
    index: u8,
    serial: u32,
    hw_channel: u8,
    hw_type: u8,
    bus_caps: u32,
    caps: u32,
}

struct Fake {
    calls: Vec<String>,
    channels: Vec<FakeChannel>,
    grant_init: bool,
    fail: Option<(&'static str, XLstatus)>,
    open_drivers: u32,
    close_drivers: u32,
    rx_v3: VecDeque<XLevent>,
    rx_v4: VecDeque<XLcanRxEvent>,
    rx_error: Option<XLstatus>,
    tx_v3: Vec<XLevent>,
    tx_v4: Vec<XLcanTxEvent>,
    tx_result: XLstatus,
    port_args: Option<(XLaccess, u32, u32, u32)>,
    fd_conf: Option<XLcanFdConf>,
    bitrate: Option<u32>,
    output: Option<u8>,
    mode: Option<(i32, i32)>,
}

impl Fake {
    const fn new() -> Self {
        Self {
            calls: Vec::new(),
            channels: Vec::new(),
            grant_init: true,
            fail: None,
            open_drivers: 0,
            close_drivers: 0,
            rx_v3: VecDeque::new(),
            rx_v4: VecDeque::new(),
            rx_error: None,
            tx_v3: Vec::new(),
            tx_v4: Vec::new(),
            tx_result: XL_SUCCESS,
            port_args: None,
            fd_conf: None,
            bitrate: None,
            output: None,
            mode: None,
        }
    }
}

fn fake() -> MutexGuard<'static, Fake> {
    FAKE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records the call and returns the injected failure for it, if any.
fn enter(name: &'static str) -> XLstatus {
    let mut state = fake();
    state.calls.push(name.to_owned());
    match state.fail {
        Some((target, status)) if target == name => status,
        _ => XL_SUCCESS,
    }
}

unsafe extern "system" fn f_open_driver() -> XLstatus {
    fake().open_drivers += 1;
    enter("xlOpenDriver")
}
unsafe extern "system" fn f_close_driver() -> XLstatus {
    fake().close_drivers += 1;
    enter("xlCloseDriver")
}
unsafe extern "system" fn f_get_driver_config(config: *mut XLdriverConfig) -> XLstatus {
    let status = enter("xlGetDriverConfig");
    if status != XL_SUCCESS {
        return status;
    }
    let state = fake();
    let mut out = XLdriverConfig::zeroed();
    out.channelCount = state.channels.len() as u32;
    for (slot, channel) in out.channel.iter_mut().zip(&state.channels) {
        slot.channelIndex = channel.index;
        slot.serialNumber = channel.serial;
        slot.hwChannel = channel.hw_channel;
        slot.hwType = channel.hw_type;
        slot.channelBusCapabilities = channel.bus_caps;
        slot.channelCapabilities = channel.caps;
    }
    // SAFETY: the backend passes a live, writable XLdriverConfig.
    unsafe { config.write(out) };
    XL_SUCCESS
}
unsafe extern "system" fn f_open_port(
    port: *mut XLportHandle,
    name: *const c_char,
    mask: XLaccess,
    permission: *mut XLaccess,
    queue: c_uint,
    version: c_uint,
    bus: c_uint,
) -> XLstatus {
    let status = enter("xlOpenPort");
    if status != XL_SUCCESS {
        return status;
    }
    // SAFETY: the backend passes a NUL-terminated name and live pointers.
    let name = unsafe { std::ffi::CStr::from_ptr(name) };
    assert_eq!(name.to_bytes(), b"CANexus");
    assert_eq!(bus, XL_BUS_TYPE_CAN);
    let mut state = fake();
    state.port_args = Some((mask, queue, version, bus));
    // SAFETY: live out pointers.
    unsafe {
        assert_eq!(*permission, mask, "init access must be requested");
        if !state.grant_init {
            *permission = 0;
        }
        *port = 7;
    }
    XL_SUCCESS
}
unsafe extern "system" fn f_close_port(port: XLportHandle) -> XLstatus {
    assert_eq!(port, 7);
    enter("xlClosePort")
}
unsafe extern "system" fn f_fd_conf(
    _port: XLportHandle,
    _mask: XLaccess,
    conf: *mut XLcanFdConf,
) -> XLstatus {
    // SAFETY: live pointer from the backend.
    fake().fd_conf = Some(unsafe { *conf });
    enter("xlCanFdSetConfiguration")
}
unsafe extern "system" fn f_bitrate(_p: XLportHandle, _m: XLaccess, rate: u32) -> XLstatus {
    fake().bitrate = Some(rate);
    enter("xlCanSetChannelBitrate")
}
unsafe extern "system" fn f_output(_p: XLportHandle, _m: XLaccess, mode: u8) -> XLstatus {
    fake().output = Some(mode);
    enter("xlCanSetChannelOutput")
}
unsafe extern "system" fn f_mode(_p: XLportHandle, _m: XLaccess, tx: i32, txrq: i32) -> XLstatus {
    fake().mode = Some((tx, txrq));
    enter("xlCanSetChannelMode")
}
unsafe extern "system" fn f_activate(
    _p: XLportHandle,
    _m: XLaccess,
    bus: c_uint,
    flags: c_uint,
) -> XLstatus {
    assert_eq!((bus, flags), (XL_BUS_TYPE_CAN, XL_ACTIVATE_NONE));
    enter("xlActivateChannel")
}
unsafe extern "system" fn f_deactivate(_p: XLportHandle, _m: XLaccess) -> XLstatus {
    enter("xlDeactivateChannel")
}
unsafe extern "system" fn f_chip_state(_p: XLportHandle, _m: XLaccess) -> XLstatus {
    enter("xlCanRequestChipState")
}
unsafe extern "system" fn f_can_receive(_p: XLportHandle, event: *mut XLcanRxEvent) -> XLstatus {
    let mut state = fake();
    if let Some(status) = state.rx_error {
        return status;
    }
    match state.rx_v4.pop_front() {
        // SAFETY: live, writable event.
        Some(next) => {
            unsafe { event.write(next) };
            XL_SUCCESS
        }
        None => XL_ERR_QUEUE_IS_EMPTY,
    }
}
unsafe extern "system" fn f_receive(
    _p: XLportHandle,
    count: *mut c_uint,
    event: *mut XLevent,
) -> XLstatus {
    let mut state = fake();
    if let Some(status) = state.rx_error {
        return status;
    }
    match state.rx_v3.pop_front() {
        Some(next) => {
            // SAFETY: live, writable out parameters.
            unsafe {
                assert_eq!(*count, 1);
                event.write(next);
            }
            XL_SUCCESS
        }
        None => XL_ERR_QUEUE_IS_EMPTY,
    }
}
unsafe extern "system" fn f_transmit_ex(
    _p: XLportHandle,
    mask: XLaccess,
    count: c_uint,
    sent: *mut c_uint,
    event: *mut XLcanTxEvent,
) -> XLstatus {
    assert_eq!((mask, count), (1 << 2, 1));
    let mut state = fake();
    if state.tx_result != XL_SUCCESS {
        return state.tx_result;
    }
    // SAFETY: live pointers from the backend.
    unsafe {
        state.tx_v4.push(*event);
        *sent = 1;
    }
    XL_SUCCESS
}
unsafe extern "system" fn f_transmit(
    _p: XLportHandle,
    mask: XLaccess,
    count: *mut c_uint,
    event: *mut c_void,
) -> XLstatus {
    assert_eq!(mask, 1 << 2);
    let mut state = fake();
    if state.tx_result != XL_SUCCESS {
        return state.tx_result;
    }
    // SAFETY: the backend passes one XLevent and a live count.
    unsafe {
        assert_eq!(*count, 1);
        state.tx_v3.push(*event.cast::<XLevent>());
    }
    XL_SUCCESS
}

fn table() -> XlTable {
    XlTable {
        open_driver: f_open_driver,
        close_driver: f_close_driver,
        get_driver_config: f_get_driver_config,
        open_port: f_open_port,
        close_port: f_close_port,
        can_fd_set_configuration: f_fd_conf,
        can_set_channel_bitrate: f_bitrate,
        can_set_channel_output: f_output,
        can_set_channel_mode: f_mode,
        activate_channel: f_activate,
        deactivate_channel: f_deactivate,
        can_receive: f_can_receive,
        receive: f_receive,
        can_transmit_ex: f_transmit_ex,
        can_transmit: f_transmit,
        can_request_chip_state: f_chip_state,
    }
}

/// Starts a serialised test with a fresh fake: channel index 2 (serial 4711,
/// hw channel 1, FD capable) plus a virtual, a LIN-only and a classic CAN one.
fn setup() -> (MutexGuard<'static, ()>, Adapter) {
    let guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut state = fake();
    *state = Fake::new();
    CHIP_REQUEST_INTERVAL_MS.store(500, Ordering::Relaxed);
    let can = XL_BUS_ACTIVE_CAP_CAN | 1;
    let channel = |index, serial, hw_channel, hw_type, bus_caps, caps| FakeChannel {
        index,
        serial,
        hw_channel,
        hw_type,
        bus_caps,
        caps,
    };
    state.channels = vec![
        channel(0, 1, 0, XL_HWTYPE_VIRTUAL, can, 0),
        channel(1, 2, 0, 57, 2 << 16, 0),
        channel(2, 4711, 1, 57, can, XL_CHANNEL_FLAG_CANFD_ISO_SUPPORT),
        channel(3, 4712, 0, 57, can, 0),
    ];
    drop(state);
    let backend = VectorBackend::from_table(table(), Arc::new(Lease::new()));
    (guard, Adapter(Arc::new(backend)))
}

fn calls() -> Vec<String> {
    fake().calls.clone()
}

fn drivers() -> (u32, u32) {
    let state = fake();
    (state.open_drivers, state.close_drivers)
}

fn count(name: &str) -> usize {
    calls().iter().filter(|call| *call == name).count()
}

fn timing_classic() -> Timing {
    Timing {
        nominal_bitrate: 500_000,
        ..Timing::default()
    }
}

fn timing_fd() -> Timing {
    Timing {
        nominal_bitrate: 500_000,
        data_bitrate: 2_000_000,
        clock_hz: 80_000_000,
        nominal_brp: 1,
        nominal_tseg1: 127,
        nominal_tseg2: 32,
        nominal_sjw: 16,
        data_brp: 1,
        data_tseg1: 31,
        data_tseg2: 8,
        data_sjw: 4,
    }
}

fn device(adapter: &Adapter) -> Device {
    adapter
        .discover()
        .unwrap()
        .into_iter()
        .find(|d| d.channel == 2)
        .unwrap()
}

fn open(adapter: &Adapter, timing: Timing, mode: OpenMode) -> Result<Channel, Error> {
    adapter.open_with_mode(
        device(adapter),
        timing,
        mode,
        SourceId::new(1),
        ChannelId::new(1),
        ClockDomainId::new(1),
    )
}

fn v3_msg(id: u32, flags: u16, dlc: u16, data: &[u8], ts: u64) -> XLevent {
    let mut event = XLevent::zeroed();
    event.tag = XL_RECEIVE_MSG;
    event.timeStamp = ts;
    // SAFETY: writing the message member of an all-integer union.
    let msg = unsafe { &mut event.tagData.msg };
    msg.id = id;
    msg.flags = flags;
    msg.dlc = dlc;
    msg.data[..data.len()].copy_from_slice(data);
    event
}

fn v4_msg(tag: u16, id: u32, flags: u32, dlc: u8, data: &[u8], ts: u64) -> XLcanRxEvent {
    let mut event = XLcanRxEvent::zeroed();
    event.tag = tag;
    event.timeStampSync = ts;
    // SAFETY: writing the rx member of an all-integer union.
    let msg = unsafe { &mut event.tagData.canRxOkMsg };
    msg.canId = id;
    msg.msgFlags = flags;
    msg.dlc = dlc;
    msg.data[..data.len()].copy_from_slice(data);
    event
}

fn v4_chip_state(bus: u8) -> XLcanRxEvent {
    let mut event = XLcanRxEvent::zeroed();
    event.tag = XL_CAN_EV_TAG_CHIP_STATE;
    // SAFETY: writing the chip-state member of an all-integer union.
    event.tagData.canChipState.busStatus = bus;
    event
}

fn frame(id: CanId, flags: CanFrameFlags, dlc: u8, data: &[u8]) -> CanFrame {
    CanFrame::new(id, flags, dlc, data).unwrap()
}

fn classic() -> CanFrameFlags {
    CanFrameFlags {
        format: CanFormat::Classic,
        bit_rate_switch: false,
        error_state_indicator: false,
        remote: false,
    }
}

fn next_frame(channel: &mut Channel) -> canexus_core::event::Observed<CanFrame> {
    match channel.poll().unwrap() {
        Poll::Frame(frame) => frame,
        other => panic!("expected a frame, got {other:?}"),
    }
}

#[test]
fn discovery_filters_channels_and_leases_the_driver() {
    let (_guard, adapter) = setup();
    let devices = adapter.discover().unwrap();
    assert_eq!(
        devices,
        vec![
            Device {
                channel: 2,
                device_id: 4711,
                controller: 1,
                capabilities: 1
            },
            Device {
                channel: 3,
                device_id: 4712,
                controller: 0,
                capabilities: 0
            },
        ]
    );
    assert!(devices[0].supports_fd() && !devices[1].supports_fd());
    assert_eq!(drivers(), (1, 1));
}

#[test]
fn discovery_reports_driver_failures() {
    let (_guard, adapter) = setup();
    fake().fail = Some(("xlOpenDriver", 201));
    assert!(matches!(adapter.discover(), Err(Error::Driver(201))));
    assert_eq!(drivers().1, 0);
    fake().fail = Some(("xlGetDriverConfig", 118));
    assert!(matches!(adapter.discover(), Err(Error::Driver(118))));
    assert_eq!(drivers().1, 1, "lease released after failure");
}

#[test]
fn classic_listen_only_open_sequence() {
    let (_guard, adapter) = setup();
    let channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    assert!(!channel.caps().transmit && !channel.caps().shared_without_init);
    let state = fake();
    assert_eq!(
        state.port_args,
        Some((1 << 2, 16384, XL_INTERFACE_VERSION_V3, 1))
    );
    assert_eq!(state.bitrate, Some(500_000));
    assert_eq!(state.output, Some(XL_OUTPUT_MODE_SILENT));
    assert_eq!(state.mode, None, "no TX receipts when listening");
    // The first lease/discovery pair comes from `device()`; the open follows.
    let order: Vec<_> = state.calls.iter().map(String::as_str).collect();
    assert_eq!(
        order[order.len() - 5..],
        [
            "xlOpenPort",
            "xlCanSetChannelBitrate",
            "xlCanSetChannelOutput",
            "xlActivateChannel",
            "xlCanRequestChipState",
        ]
    );
}

#[test]
fn fd_transmit_open_sets_configuration_normal_output_and_receipts() {
    let (_guard, adapter) = setup();
    let channel = open(&adapter, timing_fd(), OpenMode::Transmit).unwrap();
    assert!(channel.caps().transmit);
    let state = fake();
    assert_eq!(
        state.port_args,
        Some((1 << 2, 262_144, XL_INTERFACE_VERSION_V4, 1))
    );
    let conf = state.fd_conf.unwrap();
    assert_eq!(
        (
            conf.arbitrationBitRate,
            conf.sjwAbr,
            conf.tseg1Abr,
            conf.tseg2Abr
        ),
        (500_000, 16, 127, 32)
    );
    assert_eq!(
        (conf.dataBitRate, conf.sjwDbr, conf.tseg1Dbr, conf.tseg2Dbr),
        (2_000_000, 4, 31, 8)
    );
    assert_eq!(state.output, Some(XL_OUTPUT_MODE_NORMAL));
    assert_eq!(state.mode, Some((1, 0)));
    assert_eq!(state.bitrate, None);
}

#[test]
fn open_rejects_bad_timing_and_non_fd_channels_without_touching_the_driver() {
    let (_guard, adapter) = setup();
    let mut timing = timing_fd();
    timing.clock_hz = 40_000_000; // host-valid only if rates match; use 80 MHz check
                                  // Host-side validation fails first (rates no longer match).
    assert!(matches!(
        open(&adapter, timing, OpenMode::ListenOnly),
        Err(Error::InvalidTiming)
    ));
    // Classic-only channel 3 cannot do FD.
    let result = adapter.open_with_mode(
        adapter.discover().unwrap()[1],
        timing_fd(),
        OpenMode::ListenOnly,
        SourceId::new(1),
        ChannelId::new(1),
        ClockDomainId::new(1),
    );
    assert!(matches!(result, Err(Error::InvalidTiming)));
    assert_eq!(count("xlOpenPort"), 0);
}

#[test]
fn backend_rejects_fd_clock_other_than_80_mhz() {
    let (_guard, adapter) = setup();
    let mut timing = timing_fd();
    // 40 MHz clock with brp 1 and the same segments gives other rates, so
    // build a consistent set: nominal 250 kbit/s, data 1 Mbit/s at 40 MHz.
    timing.clock_hz = 40_000_000;
    timing.nominal_bitrate = 250_000;
    timing.data_bitrate = 1_000_000;
    assert!(timing.valid());
    assert!(matches!(
        open(&adapter, timing, OpenMode::ListenOnly),
        Err(Error::Driver(status::BAD_TIMING))
    ));
    assert_eq!(count("xlOpenPort"), 0);
}

#[test]
fn stale_identity_is_not_found_and_releases_the_driver() {
    let (_guard, adapter) = setup();
    let mut stale = device(&adapter);
    stale.device_id += 1;
    let opens = drivers().0;
    let result = adapter.open(
        stale,
        timing_classic(),
        SourceId::new(1),
        ChannelId::new(1),
        ClockDomainId::new(1),
    );
    assert!(matches!(result, Err(Error::Driver(status::NOT_FOUND))));
    assert_eq!(count("xlOpenPort"), 0);
    let (opened, closed) = drivers();
    // The discovery in `device()` leased and released once.
    assert_eq!(opened - opens, closed - 1);
}

#[test]
fn open_failure_closes_the_port_and_releases_the_driver() {
    let (_guard, adapter) = setup();
    fake().fail = Some(("xlActivateChannel", 113));
    let result = open(&adapter, timing_classic(), OpenMode::ListenOnly);
    assert!(matches!(result, Err(Error::Driver(113))));
    assert_eq!(count("xlClosePort"), 1);
    // Discovery helper leased once and the failed open once; both released.
    let (opened, closed) = drivers();
    assert_eq!(opened, closed);
}

#[test]
fn without_init_access_listen_is_shared_and_transmit_is_refused() {
    let (_guard, adapter) = setup();
    fake().grant_init = false;
    let channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    assert!(channel.caps().shared_without_init);
    {
        let state = fake();
        assert_eq!(
            (state.bitrate, state.output, state.mode),
            (None, None, None)
        );
        assert_eq!(
            state
                .calls
                .iter()
                .filter(|c| *c == "xlActivateChannel")
                .count(),
            1
        );
    }
    drop(channel);
    let result = open(&adapter, timing_classic(), OpenMode::Transmit);
    assert!(matches!(result, Err(Error::Driver(status::NO_INIT_ACCESS))));
    let (opened, closed) = drivers();
    assert_eq!(opened, closed);
}

#[test]
fn classic_receive_decoding() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    {
        let mut state = fake();
        state
            .rx_v3
            .push_back(v3_msg(0x123, 0, 2, &[0xaa, 0xbb], 1_000));
        state
            .rx_v3
            .push_back(v3_msg(0x8000_0000 | 0x1234_5678, 0, 12, &[1; 8], 2_000));
        state
            .rx_v3
            .push_back(v3_msg(0x7ff, XL_CAN_MSG_FLAG_REMOTE_FRAME, 8, &[], 3_000));
        state
            .rx_v3
            .push_back(v3_msg(0x100, XL_CAN_MSG_FLAG_TX_COMPLETED, 1, &[9], 4_000));
        state
            .rx_v3
            .push_back(v3_msg(0x100, XL_CAN_MSG_FLAG_TX_REQUEST, 1, &[9], 5_000));
        state
            .rx_v3
            .push_back(v3_msg(0, XL_CAN_MSG_FLAG_ERROR_FRAME, 0, &[], 6_000));
    }
    let first = next_frame(&mut channel);
    assert_eq!(first.value.id().raw(), 0x123);
    assert_eq!(first.value.data(), &[0xaa, 0xbb]);
    assert_eq!(first.direction, EventDirection::Rx);
    assert_eq!(first.timestamp.elapsed_ns(), Some(1_000));
    let second = next_frame(&mut channel);
    assert!(second.value.id().is_extended());
    assert_eq!(second.value.id().raw(), 0x1234_5678);
    assert_eq!(second.value.data(), &[1; 8], "DLC 12 is clamped to 8 bytes");
    let third = next_frame(&mut channel);
    assert!(third.value.flags().remote && third.value.data().is_empty());
    let echo = next_frame(&mut channel);
    assert_eq!(echo.direction, EventDirection::Tx);
    assert!(
        matches!(channel.poll(), Ok(Poll::Other(f)) if f == u32::from(XL_CAN_MSG_FLAG_TX_REQUEST))
    );
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(1))));
    assert!(matches!(channel.poll(), Ok(Poll::Empty)));
}

#[test]
fn classic_overrun_keeps_the_frame_and_reports_next_poll() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    let mut event = v3_msg(0x10, 0, 1, &[5], 10);
    event.flags = XL_EVENT_FLAG_OVERRUN;
    fake().rx_v3.push_back(event);
    assert_eq!(next_frame(&mut channel).value.id().raw(), 0x10);
    assert!(matches!(channel.poll(), Ok(Poll::Overflow(1))));
    assert!(matches!(channel.poll(), Ok(Poll::Empty)));
}

#[test]
fn classic_bus_off_chip_state_blocks_transmit_and_other_events_pass() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::Transmit).unwrap();
    channel.arm_tx().unwrap();
    let mut chip = XLevent::zeroed();
    chip.tag = XL_CHIP_STATE;
    // SAFETY: writing the chip-state member of an all-integer union.
    chip.tagData.chipState.busStatus = 1;
    let mut timer = XLevent::zeroed();
    timer.tag = 8;
    {
        let mut state = fake();
        state.rx_v3.push_back(chip);
        state.rx_v3.push_back(timer);
    }
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(1))));
    assert!(matches!(channel.poll(), Ok(Poll::Other(8))));
    let sample = frame(CanId::standard(1).unwrap(), classic(), 0, &[]);
    assert!(matches!(
        channel.transmit(&sample),
        Err(Error::Driver(status::BUS_OFF))
    ));
    assert!(fake().tx_v3.is_empty());
    // Error-active updates health but cannot clear the measurement TX latch.
    let mut recovered = XLevent::zeroed();
    recovered.tag = XL_CHIP_STATE;
    // SAFETY: as above.
    recovered.tagData.chipState.busStatus = 8;
    fake().rx_v3.push_back(recovered);
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(8))));
    assert!(!channel.is_tx_armed());
    assert!(matches!(
        channel.arm_tx(),
        Err(Error::Driver(status::BUS_OFF))
    ));
    assert!(matches!(
        channel.transmit(&sample),
        Err(Error::Driver(status::BUS_OFF))
    ));
    assert!(fake().tx_v3.is_empty());
}

fn v3_chip(bus: u8, tec: u8, rec: u8, ts: u64) -> XLevent {
    let mut chip = XLevent::zeroed();
    chip.tag = XL_CHIP_STATE;
    chip.timeStamp = ts;
    // SAFETY: writing the chip-state member of an all-integer union.
    chip.tagData.chipState = s_xl_chip_state {
        busStatus: bus,
        txErrorCounter: tec,
        rxErrorCounter: rec,
    };
    chip
}

#[test]
fn classic_health_tracks_active_passive_bus_off_and_error_frames() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    assert_eq!(channel.bus_health(), BusHealth::default());
    let mut error_frame = v3_msg(0, XL_CAN_MSG_FLAG_ERROR_FRAME, 0, &[], 5);
    error_frame.tag = XL_RECEIVE_MSG;
    {
        let mut state = fake();
        state.rx_v3.push_back(v3_chip(8, 0, 0, 100));
        state.rx_v3.push_back(error_frame);
        state.rx_v3.push_back(v3_chip(4, 100, 12, 200));
        state.rx_v3.push_back(v3_chip(2, 140, 12, 300));
        state.rx_v3.push_back(v3_chip(1, 255, 12, 400));
    }
    let expect = |channel: &mut Channel, state, tec, rec, errors, reports, ticks| {
        assert!(matches!(channel.poll(), Ok(Poll::BusStatus(_))));
        let health = channel.bus_health();
        assert_eq!(
            (
                health.state,
                health.tx_errors,
                health.rx_errors,
                health.error_frames,
                health.chip_state_reports,
                health.last_chip_state_ticks
            ),
            (state, tec, rec, errors, reports, Some(ticks))
        );
    };
    expect(&mut channel, BusState::ErrorActive, 0, 0, 0, 1, 100);
    // The error frame leaves the chip state untouched.
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(_))));
    assert_eq!(channel.bus_health().error_frames, 1);
    expect(&mut channel, BusState::ErrorWarning, 100, 12, 1, 2, 200);
    expect(&mut channel, BusState::ErrorPassive, 140, 12, 1, 3, 300);
    expect(&mut channel, BusState::BusOff, 255, 12, 1, 4, 400);
}

#[test]
fn fd_health_maps_chip_state_and_counts_error_events() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_fd(), OpenMode::ListenOnly).unwrap();
    let mut passive = v4_chip_state(2);
    passive.timeStampSync = 77;
    // Writing a Copy field of an all-integer union is safe.
    passive.tagData.canChipState.txErrorCounter = 130;
    passive.tagData.canChipState.rxErrorCounter = 9;
    {
        let mut state = fake();
        state.rx_v4.push_back(passive);
        state
            .rx_v4
            .push_back(v4_msg(XL_CAN_EV_TAG_RX_ERROR, 0, 0, 0, &[], 1));
        state.rx_v4.push_back(v4_msg(
            XL_CAN_EV_TAG_RX_OK,
            1,
            XL_CAN_RXMSG_FLAG_EF,
            1,
            &[0],
            1,
        ));
        state.rx_v4.push_back(v4_chip_state(0x10));
    }
    for _ in 0..3 {
        assert!(matches!(channel.poll(), Ok(Poll::BusStatus(_))));
    }
    let health = channel.bus_health();
    assert_eq!(health.state, BusState::ErrorPassive);
    assert_eq!((health.tx_errors, health.rx_errors), (130, 9));
    assert_eq!(health.error_frames, 2);
    assert_eq!(health.last_chip_state_ticks, Some(77));
    // Unrecognised status bits do not claim a state.
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(_))));
    assert_eq!(channel.bus_health().state, BusState::Unknown);
    // A report without any error bit means no error.
    fake().rx_v4.push_back(v4_chip_state(0));
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(_))));
    assert_eq!(channel.bus_health().state, BusState::ErrorActive);
}

#[test]
fn chip_state_is_requested_periodically_off_the_receive_path() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    // One best-effort request at open; a fast poll loop does not add more.
    assert_eq!(count("xlCanRequestChipState"), 1);
    for _ in 0..50 {
        assert!(matches!(channel.poll(), Ok(Poll::Empty)));
    }
    assert_eq!(count("xlCanRequestChipState"), 1);
    CHIP_REQUEST_INTERVAL_MS.store(0, Ordering::Relaxed);
    for _ in 0..3 {
        assert!(matches!(channel.poll(), Ok(Poll::Empty)));
    }
    assert_eq!(count("xlCanRequestChipState"), 4);
    // Under load the clock is consulted only every CLOCK_CHECK_READS reads.
    {
        let mut state = fake();
        for n in 0..70 {
            state.rx_v3.push_back(v3_msg(0x10, 0, 1, &[1], n));
        }
    }
    for _ in 0..70 {
        assert!(matches!(channel.poll(), Ok(Poll::Frame(_))));
    }
    // 3 empty polls above counted 3 reads; the 64th read overall adds one.
    assert_eq!(count("xlCanRequestChipState"), 5);
    CHIP_REQUEST_INTERVAL_MS.store(500, Ordering::Relaxed);
}

#[test]
fn receive_failure_is_fatal() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    fake().rx_error = Some(XL_ERR_HW_NOT_PRESENT);
    assert!(matches!(
        channel.poll(),
        Err(Error::Driver(s)) if s == u32::from(XL_ERR_HW_NOT_PRESENT as u16)
    ));
    assert!(matches!(channel.poll(), Err(Error::Faulted)));
}

#[test]
fn fd_receive_decoding() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_fd(), OpenMode::ListenOnly).unwrap();
    let payload: Vec<u8> = (0..64).collect();
    let mut overflow = v4_msg(XL_CAN_EV_TAG_RX_OK, 0x55, 0, 1, &[7], 40_000);
    overflow.flagsChip = XL_CAN_QUEUE_OVERFLOW;
    let mut unknown = XLcanRxEvent::zeroed();
    unknown.tag = 1027;
    {
        let mut state = fake();
        state.rx_v4.push_back(v4_msg(
            XL_CAN_EV_TAG_RX_OK,
            XL_CAN_EXT_MSG_ID | 0x1fff_ffff,
            XL_CAN_RXMSG_FLAG_EDL | XL_CAN_RXMSG_FLAG_BRS | XL_CAN_RXMSG_FLAG_ESI,
            15,
            &payload,
            10_000,
        ));
        state
            .rx_v4
            .push_back(v4_msg(XL_CAN_EV_TAG_TX_OK, 0x321, 0, 3, &[1, 2, 3], 20_000));
        state.rx_v4.push_back(v4_msg(
            XL_CAN_EV_TAG_RX_OK,
            0x42,
            XL_CAN_RXMSG_FLAG_RTR,
            12,
            &[],
            30_000,
        ));
        state.rx_v4.push_back(overflow);
        state.rx_v4.push_back(v4_msg(
            XL_CAN_EV_TAG_TX_OK,
            1,
            XL_CAN_RXMSG_FLAG_TE,
            1,
            &[0],
            1,
        ));
        state.rx_v4.push_back(v4_msg(
            XL_CAN_EV_TAG_RX_OK,
            1,
            XL_CAN_RXMSG_FLAG_EF,
            1,
            &[0],
            1,
        ));
        state
            .rx_v4
            .push_back(v4_msg(XL_CAN_EV_TAG_RX_ERROR, 0, 0, 0, &[], 1));
        state.rx_v4.push_back(v4_chip_state(1));
        state.rx_v4.push_back(unknown);
    }
    let fd = next_frame(&mut channel);
    assert!(fd.value.id().is_extended());
    assert_eq!(fd.value.id().raw(), 0x1fff_ffff);
    let flags = fd.value.flags();
    assert!(flags.format == CanFormat::Fd && flags.bit_rate_switch && flags.error_state_indicator);
    assert_eq!(fd.value.data(), payload.as_slice());
    assert_eq!(fd.timestamp.elapsed_ns(), Some(10_000));
    let echo = next_frame(&mut channel);
    assert_eq!(echo.direction, EventDirection::Tx);
    assert_eq!(echo.value.data(), &[1, 2, 3]);
    let rtr = next_frame(&mut channel);
    assert!(rtr.value.flags().remote);
    assert_eq!(rtr.value.dlc(), 8, "classic DLC > 8 is clamped");
    assert_eq!(next_frame(&mut channel).value.id().raw(), 0x55);
    assert!(
        matches!(channel.poll(), Ok(Poll::Overflow(s)) if s == u32::from(XL_CAN_QUEUE_OVERFLOW))
    );
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(s)) if s == XL_CAN_RXMSG_FLAG_TE));
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(s)) if s == XL_CAN_RXMSG_FLAG_EF));
    assert!(
        matches!(channel.poll(), Ok(Poll::BusStatus(s)) if s == u32::from(XL_CAN_EV_TAG_RX_ERROR))
    );
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(1))));
    assert!(matches!(channel.poll(), Ok(Poll::Other(1027))));
    assert!(matches!(channel.poll(), Ok(Poll::Empty)));
}

#[test]
fn classic_transmit_builds_v3_events() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::Transmit).unwrap();
    let sample = frame(
        CanId::extended(0x1abc_def0).unwrap(),
        classic(),
        3,
        &[1, 2, 3],
    );
    assert!(matches!(channel.transmit(&sample), Err(Error::TxDisarmed)));
    channel.arm_tx().unwrap();
    assert_eq!(channel.transmit(&sample).unwrap(), TxOutcome::Accepted);
    let remote = CanFrameFlags {
        remote: true,
        ..classic()
    };
    channel
        .transmit(&frame(CanId::standard(0x7ff).unwrap(), remote, 4, &[]))
        .unwrap();
    let sent = fake().tx_v3.clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].tag, XL_TRANSMIT_MSG);
    // SAFETY: both events were built as message events.
    let (first, second) = unsafe { (sent[0].tagData.msg, sent[1].tagData.msg) };
    assert_eq!(first.id, XL_CAN_EXT_MSG_ID | 0x1abc_def0);
    assert_eq!((first.dlc, first.flags), (3, 0));
    assert_eq!(&first.data[..3], &[1, 2, 3]);
    assert_eq!(second.id, 0x7ff);
    assert_eq!(
        (second.dlc, second.flags),
        (4, XL_CAN_MSG_FLAG_REMOTE_FRAME)
    );
    // FD cannot be sent on a Classic channel.
    let fd = CanFrameFlags {
        format: CanFormat::Fd,
        ..classic()
    };
    assert!(matches!(
        channel.transmit(&frame(CanId::standard(1).unwrap(), fd, 1, &[0])),
        Err(Error::FrameNotSupported)
    ));
}

#[test]
fn fd_transmit_builds_v4_events() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_fd(), OpenMode::Transmit).unwrap();
    channel.arm_tx().unwrap();
    let fd = CanFrameFlags {
        format: CanFormat::Fd,
        bit_rate_switch: true,
        ..classic()
    };
    let data: Vec<u8> = (0..12).collect();
    channel
        .transmit(&frame(CanId::standard(0x321).unwrap(), fd, 9, &data))
        .unwrap();
    channel
        .transmit(&frame(
            CanId::extended(0x99).unwrap(),
            classic(),
            2,
            &[4, 5],
        ))
        .unwrap();
    let sent = fake().tx_v4.clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        (sent[0].tag, sent[0].transId),
        (XL_CAN_EV_TAG_TX_MSG, 0xFFFF)
    );
    // SAFETY: both events were built as message events.
    let (first, second) = unsafe { (sent[0].tagData.canMsg, sent[1].tagData.canMsg) };
    assert_eq!(first.canId, 0x321);
    assert_eq!(
        first.msgFlags,
        XL_CAN_TXMSG_FLAG_EDL | XL_CAN_TXMSG_FLAG_BRS
    );
    assert_eq!(first.dlc, 9);
    assert_eq!(&first.data[..12], data.as_slice());
    assert_eq!(first.data[12], 0);
    assert_eq!(second.canId, XL_CAN_EXT_MSG_ID | 0x99);
    assert_eq!((second.msgFlags, second.dlc), (0, 2));
}

#[test]
fn transmit_queue_full_is_non_blocking_and_disconnect_is_reported() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::Transmit).unwrap();
    channel.arm_tx().unwrap();
    let sample = frame(CanId::standard(1).unwrap(), classic(), 0, &[]);
    fake().tx_result = XL_ERR_QUEUE_IS_FULL;
    assert_eq!(channel.transmit(&sample).unwrap(), TxOutcome::QueueFull);
    fake().tx_result = 255;
    assert!(matches!(channel.transmit(&sample), Err(Error::Driver(255))));
    fake().tx_result = XL_ERR_HW_NOT_PRESENT;
    assert!(matches!(
        channel.transmit(&sample),
        Err(Error::Driver(status::DISCONNECTED))
    ));
    fake().tx_result = XL_SUCCESS;
    assert!(!channel.is_tx_armed());
    assert!(matches!(channel.arm_tx(), Err(Error::Faulted)));
    assert!(matches!(channel.transmit(&sample), Err(Error::Faulted)));
    assert!(matches!(channel.poll(), Err(Error::Faulted)));
    assert!(fake().tx_v3.is_empty());
}

#[test]
fn close_deactivates_closes_the_port_and_releases_the_lease_once() {
    let (_guard, adapter) = setup();
    let mut first = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    let mut second = open(&adapter, timing_fd(), OpenMode::ListenOnly).unwrap();
    // Two channels share one driver lease: only closed after the last user.
    let closes_before = drivers().1;
    first.close().unwrap();
    assert_eq!(drivers().1, closes_before);
    assert_eq!((count("xlDeactivateChannel"), count("xlClosePort")), (1, 1));
    second.close().unwrap();
    assert_eq!(drivers().1, closes_before + 1);
    second.close().unwrap();
    drop(first);
    drop(second);
    assert_eq!((count("xlDeactivateChannel"), count("xlClosePort")), (2, 2));
    let (opened, closed) = drivers();
    assert_eq!(opened, closed);
}

#[test]
fn close_reports_the_first_failure_but_still_releases() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    fake().fail = Some(("xlClosePort", 155));
    assert!(matches!(channel.close(), Err(Error::Driver(155))));
    let (opened, closed) = drivers();
    assert_eq!(opened, closed);
    assert!(matches!(channel.poll(), Err(Error::Closed)));
}

#[test]
fn dll_location_prefers_the_explicit_override() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Environment mutation is process-global; SERIAL keeps this test alone
    // among the fake-driver tests and no other test reads these variables.
    let file = std::env::temp_dir().join("canexus_fake_vxlapi64.dll");
    std::fs::write(&file, b"x").unwrap();
    // SAFETY: serialised by SERIAL; no other thread reads the environment
    // for these variables concurrently.
    unsafe { std::env::set_var(VECTOR_DLL_ENV, &file) };
    assert_eq!(locate_vector_dll(), Some(file.clone()));
    // SAFETY: as above.
    unsafe { std::env::set_var(VECTOR_DLL_ENV, "relative.dll") };
    assert_eq!(locate_vector_dll(), None);
    // SAFETY: as above.
    unsafe { std::env::remove_var(VECTOR_DLL_ENV) };
    let _ = std::fs::remove_file(file);
}

// ---- typed bus events ------------------------------------------------------

use canexus_core::can::bus_event::{CanBusEvent, CanBusState, CanErrorKind};

fn v4_error(tag: u16, code: u8, ts: u64) -> XLcanRxEvent {
    let mut event = XLcanRxEvent::zeroed();
    event.tag = tag;
    event.timeStampSync = ts;
    // SAFETY: writing the error member of an all-integer union.
    event.tagData.canError.errorCode = code;
    event
}

fn v4_chip(bus: u8, tec: u8, rec: u8, ts: u64) -> XLcanRxEvent {
    let mut event = v4_chip_state(bus);
    event.timeStampSync = ts;
    // SAFETY: writing the chip-state member of an all-integer union.
    event.tagData.canChipState.txErrorCounter = tec;
    event.tagData.canChipState.rxErrorCounter = rec;
    event
}

/// Polls once expecting a bus-status report and returns its typed event.
fn bus_event(channel: &mut Channel) -> Option<canexus_core::event::Observed<CanBusEvent>> {
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(_))));
    channel.take_bus_event()
}

#[test]
fn v4_error_frames_carry_code_channel_direction_and_hardware_time() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_fd(), OpenMode::ListenOnly).unwrap();
    {
        let mut state = fake();
        state
            .rx_v4
            .push_back(v4_error(XL_CAN_EV_TAG_RX_ERROR, 3, 1_000));
        state
            .rx_v4
            .push_back(v4_error(XL_CAN_EV_TAG_TX_ERROR, 6, 2_000));
        state
            .rx_v4
            .push_back(v4_error(XL_CAN_EV_TAG_RX_ERROR, 77, 3_000));
        // Error flag on a received message: no class available.
        state.rx_v4.push_back(v4_msg(
            XL_CAN_EV_TAG_RX_OK,
            1,
            XL_CAN_RXMSG_FLAG_EF,
            0,
            &[],
            4_000,
        ));
    }
    let first = bus_event(&mut channel).unwrap();
    assert_eq!(
        first.value,
        CanBusEvent::ErrorFrame {
            kind: CanErrorKind::Stuff
        }
    );
    assert_eq!(first.timestamp.ticks, 1_000);
    assert_eq!(first.timestamp.elapsed_ns(), Some(1_000));
    assert_eq!(first.channel, ChannelId::new(1));
    assert_eq!(first.direction, EventDirection::Rx);
    assert_eq!(first.id.sequence, 0);
    let second = bus_event(&mut channel).unwrap();
    assert_eq!(
        second.value,
        CanBusEvent::ErrorFrame {
            kind: CanErrorKind::Ack
        }
    );
    assert_eq!(second.direction, EventDirection::Tx);
    assert_eq!(second.id.sequence, 1);
    assert_eq!(
        bus_event(&mut channel).unwrap().value,
        CanBusEvent::ErrorFrame {
            kind: CanErrorKind::Unknown(77)
        }
    );
    let flagged = bus_event(&mut channel).unwrap();
    assert_eq!(
        flagged.value,
        CanBusEvent::ErrorFrame {
            kind: CanErrorKind::Unspecified
        }
    );
    assert_eq!(flagged.timestamp.ticks, 4_000);
    // Counters are unchanged by event extraction.
    assert_eq!(channel.bus_health().error_frames, 4);
    // Nothing is pending after the event was taken.
    assert!(channel.take_bus_event().is_none());
}

#[test]
fn v3_error_frame_flag_is_an_unspecified_error_event() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    fake()
        .rx_v3
        .push_back(v3_msg(0, XL_CAN_MSG_FLAG_ERROR_FRAME, 0, &[], 55));
    let event = bus_event(&mut channel).unwrap();
    assert_eq!(
        event.value,
        CanBusEvent::ErrorFrame {
            kind: CanErrorKind::Unspecified
        }
    );
    assert_eq!(event.timestamp.ticks, 55);
}

#[test]
fn state_transitions_are_reported_in_order_with_counters_and_stay_silent_when_repeated() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_fd(), OpenMode::ListenOnly).unwrap();
    {
        let mut state = fake();
        // Baseline: the first normal report is not a transition.
        state.rx_v4.push_back(v4_chip(8, 0, 0, 10));
        state.rx_v4.push_back(v4_chip(4, 100, 5, 20));
        // Periodic reply repeating the state with moved counters: silent.
        state.rx_v4.push_back(v4_chip(4, 110, 5, 25));
        state.rx_v4.push_back(v4_chip(2, 128, 5, 30));
        state.rx_v4.push_back(v4_chip(1, 255, 5, 40));
        // Unrecognised bits never claim a state.
        state.rx_v4.push_back(v4_chip(0x10, 0, 0, 45));
        state.rx_v4.push_back(v4_chip(8, 0, 0, 50));
    }
    assert!(bus_event(&mut channel).is_none());
    let seen: Vec<_> = (0..6)
        .map(|_| bus_event(&mut channel).map(|e| (e.timestamp.ticks, e.value)))
        .collect();
    let change = |state, tec, rec| CanBusEvent::StateChange { state, tec, rec };
    assert_eq!(
        seen,
        [
            Some((20, change(CanBusState::ErrorWarning, 100, 5))),
            None,
            Some((30, change(CanBusState::ErrorPassive, 128, 5))),
            Some((40, change(CanBusState::BusOff, 255, 5))),
            None,
            Some((50, change(CanBusState::ErrorActive, 0, 0))),
        ]
    );
}

#[test]
fn a_channel_that_starts_in_passive_reports_it_as_the_first_event() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::ListenOnly).unwrap();
    fake().rx_v3.push_back(v3_chip(2, 130, 0, 7));
    let event = bus_event(&mut channel).unwrap();
    assert_eq!(
        event.value,
        CanBusEvent::StateChange {
            state: CanBusState::ErrorPassive,
            tec: 130,
            rec: 0
        }
    );
}

#[test]
fn bus_events_do_not_disturb_health_frames_or_bus_off_transmit_blocking() {
    let (_guard, adapter) = setup();
    let mut channel = open(&adapter, timing_classic(), OpenMode::Transmit).unwrap();
    channel.arm_tx().unwrap();
    {
        let mut state = fake();
        state.rx_v3.push_back(v3_chip(1, 255, 0, 5));
        state.rx_v3.push_back(v3_msg(0x10, 0, 1, &[1], 6));
    }
    // The event is not consumed by the health path: health already counts it.
    assert!(matches!(channel.poll(), Ok(Poll::BusStatus(1))));
    assert_eq!(channel.bus_health().state, BusState::BusOff);
    assert!(channel.take_bus_event().is_some());
    let sample = frame(CanId::standard(1).unwrap(), classic(), 0, &[]);
    assert!(matches!(
        channel.transmit(&sample),
        Err(Error::Driver(status::BUS_OFF))
    ));
    // A data frame after the event is a normal frame, with no stale event.
    let received = next_frame(&mut channel);
    assert_eq!(received.value.data(), &[1]);
    assert!(channel.take_bus_event().is_none());
}

#[test]
fn worker_hands_events_over_in_order_and_counts_what_the_bounded_queue_drops() {
    use std::time::Duration;

    use canexus_core::{
        ingest::{BatchBudget, BoundedIngest, IngestConfig},
        session::{CaptureSession, FlushClock, SessionConfig},
    };

    use crate::worker::{CaptureWorker, WorkerConfig, BUS_EVENT_CAPACITY};

    let (_guard, adapter) = setup();
    let device = device(&adapter);
    let total = BUS_EVENT_CAPACITY + 40;
    {
        let mut state = fake();
        for index in 0..total {
            state
                .rx_v4
                .push_back(v4_error(XL_CAN_EV_TAG_RX_ERROR, 3, index as u64 + 1));
        }
    }
    let source = SourceId::new(9);
    let config = SessionConfig {
        ingest: IngestConfig::new(1, 4, 1).unwrap(),
        flush_after: Duration::from_millis(10),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let budget =
        BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap() * 4);
    let session = CaptureSession::start(config, budget, &[source]).unwrap();
    let mut worker = CaptureWorker::start(
        adapter,
        WorkerConfig {
            device,
            timing: timing_fd(),
            mode: OpenMode::ListenOnly,
            source,
            channel: ChannelId::new(3),
            domain: ClockDomainId::new(1),
        },
        session.input(),
    )
    .unwrap();
    // Nobody drains while the worker consumes the scripted queue, so it
    // overflows the hand-off queue deterministically.
    let began = std::time::Instant::now();
    while !fake().rx_v4.is_empty() && began.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(50));
    let mut ticks = Vec::new();
    worker.drain_bus_events(usize::MAX, |event| {
        assert_eq!(event.channel, ChannelId::new(3));
        ticks.push(event.timestamp.ticks);
    });
    assert_eq!(ticks.len(), BUS_EVENT_CAPACITY);
    assert!(ticks.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(worker.bus_events_dropped(), 40);
    assert_eq!(worker.health().bus.error_frames, total as u64);
    worker.stop().unwrap();
    session.stop();
}
