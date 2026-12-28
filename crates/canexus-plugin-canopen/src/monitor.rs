//! Bounded passive CANopen monitor projections, independent of the GUI.

use crate::canopen::pdo::{Decoded, Mapping, Route};
use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{EventDirection, Observed},
};
use std::time::Duration;

/// State changes and emergencies for listeners.
pub mod changes;

/// SDO transfers for listeners.
pub mod transactions;

/// Bounded diagnostic frame history.
pub mod history;

/// Passive SDO correlation and bounded payload preview.
pub mod transfer;

/// Latest original observation for one default PDO slot.
#[derive(Clone, Copy, Debug)]
pub struct LatestPdo {
    /// Complete original frame, source, channel, direction and timestamp.
    pub event: Observed<CanFrame>,
    /// Monotonic capture delivery time.
    pub observed_at: Duration,
}

/// Activity for one routed node. The host routes by source, channel and node.
/// Keeps one original frame per default PDO slot, not a per-frame history.
#[derive(Clone, Copy, Debug, Default)]
pub struct PdoActivity {
    rx: [u64; 8],
    tx: [u64; 8],
    latest: [Option<LatestPdo>; 8],
    last_slot: Option<usize>,
}

/// Return the zero-based node and alternating TPDO/RPDO slots for default PDO1–4.
/// The caller must separately require a standard Classic CAN data frame.
#[must_use]
pub fn default_pdo(raw: u32) -> Option<(usize, usize)> {
    if !(0x181..=0x57f).contains(&raw) || raw & 0x7f == 0 {
        return None;
    }
    Some(((raw & 0x7f) as usize - 1, (raw as usize >> 7) - 3))
}

/// Failure to decode a retained frame using an explicit mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LatestError {
    /// This monitor does not retain frames for non-default PDO routes.
    UnsupportedRoute,
    /// The observed payload does not satisfy the selected mapping.
    Decode(crate::canopen::pdo::DecodeError),
}

impl PdoActivity {
    /// Retain the latest matching Classic CAN observation and saturating count.
    /// Call only for the node identified by the predefined connection set.
    pub fn observe(&mut self, event: &Observed<CanFrame>, now: Duration) {
        let frame = &event.value;
        if frame.id().is_extended()
            || frame.flags().format != CanFormat::Classic
            || frame.flags().remote
        {
            return;
        }
        let Some((_, slot)) = default_pdo(frame.id().raw()) else {
            return;
        };
        let counts = match event.direction {
            EventDirection::Rx => &mut self.rx,
            EventDirection::Tx => &mut self.tx,
        };
        counts[slot] = counts[slot].saturating_add(1);
        self.latest[slot] = Some(LatestPdo {
            event: *event,
            observed_at: now,
        });
        self.last_slot = Some(slot);
    }

    /// Counts in alternating TPDO/RPDO order.
    #[must_use]
    pub const fn rx(&self) -> &[u64; 8] {
        &self.rx
    }

    /// Local TX counts in alternating TPDO/RPDO order.
    #[must_use]
    pub const fn tx(&self) -> &[u64; 8] {
        &self.tx
    }

    /// Whether any default PDO frame was observed.
    #[must_use]
    pub const fn observed(&self) -> bool {
        self.last_slot.is_some()
    }

    /// Latest frame of one alternating TPDO/RPDO slot (0–7), if observed.
    #[must_use]
    pub fn latest(&self, slot: usize) -> Option<LatestPdo> {
        self.latest.get(slot).copied().flatten()
    }

    /// Most recently delivered PDO, regardless of slot.
    #[must_use]
    pub fn last(&self) -> Option<LatestPdo> {
        self.last_slot.and_then(|slot| self.latest[slot])
    }

    /// Interpret the latest frame for exactly the selected explicit mapping.
    /// Custom COB-IDs are rejected rather than guessed. The original source,
    /// channel, timestamp and direction are passed to the existing decoder.
    /// A result is an interpretation, not verified live ECU configuration.
    pub fn decode_latest<'a>(
        &self,
        mapping: &'a Mapping,
    ) -> Result<Option<Decoded<'a>>, LatestError> {
        let route = mapping.route();
        let predefined = Route::predefined(
            route.source,
            route.channel,
            route.node,
            route.kind,
            route.number,
        )
        .ok_or(LatestError::UnsupportedRoute)?;
        if predefined.id != route.id || !route.enabled {
            return Err(LatestError::UnsupportedRoute);
        }
        let (_, slot) = default_pdo(route.id.raw()).ok_or(LatestError::UnsupportedRoute)?;
        let Some(latest) = self.latest[slot] else {
            return Ok(None);
        };
        mapping
            .decode(&latest.event, latest.observed_at)
            .map_err(LatestError::Decode)
    }
}
