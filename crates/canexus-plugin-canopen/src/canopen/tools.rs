//! Typed, EDS-backed virtual SDO workflows. No physical transport is used.

use super::{
    dictionary::{Access, Address, Value, ValueError},
    eds::{Description, Error as EdsError, Property},
    sdo::{
        client::{
            self, Authorization, Config, Endpoint, Permission, Poll, Request, Transfer, Update,
        },
        virtual_node::{self, Fixture, Length, Node},
        Object,
    },
};
use crate::{
    can::CanFrame,
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::time::Duration;

/// Explicit simulated failure injected into a write operation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Fault {
    /// Deliver every frame.
    #[default]
    None,
    /// Disconnect before delivering the first write request.
    Disconnect,
    /// Drop the final write acknowledgement after the server processes it.
    LostAck,
}

/// A typed virtual read or verified write of a single scalar.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Report {
    /// Initial value observed by SDO upload.
    pub before: Value,
    /// Requested value, if this was a write.
    pub requested: Option<Value>,
    /// Value observed by a separate final SDO upload.
    pub verified: Value,
}

/// No report of success is returned for a failed or uncertain write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// An explicit node is required.
    MissingNode,
    /// Object not found in the resource.
    MissingObject(Address),
    /// No selected default or configured value.
    MissingValue(Address),
    /// Type is not supported as a scalar.
    UnsupportedType(Address),
    /// Read or read/write access is required for verification.
    AccessDenied(Address),
    /// A fault injection requires a write request.
    FaultWithoutWrite,
    /// Invalid expression, declared value or limits.
    Description(EdsError),
    /// Scalar wire representation error.
    Value(ValueError),
    /// Virtual device initialization or delivery failure.
    Virtual(virtual_node::Error),
    /// SDO transaction failed; a write may already have taken effect.
    Transfer(client::Error),
    /// A successful SDO response did not contain the expected data.
    VerificationMismatch,
    /// Bounded simulation scheduling did not terminate.
    StepLimit,
}

impl From<EdsError> for Error {
    fn from(error: EdsError) -> Self {
        Self::Description(error)
    }
}

impl From<ValueError> for Error {
    fn from(error: ValueError) -> Self {
        Self::Value(error)
    }
}

impl From<virtual_node::Error> for Error {
    fn from(error: virtual_node::Error) -> Self {
        Self::Virtual(error)
    }
}

impl From<client::Error> for Error {
    fn from(error: client::Error) -> Self {
        Self::Transfer(error)
    }
}

/// Synthetic observation identity and timeline for explicitly local simulation.
#[must_use]
pub fn observation(frame: CanFrame, sequence: u64) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(1),
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).expect("positive resolution"),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: frame,
    }
}

fn exchange(
    device: &mut Node,
    address: Object,
    request: Request<'_>,
    fault: Fault,
    generation: u64,
    tick: &mut u64,
) -> Result<Option<Vec<u8>>, Error> {
    let endpoint = Endpoint {
        source: SourceId::new(1),
        channel: ChannelId::new(1),
        node: device.id(),
        generation,
    };
    let config = Config {
        endpoint,
        max_payload: 8,
        confirmation_timeout: Duration::from_millis(10),
        response_timeout: Duration::from_millis(10),
        transfer_timeout: Duration::from_millis(100),
    };
    let auth = Authorization {
        endpoint,
        permission: match request {
            Request::Upload => Permission::ReadOnly,
            Request::Download(_) => Permission::ReadWrite,
        },
        state: device.state(),
    };
    let mut transfer = Transfer::new(config, address, request, auth, Duration::from_millis(*tick))?;
    for _ in 0..128 {
        *tick += 1;
        let now = Duration::from_millis(*tick);
        match transfer.poll(now, auth)? {
            Poll::Complete(_) => return Ok(transfer.uploaded().map(|(_, data)| data.to_vec())),
            Poll::Pending => {}
            Poll::Frame(proposal) => {
                if fault == Fault::Disconnect {
                    device.disconnect();
                    transfer.cancel();
                    return Err(Error::Transfer(client::Error::Cancelled));
                }
                transfer.confirm(proposal.token, true, now, auth)?;
                if let Some(reply) = device.receive(&proposal.frame, now)? {
                    // For expedited writes the initiation ACK is final. For
                    // segmented writes only the final segment's ACK is final.
                    let data = proposal.frame.data();
                    let last_write = matches!(request, Request::Download(_))
                        && ((data[0] & 0xe2 == 0x22) || (data[0] & 0xe1 == 1));
                    if fault == Fault::LostAck && last_write {
                        continue;
                    }
                    *tick += 1;
                    let reply = observation(reply, *tick);
                    if let Update::Complete(_) =
                        transfer.on_rx(generation, &reply, Duration::from_millis(*tick), auth)?
                    {
                        return Ok(transfer.uploaded().map(|(_, data)| data.to_vec()));
                    }
                }
            }
        }
    }
    Err(Error::StepLimit)
}

