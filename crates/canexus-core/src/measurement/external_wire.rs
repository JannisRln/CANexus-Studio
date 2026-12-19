//! Experimental, transport-neutral measurement-provider wire proof (0.1).
//!
//! This is not a stable ABI, process launcher, sandbox, permission service or
//! transport SDK. Only passive, host-approved virtual measurements are admitted.
//! All source/session authority and credits belong to the trusted host.

use std::collections::{HashMap, HashSet};

pub const MAX_FRAME_BYTES: usize = 64 * 1024;
pub const MAX_OBJECTS: usize = 64;
pub const MAX_RECORDS: usize = 256;
const HEADER: usize = 20;
const RECORD: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Malformed,
    Incompatible,
    Capacity,
    Unauthorized,
    Retired,
    WrongLease,
    UnknownObject,
    Sequence,
    Backpressure,
}

/// The fixture uses exact integer and IEEE bit encodings, never JSON numbers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Value {
    Signed(i64),
    Unsigned(u64),
    Float32Bits(u32),
    Float64Bits(u64),
    Bool(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Quality {
    Valid,
    Invalid,
    Stale,
    Unavailable,
    Gap,
}

/// Provider-local metadata. A host must qualify each descriptor with its own
/// project, session, resource revision, source and generation before routing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Object {
    pub id: u32,
    pub resource: String,
    pub name: String,
    pub unit: String,
    pub kind: u8,
    pub domain: u64,
    pub numerator_ns: u64,
    pub denominator: u64,
    pub uncertainty_ns: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Discovery {
    pub provider: String,
    pub objects: Vec<Object>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sample {
    pub object: u32,
    pub sequence: u64,
    pub ticks: u64,
    pub quality: Quality,
    pub value: Option<Value>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lifecycle {
    Active,
    Disconnected,
    Cancelled,
    Revoked,
}

struct Cursor<'a>(&'a [u8]);
impl<'a> Cursor<'a> {
    fn bytes(&mut self, len: usize) -> Result<&'a [u8], Error> {
        let (first, rest) = self.0.split_at_checked(len).ok_or(Error::Malformed)?;
        self.0 = rest;
        Ok(first)
    }
    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn string(&mut self, identifier: bool) -> Result<String, Error> {
        let len = usize::from(self.u8()?);
        if len > 128 || (identifier && len == 0) {
            return Err(Error::Malformed);
        }
        let value = std::str::from_utf8(self.bytes(len)?).map_err(|_| Error::Malformed)?;
        if value.chars().any(char::is_control)
            || (identifier
                && !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b)))
        {
            return Err(Error::Malformed);
        }
        Ok(value.to_owned())
    }
}

fn frame(bytes: &[u8], kind: u8) -> Result<(u64, Cursor<'_>), Error> {
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(Error::Capacity);
    }
    let mut cursor = Cursor(bytes);
    if cursor.bytes(4)? != b"CXM0" || cursor.u8()? != 0 || cursor.u8()? != 1 {
        return Err(Error::Incompatible);
    }
    if cursor.u8()? != kind || cursor.u8()? != 0 {
        return Err(Error::Malformed);
    }
    let size = usize::try_from(cursor.u32()?).map_err(|_| Error::Capacity)?;
    let lease = cursor.u64()?;
    if size != bytes.len() - HEADER {
        return Err(Error::Malformed);
    }
    Ok((lease, cursor))
}

/// Decode exact-version discovery with bounded, unique resource/object IDs.
/// Capability 1 is passive only; any other bit is rejected, not negotiated.
pub fn discover(bytes: &[u8]) -> Result<Discovery, Error> {
    let (lease, mut cursor) = frame(bytes, 1)?;
    if lease != 0 || cursor.u8()? != 1 {
        return Err(Error::Unauthorized);
    }
    let provider = cursor.string(true)?;
    let count = usize::from(cursor.u16()?);
    if count == 0 || count > MAX_OBJECTS {
        return Err(Error::Capacity);
    }
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    let mut objects = Vec::with_capacity(count);
    for _ in 0..count {
        let id = cursor.u32()?;
        let resource = cursor.string(true)?;
        let name = cursor.string(true)?;
        let unit = cursor.string(false)?;
        let kind = cursor.u8()?;
        let domain = cursor.u64()?;
        let numerator_ns = cursor.u64()?;
        let denominator = cursor.u64()?;
        let uncertainty = cursor.u64()?;
        if id == 0
            || !(1..=5).contains(&kind)
            || numerator_ns == 0
            || denominator == 0
            || !ids.insert(id)
            || !names.insert((resource.clone(), name.clone()))
        {
            return Err(Error::Malformed);
        }
        objects.push(Object {
            id,
            resource,
            name,
            unit,
            kind,
            domain,
            numerator_ns,
            denominator,
            uncertainty_ns: (uncertainty != u64::MAX).then_some(uncertainty),
        });
    }
    if !cursor.0.is_empty() {
        return Err(Error::Malformed);
    }
    Ok(Discovery { provider, objects })
}

/// Bounded, host-owned preview lease. No external input can grant itself access.
/// The provider sends one frame only when the host supplies credits; credits
/// are consumed after full frame validation (no partial acceptance).
pub struct Session {
    discovery: Discovery,
    kinds: HashMap<u32, u8>,
    lease: u64,
    next_sequence: u64,
    lifecycle: Lifecycle,
}

