//! Bridge trusted native commands and read-only capture into the scoped Core host.
//!
//! The native module and its instance stay on one owner thread. The adapter
//! makes synchronous, bounded requests from the Core worker; no capture
//! producer, GUI callback, or independent background I/O is involved.

use crate::{capture, supported_capabilities, Error, Module};
use canexus_core::{
    plugin_host::{
        self, capture::Delivery, Action, Context, Fault, Host, Manifest, Runtime, MAX_PAYLOAD_BYTES,
    },
    plugin_package::trust::{ArtifactImage, Store},
};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
        Arc, RwLock,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

/// Process-wide ceiling on native bridge threads, including startup/teardown.
pub const MAX_NATIVE_WORKERS: usize = 16;
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Reserve an idle worker counter without admitting a concurrent startup.
/// The sentinel is above the normal slot limit and is never a worker count.
pub(crate) struct IdleReservation<'a>(&'a AtomicUsize);

impl<'a> IdleReservation<'a> {
    pub(crate) fn acquire(counter: &'a AtomicUsize, limit: usize) -> Option<Self> {
        counter
            .compare_exchange(0, limit + 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for IdleReservation<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

pub(crate) fn reserve_idle_workers() -> Option<IdleReservation<'static>> {
    IdleReservation::acquire(&ACTIVE_WORKERS, MAX_NATIVE_WORKERS)
}

/// Bridge fault codes are host-defined, not untrusted native status codes.
pub const FAULT_UNAPPROVED: Fault = Fault(0x4e00_0001);
pub const FAULT_NATIVE: Fault = Fault(0x4e00_0002);
pub const FAULT_WORKER: Fault = Fault(0x4e00_0003);
pub const FAULT_WORKER_LIMIT: Fault = Fault(0x4e00_0004);
pub const FAULT_TRUST: Fault = Fault(0x4e00_0005);
pub const FAULT_BOUNDS: Fault = Fault(0x4e00_0006);
pub const FAULT_TIMEOUT: Fault = Fault(0x4e00_0007);

/// Maximum owner-worker wait for a native startup, call or teardown phase.
/// A deadline does not cancel native code or guarantee that it has unloaded.
pub const NATIVE_PHASE_TIMEOUT: Duration = Duration::from_secs(5);

fn native_fault(error: Error) -> Fault {
    match error {
        Error::Unapproved => FAULT_UNAPPROVED,
        Error::UnknownAction
        | Error::RequestTooLarge
        | Error::ReplyBufferTooSmall
        | Error::CaptureTooLarge => FAULT_BOUNDS,
        _ => FAULT_NATIVE,
    }
}

/// One shared owner-side approval store, never exposed to native code.
pub type SharedTrust = Arc<RwLock<Store>>;

fn snapshot(trust: &SharedTrust) -> Result<Store, Fault> {
    trust
        .read()
        .map(|store| store.clone())
        .map_err(|_| FAULT_TRUST)
}

/// Prepared metadata borrows the actual verified package, not leaked static
/// strings. The owner keeps this definition alive until the host is dropped.
pub struct Definition<'image> {
    image: &'image Arc<ArtifactImage>,
    actions: Vec<Action<'image>>,
}

impl<'image> Definition<'image> {
    #[must_use]
    pub fn new(image: &'image Arc<ArtifactImage>) -> Self {
        let actions = image
            .manifest()
            .actions()
            .iter()
            .map(|action| Action {
                id: &action.id,
                title: &action.title,
                max_request_bytes: action.max_request_bytes,
                max_reply_bytes: action.max_reply_bytes,
            })
            .collect();
        Self { image, actions }
    }

    /// The host sees the exact metadata bound to the approved image.
    #[must_use]
    pub fn manifest(&self) -> Manifest<'_> {
        let manifest = self.image.manifest();
        Manifest {
            id: manifest.id(),
            version: manifest.version(),
            contract_version: manifest.host_contract(),
            kind: manifest.kind(),
            capabilities: manifest.capabilities(),
            actions: &self.actions,
        }
    }

