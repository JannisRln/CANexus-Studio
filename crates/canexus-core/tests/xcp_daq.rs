use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    xcp::{
        can_host::{Notice, Outcome},
        can_transport::{CanEndpoint, Config as RouteConfig, TxPadding},
        daq::{
            Config, Control, Decoder, Entry, Error, ListLayout, ListMode, ListSpec, Odt,
            ProcessorInfo, Reply, ResolutionInfo, ValueError, RESOURCE,
        },
        metadata::Conversion,
        scalar::{Codec, CodecError, RawValue, ScalarType, Width},
        AddressGranularity, ByteOrder, CommandKind, ConnectionInfo, Error as SessionError, Padding,
        Response, Session, State, UnsolicitedKind,
    },
    SourceId,
};

const SPEC: ListSpec = ListSpec {
    list: 0,
    event: 3,
    prescaler: 1,
    timestamp: true,
};

const PROCESSOR: ProcessorInfo = ProcessorInfo {
    properties: 0x10,
    max_daq: 4,
    max_event_channel: 8,
    min_daq: 2,
    key_byte: 0,
};

const RESOLUTION: ResolutionInfo = ResolutionInfo {
    daq_granularity: 1,
    max_entry_size: 8,
    stim_granularity: 0,
    max_stim_entry_size: 0,
    timestamp_mode: 0x32,
    timestamp_ticks: 10,
};

const CONNECTION: ConnectionInfo = ConnectionInfo {
    resources: RESOURCE,
    communication_mode: 0,
    byte_order: ByteOrder::LittleEndian,
    granularity: AddressGranularity::Byte,
    max_cto: 8,
    max_dto: 8,
    protocol_major: 1,
    transport_major: 1,
};

fn route(format: CanFormat) -> CanEndpoint {
    CanEndpoint::new(RouteConfig {
        source: SourceId::new(1),
        channel: ChannelId::new(2),
        request_id: CanId::standard(0x700).unwrap(),
        response_id: CanId::standard(0x701).unwrap(),
        format,
        bit_rate_switch: format == CanFormat::Fd,
        max_dlc: if format == CanFormat::Fd { 15 } else { 8 },
        padding: TxPadding::Minimal { byte: 0 },
    })
    .unwrap()
}

fn notice(route: CanEndpoint, outcome: Outcome, data: &[u8], dlc: u8) -> Notice {
    let cfg = route.config();
    Notice {
        endpoint: 7,
        outcome,
        frame: Observed {
            id: RawEventId {
                source: cfg.source,
                sequence: 42,
            },
            channel: cfg.channel,
            timestamp: EventTimestamp::new(
                1234,
                ClockDomainId::new(9),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                cfg.response_id,
                CanFrameFlags {
                    format: cfg.format,
                    bit_rate_switch: cfg.bit_rate_switch,
                    error_state_indicator: false,
                    remote: false,
                },
                dlc,
                data,
            )
            .unwrap(),
        },
    }
}

fn data(route: CanEndpoint, bytes: &[u8], dlc: u8) -> Notice {
    notice(
        route,
        Outcome::Unsolicited(UnsolicitedKind::Data),
        bytes,
        dlc,
    )
}

fn start(route: CanEndpoint, spec: ListSpec, first_pid: u8) -> Notice {
    notice(
        route,
        Outcome::Daq(Reply::Started { spec, first_pid }),
        &[0xff, first_pid],
        2,
    )
}

