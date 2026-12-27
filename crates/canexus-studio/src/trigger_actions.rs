//! Dispatch of trigger side effects on the capture worker (DEV-041, REQ-TX-012).
//!
//! The trigger host turns StartTx, StopTx, StartLogging and StopLogging into
//! [`Effect`]s. This module applies them where the owner lives:
//!
//! - **TX** runs on the capture worker, which also hosts the [`TxEngine`], so
//!   there is no UI round trip and the start happens in the same worker
//!   iteration as the firing. The job comes from a worker-side
//!   [`JobRegistry`] of Send row definitions that the UI refreshes. While an
//!   edit is not published yet the registry is stale and starts are refused.
//!   A start
//!   uses the engine's own armed check (the one a manual Start uses). If the
//!   engine is disarmed the action is refused and counted; nothing here ever
//!   arms transmission (DEV-DEC-016). Stopping is never gated.
//! - **Logging** is owned by the UI thread (the recorder uses background
//!   threads), so requests are forwarded through a bounded
//!   [`LoggingQueue`]; the App applies them on its next frame and reports the
//!   outcome back as a trigger command.
//! - **Scripts** are owned by the UI thread's Script Manager, so InvokeScript
//!   requests are forwarded through a bounded [`ScriptQueue`] the same way.
//!   The Script Manager starts a run only under its own gates (enabled row,
//!   approved launch); a refusal is reported back and counted.
//!
//! A [`TxJobRef`] below [`FIRST_GENERATOR_ROW`] is the Send panel's row id;
//! from there on it names a row or sequence of an Interactive Generator. The panels assign
//! the references.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use canexus_core::{
    transmit::{interactive::StartMessage, sequence::SequenceDefinition},
    trigger::TxJobRef,
};
use canexus_studio::interactive_generator_host::describe;

use crate::{
    send_engine::{
        job_channel, sequence_channels, GeneratorDefinition, GeneratorJob, JobRegistry, JobTable,
        RowId, RowJob, TxCommand, TxEngine, FIRST_GENERATOR_ROW, FIRST_GENERATOR_SEQUENCE,
    },
    trigger_host::{
        Effect, EffectKind, LoggingKind, LoggingRequest, ScriptRequest, TriggerHost, TxOutcome,
    },
    tx_service::StartGate,
};

/// Logging requests the UI may leave unconsumed; further ones are dropped.
pub const LOGGING_QUEUE_LIMIT: usize = 8;

/// Bounded queue of logging requests from the worker to the UI thread.
pub type LoggingQueue = Arc<Mutex<VecDeque<LoggingRequest>>>;

/// Script requests the UI may leave unconsumed; further ones are dropped.
pub const SCRIPT_QUEUE_LIMIT: usize = 8;

/// Bounded queue of script requests from the worker to the UI thread.
pub type ScriptQueue = Arc<Mutex<VecDeque<ScriptRequest>>>;

/// The Send row a job reference names.
#[must_use]
pub fn row_of(job: TxJobRef) -> RowId {
    RowId::from(job.0)
}

/// The job reference of a Send row, if the row id fits the reference.
#[must_use]
pub fn job_ref_of(row: RowId) -> Option<TxJobRef> {
    u32::try_from(row).ok().map(TxJobRef)
}

/// Applies the drained effects: TX on `engine`, logging into `logging`,
/// script requests into `scripts`.
///
/// With `starts_blocked` (a Stop all or disarm was requested in this worker
/// pass) StartTx effects are rejected, so nothing transmits after a central
/// stop request. `gate` is the dispatch-time check of the application
/// service approval; a refused start is reported as rejected and never
/// reaches the engine.
#[allow(clippy::too_many_arguments)] // Flat worker context, one call site.
pub fn dispatch(
    host: &mut TriggerHost,
    effects: Vec<Effect>,
    engine: &mut TxEngine,
    registry: &JobRegistry,
    logging: &LoggingQueue,
    scripts: &ScriptQueue,
    starts_blocked: bool,
    gate: &mut dyn StartGate,
    now: Duration,
) {
    for effect in effects {
        match effect.kind {
            EffectKind::StartTx(job) => start_tx(
                host,
                effect,
                job,
                engine,
                registry,
                starts_blocked,
                gate,
                now,
            ),
            EffectKind::StopTx(job) => stop_tx(host, effect, job, engine, registry, now),
            EffectKind::StartLogging => forward(host, effect, LoggingKind::Start, logging),
            EffectKind::StopLogging => forward(host, effect, LoggingKind::Stop, logging),
            EffectKind::InvokeScript(script) => {
                let request = ScriptRequest {
                    origin: effect.origin,
                    script,
                };
                forward_script(host, request, scripts);
            }
        }
    }
}