    /// Register a disabled, non-executing factory. Loading occurs only when
    /// the owner explicitly enables and opens the plugin through the host.
    ///
    /// # Safety
    /// The owner must uphold Module::load's native code, dependency and
    /// private staging-root contract for every subsequent factory execution,
    /// including execution on a dedicated thread and teardown. This is not
    /// a sandbox. The owner must never call the host from a GUI/capture thread.
    pub unsafe fn register<'project>(
        &'project self,
        host: &mut Host<'project>,
        trust: SharedTrust,
        staging_root: PathBuf,
    ) -> Result<(), plugin_host::Error> {
        // Only receive is implemented for ABI 2. Discovery and health
        // callbacks remain unsupported; fail before loading a library.
        if !supported_capabilities(self.manifest().capabilities) {
            return Err(plugin_host::Error::UndeclaredCapability);
        }
        let image = Arc::clone(self.image);
        host.register(self.manifest(), move || {
            // SAFETY: registration required the owner to uphold the native
            // trust and staging contract for every factory execution.
            unsafe {
                NativeRuntime::start(Arc::clone(&image), Arc::clone(&trust), staging_root.clone())
            }
        })
    }
}

/// Held by the native thread, not by its request sender. A slot is not
/// released until the library has been unloaded and the worker exits.
struct WorkerSlot;

impl WorkerSlot {
    fn acquire() -> Result<Self, Fault> {
        ACTIVE_WORKERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_NATIVE_WORKERS).then_some(count + 1)
            })
            .map_err(|_| FAULT_WORKER_LIMIT)?;
        Ok(Self)
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        ACTIVE_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

enum Request {
    Invoke {
        action: String,
        bytes: Vec<u8>,
        capacity: usize,
    },
    Capture(Vec<u8>),
    Close,
}

type Response = Result<Vec<u8>, Fault>;

struct NativeRuntime {
    requests: Option<SyncSender<Request>>,
    responses: Receiver<Response>,
    finished: Receiver<()>,
    worker: Option<JoinHandle<()>>,
    timeout: Duration,
    terminal_fault: Option<Fault>,
    cancelled: Arc<AtomicBool>,
}

impl NativeRuntime {
    /// # Safety
    /// Same contract as Definition::register and Module::load.
    unsafe fn start(
        image: Arc<ArtifactImage>,
        trust: SharedTrust,
        root: PathBuf,
    ) -> Result<Self, Fault> {
        // Reject unapproved images before reserving a worker slot.
        if !snapshot(&trust)?.is_approved(image.pin()) {
            return Err(FAULT_UNAPPROVED);
        }
        let slot = WorkerSlot::acquire()?;
        // One slot per direction lets the owner submit without blocking and
        // lets a late reply drain after the owner has abandoned the worker.
        // The owner still permits only one synchronous in-flight request.
        let (send_request, requests) = mpsc::sync_channel(1);
        let (responses, receive_response) = mpsc::sync_channel(1);
        let (send_finished, finished) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::Builder::new()
            .name("canexus-native-plugin".into())
            .spawn(move || {
                // SAFETY: start's caller guarantees the native trust contract.
                unsafe { run_worker(image, trust, root, requests, responses, &worker_cancelled) };
                // Completion means the library and instance have been dropped.
                drop(slot);
                let _ = send_finished.send(());
            })
            .map_err(|_| FAULT_WORKER)?;
        let mut runtime = Self {
            requests: Some(send_request),
            responses: receive_response,
            finished,
            worker: Some(worker),
            timeout: NATIVE_PHASE_TIMEOUT,
            terminal_fault: None,
            cancelled,
        };
        match runtime.receive() {
            Ok(_) => Ok(runtime),
            Err(fault) => {
                runtime.requests.take();
                runtime.join()?;
                Err(fault)
            }
        }
    }

    fn abandon(&mut self, fault: Fault) {
        self.terminal_fault = Some(fault);
        self.cancelled.store(true, Ordering::Release);
        // No subsequent request or late response can be delivered. A stuck
        // native thread retains its worker slot and library until it exits.
        self.requests.take();
        self.worker.take();
    }

