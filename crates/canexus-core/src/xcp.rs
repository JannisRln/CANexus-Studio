//! Transport-independent, single-command XCP 1.x CTO session foundation.
//!
//! The caller owns endpoint routing, transport authorization, address mapping,
//! transmission, deadlines and recovery. This module never performs I/O.
//! A session is not an ECU identity or a permission to access target memory.

/// Artifact-scoped typed calibration owner.
pub mod calibration;

/// CAN Classic and CAN FD XCP transport framing and route selection.
pub mod can_transport;

/// Owned CAN calibration transaction lifecycle.
pub mod can_lifecycle;

/// Shared CAN host routing for independent XCP owners.
pub mod can_host;

/// Deterministic per-ECU connect, retry and health policy.
pub mod connection_policy;

/// Supervisor-driven connect, health and generation renewal on the CAN host.
pub mod supervised;

/// Project-owned multi-ECU sessions on one shared CAN host.
pub mod sessions;

/// Predefined DAQ control and typed CAN DTO measurement decoding.
pub mod daq;

/// Acknowledged ELF-backed dynamic DAQ configuration.
pub mod dynamic_daq;

/// Bounded XCP-on-Ethernet transport framing for TCP and UDP.
pub mod ethernet_transport;

/// DWARF type and location catalog.
pub mod dwarf;

/// Build identity comparison independent of artifact and metadata file formats.
pub mod identity;

/// Stable logical symbol aliases and optional JSON semantic metadata.
pub mod metadata;

/// Explicit curve/map declarations checked against artifact array extents.
pub mod characteristic;

/// ELF symbol-table discovery without an A2L dependency.
pub mod symbols;

/// Virtual ECU and deterministic link fixtures; writes are opt-in.
pub mod virtual_ecu;

/// Simulated XCP slave with owned live memory and dynamic DAQ.
pub mod sim_ecu;

/// Exact target scalar representation and explicit address mapping.
pub mod scalar;

/// Compiler and target evidence of a firmware artifact.
pub use canexus_firmware_debug::toolchain;

/// Byte order advertised in CONNECT, shared with the firmware readers.
pub use canexus_firmware_debug::ByteOrder;

/// Wire codec helpers for the shared byte-order type.
trait ByteOrderCodec {
    fn decode_u16(self, bytes: [u8; 2]) -> u16;
    fn encode_u32(self, value: u32) -> [u8; 4];
}

impl ByteOrderCodec for ByteOrder {
    fn decode_u16(self, bytes: [u8; 2]) -> u16 {
        match self {
            Self::LittleEndian => u16::from_le_bytes(bytes),
            Self::BigEndian => u16::from_be_bytes(bytes),
        }
    }

    fn encode_u32(self, value: u32) -> [u8; 4] {
        match self {
            Self::LittleEndian => value.to_le_bytes(),
            Self::BigEndian => value.to_be_bytes(),
        }
    }
}

/// Size in bytes of an XCP addressable element.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddressGranularity {
    Byte,
    Word,
    Dword,
}

impl AddressGranularity {
    /// Returns the element size, also used for response alignment.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Word => 2,
            Self::Dword => 4,
        }
    }
}

/// Receive framing policy selected by the transport adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Padding {
    /// Packets have their exact logical XCP length.
    Exact,
    /// Ignore trailing link padding within the configured/negotiated limit.
    AllowTrailing,
}

/// Negotiated capabilities; raw bit fields retain unknown feature bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConnectionInfo {
    pub resources: u8,
    pub communication_mode: u8,
    pub byte_order: ByteOrder,
    pub granularity: AddressGranularity,
    pub max_cto: u8,
    pub max_dto: u16,
    pub protocol_major: u8,
    pub transport_major: u8,
}

/// GET_STATUS result, without interpreting ECU-specific state numbers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Status {
    pub session_flags: u8,
    pub protection_flags: u8,
    pub state_number: u8,
    pub configuration_id: u16,
}

/// The local connection state. A pending command is tracked separately.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Disconnected,
    Connected(ConnectionInfo),
    /// Correlation is no longer trustworthy. This instance cannot be reused.
    RecoveryRequired,
}

/// Supported command identifiers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandKind {
    Connect,
    Disconnect,
    GetStatus,
    GetId,
    IdentityUpload,
    ShortUpload,
    SetMta,
    Download,
    Daq(daq::Control),
}

