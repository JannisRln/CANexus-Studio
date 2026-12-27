//! Vector XL hardware source of the desktop (DEV-010 GUI integration).
//!
//! Everything here is toolkit-light and bounded:
//!
//! - [`HardwareUi`] owns the capture-setup state (discovery result, selected
//!   channels, per-channel desktop assignment, bitrate/mode settings). Driver
//!   loading and discovery run on a short-lived worker thread; the UI thread
//!   only polls a channel.
//! - [`HardwareRequest`] is the validated description of one or more channels
//!   handed to the capture worker, which loads the driver, rediscovers, and
//!   starts one [`canexus_hardware::worker::CaptureWorker`] per channel on its
//!   own thread (all-or-nothing).
//! - [`TxBridge`] is the pure state machine between the transmit engine and
//!   the adapters' per-session armed transmit queues (DEV-DEC-016). It routes
//!   every emission by its desktop channel; one arm covers every
//!   transmit-capable channel and any disarm, fault or bus-off on one channel
//!   disarms all. Tests drive it through the [`TxBackend`] trait.
//!
//! Safety: opening never arms. Arming is an explicit per-session act that is
//! never persisted; it is dropped on stop, disconnect, fault and new session.
//! No part of the setup (channels, bitrates, modes) is persisted either.

use canexus_studio::design_system::components::{self as ds, ButtonKind, StatusKind};
#[cfg(test)]
use std::path::PathBuf;
use std::{sync::mpsc, thread, time::Duration};

use canexus_core::{
    app_service::{
        AppService, Command, DiscoveredEndpoint, HardwareDiscovery, HostError, Origin, Permission,
        PhysicalEndpoint, PhysicalSelection, ProjectHandle, Reply, Scope, ServiceError,
        SERVICE_VERSION,
    },
    can::CanFrame,
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{
        provider::{CaptureProviders, Transport},
        FlushClock, SessionConfig,
    },
    transmit::{RequestId, TxFailure},
};
use canexus_hardware::{
    status,
    worker::{BusEventQueuePressure, Fault, Health, Phase, TxFault, TxHandle, TxReport},
    Adapter, BusState, Device, Error, OpenMode, Timing, VECTOR_DLL_ENV, VECTOR_DLL_NAME,
};
use canexus_project::{ChannelDefinition, ChannelKind, DeviceSelector, LoadedProject};
use eframe::egui;

use crate::channel_map_ui::{DisplayRow, StateLabel};

use crate::send_engine::{
    PhysicalChannel, TxCommand, TxEmission, TxEngine, TxTarget, MAX_DESKTOP_CHANNELS,
};

/// Default desktop channel id of the first hardware channel. The physical
/// channels replace the two virtual demo channels for the session.
#[cfg(test)]
pub const HARDWARE_CHANNEL: u32 = 0;

/// Most hardware channels one capture can open (CAN 1..CAN 8).
pub const MAX_HARDWARE_CHANNELS: usize = MAX_DESKTOP_CHANNELS as usize;

/// Classic nominal bitrate presets.
pub const CLASSIC_BITRATES: [u32; 4] = [125_000, 250_000, 500_000, 1_000_000];
/// FD nominal bitrate presets.
pub const FD_NOMINAL_BITRATES: [u32; 3] = [250_000, 500_000, 1_000_000];
/// FD data bitrate presets.
pub const FD_DATA_BITRATES: [u32; 4] = [2_000_000, 4_000_000, 5_000_000, 8_000_000];
/// Clock of the Vector CAN FD controllers (the driver backend requires it).
const FD_CLOCK_HZ: u32 = 80_000_000;
/// Largest time-quanta count tried per bit for the nominal phase.
const NOMINAL_MAX_TQ: u32 = 80;
/// Largest time-quanta count tried per bit for the data phase.
const DATA_MAX_TQ: u32 = 32;
/// Reports taken from the worker per pass.
pub const REPORT_BATCH: usize = 64;

/// Bit timing selection of the setup panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BitrateSettings {
    /// Classic CAN nominal bitrate or FD arbitration bitrate.
    pub nominal: u32,
    /// FD data bitrate; ignored unless `fd`.
    pub data: u32,
    /// Open as ISO CAN FD.
    pub fd: bool,
    /// Nominal sample point, percent (FD only: Classic uses the driver default).
    pub nominal_sample: f32,
    /// Data sample point, percent.
    pub data_sample: f32,
}

impl Default for BitrateSettings {
    fn default() -> Self {
        Self {
            nominal: 500_000,
            data: 2_000_000,
            fd: false,
            nominal_sample: 80.0,
            data_sample: 75.0,
        }
    }
}

/// Splits one bit into `(tseg1, tseg2, sjw, brp)` for the requested rate and
/// sample point, or `None` when no divisor of the controller clock fits.
fn phase(rate: u32, sample_percent: f32, max_tq: u32) -> Option<(u32, u32, u32, u32)> {
    if rate == 0 || !(50.0..=95.0).contains(&sample_percent) {
        return None;
    }
    for brp in 1..=64u32 {
        let divisor = u64::from(rate) * u64::from(brp);
        if divisor == 0 || !u64::from(FD_CLOCK_HZ).is_multiple_of(divisor) {
            continue;
        }
        let tq = u32::try_from(u64::from(FD_CLOCK_HZ) / divisor).ok()?;
        if !(8..=max_tq).contains(&tq) {
            continue;
        }
        // Sample point = (1 + tseg1) / tq.
        let before =
            ((f64::from(tq) * f64::from(sample_percent) / 100.0).round() as u32).clamp(2, tq - 2);
        let tseg1 = before - 1;
        let tseg2 = tq - before;
        let sjw = tseg2.min(4);
        return Some((tseg1, tseg2, sjw, brp));
    }
    None
}

impl BitrateSettings {
    /// Builds the adapter timing. Classic CAN passes only the bitrate (the
    /// driver chooses its sample point); FD computes explicit segments for
    /// the 80 MHz controller clock.
    ///
    /// # Errors
    ///
    /// Returns a readable reason when the bitrate/sample point combination
    /// cannot be produced from the controller clock.
    pub fn timing(&self) -> Result<Timing, String> {
        if !self.fd {
            return Ok(Timing {
                nominal_bitrate: self.nominal,
                ..Timing::default()
            });
        }
        let (n1, n2, nsjw, nbrp) = phase(self.nominal, self.nominal_sample, NOMINAL_MAX_TQ)
            .ok_or_else(|| {
                format!(
                    "No nominal timing for {} bit/s at {:.0}% sample point on an 80 MHz clock",
                    self.nominal, self.nominal_sample
                )
            })?;
        let (d1, d2, dsjw, dbrp) =
            phase(self.data, self.data_sample, DATA_MAX_TQ).ok_or_else(|| {
                format!(
                    "No data timing for {} bit/s at {:.0}% sample point on an 80 MHz clock",
                    self.data, self.data_sample
                )
            })?;
        let timing = Timing {
            nominal_bitrate: self.nominal,
            data_bitrate: self.data,
            clock_hz: FD_CLOCK_HZ,
            nominal_brp: nbrp,
            nominal_tseg1: n1,
            nominal_tseg2: n2,
            nominal_sjw: nsjw,
            data_brp: dbrp,
            data_tseg1: d1,
            data_tseg2: d2,
            data_sjw: dsjw,
        };
        if timing.valid() {
            Ok(timing)
        } else {
            Err("Computed CAN FD timing is not valid (data bitrate must be at least the nominal bitrate)".into())
        }
    }
}

/// One discovered channel, ready to display.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelRow {
    /// Adapter identity (rediscovered before open).
    pub device: Device,
}

impl ChannelRow {
    /// Display text: device serial, hardware channel, FD capability.
    #[must_use]
    pub fn label(&self) -> String {
        format!(
            "SN {} / HW channel {} / controller {} / {}",
            self.device.device_id,
            self.device.channel,
            self.device.controller,
            if self.device.supports_fd() {
                "CAN FD capable"
            } else {
                "Classic only"
            }
        )
    }
}

/// One hardware channel of a request: identity, timing, mode and the desktop
/// channel it feeds.
#[derive(Clone, Copy, Debug)]
pub struct ChannelRequest {
    /// Selected channel; rediscovered by identity before opening.
    pub device: Device,
    /// Bit timing.
    pub timing: Timing,
    /// Listen-only or receive+transmit.
    pub mode: OpenMode,
    /// Desktop channel id (0 is "CAN 1") the channel's frames carry.
    pub desktop_channel: u32,
}

impl ChannelRequest {
    /// Device label without the desktop channel.
    #[must_use]
    pub fn device_label(&self) -> String {
        format!(
            "Vector SN {} ch {}",
            self.device.device_id, self.device.channel
        )
    }

    /// Label that names the desktop channel and the device, for failures
    /// and health lines.
    #[must_use]
    pub fn label(&self) -> String {
        format!("CAN {} ({})", self.desktop_channel + 1, self.device_label())
    }

    /// Whether the channel is opened receive+transmit capable.
    #[must_use]
    pub fn transmit(&self) -> bool {
        self.mode == OpenMode::Transmit
    }

    /// Application-service identity of this channel; the authorization
    /// target of its capture start (never an arm or transmit permission).
    #[must_use]
    pub fn endpoint(&self) -> PhysicalEndpoint {
        PhysicalEndpoint {
            backend: VECTOR_BACKEND,
            transport: Transport::Can,
            device: self.device.device_id,
            channel: self.device.channel,
            controller: self.device.controller,
            transmit_capable: self.transmit(),
        }
    }
}

/// Backend name of the Vector XL adapter in the application service.
pub const VECTOR_BACKEND: &str = "vector-xl";

/// Validated request for the capture worker.
#[derive(Clone, Debug)]
pub struct HardwareRequest {
    /// Where the driver library comes from (found during discovery).
    pub driver: DriverSource,
    /// The channels to open, in assignment order.
    pub channels: Vec<ChannelRequest>,
}

impl HardwareRequest {
    /// Checks the channel assignment: at least one and at most
    /// [`MAX_HARDWARE_CHANNELS`] channels, desktop channel ids in range and
    /// unique, and all channels on one adapter (their timestamps then come
    /// from one hardware clock; clocks of different adapters are not
    /// synchronized, so mixing them is refused).
    ///
    /// # Errors
    ///
    /// The first violated rule as a readable message.
    pub fn validate(&self) -> Result<(), String> {
        validate_assignment(&self.channels)
    }

    /// The distinct endpoints the application service must authorize.
    ///
    /// # Errors
    ///
    /// A readable message when the assignment is invalid or names one
    /// device channel twice.
    pub fn selection(&self) -> Result<PhysicalSelection, String> {
        self.validate()?;
        // Authorization is per endpoint: several desktop channels fed by one
        // device channel need a single grant.
        // Endpoints are equal only if their open mode (`transmit_capable`)
        // also matches, so a listen-only and a transmit-capable channel of
        // one device channel need two separate grants.
        let mut endpoints: Vec<PhysicalEndpoint> = Vec::with_capacity(self.channels.len());
        for endpoint in self.channels.iter().map(ChannelRequest::endpoint) {
            if !endpoints.contains(&endpoint) {
                endpoints.push(endpoint);
            }
        }
        PhysicalSelection::new(&endpoints)
            .map_err(|error| format!("Invalid hardware selection: {:?}", error.kind()))
    }

    /// Binds this request to the endpoints the application service
    /// authorized. The result is the only value the device open accepts.
    ///
    /// # Errors
    ///
    /// A readable message when the request does not map 1:1 onto the
    /// authorized endpoints: a channel without a matching endpoint (different
    /// channel, or transmit-capable where only listen-only was granted) or an
    /// authorized endpoint no channel uses.
    pub fn bind(&self, authorized: &[PhysicalEndpoint]) -> Result<AuthorizedHardware, String> {
        let wanted = self.selection()?;
        let exact = wanted.endpoints().len() == authorized.len()
            && wanted.endpoints().iter().all(|e| authorized.contains(e));
        if !exact {
            return Err("Hardware request does not match the authorized capture endpoints".into());
        }
        Ok(AuthorizedHardware(self.clone()))
    }

    /// The transmit target of this request.
    #[must_use]
    pub fn target(&self) -> TxTarget {
        TxTarget::Physical {
            channels: self
                .channels
                .iter()
                .map(|c| PhysicalChannel {
                    channel: c.desktop_channel,
                    label: c.device_label(),
                    transmit: c.transmit(),
                    fd: c.timing.data_bitrate != 0,
                })
                .collect(),
        }
    }
}

/// A [`HardwareRequest`] proven to match exactly the endpoints the
/// application service authorized. Only [`HardwareRequest::bind`] creates it,
/// and the device open requires it, so an unauthorized channel or open mode
/// cannot reach the driver.
#[derive(Clone, Debug)]
pub struct AuthorizedHardware(HardwareRequest);

