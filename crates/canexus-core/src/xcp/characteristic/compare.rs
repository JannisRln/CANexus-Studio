//! Read-only comparison of a value set with the ECU (REQ-XCP-UX-009).
//!
//! [`Compare`] is a sans-I/O sequence like [`super::apply::Apply`], but it
//! only reads: every value of a curve, map or scalar set is read through the
//! calibration owner's ordinary `read` and compared with the stored physical
//! value. Nothing is written, and a value that cannot be converted to the
//! current metadata is still compared, so an offline set outside today's
//! limits shows its actual difference.

use super::{
    apply::{scalar_entries, shape_entries, Entry, PlanError},
    Shape,
};
use crate::xcp::{
    calibration::{Error as CalibrationError, Event},
    metadata::{Definitions, SymbolRef},
    CommandKind,
};

/// Per-value comparison result, in the order of [`Compare::entries`].
#[derive(Clone, Debug, PartialEq)]
pub enum Difference {
    /// Not yet read.
    Pending,
    /// The ECU holds exactly the stored physical value.
    Equal,
    /// The ECU holds a different physical value.
    Differs { ecu: f64 },
    /// The ECU's raw value has no physical value under current metadata.
    Unconvertible,
    /// The ECU rejected the read of this value; the comparison continues.
    EcuRejected { command: CommandKind, code: u8 },
    /// The owner refused the read locally; the comparison stops.
    Refused(CalibrationError),
    /// Transport or session failure during this read; the comparison stops.
    Interrupted,
    /// The comparison stopped before this value.
    NotRead,
}

/// Counts of a finished or partial comparison.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    pub equal: usize,
    pub differs: usize,
    /// Values without a comparable ECU value (unconvertible, rejected,
    /// refused, interrupted or not read).
    pub unknown: usize,
    pub pending: usize,
}

/// Sequence state of one read-only comparison.
#[derive(Clone, Debug)]
pub struct Compare {
    entries: Vec<Entry>,
    results: Vec<Difference>,
    cursor: usize,
}

impl Compare {
    /// Compares a characteristic value set (x varying fastest, as in
    /// [`super::apply::Apply::plan`]).
    pub fn plan(
        definitions: &Definitions,
        symbol: &SymbolRef,
        shape: Shape,
        values: &[f64],
    ) -> Result<Self, PlanError> {
        Ok(Self::new(shape_entries(
            definitions,
            symbol,
            shape,
            values,
        )?))
    }

    /// Compares a scalar value set in list order (see
    /// [`super::apply::Apply::scalars`] for the accepted sets).
    pub fn scalars(
        definitions: &Definitions,
        values: &[(SymbolRef, f64)],
    ) -> Result<Self, PlanError> {
        Ok(Self::new(scalar_entries(definitions, values)?))
    }

