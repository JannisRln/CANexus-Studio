//! Internal, versioned native hardware boundary. Vendor libraries are optional.
//! The safe Core never loads foreign code or depends on vendor SDKs.

use std::{path::Path, ptr::NonNull, sync::Arc};

use canexus_core::{
    can::{
        bus_event::{CanBusEvent, CanBusState, CanErrorKind},
        payload_len_from_dlc, CanFormat, CanFrame, CanFrameError, CanFrameFlags, CanId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    session::{CaptureInput, Generation, SessionError},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use libloading::Library;

pub mod vector;
pub mod worker;

pub use vector::{locate_vector_dll, VECTOR_DLL_ENV, VECTOR_DLL_NAME};

const ABI: u32 = 3;

/// Status codes the native adapters report in addition to vendor statuses
/// (mirrors `CX_ERR_*` in `native/adapter.h`).
pub mod status {
    pub const UNSUPPORTED: u32 = 0xC000_0001;
    pub const NO_INIT_ACCESS: u32 = 0xC000_0002;
    pub const NOT_FOUND: u32 = 0xC000_0003;
    pub const BAD_TIMING: u32 = 0xC000_0004;
    pub const TX_DISABLED: u32 = 0xC000_0005;
    pub const BAD_FRAME: u32 = 0xC000_0006;
    pub const BUS_OFF: u32 = 0xC000_0007;
    pub const CAPACITY: u32 = 0xC000_0008;
    pub const DISCONNECTED: u32 = 0xC000_0009;
    pub const IN_USE: u32 = 0xC000_000A;

    /// Short human-readable text for an adapter-defined status; `None` for
    /// vendor-defined values, which must be looked up in the vendor SDK.
    #[must_use]
    pub const fn describe(status: u32) -> Option<&'static str> {
        Some(match status {
            UNSUPPORTED => "not supported by this adapter",
            NO_INIT_ACCESS => {
                "channel is configured by another application (no init access); \
                 close it or use listen-only"
            }
            NOT_FOUND => "channel not found; rediscover devices",
            BAD_TIMING => "timing rejected by the adapter",
            TX_DISABLED => "channel was not opened for transmission",
            BAD_FRAME => "frame cannot be sent on this channel",
            BUS_OFF => "controller is bus-off",
            CAPACITY => "adapter capacity exceeded",
            DISCONNECTED => "hardware is not present",
            IN_USE => "channel is in use",
            _ => return None,
        })
    }
}

/// CAN controller error state as reported by the chip.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BusState {
    /// No chip-state report received yet, or the adapter does not report one.
    #[default]
    Unknown,
    /// Normal operation (error counters below the warning level).
    ErrorActive,
    /// At least one error counter reached the warning level (96).
    ErrorWarning,
    /// At least one error counter exceeded 127.
    ErrorPassive,
    /// The controller left the bus (transmit error counter above 255).
    BusOff,
}

/// Per-channel controller health, fed by chip-state events and error frames.
///
/// `Unknown` with zero counters means "not reported" (for example the mock
/// and PCAN shim paths); it must not be shown as a healthy bus.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BusHealth {
    /// Latest controller state.
    pub state: BusState,
    /// Transmit error counter (TEC) of the latest chip-state report.
    pub tx_errors: u8,
    /// Receive error counter (REC) of the latest chip-state report.
    pub rx_errors: u8,
    /// Error frames observed on the bus since the channel was opened.
    pub error_frames: u64,
    /// Number of chip-state reports received (event or requested).
    pub chip_state_reports: u64,
    /// Hardware timestamp ticks of the latest chip-state report.
    pub last_chip_state_ticks: Option<u64>,
}

impl BusState {
    /// The reportable state, or `None` for [`BusState::Unknown`].
    #[must_use]
    pub const fn to_can(self) -> Option<CanBusState> {
        match self {
            Self::Unknown => None,
            Self::ErrorActive => Some(CanBusState::ErrorActive),
            Self::ErrorWarning => Some(CanBusState::ErrorWarning),
            Self::ErrorPassive => Some(CanBusState::ErrorPassive),
            Self::BusOff => Some(CanBusState::BusOff),
        }
    }
}

