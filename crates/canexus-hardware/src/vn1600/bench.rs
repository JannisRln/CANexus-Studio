//! Experimental VN1640A firmware transport and Classic CAN receive lifecycle.
//!
//! Protocol evidence: jcan revision 6c3a87f1c23b1ddb5b4d4b2acfd2d86f339a5eeb.
//! No firmware is bundled; no flash/update protocol is implemented. A real
//! transport must be explicitly opted into on an isolated bench. The original
//! VN1630 and VN1630A are not supported by this protocol.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFormat,
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::IngestError,
    session::{CaptureInput, SessionError},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

use super::{
    protocol::{Decoder, Event, WireError},
    Model, UsbDevice,
};

const BOOT: u32 = 0x10041;
const MAIN: u32 = 0x10040;
const FPGA: u32 = 0x20001;
const INFO: u32 = 0x20002;
const RX_MODE: u32 = 0x20007;
const TRANSCEIVERS: u32 = 0x2002e;
const START: u32 = 0x2002b;
const CLOCK: u32 = 0x30013;
const DEFAULT_CONFIG: u32 = 0x30016;
const OUTPUT: u32 = 0x30003;
const TIMING: u32 = 0x30010;
const TRANSCEIVER: u32 = 0x1e0001;
const ACTIVATE: u32 = 0x30001;
const DEACTIVATE: u32 = 0x30002;
const CHUNK: usize = 972;
const COMMAND_CAPACITY: usize = 1000;
pub const MAX_IMAGE: usize = 16 * 1024 * 1024;

/// Operator-provided model-specific images. The caller must establish their
/// provenance and suitability; matching metadata does not authenticate bytes.
#[derive(Clone, Copy)]
pub struct Firmware<'a> {
    pub serial: &'a str,
    pub bcd_device: u16,
    pub main: &'a [u8],
    pub fpga: &'a [u8],
}

/// Explicit Classic CAN timing, checked against the clock read from the device.
#[derive(Clone, Copy, Debug)]
pub struct ClassicTiming {
    pub bitrate: u32,
    pub brp: u32,
    pub tseg1: u32,
    pub tseg2: u32,
    pub sjw: u32,
}

impl ClassicTiming {
    pub fn valid(self, clock: u32) -> bool {
        let divisor = u128::from(self.brp) * (1 + u128::from(self.tseg1) + u128::from(self.tseg2));
        self.bitrate > 0
            && self.bitrate <= 1_000_000
            && self.brp > 0
            && self.tseg1 > 0
            && self.tseg2 > 0
            && self.sjw > 0
            && self.sjw <= self.tseg2
            && u128::from(clock) == divisor * u128::from(self.bitrate)
    }
}

/// One explicitly mapped physical CAN channel. Use a fresh source/domain.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub physical_channel: u8,
    pub timing: ClassicTiming,
    pub source: SourceId,
    pub channel: ChannelId,
    pub domain: ClockDomainId,
    pub duration: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransportError {
    Usb(i32),
    ShortTransfer,
    Async(AsyncError),
}

/// Async USB errors preserve the distinction between timeout and device loss.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AsyncError {
    Timeout,
    Cancelled,
    Stall,
    Disconnected,
    Fault,
    InvalidArgument,
    Unknown(u32),
    PendingTransfer,
    UnreapedTransfer,
    UnconfirmedDeactivation,
}

/// Transfer completions discarded or unresolved when the receive queue stops.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DrainReport {
    pub discarded_bytes: u64,
    pub failed_completions: u64,
    pub unreaped_transfers: usize,
}

/// Bounded transport on a dedicated service thread, never the UI.
pub trait Transport {
    fn exchange(&mut self, request: &[u8], response: &mut [u8]) -> Result<usize, TransportError>;

    /// A timeout with no bytes returns zero; a timeout with bytes returns
    /// the received prefix, not a dropped transfer.
    fn read_events(&mut self, response: &mut [u8]) -> Result<usize, TransportError>;

    fn settle(&mut self, duration: Duration);

    /// Prequeue RX requests before activation when the transport supports it.
    fn begin_capture(&mut self) -> Result<(), TransportError> {
        Ok(())
    }

