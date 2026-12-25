//! Undo and redo of new calibration values that are only entered, not
//! written (REQ-CAL-006).
//!
//! Undoing never sends anything. After a verified write the step back is the
//! value the ECU had before, offered as a new value again.

use std::collections::VecDeque;

/// Most steps kept.
const MAX_STEPS: usize = 200;

/// The new value of one parameter before and after a step; `None` is no new
/// value.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Change<K, V> {
    pub(super) key: K,
    pub(super) before: Option<V>,
    pub(super) after: Option<V>,
}

/// Which changes belong to one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// A complete command.
    Command,
    /// One key press in a text field; joins the edit it belongs to.
    Typing,
    /// Part of a write; joins the other values of the same write.
    Written(u64),
}

#[derive(Clone, Debug)]
struct Step<K, V> {
    kind: Kind,
    changes: Vec<Change<K, V>>,
}

#[derive(Clone, Debug)]
pub(super) struct History<K, V> {
    steps: VecDeque<Step<K, V>>,
    /// Steps before this position can be undone, the others redone.
    at: usize,
}

impl<K, V> Default for History<K, V> {
    fn default() -> Self {
        Self {
            steps: VecDeque::new(),
            at: 0,
        }
    }
}

impl<K: Clone + PartialEq, V: Clone + PartialEq> History<K, V> {
    /// Adds a step that has just been carried out. Undone steps after it are
    /// forgotten.
    pub(super) fn record(&mut self, kind: Kind, mut changes: Vec<Change<K, V>>) {
        changes.retain(|change| change.before != change.after);
        if changes.is_empty() {
            return;
        }
        self.steps.truncate(self.at);
        if let Some(last) = self.steps.back_mut().filter(|last| last.kind == kind) {
            match (kind, &mut last.changes[..], &changes[..]) {
                (Kind::Typing, [last_change], [change]) if last_change.key == change.key => {
                    last_change.after.clone_from(&change.after);
                    if last_change.before == last_change.after {
                        self.steps.pop_back();
                        self.at = self.steps.len();
                    }
                    return;
                }
                (Kind::Written(_), ..) => {
                    last.changes.extend(changes);
                    return;
                }
                _ => {}
            }
        }
        if self.steps.len() == MAX_STEPS {
            self.steps.pop_front();
        }
        self.steps.push_back(Step { kind, changes });
        self.at = self.steps.len();
    }

    /// Ends the current typing: the next key press starts a new step.
    pub(super) fn seal(&mut self) {
        if let Some(last) = self.steps.back_mut() {
            if last.kind == Kind::Typing {
                last.kind = Kind::Command;
            }
        }
    }

    /// Values to set for one step back, in the order to set them.
    pub(super) fn undo(&mut self) -> Vec<(K, Option<V>)> {
        self.seal();
        let Some(at) = self.at.checked_sub(1) else {
            return Vec::new();
        };
        self.at = at;
        self.steps[at]
            .changes
            .iter()
            .rev()
            .map(|change| (change.key.clone(), change.before.clone()))
            .collect()
    }

    /// Values to set for one step forward.
    pub(super) fn redo(&mut self) -> Vec<(K, Option<V>)> {
        let Some(step) = self.steps.get(self.at) else {
            return Vec::new();
        };
        self.at += 1;
        step.changes
            .iter()
            .map(|change| (change.key.clone(), change.after.clone()))
            .collect()
    }

    /// The changes one step back or forward would revert or repeat.
    pub(super) fn next(&self, redo: bool) -> Option<&[Change<K, V>]> {
        let at = if redo {
            self.at
        } else {
            self.at.checked_sub(1)?
        };
        self.steps.get(at).map(|step| &step.changes[..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(key: u8, before: Option<u8>, after: Option<u8>) -> Change<u8, u8> {
        Change { key, before, after }
    }

    #[test]
    fn steps_go_back_and_forward_until_something_new_is_entered() {
        let mut history = History::default();
        assert!(history.undo().is_empty());
        history.record(Kind::Command, vec![change(1, None, Some(5))]);
        history.record(
            Kind::Command,
            vec![change(1, Some(5), Some(6)), change(2, None, Some(7))],
        );
        assert_eq!(history.undo(), [(2, None), (1, Some(5))]);
        assert_eq!(history.undo(), [(1, None)]);
        assert!(history.next(false).is_none());
        assert_eq!(history.redo(), [(1, Some(5))]);
        assert_eq!(history.next(true).map(<[_]>::len), Some(2));
        history.record(Kind::Command, vec![change(3, None, Some(1))]);
        assert!(history.redo().is_empty());
        history.record(Kind::Command, vec![change(3, Some(1), Some(1))]);
        assert_eq!(history.undo(), [(3, None)], "no step without a change");
    }

    #[test]
    fn typing_is_one_step_per_field_and_visit() {
        let mut history = History::default();
        history.record(Kind::Typing, vec![change(1, None, Some(1))]);
        history.record(Kind::Typing, vec![change(1, Some(1), Some(12))]);
        history.record(Kind::Typing, vec![change(2, None, Some(3))]);
        history.seal();
        history.record(Kind::Typing, vec![change(2, Some(3), Some(4))]);
        assert_eq!(history.undo(), [(2, Some(3))]);
        assert_eq!(history.undo(), [(2, None)]);
        assert_eq!(history.undo(), [(1, None)]);
        // Typing and deleting the same text leaves nothing to undo.
        history.record(Kind::Typing, vec![change(1, None, Some(1))]);
        history.record(Kind::Typing, vec![change(1, Some(1), None)]);
        assert!(history.next(false).is_none());
    }

    #[test]
    fn values_of_one_write_are_one_step() {
        let mut history = History::default();
        history.record(Kind::Written(1), vec![change(1, Some(10), None)]);
        history.record(Kind::Written(1), vec![change(2, Some(20), None)]);
        history.record(Kind::Written(2), vec![change(1, Some(11), None)]);
        assert_eq!(history.undo(), [(1, Some(11))]);
        assert_eq!(history.undo(), [(2, Some(20)), (1, Some(10))]);
    }

    #[test]
    fn old_steps_are_dropped() {
        let mut history = History::default();
        for step in 0..MAX_STEPS + 5 {
            history.record(Kind::Written(step as u64), vec![change(1, Some(1), None)]);
        }
        let mut undone = 0;
        while !history.undo().is_empty() {
            undone += 1;
        }
        assert_eq!(undone, MAX_STEPS);
    }
}