/// A bus event as the backend saw it, before channel identity and clock
/// domain are attached by [`Channel::take_bus_event`]. Kept separate from the
/// frame [`Record`]: the `cx_read` ABI and the frame path are unchanged.
///
/// The direct Vector backend and ABI 3 PCAN shims produce these.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RawBusEvent {
    /// Hardware timestamp ticks of the event.
    pub(crate) ticks: u64,
    /// The event itself.
    pub(crate) kind: CanBusEvent,
    /// The error occurred while this channel was transmitting.
    pub(crate) tx: bool,
}

pub(crate) const CAP_TX: u32 = 1;
pub(crate) const CAP_NO_INIT: u32 = 2;

/// How a channel is opened. Opening never arms transmission.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OpenMode {
    /// Receive only; the controller stays silent (no ACK, no frames).
    #[default]
    ListenOnly,
    /// Receive and transmit capable. Needs exclusive configuration rights;
    /// transmission still requires internal, measurement-bound authorization.
    Transmit,
}

/// Properties of an opened channel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChannelCaps {
    /// The channel can transmit (still subject to arming).
    pub transmit: bool,
    /// Another application configures the channel: the requested timing was
    /// not applied and the data shown is whatever that application set up.
    pub shared_without_init: bool,
}
const MAX_CHANNELS: usize = 256;

/// Environment variable naming the absolute path of the PCAN shim.
pub const PCAN_SHIM_ENV: &str = "CANEXUS_PCAN_SHIM";

/// Finds the native shim of a vendor: the environment variable
/// ([`PCAN_SHIM_ENV`]) wins; otherwise the library
/// next to the running executable (`canexus_pcan.dll`,
/// `libcanexus_pcan.so`, ...). Returns an absolute path of an existing file
/// or `None`. It never searches PATH or the working directory, so a planted
/// library cannot be picked up implicitly. Loading it is still `unsafe`.
#[must_use]
pub fn locate_shim(vendor: Vendor) -> Option<std::path::PathBuf> {
    let (variable, stem) = match vendor {
        // Vector has no shim: it is loaded directly, see
        // [`Adapter::load_vector_driver`].
        Vendor::Vector => return None,
        Vendor::Pcan => (PCAN_SHIM_ENV, "canexus_pcan"),
    };
    if let Some(value) = std::env::var_os(variable) {
        let path = std::path::PathBuf::from(value);
        return (path.is_absolute() && path.is_file()).then_some(path);
    }
    let name = format!(
        "{}{stem}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let path = std::env::current_exe().ok()?.parent()?.join(name);
    path.is_file().then_some(path)
}

/// Manufacturer of the loaded adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Vendor {
    Vector,
    Pcan,
}

/// Machine-local channel identity; rediscover before opening.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Device {
    pub channel: u32,
    pub device_id: u32,
    pub controller: u32,
    pub capabilities: u32,
}

impl Device {
    pub const fn supports_fd(self) -> bool {
        self.capabilities & 1 != 0
    }
}

/// Explicit ISO CAN FD timing. A zero data bitrate selects Classic CAN.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Timing {
    pub nominal_bitrate: u32,
    pub data_bitrate: u32,
    pub clock_hz: u32,
    pub nominal_brp: u32,
    pub nominal_tseg1: u32,
    pub nominal_tseg2: u32,
    pub nominal_sjw: u32,
    pub data_brp: u32,
    pub data_tseg1: u32,
    pub data_tseg2: u32,
    pub data_sjw: u32,
}

impl Timing {
    pub fn valid(self) -> bool {
        if self.nominal_bitrate == 0 {
            return false;
        }
        if self.data_bitrate == 0 {
            return true;
        }
        let phase = |rate: u32, brp: u32, tseg1: u32, tseg2: u32, sjw: u32| {
            let divisor = u128::from(brp) * (1 + u128::from(tseg1) + u128::from(tseg2));
            brp != 0
                && tseg1 != 0
                && tseg2 != 0
                && sjw != 0
                && sjw <= tseg2
                && divisor != 0
                && u128::from(self.clock_hz).is_multiple_of(divisor)
                && u128::from(self.clock_hz) / divisor == u128::from(rate)
        };
        self.data_bitrate >= self.nominal_bitrate
            && phase(
                self.nominal_bitrate,
                self.nominal_brp,
                self.nominal_tseg1,
                self.nominal_tseg2,
                self.nominal_sjw,
            )
            && phase(
                self.data_bitrate,
                self.data_brp,
                self.data_tseg1,
                self.data_tseg2,
                self.data_sjw,
            )
    }
}

