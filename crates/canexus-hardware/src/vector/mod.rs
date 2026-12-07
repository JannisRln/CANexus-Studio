//! Direct Vector XL backend: calls the installed driver library
//! (`vxlapi64.dll`) through [`xl::XlTable`] without any C++ shim or SDK.
//!
//! The backend logic only depends on the function table, so it is tested on
//! every platform with a fake driver (see `tests`). Loading the real library
//! is the only platform-specific part and lives in [`VectorBackend::load`].
//!
//! Threading: one channel handle is used from one worker thread. The XL
//! driver is process-wide; open/close/discovery share one lease (reference
//! count of `xlOpenDriver`/`xlCloseDriver`) guarded by a mutex that is held
//! for the whole of an open, so concurrent opens cannot interleave.
//! Reception is polled (`xlReceive` / `xlCanReceive` answer
//! `XL_ERR_QUEUE_IS_EMPTY`); no notification event is used.

pub mod xl;

use std::{
    ffi::c_void,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};

use libloading::Library;

use canexus_core::can::bus_event::{CanBusEvent, CanBusState, CanErrorKind};

use crate::{
    status, Backend, BusHealth, BusState, Device, Error, Handle, OpenMode, RawBusEvent, Record,
    Timing, Vendor, CAP_NO_INIT, CAP_TX,
};
use xl::*;

/// Environment variable naming the absolute path of `vxlapi64.dll`.
pub const VECTOR_DLL_ENV: &str = "CANEXUS_VECTOR_DLL";
/// File name of the 64-bit XL Driver Library installed by the Vector driver.
pub const VECTOR_DLL_NAME: &str = "vxlapi64.dll";

const RX_QUEUE_CLASSIC: u32 = 16384;
const RX_QUEUE_FD: u32 = 262_144;
const FD_CLOCK_HZ: u32 = 80_000_000;
const MAX_DEVICES: usize = 64;

/// Interval of the periodic `xlCanRequestChipState` call that keeps TEC/REC
/// current while the chip raises no state-change event. Tests shorten it.
/// Reads between clock consultations while frames keep arriving.
const CLOCK_CHECK_READS: u32 = 64;

static CHIP_REQUEST_INTERVAL_MS: AtomicU64 = AtomicU64::new(500);

