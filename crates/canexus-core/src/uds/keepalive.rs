//! TesterPresent keepalive planning without threads or timers.

use std::time::Duration;

use super::codec::{Request, SessionType};

/// What the owner should do at the supplied time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeepAliveAction {
    /// Default session (or unknown): no keepalive is needed.
    Inactive,
    /// Nothing to send yet; check again at `due`.
    WaitUntil { due: Duration },
    /// Send a TesterPresent now (subject to authorization).
    Due,
}

/// Plans suppressed-positive-response TesterPresent requests.
///
/// The interval should stay below the server S3 timeout. Any request activity
/// restarts the interval, because the server also restarts S3 on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct KeepAlive {
    interval: Duration,
    active: bool,
    last_activity: Duration,
}

impl KeepAlive {
    /// Creates an inactive planner. A zero interval is clamped to 1 ms.
    #[must_use]
    pub fn new(interval: Duration) -> Self {
        Self {
            interval: interval.max(Duration::from_millis(1)),
            active: false,
            last_activity: Duration::ZERO,
        }
    }

    /// Records a confirmed session change at `now`. Non-default sessions
    /// enable the keepalive and restart the interval.
    pub fn session_changed(&mut self, session: SessionType, now: Duration) {
        self.active = !matches!(session, SessionType::Default);
        self.last_activity = self.last_activity.max(now);
    }

    /// Records any confirmed transmission to the server.
    pub fn note_activity(&mut self, now: Duration) {
        self.last_activity = self.last_activity.max(now);
    }

    /// Returns the planned action at `now`.
    #[must_use]
    pub fn poll(&self, now: Duration) -> KeepAliveAction {
        if !self.active {
            return KeepAliveAction::Inactive;
        }
        let due = self.last_activity.saturating_add(self.interval);
        if now >= due {
            KeepAliveAction::Due
        } else {
            KeepAliveAction::WaitUntil { due }
        }
    }

    /// The request to send when [`KeepAliveAction::Due`].
    #[must_use]
    pub fn request() -> Request {
        Request::TesterPresent {
            suppress_positive_response: true,
        }
    }
}
