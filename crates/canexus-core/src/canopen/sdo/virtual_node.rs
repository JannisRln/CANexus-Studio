//! Bounded deterministic CANopen CC virtual SDO server and NMT/heartbeat node.
//!
//! The simulator owns only caller-supplied fixture bytes. It never opens a
//! CAN adapter, touches a physical device or reads host memory. Incoming
//! frames are explicitly delivered by the virtual transport owner.

use super::{decode, Message, Mode, Object, Side};
use crate::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{Heartbeat, NmtCommand, NmtTarget, NodeId},
};
use std::time::Duration;

const TOGGLE: u32 = 0x0503_0000;
const TIMEOUT: u32 = 0x0504_0000;
const COMMAND: u32 = 0x0504_0001;
const MEMORY: u32 = 0x0504_0005;
const READ_DENIED: u32 = 0x0601_0001;
const WRITE_DENIED: u32 = 0x0601_0002;
const UNKNOWN_OBJECT: u32 = 0x0602_0000;
const UNKNOWN_SUBINDEX: u32 = 0x0609_0011;
const SIZE: u32 = 0x0607_0010;
const SIZE_HIGH: u32 = 0x0607_0012;
const SIZE_LOW: u32 = 0x0607_0013;

/// Simulated Object Dictionary access permissions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    /// Upload allowed; download rejected.
    ReadOnly,
    /// Download allowed; upload rejected.
    WriteOnly,
    /// Both directions allowed.
    ReadWrite,
}

/// Exact or bounded variable-length object payload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Length {
    /// Always equal to the initial value's length.
    Fixed,
    /// Any length up to the configured capacity.
    Variable(usize),
}

/// A single initial value, copied into exclusively owned simulator storage.
#[derive(Clone, Copy, Debug)]
pub struct Fixture<'a> {
    /// Index and subindex.
    pub object: Object,
    /// Initial wire bytes.
    pub initial: &'a [u8],
    /// Permitted access.
    pub access: Access,
    /// Value length policy.
    pub length: Length,
}

/// Node and explicit simulator resource limits.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// Node identifier.
    pub node: NodeId,
    /// Maximum number of entries.
    pub max_objects: usize,
    /// Maximum stored initial bytes, value capacities and staging bytes.
    pub max_bytes: usize,
    /// Maximum SDO application payload.
    pub max_transfer: usize,
    /// Positive heartbeat producer interval.
    pub heartbeat_period: Duration,
    /// Positive inactivity timeout for segmented transfers.
    pub sdo_timeout: Duration,
}

/// Simulator configuration or local API failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// Invalid or zero configured resource/time bound.
    InvalidConfig,
    /// Duplicate or invalid object address.
    InvalidObject(Object),
    /// Initial value exceeds its configured capacity.
    InvalidLength(Object),
    /// Stored values and staging exceed configured budget.
    CapacityExceeded,
    /// Allocation failed during initialization.
    AllocationFailed,
    /// Caller monotonic time regressed.
    TimeRegression,
    /// Internal frame construction invariant failed.
    Encode,
}

mod block_server;
pub use block_server::Options as BlockOptions;
use block_server::Server as BlockServer;

struct Stored {
    object: Object,
    initial: Box<[u8]>,
    value: Vec<u8>,
    access: Access,
    length: Length,
    capacity: usize,
}

impl Stored {
    fn size_error(&self, len: usize) -> Option<u32> {
        if len > self.capacity {
            Some(SIZE_HIGH)
        } else if self.length == Length::Fixed && len < self.capacity {
            Some(SIZE_LOW)
        } else {
            None
        }
    }

    fn accepts_prefix(&self, len: usize) -> bool {
        len <= self.capacity
    }

    fn reset(&mut self) {
        self.value.clear();
        self.value.extend_from_slice(&self.initial);
    }
}

#[derive(Clone, Copy)]
enum Transfer {
    Upload {
        entry: usize,
        offset: usize,
        toggle: bool,
        last: Duration,
    },
    Download {
        entry: usize,
        expected: Option<usize>,
        toggle: bool,
        last: Duration,
    },
}

impl Transfer {
    fn entry(self) -> usize {
        match self {
            Self::Upload { entry, .. } | Self::Download { entry, .. } => entry,
        }
    }

    fn last(self) -> Duration {
        match self {
            Self::Upload { last, .. } | Self::Download { last, .. } => last,
        }
    }
}