/// Maps the `busStatus` bit set of a chip-state report to a [`BusState`]
/// (`XL_CHIPSTAT_*`, python-can `xldefine.py`). The most severe bit wins.
/// A report with no error bit set (0) means "no error": `ErrorActive`.
/// Only unrecognised bits give `Unknown`; "no report yet" is the default
/// `BusHealth` and never goes through this function.
fn bus_state(bits: u8) -> BusState {
    let bits = u32::from(bits);
    if bits & XL_CHIPSTAT_BUSOFF != 0 {
        BusState::BusOff
    } else if bits & XL_CHIPSTAT_ERROR_PASSIVE != 0 {
        BusState::ErrorPassive
    } else if bits & XL_CHIPSTAT_ERROR_WARNING != 0 {
        BusState::ErrorWarning
    } else if bits == 0 || bits & XL_CHIPSTAT_ERROR_ACTIVE != 0 {
        BusState::ErrorActive
    } else {
        BusState::Unknown
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Converts an XL status to the adapter status value.
fn code(status: XLstatus) -> u32 {
    u32::from(status as u16)
}

/// Locates `vxlapi64.dll` without searching the working directory.
///
/// Order: `CANEXUS_VECTOR_DLL` (absolute path of an existing file; if set it
/// is the only candidate), then `%SystemRoot%\System32\vxlapi64.dll` where the
/// Vector driver setup installs it. `None` means "not in a trusted place";
/// the Windows loader's default search for the plain name is only used by
/// [`VectorBackend::load`] as a last resort (see there for the DLL planting
/// consideration).
#[must_use]
pub fn locate_vector_dll() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os(VECTOR_DLL_ENV) {
        let path = PathBuf::from(value);
        return (path.is_absolute() && path.is_file()).then_some(path);
    }
    let root = std::env::var_os("SystemRoot")?;
    let path = PathBuf::from(root).join("System32").join(VECTOR_DLL_NAME);
    path.is_file().then_some(path)
}

/// Process-wide reference count of the open XL driver.
pub(crate) struct Lease {
    users: Mutex<usize>,
}

impl Lease {
    pub(crate) fn new() -> Self {
        Self {
            users: Mutex::new(0),
        }
    }

    fn process() -> Arc<Self> {
        static LEASE: OnceLock<Arc<Lease>> = OnceLock::new();
        Arc::clone(LEASE.get_or_init(|| Arc::new(Self::new())))
    }
}

fn acquire(xl: &XlTable, users: &mut usize) -> Result<(), u32> {
    if *users == 0 {
        // SAFETY: plain call into the driver; no pointers are passed.
        let result = unsafe { (xl.open_driver)() };
        if result != XL_SUCCESS {
            return Err(code(result));
        }
    }
    *users += 1;
    Ok(())
}

fn release(xl: &XlTable, users: &mut usize) {
    if *users == 0 {
        return;
    }
    *users -= 1;
    if *users == 0 {
        // SAFETY: plain call into the driver; the last user is gone.
        let _ = unsafe { (xl.close_driver)() };
    }
}

struct Inner {
    xl: XlTable,
    lease: Arc<Lease>,
    /// Keeps the loaded library (and thus `xl`) alive; dropped last.
    _library: Option<Library>,
}

/// Direct XL driver backend.
pub(crate) struct VectorBackend(Arc<Inner>);

impl VectorBackend {
    /// Builds a backend over an injected function table (tests, fakes).
    #[cfg(test)]
    pub(crate) fn from_table(xl: XlTable, lease: Arc<Lease>) -> Self {
        Self(Arc::new(Inner {
            xl,
            lease,
            _library: None,
        }))
    }

    /// Loads the driver library.
    ///
    /// # Safety
    /// Loading runs the library's initialisation code; the caller must trust
    /// the resolved file. [`locate_vector_dll`] only yields an explicit
    /// override or the System32 copy. When neither exists the plain name
    /// `vxlapi64.dll` is handed to the Windows loader (application
    /// directory, System32, `PATH`, ...): that is the standard way vendor
    /// tools find the driver, but a malicious `vxlapi64.dll` placed in such
    /// a directory would be loaded. Set `CANEXUS_VECTOR_DLL` to pin the file.
    pub(crate) unsafe fn load() -> Result<Self, Error> {
        let library = match locate_vector_dll() {
            // A located file that fails to load (wrong bitness, missing
            // dependency) keeps the OS error instead of reading "not found".
            // SAFETY: trust is required from the caller.
            Some(path) => unsafe { Library::new(path) }.map_err(Error::Load)?,
            None if std::env::var_os(VECTOR_DLL_ENV).is_some() || !cfg!(windows) => {
                return Err(Error::DriverNotFound)
            }
            // SAFETY: see the function documentation.
            None => unsafe { Library::new(VECTOR_DLL_NAME) }.map_err(|_| Error::DriverNotFound)?,
        };
        macro_rules! symbol {
            ($name:literal) => {
                // SAFETY: the symbol is copied while the library is alive
                // and used with the documented XL signature.
                *unsafe { library.get($name) }.map_err(Error::Load)?
            };
        }
        let xl = XlTable {
            open_driver: symbol!(b"xlOpenDriver\0"),
            close_driver: symbol!(b"xlCloseDriver\0"),
            get_driver_config: symbol!(b"xlGetDriverConfig\0"),
            open_port: symbol!(b"xlOpenPort\0"),
            close_port: symbol!(b"xlClosePort\0"),
            can_fd_set_configuration: symbol!(b"xlCanFdSetConfiguration\0"),
            can_set_channel_bitrate: symbol!(b"xlCanSetChannelBitrate\0"),
            can_set_channel_output: symbol!(b"xlCanSetChannelOutput\0"),
            can_set_channel_mode: symbol!(b"xlCanSetChannelMode\0"),
            activate_channel: symbol!(b"xlActivateChannel\0"),
            deactivate_channel: symbol!(b"xlDeactivateChannel\0"),
            can_receive: symbol!(b"xlCanReceive\0"),
            receive: symbol!(b"xlReceive\0"),
            can_transmit_ex: symbol!(b"xlCanTransmitEx\0"),
            can_transmit: symbol!(b"xlCanTransmit\0"),
            can_request_chip_state: symbol!(b"xlCanRequestChipState\0"),
        };
        Ok(Self(Arc::new(Inner {
            xl,
            lease: Lease::process(),
            _library: Some(library),
        })))
    }

    /// Lists channels; the driver must be open (lease held by the caller).
    fn discover_locked(&self, out: &mut [Device]) -> Result<usize, u32> {
        let mut config = Box::new(XLdriverConfig::zeroed());
        // SAFETY: `config` is a live, writable XLdriverConfig.
        let result = unsafe { (self.0.xl.get_driver_config)(&mut *config) };
        if result != XL_SUCCESS {
            return Err(code(result));
        }
        let count = (config.channelCount as usize).min(XL_CONFIG_MAX_CHANNELS);
        let mut found = 0;
        for channel in config.channel.iter().take(count) {
            // Packed struct: copy scalars by value, never reference them.
            let bus = channel.channelBusCapabilities;
            let hardware = channel.hwType;
            let caps = channel.channelCapabilities;
            if bus & XL_BUS_ACTIVE_CAP_CAN == 0 || hardware == XL_HWTYPE_VIRTUAL {
                continue;
            }
            if found == out.len() {
                return Err(status::CAPACITY);
            }
            out[found] = Device {
                channel: u32::from(channel.channelIndex),
                device_id: channel.serialNumber,
                controller: u32::from(channel.hwChannel),
                capabilities: u32::from(caps & XL_CHANNEL_FLAG_CANFD_ISO_SUPPORT != 0),
            };
            found += 1;
        }
        Ok(found)
    }
}

impl Backend for VectorBackend {
    fn vendor(&self) -> Vendor {
        Vendor::Vector
    }

    fn discover(&self, out: &mut [Device]) -> Result<usize, u32> {
        let mut users = lock(&self.0.lease.users);
        acquire(&self.0.xl, &mut users)?;
        let result = self.discover_locked(out);
        release(&self.0.xl, &mut users);
        result
    }

    fn open(
        &self,
        device: &Device,
        timing: &Timing,
        mode: OpenMode,
    ) -> Result<Box<dyn Handle>, u32> {
        let xl = &self.0.xl;
        let tx = mode == OpenMode::Transmit;
        let fd = timing.data_bitrate != 0;
        if timing.nominal_bitrate == 0 || (fd && timing.clock_hz != FD_CLOCK_HZ) {
            return Err(status::BAD_TIMING);
        }
        let mut users = lock(&self.0.lease.users);
        acquire(xl, &mut users)?;
        // Identity recheck: the host's device list may be stale.
        let mut devices = [Device::default(); MAX_DEVICES];
        let found = match self.discover_locked(&mut devices) {
            Ok(count) => devices[..count].iter().any(|d| {
                d.channel == device.channel
                    && d.device_id == device.device_id
                    && d.controller == device.controller
                    && (!fd || d.capabilities != 0)
            }),
            Err(error) => {
                release(xl, &mut users);
                return Err(error);
            }
        };
        if !found || device.channel >= 64 {
            release(xl, &mut users);
            return Err(status::NOT_FOUND);
        }
        // XL channel masks are 1 << channelIndex.
        let mask: XLaccess = 1 << device.channel;
        // Request init access; granted only if no other application owns the
        // channel.
        let mut permission = mask;
        let mut port: XLportHandle = XL_INVALID_PORTHANDLE;
        // SAFETY: all pointers refer to live locals; the name is NUL-terminated.
        let result = unsafe {
            (xl.open_port)(
                &mut port,
                c"CANexus".as_ptr(),
                mask,
                &mut permission,
                if fd { RX_QUEUE_FD } else { RX_QUEUE_CLASSIC },
                if fd {
                    XL_INTERFACE_VERSION_V4
                } else {
                    XL_INTERFACE_VERSION_V3
                },
                XL_BUS_TYPE_CAN,
            )
        };
        if result != XL_SUCCESS {
            release(xl, &mut users);
            return Err(code(result));
        }
        let fail = |users: &mut usize, status: u32| -> Result<Box<dyn Handle>, u32> {
            // SAFETY: the port was opened above and is closed exactly once.
            let _ = unsafe { (xl.close_port)(port) };
            release(xl, users);
            Err(status)
        };
        let mut caps = if tx { CAP_TX } else { 0 };
        if permission & mask == mask {
            // Init access: this application owns bitrate and output mode.
            let result = if fd {
                let mut config = XLcanFdConf {
                    arbitrationBitRate: timing.nominal_bitrate,
                    sjwAbr: timing.nominal_sjw,
                    tseg1Abr: timing.nominal_tseg1,
                    tseg2Abr: timing.nominal_tseg2,
                    dataBitRate: timing.data_bitrate,
                    sjwDbr: timing.data_sjw,
                    tseg1Dbr: timing.data_tseg1,
                    tseg2Dbr: timing.data_tseg2,
                    ..XLcanFdConf::default()
                };
                // SAFETY: `config` is a live XLcanFdConf.
                unsafe { (xl.can_fd_set_configuration)(port, mask, &mut config) }
            } else {
                // SAFETY: plain call with integer arguments.
                unsafe { (xl.can_set_channel_bitrate)(port, mask, timing.nominal_bitrate) }
            };
            if result != XL_SUCCESS {
                return fail(&mut users, code(result));
            }
            // Set the output mode explicitly: the driver may keep a previous
            // one (silent for listening, normal for transmission).
            let output = if tx {
                XL_OUTPUT_MODE_NORMAL
            } else {
                XL_OUTPUT_MODE_SILENT
            };
            // SAFETY: plain call with integer arguments.
            let result = unsafe { (xl.can_set_channel_output)(port, mask, output) };
            if result != XL_SUCCESS {
                return fail(&mut users, code(result));
            }
            if tx {
                // TX receipts (echo events) for V3 and V4: tx = 1, txrq = 0.
                // SAFETY: plain call with integer arguments.
                let result = unsafe { (xl.can_set_channel_mode)(port, mask, 1, 0) };
                if result != XL_SUCCESS {
                    return fail(&mut users, code(result));
                }
            }
        } else if tx {
            // Transmission without init access would depend on another
            // application's bus configuration and ACK behaviour.
            return fail(&mut users, status::NO_INIT_ACCESS);
        } else {
            // Shared listen: join the channel as configured by its owner.
            caps |= CAP_NO_INIT;
        }
        // SAFETY: plain call with integer arguments.
        let result =
            unsafe { (xl.activate_channel)(port, mask, XL_BUS_TYPE_CAN, XL_ACTIVATE_NONE) };
        if result != XL_SUCCESS {
            return fail(&mut users, code(result));
        }
        // Best effort: a channel already bus-off at open is reported by the
        // first CHIP_STATE event; failure only delays that detection.
        // SAFETY: plain call with integer arguments.
        let _ = unsafe { (xl.can_request_chip_state)(port, mask) };
        Ok(Box::new(VectorHandle {
            inner: Arc::clone(&self.0),
            port,
            mask,
            v4: fd,
            caps,
            bus_off: false,
            health: BusHealth::default(),
            pending_event: None,
            last_event_state: None,
            last_chip_request: Instant::now(),
            reads_since_clock_check: 0,
            overflow_pending: false,
            overflow_status: 0,
            closed: false,
        }))
    }
}

/// One opened XL port. `v4` ports use `XLcanRxEvent` / `xlCanTransmitEx`
/// (CAN FD capable); other ports use `XLevent` / `xlCanTransmit`.
struct VectorHandle {
    inner: Arc<Inner>,
    port: XLportHandle,
    mask: XLaccess,
    v4: bool,
    caps: u32,
    bus_off: bool,
    health: BusHealth,
    /// Bus event produced by the latest `read` (taken by the channel).
    pending_event: Option<RawBusEvent>,
    /// Last state reported as an event; a state is reported only when it
    /// changes, so the periodic chip-state replies stay silent.
    last_event_state: Option<CanBusState>,
    last_chip_request: Instant,
    /// Reads since the clock was last consulted (see `CLOCK_CHECK_READS`).
    reads_since_clock_check: u32,
    /// An overflow arrives on a valid event: the event is returned first and
    /// the overflow is reported by the next `read`.
    overflow_pending: bool,
    overflow_status: u32,
    closed: bool,
}

fn fd_length(dlc: u8) -> usize {
    const TABLE: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 16, 20, 24, 32, 48, 64];
    TABLE[usize::from(dlc & 15)]
}

