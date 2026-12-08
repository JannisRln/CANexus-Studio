//! Bounded XCP-on-Ethernet transport framing for TCP and UDP.
//!
//! The four-byte LEN/CTR header is always little-endian, independently of
//! the negotiated protocol byte order. LEN includes any on-wire fill bytes.
//! This layer preserves those bytes; it never guesses the logical CTO/DTO
//! length. The caller owns endpoint routing, negotiated limits, padding
//! policy, authorization, socket I/O, deadlines and session invalidation.

/// Length of the XCP Ethernet transport header.
pub const HEADER_BYTES: usize = 4;

/// A validated, borrowed transport frame (payload may contain fill bytes).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Frame<'a> {
    pub counter: u16,
    pub payload: &'a [u8],
}

/// Transport framing errors, not XCP protocol error codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidLimit,
    EmptyDatagram,
    EmptyPayload,
    PayloadTooLarge { actual: usize, maximum: usize },
    TruncatedHeader,
    TruncatedPayload,
    OutputTooSmall { required: usize },
    AllocationFailed,
    RecoveryRequired,
    CounterDiscontinuity { expected: u16, actual: u16 },
}

fn checked_length(length: usize, limit: u16) -> Result<usize, Error> {
    if limit == 0 {
        return Err(Error::InvalidLimit);
    }
    if length == 0 {
        return Err(Error::EmptyPayload);
    }
    if length > usize::from(limit) {
        return Err(Error::PayloadTooLarge {
            actual: length,
            maximum: usize::from(limit),
        });
    }
    Ok(length)
}

fn header(bytes: &[u8], limit: u16) -> Result<(usize, u16), Error> {
    let h = bytes.get(..HEADER_BYTES).ok_or(Error::TruncatedHeader)?;
    let length = usize::from(u16::from_le_bytes([h[0], h[1]]));
    let counter = u16::from_le_bytes([h[2], h[3]]);
    Ok((checked_length(length, limit)?, counter))
}

/// Encodes one complete frame into caller-owned storage without allocation.
/// On error the output is unchanged. The caller supplies any required fill.
pub fn encode(counter: u16, payload: &[u8], limit: u16, output: &mut [u8]) -> Result<usize, Error> {
    let length = checked_length(payload.len(), limit)?;
    let required = HEADER_BYTES + length;
    if output.len() < required {
        return Err(Error::OutputTooSmall { required });
    }
    output[..2].copy_from_slice(&(length as u16).to_le_bytes());
    output[2..HEADER_BYTES].copy_from_slice(&counter.to_le_bytes());
    output[HEADER_BYTES..required].copy_from_slice(payload);
    Ok(required)
}

fn prefix(bytes: &[u8], limit: u16) -> Result<(Frame<'_>, usize), Error> {
    let (length, counter) = header(bytes, limit)?;
    let end = HEADER_BYTES + length;
    let payload = bytes
        .get(HEADER_BYTES..end)
        .ok_or(Error::TruncatedPayload)?;
    Ok((Frame { counter, payload }, end))
}

/// A UDP datagram validated in its entirety before any frame is exposed.
///
/// Supports concatenated frames without allocation. A malformed trailing
/// frame rejects the complete datagram, not just its unprocessed suffix.
/// The socket owner must detect truncated receives and verify the peer.
#[derive(Debug)]
pub struct Datagram<'a> {
    remaining: &'a [u8],
    limit: u16,
}

impl<'a> Datagram<'a> {
    /// Validates all framing boundaries before constructing the iterator.
    pub fn new(bytes: &'a [u8], limit: u16) -> Result<Self, Error> {
        if limit == 0 {
            return Err(Error::InvalidLimit);
        }
        if bytes.is_empty() {
            return Err(Error::EmptyDatagram);
        }
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let (_, used) = prefix(remaining, limit)?;
            remaining = &remaining[used..];
        }
        Ok(Self {
            remaining: bytes,
            limit,
        })
    }
}

impl<'a> Iterator for Datagram<'a> {
    type Item = Frame<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.is_empty() {
            return None;
        }
        // The entire immutable datagram was validated by the constructor.
        let (frame, used) = prefix(self.remaining, self.limit).ok()?;
        self.remaining = &self.remaining[used..];
        Some(frame)
    }
}

