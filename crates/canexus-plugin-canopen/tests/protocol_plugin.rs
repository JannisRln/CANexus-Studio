//! Internal plugin discovery, lifecycle, and real protocol state fixtures.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    protocol_plugin::{
        builtin::{Xcp, XcpConfig},
        Error, Input, Manifest, OpenError, ProtocolPlugin, Registry, CONTRACT_VERSION,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    xcp::{
        self,
        virtual_ecu::{Config, MemoryRegion, ReadAccess, VirtualEcu},
        AddressGranularity, ByteOrder, Padding, Response, State,
    },
    SourceId,
};
use canexus_plugin_canopen::{
    canopen::{Heartbeat, Message, NodeId, Presence},
    plugin::{Canopen, CanopenConfig},
};
use std::{convert::Infallible, time::Duration};

fn canopen_config() -> CanopenConfig {
    CanopenConfig {
        source: SourceId::new(1),
        channel: ChannelId::new(2),
    }
}

fn xcp_config() -> XcpConfig {
    XcpConfig {
        max_cto: 8,
        max_dto: 8,
        padding: Padding::Exact,
    }
}

fn registry() -> Registry {
    let mut registry = Registry::new(4, 4);
    registry.register::<Canopen>().unwrap();
    registry.register::<Xcp>().unwrap();
    registry
}

struct Independent;

impl ProtocolPlugin for Independent {
    const MANIFEST: Manifest = Manifest {
        id: "example.independent",
        version: [1, 0, 0],
        contract_version: CONTRACT_VERSION,
        input: Input::TransportPacket,
        request_planning: false,
        project_folders: &[],
    };
    type Config = u32;
    type Instance = u32;
    type Error = Infallible;

    fn create(config: u32) -> Result<u32, Infallible> {
        Ok(config)
    }
}

struct Collision;

impl ProtocolPlugin for Collision {
    const MANIFEST: Manifest = Independent::MANIFEST;
    type Config = u32;
    type Instance = u32;
    type Error = Infallible;

    fn create(config: u32) -> Result<u32, Infallible> {
        Ok(config)
    }
}

struct Incompatible;

impl ProtocolPlugin for Incompatible {
    const MANIFEST: Manifest = Manifest {
        id: "example.incompatible",
        contract_version: 99,
        ..Independent::MANIFEST
    };
    type Config = ();
    type Instance = ();
    type Error = Infallible;

    fn create(_: ()) -> Result<(), Infallible> {
        Ok(())
    }
}

#[test]
fn discovery_compatibility_and_independent_registration() {
    let mut registry = registry();
    assert_eq!(
        registry
            .discover()
            .map(|manifest| manifest.id)
            .collect::<Vec<_>>(),
        ["org.canexus.canopen", "org.canexus.xcp"]
    );
    assert_eq!(
        registry.open::<Independent>(CONTRACT_VERSION, 7),
        Err(OpenError::Host(Error::UnknownPlugin))
    );
    registry.register::<Independent>().unwrap();
    assert_eq!(registry.register::<Collision>(), Err(Error::DuplicateId));
    assert_eq!(
        registry.register::<Incompatible>(),
        Err(Error::IncompatibleVersion {
            requested: 99,
            supported: CONTRACT_VERSION,
        })
    );
    assert_eq!(
        registry.open::<Collision>(CONTRACT_VERSION, 7),
        Err(OpenError::Host(Error::WrongPluginType))
    );
    let handle = registry.open::<Independent>(CONTRACT_VERSION, 7).unwrap();
    assert_eq!(registry.get::<Independent>(handle), Ok(&7));
    assert_eq!(
        registry.get::<Collision>(handle),
        Err(Error::WrongPluginType)
    );
    *registry.get_mut::<Independent>(handle).unwrap() = 8;
    assert_eq!(registry.get::<Independent>(handle), Ok(&8));
}