    /// Cancel/reap outstanding requests after deactivation or startup failure.
    fn finish_capture(&mut self) -> DrainReport {
        DrainReport::default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fault {
    UnsupportedDevice,
    FirmwareIdentity,
    InvalidImage,
    InvalidConfig,
    Cancelled,
    Transport(TransportError),
    Protocol(WireError),
    ClockUnavailable,
    StartupEventMissing,
    Session(SessionError),
    SequenceExhausted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Failure {
    /// Command ID, or zero for local validation/receive.
    pub command: u32,
    pub fault: Fault,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Stats {
    pub main_bytes: u64,
    pub fpga_bytes: u64,
    pub clock_hz: Option<u32>,
    pub classic_received: u64,
    pub submitted: u64,
    pub rejected: u64,
    pub unverified_fd: u64,
    pub other_channels: u64,
    pub other_events: u64,
    pub last_other_tag: Option<u16>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Outcome {
    pub stats: Stats,
    pub fault: Option<Failure>,
    pub deactivate_fault: Option<Failure>,
    pub rx_cleanup: DrainReport,
}

/// Validates all local prerequisites before opening a native device.
pub fn validate(device: &UsbDevice, firmware: &Firmware<'_>, config: Config) -> Result<(), Fault> {
    if device.model != Model::Vn1640A || device.pid != 0x1073 {
        return Err(Fault::UnsupportedDevice);
    }
    if firmware.serial.is_empty()
        || device.serial.as_deref() != Some(firmware.serial)
        || device.bcd_device != Some(firmware.bcd_device)
    {
        return Err(Fault::FirmwareIdentity);
    }
    if [firmware.main, firmware.fpga]
        .iter()
        .any(|image| image.is_empty() || image.len() > MAX_IMAGE)
    {
        return Err(Fault::InvalidImage);
    }
    if config.physical_channel >= 4
        || config.duration.is_zero()
        || config.timing.bitrate == 0
        || config.timing.bitrate > 1_000_000
        || config.timing.brp == 0
        || config.timing.tseg1 == 0
        || config.timing.tseg2 == 0
        || config.timing.sjw == 0
        || config.timing.sjw > config.timing.tseg2
    {
        return Err(Fault::InvalidConfig);
    }
    Ok(())
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn get32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn request(command: u32, length: usize) -> [u8; COMMAND_CAPACITY] {
    let mut buffer = [0; COMMAND_CAPACITY];
    put32(&mut buffer, 0, length as u32);
    put32(&mut buffer, 4, command);
    buffer
}

fn fail(command: u32, fault: Fault) -> Failure {
    Failure { command, fault }
}

fn cancelled(cancel: &AtomicBool, command: u32) -> Result<(), Failure> {
    if cancel.load(Ordering::Acquire) {
        Err(fail(command, Fault::Cancelled))
    } else {
        Ok(())
    }
}

fn exchange(
    transport: &mut impl Transport,
    request: &[u8],
    response: &mut [u8; COMMAND_CAPACITY],
) -> Result<usize, Failure> {
    let command = get32(request, 4);
    let count = transport
        .exchange(request, &mut response[..request.len()])
        .map_err(|error| fail(command, Fault::Transport(error)))?;
    if count < 16 || count > request.len() || !count.is_multiple_of(4) {
        return Err(fail(command, Fault::Protocol(WireError::InvalidSize)));
    }
    if get32(response, 0) as usize != count {
        return Err(fail(command, Fault::Protocol(WireError::InvalidSize)));
    }
    if get32(response, 4) != command {
        return Err(fail(command, Fault::Protocol(WireError::WrongCommand)));
    }
    let status = get32(response, 12);
    if status != 0 {
        return Err(fail(
            command,
            Fault::Protocol(WireError::DeviceStatus(status)),
        ));
    }
    Ok(count)
}

fn command(
    transport: &mut impl Transport,
    cancel: &AtomicBool,
    id: u32,
    length: usize,
    fill: impl FnOnce(&mut [u8]),
) -> Result<(), Failure> {
    cancelled(cancel, id)?;
    let mut buffer = request(id, length);
    fill(&mut buffer[..length]);
    exchange(transport, &buffer[..length], &mut [0; COMMAND_CAPACITY])?;
    Ok(())
}

fn download(
    transport: &mut impl Transport,
    cancel: &AtomicBool,
    id: u32,
    image: &[u8],
    accepted: &mut u64,
) -> Result<(), Failure> {
    for (index, chunk) in image.chunks(CHUNK).enumerate() {
        cancelled(cancel, id)?;
        let offset = index * CHUNK;
        let size = (28 + chunk.len()).next_multiple_of(4);
        let mut buffer = request(id, size);
        put32(
            &mut buffer,
            16,
            u32::from(offset + chunk.len() == image.len()),
        );
        put32(&mut buffer, 20, offset as u32);
        put32(&mut buffer, 24, chunk.len() as u32);
        buffer[28..28 + chunk.len()].copy_from_slice(chunk);
        exchange(transport, &buffer[..size], &mut [0; COMMAND_CAPACITY])?;
        *accepted += chunk.len() as u64;
    }
    Ok(())
}

fn initialize(
    transport: &mut impl Transport,
    cancel: &AtomicBool,
    firmware: &Firmware<'_>,
    config: Config,
    stats: &mut Stats,
) -> Result<(), Failure> {
    command(transport, cancel, BOOT, 136, |_| {})?;
    download(
        transport,
        cancel,
        MAIN,
        firmware.main,
        &mut stats.main_bytes,
    )?;
    transport.settle(Duration::from_millis(1000));
    // No retry after an ambiguous USB response. Start a fresh bench session
    // rather than consuming a stale command response.
    command(transport, cancel, INFO, 156, |_| {})?;
    download(
        transport,
        cancel,
        FPGA,
        firmware.fpga,
        &mut stats.fpga_bytes,
    )?;
    command(transport, cancel, INFO, 156, |_| {})?;
    command(transport, cancel, RX_MODE, 24, |buf| put32(buf, 16, 1))?;
    command(transport, cancel, TRANSCEIVERS, 16, |_| {})?;
    let mut startup = [0; 4096];
    let mut seen = false;
    for _ in 0..100 {
        cancelled(cancel, TRANSCEIVERS)?;
        let count = transport
            .read_events(&mut startup)
            .map_err(|error| fail(TRANSCEIVERS, Fault::Transport(error)))?;
        if count > startup.len() {
            return Err(fail(
                TRANSCEIVERS,
                Fault::Transport(TransportError::ShortTransfer),
            ));
        }
        if count != 0 {
            seen = true;
            break;
        }
    }
    if !seen {
        return Err(fail(TRANSCEIVERS, Fault::StartupEventMissing));
    }
    command(transport, cancel, START, 16, |_| {})?;

    cancelled(cancel, CLOCK)?;
    let mut response = [0; COMMAND_CAPACITY];
    let count = exchange(transport, &request(CLOCK, 144)[..144], &mut response)?;
    if count < 20 {
        return Err(fail(CLOCK, Fault::ClockUnavailable));
    }
    let clock = get32(&response, 16);
    if clock == 0 {
        return Err(fail(CLOCK, Fault::ClockUnavailable));
    }
    stats.clock_hz = Some(clock);
    if !config.timing.valid(clock) {
        return Err(fail(TIMING, Fault::InvalidConfig));
    }
    let channel = u32::from(config.physical_channel);
    command(transport, cancel, DEFAULT_CONFIG, 104, |buf| {
        buf[17] = config.physical_channel;
    })?;
    // Reference constant OUTPUT_MODE_SILENT = 2. Actual absence of ACKs
    // must still be verified on a bench. Never request normal output mode.
    command(transport, cancel, OUTPUT, 28, |buf| {
        put32(buf, 16, channel);
        put32(buf, 20, 2);
    })?;
    command(transport, cancel, TIMING, 104, |buf| {
        put32(buf, 16, channel);
        put32(buf, 20, config.timing.bitrate);
        put32(buf, 24, config.timing.sjw);
        put32(buf, 28, config.timing.tseg1);
        put32(buf, 32, config.timing.tseg2);
        put32(buf, 64, 1);
    })?;
    command(transport, cancel, TRANSCEIVER, 24, |buf| {
        put32(buf, 16, channel);
        put32(buf, 20, 9);
    })?;
    Ok(())
}

fn capture(
    transport: &mut impl Transport,
    cancel: &AtomicBool,
    config: Config,
    input: &CaptureInput,
    stats: &mut Stats,
) -> Result<(), Failure> {
    let mut decoder = Decoder::default();
    let mut buffer = [0; 16 * 1024];
    let start = Instant::now();
    let generation = input.generation();
    let mut sequence = 0u64;
    while !cancel.load(Ordering::Acquire) && start.elapsed() < config.duration {
        let count = transport
            .read_events(&mut buffer)
            .map_err(|error| fail(0, Fault::Transport(error)))?;
        if count > buffer.len() {
            return Err(fail(0, Fault::Transport(TransportError::ShortTransfer)));
        }
        if count == 0 {
            continue;
        }
        let ticks = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let mut fault = None;
        decoder
            .feed(&buffer[..count], |event, _| {
                if fault.is_some() {
                    return;
                }
                let Event::Receive(frame) = event else {
                    if let Event::Other { tag, .. } = event {
                        stats.other_events = stats.other_events.saturating_add(1);
                        stats.last_other_tag = Some(tag);
                    }
                    return;
                };
                if frame.channel != config.physical_channel {
                    stats.other_channels = stats.other_channels.saturating_add(1);
                    return;
                }
                if frame.format() == CanFormat::Fd {
                    // The reference has no ESI interpretation. Do not invent it.
                    stats.unverified_fd = stats.unverified_fd.saturating_add(1);
                    return;
                }
                stats.classic_received = stats.classic_received.saturating_add(1);
                let Some(next) = sequence.checked_add(1) else {
                    fault = Some(Fault::SequenceExhausted);
                    return;
                };
                let value = match frame.to_core(None) {
                    Ok(value) => value,
                    Err(error) => {
                        fault = Some(Fault::Protocol(error));
                        return;
                    }
                };
                let observation = Observed {
                    id: RawEventId {
                        source: config.source,
                        sequence,
                    },
                    channel: config.channel,
                    timestamp: EventTimestamp::new(
                        ticks,
                        config.domain,
                        TimestampResolution::new(1, 1).unwrap(),
                        TimestampOrigin::Host,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value,
                };
                sequence = next;
                match input.submit(generation, observation) {
                    Ok(()) => stats.submitted = stats.submitted.saturating_add(1),
                    Err(SessionError::Ingest(
                        IngestError::BatchBudgetExhausted | IngestError::BatchAllocationFailed,
                    )) => stats.rejected = stats.rejected.saturating_add(1),
                    Err(error) => {
                        stats.rejected = stats.rejected.saturating_add(1);
                        fault = Some(Fault::Session(error));
                    }
                }
            })
            .map_err(|error| fail(0, Fault::Protocol(error)))?;
        if let Some(error) = fault {
            return Err(fail(0, error));
        }
    }
    decoder
        .finish()
        .map_err(|error| fail(0, Fault::Protocol(error)))
}

/// Executes the candidate protocol against a caller-supplied transport.
/// Firmware and configuration are checked before any transport operation.
/// The real USB entry point additionally requires explicit unsafe bench opt-in.
pub fn run(
    transport: &mut impl Transport,
    device: &UsbDevice,
    firmware: &Firmware<'_>,
    config: Config,
    input: &CaptureInput,
    cancel: &AtomicBool,
) -> Outcome {
    let mut outcome = Outcome::default();
    if let Err(error) = validate(device, firmware, config) {
        outcome.fault = Some(fail(0, error));
        return outcome;
    }
    if let Err(error) = initialize(transport, cancel, firmware, config, &mut outcome.stats) {
        outcome.fault = Some(error);
        outcome.rx_cleanup = transport.finish_capture();
        return outcome;
    }
    if let Err(error) = cancelled(cancel, ACTIVATE) {
        outcome.fault = Some(error);
        outcome.rx_cleanup = transport.finish_capture();
        return outcome;
    }
    if let Err(error) = transport.begin_capture() {
        outcome.fault = Some(fail(0, Fault::Transport(error)));
        outcome.rx_cleanup = transport.finish_capture();
        return outcome;
    }
    let channel = u32::from(config.physical_channel);
    // Even an ambiguous activation failure gets a best-effort deactivation.
    let result = command(transport, cancel, ACTIVATE, 24, |buf| {
        put32(buf, 16, channel)
    })
    .and_then(|()| capture(transport, cancel, config, input, &mut outcome.stats));
    outcome.fault = result.err();
    let cleanup = AtomicBool::new(false);
    outcome.deactivate_fault = command(transport, &cleanup, DEACTIVATE, 24, |buf| {
        put32(buf, 16, channel)
    })
    .err();
    outcome.rx_cleanup = transport.finish_capture();
    outcome
}
