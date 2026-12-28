//! SDO transfers of one node for listeners.
//!
//! Unlike [`sdo::Monitor`](crate::canopen::sdo::Monitor), which proves single
//! transfers for the diagnostic views, this follows a bus with any client: a
//! new request always starts over, so an error or a block transfer does not
//! end the observation.

use crate::{
    canopen::sdo::{self, Direction, Message, Mode, Object, Side},
    observer::{block_receiver, silent},
};
use canexus_core::{
    can::CanFrame,
    event::{EventDirection, Observed},
    time::EventTimestamp,
};

/// Longest contents that are kept; of longer ones only the size is known.
pub const MAX_DATA: usize = 8 * 1024;

/// How a transfer ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// Confirmed by the receiver of the data.
    Completed {
        /// Contents; `None` for block transfers and beyond [`MAX_DATA`].
        data: Option<Vec<u8>>,
        /// Length in bytes. If it is unknown for a short transfer, `data`
        /// holds all four bytes of the frame.
        size: Option<usize>,
    },
    /// Ended by an abort.
    Aborted {
        /// SDO abort code.
        code: u32,
        /// Endpoint that sent it.
        by: Side,
    },
}

/// A transfer that is over.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Transfer {
    /// Object that was read or written.
    pub object: Object,
    /// Read or write, seen from the client.
    pub operation: Direction,
    /// How it ended.
    pub outcome: Outcome,
    /// From the request to the last frame, if the clock can tell.
    pub duration_ns: Option<u64>,
    /// Whether the request was received or sent by this application.
    pub direction: EventDirection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    /// The server did not answer yet.
    Requested,
    /// Segments follow; the next one has this toggle bit.
    Segments(bool),
    /// The server has to confirm the last segment with this toggle bit.
    Confirm(bool),
    /// Data frames without a command, until the receiver confirms the end.
    Block,
}

/// The transfer in progress of one node.
#[derive(Debug)]
pub(super) struct Open {
    object: Object,
    operation: Direction,
    phase: Phase,
    block: bool,
    data: Vec<u8>,
    received: usize,
    indicated: Option<usize>,
    start: EventTimestamp,
    last: EventTimestamp,
    direction: EventDirection,
}

impl Open {
    fn new(event: &Observed<CanFrame>, object: Object, operation: Direction) -> Self {
        Self {
            object,
            operation,
            phase: Phase::Requested,
            block: false,
            data: Vec::new(),
            received: 0,
            indicated: None,
            start: event.timestamp,
            last: event.timestamp,
            direction: event.direction,
        }
    }

    /// Endpoint that sends the contents.
    fn sender(&self) -> Side {
        match self.operation {
            Direction::Upload => Side::Server,
            Direction::Download => Side::Client,
        }
    }

    fn append(&mut self, bytes: &[u8]) {
        self.received += bytes.len();
        if self.received <= MAX_DATA {
            self.data.extend_from_slice(bytes);
        } else {
            self.data = Vec::new();
        }
    }

    fn begin(&mut self, mode: Mode) {
        match mode {
            Mode::Expedited { bytes, size } => {
                let size = size.map(usize::from);
                self.append(&bytes[..size.unwrap_or(4)]);
                self.indicated = size;
            }
            Mode::Segmented(size) => self.indicated = size.and_then(|size| size.try_into().ok()),
        }
    }

    fn end(self, now: EventTimestamp, outcome: Outcome) -> Transfer {
        let forward = now.delta_ticks(self.start).is_some_and(|ticks| ticks >= 0);
        let duration = || now.elapsed_ns()?.checked_sub(self.start.elapsed_ns()?);
        Transfer {
            object: self.object,
            operation: self.operation,
            outcome,
            duration_ns: forward.then(duration).flatten(),
            direction: self.direction,
        }
    }

    /// `None` if parts are missing.
    fn complete(self, now: EventTimestamp, size: Option<usize>) -> Option<Transfer> {
        if !self.block && size != self.indicated && self.indicated.is_some() {
            return None;
        }
        let known = !self.block && self.received <= MAX_DATA;
        let outcome = Outcome::Completed {
            data: known.then(|| self.data.clone()),
            size,
        };
        Some(self.end(now, outcome))
    }
}