#[repr(C)]
pub(crate) struct Record {
    pub(crate) ticks: u64,
    pub(crate) id: u32,
    pub(crate) flags: u8,
    pub(crate) dlc: u8,
    pub(crate) data: [u8; 64],
    pub(crate) reserved: [u8; 2],
}

impl Default for Record {
    fn default() -> Self {
        Self {
            ticks: 0,
            id: 0,
            flags: 0,
            dlc: 0,
            data: [0; 64],
            reserved: [0; 2],
        }
    }
}

type Version = unsafe extern "C" fn() -> u32;
type Discover = unsafe extern "C" fn(*mut Device, u32, *mut u32, *mut u32) -> i32;
type Open = unsafe extern "C" fn(
    *const Device,
    *const Timing,
    u32,
    *mut *mut std::ffi::c_void,
    *mut u32,
) -> i32;
type Caps = unsafe extern "C" fn(*mut std::ffi::c_void) -> u32;
type Transmit = unsafe extern "C" fn(*mut std::ffi::c_void, *const Record, *mut u32) -> i32;
type Read = unsafe extern "C" fn(*mut std::ffi::c_void, *mut Record, *mut u32) -> i32;
type Close = unsafe extern "C" fn(*mut std::ffi::c_void, *mut u32) -> i32;

/// Native boundary errors preserve the vendor status without inventing loss counts.
#[derive(Debug)]
pub enum Error {
    Load(libloading::Error),
    /// The Vector driver library (`vxlapi64.dll`) was not found.
    DriverNotFound,
    InvalidPath,
    Incompatible,
    InvalidTiming,
    Driver(u32),
    InvalidRecord,
    Frame(CanFrameError),
    SequenceExhausted,
    Closed,
    Faulted,
    Session(SessionError),
    /// Transmission was not armed for this channel in this session.
    TxDisarmed,
    /// The channel was opened listen-only (or the adapter has no TX).
    TxUnavailable,
    /// The frame cannot be sent on this channel (for example FD on Classic).
    FrameNotSupported,
}

/// Result of handing a frame to the driver without blocking.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TxOutcome {
    /// Accepted by the driver transmit queue. This is not bus completion;
    /// the completion arrives as a Tx-direction frame from [`Channel::poll`].
    Accepted,
    /// The driver queue is full; nothing was queued. The caller reports the
    /// failure and does not spin.
    QueueFull,
}

/// Receive result. Overflow and bus errors are not ordinary CAN frames.
#[derive(Debug)]
pub enum Poll {
    Empty,
    Frame(Observed<CanFrame>),
    Overflow(u32),
    BusStatus(u32),
    Other(u32),
}

/// Internal driver backend: the C ABI shim (PCAN, mock) or the direct Vector
/// XL backend. All calls run on a non-GUI worker.
pub(crate) trait Backend: Send + Sync {
    fn vendor(&self) -> Vendor;
    /// Lists channels into `out`; `Err` carries the vendor/adapter status.
    fn discover(&self, out: &mut [Device]) -> Result<usize, u32>;
    /// Opens a channel; `Err` carries the vendor/adapter status.
    fn open(
        &self,
        device: &Device,
        timing: &Timing,
        mode: OpenMode,
    ) -> Result<Box<dyn Handle>, u32>;
}

/// One opened native channel, owned by exactly one [`Channel`].
pub(crate) trait Handle {
    fn caps(&self) -> u32;
    /// Same status values as `cx_read` (0 empty, 1 frame, 2 overflow, 3 bus
    /// health, 4 other, -1 fatal) with the vendor status.
    fn read(&mut self, out: &mut Record) -> (i32, u32);
    /// Same values as `cx_transmit` (0 accepted, 1 queue full, -1 error).
    fn transmit(&mut self, frame: &Record) -> (i32, u32);
    fn close(&mut self) -> Result<(), u32>;
    /// Latest controller health; adapters without chip-state support keep
    /// the default (`Unknown`).
    fn bus_health(&self) -> BusHealth {
        BusHealth::default()
    }
    /// Takes the bus event produced by the latest `read` that returned 3
    /// (bus health). At most one event is pending per read; adapters
    /// without event support always return `None`.
    fn take_bus_event(&mut self) -> Option<RawBusEvent> {
        None
    }
}

