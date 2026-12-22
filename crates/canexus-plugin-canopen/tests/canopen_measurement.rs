//! CANopen PDOs through the shared measurement runtime (DEV-044).

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    measurement::{
        frame_source::{CanopenSignal, FrameSources, PdoDirection},
        runtime::{Decoder, FeedOrigin, Freshness, Series, SeriesMeta, SignalHub, StoreState},
        subscriptions::PlanError,
        MeasurementReading, MeasurementScalar, MeasurementSessionId,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use canexus_plugin_canopen::canopen::{
    eds::{Description, Format, Limits},
    measurement::{device_sources, DeviceSources},
    pdo::Kind,
    NodeId,
};

const RESOURCE: &str = "devices/drive.eds";

/// One mapped object: index, name, data type code and bit length.
type Mapped = (u16, &'static str, u8, u8);

const SPEED: Mapped = (0x2000, "Speed", 3, 16);
const COUNT: Mapped = (0x2001, "Count", 7, 32);
const TORQUE: Mapped = (0x2002, "Torque", 8, 32);
const READY: Mapped = (0x2003, "Ready", 1, 8);

fn description(cob_id: &str, transmission: u8, timer: u16, mapped: &[Mapped]) -> Description {
    let mut text = format!(
        "[1800]\nParameterName=TPDO\nObjectType=9\nSubNumber=4\n\
         [1800sub0]\nParameterName=Highest\nDataType=5\nAccessType=ro\nDefaultValue=5\n\
         [1800sub1]\nParameterName=COB-ID\nDataType=7\nAccessType=rw\nDefaultValue={cob_id}\n\
         [1800sub2]\nParameterName=Type\nDataType=5\nAccessType=rw\nDefaultValue={transmission}\n\
         [1800sub5]\nParameterName=Timer\nDataType=6\nAccessType=rw\nDefaultValue={timer}\n\
         [1A00]\nParameterName=Mapping\nObjectType=9\nSubNumber={}\n\
         [1A00sub0]\nParameterName=Count\nDataType=5\nAccessType=rw\nDefaultValue={}\n",
        mapped.len() + 1,
        mapped.len()
    );
    for (slot, (index, _, _, bits)) in mapped.iter().enumerate() {
        text += &format!(
            "[1A00sub{:X}]\nParameterName=Slot\nDataType=7\nAccessType=rw\nDefaultValue=0x{index:04X}00{bits:02X}\n",
            slot + 1
        );
    }
    let mut unique = mapped.to_vec();
    unique.sort_unstable();
    unique.dedup();
    for (index, name, code, _) in unique {
        text += &format!(
            "[{index:04X}]\nParameterName={name}\nDataType={code}\nAccessType=ro\nPDOMapping=1\n"
        );
    }
    Description::read(
        text.as_bytes(),
        Format::Eds,
        NodeId::new(5),
        Limits::default(),
    )
    .unwrap()
}

fn drive(mapped: &[Mapped]) -> DeviceSources {
    let description = description("$NODEID+0x180", 255, 100, mapped);
    device_sources(&description, RESOURCE, ChannelId::new(1)).unwrap()
}

fn event_on(source: u64, channel: u32, id: u16, ms: u64, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(source),
            sequence: ms,
        },
        channel: ChannelId::new(channel),
        timestamp: EventTimestamp::new(
            ms,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap(),
    }
}

fn event(ms: u64, data: &[u8]) -> Observed<CanFrame> {
    event_on(1, 1, 0x185, ms, data)
}

fn state(device: DeviceSources) -> (StoreState, Vec<SeriesMeta>) {
    assert!(device.problems.is_empty(), "{:?}", device.problems);
    let mut state = StoreState::new(16);
    state.set_frame_sources(device.sources.into()).unwrap();
    let catalog = state.frame_catalog();
    for meta in &catalog {
        state.select(meta.clone()).unwrap();
    }
    (state, catalog)
}

fn named<'a>(state: &'a StoreState, name: &str) -> &'a Series {
    state
        .series()
        .iter()
        .find(|series| series.meta.key.name() == name)
        .unwrap()
}

fn readings(state: &StoreState, name: &str) -> Vec<MeasurementReading> {
    named(state, name)
        .samples()
        .iter()
        .map(|sample| sample.observation.reading)
        .collect()
}

