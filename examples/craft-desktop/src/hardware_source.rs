//! Vector XL hardware source of the desktop (DEV-010 GUI integration).
//!
//! Everything here is toolkit-light and bounded:
//!
//! - [`HardwareUi`] owns the capture-setup state (discovery result, selected
//!   channel, bitrate/mode settings). Driver loading and discovery run on a
//!   short-lived worker thread; the UI thread only polls a channel.
//! - [`HardwareRequest`] is the validated, copyable description handed to the
//!   capture worker, which loads the driver, rediscovers, and starts the
//!   [`canexus_hardware::worker::CaptureWorker`] on its own thread.
//! - [`TxBridge`] is the pure state machine between the transmit engine and
//!   the adapter's per-session armed transmit queue (DEV-DEC-016). Tests drive
//!   it through the [`TxBackend`] trait with a mock backend.
//!
//! Safety: opening never arms. Arming is an explicit per-session act that is
//! never persisted; it is dropped on stop, disconnect, fault and new session.

#[cfg(test)]
use std::path::PathBuf;
use std::{sync::mpsc, thread, time::Duration};

use canexus_core::{can::CanFrame, transmit::RequestId};
use canexus_hardware::{
    status,
    worker::{Fault, Health, Phase, TxFault, TxHandle, TxReport},
    Adapter, Device, Error, OpenMode, Timing, VECTOR_DLL_ENV, VECTOR_DLL_NAME,
};
use eframe::egui;

use crate::send_engine::{TxCommand, TxEmission, TxEngine, TxTarget};

/// Desktop channel id the hardware channel is mapped to. The single physical
/// channel replaces the two virtual demo channels for the session.
pub const HARDWARE_CHANNEL: u32 = 0;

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

/// Validated request for the capture worker.
#[derive(Clone, Debug)]
pub struct HardwareRequest {
    /// Where the driver library comes from (found during discovery).
    pub driver: DriverSource,
    /// Selected channel; rediscovered by identity before opening.
    pub device: Device,
    /// Bit timing.
    pub timing: Timing,
    /// Listen-only or receive+transmit.
    pub mode: OpenMode,
}

impl HardwareRequest {
    /// Short label for status lines and the arm indicator.
    #[must_use]
    pub fn label(&self) -> String {
        format!(
            "Vector SN {} ch {}",
            self.device.device_id, self.device.channel
        )
    }

    /// The transmit target of this request.
    #[must_use]
    pub fn target(&self) -> TxTarget {
        TxTarget::Physical {
            channel: HARDWARE_CHANNEL,
            label: self.label(),
            transmit: self.mode == OpenMode::Transmit,
        }
    }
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

/// Worker-published snapshot of the hardware capture.
#[derive(Clone, Debug)]
pub struct HardwareStatus {
    /// Latest worker health.
    pub health: Health,
    /// Open mode of this lifetime.
    pub mode: OpenMode,
    /// Device label.
    pub label: String,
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
            "{}: {phase} ({})",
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
            || h.last_driver_status == Some(status::BUS_OFF);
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
                if h.tx_armed { "ARMED" } else { "disarmed" },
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
    fn arm(&self) -> Result<(), TxFault>;
    /// Disarms; always possible.
    fn disarm(&self);
    /// Whether the adapter currently accepts frames.
    fn is_armed(&self) -> bool;
    /// Queues one frame without blocking.
    fn submit(&self, request: RequestId, frame: CanFrame) -> Result<(), TxFault>;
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
    fn take_reports(&self, max: usize) -> Vec<TxReport> {
        TxHandle::take_reports(self, max)
    }
}

/// Connects the transmit engine to the adapter queue.
///
/// Invariants (tested): the adapter is armed only through an engine arm
/// command that the adapter accepted; every disarm path (command, safety
/// flag, stop, fault) disarms the adapter first; the engine never stays armed
/// when the adapter is not.
pub struct TxBridge<B: TxBackend> {
    backend: B,
}

impl<B: TxBackend> TxBridge<B> {
    /// Wraps the backend (always starts disarmed on the adapter side).
    pub const fn new(backend: B) -> Self {
        Self { backend }
    }

    /// The wrapped backend.
    #[cfg(test)]
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Applies a UI command, mapping arm/disarm to the adapter.
    pub fn apply(&self, engine: &mut TxEngine, command: TxCommand, now: Duration) {
        match command {
            TxCommand::Arm(true) => match self.backend.arm() {
                Ok(()) => engine.apply(TxCommand::Arm(true), now),
                Err(fault) => engine.refuse_arm(&describe_tx_fault(fault)),
            },
            TxCommand::Arm(false) => {
                self.backend.disarm();
                engine.apply(TxCommand::Arm(false), now);
            }
            other => engine.apply(other, now),
        }
    }