struct ShimApi {
    _library: Library,
    discover: Discover,
    open: Open,
    read: Read,
    close: Close,
    caps: Caps,
    transmit: Transmit,
    vendor: Vendor,
}

/// Backend over a C ABI shim library (`cx_*` functions).
struct ShimBackend(Arc<ShimApi>);

impl Backend for ShimBackend {
    fn vendor(&self) -> Vendor {
        self.0.vendor
    }

    fn discover(&self, out: &mut [Device]) -> Result<usize, u32> {
        let capacity = u32::try_from(out.len()).unwrap_or(u32::MAX);
        let (mut count, mut status) = (0, 0);
        // SAFETY: the array has the exact advertised capacity.
        let result =
            unsafe { (self.0.discover)(out.as_mut_ptr(), capacity, &mut count, &mut status) };
        if result != 0 {
            return Err(status);
        }
        if count as usize > out.len() {
            return Err(status::CAPACITY);
        }
        Ok(count as usize)
    }

    fn open(
        &self,
        device: &Device,
        timing: &Timing,
        mode: OpenMode,
    ) -> Result<Box<dyn Handle>, u32> {
        let mut handle = std::ptr::null_mut();
        let mut status = 0;
        let native_mode = u32::from(mode == OpenMode::Transmit);
        // SAFETY: input and output objects live through the synchronous call.
        let result =
            unsafe { (self.0.open)(device, timing, native_mode, &mut handle, &mut status) };
        if result != 0 {
            return Err(status);
        }
        let handle = NonNull::new(handle).ok_or(status::UNSUPPORTED)?;
        Ok(Box::new(ShimHandle {
            api: Arc::clone(&self.0),
            handle: Some(handle),
            health: BusHealth::default(),
            pending_event: None,
        }))
    }
}

struct ShimHandle {
    api: Arc<ShimApi>,
    handle: Option<NonNull<std::ffi::c_void>>,
    health: BusHealth,
    pending_event: Option<RawBusEvent>,
}

impl Handle for ShimHandle {
    fn caps(&self) -> u32 {
        // SAFETY: the handle was returned by this library's open.
        self.handle
            .map_or(0, |handle| unsafe { (self.api.caps)(handle.as_ptr()) })
    }

    fn read(&mut self, out: &mut Record) -> (i32, u32) {
        let Some(handle) = self.handle else {
            return (-1, status::UNSUPPORTED);
        };
        let mut status = 0;
        // SAFETY: the handle is uniquely owned and the output buffer is live.
        self.pending_event = None;
        let result = unsafe { (self.api.read)(handle.as_ptr(), out, &mut status) };
        if result == 5 && self.api.vendor == Vendor::Pcan {
            // PCAN class zero reports counters, not a physical error frame.
            if out.id != 0 {
                let kind = match out.id {
                    1 => CanErrorKind::Bit,
                    2 => CanErrorKind::Form,
                    4 => CanErrorKind::Stuff,
                    8 => CanErrorKind::Other,
                    code => {
                        u8::try_from(code).map_or(CanErrorKind::Unspecified, CanErrorKind::Unknown)
                    }
                };
                self.pending_event = Some(RawBusEvent {
                    ticks: out.ticks,
                    kind: CanBusEvent::ErrorFrame { kind },
                    tx: out.data[0] == 0,
                });
                self.health.error_frames = self.health.error_frames.saturating_add(1);
            }
            return (3, status);
        }
        (result, status)
    }

    fn bus_health(&self) -> BusHealth {
        self.health
    }

    fn take_bus_event(&mut self) -> Option<RawBusEvent> {
        self.pending_event.take()
    }

    fn transmit(&mut self, frame: &Record) -> (i32, u32) {
        let Some(handle) = self.handle else {
            return (-1, status::UNSUPPORTED);
        };
        let mut status = 0;
        // SAFETY: the handle is uniquely owned; the record outlives the call.
        let result = unsafe { (self.api.transmit)(handle.as_ptr(), frame, &mut status) };
        (result, status)
    }

