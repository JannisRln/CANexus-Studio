//! Rows and sequences of the Interactive Generator that triggers start and
//! stop.
//!
//! The capture worker starts them without a UI round trip, so it needs their
//! current definitions, also of widgets on pages that are not shown. Only what
//! a trigger uses is published. This module starts and stops nothing.

use std::collections::{BTreeMap, BTreeSet};

use canexus_core::{
    event::ChannelId,
    transmit::{interactive::InteractiveSnapshot, sequence::SequenceDefinition},
};
use canexus_project::{
    interactive_generator::{GeneratorConfig, MessageConfig},
    trigger_definition::{JobKind, JobReference},
};
use canexus_studio::interactive_generator_host::MeasurementIdentities;

use super::{sequences::SequenceRuns, Project};
use crate::{
    capture::TxLink,
    send_engine::{
        GeneratorDefinition, GeneratorJob, RowId, FIRST_GENERATOR_ROW, FIRST_GENERATOR_SEQUENCE,
    },
};

/// Definition of one generator widget of the project.
pub(crate) enum Definition<'a> {
    /// The widget is open and may hold newer values than the page file.
    Open(&'a GeneratorConfig),
    /// Saved configuration of a widget on a page that is not shown.
    Saved(&'a str),
}

/// One generator widget of the project.
pub(crate) struct Source<'a> {
    pub(crate) widget: &'a str,
    pub(crate) title: &'a str,
    pub(crate) definition: Definition<'a>,
}

/// Everything a job depends on.
#[derive(Clone, Debug, PartialEq)]
enum Input {
    Row {
        name: String,
        row: Box<MessageConfig>,
        channel: Option<ChannelId>,
        /// Definition ID of the DBC message in use.
        dbc: Option<String>,
    },
    Sequence {
        name: String,
        start: Result<SequenceDefinition, String>,
    },
}

/// Numbers of the rows and sequences for triggers, and what the worker knows
/// about them.
#[derive(Default)]
pub(super) struct TriggerRows {
    /// Never reused, so a trigger cannot end up with another row.
    rows: BTreeMap<(String, String), RowId>,
    /// Decoded configurations of widgets that are not shown.
    saved: BTreeMap<String, (String, GeneratorConfig)>,
    published: Option<BTreeMap<RowId, Input>>,
}

impl TriggerRows {
    /// Forgets what an ended measurement knew.
    pub(super) fn clear(&mut self) {
        self.published = None;
    }

    fn row_number(&mut self, widget: &str, row: &str) -> RowId {
        let next = FIRST_GENERATOR_ROW + self.rows.len() as RowId;
        let key = (widget.to_owned(), row.to_owned());
        *self.rows.entry(key).or_insert(next)
    }

    pub(super) fn number(&mut self, job: &JobReference, runs: &mut SequenceRuns) -> RowId {
        match job.job {
            JobKind::Message => self.row_number(&job.widget, &job.id),
            JobKind::Sequence => sequence_number(runs, &job.widget, &job.id),
        }
    }

    pub(super) fn job(&self, number: RowId, runs: &SequenceRuns) -> Option<JobReference> {
        let (job, (widget, id)) = match number.checked_sub(FIRST_GENERATOR_SEQUENCE) {
            Some(sequence) => (
                JobKind::Sequence,
                runs.identity(u32::try_from(sequence).ok()?)?,
            ),
            None => {
                let mut rows = self.rows.iter();
                (JobKind::Message, rows.find(|(_, n)| **n == number)?.0)
            }
        };
        Some(JobReference {
            widget: widget.clone(),
            job,
            id: id.clone(),
        })
    }

    /// Decodes a saved configuration once; `None` if it is not readable.
    fn decode(&mut self, source: &Source<'_>) -> Option<GeneratorConfig> {
        let text = match source.definition {
            Definition::Open(config) => return Some(config.clone()),
            Definition::Saved(text) => text,
        };
        if let Some((_, config)) = self.saved.get(source.widget).filter(|(t, _)| t == text) {
            return Some(config.clone());
        }
        let config = GeneratorConfig::decode(text).ok()?;
        self.saved
            .insert(source.widget.to_owned(), (text.to_owned(), config.clone()));
        Some(config)
    }

