use canexus_core::{
    event::{
        ethernet::{EthernetFrame, EthernetFrameError, FcsPresence, FcsStatus, TypeOrLength},
        ChannelId, EventDirection, Observed, RawEventId,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

fn frame(tags: &[(u16, u16)], field: u16, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xff; 6];
    bytes.extend_from_slice(&[0x02, 0, 0, 0, 0, 1]);
    for &(tpid, tci) in tags {
        bytes.extend_from_slice(&tpid.to_be_bytes());
        bytes.extend_from_slice(&tci.to_be_bytes());
    }
    bytes.extend_from_slice(&field.to_be_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

#[test]
fn ethernet_ii_preserves_jumbo_payload_and_borrowed_storage() {
    let payload = vec![0x5a; 9000];
    let bytes = frame(&[], 0x86dd, &payload);
    let parsed = EthernetFrame::parse(&bytes, FcsPresence::Absent).unwrap();
    assert_eq!(parsed.destination().octets(), [0xff; 6]);
    assert!(parsed.destination().is_group());
    assert!(parsed.destination().is_broadcast());
    assert_eq!(parsed.source().octets(), [2, 0, 0, 0, 0, 1]);
    assert!(parsed.source().is_locally_administered());
    assert!(!parsed.source().is_group());
    assert!(!parsed.source().is_broadcast());
    assert_eq!(parsed.type_or_length(), TypeOrLength::EtherType(0x86dd));
    assert_eq!(parsed.header(), &bytes[..14]);
    assert_eq!(parsed.payload(), payload);
    assert_eq!(parsed.payload().as_ptr(), bytes[14..].as_ptr());
    assert_eq!(parsed.raw_bytes().as_ptr(), bytes.as_ptr());
    assert_eq!(parsed.raw_bytes(), bytes);
    assert_eq!(parsed.vlan_tags().len(), 0);
    assert_eq!(parsed.padding(), None);
    assert_eq!(parsed.fcs(), None);
    assert_eq!(parsed.verify_fcs(), FcsStatus::NotCaptured);
}

#[test]
fn vlan_tags_preserve_order_bitfields_and_inner_type() {
    let bytes = frame(&[(0x88a8, 0xb123), (0x8100, 0x0fff)], 0x0800, &[7; 128]);
    let parsed = EthernetFrame::parse(&bytes, FcsPresence::Absent).unwrap();
    let mut tags = parsed.vlan_tags();
    assert_eq!(tags.len(), 2);
    let outer = tags.next().unwrap();
    assert_eq!(outer.tpid(), 0x88a8);
    assert_eq!(outer.tci(), 0xb123);
    assert_eq!(outer.priority(), 5);
    assert!(outer.drop_eligible());
    assert_eq!(outer.vlan_id(), 0x123);
    let inner = tags.next().unwrap();
    assert_eq!(inner.tpid(), 0x8100);
    assert_eq!(inner.priority(), 0);
    assert!(!inner.drop_eligible());
    assert_eq!(inner.vlan_id(), 4095);
    assert_eq!(tags.next(), None);
    assert_eq!(parsed.header().len(), 22);
    assert_eq!(parsed.type_or_length(), TypeOrLength::EtherType(0x0800));
    assert_eq!(parsed.payload(), &[7; 128]);
    assert_eq!(parsed.payload().as_ptr(), bytes[22..].as_ptr());
}

#[test]
fn length_field_separates_client_data_padding_and_fcs() {
    let mut bytes = frame(&[(0x8100, 0)], 3, &[1, 2, 3, 0, 0]);
    bytes.extend_from_slice(&[4, 5, 6, 7]);
    let parsed = EthernetFrame::parse(&bytes, FcsPresence::Present).unwrap();
    assert_eq!(parsed.type_or_length(), TypeOrLength::Length(3));
    assert_eq!(parsed.payload(), &[1, 2, 3]);
    assert_eq!(parsed.padding(), Some(&[0, 0][..]));
    assert_eq!(parsed.fcs(), Some(&[4, 5, 6, 7][..]));
    assert_eq!(parsed.vlan_tags().next().unwrap().vlan_id(), 0);
    assert_eq!(parsed.raw_bytes(), bytes);
    assert_eq!(parsed.payload().as_ptr(), bytes[18..].as_ptr());
}

#[test]
fn type_length_boundaries_and_unknown_ether_types_are_explicit() {
    for length in [0_u16, 1, 1500] {
        let data = vec![0x42; usize::from(length)];
        let bytes = frame(&[], length, &data);
        let parsed = EthernetFrame::parse(&bytes, FcsPresence::Absent).unwrap();
        assert_eq!(parsed.type_or_length(), TypeOrLength::Length(length));
        assert_eq!(parsed.payload(), data);
        assert_eq!(parsed.padding(), Some(&[][..]));
    }
    for field in 1501..=1535 {
        let bytes = frame(&[], field, &[]);
        assert_eq!(
            EthernetFrame::parse(&bytes, FcsPresence::Absent),
            Err(EthernetFrameError::ReservedTypeLength(field))
        );
    }
    for field in [1536, 0x9100, 0xffff] {
        let bytes = frame(&[], field, &[]);
        let parsed = EthernetFrame::parse(&bytes, FcsPresence::Absent).unwrap();
        assert_eq!(parsed.type_or_length(), TypeOrLength::EtherType(field));
        assert!(parsed.payload().is_empty());
        assert_eq!(parsed.padding(), None);
        assert_eq!(parsed.vlan_tags().len(), 0);
    }
}

#[test]
fn every_short_header_prefix_is_rejected_without_panicking() {
    let bytes = frame(&[(0x88a8, 1), (0x8100, 2)], 0x0800, &[]);
    for end in 0..bytes.len() {
        let required = if end < 14 {
            14
        } else if end < 18 {
            18
        } else {
            22
        };
        assert_eq!(
            EthernetFrame::parse(&bytes[..end], FcsPresence::Absent),
            Err(EthernetFrameError::TruncatedHeader {
                required,
                available: end,
            })
        );
    }
    assert!(EthernetFrame::parse(&bytes, FcsPresence::Absent).is_ok());
}

#[test]
fn excessive_vlan_nesting_is_rejected_at_the_recognized_tpid() {
    let bytes = frame(
        &[(0x88a8, 1), (0x8100, 2), (0x8100, 3)],
        0x0800,
        &[],
    );
    for input in [&bytes[..22], &bytes[..]] {
        assert_eq!(
            EthernetFrame::parse(input, FcsPresence::Absent),
            Err(EthernetFrameError::TooManyVlanTags)
        );
    }
}

#[test]
fn truncated_length_and_fcs_never_borrow_outside_captured_data() {
    let bytes = frame(&[], 5, &[1, 2, 3, 4]);
    assert_eq!(
        EthernetFrame::parse(&bytes, FcsPresence::Absent),
        Err(EthernetFrameError::TruncatedPayload {
            declared: 5,
            available: 4,
        })
    );
    assert_eq!(
        EthernetFrame::parse(&bytes, FcsPresence::Present),
        Err(EthernetFrameError::TruncatedPayload {
            declared: 5,
            available: 0,
        })
    );
    for end in 0..4 {
        assert_eq!(
            EthernetFrame::parse(&bytes[..end], FcsPresence::Present),
            Err(EthernetFrameError::MissingFcs)
        );
    }
    assert_eq!(
        EthernetFrame::parse(&bytes[..17], FcsPresence::Present),
        Err(EthernetFrameError::TruncatedHeader {
            required: 14,
            available: 13,
        })
    );
}

#[test]
fn crc_checks_known_untagged_and_tagged_padded_vectors() {
    // Independent CRC-32 vectors calculated with Python zlib.crc32.
    let payload: Vec<u8> = (0..46).collect();
    let mut bytes = frame(&[], 0x0800, &payload);
    bytes.extend_from_slice(&[0x1e, 0xb9, 0x56, 0x87]);
    let parsed = EthernetFrame::parse(&bytes, FcsPresence::Present).unwrap();
    assert_eq!(parsed.verify_fcs(), FcsStatus::Valid);
    assert_eq!(parsed.payload(), payload);
    let without_fcs = EthernetFrame::parse(&bytes, FcsPresence::Absent).unwrap();
    assert_eq!(without_fcs.verify_fcs(), FcsStatus::NotCaptured);
    assert_eq!(without_fcs.payload().len(), 50);

    let mut padded = vec![0; 38];
    padded[..3].copy_from_slice(&[1, 2, 3]);
    let mut tagged = frame(&[(0x88a8, 0xb123), (0x8100, 0)], 3, &padded);
    tagged.extend_from_slice(&[0x3c, 0x66, 0xa8, 0x42]);
    let parsed = EthernetFrame::parse(&tagged, FcsPresence::Present).unwrap();
    assert_eq!(parsed.verify_fcs(), FcsStatus::Valid);
    assert_eq!(parsed.padding().unwrap().len(), 35);
    // Each bit in the entire supplied frame contributes to the check.
    for index in 0..tagged.len() {
        for bit in 0..8 {
            let mut corrupted = tagged.clone();
            corrupted[index] ^= 1 << bit;
            if let Ok(parsed) = EthernetFrame::parse(&corrupted, FcsPresence::Present) {
                assert_eq!(parsed.verify_fcs(), FcsStatus::Invalid);
            }
        }
    }
}

#[test]
fn borrowed_ethernet_frame_fits_existing_observation_envelope() {
    let bytes = frame(&[], 0x0800, &[0x77; 1514]);
    let observed = Observed {
        id: RawEventId {
            source: SourceId::new(8),
            sequence: 17,
        },
        channel: ChannelId::new(4),
        timestamp: EventTimestamp::new(
            123,
            ClockDomainId::new(9),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: EthernetFrame::parse(&bytes, FcsPresence::Absent).unwrap(),
    };
    assert_eq!(observed.id.source, SourceId::new(8));
    assert_eq!(observed.id.sequence, 17);
    assert_eq!(observed.channel, ChannelId::new(4));
    assert_eq!(observed.timestamp.ticks, 123);
    assert_eq!(observed.timestamp.domain, ClockDomainId::new(9));
    assert_eq!(observed.timestamp.quality, TimestampQuality::Uncorrelated);
    assert_eq!(observed.direction, EventDirection::Rx);
    assert_eq!(observed.value.payload().len(), 1514);
    assert_eq!(observed.value.payload().as_ptr(), bytes[14..].as_ptr());
}