#[test]
fn mapped_objects_become_typed_samples_with_frame_provenance() {
    let (mut state, catalog) = state(drive(&[SPEED, COUNT, READY]));
    assert_eq!(
        catalog[0].key.as_canopen().unwrap().signal(),
        &CanopenSignal {
            resource: RESOURCE.into(),
            channel: 1,
            node: 5,
            direction: PdoDirection::Transmit,
            pdo: 1,
            index: 0x2000,
            subindex: 0,
            name: "Speed".into(),
        }
    );
    assert_eq!(catalog[0].message_name, "Node 5 TPDO1");
    let frame = event(10, &[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 1]);
    Decoder::default().process(&mut state, std::slice::from_ref(&frame));

    let valid = |scalar| MeasurementReading::Valid {
        raw: Some(scalar),
        physical: scalar,
    };
    assert_eq!(
        readings(&state, "Speed"),
        [valid(MeasurementScalar::Signed(-2))]
    );
    assert_eq!(
        readings(&state, "Count"),
        [valid(MeasurementScalar::Unsigned(0xffff_ffff))]
    );
    assert_eq!(
        readings(&state, "Ready"),
        [valid(MeasurementScalar::Bool(true))]
    );
    let sample = named(&state, "Speed").latest().unwrap();
    assert_eq!(sample.event_id(), Some(frame.id));
    assert_eq!(sample.observation.timestamp, frame.timestamp);
    assert_eq!(state.time_for_event(&frame), Some(0.0));
}

#[test]
fn undecodable_frames_are_invalid_and_foreign_frames_are_ignored() {
    let (mut state, _) = state(drive(&[TORQUE, READY]));
    let mut decoder = Decoder::default();
    let good = [0, 0, 0x80, 0x3f, 0];
    let mut remote = event(4, &[]);
    remote.value = CanFrame::new(
        CanId::standard(0x185).unwrap(),
        CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        },
        5,
        &[],
    )
    .unwrap();
    decoder.process(
        &mut state,
        &[
            event(1, &good),
            event_on(1, 2, 0x185, 2, &good), // Another channel.
            event_on(1, 1, 0x186, 3, &good), // Another node.
            remote,
            event(5, &good[..4]),             // Wrong length.
            event(6, &[0, 0, 0x80, 0x3f, 2]), // Invalid BOOLEAN.
            event(7, &[0, 0, 0xc0, 0x7f, 1]), // NaN keeps its bits.
        ],
    );
    assert_eq!(
        readings(&state, "Torque"),
        [
            MeasurementReading::Valid {
                raw: Some(MeasurementScalar::Float32Bits(0x3f80_0000)),
                physical: MeasurementScalar::Float(1.0),
            },
            MeasurementReading::Invalid,
            MeasurementReading::Invalid,
            MeasurementReading::InvalidRaw(MeasurementScalar::Float32Bits(0x7fc0_0000)),
        ]
    );
    assert_eq!(readings(&state, "Ready").len(), 4);
    assert_eq!(state.series().len(), 2);
    assert_eq!(state.counters().decode_errors, 5);
}

#[test]
fn only_selected_objects_are_stored_and_each_source_has_its_own_series() {
    let mut state = StoreState::new(16);
    state
        .set_frame_sources(drive(&[SPEED, COUNT]).sources.into())
        .unwrap();
    let speed = state.frame_catalog().remove(0);
    state.select(speed.clone()).unwrap();
    let mut decoder = Decoder::default();
    decoder.process(
        &mut state,
        &[
            event_on(1, 1, 0x185, 1, &[1, 0, 0, 0, 0, 0]),
            event_on(2, 1, 0x185, 2, &[2, 0, 0, 0, 0, 0]),
        ],
    );
    assert_eq!(state.series().len(), 2);
    assert!(state.series().iter().all(|s| s.meta.key == speed.key));
    state.deselect(&speed.key);
    decoder.process(&mut state, &[event(3, &[1, 0, 0, 0, 0, 0])]);
    assert!(state.series().is_empty());
}

#[test]
fn lost_frames_leave_an_explicit_gap() {
    let (mut state, _) = state(drive(&[SPEED]));
    let mut decoder = Decoder::default();
    decoder.process(&mut state, &[event(1, &[1, 0])]);
    state.mark_gap(Some(SourceId::new(1)));
    decoder.process(&mut state, &[event(2, &[2, 0])]);
    let readings = readings(&state, "Speed");
    assert_eq!(readings.len(), 3);
    assert_eq!(readings[1], MeasurementReading::Gap);
}

#[test]
fn event_timer_sets_the_deadline_only_for_event_driven_tpdos() {
    for (transmission, timer, expected) in [
        (255, 100, Freshness::Stale),
        (254, 100, Freshness::Stale),
        (255, 0, Freshness::Fresh),
        (1, 100, Freshness::Fresh),
    ] {
        let description = description("$NODEID+0x180", transmission, timer, &[SPEED]);
        let device = device_sources(&description, RESOURCE, ChannelId::new(1)).unwrap();
        let (mut state, _) = state(device);
        let mut decoder = Decoder::default();
        decoder.process(&mut state, &[event(0, &[1, 0])]);
        assert_eq!(state.freshness(named(&state, "Speed")), Freshness::Fresh);
        // Unrelated traffic proves that time has passed on the bus.
        decoder.process(&mut state, &[event_on(1, 1, 0x700, 60_000, &[0])]);
        assert_eq!(
            state.freshness(named(&state, "Speed")),
            expected,
            "transmission type {transmission}, timer {timer}"
        );
    }
}