    fn close(&mut self) -> Result<(), u32> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        let mut status = 0;
        // SAFETY: ownership is consumed exactly once, even on cleanup failure.
        if unsafe { (self.api.close)(handle.as_ptr(), &mut status) } != 0 {
            return Err(status);
        }
        Ok(())
    }
}

impl Drop for ShimHandle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Optional driver backend: a native shim library loaded from an explicitly
/// selected absolute path, or the installed Vector driver loaded directly.
pub struct Adapter(Arc<dyn Backend>);

impl Adapter {
    /// Loads a trusted CANexus native adapter (shim), not an arbitrary vendor DLL.
    ///
    /// # Safety
    /// The caller must trust the library and its dependencies to implement
    /// the documented C ABI, including buffer sizes, ownership and thread safety.
    pub unsafe fn load(path: &Path) -> Result<Self, Error> {
        if !path.is_absolute() {
            return Err(Error::InvalidPath);
        }
        // SAFETY: trust and ABI compatibility are required from the caller.
        let library = unsafe { Library::new(path) }.map_err(Error::Load)?;
        // SAFETY: symbols are copied while the owning library remains alive.
        let (version, vendor, discover, open, read, close, caps, transmit) = unsafe {
            (
                *library
                    .get::<Version>(b"cx_version\0")
                    .map_err(Error::Load)?,
                *library
                    .get::<Version>(b"cx_vendor\0")
                    .map_err(Error::Load)?,
                *library
                    .get::<Discover>(b"cx_discover\0")
                    .map_err(Error::Load)?,
                *library.get::<Open>(b"cx_open\0").map_err(Error::Load)?,
                *library.get::<Read>(b"cx_read\0").map_err(Error::Load)?,
                *library.get::<Close>(b"cx_close\0").map_err(Error::Load)?,
                *library.get::<Caps>(b"cx_caps\0").map_err(Error::Load)?,
                *library
                    .get::<Transmit>(b"cx_transmit\0")
                    .map_err(Error::Load)?,
            )
        };
        // SAFETY: the trusted adapter provides the version and vendor functions.
        if unsafe { version() } != ABI {
            return Err(Error::Incompatible);
        }
        let vendor = match unsafe { vendor() } {
            1 => Vendor::Vector,
            2 => Vendor::Pcan,
            _ => return Err(Error::Incompatible),
        };
        Ok(Self(Arc::new(ShimBackend(Arc::new(ShimApi {
            _library: library,
            discover,
            open,
            read,
            close,
            caps,
            transmit,
            vendor,
        })))))
    }

    /// Loads the installed Vector XL driver library (`vxlapi64.dll`)
    /// directly; no shim, SDK or compiler is involved. The lookup order is
    /// [`VECTOR_DLL_ENV`] (absolute path), `%SystemRoot%\System32`, then the
    /// plain name through the Windows loader. Returns
    /// [`Error::DriverNotFound`] when the Vector driver is not installed.
    ///
    /// # Safety
    /// Loading runs the vendor library's initialisation code. The plain-name
    /// fallback uses the Windows default DLL search, so a planted
    /// `vxlapi64.dll` in the application directory or `PATH` could be loaded;
    /// pin the file with [`VECTOR_DLL_ENV`] where that matters.
    pub unsafe fn load_vector_driver() -> Result<Self, Error> {
        // SAFETY: forwarded to the caller.
        let backend = unsafe { vector::VectorBackend::load() }?;
        Ok(Self(Arc::new(backend)))
    }

    pub fn vendor(&self) -> Vendor {
        self.0.vendor()
    }

    /// Lists at most MAX_CHANNELS native CAN channels.
    pub fn discover(&self) -> Result<Vec<Device>, Error> {
        let mut devices = vec![Device::default(); MAX_CHANNELS];
        let count = self.0.discover(&mut devices).map_err(Error::Driver)?;
        devices.truncate(count);
        Ok(devices)
    }

