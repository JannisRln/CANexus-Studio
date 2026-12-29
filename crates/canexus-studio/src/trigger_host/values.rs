//! Measured values for the triggers of one host.
//!
//! The signal store decodes them on its own thread. The worker that owns the
//! host tells it which signals the triggers need and takes their values.

use std::time::Duration;

use canexus_core::measurement::runtime::watch::{ValueWatch, WatchedValue};

use super::TriggerHost;

/// The signals of a host's triggers in the store.
#[derive(Default)]
pub(crate) struct MeasuredValues {
    watch: Option<ValueWatch>,
    /// Whether the host asks for any.
    used: bool,
    /// The definitions and the switch the choice was made for.
    seen: Option<(u64, bool)>,
    pub(crate) taken: Vec<WatchedValue>,
}

impl MeasuredValues {
    /// `None` without a store: no condition on a value is ever met.
    pub(crate) fn new(watch: Option<ValueWatch>) -> Self {
        Self {
            watch,
            ..Self::default()
        }
    }

    /// Chooses the signals the enabled triggers of `host` need, or none.
    pub(crate) fn follow(&mut self, host: &TriggerHost, active: bool) {
        let wanted = Some((host.definitions(), active));
        let Some(watch) = self.watch.as_ref().filter(|_| self.seen != wanted) else {
            return;
        };
        self.seen = wanted;
        let signals = match active {
            true => host.signals(),
            false => Vec::new(),
        };
        // Most changes do not concern any signal.
        if self.used || !signals.is_empty() {
            self.used = !signals.is_empty();
            watch.set_signals(signals);
        }
    }

    pub(crate) fn is_used(&self) -> bool {
        self.used
    }

    /// Takes what the store has decoded since the last call, sorted by time.
    pub(crate) fn take(&mut self, host: &mut TriggerHost) {
        self.taken.clear();
        if let Some(watch) = &self.watch {
            let lost = watch.take(&mut self.taken);
            host.lost_values(lost);
            self.taken.sort_by(|a, b| a.t.total_cmp(&b.t));
        }
    }

    /// Takes the new values and evaluates them at once.
    pub(crate) fn pump(&mut self, host: &mut TriggerHost, wall: Duration) {
        self.take(host);
        host.feed_values(&self.taken, wall);
    }
}
