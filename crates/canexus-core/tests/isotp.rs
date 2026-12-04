use canexus_core::can::isotp::{
    decode, Addressing, FlowControl, FlowStatus, Outcome, ParseError, Pci, Progress, ReceiveError,
    Receiver, SeparationTime,
};
use canexus_core::can::{payload_len_from_dlc, CanFrame, CanFrameFlags, CanId};

fn id() -> CanId {
    CanId::standard(0x700).unwrap()
}

fn frame(flags: CanFrameFlags, data: &[u8]) -> CanFrame {
    let dlc = (0..=15)
        .find(|&dlc| payload_len_from_dlc(flags.format, dlc) == Some(data.len() as u8))
        .unwrap();
    CanFrame::new(id(), flags, dlc, data).unwrap()
}

fn classic(data: &[u8]) -> CanFrame {
    frame(CanFrameFlags::CLASSIC, data)
}

fn fd(data: &[u8]) -> CanFrame {
    frame(CanFrameFlags::FD, data)
}

#[test]
fn single_frames_trim_padding_and_validate_length_encoding() {
    assert_eq!(
        decode(&classic(&[2, 0x22, 0x01, 0xaa]), Addressing::Normal),
        Ok(Pci::Single(&[0x22, 0x01]))
    );
    assert_eq!(
        decode(&fd(&[1, 0x42]), Addressing::Normal),
        Ok(Pci::Single(&[0x42]))
    );
    let mut long = [0xaa; 64];
    long[0] = 0;
    long[1] = 62;
    assert_eq!(
        decode(&fd(&long), Addressing::Normal),
        Ok(Pci::Single(&long[2..]))
    );
    long[0] = 1;
    assert_eq!(
        decode(&fd(&long), Addressing::Normal),
        Err(ParseError::InvalidSingleLength)
    );
    long[0] = 0;
    long[1] = 63;
    assert_eq!(
        decode(&fd(&long), Addressing::Normal),
        Err(ParseError::InvalidSingleLength)
    );
    for data in [&[0][..], &[4, 1, 2][..], &[0, 1, 2][..]] {
        assert_eq!(
            decode(&classic(data), Addressing::Normal),
            Err(ParseError::InvalidSingleLength)
        );
    }
}

#[test]
fn address_prefix_and_remote_frames_are_explicit() {
    let input = classic(&[0xa1, 2, 0x22, 0x01]);
    assert_eq!(
        decode(&input, Addressing::Prefix(0xa1)),
        Ok(Pci::Single(&[0x22, 0x01]))
    );
    assert_eq!(
        decode(&input, Addressing::Prefix(0xa2)),
        Err(ParseError::AddressMismatch)
    );
    let remote = CanFrame::new(
        id(),
        CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        },
        8,
        &[],
    )
    .unwrap();
    assert_eq!(
        decode(&remote, Addressing::Normal),
        Err(ParseError::RemoteFrame)
    );
    assert_eq!(
        decode(&classic(&[0xa1]), Addressing::Prefix(0xa1)),
        Err(ParseError::Truncated)
    );
}

#[test]
fn first_frame_short_and_extended_lengths_are_validated() {
    let normal = classic(&[0x1f, 0xff, 1, 2, 3, 4, 5, 6]);
    assert_eq!(
        decode(&normal, Addressing::Normal),
        Ok(Pci::First {
            total_len: 4095,
            data: &[1, 2, 3, 4, 5, 6],
        })
    );
    let extended = classic(&[0x10, 0, 0, 0, 0x10, 0, 1, 2]);
    assert_eq!(
        decode(&extended, Addressing::Normal),
        Ok(Pci::First {
            total_len: 4096,
            data: &[1, 2],
        })
    );
    for data in [
        &[0x10, 7, 1, 2, 3, 4, 5, 6][..],
        &[0x10, 8, 1, 2][..],
        &[0x10, 0, 0, 0, 0x0f, 0xff, 1, 2][..],
    ] {
        assert_eq!(
            decode(&classic(data), Addressing::Normal),
            Err(ParseError::InvalidFirstLength)
        );
    }
    let mut long = [0; 64];
    long[0] = 0x10;
    long[1] = 62;
    assert_eq!(
        decode(&fd(&long), Addressing::Normal),
        Err(ParseError::InvalidFirstLength)
    );
    long[1] = 63;
    assert_eq!(
        decode(&fd(&long), Addressing::Normal),
        Ok(Pci::First {
            total_len: 63,
            data: &long[2..],
        })
    );
}

