//! Internal, statically linked protocol plugin lifecycle.
//!
//! This is a trusted Rust control-plane contract, not an external ABI or
//! permission boundary. No plugin receives a hardware or scheduler handle.
//! The owner wires typed subscribers and authorized commands separately.

pub mod builtin;
pub mod j1939;

use std::{
    any::{Any, TypeId},
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
};

/// Revision of the internal registry contract, not the public SDK version.
pub const CONTRACT_VERSION: u16 = 1;

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);

/// Input contract implemented by a protocol plugin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input {
    /// Source-qualified typed CAN observations.
    CanObservation,
    /// Transport-framed protocol packets, not raw network frames.
    TransportPacket,
}

/// Immutable discovery metadata. Capabilities are not permission grants.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Manifest {
    pub id: &'static str,
    pub version: [u16; 3],
    pub contract_version: u16,
    pub input: Input,
    /// Whether the protocol can construct requests (not transmit them).
    pub request_planning: bool,
    /// Folder names below `canexus/` created with a new project. Each must
    /// satisfy [`crate::plugin_package::valid_project_folder`].
    pub project_folders: &'static [&'static str],
}

/// A statically linked protocol factory with typed configuration and state.
///
/// Factories must create only local protocol state; they must not open devices
/// or start background workers. The host owns transport and authorization.
pub trait ProtocolPlugin: 'static {
    const MANIFEST: Manifest;
    type Config;
    type Instance: Send + 'static;
    type Error;

    /// Constructs independent protocol state for one configured endpoint.
    fn create(config: Self::Config) -> Result<Self::Instance, Self::Error>;
}

/// Opaque process-local instance identity. Never recycled, even across hosts.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Handle(u64);

/// Registry control-plane failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidId,
    IncompatibleVersion { requested: u16, supported: u16 },
    DuplicateId,
    PluginLimit,
    InstanceLimit,
    UnknownPlugin,
    Disabled,
    WrongPluginType,
    Busy,
    StaleHandle,
    HandleExhausted,
}

/// Failure to open an instance, retaining the factory's typed error.
#[derive(Debug, Eq, PartialEq)]
pub enum OpenError<E> {
    Host(Error),
    Factory(E),
}

struct Registration {
    manifest: Manifest,
    plugin_type: TypeId,
    enabled: bool,
}

struct Instance {
    plugin_id: &'static str,
    plugin_type: TypeId,
    state: Box<dyn Any + Send>,
}

/// Bounded, single-owner registry for trusted protocol implementations.
///
/// Allocate and resolve handles on the control plane, then borrow typed
/// state for processing a batch. No per-event type erasure or allocation is
/// needed. One registry belongs to one runtime project; destroy it on close.
/// Active transport teardown must occur before closing its protocol state.
pub struct Registry {
    plugins: BTreeMap<&'static str, Registration>,
    instances: BTreeMap<Handle, Instance>,
    max_plugins: usize,
    max_instances: usize,
}

fn check_version(requested: u16) -> Result<(), Error> {
    if requested == CONTRACT_VERSION {
        Ok(())
    } else {
        Err(Error::IncompatibleVersion {
            requested,
            supported: CONTRACT_VERSION,
        })
    }
}

impl Registry {
    /// Constructs an empty registry with owner-selected count limits.
    #[must_use]
    pub fn new(max_plugins: usize, max_instances: usize) -> Self {
        Self {
            plugins: BTreeMap::new(),
            instances: BTreeMap::new(),
            max_plugins,
            max_instances,
        }
    }

    /// Registers a factory's identity and compatibility without opening it.
    pub fn register<P: ProtocolPlugin>(&mut self) -> Result<(), Error> {
        let manifest = P::MANIFEST;
        check_version(manifest.contract_version)?;
        if manifest.id.is_empty()
            || manifest.id.len() > 128
            || !manifest.id.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'-' | b'_')
            })
        {
            return Err(Error::InvalidId);
        }
        if self.plugins.contains_key(manifest.id) {
            return Err(Error::DuplicateId);
        }
        if self.plugins.len() >= self.max_plugins {
            return Err(Error::PluginLimit);
        }
        self.plugins.insert(
            manifest.id,
            Registration {
                manifest,
                plugin_type: TypeId::of::<P>(),
                enabled: true,
            },
        );
        Ok(())
    }

    /// Discovers enabled manifests in stable ID order.
    pub fn discover(&self) -> impl Iterator<Item = Manifest> + '_ {
        self.plugins
            .values()
            .filter(|plugin| plugin.enabled)
            .map(|plugin| plugin.manifest)
    }

    /// Changes availability. Live instances must be closed first.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Result<(), Error> {
        let plugin = self.plugins.get_mut(id).ok_or(Error::UnknownPlugin)?;
        if !enabled
            && self
                .instances
                .values()
                .any(|instance| instance.plugin_id == id)
        {
            return Err(Error::Busy);
        }
        plugin.enabled = enabled;
        Ok(())
    }

    /// Opens a fresh instance of an explicitly registered, enabled factory.
    pub fn open<P: ProtocolPlugin>(
        &mut self,
        version: u16,
        config: P::Config,
    ) -> Result<Handle, OpenError<P::Error>> {
        check_version(version).map_err(OpenError::Host)?;
        let registration = self
            .plugins
            .get(P::MANIFEST.id)
            .ok_or(OpenError::Host(Error::UnknownPlugin))?;
        if registration.plugin_type != TypeId::of::<P>() {
            return Err(OpenError::Host(Error::WrongPluginType));
        }
        if !registration.enabled {
            return Err(OpenError::Host(Error::Disabled));
        }
        if self.instances.len() >= self.max_instances {
            return Err(OpenError::Host(Error::InstanceLimit));
        }
        let state = P::create(config).map_err(OpenError::Factory)?;
        let id = NEXT_HANDLE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| OpenError::Host(Error::HandleExhausted))?;
        let handle = Handle(id);
        self.instances.insert(
            handle,
            Instance {
                plugin_id: registration.manifest.id,
                plugin_type: registration.plugin_type,
                state: Box::new(state),
            },
        );
        Ok(handle)
    }

    /// Resolves an instance only as its original registered factory type.
    pub fn get<P: ProtocolPlugin>(&self, handle: Handle) -> Result<&P::Instance, Error> {
        let instance = self.instances.get(&handle).ok_or(Error::StaleHandle)?;
        if instance.plugin_type != TypeId::of::<P>() {
            return Err(Error::WrongPluginType);
        }
        instance
            .state
            .downcast_ref::<P::Instance>()
            .ok_or(Error::WrongPluginType)
    }

    /// Borrows typed mutable state for owner-driven protocol processing.
    pub fn get_mut<P: ProtocolPlugin>(
        &mut self,
        handle: Handle,
    ) -> Result<&mut P::Instance, Error> {
        let instance = self.instances.get_mut(&handle).ok_or(Error::StaleHandle)?;
        if instance.plugin_type != TypeId::of::<P>() {
            return Err(Error::WrongPluginType);
        }
        instance
            .state
            .downcast_mut::<P::Instance>()
            .ok_or(Error::WrongPluginType)
    }

    /// Drops local protocol state and invalidates the handle permanently.
    ///
    /// The caller must first stop/drain associated transport operations.
    pub fn close(&mut self, handle: Handle) -> Result<(), Error> {
        self.instances
            .remove(&handle)
            .map(|_| ())
            .ok_or(Error::StaleHandle)
    }
}
