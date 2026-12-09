//! Scalar conversion and compiled CANopen PDO integration fixtures.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    virtual_can::{VirtualCanAdapter, VirtualCanFixture},
    SourceId,
};
use canexus_plugin_canopen::canopen::{
    dictionary::{
        Access, Address, DataType, Dictionary, DictionaryError, Entry, PdoAccess, Value,
        ValueError, Width,
    },
    pdo::{DecodeError, Descriptor, EncodeError, Kind, Mapping, MappingError, Number, Route},
    NodeId,
};
use std::time::Duration;

const SPEED: Address = Address::new(0x2000, 1);
const STATUS: Address = Address::new(0x2000, 2);
const COUNTER: Address = Address::new(0x2001, 0);
const VOLTAGE: Address = Address::new(0x2002, 0);

fn entry(address: Address, data_type: DataType, pdo: PdoAccess) -> Entry {
    Entry {
        address,
        data_type,
        access: Access::ReadWrite,
        pdo,
    }
}

fn dictionary() -> Dictionary {
    Dictionary::new(
        vec![
            entry(COUNTER, DataType::Unsigned(Width::Bits32), PdoAccess::Both),
            entry(STATUS, DataType::Boolean, PdoAccess::Both),
            entry(VOLTAGE, DataType::Real32, PdoAccess::Transmit),
            entry(SPEED, DataType::Signed(Width::Bits24), PdoAccess::Both),
        ],
        4,
    )
    .unwrap()
}

fn word(address: Address, bits: u8) -> u32 {
    (u32::from(address.index) << 16) | (u32::from(address.subindex) << 8) | u32::from(bits)
}

fn route(kind: Kind) -> Route {
    Route::predefined(
        SourceId::new(1),
        ChannelId::new(2),
        NodeId::new(3).unwrap(),
        kind,
        Number::new(1).unwrap(),
    )
    .unwrap()
}

fn frame(id: CanId, data: &[u8]) -> CanFrame {
    CanFrame::new(id, CanFrameFlags::CLASSIC, data.len() as u8, data).unwrap()
}

fn observed(route: Route, value: CanFrame) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: route.source,
            sequence: 77,
        },
        channel: route.channel,
        timestamp: EventTimestamp::new(
            123,
            ClockDomainId::new(9),
            TimestampResolution::new(125, 2).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value,
    }
}

#[test]
fn integer_widths_round_trip_boundaries_without_truncation() {
    for width in [
        Width::Bits8,
        Width::Bits16,
        Width::Bits24,
        Width::Bits32,
        Width::Bits40,
        Width::Bits48,
        Width::Bits56,
        Width::Bits64,
    ] {
        let shift = 64 - width.bits();
        let unsigned_max = u64::MAX >> shift;
        let signed_min = i64::MIN >> shift;
        let signed_max = i64::MAX >> shift;
        let unsigned = DataType::Unsigned(width);
        let signed = DataType::Signed(width);
        for value in [0, 1, unsigned_max] {
            let encoded = unsigned.encode(Value::Unsigned(value)).unwrap();
            assert_eq!(encoded.bytes().len(), usize::from(width.bytes()));
            assert_eq!(unsigned.decode(encoded.bytes()), Ok(Value::Unsigned(value)));
        }
        for value in [signed_min, -1, 0, 1, signed_max] {
            let encoded = signed.encode(Value::Signed(value)).unwrap();
            assert_eq!(encoded.bytes().len(), usize::from(width.bytes()));
            assert_eq!(signed.decode(encoded.bytes()), Ok(Value::Signed(value)));
        }
        if width != Width::Bits64 {
            assert_eq!(
                unsigned.encode(Value::Unsigned(unsigned_max + 1)),
                Err(ValueError::OutOfRange)
            );
            assert_eq!(
                signed.encode(Value::Signed(signed_min - 1)),
                Err(ValueError::OutOfRange)
            );
            assert_eq!(
                signed.encode(Value::Signed(signed_max + 1)),
                Err(ValueError::OutOfRange)
            );
        }
    }
}