#[test]
fn flow_control_preserves_status_block_size_and_reserved_timing() {
    for (wire, expected) in [
        (0, SeparationTime::Milliseconds(0)),
        (0x7f, SeparationTime::Milliseconds(127)),
        (0x80, SeparationTime::Reserved(0x80)),
        (0xf0, SeparationTime::Reserved(0xf0)),
        (0xf1, SeparationTime::Microseconds(100)),
        (0xf9, SeparationTime::Microseconds(900)),
        (0xfa, SeparationTime::Reserved(0xfa)),
        (0xff, SeparationTime::Reserved(0xff)),
    ] {
        assert_eq!(SeparationTime::from_wire(wire), expected);
    }
    for (header, status) in [
        (0x30, FlowStatus::ContinueToSend),
        (0x31, FlowStatus::Wait),
        (0x32, FlowStatus::Overflow),
    ] {
        assert_eq!(
            decode(&classic(&[header, 4, 0xf1, 0xaa]), Addressing::Normal),
            Ok(Pci::FlowControl(FlowControl {
                status,
                block_size: 4,
                separation_time: SeparationTime::Microseconds(100),
            }))
        );
    }
    assert_eq!(
        decode(&classic(&[0x33, 0, 0]), Addressing::Normal),
        Err(ParseError::InvalidFlowStatus(3))
    );
    assert_eq!(
        decode(&classic(&[0x30, 0]), Addressing::Normal),
        Err(ParseError::Truncated)
    );
}

#[test]
fn classic_reassembly_wraps_sequence_and_trims_final_padding() {
    let mut buffer = [0; 121];
    let mut receiver = Receiver::new(id(), Addressing::Normal, &mut buffer);
    assert_eq!(
        receiver.push(&classic(&[0x10, 121, 0, 1, 2, 3, 4, 5])),
        Ok(Outcome::InProgress {
            progress: Progress {
                received: 6,
                total: 121,
            },
            interrupted: false,
        })
    );
    for index in 0..16 {
        let start = 6 + index * 7;
        let mut data = [0; 8];
        data[0] = 0x20 | ((index + 1) as u8 & 0xf);
        for (offset, byte) in data[1..].iter_mut().enumerate() {
            *byte = (start + offset) as u8;
        }
        assert_eq!(
            receiver.push(&classic(&data)),
            Ok(Outcome::InProgress {
                progress: Progress {
                    received: start + 7,
                    total: 121,
                },
                interrupted: false,
            })
        );
    }
    let expected: Vec<u8> = (0..121).collect();
    assert_eq!(
        receiver.push(&classic(&[0x21, 118, 119, 120, 0xaa, 0xaa, 0xaa, 0xaa])),
        Ok(Outcome::Complete {
            data: &expected,
            interrupted: false,
        })
    );
    assert_eq!(receiver.progress(), None);
}

#[test]
fn fd_reassembly_accepts_a_short_final_frame_and_rejects_format_changes() {
    let mut buffer = [0; 65];
    let mut receiver = Receiver::new(id(), Addressing::Normal, &mut buffer);
    let mut first = [0x55; 64];
    first[0] = 0x10;
    first[1] = 65;
    let input = fd(&first);
    assert!(matches!(
        receiver.push(&input),
        Ok(Outcome::InProgress { .. })
    ));
    let mut expected = [0x55; 65];
    expected[62..].copy_from_slice(&[1, 2, 3]);
    assert_eq!(
        receiver.push(&fd(&[0x21, 1, 2, 3])),
        Ok(Outcome::Complete {
            data: &expected,
            interrupted: false,
        })
    );
    assert!(receiver.push(&input).is_ok());
    assert_eq!(
        receiver.push(&classic(&[0x21, 1, 2, 3])),
        Err(ReceiveError::FrameFormatChanged)
    );
    assert_eq!(receiver.progress(), None);
}

