use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{TargetKind, TxAuthorization, TxConfig, TxDenial, TxError, TxScheduler},
    xcp::{
        can_transport::{CanEndpoint, Config, Error, SubmitError, TxPadding},
        identity::Compatibility,
        virtual_ecu::{Config as EcuConfig, MemoryRegion, ReadAccess, VirtualEcu},
        AddressGranularity, ByteOrder, Padding, Response, Session, State, WriteAccess,
    },
    SourceId,
};
use std::time::Duration;

fn config(format: CanFormat) -> Config {
    Config {
        source: SourceId::new(1),
        channel: ChannelId::new(2),
        request_id: CanId::standard(0x700).unwrap(),
        response_id: CanId::standard(0x701).unwrap(),
        format,
        bit_rate_switch: format == CanFormat::Fd,
        max_dlc: if format == CanFormat::Fd { 15 } else { 8 },
        padding: TxPadding::Minimal { byte: 0xcc },
    }
}

fn session(endpoint: CanEndpoint) -> Session {
    let limits = endpoint.limits();
    Session::new(limits.max_cto, limits.max_dto, limits.padding).unwrap()
}

fn observed(endpoint: CanEndpoint, data: &[u8], dlc: u8) -> Observed<CanFrame> {
    let cfg = endpoint.config();
    Observed {
        id: RawEventId {
            source: cfg.source,
            sequence: 1,
        },
        channel: cfg.channel,
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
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
    }
}

#[test]
fn configuration_validates_capacity_flags_and_route_conflicts() {
    let cfg = config(CanFormat::Classic);
    let ep = CanEndpoint::new(cfg).unwrap();
    assert_eq!(ep.limits().max_cto, 8);
    assert_eq!(ep.limits().max_dto, 8);
    assert_eq!(ep.limits().padding, Padding::AllowTrailing);
    assert_eq!(
        CanEndpoint::new(Config { max_dlc: 7, ..cfg }),
        Err(Error::InsufficientCapacity)
    );
    assert_eq!(
        CanEndpoint::new(Config { max_dlc: 9, ..cfg }),
        Err(Error::InvalidDlc)
    );
    assert_eq!(
        CanEndpoint::new(Config {
            bit_rate_switch: true,
            ..cfg
        }),
        Err(Error::InvalidFlags)
    );
    assert_eq!(
        CanEndpoint::new(Config {
            response_id: cfg.request_id,
            ..cfg
        }),
        Err(Error::IdenticalIds)
    );
    let swapped = CanEndpoint::new(Config {
        request_id: cfg.response_id,
        response_id: cfg.request_id,
        ..cfg
    })
    .unwrap();
    assert!(ep.conflicts(swapped));
    assert!(!ep.conflicts(
        CanEndpoint::new(Config {
            source: SourceId::new(99),
            ..cfg
        })
        .unwrap()
    ));
    assert!(!ep.conflicts(
        CanEndpoint::new(Config {
            channel: ChannelId::new(99),
            ..cfg
        })
        .unwrap()
    ));
    assert!(!ep.conflicts(
        CanEndpoint::new(Config {
            request_id: CanId::extended(0x700).unwrap(),
            response_id: CanId::extended(0x701).unwrap(),
            ..cfg
        })
        .unwrap()
    ));
    assert_eq!(
        CanEndpoint::new(config(CanFormat::Fd))
            .unwrap()
            .limits()
            .max_cto,
        64
    );
}

#[test]
fn classic_cto_framing_has_no_isotp_header_and_fixed_padding_is_explicit() {
    let cfg = config(CanFormat::Classic);
    let ep = CanEndpoint::new(cfg).unwrap();
    let mut client = session(ep);
    let command = client.connect().unwrap();
    let frame = ep.encode(&command, client.state()).unwrap();
    assert_eq!(frame.id(), cfg.request_id);
    assert_eq!(frame.dlc(), 2);
    assert_eq!(frame.data(), &[0xff, 0]);
    assert_eq!(frame.flags(), CanFrameFlags::CLASSIC);
    let fixed = CanEndpoint::new(Config {
        padding: TxPadding::Fixed { byte: 0xa5 },
        ..cfg
    })
    .unwrap();
    let frame = fixed.encode(&command, client.state()).unwrap();
    assert_eq!(frame.dlc(), 8);
    assert_eq!(frame.data(), &[0xff, 0, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]);
    assert_eq!(
        ep.encode(&command, State::RecoveryRequired),
        Err(Error::RecoveryRequired)
    );
}

