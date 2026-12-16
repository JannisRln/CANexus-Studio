//! Explicit application of a complete curve or map value set (REQ-XCP-UX-009).
//!
//! [`Apply`] is a sans-I/O sequence: it never sends anything itself. The
//! caller turns each [`Request`] into the calibration owner's ordinary
//! single-value operations (prepare, commit, read), so authorization,
//! identity, write maps and per-value conversion and limits stay where they
//! are enforced today. Every value is validated before the first write, and
//! a set containing any invalid value is not written at all. A
//! value is reported as verified only after an exact readback. The sequence
//! stops at the first failure: there is no retry, no rollback and no
//! implicit re-apply, and the values not reached are reported as such.

use super::Shape;
use crate::xcp::{
    calibration::{Error as CalibrationError, Event},
    metadata::{ConversionError, Definitions, SymbolRef},
    CommandKind,
};

/// One value of the characteristic at breakpoint `(x, y)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub x: u64,
    pub y: u64,
    /// Direct element selector of this value.
    pub symbol: SymbolRef,
    /// Requested physical value.
    pub physical: f64,
}

/// Static reason a value is not written at all.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Rejection {
    NonFinite,
    /// Outside the characteristic's physical limits or not convertible.
    Conversion(ConversionError),
    /// The element's governing metadata is ambiguous.
    AmbiguousMetadata,
}

/// Per-value result, in the order of [`Apply::entries`].
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Not yet reached.
    Pending,
    /// Failed validation before any write; never sent.
    Rejected(Rejection),
    /// Written and read back with exactly the requested physical value.
    Verified,
    /// Written, but the readback differs or could not be converted.
    Mismatch { readback: Option<f64> },
    /// The owner refused the request locally; nothing was sent for it.
    Refused(CalibrationError),
    /// The ECU rejected a command of this value.
    EcuRejected { command: CommandKind, code: u8 },
    /// The transport or session failed while this value was in progress;
    /// whether the ECU applied it is unknown.
    Interrupted,
    /// The sequence stopped before this value.
    NotAttempted,
}

/// Next operation for the calibration owner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Request<'a> {
    /// `prepare_physical_write(symbol, physical)`.
    Prepare {
        symbol: &'a SymbolRef,
        physical: f64,
    },
    /// `commit_write()` for the prepared value.
    Commit,
    /// `read(symbol)` to verify the written value.
    Read(&'a SymbolRef),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    Prepare,
    Commit,
    Read,
}

/// Why a value set cannot be planned at all.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    /// The number of values differs from the shape's cell count.
    WrongLength { expected: u64, actual: usize },
    /// An element selector could not be built (e.g. a missing alias).
    InvalidSymbol,
}

/// Sequence state of one explicit apply.
#[derive(Clone, Debug)]
pub struct Apply {
    entries: Vec<Entry>,
    outcomes: Vec<Outcome>,
    cursor: usize,
    stage: Stage,
    finished: bool,
}

impl Apply {
    /// Validates every value of `values` against the characteristic `symbol`
    /// of `shape`. Values are ordered with x varying fastest:
    /// `values[y * shape.x + x]` (a curve has `y = 0`). If any value is
    /// invalid the plan is finished immediately: the invalid values are
    /// `Rejected`, all others `NotAttempted`, and nothing is sent.
    pub fn plan(
        definitions: &Definitions,
        symbol: &SymbolRef,
        shape: Shape,
        values: &[f64],
    ) -> Result<Self, PlanError> {
        if values.len() as u64 != shape.cells() {
            return Err(PlanError::WrongLength {
                expected: shape.cells(),
                actual: values.len(),
            });
        }
        let rows = shape.y.unwrap_or(1);
        let mut entries = Vec::with_capacity(values.len());
        let mut outcomes = Vec::with_capacity(values.len());
        for y in 0..rows {
            for x in 0..shape.x {
                let physical = values[(y * shape.x + x) as usize];
                let ordinals = shape.ordinals(x, y).ok_or(PlanError::InvalidSymbol)?;
                let element = definitions
                    .element(symbol, ordinals)
                    .ok_or(PlanError::InvalidSymbol)?;
                let outcome = match validate(definitions, &element, physical) {
                    Ok(()) => Outcome::Pending,
                    Err(rejection) => Outcome::Rejected(rejection),
                };
                entries.push(Entry {
                    x,
                    y,
                    symbol: element,
                    physical,
                });
                outcomes.push(outcome);
            }
        }
        let mut apply = Self {
            entries,
            outcomes,
            cursor: 0,
            stage: Stage::Prepare,
            finished: false,
        };
        if apply.all_valid() {
            apply.skip_rejected();
        } else {
            // A partially applied characteristic is inconsistent: nothing is
            // written unless every value is valid.
            apply.stop_after_current();
            if matches!(apply.outcomes[0], Outcome::Pending) {
                apply.outcomes[0] = Outcome::NotAttempted;
            }
        }
        Ok(apply)
    }

