//! Send sequences of scripts on the shared transmit scheduler.
//!
//! They run on the same [`SequenceRunner`] as the sequences of the panels; a
//! sequence lives as long as its script may send and does not stop it.

use super::ScriptOwner;
use crate::sequence_host::describe_failure;
use canexus_core::{
    can::CanFrame,
    event::Observed,
    script_ipc::{ScriptSequence, SequenceEnd, SequenceLease},
    transmit::{
        sequence::{SequenceLimits, SequenceRunner, SequenceStatus},
        TxAuthorization, TxScheduler,
    },
};
use std::time::Duration;

/// Running sequences of all scripts together.
pub(super) const MAX_SEQUENCES: usize = 16;
/// Steps one sequence runs at once, so one cannot hold up the others.
const STEPS_PER_CALL: usize = 16;
/// Scheduler jobs the sequences may create in one worker pass: once when a
/// frame continues them and once with the time.
pub(super) const JOBS_PER_PASS: usize = MAX_SEQUENCES * STEPS_PER_CALL * 2;

struct Run {
    owner: ScriptOwner,
    runner: SequenceRunner,
    /// Steps are left over, but earlier frames are not sent yet.
    held: bool,
    lease: SequenceLease,
}

impl Run {
    fn authorization(&self, physical: bool) -> TxAuthorization {
        TxAuthorization::new([self.owner.channel]).with_allow_physical(physical)
    }
}

#[derive(Default)]
pub(super) struct Controller(Vec<Run>);

impl Controller {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// When a sequence continues without a frame.
    pub(super) fn next_due(&self, now: Duration) -> Option<Duration> {
        let due = |run: &Run| match run.runner.status() {
            _ if run.held => Some(now + super::uds::PASS),
            SequenceStatus::Idle => Some(Duration::ZERO),
            _ => run.runner.next_due(),
        };
        self.0.iter().filter_map(due).min()
    }

    /// Takes a sequence over; its first steps run with the next tick.
    pub(super) fn begin(&mut self, owner: ScriptOwner, sequence: ScriptSequence) {
        if self.0.len() >= MAX_SEQUENCES {
            let reason = "too many sequences of scripts are running";
            sequence.lease.end(SequenceEnd::Failed(reason.into()));
            return;
        }
        let limits = SequenceLimits {
            max_steps_per_call: STEPS_PER_CALL,
            // Nobody reads the events; the lease reports the end.
            max_events: 1,
            ..SequenceLimits::default()
        };
        match SequenceRunner::new(sequence.definition, limits) {
            Ok(runner) => self.0.push(Run {
                owner,
                runner,
                held: false,
                lease: sequence.lease,
            }),
            Err(error) => sequence
                .lease
                .end(SequenceEnd::Failed(format!("{error:?}"))),
        }
    }

    pub(super) fn tick(&mut self, scheduler: &mut TxScheduler, physical: bool, now: Duration) {
        for run in &mut self.0 {
            // The bus sets the pace of a burst, not the worker.
            run.held = matches!(run.runner.status(), SequenceStatus::Running { .. })
                && run.runner.has_open_frames(scheduler);
            if run.held {
                continue;
            }
            let authorization = run.authorization(physical);
            if !run.runner.start(now, scheduler, &authorization) {
                run.runner.on_time(now, scheduler, &authorization);
            }
        }
        self.settle();
    }

    pub(super) fn observe(
        &mut self,
        frames: &[Observed<CanFrame>],
        scheduler: &mut TxScheduler,
        physical: bool,
        now: Duration,
    ) {
        for run in &mut self.0 {
            let authorization = run.authorization(physical);
            for frame in frames {
                // Steps left over from a burst run with the time.
                if !matches!(run.runner.status(), SequenceStatus::Waiting { .. }) {
                    break;
                }
                run.runner.on_frame(frame, now, scheduler, &authorization);
            }
        }
        self.settle();
    }

    /// Reports the sequences that ended on their own.
    fn settle(&mut self) {
        for run in self
            .0
            .extract_if(.., |run| run.runner.status().is_terminal())
        {
            run.lease.end(match run.runner.status() {
                SequenceStatus::Failed(failure) => SequenceEnd::Failed(describe_failure(failure)),
                SequenceStatus::Completed => SequenceEnd::Finished,
                _ => SequenceEnd::Stopped,
            });
        }
    }

    /// Ends the sequences whose script asked for it or may no longer send;
    /// returns whether there were any.
    pub(super) fn withdraw(
        &mut self,
        scheduler: &mut TxScheduler,
        now: Duration,
        approved: impl Fn(ScriptOwner) -> bool,
    ) -> bool {
        let before = self.0.len();
        self.0.retain_mut(|run| {
            let keep = !run.lease.stop_requested() && approved(run.owner);
            if !keep {
                run.runner.cancel(now, scheduler);
            }
            keep
        });
        self.0.len() != before
    }
}
