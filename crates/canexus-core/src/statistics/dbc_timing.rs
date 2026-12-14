//! Message timing configuration derived from DBC cycle times (DEV-032).
//!
//! A DBC's validated `GenMsgCycleTime` ([`DbcMessageMetadata::cycle_time`])
//! becomes the expected period of a [`TimingConfig`]. The timeout is never
//! implied by the period: the caller chooses an explicit [`TimeoutPolicy`].
//! Only messages with a cycle time are selected; the caller adds explicit
//! configurations for others.
//!
//! The frame format of a key follows the declared payload length: more than
//! 8 bytes selects CAN FD, otherwise classic data frames. A classic-length
//! message sent as CAN FD is therefore not matched by the derived key.
//!
//! [`DbcMessageMetadata::cycle_time`]: crate::dbc::import::DbcMessageMetadata::cycle_time

use std::time::Duration;

use crate::{
    can::{CanFormat, CanId},
    dbc::import::DbcImport,
    event::EventDirection,
    statistics::{
        message_timing::{MessageKey, TimingConfig},
        traffic::TrafficChannel,
    },
};

/// Most messages one derived configuration may select.
pub const MAX_DBC_TIMING_MESSAGES: usize = 4096;

/// Smallest timeout multiple, in percent of the cycle time.
pub const MIN_TIMEOUT_PERCENT: u32 = 100;

/// Largest timeout multiple, in percent of the cycle time.
pub const MAX_TIMEOUT_PERCENT: u32 = 100_000;

/// How the timeout of a message with a DBC cycle time is chosen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeoutPolicy {
    /// No timeout; only period statistics and the deviation from the cycle
    /// time are reported.
    None,
    /// `percent` of the message's cycle time (150 = 1.5 cycles), between
    /// [`MIN_TIMEOUT_PERCENT`] and [`MAX_TIMEOUT_PERCENT`].
    CycleMultiple {
        /// Timeout in percent of the cycle time.
        percent: u32,
    },
    /// The same positive timeout for every selected message.
    Fixed(Duration),
}

/// Why no configuration could be derived.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbcTimingError {
    /// No message of the DBC has a valid cycle time.
    NoCycleTimes,
    /// More than [`MAX_DBC_TIMING_MESSAGES`] messages have a cycle time.
    TooManyMessages(usize),
    /// The multiple is outside the documented bounds.
    InvalidPercent(u32),
    /// A fixed timeout of zero.
    ZeroTimeout,
}

/// One derived configuration with the message name, for reports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DbcTimingEntry {
    /// Message name as declared in the DBC.
    pub name: String,
    /// The monitor configuration.
    pub config: TimingConfig,
}

/// Selects every message of `import` with a valid cycle time on `channel` and
/// `direction`, ordered by identifier (standard before extended).
///
/// The result can be passed to
/// [`MessageTimingMonitor::new`](crate::statistics::message_timing::MessageTimingMonitor::new).
pub fn dbc_timing_configs(
    import: &DbcImport,
    channel: TrafficChannel,
    direction: EventDirection,
    policy: TimeoutPolicy,
) -> Result<Vec<DbcTimingEntry>, DbcTimingError> {
    match policy {
        TimeoutPolicy::CycleMultiple { percent }
            if !(MIN_TIMEOUT_PERCENT..=MAX_TIMEOUT_PERCENT).contains(&percent) =>
        {
            return Err(DbcTimingError::InvalidPercent(percent));
        }
        TimeoutPolicy::Fixed(timeout) if timeout.is_zero() => {
            return Err(DbcTimingError::ZeroTimeout);
        }
        _ => {}
    }
    let mut selected: Vec<(CanId, Duration)> = import
        .metadata
        .iter()
        .filter_map(|(&id, metadata)| Some((id, metadata.cycle_time?)))
        .filter(|(id, _)| import.source.message(*id).is_some())
        .collect();
    if selected.is_empty() {
        return Err(DbcTimingError::NoCycleTimes);
    }
    if selected.len() > MAX_DBC_TIMING_MESSAGES {
        return Err(DbcTimingError::TooManyMessages(selected.len()));
    }
    selected.sort_by_key(|(id, _)| (id.is_extended(), id.raw()));
    Ok(selected
        .into_iter()
        .filter_map(|(id, cycle)| {
            let message = import.source.message(id)?;
            let format = if message.length > 8 {
                CanFormat::Fd
            } else {
                CanFormat::Classic
            };
            Some(DbcTimingEntry {
                name: message.name.clone(),
                config: TimingConfig {
                    key: MessageKey {
                        channel,
                        id,
                        direction,
                        format,
                        remote: false,
                    },
                    expected_period: Some(cycle),
                    timeout: timeout_for(cycle, policy),
                },
            })
        })
        .collect())
}

/// The timeout `policy` gives a message with cycle time `cycle`.
#[must_use]
pub fn timeout_for(cycle: Duration, policy: TimeoutPolicy) -> Option<Duration> {
    match policy {
        TimeoutPolicy::None => None,
        TimeoutPolicy::Fixed(timeout) => Some(timeout),
        TimeoutPolicy::CycleMultiple { percent } => {
            // Integer nanoseconds: at most 1 h * 1000, far inside u128.
            let nanos = cycle.as_nanos() * u128::from(percent) / 100;
            Some(Duration::from_nanos(
                u64::try_from(nanos).unwrap_or(u64::MAX),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiples_are_exact_integer_arithmetic() {
        let cycle = Duration::from_millis(10);
        assert_eq!(
            timeout_for(cycle, TimeoutPolicy::CycleMultiple { percent: 150 }),
            Some(Duration::from_millis(15))
        );
        assert_eq!(
            timeout_for(
                Duration::from_millis(3),
                TimeoutPolicy::CycleMultiple { percent: 333 }
            ),
            Some(Duration::from_nanos(9_990_000))
        );
        assert_eq!(timeout_for(cycle, TimeoutPolicy::None), None);
        assert_eq!(
            timeout_for(cycle, TimeoutPolicy::Fixed(Duration::from_secs(1))),
            Some(Duration::from_secs(1))
        );
        // The largest cycle time at the largest multiple still fits.
        assert_eq!(
            timeout_for(
                Duration::from_secs(3600),
                TimeoutPolicy::CycleMultiple {
                    percent: MAX_TIMEOUT_PERCENT
                }
            ),
            Some(Duration::from_secs(3_600_000))
        );
    }
}