/// Consumes an SDO frame of a node and returns the transfer it ends.
pub(super) fn observe(
    open: &mut Option<Open>,
    event: &Observed<CanFrame>,
    side: Side,
) -> Option<Transfer> {
    let now = event.timestamp;
    let data = event.value.data();
    if data.len() != 8 || open.as_ref().is_some_and(|open| silent(open.last, now)) {
        *open = None;
    }
    let (&command, rest) = data.split_first().filter(|_| data.len() == 8)?;
    let object = Object {
        index: u16::from_le_bytes([rest[0], rest[1]]),
        subindex: rest[2],
    };
    let number = u32::from_le_bytes([rest[3], rest[4], rest[5], rest[6]]);

    if let Some(current) = open {
        current.last = now;
        // Data frames of a block count from 1, so this is always an abort.
        if command == 0x80 {
            let outcome = Outcome::Aborted {
                code: number,
                by: side,
            };
            return open.take().map(|open| open.end(now, outcome));
        }
        if current.block && current.phase == Phase::Block {
            if command == 0xa1 && side != current.sender() {
                let size = current.indicated;
                return open.take()?.complete(now, size);
            }
            // Only the sender of the data can have arbitrary first bytes.
            if side == current.sender() || matches!(command, 0xa2 | 0xa3) {
                return None;
            }
        }
        if current.block && current.phase == Phase::Requested && side == Side::Server {
            let expected = match current.operation {
                Direction::Upload => 0xc0,
                Direction::Download => 0xa0,
            };
            if command & 0xe1 == expected {
                if current.operation == Direction::Upload && command & 2 != 0 {
                    current.indicated = number.try_into().ok();
                }
                current.phase = Phase::Block;
                return None;
            }
            // A server without block transfers may answer in segments.
            current.block = false;
        }
    }

    if let Some(receiver) = block_receiver(side, command) {
        let operation = match receiver {
            Side::Client => Direction::Upload,
            Side::Server => Direction::Download,
        };
        let mut next = Open::new(event, object, operation);
        next.block = true;
        if receiver == Side::Server && command & 2 != 0 {
            next.indicated = number.try_into().ok();
        }
        *open = Some(next);
        return None;
    }

    let Ok(Some(frame)) = sdo::decode(&event.value) else {
        *open = None;
        return None;
    };
    match (side, frame.message) {
        (Side::Client, Message::UploadRequest(object)) => {
            *open = Some(Open::new(event, object, Direction::Upload));
            return None;
        }
        (Side::Client, Message::DownloadRequest(object, mode)) => {
            let mut next = Open::new(event, object, Direction::Download);
            next.begin(mode);
            *open = Some(next);
            return None;
        }
        _ => {}
    }
    let current = open.as_mut()?;
    match (current.phase, current.operation, side, frame.message) {
        (
            Phase::Requested,
            Direction::Upload,
            Side::Server,
            Message::UploadResponse(object, mode),
        ) if object == current.object => {
            current.begin(mode);
            if let Mode::Expedited { size, .. } = mode {
                return open.take()?.complete(now, size.map(usize::from));
            }
            current.phase = Phase::Segments(false);
        }
        (
            Phase::Requested,
            Direction::Download,
            Side::Server,
            Message::DownloadResponse(object),
        ) if object == current.object => {
            if current.received > 0 {
                let size = current.indicated;
                return open.take()?.complete(now, size);
            }
            current.phase = Phase::Segments(false);
        }
        (
            Phase::Segments(expected),
            operation,
            side,
            Message::Segment {
                toggle,
                last,
                bytes,
                size,
            },
        ) if side == current.sender() && toggle == expected => {
            current.append(&bytes[..usize::from(size)]);
            current.phase = match (last, operation) {
                (false, _) => Phase::Segments(!toggle),
                (true, Direction::Download) => Phase::Confirm(toggle),
                (true, Direction::Upload) => {
                    let size = current.received;
                    return open.take()?.complete(now, Some(size));
                }
            };
        }
        (Phase::Confirm(expected), _, Side::Server, Message::DownloadSegmentResponse(toggle))
            if toggle == expected =>
        {
            let size = current.received;
            return open.take()?.complete(now, Some(size));
        }
        // The other side asks for or confirms a segment.
        (Phase::Segments(_), Direction::Upload, Side::Client, Message::UploadSegmentRequest(_))
        | (
            Phase::Segments(_),
            Direction::Download,
            Side::Server,
            Message::DownloadSegmentResponse(_),
        ) => {}
        // Frames are missing or belong to something else.
        _ => *open = None,
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, RawEventId},
        time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
        SourceId,
    };
    use Side::{Client, Server};

    /// Observes frames that are 1 ms apart, unless a time in ms is given.
    fn transfers(frames: &[(Side, &[u8])]) -> Vec<Transfer> {
        let frames: Vec<_> = (1..)
            .zip(frames)
            .map(|(at, (side, data))| (at, *side, *data))
            .collect();
        timed(&frames)
    }

    fn timed(frames: &[(u64, Side, &[u8])]) -> Vec<Transfer> {
        let mut open = None;
        frames
            .iter()
            .filter_map(|(at, side, data)| {
                let id = if *side == Client { 0x605 } else { 0x585 };
                let event = Observed {
                    id: RawEventId {
                        source: SourceId::new(1),
                        sequence: *at,
                    },
                    channel: ChannelId::new(0),
                    timestamp: EventTimestamp::new(
                        *at,
                        ClockDomainId::new(1),
                        TimestampResolution::new(1_000_000, 1).unwrap(),
                        TimestampOrigin::Hardware,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value: CanFrame::new(
                        CanId::standard(id).unwrap(),
                        CanFrameFlags::CLASSIC,
                        data.len() as u8,
                        data,
                    )
                    .unwrap(),
                };
                observe(&mut open, &event, *side)
            })
            .collect()
    }

    const NAME: Object = Object {
        index: 0x1008,
        subindex: 0,
    };

    fn ended(operation: Direction, ms: u64, outcome: Outcome) -> Transfer {
        Transfer {
            object: NAME,
            operation,
            outcome,
            duration_ns: Some(ms * 1_000_000),
            direction: EventDirection::Rx,
        }
    }

    fn completed(data: Option<&[u8]>, size: Option<usize>) -> Outcome {
        Outcome::Completed {
            data: data.map(<[u8]>::to_vec),
            size,
        }
    }

    const READ: &[u8] = &[0x40, 8, 0x10, 0, 0, 0, 0, 0];
    const NEXT: [&[u8]; 2] = [&[0x60, 0, 0, 0, 0, 0, 0, 0], &[0x70, 0, 0, 0, 0, 0, 0, 0]];

    #[test]
    fn short_transfers_of_both_operations_and_aborts() {
        assert_eq!(
            transfers(&[
                (Client, READ),
                (Server, &[0x4b, 8, 0x10, 0, 0x34, 0x12, 0, 0]),
                (Client, READ),
                (Server, &[0x42, 8, 0x10, 0, 1, 2, 3, 4]),
                (Client, &[0x2f, 8, 0x10, 0, 7, 0, 0, 0]),
                (Server, &[0x60, 8, 0x10, 0, 0, 0, 0, 0]),
                (Client, READ),
                (Server, &[0x80, 8, 0x10, 0, 0, 0, 2, 6]),
                // The client gives up; the next request has nothing to do with it.
                (Client, READ),
                (Client, &[0x80, 8, 0x10, 0, 0, 0, 4, 5]),
                (Server, &[0x80, 8, 0x10, 0, 0, 0, 2, 6]),
            ]),
            [
                ended(
                    Direction::Upload,
                    1,
                    completed(Some(&[0x34, 0x12]), Some(2))
                ),
                ended(Direction::Upload, 1, completed(Some(&[1, 2, 3, 4]), None)),
                ended(Direction::Download, 1, completed(Some(&[7]), Some(1))),
                ended(
                    Direction::Upload,
                    1,
                    Outcome::Aborted {
                        code: 0x0602_0000,
                        by: Server
                    }
                ),
                ended(
                    Direction::Upload,
                    1,
                    Outcome::Aborted {
                        code: 0x0504_0000,
                        by: Client
                    }
                ),
            ]
        );
    }

    #[test]
    fn segments_are_put_together_and_gaps_give_nothing() {
        let upload: [(Side, &[u8]); 6] = [
            (Client, READ),
            (Server, &[0x41, 8, 0x10, 0, 9, 0, 0, 0]),
            (Client, NEXT[0]),
            (Server, &[0x00, 1, 2, 3, 4, 5, 6, 7]),
            (Client, NEXT[1]),
            (Server, &[0x1b, 8, 9, 0, 0, 0, 0, 0]),
        ];
        let download: [(Side, &[u8]); 6] = [
            (Client, &[0x21, 8, 0x10, 0, 9, 0, 0, 0]),
            (Server, &[0x60, 8, 0x10, 0, 0, 0, 0, 0]),
            (Client, &[0x00, 1, 2, 3, 4, 5, 6, 7]),
            (Server, &[0x20, 0, 0, 0, 0, 0, 0, 0]),
            (Client, &[0x1b, 8, 9, 0, 0, 0, 0, 0]),
            (Server, &[0x30, 0, 0, 0, 0, 0, 0, 0]),
        ];
        let nine = || completed(Some(&[1, 2, 3, 4, 5, 6, 7, 8, 9]), Some(9));
        for (frames, operation) in [(upload, Direction::Upload), (download, Direction::Download)] {
            assert_eq!(transfers(&frames), [ended(operation, 5, nine())]);
            // The frames with data and the announcement cannot be missing.
            for lost in [1, 3 - usize::from(operation == Direction::Download)] {
                let mut rest = frames.to_vec();
                rest.remove(lost);
                rest.extend([
                    (Client, READ),
                    (Server, &[0x4f, 8, 0x10, 0, 5, 0, 0, 0][..]),
                ]);
                let short = completed(Some(&[5]), Some(1));
                assert_eq!(transfers(&rest), [ended(Direction::Upload, 1, short)]);
            }
        }
    }

    #[test]
    fn a_block_transfer_ends_with_its_confirmation() {
        // The data look like a request, an abort by the wrong side and an end.
        let upload: Vec<(Side, &[u8])> = vec![
            (Client, &[0xa4, 8, 0x10, 0, 127, 0, 0, 0]),
            (Server, &[0xc6, 8, 0x10, 0, 0x90, 1, 0, 0]),
            (Client, &[0xa3, 0, 0, 0, 0, 0, 0, 0]),
            (Server, &[0x40, 8, 0x10, 0, 0, 0, 0, 0]),
            (Server, &[0xa1, 1, 2, 3, 4, 5, 6, 7]),
            (Client, &[0xa2, 33, 127, 0, 0, 0, 0, 0]),
            (Server, &[0xc1, 0, 0, 0, 0, 0, 0, 0]),
            (Client, &[0xa1, 0, 0, 0, 0, 0, 0, 0]),
        ];
        let download: Vec<(Side, &[u8])> = vec![
            (Client, &[0xc6, 8, 0x10, 0, 14, 0, 0, 0]),
            (Server, &[0xa4, 8, 0x10, 0, 127, 0, 0, 0]),
            (Client, &[0x01, 1, 2, 3, 4, 5, 6, 7]),
            (Client, &[0xa1, 1, 2, 3, 4, 5, 6, 7]),
            (Server, &[0xa2, 2, 127, 0, 0, 0, 0, 0]),
            (Client, &[0xc1, 0, 0, 0, 0, 0, 0, 0]),
            (Server, &[0xa1, 0, 0, 0, 0, 0, 0, 0]),
        ];
        assert_eq!(
            transfers(&upload),
            [ended(Direction::Upload, 7, completed(None, Some(0x190)))]
        );
        assert_eq!(
            transfers(&download),
            [ended(Direction::Download, 6, completed(None, Some(14)))]
        );
        // The server has no block transfers and answers in the usual way.
        assert_eq!(
            transfers(&[upload[0], (Server, &[0x4f, 8, 0x10, 0, 5, 0, 0, 0])]),
            [ended(Direction::Upload, 1, completed(Some(&[5]), Some(1)))]
        );
        // Whatever the client asks next starts over, after a pause also when
        // it could be data.
        let answer: &[u8] = &[0x4f, 8, 0x10, 0, 5, 0, 0, 0];
        let mut stuck = upload[..4].to_vec();
        stuck.extend([(Client, READ), (Server, answer)]);
        assert_eq!(transfers(&stuck).len(), 1);
        for (pause, expected) in [(4_000, 0), (6_000, 1)] {
            let mut frames: Vec<_> = (1..)
                .zip(&download[..3])
                .map(|(at, (side, data))| (at, *side, *data))
                .collect();
            frames.push((pause, Client, READ));
            frames.push((pause + 1, Server, answer));
            assert_eq!(timed(&frames).len(), expected);
        }
    }

    #[test]
    fn of_long_contents_only_the_size_is_kept() {
        let mut frames: Vec<(Side, Vec<u8>)> = vec![
            (Client, READ.to_vec()),
            (Server, vec![0x40, 8, 0x10, 0, 0, 0, 0, 0]),
        ];
        let segments = MAX_DATA / 7 + 1;
        for n in 0..segments {
            let command = (n % 2 * 0x10 + usize::from(n + 1 == segments)) as u8;
            frames.push((Client, NEXT[n % 2].to_vec()));
            frames.push((Server, vec![command, 1, 2, 3, 4, 5, 6, 7]));
        }
        let frames: Vec<_> = frames
            .iter()
            .map(|(side, data)| (*side, &data[..]))
            .collect();
        let seen = transfers(&frames);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].outcome, completed(None, Some(segments * 7)));
    }
}
