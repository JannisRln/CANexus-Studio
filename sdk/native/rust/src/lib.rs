//! Safe plugin-local helpers for the experimental native ABI 1/2.
//!
//! This standalone crate has no host authority, OS device interface or
//! dependency on CANexus. Foreign entry points remain an unsafe boundary.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;

pub const ABI_COMMAND: u32 = 1;
pub const ABI_CAPTURE: u32 = 2;
pub const MAX_INSTANCES: usize = 16;
pub const HEADER_BYTES: usize = 120;
pub const RECORD_BYTES: usize = 60;
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;
pub const MAX_CHUNK_EVENTS: u32 = 256;

/// Plugin-local status conventions; nonzero values are opaque to the host.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Error {
    InvalidArgument = 1,
    BufferTooSmall = 2,
    InvalidHandle = 3,
    UnknownAction = 4,
    Limit = 5,
}

fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().expect("validated field"))
}

fn le64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("validated field"))
}

/// Copy a bounded response without modifying the destination on failure.
pub fn write_reply(reply: &[u8], destination: &mut [u8]) -> Result<u32, Error> {
    let len = u32::try_from(reply.len()).map_err(|_| Error::BufferTooSmall)?;
    let target = destination
        .get_mut(..reply.len())
        .ok_or(Error::BufferTooSmall)?;
    target.copy_from_slice(reply);
    Ok(len)
}

/// Owner-thread state store. Destroyed handles are never reused.
pub struct Instances<T> {
    entries: BTreeMap<u64, T>,
    next: Option<u64>,
}

impl<T> Default for Instances<T> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            next: Some(1),
        }
    }
}

impl<T> Instances<T> {
    /// Insert independent state and issue a nonzero, monotonic handle.
    pub fn create(&mut self, state: T) -> Result<u64, Error> {
        if self.entries.len() >= MAX_INSTANCES {
            return Err(Error::Limit);
        }
        let id = self.next.ok_or(Error::Limit)?;
        self.next = id.checked_add(1);
        self.entries.insert(id, state);
        Ok(id)
    }

    /// Access only a currently live instance.
    pub fn get_mut(&mut self, id: u64) -> Result<&mut T, Error> {
        self.entries.get_mut(&id).ok_or(Error::InvalidHandle)
    }

    /// Remove exactly one live instance.
    pub fn destroy(&mut self, id: u64) -> Result<T, Error> {
        self.entries.remove(&id).ok_or(Error::InvalidHandle)
    }
}

/// Transport discriminator, not a permission or a hardware handle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Transport {
    Can,
    Ethernet,
}

/// Immutable, fully framed callback chunk. It cannot outlive its input bytes.
#[derive(Clone, Copy, Debug)]
pub struct CaptureChunk<'a> {
    bytes: &'a [u8],
    transport: Transport,
    count: u32,
}

impl<'a> CaptureChunk<'a> {
    /// Validate framing, bounds, transport fields and all event lengths first.
    /// This does not revalidate every CAN protocol semantic.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, Error> {
        if !(HEADER_BYTES..=MAX_CHUNK_BYTES).contains(&bytes.len())
            || &bytes[..4] != b"CXB2"
            || bytes[5..8] != [0; 3]
            || le32(&bytes[44..]) != 0
        {
            return Err(Error::InvalidArgument);
        }
        let transport = match bytes[4] {
            1 => Transport::Can,
            2 => Transport::Ethernet,
            _ => return Err(Error::InvalidArgument),
        };
        let total = le32(&bytes[32..]);
        let offset = le32(&bytes[36..]);
        let count = le32(&bytes[40..]);
        if count == 0 || count > MAX_CHUNK_EVENTS || offset > total || count > total - offset {
            return Err(Error::InvalidArgument);
        }
        let mut tail = &bytes[HEADER_BYTES..];
        for _ in 0..count {
            let header = tail.get(..RECORD_BYTES).ok_or(Error::InvalidArgument)?;
            let length = le32(&header[48..]) as usize;
            if length > tail.len() - RECORD_BYTES
                || header[12] > 1
                || header[13] > 3
                || header[14] > 3
                || header[15] != 0
                || header[58..60] != [0; 2]
                || le64(&header[40..]) == 0
            {
                return Err(Error::InvalidArgument);
            }
            match transport {
                Transport::Can if length > 64 || header[56] > 31 || header[57] > 15 => {
                    return Err(Error::InvalidArgument);
                }
                Transport::Ethernet if header[52..58] != [0; 6] => {
                    return Err(Error::InvalidArgument);
                }
                _ => {}
            }
            tail = &tail[RECORD_BYTES + length..];
        }
        if !tail.is_empty() {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            bytes,
            transport,
            count,
        })
    }

    pub fn transport(&self) -> Transport {
        self.transport
    }

    pub fn generation(&self) -> u64 {
        le64(&self.bytes[8..])
    }

    pub fn subscription(&self) -> u64 {
        le64(&self.bytes[16..])
    }

    pub fn source(&self) -> u64 {
        le64(&self.bytes[24..])
    }

    pub fn total_events(&self) -> u32 {
        le32(&self.bytes[32..])
    }

    pub fn offset(&self) -> u32 {
        le32(&self.bytes[36..])
    }

    /// Counters in the same order as the documented CXB2 header.
    pub fn counters(&self) -> [u64; 9] {
        std::array::from_fn(|i| le64(&self.bytes[48 + i * 8..]))
    }

    /// Iterate over borrowed, validated records without copying payload bytes.
    pub fn events(&self) -> impl ExactSizeIterator<Item = Event<'a>> {
        let mut tail = &self.bytes[HEADER_BYTES..];
        let transport = self.transport;
        (0..self.count).map(move |_| {
            let length = le32(&tail[48..]) as usize;
            let (record, rest) = tail.split_at(RECORD_BYTES + length);
            tail = rest;
            Event { record, transport }
        })
    }
}