impl Session {
    /// A caller must first check the application-side grant; the proof accepts
    /// no native code, loads no plugin and exposes no TX capability.
    pub fn activate(discovery_frame: &[u8], lease: u64, approved: bool) -> Result<Self, Error> {
        if !approved || lease == 0 {
            return Err(Error::Unauthorized);
        }
        let discovery = discover(discovery_frame)?;
        let kinds = discovery
            .objects
            .iter()
            .map(|object| (object.id, object.kind))
            .collect();
        Ok(Self {
            discovery,
            kinds,
            lease,
            next_sequence: 0,
            lifecycle: Lifecycle::Active,
        })
    }
    pub fn discovery(&self) -> &Discovery {
        &self.discovery
    }
    pub fn lifecycle(&self) -> Lifecycle {
        self.lifecycle
    }
    pub fn retire(&mut self, cause: Lifecycle) {
        if self.lifecycle == Lifecycle::Active && cause != Lifecycle::Active {
            self.lifecycle = cause;
        }
    }

    /// Exact sequence, registered objects, bounded counts and explicit quality.
    /// Backpressure leaves the expected sequence intact for an authorized retry.
    pub fn accept(&mut self, bytes: &[u8], credits: usize) -> Result<Vec<Sample>, Error> {
        if self.lifecycle != Lifecycle::Active {
            return Err(Error::Retired);
        }
        let (lease, mut cursor) = frame(bytes, 2)?;
        if lease != self.lease {
            return Err(Error::WrongLease);
        }
        let count = usize::from(cursor.u16()?);
        if count == 0 || count > MAX_RECORDS {
            return Err(Error::Capacity);
        }
        if count.checked_mul(RECORD) != Some(cursor.0.len()) {
            return Err(Error::Malformed);
        }
        if count > credits {
            return Err(Error::Backpressure);
        }
        let next = self
            .next_sequence
            .checked_add(count as u64)
            .ok_or(Error::Sequence)?;
        let mut output = Vec::with_capacity(count);
        for expected in self.next_sequence..next {
            let object = cursor.u32()?;
            let sequence = cursor.u64()?;
            let ticks = cursor.u64()?;
            let quality = match cursor.u8()? {
                0 => Quality::Valid,
                1 => Quality::Invalid,
                2 => Quality::Stale,
                3 => Quality::Unavailable,
                4 => Quality::Gap,
                _ => return Err(Error::Malformed),
            };
            let tag = cursor.u8()?;
            if cursor.u16()? != 0 {
                return Err(Error::Malformed);
            }
            let bits = cursor.u64()?;
            let kind = *self.kinds.get(&object).ok_or(Error::UnknownObject)?;
            if expected != sequence {
                return Err(Error::Sequence);
            }
            let value = if quality == Quality::Valid {
                if tag != kind {
                    return Err(Error::Malformed);
                }
                Some(match tag {
                    1 => Value::Signed(bits as i64),
                    2 => Value::Unsigned(bits),
                    3 => Value::Float32Bits(u32::try_from(bits).map_err(|_| Error::Malformed)?),
                    4 => Value::Float64Bits(bits),
                    5 if bits <= 1 => Value::Bool(bits != 0),
                    _ => return Err(Error::Malformed),
                })
            } else {
                if tag != 0 || bits != 0 {
                    return Err(Error::Malformed);
                }
                None
            };
            output.push(Sample {
                object,
                sequence,
                ticks,
                quality,
                value,
            });
        }
        self.next_sequence = next;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(kind: u8, lease: u64, body: &[u8]) -> Vec<u8> {
        let mut bytes = b"CXM0\x00\x01".to_vec();
        bytes.extend([kind, 0]);
        bytes.extend((body.len() as u32).to_le_bytes());
        bytes.extend(lease.to_le_bytes());
        bytes.extend(body);
        bytes
    }
    fn descriptor() -> Vec<u8> {
        let mut body = b"\x01\x01p\x01\x00\x01\x00\x00\x00\x01r\x01x\x00\x05".to_vec();
        for n in [7u64, 1, 1, u64::MAX] {
            body.extend(n.to_le_bytes());
        }
        packet(1, 0, &body)
    }
    #[test]
    fn rejects_incompatible_oversized_truncated_and_privileged_discovery() {
        let mut bytes = descriptor();
        assert_eq!(discover(&bytes).unwrap().objects[0].uncertainty_ns, None);
        for end in 0..bytes.len() {
            assert!(discover(&bytes[..end]).is_err());
        }
        bytes[20] = 3;
        assert_eq!(discover(&bytes), Err(Error::Unauthorized));
        bytes[5] = 2;
        assert_eq!(discover(&bytes), Err(Error::Incompatible));
        bytes.resize(MAX_FRAME_BYTES + 1, 0);
        assert_eq!(discover(&bytes), Err(Error::Capacity));
    }
    #[test]
    fn bad_tail_does_not_consume_sequence_or_deliver_partial_batch() {
        let mut session = Session::activate(&descriptor(), 7, true).unwrap();
        let mut body = 2u16.to_le_bytes().to_vec();
        for sequence in [0u64, 1] {
            body.extend(1u32.to_le_bytes());
            body.extend(sequence.to_le_bytes());
            body.extend(sequence.to_le_bytes());
            body.extend([0, 5, 0, 0]);
            body.extend(1u64.to_le_bytes());
        }
        let bytes = packet(2, 7, &body);
        assert_eq!(session.accept(&bytes, 1), Err(Error::Backpressure));
        assert_eq!(
            session.accept(&packet(2, 8, &body), 2),
            Err(Error::WrongLease)
        );
        let mut invalid = bytes.clone();
        *invalid.last_mut().unwrap() = 1;
        assert_eq!(session.accept(&invalid, 2), Err(Error::Malformed));
        assert_eq!(session.accept(&bytes, 2).unwrap().len(), 2);
        assert_eq!(session.accept(&bytes, 2), Err(Error::Sequence));
        session.retire(Lifecycle::Disconnected);
        session.retire(Lifecycle::Active);
        assert_eq!(session.accept(&bytes, 2), Err(Error::Retired));
    }
}