fn addressed(command: u8, object: Object) -> [u8; 8] {
    let [low, high] = object.index.to_le_bytes();
    [command, low, high, object.subindex, 0, 0, 0, 0]
}

fn frame(id: u16, data: &[u8]) -> Result<CanFrame, Error> {
    let id = CanId::standard(id).ok_or(Error::Encode)?;
    CanFrame::new(id, CanFrameFlags::CLASSIC, data.len() as u8, data).map_err(|_| Error::Encode)
}

fn allocate(bytes: &[u8], capacity: usize) -> Result<Vec<u8>, Error> {
    let mut value = Vec::new();
    value
        .try_reserve_exact(capacity)
        .map_err(|_| Error::AllocationFailed)?;
    value.extend_from_slice(bytes);
    Ok(value)
}

/// Deterministic virtual node. All value and staging capacity is reserved at
/// construction; incoming traffic never grows the allocated payload buffers.
///
/// A segmented download commits only after its complete validated final
/// segment. A lost final acknowledgement can still mean the device changed:
/// the client must not report success until it receives that acknowledgement.
pub struct Node {
    config: Config,
    entries: Vec<Stored>,
    staging: Vec<u8>,
    transfer: Option<Transfer>,
    expired: Option<Object>,
    block: Option<BlockServer>,
    online: bool,
    state: Heartbeat,
    boot_pending: bool,
    last_heartbeat: Duration,
    latest: Duration,
}

