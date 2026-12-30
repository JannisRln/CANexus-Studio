//! Presentation-time change highlighting of Fixed Trace rows (REQ-TRACE-069).
//!
//! The visual contract measures the highlight in presentation time, not in
//! measurement time: a row is tinted for a finite duration after the view
//! first shows a new, changed frame of its message. Rows seen for the first
//! time, pages opened by paging back and frozen views never flash.

use std::collections::HashMap;

use crate::{
    dbc_library::DbcSlot,
    j1939_transport::TransferLog,
    trace_change::row_change,
    trace_projection::{MessageIdentity, TraceRow},
};

/// Newest frame of one message as last presented.
#[derive(Clone, Copy, Debug)]
struct Mark {
    sequence: u64,
    /// Presentation time (seconds) at which a changed frame was first shown;
    /// `None` when the frame did not change or arrived while not live.
    changed_at: Option<f64>,
}

/// Bounded per-view highlight state: one entry per message identity of the
/// page, so its size follows the page, not the capture.
#[derive(Debug, Default)]
pub(crate) struct ChangeMarks {
    marks: HashMap<MessageIdentity, Mark>,
}

impl ChangeMarks {
    /// Records the newest frame of every Fixed row at presentation time
    /// `now`. Only a newer frame at the live page can start a highlight;
    /// decoding happens once per new frame, not once per drawn frame.
    pub(crate) fn observe(
        &mut self,
        slots: &[DbcSlot],
        transfers: Option<&TransferLog>,
        rows: &[TraceRow<'_>],
        live: bool,
        now: f64,
    ) {
        for row in rows {
            let sequence = row.event.id.sequence;
            match self.marks.get_mut(&MessageIdentity::from(row.event)) {
                Some(mark) if mark.sequence == sequence => {}
                Some(mark) => {
                    let newer = sequence > mark.sequence;
                    *mark = Mark {
                        sequence,
                        changed_at: (live
                            && newer
                            && row_change(slots, transfers, row).is_changed())
                        .then_some(now),
                    };
                }
                None => {
                    // First sight: the view did not see this change happen.
                    self.marks.insert(
                        MessageIdentity::from(row.event),
                        Mark {
                            sequence,
                            changed_at: None,
                        },
                    );
                }
            }
        }
        // Bound the state to the identities of this page.
        if self.marks.len() > rows.len().saturating_mul(2).max(64) {
            let keep: std::collections::HashSet<_> = rows
                .iter()
                .map(|row| MessageIdentity::from(row.event))
                .collect();
            self.marks.retain(|identity, _| keep.contains(identity));
        }
    }

    /// Whether `row` is within `duration_ms` of its change being shown.
    pub(crate) fn highlighted(&self, row: &TraceRow<'_>, now: f64, duration_ms: u16) -> bool {
        self.marks
            .get(&MessageIdentity::from(row.event))
            .filter(|mark| mark.sequence == row.event.id.sequence)
            .and_then(|mark| mark.changed_at)
            .is_some_and(|at| now - at <= f64::from(duration_ms) / 1000.0)
    }

    /// Seconds until the earliest running highlight ends, for one repaint.
    pub(crate) fn next_expiry(&self, now: f64, duration_ms: u16) -> Option<f64> {
        let duration = f64::from(duration_ms) / 1000.0;
        self.marks
            .values()
            .filter_map(|mark| mark.changed_at)
            .map(|at| at + duration - now)
            .filter(|remaining| *remaining > 0.0)
            .min_by(f64::total_cmp)
    }

    /// Forgets every mark, e.g. for a new session or a mode change.
    pub(crate) fn clear(&mut self) {
        self.marks.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_projection::{project_rows, test_event, TraceMode};
    use canexus_core::can::CanFrame;

    fn with_byte(sequence: u64, byte: u8) -> canexus_core::event::Observed<CanFrame> {
        let mut event = test_event(sequence);
        let mut data = event.value.data().to_vec();
        if data.is_empty() {
            data.push(0);
        }
        data[0] = byte;
        event.value = CanFrame::new(
            event.value.id(),
            event.value.flags(),
            u8::try_from(data.len()).unwrap(),
            &data,
        )
        .unwrap();
        event
    }

    #[test]
    fn highlights_last_for_presentation_time_after_a_live_change() {
        let mut marks = ChangeMarks::default();
        let first = [with_byte(1, 1)];
        let rows = project_rows(&first, TraceMode::Fixed);
        marks.observe(&[], None, &rows, true, 10.0);
        assert!(
            !marks.highlighted(&rows[0], 10.0, 750),
            "first sight never flashes"
        );

        // A newer, changed frame at the live page starts the highlight.
        let changed = [with_byte(1, 1), with_byte(2, 2)];
        let rows = project_rows(&changed, TraceMode::Fixed);
        marks.observe(&[], None, &rows, true, 20.0);
        assert!(marks.highlighted(&rows[0], 20.0, 750));
        assert!(marks.highlighted(&rows[0], 20.7, 750));
        assert!(!marks.highlighted(&rows[0], 20.8, 750), "finite duration");
        assert!(marks.highlighted(&rows[0], 21.4, 1500));
        let remaining = marks.next_expiry(20.5, 750).unwrap();
        assert!((remaining - 0.25).abs() < 1e-9, "{remaining}");
        // Drawing the same frame again does not restart it.
        marks.observe(&[], None, &rows, true, 30.0);
        assert!(!marks.highlighted(&rows[0], 30.0, 750));
        assert_eq!(marks.next_expiry(30.0, 750), None);

        // An unchanged repeat does not flash.
        let same = [with_byte(2, 2), with_byte(3, 2)];
        let rows = project_rows(&same, TraceMode::Fixed);
        marks.observe(&[], None, &rows, true, 40.0);
        assert!(!marks.highlighted(&rows[0], 40.0, 750));

        // Paging back (older frame) or a frame arriving while not live does
        // not flash either.
        let older = [with_byte(1, 1), with_byte(2, 2)];
        let rows = project_rows(&older, TraceMode::Fixed);
        marks.observe(&[], None, &rows, true, 50.0);
        assert!(!marks.highlighted(&rows[0], 50.0, 750));
        let later = [with_byte(3, 2), with_byte(4, 9)];
        let rows = project_rows(&later, TraceMode::Fixed);
        marks.observe(&[], None, &rows, false, 60.0);
        assert!(!marks.highlighted(&rows[0], 60.0, 750));

        marks.clear();
        assert_eq!(marks.next_expiry(0.0, 750), None);
    }
}