    fn receive(&mut self) -> Response {
        match self.responses.recv_timeout(self.timeout) {
            Ok(result) => result,
            Err(error) => {
                let fault = match error {
                    RecvTimeoutError::Timeout => FAULT_TIMEOUT,
                    RecvTimeoutError::Disconnected => FAULT_WORKER,
                };
                self.abandon(fault);
                Err(fault)
            }
        }
    }

    fn request(&mut self, request: Request) -> Response {
        let sender = self
            .requests
            .as_ref()
            .ok_or(self.terminal_fault.unwrap_or(FAULT_WORKER))?;
        if sender.try_send(request).is_err() {
            self.abandon(FAULT_WORKER);
            return Err(FAULT_WORKER);
        }
        self.receive()
    }

    fn join(&mut self) -> Result<(), Fault> {
        if let Some(worker) = self.worker.take() {
            // A Close reply alone does not prove that native library
            // destructors have finished. Wait for the worker completion fence.
            match self.finished.recv_timeout(self.timeout) {
                Ok(()) => worker.join().map_err(|_| FAULT_WORKER),
                Err(error) => {
                    let fault = match error {
                        RecvTimeoutError::Timeout => FAULT_TIMEOUT,
                        RecvTimeoutError::Disconnected => FAULT_WORKER,
                    };
                    self.abandon(fault);
                    Err(fault)
                }
            }
        } else {
            Ok(())
        }
    }

    fn stop(&mut self) -> Result<(), Fault> {
        if let Some(fault) = self.terminal_fault {
            return Err(fault);
        }
        let result = if self.requests.is_some() {
            self.request(Request::Close).map(|_| ())
        } else {
            Ok(())
        };
        self.requests.take();
        let joined = self.join();
        result.and(joined)
    }
}

