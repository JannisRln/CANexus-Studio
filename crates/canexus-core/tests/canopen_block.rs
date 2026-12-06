//! Independent block SDO wire vectors and bounded transfer tests.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{
        sdo::{
            block::{
                crc16, decode_control, decode_segment, Ack, BlockSize, Control, End, Error,
                Received, Receiver, Segment, Sender,
            },
            Object, Side,
        },
        NodeId,
    },
};

const OBJECT: Object = Object {
    index: 0x2345,
    subindex: 6,
};

fn size(value: u8) -> BlockSize {
    BlockSize::new(value).unwrap()
}

fn node() -> NodeId {
    NodeId::new(17).unwrap()
}

fn raw(id: u16, bytes: &[u8]) -> CanFrame {
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        bytes.len() as u8,
        bytes,
    )
    .unwrap()
}

#[test]
fn crc_independent_check_value() {
    assert_eq!(crc16(b"123456789"), 0x31c3);
    assert_eq!(crc16(b""), 0);
}

#[test]
fn independent_block_control_wire_vectors() {
    let vectors = [
        (
            Side::Client,
            Control::DownloadRequest {
                object: OBJECT,
                size: Some(0x1234),
                crc: true,
            },
            [0xc6, 0x45, 0x23, 6, 0x34, 0x12, 0, 0],
        ),
        (
            Side::Client,
            Control::DownloadRequest {
                object: OBJECT,
                size: None,
                crc: false,
            },
            [0xc0, 0x45, 0x23, 6, 0, 0, 0, 0],
        ),
        (
            Side::Server,
            Control::DownloadResponse {
                object: OBJECT,
                block_size: size(127),
                crc: true,
            },
            [0xa4, 0x45, 0x23, 6, 127, 0, 0, 0],
        ),
        (
            Side::Client,
            Control::UploadRequest {
                object: OBJECT,
                block_size: size(8),
                crc: true,
                threshold: 4,
            },
            [0xa4, 0x45, 0x23, 6, 8, 4, 0, 0],
        ),
        (
            Side::Server,
            Control::UploadResponse {
                object: OBJECT,
                size: Some(7),
                crc: false,
            },
            [0xc2, 0x45, 0x23, 6, 7, 0, 0, 0],
        ),
        (
            Side::Client,
            Control::UploadStart,
            [0xa3, 0, 0, 0, 0, 0, 0, 0],
        ),
        (
            Side::Server,
            Control::Ack(Ack {
                sequence: 2,
                next_size: size(5),
            }),
            [0xa2, 2, 5, 0, 0, 0, 0, 0],
        ),
        (
            Side::Server,
            Control::End(End {
                unused: 3,
                crc: 0x31c3,
            }),
            [0xcd, 0xc3, 0x31, 0, 0, 0, 0, 0],
        ),
        (Side::Client, Control::EndAck, [0xa1, 0, 0, 0, 0, 0, 0, 0]),
        (
            Side::Server,
            Control::Abort(OBJECT, 0x0504_0004),
            [0x80, 0x45, 0x23, 6, 4, 0, 4, 5],
        ),
    ];
    for (side, control, bytes) in vectors {
        let id = if side == Side::Client { 0x611 } else { 0x591 };
        let encoded = control.encode(node(), side).unwrap();
        assert_eq!(encoded, raw(id, &bytes));
        assert_eq!(
            decode_control(&raw(id, &bytes)),
            Ok(Some((node(), side, control)))
        );
    }
    assert_eq!(
        Control::UploadStart.encode(node(), Side::Server),
        Err(Error::Phase)
    );
}

#[test]
fn phase_disambiguates_last_sequence_from_control_command() {
    let bytes = [0xa2, 2, 5, 0, 0, 0, 0, 0];
    let frame = raw(0x591, &bytes);
    assert_eq!(
        decode_control(&frame).unwrap().unwrap().2,
        Control::Ack(Ack {
            sequence: 2,
            next_size: size(5)
        })
    );
    let segment = Segment {
        sequence: 34,
        last: true,
        bytes: [2, 5, 0, 0, 0, 0, 0],
    };
    assert_eq!(
        decode_segment(&frame),
        Ok(Some((node(), Side::Server, segment)))
    );
    assert_eq!(segment.encode(node(), Side::Server).unwrap(), frame);
    assert_eq!(
        decode_segment(&raw(0x591, &[0x80; 8])),
        Err(Error::Sequence(0))
    );
}

