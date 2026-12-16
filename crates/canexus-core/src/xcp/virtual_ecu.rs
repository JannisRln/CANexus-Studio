//! Deterministic virtual XCP ECU and exclusive in-process link.
//!
//! The simulator exposes explicitly mapped fixture bytes, never host memory.
//! Writable fixture regions are opt-in, owned copies. No physical transport,
//! DAQ, seed/key, programming or block-mode commands are implemented.

use super::scalar::{MapError, MappedScalar, RawValue};
use super::{
    AddressGranularity, ByteOrder, Command, Error, Padding, Response, Session, State, WriteAccess,
    MAX_IDENTITY_BYTES, MAX_WRITE_BYTES,
};
use std::time::Duration;

const MAX_REGIONS: usize = 256;
const CAL_PAG: u8 = 0x01;
const DAQ: u8 = 0x04;
const ERR_CMD_UNKNOWN: u8 = 0x20;
const ERR_CMD_SYNTAX: u8 = 0x21;
const ERR_OUT_OF_RANGE: u8 = 0x22;
const ERR_ACCESS_DENIED: u8 = 0x24;
const ERR_ACCESS_LOCKED: u8 = 0x25;

/// Read permission of a simulated memory region.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadAccess {
    Allowed,
    Denied,
}

/// A named XCP address space and a contiguous immutable byte slice.
///
/// The virtual ECU uses element-addressed regions: increasing the wire address
/// by one advances by the configured address granularity. This is a simulator
/// mapping convention, not a claim about physical target address semantics.
#[derive(Clone, Copy, Debug)]
pub struct MemoryRegion<'a> {
    pub extension: u8,
    pub base: u32,
    pub data: &'a [u8],
    pub access: ReadAccess,
}

/// Configuration of the supported virtual XCP profile.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub byte_order: ByteOrder,
    pub granularity: AddressGranularity,
    pub max_cto: u8,
    pub max_dto: u16,
    /// Simulates an ECU that requires authorization for CAL/PAG access.
    pub calibration_locked: bool,
}

/// Invalid simulator configuration, rejected before any connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigError {
    InvalidPacketLimits,
    TooManyRegions,
    EmptyOrMisalignedRegion { index: usize },
    AddressOverflow { index: usize },
    UnsortedOrOverlappingRegion { index: usize },
    InvalidIdentityKind(u8),
    InvalidIdentityLength,
    InvalidWritableRegion { index: usize },
    DuplicateWritableRegion { index: usize },
    WritableMemoryLimit,
    AllocationFailed,
    WritesAlreadyConfigured,
}

/// Bounded logical XCP response with no transport headers or padding.
#[derive(Debug, Eq, PartialEq)]
pub struct Packet {
    bytes: [u8; 255],
    len: usize,
}

impl Packet {
    fn new(prefix: &[u8]) -> Self {
        let mut bytes = [0; 255];
        bytes[..prefix.len()].copy_from_slice(prefix);
        Self {
            bytes,
            len: prefix.len(),
        }
    }

    fn negative(code: u8) -> Self {
        Self::new(&[0xfe, code])
    }

    /// Returns only the logical bytes of the packet.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

/// A virtual server with bounded, validated address spaces.
///
/// Regions must be sorted by (extension, base), must not overlap in the same
/// extension and must contain whole addressable elements. Their backing storage
/// belongs to the caller. Reads never span multiple regions.
#[derive(Debug)]
pub struct VirtualEcu<'a> {
    config: Config,
    regions: &'a [MemoryRegion<'a>],
    connected: bool,
    identity: Option<(u8, &'a [u8])>,
    identity_offset: Option<usize>,
    writable: Vec<Option<Vec<u8>>>,
    write_mta: Option<(u8, u32)>,
    predefined_lists: u16,
    running_lists: u32,
}