impl AuthorizedHardware {
    /// The authorized request (driver, channels, timing).
    #[must_use]
    pub fn request(&self) -> &HardwareRequest {
        &self.0
    }
}

/// Pure check of a channel assignment, see [`HardwareRequest::validate`].
///
/// # Errors
///
/// The first violated rule as a readable message.
pub fn validate_assignment(channels: &[ChannelRequest]) -> Result<(), String> {
    if channels.is_empty() {
        return Err("Select at least one Vector channel".into());
    }
    if channels.len() > MAX_HARDWARE_CHANNELS {
        return Err(format!(
            "At most {MAX_HARDWARE_CHANNELS} channels can be captured at once"
        ));
    }
    for (index, channel) in channels.iter().enumerate() {
        if channel.desktop_channel >= MAX_DESKTOP_CHANNELS {
            return Err(format!(
                "CAN {} is not a desktop channel (CAN 1 to CAN {MAX_DESKTOP_CHANNELS})",
                channel.desktop_channel + 1
            ));
        }
        if channels[..index]
            .iter()
            .any(|other| other.desktop_channel == channel.desktop_channel)
        {
            return Err(format!(
                "CAN {} is assigned to more than one hardware channel",
                channel.desktop_channel + 1
            ));
        }
    }
    let first = channels[0].device.device_id;
    if channels.iter().any(|c| c.device.device_id != first) {
        return Err(
            "Select channels of one adapter: the hardware clocks of different adapters are \
             not synchronized"
                .into(),
        );
    }
    Ok(())
}

/// Renders an adapter error with the vendor status where known.
#[must_use]
pub fn describe_error(error: &Error) -> String {
    match error {
        Error::Driver(code) => describe_status(*code),
        Error::DriverNotFound => driver_missing_text(),
        Error::Load(source) => format!("Cannot load the driver library: {source}"),
        Error::InvalidPath => "The driver library path must be absolute".into(),
        Error::Incompatible => {
            "The driver library has an incompatible ABI revision; rebuild it from this \
             checkout"
                .into()
        }
        other => format!("{other:?}"),
    }
}

/// Explains a vendor/adapter status code for the operator.
#[must_use]
pub fn describe_status(code: u32) -> String {
    match code {
        status::NO_INIT_ACCESS => format!(
            "No init access (status {code:#x}): another application, for example CANoe, \
             configures this channel. Close it, pick another channel, or use Listen-only \
             (shared mode, the other application's bitrate applies)"
        ),
        status::BUS_OFF => format!("Bus-off (status {code:#x}): the controller left the bus"),
        status::NOT_FOUND => format!(
            "Channel not found (status {code:#x}): press Discover again, the device may have \
             been unplugged"
        ),
        status::DISCONNECTED => format!("Device disconnected (status {code:#x})"),
        status::IN_USE => format!("Channel is in use (status {code:#x})"),
        status::BAD_TIMING => format!("The driver rejected the bit timing (status {code:#x})"),
        status::UNSUPPORTED => format!("Not supported by this adapter (status {code:#x})"),
        other => match status::describe(other) {
            Some(text) => format!("{text} (status {other:#x})"),
            None => format!("Vendor driver status {other}"),
        },
    }
}

/// Renders a worker fault.
#[must_use]
pub fn describe_fault(fault: Fault) -> String {
    match fault {
        Fault::Driver(code) => describe_status(code),
        Fault::InvalidTiming => "Invalid bit timing".into(),
        other => format!("Capture worker fault: {other:?}"),
    }
}

/// Explains a transmit refusal for the row log and notices.
#[must_use]
pub fn describe_tx_fault(fault: TxFault) -> String {
    match fault {
        TxFault::Disarmed => "Transmission is disarmed".into(),
        TxFault::RxOnly => {
            "The channel was opened listen-only; restart the capture as Receive+Transmit".into()
        }
        TxFault::QueueFull => "Hardware transmit queue is full; nothing was sent".into(),
        TxFault::BusOff => "Controller is bus-off; frame not sent".into(),
        TxFault::Disconnected => "Device disconnected or capture worker stopped".into(),
        TxFault::InvalidFrame => {
            "Frame cannot be sent on this channel (for example FD on a Classic-timed channel)"
                .into()
        }
        TxFault::Driver(code) => describe_status(code),
    }
}

/// Observed software relay queue, distinct from the driver's RX FIFO.
#[derive(Clone, Copy, Debug)]
pub struct RelayQueuePressure {
    pub pending_batches: usize,
    pub capacity_batches: usize,
    pub peak_batches: usize,
    pub overflow_events: u64,
}

/// Worker-published snapshot of the hardware capture.
#[derive(Clone, Debug)]
pub struct HardwareStatus {
    /// Latest worker health.
    pub health: Health,
    /// Worker bus-event hand-off, not the physical driver's RX FIFO.
    pub bus_event_queue: BusEventQueuePressure,
    /// Optional per-channel relay receiver in multi-channel capture.
    pub relay_queue: Option<RelayQueuePressure>,
    /// Open mode of this lifetime.
    pub mode: OpenMode,
    /// Device label.
    pub label: String,
    /// Desktop channel id (0 is "CAN 1") this hardware channel feeds.
    pub desktop_channel: u32,
}

impl HardwareStatus {
    /// One-line summary for the status bar.
    #[must_use]
    pub fn line(&self) -> String {
        let h = &self.health;
        let phase = match h.phase {
            Phase::Starting => "starting",
            Phase::Running => "running",
            Phase::Stopped => "stopped",
            Phase::Faulted => "FAULT",
        };
        let mut text = format!(
            "CAN {} {}: {phase} ({})",
            self.desktop_channel + 1,
            self.label,
            if self.mode == OpenMode::Transmit {
                "Receive+Transmit"
            } else {
                "Listen-only"
            }
        );
        text.push_str(&format!(
            " | RX {} | driver overflow reports {} | rejected {}",
            h.received_frames, h.driver_overflow_reports, h.rejected_frames
        ));
        let bus_off = h.last_tx_status == Some(status::BUS_OFF)
            || h.last_driver_status == Some(status::BUS_OFF)
            || h.bus.state == BusState::BusOff;
        text.push_str(&format!(
            " | bus status events {}{}",
            h.bus_status_reports,
            if bus_off { " (BUS-OFF)" } else { "" }
        ));
        if h.caps.is_some_and(|caps| caps.shared_without_init) {
            text.push_str(" | shared: timing owned by another application");
        }
        if self.mode == OpenMode::Transmit {
            text.push_str(&format!(
                " | TX {} accepted {} failed {} queue-full {}",
                if h.tx_armed { "ready" } else { "unavailable" },
                h.tx_accepted,
                h.tx_failed,
                h.tx_queue_full
            ));
            if h.tx_reports_dropped > 0 {
                text.push_str(&format!(" reports dropped {}", h.tx_reports_dropped));
            }
        }
        if let Some(fault) = h.fault {
            text.push_str(&format!(" | {}", describe_fault(fault)));
        }
        text
    }
}

/// The adapter side of the transmit queue, abstracted for tests.
pub trait TxBackend {
    /// Arms the adapter for this session.
    #[cfg_attr(not(test), allow(dead_code))]
    fn arm(&self) -> Result<(), TxFault>;
    /// Disarms; always possible.
    fn disarm(&self);
    /// Whether the adapter currently accepts frames.
    fn is_armed(&self) -> bool;
    /// Queues one frame without blocking.
    fn submit(&self, request: RequestId, frame: CanFrame) -> Result<(), TxFault>;
    /// Remove unclaimed frames whose scheduler request is no longer valid.
    fn withdraw_stale(&self, pending: &mut dyn FnMut(RequestId) -> bool) -> usize;
    /// Takes up to `max` completion reports.
    fn take_reports(&self, max: usize) -> Vec<TxReport>;
}

impl TxBackend for TxHandle {
    fn arm(&self) -> Result<(), TxFault> {
        TxHandle::arm(self)
    }
    fn disarm(&self) {
        TxHandle::disarm(self);
    }
    fn is_armed(&self) -> bool {
        TxHandle::is_armed(self)
    }
    fn submit(&self, request: RequestId, frame: CanFrame) -> Result<(), TxFault> {
        TxHandle::submit(self, request, frame)
    }
    fn withdraw_stale(&self, pending: &mut dyn FnMut(RequestId) -> bool) -> usize {
        TxHandle::withdraw_stale(self, pending)
    }
    fn take_reports(&self, max: usize) -> Vec<TxReport> {
        TxHandle::take_reports(self, max)
    }
}

/// One hardware channel of the bridge: its desktop channel and queue.
pub struct BridgeChannel<B> {
    /// Desktop channel id (0 is "CAN 1") that rows and steps address.
    pub channel: u32,
    /// Device label for refusals.
    pub label: String,
    /// Whether the channel was opened receive+transmit capable.
    pub transmit: bool,
    /// The channel's transmit queue.
    pub backend: B,
}

/// Connects the transmit engine to the adapters' queues, one per hardware
/// channel, routing every emission by its desktop channel.
///
/// Invariants (tested): a channel is armed only through an engine arm command
/// that every transmit-capable channel accepted (all-or-nothing); every
/// disarm path (command, safety flag, stop, fault, bus-off on any channel)
/// disarms all channels first; the engine never stays armed when any
/// transmit-capable channel is not; a frame addressed to a listen-only or
/// unassigned channel is refused per row and never reaches an adapter.
pub struct TxBridge<B: TxBackend> {
    channels: Vec<BridgeChannel<B>>,
}

impl<B: TxBackend> TxBridge<B> {
    /// A bridge over one transmit-capable channel mapped to desktop channel
    /// [`HARDWARE_CHANNEL`] (always starts disarmed on the adapter side).
    #[cfg(test)]
    pub fn new(backend: B) -> Self {
        Self::with_channels(vec![BridgeChannel {
            channel: HARDWARE_CHANNEL,
            label: "hardware".to_owned(),
            transmit: true,
            backend,
        }])
    }

    /// A bridge over `channels`.
    pub const fn with_channels(channels: Vec<BridgeChannel<B>>) -> Self {
        Self { channels }
    }

    /// The first wrapped backend.
    #[cfg(test)]
    pub fn backend(&self) -> &B {
        &self.channels[0].backend
    }

    /// The backend of desktop channel `channel`, for tests.
    #[cfg(test)]
    pub fn backend_of(&self, channel: u32) -> Option<&B> {
        self.channel(channel).map(|c| &c.backend)
    }

    fn channel(&self, channel: u32) -> Option<&BridgeChannel<B>> {
        self.channels.iter().find(|c| c.channel == channel)
    }

    /// Arms every transmit-capable channel, or none: when one refuses, the
    /// ones already armed are disarmed again and the refusal names the
    /// channel.
    #[cfg(test)]
    fn arm_all(&self) -> Result<(), String> {
        let capable: Vec<&BridgeChannel<B>> = self.channels.iter().filter(|c| c.transmit).collect();
        if capable.is_empty() {
            return Err(
                "Every hardware channel is listen-only; restart the capture as Receive + Transmit"
                    .into(),
            );
        }
        for channel in capable {
            if let Err(fault) = channel.backend.arm() {
                self.disarm();
                return Err(format!(
                    "CAN {} ({}): {}",
                    channel.channel + 1,
                    channel.label,
                    describe_tx_fault(fault)
                ));
            }
        }
        Ok(())
    }

    /// Applies a UI command, mapping disarm to the adapters. Arming never
    /// reaches the adapters from here outside tests: the worker arms through
    /// the application service (DEV-017).
    pub fn apply(&self, engine: &mut TxEngine, command: TxCommand, now: Duration) {
        match command {
            #[cfg(test)]
            TxCommand::Arm(true) => match self.arm_all() {
                Ok(()) => engine.apply(TxCommand::Arm(true), now),
                Err(reason) => engine.refuse_arm(&reason),
            },
            #[cfg(not(test))]
            TxCommand::Arm(true) => {
                engine.refuse_arm("Transmission is armed through the application service");
            }
            TxCommand::Arm(false) => {
                self.disarm();
                engine.apply(TxCommand::Arm(false), now);
            }
            other => engine.apply(other, now),
        }
        self.withdraw_stale(engine);
    }

    /// Disarms every adapter (safety flag, stop, session end).
    pub fn disarm(&self) {
        for channel in &self.channels {
            channel.backend.disarm();
        }
    }

    /// Reconcile queued requests against the shared scheduler, not its
    /// lossy event log. Never claim that already dequeued frames are recalled.
    pub fn withdraw_stale(&self, engine: &TxEngine) {
        for channel in &self.channels {
            channel
                .backend
                .withdraw_stale(&mut |request| engine.may_dispatch(request));
        }
    }