    /// Opens a listen-only physical channel; use a fresh source and clock domain
    /// per capture lifetime. Run all native calls on a non-GUI worker.
    pub fn open(
        &self,
        device: Device,
        timing: Timing,
        source: SourceId,
        channel: ChannelId,
        domain: ClockDomainId,
    ) -> Result<Channel, Error> {
        self.open_with_mode(
            device,
            timing,
            OpenMode::ListenOnly,
            source,
            channel,
            domain,
        )
    }

    /// Opens a physical channel. [`OpenMode::Transmit`] never arms the channel:
    /// the authorized measurement host establishes readiness before sending.
    /// Listen-only opens on a channel owned by another application succeed in
    /// shared mode ([`ChannelCaps::shared_without_init`]); transmit opens fail
    /// with [`status::NO_INIT_ACCESS`].
    pub fn open_with_mode(
        &self,
        device: Device,
        timing: Timing,
        mode: OpenMode,
        source: SourceId,
        channel: ChannelId,
        domain: ClockDomainId,
    ) -> Result<Channel, Error> {
        if !timing.valid() || (timing.data_bitrate != 0 && !device.supports_fd()) {
            return Err(Error::InvalidTiming);
        }
        let handle = self.0.open(&device, &timing, mode).map_err(Error::Driver)?;
        let bits = handle.caps();
        let mut port = Channel {
            vendor: self.0.vendor(),
            handle: Some(handle),
            source,
            channel,
            domain,
            sequence: 0,
            bus_sequence: 0,
            last_ticks: None,
            discontinuous: false,
            faulted: false,
            fd: timing.data_bitrate != 0,
            caps: ChannelCaps {
                transmit: bits & CAP_TX != 0,
                shared_without_init: bits & CAP_NO_INIT != 0,
            },
            armed: false,
            tx_bus_off: false,
        };
        if mode == OpenMode::Transmit && !port.caps.transmit {
            // Dropping closes the handle; never hand out a channel that
            // silently lacks the requested capability.
            return Err(Error::Driver(status::UNSUPPORTED));
        }
        if mode == OpenMode::ListenOnly {
            port.caps.transmit = false;
        }
        Ok(port)
    }
}

/// Single-owner receive/transmit context. Construct and use it on the worker.
pub struct Channel {
    vendor: Vendor,
    handle: Option<Box<dyn Handle>>,
    source: SourceId,
    channel: ChannelId,
    domain: ClockDomainId,
    sequence: u64,
    /// Separate numbering of bus events (they are not frames).
    bus_sequence: u64,
    last_ticks: Option<u64>,
    discontinuous: bool,
    faulted: bool,
    fd: bool,
    caps: ChannelCaps,
    armed: bool,
    // Bus-off revokes TX for this handle lifetime, even if RX recovers.
    tx_bus_off: bool,
}

impl Channel {
    /// Capabilities negotiated at open.
    pub fn caps(&self) -> ChannelCaps {
        self.caps
    }

    /// Latest controller health reported by the driver (cheap copy; the
    /// worker publishes it with its health snapshot).
    pub fn bus_health(&self) -> BusHealth {
        self.handle
            .as_ref()
            .map_or_else(BusHealth::default, |handle| handle.bus_health())
    }

    /// Takes the typed bus event (error frame or state transition) of the
    /// latest [`Poll::BusStatus`], with this channel's identity and the
    /// adapter's hardware timestamp. Call it right after a `BusStatus` poll;
    /// periodic chip-state replies that repeat the known state yield `None`.
    /// Adapters without event support never yield one.
    pub fn take_bus_event(&mut self) -> Option<Observed<CanBusEvent>> {
        let raw = self.handle.as_mut()?.take_bus_event()?;
        let sequence = self.bus_sequence;
        self.bus_sequence = sequence.saturating_add(1);
        let resolution = match self.vendor {
            Vendor::Vector => 1,
            Vendor::Pcan => 1000,
        };
        Some(Observed {
            id: RawEventId {
                source: self.source,
                sequence,
            },
            channel: self.channel,
            timestamp: EventTimestamp::new(
                raw.ticks,
                self.domain,
                TimestampResolution::new(resolution, 1).unwrap(),
                TimestampOrigin::Hardware,
                if self.discontinuous {
                    TimestampQuality::Discontinuous
                } else {
                    TimestampQuality::Uncorrelated
                },
            ),
            direction: if raw.tx {
                EventDirection::Tx
            } else {
                EventDirection::Rx
            },
            value: raw.kind,
        })
    }