impl<'a> VirtualEcu<'a> {
    /// Validates packet limits and all region bounds without allocation.
    pub fn new(config: Config, regions: &'a [MemoryRegion<'a>]) -> Result<Self, ConfigError> {
        if config.max_cto < 8 || config.max_dto == 0 {
            return Err(ConfigError::InvalidPacketLimits);
        }
        if regions.len() > MAX_REGIONS {
            return Err(ConfigError::TooManyRegions);
        }
        let width = config.granularity.bytes();
        let mut previous: Option<(u8, u64)> = None;
        for (index, region) in regions.iter().enumerate() {
            if region.data.is_empty() || !region.data.len().is_multiple_of(width) {
                return Err(ConfigError::EmptyOrMisalignedRegion { index });
            }
            let elements = u64::try_from(region.data.len() / width)
                .map_err(|_| ConfigError::AddressOverflow { index })?;
            let end = u64::from(region.base)
                .checked_add(elements)
                .filter(|&end| end <= u64::from(u32::MAX) + 1)
                .ok_or(ConfigError::AddressOverflow { index })?;
            if previous.is_some_and(|(extension, previous_end)| {
                region.extension < extension
                    || (region.extension == extension && u64::from(region.base) < previous_end)
            }) {
                return Err(ConfigError::UnsortedOrOverlappingRegion { index });
            }
            previous = Some((region.extension, end));
        }
        Ok(Self {
            config,
            regions,
            connected: false,
            identity: None,
            identity_offset: None,
            writable: Vec::new(),
            write_mta: None,
            predefined_lists: 0,
            running_lists: 0,
        })
    }

    /// Configures one immutable descriptive or vendor-specific identity fixture.
    /// A vendor-specific contract may define bytes derived from an ELF build ID.
    pub fn with_identity(mut self, kind: u8, bytes: &'a [u8]) -> Result<Self, ConfigError> {
        if kind != 0 && kind < 128 {
            return Err(ConfigError::InvalidIdentityKind(kind));
        }
        if bytes.len() > MAX_IDENTITY_BYTES
            || (bytes.len() + 8 > usize::from(self.config.max_cto)
                && !bytes.len().is_multiple_of(self.config.granularity.bytes()))
        {
            return Err(ConfigError::InvalidIdentityLength);
        }
        self.identity = Some((kind, bytes));
        self.reset();
        Ok(self)
    }

    /// Enables writes only for explicitly selected regions, with an explicit
    /// total byte budget. Writable bytes are independent owned fixture copies;
    /// the original input slices are never modified. No implicit permissions
    /// arise from read access or a successful identity comparison.
    pub fn with_writable_regions(
        mut self,
        indices: &[usize],
        max_bytes: usize,
    ) -> Result<Self, ConfigError> {
        if !self.writable.is_empty() {
            return Err(ConfigError::WritesAlreadyConfigured);
        }
        if indices.is_empty() {
            return Ok(self);
        }
        let mut selected = [false; MAX_REGIONS];
        let mut remaining = max_bytes;
        for &index in indices {
            let region = self
                .regions
                .get(index)
                .ok_or(ConfigError::InvalidWritableRegion { index })?;
            if selected[index] {
                return Err(ConfigError::DuplicateWritableRegion { index });
            }
            selected[index] = true;
            remaining = remaining
                .checked_sub(region.data.len())
                .ok_or(ConfigError::WritableMemoryLimit)?;
        }
        let mut buffers = Vec::new();
        buffers
            .try_reserve_exact(self.regions.len())
            .map_err(|_| ConfigError::AllocationFailed)?;
        for (index, region) in self.regions.iter().enumerate() {
            if selected[index] {
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(region.data.len())
                    .map_err(|_| ConfigError::AllocationFailed)?;
                bytes.extend_from_slice(region.data);
                buffers.push(Some(bytes));
            } else {
                buffers.push(None);
            }
        }
        self.writable = buffers;
        self.reset();
        Ok(self)
    }

    /// Offers the DAQ resource with `count` predefined, already configured
    /// lists (at most 32), all on event channel 0 with prescaler 1 and no
    /// timestamp. Answers GET_DAQ_PROCESSOR_INFO (MIN_DAQ = MAX_DAQ =
    /// `count`), GET_DAQ_LIST_MODE (running flag per list) and
    /// START_STOP_DAQ_LIST (start/stop only). No DTOs are generated; this
    /// fixture verifies command sequencing, not acquisition.
    pub fn with_predefined_daq_lists(mut self, count: u16) -> Result<Self, ConfigError> {
        if count > 32 {
            return Err(ConfigError::InvalidPacketLimits);
        }
        self.predefined_lists = count;
        self.reset();
        Ok(self)
    }

    /// Bit mask of predefined lists currently started.
    #[must_use]
    pub const fn running_daq_lists(&self) -> u32 {
        self.running_lists
    }

    /// Returns whether a normal CONNECT was accepted.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.connected
    }

    /// Resets the virtual ECU connection; fixture memory is unchanged.
    pub fn reset(&mut self) {
        self.connected = false;
        self.running_lists = 0;
        self.identity_offset = None;
        self.write_mta = None;
    }

    /// Processes one exact-length logical CTO.
    ///
    /// An empty packet or a non-CONNECT command while disconnected receives
    /// no response. Connected unsupported commands are rejected. SET_MTA and
    /// DOWNLOAD are available only in the opt-in write profile. Reserved
    /// request bytes are ignored; an intervening command clears write MTA.
    pub fn process(&mut self, request: &[u8]) -> Option<Packet> {
        let &pid = request.first()?;
        if !self.connected && pid != 0xff {
            return None;
        }
        if pid != 0xf0 {
            self.write_mta = None;
        }
        if pid != 0xf5 || request.len() != 2 {
            self.identity_offset = None;
        }
        if request.len() > usize::from(self.config.max_cto) {
            self.identity_offset = None;
            self.write_mta = None;
            return Some(Packet::negative(ERR_CMD_SYNTAX));
        }
        let packet = match pid {
            0xff if request.len() == 2 => {
                if request[1] != 0 {
                    Packet::negative(ERR_OUT_OF_RANGE)
                } else {
                    self.connected = true;
                    self.connect_response()
                }
            }
            0xfe if request.len() == 1 => {
                self.reset();
                Packet::new(&[0xff])
            }
            0xfd if request.len() == 1 => Packet::new(&[
                0xff,
                0,
                if self.config.calibration_locked {
                    CAL_PAG
                } else {
                    0
                },
                0,
                0,
                0,
            ]),
            0xf4 if request.len() == 8 => self.short_upload(request),
            0xfa if request.len() == 2 => self.get_id(request[1]),
            0xf5 if request.len() == 2 => self.upload_identity(request[1]),
            0xf6 if !self.writable.is_empty() && request.len() == 8 => self.set_write_mta(request),
            0xf6 if !self.writable.is_empty() => Packet::negative(ERR_CMD_SYNTAX),
            0xf0 if !self.writable.is_empty() => self.download(request),
            0xde if self.predefined_lists > 0 && request.len() == 4 => {
                self.start_stop_list(request)
            }
            0xda if self.predefined_lists > 0 => self.processor_info(),
            0xdf if self.predefined_lists > 0 && request.len() == 4 => self.list_mode(request),
            0xff | 0xfe | 0xfd | 0xf4 | 0xfa | 0xf5 => Packet::negative(ERR_CMD_SYNTAX),
            _ => Packet::negative(ERR_CMD_UNKNOWN),
        };
        Some(packet)
    }

    fn list_number(&self, request: &[u8]) -> u16 {
        match self.config.byte_order {
            ByteOrder::LittleEndian => u16::from_le_bytes([request[2], request[3]]),
            ByteOrder::BigEndian => u16::from_be_bytes([request[2], request[3]]),
        }
    }

    fn word(&self, value: u16) -> [u8; 2] {
        match self.config.byte_order {
            ByteOrder::LittleEndian => value.to_le_bytes(),
            ByteOrder::BigEndian => value.to_be_bytes(),
        }
    }

    fn processor_info(&self) -> Packet {
        let max_daq = self.word(self.predefined_lists);
        let max_event = self.word(1);
        // Static lists only, absolute ODT numbers, no prescaler/timestamp.
        Packet::new(&[
            0xff,
            0,
            max_daq[0],
            max_daq[1],
            max_event[0],
            max_event[1],
            self.predefined_lists as u8,
            0,
        ])
    }

    fn list_mode(&self, request: &[u8]) -> Packet {
        let list = self.list_number(request);
        if list >= self.predefined_lists {
            return Packet::negative(ERR_OUT_OF_RANGE);
        }
        let running = if self.running_lists & (1u32 << list) != 0 {
            0x40
        } else {
            0
        };
        let event = self.word(0);
        Packet::new(&[0xff, running, 0, 0, event[0], event[1], 1, 0])
    }

    fn start_stop_list(&mut self, request: &[u8]) -> Packet {
        let list = self.list_number(request);
        if list >= self.predefined_lists {
            return Packet::negative(ERR_OUT_OF_RANGE);
        }
        let bit = 1u32 << list;
        match request[1] {
            1 => {
                self.running_lists |= bit;
                // Fixture PID layout: four PIDs per predefined list.
                Packet::new(&[0xff, (list as u8).wrapping_mul(4)])
            }
            0 => {
                self.running_lists &= !bit;
                Packet::new(&[0xff, 0])
            }
            _ => Packet::negative(ERR_OUT_OF_RANGE),
        }
    }

    fn connect_response(&self) -> Packet {
        let (order, dto) = match self.config.byte_order {
            ByteOrder::LittleEndian => (0, self.config.max_dto.to_le_bytes()),
            ByteOrder::BigEndian => (1, self.config.max_dto.to_be_bytes()),
        };
        let granularity = match self.config.granularity {
            AddressGranularity::Byte => 0,
            AddressGranularity::Word => 2,
            AddressGranularity::Dword => 4,
        };
        let daq = if self.predefined_lists > 0 { DAQ } else { 0 };
        Packet::new(&[
            0xff,
            CAL_PAG | daq,
            order | granularity,
            self.config.max_cto,
            dto[0],
            dto[1],
            1,
            1,
        ])
    }

    fn get_id(&mut self, kind: u8) -> Packet {
        let Some((configured, bytes)) = self.identity else {
            return Packet::negative(ERR_OUT_OF_RANGE);
        };
        if kind != configured {
            return Packet::negative(ERR_OUT_OF_RANGE);
        }
        let length = bytes.len() as u32;
        let length = match self.config.byte_order {
            ByteOrder::LittleEndian => length.to_le_bytes(),
            ByteOrder::BigEndian => length.to_be_bytes(),
        };
        let inline = bytes.len() + 8 <= usize::from(self.config.max_cto);
        let mut packet = Packet::new(&[
            0xff,
            u8::from(inline),
            0,
            0,
            length[0],
            length[1],
            length[2],
            length[3],
        ]);
        if inline {
            packet.bytes[8..8 + bytes.len()].copy_from_slice(bytes);
            packet.len = 8 + bytes.len();
        } else {
            self.identity_offset = Some(0);
        }
        packet
    }

    fn upload_identity(&mut self, elements: u8) -> Packet {
        let (Some((_, bytes)), Some(offset)) = (self.identity, self.identity_offset.take()) else {
            return Packet::negative(ERR_ACCESS_DENIED);
        };
        let width = self.config.granularity.bytes();
        let count = usize::from(elements) * width;
        if count == 0 || count + width > usize::from(self.config.max_cto) {
            return Packet::negative(ERR_OUT_OF_RANGE);
        }
        let Some(data) = bytes.get(offset..offset + count) else {
            return Packet::negative(ERR_OUT_OF_RANGE);
        };
        let mut packet = Packet::new(&[0xff]);
        packet.bytes[width..width + count].copy_from_slice(data);
        packet.len = width + count;
        if offset + count < bytes.len() {
            self.identity_offset = Some(offset + count);
        }
        packet
    }

    fn short_upload(&self, request: &[u8]) -> Packet {
        let width = self.config.granularity.bytes();
        let count = usize::from(request[1]) * width;
        if count == 0 || count + width > usize::from(self.config.max_cto) {
            return Packet::negative(ERR_OUT_OF_RANGE);
        }
        if self.config.calibration_locked {
            return Packet::negative(ERR_ACCESS_LOCKED);
        }
        let extension = request[3];
        let bytes = [request[4], request[5], request[6], request[7]];
        let address = match self.config.byte_order {
            ByteOrder::LittleEndian => u32::from_le_bytes(bytes),
            ByteOrder::BigEndian => u32::from_be_bytes(bytes),
        };
        let Some(data) = self.read_region(extension, address, count) else {
            return Packet::negative(ERR_OUT_OF_RANGE);
        };
        match data {
            Ok(data) => {
                let mut packet = Packet::new(&[0xff]);
                packet.bytes[width..width + count].copy_from_slice(data);
                packet.len = width + count;
                packet
            }
            Err(code) => Packet::negative(code),
        }
    }

    fn region_span(&self, extension: u8, address: u32, count: usize) -> Option<(usize, usize)> {
        let index = self
            .regions
            .partition_point(|region| (region.extension, region.base) <= (extension, address))
            .checked_sub(1)?;
        let region = self.regions.get(index)?;
        if region.extension != extension {
            return None;
        }
        let offset = usize::try_from(address.checked_sub(region.base)?)
            .ok()?
            .checked_mul(self.config.granularity.bytes())?;
        region.data.get(offset..offset.checked_add(count)?)?;
        Some((index, offset))
    }

    fn read_region(&self, extension: u8, address: u32, count: usize) -> Option<Result<&[u8], u8>> {
        let (index, offset) = self.region_span(extension, address, count)?;
        let region = &self.regions[index];
        if region.access == ReadAccess::Denied {
            return Some(Err(ERR_ACCESS_DENIED));
        }
        let data = self
            .writable
            .get(index)
            .and_then(Option::as_deref)
            .unwrap_or(region.data);
        Some(Ok(&data[offset..offset + count]))
    }

    fn set_write_mta(&mut self, request: &[u8]) -> Packet {
        if self.config.calibration_locked {
            return Packet::negative(ERR_ACCESS_LOCKED);
        }
        let extension = request[3];
        let bytes = [request[4], request[5], request[6], request[7]];
        let address = match self.config.byte_order {
            ByteOrder::LittleEndian => u32::from_le_bytes(bytes),
            ByteOrder::BigEndian => u32::from_be_bytes(bytes),
        };
        let Some((index, _)) =
            self.region_span(extension, address, self.config.granularity.bytes())
        else {
            return Packet::negative(ERR_OUT_OF_RANGE);
        };
        if self.writable[index].is_none() {
            return Packet::negative(ERR_ACCESS_DENIED);
        }
        self.write_mta = Some((extension, address));
        Packet::new(&[0xff])
    }

    fn download(&mut self, request: &[u8]) -> Packet {
        let mta = self.write_mta.take();
        let width = self.config.granularity.bytes();
        let header = width.max(2);
        if request.len() < header {
            return Packet::negative(ERR_CMD_SYNTAX);
        }
        let count = usize::from(request[1]) * width;
        if count == 0
            || count > MAX_WRITE_BYTES
            || count + header > usize::from(self.config.max_cto)
        {
            return Packet::negative(ERR_OUT_OF_RANGE);
        }
        if request.len() != header + count {
            return Packet::negative(ERR_CMD_SYNTAX);
        }
        if self.config.calibration_locked {
            return Packet::negative(ERR_ACCESS_LOCKED);
        }
        let Some((extension, address)) = mta else {
            return Packet::negative(ERR_ACCESS_DENIED);
        };
        let Some((index, offset)) = self.region_span(extension, address, count) else {
            return Packet::negative(ERR_OUT_OF_RANGE);
        };
        let Some(data) = self.writable[index].as_mut() else {
            return Packet::negative(ERR_ACCESS_DENIED);
        };
        data[offset..offset + count].copy_from_slice(&request[header..]);
        Packet::new(&[0xff])
    }
}

