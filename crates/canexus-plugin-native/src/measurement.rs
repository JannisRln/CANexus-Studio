//! Trusted, worker-only CXM0 preview over the existing command ABI.
//! Native code may hang or crash the process. Never call from GUI or capture.
use crate::{Error as NativeError, Instance, Module};
use canexus_core::{
    measurement::{
        external::ExternalAdapter,
        external_wire::{self as wire, Lifecycle},
        MeasurementSample, MeasurementSourceId,
    },
    plugin_package::trust::Store,
    time::ClockDomainId,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Native(NativeError),
    Wire(wire::Error),
}

/// A single passive virtual provider, with a host-assigned lease and clock map.
pub struct Provider<'a> {
    instance: Instance<'a>,
    adapter: ExternalAdapter,
    lease: u64,
    buffer: Vec<u8>,
}

impl<'a> Provider<'a> {
    /// Approval of the binary is mandatory in addition to the host's scope grant.
    pub fn start(
        module: &'a Module,
        store: &Store,
        source: MeasurementSourceId,
        lease: u64,
        granted: bool,
        clock: impl FnMut(u64) -> Option<ClockDomainId>,
    ) -> Result<Self, Error> {
        if !granted || lease == 0 {
            return Err(Error::Wire(wire::Error::Unauthorized));
        }
        let mut instance = module.open(store).map_err(Error::Native)?;
        let mut buffer = vec![0; wire::MAX_FRAME_BYTES];
        let n = instance
            .invoke(store, "measurement.discover", &[], &mut buffer)
            .map_err(Error::Native)?;
        let adapter = ExternalAdapter::activate(
            &buffer[..n],
            module.manifest.id(),
            source,
            lease,
            granted,
            clock,
        )
        .map_err(Error::Wire)?;
        let n = instance
            .invoke(
                store,
                "measurement.start",
                &lease.to_le_bytes(),
                &mut buffer,
            )
            .map_err(Error::Native)?;
        if n != 0 {
            return Err(Error::Wire(wire::Error::Malformed));
        }
        Ok(Self {
            instance,
            adapter,
            lease,
            buffer,
        })
    }
    pub fn adapter(&self) -> &ExternalAdapter {
        &self.adapter
    }
    /// Credits are free downstream slots. Zero credits never invoke native code.
    pub fn poll(
        &mut self,
        store: &Store,
        credits: usize,
        consume: impl FnMut(MeasurementSample<'_>),
    ) -> Result<usize, Error> {
        if self.adapter.lifecycle() != Lifecycle::Active {
            return Err(Error::Wire(wire::Error::Retired));
        }
        if let Err(e) = self.instance.module.authorized(store) {
            self.adapter.retire(Lifecycle::Revoked);
            return Err(Error::Native(e));
        }
        if credits == 0 {
            return Err(Error::Wire(wire::Error::Backpressure));
        }
        let count = credits.min(wire::MAX_RECORDS) as u16;
        let result = self
            .instance
            .invoke(
                store,
                "measurement.poll",
                &count.to_le_bytes(),
                &mut self.buffer,
            )
            .map_err(Error::Native)
            .and_then(|n| {
                self.adapter
                    .accept(&self.buffer[..n], usize::from(count), consume)
                    .map_err(Error::Wire)
            });
        if result.is_err() {
            self.adapter.retire(Lifecycle::Disconnected);
        }
        result
    }
    /// Fence locally first. Revocation may deny the callback but never teardown.
    pub fn cancel(mut self, store: &Store) -> Result<(), Error> {
        self.adapter.retire(Lifecycle::Cancelled);
        let result = self.instance.invoke(
            store,
            "measurement.cancel",
            &self.lease.to_le_bytes(),
            &mut self.buffer,
        );
        self.instance.close().map_err(Error::Native)?;
        match result {
            Ok(0) => Ok(()),
            Ok(_) => Err(Error::Wire(wire::Error::Malformed)),
            Err(e) => Err(Error::Native(e)),
        }
    }
}