#[test]
fn independent_scalar_wire_vectors_and_type_codes() {
    let cases: &[(u16, &[u8], Value)] = &[
        (0x01, &[1], Value::Boolean(true)),
        (0x02, &[0x80], Value::Signed(-128)),
        (0x03, &[0xfe, 0xff], Value::Signed(-2)),
        (0x04, &[0, 0, 0, 0x80], Value::Signed(i64::from(i32::MIN))),
        (0x05, &[0xff], Value::Unsigned(255)),
        (0x06, &[0x34, 0x12], Value::Unsigned(0x1234)),
        (
            0x07,
            &[0x78, 0x56, 0x34, 0x12],
            Value::Unsigned(0x1234_5678),
        ),
        (0x08, &[0, 0, 0x80, 0x3f], Value::Real32Bits(0x3f80_0000)),
        (0x10, &[0, 0, 0x80], Value::Signed(-8_388_608)),
        (
            0x11,
            &[0, 0, 0, 0, 0, 0, 0, 0x80],
            Value::Real64Bits(0x8000_0000_0000_0000),
        ),
        (0x12, &[0xff; 5], Value::Signed(-1)),
        (0x13, &[0xff; 6], Value::Signed(-1)),
        (0x14, &[0xff; 7], Value::Signed(-1)),
        (0x15, &[0xff; 8], Value::Signed(-1)),
        (0x16, &[0x56, 0x34, 0x12], Value::Unsigned(0x12_3456)),
        (0x18, &[0xff; 5], Value::Unsigned(0xff_ffff_ffff)),
        (0x19, &[0xff; 6], Value::Unsigned(0xffff_ffff_ffff)),
        (0x1a, &[0xff; 7], Value::Unsigned(0xff_ffff_ffff_ffff)),
        (0x1b, &[0xff; 8], Value::Unsigned(u64::MAX)),
    ];
    for &(code, bytes, value) in cases {
        let data_type = DataType::from_code(code).unwrap();
        assert_eq!(data_type.decode(bytes), Ok(value));
        assert_eq!(data_type.encode(value).unwrap().bytes(), bytes);
    }
    for code in [0, 9, 0x0a, 0x0b, 0x0c, 0x0d, 0x0f, 0xffff] {
        assert_eq!(DataType::from_code(code), None);
    }
}

#[test]
fn scalar_errors_and_float_bit_patterns_are_explicit() {
    for bits in [0, 0x8000_0000, 0x7f80_0000, 0x7fc0_1234, 0x7f80_0001] {
        let value = Value::Real32Bits(bits);
        assert_eq!(DataType::Real32.decode(&bits.to_le_bytes()), Ok(value));
        assert_eq!(
            DataType::Real32.encode(value).unwrap().bytes(),
            bits.to_le_bytes()
        );
    }
    for bits in [0, 0x8000_0000_0000_0000, 0x7ff8_0000_0000_1234] {
        let value = Value::Real64Bits(bits);
        assert_eq!(DataType::Real64.decode(&bits.to_le_bytes()), Ok(value));
        assert_eq!(
            DataType::Real64.encode(value).unwrap().bytes(),
            bits.to_le_bytes()
        );
    }
    assert_eq!(
        DataType::Boolean.decode(&[2]),
        Err(ValueError::InvalidBoolean(2))
    );
    assert_eq!(
        DataType::Boolean.decode(&[]),
        Err(ValueError::Length {
            expected: 1,
            actual: 0,
        })
    );
    assert_eq!(
        DataType::Real32.decode(&[0; 8]),
        Err(ValueError::Length {
            expected: 4,
            actual: 8,
        })
    );
    assert_eq!(
        DataType::Signed(Width::Bits16).encode(Value::Unsigned(1)),
        Err(ValueError::TypeMismatch)
    );
}

#[test]
fn dictionary_sorts_and_rejects_ambiguous_addresses() {
    let dictionary = dictionary();
    let addresses: Vec<_> = dictionary.entries().iter().map(|e| e.address).collect();
    assert_eq!(addresses, [SPEED, STATUS, COUNTER, VOLTAGE]);
    assert_eq!(
        dictionary.get(SPEED).unwrap().data_type,
        DataType::Signed(Width::Bits24)
    );
    assert!(dictionary.get(Address::new(SPEED.index, 0)).is_none());
    let item = *dictionary.get(SPEED).unwrap();
    assert_eq!(
        Dictionary::new(vec![item, item], 2).err(),
        Some(DictionaryError::Duplicate(SPEED))
    );
    assert_eq!(
        Dictionary::new(vec![item], 0).err(),
        Some(DictionaryError::CapacityExceeded)
    );
    let invalid = Address::new(0, 7);
    assert_eq!(
        Dictionary::new(vec![entry(invalid, DataType::Boolean, PdoAccess::None)], 1).err(),
        Some(DictionaryError::InvalidIndex(invalid))
    );
    assert!(Dictionary::new(Vec::new(), 0).unwrap().entries().is_empty());
}

