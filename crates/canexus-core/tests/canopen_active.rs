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