    /// Whether transmission is armed on this channel object.
    pub fn is_tx_armed(&self) -> bool {
        self.armed
    }

    /// Explicitly arms transmission for the lifetime of this channel object.
    /// Internal authorization gate; measurement readiness is owned by the host
    /// (DEV-DEC-027). A new channel always starts disarmed.
    pub fn arm_tx(&mut self) -> Result<(), Error> {
        if self.handle.is_none() {
            return Err(Error::Closed);
        }
        if self.faulted {
            return Err(Error::Faulted);
        }
        if self.tx_bus_off {
            return Err(Error::Driver(status::BUS_OFF));
        }
        if !self.caps.transmit {
            return Err(Error::TxUnavailable);
        }
        self.armed = true;
        Ok(())
    }

    /// Disarms transmission; always possible.
    pub fn disarm_tx(&mut self) {
        self.armed = false;
    }

    /// Hands one frame to the driver without blocking. Refused unless the
    /// channel was opened with [`OpenMode::Transmit`] and armed.
    pub fn transmit(&mut self, frame: &CanFrame) -> Result<TxOutcome, Error> {
        if self.handle.is_none() {
            return Err(Error::Closed);
        }
        if self.faulted {
            return Err(Error::Faulted);
        }
        if !self.caps.transmit {
            return Err(Error::TxUnavailable);
        }
        if self.tx_bus_off {
            return Err(Error::Driver(status::BUS_OFF));
        }
        if !self.armed {
            return Err(Error::TxDisarmed);
        }
        let flags = frame.flags();
        let fd = flags.format == CanFormat::Fd;
        if (fd && !self.fd) || flags.error_state_indicator {
            return Err(Error::FrameNotSupported);
        }
        let mut record = Record {
            id: frame.id().raw(),
            dlc: frame.dlc(),
            flags: u8::from(frame.id().is_extended())
                | if fd { 2 } else { 0 }
                | if flags.bit_rate_switch { 4 } else { 0 }
                | if flags.remote { 32 } else { 0 },
            ..Record::default()
        };
        let data = frame.data();
        record.data[..data.len()].copy_from_slice(data);
        let handle = self.handle.as_mut().ok_or(Error::Closed)?;
        match handle.transmit(&record) {
            (0, _) => Ok(TxOutcome::Accepted),
            (1, _) => Ok(TxOutcome::QueueFull),
            (_, status) => {
                if status == status::BUS_OFF {
                    self.tx_bus_off = true;
                    self.armed = false;
                } else if status == status::DISCONNECTED {
                    self.faulted = true;
                    self.armed = false;
                }
                Err(Error::Driver(status))
            }
        }
    }

    /// Polls one driver event without waiting for a frame.
    pub fn poll(&mut self) -> Result<Poll, Error> {
        let handle = self.handle.as_mut().ok_or(Error::Closed)?;
        if self.faulted {
            return Err(Error::Faulted);
        }
        let mut record = Record::default();
        let (result, status) = handle.read(&mut record);
        match result {
            0 => Ok(Poll::Empty),
            1 => {
                let frame = decode(&record)?;
                let following = self
                    .sequence
                    .checked_add(1)
                    .ok_or(Error::SequenceExhausted)?;
                self.discontinuous |= self.last_ticks.is_some_and(|last| record.ticks < last);
                let quality = if self.discontinuous {
                    TimestampQuality::Discontinuous
                } else {
                    TimestampQuality::Uncorrelated
                };
                let resolution = match self.vendor {
                    Vendor::Vector => 1,
                    Vendor::Pcan => 1000,
                };
                let observation = Observed {
                    id: RawEventId {
                        source: self.source,
                        sequence: self.sequence,
                    },
                    channel: self.channel,
                    timestamp: EventTimestamp::new(
                        record.ticks,
                        self.domain,
                        TimestampResolution::new(resolution, 1).unwrap(),
                        TimestampOrigin::Hardware,
                        quality,
                    ),
                    direction: if record.flags & 16 != 0 {
                        EventDirection::Tx
                    } else {
                        EventDirection::Rx
                    },
                    value: frame,
                };
                self.sequence = following;
                self.last_ticks = Some(record.ticks);
                Ok(Poll::Frame(observation))
            }
            2 => Ok(Poll::Overflow(status)),
            3 => {
                if status == status::BUS_OFF || handle.bus_health().state == BusState::BusOff {
                    self.tx_bus_off = true;
                    self.armed = false;
                }
                Ok(Poll::BusStatus(status))
            }
            4 => Ok(Poll::Other(status)),
            _ => {
                self.faulted = true;
                self.armed = false;
                Err(Error::Driver(status))
            }
        }
    }