/// Builds a fresh virtual scalar from its selected EDS/DCF value, reads it
/// through SDO, optionally writes a validated expression, then reads it back.
///
/// The resource is never modified. The node is exclusively in-memory.
/// Read-only and constant values can be read; write-only values cannot be
/// verified and are refused. No default, type, limit or node is invented.
pub fn simulate_scalar(
    description: &Description,
    address: Address,
    write: Option<&str>,
    fault: Fault,
) -> Result<Report, Error> {
    let node = description.node().ok_or(Error::MissingNode)?;
    let object = description
        .object(address)
        .ok_or(Error::MissingObject(address))?;
    let entry = object.entry().ok_or(Error::UnsupportedType(address))?;
    if entry.access == Access::WriteOnly || (write.is_some() && entry.access != Access::ReadWrite) {
        return Err(Error::AccessDenied(address));
    }
    if write.is_none() && fault != Fault::None {
        return Err(Error::FaultWithoutWrite);
    }
    let initial = object
        .effective(description.format())
        .ok_or(Error::MissingValue(address))?;
    let expected = object.checked_value(initial, Some(node))?;
    let requested = write
        .map(|value| {
            object.checked_value(
                &Property {
                    value: value.to_owned(),
                    line: 0,
                },
                Some(node),
            )
        })
        .transpose()?;
    let initial = entry.data_type.encode(expected)?;
    let wire_address = Object {
        index: address.index,
        subindex: address.subindex,
    };
    let mut device = Node::new(
        virtual_node::Config {
            node,
            max_objects: 1,
            max_bytes: 32,
            max_transfer: 8,
            heartbeat_period: Duration::from_millis(10),
            sdo_timeout: Duration::from_millis(10),
        },
        &[Fixture {
            object: wire_address,
            initial: initial.bytes(),
            access: if entry.access == Access::ReadWrite {
                virtual_node::Access::ReadWrite
            } else {
                virtual_node::Access::ReadOnly
            },
            length: Length::Fixed,
        }],
        Duration::ZERO,
    )?;
    let _ = device.poll_heartbeat(Duration::ZERO)?;
    let mut tick = 0;
    let before = exchange(
        &mut device,
        wire_address,
        Request::Upload,
        Fault::None,
        1,
        &mut tick,
    )?
    .ok_or(Error::VerificationMismatch)?;
    let before = entry.data_type.decode(&before)?;
    if before != expected {
        return Err(Error::VerificationMismatch);
    }
    let verified = if let Some(value) = requested {
        let bytes = entry.data_type.encode(value)?;
        exchange(
            &mut device,
            wire_address,
            Request::Download(bytes.bytes()),
            fault,
            2,
            &mut tick,
        )?;
        let read = exchange(
            &mut device,
            wire_address,
            Request::Upload,
            Fault::None,
            3,
            &mut tick,
        )?
        .ok_or(Error::VerificationMismatch)?;
        let read = entry.data_type.decode(&read)?;
        if read != value {
            return Err(Error::VerificationMismatch);
        }
        read
    } else {
        before
    };
    Ok(Report {
        before,
        requested,
        verified,
    })
}

/// Read-only, typed configuration comparison and candidate change planning.
pub mod compare;

/// Scheduler-backed read-only operations for live hosts.
pub mod live_read;

/// Validated typed SDO download selections.
pub mod live_write;