#[test]
fn fd_dlc_rounding_never_exceeds_negotiated_cto_limit() {
    let ep = CanEndpoint::new(config(CanFormat::Fd)).unwrap();
    let mut client = session(ep);
    client.connect().unwrap();
    client.receive(&[0xff, 1, 0, 12, 12, 0, 1, 1]).unwrap();
    let access = WriteAccess {
        transmit_armed: true,
        context_revision: 1,
        compatibility: Compatibility::Match,
        mismatch_acknowledged: false,
    };
    client
        .prepare_write(0, 0, &[1, 2, 3, 4, 5, 6, 7, 8], access)
        .unwrap();
    client.receive(&[0xff]).unwrap();
    let command = client.download_prepared(access).unwrap();
    let frame = ep.encode(&command, client.state()).unwrap();
    assert_eq!(frame.dlc(), 9);
    assert_eq!(frame.data(), &[0xf0, 8, 1, 2, 3, 4, 5, 6, 7, 8, 0xcc, 0xcc]);
    assert!(frame.flags().bit_rate_switch);
    let mut narrower = session(ep);
    narrower.connect().unwrap();
    narrower.receive(&[0xff, 1, 0, 10, 12, 0, 1, 1]).unwrap();
    assert_eq!(
        ep.encode(&command, narrower.state()),
        Err(Error::UnrepresentableLength {
            actual: 12,
            maximum: 10
        })
    );
    let fixed = CanEndpoint::new(Config {
        padding: TxPadding::Fixed { byte: 0 },
        ..ep.config()
    })
    .unwrap();
    assert_eq!(
        fixed.encode(&command, client.state()),
        Err(Error::UnrepresentableLength {
            actual: 64,
            maximum: 12
        })
    );
}

#[test]
fn rx_route_filters_source_channel_direction_and_id_representation() {
    let ep = CanEndpoint::new(config(CanFormat::Classic)).unwrap();
    let reply = observed(ep, &[0xff, 1, 0, 8, 8, 0, 1, 1], 8);
    let mut wrong = reply;
    wrong.id.source = SourceId::new(3);
    assert_eq!(ep.receive(&wrong, State::Disconnected), Ok(None));
    wrong = reply;
    wrong.channel = ChannelId::new(4);
    assert_eq!(ep.receive(&wrong, State::Disconnected), Ok(None));
    wrong = reply;
    wrong.direction = EventDirection::Tx;
    assert_eq!(ep.receive(&wrong, State::Disconnected), Ok(None));
    wrong = reply;
    wrong.value = CanFrame::new(
        CanId::extended(ep.config().response_id.raw()).unwrap(),
        CanFrameFlags::CLASSIC,
        8,
        reply.value.data(),
    )
    .unwrap();
    assert_eq!(ep.receive(&wrong, State::Disconnected), Ok(None));
    wrong.value = CanFrame::new(
        ep.config().response_id,
        CanFrameFlags::FD,
        8,
        reply.value.data(),
    )
    .unwrap();
    assert_eq!(
        ep.receive(&wrong, State::Disconnected),
        Err(Error::FormatChanged)
    );
    wrong.value = CanFrame::new(
        ep.config().response_id,
        CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        },
        8,
        &[],
    )
    .unwrap();
    assert_eq!(
        ep.receive(&wrong, State::Disconnected),
        Err(Error::RemoteFrame)
    );
    wrong.value = CanFrame::new(ep.config().response_id, CanFrameFlags::CLASSIC, 0, &[]).unwrap();
    assert_eq!(
        ep.receive(&wrong, State::Disconnected),
        Err(Error::EmptyPacket)
    );
    assert_eq!(
        ep.receive(&reply, State::Disconnected),
        Ok(Some(reply.value.data()))
    );
}

#[test]
fn response_and_dto_capacity_are_independent() {
    let ep = CanEndpoint::new(config(CanFormat::Fd)).unwrap();
    let mut client = session(ep);
    client.connect().unwrap();
    client.receive(&[0xff, 1, 0, 8, 12, 0, 1, 1]).unwrap();
    let dto = observed(ep, &[0; 12], 9);
    assert_eq!(ep.receive(&dto, client.state()), Ok(Some(dto.value.data())));
    let res = observed(ep, &[0xff; 12], 9);
    assert_eq!(
        ep.receive(&res, client.state()),
        Err(Error::PacketTooLarge {
            actual: 12,
            maximum: 8
        })
    );
    let dto = observed(ep, &[0; 16], 10);
    assert_eq!(
        ep.receive(&dto, client.state()),
        Err(Error::PacketTooLarge {
            actual: 16,
            maximum: 12
        })
    );
}