#[test]
fn predefined_identifiers_and_mapping_parameter_indices() {
    for raw in [1, 127] {
        let node = NodeId::new(raw).unwrap();
        for ordinal in 1..=4 {
            let number = Number::new(ordinal).unwrap();
            for (kind, base, index) in [
                (Kind::Transmit, 0x180, 0x1a00),
                (Kind::Receive, 0x200, 0x1600),
            ] {
                let route =
                    Route::predefined(SourceId::new(1), ChannelId::new(2), node, kind, number)
                        .unwrap();
                assert_eq!(
                    route.id,
                    CanId::standard(base + (ordinal - 1) * 0x100 + u16::from(raw)).unwrap()
                );
                assert_eq!(number.mapping_index(kind), index + ordinal - 1);
                assert!(route.enabled);
            }
        }
    }
    assert_eq!(Number::new(0), None);
    assert_eq!(Number::new(513), None);
    let last = Number::new(512).unwrap();
    assert_eq!(last.mapping_index(Kind::Transmit), 0x1bff);
    assert_eq!(last.mapping_index(Kind::Receive), 0x17ff);
    assert!(Route::predefined(
        SourceId::new(1),
        ChannelId::new(2),
        NodeId::new(1).unwrap(),
        Kind::Transmit,
        last
    )
    .is_none());
    assert_eq!(
        Descriptor::from_word(0x2000_0118),
        Descriptor {
            address: SPEED,
            bits: 24,
        }
    );
}

#[test]
fn mixed_pdo_values_and_original_provenance() {
    let route = route(Kind::Transmit);
    let mapping = Mapping::compile(
        route,
        42,
        &dictionary(),
        &[word(SPEED, 24), word(STATUS, 8), word(COUNTER, 32)],
    )
    .unwrap();
    assert_eq!(mapping.payload_len(), 8);
    assert_eq!(mapping.route(), route);
    assert_eq!(mapping.revision(), 42);
    let offsets: Vec<_> = mapping.fields().map(|field| field.offset).collect();
    assert_eq!(offsets, [0, 3, 4]);
    let raw = observed(route, frame(route.id, &[0xfe, 0xff, 0xff, 1, 4, 3, 2, 1]));
    let at = Duration::from_millis(8);
    let decoded = mapping.decode(&raw, at).unwrap().unwrap();
    assert_eq!(decoded.route, route);
    assert_eq!(decoded.revision, 42);
    assert_eq!(decoded.evidence.event, raw.id);
    assert_eq!(decoded.evidence.timestamp, raw.timestamp);
    assert_eq!(decoded.evidence.direction, raw.direction);
    assert_eq!(decoded.evidence.observed_at, at);
    let values: Vec<_> = decoded
        .samples()
        .map(|s| (s.slot, s.entry.address, s.value))
        .collect();
    assert_eq!(
        values,
        [
            (1, SPEED, Value::Signed(-2)),
            (2, STATUS, Value::Boolean(true)),
            (3, COUNTER, Value::Unsigned(0x0102_0304)),
        ]
    );
    assert_eq!(raw.value.data(), &[0xfe, 0xff, 0xff, 1, 4, 3, 2, 1]);
}

#[test]
fn mapping_validation_rejects_incompatible_metadata() {
    let dictionary = dictionary();
    let route = route(Kind::Receive);
    let compile = |words: &[u32]| Mapping::compile(route, 0, &dictionary, words).err();
    assert_eq!(compile(&[]), Some(MappingError::Empty));
    assert_eq!(
        compile(&[word(STATUS, 8); 9]),
        Some(MappingError::TooManyEntries)
    );
    for bits in [0, 1, 7, 9, 65, 72, 255] {
        assert_eq!(
            compile(&[word(STATUS, bits)]),
            Some(MappingError::InvalidBitLength(1))
        );
    }
    assert_eq!(
        compile(&[word(COUNTER, 32), word(COUNTER, 32), word(STATUS, 8)]),
        Some(MappingError::PayloadTooLarge(3))
    );
    let missing = Address::new(SPEED.index, 0);
    assert_eq!(
        compile(&[word(missing, 24)]),
        Some(MappingError::UnknownObject(missing))
    );
    assert_eq!(
        compile(&[word(VOLTAGE, 32)]),
        Some(MappingError::NotMappable(VOLTAGE))
    );
    assert_eq!(
        compile(&[word(SPEED, 16)]),
        Some(MappingError::SizeMismatch(SPEED))
    );
    let disabled = Address::new(0x2003, 0);
    let dictionary =
        Dictionary::new(vec![entry(disabled, DataType::Boolean, PdoAccess::None)], 1).unwrap();
    assert_eq!(
        Mapping::compile(route, 0, &dictionary, &[word(disabled, 8)]).err(),
        Some(MappingError::NotMappable(disabled))
    );
}

