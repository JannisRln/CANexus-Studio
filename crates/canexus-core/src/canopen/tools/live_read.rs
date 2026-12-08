//! Read-only SDO operations shared by a live CANopen explorer and other hosts.
//!
//! The caller owns the measurement session, transport fence, device capability,
//! fresh heartbeat, exclusive route and current TX authorization. This module
//! neither establishes these prerequisites nor opens or drives an adapter.
//! All traffic uses the existing SDO host and central scheduler.

use crate::{
    canopen::{
        dictionary::{Access, Address, DataType, Value, ValueError},
        eds::Description,
        sdo::{
            client::{Completion, Config, Endpoint, Request},
            scheduler::{
                host::{Failure, Host},
                Error as OwnerError, Live, Status,
            },
            Direction, Object,
        },
    },
    transmit::TxScheduler,
};
use std::time::Duration;

/// Invalid manual address or inconsistent device description.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    InvalidAddress,
    NodeMismatch,
    MissingObject(Address),
    WriteOnly(Address),
}

/// Admission failure. No transaction handle is returned on failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StartError {
    EndpointMismatch,
    InsufficientPayloadCapacity,
    WritePermission,
    Host(Failure),
}

/// Immutable selection of a read target and optional scalar interpretation.
/// The description is metadata only; it is not a permission grant.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadPlan {
    endpoint: Endpoint,
    address: Address,
    data_type: Option<DataType>,
}

impl ReadPlan {
    /// Explicit manual read without a device description. No type is guessed.
    pub fn raw(endpoint: Endpoint, address: Address) -> Result<Self, PlanError> {
        if address.index == 0 {
            return Err(PlanError::InvalidAddress);
        }
        Ok(Self {
            endpoint,
            address,
            data_type: None,
        })
    }

    /// Select a readable entry from an EDS/DCF bound to this node (or unbound).
    /// Unsupported scalar types can still be read as raw bytes. A factory
    /// default or configured value is not needed to read the actual device.
    pub fn described(
        endpoint: Endpoint,
        description: &Description,
        address: Address,
    ) -> Result<Self, PlanError> {
        let mut plan = Self::raw(endpoint, address)?;
        if description.node().is_some_and(|node| node != endpoint.node) {
            return Err(PlanError::NodeMismatch);
        }
        let object = description
            .object(address)
            .ok_or(PlanError::MissingObject(address))?;
        if object.access == Access::WriteOnly {
            return Err(PlanError::WriteOnly(address));
        }
        plan.data_type = object.entry().map(|entry| entry.data_type);
        Ok(plan)
    }

    /// Bind an immutable selection to the transport owner's generation.
    /// This does not establish a drain fence or grant transmission permission.
    #[must_use]
    pub const fn with_generation(mut self, generation: u64) -> Self {
        self.endpoint.generation = generation;
        self
    }

    #[must_use]
    pub const fn endpoint(&self) -> Endpoint {
        self.endpoint
    }

    #[must_use]
    pub const fn address(&self) -> Address {
        self.address
    }

    #[must_use]
    pub const fn data_type(&self) -> Option<DataType> {
        self.data_type
    }

    const fn object(&self) -> Object {
        Object {
            index: self.address.index,
            subindex: self.address.subindex,
        }
    }

    fn validate_config(&self, config: Config) -> Result<(), StartError> {
        if config.endpoint != self.endpoint {
            return Err(StartError::EndpointMismatch);
        }
        if self
            .data_type
            .is_some_and(|kind| usize::from(kind.bytes()) > config.max_payload)
        {
            return Err(StartError::InsufficientPayloadCapacity);
        }
        Ok(())
    }

    /// Register a new upload on an exclusive, transport-fenced route.
    /// Registration does not send anything. The owning worker must drive the
    /// host and route dispatches, actual TX reports and original RX events.
    pub fn start(
        self,
        config: Config,
        live: Live<'_>,
        host: &mut Host<'static>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<ReadOperation, StartError> {
        self.validate_config(config)?;
        host.register_owned(config, self.object(), Request::Upload, live, scheduler, now)
            .map_err(StartError::Host)?;
        Ok(ReadOperation(self))
    }

    /// Replace a terminal route with a strictly newer operation generation.
    /// The caller MUST establish the actual transport drain and delayed-RX
    /// fence first. Queue withdrawal alone does not establish this fence.
    pub fn start_after_drain(
        self,
        previous: Endpoint,
        config: Config,
        live: Live<'_>,
        host: &mut Host<'static>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<ReadOperation, StartError> {
        self.validate_config(config)?;
        host.replace_drained_owned(
            previous,
            config,
            self.object(),
            Request::Upload,
            live,
            scheduler,
            now,
        )
        .map_err(StartError::Host)?;
        Ok(ReadOperation(self))
    }
}

/// Interpretation of an actual upload. Raw bytes remain available even if
/// the description is incompatible or the meaningful length is unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Interpretation {
    Raw,
    Scalar(Value),
    UnknownLength,
    InvalidScalar(ValueError),
}

/// Completed upload with its original final response evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadResult<'a> {
    pub completion: Completion,
    pub bytes: &'a [u8],
    pub interpretation: Interpretation,
}

/// A presentation-facing view of one registered operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadState<'a> {
    /// The operation generation is no longer present in the original host.
    Missing,
    InProgress(Status),
    Failed(OwnerError),
    /// The host does not contain the expected upload. Never show success.
    UnexpectedCompletion,
    Complete(ReadResult<'a>),
}

/// A successful registration. Retain the immutable description selection
/// until the operation completes; never reinterpret an in-flight response
/// with a newly selected EDS or a different measurement session.
#[derive(Debug)]
pub struct ReadOperation(ReadPlan);

impl ReadOperation {
    #[must_use]
    pub const fn plan(&self) -> &ReadPlan {
        &self.0
    }

    /// Inspect the same host used for registration, without driving it or
    /// allocating/copying the uploaded payload. A complete protocol upload
    /// is distinct from a successful scalar interpretation.
    #[must_use]
    pub fn state<'a>(&self, host: &'a Host<'_>) -> ReadState<'a> {
        let Some(status) = host.status(self.0.endpoint) else {
            return ReadState::Missing;
        };
        match status {
            Status::Complete(_) => {
                let Some((completion, bytes)) = host.uploaded(self.0.endpoint) else {
                    return ReadState::UnexpectedCompletion;
                };
                if completion.object != self.0.object() || completion.direction != Direction::Upload
                {
                    return ReadState::UnexpectedCompletion;
                }
                let interpretation = match (self.0.data_type, completion.size) {
                    (None, _) => Interpretation::Raw,
                    (Some(_), None) => Interpretation::UnknownLength,
                    (Some(kind), Some(_)) => match kind.decode(bytes) {
                        Ok(value) => Interpretation::Scalar(value),
                        Err(error) => Interpretation::InvalidScalar(error),
                    },
                };
                ReadState::Complete(ReadResult {
                    completion,
                    bytes,
                    interpretation,
                })
            }
            Status::Failed(error) => ReadState::Failed(error),
            pending => ReadState::InProgress(pending),
        }
    }
}

/// Physical read evidence from driver reports and hardware TX echoes.
pub mod physical;
