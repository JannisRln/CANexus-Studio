//! Message timing (DEV-032) of one Trace row or selected frame.
//!
//! Only reads the table of the measurement or replay that Bus Statistics
//! shows too; nothing is measured here (REQ-TRACE-070).

use eframe::egui;

use canexus_core::{
    can::CanFrame,
    event::{EventDirection, Observed},
    statistics::message_timing::TimeoutState,
};

use crate::msg_timing::{self, Period, TimeoutChoice, TimingRow, TimingSnapshot};

const NONE: &str = "\u{2014}";

/// The timed stream of the frame, or why there is none.
pub(crate) fn stream<'a>(
    timing: Option<&'a TimingSnapshot>,
    event: &Observed<CanFrame>,
) -> Result<&'a TimingRow, &'static str> {
    let Some(timing) = timing else {
        return Err("Shown at the live end only, not while the view is frozen or paged back.");
    };
    if event.direction == EventDirection::Tx {
        return Err("Only received frames are timed.");
    }
    let id = event.value.id();
    let format = event.value.flags().format;
    let channel = event.channel.get();
    let mut rows = timing.rows.iter();
    let row = rows.find(|row| row.channel == channel && row.id == id && row.format == format);
    row.ok_or(if !timing.configured {
        "No measurement or recording is timed yet."
    } else if event.value.flags().remote {
        "Remote frames are not timed."
    } else if timing.truncated
        || timing.untimed_channels
        || timing.senders_truncated
        || timing.others_truncated
    {
        "There are more messages than can be timed."
    } else {
        "No frame of this message was timed yet."
    })
}

/// Status cell: the state of the configured timeout, or a dash when no
/// timeout applies or the view does not show the live position (`timing` is
/// `None`).
pub(crate) fn status(timing: Option<&TimingSnapshot>, event: &Observed<CanFrame>) -> &'static str {
    match stream(timing, event) {
        Ok(row) if row.observations > 0 => msg_timing::state_text(row),
        _ => NONE,
    }
}