/// Frames of one `trace_view.rows` request.
pub const MAX_TRACE_ROWS: u32 = 64;

/// Split a `trace_view.rows` request into its view ID and CAN frames. The
/// chunk names no source, session or counters.
pub fn trace_rows(request: &[u8]) -> Result<(&str, CaptureChunk<'_>), Error> {
    let (length, rest) = request
        .split_first_chunk::<2>()
        .ok_or(Error::InvalidArgument)?;
    let (view, chunk) = rest
        .split_at_checked(usize::from(u16::from_le_bytes(*length)))
        .ok_or(Error::InvalidArgument)?;
    let view = std::str::from_utf8(view).map_err(|_| Error::InvalidArgument)?;
    let chunk = CaptureChunk::parse(chunk)?;
    if view.is_empty() || chunk.transport != Transport::Can || chunk.count > MAX_TRACE_ROWS {
        return Err(Error::InvalidArgument);
    }
    Ok((view, chunk))
}

/// Frames of one `trace_observer.observe` request.
pub const MAX_OBSERVED_FRAMES: u32 = 64;

/// Split a `trace_observer.observe` request into its CAN frames and whether
/// they restart the stream. After a restart, forget everything remembered from
/// earlier frames.
pub fn trace_observe(request: &[u8]) -> Result<(bool, CaptureChunk<'_>), Error> {
    let (flags, chunk) = request
        .split_first_chunk::<4>()
        .ok_or(Error::InvalidArgument)?;
    let restart = match u32::from_le_bytes(*flags) {
        0 => false,
        1 => true,
        _ => return Err(Error::InvalidArgument),
    };
    let chunk = CaptureChunk::parse(chunk)?;
    if chunk.transport != Transport::Can || chunk.count > MAX_OBSERVED_FRAMES {
        return Err(Error::InvalidArgument);
    }
    Ok((restart, chunk))
}

/// Typed view of a single event and its immutable payload.
#[derive(Clone, Copy, Debug)]
pub struct Event<'a> {
    record: &'a [u8],
    transport: Transport,
}

impl<'a> Event<'a> {
    pub fn sequence(&self) -> u64 {
        le64(self.record)
    }

    pub fn channel(&self) -> u32 {
        le32(&self.record[8..])
    }

    pub fn direction(&self) -> u8 {
        self.record[12]
    }

    pub fn timestamp_origin(&self) -> u8 {
        self.record[13]
    }

    pub fn timestamp_quality(&self) -> u8 {
        self.record[14]
    }

    pub fn ticks(&self) -> u64 {
        le64(&self.record[16..])
    }

    pub fn clock_domain(&self) -> u64 {
        le64(&self.record[24..])
    }

    pub fn resolution(&self) -> (u64, u64) {
        (le64(&self.record[32..]), le64(&self.record[40..]))
    }

    /// Arbitration ID, flag bits and DLC; absent for Ethernet events.
    pub fn can_fields(&self) -> Option<(u32, u8, u8)> {
        (self.transport == Transport::Can)
            .then(|| (le32(&self.record[52..]), self.record[56], self.record[57]))
    }

