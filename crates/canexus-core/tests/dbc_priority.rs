//! Public API acceptance fixtures for channel-scoped DBC interpretation.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{import::import_dbc, DbcCatalog, DbcCatalogError, DbcChannel, DbcSource, DbcSourceId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const CHANNEL: DbcChannel = DbcChannel {
    source: SourceId::new(1),
    channel: ChannelId::new(7),
};
const FIRST: DbcSourceId = DbcSourceId::new(10);
const SECOND: DbcSourceId = DbcSourceId::new(20);
const THIRD: DbcSourceId = DbcSourceId::new(30);

fn standard() -> CanId {
    CanId::standard(0x123).unwrap()
}

fn extended() -> CanId {
    CanId::extended(0x123).unwrap()
}

fn observation(channel: DbcChannel, id: CanId) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: channel.source,
            sequence: 42,
        },
        channel: channel.channel,
        timestamp: EventTimestamp::new(
            100,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[0xab, 0xcd]).unwrap(),
    }
}

fn catalog() -> DbcCatalog<&'static str> {
    DbcCatalog::new(
        CHANNEL,
        vec![
            DbcSource::new(FIRST, true, [(standard(), "first")]).unwrap(),
            DbcSource::new(
                SECOND,
                true,
                [(standard(), "second"), (extended(), "extended")],
            )
            .unwrap(),
            DbcSource::new(THIRD, true, [(CanId::standard(1).unwrap(), "other")]).unwrap(),
        ],
    )
    .unwrap()
}

#[test]
fn collision_default_alternatives_and_raw_provenance() {
    let catalog = catalog();
    let raw = observation(CHANNEL, standard());
    let original = raw;
    let selected = catalog.default_interpretation(&raw).unwrap();
    assert_eq!(selected.dbc_source, FIRST);
    assert_eq!(*selected.definition, "first");
    assert_eq!(selected.event, raw.id);
    assert_eq!(selected.channel, CHANNEL);
    assert_eq!(selected.can_id, raw.value.id());

    let alternatives: Vec<_> = catalog
        .interpretations(&raw)
        .map(|value| (value.dbc_source, *value.definition))
        .collect();
    assert_eq!(alternatives, [(FIRST, "first"), (SECOND, "second")]);
    let second = catalog
        .interpretations(&raw)
        .find(|value| value.dbc_source == SECOND)
        .unwrap();
    assert_eq!(*second.definition, "second");
    assert_eq!(raw, original);
}

#[test]
fn enabling_and_priority_are_independent_and_reversible() {
    let mut catalog = catalog();
    let raw = observation(CHANNEL, standard());
    catalog.set_enabled(FIRST, false).unwrap();
    assert_eq!(
        catalog.default_interpretation(&raw).unwrap().dbc_source,
        SECOND
    );
    assert_eq!(catalog.interpretations(&raw).count(), 1);
    catalog.move_source(FIRST, 2).unwrap();
    catalog.set_enabled(FIRST, true).unwrap();
    assert_eq!(
        catalog.default_interpretation(&raw).unwrap().dbc_source,
        SECOND
    );
    assert_eq!(catalog.sources()[2].id(), FIRST);
    assert!(catalog.sources()[2].is_enabled());
    catalog.move_source(FIRST, 0).unwrap();
    assert_eq!(
        catalog.default_interpretation(&raw).unwrap().dbc_source,
        FIRST
    );
    catalog.set_enabled(FIRST, false).unwrap();
    catalog.set_enabled(SECOND, false).unwrap();
    assert!(catalog.default_interpretation(&raw).is_none());
    assert_eq!(catalog.interpretations(&raw).count(), 0);
}