fn fill(out: &mut Record, id: u32, flags: u8, dlc: u8, data: &[u8], ticks: u64) {
    *out = Record::default();
    out.ticks = ticks;
    out.id = id & 0x1fff_ffff;
    out.flags = flags | u8::from(id & XL_CAN_EXT_MSG_ID != 0);
    out.dlc = dlc;
    out.data[..data.len()].copy_from_slice(data);
}

impl VectorHandle {
    fn record_chip_state(&mut self, bus: u8, tec: u8, rec: u8, ticks: u64) {
        let state = bus_state(bus);
        self.bus_off = state == BusState::BusOff;
        self.health.state = state;
        self.health.tx_errors = tec;
        self.health.rx_errors = rec;
        self.health.chip_state_reports = self.health.chip_state_reports.saturating_add(1);
        self.health.last_chip_state_ticks = Some(ticks);
        // Events: only transitions. The first report is a baseline and is
        // reported only when it is not the normal state; an unrecognised
        // report (`Unknown`) never claims a state.
        if let Some(entered) = state.to_can() {
            let first = self.last_event_state.is_none();
            if self.last_event_state != Some(entered) {
                self.last_event_state = Some(entered);
                if !(first && entered == CanBusState::ErrorActive) {
                    self.pending_event = Some(RawBusEvent {
                        ticks,
                        kind: CanBusEvent::StateChange {
                            state: entered,
                            tec,
                            rec,
                        },
                        tx: false,
                    });
                }
            }
        }
    }