fn forward(host: &mut TriggerHost, effect: Effect, kind: LoggingKind, logging: &LoggingQueue) {
    let request = LoggingRequest {
        origin: effect.origin,
        kind,
    };
    let mut queue = logging.lock().unwrap_or_else(PoisonError::into_inner);
    if queue.len() >= LOGGING_QUEUE_LIMIT {
        drop(queue);
        host.logging_dropped(request);
    } else {
        queue.push_back(request);
        drop(queue);
        host.logging_forwarded();
    }
}

fn forward_script(host: &mut TriggerHost, request: ScriptRequest, scripts: &ScriptQueue) {
    let mut queue = scripts.lock().unwrap_or_else(PoisonError::into_inner);
    if queue.len() >= SCRIPT_QUEUE_LIMIT {
        drop(queue);
        host.script_dropped(request);
    } else {
        queue.push_back(request);
        drop(queue);
        host.script_forwarded();
    }
}

/// What a job reference names.
enum Job {
    /// A row of the Transmit widget.
    Row(RowJob),
    /// A row of an Interactive Generator.
    Frame(Box<StartMessage>),
    /// A sequence of an Interactive Generator.
    Sequence(Box<SequenceDefinition>),
}

/// Reads a definition only if the table is not stale before the read and
/// still not stale after it. An edit that is not published yet means the
/// table may hold an old definition, and an edit bumped between the first
/// check and the read would otherwise go unnoticed. Returns `None` when
/// stale, `Some(None)` when the row does not exist. `between` runs after the
/// first check and before the read (a test hook; a no-op in production).
fn fresh_definition<D: Clone>(
    table: &JobTable<D>,
    row: RowId,
    between: impl FnOnce(),
) -> Option<Option<D>> {
    if table.is_stale() {
        return None;
    }
    between();
    let definition = table.get(row);
    if table.is_stale() {
        return None;
    }
    Some(definition)
}

/// The job a start would run now with its label, see [`fresh_definition`].
#[allow(clippy::type_complexity)] // Named by the one caller.
fn fresh_job(registry: &JobRegistry, row: RowId) -> Option<Option<(String, Result<Job, String>)>> {
    if row >= FIRST_GENERATOR_ROW {
        let definition = fresh_definition(&registry.generators, row, || {})?;
        return Some(definition.map(|definition| {
            let label = generator_label(&definition);
            let job = match definition.job {
                GeneratorJob::Row { start, .. } => start.map(Job::Frame),
                GeneratorJob::Sequence(start) => start.map(Job::Sequence),
            };
            (label, job)
        }));
    }
    let definition = fresh_definition(&registry.rows, row, || {})?;
    Some(definition.map(|definition| {
        let label = format!("Send row \"{}\"", definition.name);
        (label, definition.job.map(Job::Row))
    }))
}

fn generator_label(definition: &GeneratorDefinition) -> String {
    let kind = match definition.job {
        GeneratorJob::Row { .. } => "row",
        GeneratorJob::Sequence(_) => "sequence",
    };
    format!("Generator {kind} \"{}\"", definition.name)
}

/// Number of a generator sequence, as its runs carry it.
fn sequence_number(row: RowId) -> Option<u32> {
    let number = row.checked_sub(FIRST_GENERATOR_SEQUENCE)?;
    u32::try_from(number).ok()
}

/// Label of a row without a definition.
fn unnamed(row: RowId) -> String {
    if row >= FIRST_GENERATOR_SEQUENCE {
        "Generator sequence".to_owned()
    } else if row >= FIRST_GENERATOR_ROW {
        "Generator row".to_owned()
    } else {
        format!("Send row #{row}")
    }
}