#[test]
fn route_isolation_and_flow_control_do_not_disturb_reassembly() {
    let mut buffer = [0; 16];
    let mut receiver = Receiver::new(id(), Addressing::Prefix(0xaa), &mut buffer);
    let first = classic(&[0xaa, 0x10, 8, 1, 2, 3, 4, 5]);
    assert!(receiver.push(&first).is_ok());
    let other_id = CanFrame::new(
        CanId::extended(0x700).unwrap(),
        CanFrameFlags::CLASSIC,
        5,
        &[0xaa, 0x21, 6, 7, 8],
    )
    .unwrap();
    assert_eq!(receiver.push(&other_id), Ok(Outcome::Ignored));
    assert_eq!(
        receiver.push(&classic(&[0xbb, 0x21, 6, 7, 8])),
        Ok(Outcome::Ignored)
    );
    assert_eq!(
        receiver.push(&classic(&[0xaa, 0x30, 0, 0])),
        Ok(Outcome::FlowControl(FlowControl {
            status: FlowStatus::ContinueToSend,
            block_size: 0,
            separation_time: SeparationTime::Milliseconds(0),
        }))
    );
    assert_eq!(
        receiver.push(&classic(&[0xaa, 0x21, 6, 7, 8])),
        Ok(Outcome::Complete {
            data: &[1, 2, 3, 4, 5, 6, 7, 8],
            interrupted: false,
        })
    );
}

#[test]
fn errors_discard_partial_messages_and_new_starts_report_interruption() {
    let mut buffer = [0; 32];
    let mut receiver = Receiver::new(id(), Addressing::Normal, &mut buffer);
    let first = classic(&[0x10, 20, 1, 2, 3, 4, 5, 6]);
    assert_eq!(
        receiver.push(&classic(&[0x21, 1])),
        Err(ReceiveError::UnexpectedConsecutive)
    );
    assert!(receiver.push(&first).is_ok());
    assert_eq!(
        receiver.push(&classic(&[0x22, 7, 8, 9, 10, 11, 12, 13])),
        Err(ReceiveError::Sequence {
            expected: 1,
            actual: 2,
        })
    );
    assert_eq!(receiver.progress(), None);
    assert!(receiver.push(&first).is_ok());
    assert_eq!(
        receiver.push(&classic(&[0x21, 7, 8])),
        Err(ReceiveError::InvalidConsecutiveLength)
    );
    assert_eq!(receiver.progress(), None);
    assert!(receiver.push(&first).is_ok());
    assert_eq!(
        receiver.push(&classic(&[0x40, 0])),
        Err(ReceiveError::Frame(ParseError::InvalidPci(4)))
    );
    assert_eq!(receiver.progress(), None);
    assert!(receiver.push(&first).is_ok());
    assert_eq!(
        receiver.push(&first),
        Ok(Outcome::InProgress {
            progress: Progress {
                received: 6,
                total: 20,
            },
            interrupted: true,
        })
    );
    assert_eq!(
        receiver.push(&classic(&[1, 0x55])),
        Ok(Outcome::Complete {
            data: &[0x55],
            interrupted: true,
        })
    );
    assert!(receiver.push(&first).is_ok());
    assert_eq!(
        receiver.reset(),
        Some(Progress {
            received: 6,
            total: 20,
        })
    );
    assert_eq!(receiver.reset(), None);
    assert_eq!(
        receiver.push(&classic(&[0x21, 1])),
        Err(ReceiveError::UnexpectedConsecutive)
    );
}