    /// Counts an error frame and keeps it as the pending bus event. `code` is
    /// the vendor error code when the event carries one (V4 error events).
    fn count_error_frame(&mut self, code: Option<u8>, tx: bool, ticks: u64) {
        self.health.error_frames = self.health.error_frames.saturating_add(1);
        self.pending_event = Some(RawBusEvent {
            ticks,
            kind: CanBusEvent::ErrorFrame {
                kind: code.map_or(CanErrorKind::Unspecified, CanErrorKind::from_vector_code),
            },
            tx,
        });
    }

    /// Asks the driver for a chip-state event at most every
    /// [`CHIP_REQUEST_INTERVAL_MS`]; the answer arrives through the normal
    /// receive queue. Best effort, one non-blocking call, no allocation.
    fn request_chip_state_if_due(&mut self, queue_empty: bool) {
        // Under load every read returns a frame: consult the clock only
        // every CLOCK_CHECK_READS reads; an empty queue checks every time.
        self.reads_since_clock_check = self.reads_since_clock_check.wrapping_add(1);
        if !queue_empty
            && !self
                .reads_since_clock_check
                .is_multiple_of(CLOCK_CHECK_READS)
        {
            return;
        }
        let interval = Duration::from_millis(CHIP_REQUEST_INTERVAL_MS.load(Ordering::Relaxed));
        if self.last_chip_request.elapsed() < interval {
            return;
        }
        self.last_chip_request = Instant::now();
        // SAFETY: plain call with integer arguments.
        let _ = unsafe { (self.inner.xl.can_request_chip_state)(self.port, self.mask) };
    }