impl Node {
    /// Constructs an online pre-operational node with a pending boot-up report.
    pub fn new(config: Config, fixtures: &[Fixture<'_>], now: Duration) -> Result<Self, Error> {
        if config.max_objects == 0
            || config.max_bytes == 0
            || config.max_transfer == 0
            || config.heartbeat_period.is_zero()
            || config.sdo_timeout.is_zero()
            || u32::try_from(config.max_transfer).is_err()
        {
            return Err(Error::InvalidConfig);
        }
        if fixtures.len() > config.max_objects || config.max_transfer > config.max_bytes {
            return Err(Error::CapacityExceeded);
        }
        let mut total = config.max_transfer;
        for fixture in fixtures {
            if fixture.object.index == 0 {
                return Err(Error::InvalidObject(fixture.object));
            }
            let capacity = match fixture.length {
                Length::Fixed => fixture.initial.len(),
                Length::Variable(capacity) => capacity,
            };
            if fixture.initial.len() > capacity || capacity > config.max_transfer {
                return Err(Error::InvalidLength(fixture.object));
            }
            total = total
                .checked_add(capacity)
                .and_then(|total| total.checked_add(fixture.initial.len()))
                .filter(|&total| total <= config.max_bytes)
                .ok_or(Error::CapacityExceeded)?;
        }
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(fixtures.len())
            .map_err(|_| Error::AllocationFailed)?;
        for fixture in fixtures {
            let capacity = match fixture.length {
                Length::Fixed => fixture.initial.len(),
                Length::Variable(capacity) => capacity,
            };
            entries.push(Stored {
                object: fixture.object,
                initial: allocate(fixture.initial, fixture.initial.len())?.into_boxed_slice(),
                value: allocate(fixture.initial, capacity)?,
                access: fixture.access,
                length: fixture.length,
                capacity,
            });
        }
        entries.sort_unstable_by_key(|entry| (entry.object.index, entry.object.subindex));
        for pair in entries.windows(2) {
            if pair[0].object == pair[1].object {
                return Err(Error::InvalidObject(pair[0].object));
            }
        }
        Ok(Self {
            config,
            entries,
            staging: allocate(&[], config.max_transfer)?,
            transfer: None,
            expired: None,
            block: None,
            online: true,
            state: Heartbeat::PreOperational,
            boot_pending: true,
            last_heartbeat: now,
            latest: now,
        })
    }

    /// Enables block SDO with a separately reserved receive buffer. The extra
    /// maximum payload plus seven padding bytes must fit the node byte budget.
    /// Call once while no SDO transaction is active.
    pub fn enable_block(&mut self, options: BlockOptions) -> Result<(), Error> {
        if self.block.is_some() || self.transfer.is_some() {
            return Err(Error::InvalidConfig);
        }
        let mut bytes = self.config.max_transfer;
        for entry in &self.entries {
            bytes = bytes
                .checked_add(entry.capacity)
                .and_then(|n| n.checked_add(entry.initial.len()))
                .ok_or(Error::CapacityExceeded)?;
        }
        bytes = bytes
            .checked_add(self.config.max_transfer)
            .and_then(|n| n.checked_add(7))
            .ok_or(Error::CapacityExceeded)?;
        if bytes > self.config.max_bytes {
            return Err(Error::CapacityExceeded);
        }
        self.block = Some(BlockServer::new(self.config.max_transfer, options)?);
        Ok(())
    }

    /// Emits at most one simulated block upload segment, End, timeout abort or
    /// partial download ACK. Call repeatedly at the same or increasing time to
    /// drain a burst; this is actual simulated TX, not a physical proposal.
    pub fn poll_block(&mut self, now: Duration) -> Result<Option<CanFrame>, Error> {
        self.clock(now)?;
        if !self.online || self.boot_pending || self.state == Heartbeat::Stopped {
            return Ok(None);
        }
        let Some(mut block) = self.block.take() else {
            return Ok(None);
        };
        let result = block.poll(self, now);
        self.block = Some(block);
        result
    }

    /// Configured node identifier.
    #[must_use]
    pub const fn id(&self) -> NodeId {
        self.config.node
    }

    /// Simulated current NMT state, absent while disconnected.
    #[must_use]
    pub fn state(&self) -> Option<Heartbeat> {
        self.online.then_some(self.state)
    }

    /// Fixture inspection, not an SDO read permission grant.
    #[must_use]
    pub fn value(&self, object: Object) -> Option<&[u8]> {
        self.find(object)
            .ok()
            .map(|index| self.entries[index].value.as_slice())
    }

    fn find(&self, object: Object) -> Result<usize, u32> {
        match self
            .entries
            .binary_search_by_key(&(object.index, object.subindex), |entry| {
                (entry.object.index, entry.object.subindex)
            }) {
            Ok(index) => Ok(index),
            Err(index) => {
                let exists = self
                    .entries
                    .get(index)
                    .is_some_and(|entry| entry.object.index == object.index)
                    || index
                        .checked_sub(1)
                        .and_then(|i| self.entries.get(i))
                        .is_some_and(|entry| entry.object.index == object.index);
                Err(if exists {
                    UNKNOWN_SUBINDEX
                } else {
                    UNKNOWN_OBJECT
                })
            }
        }
    }

    fn clear_transfer(&mut self) {
        self.transfer = None;
        self.expired = None;
        self.staging.clear();
        if let Some(block) = &mut self.block {
            block.reset();
        }
    }

    fn clock(&mut self, now: Duration) -> Result<(), Error> {
        if now < self.latest {
            return Err(Error::TimeRegression);
        }
        self.latest = now;
        if let Some(transfer) = self
            .transfer
            .filter(|transfer| now - transfer.last() >= self.config.sdo_timeout)
        {
            self.expired = Some(self.entries[transfer.entry()].object);
            self.transfer = None;
            self.staging.clear();
        }
        Ok(())
    }

    /// Drops the connection and any partial download. Stored committed values
    /// remain in this simulated device.
    pub fn disconnect(&mut self) {
        self.online = false;
        self.boot_pending = false;
        self.clear_transfer();
    }

    /// Reconnects into pre-operational state with a new boot-up report.
    pub fn reconnect(&mut self, now: Duration) -> Result<(), Error> {
        self.clock(now)?;
        self.online = true;
        self.state = Heartbeat::PreOperational;
        self.boot_pending = true;
        self.clear_transfer();
        Ok(())
    }

    /// Returns at most one boot-up/heartbeat frame per poll.
    ///
    /// The caller controls the monotonic timeline; missed intervals do not
    /// create an unbounded catch-up burst.
    pub fn poll_heartbeat(&mut self, now: Duration) -> Result<Option<CanFrame>, Error> {
        self.clock(now)?;
        if !self.online {
            return Ok(None);
        }
        let value = if self.boot_pending {
            self.boot_pending = false;
            0
        } else if now - self.last_heartbeat >= self.config.heartbeat_period {
            match self.state {
                Heartbeat::Stopped => 4,
                Heartbeat::Operational => 5,
                Heartbeat::PreOperational => 127,
                Heartbeat::BootUp => 0,
            }
        } else {
            return Ok(None);
        };
        self.last_heartbeat = now;
        frame(0x700 + u16::from(self.config.node.get()), &[value]).map(Some)
    }

    fn nmt(&mut self, command: NmtCommand) {
        match command {
            NmtCommand::Start => self.state = Heartbeat::Operational,
            NmtCommand::Stop => {
                self.state = Heartbeat::Stopped;
                self.clear_transfer();
            }
            NmtCommand::EnterPreOperational => self.state = Heartbeat::PreOperational,
            NmtCommand::ResetNode | NmtCommand::ResetCommunication => {
                self.clear_transfer();
                self.state = Heartbeat::PreOperational;
                self.boot_pending = true;
                for entry in &mut self.entries {
                    if command == NmtCommand::ResetNode
                        || (0x1000..=0x1fff).contains(&entry.object.index)
                    {
                        entry.reset();
                    }
                }
            }
        }
    }

    fn reply(&self, bytes: &[u8; 8]) -> Result<Option<CanFrame>, Error> {
        frame(0x580 + u16::from(self.config.node.get()), bytes).map(Some)
    }

    fn abort(&mut self, object: Object, code: u32) -> Result<Option<CanFrame>, Error> {
        self.clear_transfer();
        let mut bytes = addressed(0x80, object);
        bytes[4..].copy_from_slice(&code.to_le_bytes());
        self.reply(&bytes)
    }

    fn upload_init(&mut self, object: Object, now: Duration) -> Result<Option<CanFrame>, Error> {
        let index = match self.find(object) {
            Ok(index) => index,
            Err(code) => return self.abort(object, code),
        };
        let entry = &self.entries[index];
        if entry.access == Access::WriteOnly {
            return self.abort(object, READ_DENIED);
        }
        let len = entry.value.len();
        if (1..=4).contains(&len) {
            let mut bytes = addressed(0x43 | ((4 - len) as u8) << 2, object);
            bytes[4..4 + len].copy_from_slice(&entry.value);
            self.reply(&bytes)
        } else {
            let mut bytes = addressed(0x41, object);
            bytes[4..].copy_from_slice(&(len as u32).to_le_bytes());
            self.transfer = Some(Transfer::Upload {
                entry: index,
                offset: 0,
                toggle: false,
                last: now,
            });
            self.reply(&bytes)
        }
    }

    fn download_init(
        &mut self,
        object: Object,
        mode: Mode,
        now: Duration,
    ) -> Result<Option<CanFrame>, Error> {
        let index = match self.find(object) {
            Ok(index) => index,
            Err(code) => return self.abort(object, code),
        };
        let entry = &self.entries[index];
        if entry.access == Access::ReadOnly {
            return self.abort(object, WRITE_DENIED);
        }
        match mode {
            Mode::Expedited { bytes, size } => {
                let len = match size {
                    Some(size) => usize::from(size),
                    None if entry.length == Length::Fixed && (1..=4).contains(&entry.capacity) => {
                        entry.capacity
                    }
                    None => return self.abort(object, SIZE),
                };
                if let Some(code) = entry.size_error(len) {
                    return self.abort(object, code);
                }
                let entry = &mut self.entries[index];
                entry.value.clear();
                entry.value.extend_from_slice(&bytes[..len]);
            }
            Mode::Segmented(expected) => {
                let expected = expected.map(|value| value as usize);
                if let Some(size) = expected {
                    if let Some(code) = entry.size_error(size) {
                        return self.abort(object, code);
                    }
                }
                self.staging.clear();
                self.transfer = Some(Transfer::Download {
                    entry: index,
                    expected,
                    toggle: false,
                    last: now,
                });
            }
        }
        self.reply(&addressed(0x60, object))
    }

    fn process(&mut self, message: Message, now: Duration) -> Result<Option<CanFrame>, Error> {
        let addressed_object = match message {
            Message::UploadRequest(object)
            | Message::DownloadRequest(object, _)
            | Message::Abort(object, _) => Some(object),
            _ => None,
        };
        if let Message::Abort(object, _) = message {
            if self
                .transfer
                .is_some_and(|transfer| self.entries[transfer.entry()].object == object)
                || self.expired == Some(object)
            {
                self.clear_transfer();
            }
            return Ok(None);
        }
        let Some(transfer) = self.transfer else {
            if let Some(object) = self.expired.take() {
                if addressed_object.is_none() {
                    return self.abort(object, TIMEOUT);
                }
            }
            return match message {
                Message::UploadRequest(object) => self.upload_init(object, now),
                Message::DownloadRequest(object, mode) => self.download_init(object, mode, now),
                _ => self.abort(
                    Object {
                        index: 0,
                        subindex: 0,
                    },
                    COMMAND,
                ),
            };
        };
        let object = self.entries[transfer.entry()].object;
        match (transfer, message) {
            (
                Transfer::Upload {
                    entry,
                    offset,
                    toggle,
                    ..
                },
                Message::UploadSegmentRequest(actual),
            ) => {
                if actual != toggle {
                    return self.abort(object, TOGGLE);
                }
                let remaining = &self.entries[entry].value[offset..];
                let count = remaining.len().min(7);
                let last = remaining.len() <= 7;
                let mut bytes = [0; 8];
                bytes[0] = (u8::from(toggle) << 4) | (((7 - count) as u8) << 1) | u8::from(last);
                bytes[1..1 + count].copy_from_slice(&remaining[..count]);
                self.transfer = if last {
                    None
                } else {
                    Some(Transfer::Upload {
                        entry,
                        offset: offset + count,
                        toggle: !toggle,
                        last: now,
                    })
                };
                self.reply(&bytes)
            }
            (
                Transfer::Download {
                    entry,
                    expected,
                    toggle,
                    ..
                },
                Message::Segment {
                    toggle: actual,
                    last,
                    bytes,
                    size,
                },
            ) => {
                if actual != toggle {
                    return self.abort(object, TOGGLE);
                }
                if size == 0 && !last {
                    return self.abort(object, SIZE);
                }
                let size = usize::from(size);
                if size > self.config.max_transfer - self.staging.len() {
                    return self.abort(object, MEMORY);
                }
                let len = self.staging.len() + size;
                if !self.entries[entry].accepts_prefix(len)
                    || expected.is_some_and(|expected| len > expected)
                {
                    return self.abort(object, SIZE_HIGH);
                }
                if last {
                    if expected.is_some_and(|expected| expected != len) {
                        return self.abort(object, SIZE_LOW);
                    }
                    if let Some(code) = self.entries[entry].size_error(len) {
                        return self.abort(object, code);
                    }
                }
                self.staging.extend_from_slice(&bytes[..size]);
                if last {
                    let stored = &mut self.entries[entry];
                    stored.value.clear();
                    stored.value.extend_from_slice(&self.staging);
                    self.clear_transfer();
                } else {
                    self.transfer = Some(Transfer::Download {
                        entry,
                        expected,
                        toggle: !toggle,
                        last: now,
                    });
                }
                let mut ack = [0; 8];
                ack[0] = 0x20 | (u8::from(toggle) << 4);
                self.reply(&ack)
            }
            _ => self.abort(object, COMMAND),
        }
    }

    /// Delivers one CAN frame at a caller-selected time.
    ///
    /// Unrelated traffic, disconnected nodes and SDO traffic in stopped
    /// state produce no response. NMT commands update local state but never
    /// return an acknowledgement. Malformed SDO frames produce an abort.
    pub fn receive(
        &mut self,
        incoming: &CanFrame,
        now: Duration,
    ) -> Result<Option<CanFrame>, Error> {
        self.clock(now)?;
        if !self.online {
            return Ok(None);
        }
        if let Ok(Some(crate::canopen::Message::Nmt(target, command))) =
            crate::canopen::decode(incoming)
        {
            if target == NmtTarget::All || target == NmtTarget::Node(self.config.node) {
                self.nmt(command);
            }
            return Ok(None);
        }
        if self.state == Heartbeat::Stopped
            || self.boot_pending
            || super::endpoint(incoming) != Some((self.config.node, Side::Client))
        {
            return Ok(None);
        }
        let block_init = self.transfer.is_none()
            && incoming
                .data()
                .first()
                .is_some_and(|command| matches!(command, 0xc0 | 0xc2 | 0xc4 | 0xc6 | 0xa0 | 0xa4));
        if self
            .block
            .as_ref()
            .is_some_and(|block| block.active() || block_init)
        {
            let mut block = self.block.take().ok_or(Error::InvalidConfig)?;
            let result = block.receive(self, incoming, now);
            self.block = Some(block);
            return result;
        }
        match decode(incoming) {
            Ok(Some(frame)) => self.process(frame.message, now),
            Ok(None) => Ok(None),
            Err(_) => {
                let object = self
                    .transfer
                    .map(|transfer| self.entries[transfer.entry()].object)
                    .unwrap_or(Object {
                        index: 0,
                        subindex: 0,
                    });
                self.abort(object, COMMAND)
            }
        }
    }
}
