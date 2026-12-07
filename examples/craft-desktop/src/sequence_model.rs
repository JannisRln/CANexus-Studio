//! Toolkit-independent editor model of TX sequences (DEV-012, REQ-TX-001/004).
//!
//! A [`SequenceDraft`] holds what the user typed. [`SequenceDraft::build`]
//! turns it into a core [`SequenceDefinition`]: Send steps resolve a Send row
//! (or an inline frame) to a [`CanFrame`] at the moment of the call, so a
//! running sequence is a snapshot and later edits do not affect it. Errors are
//! reported per step and as one definition-level message produced by
//! [`SequenceDefinition::new`]; nothing here panics on any input. Step numbers
//! in the UI are one-based, the core uses zero-based indices.

use std::time::Duration;

use canexus_core::{
    event::ChannelId,
    transmit::sequence::{
        SequenceDefinition, SequenceError, SequenceLimits, SequenceStep, SequenceTimeout,
    },
};

use crate::{
    send_engine::{RowId, MAX_DESKTOP_CHANNELS},
    send_model::SendRow,
    sequence_host::SeqId,
    trigger_model::{DirectionFilter, LeafDraft, LeafKind},
};

/// Sequences kept in the editor.
pub const MAX_SEQUENCES: usize = 16;
/// Steps per sequence (the core allows more; the form keeps the list short).
pub const MAX_STEPS: usize = 64;
/// Longest wait or timeout.
pub const MAX_DURATION_MS: u64 = 3_600_000;

/// A frame leaf for waiting: looped-back Tx frames (including the sequence's
/// own sends) must not satisfy it, so the editor defaults the direction to Rx.
#[must_use]
pub fn wait_leaf(kind: LeafKind) -> LeafDraft {
    let mut leaf = LeafDraft::new(kind);
    if let LeafDraft::Frame(frame) = &mut leaf {
        frame.direction = DirectionFilter::Rx;
    }
    leaf
}

/// Where a Send step takes its frame from.
#[derive(Clone, Debug, PartialEq)]
pub enum FrameSource {
    /// The frame of a Send panel row, resolved when the sequence starts.
    Row(Option<RowId>),
    /// A frame defined inside the step. The row's schedule fields are unused.
    Inline(Box<SendRow>),
}

/// Reaction to a WaitFor timeout, as edited.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimeoutDraft {
    /// Fail the sequence.
    Fail,
    /// Continue with the next step.
    Continue,
    /// Jump back, at most `retries` times, then fail.
    Goto {
        /// Zero-based target step.
        target: usize,
        /// Maximum number of jumps.
        retries: u32,
    },
}

/// Kinds of steps the editor can add.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StepKind {
    /// Transmit a frame.
    Send,
    /// Pause.
    Wait,
    /// Wait for a condition.
    WaitFor,
    /// Loop.
    Goto,
    /// End successfully.
    Stop,
}

impl StepKind {
    /// All kinds, in menu order.
    pub const ALL: [Self; 5] = [
        Self::Send,
        Self::Wait,
        Self::WaitFor,
        Self::Goto,
        Self::Stop,
    ];

    /// Menu label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Send => "Send",
            Self::Wait => "Wait",
            Self::WaitFor => "Wait for",
            Self::Goto => "Goto",
            Self::Stop => "Stop",
        }
    }
}

/// One editable step.
#[derive(Clone, Debug, PartialEq)]
pub enum StepDraft {
    /// Send a frame.
    Send(FrameSource),
    /// Wait a fixed time.
    Wait {
        /// Milliseconds, `1..=MAX_DURATION_MS`.
        ms: u64,
    },
    /// Wait for a frame or signal condition.
    WaitFor {
        /// Condition; only frame and signal leaves are offered.
        leaf: LeafDraft,
        /// Timeout in milliseconds, `1..=MAX_DURATION_MS`.
        timeout_ms: u64,
        /// Reaction to the timeout.
        on_timeout: TimeoutDraft,
    },
    /// Jump back `count` times, then fall through.
    Goto {
        /// Zero-based target step.
        target: usize,
        /// Number of jumps.
        count: u32,
    },
    /// End the sequence successfully.
    Stop,
}