#[test]
fn declared_size_is_checked_before_copying_or_allocating() {
    let mut buffer = [0x77; 7];
    {
        let mut receiver = Receiver::new(id(), Addressing::Normal, &mut buffer);
        assert_eq!(
            receiver.push(&classic(&[0x10, 8, 1, 2, 3, 4, 5, 6])),
            Err(ReceiveError::Capacity {
                required: 8,
                available: 7,
            })
        );
        assert_eq!(
            receiver.push(&classic(&[0x10, 0, 0xff, 0xff, 0xff, 0xff, 1, 2])),
            Err(ReceiveError::Capacity {
                required: u32::MAX,
                available: 7,
            })
        );
        assert_eq!(
            receiver.push(&fd(&[0, 10, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10])),
            Err(ReceiveError::Capacity {
                required: 10,
                available: 7,
            })
        );
        assert_eq!(receiver.progress(), None);
    }
    assert_eq!(buffer, [0x77; 7]);
}

#[test]
fn every_pci_octet_and_legal_wire_length_can_be_inspected_without_panicking() {
    for flags in [CanFrameFlags::CLASSIC, CanFrameFlags::FD] {
        for dlc in 0..=15 {
            let Some(length) = payload_len_from_dlc(flags.format, dlc) else {
                continue;
            };
            for header in 0..=u8::MAX {
                let mut bytes = [0; 64];
                bytes[0] = header;
                bytes[1] = header;
                let input = CanFrame::new(id(), flags, dlc, &bytes[..usize::from(length)]).unwrap();
                let _ = decode(&input, Addressing::Normal);
                let _ = decode(&input, Addressing::Prefix(header));
            }
        }
    }
}

#[test]
fn extended_length_message_reassembles_across_multiple_sequence_wraps() {
    let expected: Vec<u8> = (0..4096).map(|index| (index % 251) as u8).collect();
    let mut buffer = [0; 4096];
    let mut receiver = Receiver::new(id(), Addressing::Normal, &mut buffer);
    let first = classic(&[0x10, 0, 0, 0, 0x10, 0, expected[0], expected[1]]);
    assert_eq!(
        receiver.push(&first),
        Ok(Outcome::InProgress {
            progress: Progress {
                received: 2,
                total: 4096,
            },
            interrupted: false,
        })
    );
    let mut completed = false;
    for (index, chunk) in expected[2..].chunks(7).enumerate() {
        let mut bytes = [0; 8];
        bytes[0] = 0x20 | ((index + 1) as u8 & 0x0f);
        bytes[1..=chunk.len()].copy_from_slice(chunk);
        let input = classic(&bytes[..=chunk.len()]);
        let received = 2 + index * 7 + chunk.len();
        match receiver.push(&input).unwrap() {
            Outcome::InProgress {
                progress,
                interrupted,
            } => {
                assert!(!interrupted);
                assert_eq!(
                    progress,
                    Progress {
                        received,
                        total: 4096,
                    }
                );
                assert!(received < expected.len());
            }
            Outcome::Complete { data, interrupted } => {
                assert!(!interrupted);
                assert_eq!(received, expected.len());
                assert_eq!(data, expected.as_slice());
                completed = true;
            }
            outcome => panic!("unexpected outcome: {outcome:?}"),
        }
    }
    assert!(completed);
    assert_eq!(receiver.progress(), None);
}

#[test]
fn fd_consecutive_frames_cannot_exceed_first_frame_wire_length() {
    let mut buffer = [0; 20];
    let mut receiver = Receiver::new(id(), Addressing::Normal, &mut buffer);
    let first = fd(&[0x10, 20, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    assert!(receiver.push(&first).is_ok());
    let mut oversized = [0; 16];
    oversized[0] = 0x21;
    assert_eq!(
        receiver.push(&fd(&oversized)),
        Err(ReceiveError::InvalidConsecutiveLength)
    );
    assert_eq!(receiver.progress(), None);
    assert!(receiver.push(&first).is_ok());
    assert_eq!(
        receiver.push(&fd(&[0x21, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 0])),
        Ok(Outcome::Complete {
            data: &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20],
            interrupted: false,
        })
    );
}
