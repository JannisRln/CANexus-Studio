//! Experimental VN1600 USB interoperability foundation.
//!
//! The reference protocol was observed on VN1640A, not on the original VN1630.
//! Device identification is not a claim of operational compatibility.
//! The experimental VN1640A bench path is opt-in; no CAN TX is implemented.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

pub mod bench;
pub mod protocol;
pub mod tx;

#[cfg(target_os = "linux")]
mod async_rx;
#[cfg(target_os = "linux")]
pub mod native_usb;
#[cfg(target_os = "linux")]
pub mod usb;

/// USB vendor ID assigned to Vector Informatik.
pub const VECTOR_VID: u16 = 0x1248;

/// Distinct device identities. Do not select firmware by family name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Model {
    Vn1630,
    Vn1630A,
    Vn1640A,
    /// Conflicting model identification in available references.
    Ambiguous(u16),
    Other(u16),
}

impl Model {
    /// Classifies known USB IDs without granting channel or firmware access.
    pub const fn from_pid(pid: u16) -> Self {
        match pid {
            0x1060 => Self::Vn1630,
            0x1061 | 0x1062 => Self::Vn1630A,
            0x1072 => Self::Ambiguous(pid),
            0x1073 => Self::Vn1640A,
            other => Self::Other(other),
        }
    }

    /// The reference implementation is only established for this exact PID.
    pub const fn has_reference_protocol(self) -> bool {
        matches!(self, Self::Vn1640A)
    }
}

/// A USB device descriptor from Linux sysfs. Bus/address is transient.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UsbDevice {
    pub model: Model,
    pub pid: u16,
    pub bus: u8,
    pub address: u8,
    pub serial: Option<String>,
    pub product: Option<String>,
    pub bcd_device: Option<u16>,
    pub sysfs_path: PathBuf,
}

/// Discovery failures are explicit rather than reporting an empty bus.
#[derive(Debug)]
pub struct DiscoveryError {
    pub path: PathBuf,
    pub error: io::Error,
}

fn read(path: &Path) -> Result<String, DiscoveryError> {
    fs::read_to_string(path)
        .map(|value| value.trim().to_owned())
        .map_err(|error| DiscoveryError {
            path: path.to_owned(),
            error,
        })
}

fn number<T>(path: &Path, parse: impl FnOnce(&str) -> Option<T>) -> Result<T, DiscoveryError> {
    let value = read(path)?;
    parse(&value).ok_or_else(|| DiscoveryError {
        path: path.to_owned(),
        error: io::Error::new(io::ErrorKind::InvalidData, "invalid USB descriptor"),
    })
}

fn hex(path: &Path) -> Result<u16, DiscoveryError> {
    number(path, |value| u16::from_str_radix(value, 16).ok())
}

fn decimal(path: &Path) -> Result<u8, DiscoveryError> {
    number(path, |value| value.parse::<u8>().ok().filter(|n| *n > 0))
}

fn optional(path: &Path) -> Result<Option<String>, DiscoveryError> {
    match read(path) {
        Ok(value) if value.is_empty() => Ok(None),
        Ok(value) => Ok(Some(value)),
        Err(error) if error.error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Enumerates Vector USB devices from a Linux sysfs USB device directory.
/// This reads descriptors only, never opens a device or changes a driver.
/// A caller may supply a fixture directory for deterministic tests.
pub fn discover_at(root: &Path) -> Result<Vec<UsbDevice>, DiscoveryError> {
    let entries = fs::read_dir(root).map_err(|error| DiscoveryError {
        path: root.to_owned(),
        error,
    })?;
    let mut devices = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|error| DiscoveryError {
                path: root.to_owned(),
                error,
            })?
            .path();
        match hex(&path.join("idVendor")) {
            Ok(VECTOR_VID) => {}
            Ok(_) => continue,
            // USB interfaces and unplugged entries need not have idVendor.
            Err(error) if error.error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let pid = hex(&path.join("idProduct"))?;
        let bcd_device = match hex(&path.join("bcdDevice")) {
            Ok(value) => Some(value),
            Err(error) if error.error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        devices.push(UsbDevice {
            model: Model::from_pid(pid),
            pid,
            bus: decimal(&path.join("busnum"))?,
            address: decimal(&path.join("devnum"))?,
            serial: optional(&path.join("serial"))?,
            product: optional(&path.join("product"))?,
            bcd_device,
            sysfs_path: path,
        });
    }
    devices.sort_by_key(|device| (device.bus, device.address));
    Ok(devices)
}

/// Enumerates devices on the running Linux host.
#[cfg(target_os = "linux")]
pub fn discover() -> Result<Vec<UsbDevice>, DiscoveryError> {
    discover_at(Path::new("/sys/bus/usb/devices"))
}
