//! DEV-041: triggers on measured values: ECU variables and computed signals
//! (REQ-TX-011).

use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    measurement::{
        runtime::{watch::WatchedValue, SeriesMeta},
        ComputedSignalKey, MeasurementObjectKey,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trigger::{
        CompareOp, Condition, EngineLimits, FrameCondition, SignalTest, TriggerBuilder,
        TriggerEngine, TriggerError, TriggerFiring, TriggerId, TriggerOutput, ValueCondition,
    },
    SourceId,
};

const SOURCE: SourceId = SourceId::new(1);

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn time(clock: u64, at_ms: u64) -> EventTimestamp {
    EventTimestamp::new(
        at_ms,
        ClockDomainId::new(clock),
        TimestampResolution::new(1_000_000, 1).unwrap(),
        TimestampOrigin::Hardware,
        TimestampQuality::Uncorrelated,
    )
}

fn event(sequence: u64) -> RawEventId {
    RawEventId {
        source: SOURCE,
        sequence,
    }
}

fn frame(at_ms: u64) -> Observed<CanFrame> {
    let id = CanId::standard(0x100).unwrap();
    Observed {
        id: event(at_ms),
        channel: ChannelId::new(0),
        timestamp: time(1, at_ms),
        direction: EventDirection::Rx,
        value: CanFrame::new(id, CanFrameFlags::CLASSIC, 1, &[0]).unwrap(),
    }
}

fn signal(id: &str) -> SeriesMeta {
    SeriesMeta {
        key: MeasurementObjectKey::Computed(ComputedSignalKey { id: id.into() }),
        message_name: String::new(),
        unit: String::new(),
        labels: Vec::new(),
        color: 0,
    }
}

fn value(id: &str, at_ms: u64, channel: u32, value: Option<f64>) -> WatchedValue {
    WatchedValue {
        signal: signal(id).key,
        source: SOURCE,
        channel: ChannelId::new(channel),
        timestamp: time(1, at_ms),
        t: at_ms as f64 / 1e3,
        event_id: Some(event(at_ms)),
        value,
    }
}

fn on(id: &str, test: SignalTest) -> Condition {
    Condition::value(ValueCondition::new(signal(id), test).unwrap())
}

fn engine(condition: Condition) -> TriggerEngine {
    let mut engine = TriggerEngine::new(EngineLimits::default());
    engine
        .add(TriggerBuilder::new(TriggerId(1), condition).build())
        .unwrap();
    engine
}

fn fired(output: Vec<TriggerOutput>) -> Option<TriggerFiring> {
    output.into_iter().find_map(|output| match output {
        TriggerOutput::Fired(firing) => Some(firing),
        _ => None,
    })
}

#[test]
fn a_comparison_fires_when_it_becomes_true_and_names_the_message_of_the_value() {
    let mut engine = engine(on("power", SignalTest::Compare(CompareOp::Gt, 5.0)));
    engine.on_frame(&frame(10));
    engine.on_frame(&frame(50));
    let mut feed = |v: WatchedValue| fired(engine.on_value(&v, ms(50)));
    assert_eq!(feed(value("power", 20, 0, Some(5.0))), None);
    assert_eq!(feed(value("speed", 25, 0, Some(9.0))), None);
    // It arrives after the later message, but keeps its own time.
    let firing = feed(value("power", 30, 0, Some(6.0))).unwrap();
    assert_eq!((firing.at, firing.event), (ms(30), Some(event(30))));
    assert_eq!(feed(value("power", 40, 0, Some(7.0))), None);
    // Without a value it is not true; the next one makes it true again.
    assert_eq!(feed(value("power", 40, 0, None)), None);
    assert!(feed(value("power", 60, 0, Some(7.0))).is_some());
    // A time ahead of the host's clock does not move the engine there.
    assert_eq!(engine.now(), ms(50));
    assert_eq!((engine.stats().values, engine.stats().frames), (6, 2));
    assert_eq!(engine.stats().time_regressions, 0);
}

#[test]
fn an_edge_needs_two_values_of_the_same_channel() {
    let mut engine = engine(on("power", SignalTest::Rising(5.0)));
    let mut feed =
        |at, channel, v| fired(engine.on_value(&value("power", at, channel, v), ms(at))).is_some();
    assert!(!feed(1, 0, Some(1.0)));
    // Another channel was never below the threshold.
    assert!(!feed(2, 1, Some(9.0)));
    assert!(feed(3, 0, Some(9.0)));
    assert!(!feed(4, 1, Some(1.0)));
    // An edge across a time without a value is none.
    assert!(!feed(5, 1, None));
    assert!(!feed(6, 1, Some(9.0)));
}

#[test]
fn values_combine_with_frames_and_one_of_several_channels_is_enough() {
    let level = on("power", SignalTest::Compare(CompareOp::Ge, 5.0));
    let mut engine = engine(Condition::and(vec![
        level,
        Condition::frame(FrameCondition::any()),
    ]));
    assert_eq!(fired(engine.on_frame(&frame(1))), None);
    engine.on_value(&value("power", 1, 0, Some(5.0)), ms(1));
    engine.on_value(&value("power", 1, 1, Some(0.0)), ms(1));
    let firing = fired(engine.on_frame(&frame(2))).unwrap();
    assert_eq!(firing.event, Some(event(2)));
    engine.on_value(&value("power", 3, 0, None), ms(3));
    assert_eq!(fired(engine.on_frame(&frame(4))), None);
}

#[test]
fn a_condition_names_the_signals_it_needs_and_rejects_a_threshold_without_a_number() {
    let compare = SignalTest::Compare(CompareOp::Lt, 1.0);
    let condition = Condition::or(vec![
        Condition::not(on("a", compare)),
        Condition::count(on("b", SignalTest::Change), 2, ms(5)),
        Condition::frame(FrameCondition::any()),
    ]);
    let mut signals = Vec::new();
    condition.measured_signals(&mut signals);
    let keys: Vec<_> = signals.iter().map(|meta| meta.key.name()).collect();
    assert_eq!(keys, ["a", "b"]);
    let wrong = ValueCondition::new(signal("a"), SignalTest::Rising(f64::NAN));
    assert!(matches!(wrong, Err(TriggerError::InvalidParameter(_))));
}
