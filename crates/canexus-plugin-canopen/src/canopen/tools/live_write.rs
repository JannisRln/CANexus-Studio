//! Immutable, typed SDO download selection for a transport-owned scheduler.
//! EDS metadata constrains values; it never grants physical permission.

use super::live_read::StartError;
use crate::{
    canopen::{
        dictionary::{Access, Address, DataType, EncodedValue, Value, ValueError},
        eds::{Description, Error as EdsError, Property},
        sdo::{
            client::{Completion, Config, Endpoint, Permission, Request},
            scheduler::{host::Host, Live, Status},
            Direction, Object,
        },
        Heartbeat,
    },
    transmit::TxScheduler,
};
use std::time::Duration;

/// Failure before a write is admitted. No frame has been queued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    InvalidAddress,
    NodeMismatch,
    MissingObject(Address),
    AccessDenied(Address),
    UnsupportedType(Address),
    SpecialCommand(Address),
    InvalidInput,
    Description(EdsError),
    Value(ValueError),
}

/// Fixed-size validated scalar download. No mutable EDS reference survives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WritePlan {
    endpoint: Endpoint,
    address: Address,
    data_type: DataType,
    value: Value,
    encoded: EncodedValue,
}

impl WritePlan {
    /// Validate the exact object, its access, type, representable width and
    /// declared limits (including node-dependent expressions). Persistence
    /// commands require a separate device-specific workflow.
    pub fn described(
        endpoint: Endpoint,
        description: &Description,
        address: Address,
        input: &str,
    ) -> Result<Self, PlanError> {
        if address.index == 0 {
            return Err(PlanError::InvalidAddress);
        }
        if matches!(address.index, 0x1010 | 0x1011) {
            return Err(PlanError::SpecialCommand(address));
        }
        if description.node().is_some_and(|node| node != endpoint.node) {
            return Err(PlanError::NodeMismatch);
        }
        let object = description
            .object(address)
            .ok_or(PlanError::MissingObject(address))?;
        if object.access != Access::ReadWrite {
            return Err(PlanError::AccessDenied(address));
        }
        let entry = object.entry().ok_or(PlanError::UnsupportedType(address))?;
        if input.trim().is_empty() || input.len() > 128 {
            return Err(PlanError::InvalidInput);
        }
        let value = object
            .checked_value(
                &Property {
                    value: input.trim().to_owned(),
                    line: 0,
                },
                Some(endpoint.node),
            )
            .map_err(PlanError::Description)?;
        let encoded = entry.data_type.encode(value).map_err(PlanError::Value)?;
        Ok(Self {
            endpoint,
            address,
            data_type: entry.data_type,
            value,
            encoded,
        })
    }

    /// Rebind only the operation generation, not the selected node or value.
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
    pub const fn data_type(&self) -> DataType {
        self.data_type
    }

    #[must_use]
    pub const fn value(&self) -> Value {
        self.value
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.encoded.bytes()
    }

    const fn object(&self) -> Object {
        Object {
            index: self.address.index,
            subindex: self.address.subindex,
        }
    }

    /// Register the download; its owner must establish the actual transport
    /// fence and maintain explicit write permission and PreOperational state.
    pub fn start(
        self,
        config: Config,
        live: Live<'_>,
        host: &mut Host<'static>,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<(), StartError> {
        if config.endpoint != self.endpoint {
            return Err(StartError::EndpointMismatch);
        }
        if config.max_payload < self.bytes().len() {
            return Err(StartError::InsufficientPayloadCapacity);
        }
        if live.device.permission != Permission::ReadWrite
            || live.device.state != Some(Heartbeat::PreOperational)
        {
            return Err(StartError::WritePermission);
        }
        host.register_owned(
            config,
            self.object(),
            Request::Download(self.bytes()),
            live,
            scheduler,
            now,
        )
        .map_err(StartError::Host)
    }

    /// Check only a matching server acknowledgement. This is not a readback
    /// or evidence of nonvolatile persistence.
    #[must_use]
    pub fn acknowledged(&self, host: &Host<'_>) -> Option<Completion> {
        match host.status(self.endpoint)? {
            Status::Complete(done)
                if done.object == self.object()
                    && done.direction == Direction::Download
                    && done.size == Some(self.bytes().len()) =>
            {
                Some(done)
            }
            _ => None,
        }
    }
}