/// Incremental TCP stream decoder with storage for exactly one maximum frame.
///
/// The caller advances its input by the returned consumed count and processes
/// each complete frame before calling push again. Arbitrary fragmentation and
/// concatenation are supported. A malformed header permanently invalidates
/// this instance: scanning for a plausible replacement header is unsafe.
#[derive(Debug)]
pub struct TcpDecoder {
    buffer: Vec<u8>,
    limit: u16,
    complete: bool,
    failed: bool,
}

impl TcpDecoder {
    /// Allocates the fixed receive budget once. No per-frame allocations.
    pub fn new(limit: u16) -> Result<Self, Error> {
        if limit == 0 {
            return Err(Error::InvalidLimit);
        }
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(HEADER_BYTES + usize::from(limit))
            .map_err(|_| Error::AllocationFailed)?;
        Ok(Self {
            buffer,
            limit,
            complete: false,
            failed: false,
        })
    }

    /// Consumes at most one frame; returns the consumed bytes and optional
    /// borrowed frame. An empty input does not imply end of stream.
    pub fn push(&mut self, input: &[u8]) -> Result<(usize, Option<Frame<'_>>), Error> {
        if self.failed {
            return Err(Error::RecoveryRequired);
        }
        if self.complete {
            self.buffer.clear();
            self.complete = false;
        }
        let header_needed = HEADER_BYTES.saturating_sub(self.buffer.len());
        let header_used = header_needed.min(input.len());
        self.buffer.extend_from_slice(&input[..header_used]);
        if self.buffer.len() < HEADER_BYTES {
            return Ok((header_used, None));
        }
        let (length, counter) = match header(&self.buffer, self.limit) {
            Ok(header) => header,
            Err(error) => {
                self.failed = true;
                return Err(error);
            }
        };
        let total = HEADER_BYTES + length;
        let body_used = (total - self.buffer.len()).min(input.len() - header_used);
        let used = header_used + body_used;
        self.buffer.extend_from_slice(&input[header_used..used]);
        if self.buffer.len() == total {
            self.complete = true;
            return Ok((
                used,
                Some(Frame {
                    counter,
                    payload: &self.buffer[HEADER_BYTES..],
                }),
            ));
        }
        Ok((used, None))
    }

    /// Consumes the decoder on EOF, rejecting an incomplete last frame.
    /// Even a clean EOF ends the transport session.
    pub fn finish(self) -> Result<(), Error> {
        if self.failed {
            return Err(Error::RecoveryRequired);
        }
        if self.complete || self.buffer.is_empty() {
            return Ok(());
        }
        if self.buffer.len() < HEADER_BYTES {
            return Err(Error::TruncatedHeader);
        }
        Err(Error::TruncatedPayload)
    }
}

/// Strict per-peer, per-direction receive continuity fence.
///
/// The first counter is accepted; subsequent counters must increment modulo
/// 65536. A discontinuity permanently invalidates this tracker, including
/// duplicate or reordered UDP frames. This is a conservative host policy,
/// not transaction correlation or a guarantee of peer identity. A new
/// tracker requires a new synchronized transport boundary.
#[derive(Debug, Default)]
pub struct RxCounter {
    expected: Option<u16>,
    failed: bool,
}