#[test]
fn receive_dummy_offsets_and_duplicate_mapping_slots_are_retained() {
    let route = route(Kind::Receive);
    let dummy = Address::new(3, 0);
    let mapping = Mapping::compile(
        route,
        5,
        &dictionary(),
        &[
            word(STATUS, 8),
            word(dummy, 16),
            word(STATUS, 8),
            word(COUNTER, 32),
        ],
    )
    .unwrap();
    assert_eq!(mapping.payload_len(), 8);
    let fields: Vec<_> = mapping.fields().collect();
    assert_eq!(fields[1].offset, 1);
    assert_eq!(fields[1].entry, None);
    let raw = observed(route, frame(route.id, &[1, 0xaa, 0xbb, 0, 1, 0, 0, 0]));
    let decoded = mapping.decode(&raw, Duration::ZERO).unwrap().unwrap();
    let samples: Vec<_> = decoded.samples().map(|s| (s.slot, s.value)).collect();
    assert_eq!(
        samples,
        [
            (1, Value::Boolean(true)),
            (3, Value::Boolean(false)),
            (4, Value::Unsigned(1)),
        ]
    );
    let tx = Route {
        kind: Kind::Transmit,
        ..route
    };
    assert_eq!(
        Mapping::compile(tx, 0, &dictionary(), &[word(dummy, 16)]).err(),
        Some(MappingError::UnsupportedDummy(dummy))
    );
    let wrong_subindex = Address::new(3, 1);
    assert_eq!(
        Mapping::compile(route, 0, &dictionary(), &[word(wrong_subindex, 16)]).err(),
        Some(MappingError::UnsupportedDummy(wrong_subindex))
    );
    assert_eq!(
        Mapping::compile(route, 0, &dictionary(), &[word(dummy, 8)]).err(),
        Some(MappingError::SizeMismatch(dummy))
    );
}

#[test]
fn exact_route_and_frame_length_are_required() {
    let route = route(Kind::Transmit);
    let mapping = Mapping::compile(route, 0, &dictionary(), &[word(STATUS, 8)]).unwrap();
    for data in [&[][..], &[1, 0][..]] {
        let raw = observed(route, frame(route.id, data));
        assert_eq!(
            mapping.decode(&raw, Duration::ZERO).err(),
            Some(DecodeError::Length {
                expected: 1,
                actual: data.len() as u8,
            })
        );
    }
    let raw = observed(route, frame(route.id, &[2]));
    assert_eq!(
        mapping.decode(&raw, Duration::ZERO).err(),
        Some(DecodeError::Value {
            slot: 1,
            error: ValueError::InvalidBoolean(2),
        })
    );
    let mut raw = observed(route, frame(route.id, &[1]));
    raw.id.source = SourceId::new(9);
    assert!(mapping.decode(&raw, Duration::ZERO).unwrap().is_none());
    raw.id.source = route.source;
    raw.channel = ChannelId::new(9);
    assert!(mapping.decode(&raw, Duration::ZERO).unwrap().is_none());
    raw.channel = route.channel;
    raw.value = frame(CanId::extended(route.id.raw()).unwrap(), &[1]);
    assert!(mapping.decode(&raw, Duration::ZERO).unwrap().is_none());
    raw.value = CanFrame::new(route.id, CanFrameFlags::FD, 1, &[1]).unwrap();
    assert!(mapping.decode(&raw, Duration::ZERO).unwrap().is_none());
    let remote = CanFrameFlags {
        remote: true,
        ..CanFrameFlags::CLASSIC
    };
    raw.value = CanFrame::new(route.id, remote, 1, &[]).unwrap();
    assert!(mapping.decode(&raw, Duration::ZERO).unwrap().is_none());
    raw.value = frame(route.id, &[1]);
    let disabled = Route {
        enabled: false,
        ..route
    };
    let mapping = Mapping::compile(disabled, 0, &dictionary(), &[word(STATUS, 8)]).unwrap();
    assert!(mapping.decode(&raw, Duration::ZERO).unwrap().is_none());
}

