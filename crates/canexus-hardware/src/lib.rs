//! Internal, versioned native hardware boundary. Vendor libraries are optional.
//! The safe Core never loads foreign code or depends on vendor SDKs.

use std::{path::Path, ptr::NonNull, sync::Arc};

use canexus_core::{
    can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameError, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    session::{CaptureInput, Generation, SessionError},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use libloading::Library;

pub mod vn1600;
pub mod worker;

const ABI: u32 = 1;
const MAX_CHANNELS: usize = 256;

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
struct Record {
    ticks: u64,
    id: u32,
    flags: u8,
    dlc: u8,
    data: [u8; 64],
    reserved: [u8; 2],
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
type Open =
    unsafe extern "C" fn(*const Device, *const Timing, *mut *mut std::ffi::c_void, *mut u32) -> i32;
type Read = unsafe extern "C" fn(*mut std::ffi::c_void, *mut Record, *mut u32) -> i32;
type Close = unsafe extern "C" fn(*mut std::ffi::c_void, *mut u32) -> i32;

/// Native boundary errors preserve the vendor status without inventing loss counts.
#[derive(Debug)]
pub enum Error {
    Load(libloading::Error),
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

struct Api {
    _library: Library,
    discover: Discover,
    open: Open,
    read: Read,
    close: Close,
    vendor: Vendor,
}

/// Optional driver library loaded from an explicitly selected absolute path.
pub struct Adapter(Arc<Api>);

impl Adapter {
    /// Loads a trusted CANexus native adapter, not an arbitrary vendor DLL.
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
        let (version, vendor, discover, open, read, close) = unsafe {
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
        Ok(Self(Arc::new(Api {
            _library: library,
            discover,
            open,
            read,
            close,
            vendor,
        })))
    }

    pub fn vendor(&self) -> Vendor {
        self.0.vendor
    }

    /// Lists at most MAX_CHANNELS native CAN channels.
    pub fn discover(&self) -> Result<Vec<Device>, Error> {
        let mut devices = [Device::default(); MAX_CHANNELS];
        let (mut count, mut status) = (0, 0);
        // SAFETY: the array has the exact advertised capacity.
        let result = unsafe {
            (self.0.discover)(
                devices.as_mut_ptr(),
                MAX_CHANNELS as u32,
                &mut count,
                &mut status,
            )
        };
        if result != 0 {
            return Err(Error::Driver(status));
        }
        if count as usize > MAX_CHANNELS {
            return Err(Error::InvalidRecord);
        }
        Ok(devices[..count as usize].to_vec())
    }

    /// Opens a receive-only physical channel; use a fresh source and clock domain
    /// per capture lifetime. Run all native calls on a non-GUI worker.
    pub fn open(
        &self,
        device: Device,
        timing: Timing,
        source: SourceId,
        channel: ChannelId,
        domain: ClockDomainId,
    ) -> Result<Channel, Error> {
        if !timing.valid() || (timing.data_bitrate != 0 && !device.supports_fd()) {
            return Err(Error::InvalidTiming);
        }
        let mut handle = std::ptr::null_mut();
        let mut status = 0;
        // SAFETY: input and output objects live through the synchronous call.
        if unsafe { (self.0.open)(&device, &timing, &mut handle, &mut status) } != 0 {
            return Err(Error::Driver(status));
        }
        Ok(Channel {
            api: Arc::clone(&self.0),
            handle: Some(NonNull::new(handle).ok_or(Error::InvalidRecord)?),
            source,
            channel,
            domain,
            sequence: 0,
            last_ticks: None,
            discontinuous: false,
            faulted: false,
        })
    }
}

/// Single-owner receive context. Construct and use it on the capture worker.
pub struct Channel {
    api: Arc<Api>,
    handle: Option<NonNull<std::ffi::c_void>>,
    source: SourceId,
    channel: ChannelId,
    domain: ClockDomainId,
    sequence: u64,
    last_ticks: Option<u64>,
    discontinuous: bool,
    faulted: bool,
}

impl Channel {
    /// Polls one driver event without waiting for a frame.
    pub fn poll(&mut self) -> Result<Poll, Error> {
        let handle = self.handle.ok_or(Error::Closed)?;
        if self.faulted {
            return Err(Error::Faulted);
        }
        let mut record = Record::default();
        let mut status = 0;
        // SAFETY: the handle is uniquely owned and the output buffer is live.
        let result = unsafe { (self.api.read)(handle.as_ptr(), &mut record, &mut status) };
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
                let resolution = match self.api.vendor {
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
            3 => Ok(Poll::BusStatus(status)),
            4 => Ok(Poll::Other(status)),
            _ => {
                self.faulted = true;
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
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };
        let mut status = 0;
        // SAFETY: ownership is consumed exactly once, even on cleanup failure.
        if unsafe { (self.api.close)(handle.as_ptr(), &mut status) } != 0 {
            return Err(Error::Driver(status));
        }
        Ok(())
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