/// Fixed-capacity outgoing CTO. No transport header or padding is included.
#[derive(Debug, Eq, PartialEq)]
pub struct Command {
    bytes: [u8; 12],
    len: usize,
}

impl Command {
    fn new(payload: &[u8]) -> Self {
        let mut bytes = [0; 12];
        bytes[..payload.len()].copy_from_slice(payload);
        Self {
            bytes,
            len: payload.len(),
        }
    }

    /// Returns the exact logical command bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Pending {
    Connect,
    Disconnect,
    Status,
    GetId { kind: u8 },
    IdentityUpload { bytes: usize },
    Read { bytes: usize },
    SetMta,
    Download,
    Daq(daq::Control),
}

impl Pending {
    fn kind(self) -> CommandKind {
        match self {
            Self::Connect => CommandKind::Connect,
            Self::Disconnect => CommandKind::Disconnect,
            Self::Status => CommandKind::GetStatus,
            Self::GetId { .. } => CommandKind::GetId,
            Self::IdentityUpload { .. } => CommandKind::IdentityUpload,
            Self::Read { .. } => CommandKind::ShortUpload,
            Self::SetMta => CommandKind::SetMta,
            Self::Download => CommandKind::Download,
            Self::Daq(control) => CommandKind::Daq(control),
        }
    }
}

/// Packets not belonging to the pending command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnsolicitedKind {
    Event,
    Service,
    Data,
}

/// Maximum accepted GET_ID payload, independent of ECU-advertised length.
pub const MAX_IDENTITY_BYTES: usize = 4096;

/// Identification transfer advertised by GET_ID.
#[derive(Debug, Eq, PartialEq)]
pub enum Identification<'a> {
    /// All identity bytes are present in this response.
    Inline(&'a [u8]),
    /// Read exactly this many bytes using identity-specific UPLOAD commands.
    Deferred { bytes: usize },
}

/// A decoded response. Read data and unsolicited packets borrow input storage.
#[derive(Debug, Eq, PartialEq)]
pub enum Response<'a> {
    Connected(ConnectionInfo),
    Disconnected,
    Status(Status),
    Identification {
        kind: u8,
        data: Identification<'a>,
    },
    IdentityChunk {
        data: &'a [u8],
        remaining: usize,
    },
    Read(&'a [u8]),
    /// SET_MTA acknowledged; no data has been written yet.
    WritePrepared,
    /// The ECU positively acknowledged the single DOWNLOAD command.
    Written,
    /// A positive DAQ control or discovery reply.
    Daq(daq::Reply),
    /// The ECU rejected the command; retain the raw error code.
    Rejected {
        command: CommandKind,
        code: u8,
    },
    Unsolicited {
        kind: UnsolicitedKind,
        packet: &'a [u8],
    },
}

/// Local validation, state or framing failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidTransportLimits,
    Busy,
    NotConnected,
    AlreadyConnected,
    RecoveryRequired,
    EmptyPacket,
    InvalidLength {
        actual: usize,
        minimum: usize,
        maximum: usize,
    },
    UnexpectedResponse,
    ReservedGranularity,
    UnsupportedProtocol(u8),
    InvalidNegotiatedLimits {
        max_cto: u8,
        max_dto: u16,
    },
    ZeroElements,
    UnsupportedIdentityKind(u8),
    UnsupportedIdentityMode(u8),
    InvalidIdentityLength(u32),
    NoIdentityTransfer,
    ReadTooLarge {
        requested: usize,
        maximum: usize,
    },
    WriteNotArmed,
    MismatchNotAcknowledged,
    WriteContextChanged,
    CalibrationUnavailable,
    DaqUnavailable,
    DaqConfigurationUnverified,
    DynamicDaq(daq::Error),
    MisalignedWrite,
    WriteTooLarge {
        requested: usize,
        maximum: usize,
    },
    NoPreparedWrite,
}

/// Caller-provided live authorization state. This is not a hardware permit:
/// the host must validate its current TX arm, endpoint, memory mapping and
/// firmware evidence before each phase, and discard stale session bindings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriteAccess {
    pub transmit_armed: bool,
    /// Host revision of the live endpoint/artifact/map/arm context. Change
    /// it whenever a relevant binding or authorization is replaced.
    pub context_revision: u64,
    pub compatibility: identity::Compatibility,
    pub mismatch_acknowledged: bool,
}

