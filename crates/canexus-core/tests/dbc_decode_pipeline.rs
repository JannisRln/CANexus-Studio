//! Virtual capture through the runtime subscription and DBC interpretation.

use std::time::Duration;

use canexus_core::{
    can::CanFrame,
    dbc::{
        signal::{
            DbcByteOrder, DbcPhysicalConversion, DbcPhysicalValue, DbcRawValue, DbcSignalLayout,
            DbcSignedness,
        },
        DbcCatalog, DbcChannel, DbcSource, DbcSourceId,
    },
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

#[test]
fn captured_frame_is_decoded_using_the_selected_read_only_interpretation() {
    let source = SourceId::new(7);
    let fixtures = fixtures::mixed_classic_fd();
    let fixture = fixtures[0];
    let mut adapter = VirtualCanAdapter::new(
        source,
        ClockDomainId::new(9),
        TimestampResolution::new(1_000, 1).unwrap(),
        &fixtures[..1],
    )
    .unwrap();
    adapter.start().unwrap();

    let config = SessionConfig {
        ingest: IngestConfig::new(1, 8, 3).unwrap(),
        flush_after: Duration::from_millis(40),
        stop_grace: Duration::from_millis(30),
        clock: FlushClock::Manual,
    };
    let budget = BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap());
    let session = CaptureSession::start(config, budget, &[source]).unwrap();
    let subscription = session.subscribe(source, 1).unwrap();
    let input = session.input();
    assert!(input
        .poll_virtual(input.generation(), &mut adapter, fixture.at_tick)
        .unwrap());
    let delivered = subscription.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(delivered.generation, input.generation());
    assert_eq!(delivered.batch.events().len(), 1);
    let observed = &delivered.batch.events()[0];
    let original = *observed;

    let intel = DbcSignalLayout::new(0, 16, DbcByteOrder::Intel, DbcSignedness::Unsigned).unwrap();
    let motorola =
        DbcSignalLayout::new(7, 16, DbcByteOrder::Motorola, DbcSignedness::Unsigned).unwrap();
    let scaled = DbcPhysicalConversion::new(0.1, -40.0).unwrap();
    let first = DbcSourceId::new(1);
    let second = DbcSourceId::new(2);
    let can_id = fixture.frame.id();
    let mut catalog = DbcCatalog::new(
        DbcChannel {
            source,
            channel: fixture.channel,
        },
        vec![
            DbcSource::new(first, true, [(can_id, (intel, scaled))]).unwrap(),
            DbcSource::new(
                second,
                true,
                [(
                    can_id,
                    (motorola, DbcPhysicalConversion::new(1.0, 0.0).unwrap()),
                )],
            )
            .unwrap(),
        ],
    )
    .unwrap();

    let default = catalog.default_interpretation(observed).unwrap();
    assert_eq!(default.event, original.id);
    assert_eq!(default.dbc_source, first);
    let raw = default.definition.0.decode(&observed.value).unwrap();
    assert_eq!(raw, DbcRawValue::Unsigned(0x3412));
    assert_eq!(
        default.definition.1.convert(raw),
        Ok(DbcPhysicalValue {
            raw,
            physical: 1293.0
        })
    );
    let alternatives: Vec<_> = catalog
        .interpretations(observed)
        .map(|interpretation| {
            (
                interpretation.dbc_source,
                interpretation.definition.0.decode(&observed.value).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        alternatives,
        [
            (first, DbcRawValue::Unsigned(0x3412)),
            (second, DbcRawValue::Unsigned(0x1234)),
        ]
    );

    catalog.set_enabled(first, false).unwrap();
    let default = catalog.default_interpretation(observed).unwrap();
    assert_eq!(default.dbc_source, second);
    assert_eq!(
        default.definition.0.decode(&observed.value),
        Ok(DbcRawValue::Unsigned(0x1234))
    );
    assert_eq!(*observed, original);
    assert_eq!(observed.value, fixture.frame);
    assert_eq!(session.stop().sources[0].ingest.accepted_events, 1);
}