#[test]
fn bounded_lifecycle_and_stale_handles() {
    let mut registry = Registry::new(1, 1);
    registry.register::<Canopen>().unwrap();
    assert_eq!(registry.register::<Xcp>(), Err(Error::PluginLimit));
    assert!(matches!(
        registry.open::<Canopen>(99, canopen_config()),
        Err(OpenError::Host(Error::IncompatibleVersion { .. }))
    ));
    let first = registry
        .open::<Canopen>(CONTRACT_VERSION, canopen_config())
        .unwrap();
    assert_eq!(
        registry.open::<Canopen>(CONTRACT_VERSION, canopen_config()),
        Err(OpenError::Host(Error::InstanceLimit))
    );
    assert_eq!(
        registry.set_enabled(Canopen::MANIFEST.id, false),
        Err(Error::Busy)
    );
    registry.close(first).unwrap();
    assert!(matches!(
        registry.get::<Canopen>(first),
        Err(Error::StaleHandle)
    ));
    assert_eq!(registry.close(first), Err(Error::StaleHandle));
    registry.set_enabled(Canopen::MANIFEST.id, false).unwrap();
    assert_eq!(registry.discover().count(), 0);
    assert_eq!(
        registry.open::<Canopen>(CONTRACT_VERSION, canopen_config()),
        Err(OpenError::Host(Error::Disabled))
    );
    registry.set_enabled(Canopen::MANIFEST.id, true).unwrap();
    let second = registry
        .open::<Canopen>(CONTRACT_VERSION, canopen_config())
        .unwrap();
    assert_ne!(first, second);
    let mut other = Registry::new(1, 1);
    other.register::<Canopen>().unwrap();
    let foreign = other
        .open::<Canopen>(CONTRACT_VERSION, canopen_config())
        .unwrap();
    assert_ne!(foreign, second);
    assert!(matches!(
        other.get::<Canopen>(second),
        Err(Error::StaleHandle)
    ));
}

fn heartbeat(source: SourceId, channel: ChannelId) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source,
            sequence: 1,
        },
        channel,
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(0x701).unwrap(),
            CanFrameFlags::CLASSIC,
            1,
            &[5],
        )
        .unwrap(),
    }
}

#[test]
fn canopen_instances_preserve_route_and_loss_independence() {
    let mut registry = registry();
    let config = canopen_config();
    let first = registry.open::<Canopen>(CONTRACT_VERSION, config).unwrap();
    let other = registry
        .open::<Canopen>(
            CONTRACT_VERSION,
            CanopenConfig {
                channel: ChannelId::new(3),
                ..config
            },
        )
        .unwrap();
    let event = heartbeat(config.source, config.channel);
    let node = NodeId::new(1).unwrap();
    let now = Duration::from_millis(1);
    let monitor = registry.get_mut::<Canopen>(first).unwrap();
    assert_eq!(
        monitor.observe(&event, now),
        Ok(Some(Message::Heartbeat(node, Heartbeat::Operational)))
    );
    assert_eq!(
        monitor.node(node).unwrap().heartbeat.unwrap().event,
        event.id
    );
    monitor.note_loss_through(1);
    assert_eq!(
        monitor.presence(node, now, Duration::from_secs(1)),
        Ok(Presence::Uncertain)
    );
    let monitor = registry.get_mut::<Canopen>(other).unwrap();
    assert_eq!(monitor.observe(&event, now), Ok(None));
    assert!(monitor.node(node).is_none());
    registry.close(first).unwrap();
    assert!(registry.get::<Canopen>(other).is_ok());
}

#[test]
fn xcp_instances_run_independent_virtual_ecu_transactions() {
    let mut registry = registry();
    assert_eq!(
        registry.open::<Xcp>(
            CONTRACT_VERSION,
            XcpConfig {
                max_cto: 7,
                ..xcp_config()
            }
        ),
        Err(OpenError::Factory(xcp::Error::InvalidTransportLimits))
    );
    let first = registry
        .open::<Xcp>(CONTRACT_VERSION, xcp_config())
        .unwrap();
    let second = registry
        .open::<Xcp>(CONTRACT_VERSION, xcp_config())
        .unwrap();
    let regions = [MemoryRegion {
        extension: 0,
        base: 0x100,
        data: &[0x42],
        access: ReadAccess::Allowed,
    }];
    let mut ecu = VirtualEcu::new(
        Config {
            byte_order: ByteOrder::LittleEndian,
            granularity: AddressGranularity::Byte,
            max_cto: 8,
            max_dto: 8,
            calibration_locked: false,
        },
        &regions,
    )
    .unwrap();
    let client = registry.get_mut::<Xcp>(first).unwrap();
    let command = client.connect().unwrap();
    let response = ecu.process(command.as_bytes()).unwrap();
    assert!(matches!(
        client.receive(response.as_bytes()),
        Ok(Response::Connected(_))
    ));
    let command = client.short_upload(0x100, 0, 1).unwrap();
    let response = ecu.process(command.as_bytes()).unwrap();
    assert_eq!(
        client.receive(response.as_bytes()),
        Ok(Response::Read(&[0x42]))
    );
    assert_eq!(
        registry.get::<Xcp>(second).unwrap().state(),
        State::Disconnected
    );
    assert!(matches!(
        registry.get::<Canopen>(first),
        Err(Error::WrongPluginType)
    ));
    registry.close(first).unwrap();
    assert!(registry.get::<Xcp>(second).is_ok());
    let monitor = registry
        .open::<Canopen>(CONTRACT_VERSION, canopen_config())
        .unwrap();
    assert!(registry.get::<Canopen>(monitor).is_ok());
}