#[test]
fn scheduler_admission_respects_physical_permission_and_never_repeats() {
    let ep = CanEndpoint::new(config(CanFormat::Classic)).unwrap();
    let channel = ep.config().channel;
    let mut client = session(ep);
    let command = client.connect().unwrap();
    let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
    scheduler
        .register_channel(channel, TargetKind::Physical)
        .unwrap();
    let denied = TxAuthorization::new([channel]);
    assert_eq!(
        ep.submit(
            &command,
            client.state(),
            &mut scheduler,
            &denied,
            Duration::ZERO
        ),
        Err(SubmitError::Scheduler(TxError::Denied(
            TxDenial::PhysicalNotConfirmed(channel)
        )))
    );
    assert!(scheduler.poll(Duration::ZERO).unwrap().is_empty());
    let auth = denied.with_allow_physical(true);
    let job = ep
        .submit(
            &command,
            client.state(),
            &mut scheduler,
            &auth,
            Duration::ZERO,
        )
        .unwrap();
    let requests = scheduler.poll(Duration::ZERO).unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].job, job);
    assert_eq!(requests[0].frame.data(), &[0xff, 0]);
    scheduler
        .confirm(
            requests[0].request,
            Duration::ZERO,
            TimestampOrigin::Synthetic,
        )
        .unwrap();
    assert!(scheduler.poll(Duration::from_secs(1)).unwrap().is_empty());
}

#[test]
fn routed_classic_and_fd_read_write_against_virtual_ecu() {
    for (format, granularity, max_cto, max_dlc, data) in [
        (
            CanFormat::Classic,
            AddressGranularity::Byte,
            8,
            8,
            &[1, 2, 3, 4][..],
        ),
        (
            CanFormat::Fd,
            AddressGranularity::Dword,
            12,
            9,
            &[1, 2, 3, 4, 5, 6, 7, 8][..],
        ),
    ] {
        let ep = CanEndpoint::new(Config {
            max_dlc,
            ..config(format)
        })
        .unwrap();
        let mut client = session(ep);
        let memory = [0; 8];
        let regions = [MemoryRegion {
            extension: 1,
            base: 0x100,
            data: &memory,
            access: ReadAccess::Allowed,
        }];
        let mut ecu = VirtualEcu::new(
            EcuConfig {
                byte_order: ByteOrder::LittleEndian,
                granularity,
                max_cto,
                max_dto: u16::from(max_cto),
                calibration_locked: false,
            },
            &regions,
        )
        .unwrap()
        .with_writable_regions(&[0], 8)
        .unwrap();
        let access = WriteAccess {
            transmit_armed: true,
            context_revision: 1,
            compatibility: Compatibility::Match,
            mismatch_acknowledged: false,
        };
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(ep.config().channel, TargetKind::Virtual)
            .unwrap();
        let auth = TxAuthorization::new([ep.config().channel]);
        macro_rules! exchange {
            ($command:expr, $expected:pat) => {{
                let command = $command.unwrap();
                ep.submit(
                    &command,
                    client.state(),
                    &mut scheduler,
                    &auth,
                    Duration::ZERO,
                )
                .unwrap();
                let req = scheduler.poll(Duration::ZERO).unwrap();
                assert_eq!(req.len(), 1);
                // The exact logical request fits the chosen legal DLC in this fixture.
                assert_eq!(req[0].frame.data(), command.as_bytes());
                let reply = ecu.process(req[0].frame.data()).unwrap();
                scheduler
                    .confirm(req[0].request, Duration::ZERO, TimestampOrigin::Synthetic)
                    .unwrap();
                let reply = observed(
                    ep,
                    reply.as_bytes(),
                    if reply.as_bytes().len() == 12 {
                        9
                    } else {
                        reply.as_bytes().len() as u8
                    },
                );
                let packet = ep.receive(&reply, client.state()).unwrap().unwrap();
                assert!(matches!(client.receive(packet).unwrap(), $expected));
            }};
        }
        exchange!(client.connect(), Response::Connected(_));
        exchange!(
            client.prepare_write(0x100, 1, data, access),
            Response::WritePrepared
        );
        exchange!(client.download_prepared(access), Response::Written);
        let command = client
            .short_upload(0x100, 1, (data.len() / granularity.bytes()) as u8)
            .unwrap();
        let wire = ep.encode(&command, client.state()).unwrap();
        let reply = ecu.process(wire.data()).unwrap();
        let reply = observed(
            ep,
            reply.as_bytes(),
            if reply.as_bytes().len() == 12 {
                9
            } else {
                reply.as_bytes().len() as u8
            },
        );
        let packet = ep.receive(&reply, client.state()).unwrap().unwrap();
        assert_eq!(client.receive(packet), Ok(Response::Read(data)));
        assert_eq!(memory, [0; 8]);
    }
}
