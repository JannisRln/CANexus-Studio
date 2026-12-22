//! Bounded, deterministic virtual CANopen network for the desktop explorer.
//!
//! All protocol transactions reuse the headless CANopen state machines. No
//! physical adapter, capture scheduler or project file is opened here.

use crate::tx_service::SdoGate;
use canexus_core::{
    app_service::ErrorKind,
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use canexus_plugin_canopen::canopen::{
    dictionary::{Address, Value},
    eds::{Description, Format, Limits},
    emergency_description, nmt,
    pdo::{Kind, Mapping, Number},
    sdo::{
        abort_description,
        client::{
            self, Authorization, Config, Endpoint, Permission, Poll, Request, Transfer, Update,
        },
        virtual_node::{self, Access, Fixture, Length, Node},
        Object,
    },
    Emergency, Heartbeat, NetworkMonitor, NmtCommand, NmtTarget, NodeId, NodeSnapshot, Presence,
};
use std::{collections::VecDeque, time::Duration};

const SOURCE: SourceId = SourceId::new(1);
const CHANNEL: ChannelId = ChannelId::new(0);
const EDS: &str = include_str!("canopen_fixture.eds");
pub(crate) const POSITION: Address = Address::new(0x2000, 0);
pub(crate) const IDENTITY: Address = Address::new(0x2001, 0);
const PERIOD: Duration = Duration::from_millis(100);
const TIMEOUT: Duration = Duration::from_millis(300);
const HISTORY_LIMIT: usize = 128;

/// Explicitly injected local failure; the real bus is never touched.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Fault {
    #[default]
    None,
    Disconnect,
    LostAck,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OperationError {
    Unauthorized,
    /// The measurement service stayed busy; nothing was approved.
    Busy,
    UnknownNode,
    InvalidValue,
    UnknownObject,
    AccessDenied,
    Offline,
    Protocol(client::Error),
    Virtual(virtual_node::Error),
    InvalidFixture,
    VerificationMismatch,
    StepLimit,
}

impl From<client::Error> for OperationError {
    fn from(error: client::Error) -> Self {
        Self::Protocol(error)
    }
}

impl From<virtual_node::Error> for OperationError {
    fn from(error: virtual_node::Error) -> Self {
        Self::Virtual(error)
    }
}

/// A busy service is not a withdrawn approval; both refuse the operation.
fn refusal(kind: ErrorKind) -> OperationError {
    if kind == ErrorKind::Unavailable {
        OperationError::Busy
    } else {
        OperationError::Unauthorized
    }
}

impl std::fmt::Display for OperationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use client::Error;
        f.write_str(match self {
            Self::Unauthorized => "the measurement no longer permits transmission",
            Self::Busy => "the measurement was busy",
            Self::UnknownNode => "unknown node",
            Self::InvalidValue => "value outside the permitted range",
            Self::UnknownObject => "object not in the device description",
            Self::AccessDenied => "object is not writable",
            Self::Offline => "node is disconnected",
            Self::VerificationMismatch => "read-back differs from the written value",
            Self::StepLimit => "transfer did not finish",
            Self::InvalidFixture => "simulated device is invalid",
            Self::Protocol(Error::Abort(code)) => {
                return write!(
                    f,
                    "device aborted with 0x{:08X}: {}",
                    code.value,
                    abort_description(code.value).unwrap_or("unknown abort code")
                );
            }
            Self::Protocol(Error::ResponseTimeout) => "no response from the node",
            Self::Protocol(Error::Cancelled) => "node disconnected during the transfer",
            Self::Protocol(Error::Unauthorized) => "node is stopped or its heartbeat is missing",
            Self::Protocol(error) => return write!(f, "SDO protocol error ({error:?})"),
            Self::Virtual(error) => return write!(f, "simulation error ({error:?})"),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Verified {
    pub(crate) node: NodeId,
    pub(crate) address: Address,
    pub(crate) before: u32,
    pub(crate) requested: u32,
    pub(crate) readback: u32,
}

/// Bounded local audit trail. Failures are retained as failures, including
/// a lost acknowledgement where the write may have taken effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuditResult {
    Read(Result<u32, OperationError>),
    Write {
        requested: u32,
        fault: Fault,
        result: Result<Verified, OperationError>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Audit {
    pub(crate) at: Duration,
    pub(crate) node: NodeId,
    pub(crate) address: Address,
    pub(crate) result: AuditResult,
}

struct Device {
    node: Node,
    description: Description,
    mapping: Mapping,
    last_pdo: Option<Value>,
    sdo_frames: u64,
    pdo_frames: u64,
}

/// Node view derived from observed traffic, not from requested NMT state.
#[derive(Clone, Copy)]
pub(crate) struct Row {
    pub(crate) id: NodeId,
    pub(crate) snapshot: Option<NodeSnapshot>,
    pub(crate) presence: Presence,
    pub(crate) nmt_request: Option<NmtCommand>,
    pub(crate) sdo_frames: u64,
    pub(crate) pdo_frames: u64,
    pub(crate) last_pdo: Option<Value>,
    pub(crate) connected: bool,
}

pub(crate) struct Network {
    devices: [Device; 2],
    monitor: NetworkMonitor,
    now: Duration,
    sequence: u64,
    generation: u64,
    /// Approval and SDO operation registry (application service). Each user
    /// action requests its approval; nothing is authorized before that.
    gate: SdoGate,
    history: VecDeque<Audit>,
}

fn wire(address: Address) -> Object {
    Object {
        index: address.index,
        subindex: address.subindex,
    }
}

fn frame(id: u16, bytes: &[u8]) -> Result<CanFrame, OperationError> {
    CanFrame::new(
        CanId::standard(id).ok_or(OperationError::InvalidFixture)?,
        CanFrameFlags::CLASSIC,
        bytes.len() as u8,
        bytes,
    )
    .map_err(|_| OperationError::InvalidFixture)
}

fn device(raw: u8) -> Result<Device, OperationError> {
    let node_id = NodeId::new(raw).ok_or(OperationError::InvalidFixture)?;
    let description = Description::parse(
        EDS.as_bytes(),
        Format::Eds,
        Some(node_id),
        Limits::default(),
    )
    .map_err(|_| OperationError::InvalidFixture)?;
    if !description.validate().is_empty() {
        return Err(OperationError::InvalidFixture);
    }
    let initial = |address| -> Result<u32, OperationError> {
        match description
            .value(address)
            .map_err(|_| OperationError::InvalidFixture)?
        {
            Some(Value::Unsigned(value)) => {
                u32::try_from(value).map_err(|_| OperationError::InvalidFixture)
            }
            _ => Err(OperationError::InvalidFixture),
        }
    };
    let position = initial(POSITION)?.to_le_bytes();
    let identity = initial(IDENTITY)?.to_le_bytes();
    let node = Node::new(
        virtual_node::Config {
            node: node_id,
            max_objects: 2,
            max_bytes: 64,
            max_transfer: 8,
            heartbeat_period: PERIOD,
            sdo_timeout: Duration::from_millis(20),
        },
        &[
            Fixture {
                object: wire(POSITION),
                initial: &position,
                access: Access::ReadWrite,
                length: Length::Fixed,
            },
            Fixture {
                object: wire(IDENTITY),
                initial: &identity,
                access: Access::ReadOnly,
                length: Length::Fixed,
            },
        ],
        Duration::ZERO,
    )?;
    let mapping = description
        .compile_pdo(
            SOURCE,
            CHANNEL,
            Kind::Transmit,
            Number::new(1).ok_or(OperationError::InvalidFixture)?,
            1,
        )
        .map_err(|_| OperationError::InvalidFixture)?
        .ok_or(OperationError::InvalidFixture)?;
    Ok(Device {
        node,
        description,
        mapping,
        last_pdo: None,
        sdo_frames: 0,
        pdo_frames: 0,
    })
}

impl Network {
    pub(crate) fn new() -> Result<Self, OperationError> {
        let mut network = Self {
            devices: [device(1)?, device(2)?],
            monitor: NetworkMonitor::new(SOURCE, CHANNEL),
            now: Duration::ZERO,
            sequence: 0,
            generation: 0,
            gate: SdoGate::new(),
            history: VecDeque::with_capacity(HISTORY_LIMIT),
        };
        network.heartbeats()?;
        network.advance()?;
        Ok(network)
    }

    fn index(&self, node: NodeId) -> Result<usize, OperationError> {
        self.devices
            .iter()
            .position(|device| device.node.id() == node)
            .ok_or(OperationError::UnknownNode)
    }

    /// Whether the service still approves NMT (`Transmit`) now.
    #[cfg(test)]
    pub(crate) fn authorized(&self) -> bool {
        self.gate.is_approved(false) && self.gate.is_approved(true)
    }

    /// Drop authorization on capture replacement or stop.
    pub(crate) fn retain_service(&mut self, live: Option<&crate::service_link::LiveService>) {
        self.gate.retain_session(live);
    }

    /// The approval requested by one user action, or its withdrawal (DEV-DEC-065). `live` is the
    /// running virtual capture's service session; without one the approval is
    /// refused with a readable reason and the network stays unauthorized.
    pub(crate) fn authorize(
        &mut self,
        value: bool,
        live: Option<&crate::service_link::LiveService>,
    ) -> Result<(), String> {
        if value {
            self.gate.approve(live)
        } else {
            self.gate.revoke();
            Ok(())
        }
    }

    pub(crate) fn history(&self) -> impl DoubleEndedIterator<Item = &Audit> {
        self.history.iter()
    }

    fn audit(&mut self, node: NodeId, address: Address, result: AuditResult) {
        if self.history.len() == HISTORY_LIMIT {
            self.history.pop_front();
        }
        self.history.push_back(Audit {
            at: self.now,
            node,
            address,
            result,
        });
    }

    /// The observed heartbeat must be fresh and match the actual local
    /// simulator state. A previous report or an NMT request is insufficient.
    pub(crate) fn ready_for_sdo(&self, node: NodeId) -> bool {
        self.gate.is_approved(true) && self.reachable(node)
    }

    /// Whether SDO can reach the node, independent of any approval.
    pub(crate) fn reachable(&self, node: NodeId) -> bool {
        let Ok(index) = self.index(node) else {
            return false;
        };
        let report = self
            .monitor
            .node(node)
            .and_then(|row| row.heartbeat)
            .map(|event| event.value);
        matches!(
            self.monitor.presence(node, self.now, TIMEOUT),
            Ok(Presence::Fresh { .. })
        ) && matches!(
            report,
            Some(Heartbeat::PreOperational | Heartbeat::Operational)
        ) && report == self.devices[index].node.state()
    }

    pub(crate) fn now(&self) -> Duration {
        self.now
    }

    fn observation(&mut self, frame: CanFrame, direction: EventDirection) -> Observed<CanFrame> {
        self.sequence += 1;
        Observed {
            id: RawEventId {
                source: SOURCE,
                sequence: self.sequence,
            },
            channel: CHANNEL,
            timestamp: EventTimestamp::new(
                self.now.as_millis() as u64,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).expect("positive resolution"),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value: frame,
        }
    }

    fn observe(
        &mut self,
        frame: CanFrame,
        direction: EventDirection,
    ) -> Result<(), OperationError> {
        let event = self.observation(frame, direction);
        self.monitor
            .observe(&event, self.now)
            .map_err(|_| OperationError::InvalidFixture)?;
        Ok(())
    }

    fn heartbeats(&mut self) -> Result<(), OperationError> {
        for index in 0..self.devices.len() {
            if let Some(frame) = self.devices[index].node.poll_heartbeat(self.now)? {
                self.observe(frame, EventDirection::Rx)?;
            }
        }
        Ok(())
    }

    /// Advances a deterministic local timeline. TPDOs are explicitly
    /// simulated from the current stored values only in Operational state.
    pub(crate) fn advance(&mut self) -> Result<(), OperationError> {
        self.now += PERIOD;
        self.heartbeats()?;
        for index in 0..self.devices.len() {
            if self.devices[index].node.state() != Some(Heartbeat::Operational) {
                continue;
            }
            let device = &self.devices[index];
            let bytes = device
                .node
                .value(wire(POSITION))
                .ok_or(OperationError::InvalidFixture)?;
            let entry = device
                .description
                .dictionary()
                .get(POSITION)
                .ok_or(OperationError::InvalidFixture)?;
            let value = entry
                .data_type
                .decode(bytes)
                .map_err(|_| OperationError::InvalidFixture)?;
            let encoded = device
                .mapping
                .encode(&[value])
                .map_err(|_| OperationError::InvalidFixture)?;
            let frame = CanFrame::new(
                device.mapping.route().id,
                CanFrameFlags::CLASSIC,
                encoded.bytes().len() as u8,
                encoded.bytes(),
            )
            .map_err(|_| OperationError::InvalidFixture)?;
            let observation = self.observation(frame, EventDirection::Rx);
            let device = &mut self.devices[index];
            let decoded = device
                .mapping
                .decode(&observation, self.now)
                .map_err(|_| OperationError::InvalidFixture)?
                .ok_or(OperationError::InvalidFixture)?;
            device.last_pdo = decoded.samples().next().map(|sample| sample.value);
            device.pdo_frames = device.pdo_frames.saturating_add(1);
        }
        Ok(())
    }

    pub(crate) fn rows(&self) -> impl Iterator<Item = Row> + '_ {
        self.devices.iter().map(|device| {
            let id = device.node.id();
            Row {
                id,
                snapshot: self.monitor.node(id).copied(),
                presence: self
                    .monitor
                    .presence(id, self.now, TIMEOUT)
                    .unwrap_or(Presence::Uncertain),
                nmt_request: self.monitor.last_command(id).map(|event| event.value),
                sdo_frames: device.sdo_frames,
                pdo_frames: device.pdo_frames,
                last_pdo: device.last_pdo,
                connected: device.node.state().is_some(),
            }
        })
    }

    pub(crate) fn description(&self, node: NodeId) -> Option<&Description> {
        self.index(node)
            .ok()
            .map(|index| &self.devices[index].description)
    }

    /// Deliver one NMT frame to the selected virtual node or all connected nodes.
    pub(crate) fn nmt(
        &mut self,
        target: NmtTarget,
        command: NmtCommand,
    ) -> Result<(), OperationError> {
        if !self.gate.verify_transmit() {
            return Err(OperationError::Unauthorized);
        }
        match target {
            NmtTarget::Node(node) => {
                if self.devices[self.index(node)?].node.state().is_none() {
                    return Err(OperationError::Offline);
                }
            }
            NmtTarget::All => {
                if self
                    .devices
                    .iter()
                    .all(|device| device.node.state().is_none())
                {
                    return Err(OperationError::Offline);
                }
            }
        }
        let proposal = nmt::plan(
            SOURCE,
            CHANNEL,
            target,
            command,
            nmt::Authorization {
                source: SOURCE,
                channel: CHANNEL,
                target,
                allowed: true, // The live service checked the transmit grant above.
            },
        )
        .map_err(|_| OperationError::Unauthorized)?;
        self.observe(proposal.frame, EventDirection::Tx)?;
        for device in &mut self.devices {
            let _ = device.node.receive(&proposal.frame, self.now)?;
        }
        self.advance()
    }

    /// Explicit local test stimulus, not an actual device fault.
    pub(crate) fn emergency(&mut self, node: NodeId, clear: bool) -> Result<(), OperationError> {
        let index = self.index(node)?;
        if self.devices[index].node.state().is_none() {
            return Err(OperationError::Offline);
        }
        let (code, register) = if clear { (0_u16, 0) } else { (0x2310_u16, 1) };
        let [lo, hi] = code.to_le_bytes();
        self.observe(
            frame(
                0x80 + u16::from(node.get()),
                &[lo, hi, register, 0, 0, 0, 0, 0],
            )?,
            EventDirection::Rx,
        )
    }

    pub(crate) fn disconnect(&mut self, node: NodeId) -> Result<(), OperationError> {
        let index = self.index(node)?;
        self.devices[index].node.disconnect();
        self.devices[index].last_pdo = None;
        self.gate.revoke();
        Ok(())
    }

    pub(crate) fn reconnect(&mut self, node: NodeId) -> Result<(), OperationError> {
        let index = self.index(node)?;
        self.devices[index].node.reconnect(self.now)?;
        self.gate.revoke();
        self.heartbeats()?;
        self.advance()
    }

    /// One SDO request as an operation of the application service. The
    /// response is delivered under the scope the request started in: an
    /// approval that was revoked meanwhile, or a replaced session, rejects it.
    fn exchange(
        &mut self,
        node: NodeId,
        address: Address,
        request: Request<'_>,
        fault: Fault,
    ) -> Result<Option<u32>, OperationError> {
        self.index(node)?;
        let ticket = self.gate.begin().map_err(refusal)?;
        let result = self.exchange_inner(node, address, request, fault);
        match &result {
            Ok(value) => {
                let bytes = value.map_or_else(Vec::new, |v| v.to_le_bytes().to_vec());
                self.gate.complete(ticket, bytes).map_err(refusal)?;
            }
            Err(_) => self.gate.fail(ticket, ErrorKind::ProviderFailure),
        }
        result
    }

    fn exchange_inner(
        &mut self,
        node: NodeId,
        address: Address,
        request: Request<'_>,
        fault: Fault,
    ) -> Result<Option<u32>, OperationError> {
        let index = self.index(node)?;
        if !self.gate.is_approved(true) {
            return Err(OperationError::Unauthorized);
        }
        if self.devices[index].node.state().is_none() {
            return Err(OperationError::Offline);
        }
        self.heartbeats()?;
        if !self.ready_for_sdo(node) {
            return Err(OperationError::Protocol(client::Error::Unauthorized));
        }
        self.generation += 1;
        let endpoint = Endpoint {
            source: SOURCE,
            channel: CHANNEL,
            node,
            generation: self.generation,
        };
        let config = Config {
            endpoint,
            max_payload: 8,
            confirmation_timeout: Duration::from_millis(10),
            response_timeout: Duration::from_millis(20),
            transfer_timeout: Duration::from_millis(100),
        };
        let auth = Authorization {
            endpoint,
            permission: match request {
                Request::Upload => Permission::ReadOnly,
                Request::Download(_) => Permission::ReadWrite,
            },
            state: self.devices[index].node.state(),
        };
        let mut transfer = Transfer::new(config, wire(address), request, auth, self.now)?;
        for _ in 0..128 {
            self.now += Duration::from_millis(1);
            self.heartbeats()?;
            match transfer.poll(self.now, auth)? {
                Poll::Pending => {}
                Poll::Complete(_) => break,
                Poll::Frame(proposal) => {
                    if fault == Fault::Disconnect {
                        self.disconnect(node)?;
                        transfer.cancel();
                        return Err(OperationError::Protocol(client::Error::Cancelled));
                    }
                    transfer.confirm(proposal.token, true, self.now, auth)?;
                    let _ = self.observation(proposal.frame, EventDirection::Tx);
                    self.devices[index].sdo_frames =
                        self.devices[index].sdo_frames.saturating_add(1);
                    let reply = self.devices[index]
                        .node
                        .receive(&proposal.frame, self.now)?;
                    if let Some(reply) = reply {
                        if fault == Fault::LostAck {
                            // Only the four-byte expedited fixture write uses this mode.
                            continue;
                        }
                        self.now += Duration::from_millis(1);
                        let observation = self.observation(reply, EventDirection::Rx);
                        self.devices[index].sdo_frames =
                            self.devices[index].sdo_frames.saturating_add(1);
                        if matches!(
                            transfer.on_rx(endpoint.generation, &observation, self.now, auth)?,
                            Update::Complete(_)
                        ) {
                            return match request {
                                Request::Upload => {
                                    let (_, bytes) = transfer
                                        .uploaded()
                                        .ok_or(OperationError::VerificationMismatch)?;
                                    let bytes: [u8; 4] = bytes
                                        .try_into()
                                        .map_err(|_| OperationError::VerificationMismatch)?;
                                    Ok(Some(u32::from_le_bytes(bytes)))
                                }
                                Request::Download(_) => Ok(None),
                            };
                        }
                    }
                }
            }
        }
        Err(OperationError::StepLimit)
    }

    fn read_scalar(&mut self, node: NodeId, address: Address) -> Result<u32, OperationError> {
        self.exchange(node, address, Request::Upload, Fault::None)?
            .ok_or(OperationError::VerificationMismatch)
    }

    pub(crate) fn read(&mut self, node: NodeId, address: Address) -> Result<u32, OperationError> {
        let result = self.read_scalar(node, address);
        self.audit(node, address, AuditResult::Read(result));
        result
    }

    /// A valid write must be acknowledged and followed by a separate upload.
    /// No positive report is emitted for a timeout or disconnected node.
    pub(crate) fn write(
        &mut self,
        node: NodeId,
        address: Address,
        value: u32,
        fault: Fault,
    ) -> Result<Verified, OperationError> {
        let result = self.write_scalar(node, address, value, fault);
        self.audit(
            node,
            address,
            AuditResult::Write {
                requested: value,
                fault,
                result,
            },
        );
        result
    }

    fn write_scalar(
        &mut self,
        node: NodeId,
        address: Address,
        value: u32,
        fault: Fault,
    ) -> Result<Verified, OperationError> {
        if !self.gate.is_approved(true) {
            return Err(OperationError::Unauthorized);
        }
        let index = self.index(node)?;
        let object = self.devices[index]
            .description
            .object(address)
            .ok_or(OperationError::UnknownObject)?;
        if object.access != canexus_plugin_canopen::canopen::dictionary::Access::ReadWrite {
            return Err(OperationError::AccessDenied);
        }
        let entry = object.entry().ok_or(OperationError::InvalidFixture)?;
        let proposed = Value::Unsigned(u64::from(value));
        for (limit, lower) in [(&object.low_limit, true), (&object.high_limit, false)] {
            if let Some(property) = limit {
                let bound = object
                    .evaluate(property, Some(node))
                    .map_err(|_| OperationError::InvalidFixture)?;
                let Value::Unsigned(bound) = bound else {
                    return Err(OperationError::InvalidFixture);
                };
                if (lower && u64::from(value) < bound) || (!lower && u64::from(value) > bound) {
                    return Err(OperationError::InvalidValue);
                }
            }
        }
        let bytes = entry
            .data_type
            .encode(proposed)
            .map_err(|_| OperationError::InvalidValue)?;
        let before = self.read_scalar(node, address)?;
        self.exchange(node, address, Request::Download(bytes.bytes()), fault)?;
        let readback = self.read_scalar(node, address)?;
        if readback != value {
            return Err(OperationError::VerificationMismatch);
        }
        Ok(Verified {
            node,
            address,
            before,
            requested: value,
            readback,
        })
    }
}

/// Formats the observed EMCY code and register without inferring active faults.
pub(crate) fn emergency_text(value: Emergency) -> String {
    format!(
        "0x{:04X} · {}",
        value.code,
        emergency_description(value.code)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: u8) -> NodeId {
        NodeId::new(raw).unwrap()
    }

    #[test]
    fn two_nodes_are_discovered_and_nmt_is_confirmed_by_heartbeat() {
        let rig = crate::tx_service::tests::sdo_rig();
        let mut network = Network::new().unwrap();
        let rows: Vec<_> = network.rows().collect();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|row| matches!(row.presence, Presence::Fresh { .. })));
        assert_eq!(
            network.nmt(NmtTarget::Node(id(1)), NmtCommand::Start),
            Err(OperationError::Unauthorized)
        );
        network.authorize(true, Some(&rig.live)).unwrap();
        network
            .nmt(NmtTarget::Node(id(1)), NmtCommand::Start)
            .unwrap();
        network.emergency(id(2), false).unwrap();
        let rows: Vec<_> = network.rows().collect();
        assert_eq!(
            rows[0].snapshot.unwrap().heartbeat.unwrap().value,
            Heartbeat::Operational
        );
        assert_eq!(
            rows[1].snapshot.unwrap().heartbeat.unwrap().value,
            Heartbeat::PreOperational
        );
        assert_eq!(rows[0].last_pdo, Some(Value::Unsigned(1)));
        assert_eq!(
            rows[1].snapshot.unwrap().emergency.unwrap().value.code,
            0x2310
        );
    }

    #[test]
    fn broadcast_nmt_is_one_request_and_requires_authorization() {
        let rig = crate::tx_service::tests::sdo_rig();
        let mut network = Network::new().unwrap();
        assert_eq!(
            network.nmt(NmtTarget::All, NmtCommand::Start),
            Err(OperationError::Unauthorized)
        );
        network.authorize(true, Some(&rig.live)).unwrap();
        network.nmt(NmtTarget::All, NmtCommand::Start).unwrap();
        assert!(network.rows().all(|row| {
            row.snapshot.unwrap().heartbeat.unwrap().value == Heartbeat::Operational
                && row.nmt_request == Some(NmtCommand::Start)
        }));
        network
            .nmt(NmtTarget::Node(id(1)), NmtCommand::Stop)
            .unwrap();
        let rows: Vec<_> = network.rows().collect();
        assert_eq!(
            rows[0].snapshot.unwrap().heartbeat.unwrap().value,
            Heartbeat::Stopped
        );
        assert_eq!(
            rows[1].snapshot.unwrap().heartbeat.unwrap().value,
            Heartbeat::Operational
        );
    }

    #[test]
    fn validated_write_persists_on_one_node_and_is_read_back() {
        let rig = crate::tx_service::tests::sdo_rig();
        let mut network = Network::new().unwrap();
        assert_eq!(
            network.write(id(1), POSITION, 42, Fault::None),
            Err(OperationError::Unauthorized)
        );
        network.authorize(true, Some(&rig.live)).unwrap();
        assert_eq!(
            network.write(id(1), POSITION, 1001, Fault::None),
            Err(OperationError::InvalidValue)
        );
        assert_eq!(
            network.write(id(1), IDENTITY, 42, Fault::None),
            Err(OperationError::AccessDenied)
        );
        let result = network.write(id(1), POSITION, 42, Fault::None).unwrap();
        assert_eq!(
            (result.before, result.requested, result.readback),
            (1, 42, 42)
        );
        assert_eq!(network.read(id(1), POSITION), Ok(42));
        assert_eq!(network.read(id(2), POSITION), Ok(2));
        network
            .nmt(NmtTarget::Node(id(1)), NmtCommand::Start)
            .unwrap();
        assert_eq!(
            network.rows().next().unwrap().last_pdo,
            Some(Value::Unsigned(42))
        );
        assert!(network.rows().next().unwrap().sdo_frames >= 6);
    }

    #[test]
    fn actual_server_abort_and_lost_ack_do_not_report_success() {
        let rig = crate::tx_service::tests::sdo_rig();
        let mut network = Network::new().unwrap();
        network.authorize(true, Some(&rig.live)).unwrap();
        assert!(matches!(
            network.read(id(1), Address::new(0x2999, 0)),
            Err(OperationError::Protocol(client::Error::Abort(_)))
        ));
        assert_eq!(
            network.write(id(1), POSITION, 55, Fault::LostAck),
            Err(OperationError::Protocol(client::Error::ResponseTimeout))
        );
        // A lost ACK is not evidence that the device rejected the write.
        assert_eq!(network.read(id(1), POSITION), Ok(55));
    }

    #[test]
    fn disconnect_revokes_permission_and_heartbeat_times_out() {
        let rig = crate::tx_service::tests::sdo_rig();
        let mut network = Network::new().unwrap();
        network.authorize(true, Some(&rig.live)).unwrap();
        assert_eq!(
            network.write(id(1), POSITION, 12, Fault::Disconnect),
            Err(OperationError::Protocol(client::Error::Cancelled))
        );
        assert!(!network.authorized());
        for _ in 0..3 {
            network.advance().unwrap();
        }
        let rows: Vec<_> = network.rows().collect();
        assert!(matches!(rows[0].presence, Presence::TimedOut { .. }));
        assert!(!rows[0].connected);
        assert!(matches!(rows[1].presence, Presence::Fresh { .. }));
        network.reconnect(id(1)).unwrap();
        assert!(!network.authorized());
        network.authorize(true, Some(&rig.live)).unwrap();
        assert_eq!(network.read(id(1), POSITION), Ok(1));
    }

    #[test]
    fn history_preserves_failed_write_and_success_and_is_bounded() {
        let rig = crate::tx_service::tests::sdo_rig();
        let mut network = Network::new().unwrap();
        network.authorize(true, Some(&rig.live)).unwrap();
        assert!(network.write(id(1), POSITION, 55, Fault::LostAck).is_err());
        let entry = *network.history().next_back().unwrap();
        assert_eq!(entry.node, id(1));
        assert_eq!(entry.address, POSITION);
        assert!(matches!(
            entry.result,
            AuditResult::Write {
                requested: 55,
                result: Err(OperationError::Protocol(client::Error::ResponseTimeout)),
                ..
            }
        ));
        let report = network.write(id(1), POSITION, 56, Fault::None).unwrap();
        assert_eq!(report.before, 55);
        assert!(
            matches!(network.history().next_back().unwrap().result, AuditResult::Write {
            requested: 56, result: Ok(verified), ..
        } if verified.readback == 56)
        );
        for _ in 0..HISTORY_LIMIT {
            network.read(id(2), POSITION).unwrap();
        }
        assert_eq!(network.history().count(), HISTORY_LIMIT);
        assert!(network.history().all(|entry| entry.node == id(2)));
        assert!(network.ready_for_sdo(id(1)));
    }

    #[test]
    fn reset_restores_initial_value_and_stop_blocks_sdo() {
        let rig = crate::tx_service::tests::sdo_rig();
        let mut network = Network::new().unwrap();
        network.authorize(true, Some(&rig.live)).unwrap();
        network.write(id(1), POSITION, 77, Fault::None).unwrap();
        network
            .nmt(NmtTarget::Node(id(1)), NmtCommand::Stop)
            .unwrap();
        assert_eq!(
            network.read(id(1), POSITION),
            Err(OperationError::Protocol(client::Error::Unauthorized))
        );
        network
            .nmt(NmtTarget::Node(id(1)), NmtCommand::ResetNode)
            .unwrap();
        network.advance().unwrap();
        assert_eq!(network.read(id(1), POSITION), Ok(1));
        assert_eq!(network.read(id(2), POSITION), Ok(2));
    }
}