impl Runtime for NativeRuntime {
    fn invoke(
        &mut self,
        action: &str,
        request: &[u8],
        reply: &mut [u8],
        _context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        if action.len() > 128
            || request.len() > MAX_PAYLOAD_BYTES
            || reply.len() > MAX_PAYLOAD_BYTES
        {
            return Err(FAULT_BOUNDS);
        }
        let bytes = self.request(Request::Invoke {
            action: action.to_owned(),
            bytes: request.to_vec(),
            capacity: reply.len(),
        })?;
        if bytes.len() > reply.len() {
            return Err(FAULT_BOUNDS);
        }
        reply[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }

    fn on_capture(&mut self, delivery: Delivery<'_>) -> Result<(), Fault> {
        capture::deliver(delivery, |bytes| {
            self.request(Request::Capture(bytes))?;
            Ok(())
        })
    }

    fn shutdown(&mut self) -> Result<(), Fault> {
        self.stop()
    }

    fn terminal_fault(&self) -> Option<Fault> {
        self.terminal_fault
    }
}

impl Drop for NativeRuntime {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// # Safety
/// Caller must uphold the native code and filesystem trust contract.
unsafe fn run_worker(
    image: Arc<ArtifactImage>,
    trust: SharedTrust,
    root: PathBuf,
    requests: Receiver<Request>,
    responses: SyncSender<Response>,
    cancelled: &AtomicBool,
) {
    if cancelled.load(Ordering::Acquire) {
        return;
    }
    // Snapshot under the lock, then drop the lock before any native call.
    // A revocation completed before the next request is always observed.
    let startup = snapshot(&trust).and_then(|store| {
        // SAFETY: the owner has explicitly accepted this native library.
        unsafe { Module::load(&store, &image, &root) }.map_err(native_fault)
    });
    let module = match startup {
        Ok(module) => module,
        Err(fault) => {
            let _ = responses.send(Err(fault));
            return;
        }
    };
    drop(image);
    if cancelled.load(Ordering::Acquire) {
        return;
    }
    let mut instance =
        match snapshot(&trust).and_then(|store| module.open(&store).map_err(native_fault)) {
            Ok(instance) => instance,
            Err(fault) => {
                let _ = responses.send(Err(fault));
                return;
            }
        };
    if cancelled.load(Ordering::Acquire) || responses.send(Ok(Vec::new())).is_err() {
        return;
    }
    while let Ok(request) = requests.recv() {
        // A request already inside a native callback cannot be interrupted.
        // Do not deliberately start a queued request after abandonment.
        if cancelled.load(Ordering::Acquire) {
            return;
        }
        match request {
            Request::Invoke {
                action,
                bytes,
                capacity,
            } => {
                let result = snapshot(&trust).and_then(|store| {
                    let mut reply = vec![0; capacity];
                    let written = instance
                        .invoke(&store, &action, &bytes, &mut reply)
                        .map_err(native_fault)?;
                    reply.truncate(written);
                    Ok(reply)
                });
                if responses.send(result).is_err() {
                    return;
                }
            }
            Request::Capture(bytes) => {
                let result = snapshot(&trust).and_then(|store| {
                    instance
                        .receive_chunk(&store, &bytes)
                        .map(|()| Vec::new())
                        .map_err(native_fault)
                });
                if responses.send(result).is_err() {
                    return;
                }
            }
            Request::Close => {
                let result = instance.close().map(|()| Vec::new()).map_err(native_fault);
                let _ = responses.send(result);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_abandons_worker_and_never_accepts_late_reply() {
        let (requests, receive_request) = mpsc::sync_channel(1);
        let (send_response, responses) = mpsc::sync_channel(1);
        let (send_finished, finished) = mpsc::sync_channel(1);
        let mut runtime = NativeRuntime {
            requests: Some(requests),
            responses,
            finished,
            worker: None,
            timeout: Duration::ZERO,
            terminal_fault: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        // Keep both worker endpoints live but deliberately do not reply.
        assert_eq!(runtime.request(Request::Close), Err(FAULT_TIMEOUT));
        assert!(matches!(receive_request.try_recv(), Ok(Request::Close)));
        assert!(runtime.cancelled.load(Ordering::Acquire));
        send_response.send(Ok(vec![42])).unwrap();
        assert_eq!(runtime.request(Request::Close), Err(FAULT_TIMEOUT));
        assert_eq!(runtime.terminal_fault(), Some(FAULT_TIMEOUT));
        assert_eq!(runtime.stop(), Err(FAULT_TIMEOUT));
        drop(send_finished);
    }

    #[test]
    fn worker_slots_are_bounded_and_reusable() {
        let mut slots: Vec<_> = (0..MAX_NATIVE_WORKERS)
            .map(|_| WorkerSlot::acquire().unwrap())
            .collect();
        assert!(matches!(WorkerSlot::acquire(), Err(FAULT_WORKER_LIMIT)));
        let called = std::cell::Cell::new(false);
        assert!(matches!(
            crate::panel_session::with_quiescent_sessions(|| called.set(true)),
            Err(crate::panel_session::Error::Busy)
        ));
        assert!(!called.get());
        slots.pop();
        slots.push(WorkerSlot::acquire().unwrap());
        assert!(matches!(WorkerSlot::acquire(), Err(FAULT_WORKER_LIMIT)));
        drop(slots);
        assert_eq!(ACTIVE_WORKERS.load(Ordering::Acquire), 0);
        let reservation = reserve_idle_workers().unwrap();
        assert!(matches!(WorkerSlot::acquire(), Err(FAULT_WORKER_LIMIT)));
        assert!(reserve_idle_workers().is_none());
        drop(reservation);
        assert!(WorkerSlot::acquire().is_ok());
        crate::panel_session::with_quiescent_sessions(|| {
            assert!(matches!(WorkerSlot::acquire(), Err(FAULT_WORKER_LIMIT)));
            assert!(matches!(
                crate::panel_session::with_quiescent_sessions(|| ()),
                Err(crate::panel_session::Error::Busy)
            ));
        })
        .unwrap();
        assert!(WorkerSlot::acquire().is_ok());
    }
}