    fn read_v4(&mut self, out: &mut Record) -> (i32, u32) {
        let mut event = XLcanRxEvent::zeroed();
        // SAFETY: `event` is a live, writable XLcanRxEvent.
        let result = unsafe { (self.inner.xl.can_receive)(self.port, &mut event) };
        if result == XL_ERR_QUEUE_IS_EMPTY {
            return (0, 0);
        }
        if result != XL_SUCCESS {
            return (-1, code(result));
        }
        // The event itself is valid and returned; the overflow follows.
        if event.flagsChip & XL_CAN_QUEUE_OVERFLOW != 0 {
            self.overflow_pending = true;
            self.overflow_status = u32::from(event.flagsChip);
        }
        match event.tag {
            XL_CAN_EV_TAG_CHIP_STATE => {
                // SAFETY: tag selects the chip-state member; all-integer union.
                let chip = unsafe { event.tagData.canChipState };
                self.record_chip_state(
                    chip.busStatus,
                    chip.txErrorCounter,
                    chip.rxErrorCounter,
                    event.timeStampSync,
                );
                return (3, u32::from(chip.busStatus));
            }
            XL_CAN_EV_TAG_RX_ERROR | XL_CAN_EV_TAG_TX_ERROR => {
                // SAFETY: tag selects the error member; all-integer union.
                let code = unsafe { event.tagData.canError.errorCode };
                self.count_error_frame(
                    Some(code),
                    event.tag == XL_CAN_EV_TAG_TX_ERROR,
                    event.timeStampSync,
                );
                return (3, u32::from(event.tag));
            }
            XL_CAN_EV_TAG_RX_OK | XL_CAN_EV_TAG_TX_OK => {}
            other => return (4, u32::from(other)),
        }
        let tx_ok = event.tag == XL_CAN_EV_TAG_TX_OK;
        // SAFETY: canRxOkMsg and canTxOkMsg share one type and offset.
        let msg = unsafe { event.tagData.canRxOkMsg };
        if msg.msgFlags & XL_CAN_RXMSG_FLAG_EF != 0 {
            self.count_error_frame(None, tx_ok, event.timeStampSync);
            return (3, msg.msgFlags);
        }
        // A TX_OK carrying TE is a failed transmission, not a bus frame.
        if tx_ok && msg.msgFlags & XL_CAN_RXMSG_FLAG_TE != 0 {
            return (3, msg.msgFlags);
        }
        let edl = msg.msgFlags & XL_CAN_RXMSG_FLAG_EDL != 0;
        let flags = (if edl { 2 } else { 0 })
            | (if msg.msgFlags & XL_CAN_RXMSG_FLAG_BRS != 0 {
                4
            } else {
                0
            })
            | (if msg.msgFlags & XL_CAN_RXMSG_FLAG_ESI != 0 {
                8
            } else {
                0
            })
            | (if tx_ok { 16 } else { 0 })
            | (if msg.msgFlags & XL_CAN_RXMSG_FLAG_RTR != 0 {
                32
            } else {
                0
            });
        // Classic DLC codes 9..15 mean 8 data bytes.
        let dlc = if !edl && msg.dlc > 8 { 8 } else { msg.dlc & 15 };
        fill(out, msg.canId, flags, dlc, &msg.data, event.timeStampSync);
        (1, 0)
    }

