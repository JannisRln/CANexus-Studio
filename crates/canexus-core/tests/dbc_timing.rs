//! DEV-032: DBC cycle times as expected periods of the message timing
//! monitor, with an explicit timeout policy. All DBC text is fabricated.

use std::time::Duration;

use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    dbc::{import::import_dbc, DbcSourceId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    statistics::{
        dbc_timing::{dbc_timing_configs, DbcTimingError, TimeoutPolicy, MAX_TIMEOUT_PERCENT},
        message_timing::{MessageTimingMonitor, TimeoutState, TimingConfig},
        traffic::TrafficChannel,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const DBC: &str = r#"VERSION ""

NS_ :
	BA_DEF_
	BA_
	BA_DEF_DEF_

BS_:

BU_: ECU

BO_ 512 Slow: 8 ECU
 SG_ B : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 256 Fast: 8 ECU
 SG_ A : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 768 Spontaneous: 8 ECU
 SG_ D : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 2147484416 Ext: 8 ECU
 SG_ C : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 1024 Wide: 64 ECU
 SG_ W : 0|8@1+ (1,0) [0|255] "" ECU

BA_DEF_ BO_  "GenMsgCycleTime" INT 0 65535;
BA_DEF_DEF_ "GenMsgCycleTime" 0;
BA_ "GenMsgCycleTime" BO_ 256 10;
BA_ "GenMsgCycleTime" BO_ 512 100;
BA_ "GenMsgCycleTime" BO_ 2147484416 1000;
BA_ "GenMsgCycleTime" BO_ 1024 20;
"#;

fn channel() -> TrafficChannel {
    TrafficChannel {
        source: SourceId::new(1),
        channel: ChannelId::new(0),
    }
}

fn configs(policy: TimeoutPolicy) -> Result<Vec<(String, TimingConfig)>, DbcTimingError> {
    let import = import_dbc(DbcSourceId::new(1), true, DBC).unwrap();
    assert!(import.diagnostics.is_empty(), "{:?}", import.diagnostics);
    dbc_timing_configs(&import, channel(), EventDirection::Rx, policy).map(|entries| {
        entries
            .into_iter()
            .map(|entry| (entry.name, entry.config))
            .collect()
    })
}

fn frame(id: u16, ms: u64, sequence: u64) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            ms,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            8,
            &[0; 8],
        )
        .unwrap(),
    }
}

#[test]
fn cycle_times_become_expected_periods_in_identifier_order() {
    let entries = configs(TimeoutPolicy::None).unwrap();
    let names: Vec<&str> = entries.iter().map(|(name, _)| name.as_str()).collect();
    // Spontaneous (default cycle time 0) is not selected.
    assert_eq!(names, ["Fast", "Slow", "Wide", "Ext"]);
    let periods: Vec<Option<Duration>> = entries.iter().map(|(_, c)| c.expected_period).collect();
    assert_eq!(
        periods,
        [10, 100, 20, 1000].map(|ms| Some(Duration::from_millis(ms)))
    );
    assert!(entries.iter().all(|(_, c)| c.timeout.is_none()));
    let formats: Vec<CanFormat> = entries.iter().map(|(_, c)| c.key.format).collect();
    assert_eq!(
        formats,
        [
            CanFormat::Classic,
            CanFormat::Classic,
            CanFormat::Fd,
            CanFormat::Classic
        ]
    );
    assert!(entries.iter().all(|(_, c)| c.key.channel == channel()
        && c.key.direction == EventDirection::Rx
        && !c.key.remote));
}

#[test]
fn timeout_policies_are_explicit() {
    let multiple = configs(TimeoutPolicy::CycleMultiple { percent: 250 }).unwrap();
    assert_eq!(multiple[0].1.timeout, Some(Duration::from_millis(25)));
    assert_eq!(multiple[3].1.timeout, Some(Duration::from_millis(2500)));
    let fixed = configs(TimeoutPolicy::Fixed(Duration::from_millis(500))).unwrap();
    assert!(fixed
        .iter()
        .all(|(_, c)| c.timeout == Some(Duration::from_millis(500))));
    assert_eq!(
        configs(TimeoutPolicy::CycleMultiple { percent: 99 }),
        Err(DbcTimingError::InvalidPercent(99))
    );
    assert_eq!(
        configs(TimeoutPolicy::CycleMultiple {
            percent: MAX_TIMEOUT_PERCENT + 1
        }),
        Err(DbcTimingError::InvalidPercent(MAX_TIMEOUT_PERCENT + 1))
    );
    assert_eq!(
        configs(TimeoutPolicy::Fixed(Duration::ZERO)),
        Err(DbcTimingError::ZeroTimeout)
    );
}

#[test]
fn a_dbc_without_cycle_times_is_reported() {
    let text = DBC
        .lines()
        .filter(|line| !line.starts_with("BA_ "))
        .collect::<Vec<_>>()
        .join("\n");
    let import = import_dbc(DbcSourceId::new(1), true, &text).unwrap();
    assert_eq!(
        dbc_timing_configs(&import, channel(), EventDirection::Rx, TimeoutPolicy::None),
        Err(DbcTimingError::NoCycleTimes)
    );
}

#[test]
fn derived_configurations_drive_the_monitor() {
    let configs: Vec<TimingConfig> = configs(TimeoutPolicy::CycleMultiple { percent: 150 })
        .unwrap()
        .into_iter()
        .map(|(_, config)| config)
        .collect();
    let mut monitor = MessageTimingMonitor::new(&configs).unwrap();
    for (sequence, ms) in [0_u64, 10, 21, 30].into_iter().enumerate() {
        assert!(monitor.observe(&frame(0x100, ms, sequence as u64)));
    }
    // Spontaneous is not part of the configuration.
    assert!(!monitor.observe(&frame(0x300, 31, 4)));
    let fast = monitor.rows()[0];
    let periods = fast.periods.unwrap();
    assert_eq!(periods.count, 3);
    assert_eq!(periods.mean_ns, 10_000_000.0);
    assert_eq!(fast.mean_error_ns(), Some(0.0));
    assert_eq!(
        fast.timeout_state(frame(0x100, 44, 5).timestamp),
        TimeoutState::WithinLimit
    );
    assert_eq!(
        fast.timeout_state(frame(0x100, 46, 6).timestamp),
        TimeoutState::Exceeded
    );
}