impl RxCounter {
    /// Checks continuity before the caller delivers a frame to an XCP session.
    pub fn observe(&mut self, actual: u16) -> Result<(), Error> {
        if self.failed {
            return Err(Error::RecoveryRequired);
        }
        if let Some(expected) = self.expected {
            if actual != expected {
                self.failed = true;
                return Err(Error::CounterDiscontinuity { expected, actual });
            }
        }
        self.expected = Some(actual.wrapping_add(1));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xcp::{
        virtual_ecu::{Config, MemoryRegion, ReadAccess, VirtualEcu},
        AddressGranularity, ByteOrder, Padding, Response, Session,
    };

    #[test]
    fn header_is_little_endian_and_preserves_fill() {
        let mut output = [0xaa; 12];
        assert_eq!(encode(0x1234, &[0xff, 0, 0, 0], 8, &mut output), Ok(8));
        assert_eq!(
            output,
            [4, 0, 0x34, 0x12, 0xff, 0, 0, 0, 0xaa, 0xaa, 0xaa, 0xaa]
        );
        let mut frames = Datagram::new(&output[..8], 8).unwrap();
        assert_eq!(
            frames.next(),
            Some(Frame {
                counter: 0x1234,
                payload: &[0xff, 0, 0, 0],
            })
        );
        assert_eq!(frames.next(), None);
    }

    #[test]
    fn encode_errors_never_modify_output() {
        let mut output = [0xaa; 6];
        assert_eq!(encode(1, &[], 8, &mut output), Err(Error::EmptyPayload));
        assert_eq!(
            encode(1, &[1, 2, 3], 8, &mut output),
            Err(Error::OutputTooSmall { required: 7 })
        );
        assert_eq!(
            encode(1, &[1, 2, 3], 2, &mut output),
            Err(Error::PayloadTooLarge {
                actual: 3,
                maximum: 2,
            })
        );
        assert_eq!(encode(1, &[1], 0, &mut output), Err(Error::InvalidLimit));
        assert_eq!(output, [0xaa; 6]);
    }

    #[test]
    fn udp_validates_every_frame_before_delivery() {
        let bytes = [1, 0, 5, 0, 0xff, 2, 0, 6, 0, 0xfe, 0x22];
        let frames: Vec<_> = Datagram::new(&bytes, 8).unwrap().collect();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].counter, 5);
        assert_eq!(frames[1].payload, &[0xfe, 0x22]);
        assert_eq!(
            Datagram::new(&bytes[..10], 8).unwrap_err(),
            Error::TruncatedPayload
        );
        assert_eq!(
            Datagram::new(&bytes[..7], 8).unwrap_err(),
            Error::TruncatedHeader
        );
        assert_eq!(Datagram::new(&[], 8).unwrap_err(), Error::EmptyDatagram);
        assert_eq!(
            Datagram::new(&[0, 0, 0, 0], 8).unwrap_err(),
            Error::EmptyPayload
        );
        assert_eq!(
            Datagram::new(&bytes, 1).unwrap_err(),
            Error::PayloadTooLarge {
                actual: 2,
                maximum: 1,
            }
        );
    }

    #[test]
    fn tcp_accepts_every_fragmentation_boundary() {
        let bytes = [3, 0, 0x34, 0x12, 0xff, 1, 2];
        for split in 0..bytes.len() {
            let mut decoder = TcpDecoder::new(8).unwrap();
            let (used, frame) = decoder.push(&bytes[..split]).unwrap();
            assert_eq!(used, split);
            assert_eq!(frame, None);
            let (used, frame) = decoder.push(&bytes[split..]).unwrap();
            assert_eq!(used, bytes.len() - split);
            assert_eq!(
                frame,
                Some(Frame {
                    counter: 0x1234,
                    payload: &[0xff, 1, 2],
                })
            );
            assert_eq!(decoder.finish(), Ok(()));
        }
    }

    #[test]
    fn tcp_consumes_one_frame_at_a_time_and_reuses_storage() {
        let bytes = [1, 0, 0, 0, 0xff, 2, 0, 1, 0, 0xfe, 0x22];
        let mut decoder = TcpDecoder::new(8).unwrap();
        let capacity = decoder.buffer.capacity();
        let (used, frame) = decoder.push(&bytes).unwrap();
        assert_eq!(used, 5);
        assert_eq!(frame.unwrap().payload, &[0xff]);
        let (used, frame) = decoder.push(&bytes[used..]).unwrap();
        assert_eq!(used, 6);
        assert_eq!(frame.unwrap().payload, &[0xfe, 0x22]);
        assert_eq!(decoder.buffer.capacity(), capacity);
        assert_eq!(decoder.push(&[]), Ok((0, None)));
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn tcp_rejects_malformed_header_without_resynchronizing() {
        let mut decoder = TcpDecoder::new(8).unwrap();
        assert_eq!(decoder.push(&[9, 0]), Ok((2, None)));
        assert_eq!(
            decoder.push(&[1, 0, 0xff]),
            Err(Error::PayloadTooLarge {
                actual: 9,
                maximum: 8,
            })
        );
        assert_eq!(
            decoder.push(&[1, 0, 0, 0, 0xff]),
            Err(Error::RecoveryRequired)
        );
        assert_eq!(decoder.finish(), Err(Error::RecoveryRequired));
    }

    #[test]
    fn tcp_reports_partial_eof() {
        let mut decoder = TcpDecoder::new(8).unwrap();
        assert_eq!(decoder.push(&[1]), Ok((1, None)));
        assert_eq!(decoder.finish(), Err(Error::TruncatedHeader));
        let mut decoder = TcpDecoder::new(8).unwrap();
        assert_eq!(decoder.push(&[2, 0, 0, 0, 0xff]), Ok((5, None)));
        assert_eq!(decoder.finish(), Err(Error::TruncatedPayload));
    }

    #[test]
    fn maximum_wire_length_stays_bounded() {
        let payload = vec![0x42; usize::from(u16::MAX)];
        let mut output = vec![0; HEADER_BYTES + payload.len()];
        assert_eq!(encode(0, &payload, u16::MAX, &mut output), Ok(output.len()));
        let mut decoder = TcpDecoder::new(u16::MAX).unwrap();
        let capacity = decoder.buffer.capacity();
        let (used, frame) = decoder.push(&output).unwrap();
        assert_eq!(used, output.len());
        assert_eq!(frame.unwrap().payload, payload.as_slice());
        assert_eq!(decoder.buffer.capacity(), capacity);
    }

    #[test]
    fn counter_wrap_and_independent_directions() {
        let mut rx = RxCounter::default();
        let mut tx = RxCounter::default();
        assert_eq!(rx.observe(u16::MAX), Ok(()));
        assert_eq!(tx.observe(37), Ok(()));
        assert_eq!(rx.observe(0), Ok(()));
        assert_eq!(
            rx.observe(2),
            Err(Error::CounterDiscontinuity {
                expected: 1,
                actual: 2,
            })
        );
        assert_eq!(rx.observe(1), Err(Error::RecoveryRequired));
        assert_eq!(tx.observe(38), Ok(()));
        assert_eq!(
            tx.observe(38),
            Err(Error::CounterDiscontinuity {
                expected: 39,
                actual: 38,
            })
        );
    }

    #[test]
    fn exact_framing_round_trips_existing_big_endian_session() {
        let regions = [MemoryRegion {
            extension: 0,
            base: 0x1234,
            data: &[0xab, 0xcd],
            access: ReadAccess::Allowed,
        }];
        let mut ecu = VirtualEcu::new(
            Config {
                byte_order: ByteOrder::BigEndian,
                granularity: AddressGranularity::Byte,
                max_cto: 8,
                max_dto: 16,
                calibration_locked: false,
            },
            &regions,
        )
        .unwrap();
        let mut session = Session::new(8, 16, Padding::Exact).unwrap();
        let mut stream = TcpDecoder::new(16).unwrap();
        let mut rx = RxCounter::default();
        let mut tx = RxCounter::default();
        let mut buffer = [0; 20];
        let mut command = session.connect().unwrap();
        for index in 0..3 {
            let used = encode(index, command.as_bytes(), 8, &mut buffer).unwrap();
            let frame = Datagram::new(&buffer[..used], 8).unwrap().next().unwrap();
            tx.observe(frame.counter).unwrap();
            let reply = ecu.process(frame.payload).unwrap();
            let used = encode(index + 100, reply.as_bytes(), 16, &mut buffer).unwrap();
            let (_, frame) = stream.push(&buffer[..used]).unwrap();
            let frame = frame.unwrap();
            rx.observe(frame.counter).unwrap();
            match index {
                0 => {
                    let Response::Connected(info) = session.receive(frame.payload).unwrap() else {
                        panic!("expected CONNECT response");
                    };
                    assert_eq!(info.byte_order, ByteOrder::BigEndian);
                    command = session.short_upload(0x1234, 0, 2).unwrap();
                }
                1 => {
                    assert_eq!(
                        session.receive(frame.payload),
                        Ok(Response::Read(&[0xab, 0xcd]))
                    );
                    command = session.disconnect().unwrap();
                }
                _ => assert_eq!(session.receive(frame.payload), Ok(Response::Disconnected)),
            }
        }
        assert!(!ecu.is_connected());
    }
}
