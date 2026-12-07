//! Bounded background monitoring of explicitly bound project ELF snapshots.
//!
//! The worker has no scheduler or adapter access. It revokes shared artifact
//! validity before notifying the host; a lost/coalesced wake is never a grant.
//! The host must still tick and validate authorization at dispatch.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use canexus_core::xcp::can_host::MAX_SESSIONS;

use crate::ElfRevisionMonitor;

/// Bound on the number of explicitly selected artifact snapshots per worker.
pub const MAX_WATCHED_ELFS: usize = MAX_SESSIONS;

const MIN_INTERVAL: Duration = Duration::from_millis(10);
const MAX_INTERVAL: Duration = Duration::from_secs(2);

/// Failure to establish the resource monitor.
#[derive(Debug)]
pub enum ElfWatchError {
    /// At least one and at most MAX_WATCHED_ELFS monitors are required.
    InvalidCount,
    /// Polling interval must be between 10 ms and 2 s inclusive.
    InvalidInterval,
    /// The OS could not start the monitor thread.
    Spawn(io::Error),
}

type Wake = dyn Fn() + Send + Sync;

struct Scope {
    monitors: Vec<ElfRevisionMonitor>,
    closed: AtomicBool,
    wake: Arc<Wake>,
}

impl Scope {
    fn close(&self) {
        // Do not wait for a worker stuck in filesystem I/O. Revoking tokens
        // does not acquire a filesystem or adapter lock.
        self.closed.store(true, Ordering::Release);
        for monitor in &self.monitors {
            monitor.invalidate();
        }
        // Both explicit close and worker exit may race here. Every caller
        // revokes all tokens synchronously; duplicate wakes are harmless.
        (self.wake)();
    }
}

/// Revokes on every thread exit, including unexpected panic or disconnect.
struct ExitGuard(Arc<Scope>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Owner of one fixed, bounded set of active ELF revision monitors.
///
/// Keep this handle alive for the lifetime of the bindings. Stop or drop it
/// on project close/reload. A replacement project must use fresh snapshots.
/// Neither stop nor drop waits for a filesystem call or the worker to exit.
pub struct ElfWatchWorker {
    scope: Arc<Scope>,
    stop: Option<SyncSender<()>>,
    thread: JoinHandle<()>,
}

impl ElfWatchWorker {
    /// Starts one worker, scanning immediately and then after each interval.
    ///
    /// The wake sender should be a bounded, positive-capacity host command
    /// queue. The supplied constructor must be a cheap, non-panicking wake
    /// message (not a command that transmits). No notification blocks on the
    /// receiver. A full queue coalesces wakes: the host must tick on every
    /// iteration, not only on receipt of this message. The host should
    /// service normal timers even when no wake is received.
    ///
    /// On any start failure, all supplied monitors are revoked. Starting the
    /// monitor never creates a session, reads ELF contents, or authorizes TX.
    pub fn start<T: Send + 'static>(
        monitors: Vec<ElfRevisionMonitor>,
        interval: Duration,
        wake: SyncSender<T>,
        signal: fn() -> T,
    ) -> Result<Self, ElfWatchError> {
        let scope = Arc::new(Scope {
            monitors,
            closed: AtomicBool::new(false),
            wake: Arc::new(move || {
                let _ = wake.try_send(signal());
            }),
        });
        if scope.monitors.is_empty() || scope.monitors.len() > MAX_WATCHED_ELFS {
            scope.close();
            return Err(ElfWatchError::InvalidCount);
        }
        if !(MIN_INTERVAL..=MAX_INTERVAL).contains(&interval) {
            scope.close();
            return Err(ElfWatchError::InvalidInterval);
        }
        let (stop, receiver) = mpsc::sync_channel(1);
        let guard = ExitGuard(Arc::clone(&scope));
        let thread = thread::Builder::new()
            .name("project-elf-watch".into())
            .spawn(move || {
                run(&guard.0, &receiver, interval);
                drop(guard);
            })
            .map_err(|error| {
                scope.close();
                ElfWatchError::Spawn(error)
            })?;
        Ok(Self {
            scope,
            stop: Some(stop),
            thread,
        })
    }

    /// Synchronously revoke all tokens and signal the host. Worker shutdown
    /// is cooperative; no join or filesystem operation occurs here.
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            self.scope.close();
            let _ = stop.try_send(());
        }
    }

    /// Whether stop has been requested or the worker has failed/exited.
    #[must_use]
    pub fn is_stopped(&self) -> bool {
        self.scope.closed.load(Ordering::Acquire)
    }

    /// True when the thread has actually exited, useful for lifecycle tests
    /// and worker reaping without blocking the GUI/capture owner.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

impl Drop for ElfWatchWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(scope: &Scope, stop: &Receiver<()>, interval: Duration) {
    // At most MAX_WATCHED_ELFS entries, and at most one wake per newly
    // revoked monitor. Do not accumulate events or clone artifact bytes.
    let mut reported = [false; MAX_WATCHED_ELFS];
    loop {
        for (monitor, reported) in scope.monitors.iter().zip(&mut reported) {
            if scope.closed.load(Ordering::Acquire)
                || !matches!(stop.try_recv(), Err(TryRecvError::Empty))
            {
                return;
            }
            if !*reported && !monitor.check() {
                *reported = true;
                // Notify immediately, not after checking other paths that
                // could be on a slow filesystem. Revocation already happened.
                (scope.wake)();
            }
        }
        match stop.recv_timeout(interval) {
            Err(RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}