/// Deterministic delivery behavior for one virtual exchange.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    /// Deliver both packets, with the specified simulated round-trip duration.
    ReplyAfter(Duration),
    /// The request never reaches the ECU.
    DropRequest,
    /// The ECU receives the request, but the reply is lost.
    DropResponse,
    /// The transport disconnects and the ECU resets before delivery.
    Disconnect,
}

/// Failure of the exclusive virtual link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkError {
    /// Client-side request validation or malformed response.
    Protocol(Error),
    /// No terminal reply was delivered within the supplied timeout.
    Timeout,
    /// The simulated transport disconnected.
    Disconnected,
}

/// Typed virtual scalar exchange failure; ECU negative responses retain
/// their exact command and error code, distinct from uncertain delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarLinkError {
    Mapping(MapError),
    Link(LinkError),
    Rejected {
        command: super::CommandKind,
        code: u8,
    },
    UnexpectedResponse,
}

/// An exclusive in-process endpoint owning one client and one virtual ECU.
///
/// No wall clock, background thread, queue, hardware or retry is used. Each
/// call specifies its simulated delivery and timeout. A reply at the exact
/// timeout boundary is accepted. Loss or timeout invalidates the client;
/// recovery explicitly resets both ends and discards all pending reply bytes.
#[derive(Debug)]
pub struct VirtualLink<'a> {
    ecu: VirtualEcu<'a>,
    client: Session,
    reply: Packet,
}

