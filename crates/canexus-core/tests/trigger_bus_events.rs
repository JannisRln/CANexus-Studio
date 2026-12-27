//! DEV-041: triggers on error frames and controller state changes
//! (REQ-TX-011).

use std::time::Duration;

use canexus_core::{
    can::{
        bus_event::{CanBusEvent, CanBusState, CanErrorKind},
        CanFrame, CanFrameFlags, CanId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::sequence::{
        SequenceDefinition, SequenceError, SequenceLimits, SequenceStep, SequenceTimeout,
    },
    trigger::{
        BusCondition, BusEventMatch, CaptureConfig, Condition, EngineLimits, FrameCondition,
        RearmPolicy, TriggerBuilder, TriggerEngine, TriggerError, TriggerFiring, TriggerId,
        TriggerOutput, TriggerSnapshot,
    },
    SourceId,
};

const T1: TriggerId = TriggerId(1);
const FRAMES: u64 = 1;
const OTHER: u64 = 2;

const ERROR: CanBusEvent = CanBusEvent::ErrorFrame {
    kind: CanErrorKind::Stuff,
};

const fn state(state: CanBusState) -> CanBusEvent {
    CanBusEvent::StateChange {
        state,
        tec: 0,
        rec: 0,
    }
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn seen<T>(value: T, clock: u64, at_ms: u64, channel: u32) -> Observed<T> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: at_ms,
        },
        channel: ChannelId::new(channel),
        timestamp: EventTimestamp::new(
            at_ms,
            ClockDomainId::new(clock),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Hardware,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value,
    }
}

fn frame(at_ms: u64) -> Observed<CanFrame> {
    let id = CanId::standard(0x100).unwrap();
    let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 1, &[0]).unwrap();
    seen(frame, FRAMES, at_ms, 0)
}

fn on(event: BusEventMatch) -> Condition {
    Condition::bus(BusCondition::new(event))
}

fn engine(condition: Condition, rearm: RearmPolicy) -> TriggerEngine {
    let mut engine = TriggerEngine::new(EngineLimits::default());
    let capture = CaptureConfig::new(1, 1);
    let trigger = TriggerBuilder::new(T1, condition).rearm(rearm);
    engine.add(trigger.capture(capture).build()).unwrap();
    engine
}

fn firing(output: &[TriggerOutput]) -> Option<&TriggerFiring> {
    output.iter().find_map(|output| match output {
        TriggerOutput::Fired(firing) => Some(firing),
        _ => None,
    })
}

fn snapshot(output: &[TriggerOutput]) -> Option<&TriggerSnapshot> {
    output.iter().find_map(|output| match output {
        TriggerOutput::Snapshot(snapshot) => Some(snapshot),
        _ => None,
    })
}

#[test]
fn an_error_frame_fires_and_names_itself_as_the_cause() {
    let mut e = engine(on(BusEventMatch::ErrorFrame), RearmPolicy::Every);
    assert!(firing(&e.on_frame(&frame(10))).is_none());
    let error = seen(ERROR, FRAMES, 11, 0);
    let output = e.on_bus_event(&error, ms(0));
    let fired = firing(&output).unwrap();
    assert_eq!((fired.at, fired.event), (ms(11), None));
    assert_eq!(fired.bus_event, Some(error));
    // The frames around it are kept; the bus event is not one of them.
    let output = e.on_frame(&frame(12));
    let kept = snapshot(&output).unwrap();
    assert_eq!(
        (&kept.pre[..], &kept.post[..]),
        (&[frame(10)][..], &[frame(12)][..])
    );
    assert_eq!(
        (kept.trigger_frame, kept.trigger_bus_event),
        (None, Some(error))
    );
    assert_eq!((e.stats().frames, e.stats().bus_events), (2, 1));
}

#[test]
fn only_the_chosen_state_on_the_chosen_channel_matches() {
    let bus_off = BusCondition::new(BusEventMatch::State(CanBusState::BusOff));
    let condition = Condition::bus(bus_off.on_channel(ChannelId::new(1)));
    let mut e = engine(condition, RearmPolicy::Every);
    let mut fires = |event, channel| {
        let output = e.on_bus_event(&seen(event, FRAMES, 1, channel), ms(0));
        firing(&output).is_some()
    };
    assert!(!fires(ERROR, 1));
    assert!(!fires(state(CanBusState::ErrorPassive), 1));
    assert!(!fires(state(CanBusState::BusOff), 0));
    assert!(fires(state(CanBusState::BusOff), 1));
}