#[test]
fn rejects_invalid_commands_padding_lengths_and_sizes() {
    assert_eq!(BlockSize::new(0), None);
    assert_eq!(BlockSize::new(128), None);
    assert_eq!(
        decode_control(&raw(0x591, &[0xa2, 0, 0, 0, 0, 0, 0, 0])),
        Err(Error::InvalidBlockSize(0))
    );
    assert_eq!(
        decode_control(&raw(0x591, &[0xa2, 128, 5, 0, 0, 0, 0, 0])),
        Err(Error::Sequence(128))
    );
    assert_eq!(
        decode_control(&raw(0x591, &[0xa1, 1, 0, 0, 0, 0, 0, 0])),
        Err(Error::Command(0xa1))
    );
    assert_eq!(
        decode_control(&raw(0x591, &[0xa3, 0, 0, 0, 0, 0, 0, 0])),
        Err(Error::Command(0xa3))
    );
    assert_eq!(decode_control(&raw(0x591, &[0; 7])), Err(Error::Length(7)));
    assert_eq!(decode_control(&raw(0x123, &[0; 8])), Ok(None));
    assert_eq!(
        Control::End(End { unused: 8, crc: 0 }).encode(node(), Side::Client),
        Err(Error::Padding(8))
    );
    assert_eq!(
        Segment {
            sequence: 128,
            last: false,
            bytes: [0; 7]
        }
        .encode(node(), Side::Server),
        Err(Error::Sequence(128))
    );
}

fn exchange(data: &[u8], first_size: u8, crc: bool, drop: Option<(usize, u8)>) -> (u32, u32) {
    let mut sender = Sender::new(data, 4096, size(first_size), crc, 3).unwrap();
    let mut receiver = Receiver::new(4096).unwrap();
    receiver
        .start(size(first_size), Some(data.len() as u32), crc, 3)
        .unwrap();
    let mut block = 0;
    let mut boundary = false;
    for _ in 0..10_000 {
        if let Some(end) = sender.end() {
            assert!(receiver.waiting_end());
            assert!(receiver.completed().is_none());
            receiver.finish(end).unwrap();
            assert_eq!(receiver.completed(), Some(data));
            assert_eq!(sender.acknowledged_bytes(), data.len());
            return (sender.retries(), receiver.retries());
        }
        if sender.waiting_ack() {
            if !boundary {
                // Transport owner detected a missing tail at the idle deadline.
                assert!(!receiver.waiting_end());
            }
            let ack = receiver
                .prepare_ack(size(1 + ((block + 17) % 127) as u8))
                .unwrap();
            receiver.confirm_ack(ack).unwrap();
            sender.acknowledge(ack).unwrap();
            block += 1;
            boundary = false;
            continue;
        }
        let segment = sender.propose(data).unwrap().unwrap();
        assert_eq!(sender.propose(data).unwrap(), None);
        sender.confirm(segment.sequence).unwrap();
        if drop == Some((block, segment.sequence)) {
            continue;
        }
        let encoded = segment.encode(node(), Side::Client).unwrap();
        let decoded = decode_segment(&encoded).unwrap().unwrap().2;
        boundary = receiver.push(decoded).unwrap() == Received::Boundary;
        assert!(receiver.completed().is_none());
    }
    panic!("bounded transfer did not terminate");
}

#[test]
fn round_trips_empty_edges_multiple_blocks_and_maximum_payload() {
    for len in [0, 1, 6, 7, 8, 14, 15, 888, 889, 890, 4096] {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        for first in [1, 2, 17, 127] {
            for crc in [false, true] {
                assert_eq!(exchange(&data, first, crc, None), (0, 0));
            }
        }
    }
}

#[test]
fn retransmits_missing_middle_tail_and_entire_subblock() {
    let data: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    for dropped in [1, 2, 4] {
        assert_eq!(exchange(&data, 4, true, Some((0, dropped))), (1, 1));
    }
    assert_eq!(exchange(&data[..8], 4, true, Some((0, 2))), (1, 1));
    assert_eq!(exchange(&data, 1, false, Some((0, 1))), (1, 1));
}

