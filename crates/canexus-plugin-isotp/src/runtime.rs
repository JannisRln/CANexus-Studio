//! Adapter for the application's existing permission-gated plugin host.
//!
//! The application owner chooses the source, generation, clock and bounded
//! output sink, and registers this runtime explicitly. The host checks
//! ReceiveCapture before every delivery; this adapter has no service access
//! or transmit action. The owner must close the runtime on feed revocation
//! or capture stop and must not reuse it for a replacement subscription.

use std::time::Duration;

use canexus_core::{
    plugin_host::{
        capture::Delivery, Capabilities, Context, Fault, Kind, Manifest, Runtime, CONTRACT_VERSION,
    },
    protocol_plugin::ProtocolPlugin,
};

use crate::{
    monitor::{Monitor, Notice},
    plugin::Isotp,
};

/// Read-only application host metadata, distinct from the internal typed
/// protocol registry contract. A declaration is not a permission grant.
pub const MANIFEST: Manifest<'static> = Manifest {
    id: Isotp::MANIFEST.id,
    version: Isotp::MANIFEST.version,
    contract_version: CONTRACT_VERSION,
    kind: Kind::Protocol,
    capabilities: Capabilities {
        discover_capture: false,
        read_capture_health: false,
        receive_capture: true,
    },
    actions: &[],
};

/// Typed callback adapter for a single authorized capture subscription.
/// A synchronous sink must be nonblocking and bound any data it retains.
/// The clock returns monotonic delivery time, not raw bus ticks.
pub struct MonitorRuntime<C, F> {
    monitor: Monitor,
    clock: C,
    emit: F,
}

impl<C, F> MonitorRuntime<C, F>
where
    C: FnMut() -> Duration + Send,
    F: for<'a> FnMut(Notice<'a>) + Send,
{
    /// Wraps prevalidated local state without opening devices or granting access.
    pub fn new(monitor: Monitor, clock: C, emit: F) -> Self {
        Self {
            monitor,
            clock,
            emit,
        }
    }
}

impl<C, F> Runtime for MonitorRuntime<C, F>
where
    C: FnMut() -> Duration + Send,
    F: for<'a> FnMut(Notice<'a>) + Send,
{
    fn invoke(
        &mut self,
        _action: &str,
        _request: &[u8],
        _reply: &mut [u8],
        _context: &mut Context<'_>,
    ) -> Result<usize, Fault> {
        Err(Fault(1))
    }

    fn on_capture(&mut self, delivery: Delivery<'_>) -> Result<(), Fault> {
        if self
            .monitor
            .consume_delivery(delivery, (self.clock)(), &mut self.emit)
            .is_err()
        {
            // Fail closed after a contract violation; the host detaches the
            // feed and records the fault. No later callback can resume state.
            let _ = self.monitor.close(&mut self.emit);
            return Err(Fault(2));
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Result<(), Fault> {
        self.monitor.close(&mut self.emit).map_err(|_| Fault(3))
    }
}