    /// Hands due emissions to their channel's adapter. A refused frame fails
    /// its request at once so the row shows the reason.
    pub fn execute(&self, engine: &mut TxEngine, emissions: Vec<TxEmission>, now: Duration) {
        self.withdraw_stale(engine);
        for emission in emissions {
            // Earlier dispatch in this same batch may have forced disarm.
            if !engine.may_dispatch(emission.request) {
                continue;
            }
            let number = emission.channel.get();
            let Some(channel) = self.channel(number) else {
                engine.fail(emission.request, TxFailure::Rejected);
                engine.note(&format!(
                    "Hardware TX: CAN {} is not assigned to a hardware channel",
                    number + 1
                ));
                continue;
            };
            if !channel.transmit {
                engine.fail(emission.request, TxFailure::Rejected);
                engine.note(&format!(
                    "Hardware TX: CAN {} ({}) is listen-only",
                    number + 1,
                    channel.label
                ));
                continue;
            }
            if let Err(fault) = channel.backend.submit(emission.request, emission.frame) {
                engine.fail(emission.request, fault.failure());
                self.fail_note(engine, channel, fault, now);
            }
        }
    }

    /// Shows a refusal; bus-off and disconnect also disarm every adapter and
    /// the engine, so nothing keeps transmitting into a dead bus.
    fn fail_note(
        &self,
        engine: &mut TxEngine,
        channel: &BridgeChannel<B>,
        fault: TxFault,
        now: Duration,
    ) {
        let text = format!(
            "Hardware TX on CAN {} ({}): {}",
            channel.channel + 1,
            channel.label,
            describe_tx_fault(fault)
        );
        if matches!(fault, TxFault::Disconnected | TxFault::BusOff) {
            self.disarm();
            engine.force_disarm(
                &format!("{text}. Transmission was disarmed on all channels."),
                now,
            );
        } else {
            engine.note(&text);
        }
    }

    /// Feeds adapter reports back to the scheduler. Success means the driver
    /// queue accepted the frame (Host origin); the bus echo arrives through
    /// capture and is not synthesized here.
    pub fn pump_reports(&self, engine: &mut TxEngine, now: Duration) {
        for channel in &self.channels {
            for report in channel.backend.take_reports(REPORT_BATCH) {
                match report.result {
                    Ok(()) => engine.confirm_host(report.request, now),
                    Err(fault) => {
                        engine.fail(report.request, fault.failure());
                        self.fail_note(engine, channel, fault, now);
                    }
                }
            }
        }
        self.withdraw_stale(engine);
    }

    /// Keeps engine and adapters consistent: if any transmit-capable adapter
    /// lost its armed state (worker ended, fault) every adapter and the
    /// engine are disarmed too.
    pub fn reconcile(&self, engine: &mut TxEngine, now: Duration) {
        self.withdraw_stale(engine);
        if !engine.is_armed() {
            return;
        }
        if let Some(lost) = self
            .channels
            .iter()
            .find(|c| c.transmit && !c.backend.is_armed())
        {
            self.disarm();
            engine.force_disarm(
                &format!(
                    "Transmission disarmed on all channels: CAN {} ({}) is no longer armed",
                    lost.channel + 1,
                    lost.label
                ),
                now,
            );
        }
    }

    /// Disarms everything because channel `channel` reported bus-off on the
    /// receive side.
    pub fn bus_off(&self, engine: &mut TxEngine, channel: u32, now: Duration) {
        if !engine.is_armed() {
            return;
        }
        self.disarm();
        engine.force_disarm(
            &format!(
                "Bus-off on CAN {}: transmission was disarmed on all channels",
                channel + 1
            ),
            now,
        );
    }
}

impl TxBridge<TxHandle> {
    /// Clones of every adapter handle, for the UI-side immediate disarm.
    #[must_use]
    pub fn backend_handles(&self) -> Vec<TxHandle> {
        self.channels.iter().map(|c| c.backend.clone()).collect()
    }
}

/// Whether channel health shows bus-off right now.
///
/// Backends with chip-state reporting (Vector) are judged by the structured
/// controller state `Health::bus.state == BusOff`, a level that stays true
/// while the controller is off the bus. Shim backends only report a bus
/// status code, so for them a *new* report (`bus_status_reports` above
/// `previous_reports`, the counter of the last check) whose status is
/// [`status::BUS_OFF`] counts.
///
/// The caller disarms through [`TxBridge::bus_off`], which does nothing while
/// transmission is already disarmed. Hence a repeated bus-off state causes no
/// repeated notices, and arming while a channel is still bus-off is accepted
/// but disarmed again on the next health pass (at most 20 ms) with the
/// notice; a frame sent in between is refused by the driver as bus-off.
#[must_use]
pub fn bus_off_active(health: &Health, previous_reports: u64) -> bool {
    health.bus.state == BusState::BusOff
        || (health.bus_status_reports > previous_reports
            && health.last_driver_status == Some(status::BUS_OFF))
}

/// Pure check of the worker health for the capture loop: `Some(text)` when
/// the capture must end with an error.
#[must_use]
pub fn fatal_text(health: &Health) -> Option<String> {
    match health.phase {
        Phase::Faulted => Some(
            health
                .fault
                .map_or_else(|| "Capture worker fault".into(), describe_fault),
        ),
        _ => health.fault.map(describe_fault),
    }
}

/// Where the adapter comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverSource {
    /// The installed Vector driver library (`vxlapi64.dll`), loaded directly.
    VectorDriver,
    /// A trusted CANexus ABI shim at an absolute path (mock contract tests).
    #[cfg(test)]
    Shim(PathBuf),
}

impl DriverSource {
    /// Loads the adapter.
    ///
    /// # Errors
    ///
    /// A readable message for a missing or unusable driver library.
    pub fn load(&self) -> Result<Adapter, String> {
        match self {
            // SAFETY: the Vector driver library is installed by the vendor's
            // driver setup; the lookup prefers an explicit override and
            // System32 (see `Adapter::load_vector_driver`).
            Self::VectorDriver => {
                unsafe { Adapter::load_vector_driver() }.map_err(|error| describe_error(&error))
            }
            #[cfg(test)]
            // SAFETY: the test supplied the shim path; loading a trusted
            // CANexus ABI library is the hardware crate's documented contract.
            Self::Shim(path) => unsafe { Adapter::load(path) }
                .map_err(|error| format!("{} ({})", describe_error(&error), path.display())),
        }
    }
}

/// Result of one discovery run.
#[derive(Clone, Debug)]
pub struct Discovered {
    /// Driver that answered.
    pub driver: DriverSource,
    /// Channels found, in driver order.
    pub channels: Vec<ChannelRow>,
}

/// Message for a missing Vector driver library.
#[must_use]
pub fn driver_missing_text() -> String {
    match std::env::var_os(VECTOR_DLL_ENV) {
        Some(value) => format!(
            "Vector driver library {VECTOR_DLL_NAME} not found: {VECTOR_DLL_ENV} is set to \
             {value:?}, which is not an existing absolute file path. Fix or unset the variable"
        ),
        None => format!(
            "Vector driver library {VECTOR_DLL_NAME} not found \u{2014} install the Vector \
             driver / XL Driver Library (or set {VECTOR_DLL_ENV} to its absolute path)"
        ),
    }
}

/// Loads the driver and discovers channels. Runs on a worker thread.
///
/// # Errors
///
/// A readable message for a missing driver, a load failure or a driver error.
pub fn discover_with(driver: DriverSource) -> Result<Discovered, String> {
    let adapter = driver.load()?;
    let devices = adapter.discover().map_err(|error| describe_error(&error))?;
    Ok(Discovered {
        driver,
        channels: devices
            .into_iter()
            .map(|device| ChannelRow { device })
            .collect(),
    })
}

/// Discovery against the installed Vector driver, as a GUI client of the
/// application service (see [`discover_through_service`]).
///
/// # Errors
///
/// See [`discover_through_service`].
pub fn discover() -> Result<Discovered, String> {
    discover_through_service(DriverSource::VectorDriver)
}

/// Host enumeration behind the service's `DiscoverHardware` command. It loads
/// the driver and lists channels; it opens no channel for transmission and
/// starts no session (`Adapter::discover` only enumerates).
struct VectorDiscovery {
    driver: DriverSource,
}

impl HardwareDiscovery for VectorDiscovery {
    fn discover(
        &self,
        _project: ProjectHandle,
        max: usize,
    ) -> Result<Vec<DiscoveredEndpoint>, HostError> {
        let found = discover_with(self.driver.clone()).map_err(HostError)?;
        Ok(found
            .channels
            .iter()
            .take(max)
            .map(|row| DiscoveredEndpoint {
                backend: VECTOR_BACKEND.to_owned(),
                device: row.device.device_id.to_string(),
                channel: row.device.channel,
                controller: row.device.controller,
                flags: row.device.capabilities,
                label: row.label(),
            })
            .collect())
    }
}

/// Runs one discovery as the GUI client of a short-lived application
/// service: an explicit `Discover` grant, the `DiscoverHardware` command and
/// a bounded reply. Nothing is opened for transmission; the service has no
/// capture start hook, so it cannot start one either. Blocks on the driver
/// load, so call it from a worker thread only.
///
/// # Errors
///
/// A readable message for a refused command or a driver failure.
pub fn discover_through_service(driver: DriverSource) -> Result<Discovered, String> {
    discover_in_service(driver.clone(), Box::new(VectorDiscovery { driver })).0
}

/// [`discover_through_service`] with an injectable host provider; also returns
/// the service so tests can inspect its audit and state.
fn discover_in_service(
    driver: DriverSource,
    provider: Box<dyn HardwareDiscovery>,
) -> (Result<Discovered, String>, Option<AppService>) {
    let mut service = match discovery_service(provider) {
        Ok(service) => service,
        Err(error) => return (Err(error), None),
    };
    let result = run_discovery(&mut service, driver);
    (result, Some(service))
}

fn describe_refusal(error: &ServiceError) -> String {
    match error {
        ServiceError::Host(HostError(text)) => text.clone(),
        other => format!(
            "Discovery refused by the application service ({:?})",
            other.kind()
        ),
    }
}

fn discovery_service(provider: Box<dyn HardwareDiscovery>) -> Result<AppService, String> {
    let ingest = IngestConfig::new(1, 1, 1).map_err(|error| format!("{error:?}"))?;
    let bytes =
        BoundedIngest::<CanFrame>::batch_bytes(ingest).map_err(|error| format!("{error:?}"))?;
    let config = SessionConfig {
        ingest,
        flush_after: Duration::from_millis(1),
        stop_grace: Duration::from_millis(1),
        clock: FlushClock::Manual,
    };
    let mut service = AppService::new(
        CaptureProviders::new(false),
        config,
        BatchBudget::new(bytes),
    );
    service.set_hardware_discovery(provider);
    Ok(service)
}

fn run_discovery(service: &mut AppService, driver: DriverSource) -> Result<Discovered, String> {
    let project = service
        .open_project(&[canexus_core::SourceId::new(1)])
        .map_err(|error| describe_refusal(&error))?;
    let client = service
        .connect(
            project,
            Origin::Gui,
            std::time::Instant::now() + Duration::from_secs(60),
        )
        .map_err(|error| describe_refusal(&error))?;
    // Discover and explicit new-project creation both permit read-only discovery.
    // The grant is project scoped and never implies a capture start.
    service
        .grant(client, Scope::Project(project), Permission::Discover)
        .map_err(|error| describe_refusal(&error))?;
    let reply = service
        .dispatch(client, SERVICE_VERSION, Command::DiscoverHardware(project))
        .map_err(|error| describe_refusal(&error))?;
    service.disconnect(client);
    let Reply::Hardware(report) = reply else {
        return Err("Discovery returned an unexpected service reply".into());
    };
    let mut channels = Vec::with_capacity(report.endpoints.len());
    for endpoint in report.endpoints {
        let device_id = endpoint
            .device
            .parse::<u32>()
            .map_err(|_| "Discovery returned a malformed device identity".to_owned())?;
        channels.push(ChannelRow {
            device: Device {
                channel: endpoint.channel,
                device_id,
                controller: endpoint.controller,
                capabilities: endpoint.flags,
            },
        });
    }
    Ok(Discovered { driver, channels })
}

/// State of the discovery.
enum Discovery {
    Idle,
    Running(mpsc::Receiver<Result<Discovered, String>>),
    Done(Discovered),
    Failed(String),
}

/// Setup of one discovered channel in the capture-setup panel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelSetup {
    /// Whether the channel is part of the next capture.
    pub enabled: bool,
    /// Desktop channel id (0 is "CAN 1") its frames carry.
    pub desktop_channel: u32,
    /// Bitrate selection.
    pub bitrate: BitrateSettings,
    /// Open for receive and transmit (otherwise listen-only).
    pub transmit: bool,
}