impl WriteAccess {
    fn validate(self) -> Result<(), Error> {
        if !self.transmit_armed {
            return Err(Error::WriteNotArmed);
        }
        if self.compatibility == identity::Compatibility::Mismatch && !self.mismatch_acknowledged {
            return Err(Error::MismatchNotAcknowledged);
        }
        Ok(())
    }
}

#[derive(Debug)]
struct PreparedWrite {
    command: Command,
    context_revision: u64,
    compatibility: identity::Compatibility,
}

/// Maximum bytes in this deliberately single-scalar write profile.
pub const MAX_WRITE_BYTES: usize = 8;

/// One exclusively routed XCP session with at most one outstanding CTO.
///
/// XCP CTOs do not echo a request identifier. The caller must exclusively
/// route packets from the same ECU/transport endpoint, in order, and must
/// abandon the session on timeout, uncertain delivery or transport loss.
/// Creating a new instance is only safe after the caller establishes a fresh,
/// synchronized transport boundary that cannot deliver old responses.
#[derive(Debug)]
pub struct Session {
    state: State,
    pending: Option<Pending>,
    identity_remaining: usize,
    prepared_write: Option<PreparedWrite>,
    daq_processor: Option<daq::ProcessorInfo>,
    daq_mode: Option<daq::ListMode>,
    daq_resolution: Option<daq::ResolutionInfo>,
    /// GET_DAQ_EVENT_INFO facts received since GET_DAQ_PROCESSOR_INFO.
    daq_events: Vec<dynamic_daq::EventInfo>,
    daq_status: Option<Status>,
    dynamic_daq: Option<dynamic_daq::Transaction>,
    /// What the connected ECU accepted at most.
    daq_room: dynamic_daq::Room,
    transport_max_cto: u8,
    transport_max_dto: u16,
    padding: Padding,
}

impl Session {
    /// Creates a disconnected session with explicit transport payload limits.
    ///
    /// The transport must carry an eight-byte CONNECT response and
    /// SHORT_UPLOAD request. DTO limits are independent of CTO limits.
    pub fn new(max_cto: u8, max_dto: u16, padding: Padding) -> Result<Self, Error> {
        if max_cto < 8 || max_dto == 0 {
            return Err(Error::InvalidTransportLimits);
        }
        Ok(Self {
            state: State::Disconnected,
            pending: None,
            identity_remaining: 0,
            prepared_write: None,
            daq_processor: None,
            daq_mode: None,
            daq_resolution: None,
            daq_events: Vec::new(),
            daq_status: None,
            dynamic_daq: None,
            daq_room: dynamic_daq::Room::default(),
            transport_max_cto: max_cto,
            transport_max_dto: max_dto,
            padding,
        })
    }

    /// Returns the current connection state.
    #[must_use]
    pub const fn state(&self) -> State {
        self.state
    }

    /// Returns the command waiting for a terminal response, if any.
    #[must_use]
    pub fn pending_command(&self) -> Option<CommandKind> {
        self.pending.map(Pending::kind)
    }

    /// Begins a normal-mode CONNECT.
    pub fn connect(&mut self) -> Result<Command, Error> {
        self.ensure_idle()?;
        if self.state != State::Disconnected {
            return Err(Error::AlreadyConnected);
        }
        Ok(self.start(Pending::Connect, [0xff, 0, 0, 0, 0, 0, 0, 0], 2))
    }

    /// Requests the ECU session/protection status.
    pub fn get_status(&mut self) -> Result<Command, Error> {
        self.ensure_idle()?;
        self.connection()?;
        Ok(self.start(Pending::Status, [0xfd, 0, 0, 0, 0, 0, 0, 0], 1))
    }