impl StepDraft {
    /// A step of `kind` with harmless defaults.
    #[must_use]
    pub fn new(kind: StepKind) -> Self {
        match kind {
            StepKind::Send => Self::Send(FrameSource::Row(None)),
            StepKind::Wait => Self::Wait { ms: 100 },
            StepKind::WaitFor => Self::WaitFor {
                leaf: wait_leaf(LeafKind::Frame),
                timeout_ms: 1_000,
                on_timeout: TimeoutDraft::Fail,
            },
            StepKind::Goto => Self::Goto {
                target: 0,
                count: 1,
            },
            StepKind::Stop => Self::Stop,
        }
    }

    /// Applies `map` to every step index this step refers to.
    fn remap(&mut self, map: &impl Fn(usize) -> usize) {
        match self {
            Self::Goto { target, .. }
            | Self::WaitFor {
                on_timeout: TimeoutDraft::Goto { target, .. },
                ..
            } => *target = map(*target),
            _ => {}
        }
    }
}

/// Validation result of a draft: per-step errors and the definition error.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Validation {
    /// One entry per step; `Some` holds the first error of that step.
    pub step_errors: Vec<Option<String>>,
    /// Error of the whole definition (empty list, loop without wait, ...).
    pub definition: Option<String>,
}

impl Validation {
    /// Whether the draft can be started.
    #[cfg(test)]
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.definition.is_none() && self.step_errors.iter().all(Option::is_none)
    }

    /// The first error in reading order, for a tooltip.
    #[must_use]
    pub fn first(&self) -> Option<String> {
        self.step_errors
            .iter()
            .enumerate()
            .find_map(|(index, error)| error.as_ref().map(|e| format!("Step {}: {e}", index + 1)))
            .or_else(|| self.definition.clone())
    }
}

/// One editable sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct SequenceDraft {
    /// Identity used in engine commands.
    pub id: SeqId,
    /// Display name.
    pub name: String,
    /// Ordered steps, at most [`MAX_STEPS`].
    pub steps: Vec<StepDraft>,
}

impl SequenceDraft {
    /// A new sequence with a single Wait step.
    #[must_use]
    pub fn new(id: SeqId) -> Self {
        Self {
            id,
            name: format!("Sequence {id}"),
            steps: vec![StepDraft::new(StepKind::Wait)],
        }
    }

    /// Appends a step; `false` at the bound.
    pub fn add_step(&mut self, kind: StepKind) -> bool {
        if self.steps.len() >= MAX_STEPS {
            return false;
        }
        self.steps.push(StepDraft::new(kind));
        true
    }

    /// Removes a step and re-points jump targets; `false` for a bad index.
    pub fn remove_step(&mut self, index: usize) -> bool {
        if index >= self.steps.len() {
            return false;
        }
        self.steps.remove(index);
        // Jumps past the removed step follow their step; jumps onto it now
        // point at its successor (and are flagged if that no longer exists).
        let map = |target: usize| if target > index { target - 1 } else { target };
        for step in &mut self.steps {
            step.remap(&map);
        }
        true
    }

    /// Moves a step one place earlier, re-pointing jump targets.
    pub fn move_up(&mut self, index: usize) -> bool {
        if index == 0 || index >= self.steps.len() {
            return false;
        }
        self.swap_adjacent(index - 1);
        true
    }

    /// Moves a step one place later, re-pointing jump targets.
    pub fn move_down(&mut self, index: usize) -> bool {
        if index + 1 >= self.steps.len() {
            return false;
        }
        self.swap_adjacent(index);
        true
    }

    /// Swaps steps `low` and `low + 1`; jump targets follow their steps.
    fn swap_adjacent(&mut self, low: usize) {
        self.steps.swap(low, low + 1);
        let map = |target: usize| {
            if target == low {
                low + 1
            } else if target == low + 1 {
                low
            } else {
                target
            }
        };
        for step in &mut self.steps {
            step.remap(&map);
        }
    }

    /// Validates every step and, if they are fine, the whole definition.
    #[must_use]
    pub fn validate(&self, rows: &[SendRow]) -> Validation {
        match self.convert(rows) {
            Ok(_) => Validation {
                step_errors: vec![None; self.steps.len()],
                definition: None,
            },
            Err(validation) => validation,
        }
    }

    /// Builds the core definition, or the validation errors.
    pub fn build(&self, rows: &[SendRow]) -> Result<SequenceDefinition, Validation> {
        self.convert(rows)
    }