    /// Publishes an acquired frame to the existing bounded capture session.
    /// The caller must separately record returned driver health events.
    pub fn poll_into(
        &mut self,
        input: &CaptureInput,
        generation: Generation,
    ) -> Result<Poll, Error> {
        let result = self.poll()?;
        if let Poll::Frame(frame) = &result {
            input.submit(generation, *frame).map_err(Error::Session)?;
        }
        Ok(result)
    }

    /// Explicit shutdown reports the vendor's cleanup status.
    pub fn close(&mut self) -> Result<(), Error> {
        self.armed = false;
        let Some(mut handle) = self.handle.take() else {
            return Ok(());
        };
        // Ownership is consumed exactly once, even on cleanup failure.
        handle.close().map_err(Error::Driver)
    }
}

impl Drop for Channel {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn decode(record: &Record) -> Result<CanFrame, Error> {
    if record.flags & !0x3f != 0 || record.reserved != [0; 2] {
        return Err(Error::InvalidRecord);
    }
    let id = if record.flags & 1 != 0 {
        CanId::extended(record.id)
    } else {
        u16::try_from(record.id).ok().and_then(CanId::standard)
    }
    .ok_or(Error::InvalidRecord)?;
    let flags = CanFrameFlags {
        format: if record.flags & 2 != 0 {
            CanFormat::Fd
        } else {
            CanFormat::Classic
        },
        bit_rate_switch: record.flags & 4 != 0,
        error_state_indicator: record.flags & 8 != 0,
        remote: record.flags & 32 != 0,
    };
    let length = payload_len_from_dlc(flags.format, record.dlc)
        .ok_or(Error::Frame(CanFrameError::InvalidDlc))?;
    let payload = if flags.remote {
        &record.data[..0]
    } else {
        &record.data[..usize::from(length)]
    };
    CanFrame::new(id, flags, record.dlc, payload).map_err(Error::Frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abi_layout_and_fd_dlc() {
        assert_eq!(std::mem::size_of::<Record>(), 80);
        assert_eq!(std::mem::size_of::<Device>(), 16);
        assert_eq!(std::mem::size_of::<Timing>(), 44);
        let mut record = Record {
            id: 0x1fff_ffff,
            flags: 15,
            ..Record::default()
        };
        for dlc in 0..16 {
            record.dlc = dlc;
            let frame = decode(&record).unwrap();
            assert!(frame.id().is_extended());
            assert!(frame.flags().bit_rate_switch);
            assert!(frame.flags().error_state_indicator);
            assert_eq!(
                Some(frame.data_len()),
                payload_len_from_dlc(CanFormat::Fd, dlc)
            );
        }
    }

    #[test]
    fn remote_and_malformed_records() {
        let mut record = Record {
            id: 0x123,
            flags: 32,
            dlc: 8,
            ..Record::default()
        };
        assert!(decode(&record).unwrap().data().is_empty());
        record.flags = 34;
        assert!(decode(&record).is_err());
        record.flags = 0;
        record.id = 0x10000;
        assert!(decode(&record).is_err());
        record.id = 1;
        record.dlc = 9;
        assert!(decode(&record).is_err());
    }

    #[test]
    fn timing_requires_exact_rates_and_valid_sjw() {
        let mut timing = Timing {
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
        };
        assert!(timing.valid());
        timing.data_sjw = 9;
        assert!(!timing.valid());
        timing.data_sjw = 4;
        timing.clock_hz = 0;
        assert!(!timing.valid());
        timing.nominal_brp = u32::MAX;
        timing.nominal_tseg1 = u32::MAX;
        timing.nominal_tseg2 = u32::MAX;
        assert!(!timing.valid());
    }
}
