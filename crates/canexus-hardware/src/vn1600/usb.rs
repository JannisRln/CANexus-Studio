//! Explicit, diagnostic-only libusb access on Linux.
//!
//! No reset, configuration change, kernel-driver detach, firmware upload,
//! bus activation, or CAN transmission. A claimed interface is always released.

use std::{ffi::c_void, path::Path, ptr};

use libloading::Library;

use super::{
    protocol::{boot_info_request, boot_info_response, WireError, BOOT_INFO_SIZE},
    Model, UsbDevice, VECTOR_VID,
};

const CMD_OUT: u8 = 0x01;
const CMD_IN: u8 = 0x82;
const TIMEOUT_MS: u32 = 2000;

type Context = *mut c_void;
type Device = *mut c_void;
type Handle = *mut c_void;
type Init = unsafe extern "C" fn(*mut Context) -> i32;
type Exit = unsafe extern "C" fn(Context);
type List = unsafe extern "C" fn(Context, *mut *mut Device) -> isize;
type FreeList = unsafe extern "C" fn(*mut Device, i32);
type Location = unsafe extern "C" fn(Device) -> u8;
type Descriptor = unsafe extern "C" fn(Device, *mut UsbDescriptor) -> i32;
type Open = unsafe extern "C" fn(Device, *mut Handle) -> i32;
type Close = unsafe extern "C" fn(Handle);
type Interface = unsafe extern "C" fn(Handle, i32) -> i32;
type StringDescriptor = unsafe extern "C" fn(Handle, u8, *mut u8, i32) -> i32;
type Bulk = unsafe extern "C" fn(Handle, u8, *mut u8, i32, *mut i32, u32) -> i32;

#[repr(C)]
#[derive(Default)]
struct UsbDescriptor {
    length: u8,
    descriptor_type: u8,
    bcd_usb: u16,
    device_class: u8,
    device_subclass: u8,
    device_protocol: u8,
    max_packet_size: u8,
    vendor: u16,
    product: u16,
    bcd_device: u16,
    manufacturer_index: u8,
    product_index: u8,
    serial_index: u8,
    configurations: u8,
}

#[derive(Debug)]
pub enum ProbeError {
    InvalidPath,
    Load(libloading::Error),
    Usb(i32),
    MissingDevice,
    IdentityChanged,
    UnsupportedModel(Model),
    InterfaceBusy,
    ShortTransfer,
    Wire(WireError),
}

struct Api {
    _library: Library,
    init: Init,
    exit: Exit,
    list: List,
    free_list: FreeList,
    bus: Location,
    address: Location,
    descriptor: Descriptor,
    open: Open,
    close: Close,
    kernel_active: Interface,
    claim: Interface,
    release: Interface,
    string_descriptor: StringDescriptor,
    bulk: Bulk,
}

impl Api {
    unsafe fn load(path: &Path) -> Result<Self, ProbeError> {
        if !path.is_absolute() {
            return Err(ProbeError::InvalidPath);
        }
        // SAFETY: the caller selects a trusted, ABI-compatible libusb library.
        let library = unsafe { Library::new(path) }.map_err(ProbeError::Load)?;
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                // SAFETY: libusb's documented C ABI defines the exact symbol type.
                *unsafe { library.get::<$ty>(concat!($name, "\0").as_bytes()) }
                    .map_err(ProbeError::Load)?
            }};
        }
        Ok(Self {
            init: symbol!("libusb_init", Init),
            exit: symbol!("libusb_exit", Exit),
            list: symbol!("libusb_get_device_list", List),
            free_list: symbol!("libusb_free_device_list", FreeList),
            bus: symbol!("libusb_get_bus_number", Location),
            address: symbol!("libusb_get_device_address", Location),
            descriptor: symbol!("libusb_get_device_descriptor", Descriptor),
            open: symbol!("libusb_open", Open),
            close: symbol!("libusb_close", Close),
            kernel_active: symbol!("libusb_kernel_driver_active", Interface),
            claim: symbol!("libusb_claim_interface", Interface),
            release: symbol!("libusb_release_interface", Interface),
            string_descriptor: symbol!("libusb_get_string_descriptor_ascii", StringDescriptor),
            bulk: symbol!("libusb_bulk_transfer", Bulk),
            _library: library,
        })
    }
}

struct UsbContext<'a> {
    api: &'a Api,
    context: Context,
}

impl Drop for UsbContext<'_> {
    fn drop(&mut self) {
        // SAFETY: context was initialized successfully and owns no live handles.
        unsafe { (self.api.exit)(self.context) };
    }
}

struct DeviceList<'a> {
    api: &'a Api,
    list: *mut Device,
}

impl Drop for DeviceList<'_> {
    fn drop(&mut self) {
        // SAFETY: list was returned by libusb and is released exactly once.
        unsafe { (self.api.free_list)(self.list, 1) };
    }
}

struct Port<'a> {
    api: &'a Api,
    handle: Handle,
    claimed: bool,
}

impl Drop for Port<'_> {
    fn drop(&mut self) {
        // SAFETY: handle is live and uniquely owned.
        unsafe {
            if self.claimed {
                (self.api.release)(self.handle, 0);
            }
            (self.api.close)(self.handle);
        }
    }
}

