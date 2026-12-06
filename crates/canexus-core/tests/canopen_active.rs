//! Active SDO client, independent wire vectors and virtual node integration.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    canopen::{
        nmt,
        sdo::{
            self,
            client::{
                self, Authorization, Config, Endpoint, Error, Permission, Poll, Request, Status,
                Transfer, Update,
            },
            virtual_node::{self, Access, Fixture, Length, Node},
            Object,
        },
        Heartbeat, NetworkMonitor, NmtCommand, NmtTarget, NodeId, Presence,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::time::Duration;

const OBJECT: Object = Object {
    index: 0x2000,
    subindex: 1,
};
const READ_ONLY: Object = Object {
    index: 0x2001,
    subindex: 0,
};
const WRITE_ONLY: Object = Object {
    index: 0x2002,
    subindex: 0,
};
const SOURCE: SourceId = SourceId::new(1);
const CHANNEL: ChannelId = ChannelId::new(2);

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn node(raw: u8) -> NodeId {
    NodeId::new(raw).unwrap()
}

fn config(raw: u8, generation: u64) -> Config {
    Config {
        endpoint: Endpoint {
            source: SOURCE,
            channel: CHANNEL,
            node: node(raw),
            generation,
        },
        max_payload: 4096,
        confirmation_timeout: ms(10),
        response_timeout: ms(10),
        transfer_timeout: ms(20_000),
    }
}

fn auth(config: Config) -> Authorization {
    Authorization {
        endpoint: config.endpoint,
        permission: Permission::ReadWrite,
        state: Some(Heartbeat::PreOperational),
    }
}

fn node_config(raw: u8) -> virtual_node::Config {
    virtual_node::Config {
        node: node(raw),
        max_objects: 8,
        max_bytes: 20_000,
        max_transfer: 4096,
        heartbeat_period: ms(10),
        sdo_timeout: ms(10),
    }
}

fn simulator(raw: u8, initial: &[u8]) -> Node {
    let fixtures = [
        Fixture {
            object: OBJECT,
            initial,
            access: Access::ReadWrite,
            length: Length::Variable(4096),
        },
        Fixture {
            object: READ_ONLY,
            initial: &[7, 8],
            access: Access::ReadOnly,
            length: Length::Fixed,
        },
        Fixture {
            object: WRITE_ONLY,
            initial: &[1],
            access: Access::WriteOnly,
            length: Length::Fixed,
        },
    ];
    let mut node = Node::new(node_config(raw), &fixtures, Duration::ZERO).unwrap();
    let boot = node.poll_heartbeat(Duration::ZERO).unwrap().unwrap();
    assert_eq!(boot.data(), &[0]);
    node
}

fn frame(id: u16, bytes: &[u8]) -> CanFrame {
    CanFrame::new(
        CanId::standard(id).unwrap(),
        CanFrameFlags::CLASSIC,
        bytes.len() as u8,
        bytes,
    )
    .unwrap()
}

fn init(command: u8, object: Object, data: [u8; 4]) -> [u8; 8] {
    let [low, high] = object.index.to_le_bytes();
    [
        command,
        low,
        high,
        object.subindex,
        data[0],
        data[1],
        data[2],
        data[3],
    ]
}

fn observed(sequence: u64, value: CanFrame) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: CHANNEL,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(9),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value,
    }
}

fn proposal(transfer: &mut Transfer<'_>, at: Duration, auth: Authorization) -> client::Proposal {
    let Poll::Frame(proposal) = transfer.poll(at, auth).unwrap() else {
        panic!("expected frame proposal");
    };
    proposal
}

fn exchange(
    transfer: &mut Transfer<'_>,
    server: &mut Node,
    auth: Authorization,
    tick: &mut u64,
) -> Result<client::Completion, Error> {
    loop {
        *tick += 1;
        let at = ms(*tick);
        let outgoing = proposal(transfer, at, auth);
        transfer.confirm(outgoing.token, true, at, auth)?;
        let reply = server.receive(&outgoing.frame, at).unwrap().unwrap();
        *tick += 1;
        match transfer.on_rx(
            auth.endpoint.generation,
            &observed(*tick, reply),
            ms(*tick),
            auth,
        )? {
            Update::Progress => {}
            Update::Complete(done) => return Ok(done),
            Update::Ignored => panic!("unexpected ignored response"),
        }
    }
}