#[test]
fn errors_are_counted_in_a_window_and_combine_with_frames() {
    let burst = Condition::count(on(BusEventMatch::ErrorFrame), 3, ms(10));
    let mut e = engine(burst, RearmPolicy::Every);
    let fired: Vec<u64> = [0, 20, 25, 30, 31, 32]
        .into_iter()
        .filter(|at| firing(&e.on_bus_event(&seen(ERROR, FRAMES, *at, 0), ms(0))).is_some())
        .collect();
    assert_eq!(fired, [30]);

    let either = Condition::or(vec![
        on(BusEventMatch::ErrorFrame),
        Condition::frame(FrameCondition::any()),
    ]);
    let mut e = engine(either, RearmPolicy::Every);
    assert!(firing(&e.on_frame(&frame(1))).is_some());
    assert!(firing(&e.on_bus_event(&seen(ERROR, FRAMES, 2, 0), ms(0))).is_some());
}

#[test]
fn an_event_of_another_clock_uses_the_time_of_the_host() {
    let mut e = engine(on(BusEventMatch::ErrorFrame), RearmPolicy::Every);
    e.on_frame(&frame(100));
    let output = e.on_bus_event(&seen(ERROR, OTHER, 900_000, 0), ms(150));
    assert_eq!(firing(&output).unwrap().at, ms(150));
    // Older than the last frame: the time does not run backwards.
    let output = e.on_bus_event(&seen(ERROR, FRAMES, 90, 0), ms(0));
    assert_eq!(firing(&output).unwrap().at, ms(150));
    assert_eq!(e.stats().time_regressions, 0);
    // Frames still decide the clock.
    e.on_frame(&frame(160));
    assert_eq!((e.now(), e.stats().foreign_clock_frames), (ms(160), 0));
}

#[test]
fn a_bus_without_frames_triggers_and_keeps_its_holdoff_when_frames_start() {
    let holdoff = RearmPolicy::Holdoff(ms(100));
    let mut e = engine(on(BusEventMatch::ErrorFrame), holdoff);
    let fires = |e: &mut TriggerEngine, at, host| {
        firing(&e.on_bus_event(&seen(ERROR, OTHER, at, 0), ms(host))).is_some()
    };
    assert!(fires(&mut e, 900_000, 0));
    assert!(!fires(&mut e, 900_050, 0));
    // The first frame has a clock that starts much earlier.
    e.on_frame(&frame(5_000));
    assert_eq!((e.now(), e.stats().time_regressions), (ms(5_000), 0));
    // 50 ms of the holdoff had passed.
    assert!(!fires(&mut e, 0, 5_049));
    assert!(fires(&mut e, 0, 5_050));
}

#[test]
fn a_shared_clock_continues_from_the_first_bus_event() {
    let within = Condition::within(on(BusEventMatch::ErrorFrame), ms(10));
    let both = Condition::and(vec![within, Condition::frame(FrameCondition::any())]);
    let mut e = engine(both, RearmPolicy::Every);
    e.on_bus_event(&seen(ERROR, FRAMES, 1_000, 0), ms(0));
    assert!(firing(&e.on_frame(&frame(1_005))).is_some());
    assert!(firing(&e.on_frame(&frame(1_011))).is_none());
}

#[test]
fn a_sequence_cannot_wait_for_a_bus_event() {
    let step = SequenceStep::WaitFor {
        condition: Condition::count(on(BusEventMatch::ErrorFrame), 2, ms(5)),
        timeout: ms(1),
        on_timeout: SequenceTimeout::Fail,
    };
    assert!(matches!(
        SequenceDefinition::new(vec![step], &SequenceLimits::default()),
        Err(SequenceError::Condition {
            step: 0,
            error: TriggerError::Unsupported(_)
        })
    ));
}