#[allow(clippy::too_many_arguments)] // Flat worker context.
fn start_tx(
    host: &mut TriggerHost,
    effect: Effect,
    job: TxJobRef,
    engine: &mut TxEngine,
    registry: &JobRegistry,
    starts_blocked: bool,
    gate: &mut dyn StartGate,
    now: Duration,
) {
    let row = row_of(job);
    let Some(fetched) = fresh_job(registry, row) else {
        host.report_tx(effect.origin, &unnamed(row), &TxOutcome::RefusedStale);
        return;
    };
    let Some((label, job)) = fetched else {
        let outcome = TxOutcome::RefusedMissingRow("it no longer exists".to_owned());
        host.report_tx(effect.origin, &unnamed(row), &outcome);
        return;
    };
    // The same gate as a manual Start. Never auto-arm.
    if !engine.is_armed() {
        host.report_tx(effect.origin, &label, &TxOutcome::RefusedDisarmed);
        return;
    }
    if starts_blocked {
        let outcome = TxOutcome::Rejected("Stop all was requested in this pass".to_owned());
        host.report_tx(effect.origin, &label, &outcome);
        return;
    }
    if host.is_tx_paused() {
        let outcome = TxOutcome::Rejected(
            "Stop all was used; resume Start TX in the Trigger widget".to_owned(),
        );
        host.report_tx(effect.origin, &label, &outcome);
        return;
    }
    let job = match job {
        Ok(job) => job,
        Err(reason) => {
            let outcome = TxOutcome::RefusedMissingRow(format!("it cannot start ({reason})"));
            host.report_tx(effect.origin, &label, &outcome);
            return;
        }
    };
    if matches!(job, Job::Row(_)) && engine.is_running(row) {
        let outcome = TxOutcome::Rejected("already running".to_owned());
        host.report_tx(effect.origin, &label, &outcome);
        return;
    }
    // Dispatch-time check of the service approval for the row's endpoint.
    let channels = match &job {
        Job::Row(job) => Ok(vec![job_channel(job).get()]),
        Job::Frame(start) => match start.plan.channel() {
            Ok(channel) => Ok(vec![channel.get()]),
            Err(error) => Err(describe(&error)),
        },
        Job::Sequence(definition) => Ok(sequence_channels(definition)),
    };
    if let Err(reason) = channels.and_then(|channels| gate.allow(&channels)) {
        host.report_tx(effect.origin, &label, &TxOutcome::Rejected(reason));
        return;
    }
    let started = match job {
        Job::Row(job) => {
            engine.apply(TxCommand::Start { row, job }, now);
            if engine.is_running(row) {
                Ok(())
            } else {
                Err(engine
                    .row_error(row)
                    .unwrap_or_else(|| "refused by the TX engine".to_owned()))
            }
        }
        Job::Frame(start) => engine.start_frame(*start, now),
        Job::Sequence(definition) => sequence_number(row)
            .ok_or_else(|| "not a sequence".to_owned())
            .and_then(|number| engine.start_sequence(number, definition, now)),
    };
    let outcome = started.map_or_else(TxOutcome::Rejected, |()| TxOutcome::Started);
    host.report_tx(effect.origin, &label, &outcome);
}