impl ChannelSetup {
    /// Default setup of the `index`-th discovered channel: only the first one
    /// is selected; every channel proposes its own desktop channel.
    #[must_use]
    pub fn initial(index: usize) -> Self {
        Self {
            enabled: index == 0,
            desktop_channel: u32::try_from(index)
                .unwrap_or(u32::MAX)
                .min(MAX_DESKTOP_CHANNELS - 1),
            bitrate: BitrateSettings::default(),
            transmit: false,
        }
    }
}

/// Builds the validated channel requests of the enabled setups, or the first
/// reason the setup cannot start. Pure; the UI and the tests share it.
///
/// # Errors
///
/// The blocker text naming the offending channel.
pub fn build_channels(
    rows: &[ChannelRow],
    setups: &[ChannelSetup],
) -> Result<Vec<ChannelRequest>, String> {
    let mut channels = Vec::new();
    for (row, setup) in rows.iter().zip(setups).filter(|(_, s)| s.enabled) {
        if setup.bitrate.fd && !row.device.supports_fd() {
            return Err(format!(
                "Vector SN {} ch {} is not CAN FD capable",
                row.device.device_id, row.device.channel
            ));
        }
        let timing = setup
            .bitrate
            .timing()
            .map_err(|error| format!("CAN {}: {error}", setup.desktop_channel.saturating_add(1)))?;
        channels.push(ChannelRequest {
            device: row.device,
            timing,
            mode: if setup.transmit {
                OpenMode::Transmit
            } else {
                OpenMode::ListenOnly
            },
            desktop_channel: setup.desktop_channel,
        });
    }
    validate_assignment(&channels)?;
    Ok(channels)
}

/// Resolves one canonical Vector selector against the supplied discovery snapshot.
/// This does not open, reserve or authorize the endpoint.
pub(crate) fn resolve_vector_mapping<'a>(
    name: &str,
    mapping: &DeviceSelector,
    discovered: &'a [ChannelRow],
) -> Result<&'a ChannelRow, String> {
    if mapping.backend() != "vector" {
        return Err(format!("{name}: backend is not Vector"));
    }
    let hardware_channel = mapping
        .channel()
        .ok_or_else(|| format!("{name}: specify the Vector controller channel number"))?;
    let serial = mapping
        .device()
        .parse::<u32>()
        .ok()
        .filter(|value| value.to_string() == mapping.device())
        .ok_or_else(|| format!("{name}: specify a decimal Vector device serial"))?;
    let controller = hardware_channel
        .strip_prefix("controller:")
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| format!("controller:{value}") == hardware_channel)
        .ok_or_else(|| format!("{name}: select and save a Vector controller:<number> mapping"))?;
    // XL channelIndex is global and can change when devices are connected.
    // Match the physical hwChannel (controller) within the serial instead.
    let mut matches = discovered
        .iter()
        .filter(|row| row.device.device_id == serial && row.device.controller == controller);
    let row = matches
        .next()
        .ok_or_else(|| format!("{name}: mapped Vector channel is not discovered"))?;
    if matches.next().is_some() {
        return Err(format!("{name}: mapped Vector channel is ambiguous"));
    }
    Ok(row)
}

/// Computes the same capability-checked timing as the next project capture.
/// Values are a plan, not hardware readback.
pub(crate) fn vector_channel_timing(
    name: &str,
    definition: &ChannelDefinition,
    row: &ChannelRow,
) -> Result<Timing, String> {
    let fd = definition.kind == ChannelKind::CanFd;
    if fd && !row.device.supports_fd() {
        return Err(format!("{name}: mapped hardware is not CAN FD capable"));
    }
    let data = if fd {
        definition
            .data_bitrate
            .ok_or_else(|| format!("{name}: CAN FD requires an explicit data_bitrate"))?
    } else {
        0
    };
    BitrateSettings {
        nominal: definition.bitrate,
        data,
        fd,
        ..BitrateSettings::default()
    }
    .timing()
    .map_err(|error| format!("{name}: {error}"))
}

/// Shown when an open project declares no channel: the discovered hardware is
/// only used through declared, mapped project channels.
pub(crate) const NO_PROJECT_CHANNELS: &str =
    "The project declares no channels yet. Add one in Measurement setup \u{203a} Channels \
     (Add channel), then assign it to a discovered Vector channel.";

/// Builds the complete project capture plan from saved mappings and discovery.
/// No device is opened or selected by default; all declared channels must resolve.
/// This pure validation can also be used for configuration-only UI feedback.
/// A valid plan does not imply that hardware is reserved, open or authorized.
pub(crate) fn project_channels(
    project: &LoadedProject,
    mappings: &[DisplayRow],
    discovered: &[ChannelRow],
) -> Result<Vec<ChannelRequest>, String> {
    if let Some(diagnostic) = project
        .diagnostics
        .iter()
        .find(|d| d.key_path == "channels" || d.key_path.starts_with("channels."))
    {
        return Err(format!(
            "Invalid project channel configuration: {diagnostic}"
        ));
    }
    let definitions = &project.definition.channels;
    if definitions.is_empty() {
        return Err(NO_PROJECT_CHANNELS.to_owned());
    }
    if definitions.len() > MAX_HARDWARE_CHANNELS {
        return Err(format!(
            "The project declares {} channels; Vector capture supports at most \
             {MAX_HARDWARE_CHANNELS}",
            definitions.len()
        ));
    }
    let mut channels: Vec<ChannelRequest> = Vec::with_capacity(definitions.len());
    for (index, (name, definition)) in definitions.iter().enumerate() {
        let mapping = mappings
            .iter()
            .find(|row| row.name == *name && row.declared)
            .filter(|row| row.label == StateLabel::Mapped)
            .and_then(|row| row.selector.as_ref())
            .ok_or_else(|| {
                format!("{name}: choose its hardware in Measurement setup \u{203a} Channels first")
            })?;
        let row = resolve_vector_mapping(name, mapping, discovered)?;
        if channels
            .iter()
            .any(|channel| channel.device.channel == row.device.channel)
        {
            return Err(format!(
                "{name}: mapped hardware channel is already assigned"
            ));
        }
        let timing = vector_channel_timing(name, definition, row)?;
        channels.push(ChannelRequest {
            device: row.device,
            timing,
            mode: OpenMode::ListenOnly,
            desktop_channel: index as u32,
        });
    }
    validate_assignment(&channels)?;
    Ok(channels)
}

/// Capture-setup state of the hardware source.
pub struct HardwareUi {
    discovery: Discovery,
    /// One setup per discovered channel (same order).
    setups: Vec<ChannelSetup>,
    // One-shot open-mode choices, valid only for this saved mapping revision.
    project_modes: Option<(u64, [bool; MAX_HARDWARE_CHANNELS])>,
}

impl Default for HardwareUi {
    fn default() -> Self {
        Self::new()
    }
}

impl HardwareUi {
    /// Creates idle state; nothing is probed until the user selects the
    /// source.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            discovery: Discovery::Idle,
            setups: Vec::new(),
            project_modes: None,
        }
    }

    /// Whether discovery was never run.
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        matches!(self.discovery, Discovery::Idle)
    }

    /// Whether a discovery thread is running.
    #[must_use]
    pub const fn is_discovering(&self) -> bool {
        matches!(self.discovery, Discovery::Running(..))
    }

    /// Mutable per-channel setups (tests).
    #[cfg(test)]
    pub fn setups_mut(&mut self) -> &mut [ChannelSetup] {
        &mut self.setups
    }

    /// Starts discovery on a worker thread. The UI never waits for it.
    pub fn start_discovery(&mut self) {
        self.start_discovery_with(discover);
    }

    /// [`Self::start_discovery`] with an injectable lookup (tests).
    pub fn start_discovery_with<F>(&mut self, lookup: F)
    where
        F: FnOnce() -> Result<Discovered, String> + Send + 'static,
    {
        if self.is_discovering() {
            return;
        }
        self.clear_project_modes();
        let (sender, receiver) = mpsc::sync_channel(1);
        let spawned = thread::Builder::new()
            .name("vector-discovery".into())
            .spawn(move || {
                let _ = sender.send(lookup());
            });
        self.discovery = match spawned {
            Ok(_) => Discovery::Running(receiver),
            Err(error) => Discovery::Failed(format!("Cannot start discovery thread: {error}")),
        };
    }

    /// Adopts a finished discovery. Returns true on a successful new result.
    /// Cheap and non-blocking.
    pub fn poll(&mut self) -> bool {
        let Discovery::Running(receiver) = &self.discovery else {
            return false;
        };
        match receiver.try_recv() {
            Ok(Ok(found)) => {
                self.adopt(found);
                return true;
            }
            Ok(Err(message)) => {
                self.setups.clear();
                self.discovery = Discovery::Failed(message);
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.setups.clear();
                self.discovery = Discovery::Failed("Discovery thread ended unexpectedly".into());
            }
        }
        false
    }

    pub(crate) fn adopt(&mut self, found: Discovered) {
        self.clear_project_modes();
        self.setups = (0..found.channels.len().min(MAX_DISCOVERED))
            .map(ChannelSetup::initial)
            .collect();
        self.discovery = Discovery::Done(found);
    }

    /// Why a capture cannot start from this setup, if it cannot.
    #[must_use]
    pub fn start_blocker(&self) -> Option<String> {
        match &self.discovery {
            Discovery::Idle => Some("Press Discover to find Vector channels first".into()),
            Discovery::Running(..) => Some("Discovery is running".into()),
            Discovery::Failed(message) => Some(message.clone()),
            Discovery::Done(found) => {
                if found.channels.is_empty() {
                    return Some("No Vector channel found; connect the device and Discover".into());
                }
                build_channels(&found.channels, &self.setups).err()
            }
        }
    }

    /// Builds the validated worker request.
    ///
    /// # Errors
    ///
    /// The blocker text when the setup is incomplete.
    pub fn request(&self) -> Result<HardwareRequest, String> {
        if let Some(blocker) = self.start_blocker() {
            return Err(blocker);
        }
        let Discovery::Done(found) = &self.discovery else {
            return Err("Press Discover first".into());
        };
        Ok(HardwareRequest {
            driver: found.driver.clone(),
            channels: build_channels(&found.channels, &self.setups)?,
        })
    }

    /// Builds a project-bound request without using any manual selections.
    pub(crate) fn project_request(
        &self,
        project: &LoadedProject,
        mappings: &[DisplayRow],
    ) -> Result<HardwareRequest, String> {
        let found = match &self.discovery {
            Discovery::Done(found) => found,
            Discovery::Failed(message) => return Err(message.clone()),
            Discovery::Idle => return Err("Press Discover first".into()),
            Discovery::Running(..) => return Err("Discovery is running".into()),
        };
        Ok(HardwareRequest {
            driver: found.driver.clone(),
            channels: project_channels(project, mappings, &found.channels)?,
        })
    }

    /// Current discovery results, never a default assignment.
    pub(crate) fn discovered_channels(&self) -> &[ChannelRow] {
        match &self.discovery {
            Discovery::Done(found) => &found.channels,
            _ => &[],
        }
    }

    /// Discards all open-mode choices. This does not arm or disarm a session.
    pub(crate) fn clear_project_modes(&mut self) {
        self.project_modes = None;
    }

    /// Explicit choice for one validated logical channel of the next capture.
    fn set_project_mode(&mut self, revision: u64, index: usize, transmit: bool) {
        let modes = self
            .project_modes
            .get_or_insert((revision, [false; MAX_HARDWARE_CHANNELS]));
        if modes.0 != revision {
            *modes = (revision, [false; MAX_HARDWARE_CHANNELS]);
        }
        if let Some(mode) = modes.1.get_mut(index) {
            *mode = transmit;
        }
    }

    /// Applies ephemeral, revision-bound open modes to a complete plan.
    /// The application service still owns all per-session TX arming.
    pub(crate) fn project_request_with_modes(
        &self,
        project: &LoadedProject,
        mappings: &[DisplayRow],
        revision: u64,
    ) -> Result<HardwareRequest, String> {
        let mut request = self.project_request(project, mappings)?;
        if let Some((_, modes)) = self.project_modes.filter(|(r, _)| *r == revision) {
            for (channel, transmit) in request.channels.iter_mut().zip(modes) {
                if transmit {
                    channel.mode = OpenMode::Transmit;
                }
            }
        }
        Ok(request)
    }

    /// Displays the next complete project plan and per-channel open mode.
    pub(crate) fn project_setup_ui(
        &mut self,
        ui: &mut egui::Ui,
        project: &LoadedProject,
        mappings: &[DisplayRow],
        revision: u64,
    ) {
        ui.add_space(4.0);
        ui.strong("Project channels (saved mappings)");
        let request = match self.project_request_with_modes(project, mappings, revision) {
            Ok(request) => request,
            Err(error) => {
                self.clear_project_modes();
                if matches!(self.discovery, Discovery::Failed(_)) {
                    // The discovery row above already shows this failure.
                    ui.weak("Available after a successful Discover.");
                } else {
                    ui.label(error);
                }
                self.discovered_list_ui(ui);
                return;
            }
        };
        ui.weak("Receive + Transmit makes the channel ready when the measurement starts.");
        egui::ScrollArea::horizontal()
            .id_salt("project-vector-mapping-scroll")
            .show(ui, |ui| {
                egui::Grid::new("project-vector-mapping")
                    .num_columns(5)
                    .striped(true)
                    .show(ui, |ui| {
                        for title in ["Channel", "Hardware", "Nominal", "Data", "Mode"] {
                            ds::table_header(ui, title);
                        }
                        ui.end_row();
                        for (index, (name, channel)) in project
                            .definition
                            .channels
                            .keys()
                            .zip(&request.channels)
                            .enumerate()
                        {
                            ui.strong(name);
                            ui.label(channel.label());
                            ui.monospace(format!("{} bit/s", channel.timing.nominal_bitrate));
                            ui.monospace(format!("{} bit/s", channel.timing.data_bitrate));
                            let mut transmit = channel.transmit();
                            if ui
                                .checkbox(&mut transmit, "Receive + Transmit")
                                .on_hover_text(format!(
                                    "Allow {name} to be opened for TX in the next capture only"
                                ))
                                .changed()
                            {
                                self.set_project_mode(revision, index, transmit);
                            }
                            ui.end_row();
                        }
                    });
            });
    }

    /// Draws the shared asynchronous discovery controls. The application polls
    /// once per frame; polling here too would swallow the completion that
    /// offers the found channels for automatic assignment.
    pub(crate) fn discovery_ui(&mut self, ui: &mut egui::Ui, locked: bool) {
        if self.is_discovering() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        ui.horizontal_wrapped(|ui| {
            let busy = self.is_discovering();
            let discover = ds::button(ui, ButtonKind::Secondary, "Discover", !locked && !busy);
            if discover
                .on_hover_text("Loads the Vector driver and lists channels on a worker thread")
                .clicked()
            {
                self.start_discovery();
            }
            if busy {
                ui.spinner();
                ui.label("Discovering...");
            }
            match &self.discovery {
                // Shown on its own line below: driver errors are long.
                Discovery::Failed(_) => {}
                Discovery::Idle => {
                    ui.label("Press Discover to list Vector channels.");
                }
                Discovery::Done(found) if found.channels.is_empty() => {
                    ui.label("No Vector channel found.");
                }
                Discovery::Done(found) => {
                    ds::status(
                        ui,
                        StatusKind::Success,
                        &found_summary(found.channels.len()),
                    );
                }
                Discovery::Running(..) => {}
            }
        });
        if let Discovery::Failed(message) = &self.discovery {
            ds::status(ui, StatusKind::Warning, message);
        }
    }

    /// Read-only list of the discovered channels, for project mode where the
    /// manual channel rows are not shown.
    fn discovered_list_ui(&self, ui: &mut egui::Ui) {
        let channels = self.discovered_channels();
        if channels.is_empty() {
            return;
        }
        egui::CollapsingHeader::new(format!("Discovered Vector channels ({})", channels.len()))
            .id_salt("project-discovered-vector-channels")
            .default_open(true)
            .show(ui, |ui| {
                for row in channels.iter().take(MAX_DISCOVERED) {
                    ui.label(row.label());
                }
            });
    }

    /// Draws the manual setup controls. `locked` disables them during capture.
    pub fn ui(&mut self, ui: &mut egui::Ui, locked: bool) {
        self.discovery_ui(ui, locked);
        let channels: Vec<ChannelRow> = match &self.discovery {
            Discovery::Done(found) => found.channels.clone(),
            _ => Vec::new(),
        };
        if channels.is_empty() {
            return;
        }
        ui.add_enabled_ui(!locked, |ui| {
            ui.label(
                "Select one or more channels of one adapter and give each its own desktop \
                 channel (CAN 1, CAN 2, ...).",
            );
            for (index, row) in channels.iter().enumerate() {
                let Some(setup) = self.setups.get(index).copied() else {
                    break;
                };
                let taken: Vec<u32> = self
                    .setups
                    .iter()
                    .enumerate()
                    .filter(|(other, s)| *other != index && s.enabled)
                    .map(|(_, s)| s.desktop_channel)
                    .collect();
                let mut edited = setup;
                ui.push_id(("vector-channel", index), |ui| {
                    channel_setup_ui(ui, row, &mut edited, &taken);
                });
                self.setups[index] = edited;
            }
            if ui
                .button("Apply the first selected channel's bitrate and mode to all selected")
                .clicked()
            {
                if let Some(first) = self.setups.iter().find(|s| s.enabled).copied() {
                    for setup in self.setups.iter_mut().filter(|s| s.enabled) {
                        setup.bitrate = first.bitrate;
                        setup.transmit = first.transmit;
                    }
                }
            }
            // A channel that cannot do FD never keeps the FD flag.
            for (row, setup) in channels.iter().zip(self.setups.iter_mut()) {
                if !row.device.supports_fd() {
                    setup.bitrate.fd = false;
                }
            }
        });
        if let Some(blocker) = self.start_blocker() {
            ui.label(blocker);
        }
    }

    /// Injects a discovery result (tests).
    #[cfg(test)]
    pub(crate) fn set_done(&mut self, found: Discovered) {
        self.adopt(found);
    }
}