#[test]
fn replacing_or_removing_a_description_retires_its_series() {
    let (mut state, catalog) = state(drive(&[SPEED]));
    let mut decoder = Decoder::default();
    decoder.process(&mut state, &[event(1, &[1, 0])]);
    // The same object now arrives with another COB-ID.
    let moved = description("0x201", 255, 0, &[SPEED]);
    let moved = device_sources(&moved, RESOURCE, ChannelId::new(1)).unwrap();
    state.set_frame_sources(moved.sources.into()).unwrap();
    assert!(state.series().is_empty());
    assert_eq!(state.frame_catalog()[0].key, catalog[0].key);
    decoder.process(
        &mut state,
        &[event(2, &[2, 0]), event_on(1, 1, 0x201, 3, &[3, 0])],
    );
    assert_eq!(named(&state, "Speed").len(), 1);
    assert_eq!(named(&state, "Speed").latest().unwrap().value(), 3.0);

    state.set_frame_sources(Vec::new().into()).unwrap();
    assert!(state.is_selected(&catalog[0].key));
    assert!(!state.object_available(&catalog[0].key));
    decoder.process(&mut state, &[event_on(1, 1, 0x201, 4, &[4, 0])]);
    assert!(state.series().is_empty());
}

#[test]
fn a_rejected_set_keeps_the_active_sources() {
    let (mut state, catalog) = state(drive(&[SPEED]));
    let mut twice = drive(&[SPEED]).sources;
    twice.extend(drive(&[SPEED]).sources);
    assert_eq!(
        state.set_frame_sources(twice.into()),
        Err(PlanError::Duplicate)
    );
    assert!(state.object_available(&catalog[0].key));
    Decoder::default().process(&mut state, &[event(1, &[1, 0])]);
    assert_eq!(state.series().len(), 1);
}

#[test]
fn unusable_and_disabled_pdos_do_not_hide_the_others() {
    let channel = ChannelId::new(1);
    let disabled = description("0x80000185", 255, 0, &[SPEED]);
    let device = device_sources(&disabled, RESOURCE, channel).unwrap();
    assert!(device.sources.is_empty() && device.problems.is_empty());

    // A 32-bit object mapped with 16 bits.
    let broken = description("$NODEID+0x180", 255, 0, &[(0x2001, "Count", 7, 16)]);
    let device = device_sources(&broken, RESOURCE, channel).unwrap();
    assert!(device.sources.is_empty());
    assert_eq!(device.problems.len(), 1);
    assert_eq!(device.problems[0].kind, Kind::Transmit);

    // One object in two slots stays a single signal.
    let repeated = drive(&[SPEED, SPEED]);
    assert_eq!(repeated.sources[0].signals().len(), 1);
    let (mut state, _) = state(repeated);
    Decoder::default().process(&mut state, &[event(1, &[1, 0, 2, 0])]);
    assert_eq!(named(&state, "Speed").len(), 1);
    assert_eq!(named(&state, "Speed").latest().unwrap().value(), 1.0);
    assert!(device_sources(&disabled, "", channel).is_none());
}

#[test]
fn replay_decodes_pdos_on_the_recording_timeline() {
    let hub = SignalHub::with_capacity(16).unwrap();
    let sources: FrameSources = drive(&[SPEED]).sources.into();
    hub.with_state(|state| {
        state.set_frame_sources(Arc::clone(&sources)).unwrap();
        state.select(sources[0].signals()[0].clone()).unwrap();
    });
    assert!(hub.set_active_origin(FeedOrigin::Replay));
    let feed = hub.feed(FeedOrigin::Replay).bind_replay().unwrap();
    feed.submit_timeline(
        [
            (event(500, &[1, 0]), 2_000_000_000),
            (event(600, &[2, 0]), 2_100_000_000),
        ]
        .into_iter(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while !feed.drain(Duration::from_millis(100)) {
        assert!(Instant::now() < deadline, "decoder did not run");
    }
    hub.with_state(|state| {
        let series = named(state, "Speed");
        let samples: Vec<_> = series.samples().iter().map(|s| (s.t, s.value())).collect();
        assert_eq!(samples, [(2.0, 1.0), (2.1, 2.0)]);
        let source = series.measurement_key().unwrap().source;
        assert!(matches!(source.session, MeasurementSessionId::Replay(_)));
        assert_eq!(source.acquisition_lease, None);
    });
}