fn config<'a>(route: CanEndpoint, lists: &'a [ListLayout<'a>]) -> Config<'a> {
    Config {
        endpoint: 7,
        route,
        connection: CONNECTION,
        processor: PROCESSOR,
        resolution: RESOLUTION,
        lists,
    }
}

const U16: Entry = Entry {
    signal: 5,
    codec: Codec::new(ScalarType::Unsigned(Width::Two), ByteOrder::LittleEndian),
    conversion: Conversion::Linear {
        scale: 0.5,
        offset: -10.0,
    },
};
const I8: Entry = Entry {
    signal: 6,
    codec: Codec::new(ScalarType::Signed(Width::One), ByteOrder::LittleEndian),
    conversion: Conversion::Identity {},
};

fn session(resources: u8, order: ByteOrder) -> Session {
    let mut session = Session::new(8, 8, Padding::Exact).unwrap();
    session.connect().unwrap();
    let (endian, dto) = match order {
        ByteOrder::LittleEndian => (0, [8, 0]),
        ByteOrder::BigEndian => (1, [0, 8]),
    };
    session
        .receive(&[0xff, resources, endian, 8, dto[0], dto[1], 1, 1])
        .unwrap();
    session
}

fn processor(session: &mut Session) {
    assert_eq!(
        session
            .daq_control(Control::ProcessorInfo)
            .unwrap()
            .as_bytes(),
        &[0xda]
    );
    assert_eq!(
        session.receive(&[0xff, 0x10, 4, 0, 8, 0, 2, 0]),
        Ok(Response::Daq(Reply::Processor(PROCESSOR)))
    );
}

fn mode(session: &mut Session, flags: u8) {
    assert_eq!(
        session
            .daq_control(Control::ListMode(0))
            .unwrap()
            .as_bytes(),
        &[0xdf, 0, 0, 0]
    );
    assert_eq!(
        session.receive(&[0xff, flags, 0, 0, 3, 0, 1, 0]),
        Ok(Response::Daq(Reply::Mode(ListMode {
            list: 0,
            flags,
            event: 3,
            prescaler: 1,
            priority: 0,
        })))
    );
}

#[test]
fn predefined_start_requires_current_capability_and_list_mode_evidence() {
    let mut client = session(RESOURCE, ByteOrder::LittleEndian);
    assert_eq!(
        client.daq_control(Control::StartList(SPEC)),
        Err(SessionError::DaqConfigurationUnverified)
    );
    processor(&mut client);
    client.daq_control(Control::ResolutionInfo).unwrap();
    assert_eq!(
        client.receive(&[0xff, 1, 8, 0, 0, 0x32, 10, 0]),
        Ok(Response::Daq(Reply::Resolution(RESOLUTION)))
    );
    for flags in [0x12, 0x30, 0x50, 0x11, 0] {
        mode(&mut client, flags);
        assert_eq!(
            client.daq_control(Control::StartList(SPEC)),
            Err(SessionError::DaqConfigurationUnverified)
        );
    }
    mode(&mut client, 0x10);
    client.get_status().unwrap();
    client.receive(&[0xff, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(
        client.daq_control(Control::StartList(SPEC)),
        Err(SessionError::DaqConfigurationUnverified)
    );
    mode(&mut client, 0x10);
    assert_eq!(
        client
            .daq_control(Control::StartList(SPEC))
            .unwrap()
            .as_bytes(),
        &[0xde, 1, 0, 0]
    );
    assert_eq!(
        client.receive(&[0x21, 0x55]),
        Ok(Response::Unsolicited {
            kind: UnsolicitedKind::Data,
            packet: &[0x21, 0x55],
        })
    );
    assert_eq!(
        client.pending_command(),
        Some(CommandKind::Daq(Control::StartList(SPEC)))
    );
    assert_eq!(
        client.receive(&[0xff, 0x21]),
        Ok(Response::Daq(Reply::Started {
            spec: SPEC,
            first_pid: 0x21,
        }))
    );
    assert_eq!(
        client.daq_control(Control::StopList(0)).unwrap().as_bytes(),
        &[0xde, 0, 0, 0]
    );
    assert_eq!(
        client.receive(&[0xff, 0x21]),
        Ok(Response::Daq(Reply::Stopped { list: 0 }))
    );
    assert_eq!(client.pending_command(), None);
}

#[test]
fn unavailable_daq_and_negative_or_malformed_responses_are_not_success() {
    let mut no_daq = session(1, ByteOrder::LittleEndian);
    assert_eq!(
        no_daq.daq_control(Control::ProcessorInfo),
        Err(SessionError::DaqUnavailable)
    );
    let mut client = session(RESOURCE, ByteOrder::LittleEndian);
    processor(&mut client);
    mode(&mut client, 0x10);
    client.daq_control(Control::StartList(SPEC)).unwrap();
    assert_eq!(
        client.receive(&[0xfe, 0x25]),
        Ok(Response::Rejected {
            command: CommandKind::Daq(Control::StartList(SPEC)),
            code: 0x25,
        })
    );
    assert_eq!(
        client.daq_control(Control::StartList(SPEC)),
        Err(SessionError::DaqConfigurationUnverified)
    );
    mode(&mut client, 0x10);
    client.daq_control(Control::StartList(SPEC)).unwrap();
    assert_eq!(
        client.receive(&[0xff, 0xfd]),
        Err(SessionError::UnexpectedResponse)
    );
    assert_eq!(client.state(), State::RecoveryRequired);
}

#[test]
fn discovery_uses_negotiated_protocol_byte_order() {
    let mut client = session(RESOURCE, ByteOrder::BigEndian);
    client.daq_control(Control::ProcessorInfo).unwrap();
    assert_eq!(
        client.receive(&[0xff, 0x10, 0x01, 0x23, 0x02, 0x34, 2, 0]),
        Ok(Response::Daq(Reply::Processor(ProcessorInfo {
            max_daq: 0x123,
            max_event_channel: 0x234,
            ..PROCESSOR
        })))
    );
    assert_eq!(
        client
            .daq_control(Control::ListMode(0x1234))
            .unwrap()
            .as_bytes(),
        &[0xdf, 0, 0x12, 0x34]
    );
    assert_eq!(
        client.receive(&[0xff, 0x10, 0, 0, 0x12, 0x34, 1, 5]),
        Ok(Response::Daq(Reply::Mode(ListMode {
            list: 0x1234,
            flags: 0x10,
            event: 0x1234,
            prescaler: 1,
            priority: 5,
        })))
    );
}

#[test]
fn classic_daq_preserves_capture_provenance_and_first_odt_timestamp_only() {
    let route = route(CanFormat::Classic);
    let odts = [Odt { entries: &[U16] }, Odt { entries: &[I8] }];
    let lists = [ListLayout {
        spec: SPEC,
        odts: &odts,
    }];
    let mut decoder = Decoder::new(config(route, &lists)).unwrap();
    let frame = data(route, &[0x21, 0xfe, 0xff, 100, 0, 0xaa, 0xaa, 0xaa], 8);
    assert!(decoder.receive(&frame).unwrap().is_none());
    decoder.receive(&start(route, SPEC, 0x21)).unwrap();
    let dto = decoder.receive(&frame).unwrap().unwrap();
    assert_eq!(dto.frame, &frame.frame);
    assert_eq!(dto.list, 0);
    assert_eq!(dto.event, 3);
    assert_eq!(dto.odt, 0);
    let timestamp = dto.ecu_timestamp.unwrap();
    assert_eq!(timestamp.counter, 0xfffe);
    assert_eq!(timestamp.width, 2);
    assert_eq!(timestamp.unit_code, 3);
    assert_eq!(timestamp.timestamp_ticks, 10);
    let sample = dto.samples().next().unwrap();
    assert_eq!(sample.signal, 5);
    assert_eq!(sample.raw, Ok(RawValue::Unsigned(100)));
    assert_eq!(sample.physical, Ok(40.0));

    let later = data(route, &[0x22, 0xfe, 0xcc, 0xcc], 4);
    let dto = decoder.receive(&later).unwrap().unwrap();
    assert_eq!(dto.odt, 1);
    assert_eq!(dto.ecu_timestamp, None);
    assert_eq!(dto.samples().next().unwrap().raw, Ok(RawValue::Signed(-2)));
    let stop = notice(
        route,
        Outcome::Daq(Reply::Stopped { list: 0 }),
        &[0xff, 0x21],
        2,
    );
    decoder.receive(&stop).unwrap();
    assert!(decoder.receive(&frame).unwrap().is_none());
    assert_eq!(
        decoder.receive(&start(route, SPEC, 0x21)).unwrap_err(),
        Error::UnexpectedStart(0)
    );
    assert!(decoder.recovery_required());
}

#[test]
fn can_fd_keeps_big_endian_clock_and_lossless_integer_bits_separate() {
    let route = route(CanFormat::Fd);
    let entry = Entry {
        signal: 8,
        codec: Codec::new(ScalarType::Unsigned(Width::Eight), ByteOrder::LittleEndian),
        conversion: Conversion::Identity {},
    };
    let entries = [entry];
    let odts = [Odt { entries: &entries }];
    let lists = [ListLayout {
        spec: SPEC,
        odts: &odts,
    }];
    let mut decoder = Decoder::new(Config {
        connection: ConnectionInfo {
            byte_order: ByteOrder::BigEndian,
            max_dto: 64,
            ..CONNECTION
        },
        resolution: ResolutionInfo {
            timestamp_mode: 0x34,
            ..RESOLUTION
        },
        ..config(route, &lists)
    })
    .unwrap();
    decoder.receive(&start(route, SPEC, 1)).unwrap();
    let frame = data(
        route,
        &[
            1, 0x12, 0x34, 0x56, 0x78, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xcc, 0xcc,
            0xcc,
        ],
        10,
    );
    let dto = decoder.receive(&frame).unwrap().unwrap();
    assert_eq!(dto.ecu_timestamp.unwrap().counter, 0x12345678);
    let sample = dto.samples().next().unwrap();
    assert_eq!(sample.raw, Ok(RawValue::Unsigned(u64::MAX)));
    assert_eq!(sample.physical, Err(ValueError::Codec(CodecError::Inexact)));
}

#[test]
fn invalid_layouts_fail_before_start() {
    let route = route(CanFormat::Classic);
    let odts = [Odt { entries: &[U16] }];
    let lists = [ListLayout {
        spec: SPEC,
        odts: &odts,
    }];
    let duplicate = [lists[0], lists[0]];
    assert!(matches!(
        Decoder::new(config(route, &duplicate)),
        Err(Error::DuplicateList)
    ));
    assert!(matches!(
        Decoder::new(Config {
            processor: ProcessorInfo {
                key_byte: 0x40,
                ..PROCESSOR
            },
            ..config(route, &lists)
        }),
        Err(Error::UnsupportedProfile)
    ));
    assert!(matches!(
        Decoder::new(Config {
            resolution: ResolutionInfo {
                timestamp_mode: 3,
                ..RESOLUTION
            },
            ..config(route, &lists)
        }),
        Err(Error::InvalidTimestamp)
    ));
    assert!(matches!(
        Decoder::new(Config {
            connection: ConnectionInfo {
                max_dto: 4,
                ..CONNECTION
            },
            ..config(route, &lists)
        }),
        Err(Error::DtoTooLarge)
    ));
    let invalid = [Entry {
        conversion: Conversion::Linear {
            scale: 0.0,
            offset: 0.0,
        },
        ..U16
    }];
    let invalid_odts = [Odt { entries: &invalid }];
    let invalid_lists = [ListLayout {
        spec: SPEC,
        odts: &invalid_odts,
    }];
    assert!(matches!(
        Decoder::new(config(route, &invalid_lists)),
        Err(Error::InvalidEntry)
    ));
}

#[test]
fn independent_lists_reserve_unique_pids_and_unmapped_data_is_never_guessed() {
    let route = route(CanFormat::Classic);
    let odts = [Odt { entries: &[U16] }];
    let second = ListSpec { list: 1, ..SPEC };
    let lists = [
        ListLayout {
            spec: SPEC,
            odts: &odts,
        },
        ListLayout {
            spec: second,
            odts: &odts,
        },
    ];
    let mut decoder = Decoder::new(config(route, &lists)).unwrap();
    decoder.receive(&start(route, SPEC, 1)).unwrap();
    assert_eq!(
        decoder
            .receive(&data(route, &[2, 0, 0, 1, 0], 5))
            .unwrap_err(),
        Error::UnknownPid(2)
    );
    assert!(!decoder.recovery_required());
    assert_eq!(
        decoder.receive(&start(route, second, 1)).unwrap_err(),
        Error::ConflictingPid(1)
    );
    assert!(decoder.recovery_required());
}

#[test]
fn capture_loss_and_ecu_overload_fence_measurements() {
    let route = route(CanFormat::Classic);
    let odts = [Odt { entries: &[U16] }];
    let lists = [ListLayout {
        spec: SPEC,
        odts: &odts,
    }];
    let cfg = config(route, &lists);
    let mut decoder = Decoder::new(cfg).unwrap();
    decoder.receive(&start(route, SPEC, 1)).unwrap();
    let frame = data(route, &[1, 0, 0, 100, 0], 5);
    let mut foreign = frame;
    foreign.frame.id.source = SourceId::new(99);
    assert!(decoder.receive(&foreign).unwrap().is_none());
    let mut foreign = frame;
    foreign.endpoint = 99;
    assert!(decoder.receive(&foreign).unwrap().is_none());
    assert_eq!(
        decoder.receive(&data(route, &[1, 0, 0, 1], 4)).unwrap_err(),
        Error::TruncatedDto {
            expected: 5,
            actual: 4
        }
    );
    assert_eq!(
        decoder.receive(&frame).unwrap_err(),
        Error::RecoveryRequired
    );

    let mut decoder = Decoder::new(cfg).unwrap();
    decoder.receive(&start(route, SPEC, 1)).unwrap();
    let event = notice(
        route,
        Outcome::Unsolicited(UnsolicitedKind::Event),
        &[0xfd, 6],
        2,
    );
    assert_eq!(decoder.receive(&event).unwrap_err(), Error::Overload);
    assert_eq!(
        decoder.receive(&frame).unwrap_err(),
        Error::RecoveryRequired
    );

    let mut decoder = Decoder::new(Config {
        processor: ProcessorInfo {
            properties: 0x50,
            ..PROCESSOR
        },
        ..cfg
    })
    .unwrap();
    decoder.receive(&start(route, SPEC, 1)).unwrap();
    assert_eq!(
        decoder
            .receive(&data(route, &[0x81, 0, 0, 100, 0], 5))
            .unwrap_err(),
        Error::Overload
    );
    let mut decoder = Decoder::new(cfg).unwrap();
    decoder.receive(&start(route, SPEC, 1)).unwrap();
    decoder.invalidate();
    assert_eq!(
        decoder.receive(&frame).unwrap_err(),
        Error::RecoveryRequired
    );
}