    /// True when no value was rejected by validation.
    #[must_use]
    pub fn all_valid(&self) -> bool {
        !self
            .outcomes
            .iter()
            .any(|outcome| matches!(outcome, Outcome::Rejected(_)))
    }

    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    #[must_use]
    pub fn outcomes(&self) -> &[Outcome] {
        &self.outcomes
    }

    /// True once every value has a final outcome.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// The operation to submit now, or `None` when finished.
    #[must_use]
    pub fn next(&self) -> Option<Request<'_>> {
        if self.finished {
            return None;
        }
        let entry = &self.entries[self.cursor];
        Some(match self.stage {
            Stage::Prepare => Request::Prepare {
                symbol: &entry.symbol,
                physical: entry.physical,
            },
            Stage::Commit => Request::Commit,
            Stage::Read => Request::Read(&entry.symbol),
        })
    }

    /// Feeds the owner's event for the current request. Returns `false` for
    /// an event that does not belong to it (it is ignored).
    pub fn on_event(&mut self, event: &Event<'_>) -> bool {
        if self.finished {
            return false;
        }
        match (self.stage, event) {
            (Stage::Prepare, Event::WritePrepared) => self.stage = Stage::Commit,
            (Stage::Commit, Event::Written) => self.stage = Stage::Read,
            (Stage::Read, Event::Read(observation)) => {
                let expected = self.entries[self.cursor].physical;
                self.outcomes[self.cursor] = match observation.physical {
                    Ok(value) if value == expected => Outcome::Verified,
                    Ok(value) => Outcome::Mismatch {
                        readback: Some(value),
                    },
                    Err(_) => Outcome::Mismatch { readback: None },
                };
                if matches!(self.outcomes[self.cursor], Outcome::Verified) {
                    self.advance();
                } else {
                    self.stop_after_current();
                }
            }
            (_, Event::Rejected { command, code }) => {
                self.outcomes[self.cursor] = Outcome::EcuRejected {
                    command: *command,
                    code: *code,
                };
                self.stop_after_current();
            }
            _ => return false,
        }
        true
    }

    /// The owner refused the current request locally (its `Err` result).
    /// A refused prepare sent nothing; a refused commit discarded the
    /// prepared value. The sequence stops.
    pub fn on_refused(&mut self, error: CalibrationError) {
        if self.finished {
            return;
        }
        self.outcomes[self.cursor] = if self.stage == Stage::Read {
            // The value was written; only its verification is missing.
            Outcome::Mismatch { readback: None }
        } else {
            Outcome::Refused(error)
        };
        self.stop_after_current();
    }

    /// Transport, timeout or session loss during the current value.
    pub fn on_interrupted(&mut self) {
        if self.finished {
            return;
        }
        self.outcomes[self.cursor] = Outcome::Interrupted;
        self.stop_after_current();
    }

    /// Explicit user stop: values not yet started are not attempted. A
    /// value whose write was already committed keeps `Interrupted` because
    /// its verification is missing.
    pub fn stop(&mut self) {
        if self.finished {
            return;
        }
        if self.stage != Stage::Prepare {
            self.outcomes[self.cursor] = Outcome::Interrupted;
        } else {
            self.outcomes[self.cursor] = Outcome::NotAttempted;
        }
        self.stop_after_current();
    }

    fn advance(&mut self) {
        self.cursor += 1;
        self.stage = Stage::Prepare;
        self.skip_rejected();
    }

    fn skip_rejected(&mut self) {
        while self
            .outcomes
            .get(self.cursor)
            .is_some_and(|outcome| matches!(outcome, Outcome::Rejected(_)))
        {
            self.cursor += 1;
        }
        if self.cursor >= self.entries.len() {
            self.finished = true;
        }
    }

    fn stop_after_current(&mut self) {
        for outcome in &mut self.outcomes[self.cursor + 1..] {
            if matches!(outcome, Outcome::Pending) {
                *outcome = Outcome::NotAttempted;
            }
        }
        self.finished = true;
    }
}