    fn read_v3(&mut self, out: &mut Record) -> (i32, u32) {
        let mut event = XLevent::zeroed();
        let mut count: u32 = 1;
        // SAFETY: `count` and `event` are live; capacity is one event.
        let result = unsafe { (self.inner.xl.receive)(self.port, &mut count, &mut event) };
        if result == XL_ERR_QUEUE_IS_EMPTY {
            return (0, 0);
        }
        if result != XL_SUCCESS {
            return (-1, code(result));
        }
        if count == 0 {
            return (0, 0);
        }
        if event.flags & XL_EVENT_FLAG_OVERRUN != 0 {
            self.overflow_pending = true;
            self.overflow_status = u32::from(event.flags);
        }
        if event.tag == XL_CHIP_STATE {
            // SAFETY: tag selects the chip-state member; all-integer union.
            let chip = unsafe { event.tagData.chipState };
            self.record_chip_state(
                chip.busStatus,
                chip.txErrorCounter,
                chip.rxErrorCounter,
                event.timeStamp,
            );
            return (3, u32::from(chip.busStatus));
        }
        if event.tag != XL_RECEIVE_MSG {
            return (4, u32::from(event.tag));
        }
        // SAFETY: tag selects the message member; all-integer union.
        let msg = unsafe { event.tagData.msg };
        if msg.flags & XL_CAN_MSG_FLAG_ERROR_FRAME != 0 {
            self.count_error_frame(None, false, event.timeStamp);
            return (3, u32::from(msg.flags));
        }
        if msg.flags & XL_CAN_MSG_FLAG_TX_REQUEST != 0 {
            // Not a bus event yet; the completion event follows.
            return (4, u32::from(msg.flags));
        }
        let flags = (if msg.flags & XL_CAN_MSG_FLAG_TX_COMPLETED != 0 {
            16
        } else {
            0
        }) | (if msg.flags & XL_CAN_MSG_FLAG_REMOTE_FRAME != 0 {
            32
        } else {
            0
        });
        // Clamp: DLC codes 9..15 are legal classic frames with 8 bytes.
        let dlc = u8::try_from(msg.dlc.min(8)).unwrap_or(8);
        fill(out, msg.id, flags, dlc, &msg.data, event.timeStamp);
        (1, 0)
    }
}

impl Handle for VectorHandle {
    fn caps(&self) -> u32 {
        self.caps
    }