    /// Queries DAQ capabilities or controls an explicitly verified predefined
    /// acquisition list. Starting requires current processor evidence and a
    /// matching immediately preceding GET_DAQ_LIST_MODE reply. The trusted
    /// owner must validate the actual list layout and authorization separately.
    pub fn daq_control(&mut self, control: daq::Control) -> Result<Command, Error> {
        self.ensure_idle()?;
        let info = self.connection()?;
        if info.resources & daq::RESOURCE == 0 {
            return Err(Error::DaqUnavailable);
        }
        if matches!(control, daq::Control::Configure(_)) {
            return Err(Error::DaqConfigurationUnverified);
        }
        if let daq::Control::StartList(spec) = control {
            let supported = if let Some(dynamic) = &self.dynamic_daq {
                dynamic.pending_step().is_none()
                    && dynamic
                        .list(spec.list)
                        .is_some_and(|(index, list)| !dynamic.started[index] && list.spec == spec)
                    && self.daq_mode.is_some_and(|mode| {
                        mode.flags == if spec.timestamp { 0x10 } else { 0 } && mode.priority == 0
                    })
            } else {
                self.daq_processor
                    .is_some_and(|processor| processor.supports(spec))
            };
            if !supported || !self.daq_mode.is_some_and(|mode| mode.matches(spec)) {
                return Err(Error::DaqConfigurationUnverified);
            }
        }
        if let Some(dynamic) = &self.dynamic_daq {
            if matches!(control, daq::Control::StopList(list) if !dynamic.list(list).is_some_and(|(index, _)| dynamic.running[index]))
                || matches!(
                    control,
                    daq::Control::ProcessorInfo
                        | daq::Control::ResolutionInfo
                        | daq::Control::EventInfo(_)
                )
            {
                return Err(Error::DaqConfigurationUnverified);
            }
        }
        match control {
            daq::Control::ProcessorInfo => {
                self.daq_processor = None;
                self.daq_resolution = None;
                self.daq_events.clear();
            }
            daq::Control::ResolutionInfo => self.daq_resolution = None,
            daq::Control::EventInfo(event) => self.daq_events.retain(|info| info.event != event),
            _ => {}
        }
        let (bytes, len) = control.request(info.byte_order);
        Ok(self.start(Pending::Daq(control), bytes, len))
    }

    /// Start a complete, validated plan. GET_STATUS must be the immediately
    /// preceding response and show no running/resume DAQ or DAQ protection.
    fn begin_dynamic_daq(
        &mut self,
        lists: &[dynamic_daq::ListRequest],
        targets: &[dynamic_daq::Target],
    ) -> Result<Command, Error> {
        self.ensure_idle()?;
        let connection = self.connection()?;
        if self.dynamic_daq.is_some()
            || !self.daq_status.is_some_and(|status| {
                status.session_flags & 0xc0 == 0 && status.protection_flags & daq::RESOURCE == 0
            })
        {
            return Err(Error::DaqConfigurationUnverified);
        }
        let plan = dynamic_daq::Transaction::new(
            connection,
            self.daq_processor
                .ok_or(Error::DaqConfigurationUnverified)?,
            self.daq_resolution
                .ok_or(Error::DaqConfigurationUnverified)?,
            &self.daq_events,
            lists,
            targets,
        )
        .map_err(Error::DynamicDaq)?;
        self.dynamic_daq = Some(plan);
        self.continue_dynamic_daq()
    }

    /// The part of `lists` that this ECU can measure by DAQ.
    fn fit_dynamic_daq(
        &self,
        lists: &[dynamic_daq::ListRequest],
        targets: &[dynamic_daq::Target],
    ) -> Result<dynamic_daq::Fitted, Error> {
        dynamic_daq::fit(
            self.connection()?,
            self.daq_processor
                .ok_or(Error::DaqConfigurationUnverified)?,
            self.daq_resolution
                .ok_or(Error::DaqConfigurationUnverified)?,
            &self.daq_events,
            lists,
            targets,
            self.daq_room,
        )
        .map_err(Error::DynamicDaq)
    }

    fn continue_dynamic_daq(&mut self) -> Result<Command, Error> {
        if self.pending.is_some() {
            return Err(Error::Busy);
        }
        let info = self.connection()?;
        let step = self
            .dynamic_daq
            .as_ref()
            .and_then(dynamic_daq::Transaction::pending_step)
            .ok_or(Error::DaqConfigurationUnverified)?;
        let control = daq::Control::Configure(step);
        let (bytes, len) = control.request(info.byte_order);
        Ok(self.start(Pending::Daq(control), bytes, len))
    }

    /// Requests descriptive ID 0 or a configured vendor-specific ID (128..=255).
    /// A2L-specific ID types and reserved types are not implemented in this subset.
    pub fn get_id(&mut self, kind: u8) -> Result<Command, Error> {
        self.ensure_idle()?;
        self.connection()?;
        if self.dynamic_daq.is_some() {
            return Err(Error::DaqConfigurationUnverified);
        }
        if kind != 0 && kind < 128 {
            return Err(Error::UnsupportedIdentityKind(kind));
        }
        Ok(self.start(Pending::GetId { kind }, [0xfa, kind, 0, 0, 0, 0, 0, 0], 2))
    }

