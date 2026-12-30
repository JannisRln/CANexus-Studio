//! Macros: registered commands and waits, one after the other (REQ-CMD-004).
//!
//! A macro only asks for commands. The host runs each of them through the same
//! checks as a click in the menu, so a macro gains no rights. It never blocks:
//! the host asks once per frame for the next action.

pub(crate) mod editor;
pub(crate) mod shared;

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{keymap::Keys, CommandId, COMMANDS};

const MAX_MACROS: usize = 32;
const MAX_STEPS: usize = 64;
const MAX_NAME_CHARS: usize = 40;
const MAX_WAIT_MS: u32 = 3_600_000;
/// How long a step waits until its command is available.
const STEP_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Step {
    /// A command by its stable name.
    Run(String),
    WaitMs(u32),
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Macro {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) keys: Option<Keys>,
    pub(crate) steps: Vec<Step>,
}

/// Whether a macro can contain the command. Left out are commands that ask
/// the user for something, that give up data, and macros themselves.
fn usable(id: CommandId) -> bool {
    !matches!(
        id,
        CommandId::DiscardMeasurement
            | CommandId::RestoreLayout
            | CommandId::NewProject
            | CommandId::OpenProject
            | CommandId::OpenRecording
            | CommandId::About
            | CommandId::StopMacro
            | CommandId::Macro(_)
    )
}

fn command(name: &str) -> Option<CommandId> {
    COMMANDS
        .iter()
        .find(|command| command.name == name && usable(command.id))
        .map(|command| command.id)
}