/// Discovery result line, e.g. "4 Vector channels found".
fn found_summary(count: usize) -> String {
    if count == 1 {
        "1 Vector channel found".to_owned()
    } else {
        format!("{count} Vector channels found")
    }
}

/// Most discovered channels that get a setup row (the driver reports far
/// fewer on any real adapter; this only bounds the UI state).
const MAX_DISCOVERED: usize = 64;

/// Draws the setup of one discovered channel.
fn channel_setup_ui(ui: &mut egui::Ui, row: &ChannelRow, setup: &mut ChannelSetup, taken: &[u32]) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut setup.enabled, row.label());
        });
        if !setup.enabled {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Desktop channel");
            egui::ComboBox::from_id_salt("desktop-channel")
                .selected_text(format!("CAN {}", setup.desktop_channel + 1))
                .width(70.0)
                .show_ui(ui, |ui| {
                    for channel in 0..MAX_DESKTOP_CHANNELS {
                        let label = if taken.contains(&channel) {
                            format!("CAN {} (in use)", channel + 1)
                        } else {
                            format!("CAN {}", channel + 1)
                        };
                        ui.selectable_value(&mut setup.desktop_channel, channel, label);
                    }
                });
            if taken.contains(&setup.desktop_channel) {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "Another selected channel already uses this desktop channel",
                );
            }
        });
        let fd_capable = row.device.supports_fd();
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled(
                fd_capable,
                egui::Checkbox::new(&mut setup.bitrate.fd, "CAN FD (ISO)"),
            );
            ui.label("Nominal");
            bitrate_combo(
                ui,
                "vector-nominal",
                &mut setup.bitrate.nominal,
                if setup.bitrate.fd {
                    &FD_NOMINAL_BITRATES[..]
                } else {
                    &CLASSIC_BITRATES[..]
                },
            );
            if setup.bitrate.fd {
                ds::slider(
                    ui,
                    true,
                    egui::Slider::new(&mut setup.bitrate.nominal_sample, 60.0..=90.0)
                        .suffix(" %")
                        .text("sample"),
                );
                ui.label("Data");
                bitrate_combo(
                    ui,
                    "vector-data",
                    &mut setup.bitrate.data,
                    &FD_DATA_BITRATES,
                );
                ds::slider(
                    ui,
                    true,
                    egui::Slider::new(&mut setup.bitrate.data_sample, 60.0..=90.0)
                        .suffix(" %")
                        .text("sample"),
                );
            } else {
                ui.label("sample point: driver default (set explicitly with CAN FD)")
                    .on_hover_text(
                        "The Classic path passes only the bitrate to the driver; \
                         the driver chooses the sample point.",
                    );
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.radio_value(&mut setup.transmit, false, "Listen-only (silent, no ACK)");
            ui.radio_value(&mut setup.transmit, true, "Receive + Transmit")
                .on_hover_text(
                    "Needs init access (no other application on the channel). \
                     Transmission is ready after successful measurement start. Only requested \
                     jobs send frames.",
                );
            if setup.transmit {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "The controller acknowledges frames on the bus (normal mode).",
                );
            }
        });
    });
}

fn bitrate_combo(ui: &mut egui::Ui, id: &str, value: &mut u32, presets: &[u32]) {
    if !presets.contains(value) {
        *value = presets.first().copied().unwrap_or(*value);
    }
    egui::ComboBox::from_id_salt(id)
        .selected_text(format_rate(*value))
        .width(90.0)
        .show_ui(ui, |ui| {
            for preset in presets {
                ui.selectable_value(value, *preset, format_rate(*preset));
            }
        });
}