fn validate(
    definitions: &Definitions,
    element: &SymbolRef,
    physical: f64,
) -> Result<(), Rejection> {
    if !physical.is_finite() {
        return Err(Rejection::NonFinite);
    }
    let semantic = definitions
        .effective_metadata(element)
        .map_err(|_| Rejection::AmbiguousMetadata)?;
    if let Some(semantic) = semantic {
        semantic
            .metadata
            .raw(physical)
            .map_err(Rejection::Conversion)?;
    }
    Ok(())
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

    fn curve(values: &[f64]) -> Apply {
        let definitions = Definitions::load(&[], Limits::default()).unwrap();
        let symbol = SymbolRef::Direct {
            selector: SymbolKey {
                root: "curve".into(),
                unit: None,
                scope: Some(vec![]),
                steps: vec![],
            },
        };
        let shape = Shape {
            x: values.len() as u64,
            y: None,
            order: None,
        };
        Apply::plan(&definitions, &symbol, shape, values).unwrap()
    }

    fn read(physical: f64) -> Event<'static> {
        Event::Read(Observation {
            raw: RawValue::Unsigned(0),
            physical: Ok(physical),
            compatibility: Compatibility::Match,
        })
    }

    #[test]
    fn requests_follow_prepare_commit_read_per_value() {
        let mut apply = curve(&[1.0, 2.0]);
        assert!(matches!(
            apply.next(),
            Some(Request::Prepare { physical, .. }) if physical == 1.0
        ));
        // An event for another stage is ignored.
        assert!(!apply.on_event(&Event::Written));
        assert!(apply.on_event(&Event::WritePrepared));
        assert_eq!(apply.next(), Some(Request::Commit));
        assert!(apply.on_event(&Event::Written));
        assert!(matches!(apply.next(), Some(Request::Read(_))));
        assert!(apply.on_event(&read(1.0)));
        assert!(matches!(
            apply.next(),
            Some(Request::Prepare { physical, .. }) if physical == 2.0
        ));
        assert_eq!(apply.entries()[1].x, 1);
    }

    #[test]
    fn readback_mismatch_stops_the_sequence() {
        let mut apply = curve(&[1.0, 2.0, 3.0]);
        apply.on_event(&Event::WritePrepared);
        apply.on_event(&Event::Written);
        apply.on_event(&read(1.5));
        assert!(apply.is_finished());
        assert_eq!(apply.next(), None);
        assert_eq!(
            apply.outcomes(),
            &[
                Outcome::Mismatch {
                    readback: Some(1.5)
                },
                Outcome::NotAttempted,
                Outcome::NotAttempted,
            ]
        );
        assert!(!apply.on_event(&Event::WritePrepared));
    }

    #[test]
    fn local_refusal_and_interruption_are_reported_per_stage() {
        let mut apply = curve(&[1.0, 2.0]);
        apply.on_refused(CalibrationError::NotArmed);
        assert_eq!(
            apply.outcomes(),
            &[
                Outcome::Refused(CalibrationError::NotArmed),
                Outcome::NotAttempted
            ]
        );

        // A refused read after a committed write leaves the value unverified.
        let mut apply = curve(&[1.0, 2.0]);
        apply.on_event(&Event::WritePrepared);
        apply.on_event(&Event::Written);
        apply.on_refused(CalibrationError::NotArmed);
        assert_eq!(apply.outcomes()[0], Outcome::Mismatch { readback: None });

        let mut apply = curve(&[1.0, 2.0]);
        apply.on_event(&Event::WritePrepared);
        apply.on_interrupted();
        assert_eq!(
            apply.outcomes(),
            &[Outcome::Interrupted, Outcome::NotAttempted]
        );

        // Stopping after a commit cannot claim the value was not written.
        let mut apply = curve(&[1.0, 2.0]);
        apply.on_event(&Event::WritePrepared);
        apply.on_event(&Event::Written);
        apply.stop();
        assert_eq!(
            apply.outcomes(),
            &[Outcome::Interrupted, Outcome::NotAttempted]
        );
    }

    #[test]
    fn ecu_rejection_is_final_for_the_value() {
        let mut apply = curve(&[1.0, 2.0]);
        apply.on_event(&Event::Rejected {
            command: CommandKind::Download,
            code: 0x24,
        });
        assert_eq!(
            apply.outcomes(),
            &[
                Outcome::EcuRejected {
                    command: CommandKind::Download,
                    code: 0x24
                },
                Outcome::NotAttempted
            ]
        );
    }
}