impl<'a> VirtualLink<'a> {
    /// Takes exclusive ownership of an ECU and creates a fresh session.
    pub fn new(mut ecu: VirtualEcu<'a>) -> Self {
        ecu.reset();
        let client = Self::fresh_client(&ecu);
        Self {
            ecu,
            client,
            reply: Packet::new(&[]),
        }
    }

    /// Returns the client state, which may differ from the ECU after loss.
    #[must_use]
    pub const fn state(&self) -> State {
        self.client.state()
    }

    /// Returns the simulated ECU connection state.
    #[must_use]
    pub const fn ecu_connected(&self) -> bool {
        self.ecu.is_connected()
    }

    /// Establishes a new virtual synchronization boundary.
    ///
    /// This operation is safe for this in-process link only. A real transport
    /// must establish its own recovery boundary before replacing a client.
    pub fn recover(&mut self) {
        self.ecu.reset();
        self.client = Self::fresh_client(&self.ecu);
        self.reply = Packet::new(&[]);
    }

    /// Exchanges a normal CONNECT.
    pub fn connect(
        &mut self,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self.client.connect().map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    /// Exchanges GET_STATUS.
    pub fn get_status(
        &mut self,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self.client.get_status().map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    /// Requests the configured ECU identification.
    pub fn get_id(
        &mut self,
        kind: u8,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self.client.get_id(kind).map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    /// Reads the next chunk of an active identification transfer.
    pub fn upload_identity_chunk(
        &mut self,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self
            .client
            .upload_identity_chunk()
            .map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    /// Exchanges a single-CTO read against virtual fixture memory.
    pub fn short_upload(
        &mut self,
        address: u32,
        extension: u8,
        elements: u8,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self
            .client
            .short_upload(address, extension, elements)
            .map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    /// Reads one explicitly mapped scalar and decodes its exact target bytes.
    pub fn read_scalar(
        &mut self,
        mapped: MappedScalar,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<RawValue, ScalarLinkError> {
        let command = mapped
            .read(&mut self.client)
            .map_err(ScalarLinkError::Mapping)?;
        match self
            .exchange(command, delivery, timeout)
            .map_err(ScalarLinkError::Link)?
        {
            Response::Read(data) => mapped
                .codec()
                .decode(data)
                .map_err(|error| ScalarLinkError::Mapping(MapError::Codec(error))),
            Response::Rejected { command, code } => {
                Err(ScalarLinkError::Rejected { command, code })
            }
            _ => Err(ScalarLinkError::UnexpectedResponse),
        }
    }

    /// Validates and stages one typed write, then exchanges SET_MTA.
    pub fn prepare_scalar_write(
        &mut self,
        mapped: MappedScalar,
        value: RawValue,
        access: WriteAccess,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<(), ScalarLinkError> {
        let command = mapped
            .prepare_write(&mut self.client, value, access)
            .map_err(ScalarLinkError::Mapping)?;
        match self
            .exchange(command, delivery, timeout)
            .map_err(ScalarLinkError::Link)?
        {
            Response::WritePrepared => Ok(()),
            Response::Rejected { command, code } => {
                Err(ScalarLinkError::Rejected { command, code })
            }
            _ => Err(ScalarLinkError::UnexpectedResponse),
        }
    }

    /// Completes the single prepared scalar transaction; no automatic retry.
    pub fn commit_scalar_write(
        &mut self,
        access: WriteAccess,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<(), ScalarLinkError> {
        match self
            .download_prepared(access, delivery, timeout)
            .map_err(ScalarLinkError::Link)?
        {
            Response::Written => Ok(()),
            Response::Rejected { command, code } => {
                Err(ScalarLinkError::Rejected { command, code })
            }
            _ => Err(ScalarLinkError::UnexpectedResponse),
        }
    }

    /// Stages a write with a SET_MTA exchange; no fixture bytes change yet.
    pub fn prepare_write(
        &mut self,
        address: u32,
        extension: u8,
        data: &[u8],
        access: WriteAccess,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self
            .client
            .prepare_write(address, extension, data, access)
            .map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    /// Exchanges the one authorized DOWNLOAD, with independent delivery.
    pub fn download_prepared(
        &mut self,
        access: WriteAccess,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self
            .client
            .download_prepared(access)
            .map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    /// Discards an acknowledged plan; no bytes are transmitted.
    pub fn discard_prepared_write(&mut self) -> Result<(), LinkError> {
        self.client
            .discard_prepared_write()
            .map_err(LinkError::Protocol)
    }

    /// Exchanges DISCONNECT.
    pub fn disconnect(
        &mut self,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let command = self.client.disconnect().map_err(LinkError::Protocol)?;
        self.exchange(command, delivery, timeout)
    }

    fn fresh_client(ecu: &VirtualEcu<'_>) -> Session {
        Session::new(ecu.config.max_cto, ecu.config.max_dto, Padding::Exact)
            .expect("virtual ECU configuration was validated")
    }

    fn exchange(
        &mut self,
        command: Command,
        delivery: Delivery,
        timeout: Duration,
    ) -> Result<Response<'_>, LinkError> {
        let response = match delivery {
            Delivery::DropRequest => None,
            Delivery::DropResponse => {
                let _ = self.ecu.process(command.as_bytes());
                None
            }
            Delivery::Disconnect => {
                self.ecu.reset();
                self.client.invalidate();
                self.reply = Packet::new(&[]);
                return Err(LinkError::Disconnected);
            }
            Delivery::ReplyAfter(delay) => {
                let response = self.ecu.process(command.as_bytes());
                if delay <= timeout {
                    response
                } else {
                    None
                }
            }
        };
        let Some(response) = response else {
            self.client.invalidate();
            self.reply = Packet::new(&[]);
            return Err(LinkError::Timeout);
        };
        self.reply = response;
        self.client
            .receive(self.reply.as_bytes())
            .map_err(LinkError::Protocol)
    }
}