    fn convert(&self, rows: &[SendRow]) -> Result<SequenceDefinition, Validation> {
        let limits = SequenceLimits::default();
        let mut steps = Vec::with_capacity(self.steps.len());
        let mut errors = vec![None; self.steps.len()];
        for (index, draft) in self.steps.iter().enumerate() {
            match step_of(draft, rows, self.steps.len(), &limits) {
                Ok(step) => steps.push(step),
                Err(error) => errors[index] = Some(error),
            }
        }
        if self.steps.len() > MAX_STEPS {
            return Err(Validation {
                step_errors: errors,
                definition: Some(format!("At most {MAX_STEPS} steps")),
            });
        }
        if errors.iter().any(Option::is_some) {
            return Err(Validation {
                step_errors: errors,
                definition: None,
            });
        }
        SequenceDefinition::new(steps, &limits).map_err(|error| {
            let (step, message) = describe(&error);
            let mut validation = Validation {
                step_errors: errors,
                definition: None,
            };
            match step.filter(|step| *step < validation.step_errors.len()) {
                Some(step) => validation.step_errors[step] = Some(message),
                None => validation.definition = Some(message),
            }
            validation
        })
    }
}

fn duration_ms(ms: u64, what: &str) -> Result<Duration, String> {
    if (1..=MAX_DURATION_MS).contains(&ms) {
        Ok(Duration::from_millis(ms))
    } else {
        Err(format!("{what} must be 1 to {MAX_DURATION_MS} ms"))
    }
}

fn count_in_range(value: u32, what: &str, limits: &SequenceLimits) -> Result<u32, String> {
    if (1..=limits.max_iterations).contains(&value) {
        Ok(value)
    } else {
        Err(format!("{what} must be 1 to {}", limits.max_iterations))
    }
}

fn target_in_range(target: usize, len: usize) -> Result<usize, String> {
    if target < len {
        Ok(target)
    } else {
        Err(format!(
            "Target step {} does not exist (steps 1 to {len})",
            target.saturating_add(1)
        ))
    }
}

fn step_of(
    draft: &StepDraft,
    rows: &[SendRow],
    len: usize,
    limits: &SequenceLimits,
) -> Result<SequenceStep, String> {
    match draft {
        StepDraft::Send(source) => {
            let row = match source {
                FrameSource::Row(None) => return Err("Choose a Send row".to_owned()),
                FrameSource::Row(Some(id)) => rows
                    .iter()
                    .find(|row| row.id == *id)
                    .ok_or("The chosen Send row no longer exists")?,
                FrameSource::Inline(row) => row,
            };
            if row.channel >= MAX_DESKTOP_CHANNELS {
                return Err(format!("CAN {} is not a desktop channel", row.channel + 1));
            }
            Ok(SequenceStep::Send {
                channel: ChannelId::new(row.channel),
                frame: row.build_frame()?,
            })
        }
        StepDraft::Wait { ms } => Ok(SequenceStep::Wait(duration_ms(*ms, "Wait")?)),
        StepDraft::WaitFor {
            leaf,
            timeout_ms,
            on_timeout,
        } => {
            if !matches!(leaf.kind(), LeafKind::Frame | LeafKind::Signal) {
                return Err("Only frame and signal conditions can be waited for".to_owned());
            }
            let on_timeout = match *on_timeout {
                TimeoutDraft::Fail => SequenceTimeout::Fail,
                TimeoutDraft::Continue => SequenceTimeout::Continue,
                TimeoutDraft::Goto { target, retries } => SequenceTimeout::Goto {
                    target: target_in_range(target, len)?,
                    max_retries: count_in_range(retries, "Retries", limits)?,
                },
            };
            // A frame condition without a direction would also match the
            // looped-back Tx frames; waiting is for received frames unless
            // the user explicitly picked Tx.
            let mut leaf = leaf.clone();
            if let LeafDraft::Frame(frame) = &mut leaf {
                if frame.direction == DirectionFilter::Any {
                    frame.direction = DirectionFilter::Rx;
                }
            }
            Ok(SequenceStep::WaitFor {
                condition: leaf.condition()?,
                timeout: duration_ms(*timeout_ms, "Timeout")?,
                on_timeout,
            })
        }
        StepDraft::Goto { target, count } => Ok(SequenceStep::Goto {
            target: target_in_range(*target, len)?,
            max_iterations: count_in_range(*count, "Count", limits)?,
        }),
        StepDraft::Stop => Ok(SequenceStep::Stop),
    }
}