    /// Bytes still available from the active GET_ID transfer.
    #[must_use]
    pub const fn identity_remaining(&self) -> usize {
        self.identity_remaining
    }

    /// Reads the next bounded identity chunk, never an arbitrary MTA location.
    /// The count is chosen from the negotiated CTO and remaining identity bytes.
    pub fn upload_identity_chunk(&mut self) -> Result<Command, Error> {
        self.ensure_idle()?;
        let info = self.connection()?;
        if self.identity_remaining == 0 {
            return Err(Error::NoIdentityTransfer);
        }
        let width = info.granularity.bytes();
        let elements =
            (self.identity_remaining / width).min((usize::from(info.max_cto) - width) / width);
        let bytes = elements * width;
        Ok(self.start(
            Pending::IdentityUpload { bytes },
            [0xf5, elements as u8, 0, 0, 0, 0, 0, 0],
            2,
        ))
    }

    /// Begins a single-CTO read from an explicitly mapped XCP address.
    ///
    /// The caller validates the target symbol, memory mapping and permissions.
    /// The address is already in the ECU's XCP address representation; it is
    /// not implicitly scaled or dereferenced. Count is in negotiated elements.
    /// No block-mode reads or automatic retries are performed.
    pub fn short_upload(
        &mut self,
        address: u32,
        extension: u8,
        elements: u8,
    ) -> Result<Command, Error> {
        self.ensure_idle()?;
        let info = self.connection()?;
        if elements == 0 {
            return Err(Error::ZeroElements);
        }
        let alignment = info.granularity.bytes();
        let requested = usize::from(elements) * alignment;
        let maximum = usize::from(info.max_cto) - alignment;
        if requested > maximum {
            return Err(Error::ReadTooLarge { requested, maximum });
        }
        let address = info.byte_order.encode_u32(address);
        Ok(self.start(
            Pending::Read { bytes: requested },
            [
                0xf4, elements, 0, extension, address[0], address[1], address[2], address[3],
            ],
            8,
        ))
    }

    /// Begins a single-scalar write by sending SET_MTA (0xf6). The data is
    /// captured now and only emitted by download_prepared after a positive
    /// SET_MTA acknowledgement. Any intervening command clears the plan.
    /// No block mode or implicit retries. The caller supplies already mapped
    /// wire address, exact target bytes and live authorization evidence.
    pub fn prepare_write(
        &mut self,
        address: u32,
        extension: u8,
        data: &[u8],
        access: WriteAccess,
    ) -> Result<Command, Error> {
        self.ensure_idle()?;
        self.prepared_write = None;
        let info = self.connection()?;
        access.validate()?;
        if info.resources & 1 == 0 {
            return Err(Error::CalibrationUnavailable);
        }
        let width = info.granularity.bytes();
        if data.is_empty() || !data.len().is_multiple_of(width) {
            return Err(Error::MisalignedWrite);
        }
        let header = width.max(2);
        let maximum = (usize::from(info.max_cto) - header).min(MAX_WRITE_BYTES) / width * width;
        if data.len() > maximum {
            return Err(Error::WriteTooLarge {
                requested: data.len(),
                maximum,
            });
        }
        let mut payload = [0; 12];
        payload[0] = 0xf0;
        payload[1] = (data.len() / width) as u8;
        payload[header..header + data.len()].copy_from_slice(data);
        let address = info.byte_order.encode_u32(address);
        let command = self.start(
            Pending::SetMta,
            [
                0xf6, 0, 0, extension, address[0], address[1], address[2], address[3],
            ],
            8,
        );
        self.prepared_write = Some(PreparedWrite {
            command: Command::new(&payload[..header + data.len()]),
            context_revision: access.context_revision,
            compatibility: access.compatibility,
        });
        Ok(command)
    }

    /// Emits the one prepared DOWNLOAD (0xf0). A revoked arm or changed
    /// compatibility discards the plan. A second attempt needs a new SET_MTA.
    pub fn download_prepared(&mut self, access: WriteAccess) -> Result<Command, Error> {
        self.ensure_idle()?;
        self.connection()?;
        let prepared = self.prepared_write.take().ok_or(Error::NoPreparedWrite)?;
        access.validate()?;
        if prepared.context_revision != access.context_revision
            || prepared.compatibility != access.compatibility
        {
            return Err(Error::WriteContextChanged);
        }
        Ok(self.start_command(Pending::Download, prepared.command))
    }