/// Labelled values of the frame's stream, or why there are none.
pub(crate) fn details(
    timing: Option<&TimingSnapshot>,
    event: &Observed<CanFrame>,
) -> Result<Vec<(&'static str, String)>, &'static str> {
    let row = stream(timing, event)?;
    let ms = |ns| msg_timing::ms_text(ns);
    let nanos = |time: std::time::Duration| time.as_nanos() as f64;
    let period = timing.map_or(Period::Start, |timing| timing.period);
    let measured = row.measured(period);
    let mut lines = vec![("Cycle (DBC)", ms(row.expected.map(nanos)))];
    if period != Period::Start {
        lines.push(("Period", period.label().to_owned()));
    }
    lines.push((
        "Measured",
        measured.periods.map_or_else(
            || match measured.observations {
                0 => "No frame".to_owned(),
                _ => "Needs a second frame".to_owned(),
            },
            |periods| {
                format!(
                    "{} ({} to {})",
                    ms(Some(periods.mean_ns)),
                    ms(Some(periods.minimum_ns)),
                    ms(Some(periods.maximum_ns))
                )
            },
        ),
    ));
    if let Some(periods) = measured.periods {
        let deviation = row.mean_error_ns(period);
        lines.push(("Deviation", msg_timing::deviation_text(deviation)));
        lines.push(("Jitter (\u{3c3})", ms(Some(periods.jitter_stddev_ns()))));
    }
    let policy = timing.and_then(|timing| timing.policy);
    let choice = TimeoutChoice::ALL
        .into_iter()
        .find(|choice| Some(choice.policy()) == policy);
    lines.push((
        "Timeout",
        match row.timeout {
            Some(limit) => {
                let limit = ms(Some(nanos(limit)));
                let rule = choice.map(|choice| format!(", {}", choice.label()));
                let state = match row.state {
                    TimeoutState::Unknown if row.observations > 0 => "Unknown after a gap",
                    _ => msg_timing::state_text(row),
                };
                format!("{state} (limit {limit}{})", rule.unwrap_or_default())
            }
            None if row.expected.is_none() => "Needs a cycle time in the DBC".to_owned(),
            None => "Off (set in Bus Statistics)".to_owned(),
        },
    ));
    let gaps = match row.discontinuities {
        0 => String::new(),
        1 => ", 1 gap".to_owned(),
        gaps => format!(", {gaps} gaps"),
    };
    lines.push(("Received", format!("{}{gaps}", measured.observations)));
    Ok(lines)
}

/// The details as a small table.
pub(crate) fn show(ui: &mut egui::Ui, timing: Option<&TimingSnapshot>, event: &Observed<CanFrame>) {
    use canexus_studio::design_system::components as ds;
    ui.strong(if timing.is_some_and(|timing| timing.replay) {
        "Message timing (replay)"
    } else {
        "Message timing"
    });
    match details(timing, event) {
        Ok(lines) => {
            ds::property_grid(ui, "message-timing", |ui| {
                for (label, value) in lines {
                    ui.label(label);
                    ui.label(value);
                    ui.end_row();
                }
            });
        }
        Err(reason) => {
            ui.weak(reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFormat, CanFrameFlags, CanId},
        event::{ChannelId, RawEventId},
        statistics::dbc_timing::TimeoutPolicy,
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };
    use std::{sync::Arc, time::Duration};

    fn received() -> Observed<CanFrame> {
        let id = CanId::standard(0x100).unwrap();
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence: 0,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                0,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &[0; 8]).unwrap(),
        }
    }

    fn row(event: &Observed<CanFrame>, state: TimeoutState, observations: u64) -> TimingRow {
        TimingRow {
            channel: 0,
            name: Arc::from("Engine"),
            dbc: Arc::from("demo"),
            id: event.value.id(),
            format: CanFormat::Classic,
            expected: Some(Duration::from_millis(10)),
            timeout: Some(Duration::from_millis(15)),
            observations,
            discontinuities: 0,
            periods: None,
            recent: Default::default(),
            newest: None,
            state,
        }
    }

    fn snapshot(row: TimingRow) -> TimingSnapshot {
        TimingSnapshot {
            configured: true,
            policy: Some(TimeoutPolicy::CycleMultiple { percent: 150 }),
            rows: vec![row].into(),
            ..TimingSnapshot::default()
        }
    }

    #[test]
    fn status_reports_only_configured_timing() {
        let event = received();
        assert_eq!(status(None, &event), NONE);
        assert_eq!(status(Some(&TimingSnapshot::default()), &event), NONE);
        let cases = [
            (TimeoutState::Exceeded, 3, "Timeout"),
            (TimeoutState::WithinLimit, 3, "OK"),
            (TimeoutState::Unknown, 3, "Unknown (gap)"),
            (TimeoutState::Unknown, 0, NONE),
            (TimeoutState::Disabled, 3, NONE),
        ];
        for (state, observations, expected) in cases {
            let timing = snapshot(row(&event, state, observations));
            assert_eq!(status(Some(&timing), &event), expected, "{state:?}");
        }
        // Another channel or frame format is another stream.
        let mut other = row(&event, TimeoutState::Exceeded, 3);
        other.format = CanFormat::Fd;
        assert_eq!(status(Some(&snapshot(other)), &event), NONE);
        let mut other = row(&event, TimeoutState::Exceeded, 3);
        other.channel = 1;
        assert_eq!(status(Some(&snapshot(other)), &event), NONE);
    }

    #[test]
    fn a_transmitted_frame_does_not_take_the_state_of_the_received_ones() {
        let mut event = received();
        let timing = snapshot(row(&event, TimeoutState::Exceeded, 3));
        event.direction = EventDirection::Tx;
        assert_eq!(status(Some(&timing), &event), NONE);
        assert!(details(Some(&timing), &event)
            .unwrap_err()
            .contains("Only received"));
    }

    #[test]
    fn details_name_every_value_or_why_there_is_none() {
        let event = received();
        let text = |timing: &TimingSnapshot| {
            let lines = details(Some(timing), &event).unwrap();
            let lines = lines
                .iter()
                .map(|(label, value)| format!("{label}: {value}"));
            lines.collect::<Vec<_>>().join("\n")
        };
        let mut once = row(&event, TimeoutState::Unknown, 1);
        once.discontinuities = 2;
        assert_eq!(
            text(&snapshot(once)),
            "Cycle (DBC): 10.00 ms\nMeasured: Needs a second frame\n\
             Timeout: Unknown after a gap (limit 15.00 ms, 1.5 \u{d7} cycle time)\n\
             Received: 1, 2 gaps"
        );
        let mut off = row(&event, TimeoutState::Disabled, 3);
        off.timeout = None;
        assert!(text(&snapshot(off)).contains("Timeout: Off (set in Bus Statistics)"));
        let mut unknown = row(&event, TimeoutState::Disabled, 3);
        (unknown.expected, unknown.timeout) = (None, None);
        assert!(text(&snapshot(unknown)).contains("Timeout: Needs a cycle time in the DBC"));
        let mut other = row(&event, TimeoutState::Disabled, 3);
        other.channel = 1;
        let mut timing = snapshot(other);
        assert_eq!(
            details(Some(&timing), &event),
            Err("No frame of this message was timed yet.")
        );
        timing.configured = false;
        assert!(details(Some(&timing), &event).unwrap_err().contains("yet"));
        assert!(details(None, &event).unwrap_err().contains("frozen"));
    }
}