#[test]
fn confirmed_prefix_is_bounded_and_wrong_confirmations_do_not_advance() {
    let data = [1; 14];
    let mut sender = Sender::new(&data, 14, size(2), false, 1).unwrap();
    let first = sender.propose(&data).unwrap().unwrap();
    assert_eq!(sender.confirm(2), Err(Error::Sequence(2)));
    assert_eq!(sender.acknowledged_bytes(), 0);
    sender.confirm(first.sequence).unwrap();
    assert_eq!(
        sender.acknowledge(Ack {
            sequence: 1,
            next_size: size(2)
        }),
        Err(Error::Phase)
    );
    let second = sender.propose(&data).unwrap().unwrap();
    sender.confirm(second.sequence).unwrap();
    assert_eq!(
        sender.acknowledge(Ack {
            sequence: 3,
            next_size: size(2)
        }),
        Err(Error::Sequence(3))
    );
    sender
        .acknowledge(Ack {
            sequence: 1,
            next_size: size(2),
        })
        .unwrap();
    assert_eq!(sender.acknowledged_bytes(), 7);
    let next = sender.propose(&data).unwrap().unwrap();
    assert_eq!(next.sequence, 1);
    assert!(next.last);
    sender.confirm(next.sequence).unwrap();
    assert_eq!(
        sender.acknowledge(Ack {
            sequence: 0,
            next_size: size(2)
        }),
        Err(Error::RetryLimit)
    );
    assert!(sender.end().is_none());
    assert_eq!(sender.acknowledged_bytes(), 7);
}

#[test]
fn receiver_retry_budget_and_capacity_are_enforced() {
    let mut receiver = Receiver::new(7).unwrap();
    receiver.start(size(2), None, false, 1).unwrap();
    let ack = receiver.prepare_ack(size(2)).unwrap();
    assert_eq!(ack.sequence, 0);
    receiver.confirm_ack(ack).unwrap();
    assert_eq!(receiver.prepare_ack(size(2)), Err(Error::RetryLimit));
    receiver.start(size(2), Some(7), false, 0).unwrap();
    let segment = Segment {
        sequence: 1,
        last: false,
        bytes: [0; 7],
    };
    assert_eq!(receiver.push(segment), Ok(Received::Progress));
    assert_eq!(receiver.push(segment), Ok(Received::Ignored));
    assert_eq!(
        receiver.push(Segment {
            sequence: 2,
            ..segment
        }),
        Err(Error::Capacity)
    );
    assert_eq!(receiver.completed(), None);
    assert_eq!(
        receiver.start(size(1), Some(8), false, 0),
        Err(Error::Capacity)
    );
}

fn receiver_at_end(crc: bool, declared: Option<u32>) -> Receiver {
    let mut receiver = Receiver::new(7).unwrap();
    receiver.start(size(1), declared, crc, 0).unwrap();
    receiver
        .push(Segment {
            sequence: 1,
            last: true,
            bytes: [1, 2, 3, 0, 0, 0, 0],
        })
        .unwrap();
    let ack = receiver.prepare_ack(size(1)).unwrap();
    assert_eq!(
        receiver.confirm_ack(Ack { sequence: 0, ..ack }),
        Err(Error::Phase)
    );
    receiver.confirm_ack(ack).unwrap();
    receiver
}

#[test]
fn final_validation_never_exposes_unverified_bytes() {
    let mut receiver = receiver_at_end(true, Some(3));
    assert_eq!(
        receiver.finish(End { unused: 4, crc: 0 }),
        Err(Error::Crc {
            expected: crc16(&[1, 2, 3]),
            actual: 0
        })
    );
    assert_eq!(receiver.completed(), None);
    let mut receiver = receiver_at_end(false, Some(3));
    assert_eq!(
        receiver.finish(End { unused: 4, crc: 1 }),
        Err(Error::UnexpectedCrc)
    );
    assert_eq!(receiver.completed(), None);
    let mut receiver = receiver_at_end(false, Some(3));
    assert_eq!(receiver.finish(End { unused: 3, crc: 0 }), Err(Error::Size));
    assert_eq!(receiver.completed(), None);
    let mut receiver = receiver_at_end(false, None);
    assert_eq!(
        receiver.finish(End { unused: 8, crc: 0 }),
        Err(Error::Padding(8))
    );
    assert_eq!(receiver.completed(), None);
    let mut receiver = receiver_at_end(true, Some(3));
    receiver
        .finish(End {
            unused: 4,
            crc: crc16(&[1, 2, 3]),
        })
        .unwrap();
    assert_eq!(receiver.completed(), Some(&[1, 2, 3][..]));
    assert_eq!(
        receiver.start(size(1), Some(8), true, 0),
        Err(Error::Capacity)
    );
    assert_eq!(receiver.completed(), None);
}