    fn read(&mut self, out: &mut Record) -> (i32, u32) {
        self.pending_event = None;
        if self.overflow_pending {
            self.overflow_pending = false;
            return (2, self.overflow_status);
        }
        let result = if self.v4 {
            self.read_v4(out)
        } else {
            self.read_v3(out)
        };
        self.request_chip_state_if_due(result.0 == 0);
        result
    }

    fn bus_health(&self) -> BusHealth {
        self.health
    }

    fn take_bus_event(&mut self) -> Option<RawBusEvent> {
        self.pending_event.take()
    }

    /// Non-blocking: hands one frame to the driver transmit queue.
    fn transmit(&mut self, frame: &Record) -> (i32, u32) {
        if self.caps & CAP_TX == 0 {
            return (-1, status::TX_DISABLED);
        }
        if self.bus_off {
            return (-1, status::BUS_OFF);
        }
        let ext = frame.flags & 1 != 0;
        let fdf = frame.flags & 2 != 0;
        let brs = frame.flags & 4 != 0;
        let rtr = frame.flags & 32 != 0;
        let bad = frame.flags & !(1 | 2 | 4 | 32) != 0
            || frame.reserved != [0; 2]
            || frame.id > if ext { 0x1fff_ffff } else { 0x7ff }
            || (fdf && !self.v4)
            || (brs && !fdf)
            || (rtr && fdf)
            || frame.dlc > if fdf { 15 } else { 8 };
        if bad {
            return (-1, status::BAD_FRAME);
        }
        let length = if rtr {
            0
        } else if fdf {
            fd_length(frame.dlc)
        } else {
            usize::from(frame.dlc)
        };
        let id = frame.id | if ext { XL_CAN_EXT_MSG_ID } else { 0 };
        let xl = &self.inner.xl;
        let mut sent: u32 = 0;
        let result = if self.v4 {
            let mut event = XLcanTxEvent::zeroed();
            event.tag = XL_CAN_EV_TAG_TX_MSG;
            event.transId = 0xFFFF;
            // SAFETY: writing a Copy field of an all-integer union.
            let msg = unsafe { &mut event.tagData.canMsg };
            msg.canId = id;
            msg.msgFlags = (if fdf { XL_CAN_TXMSG_FLAG_EDL } else { 0 })
                | (if brs { XL_CAN_TXMSG_FLAG_BRS } else { 0 })
                | (if rtr { XL_CAN_TXMSG_FLAG_RTR } else { 0 });
            msg.dlc = frame.dlc;
            msg.data[..length].copy_from_slice(&frame.data[..length]);
            // SAFETY: one live event; `sent` is a live out parameter.
            unsafe { (xl.can_transmit_ex)(self.port, self.mask, 1, &mut sent, &mut event) }
        } else {
            let mut event = XLevent::zeroed();
            event.tag = XL_TRANSMIT_MSG;
            // SAFETY: writing a Copy field of an all-integer union.
            let msg = unsafe { &mut event.tagData.msg };
            msg.id = id;
            msg.flags = if rtr { XL_CAN_MSG_FLAG_REMOTE_FRAME } else { 0 };
            msg.dlc = u16::from(frame.dlc);
            msg.data[..length].copy_from_slice(&frame.data[..length]);
            sent = 1;
            // SAFETY: one live XLevent; `sent` is a live in/out count.
            unsafe {
                (xl.can_transmit)(
                    self.port,
                    self.mask,
                    &mut sent,
                    std::ptr::from_mut(&mut event).cast::<c_void>(),
                )
            }
        };
        match result {
            XL_SUCCESS => (i32::from(sent != 1), 0),
            XL_ERR_QUEUE_IS_FULL => (1, 0),
            XL_ERR_HW_NOT_PRESENT => (-1, status::DISCONNECTED),
            other => (-1, code(other)),
        }
    }

    fn close(&mut self) -> Result<(), u32> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let xl = &self.inner.xl;
        let mut users = lock(&self.inner.lease.users);
        // SAFETY: the port is open and is closed exactly once.
        let deactivate = unsafe { (xl.deactivate_channel)(self.port, self.mask) };
        // SAFETY: as above.
        let close = unsafe { (xl.close_port)(self.port) };
        release(xl, &mut users);
        let first = if deactivate == XL_SUCCESS {
            close
        } else {
            deactivate
        };
        if first == XL_SUCCESS {
            Ok(())
        } else {
            Err(code(first))
        }
    }
}

impl Drop for VectorHandle {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests;