    /// Discards an acknowledged plan without sending memory data. If a CTO
    /// is still outstanding, the caller must finish it or invalidate instead.
    pub fn discard_prepared_write(&mut self) -> Result<(), Error> {
        self.ensure_idle()?;
        self.prepared_write = None;
        Ok(())
    }

    /// Begins DISCONNECT; the state changes only after a positive response.
    pub fn disconnect(&mut self) -> Result<Command, Error> {
        self.ensure_idle()?;
        self.connection()?;
        if self
            .dynamic_daq
            .as_ref()
            .is_some_and(dynamic_daq::Transaction::any_running)
        {
            return Err(Error::DaqConfigurationUnverified);
        }
        Ok(self.start(Pending::Disconnect, [0xfe, 0, 0, 0, 0, 0, 0, 0], 1))
    }

    /// Permanently invalidates this instance after timeout, transport failure,
    /// cancellation with uncertain delivery or another loss of correlation.
    pub fn invalidate(&mut self) {
        self.pending = None;
        self.identity_remaining = 0;
        self.prepared_write = None;
        self.daq_processor = None;
        self.daq_mode = None;
        self.daq_resolution = None;
        self.daq_events.clear();
        self.daq_status = None;
        self.dynamic_daq = None;
        self.state = State::RecoveryRequired;
    }

