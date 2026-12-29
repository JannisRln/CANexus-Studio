//! Transient state owned by one inspector widget, not a Trace or decoder.
//!
//! The workspace owns instance identity and drops this state on removal or
//! project replacement. Pins resolve against existing bounded Trace snapshots.

use canexus_core::{
    can::CanFrame,
    event::{Observed, RawEventId},
};

use crate::{capture::Snapshot, Panel};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FramePin {
    source: Panel,
    epoch: u64,
    id: RawEventId,
}

impl FramePin {
    /// Captures the exact observation identity, never an aggregate row key.
    pub(crate) fn new(source: Panel, snapshot: &Snapshot, frame: &Observed<CanFrame>) -> Self {
        Self {
            source,
            epoch: snapshot.epoch,
            id: frame.id,
        }
    }

    /// Refuses a different source, epoch or observation; never substitutes a
    /// newer frame with the same CAN identifier.
    pub(crate) fn resolve<'a>(
        &self,
        source: Panel,
        snapshot: &'a Snapshot,
    ) -> Option<&'a Observed<CanFrame>> {
        if self.source != source || self.epoch != snapshot.epoch {
            return None;
        }
        snapshot.rows.iter().find(|frame| frame.id == self.id)
    }
}

/// A local source overrides the page's opt-in last-selected Trace link.
#[derive(Default)]
pub(crate) struct InspectorState {
    pub(crate) local_source: Option<Panel>,
    pub(crate) pin: Option<FramePin>,
    /// A Frame Difference shows unchanged bytes and signals too.
    pub(crate) show_unchanged: bool,
}

impl InspectorState {
    /// Resolves the preferred source without changing any Trace selection.
    pub(crate) fn source(&self, followed: Panel) -> Panel {
        self.pin
            .map(|pin| pin.source)
            .or(self.local_source)
            .unwrap_or(followed)
    }

    /// An explicit source change releases a pin; it never edits source state.
    pub(crate) fn select_source(&mut self, source: Option<Panel>) {
        if self.local_source != source {
            self.local_source = source;
            self.pin = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, EventDirection},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn observation(sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                1,
                &[0x42],
            )
            .unwrap(),
        }
    }

    #[test]
    fn pin_is_exact_and_fenced_by_source_and_epoch() {
        let first = observation(1);
        let later = observation(2);
        let mut snapshot = Snapshot {
            rows: vec![first, later].into(),
            epoch: 5,
            ..Snapshot::default()
        };
        let pin = FramePin::new(Panel::Trace, &snapshot, &first);
        assert_eq!(pin.resolve(Panel::Trace, &snapshot), Some(&first));
        assert!(pin.resolve(Panel::ComparisonTrace, &snapshot).is_none());
        snapshot.rows = vec![later].into();
        assert!(pin.resolve(Panel::Trace, &snapshot).is_none());
        snapshot.rows = vec![first].into();
        snapshot.epoch += 1;
        assert!(pin.resolve(Panel::Trace, &snapshot).is_none());
    }

    #[test]
    fn independent_inspectors_can_follow_or_pin_without_changing_each_other() {
        let frame = observation(1);
        let snapshot = Snapshot {
            rows: vec![frame].into(),
            ..Snapshot::default()
        };
        let mut first = InspectorState::default();
        let mut second = InspectorState::default();
        first.pin = Some(FramePin::new(Panel::Trace, &snapshot, &frame));
        second.select_source(Some(Panel::ComparisonTrace));
        assert_eq!(first.source(Panel::ComparisonTrace), Panel::Trace);
        assert_eq!(second.source(Panel::Trace), Panel::ComparisonTrace);
        second.select_source(None);
        assert_eq!(
            second.source(Panel::ComparisonTrace),
            Panel::ComparisonTrace
        );
        assert!(first.pin.is_some());
        first.select_source(Some(Panel::ComparisonTrace));
        assert!(first.pin.is_none());
        assert_eq!(second.source(Panel::Trace), Panel::Trace);
    }
}