    pub fn payload(&self) -> &'a [u8] {
        &self.record[RECORD_BYTES..]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(transport: u8, payload: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; HEADER_BYTES + RECORD_BYTES];
        bytes[..4].copy_from_slice(b"CXB2");
        bytes[4] = transport;
        bytes[32..36].copy_from_slice(&1u32.to_le_bytes());
        bytes[40..44].copy_from_slice(&1u32.to_le_bytes());
        let record = &mut bytes[HEADER_BYTES..];
        record[40..48].copy_from_slice(&1u64.to_le_bytes());
        record[48..52].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        if transport == 1 {
            record[52..56].copy_from_slice(&0x123u32.to_le_bytes());
            record[57] = 1;
        }
        bytes.extend_from_slice(payload);
        bytes
    }

    #[test]
    fn typed_can_and_ethernet() {
        let bytes = chunk(1, &[42]);
        let parsed = CaptureChunk::parse(&bytes).unwrap();
        assert_eq!(parsed.transport(), Transport::Can);
        assert_eq!(parsed.events().len(), 1);
        let event = parsed.events().next().unwrap();
        assert_eq!(event.can_fields(), Some((0x123, 0, 1)));
        assert_eq!(event.payload(), &[42]);

        let bytes = chunk(2, &[7; 1500]);
        let parsed = CaptureChunk::parse(&bytes).unwrap();
        let event = parsed.events().next().unwrap();
        assert_eq!(parsed.transport(), Transport::Ethernet);
        assert_eq!(event.can_fields(), None);
        assert_eq!(event.payload(), &[7; 1500]);
    }

    #[test]
    fn trace_row_requests_name_a_view_and_can_frames() {
        let request = |transport| [b"\x04\0view".to_vec(), chunk(transport, &[42])].concat();
        let bytes = request(1);
        let (view, rows) = trace_rows(&bytes).unwrap();
        assert_eq!(view, "view");
        assert_eq!(rows.events().next().unwrap().payload(), &[42]);
        assert!(trace_rows(&request(2)).is_err());
        for len in 0..bytes.len() {
            assert!(trace_rows(&bytes[..len]).is_err());
        }
    }

    #[test]
    fn opens_trace_observer_requests() {
        let request = |flags: u32, transport| {
            let mut bytes = flags.to_le_bytes().to_vec();
            bytes.extend(chunk(transport, &[42]));
            bytes
        };
        for (flags, restart) in [(0, false), (1, true)] {
            let bytes = request(flags, 1);
            let (found, frames) = trace_observe(&bytes).unwrap();
            assert_eq!(found, restart);
            assert_eq!(frames.events().next().unwrap().payload(), &[42]);
            for len in 0..bytes.len() {
                assert!(trace_observe(&bytes[..len]).is_err());
            }
        }
        assert!(trace_observe(&request(2, 1)).is_err());
        assert!(trace_observe(&request(0, 2)).is_err());
    }

    #[test]
    fn rejects_truncated_and_invalid_chunks() {
        let mut bytes = chunk(1, &[42]);
        for len in 0..bytes.len() {
            assert!(CaptureChunk::parse(&bytes[..len]).is_err());
        }
        bytes.push(0);
        assert!(CaptureChunk::parse(&bytes).is_err());
        let bytes = chunk(1, &[0; 65]);
        assert!(CaptureChunk::parse(&bytes).is_err());
        let mut bytes = chunk(2, &[42]);
        bytes[HEADER_BYTES + 56] = 1;
        assert!(CaptureChunk::parse(&bytes).is_err());
    }

    #[test]
    fn independent_and_stale_instances() {
        let mut instances = Instances::default();
        let a = instances.create(1).unwrap();
        let b = instances.create(2).unwrap();
        *instances.get_mut(a).unwrap() = 3;
        assert_eq!(instances.destroy(a), Ok(3));
        assert_eq!(instances.get_mut(a), Err(Error::InvalidHandle));
        assert_eq!(*instances.get_mut(b).unwrap(), 2);
        let next = instances.create(4).unwrap();
        assert_ne!(a, next);
        for _ in 2..MAX_INSTANCES {
            instances.create(0).unwrap();
        }
        assert_eq!(instances.create(0), Err(Error::Limit));
    }

    #[test]
    fn bounded_reply_is_atomic_on_failure() {
        let mut reply = [5; 2];
        assert_eq!(
            write_reply(&[1, 2, 3], &mut reply),
            Err(Error::BufferTooSmall)
        );
        assert_eq!(reply, [5; 2]);
        assert_eq!(write_reply(&[1], &mut reply), Ok(1));
        assert_eq!(reply, [1, 5]);
    }
}