#[test]
fn independent_expedited_wire_vectors_and_confirmation_semantics() {
    let config = config(1, 7);
    let auth = auth(config);
    let mut transfer = Transfer::new(config, OBJECT, Request::Upload, auth, ms(0)).unwrap();
    let request = proposal(&mut transfer, ms(0), auth);
    assert_eq!(request.frame.id(), CanId::standard(0x601).unwrap());
    assert_eq!(request.frame.data(), &init(0x40, OBJECT, [0; 4]));
    assert_eq!(transfer.poll(ms(1), auth), Ok(Poll::Pending));
    let response = observed(1, frame(0x581, &init(0x4b, OBJECT, [0xaa, 0xbb, 0, 0])));
    assert_eq!(
        transfer.on_rx(7, &response, ms(1), auth),
        Ok(Update::Ignored)
    );
    let mut wrong = request.token;
    wrong.index += 1;
    assert_eq!(
        transfer.confirm(wrong, true, ms(1), auth),
        Err(Error::WrongConfirmation)
    );
    assert_eq!(transfer.acknowledged_bytes(), 0);
    transfer.confirm(request.token, true, ms(1), auth).unwrap();
    assert_eq!(
        transfer.confirm(request.token, true, ms(1), auth),
        Err(Error::NoPendingFrame)
    );
    let Update::Complete(done) = transfer.on_rx(7, &response, ms(2), auth).unwrap() else {
        panic!("expected completion");
    };
    assert_eq!(done.response.event, response.id);
    assert_eq!(done.response.timestamp, response.timestamp);
    assert_eq!(done.size, Some(2));
    assert_eq!(transfer.uploaded(), Some((done, &[0xaa, 0xbb][..])));
    assert_eq!(transfer.acknowledged_bytes(), 2);

    for (bytes, command) in [
        (&[1][..], 0x2f),
        (&[1, 2][..], 0x2b),
        (&[1, 2, 3][..], 0x27),
        (&[1, 2, 3, 4][..], 0x23),
    ] {
        let mut transfer =
            Transfer::new(config, OBJECT, Request::Download(bytes), auth, ms(0)).unwrap();
        let request = proposal(&mut transfer, ms(0), auth);
        assert_eq!(request.frame.data()[0], command);
        assert_eq!(&request.frame.data()[4..4 + bytes.len()], bytes);
        transfer.confirm(request.token, true, ms(1), auth).unwrap();
        assert_eq!(transfer.acknowledged_bytes(), 0);
        let response = observed(2, frame(0x581, &init(0x60, OBJECT, [0; 4])));
        let Update::Complete(done) = transfer.on_rx(7, &response, ms(2), auth).unwrap() else {
            panic!("expected completion");
        };
        assert_eq!(done.size, Some(bytes.len()));
        assert_eq!(transfer.acknowledged_bytes(), bytes.len());
        assert!(transfer.uploaded().is_none());
    }
}

#[test]
fn virtual_round_trip_zero_expedited_segmented_and_four_kibibytes() {
    let mut server = simulator(1, &[0]);
    let mut tick = 0;
    for (index, len) in [0, 1, 2, 3, 4, 5, 7, 8, 14, 15, 4096]
        .into_iter()
        .enumerate()
    {
        let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let write = config(1, 2 * index as u64 + 1);
        let mut transfer = Transfer::new(
            write,
            OBJECT,
            Request::Download(&payload),
            auth(write),
            ms(tick),
        )
        .unwrap();
        let done = exchange(&mut transfer, &mut server, auth(write), &mut tick).unwrap();
        assert_eq!(done.size, Some(len));
        assert_eq!(server.value(OBJECT), Some(payload.as_slice()));
        let read = config(1, write.endpoint.generation + 1);
        let mut transfer =
            Transfer::new(read, OBJECT, Request::Upload, auth(read), ms(tick)).unwrap();
        let done = exchange(&mut transfer, &mut server, auth(read), &mut tick).unwrap();
        assert_eq!(done.size, Some(len));
        assert_eq!(transfer.uploaded().unwrap().1, payload);
    }
}

#[test]
fn authorization_is_required_and_revocation_stops_future_proposals() {
    let config = config(1, 1);
    let allowed = auth(config);
    for denied in [
        Authorization {
            permission: Permission::Denied,
            ..allowed
        },
        Authorization {
            permission: Permission::ReadOnly,
            ..allowed
        },
        Authorization {
            state: None,
            ..allowed
        },
        Authorization {
            state: Some(Heartbeat::Stopped),
            ..allowed
        },
        Authorization {
            endpoint: Endpoint {
                generation: 2,
                ..allowed.endpoint
            },
            ..allowed
        },
    ] {
        assert_eq!(
            Transfer::new(config, OBJECT, Request::Download(&[1]), denied, ms(0)).err(),
            Some(Error::Unauthorized)
        );
    }
    let readonly = Authorization {
        permission: Permission::ReadOnly,
        ..allowed
    };
    let mut transfer = Transfer::new(config, OBJECT, Request::Upload, readonly, ms(0)).unwrap();
    let request = proposal(&mut transfer, ms(0), readonly);
    let revoked = Authorization {
        permission: Permission::Denied,
        ..allowed
    };
    assert_eq!(
        transfer.confirm(request.token, true, ms(1), revoked),
        Err(Error::Unauthorized)
    );
    assert_eq!(transfer.status(), Status::Failed(Error::Unauthorized));
    assert_eq!(transfer.poll(ms(2), allowed), Err(Error::Unauthorized));
}