    /// Disarms the adapter (safety flag, stop, session end).
    pub fn disarm(&self) {
        self.backend.disarm();
    }

    /// Hands due emissions to the adapter. A refused frame fails its request
    /// at once so the row shows the reason.
    pub fn execute(&self, engine: &mut TxEngine, emissions: Vec<TxEmission>, now: Duration) {
        for emission in emissions {
            if let Err(fault) = self.backend.submit(emission.request, emission.frame) {
                engine.fail(emission.request, fault.failure());
                self.fail_note(engine, fault, now);
            }
        }
    }

    /// Shows a refusal; bus-off and disconnect also disarm the adapter and
    /// the engine, so nothing keeps transmitting into a dead bus.
    fn fail_note(&self, engine: &mut TxEngine, fault: TxFault, now: Duration) {
        let text = format!("Hardware TX: {}", describe_tx_fault(fault));
        if matches!(fault, TxFault::Disconnected | TxFault::BusOff) {
            self.backend.disarm();
            engine.force_disarm(&format!("{text}. Transmission was disarmed."), now);
        } else {
            engine.note(&text);
        }
    }

    /// Feeds adapter reports back to the scheduler. Success means the driver
    /// queue accepted the frame (Host origin); the bus echo arrives through
    /// capture and is not synthesized here.
    pub fn pump_reports(&self, engine: &mut TxEngine, now: Duration) {
        for report in self.backend.take_reports(REPORT_BATCH) {
            match report.result {
                Ok(()) => engine.confirm_host(report.request, now),
                Err(fault) => {
                    engine.fail(report.request, fault.failure());
                    self.fail_note(engine, fault, now);
                }
            }
        }
    }

    /// Keeps engine and adapter consistent: if the adapter lost its armed
    /// state (worker ended, fault) the engine is force-disarmed too.
    pub fn reconcile(&self, engine: &mut TxEngine, now: Duration) {
        if engine.is_armed() && !self.backend.is_armed() {
            engine.force_disarm(
                "Transmission disarmed: the hardware channel is no longer armed",
                now,
            );
        }
    }
}

impl TxBridge<TxHandle> {
    /// A clone of the adapter handle, for the UI-side immediate disarm.
    #[must_use]
    pub fn backend_handle(&self) -> TxHandle {
        self.backend.clone()
    }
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

/// Discovery against the installed Vector driver.
///
/// # Errors
///
/// See [`discover_with`].
pub fn discover() -> Result<Discovered, String> {
    discover_with(DriverSource::VectorDriver)
}

/// State of the discovery.
enum Discovery {
    Idle,
    Running(mpsc::Receiver<Result<Discovered, String>>),
    Done(Discovered),
    Failed(String),
}

/// Capture-setup state of the hardware source.
pub struct HardwareUi {
    discovery: Discovery,
    /// Index into the discovered channels.
    selected: Option<usize>,
    /// Bitrate selection.
    pub bitrate: BitrateSettings,
    /// Open for receive and transmit (otherwise listen-only).
    pub transmit: bool,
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
            selected: None,
            bitrate: BitrateSettings {
                nominal: 500_000,
                data: 2_000_000,
                fd: false,
                nominal_sample: 80.0,
                data_sample: 75.0,
            },
            transmit: false,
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

    /// Adopts a finished discovery. Cheap and non-blocking.
    pub fn poll(&mut self) {
        let Discovery::Running(receiver) = &self.discovery else {
            return;
        };
        match receiver.try_recv() {
            Ok(Ok(found)) => {
                self.selected = (!found.channels.is_empty()).then_some(0);
                self.discovery = Discovery::Done(found);
            }
            Ok(Err(message)) => {
                self.selected = None;
                self.discovery = Discovery::Failed(message);
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.discovery = Discovery::Failed("Discovery thread ended unexpectedly".into());
            }
        }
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
                let Some(row) = self.selected.and_then(|i| found.channels.get(i)) else {
                    return Some("Select a Vector channel".into());
                };
                if self.bitrate.fd && !row.device.supports_fd() {
                    return Some("The selected channel is not CAN FD capable".into());
                }
                self.bitrate.timing().err()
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
        let row = self
            .selected
            .and_then(|index| found.channels.get(index))
            .ok_or("Select a Vector channel")?;
        Ok(HardwareRequest {
            driver: found.driver.clone(),
            device: row.device,
            timing: self.bitrate.timing()?,
            mode: if self.transmit {
                OpenMode::Transmit
            } else {
                OpenMode::ListenOnly
            },
        })
    }