    /// Handles a packet from the exclusively routed ECU.
    ///
    /// Malformed or unexpected command responses invalidate the instance.
    /// Events, service packets and DTOs do not satisfy pending commands.
    /// A session-terminated event invalidates the instance immediately.
    pub fn receive<'a>(&mut self, packet: &'a [u8]) -> Result<Response<'a>, Error> {
        if self.state == State::RecoveryRequired {
            return Err(Error::RecoveryRequired);
        }
        let result = self.decode(packet);
        match &result {
            Ok(Response::Unsolicited {
                kind: UnsolicitedKind::Event,
                packet,
            }) if packet[1] == 0x07
                || (self.dynamic_daq.is_some() && matches!(packet[1], 0x01 | 0x06)) =>
            {
                self.invalidate()
            }
            Ok(Response::Unsolicited { .. }) => {}
            Ok(response) => {
                self.pending = None;
                match response {
                    Response::Connected(info) => {
                        self.state = State::Connected(*info);
                        self.daq_processor = None;
                        self.daq_mode = None;
                        self.daq_resolution = None;
                        self.daq_events.clear();
                        self.dynamic_daq = None;
                        self.daq_room = dynamic_daq::Room::default();
                    }
                    Response::Disconnected => {
                        self.state = State::Disconnected;
                        self.daq_processor = None;
                        self.daq_mode = None;
                        self.daq_resolution = None;
                        self.daq_events.clear();
                        self.dynamic_daq = None;
                    }
                    Response::Status(status) => self.daq_status = Some(*status),
                    Response::Daq(daq::Reply::Resolution(info)) => {
                        self.daq_resolution = Some(*info)
                    }
                    Response::Daq(daq::Reply::Event(info)) => {
                        self.daq_events.retain(|known| known.event != info.event);
                        self.daq_events.push(*info);
                    }
                    Response::Daq(daq::Reply::Configured(step)) => {
                        if !self
                            .dynamic_daq
                            .as_mut()
                            .is_some_and(|plan| plan.acknowledge(*step))
                        {
                            self.invalidate();
                            return Err(Error::UnexpectedResponse);
                        }
                    }
                    Response::Daq(daq::Reply::Started { spec, .. }) => {
                        if let Some(plan) = &mut self.dynamic_daq {
                            if let Some((index, _)) = plan.list(spec.list) {
                                plan.started[index] = true;
                                plan.running[index] = true;
                            }
                        }
                    }
                    Response::Daq(daq::Reply::Stopped { list }) => {
                        if let Some(plan) = &mut self.dynamic_daq {
                            if let Some((index, _)) = plan.list(*list) {
                                plan.running[index] = false;
                            }
                        }
                    }
                    // Nothing runs yet: a smaller configuration can follow,
                    // which begins with FREE_DAQ again.
                    Response::Rejected {
                        command: CommandKind::Daq(daq::Control::Configure(step)),
                        code,
                        ..
                    } if step.too_much(*code) => {
                        if let Some(plan) = self.dynamic_daq.take() {
                            self.daq_room = plan.room_left(self.daq_room);
                        }
                    }
                    Response::Rejected {
                        command:
                            CommandKind::Daq(
                                daq::Control::Configure(_)
                                | daq::Control::StartList(_)
                                | daq::Control::StopList(_),
                            ),
                        ..
                    } if self.dynamic_daq.is_some() => self.invalidate(),
                    Response::Daq(daq::Reply::Processor(info)) => {
                        self.daq_processor = Some(*info);
                    }
                    Response::Daq(daq::Reply::Mode(mode)) => self.daq_mode = Some(*mode),
                    Response::Identification {
                        data: Identification::Deferred { bytes },
                        ..
                    } => self.identity_remaining = *bytes,
                    Response::IdentityChunk { remaining, .. } => {
                        self.identity_remaining = *remaining;
                    }
                    Response::Rejected { code, .. } if *code != 0 => {
                        self.identity_remaining = 0;
                        self.prepared_write = None;
                    }
                    // ERR_CMD_SYNCH means command correlation is suspect.
                    Response::Rejected { code: 0, .. } => self.invalidate(),
                    _ => {}
                }
            }
            Err(_) => self.invalidate(),
        }
        result
    }

    fn ensure_idle(&self) -> Result<(), Error> {
        if self.state == State::RecoveryRequired {
            return Err(Error::RecoveryRequired);
        }
        if self.pending.is_some()
            || self
                .dynamic_daq
                .as_ref()
                .is_some_and(|plan| plan.pending_step().is_some())
        {
            return Err(Error::Busy);
        }
        Ok(())
    }

    fn connection(&self) -> Result<ConnectionInfo, Error> {
        match self.state {
            State::Connected(info) => Ok(info),
            State::Disconnected => Err(Error::NotConnected),
            State::RecoveryRequired => Err(Error::RecoveryRequired),
        }
    }

    fn start(&mut self, pending: Pending, bytes: [u8; 8], len: usize) -> Command {
        self.start_command(pending, Command::new(&bytes[..len]))
    }

    fn start_command(&mut self, pending: Pending, command: Command) -> Command {
        if !matches!(pending, Pending::IdentityUpload { .. }) {
            self.identity_remaining = 0;
        }
        self.prepared_write = None;
        self.daq_mode = None;
        self.daq_status = None;
        self.pending = Some(pending);
        command
    }

    fn decode<'a>(&self, packet: &'a [u8]) -> Result<Response<'a>, Error> {
        let pid = *packet.first().ok_or(Error::EmptyPacket)?;
        let (max_cto, max_dto) = match self.state {
            State::Connected(info) => (info.max_cto, info.max_dto),
            _ => (self.transport_max_cto, self.transport_max_dto),
        };
        let maximum = usize::from(max_cto);
        match pid {
            0..=0xfb => {
                check_length(packet, 1, usize::from(max_dto))?;
                return Ok(Response::Unsolicited {
                    kind: UnsolicitedKind::Data,
                    packet,
                });
            }
            0xfc | 0xfd => {
                check_length(packet, 2, maximum)?;
                return Ok(Response::Unsolicited {
                    kind: if pid == 0xfd {
                        UnsolicitedKind::Event
                    } else {
                        UnsolicitedKind::Service
                    },
                    packet,
                });
            }
            _ => {}
        }
        let pending = self.pending.ok_or(Error::UnexpectedResponse)?;
        if pid == 0xfe {
            // Some ECU errors carry additional information. Do not interpret it
            // as a success or use it for automatic retry.
            check_length(packet, 2, maximum)?;
            return Ok(Response::Rejected {
                command: pending.kind(),
                code: packet[1],
            });
        }
        match pending {
            Pending::Connect => {
                self.check_response_length(packet, 8, maximum)?;
                let byte_order = if packet[2] & 1 == 0 {
                    ByteOrder::LittleEndian
                } else {
                    ByteOrder::BigEndian
                };
                let granularity = match (packet[2] >> 1) & 3 {
                    0 => AddressGranularity::Byte,
                    1 => AddressGranularity::Word,
                    2 => AddressGranularity::Dword,
                    _ => return Err(Error::ReservedGranularity),
                };
                let max_cto = packet[3];
                let max_dto = byte_order.decode_u16([packet[4], packet[5]]);
                if max_cto < 8
                    || max_cto > self.transport_max_cto
                    || max_dto == 0
                    || max_dto > self.transport_max_dto
                {
                    return Err(Error::InvalidNegotiatedLimits { max_cto, max_dto });
                }
                if packet[6] != 1 {
                    return Err(Error::UnsupportedProtocol(packet[6]));
                }
                Ok(Response::Connected(ConnectionInfo {
                    resources: packet[1],
                    communication_mode: packet[2],
                    byte_order,
                    granularity,
                    max_cto,
                    max_dto,
                    protocol_major: packet[6],
                    transport_major: packet[7],
                }))
            }
            Pending::Disconnect => {
                self.check_response_length(packet, 1, maximum)?;
                Ok(Response::Disconnected)
            }
            Pending::Status => {
                self.check_response_length(packet, 6, maximum)?;
                let info = self.connection()?;
                Ok(Response::Status(Status {
                    session_flags: packet[1],
                    protection_flags: packet[2],
                    state_number: packet[3],
                    configuration_id: info.byte_order.decode_u16([packet[4], packet[5]]),
                }))
            }
            Pending::GetId { kind } => {
                check_length(packet, 8, maximum)?;
                let info = self.connection()?;
                let raw = [packet[4], packet[5], packet[6], packet[7]];
                let length = match info.byte_order {
                    ByteOrder::LittleEndian => u32::from_le_bytes(raw),
                    ByteOrder::BigEndian => u32::from_be_bytes(raw),
                };
                if length > MAX_IDENTITY_BYTES as u32 {
                    return Err(Error::InvalidIdentityLength(length));
                }
                let bytes = length as usize;
                let data = match packet[1] {
                    0 => {
                        self.check_response_length(packet, 8, maximum)?;
                        if !bytes.is_multiple_of(info.granularity.bytes()) {
                            return Err(Error::InvalidIdentityLength(length));
                        }
                        Identification::Deferred { bytes }
                    }
                    1 => {
                        let end = 8 + bytes;
                        self.check_response_length(packet, end, maximum)?;
                        Identification::Inline(&packet[8..end])
                    }
                    mode => return Err(Error::UnsupportedIdentityMode(mode)),
                };
                Ok(Response::Identification { kind, data })
            }
            Pending::IdentityUpload { bytes } => {
                let offset = self.connection()?.granularity.bytes();
                let end = offset + bytes;
                self.check_response_length(packet, end, maximum)?;
                Ok(Response::IdentityChunk {
                    data: &packet[offset..end],
                    remaining: self.identity_remaining - bytes,
                })
            }
            Pending::SetMta => {
                self.check_response_length(packet, 1, maximum)?;
                Ok(Response::WritePrepared)
            }
            Pending::Download => {
                self.check_response_length(packet, 1, maximum)?;
                Ok(Response::Written)
            }
            Pending::Daq(control) => {
                self.check_response_length(packet, control.response_len(), maximum)?;
                let reply = control.reply(packet, self.connection()?.byte_order);
                if let daq::Reply::Started { first_pid, spec } = reply {
                    if !self.daq_processor.is_some_and(|processor| {
                        usize::from(first_pid)
                            + self
                                .dynamic_daq
                                .as_ref()
                                .and_then(|plan| plan.list(spec.list))
                                .map_or(1, |(_, list)| list.entries.len())
                            <= usize::from(processor.max_pid()) + 1
                    }) {
                        return Err(Error::UnexpectedResponse);
                    }
                }
                Ok(Response::Daq(reply))
            }
            Pending::Read { bytes } => {
                let offset = self.connection()?.granularity.bytes();
                let end = offset + bytes;
                self.check_response_length(packet, end, maximum)?;
                Ok(Response::Read(&packet[offset..end]))
            }
        }
    }

    fn check_response_length(
        &self,
        packet: &[u8],
        expected: usize,
        maximum: usize,
    ) -> Result<(), Error> {
        let maximum = match self.padding {
            Padding::Exact => expected.min(maximum),
            Padding::AllowTrailing => maximum,
        };
        check_length(packet, expected, maximum)
    }
}

fn check_length(packet: &[u8], minimum: usize, maximum: usize) -> Result<(), Error> {
    if packet.len() < minimum || packet.len() > maximum {
        return Err(Error::InvalidLength {
            actual: packet.len(),
            minimum,
            maximum,
        });
    }
    Ok(())
}