/// Maps a core validation error to the step it concerns and a message.
fn describe(error: &SequenceError) -> (Option<usize>, String) {
    match error {
        SequenceError::InvalidLimits => (None, "Invalid sequence limits".to_owned()),
        SequenceError::Empty => (None, "Add at least one step".to_owned()),
        SequenceError::TooManySteps { max, .. } => (None, format!("At most {max} steps")),
        SequenceError::TargetOutOfRange { step, .. } => {
            (Some(*step), "The jump target does not exist".to_owned())
        }
        SequenceError::ZeroDuration { step } => {
            (Some(*step), "A duration must not be zero".to_owned())
        }
        SequenceError::BadIterations { step } => {
            (Some(*step), "The count is out of range".to_owned())
        }
        SequenceError::LoopWithoutWait { step } => (
            Some(*step),
            "A loop needs a Wait or Wait for step inside, otherwise it would spin".to_owned(),
        ),
        SequenceError::Condition { step, error } => {
            (Some(*step), format!("Invalid condition: {error:?}"))
        }
        SequenceError::TimeConditionNotAllowed { step } => (
            Some(*step),
            "Time conditions are not allowed; use the timeout".to_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigger_model::FrameDraft;

    fn rows() -> Vec<SendRow> {
        vec![SendRow::new_frame(1)]
    }

    fn draft(steps: Vec<StepDraft>) -> SequenceDraft {
        SequenceDraft {
            id: 1,
            name: "t".into(),
            steps,
        }
    }

    fn wait_for_0x200(timeout_ms: u64, on_timeout: TimeoutDraft) -> StepDraft {
        StepDraft::WaitFor {
            leaf: LeafDraft::Frame(FrameDraft {
                id_text: "200".into(),
                ..FrameDraft::default()
            }),
            timeout_ms,
            on_timeout,
        }
    }

    #[test]
    fn a_request_response_draft_converts_to_a_core_definition() {
        let sequence = draft(vec![
            StepDraft::Send(FrameSource::Row(Some(1))),
            wait_for_0x200(
                500,
                TimeoutDraft::Goto {
                    target: 0,
                    retries: 3,
                },
            ),
            StepDraft::Send(FrameSource::Inline(Box::new(SendRow::new_frame(0)))),
            StepDraft::Wait { ms: 20 },
            StepDraft::Goto {
                target: 0,
                count: 2,
            },
            StepDraft::Stop,
        ]);
        let definition = sequence.build(&rows()).unwrap();
        let steps = definition.steps();
        assert_eq!(steps.len(), 6);
        assert!(matches!(&steps[0], SequenceStep::Send { frame, .. } if frame.id().raw() == 0x123));
        assert!(matches!(
            &steps[1],
            SequenceStep::WaitFor {
                timeout,
                on_timeout: SequenceTimeout::Goto { target: 0, max_retries: 3 },
                ..
            } if *timeout == Duration::from_millis(500)
        ));
        assert_eq!(steps[3], SequenceStep::Wait(Duration::from_millis(20)));
        assert_eq!(
            steps[4],
            SequenceStep::Goto {
                target: 0,
                max_iterations: 2
            }
        );
        assert_eq!(steps[5], SequenceStep::Stop);
        assert!(sequence.validate(&rows()).is_valid());
    }

    #[test]
    fn step_errors_are_reported_inline_and_block_the_build() {
        let sequence = draft(vec![
            StepDraft::Send(FrameSource::Row(None)),
            StepDraft::Send(FrameSource::Row(Some(99))),
            StepDraft::Wait { ms: 0 },
            wait_for_0x200(0, TimeoutDraft::Fail),
            StepDraft::Goto {
                target: 9,
                count: 1,
            },
            StepDraft::Goto {
                target: 0,
                count: 0,
            },
        ]);
        let validation = sequence.validate(&rows());
        assert!(!validation.is_valid());
        assert_eq!(validation.step_errors.len(), 6);
        assert!(validation.step_errors.iter().all(Option::is_some));
        assert!(validation.first().unwrap().starts_with("Step 1:"));
        assert!(sequence.build(&rows()).is_err());
        // A disabled-channel inline frame is refused too.
        let mut inline = SendRow::new_frame(0);
        inline.channel = MAX_DESKTOP_CHANNELS;
        let bad = draft(vec![StepDraft::Send(FrameSource::Inline(Box::new(inline)))]);
        assert!(bad.validate(&rows()).step_errors[0]
            .as_ref()
            .unwrap()
            .contains("not a desktop channel"));
        // Invalid frame text reports the row error without panicking.
        let mut text = SendRow::new_frame(0);
        text.data_text = "zz".into();
        let bad = draft(vec![StepDraft::Send(FrameSource::Inline(Box::new(text)))]);
        assert!(!bad.validate(&rows()).is_valid());
    }

    #[test]
    fn core_definition_errors_are_attached_to_the_step_or_the_sequence() {
        let empty = draft(Vec::new());
        assert_eq!(
            empty.validate(&rows()).definition.as_deref(),
            Some("Add at least one step")
        );
        let spin = draft(vec![
            StepDraft::Send(FrameSource::Row(Some(1))),
            StepDraft::Goto {
                target: 0,
                count: 5,
            },
        ]);
        let validation = spin.validate(&rows());
        assert!(!validation.is_valid());
        assert!(validation.step_errors[1]
            .as_ref()
            .unwrap()
            .contains("would spin"));
        let time = draft(vec![
            StepDraft::WaitFor {
                leaf: LeafDraft::new(LeafKind::AfterStart),
                timeout_ms: 10,
                on_timeout: TimeoutDraft::Fail,
            },
            StepDraft::Stop,
        ]);
        assert!(!time.validate(&rows()).is_valid());
    }

    #[test]
    fn moving_and_removing_steps_keeps_jump_targets_on_their_steps() {
        let mut sequence = draft(vec![
            StepDraft::Send(FrameSource::Row(Some(1))),
            StepDraft::Wait { ms: 10 },
            StepDraft::Goto {
                target: 0,
                count: 2,
            },
        ]);
        // Move the Send step down: the jump must still target the Send step.
        assert!(sequence.move_down(0));
        assert!(matches!(sequence.steps[0], StepDraft::Wait { .. }));
        assert!(matches!(
            sequence.steps[2],
            StepDraft::Goto { target: 1, .. }
        ));
        assert!(sequence.move_up(1));
        assert!(matches!(
            sequence.steps[2],
            StepDraft::Goto { target: 0, .. }
        ));
        assert!(!sequence.move_up(0));
        assert!(!sequence.move_down(2));
        // Removing an earlier step shifts later targets.
        assert!(sequence.remove_step(0));
        assert!(matches!(
            sequence.steps[1],
            StepDraft::Goto { target: 0, .. }
        ));
        // Removing the target leaves a dangling reference that is flagged.
        assert!(sequence.remove_step(0));
        assert!(sequence.remove_step(0));
        assert!(!sequence.remove_step(0));
    }

    #[test]
    fn frame_waits_default_to_rx_unless_tx_is_explicit() {
        use canexus_core::event::EventDirection;
        let direction_of = |leaf: LeafDraft| {
            let sequence = draft(vec![StepDraft::WaitFor {
                leaf,
                timeout_ms: 10,
                on_timeout: TimeoutDraft::Fail,
            }]);
            let definition = sequence.build(&rows()).unwrap();
            let SequenceStep::WaitFor { condition, .. } = &definition.steps()[0] else {
                panic!("expected a wait");
            };
            format!("{condition:?}")
        };
        let any = direction_of(LeafDraft::Frame(FrameDraft::default()));
        let rx = direction_of(LeafDraft::Frame(FrameDraft {
            direction: DirectionFilter::Rx,
            ..FrameDraft::default()
        }));
        let tx = direction_of(LeafDraft::Frame(FrameDraft {
            direction: DirectionFilter::Tx,
            ..FrameDraft::default()
        }));
        assert_eq!(any, rx);
        assert_ne!(any, tx);
        assert!(any.contains(&format!("{:?}", EventDirection::Rx)));
        assert!(matches!(
            StepDraft::new(StepKind::WaitFor),
            StepDraft::WaitFor {
                leaf: LeafDraft::Frame(FrameDraft {
                    direction: DirectionFilter::Rx,
                    ..
                }),
                ..
            }
        ));
    }

    #[test]
    fn the_step_list_is_bounded() {
        let mut sequence = SequenceDraft::new(1);
        while sequence.add_step(StepKind::Stop) {}
        assert_eq!(sequence.steps.len(), MAX_STEPS);
        assert!(!sequence.add_step(StepKind::Wait));
    }
}