/// The steps of a macro as a list to read.
pub(crate) fn steps_text(item: &Macro) -> String {
    let lines = item.steps.iter().enumerate().map(|(index, step)| {
        let text = match step {
            Step::WaitMs(ms) => format!("Wait {} s", f64::from(*ms) / 1000.0),
            Step::Run(name) => match COMMANDS.iter().find(|command| command.name == name) {
                Some(command) if usable(command.id) => command.label.to_owned(),
                _ => format!("Unknown: {name}"),
            },
        };
        format!("{}. {text}", index + 1)
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// Checks the macros of the user; the error is shown in the settings.
pub(crate) fn validate(macros: &[Macro]) -> Result<(), String> {
    if macros.len() > MAX_MACROS {
        return Err(format!("At most {MAX_MACROS} macros are possible"));
    }
    let mut names = BTreeSet::new();
    for item in macros {
        let name = item.name.as_str();
        if name.trim().is_empty() || name.chars().count() > MAX_NAME_CHARS {
            return Err(format!(
                "A macro needs a name of at most {MAX_NAME_CHARS} characters"
            ));
        }
        if name.chars().any(char::is_control) {
            return Err("A macro name has a character that cannot be shown".to_owned());
        }
        if !names.insert(name.trim().to_lowercase()) {
            return Err(format!("Two macros have the name {name}"));
        }
        if item.steps.is_empty() || item.steps.len() > MAX_STEPS {
            return Err(format!("{name} needs 1 to {MAX_STEPS} steps"));
        }
        let too_long = |step: &Step| matches!(step, Step::WaitMs(ms) if *ms > MAX_WAIT_MS);
        if item.steps.iter().any(too_long) {
            return Err(format!("{name} waits longer than an hour"));
        }
    }
    Ok(())
}

/// What the host has to do now.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Next {
    /// Run this command, then ask again.
    Run(CommandId),
    /// The state that the command would bring is already there.
    Skip(CommandId),
    /// Ask again after this time at the latest.
    Wait(Duration),
    Finished,
    Failed(String),
}

/// Answer of the host for one command.
pub(crate) enum Readiness {
    Ready,
    /// Nothing to do, for example a start while the measurement runs.
    Reached,
    Unavailable(&'static str),
}

/// A running macro. It keeps its own steps, so changed settings only count
/// for the next start.
pub(crate) struct Running {
    name: String,
    steps: Vec<Step>,
    index: usize,
    /// Begin of the current step.
    since: Instant,
}

impl Running {
    /// Refuses a macro with an unknown command before its first step.
    pub(crate) fn start(item: &Macro, now: Instant) -> Result<Self, String> {
        for step in &item.steps {
            if let Step::Run(name) = step {
                if command(name).is_none() {
                    return Err(format!("No command {name} for macros in this version"));
                }
            }
        }
        Ok(Self {
            name: item.name.clone(),
            steps: item.steps.clone(),
            index: 0,
            since: now,
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Number of the current step and of all, for the status bar.
    pub(crate) fn progress(&self) -> (usize, usize) {
        let count = self.steps.len();
        ((self.index + 1).min(count), count)
    }

    /// Advances past everything that needs no action of the host.
    pub(crate) fn next(
        &mut self,
        now: Instant,
        readiness: impl FnOnce(CommandId) -> Readiness,
    ) -> Next {
        let waited = now.saturating_duration_since(self.since);
        let Some(step) = self.steps.get(self.index) else {
            return Next::Finished;
        };
        let next = match step {
            Step::WaitMs(ms) => {
                let left = Duration::from_millis(u64::from(*ms)).saturating_sub(waited);
                if !left.is_zero() {
                    return Next::Wait(left);
                }
                Next::Wait(Duration::ZERO)
            }
            Step::Run(name) => {
                let Some(id) = command(name) else {
                    return Next::Failed(format!("no command {name}"));
                };
                match readiness(id) {
                    Readiness::Ready => Next::Run(id),
                    Readiness::Reached => Next::Skip(id),
                    Readiness::Unavailable(reason) if waited >= STEP_TIMEOUT => {
                        return Next::Failed(format!(
                            "not possible for {} s: {reason}",
                            STEP_TIMEOUT.as_secs()
                        ));
                    }
                    Readiness::Unavailable(_) => return Next::Wait(Duration::from_millis(50)),
                }
            }
        };
        self.index += 1;
        self.since = now;
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Macro {
        Macro {
            name: "Record a run".into(),
            keys: None,
            steps: vec![
                Step::Run("measurement.start".into()),
                Step::WaitMs(2_000),
                Step::Run("recording.start".into()),
            ],
        }
    }

    #[test]
    fn steps_run_in_order_and_wait_without_blocking() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let ready = |_| Readiness::Ready;
        let mut run = Running::start(&sample(), start).unwrap();
        assert_eq!(run.progress(), (1, 3));
        assert_eq!(run.next(at(0), ready), Next::Run(CommandId::StartCapture));
        let left = Next::Wait(Duration::from_millis(1_500));
        assert_eq!(run.next(at(500), ready), left);
        assert_eq!(run.next(at(2_000), ready), Next::Wait(Duration::ZERO));
        assert_eq!(run.progress(), (3, 3));
        let record = CommandId::StartRecording;
        assert_eq!(run.next(at(2_001), ready), Next::Run(record));
        assert_eq!(run.next(at(2_002), ready), Next::Finished);
    }

    #[test]
    fn an_unavailable_command_is_retried_until_the_time_limit() {
        let start = Instant::now();
        let mut item = sample();
        item.steps.truncate(1);
        let busy = |_| Readiness::Unavailable("Busy.");
        let mut run = Running::start(&item, start).unwrap();
        assert!(matches!(run.next(start, busy), Next::Wait(_)));
        let almost = start + STEP_TIMEOUT - Duration::from_millis(1);
        assert!(matches!(run.next(almost, busy), Next::Wait(_)));
        let failed = Next::Failed("not possible for 30 s: Busy.".into());
        assert_eq!(run.next(start + STEP_TIMEOUT, busy), failed);

        let mut run = Running::start(&item, start).unwrap();
        let skipped = Next::Skip(CommandId::StartCapture);
        assert_eq!(run.next(start, |_| Readiness::Reached), skipped);
    }

    #[test]
    fn commands_that_ask_or_give_up_data_are_refused_before_the_first_step() {
        for name in [
            "measurement.discard",
            "project.discard_changes",
            "of.another",
        ] {
            let mut item = sample();
            item.steps.push(Step::Run(name.into()));
            assert!(Running::start(&item, Instant::now()).is_err(), "{name}");
        }
    }

    #[test]
    fn only_complete_macros_with_different_names_are_valid() {
        let good = sample();
        validate(std::slice::from_ref(&good)).unwrap();
        let mut other = good.clone();
        other.name = " record A run".into();
        assert!(validate(&[good.clone(), other]).is_err());
        let change = |edit: fn(&mut Macro)| {
            let mut item = good.clone();
            edit(&mut item);
            validate(&[item])
        };
        assert!(change(|item| item.name = "  ".into()).is_err());
        assert!(change(|item| item.name = "a\nb".into()).is_err());
        assert!(change(|item| item.steps.clear()).is_err());
        assert!(change(|item| item.steps.push(Step::WaitMs(MAX_WAIT_MS + 1))).is_err());
        let text = serde_json::to_string(&good).unwrap();
        assert!(text.contains(r#"{"run":"measurement.start"},{"wait_ms":2000}"#));
        assert_eq!(serde_json::from_str::<Macro>(&text).unwrap(), good);
    }
}
