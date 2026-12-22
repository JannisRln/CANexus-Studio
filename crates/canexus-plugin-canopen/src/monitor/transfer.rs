//! Reuse the headless SDO reconstruction engine without exposing TX or
//! retaining an unbounded transaction history.

use crate::canopen::{sdo, NodeId};
use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed},
    SourceId,
};
use std::time::Duration;

const CAPACITY: usize = 256;
const PREVIEW: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default)]
/// Latest passive SDO transfer status, not proof of device configuration.
pub enum Status {
    #[default]
    None,
    Pending,
    Unmatched,
    Restarted,
    Complete {
        evidence: sdo::Completion,
        bytes: [u8; PREVIEW],
        len: usize,
        retained: usize,
    },
    Abort(sdo::Abort),
    Failed(sdo::Error),
    Unavailable,
    Uncertain,
    Incomplete,
}

impl Status {
    /// Human-readable status with retained evidence.
    pub fn text(self) -> String {
        match self {
            Self::None => "None observed".into(),
            Self::Pending => "Awaiting matching frames (1 s inactivity timeout)".into(),
            Self::Unmatched => "Unmatched frame".into(),
            Self::Restarted => "Observed boot-up; correlation reset".into(),
            Self::Complete {
                evidence,
                bytes,
                len,
                retained,
            } => {
                let data: Vec<_> = bytes[..len]
                    .iter()
                    .map(|byte| format!("{byte:02X}"))
                    .collect();
                format!(
                    "{} {:04X}:{:02X} matched · {} · {}{} · seq {}–{}",
                    operation(evidence.direction),
                    evidence.request.value.index,
                    evidence.request.value.subindex,
                    evidence
                        .size
                        .map_or_else(|| "length unknown".into(), |size| format!("{size} bytes")),
                    data.join(" "),
                    if retained > len { " …" } else { "" },
                    evidence.request.event.sequence,
                    evidence.response.event.sequence,
                )
            }
            Self::Abort(abort) => format!(
                "{} {:04X}:{:02X} aborted · 0x{:08X}: {} · seq {}",
                operation(abort.direction),
                abort.request.value.index,
                abort.request.value.subindex,
                abort.response.value,
                sdo::abort_description(abort.response.value).unwrap_or("Unknown abort code"),
                abort.response.event.sequence,
            ),
            Self::Failed(error) => format!("Not correlated: {error:?}"),
            Self::Unavailable => "Reconstruction buffer unavailable".into(),
            Self::Uncertain => "Correlation unavailable after capture uncertainty".into(),
            Self::Incomplete => "Capture stopped before matching completion".into(),
        }
    }
}

/// Client view of the transfer direction.
const fn operation(direction: sdo::Direction) -> &'static str {
    match direction {
        sdo::Direction::Upload => "Read",
        sdo::Direction::Download => "Write",
    }
}

/// Bounded passive SDO state for one configured server and capture epoch.
pub struct Tracker {
    monitor: Result<sdo::Monitor, sdo::ConfigError>,
    status: Status,
}

impl Tracker {
    /// Reserve all transfer storage during channel initialization, never
    /// on the frame delivery path.
    pub fn new(source: SourceId, channel: ChannelId, node: NodeId) -> Self {
        let monitor = sdo::Monitor::new(source, channel, node, CAPACITY, TIMEOUT);
        let status = if monitor.is_ok() {
            Status::None
        } else {
            Status::Unavailable
        };
        Self { monitor, status }
    }

    /// Consume an observed frame on this configured connection.
    pub fn observe(&mut self, event: &Observed<CanFrame>, now: Duration) {
        let Ok(monitor) = &mut self.monitor else {
            return;
        };
        self.status = match monitor.observe(event, now) {
            Ok(sdo::Update::Ignored) => return,
            Ok(sdo::Update::Started | sdo::Update::Progress) => Status::Pending,
            Ok(sdo::Update::Restarted) => Status::Restarted,
            Ok(sdo::Update::Unmatched) => Status::Unmatched,
            Ok(sdo::Update::Aborted(abort)) => Status::Abort(abort),
            Ok(sdo::Update::Completed(evidence)) => {
                let Some((_, payload)) = monitor.completed() else {
                    monitor.note_loss();
                    self.status = Status::Uncertain;
                    return;
                };
                let len = payload.len().min(PREVIEW);
                let mut bytes = [0; PREVIEW];
                bytes[..len].copy_from_slice(&payload[..len]);
                Status::Complete {
                    evidence,
                    bytes,
                    len,
                    retained: payload.len(),
                }
            }
            Err(error) => {
                monitor.note_loss();
                Status::Failed(error)
            }
        };
    }

    /// Expire a pending operation on the monotonic capture timeline.
    pub fn expire(&mut self, now: Duration) {
        let Ok(monitor) = &mut self.monitor else {
            return;
        };
        if !monitor.is_pending() {
            return;
        }
        match monitor.expire(now) {
            Ok(true) => self.status = Status::Failed(sdo::Error::TimedOut),
            Ok(false) => {}
            Err(error) => {
                monitor.note_loss();
                self.status = Status::Failed(error);
            }
        }
    }

    /// Project status, suppressing correlation after capture uncertainty.
    pub fn status(&self, uncertain: bool, finished: bool) -> Status {
        if uncertain {
            Status::Uncertain
        } else if finished && matches!(self.status, Status::Pending) {
            Status::Incomplete
        } else {
            self.status
        }
    }
}
