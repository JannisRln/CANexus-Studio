//! J1939 PGN DBC matching and logical transport-payload decoding.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{import::import_dbc, DbcChannel, DbcSource, DbcSourceId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    protocol_plugin::j1939::{
        dbc::{Catalog, Error},
        Config, Monitor, Outcome, Pgn,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::time::Duration;

fn route() -> DbcChannel {
    DbcChannel {
        source: SourceId::new(1),
        channel: ChannelId::new(2),
    }
}

fn monitor() -> Monitor {
    Monitor::new(Config {
        source: route().source,
        channel: route().channel,
        max_transfers: 2,
    })
    .unwrap()
}

fn event(sequence: u64, id: u32, bytes: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: route().source,
            sequence,
        },
        channel: route().channel,
        direction: EventDirection::Rx,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        value: CanFrame::new(
            CanId::extended(id).unwrap(),
            CanFrameFlags::CLASSIC,
            bytes.len() as u8,
            bytes,
        )
        .unwrap(),
    }
}

fn resource(id: u64, can_id: u32, length: u8, bit: u16) -> DbcSource<canexus_core::dbc::import::DbcMessage> {
    let dbc = format!(
        "BO_ {} Example: {} ECU\n SG_ Value : {}|8@1+ (0.5,1) [0|128] \"\" ECU\n",
        can_id | 0x80000000,
        length,
        bit,
    );
    import_dbc(DbcSourceId::new(id), true, &dbc)
        .unwrap()
        .source
}

#[test]
fn pdu1_selection_ignores_addresses_and_preserves_resource_priority() {
    let mut catalog = Catalog::new(
        route(),
        vec![
            resource(1, 0x18ef0080, 3, 0),
            resource(2, 0x0cef9900, 3, 8),
        ],
    )
    .unwrap();
    let raw = event(1, 0x0cef4211, &[10, 20, 30]);
    let Outcome::Message(mut message) = monitor().observe(&raw, Duration::ZERO).unwrap() else {
        panic!("expected message");
    };
    let first = catalog.default_interpretation(&message).unwrap();
    assert_eq!(first.pgn, Pgn::new(0xef00).unwrap());
    assert_eq!(first.definition_id.raw(), 0x18ef0080);
    assert_eq!(first.source, 0x11);
    assert_eq!(first.destination, Some(0x42));
    assert_eq!(first.decode().unwrap()[0].result.unwrap().physical, 6.0);
    assert_eq!(catalog.interpretations(&message).count(), 2);
    catalog.move_source(DbcSourceId::new(2), 0).unwrap();
    let second = catalog.default_interpretation(&message).unwrap();
    assert_eq!(second.decode().unwrap()[0].result.unwrap().physical, 11.0);
    catalog.set_enabled(DbcSourceId::new(2), false).unwrap();
    assert_eq!(
        catalog.default_interpretation(&message).unwrap().resource,
        DbcSourceId::new(1)
    );
    message.channel = ChannelId::new(9);
    assert!(catalog.default_interpretation(&message).is_none());
}

#[test]
fn bam_decodes_signal_beyond_first_can_frame_without_fabrication() {
    let catalog = Catalog::new(route(), vec![resource(1, 0x18f00480, 10, 64)]).unwrap();
    let mut monitor = monitor();
    let cm = event(1, 0x18ecff01, &[0x20, 10, 0, 2, 0xff, 4, 0xf0, 0]);
    let dt1 = event(2, 0x18ebff01, &[1, 1, 2, 3, 4, 5, 6, 7]);
    let dt2 = event(3, 0x18ebff01, &[2, 8, 9, 10, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(monitor.observe(&cm, Duration::ZERO), Ok(Outcome::Pending));
    assert_eq!(
        monitor.observe(&dt1, Duration::from_millis(50)),
        Ok(Outcome::Pending)
    );
    let Outcome::Message(message) = monitor.observe(&dt2, Duration::from_millis(100)).unwrap() else {
        panic!("expected completed payload");
    };
    let selected = catalog.default_interpretation(&message).unwrap();
    assert_eq!(selected.first.id, cm.id);
    assert_eq!(selected.last.id, dt2.id);
    assert_eq!(selected.decode().unwrap()[0].result.unwrap().physical, 5.5);
}

#[test]
fn ambiguous_same_resource_pgn_is_rejected() {
    let first = resource(1, 0x18f00401, 8, 0);
    let second = resource(2, 0x0cf00402, 8, 0);
    let combined = DbcSource::new(
        DbcSourceId::new(3),
        true,
        first.into_messages().chain(second.into_messages()),
    )
    .unwrap();
    assert!(matches!(
        Catalog::new(route(), vec![combined]),
        Err(Error::DuplicatePgn { resource, pgn })
            if resource == DbcSourceId::new(3) && pgn == Pgn::new(0xf004).unwrap()
    ));
}