#[test]
fn remapped_producer_and_consumer_have_independent_interpretations() {
    let id = CanId::extended(0x1234_5678).unwrap();
    let producer = Route {
        id,
        number: Number::new(12).unwrap(),
        ..route(Kind::Transmit)
    };
    let consumer = Route {
        node: NodeId::new(42).unwrap(),
        kind: Kind::Receive,
        ..producer
    };
    let producer_mapping =
        Mapping::compile(producer, 1, &dictionary(), &[word(COUNTER, 32)]).unwrap();
    let consumer_mapping = Mapping::compile(
        consumer,
        2,
        &dictionary(),
        &[word(SPEED, 24), word(STATUS, 8)],
    )
    .unwrap();
    let raw = observed(producer, frame(id, &[0xfe, 0xff, 0xff, 1]));
    let tx = producer_mapping
        .decode(&raw, Duration::ZERO)
        .unwrap()
        .unwrap();
    let rx = consumer_mapping
        .decode(&raw, Duration::ZERO)
        .unwrap()
        .unwrap();
    assert_eq!(tx.evidence, rx.evidence);
    assert_ne!(tx.route.node, rx.route.node);
    assert_eq!(tx.revision, 1);
    assert_eq!(rx.revision, 2);
    assert_eq!(
        tx.samples().next().unwrap().value,
        Value::Unsigned(0x01ff_fffe)
    );
    let values: Vec<_> = rx.samples().map(|sample| sample.value).collect();
    assert_eq!(values, [Value::Signed(-2), Value::Boolean(true)]);
}

#[test]
fn virtual_adapter_decodes_multiple_nodes_without_mutating_raw_frames() {
    let first = route(Kind::Transmit);
    let second = Route::predefined(
        first.source,
        first.channel,
        NodeId::new(4).unwrap(),
        Kind::Transmit,
        first.number,
    )
    .unwrap();
    let dictionary = dictionary();
    let first_mapping = Mapping::compile(first, 7, &dictionary, &[word(COUNTER, 32)]).unwrap();
    let second_mapping = Mapping::compile(second, 8, &dictionary, &[word(VOLTAGE, 32)]).unwrap();
    let frames = [
        frame(first.id, &[1, 0, 0, 0]),
        frame(second.id, &[0, 0, 0x80, 0x3f]),
        frame(first.id, &[2, 0, 0, 0]),
        frame(CanId::standard(0x701).unwrap(), &[5]),
    ];
    let fixtures: Vec<_> = frames
        .iter()
        .enumerate()
        .map(|(index, frame)| VirtualCanFixture {
            at_tick: index as u64,
            channel: first.channel,
            direction: EventDirection::Rx,
            frame: *frame,
        })
        .collect();
    let mut adapter = VirtualCanAdapter::new(
        first.source,
        ClockDomainId::new(11),
        TimestampResolution::new(1_000_000, 1).unwrap(),
        &fixtures,
    )
    .unwrap();
    adapter.start().unwrap();
    adapter.advance_to(3).unwrap();
    let mut values = Vec::new();
    let mut count = 0;
    while let Some(observation) = adapter.next_due().unwrap() {
        let at = Duration::from_nanos(observation.timestamp.elapsed_ns().unwrap());
        for mapping in [&first_mapping, &second_mapping] {
            if let Some(decoded) = mapping.decode(&observation, at).unwrap() {
                values.push((
                    decoded.route.node.get(),
                    decoded.samples().next().unwrap().value,
                ));
                assert_eq!(decoded.evidence.event, observation.id);
                assert_eq!(decoded.evidence.timestamp, observation.timestamp);
            }
        }
        assert_eq!(observation.value, frames[count]);
        count += 1;
    }
    assert_eq!(count, frames.len());
    assert_eq!(
        values,
        [
            (3, Value::Unsigned(1)),
            (4, Value::Real32Bits(0x3f80_0000)),
            (3, Value::Unsigned(2)),
        ]
    );
    adapter.stop().unwrap();
}