    /// Numbers and names of all rows and sequences, for the choice in the
    /// trigger form.
    pub(super) fn names(
        &mut self,
        sources: &[Source<'_>],
        runs: &mut SequenceRuns,
    ) -> Vec<(RowId, String)> {
        let mut names = Vec::new();
        for source in sources {
            let Some(config) = self.decode(source) else {
                continue;
            };
            for row in &config.messages {
                let number = self.row_number(source.widget, &row.id);
                names.push((number, label(source, &row.name)));
            }
            for sequence in &config.sequences {
                let number = sequence_number(runs, source.widget, &sequence.id);
                names.push((
                    number,
                    format!("{} (sequence)", label(source, &sequence.name)),
                ));
            }
        }
        names
    }

    /// Hands the current definitions of the jobs in `wanted` to the worker.
    ///
    /// Call it once per frame after drawing. Rows and sequences that no longer
    /// exist are left out, so the worker refuses to start them.
    #[allow(clippy::too_many_arguments)] // Flat measurement context, one call site.
    pub(super) fn publish(
        &mut self,
        wanted: &BTreeSet<RowId>,
        sources: &[Source<'_>],
        project: &Project<'_>,
        ids: &mut MeasurementIdentities,
        runs: &mut SequenceRuns,
        snapshot: &InteractiveSnapshot,
        tx: &TxLink,
    ) {
        if snapshot.closed {
            return;
        }
        let table = tx.generator_jobs();
        let channels = project.channel_ids();
        let mut states = None;
        let mut inputs = BTreeMap::new();
        let mut rows = Vec::new();
        for source in sources.iter().filter(|_| !wanted.is_empty()) {
            let Some(config) = self.decode(source) else {
                continue;
            };
            for row in &config.messages {
                let number = self.row_number(source.widget, &row.id);
                if !wanted.contains(&number) {
                    continue;
                }
                let input = Input::Row {
                    name: label(source, &row.name),
                    row: Box::new(row.clone()),
                    channel: project.channel_id(&row.channel),
                    dbc: project.resolve(row).map(|dbc| dbc.definition),
                };
                inputs.insert(number, input);
                rows.push((number, source.widget, row.id.clone(), config.clone()));
            }
            for sequence in &config.sequences {
                let number = sequence_number(runs, source.widget, &sequence.id);
                if !wanted.contains(&number) {
                    continue;
                }
                let states = states.get_or_insert_with(|| tx.sequence_status());
                runs.follow_trigger(source.widget, sequence, states);
                // Its runs are counted and stopped with the widget.
                let start = ids
                    .register(source.widget, &config)
                    .and_then(|()| project.compile(&config, sequence, &channels));
                let name = label(source, &sequence.name);
                inputs.insert(number, Input::Sequence { name, start });
            }
        }
        let changed = self.published.as_ref() != Some(&inputs);
        if !changed && !table.is_stale() {
            return;
        }
        let generation = if changed {
            table.mark_edited()
        } else {
            table.edit_generation()
        };
        let mut definitions = BTreeMap::new();
        for (number, input) in &inputs {
            if let Input::Sequence { name, start } = input {
                let definition = GeneratorDefinition {
                    name: name.clone(),
                    job: GeneratorJob::Sequence(start.clone().map(Box::new)),
                };
                definitions.insert(*number, definition);
            }
        }
        for (number, widget, row, config) in &rows {
            let Some(Input::Row { name, .. }) = inputs.get(number) else {
                continue;
            };
            let start = ids.register(widget, config).and_then(|()| {
                ids.start_message(widget, config, row, &channels, |row| project.resolve(row))
            });
            let job = GeneratorJob::Row {
                key: ids.key(widget, row),
                start: start.map(Box::new),
            };
            let name = name.clone();
            definitions.insert(*number, GeneratorDefinition { name, job });
        }
        // If the worker is reading right now, the next frame tries again.
        self.published = table.replace(definitions, generation).then_some(inputs);
    }
}

fn sequence_number(runs: &mut SequenceRuns, widget: &str, sequence: &str) -> RowId {
    FIRST_GENERATOR_SEQUENCE + RowId::from(runs.number(widget, sequence))
}

fn label(source: &Source<'_>, name: &str) -> String {
    format!("{}: {name}", source.title)
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use canexus_core::{
        transmit::interactive::MessageState,
        trigger::{TriggerId, TxJobRef},
    };
    use canexus_project::{
        generator_sequence::{SequenceConfig, StepConfig},
        interactive_generator::SendMode,
    };

    use super::{super::new_row, *};
    use crate::{
        send_engine::{tests::generation, TxCommand, TxEngine},
        trigger_actions::{dispatch, LoggingQueue, ScriptQueue},
        trigger_host::{ActionOrigin, ActionStats, Effect, EffectKind, TriggerHost},
        tx_service::StartGate,
    };

    struct Gate(Result<(), String>);

    impl StartGate for Gate {
        fn allow(&mut self, _channels: &[u32]) -> Result<(), String> {
            self.0.clone()
        }
    }

    fn project() -> Project<'static> {
        Project {
            directory: Path::new("/p"),
            channels: vec!["Drive"],
            dbcs: &[],
        }
    }

    /// One enabled row per ID, named after it and sent every 10 ms.
    fn config(rows: &[(&str, u32)]) -> GeneratorConfig {
        let mut config = GeneratorConfig::default();
        for (id, can_id) in rows {
            let mut row = new_row(format!("Frame {id}"), "Drive").unwrap();
            row.id = (*id).into();
            row.can_id = *can_id;
            row.enabled = true;
            row.mode = SendMode::Cyclic;
            row.period_ms = 10;
            config.messages.push(row);
        }
        config
    }

    fn open<'a>(widget: &'a str, config: &'a GeneratorConfig) -> Source<'a> {
        Source {
            widget,
            title: "Gen",
            definition: Definition::Open(config),
        }
    }

    /// The transmit engine and the trigger host, as in a capture.
    struct Bench {
        tx: TxLink,
        engine: TxEngine,
        host: TriggerHost,
        rows: TriggerRows,
        ids: MeasurementIdentities,
        runs: SequenceRuns,
        gate: Gate,
        stop_all: bool,
        now: u64,
    }

    impl Bench {
        fn new() -> Self {
            let generation = generation();
            let mut engine = TxEngine::new();
            engine.apply(TxCommand::Arm(true), Duration::ZERO);
            engine.bind_interactive(generation);
            Self {
                tx: TxLink::detached().0,
                engine,
                host: TriggerHost::new(),
                rows: TriggerRows::default(),
                ids: MeasurementIdentities::new(generation),
                runs: SequenceRuns::default(),
                gate: Gate(Ok(())),
                stop_all: false,
                now: 0,
            }
        }

        fn number(&mut self, sources: &[Source<'_>], name: &str) -> RowId {
            let names = self.rows.names(sources, &mut self.runs);
            names.iter().find(|(_, n)| n == name).unwrap().0
        }

        fn snapshot(&self) -> InteractiveSnapshot {
            self.engine.snapshot().interactive.unwrap()
        }

        fn publish(&mut self, wanted: &[RowId], sources: &[Source<'_>]) {
            let snapshot = self.snapshot();
            let wanted = wanted.iter().copied().collect();
            self.rows.publish(
                &wanted,
                sources,
                &project(),
                &mut self.ids,
                &mut self.runs,
                &snapshot,
                &self.tx,
            );
        }

        fn fire(&mut self, kind: impl Fn(TxJobRef) -> EffectKind, row: RowId) -> ActionStats {
            let origin = ActionOrigin {
                trigger: TriggerId(1),
                firing: 1,
                at: Duration::ZERO,
            };
            let kind = kind(TxJobRef(u32::try_from(row).unwrap()));
            dispatch(
                &mut self.host,
                vec![Effect { origin, kind }],
                &mut self.engine,
                self.tx.job_registry(),
                &LoggingQueue::default(),
                &ScriptQueue::default(),
                self.stop_all,
                &mut self.gate,
                Duration::from_millis(self.now),
            );
            self.host.status().actions
        }

        fn start(&mut self, row: RowId) -> ActionStats {
            self.fire(EffectKind::StartTx, row)
        }

        /// Runs the worker for some milliseconds; returns the sent IDs.
        fn work(&mut self, ms: u64) -> Vec<(u32, u8)> {
            let mut sent = Vec::new();
            for _ in 0..ms {
                self.now += 1;
                let now = Duration::from_millis(self.now);
                for emission in self.engine.step(now, 16) {
                    self.engine.confirm(emission.request, now);
                    let frame = emission.frame;
                    sent.push((frame.id().raw(), frame.data()[0]));
                }
            }
            sent
        }

        fn note(&self) -> String {
            let status = self.host.status();
            status.notifications.back().unwrap().text.clone()
        }
    }

    #[test]
    fn a_trigger_starts_and_stops_a_row_of_a_page_that_is_not_shown() {
        let saved = config(&[("a", 0x100), ("b", 0x200)]).encode().unwrap();
        let sources = [Source {
            widget: "w",
            title: "Gen",
            definition: Definition::Saved(&saved),
        }];
        let mut bench = Bench::new();
        let row = bench.number(&sources, "Gen: Frame b");
        bench.publish(&[row], &sources);
        assert_eq!(bench.start(row).tx_started, 1);
        assert!(bench.note().contains("\"Gen: Frame b\" started"));
        let sent = bench.work(25);
        assert!(sent.len() >= 2 && sent.iter().all(|(id, _)| *id == 0x200));

        // The generator sees it like a run of its own and can stop it.
        let snapshot = bench.snapshot();
        assert_eq!(bench.ids.active_jobs(&snapshot, "w"), 1);
        assert_eq!(snapshot.last_result, None, "not a command of the widget");
        assert_eq!(bench.start(row).tx_rejected, 1, "it runs already");
        assert_eq!(bench.fire(EffectKind::StopTx, row).tx_stopped, 1);
        assert!(bench.work(30).is_empty());
        let status = bench.ids.status(&bench.snapshot(), "w", "b").cloned();
        assert_eq!(status.unwrap().state, MessageState::Stopped);
        assert_eq!(bench.fire(EffectKind::StopTx, row).tx_stop_not_running, 1);
    }

    /// Sends `a`, waits 10 ms and sends `b`, eleven times.
    fn with_sequence(rows: &[(&str, u32)]) -> GeneratorConfig {
        let mut config = config(rows);
        let send = |message: &str| StepConfig::Send {
            message: message.into(),
        };
        config.sequences.push(SequenceConfig {
            id: "s".into(),
            name: "Warm-up".into(),
            steps: vec![
                send("a"),
                StepConfig::Wait { ms: 10 },
                send("b"),
                StepConfig::Wait { ms: 10 },
                StepConfig::Jump { step: 1, times: 10 },
            ],
        });
        config
    }

    #[test]
    fn a_trigger_starts_and_stops_a_sequence_of_a_page_that_is_not_shown() {
        let saved = with_sequence(&[("a", 0x100), ("b", 0x200)]);
        let saved = saved.encode().unwrap();
        let sources = [Source {
            widget: "w",
            title: "Gen",
            definition: Definition::Saved(&saved),
        }];
        let mut bench = Bench::new();
        let sequence = bench.number(&sources, "Gen: Warm-up (sequence)");
        assert_eq!(bench.start(sequence).tx_refused_stale, 1);
        bench.publish(&[sequence], &sources);
        assert_eq!(bench.start(sequence).tx_started, 1);
        assert!(
            bench
                .note()
                .contains("Generator sequence \"Gen: Warm-up\" started"),
            "{}",
            bench.note()
        );
        assert_eq!(bench.work(15), [(0x100, 0), (0x200, 0)]);

        // The generator sees it like a run of its own.
        let published = bench.engine.snapshot().sequences;
        assert_eq!(bench.runs.active("w", &published), 1);
        assert!(!bench.ids.is_empty(), "removing the widget stops it");
        assert_eq!(bench.start(sequence).tx_rejected, 1, "it runs already");
        assert_eq!(bench.fire(EffectKind::StopTx, sequence).tx_stopped, 1);
        assert!(bench.work(30).is_empty());
        let stats = bench.fire(EffectKind::StopTx, sequence);
        assert_eq!(stats.tx_stop_not_running, 1);

        // The next firing starts it from the first step.
        assert_eq!(bench.start(sequence).tx_started, 2);
        assert_eq!(bench.work(5), [(0x100, 0)]);
    }

    #[test]
    fn a_sequence_start_has_the_same_limits_as_the_start_button() {
        let mut config = with_sequence(&[("a", 0x100), ("b", 0x200)]);
        let mut bench = Bench::new();
        let name = "Gen: Warm-up (sequence)";
        let sequence = bench.number(&[open("w", &config)], name);
        bench.publish(&[sequence], &[open("w", &config)]);
        bench.gate = Gate(Err("not approved".into()));
        assert_eq!(bench.start(sequence).tx_rejected, 1);
        bench.gate = Gate(Ok(()));
        bench.stop_all = true;
        assert_eq!(bench.start(sequence).tx_rejected, 2);
        bench.stop_all = false;

        // A row it sends has Use off; then the sequence is deleted.
        config.messages[1].enabled = false;
        bench.publish(&[sequence], &[open("w", &config)]);
        assert_eq!(bench.start(sequence).tx_refused_missing_row, 1);
        assert!(bench.note().contains("cannot start"), "{}", bench.note());
        config.sequences.clear();
        bench.publish(&[sequence], &[open("w", &config)]);
        assert_eq!(bench.start(sequence).tx_refused_missing_row, 2);

        let config = with_sequence(&[("a", 0x100), ("b", 0x200)]);
        bench.publish(&[sequence], &[open("w", &config)]);
        bench.engine.apply(TxCommand::Arm(false), Duration::ZERO);
        assert_eq!(bench.start(sequence).tx_refused_disarmed, 1);
        assert_eq!(bench.host.status().actions.tx_started, 0);
        assert!(bench.work(30).is_empty());
    }

    #[test]
    fn an_edited_frame_reaches_the_next_start_of_a_sequence() {
        let mut config = with_sequence(&[("a", 0x100), ("b", 0x200)]);
        let mut bench = Bench::new();
        let sequence = bench.number(&[open("w", &config)], "Gen: Warm-up (sequence)");
        bench.publish(&[sequence], &[open("w", &config)]);
        config.messages[0].payload[0] = 7;
        bench.publish(&[sequence], &[open("w", &config)]);
        bench.start(sequence);
        assert_eq!(bench.work(5), [(0x100, 7)]);
        let edits = bench.tx.generator_jobs().edit_generation();
        bench.publish(&[sequence], &[open("w", &config)]);
        assert_eq!(bench.tx.generator_jobs().edit_generation(), edits);
    }

    #[test]
    fn a_start_has_the_same_limits_as_the_start_button() {
        let mut config = config(&[("a", 0x100)]);
        let mut bench = Bench::new();
        let row = bench.number(&[open("w", &config)], "Gen: Frame a");
        assert_eq!(bench.start(row).tx_refused_stale, 1, "not published yet");
        bench.publish(&[row], &[open("w", &config)]);

        bench.gate = Gate(Err("not approved".into()));
        assert_eq!(bench.start(row).tx_rejected, 1);
        bench.gate = Gate(Ok(()));
        bench.stop_all = true;
        assert_eq!(bench.start(row).tx_rejected, 2);
        bench.stop_all = false;

        // Use off, then deleted.
        config.messages[0].enabled = false;
        bench.publish(&[row], &[open("w", &config)]);
        assert_eq!(bench.start(row).tx_refused_missing_row, 1);
        assert!(bench.note().contains("Use is off"), "{}", bench.note());
        config.messages.clear();
        bench.publish(&[row], &[open("w", &config)]);
        assert_eq!(bench.start(row).tx_refused_missing_row, 2);

        bench.engine.apply(TxCommand::Arm(false), Duration::ZERO);
        let config = self::config(&[("a", 0x100)]);
        bench.publish(&[row], &[open("w", &config)]);
        assert_eq!(bench.start(row).tx_refused_disarmed, 1);
        assert_eq!(bench.host.status().actions.tx_started, 0);
        assert!(bench.work(30).is_empty());
    }

    #[test]
    fn an_edit_is_published_once_and_a_start_uses_it() {
        let mut config = config(&[("a", 0x100)]);
        let mut bench = Bench::new();
        let row = bench.number(&[open("w", &config)], "Gen: Frame a");
        bench.publish(&[row], &[open("w", &config)]);
        let first = bench.tx.generator_jobs().edit_generation();
        bench.publish(&[row], &[open("w", &config)]);
        assert_eq!(bench.tx.generator_jobs().edit_generation(), first);

        config.messages[0].payload[0] = 7;
        {
            let tx = bench.tx.clone();
            let _reading = tx.generator_jobs().hold_lock();
            bench.publish(&[row], &[open("w", &config)]);
        }
        assert_eq!(bench.start(row).tx_refused_stale, 1, "never the old frame");
        bench.publish(&[row], &[open("w", &config)]);
        bench.start(row);
        assert_eq!(bench.work(5), [(0x100, 7)]);
    }

    #[test]
    fn a_value_edited_during_a_triggered_run_is_sent() {
        let mut config = config(&[("a", 0x100)]);
        let mut bench = Bench::new();
        let row = bench.number(&[open("w", &config)], "Gen: Frame a");
        // The row was started by hand with 0 before.
        bench.publish(&[row], &[open("w", &config)]);
        let mut requests = Vec::new();
        let channels = BTreeMap::from([("Drive".to_owned(), ChannelId::new(0))]);
        let snapshot = bench.snapshot();
        bench
            .ids
            .start(
                &snapshot,
                "w",
                &config,
                &["a".into()],
                &channels,
                |_| None,
                |request| {
                    requests.push(request);
                    Ok(())
                },
            )
            .unwrap();
        for request in requests.drain(..) {
            let command = TxCommand::Interactive(Box::new(request));
            bench.engine.apply(command, Duration::ZERO);
        }
        bench.work(1);
        bench.fire(EffectKind::StopTx, row);
        bench.work(1);

        // A trigger starts it with 7; then the 0 is back.
        config.messages[0].payload[0] = 7;
        bench.publish(&[row], &[open("w", &config)]);
        assert_eq!(bench.start(row).tx_started, 1);
        config.messages[0].payload[0] = 0;
        let snapshot = bench.snapshot();
        bench.ids.reconcile(&snapshot);
        bench
            .ids
            .update_running(
                &snapshot,
                "w",
                &config,
                |_| None,
                |request| {
                    requests.push(request);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(requests.len(), 1);
        for request in requests {
            let command = TxCommand::Interactive(Box::new(request));
            bench
                .engine
                .apply(command, Duration::from_millis(bench.now));
        }
        bench.work(12);
        assert_eq!(bench.work(10), [(0x100, 0)]);
    }

    #[test]
    fn numbers_stay_with_their_rows() {
        let two = config(&[("a", 0x100), ("b", 0x200)]);
        let mut rows = TriggerRows::default();
        let mut runs = SequenceRuns::default();
        let names = rows.names(&[open("w", &two), open("v", &two)], &mut runs);
        let numbers: BTreeSet<_> = names.iter().map(|(number, _)| *number).collect();
        assert_eq!(numbers.len(), 4);
        assert!(numbers.iter().all(|number| *number >= FIRST_GENERATOR_ROW));
        let one = config(&[("b", 0x200)]);
        assert_eq!(
            rows.names(&[open("w", &one)], &mut runs),
            [names[1].clone()]
        );
        let three = config(&[("c", 0x300), ("a", 0x100)]);
        let after = rows.names(&[open("w", &three)], &mut runs);
        assert!(!numbers.contains(&after[0].0), "no number is used again");
        assert_eq!(after[1], names[0]);
    }
}