fn stop_tx(
    host: &mut TriggerHost,
    effect: Effect,
    job: TxJobRef,
    engine: &mut TxEngine,
    registry: &JobRegistry,
    now: Duration,
) {
    let row = row_of(job);
    // Stopping is never gated and also withdraws a finished job's requests.
    // The latest known name and identity do, even if an edit is pending.
    let (label, running) = if row >= FIRST_GENERATOR_ROW {
        let definition = registry.generators.get(row);
        let running = match (&definition, sequence_number(row)) {
            (_, Some(number)) => engine.stop_sequence(number, now),
            (Some(definition), None) => match definition.job {
                GeneratorJob::Row { key: Some(key), .. } => engine.stop_frame(key),
                _ => false,
            },
            (None, None) => false,
        };
        (definition.as_ref().map(generator_label), running)
    } else {
        let running = engine.is_running(row);
        engine.apply(TxCommand::Stop(row), now);
        let definition = registry.rows.get(row);
        (
            definition.map(|definition| format!("Send row \"{}\"", definition.name)),
            running,
        )
    };
    let label = label.unwrap_or_else(|| unnamed(row));
    let outcome = if running {
        TxOutcome::Stopped
    } else {
        TxOutcome::NotRunning
    };
    host.report_tx(effect.origin, &label, &outcome);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        send_engine::{RowDefinition, TriggerJobs},
        send_model::SendRow,
        trigger_host::ActionOrigin,
    };
    use canexus_core::trigger::{ScriptId, TriggerId};
    use std::collections::BTreeMap;

    fn origin() -> ActionOrigin {
        ActionOrigin {
            trigger: TriggerId(1),
            firing: 1,
            at: Duration::ZERO,
        }
    }

    fn effect(kind: EffectKind) -> Effect {
        Effect {
            origin: origin(),
            kind,
        }
    }

    fn registry_with_row(id: RowId) -> JobRegistry {
        let row = SendRow::new_frame(id);
        let job: RowJob = row.build_job().expect("example row is valid");
        let mut map = BTreeMap::new();
        map.insert(
            id,
            RowDefinition {
                name: row.name,
                job: Ok(job),
            },
        );
        let jobs = TriggerJobs::default();
        assert!(jobs.rows.replace(map, jobs.rows.mark_edited()));
        Arc::new(jobs)
    }

    struct AllowAll;

    impl StartGate for AllowAll {
        fn allow(&mut self, _channels: &[u32]) -> Result<(), String> {
            Ok(())
        }
    }

    struct DenyAll;

    impl StartGate for DenyAll {
        fn allow(&mut self, _channels: &[u32]) -> Result<(), String> {
            Err("not approved by the application service".to_owned())
        }
    }

    fn logging() -> LoggingQueue {
        Arc::new(Mutex::new(VecDeque::new()))
    }

    #[test]
    fn start_is_refused_while_disarmed_and_never_arms() {
        let mut host = TriggerHost::new();
        let mut engine = TxEngine::new();
        let registry = registry_with_row(1);
        let effects = vec![effect(EffectKind::StartTx(TxJobRef(1)))];
        dispatch(
            &mut host,
            effects,
            &mut engine,
            &registry,
            &logging(),
            &ScriptQueue::default(),
            false,
            &mut AllowAll,
            Duration::ZERO,
        );
        assert!(!engine.is_armed() && !engine.is_running(1));
        assert_eq!(host.status().actions.tx_refused_disarmed, 1);
        assert!(engine.step(Duration::from_secs(1), 16).is_empty());
    }

    #[test]
    fn start_is_rejected_when_the_service_gate_denies_it() {
        let mut host = TriggerHost::new();
        let mut engine = TxEngine::new();
        let registry = registry_with_row(1);
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        let effects = vec![effect(EffectKind::StartTx(TxJobRef(1)))];
        dispatch(
            &mut host,
            effects,
            &mut engine,
            &registry,
            &logging(),
            &ScriptQueue::default(),
            false,
            &mut DenyAll,
            Duration::ZERO,
        );
        assert!(!engine.is_running(1));
        assert_eq!(host.status().actions.tx_rejected, 1);
        assert_eq!(host.status().actions.tx_started, 0);
    }

    #[test]
    fn armed_start_runs_and_stop_is_ungated() {
        let mut host = TriggerHost::new();
        let mut engine = TxEngine::new();
        let registry = registry_with_row(1);
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        let start = vec![effect(EffectKind::StartTx(TxJobRef(1)))];
        dispatch(
            &mut host,
            start,
            &mut engine,
            &registry,
            &logging(),
            &ScriptQueue::default(),
            false,
            &mut AllowAll,
            Duration::ZERO,
        );
        assert!(engine.is_running(1));
        assert_eq!(host.status().actions.tx_started, 1);
        // Disarmed engines still stop.
        engine.apply(TxCommand::Arm(false), Duration::ZERO);
        let stop = vec![effect(EffectKind::StopTx(TxJobRef(1)))];
        dispatch(
            &mut host,
            stop,
            &mut engine,
            &registry,
            &logging(),
            &ScriptQueue::default(),
            false,
            &mut AllowAll,
            Duration::ZERO,
        );
        assert!(!engine.is_running(1));
        let stats = host.status().actions;
        assert_eq!(stats.tx_started, 1);
        assert_eq!(stats.tx_stop_not_running, 1, "disarm already stopped it");
    }

    #[test]
    fn missing_row_is_refused_and_counted() {
        let mut host = TriggerHost::new();
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        let registry = registry_with_row(1);
        let start = vec![effect(EffectKind::StartTx(TxJobRef(99)))];
        dispatch(
            &mut host,
            start,
            &mut engine,
            &registry,
            &logging(),
            &ScriptQueue::default(),
            false,
            &mut AllowAll,
            Duration::ZERO,
        );
        assert_eq!(host.status().actions.tx_refused_missing_row, 1);
        assert!(!engine.is_running(99));
    }

    #[test]
    fn logging_requests_are_forwarded_with_a_bound() {
        let mut host = TriggerHost::new();
        let mut engine = TxEngine::new();
        let registry = registry_with_row(1);
        let queue = logging();
        let effects: Vec<Effect> = (0..LOGGING_QUEUE_LIMIT + 3)
            .map(|_| effect(EffectKind::StartLogging))
            .collect();
        dispatch(
            &mut host,
            effects,
            &mut engine,
            &registry,
            &queue,
            &ScriptQueue::default(),
            false,
            &mut AllowAll,
            Duration::ZERO,
        );
        assert_eq!(queue.lock().unwrap().len(), LOGGING_QUEUE_LIMIT);
        let stats = host.status().actions;
        assert_eq!(stats.logging_forwarded, LOGGING_QUEUE_LIMIT as u64);
        assert_eq!(stats.dropped, 3);
    }

    #[test]
    fn script_requests_are_forwarded_with_a_bound() {
        let mut host = TriggerHost::new();
        let mut engine = TxEngine::new();
        let registry = registry_with_row(1);
        let scripts = ScriptQueue::default();
        let effects: Vec<Effect> = (0..SCRIPT_QUEUE_LIMIT + 2)
            .map(|_| effect(EffectKind::InvokeScript(ScriptId(4))))
            .collect();
        dispatch(
            &mut host,
            effects,
            &mut engine,
            &registry,
            &logging(),
            &scripts,
            false,
            &mut AllowAll,
            Duration::ZERO,
        );
        let queued = scripts.lock().unwrap();
        assert_eq!(queued.len(), SCRIPT_QUEUE_LIMIT);
        assert!(queued.iter().all(|request| request.script == ScriptId(4)));
        drop(queued);
        let stats = host.status().actions;
        assert_eq!(stats.scripts_forwarded, SCRIPT_QUEUE_LIMIT as u64);
        assert_eq!(stats.dropped, 2);
        // Nothing else ran: no TX started and no logging was forwarded.
        assert_eq!((stats.tx_started, stats.logging_forwarded), (0, 0));
    }

    #[test]
    fn job_references_map_to_row_ids() {
        assert_eq!(row_of(TxJobRef(7)), 7);
        assert_eq!(job_ref_of(7), Some(TxJobRef(7)));
        assert_eq!(job_ref_of(u64::from(u32::MAX) + 1), None);
    }

    #[test]
    fn an_unpublished_edit_makes_the_registry_stale_and_starts_are_refused() {
        let mut host = TriggerHost::new();
        let mut engine = TxEngine::new();
        engine.apply(TxCommand::Arm(true), Duration::ZERO);
        let registry = registry_with_row(1);
        registry.rows.mark_edited();
        assert!(registry.rows.is_stale());
        let effects = vec![effect(EffectKind::StartTx(TxJobRef(1)))];
        dispatch(
            &mut host,
            effects,
            &mut engine,
            &registry,
            &logging(),
            &ScriptQueue::default(),
            false,
            &mut AllowAll,
            Duration::ZERO,
        );
        assert!(!engine.is_running(1));
        assert!(engine.step(Duration::from_secs(1), 16).is_empty());
        assert_eq!(host.status().actions.tx_refused_stale, 1);
        // Publishing the current generation clears the condition.
        let generation = registry.rows.mark_edited();
        assert!(registry.rows.replace(BTreeMap::new(), generation));
        assert!(!registry.rows.is_stale());
    }

    #[test]
    fn an_edit_between_the_check_and_the_read_is_refused_as_stale() {
        let registry = registry_with_row(1);
        assert!(fresh_definition(&registry.rows, 1, || {}).is_some());
        let bumped = fresh_definition(&registry.rows, 1, || {
            registry.rows.mark_edited();
        });
        assert!(bumped.is_none(), "a bump after the first check is stale");
    }
}