#[test]
fn channel_and_capture_source_prevent_cross_network_fallback() {
    let catalog = catalog();
    let other_channel = DbcChannel {
        channel: ChannelId::new(8),
        ..CHANNEL
    };
    let other_source = DbcChannel {
        source: SourceId::new(2),
        ..CHANNEL
    };
    for scope in [other_channel, other_source] {
        let raw = observation(scope, standard());
        assert!(catalog.default_interpretation(&raw).is_none());
        let independent = DbcCatalog::new(
            scope,
            vec![DbcSource::new(FIRST, true, [(standard(), "independent")]).unwrap()],
        )
        .unwrap();
        assert_eq!(
            *independent.default_interpretation(&raw).unwrap().definition,
            "independent"
        );
        assert!(independent
            .default_interpretation(&observation(CHANNEL, standard()))
            .is_none());
    }
}

#[test]
fn typed_ids_missing_messages_fd_and_remote_frames() {
    let catalog = catalog();
    let raw = observation(CHANNEL, extended());
    assert_eq!(
        *catalog.default_interpretation(&raw).unwrap().definition,
        "extended"
    );
    assert_eq!(catalog.interpretations(&raw).count(), 1);
    let unknown = observation(CHANNEL, CanId::standard(0x7ff).unwrap());
    assert!(catalog.default_interpretation(&unknown).is_none());

    let mut fd = observation(CHANNEL, standard());
    fd.value = CanFrame::new(standard(), CanFrameFlags::FD, 9, &[0; 12]).unwrap();
    assert_eq!(catalog.interpretations(&fd).count(), 2);

    let mut remote = observation(CHANNEL, standard());
    remote.value = CanFrame::new(
        standard(),
        CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        },
        8,
        &[],
    )
    .unwrap();
    assert!(catalog.default_interpretation(&remote).is_none());
}

#[test]
fn duplicate_resources_and_messages_are_rejected() {
    assert_eq!(
        DbcSource::new(FIRST, true, [(standard(), 1), (standard(), 2)]).unwrap_err(),
        DbcCatalogError::DuplicateMessage(standard())
    );
    let sources = vec![
        DbcSource::new(FIRST, true, [(standard(), 1)]).unwrap(),
        DbcSource::new(FIRST, false, [(extended(), 2)]).unwrap(),
    ];
    assert_eq!(
        DbcCatalog::new(CHANNEL, sources).unwrap_err(),
        DbcCatalogError::DuplicateSource(FIRST)
    );
}

#[test]
fn invalid_edits_do_not_mutate_catalog_and_empty_is_valid() {
    let mut catalog = catalog();
    let unknown = DbcSourceId::new(99);
    assert_eq!(
        catalog.set_enabled(unknown, false),
        Err(DbcCatalogError::UnknownSource(unknown))
    );
    assert_eq!(
        catalog.move_source(unknown, 0),
        Err(DbcCatalogError::UnknownSource(unknown))
    );
    assert_eq!(
        catalog.move_source(FIRST, 3),
        Err(DbcCatalogError::InvalidPriority(3))
    );
    catalog.move_source(FIRST, 0).unwrap();
    assert_eq!(
        catalog
            .sources()
            .iter()
            .map(DbcSource::id)
            .collect::<Vec<_>>(),
        [FIRST, SECOND, THIRD]
    );
    assert!(catalog.sources().iter().all(DbcSource::is_enabled));
    assert_eq!(catalog.channel(), CHANNEL);
    assert_eq!(catalog.sources()[0].len(), 1);
    assert!(!catalog.sources()[0].is_empty());
    let empty_source = DbcSource::<u8>::new(FIRST, true, []).unwrap();
    assert!(empty_source.is_empty());
    let empty = DbcCatalog::<u8>::new(CHANNEL, vec![empty_source]).unwrap();
    let raw = observation(CHANNEL, standard());
    assert_eq!(empty.interpretations(&raw).count(), 0);
    let no_sources = DbcCatalog::<u8>::new(CHANNEL, vec![]).unwrap();
    assert!(no_sources.default_interpretation(&raw).is_none());
}

