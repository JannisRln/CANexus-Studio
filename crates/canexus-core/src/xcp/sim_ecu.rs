//! Simulated XCP slave with owned, live memory and dynamic DAQ.
//!
//! Unlike [`super::virtual_ecu`], which answers from immutable fixture slices,
//! this simulator owns its memory so a host model can change measurement
//! values over time, and it implements the dynamic DAQ profile used by
//! [`super::dynamic_daq`]: FREE_DAQ, ALLOC_DAQ/ODT/ODT_ENTRY, SET_DAQ_PTR,
//! WRITE_DAQ, SET/GET_DAQ_LIST_MODE and START_STOP_DAQ_LIST, for up to
//! [`MAX_LISTS`] lists on up to [`MAX_EVENTS`] cyclic event channels. Event
//! channel `n` fires at every multiple of its period on the ECU clock, so
//! lists on the same channel sample together. Started lists sample their
//! entries from memory and produce DTOs with absolute PIDs (consecutive over
//! all lists) and an optional 32-bit microsecond timestamp of the ECU clock.
//!
//! The simulator is a deterministic bench fixture. It never reads host memory,
//! never models seed/key, STIM, programming or block mode, and has no
//! physical transport: the caller routes logical packets over a transport.

use super::ByteOrder;

/// Resource flags offered in the CONNECT response.
const CAL_PAG: u8 = 0x01;
const DAQ: u8 = 0x04;
/// GET_STATUS session flag of a running DAQ list.
const DAQ_RUNNING: u8 = 0x40;
const ERR_CMD_UNKNOWN: u8 = 0x20;
const ERR_CMD_SYNTAX: u8 = 0x21;
const ERR_OUT_OF_RANGE: u8 = 0x22;
const ERR_ACCESS_DENIED: u8 = 0x24;
const ERR_SEQUENCE: u8 = 0x29;
const ERR_MEMORY_OVERFLOW: u8 = 0x30;
/// Bounded memory and DAQ resources of one simulated ECU.
const MAX_REGION_BYTES: usize = 1 << 20;
const MAX_REGIONS: usize = 16;
const MAX_ODT_ENTRIES: usize = 63;
const MAX_ENTRY_SIZE: u8 = 8;
const MAX_IDENTITY: usize = 128;
/// Most dynamic DAQ lists one ALLOC_DAQ may request.
pub const MAX_LISTS: usize = 8;
/// Most cyclic event channels of one simulated ECU.
pub const MAX_EVENTS: usize = 8;

/// One owned, byte-addressed memory region.
#[derive(Clone, Debug)]
pub struct SimRegion {
    pub extension: u8,
    pub base: u32,
    pub data: Vec<u8>,
    /// Whether SET_MTA/DOWNLOAD may change this region.
    pub writable: bool,
}

/// Static profile of the simulated ECU. CAN transports need `max_cto` and
/// `max_dto` of 8.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SimConfig {
    pub byte_order: ByteOrder,
    pub max_cto: u8,
    pub max_dto: u8,
    /// Periods of the DAQ event channels 0, 1, … in milliseconds (1–255);
    /// between one and [`MAX_EVENTS`] channels.
    pub event_periods_ms: &'static [u8],
    /// ODTs that fit into the DAQ memory; at most the 252 that absolute
    /// identification can name.
    pub max_odts: u8,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            byte_order: ByteOrder::LittleEndian,
            max_cto: 8,
            max_dto: 8,
            event_periods_ms: &[10],
            max_odts: super::dynamic_daq::MAX_PACKETS as u8,
        }
    }
}

/// Invalid simulator setup, rejected before any connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SimError {
    InvalidPacketLimits,
    InvalidEventPeriod,
    TooManyRegions,
    InvalidRegion { index: usize },
    OverlappingRegion { index: usize },
    InvalidIdentity,
}

#[derive(Clone, Copy, Debug, Default)]
struct Entry {
    size: u8,
    extension: u8,
    address: u32,
}

#[derive(Clone, Debug, Default)]
struct List {
    odts: Vec<Vec<Option<Entry>>>,
    timestamp: bool,
    event: u16,
    prescaler: u8,
    mode_set: bool,
    running: bool,
    /// Event cycles counted since start, used for the prescaler.
    cycles: u64,
    /// ECU time of the next event of this list's channel while running.
    next_us: u64,
}

/// A simulated XCP slave with owned memory and dynamic DAQ lists.
#[derive(Debug)]
pub struct SimEcu {
    config: SimConfig,
    regions: Vec<SimRegion>,
    identity: Option<(u8, Vec<u8>)>,
    connected: bool,
    upload: Option<Upload>,
    mta: Option<(u8, u32)>,
    /// Allocated lists; `None` before ALLOC_DAQ.
    lists: Option<Vec<List>>,
    /// List, ODT and entry of the next WRITE_DAQ.
    pointer: Option<(usize, usize, usize)>,
}