#[test]
fn eight_fields_and_invalid_final_value_are_handled_atomically() {
    let route = route(Kind::Transmit);
    let mapping = Mapping::compile(route, 1, &dictionary(), &[word(STATUS, 8); 8]).unwrap();
    let raw = observed(route, frame(route.id, &[0, 1, 0, 1, 0, 1, 0, 1]));
    let decoded = mapping.decode(&raw, Duration::ZERO).unwrap().unwrap();
    let slots: Vec<_> = decoded.samples().map(|sample| sample.slot).collect();
    assert_eq!(slots, [1, 2, 3, 4, 5, 6, 7, 8]);
    let invalid = observed(route, frame(route.id, &[0, 1, 0, 1, 0, 1, 0, 2]));
    assert_eq!(
        mapping.decode(&invalid, Duration::ZERO).err(),
        Some(DecodeError::Value {
            slot: 8,
            error: ValueError::InvalidBoolean(2),
        })
    );
    assert_eq!(decoded.samples().count(), 8);
}

#[test]
fn full_width_pdo_retains_every_bit() {
    let route = route(Kind::Transmit);
    let address = Address::new(0x2003, 0);
    let dictionary = Dictionary::new(
        vec![entry(
            address,
            DataType::Unsigned(Width::Bits64),
            PdoAccess::Transmit,
        )],
        1,
    )
    .unwrap();
    let mapping = Mapping::compile(route, 99, &dictionary, &[word(address, 64)]).unwrap();
    let raw = observed(route, frame(route.id, &[0xff; 8]));
    let decoded = mapping.decode(&raw, Duration::ZERO).unwrap().unwrap();
    assert_eq!(
        decoded.samples().next().unwrap().value,
        Value::Unsigned(u64::MAX)
    );
}

#[test]
fn bit_granular_mappings_cross_byte_boundaries_and_round_trip() {
    let route = route(Kind::Transmit);
    let mapping = Mapping::compile_with_granularity(
        route,
        12,
        &dictionary(),
        &[
            word(STATUS, 1),
            word(SPEED, 24),
            word(STATUS, 1),
            word(COUNTER, 32),
        ],
        1,
    )
    .unwrap();
    assert_eq!(mapping.payload_bits(), 58);
    assert_eq!(mapping.payload_len(), 8);
    let positions: Vec<_> = mapping.fields().map(|field| field.bit_offset).collect();
    assert_eq!(positions, [0, 1, 25, 26]);
    let values = [
        Value::Boolean(true),
        Value::Signed(-2),
        Value::Boolean(false),
        Value::Unsigned(0x1234_5678),
    ];
    let raw = 1_u64 | (0xff_fffe_u64 << 1) | (0x1234_5678_u64 << 26);
    assert_eq!(mapping.encode(&values).unwrap().bytes(), raw.to_le_bytes());
    let raw = observed(route, frame(route.id, &raw.to_le_bytes()));
    let decoded = mapping.decode(&raw, Duration::ZERO).unwrap().unwrap();
    assert_eq!(
        decoded.samples().map(|s| s.value).collect::<Vec<_>>(),
        values
    );
    assert_eq!(decoded.evidence.event, raw.id);
}

#[test]
fn sixty_four_boolean_slots_and_dummy_padding_are_bounded() {
    let route = route(Kind::Receive);
    let mapping =
        Mapping::compile_with_granularity(route, 3, &dictionary(), &[word(STATUS, 1); 64], 1)
            .unwrap();
    let values: Vec<_> = (0..64).map(|i| Value::Boolean(i % 2 == 0)).collect();
    assert_eq!(mapping.encode(&values).unwrap().bytes(), &[0x55; 8]);
    let raw = observed(route, frame(route.id, &[0x55; 8]));
    let decoded = mapping.decode(&raw, Duration::ZERO).unwrap().unwrap();
    assert_eq!(decoded.samples().count(), 64);
    assert_eq!(decoded.samples().last().unwrap().slot, 64);
    assert_eq!(
        decoded.samples().map(|s| s.value).collect::<Vec<_>>(),
        values
    );
    let dummy = Address::new(1, 0);
    let mapping = Mapping::compile_with_granularity(
        route,
        0,
        &dictionary(),
        &[word(dummy, 1), word(STATUS, 1)],
        1,
    )
    .unwrap();
    assert_eq!(
        mapping.encode(&[Value::Boolean(true)]).unwrap().bytes(),
        &[2]
    );
    let raw = observed(route, frame(route.id, &[0xff]));
    let decoded = mapping.decode(&raw, Duration::ZERO).unwrap().unwrap();
    assert_eq!(decoded.samples().next().unwrap().slot, 2);
    assert_eq!(
        decoded.samples().next().unwrap().value,
        Value::Boolean(true)
    );
}