#[test]
fn imported_collision_decodes_independent_channel_and_source_qualified_values() {
    const PRIMARY: &str = concat!(
        "BO_ 291 Primary: 2 ECU\n",
        " SG_ Value : 0|8@1+ (1,0) [0|255] \"rpm\" ECU\n",
        "VAL_ 291 Value 171 \"Primary label\";\n"
    );
    const ALTERNATIVE: &str = concat!(
        "BO_ 291 Alternative: 2 ECU\n",
        " SG_ Value : 0|8@1+ (2,1) [0|511] \"V\" ECU\n",
        "VAL_ 291 Value 171 \"Alternative label\";\n",
        "BO_ 2147483939 Extended: 2 ECU\n",
        " SG_ Value : 0|8@1+ (4,0) [0|1020] \"\" ECU\n"
    );
    const OTHER_CHANNEL: &str = concat!(
        "BO_ 291 Independent: 2 ECU\n",
        " SG_ Value : 0|8@1+ (3,0) [0|765] \"A\" ECU\n"
    );
    let import = |id, text| {
        let report = import_dbc(id, true, text).unwrap();
        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        report.source
    };
    let other_channel = DbcChannel {
        channel: ChannelId::new(8),
        ..CHANNEL
    };
    let mut catalog = DbcCatalog::new(
        CHANNEL,
        vec![import(FIRST, PRIMARY), import(SECOND, ALTERNATIVE)],
    )
    .unwrap();
    let independent = DbcCatalog::new(other_channel, vec![import(THIRD, OTHER_CHANNEL)]).unwrap();
    let raw = observation(CHANNEL, standard());
    let original = raw;
    let decoded: Vec<_> = catalog
        .interpretations(&raw)
        .map(|interpretation| {
            assert_eq!(interpretation.event, raw.id);
            assert_eq!(interpretation.channel, CHANNEL);
            assert_eq!(interpretation.can_id, standard());
            let value = interpretation.definition.decode(&raw.value).unwrap()[0];
            (
                interpretation.dbc_source,
                value.physical,
                value.signal.unit.as_str(),
                value.label,
            )
        })
        .collect();
    assert_eq!(
        decoded,
        [
            (FIRST, 171.0, "rpm", Some("Primary label")),
            (SECOND, 343.0, "V", Some("Alternative label")),
        ]
    );

    let default = |catalog: &DbcCatalog<canexus_core::dbc::import::DbcMessage>| {
        let interpretation = catalog.default_interpretation(&raw).unwrap();
        let physical = interpretation.definition.decode(&raw.value).unwrap()[0].physical;
        (interpretation.dbc_source, physical)
    };
    assert_eq!(default(&catalog), (FIRST, 171.0));
    catalog.set_enabled(FIRST, false).unwrap();
    assert_eq!(default(&catalog), (SECOND, 343.0));
    assert_eq!(catalog.interpretations(&raw).count(), 1);
    catalog.set_enabled(FIRST, true).unwrap();
    catalog.move_source(SECOND, 0).unwrap();
    assert_eq!(default(&catalog), (SECOND, 343.0));
    catalog.move_source(FIRST, 0).unwrap();
    assert_eq!(default(&catalog), (FIRST, 171.0));

    let other = observation(other_channel, standard());
    assert!(catalog.default_interpretation(&other).is_none());
    assert!(independent.default_interpretation(&raw).is_none());
    let found = independent.default_interpretation(&other).unwrap();
    assert_eq!(found.dbc_source, THIRD);
    assert_eq!(found.channel, other_channel);
    assert_eq!(
        found.definition.decode(&other.value).unwrap()[0].physical,
        513.0
    );
    let ext = observation(CHANNEL, extended());
    let found = catalog.default_interpretation(&ext).unwrap();
    assert_eq!(found.dbc_source, SECOND);
    assert_eq!(
        found.definition.decode(&ext.value).unwrap()[0].physical,
        684.0
    );
    assert_eq!(raw, original);
}