#[derive(Clone, Copy, Debug)]
enum Upload {
    Identity(usize),
    Memory,
}

impl SimEcu {
    /// Validates packet limits, the event period and region bounds.
    ///
    /// # Errors
    ///
    /// A [`SimError`] for unusable limits or empty, oversized or overlapping
    /// regions.
    pub fn new(config: SimConfig, mut regions: Vec<SimRegion>) -> Result<Self, SimError> {
        if config.max_cto < 8 || config.max_dto < 8 {
            return Err(SimError::InvalidPacketLimits);
        }
        if config.event_periods_ms.is_empty()
            || config.event_periods_ms.len() > MAX_EVENTS
            || config.event_periods_ms.contains(&0)
        {
            return Err(SimError::InvalidEventPeriod);
        }
        if regions.len() > MAX_REGIONS {
            return Err(SimError::TooManyRegions);
        }
        regions.sort_by_key(|region| (region.extension, region.base));
        let mut previous: Option<(u8, u64)> = None;
        for (index, region) in regions.iter().enumerate() {
            let end = u64::from(region.base) + region.data.len() as u64;
            if region.data.is_empty()
                || region.data.len() > MAX_REGION_BYTES
                || end > u64::from(u32::MAX) + 1
            {
                return Err(SimError::InvalidRegion { index });
            }
            if previous.is_some_and(|(extension, previous_end)| {
                extension == region.extension && u64::from(region.base) < previous_end
            }) {
                return Err(SimError::OverlappingRegion { index });
            }
            previous = Some((region.extension, end));
        }
        Ok(Self {
            config,
            regions,
            identity: None,
            connected: false,
            upload: None,
            mta: None,
            lists: None,
            pointer: None,
        })
    }

    /// Answers GET_ID of the vendor-specific `kind` (128–255) with `bytes`,
    /// for example the ELF GNU build ID as ASCII hexadecimal text.
    ///
    /// # Errors
    ///
    /// [`SimError::InvalidIdentity`] for a reserved kind or an empty or
    /// oversized identity.
    pub fn with_identity(mut self, kind: u8, bytes: &[u8]) -> Result<Self, SimError> {
        if kind < 128 || bytes.is_empty() || bytes.len() > MAX_IDENTITY {
            return Err(SimError::InvalidIdentity);
        }
        self.identity = Some((kind, bytes.to_vec()));
        Ok(self)
    }