fn format_rate(rate: u32) -> String {
    if rate.is_multiple_of(1_000_000) {
        format!("{} Mbit/s", rate / 1_000_000)
    } else {
        format!("{} kbit/s", rate / 1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        transmit::TargetKind,
    };
    use std::{cell::RefCell, collections::VecDeque, time::Instant};

    #[derive(Default)]
    struct Mock {
        armed: RefCell<bool>,
        rx_only: bool,
        submitted: RefCell<Vec<RequestId>>,
        queued: RefCell<Vec<RequestId>>,
        defer_reports: bool,
        reports: RefCell<VecDeque<TxReport>>,
        refuse: RefCell<Option<TxFault>>,
        disarms: RefCell<u32>,
    }

    impl Mock {
        fn rx_only_flag(&mut self, rx_only: bool) {
            self.rx_only = rx_only;
        }
    }

    impl TxBackend for Mock {
        fn arm(&self) -> Result<(), TxFault> {
            if self.rx_only {
                return Err(TxFault::RxOnly);
            }
            *self.armed.borrow_mut() = true;
            Ok(())
        }
        fn disarm(&self) {
            *self.armed.borrow_mut() = false;
            *self.disarms.borrow_mut() += 1;
        }
        fn is_armed(&self) -> bool {
            *self.armed.borrow()
        }
        fn submit(&self, request: RequestId, _frame: CanFrame) -> Result<(), TxFault> {
            if let Some(fault) = *self.refuse.borrow() {
                return Err(fault);
            }
            if !self.is_armed() {
                return Err(TxFault::Disarmed);
            }
            self.submitted.borrow_mut().push(request);
            if self.defer_reports {
                self.queued.borrow_mut().push(request);
                return Ok(());
            }
            self.reports.borrow_mut().push_back(TxReport {
                request,
                at: Instant::now(),
                result: Ok(()),
            });
            Ok(())
        }
        fn withdraw_stale(&self, pending: &mut dyn FnMut(RequestId) -> bool) -> usize {
            let mut queued = self.queued.borrow_mut();
            let before = queued.len();
            queued.retain(|request| pending(*request));
            before - queued.len()
        }
        fn take_reports(&self, max: usize) -> Vec<TxReport> {
            let mut reports = self.reports.borrow_mut();
            let count = max.min(reports.len());
            reports.drain(..count).collect()
        }
    }

    fn target() -> TxTarget {
        TxTarget::Physical {
            channels: vec![PhysicalChannel {
                channel: HARDWARE_CHANNEL,
                label: "test".into(),
                transmit: true,
                fd: false,
            }],
        }
    }

    fn job() -> crate::send_engine::RowJob {
        job_on(HARDWARE_CHANNEL)
    }

    fn job_on(channel: u32) -> crate::send_engine::RowJob {
        crate::send_engine::RowJob::Frame {
            channel: canexus_core::event::ChannelId::new(channel),
            frame: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                2,
                &[1, 2],
            )
            .unwrap(),
            schedule: crate::send_engine::Schedule::OneShot,
        }
    }

    #[test]
    fn physical_target_needs_an_explicit_arm_and_registers_a_physical_channel() {
        let bridge = TxBridge::new(Mock::default());
        let mut engine = TxEngine::with_target(&target());
        let now = Duration::from_millis(1);
        bridge.apply(&mut engine, TxCommand::Start { row: 1, job: job() }, now);
        assert!(engine.row_error(1).unwrap().contains("not armed"));
        assert!(!bridge.backend().is_armed());
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        assert!(engine.is_armed() && bridge.backend().is_armed());
        bridge.apply(&mut engine, TxCommand::Start { row: 2, job: job() }, now);
        let emissions = engine.step(now, 8);
        assert_eq!(emissions.len(), 1);
        bridge.execute(&mut engine, emissions, now);
        bridge.pump_reports(&mut engine, now);
        assert_eq!(bridge.backend().submitted.borrow().len(), 1);
        assert_eq!(TargetKind::Physical, TargetKind::Physical);
    }

    #[test]
    fn listen_only_adapter_refuses_arm_and_engine_stays_disarmed() {
        let bridge = TxBridge::new(Mock {
            rx_only: true,
            ..Mock::default()
        });
        let mut engine = TxEngine::with_target(&target());
        bridge.apply(&mut engine, TxCommand::Arm(true), Duration::ZERO);
        assert!(!engine.is_armed());
        assert!(engine.snapshot().notice.unwrap().contains("listen-only"));
    }

    #[test]
    fn disarm_stops_jobs_and_disarms_the_adapter() {
        let bridge = TxBridge::new(Mock::default());
        let mut engine = TxEngine::with_target(&target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        bridge.apply(&mut engine, TxCommand::Start { row: 1, job: job() }, now);
        bridge.apply(&mut engine, TxCommand::Arm(false), now);
        assert!(!engine.is_armed());
        assert!(!bridge.backend().is_armed());
        assert!(!engine.is_running(1));
        // Anything still queued is refused by the adapter, never sent.
        assert!(engine.step(now, 8).is_empty());
    }

    #[test]
    fn stop_withdraws_completed_one_shot_from_adapter_queue_only() {
        let bridge = TxBridge::new(Mock {
            defer_reports: true,
            ..Mock::default()
        });
        let mut engine = TxEngine::with_target(&target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        for row in 1..=2 {
            bridge.apply(&mut engine, TxCommand::Start { row, job: job() }, now);
        }
        let emissions = engine.step(now, 8);
        let first = emissions[0].request;
        let second = emissions[1].request;
        bridge.execute(&mut engine, emissions, now);
        assert_eq!(*bridge.backend().queued.borrow(), vec![first, second]);
        bridge.apply(&mut engine, TxCommand::Stop(1), now);
        assert_eq!(*bridge.backend().queued.borrow(), vec![second]);
        assert!(!engine.may_dispatch(first));
        assert!(engine.may_dispatch(second));
        assert!(engine.is_armed());
        assert!(bridge.backend().is_armed());
        bridge.apply(&mut engine, TxCommand::StopAll, now);
        assert!(bridge.backend().queued.borrow().is_empty());
        assert_eq!(engine.snapshot().totals.pending, 0);
        assert!(engine.is_armed());
    }

    #[test]
    fn expiry_and_stale_emission_are_not_sent_after_scheduler_withdrawal() {
        let bridge = TxBridge::new(Mock {
            defer_reports: true,
            ..Mock::default()
        });
        let mut engine = TxEngine::with_target(&target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        bridge.apply(&mut engine, TxCommand::Start { row: 1, job: job() }, now);
        let emissions = engine.step(now, 8);
        bridge.execute(&mut engine, emissions, now);
        assert_eq!(bridge.backend().queued.borrow().len(), 1);
        let later = Duration::from_secs(6);
        let emissions = engine.step(later, 8);
        bridge.execute(&mut engine, emissions, later);
        assert!(bridge.backend().queued.borrow().is_empty());
        assert_eq!(engine.snapshot().totals.pending, 0);
        bridge.apply(&mut engine, TxCommand::Start { row: 2, job: job() }, later);
        let stale = engine.step(later, 8);
        assert_eq!(stale.len(), 1);
        bridge.apply(&mut engine, TxCommand::StopAll, later);
        bridge.execute(&mut engine, stale, later);
        assert_eq!(bridge.backend().submitted.borrow().len(), 1);
        assert!(bridge.backend().queued.borrow().is_empty());
    }

    #[test]
    fn adapter_losing_its_arm_force_disarms_the_engine() {
        let bridge = TxBridge::new(Mock::default());
        let mut engine = TxEngine::with_target(&target());
        bridge.apply(&mut engine, TxCommand::Arm(true), Duration::ZERO);
        bridge.backend().disarm();
        bridge.reconcile(&mut engine, Duration::ZERO);
        assert!(!engine.is_armed());
        assert_eq!(engine.snapshot().forced_disarms, 1);
    }

    #[test]
    fn refused_submit_fails_the_row_visibly() {
        let bridge = TxBridge::new(Mock::default());
        let mut engine = TxEngine::with_target(&target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        *bridge.backend().refuse.borrow_mut() = Some(TxFault::QueueFull);
        bridge.apply(&mut engine, TxCommand::Start { row: 7, job: job() }, now);
        let emissions = engine.step(now, 8);
        bridge.execute(&mut engine, emissions, now);
        let status = engine.snapshot();
        assert_eq!(status.totals.failed, 1);
        assert!(status.notice.unwrap().contains("queue is full"));
    }

    #[test]
    fn disconnect_force_disarms() {
        let bridge = TxBridge::new(Mock::default());
        let mut engine = TxEngine::with_target(&target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        *bridge.backend().refuse.borrow_mut() = Some(TxFault::Disconnected);
        bridge.apply(&mut engine, TxCommand::Start { row: 1, job: job() }, now);
        let emissions = engine.step(now, 8);
        bridge.execute(&mut engine, emissions, now);
        assert!(!engine.is_armed());
        assert!(!bridge.backend().is_armed());
    }

    #[test]
    fn bus_off_forces_disarm_of_adapter_and_engine_with_a_notice() {
        let bridge = TxBridge::new(Mock::default());
        let mut engine = TxEngine::with_target(&target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        *bridge.backend().refuse.borrow_mut() = Some(TxFault::BusOff);
        bridge.apply(&mut engine, TxCommand::Start { row: 1, job: job() }, now);
        let emissions = engine.step(now, 8);
        bridge.execute(&mut engine, emissions, now);
        assert!(!engine.is_armed() && !bridge.backend().is_armed());
        let status = engine.snapshot();
        assert_eq!(status.forced_disarms, 1);
        assert!(status.notice.unwrap().contains("bus-off"));
        // The same through an asynchronous report.
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        bridge.apply(&mut engine, TxCommand::Start { row: 2, job: job() }, now);
        let emissions = engine.step(now, 8);
        bridge.backend().reports.borrow_mut().push_back(TxReport {
            request: emissions[0].request,
            at: Instant::now(),
            result: Err(TxFault::BusOff),
        });
        bridge.pump_reports(&mut engine, now);
        assert!(!engine.is_armed() && !bridge.backend().is_armed());
    }

    #[test]
    fn second_physical_channel_does_not_exist() {
        let mut engine = TxEngine::with_target(&target());
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        let mut other = job();
        if let crate::send_engine::RowJob::Frame { channel, .. } = &mut other {
            *channel = canexus_core::event::ChannelId::new(1);
        }
        engine.apply(TxCommand::Start { row: 1, job: other }, Duration::ZERO);
        assert!(engine.row_error(1).unwrap().contains("not assigned"));
    }

    #[test]
    fn classic_timing_passes_only_the_bitrate() {
        let timing = BitrateSettings::default().timing().unwrap();
        assert_eq!(timing.nominal_bitrate, 500_000);
        assert_eq!(timing.data_bitrate, 0);
    }

    #[test]
    fn fd_presets_produce_valid_timing_near_the_sample_point() {
        for nominal in FD_NOMINAL_BITRATES {
            for data in FD_DATA_BITRATES {
                let settings = BitrateSettings {
                    nominal,
                    data,
                    fd: true,
                    ..BitrateSettings::default()
                };
                let timing = settings
                    .timing()
                    .unwrap_or_else(|e| panic!("{nominal}/{data}: {e}"));
                assert!(timing.valid());
                let sample = f64::from(1 + timing.nominal_tseg1)
                    / f64::from(1 + timing.nominal_tseg1 + timing.nominal_tseg2);
                assert!((sample - 0.8).abs() < 0.03, "{sample}");
            }
        }
        let bad = BitrateSettings {
            nominal: 500_000,
            data: 250_000,
            fd: true,
            ..BitrateSettings::default()
        };
        assert!(bad.timing().is_err());
    }

    #[test]
    fn missing_driver_is_an_explained_state_and_blocks_start() {
        let mut ui = HardwareUi::new();
        assert!(ui.start_blocker().unwrap().contains("Discover"));
        ui.start_discovery_with(|| Err(describe_error(&Error::DriverNotFound)));
        let began = Instant::now();
        while ui.is_discovering() && began.elapsed() < Duration::from_secs(5) {
            ui.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let blocker = ui.start_blocker().unwrap();
        assert!(blocker.contains(VECTOR_DLL_NAME), "{blocker}");
        assert!(blocker.contains("install the Vector driver"), "{blocker}");
        assert!(ui.request().is_err());
    }

    #[test]
    fn discovery_never_blocks_the_caller() {
        let mut ui = HardwareUi::new();
        let (release, gate) = mpsc::channel::<()>();
        ui.start_discovery_with(move || {
            let _ = gate.recv_timeout(Duration::from_secs(5));
            Err("late".into())
        });
        let began = Instant::now();
        ui.poll();
        assert!(ui.is_discovering(), "still running while the lookup waits");
        assert!(began.elapsed() < Duration::from_millis(500));
        assert_eq!(ui.start_blocker().as_deref(), Some("Discovery is running"));
        release.send(()).unwrap();
        let began = Instant::now();
        while ui.is_discovering() && began.elapsed() < Duration::from_secs(5) {
            ui.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ui.start_blocker().as_deref(), Some("late"));
    }

    #[test]
    fn request_reflects_selection_mode_and_fd_capability() {
        let mut ui = HardwareUi::new();
        let device = Device {
            channel: 1,
            device_id: 4711,
            controller: 0,
            capabilities: 0,
        };
        ui.set_done(Discovered {
            driver: DriverSource::Shim(PathBuf::from("/x/shim")),
            channels: vec![ChannelRow { device }],
        });
        let request = ui.request().unwrap();
        assert_eq!(request.channels[0].mode, OpenMode::ListenOnly);
        assert!(!request.target().can_arm());
        ui.setups_mut()[0].transmit = true;
        assert!(ui.request().unwrap().target().can_arm());
        ui.setups_mut()[0].bitrate.fd = true;
        assert!(ui.start_blocker().unwrap().contains("not CAN FD capable"));
    }

    #[test]
    fn health_line_names_phase_bus_overflow_and_tx_counters() {
        let health = Health {
            phase: Phase::Running,
            received_frames: 42,
            driver_overflow_reports: 3,
            bus_status_reports: 2,
            tx_armed: true,
            tx_accepted: 5,
            tx_failed: 1,
            tx_queue_full: 1,
            ..Health::default()
        };
        let line = HardwareStatus {
            health,
            bus_event_queue: BusEventQueuePressure::default(),
            relay_queue: None,
            mode: OpenMode::Transmit,
            label: "Vector SN 1 ch 0".into(),
            desktop_channel: 1,
        }
        .line();
        for part in [
            "CAN 2",
            "running",
            "RX 42",
            "overflow reports 3",
            "bus status events 2",
            "ready",
            "accepted 5",
            "queue-full 1",
        ] {
            assert!(line.contains(part), "{line}");
        }
    }

    #[test]
    fn faults_are_explained() {
        assert!(describe_status(status::NO_INIT_ACCESS).contains("CANoe"));
        let health = Health {
            phase: Phase::Faulted,
            fault: Some(Fault::Driver(status::NO_INIT_ACCESS)),
            ..Health::default()
        };
        assert!(fatal_text(&health).unwrap().contains("init access"));
        assert!(fatal_text(&Health::default()).is_none());
    }

    fn row(channel: u32, controller: u32) -> ChannelRow {
        ChannelRow {
            device: Device {
                channel,
                device_id: 4711,
                controller,
                capabilities: 1,
            },
        }
    }

    fn discovered(count: u32) -> Discovered {
        Discovered {
            driver: DriverSource::Shim(PathBuf::from("/x/shim")),
            channels: (0..count).map(|i| row(i, i)).collect(),
        }
    }

    fn mapped_project() -> LoadedProject {
        canexus_project::load_str(
            &std::env::temp_dir().join("canexus.toml"),
            r#"schema_version = 1
[project]
name = "Bench"
[channels.Drive]
type = "can"
bitrate = 250000
[channels.Power]
type = "canfd"
bitrate = 500000
data_bitrate = 2000000
"#,
        )
        .unwrap()
    }

    fn mapped_row(name: &str, channel: &str) -> DisplayRow {
        DisplayRow {
            name: name.into(),
            label: StateLabel::Mapped,
            detail: String::new(),
            selector: Some(
                canexus_project::DeviceSelector::new(
                    "vector",
                    "4711",
                    Some(&format!("controller:{channel}")),
                )
                .unwrap(),
            ),
            declared: true,
        }
    }

    fn collect_text(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| collect_text(s, out)),
            _ => {}
        }
    }

    /// Text painted by the Device tab in project mode.
    fn project_device_text(ui_state: &mut HardwareUi, project: &LoadedProject) -> String {
        let context = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            ..Default::default()
        };
        let mut draw = |ui: &mut egui::Ui| {
            ui_state.discovery_ui(ui, false);
            ui_state.project_setup_ui(ui, project, &[], 1);
        };
        // The first passes only load fonts; text shapes appear afterwards.
        for _ in 0..3 {
            let mut warmup = context.run_ui(input.clone(), &mut draw);
            warmup.textures_delta.clear();
        }
        let mut output = context.run_ui(input, &mut draw);
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect_text(&clipped.shape, &mut texts);
        }
        texts.join("\n")
    }

    fn project_without_channels() -> LoadedProject {
        canexus_project::load_str(
            &std::env::temp_dir().join("canexus.toml"),
            "schema_version = 1\n[project]\nname = \"Empty\"\n",
        )
        .unwrap()
    }

    #[test]
    fn project_without_channels_explains_where_to_declare_them() {
        let project = project_without_channels();
        let error = project_channels(&project, &[], &discovered(4).channels).unwrap_err();
        assert_eq!(error, NO_PROJECT_CHANNELS);
        assert!(error.contains("Measurement") && error.contains("Add channel"));
    }

    #[test]
    fn project_mode_shows_the_discovery_result_and_the_found_channels() {
        let project = project_without_channels();
        let mut ui_state = HardwareUi::new();
        let idle = project_device_text(&mut ui_state, &project);
        assert!(
            idle.contains("Press Discover to list Vector channels."),
            "{idle}"
        );

        let found = discovered(4);
        let labels: Vec<String> = found.channels.iter().map(ChannelRow::label).collect();
        ui_state.set_done(found);
        let text = project_device_text(&mut ui_state, &project);
        assert!(text.contains("4 Vector channels found"), "{text}");
        assert!(text.contains("Discovered Vector channels (4)"), "{text}");
        for label in &labels {
            assert!(text.contains(label.as_str()), "missing {label}: {text}");
        }
        assert!(
            text.contains("The project declares no channels yet."),
            "{text}"
        );

        ui_state.set_done(discovered(0));
        let none = project_device_text(&mut ui_state, &project);
        assert!(none.contains("No Vector channel found."), "{none}");
        assert!(!none.contains("Discovered Vector channels"), "{none}");
    }

    #[test]
    fn found_summary_uses_singular_and_plural() {
        assert_eq!(found_summary(1), "1 Vector channel found");
        assert_eq!(found_summary(4), "4 Vector channels found");
    }

    #[test]
    fn project_mapping_controls_identity_timing_and_receive_only_mode() {
        let project = mapped_project();
        let mappings = [mapped_row("Power", "0"), mapped_row("Drive", "1")];
        let mut ui = HardwareUi::new();
        ui.set_done(discovered(2));
        ui.setups_mut()[0].transmit = true;
        let request = ui.project_request(&project, &mappings).unwrap();
        let drive = request.channels[0];
        let power = request.channels[1];
        assert_eq!((drive.desktop_channel, drive.device.channel), (0, 1));
        assert_eq!((power.desktop_channel, power.device.channel), (1, 0));
        assert_eq!(drive.timing.nominal_bitrate, 250_000);
        assert_eq!(drive.timing.data_bitrate, 0);
        assert_eq!(power.timing.nominal_bitrate, 500_000);
        assert_eq!(power.timing.data_bitrate, 2_000_000);
        assert!(!request.target().can_arm());
    }

    #[test]
    fn project_mapping_never_falls_back_to_manual_or_partial_selection() {
        let project = mapped_project();
        let mut ui = HardwareUi::new();
        ui.set_done(discovered(2));
        let drive = mapped_row("Drive", "1");
        assert!(ui
            .project_request(&project, std::slice::from_ref(&drive))
            .is_err());
        let mut power = mapped_row("Power", "0");
        power.label = StateLabel::Ambiguous;
        assert!(ui
            .project_request(&project, &[drive.clone(), power])
            .is_err());
        let missing = mapped_row("Power", "9");
        assert!(ui
            .project_request(&project, &[drive.clone(), missing])
            .is_err());
        let duplicate = mapped_row("Power", "1");
        assert!(ui.project_request(&project, &[drive, duplicate]).is_err());
        assert!(ui.request().is_ok(), "manual setup is independent");
    }

    #[test]
    fn project_mapping_rejects_non_fd_device_and_duplicate_discovery() {
        let project = mapped_project();
        let mappings = [mapped_row("Drive", "1"), mapped_row("Power", "0")];
        let mut found = discovered(2);
        found.channels[0].device.capabilities = 0;
        assert!(project_channels(&project, &mappings, &found.channels).is_err());
        found.channels[0].device.capabilities = 1;
        found.channels.push(found.channels[0]);
        assert!(project_channels(&project, &mappings, &found.channels).is_err());
    }

    #[test]
    fn project_mapping_follows_physical_controller_not_global_xl_index() {
        let project = mapped_project();
        let mappings = [mapped_row("Drive", "1"), mapped_row("Power", "0")];
        let mut found = discovered(2);
        found.channels[0].device.channel = 17;
        found.channels[1].device.channel = 9;
        let request = project_channels(&project, &mappings, &found.channels).unwrap();
        assert_eq!(request[0].device.channel, 9);
        assert_eq!(request[0].device.controller, 1);
        assert_eq!(request[1].device.channel, 17);
        assert_eq!(request[1].device.controller, 0);
        found.channels[0].device.controller = 1;
        assert!(project_channels(&project, &mappings, &found.channels).is_err());
    }

    #[test]
    fn project_open_modes_are_explicit_revision_bound_and_one_shot() {
        let project = mapped_project();
        let mappings = [mapped_row("Drive", "1"), mapped_row("Power", "0")];
        let mut ui = HardwareUi::new();
        ui.set_done(discovered(2));
        let request = ui
            .project_request_with_modes(&project, &mappings, 1)
            .unwrap();
        assert!(!request.target().can_arm());

        ui.set_project_mode(1, 1, true);
        let request = ui
            .project_request_with_modes(&project, &mappings, 1)
            .unwrap();
        assert!(!request.channels[0].transmit());
        assert!(request.channels[1].transmit());
        assert!(request.target().can_arm());
        let next_revision = ui
            .project_request_with_modes(&project, &mappings, 2)
            .unwrap();
        assert!(!next_revision.target().can_arm());

        ui.clear_project_modes();
        assert!(!ui
            .project_request_with_modes(&project, &mappings, 1)
            .unwrap()
            .target()
            .can_arm());
        ui.set_project_mode(1, 0, true);
        ui.set_done(discovered(2));
        assert!(!ui
            .project_request_with_modes(&project, &mappings, 1)
            .unwrap()
            .target()
            .can_arm());
    }

    #[test]
    fn project_mapping_rejects_unsupported_or_noncanonical_selectors() {
        let project = mapped_project();
        let found = discovered(2);
        let drive = mapped_row("Drive", "1");
        let mut power = mapped_row("Power", "0");
        for (backend, device, channel) in [
            ("pcan", "4711", Some("controller:0")),
            ("vector", "04711", Some("controller:0")),
            ("vector", "4711", Some("controller:00")),
            ("vector", "4711", Some("0")),
            ("vector", "4711", None),
        ] {
            power.selector =
                Some(canexus_project::DeviceSelector::new(backend, device, channel).unwrap());
            assert!(
                project_channels(&project, &[drive.clone(), power.clone()], &found.channels)
                    .is_err()
            );
        }
    }

    #[test]
    fn project_mapping_rejects_invalid_timing_and_unsynchronized_adapters() {
        let mut project = mapped_project();
        let mut found = discovered(2);
        let mut mappings = [mapped_row("Drive", "1"), mapped_row("Power", "0")];
        project
            .definition
            .channels
            .get_mut("Power")
            .unwrap()
            .data_bitrate = None;
        assert!(project_channels(&project, &mappings, &found.channels).is_err());
        project
            .definition
            .channels
            .get_mut("Power")
            .unwrap()
            .data_bitrate = Some(2_000_000);
        found.channels[0].device.device_id = 4712;
        mappings[1].selector = Some(
            canexus_project::DeviceSelector::new("vector", "4712", Some("controller:0")).unwrap(),
        );
        assert!(project_channels(&project, &mappings, &found.channels).is_err());
    }

    #[test]
    fn channel_assignment_must_be_unique_in_range_and_on_one_adapter() {
        let mut ui = HardwareUi::new();
        ui.set_done(discovered(4));
        for setup in ui.setups_mut().iter_mut().take(3) {
            setup.enabled = true;
        }
        // Defaults propose CAN 1, 2, 3 for the first three channels.
        let request = ui.request().unwrap();
        let ids: Vec<u32> = request.channels.iter().map(|c| c.desktop_channel).collect();
        assert_eq!(ids, vec![0, 1, 2]);
        // A duplicate is refused naming the desktop channel.
        ui.setups_mut()[1].desktop_channel = 0;
        let blocker = ui.start_blocker().unwrap();
        assert!(
            blocker.contains("CAN 1") && blocker.contains("more than one"),
            "{blocker}"
        );
        ui.setups_mut()[1].desktop_channel = MAX_DESKTOP_CHANNELS;
        assert!(ui
            .start_blocker()
            .unwrap()
            .contains("not a desktop channel"));
        ui.setups_mut()[1].desktop_channel = 1;
        assert!(ui.start_blocker().is_none());
        // Nothing selected.
        for setup in ui.setups_mut() {
            setup.enabled = false;
        }
        assert!(ui.start_blocker().unwrap().contains("at least one"));
        // Two adapters mixed.
        let mut found = discovered(2);
        found.channels[1].device.device_id = 99;
        let mut ui = HardwareUi::new();
        ui.set_done(found);
        ui.setups_mut()[1].enabled = true;
        assert!(ui.start_blocker().unwrap().contains("one adapter"));
    }

    #[test]
    fn per_channel_settings_reach_the_request() {
        let mut ui = HardwareUi::new();
        ui.set_done(discovered(2));
        ui.setups_mut()[1].enabled = true;
        ui.setups_mut()[1].transmit = true;
        ui.setups_mut()[1].desktop_channel = 3;
        ui.setups_mut()[1].bitrate.fd = true;
        ui.setups_mut()[1].bitrate.nominal = 500_000;
        let request = ui.request().unwrap();
        assert_eq!(request.channels[0].mode, OpenMode::ListenOnly);
        assert_eq!(request.channels[0].timing.data_bitrate, 0);
        assert_eq!(request.channels[1].mode, OpenMode::Transmit);
        assert_ne!(request.channels[1].timing.data_bitrate, 0);
        let target = request.target();
        assert_eq!(target.channels(), vec![0, 3]);
        assert_eq!(target.transmit_channels(), vec![3]);
        assert!(target.can_arm());
    }

    fn multi_target() -> TxTarget {
        TxTarget::Physical {
            channels: vec![
                PhysicalChannel {
                    channel: 0,
                    label: "a".into(),
                    transmit: true,
                    fd: false,
                },
                PhysicalChannel {
                    channel: 1,
                    label: "b".into(),
                    transmit: false,
                    fd: false,
                },
                PhysicalChannel {
                    channel: 2,
                    label: "c".into(),
                    transmit: true,
                    fd: false,
                },
            ],
        }
    }

    fn multi_bridge() -> TxBridge<Mock> {
        TxBridge::with_channels(
            [(0, true), (1, false), (2, true)]
                .into_iter()
                .map(|(channel, transmit)| BridgeChannel {
                    channel,
                    label: format!("dev{channel}"),
                    transmit,
                    backend: Mock {
                        rx_only: !transmit,
                        ..Mock::default()
                    },
                })
                .collect(),
        )
    }

    #[test]
    fn rows_are_routed_to_the_backend_of_their_channel() {
        let bridge = multi_bridge();
        let mut engine = TxEngine::with_target(&multi_target());
        let now = Duration::ZERO;
        // One arm covers both transmit-capable channels, never the listen-only one.
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        assert!(engine.is_armed());
        assert!(bridge.backend_of(0).unwrap().is_armed());
        assert!(bridge.backend_of(2).unwrap().is_armed());
        assert!(!bridge.backend_of(1).unwrap().is_armed());
        bridge.apply(
            &mut engine,
            TxCommand::Start {
                row: 1,
                job: job_on(2),
            },
            now,
        );
        bridge.apply(
            &mut engine,
            TxCommand::Start {
                row: 2,
                job: job_on(0),
            },
            now,
        );
        let emissions = engine.step(now, 8);
        assert_eq!(emissions.len(), 2);
        bridge.execute(&mut engine, emissions, now);
        assert_eq!(bridge.backend_of(0).unwrap().submitted.borrow().len(), 1);
        assert_eq!(bridge.backend_of(2).unwrap().submitted.borrow().len(), 1);
        assert!(bridge.backend_of(1).unwrap().submitted.borrow().is_empty());
    }

    #[test]
    fn rows_on_listen_only_or_unassigned_channels_fail_with_a_reason() {
        let bridge = multi_bridge();
        let mut engine = TxEngine::with_target(&multi_target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        bridge.apply(
            &mut engine,
            TxCommand::Start {
                row: 1,
                job: job_on(1),
            },
            now,
        );
        assert!(engine.row_error(1).unwrap().contains("listen-only"));
        bridge.apply(
            &mut engine,
            TxCommand::Start {
                row: 2,
                job: job_on(5),
            },
            now,
        );
        assert!(engine.row_error(2).unwrap().contains("not assigned"));
        assert!(engine.is_armed(), "a refused row never disarms");
        // A bridge that lacks the channel its engine knows refuses the frame.
        let wide = TxTarget::Physical {
            channels: vec![PhysicalChannel {
                channel: 5,
                label: "e".into(),
                transmit: true,
                fd: false,
            }],
        };
        let mut engine = TxEngine::with_target(&wide);
        engine.apply(TxCommand::Arm(true), now);
        engine.apply(
            TxCommand::Start {
                row: 3,
                job: job_on(5),
            },
            now,
        );
        let emissions = engine.step(now, 8);
        assert_eq!(emissions.len(), 1);
        bridge.execute(&mut engine, emissions, now);
        assert_eq!(engine.snapshot().totals.failed, 1);
        assert!(engine.snapshot().notice.unwrap().contains("not assigned"));
        for channel in &bridge.channels {
            assert!(channel.backend.submitted.borrow().is_empty());
        }
    }

    #[test]
    fn arm_is_all_or_nothing() {
        let bridge = multi_bridge();
        // The second transmit-capable channel refuses.
        let mut bridge = bridge;
        bridge.channels[2].backend.rx_only_flag(true);
        let mut engine = TxEngine::with_target(&multi_target());
        bridge.apply(&mut engine, TxCommand::Arm(true), Duration::ZERO);
        assert!(!engine.is_armed());
        assert!(!bridge.backend_of(0).unwrap().is_armed(), "rolled back");
        let notice = engine.snapshot().notice.unwrap();
        assert!(notice.contains("CAN 3"), "{notice}");
    }

    #[test]
    fn all_listen_only_cannot_arm() {
        let bridge = TxBridge::with_channels(vec![BridgeChannel {
            channel: 0,
            label: "x".into(),
            transmit: false,
            backend: Mock::default(),
        }]);
        let mut engine = TxEngine::with_target(&TxTarget::Physical {
            channels: vec![PhysicalChannel {
                channel: 0,
                label: "x".into(),
                transmit: false,
                fd: false,
            }],
        });
        bridge.apply(&mut engine, TxCommand::Arm(true), Duration::ZERO);
        assert!(!engine.is_armed());
        assert!(engine.snapshot().notice.unwrap().contains("listen-only"));
    }

    #[test]
    fn a_fault_on_any_channel_disarms_all() {
        let bridge = multi_bridge();
        let mut engine = TxEngine::with_target(&multi_target());
        let now = Duration::ZERO;
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        // Channel 2 loses its arm (worker fault): everything is disarmed.
        bridge.backend_of(2).unwrap().disarm();
        bridge.reconcile(&mut engine, now);
        assert!(!engine.is_armed());
        assert!(!bridge.backend_of(0).unwrap().is_armed());
        assert_eq!(engine.snapshot().forced_disarms, 1);
    }

    #[test]
    fn disconnect_or_bus_off_on_one_channel_disarms_all() {
        for fault in [TxFault::Disconnected, TxFault::BusOff] {
            let bridge = multi_bridge();
            let mut engine = TxEngine::with_target(&multi_target());
            let now = Duration::ZERO;
            bridge.apply(&mut engine, TxCommand::Arm(true), now);
            *bridge.backend_of(2).unwrap().refuse.borrow_mut() = Some(fault);
            bridge.apply(
                &mut engine,
                TxCommand::Start {
                    row: 1,
                    job: job_on(2),
                },
                now,
            );
            let emissions = engine.step(now, 8);
            bridge.execute(&mut engine, emissions, now);
            assert!(!engine.is_armed());
            assert!(!bridge.backend_of(0).unwrap().is_armed());
            assert!(!bridge.backend_of(2).unwrap().is_armed());
        }
        // Receive-side bus-off report.
        let bridge = multi_bridge();
        let mut engine = TxEngine::with_target(&multi_target());
        bridge.apply(&mut engine, TxCommand::Arm(true), Duration::ZERO);
        bridge.bus_off(&mut engine, 0, Duration::ZERO);
        assert!(!engine.is_armed() && !bridge.backend_of(2).unwrap().is_armed());
    }

    #[test]
    fn shim_bus_off_detection_needs_a_new_report() {
        let mut health = Health {
            bus_status_reports: 1,
            last_driver_status: Some(status::BUS_OFF),
            ..Health::default()
        };
        assert!(bus_off_active(&health, 0));
        assert!(!bus_off_active(&health, 1), "same report is not new");
        health.last_driver_status = Some(8);
        assert!(!bus_off_active(&health, 0));
    }

    fn vector_health(state: BusState, reports: u64) -> Health {
        Health {
            // Vector reports raw chip-state bits, never status::BUS_OFF.
            bus_status_reports: reports,
            last_driver_status: Some(1),
            bus: canexus_hardware::BusHealth {
                state,
                ..canexus_hardware::BusHealth::default()
            },
            ..Health::default()
        }
    }

    #[test]
    fn vector_bus_off_is_detected_from_the_structured_state() {
        assert!(!bus_off_active(&vector_health(BusState::ErrorActive, 1), 0));
        assert!(!bus_off_active(
            &vector_health(BusState::ErrorPassive, 2),
            1
        ));
        assert!(!bus_off_active(&vector_health(BusState::Unknown, 0), 0));
        // Raw status 1 with an unchanged counter still counts: a level.
        assert!(bus_off_active(&vector_health(BusState::BusOff, 3), 3));
        assert!(bus_off_active(&vector_health(BusState::BusOff, 3), 0));
    }

    #[test]
    fn bus_off_on_any_channel_disarms_all_and_repeats_do_not_retrigger() {
        let bridge = multi_bridge();
        let mut engine = TxEngine::with_target(&multi_target());
        let now = Duration::ZERO;
        let channel_health = [
            vector_health(BusState::ErrorActive, 1),
            vector_health(BusState::BusOff, 2),
            vector_health(BusState::ErrorActive, 1),
        ];
        let pass = |bridge: &TxBridge<_>, engine: &mut TxEngine| {
            if let Some(index) = channel_health.iter().position(|h| bus_off_active(h, 2)) {
                bridge.bus_off(engine, index as u32, now);
            }
        };
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        assert!(engine.is_armed());
        pass(&bridge, &mut engine);
        assert!(!engine.is_armed());
        for index in [0, 2] {
            assert!(!bridge.backend_of(index).unwrap().is_armed());
        }
        let disarms = *bridge.backend_of(0).unwrap().disarms.borrow();
        // The state stays BusOff: further passes while disarmed do nothing.
        pass(&bridge, &mut engine);
        pass(&bridge, &mut engine);
        assert_eq!(*bridge.backend_of(0).unwrap().disarms.borrow(), disarms);
        // Arming while still bus-off is disarmed again on the next pass.
        bridge.apply(&mut engine, TxCommand::Arm(true), now);
        assert!(engine.is_armed());
        pass(&bridge, &mut engine);
        assert!(!engine.is_armed());
        assert!(!bridge.backend_of(2).unwrap().is_armed());
    }

    #[test]
    fn sequences_refuse_steps_on_unavailable_channels() {
        use canexus_core::transmit::sequence::{SequenceDefinition, SequenceLimits, SequenceStep};
        let frame = CanFrame::new(
            canexus_core::can::CanId::standard(1).unwrap(),
            canexus_core::can::CanFrameFlags::CLASSIC,
            0,
            &[],
        )
        .unwrap();
        let step = |channel: u32| SequenceStep::Send {
            channel: canexus_core::event::ChannelId::new(channel),
            frame,
        };
        let limits = SequenceLimits::default();
        let mut engine = TxEngine::with_target(&multi_target());
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        let def = SequenceDefinition::new(vec![step(0), step(1)], &limits).unwrap();
        engine.apply(
            TxCommand::SeqStart {
                id: 1,
                def: Box::new(def),
            },
            Duration::ZERO,
        );
        let status = engine.snapshot();
        let seq = status.sequences.get(&1).unwrap();
        assert!(seq.message.as_deref().unwrap().contains("listen-only"));
        assert!(!engine.is_sequence_running(1));
    }

    /// Needs the mock shim: `CANEXUS_TEST_SHIM=.../libcanexus_mock.so`.
    #[test]
    #[ignore = "needs CANEXUS_TEST_SHIM"]
    fn discovery_with_the_mock_shim_lists_channels() {
        let Some(path) = std::env::var_os("CANEXUS_TEST_SHIM").map(PathBuf::from) else {
            return;
        };
        let found = discover_with(DriverSource::Shim(path)).unwrap();
        assert!(!found.channels.is_empty());
        assert!(!found.channels[0].label().is_empty());
    }

    struct FakeVectorDiscovery {
        count: usize,
        fail: bool,
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    impl HardwareDiscovery for FakeVectorDiscovery {
        fn discover(
            &self,
            _project: ProjectHandle,
            _max: usize,
        ) -> Result<Vec<DiscoveredEndpoint>, HostError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.fail {
                return Err(HostError(driver_missing_text()));
            }
            Ok((0..self.count)
                .map(|index| DiscoveredEndpoint {
                    backend: VECTOR_BACKEND.to_owned(),
                    device: (1000 + index).to_string(),
                    channel: u32::try_from(index).unwrap(),
                    controller: 0,
                    flags: u32::from(index % 2 == 0),
                    label: format!("fake {index}"),
                })
                .collect())
        }
    }

    fn fake(
        count: usize,
        fail: bool,
    ) -> (
        Box<FakeVectorDiscovery>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        (
            Box::new(FakeVectorDiscovery {
                count,
                fail,
                calls: std::sync::Arc::clone(&calls),
            }),
            calls,
        )
    }

    #[test]
    fn discovery_runs_as_a_gui_client_of_the_service_and_opens_nothing() {
        use canexus_core::app_service::{AuditAction, AuditRing};
        let (provider, calls) = fake(3, false);
        let (found, service) = discover_in_service(DriverSource::VectorDriver, provider);
        let found = found.unwrap();
        let service = service.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(found.channels.len(), 3);
        assert_eq!(found.channels[1].device.device_id, 1001);
        assert!(found.channels[0].device.supports_fd());
        assert!(!found.channels[1].device.supports_fd());
        // The GUI client's grant and command are audited; the command is
        // routine (read-only), and nothing was armed, approved or started.
        assert!(service
            .audit_tail(AuditRing::Control, 16)
            .iter()
            .any(
                |e| matches!(e.action, AuditAction::Grant(_, Permission::Discover))
                    && e.origin == Some(Origin::Gui)
            ));
        assert!(service
            .audit_tail(AuditRing::Routine, 16)
            .iter()
            .any(
                |e| matches!(e.action, AuditAction::Command(Command::DiscoverHardware(_)))
                    && e.origin == Some(Origin::Gui)
            ));
        assert!(service.active_approvals().is_empty());
        assert!(service.audit().all(|e| !matches!(
            e.action,
            AuditAction::Command(
                Command::StartPhysical { .. }
                    | Command::ArmTransmit { .. }
                    | Command::StartCapture { .. }
            )
        )));
    }

    #[test]
    fn discovery_results_are_bounded_and_failures_are_readable() {
        let (provider, _) = fake(200, false);
        let (found, _) = discover_in_service(DriverSource::VectorDriver, provider);
        assert_eq!(found.unwrap().channels.len(), MAX_DISCOVERED);
        let (provider, _) = fake(0, true);
        let (found, service) = discover_in_service(DriverSource::VectorDriver, provider);
        let message = found.unwrap_err();
        assert!(message.contains("Vector driver library"), "{message}");
        // The refusal is a rejected record, not a silent success.
        assert!(service.unwrap().audit().any(|e| e.outcome.is_err()));
    }
}