#[test]
fn scoped_response_epoch_source_channel_direction_and_order() {
    let config = config(1, 11);
    let auth = auth(config);
    let mut transfer = Transfer::new(config, OBJECT, Request::Upload, auth, ms(0)).unwrap();
    let request = proposal(&mut transfer, ms(0), auth);
    transfer.confirm(request.token, true, ms(0), auth).unwrap();
    let response = observed(10, frame(0x581, &init(0x41, OBJECT, 8_u32.to_le_bytes())));
    for (generation, foreign) in [
        (10, response),
        (
            11,
            Observed {
                id: RawEventId {
                    source: SourceId::new(2),
                    sequence: 10,
                },
                ..response
            },
        ),
        (
            11,
            Observed {
                channel: ChannelId::new(9),
                ..response
            },
        ),
        (
            11,
            Observed {
                direction: EventDirection::Tx,
                ..response
            },
        ),
        (
            11,
            Observed {
                value: frame(0x582, response.value.data()),
                ..response
            },
        ),
    ] {
        assert_eq!(
            transfer.on_rx(generation, &foreign, ms(1), auth),
            Ok(Update::Ignored)
        );
    }
    assert_eq!(
        transfer.on_rx(11, &response, ms(1), auth),
        Ok(Update::Progress)
    );
    let request = proposal(&mut transfer, ms(2), auth);
    assert_eq!(request.frame.data(), &[0x60, 0, 0, 0, 0, 0, 0, 0]);
    transfer.confirm(request.token, true, ms(2), auth).unwrap();
    assert_eq!(
        transfer.on_rx(11, &response, ms(3), auth),
        Err(Error::StaleResponse)
    );
    let first = observed(11, frame(0x581, &[0, 1, 2, 3, 4, 5, 6, 7]));
    assert_eq!(
        transfer.on_rx(11, &first, ms(3), auth),
        Ok(Update::Progress)
    );
    let request = proposal(&mut transfer, ms(4), auth);
    assert_eq!(request.frame.data()[0], 0x70);
    transfer.confirm(request.token, true, ms(4), auth).unwrap();
    let last = observed(12, frame(0x581, &[0x1d, 8, 0, 0, 0, 0, 0, 0]));
    assert!(matches!(
        transfer.on_rx(11, &last, ms(5), auth),
        Ok(Update::Complete(_))
    ));
    assert_eq!(transfer.uploaded().unwrap().1, &[1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn timeouts_failure_cancel_loss_and_restart_are_terminal() {
    let config = config(1, 1);
    let auth = auth(config);
    let start = || Transfer::new(config, OBJECT, Request::Upload, auth, ms(0)).unwrap();
    let mut transfer = start();
    proposal(&mut transfer, ms(0), auth);
    assert_eq!(transfer.poll(ms(9), auth), Ok(Poll::Pending));
    assert_eq!(transfer.poll(ms(10), auth), Err(Error::ConfirmationTimeout));

    let mut transfer = start();
    let request = proposal(&mut transfer, ms(0), auth);
    transfer.confirm(request.token, true, ms(1), auth).unwrap();
    assert_eq!(transfer.poll(ms(10), auth), Ok(Poll::Pending));
    assert_eq!(transfer.poll(ms(11), auth), Err(Error::ResponseTimeout));

    let mut transfer = start();
    assert_eq!(transfer.poll(ms(20_000), auth), Err(Error::TransferTimeout));
    let mut transfer = start();
    let request = proposal(&mut transfer, ms(1), auth);
    assert_eq!(
        transfer.confirm(request.token, true, ms(0), auth),
        Err(Error::TimeRegression)
    );
    let mut transfer = start();
    let request = proposal(&mut transfer, ms(0), auth);
    assert_eq!(
        transfer.confirm(request.token, false, ms(1), auth),
        Err(Error::TransmissionFailed)
    );

    let mut transfer = start();
    transfer.cancel();
    assert_eq!(transfer.poll(ms(0), auth), Err(Error::Cancelled));
    let mut transfer = start();
    transfer.note_loss();
    assert_eq!(transfer.poll(ms(0), auth), Err(Error::CaptureLoss));
    let mut transfer = start();
    let boot = observed(1, frame(0x701, &[0]));
    assert_eq!(
        transfer.on_rx(1, &boot, ms(1), auth),
        Err(Error::ServerRestarted)
    );
    assert!(transfer.uploaded().is_none());
}

#[test]
fn invalid_response_and_unknown_size_are_explicit() {
    let config = config(1, 1);
    let auth = auth(config);
    let start = || {
        let mut transfer = Transfer::new(config, OBJECT, Request::Upload, auth, ms(0)).unwrap();
        let request = proposal(&mut transfer, ms(0), auth);
        transfer.confirm(request.token, true, ms(0), auth).unwrap();
        transfer
    };
    let mut transfer = start();
    let wrong = observed(1, frame(0x581, &init(0x43, READ_ONLY, [1; 4])));
    assert_eq!(
        transfer.on_rx(1, &wrong, ms(1), auth),
        Err(Error::ObjectMismatch)
    );
    let mut transfer = start();
    let wrong = observed(1, frame(0x581, &[0x43; 7]));
    assert_eq!(
        transfer.on_rx(1, &wrong, ms(1), auth),
        Err(Error::Decode(sdo::DecodeError::InvalidLength(7)))
    );
    let mut transfer = start();
    let response = observed(1, frame(0x581, &init(0x42, OBJECT, [1, 2, 3, 4])));
    let Update::Complete(done) = transfer.on_rx(1, &response, ms(1), auth).unwrap() else {
        panic!("expected completion");
    };
    assert_eq!(done.size, None);
    assert_eq!(transfer.uploaded().unwrap().1, &[1, 2, 3, 4]);
    let mut transfer = start();
    let response = observed(1, frame(0x581, &init(0x41, OBJECT, 4097_u32.to_le_bytes())));
    assert_eq!(
        transfer.on_rx(1, &response, ms(1), auth),
        Err(Error::CapacityExceeded)
    );
    assert!(transfer.uploaded().is_none());
}

#[test]
fn local_protocol_failure_allows_one_authorized_abort_proposal() {
    let c = config(1, 41);
    let permit = auth(c);
    let mut transfer = Transfer::new(c, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    let outgoing = proposal(&mut transfer, ms(0), permit);
    transfer
        .confirm(outgoing.token, true, ms(0), permit)
        .unwrap();
    let wrong_phase = observed(1, frame(0x581, &[0; 8]));
    assert_eq!(
        transfer.on_rx(41, &wrong_phase, ms(1), permit),
        Err(Error::UnexpectedMessage)
    );
    assert_eq!(transfer.status(), Status::Failed(Error::UnexpectedMessage));

    let denied = Authorization {
        permission: Permission::Denied,
        ..permit
    };
    assert_eq!(transfer.propose_abort(denied), Err(Error::Unauthorized));
    let wrong_generation = Authorization {
        endpoint: Endpoint {
            generation: 42,
            ..permit.endpoint
        },
        ..permit
    };
    assert_eq!(
        transfer.propose_abort(wrong_generation),
        Err(Error::Unauthorized)
    );
    let abort = transfer.propose_abort(permit).unwrap().unwrap();
    assert_eq!(&abort.frame.data()[..4], &[0x80, 0x00, 0x20, 1]);
    assert_eq!(
        u32::from_le_bytes(abort.frame.data()[4..8].try_into().unwrap()),
        0x0504_0001
    );
    assert_eq!(transfer.propose_abort(permit).unwrap(), None);
    assert_eq!(transfer.status(), Status::Failed(Error::UnexpectedMessage));
}

#[test]
fn remote_abort_does_not_create_outgoing_abort_proposal() {
    let c = config(1, 42);
    let permit = auth(c);
    let mut transfer = Transfer::new(c, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    let outgoing = proposal(&mut transfer, ms(0), permit);
    transfer
        .confirm(outgoing.token, true, ms(0), permit)
        .unwrap();
    let remote = observed(
        1,
        frame(0x581, &init(0x80, OBJECT, 0x0602_0000_u32.to_le_bytes())),
    );
    assert!(matches!(
        transfer.on_rx(42, &remote, ms(1), permit),
        Err(Error::Abort(_))
    ));
    assert_eq!(transfer.propose_abort(permit).unwrap(), None);
}

#[test]
fn unsupported_mode_failure_preserves_reason_and_proposes_command_abort() {
    let c = config(1, 44);
    let permit = auth(c);
    let mut transfer = Transfer::new(c, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    let outgoing = proposal(&mut transfer, ms(0), permit);
    transfer
        .confirm(outgoing.token, true, ms(0), permit)
        .unwrap();
    let unsupported = observed(1, frame(0x581, &init(0xa0, OBJECT, [0; 4])));
    assert_eq!(
        transfer.on_rx(44, &unsupported, ms(1), permit),
        Err(Error::Unsupported(0xa0))
    );
    assert_eq!(transfer.status(), Status::Failed(Error::Unsupported(0xa0)));
    let abort = transfer.propose_abort(permit).unwrap().unwrap();
    assert_eq!(
        u32::from_le_bytes(abort.frame.data()[4..8].try_into().unwrap()),
        0x0504_0001
    );
    assert_eq!(transfer.status(), Status::Failed(Error::Unsupported(0xa0)));
}

#[test]
fn access_unknown_object_and_length_abort_codes_retain_provenance() {
    let mut server = simulator(1, &[1, 2]);
    let mut tick = 0;
    for (index, (object, request, code)) in [
        (READ_ONLY, Request::Download(&[1, 2]), 0x0601_0002),
        (WRITE_ONLY, Request::Upload, 0x0601_0001),
        (WRITE_ONLY, Request::Download(&[1, 2]), 0x0607_0012),
        (
            Object {
                index: 0x2000,
                subindex: 2,
            },
            Request::Upload,
            0x0609_0011,
        ),
        (
            Object {
                index: 0x9999,
                subindex: 0,
            },
            Request::Upload,
            0x0602_0000,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let config = config(1, index as u64 + 1);
        let mut transfer = Transfer::new(config, object, request, auth(config), ms(tick)).unwrap();
        let Err(Error::Abort(evidence)) =
            exchange(&mut transfer, &mut server, auth(config), &mut tick)
        else {
            panic!("expected abort");
        };
        assert_eq!(evidence.value, code);
        assert_eq!(evidence.event.sequence, tick);
        assert!(matches!(transfer.status(), Status::Failed(Error::Abort(_))));
    }
    assert_eq!(server.value(READ_ONLY), Some(&[7, 8][..]));
    assert_eq!(server.value(WRITE_ONLY), Some(&[1][..]));
}

#[test]
fn server_partial_download_never_commits_after_toggle_or_timeout() {
    let mut server = simulator(1, &[9, 9]);
    let initial = frame(0x601, &init(0x21, OBJECT, 8_u32.to_le_bytes()));
    let response = server.receive(&initial, ms(1)).unwrap().unwrap();
    assert_eq!(response.data(), &init(0x60, OBJECT, [0; 4]));
    let first = frame(0x601, &[0, 1, 2, 3, 4, 5, 6, 7]);
    server.receive(&first, ms(2)).unwrap().unwrap();
    assert_eq!(server.value(OBJECT), Some(&[9, 9][..]));
    let wrong = frame(0x601, &[0x0d, 8, 0, 0, 0, 0, 0, 0]);
    let reply = server.receive(&wrong, ms(3)).unwrap().unwrap();
    assert_eq!(
        sdo::decode(&reply).unwrap().unwrap().message,
        sdo::Message::Abort(OBJECT, 0x0503_0000)
    );
    assert_eq!(server.value(OBJECT), Some(&[9, 9][..]));
    server.receive(&initial, ms(4)).unwrap().unwrap();
    server.receive(&first, ms(5)).unwrap().unwrap();
    let correct = frame(0x601, &[0x1d, 8, 0, 0, 0, 0, 0, 0]);
    let reply = server.receive(&correct, ms(15)).unwrap().unwrap();
    assert_eq!(
        sdo::decode(&reply).unwrap().unwrap().message,
        sdo::Message::Abort(OBJECT, 0x0504_0000)
    );
    assert_eq!(server.value(OBJECT), Some(&[9, 9][..]));
}

#[test]
fn lost_final_reply_never_claims_write_success_even_if_device_changed() {
    let mut server = simulator(1, &[9]);
    let config = config(1, 1);
    let auth = auth(config);
    let mut transfer = Transfer::new(config, OBJECT, Request::Download(&[2]), auth, ms(0)).unwrap();
    let request = proposal(&mut transfer, ms(1), auth);
    transfer.confirm(request.token, true, ms(1), auth).unwrap();
    let _lost = server.receive(&request.frame, ms(1)).unwrap().unwrap();
    assert_eq!(server.value(OBJECT), Some(&[2][..]));
    server.disconnect();
    assert_eq!(transfer.poll(ms(11), auth), Err(Error::ResponseTimeout));
    assert_eq!(transfer.acknowledged_bytes(), 0);
    assert!(matches!(
        transfer.status(),
        Status::Failed(Error::ResponseTimeout)
    ));
    server.reconnect(ms(12)).unwrap();
    assert_eq!(server.poll_heartbeat(ms(12)).unwrap().unwrap().data(), &[0]);
    assert_eq!(server.value(OBJECT), Some(&[2][..]));
}

#[test]
fn two_virtual_nodes_nmt_targeting_heartbeat_and_monitoring() {
    let mut a = simulator(1, &[1]);
    let mut b = simulator(2, &[2]);
    let mut monitor = NetworkMonitor::new(SOURCE, CHANNEL);
    for (sequence, node) in [&mut a, &mut b].into_iter().enumerate() {
        let heartbeat = node.poll_heartbeat(ms(10)).unwrap().unwrap();
        monitor
            .observe(&observed(sequence as u64, heartbeat), ms(10))
            .unwrap();
    }
    assert_eq!(monitor.nodes().count(), 2);
    let target = NmtTarget::Node(node(1));
    let permit = nmt::Authorization {
        source: SOURCE,
        channel: CHANNEL,
        target,
        allowed: true,
    };
    assert_eq!(
        nmt::plan(SOURCE, CHANNEL, NmtTarget::All, NmtCommand::Stop, permit),
        Err(nmt::Error::Unauthorized)
    );
    let start = nmt::plan(SOURCE, CHANNEL, target, NmtCommand::Start, permit).unwrap();
    assert_eq!(start.frame.data(), &[1, 1]);
    assert!(a.receive(&start.frame, ms(11)).unwrap().is_none());
    assert!(b.receive(&start.frame, ms(11)).unwrap().is_none());
    assert_eq!(a.state(), Some(Heartbeat::Operational));
    assert_eq!(b.state(), Some(Heartbeat::PreOperational));
    let heartbeat = a.poll_heartbeat(ms(20)).unwrap().unwrap();
    monitor.observe(&observed(2, heartbeat), ms(20)).unwrap();
    assert_eq!(
        monitor.node(node(1)).unwrap().heartbeat.unwrap().value,
        Heartbeat::Operational
    );
    assert_eq!(
        monitor.presence(node(2), ms(20), ms(10)).unwrap(),
        Presence::TimedOut { age: ms(10) }
    );
    let all = nmt::Authorization {
        target: NmtTarget::All,
        ..permit
    };
    let stop = nmt::plan(SOURCE, CHANNEL, NmtTarget::All, NmtCommand::Stop, all).unwrap();
    assert_eq!(stop.frame.data(), &[2, 0]);
    a.receive(&stop.frame, ms(21)).unwrap();
    b.receive(&stop.frame, ms(21)).unwrap();
    assert_eq!(a.state(), Some(Heartbeat::Stopped));
    assert_eq!(b.state(), Some(Heartbeat::Stopped));
    let read = frame(0x601, &init(0x40, OBJECT, [0; 4]));
    assert!(a.receive(&read, ms(22)).unwrap().is_none());
    let reset = nmt::plan(SOURCE, CHANNEL, target, NmtCommand::ResetNode, permit).unwrap();
    a.receive(&reset.frame, ms(23)).unwrap();
    assert_eq!(a.poll_heartbeat(ms(23)).unwrap().unwrap().data(), &[0]);
    assert_eq!(a.state(), Some(Heartbeat::PreOperational));
    assert_eq!(b.state(), Some(Heartbeat::Stopped));
}

#[test]
fn simulator_resource_limits_and_duplicate_objects_are_checked() {
    let fixture = Fixture {
        object: OBJECT,
        initial: &[1, 2],
        access: Access::ReadWrite,
        length: Length::Variable(4),
    };
    let config = node_config(1);
    assert_eq!(
        Node::new(config, &[fixture, fixture], ms(0)).err(),
        Some(virtual_node::Error::InvalidObject(OBJECT))
    );
    let limited = virtual_node::Config {
        max_bytes: 4097,
        ..config
    };
    assert_eq!(
        Node::new(limited, &[fixture], ms(0)).err(),
        Some(virtual_node::Error::CapacityExceeded)
    );
    let invalid = Fixture {
        length: Length::Variable(1),
        ..fixture
    };
    assert_eq!(
        Node::new(config, &[invalid], ms(0)).err(),
        Some(virtual_node::Error::InvalidLength(OBJECT))
    );
}

fn block_config(raw: u8, generation: u64) -> sdo::block::client::Config {
    sdo::block::client::Config {
        transport: config(raw, generation),
        block_size: sdo::block::BlockSize::new(4).unwrap(),
        crc: true,
        require_crc: true,
        max_retries: 3,
    }
}

fn block_server(raw: u8, initial: &[u8], crc: bool) -> Node {
    let mut server = simulator(raw, initial);
    server
        .enable_block(virtual_node::BlockOptions {
            block_size: sdo::block::BlockSize::new(4).unwrap(),
            crc,
            max_retries: 3,
        })
        .unwrap();
    server
}

#[test]
fn block_local_protocol_failure_offers_one_abort_with_original_object() {
    use sdo::block::client::{Error as BlockClientError, Transfer as BlockTransfer};

    let c = block_config(1, 43);
    let permit = auth(c.transport);
    let mut transfer = BlockTransfer::new(c, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    let Poll::Frame(outgoing) = transfer.poll(ms(0), permit).unwrap() else {
        panic!("expected block request");
    };
    transfer
        .confirm(outgoing.token, true, ms(0), permit)
        .unwrap();
    let response = sdo::block::Control::EndAck
        .encode(node(1), sdo::Side::Server)
        .unwrap();
    assert!(matches!(
        transfer.on_rx(43, &observed(1, response), ms(1), permit),
        Err(BlockClientError::Transport(Error::UnexpectedMessage))
    ));
    let abort = transfer.propose_abort(permit).unwrap().unwrap();
    assert_eq!(abort.frame.data(), &[0x80, 0x00, 0x20, 1, 1, 0, 4, 5]);
    assert_eq!(transfer.propose_abort(permit).unwrap(), None);
}

fn exchange_block(
    transfer: &mut sdo::block::client::Transfer<'_>,
    server: &mut Node,
    auth: Authorization,
    tick: &mut u64,
    drop_client_segment: bool,
    drop_server_segment: bool,
) -> Result<client::Completion, sdo::block::client::Error> {
    let mut drop_client = drop_client_segment;
    let mut drop_server = drop_server_segment;
    for _ in 0..20_000 {
        *tick += 1;
        let now = ms(*tick);
        match transfer.poll(now, auth)? {
            Poll::Complete(done) => return Ok(done),
            Poll::Frame(outgoing) => {
                transfer.confirm(outgoing.token, true, now, auth)?;
                if drop_client && outgoing.frame.data()[0] == 2 {
                    drop_client = false;
                    continue;
                }
                if let Some(reply) = server.receive(&outgoing.frame, now).unwrap() {
                    transfer.on_rx(auth.endpoint.generation, &observed(*tick, reply), now, auth)?;
                }
            }
            Poll::Pending => {
                if let Some(reply) = server.poll_block(now).unwrap() {
                    if drop_server && reply.data()[0] == 2 {
                        drop_server = false;
                        continue;
                    }
                    transfer.on_rx(auth.endpoint.generation, &observed(*tick, reply), now, auth)?;
                }
            }
        }
    }
    panic!("block exchange did not terminate within its test bound");
}

#[test]
fn virtual_block_upload_download_edges_and_four_kibibytes() {
    use sdo::block::client::Transfer as BlockTransfer;
    let mut server = block_server(1, &[1], true);
    let mut tick = 0;
    for (index, len) in [0, 1, 7, 8, 28, 29, 889, 890, 4096].into_iter().enumerate() {
        let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let write = block_config(1, index as u64 * 2 + 1);
        let mut transfer = BlockTransfer::new(
            write,
            OBJECT,
            Request::Download(&data),
            auth(write.transport),
            ms(tick),
        )
        .unwrap();
        let done = exchange_block(
            &mut transfer,
            &mut server,
            auth(write.transport),
            &mut tick,
            false,
            false,
        )
        .unwrap();
        assert_eq!(done.size, Some(len));
        assert_eq!(server.value(OBJECT), Some(data.as_slice()));
        let read = block_config(1, write.transport.endpoint.generation + 1);
        let mut transfer = BlockTransfer::new(
            read,
            OBJECT,
            Request::Upload,
            auth(read.transport),
            ms(tick),
        )
        .unwrap();
        let done = exchange_block(
            &mut transfer,
            &mut server,
            auth(read.transport),
            &mut tick,
            false,
            false,
        )
        .unwrap();
        assert_eq!(done.size, Some(len));
        assert_eq!(transfer.uploaded(), Some((done, data.as_slice())));
    }
}

#[test]
fn virtual_block_retransmission_in_both_directions() {
    use sdo::block::client::Transfer as BlockTransfer;
    let data: Vec<u8> = (0..1000).map(|i| (i % 251) as u8).collect();
    let mut server = block_server(1, &[1], true);
    let mut tick = 0;
    let write = block_config(1, 1);
    let mut transfer = BlockTransfer::new(
        write,
        OBJECT,
        Request::Download(&data),
        auth(write.transport),
        ms(tick),
    )
    .unwrap();
    exchange_block(
        &mut transfer,
        &mut server,
        auth(write.transport),
        &mut tick,
        true,
        false,
    )
    .unwrap();
    assert_eq!(transfer.retries(), 1);
    assert_eq!(server.value(OBJECT), Some(data.as_slice()));
    let read = block_config(1, 2);
    let mut transfer = BlockTransfer::new(
        read,
        OBJECT,
        Request::Upload,
        auth(read.transport),
        ms(tick),
    )
    .unwrap();
    exchange_block(
        &mut transfer,
        &mut server,
        auth(read.transport),
        &mut tick,
        false,
        true,
    )
    .unwrap();
    assert_eq!(transfer.retries(), 1);
    assert_eq!(transfer.uploaded().unwrap().1, data);
}

#[test]
fn block_crc_negotiation_and_authorization_fail_closed() {
    use sdo::block::client::{Error as BlockClientError, Transfer as BlockTransfer};
    let c = block_config(1, 1);
    let permit = auth(c.transport);
    let denied = Authorization {
        permission: Permission::ReadOnly,
        ..permit
    };
    assert_eq!(
        BlockTransfer::new(c, OBJECT, Request::Download(&[1]), denied, ms(0)).err(),
        Some(BlockClientError::Transport(Error::Unauthorized))
    );
    let mut server = block_server(1, &[1], false);
    let mut transfer = BlockTransfer::new(c, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    assert_eq!(
        exchange_block(&mut transfer, &mut server, permit, &mut 0, false, false),
        Err(BlockClientError::CrcNegotiation)
    );
    assert!(transfer.uploaded().is_none());

    let mut server = block_server(1, &[1], false);
    let optional = sdo::block::client::Config {
        require_crc: false,
        ..c
    };
    let mut transfer =
        BlockTransfer::new(optional, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    exchange_block(&mut transfer, &mut server, permit, &mut 0, false, false).unwrap();
    assert_eq!(transfer.uploaded().unwrap().1, &[1]);

    let mut transfer = BlockTransfer::new(c, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    let Poll::Frame(request) = transfer.poll(ms(0), permit).unwrap() else {
        panic!("missing proposal")
    };
    let revoked = Authorization {
        permission: Permission::Denied,
        ..permit
    };
    assert_eq!(
        transfer.confirm(request.token, true, ms(1), revoked),
        Err(BlockClientError::Transport(Error::Unauthorized))
    );
    assert!(transfer.uploaded().is_none());
}

#[test]
fn block_download_crc_failure_never_commits_and_lost_final_ack_is_uncertain() {
    use sdo::block::{
        client::{Error as BlockClientError, Transfer as BlockTransfer},
        Control, End,
    };
    let c = block_config(1, 1);
    let permit = auth(c.transport);
    for corrupt in [false, true] {
        let mut server = block_server(1, &[9], true);
        let mut transfer =
            BlockTransfer::new(c, OBJECT, Request::Download(&[1, 2, 3]), permit, ms(0)).unwrap();
        for tick in 1..=3 {
            let Poll::Frame(request) = transfer.poll(ms(tick), permit).unwrap() else {
                panic!("missing proposal")
            };
            transfer
                .confirm(request.token, true, ms(tick), permit)
                .unwrap();
            let outgoing = if tick == 3 && corrupt {
                Control::End(End { unused: 4, crc: 0 })
                    .encode(node(1), sdo::Side::Client)
                    .unwrap()
            } else {
                request.frame
            };
            let reply = server.receive(&outgoing, ms(tick)).unwrap().unwrap();
            if tick < 3 {
                transfer
                    .on_rx(1, &observed(tick, reply), ms(tick), permit)
                    .unwrap();
                assert_eq!(server.value(OBJECT), Some(&[9][..]));
            } else if corrupt {
                assert!(matches!(
                    transfer.on_rx(1, &observed(tick, reply), ms(tick), permit),
                    Err(BlockClientError::Transport(Error::Abort(_)))
                ));
                assert_eq!(server.value(OBJECT), Some(&[9][..]));
            } else {
                assert_eq!(server.value(OBJECT), Some(&[1, 2, 3][..]));
                assert_eq!(
                    transfer.poll(ms(tick + 10), permit),
                    Err(BlockClientError::Transport(Error::ResponseTimeout))
                );
            }
        }
    }
}

#[test]
fn block_upload_is_invisible_until_final_ack_confirmation() {
    use sdo::block::{
        client::{Error as BlockClientError, Status as BlockStatus, Transfer as BlockTransfer},
        Control, End, Segment,
    };
    let c = block_config(1, 7);
    let permit = auth(c.transport);
    let mut transfer = BlockTransfer::new(c, OBJECT, Request::Upload, permit, ms(0)).unwrap();
    let Poll::Frame(request) = transfer.poll(ms(0), permit).unwrap() else {
        panic!("missing initiation")
    };
    let response = Control::UploadResponse {
        object: OBJECT,
        size: Some(3),
        crc: true,
    }
    .encode(node(1), sdo::Side::Server)
    .unwrap();
    assert_eq!(
        transfer.on_rx(7, &observed(1, response), ms(0), permit),
        Ok(Update::Ignored)
    );
    transfer
        .confirm(request.token, true, ms(0), permit)
        .unwrap();
    assert_eq!(
        transfer.on_rx(6, &observed(1, response), ms(1), permit),
        Ok(Update::Ignored)
    );
    transfer
        .on_rx(7, &observed(1, response), ms(1), permit)
        .unwrap();
    let Poll::Frame(start) = transfer.poll(ms(2), permit).unwrap() else {
        panic!("missing start")
    };
    transfer.confirm(start.token, true, ms(2), permit).unwrap();
    let segment = Segment {
        sequence: 1,
        last: true,
        bytes: [1, 2, 3, 0, 0, 0, 0],
    }
    .encode(node(1), sdo::Side::Server)
    .unwrap();
    transfer
        .on_rx(7, &observed(2, segment), ms(3), permit)
        .unwrap();
    let Poll::Frame(ack) = transfer.poll(ms(4), permit).unwrap() else {
        panic!("missing ACK")
    };
    transfer.confirm(ack.token, true, ms(4), permit).unwrap();
    let end = Control::End(End {
        unused: 4,
        crc: sdo::block::crc16(&[1, 2, 3]),
    })
    .encode(node(1), sdo::Side::Server)
    .unwrap();
    transfer.on_rx(7, &observed(3, end), ms(5), permit).unwrap();
    assert_eq!(transfer.uploaded(), None);
    let Poll::Frame(end_ack) = transfer.poll(ms(6), permit).unwrap() else {
        panic!("missing end ACK")
    };
    assert_eq!(end_ack.frame.data()[0], 0xa1);
    assert_eq!(transfer.status(), BlockStatus::WaitingConfirmation);
    assert_eq!(transfer.uploaded(), None);
    assert_eq!(
        transfer.confirm(end_ack.token, false, ms(7), permit),
        Err(BlockClientError::Transport(Error::TransmissionFailed))
    );
    assert_eq!(transfer.uploaded(), None);
}

#[test]
fn block_server_reservation_and_disconnect_discard_uncommitted_transfer() {
    use sdo::block::{BlockSize, Control, Segment};
    let mut server = block_server(1, &[9], true);
    let options = virtual_node::BlockOptions {
        block_size: BlockSize::new(4).unwrap(),
        crc: true,
        max_retries: 1,
    };
    assert_eq!(
        server.enable_block(options),
        Err(virtual_node::Error::InvalidConfig)
    );
    let init = Control::DownloadRequest {
        object: OBJECT,
        size: Some(8),
        crc: true,
    }
    .encode(node(1), sdo::Side::Client)
    .unwrap();
    server.receive(&init, ms(1)).unwrap().unwrap();
    let segment = Segment {
        sequence: 1,
        last: false,
        bytes: [1; 7],
    }
    .encode(node(1), sdo::Side::Client)
    .unwrap();
    assert!(server.receive(&segment, ms(2)).unwrap().is_none());
    server.disconnect();
    assert!(server.poll_block(ms(3)).unwrap().is_none());
    assert_eq!(server.value(OBJECT), Some(&[9][..]));
    server.reconnect(ms(4)).unwrap();
    server.poll_heartbeat(ms(4)).unwrap().unwrap();
    let c = block_config(1, 2);
    let mut transfer =
        sdo::block::client::Transfer::new(c, OBJECT, Request::Upload, auth(c.transport), ms(4))
            .unwrap();
    exchange_block(
        &mut transfer,
        &mut server,
        auth(c.transport),
        &mut 4,
        false,
        false,
    )
    .unwrap();
    assert_eq!(transfer.uploaded().unwrap().1, &[9]);
}