    /// Whether a CONNECT was accepted and no DISCONNECT followed.
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        self.connected
    }

    /// Whether any dynamic list is started.
    #[must_use]
    pub fn daq_running(&self) -> bool {
        self.running().next().is_some()
    }

    fn running(&self) -> impl Iterator<Item = &List> {
        self.lists.iter().flatten().filter(|list| list.running)
    }

    fn period_us(&self, event: u16) -> u64 {
        u64::from(self.config.event_periods_ms[usize::from(event)]) * 1000
    }

    /// Reads simulated memory, for tests and host models.
    #[must_use]
    pub fn read(&self, extension: u8, address: u32, len: usize) -> Option<&[u8]> {
        let (index, offset) = self.span(extension, address, len)?;
        Some(&self.regions[index].data[offset..offset + len])
    }

    /// Writes simulated memory from the host model; independent of the
    /// region's XCP write permission. Returns `false` outside all regions.
    pub fn write(&mut self, extension: u8, address: u32, bytes: &[u8]) -> bool {
        let Some((index, offset)) = self.span(extension, address, bytes.len()) else {
            return false;
        };
        self.regions[index].data[offset..offset + bytes.len()].copy_from_slice(bytes);
        true
    }

    /// Resets the connection and stops DAQ; memory and allocation persist
    /// like on a real ECU until FREE_DAQ.
    pub fn reset(&mut self) {
        self.connected = false;
        self.upload = None;
        self.mta = None;
        self.pointer = None;
        for list in self.lists.iter_mut().flatten() {
            list.running = false;
        }
    }

    /// Processes one exact logical CTO received at simulated time `now_us`.
    ///
    /// No response is produced while disconnected except to CONNECT.
    pub fn process(&mut self, request: &[u8], now_us: u64) -> Option<Vec<u8>> {
        let &pid = request.first()?;
        if !self.connected && pid != 0xff {
            return None;
        }
        if pid != 0xf5 {
            self.upload = match (pid, self.upload) {
                // DOWNLOAD and UPLOAD after SET_MTA keep the memory cursor.
                (0xf0, Some(Upload::Memory)) => Some(Upload::Memory),
                _ => None,
            };
        }
        if request.len() > usize::from(self.config.max_cto) {
            return Some(vec![0xfe, ERR_CMD_SYNTAX]);
        }
        let length = |n: usize| request.len() >= n;
        let response = match pid {
            0xff if length(2) => {
                self.connected = true;
                self.connect_response()
            }
            0xfe => {
                self.reset();
                vec![0xff]
            }
            0xfd => {
                let session = if self.daq_running() { DAQ_RUNNING } else { 0 };
                vec![0xff, session, 0, 0, 0, 0]
            }
            0xfa if length(2) => self.get_id(request[1]),
            0xf5 if length(2) => self.upload(request[1]),
            0xf4 if length(8) => self.short_upload(request),
            0xf6 if length(8) => self.set_mta(request),
            0xf0 if length(2) => self.download(request),
            0xda => self.processor_info(),
            0xd9 => self.resolution_info(),
            0xd7 if length(4) => self.event_info(self.word(request, 2)),
            0xd6 => {
                self.lists = None;
                self.pointer = None;
                vec![0xff]
            }
            0xd5 if length(4) => self.alloc_daq(self.word(request, 2)),
            0xd4 if length(5) => self.alloc_odt(self.word(request, 2), request[4]),
            0xd3 if length(6) => self.alloc_entries(self.word(request, 2), request[4], request[5]),
            0xe2 if length(6) => self.set_pointer(self.word(request, 2), request[4], request[5]),
            0xe1 if length(8) => self.write_daq(request),
            0xe0 if length(8) => self.set_mode(request),
            0xdf if length(4) => self.list_mode(self.word(request, 2)),
            0xde if length(4) => self.start_stop(request[1], self.word(request, 2), now_us),
            0xff | 0xfa | 0xf5 | 0xf4 | 0xf6 | 0xf0 | 0xd7 | 0xd5 | 0xd4 | 0xd3 | 0xe2 | 0xe1
            | 0xe0 | 0xdf | 0xde => vec![0xfe, ERR_CMD_SYNTAX],
            _ => vec![0xfe, ERR_CMD_UNKNOWN],
        };
        Some(response)
    }

    /// Time of the next DAQ event while a list runs.
    #[must_use]
    pub fn next_event(&self) -> Option<u64> {
        self.running().map(|list| list.next_us).min()
    }

    /// Produces the DTOs of every event period that elapsed up to `now_us`,
    /// sampling memory at call time, in time order and by list number for
    /// equal times. At most `max_events` periods per list are emitted per
    /// call; older missed periods are skipped, as an ECU drops events it
    /// could not serve.
    pub fn tick(&mut self, now_us: u64, max_events: usize, mut emit: impl FnMut(&[u8])) {
        let Some(lists) = self.lists.as_ref() else {
            return;
        };
        let mut due = Vec::new();
        for (index, list) in lists.iter().enumerate() {
            if !list.running || now_us < list.next_us {
                continue;
            }
            let period = self.period_us(list.event);
            let missed = (now_us - list.next_us) / period;
            let emitted = (missed + 1).min(max_events as u64);
            let first = list.next_us + (missed + 1 - emitted) * period;
            due.extend((0..emitted).map(|n| (first + n * period, index)));
        }
        due.sort_unstable();
        let mut dto = [0_u8; 255];
        for (at, index) in due {
            let period = self.period_us(self.lists.as_ref().expect("lists")[index].event);
            let list = &mut self.lists.as_mut().expect("lists")[index];
            list.next_us = at + period;
            list.cycles += 1;
            if !list.cycles.is_multiple_of(u64::from(list.prescaler.max(1))) {
                continue;
            }
            let lists = self.lists.as_ref().expect("lists");
            let first_pid: usize = lists[..index].iter().map(|list| list.odts.len()).sum();
            let list = &lists[index];
            for (odt, entries) in list.odts.iter().enumerate() {
                dto[0] = (first_pid + odt) as u8;
                let mut used = 1;
                if odt == 0 && list.timestamp {
                    let timestamp = at as u32;
                    let bytes = match self.config.byte_order {
                        ByteOrder::LittleEndian => timestamp.to_le_bytes(),
                        ByteOrder::BigEndian => timestamp.to_be_bytes(),
                    };
                    dto[1..5].copy_from_slice(&bytes);
                    used = 5;
                }
                for entry in entries.iter().flatten() {
                    let size = usize::from(entry.size);
                    let value =
                        self.read(entry.extension, entry.address, size)
                            .map_or([0; 8], |bytes| {
                                let mut value = [0; 8];
                                value[..size].copy_from_slice(bytes);
                                value
                            });
                    dto[used..used + size].copy_from_slice(&value[..size]);
                    used += size;
                }
                emit(&dto[..used]);
            }
        }
    }

    fn span(&self, extension: u8, address: u32, len: usize) -> Option<(usize, usize)> {
        let index = self
            .regions
            .partition_point(|region| (region.extension, region.base) <= (extension, address))
            .checked_sub(1)?;
        let region = &self.regions[index];
        let offset = usize::try_from(address.checked_sub(region.base)?).ok()?;
        (region.extension == extension && offset.checked_add(len)? <= region.data.len())
            .then_some((index, offset))
    }

    fn word(&self, request: &[u8], at: usize) -> u16 {
        let bytes = [request[at], request[at + 1]];
        match self.config.byte_order {
            ByteOrder::LittleEndian => u16::from_le_bytes(bytes),
            ByteOrder::BigEndian => u16::from_be_bytes(bytes),
        }
    }

    fn put_word(&self, value: u16) -> [u8; 2] {
        match self.config.byte_order {
            ByteOrder::LittleEndian => value.to_le_bytes(),
            ByteOrder::BigEndian => value.to_be_bytes(),
        }
    }

    fn address(&self, request: &[u8]) -> u32 {
        let bytes = [request[4], request[5], request[6], request[7]];
        match self.config.byte_order {
            ByteOrder::LittleEndian => u32::from_le_bytes(bytes),
            ByteOrder::BigEndian => u32::from_be_bytes(bytes),
        }
    }

    fn connect_response(&self) -> Vec<u8> {
        let order = u8::from(self.config.byte_order == ByteOrder::BigEndian);
        let dto = self.put_word(u16::from(self.config.max_dto));
        vec![
            0xff,
            CAL_PAG | DAQ,
            order,
            self.config.max_cto,
            dto[0],
            dto[1],
            1,
            1,
        ]
    }

    fn get_id(&mut self, kind: u8) -> Vec<u8> {
        let Some((configured, bytes)) = &self.identity else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        if kind != *configured {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        let length = bytes.len() as u32;
        let length = match self.config.byte_order {
            ByteOrder::LittleEndian => length.to_le_bytes(),
            ByteOrder::BigEndian => length.to_be_bytes(),
        };
        let inline = bytes.len() + 8 <= usize::from(self.config.max_cto);
        let mut packet = vec![
            0xff,
            u8::from(inline),
            0,
            0,
            length[0],
            length[1],
            length[2],
            length[3],
        ];
        if inline {
            packet.extend_from_slice(bytes);
        } else {
            self.upload = Some(Upload::Identity(0));
        }
        packet
    }

    fn upload(&mut self, count: u8) -> Vec<u8> {
        let count = usize::from(count);
        if count == 0 || count + 1 > usize::from(self.config.max_cto) {
            self.upload = None;
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        match self.upload.take() {
            Some(Upload::Identity(offset)) => {
                let Some((_, bytes)) = &self.identity else {
                    return vec![0xfe, ERR_ACCESS_DENIED];
                };
                let Some(data) = bytes.get(offset..offset + count) else {
                    return vec![0xfe, ERR_OUT_OF_RANGE];
                };
                let mut packet = vec![0xff];
                packet.extend_from_slice(data);
                if offset + count < bytes.len() {
                    self.upload = Some(Upload::Identity(offset + count));
                }
                packet
            }
            Some(Upload::Memory) => {
                let Some((extension, address)) = self.mta else {
                    return vec![0xfe, ERR_SEQUENCE];
                };
                let Some(data) = self.read(extension, address, count) else {
                    return vec![0xfe, ERR_OUT_OF_RANGE];
                };
                let mut packet = vec![0xff];
                packet.extend_from_slice(data);
                self.mta = Some((extension, address.wrapping_add(count as u32)));
                self.upload = Some(Upload::Memory);
                packet
            }
            None => vec![0xfe, ERR_SEQUENCE],
        }
    }

    fn short_upload(&self, request: &[u8]) -> Vec<u8> {
        let count = usize::from(request[1]);
        if count == 0 || count + 1 > usize::from(self.config.max_cto) {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        let Some(data) = self.read(request[3], self.address(request), count) else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        let mut packet = vec![0xff];
        packet.extend_from_slice(data);
        packet
    }

    fn set_mta(&mut self, request: &[u8]) -> Vec<u8> {
        let (extension, address) = (request[3], self.address(request));
        if self.span(extension, address, 1).is_none() {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        self.mta = Some((extension, address));
        self.upload = Some(Upload::Memory);
        vec![0xff]
    }

    fn download(&mut self, request: &[u8]) -> Vec<u8> {
        let count = usize::from(request[1]);
        let Some((extension, address)) = self.mta else {
            return vec![0xfe, ERR_SEQUENCE];
        };
        if count == 0 || request.len() != 2 + count {
            return vec![0xfe, ERR_CMD_SYNTAX];
        }
        let Some((index, offset)) = self.span(extension, address, count) else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        if !self.regions[index].writable {
            return vec![0xfe, ERR_ACCESS_DENIED];
        }
        self.regions[index].data[offset..offset + count].copy_from_slice(&request[2..]);
        self.mta = Some((extension, address.wrapping_add(count as u32)));
        self.upload = Some(Upload::Memory);
        vec![0xff]
    }

    fn processor_info(&self) -> Vec<u8> {
        // Dynamic configuration, prescaler and timestamps supported, no
        // resume, STIM, PID_OFF or overload indication. MIN_DAQ 0.
        let max_daq = self.put_word(MAX_LISTS as u16);
        let max_event = self.put_word(self.config.event_periods_ms.len() as u16);
        vec![
            0xff,
            0x13,
            max_daq[0],
            max_daq[1],
            max_event[0],
            max_event[1],
            0,
            0,
        ]
    }

    fn resolution_info(&self) -> Vec<u8> {
        // Byte granularity, 4-byte timestamp in 1 µs ticks (unit code 3).
        let ticks = self.put_word(1);
        vec![0xff, 1, MAX_ENTRY_SIZE, 1, 0, 0x34, ticks[0], ticks[1]]
    }

    fn event_info(&self, event: u16) -> Vec<u8> {
        let Some(&period) = self.config.event_periods_ms.get(usize::from(event)) else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        // DAQ direction, up to MAX_LISTS lists, unnamed, cycle in 1 ms
        // units (code 6).
        vec![0xff, 0x04, MAX_LISTS as u8, 0, period, 6, 0]
    }

    fn alloc_daq(&mut self, count: u16) -> Vec<u8> {
        if self.lists.is_some() {
            return vec![0xfe, ERR_SEQUENCE];
        }
        if count == 0 || usize::from(count) > MAX_LISTS {
            return vec![0xfe, ERR_MEMORY_OVERFLOW];
        }
        self.lists = Some(vec![List::default(); usize::from(count)]);
        vec![0xff]
    }

    /// The allocated list `list`, if any.
    fn list_mut(&mut self, list: u16) -> Option<&mut List> {
        self.lists.as_mut()?.get_mut(usize::from(list))
    }

    fn alloc_odt(&mut self, list: u16, count: u8) -> Vec<u8> {
        let max_odts = usize::from(self.config.max_odts);
        let Some(lists) = self.lists.as_mut() else {
            return vec![0xfe, ERR_SEQUENCE];
        };
        let index = usize::from(list);
        if index >= lists.len() {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        // ODTs follow list order and are allocated once per list.
        if !lists[index].odts.is_empty() || lists[..index].iter().any(|l| l.odts.is_empty()) {
            return vec![0xfe, ERR_SEQUENCE];
        }
        let total: usize = lists.iter().map(|list| list.odts.len()).sum();
        if count == 0 || total + usize::from(count) > max_odts {
            return vec![0xfe, ERR_MEMORY_OVERFLOW];
        }
        lists[index].odts = vec![Vec::new(); usize::from(count)];
        vec![0xff]
    }

    fn alloc_entries(&mut self, list: u16, odt: u8, count: u8) -> Vec<u8> {
        if self.lists.is_none() {
            return vec![0xfe, ERR_SEQUENCE];
        }
        let Some(entries) = self
            .list_mut(list)
            .and_then(|daq| daq.odts.get_mut(usize::from(odt)))
        else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        if !entries.is_empty() {
            return vec![0xfe, ERR_SEQUENCE];
        }
        if count == 0 || usize::from(count) > MAX_ODT_ENTRIES {
            return vec![0xfe, ERR_MEMORY_OVERFLOW];
        }
        *entries = vec![None; usize::from(count)];
        vec![0xff]
    }

    fn set_pointer(&mut self, list: u16, odt: u8, entry: u8) -> Vec<u8> {
        let valid = self.list_mut(list).is_some_and(|daq| {
            !daq.running
                && daq
                    .odts
                    .get(usize::from(odt))
                    .is_some_and(|entries| usize::from(entry) < entries.len())
        });
        if !valid {
            self.pointer = None;
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        self.pointer = Some((usize::from(list), usize::from(odt), usize::from(entry)));
        vec![0xff]
    }

    fn write_daq(&mut self, request: &[u8]) -> Vec<u8> {
        let size = request[2];
        let extension = request[3];
        let address = self.address(request);
        if request[1] != 0xff || size == 0 || size > MAX_ENTRY_SIZE {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        if self.span(extension, address, usize::from(size)).is_none() {
            return vec![0xfe, ERR_ACCESS_DENIED];
        }
        let Some((list, odt, entry)) = self.pointer else {
            return vec![0xfe, ERR_SEQUENCE];
        };
        let max_dto = usize::from(self.config.max_dto);
        let Some(daq) = self.lists.as_mut().and_then(|lists| lists.get_mut(list)) else {
            return vec![0xfe, ERR_SEQUENCE];
        };
        let entries = &mut daq.odts[odt];
        entries[entry] = Some(Entry {
            size,
            extension,
            address,
        });
        // The ODT must still fit one DTO including the PID; SET_DAQ_LIST_MODE
        // checks the timestamp of ODT 0.
        let used: usize = entries.iter().flatten().map(|e| usize::from(e.size)).sum();
        if 1 + used > max_dto {
            entries[entry] = None;
            return vec![0xfe, ERR_MEMORY_OVERFLOW];
        }
        self.pointer = (entry + 1 < entries.len()).then_some((list, odt, entry + 1));
        vec![0xff]
    }

    fn set_mode(&mut self, request: &[u8]) -> Vec<u8> {
        let mode = request[1];
        let list = self.word(request, 2);
        let event = self.word(request, 4);
        let prescaler = request[6];
        let events = self.config.event_periods_ms.len();
        let max_dto = usize::from(self.config.max_dto);
        let Some(daq) = self.list_mut(list) else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        if daq.running {
            return vec![0xfe, ERR_SEQUENCE];
        }
        // Only DAQ direction, optional timestamp, PID on.
        if usize::from(event) >= events || prescaler == 0 || mode & !0x10 != 0 {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        let timestamp = mode & 0x10 != 0;
        let first: usize = daq
            .odts
            .first()
            .map_or(0, |e| e.iter().flatten().map(|e| usize::from(e.size)).sum());
        if timestamp && 1 + 4 + first > max_dto {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        }
        daq.timestamp = timestamp;
        daq.event = event;
        daq.prescaler = prescaler;
        daq.mode_set = true;
        vec![0xff]
    }

    fn list_mode(&self, list: u16) -> Vec<u8> {
        let Some(daq) = self
            .lists
            .as_ref()
            .and_then(|lists| lists.get(usize::from(list)))
        else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        let flags = if daq.timestamp { 0x10 } else { 0 } | if daq.running { 0x40 } else { 0 };
        let event = self.put_word(daq.event);
        vec![0xff, flags, 0, 0, event[0], event[1], daq.prescaler, 0]
    }

    fn start_stop(&mut self, mode: u8, list: u16, now_us: u64) -> Vec<u8> {
        let Some(lists) = self.lists.as_ref() else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        let index = usize::from(list);
        let Some(daq) = lists.get(index) else {
            return vec![0xfe, ERR_OUT_OF_RANGE];
        };
        let first_pid: usize = lists[..index].iter().map(|list| list.odts.len()).sum();
        let period = self.period_us(daq.event);
        let daq = &mut self.lists.as_mut().expect("lists")[index];
        match mode {
            0 => {
                daq.running = false;
                vec![0xff, first_pid as u8]
            }
            1 => {
                let complete = daq.mode_set
                    && !daq.odts.is_empty()
                    && daq
                        .odts
                        .iter()
                        .all(|entries| !entries.is_empty() && entries.iter().all(Option::is_some));
                if !complete {
                    return vec![0xfe, ERR_SEQUENCE];
                }
                daq.running = true;
                daq.cycles = 0;
                // The channel fires at every multiple of its period.
                daq.next_us = (now_us / period + 1) * period;
                vec![0xff, first_pid as u8]
            }
            _ => vec![0xfe, ERR_OUT_OF_RANGE],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ecu() -> SimEcu {
        SimEcu::new(
            SimConfig::default(),
            vec![SimRegion {
                extension: 0,
                base: 0x2000_0000,
                data: vec![0; 32],
                writable: true,
            }],
        )
        .unwrap()
        .with_identity(0x80, b"0123456789abcdef")
        .unwrap()
    }

    fn ok(ecu: &mut SimEcu, request: &[u8]) -> Vec<u8> {
        let response = ecu.process(request, 0).expect("response");
        assert_eq!(response[0], 0xff, "{request:02x?} -> {response:02x?}");
        response
    }

    #[test]
    fn rejects_invalid_setup() {
        let region = |base, len| SimRegion {
            extension: 0,
            base,
            data: vec![0; len],
            writable: false,
        };
        let config = SimConfig::default();
        assert_eq!(
            SimEcu::new(config, vec![region(0, 0)]).unwrap_err(),
            SimError::InvalidRegion { index: 0 }
        );
        assert_eq!(
            SimEcu::new(config, vec![region(0, 8), region(4, 8)]).unwrap_err(),
            SimError::OverlappingRegion { index: 1 }
        );
        assert_eq!(
            SimEcu::new(
                SimConfig {
                    event_periods_ms: &[10, 0],
                    ..config
                },
                vec![]
            )
            .unwrap_err(),
            SimError::InvalidEventPeriod
        );
        assert!(ecu().with_identity(1, b"ab").is_err());
    }

    #[test]
    fn silent_until_connect_and_identity_upload() {
        let mut ecu = ecu();
        assert_eq!(ecu.process(&[0xfd], 0), None);
        let connect = ok(&mut ecu, &[0xff, 0]);
        assert_eq!(connect, [0xff, 0x05, 0, 8, 8, 0, 1, 1]);
        let id = ok(&mut ecu, &[0xfa, 0x80]);
        assert_eq!(id, [0xff, 0, 0, 0, 16, 0, 0, 0]);
        let mut collected = Vec::new();
        while collected.len() < 16 {
            let chunk = ok(&mut ecu, &[0xf5, 7.min(16 - collected.len() as u8)]);
            collected.extend_from_slice(&chunk[1..]);
        }
        assert_eq!(collected, b"0123456789abcdef");
        assert_eq!(ecu.process(&[0xf5, 1], 0).unwrap()[0], 0xfe);
    }

    #[test]
    fn short_upload_and_calibration_write() {
        let mut ecu = ecu();
        ok(&mut ecu, &[0xff, 0]);
        assert!(ecu.write(0, 0x2000_0004, &[1, 2, 3, 4]));
        let read = ok(&mut ecu, &[0xf4, 4, 0, 0, 0x04, 0, 0, 0x20]);
        assert_eq!(read, [0xff, 1, 2, 3, 4]);
        ok(&mut ecu, &[0xf6, 0, 0, 0, 0x08, 0, 0, 0x20]);
        ok(&mut ecu, &[0xf0, 2, 0xaa, 0xbb]);
        assert_eq!(ecu.read(0, 0x2000_0008, 2), Some(&[0xaa, 0xbb][..]));
        assert_eq!(
            ecu.process(&[0xf4, 4, 0, 0, 0x1e, 0, 0, 0x20], 0).unwrap(),
            [0xfe, ERR_OUT_OF_RANGE]
        );
    }

    fn configure(ecu: &mut SimEcu, timestamp: bool) {
        ok(ecu, &[0xff, 0]);
        ok(ecu, &[0xd6]);
        ok(ecu, &[0xd5, 0, 1, 0]);
        ok(ecu, &[0xd4, 0, 0, 0, 2]);
        ok(ecu, &[0xd3, 0, 0, 0, 0, 1]);
        ok(ecu, &[0xd3, 0, 0, 0, 1, 2]);
        ok(ecu, &[0xe2, 0, 0, 0, 0, 0]);
        ok(ecu, &[0xe1, 0xff, 2, 0, 0x00, 0, 0, 0x20]);
        ok(ecu, &[0xe2, 0, 0, 0, 1, 0]);
        ok(ecu, &[0xe1, 0xff, 4, 0, 0x04, 0, 0, 0x20]);
        ok(ecu, &[0xe2, 0, 0, 0, 1, 1]);
        ok(ecu, &[0xe1, 0xff, 1, 0, 0x08, 0, 0, 0x20]);
        ok(
            ecu,
            &[0xe0, if timestamp { 0x10 } else { 0 }, 0, 0, 0, 0, 2, 0],
        );
    }

    #[test]
    fn dynamic_list_samples_live_memory_with_prescaler_and_timestamp() {
        let mut ecu = ecu();
        configure(&mut ecu, true);
        assert_eq!(
            ok(&mut ecu, &[0xdf, 0, 0, 0]),
            [0xff, 0x10, 0, 0, 0, 0, 2, 0]
        );
        assert_eq!(ok(&mut ecu, &[0xfd])[1], 0);
        ecu.write(0, 0x2000_0000, &[0x34, 0x12]);
        ecu.write(0, 0x2000_0004, &[1, 2, 3, 4]);
        ecu.write(0, 0x2000_0008, &[9]);
        assert_eq!(ecu.process(&[0xde, 1, 0, 0], 1_000), Some(vec![0xff, 0]));
        assert_eq!(ok(&mut ecu, &[0xfd])[1], DAQ_RUNNING);
        let mut dtos = Vec::new();
        // Event at 11 ms is skipped by prescaler 2; 21 ms is sampled.
        ecu.tick(15_000, 8, |dto| dtos.push(dto.to_vec()));
        assert!(dtos.is_empty());
        ecu.tick(21_000, 8, |dto| dtos.push(dto.to_vec()));
        assert_eq!(
            dtos,
            [
                vec![0, 0x20, 0x4e, 0, 0, 0x34, 0x12],
                vec![1, 1, 2, 3, 4, 9]
            ]
        );
        // A late call emits at most max_events periods and skips the rest.
        dtos.clear();
        ecu.tick(1_000_000, 2, |dto| dtos.push(dto.to_vec()));
        assert_eq!(dtos.len(), 2);
        assert_eq!(ecu.next_event(), Some(1_010_000));
        assert_eq!(ok(&mut ecu, &[0xde, 0, 0, 0]), [0xff, 0]);
        dtos.clear();
        ecu.tick(2_000_000, 8, |dto| dtos.push(dto.to_vec()));
        assert!(dtos.is_empty());
    }

    #[test]
    fn lists_on_separate_events_use_consecutive_pids() {
        let mut ecu = SimEcu::new(
            SimConfig {
                event_periods_ms: &[1, 10],
                ..SimConfig::default()
            },
            vec![SimRegion {
                extension: 0,
                base: 0x2000_0000,
                data: vec![0; 32],
                writable: true,
            }],
        )
        .unwrap();
        ok(&mut ecu, &[0xff, 0]);
        assert_eq!(ok(&mut ecu, &[0xda])[2..6], [8, 0, 2, 0]);
        assert_eq!(ok(&mut ecu, &[0xd7, 0, 1, 0])[4], 10);
        ok(&mut ecu, &[0xd6]);
        ok(&mut ecu, &[0xd5, 0, 2, 0]);
        // ODTs follow list order.
        assert_eq!(
            ecu.process(&[0xd4, 0, 1, 0, 1], 0).unwrap(),
            [0xfe, ERR_SEQUENCE]
        );
        ok(&mut ecu, &[0xd4, 0, 0, 0, 1]);
        ok(&mut ecu, &[0xd4, 0, 1, 0, 1]);
        ok(&mut ecu, &[0xd3, 0, 0, 0, 0, 1]);
        ok(&mut ecu, &[0xd3, 0, 1, 0, 0, 1]);
        ok(&mut ecu, &[0xe2, 0, 0, 0, 0, 0]);
        ok(&mut ecu, &[0xe1, 0xff, 1, 0, 0x00, 0, 0, 0x20]);
        ok(&mut ecu, &[0xe2, 0, 1, 0, 0, 0]);
        ok(&mut ecu, &[0xe1, 0xff, 1, 0, 0x01, 0, 0, 0x20]);
        ok(&mut ecu, &[0xe0, 0, 0, 0, 0, 0, 1, 0]);
        ok(&mut ecu, &[0xe0, 0, 1, 0, 1, 0, 1, 0]);
        assert_eq!(
            ecu.process(&[0xe0, 0, 1, 0, 2, 0, 1, 0], 0).unwrap(),
            [0xfe, ERR_OUT_OF_RANGE]
        );
        ecu.write(0, 0x2000_0000, &[7, 9]);
        assert_eq!(ecu.process(&[0xde, 1, 0, 0], 500), Some(vec![0xff, 0]));
        assert_eq!(ecu.process(&[0xde, 1, 1, 0], 500), Some(vec![0xff, 1]));
        assert_eq!(ecu.next_event(), Some(1_000));
        let mut dtos = Vec::new();
        ecu.tick(10_000, 16, |dto| dtos.push(dto.to_vec()));
        // Ten 1 ms events of list 0 and one 10 ms event of list 1, which
        // follows list 0 at the shared 10 ms instant.
        assert_eq!(dtos.len(), 11);
        assert!(dtos[..10].iter().all(|dto| dto == &[0, 7]));
        assert_eq!(dtos[10], [1, 9]);
        assert_eq!(ok(&mut ecu, &[0xde, 0, 0, 0]), [0xff, 0]);
        assert!(ecu.daq_running());
        assert_eq!(ecu.next_event(), Some(20_000));
    }

    #[test]
    fn incomplete_or_oversized_configuration_is_refused() {
        let mut ecu = ecu();
        ok(&mut ecu, &[0xff, 0]);
        ok(&mut ecu, &[0xd6]);
        ok(&mut ecu, &[0xd5, 0, 1, 0]);
        ok(&mut ecu, &[0xd4, 0, 0, 0, 1]);
        ok(&mut ecu, &[0xd3, 0, 0, 0, 0, 2]);
        ok(&mut ecu, &[0xe0, 0, 0, 0, 0, 0, 1, 0]);
        // Entries were allocated but never written.
        assert_eq!(
            ecu.process(&[0xde, 1, 0, 0], 0).unwrap(),
            [0xfe, ERR_SEQUENCE]
        );
        ok(&mut ecu, &[0xe2, 0, 0, 0, 0, 0]);
        ok(&mut ecu, &[0xe1, 0xff, 4, 0, 0, 0, 0, 0x20]);
        // 1 + 4 + 4 > 8 bytes on CAN.
        assert_eq!(
            ecu.process(&[0xe1, 0xff, 4, 0, 4, 0, 0, 0x20], 0).unwrap(),
            [0xfe, ERR_MEMORY_OVERFLOW]
        );
        // Outside simulated memory.
        assert_eq!(
            ecu.process(&[0xe1, 0xff, 2, 0, 0, 0, 0, 0x30], 0).unwrap(),
            [0xfe, ERR_ACCESS_DENIED]
        );
        // Second ALLOC_DAQ without FREE_DAQ.
        assert_eq!(
            ecu.process(&[0xd5, 0, 1, 0], 0).unwrap(),
            [0xfe, ERR_SEQUENCE]
        );
        ok(&mut ecu, &[0xfe]);
        assert!(!ecu.is_connected());
    }
}