fn check(status: i32) -> Result<(), ProbeError> {
    if status == 0 {
        Ok(())
    } else {
        Err(ProbeError::Usb(status))
    }
}

/// Reads the VN1640A boot-information response through the actual USB interface.
/// This experimental diagnostic sends only the reference boot-info query.
/// It must not be used on an active measurement or vehicle network.
///
/// # Safety
/// The caller must trust the selected libusb shared library, verify that the
/// exact device is on an isolated bench and accept the experimental protocol.
/// The query has not been validated on physical hardware by CANexus.
pub unsafe fn probe_boot_info(library: &Path, selected: &UsbDevice) -> Result<Vec<u8>, ProbeError> {
    if selected.model != Model::Vn1640A || selected.pid != 0x1073 {
        return Err(ProbeError::UnsupportedModel(selected.model));
    }
    // SAFETY: the caller accepts the library and experimental protocol.
    let api = unsafe { Api::load(library)? };
    let mut context = ptr::null_mut();
    // SAFETY: output pointer is valid for one context handle.
    check(unsafe { (api.init)(&mut context) })?;
    let context = UsbContext { api: &api, context };
    let mut list = ptr::null_mut();
    // SAFETY: the context is live; list is a valid out parameter.
    let count = unsafe { (api.list)(context.context, &mut list) };
    if count < 0 {
        return Err(ProbeError::Usb(count as i32));
    }
    if list.is_null() {
        return Err(ProbeError::MissingDevice);
    }
    let list = DeviceList { api: &api, list };
    for index in 0..count as usize {
        // SAFETY: libusb returns count initialized device pointers.
        let device = unsafe { *list.list.add(index) };
        if device.is_null() {
            continue;
        }
        // SAFETY: list keeps the device live for the duration of these calls.
        let (bus, address) = unsafe { ((api.bus)(device), (api.address)(device)) };
        if (bus, address) != (selected.bus, selected.address) {
            continue;
        }
        let mut descriptor = UsbDescriptor::default();
        // SAFETY: the C-layout descriptor is a valid output buffer.
        check(unsafe { (api.descriptor)(device, &mut descriptor) })?;
        if descriptor.vendor != VECTOR_VID
            || descriptor.product != selected.pid
            || selected
                .bcd_device
                .is_some_and(|version| version != descriptor.bcd_device)
        {
            return Err(ProbeError::IdentityChanged);
        }
        let mut handle = ptr::null_mut();
        // SAFETY: device is live, output pointer is valid.
        check(unsafe { (api.open)(device, &mut handle) })?;
        if handle.is_null() {
            return Err(ProbeError::MissingDevice);
        }
        let mut port = Port {
            api: &api,
            handle,
            claimed: false,
        };
        if let Some(serial) = &selected.serial {
            if descriptor.serial_index == 0 {
                return Err(ProbeError::IdentityChanged);
            }
            let mut actual = [0; 256];
            // SAFETY: descriptor index is from libusb, buffer is sized as advertised.
            let length = unsafe {
                (api.string_descriptor)(
                    handle,
                    descriptor.serial_index,
                    actual.as_mut_ptr(),
                    actual.len() as i32,
                )
            };
            if length < 0 {
                return Err(ProbeError::Usb(length));
            }
            if actual.get(..length as usize) != Some(serial.as_bytes()) {
                return Err(ProbeError::IdentityChanged);
            }
        }
        // SAFETY: handle is open, interface 0 is the reference command interface.
        match unsafe { (api.kernel_active)(handle, 0) } {
            0 => {}
            1 => return Err(ProbeError::InterfaceBusy),
            status => return Err(ProbeError::Usb(status)),
        }
        // SAFETY: the interface is unclaimed by a kernel driver. libusb refuses
        // a competing userspace claim. Never detach or reset automatically.
        check(unsafe { (api.claim)(handle, 0) })?;
        port.claimed = true;

        let mut request = boot_info_request();
        let mut transferred = 0;
        // SAFETY: the buffer lives for this synchronous, finite transfer.
        check(unsafe {
            (api.bulk)(
                handle,
                CMD_OUT,
                request.as_mut_ptr(),
                request.len() as i32,
                &mut transferred,
                TIMEOUT_MS,
            )
        })?;
        if transferred != request.len() as i32 {
            return Err(ProbeError::ShortTransfer);
        }
        let mut response = [0; BOOT_INFO_SIZE];
        transferred = 0;
        // SAFETY: the response buffer is valid for the advertised capacity.
        check(unsafe {
            (api.bulk)(
                handle,
                CMD_IN,
                response.as_mut_ptr(),
                response.len() as i32,
                &mut transferred,
                TIMEOUT_MS,
            )
        })?;
        let response = response
            .get(..usize::try_from(transferred).map_err(|_| ProbeError::ShortTransfer)?)
            .ok_or(ProbeError::ShortTransfer)?;
        boot_info_response(response).map_err(ProbeError::Wire)?;
        // SAFETY: release exactly once, then Port closes the live handle.
        let status = unsafe { (api.release)(handle, 0) };
        port.claimed = false;
        check(status)?;
        return Ok(response.to_vec());
    }
    Err(ProbeError::MissingDevice)
}