#[test]
fn granular_mapping_rejects_bad_widths_and_atomic_encoding_errors() {
    let route = route(Kind::Transmit);
    let dictionary = dictionary();
    let compile = |words: &[u32], granularity| {
        Mapping::compile_with_granularity(route, 0, &dictionary, words, granularity).err()
    };
    assert_eq!(
        compile(&[word(STATUS, 1)], 0),
        Some(MappingError::InvalidGranularity)
    );
    assert_eq!(
        compile(&[word(STATUS, 1)], 65),
        Some(MappingError::InvalidGranularity)
    );
    assert_eq!(
        compile(&[word(STATUS, 1)], 8),
        Some(MappingError::InvalidBitLength(1))
    );
    assert_eq!(
        compile(&[word(STATUS, 2)], 1),
        Some(MappingError::SizeMismatch(STATUS))
    );
    assert_eq!(
        compile(&[word(SPEED, 23)], 1),
        Some(MappingError::SizeMismatch(SPEED))
    );
    assert_eq!(
        compile(&[word(STATUS, 1); 65], 1),
        Some(MappingError::TooManyEntries)
    );
    assert_eq!(
        compile(&[word(COUNTER, 32), word(COUNTER, 32), word(STATUS, 1)], 1),
        Some(MappingError::PayloadTooLarge(3))
    );
    let mapping = Mapping::compile_with_granularity(
        route,
        0,
        &dictionary,
        &[word(STATUS, 1), word(SPEED, 24)],
        1,
    )
    .unwrap();
    assert_eq!(
        mapping.encode(&[Value::Boolean(true)]),
        Err(EncodeError::Count {
            expected: 2,
            actual: 1
        })
    );
    assert_eq!(
        mapping.encode(&[Value::Boolean(true), Value::Signed(8_388_608)]),
        Err(EncodeError::Value {
            slot: 2,
            error: ValueError::OutOfRange
        })
    );
}

#[test]
fn latest_pdo_retains_independent_slots_and_original_mapping_evidence() {
    use canexus_plugin_canopen::monitor::PdoActivity;

    let first = route(Kind::Transmit);
    let second = route(Kind::Receive);
    let mapping = Mapping::compile(first, 9, &dictionary(), &[word(COUNTER, 32)]).unwrap();
    let mut activity = PdoActivity::default();
    let first_event = observed(first, frame(first.id, &[42, 0, 0, 0]));
    activity.observe(&first_event, Duration::from_millis(10));
    let mut second_event = observed(second, frame(second.id, &[1, 0, 0, 0]));
    second_event.id.sequence += 1;
    activity.observe(&second_event, Duration::from_millis(20));
    assert_eq!(activity.last().unwrap().event.id, second_event.id);
    let decoded = activity.decode_latest(&mapping).unwrap().unwrap();
    assert_eq!(decoded.revision, 9);
    assert_eq!(decoded.evidence.event, first_event.id);
    assert_eq!(decoded.evidence.timestamp, first_event.timestamp);
    assert_eq!(decoded.evidence.observed_at, Duration::from_millis(10));
    assert_eq!(decoded.samples().next().unwrap().value, Value::Unsigned(42));
}

#[test]
fn latest_pdo_rejects_custom_routes_and_malformed_payload() {
    use canexus_plugin_canopen::monitor::{LatestError, PdoActivity};

    let route = route(Kind::Transmit);
    let mapping = Mapping::compile(route, 1, &dictionary(), &[word(COUNTER, 32)]).unwrap();
    let mut activity = PdoActivity::default();
    assert!(activity.decode_latest(&mapping).unwrap().is_none());
    activity.observe(
        &observed(route, frame(route.id, &[1])),
        Duration::ZERO,
    );
    assert!(matches!(
        activity.decode_latest(&mapping),
        Err(LatestError::Decode(DecodeError::Length { .. }))
    ));
    let custom = Mapping::compile(
        Route {
            id: CanId::standard(0x321).unwrap(),
            ..route
        },
        2,
        &dictionary(),
        &[word(COUNTER, 32)],
    )
    .unwrap();
    assert!(matches!(
        activity.decode_latest(&custom),
        Err(LatestError::UnsupportedRoute)
    ));
}