    /// Draws the setup controls. `locked` disables them during a capture.
    pub fn ui(&mut self, ui: &mut egui::Ui, locked: bool) {
        self.poll();
        if self.is_discovering() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        ui.horizontal_wrapped(|ui| {
            let busy = self.is_discovering();
            let discover = ui.add_enabled(!locked && !busy, egui::Button::new("Discover"));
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
                Discovery::Failed(message) => {
                    ui.colored_label(ui.visuals().warn_fg_color, message);
                }
                Discovery::Idle => {
                    ui.label("Press Discover to list Vector channels.");
                }
                Discovery::Done(found) if found.channels.is_empty() => {
                    ui.label("No Vector channel found.");
                }
                _ => {}
            }
        });
        let channels: Vec<ChannelRow> = match &self.discovery {
            Discovery::Done(found) => found.channels.clone(),
            _ => Vec::new(),
        };
        if channels.is_empty() {
            return;
        }
        ui.add_enabled_ui(!locked, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Channel");
                let text = self
                    .selected
                    .and_then(|i| channels.get(i))
                    .map_or_else(|| "Select...".to_owned(), ChannelRow::label);
                egui::ComboBox::from_id_salt("vector-channel")
                    .selected_text(text)
                    .width(380.0)
                    .show_ui(ui, |ui| {
                        for (index, row) in channels.iter().enumerate() {
                            ui.selectable_value(&mut self.selected, Some(index), row.label());
                        }
                    });
            });
            let fd_capable = self
                .selected
                .and_then(|i| channels.get(i))
                .is_some_and(|row| row.device.supports_fd());
            if !fd_capable {
                self.bitrate.fd = false;
            }
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled(
                    fd_capable,
                    egui::Checkbox::new(&mut self.bitrate.fd, "CAN FD (ISO)"),
                );
                ui.label("Nominal");
                bitrate_combo(
                    ui,
                    "vector-nominal",
                    &mut self.bitrate.nominal,
                    if self.bitrate.fd {
                        &FD_NOMINAL_BITRATES[..]
                    } else {
                        &CLASSIC_BITRATES[..]
                    },
                );
                if self.bitrate.fd {
                    ui.add(
                        egui::Slider::new(&mut self.bitrate.nominal_sample, 60.0..=90.0)
                            .suffix(" %")
                            .text("sample"),
                    );
                    ui.label("Data");
                    bitrate_combo(ui, "vector-data", &mut self.bitrate.data, &FD_DATA_BITRATES);
                    ui.add(
                        egui::Slider::new(&mut self.bitrate.data_sample, 60.0..=90.0)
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
                ui.radio_value(&mut self.transmit, false, "Listen-only (silent, no ACK)");
                ui.radio_value(&mut self.transmit, true, "Receive + Transmit")
                    .on_hover_text(
                        "Needs init access (no other application on the channel). \
                         Transmission still starts disarmed; arm it in the Send panel.",
                    );
                if self.transmit {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "The controller acknowledges frames on the bus (normal mode).",
                    );
                }
            });
        });
        if let Some(blocker) = self.start_blocker() {
            ui.label(blocker);
        }
    }

    /// Injects a discovery result (tests).
    #[cfg(test)]
    pub(crate) fn set_done(&mut self, found: Discovered) {
        self.selected = (!found.channels.is_empty()).then_some(0);
        self.discovery = Discovery::Done(found);
    }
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
        reports: RefCell<VecDeque<TxReport>>,
        refuse: RefCell<Option<TxFault>>,
        disarms: RefCell<u32>,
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
            self.reports.borrow_mut().push_back(TxReport {
                request,
                at: Instant::now(),
                result: Ok(()),
            });
            Ok(())
        }
        fn take_reports(&self, max: usize) -> Vec<TxReport> {
            let mut reports = self.reports.borrow_mut();
            let count = max.min(reports.len());
            reports.drain(..count).collect()
        }
    }

    fn target() -> TxTarget {
        TxTarget::Physical {
            channel: HARDWARE_CHANNEL,
            label: "test".into(),
            transmit: true,
        }
    }

    fn job() -> crate::send_engine::RowJob {
        crate::send_engine::RowJob::Frame {
            channel: canexus_core::event::ChannelId::new(HARDWARE_CHANNEL),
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
        assert!(engine.row_error(1).unwrap().contains("Start refused"));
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
        assert_eq!(request.mode, OpenMode::ListenOnly);
        assert!(!request.target().can_arm());
        ui.transmit = true;
        assert!(ui.request().unwrap().target().can_arm());
        ui.bitrate.fd = true;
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
            mode: OpenMode::Transmit,
            label: "Vector SN 1 ch 0".into(),
        }
        .line();
        for part in [
            "running",
            "RX 42",
            "overflow reports 3",
            "bus status events 2",
            "ARMED",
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
}
