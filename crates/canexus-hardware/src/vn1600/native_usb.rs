//! Native Linux asynchronous USB transport using nusb's safe endpoint queues.
//!
//! The physical operation is experimental and must be explicitly opted into.
//! No reset, kernel-driver detach, persistent firmware update or CAN TX.

use std::{sync::atomic::AtomicBool, time::Duration};

use canexus_core::session::CaptureInput;
use nusb::{
    transfer::{Buffer, Bulk, In, Out, TransferError},
    Endpoint, MaybeFuture,
};

use super::{
    async_rx::{Completion, Queue, Stream, DRAIN_TIMEOUT, TRANSFER_BYTES},
    bench::{
        self, AsyncError, Config, DrainReport, Firmware, MultiConfig, Outcome, Transport,
        TransportError,
    },
    UsbDevice, VECTOR_VID,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum OpenError {
    Validation(bench::Fault),
    MissingDevice,
    IdentityChanged,
    Usb(String),
    InvalidEndpoint,
}

#[derive(Debug)]
pub struct RunReport {
    pub outcome: Outcome,
    pub release_error: Option<String>,
}

fn setup_error(error: impl std::fmt::Display) -> OpenError {
    OpenError::Usb(error.to_string())
}

fn async_error(error: TransferError) -> AsyncError {
    match error {
        TransferError::Cancelled => AsyncError::Cancelled,
        TransferError::Stall => AsyncError::Stall,
        TransferError::Disconnected => AsyncError::Disconnected,
        TransferError::Fault => AsyncError::Fault,
        TransferError::InvalidArgument => AsyncError::InvalidArgument,
        TransferError::Unknown(code) => AsyncError::Unknown(code),
    }
}

struct RxQueue(Endpoint<Bulk, In>);

impl Queue for RxQueue {
    type Buffer = Buffer;

    fn pending(&self) -> usize {
        self.0.pending()
    }

    fn allocate(&self, size: usize) -> Self::Buffer {
        self.0.allocate(size)
    }

    fn submit(&mut self, buffer: Self::Buffer) {
        self.0.submit(buffer);
    }

    fn wait(&mut self, timeout: Duration) -> Option<Completion<Self::Buffer>> {
        self.0
            .wait_next_complete(timeout)
            .map(|completion| Completion {
                buffer: completion.buffer,
                status: completion.status.map_err(async_error),
            })
    }

    fn cancel(&mut self) {
        self.0.cancel_all();
    }

    fn reset(buffer: &mut Self::Buffer) {
        buffer.clear();
    }
}

struct Port {
    command_out: Endpoint<Bulk, Out>,
    command_in: Endpoint<Bulk, In>,
    events: Stream<RxQueue>,
    command_poisoned: bool,
}

fn is_deactivate(request: &[u8]) -> bool {
    request.len() == 24
        && request[..4] == 24u32.to_le_bytes()
        && request[4..8] == 0x30002u32.to_le_bytes()
        && request[8..16] == [0; 8]
        && u32::from_le_bytes(request[16..20].try_into().unwrap()) < 4
        && request[20..24] == [0; 4]
}

impl Port {
    fn send_out(&mut self, request: &[u8]) -> Result<(), TransportError> {
        if self.command_out.pending() != 0 {
            return Err(TransportError::Async(AsyncError::PendingTransfer));
        }
        self.command_out.submit(request.into());
        let Some(sent) = self.command_out.wait_next_complete(COMMAND_TIMEOUT) else {
            self.command_out.cancel_all();
            let reaped = self.command_out.wait_next_complete(DRAIN_TIMEOUT).is_some();
            return Err(TransportError::Async(if reaped {
                AsyncError::Timeout
            } else {
                AsyncError::UnreapedTransfer
            }));
        };
        sent.status
            .map_err(|error| TransportError::Async(async_error(error)))?;
        if sent.actual_len != request.len() {
            return Err(TransportError::ShortTransfer);
        }
        Ok(())
    }

    fn exchange_once(
        &mut self,
        request: &[u8],
        response: &mut [u8],
    ) -> Result<usize, TransportError> {
        if self.command_in.pending() != 0 {
            return Err(TransportError::Async(AsyncError::PendingTransfer));
        }
        self.send_out(request)?;

        // nusb requires IN sizes aligned to the endpoint's USB max packet.
        // Device response length still must fit the protocol's expected buffer.
        let size = response
            .len()
            .next_multiple_of(self.command_in.max_packet_size());
        self.command_in.submit(Buffer::new(size));
        let Some(received) = self.command_in.wait_next_complete(COMMAND_TIMEOUT) else {
            self.command_in.cancel_all();
            let reaped = self.command_in.wait_next_complete(DRAIN_TIMEOUT).is_some();
            return Err(TransportError::Async(if reaped {
                AsyncError::Timeout
            } else {
                AsyncError::UnreapedTransfer
            }));
        };
        received
            .status
            .map_err(|error| TransportError::Async(async_error(error)))?;
        let count = received.actual_len;
        if count > response.len() || count != received.buffer.len() {
            return Err(TransportError::ShortTransfer);
        }
        response[..count].copy_from_slice(&received.buffer);
        Ok(count)
    }
}

impl Transport for Port {
    fn exchange(&mut self, request: &[u8], response: &mut [u8]) -> Result<usize, TransportError> {
        if self.command_poisoned {
            // A stale reply cannot confirm a later command. On shutdown only,
            // attempt the exact deactivation OUT if no earlier OUT is pending.
            // Never report successful deactivation without a validated reply.
            if is_deactivate(request) {
                self.send_out(request)?;
                return Err(TransportError::Async(AsyncError::UnconfirmedDeactivation));
            }
            return Err(TransportError::Async(AsyncError::PendingTransfer));
        }
        let result = self.exchange_once(request, response);
        if result.is_err() {
            // Do not match a stale response against a later command.
            self.command_poisoned = true;
        }
        result
    }

    fn read_events(&mut self, response: &mut [u8]) -> Result<usize, TransportError> {
        self.events.read(response)
    }

    fn settle(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn begin_capture(&mut self) -> Result<(), TransportError> {
        self.events.begin()
    }

    fn finish_capture(&mut self) -> DrainReport {
        self.events.finish()
    }
}

/// Run the candidate VN1640A receive protocol using four queued 16 KiB
/// transfers. The native device and all endpoints remain on the service thread.
///
/// # Safety
/// Caller must attest the isolated bench, model/revision-matching firmware
/// provenance and unverified device behavior. A silent-mode command does not
/// prove electrical silence. The physical protocol is not hardware-qualified.
pub unsafe fn run_bench(
    selected: &UsbDevice,
    firmware: &Firmware<'_>,
    config: Config,
    input: &CaptureInput,
    cancel: &AtomicBool,
) -> Result<RunReport, OpenError> {
    // SAFETY: identical isolated-bench preconditions apply to one channel.
    unsafe {
        run_multi_bench(
            selected,
            firmware,
            config.multi(&[config.channel_config()]),
            input,
            cancel,
        )
    }
}

/// Run multiple explicitly mapped Classic CAN channels on one native device.
///
/// # Safety
/// Same conditions as run_bench; every selected bus must be isolated.
pub unsafe fn run_multi_bench(
    selected: &UsbDevice,
    firmware: &Firmware<'_>,
    config: MultiConfig<'_>,
    input: &CaptureInput,
    cancel: &AtomicBool,
) -> Result<RunReport, OpenError> {
    bench::validate_multi(selected, firmware, config).map_err(OpenError::Validation)?;
    let info = nusb::list_devices()
        .wait()
        .map_err(setup_error)?
        .find(|info| (info.busnum(), info.device_address()) == (selected.bus, selected.address))
        .ok_or(OpenError::MissingDevice)?;
    if info.vendor_id() != VECTOR_VID
        || info.product_id() != selected.pid
        || Some(info.device_version()) != selected.bcd_device
        || info.serial_number() != selected.serial.as_deref()
    {
        return Err(OpenError::IdentityChanged);
    }
    let device = info.open().wait().map_err(setup_error)?;
    let descriptor = device.device_descriptor();
    if descriptor.vendor_id() != VECTOR_VID
        || descriptor.product_id() != selected.pid
        || Some(descriptor.device_version()) != selected.bcd_device
    {
        return Err(OpenError::IdentityChanged);
    }
    // Claim without detach; a kernel-owned or otherwise busy interface fails.
    let interface = device.claim_interface(0).wait().map_err(setup_error)?;
    let index = descriptor
        .serial_number_string_index()
        .ok_or(OpenError::IdentityChanged)?;
    let language = device
        .get_string_descriptor_supported_languages(COMMAND_TIMEOUT)
        .wait()
        .map_err(setup_error)?
        .next()
        .ok_or(OpenError::IdentityChanged)?;
    let serial = device
        .get_string_descriptor(index, language, COMMAND_TIMEOUT)
        .wait()
        .map_err(setup_error)?;
    if Some(serial.as_str()) != selected.serial.as_deref() {
        return Err(OpenError::IdentityChanged);
    }

    let command_out = interface.endpoint::<Bulk, Out>(0x01).map_err(setup_error)?;
    let command_in = interface.endpoint::<Bulk, In>(0x82).map_err(setup_error)?;
    let events = interface.endpoint::<Bulk, In>(0x85).map_err(setup_error)?;
    if command_in.max_packet_size() == 0
        || command_in.max_packet_size() > 4096
        || events.max_packet_size() == 0
        || !4096usize.is_multiple_of(events.max_packet_size())
        || !TRANSFER_BYTES.is_multiple_of(events.max_packet_size())
    {
        return Err(OpenError::InvalidEndpoint);
    }
    let mut port = Port {
        command_out,
        command_in,
        events: Stream::new(RxQueue(events)),
        command_poisoned: false,
    };
    let outcome = bench::run_multi(&mut port, selected, firmware, config, input, cancel);
    // Drop endpoints before explicit release. If a request cannot be reaped
    // promptly, nusb owns its buffer until kernel cancellation completes.
    drop(port);
    let release_error = interface
        .release()
        .wait()
        .err()
        .map(|error| error.to_string());
    Ok(RunReport {
        outcome,
        release_error,
    })
}

#[cfg(test)]
mod tests {
    use super::is_deactivate;

    #[test]
    fn only_exact_deactivation_can_pass_poisoned_command_stream() {
        let mut bytes = [0; 24];
        bytes[..4].copy_from_slice(&24u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&0x30002u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&3u32.to_le_bytes());
        assert!(is_deactivate(&bytes));
        assert!(!is_deactivate(&bytes[..23]));
        bytes[16] = 4;
        assert!(!is_deactivate(&bytes));
        bytes[16] = 0;
        bytes[4..8].copy_from_slice(&0x30001u32.to_le_bytes());
        assert!(!is_deactivate(&bytes));
        bytes[4..8].copy_from_slice(&0x30002u32.to_le_bytes());
        bytes[20] = 1;
        assert!(!is_deactivate(&bytes));
    }
}