    fn new(entries: Vec<Entry>) -> Self {
        let results = vec![Difference::Pending; entries.len()];
        Self {
            entries,
            results,
            cursor: 0,
        }
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    #[must_use]
    pub fn results(&self) -> &[Difference] {
        &self.results
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.cursor >= self.entries.len()
    }

    /// The symbol to `read` now, or `None` when finished.
    #[must_use]
    pub fn next(&self) -> Option<&SymbolRef> {
        self.entries.get(self.cursor).map(|entry| &entry.symbol)
    }

    /// Feeds the owner's event for the current read. Returns `false` for an
    /// event that does not belong to it (it is ignored).
    pub fn on_event(&mut self, event: &Event<'_>) -> bool {
        let Some(entry) = self.entries.get(self.cursor) else {
            return false;
        };
        self.results[self.cursor] = match event {
            Event::Read(observation) => match observation.physical {
                Ok(ecu) if ecu == entry.physical => Difference::Equal,
                Ok(ecu) => Difference::Differs { ecu },
                Err(_) => Difference::Unconvertible,
            },
            Event::Rejected { command, code } => Difference::EcuRejected {
                command: *command,
                code: *code,
            },
            _ => return false,
        };
        self.cursor += 1;
        true
    }

    /// The owner refused the current read locally (its `Err` result).
    pub fn on_refused(&mut self, error: CalibrationError) {
        self.stop_with(Difference::Refused(error));
    }

    /// Transport, timeout or session loss during the current read.
    pub fn on_interrupted(&mut self) {
        self.stop_with(Difference::Interrupted);
    }

    /// Explicit stop: the values not yet read stay `NotRead`.
    pub fn stop(&mut self) {
        self.stop_with(Difference::NotRead);
    }

    #[must_use]
    pub fn summary(&self) -> Summary {
        let mut summary = Summary::default();
        for result in &self.results {
            match result {
                Difference::Pending => summary.pending += 1,
                Difference::Equal => summary.equal += 1,
                Difference::Differs { .. } => summary.differs += 1,
                _ => summary.unknown += 1,
            }
        }
        summary
    }

    fn stop_with(&mut self, current: Difference) {
        if self.is_finished() {
            return;
        }
        self.results[self.cursor] = current;
        for result in &mut self.results[self.cursor + 1..] {
            *result = Difference::NotRead;
        }
        self.cursor = self.entries.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xcp::{
        calibration::Observation,
        identity::Compatibility,
        metadata::{Limits, SymbolKey},
        scalar::RawValue,
    };

    fn direct(root: &str) -> SymbolRef {
        SymbolRef::Direct {
            selector: SymbolKey {
                root: root.into(),
                unit: None,
                scope: None,
                steps: vec![],
            },
        }
    }

    fn read(physical: Result<f64, CalibrationError>) -> Event<'static> {
        Event::Read(Observation {
            raw: RawValue::Unsigned(0),
            physical,
            compatibility: Compatibility::Match,
        })
    }

    fn scalars(count: usize) -> Compare {
        let definitions = Definitions::load(&[], Limits::default()).unwrap();
        let values: Vec<_> = (0..count)
            .map(|index| (direct(&format!("v{index}")), index as f64))
            .collect();
        Compare::scalars(&definitions, &values).unwrap()
    }

    #[test]
    fn values_are_read_in_order_and_classified() {
        let mut compare = scalars(4);
        assert_eq!(compare.next(), Some(&direct("v0")));
        assert!(!compare.on_event(&Event::Written));
        assert!(compare.on_event(&read(Ok(0.0))));
        assert!(compare.on_event(&read(Ok(1.5))));
        // A rejected read does not end a read-only comparison.
        assert!(compare.on_event(&Event::Rejected {
            command: CommandKind::ShortUpload,
            code: 0x24,
        }));
        assert!(compare.on_event(&read(Err(CalibrationError::PhysicalLimit))));
        assert!(compare.is_finished());
        assert_eq!(compare.next(), None);
        assert!(!compare.on_event(&read(Ok(0.0))));
        assert_eq!(
            compare.results(),
            &[
                Difference::Equal,
                Difference::Differs { ecu: 1.5 },
                Difference::EcuRejected {
                    command: CommandKind::ShortUpload,
                    code: 0x24
                },
                Difference::Unconvertible,
            ]
        );
        assert_eq!(
            compare.summary(),
            Summary {
                equal: 1,
                differs: 1,
                unknown: 2,
                pending: 0
            }
        );
    }

    #[test]
    fn refusal_interruption_and_stop_end_the_comparison() {
        let mut compare = scalars(3);
        compare.on_event(&read(Ok(0.0)));
        compare.on_refused(CalibrationError::NotArmed);
        assert_eq!(
            compare.results(),
            &[
                Difference::Equal,
                Difference::Refused(CalibrationError::NotArmed),
                Difference::NotRead
            ]
        );
        assert!(compare.is_finished());

        let mut compare = scalars(2);
        compare.on_interrupted();
        assert_eq!(
            compare.results(),
            &[Difference::Interrupted, Difference::NotRead]
        );

        let mut compare = scalars(2);
        assert_eq!(compare.summary().pending, 2);
        compare.stop();
        compare.stop();
        assert_eq!(
            compare.results(),
            &[Difference::NotRead, Difference::NotRead]
        );
    }
}
