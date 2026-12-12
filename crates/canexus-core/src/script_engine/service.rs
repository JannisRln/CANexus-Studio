//! Project-scoped orchestration of the existing CPython supervisor.
//!
//! The measurement host must hold ingress until grouped activation succeeds.
//! No application service lock may be held while calling this module.

use super::{
    preparation::{PreparationPhase, PreparationRevision, PrepareLaunch},
    LaunchApproval, ScriptEngine, ScriptError, ScriptState, TestLaunch, MAX_SCRIPT_SESSIONS,
};
use crate::{
    app_service::{AppService, ProjectHandle, SessionHandle},
    project_path::ProjectPathContext,
    script_ipc::ScriptAccess,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex, Weak},
};

/// A single owner-resolved worker binding for an exact measurement session.
pub struct PreparedActivation {
    pub id: u64,
    pub revision: PreparationRevision,
    pub access: ScriptAccess,
}

/// A failed transaction never opens the shared worker activation latch.
#[derive(Debug)]
pub enum GroupActivationError {
    InvalidGroup,
    Worker {
        id: u64,
        error: ScriptError,
        cleanup: Vec<(u64, ScriptError)>,
    },
}

/// A required worker cannot be skipped; an optional worker needs explicit disable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptPolicy {
    Required,
    Optional,
}

/// Measurement preparation status of a registered script.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Readiness {
    Pending,
    Preparing,
    Ready,
    Failed,
    Disabled,
}

#[derive(Clone, Copy)]
struct Entry {
    policy: ScriptPolicy,
    started: bool,
    state: Readiness,
}

/// Host-facing failures; the original worker error remains available.
#[derive(Debug)]
pub enum ScriptServiceError {
    InvalidState,
    InvalidScope,
    Capacity,
    Duplicate,
    UnknownScript,
    Required,
    NotReady(Vec<u64>),
    Worker(ScriptError),
    Activation(GroupActivationError),
}

// Track the exact live manual measurement identity, including the desktop's
// separate capture AppService, without retaining its owner.
struct ManualMeasurement {
    project: ProjectHandle,
    session: SessionHandle,
    application: Weak<Mutex<AppService>>,
}

impl ManualMeasurement {
    fn matches(&self, access: &ScriptAccess) -> bool {
        access.project == self.project
            && access.session == Some(self.session)
            && self.application.ptr_eq(&Arc::downgrade(&access.service))
    }
}

/// Owns the script supervisor for a single live project instance.
///
/// The caller owns this service on its control worker and retains it across
/// measurement restarts. The project configuration must register every enabled
/// script before preparation. This is not a capture provider or TX scheduler.
pub struct ScriptService {
    project: ProjectHandle,
    // Drop workers while the application service is still retained.
    engine: ScriptEngine,
    application: Arc<Mutex<AppService>>,
    entries: BTreeMap<u64, Entry>,
    manual: BTreeSet<u64>,
    manual_live: BTreeSet<u64>,
    manual_measurement: Option<ManualMeasurement>,
    active: Option<SessionHandle>,
    stopped: bool,
}

impl ScriptService {
    /// Construct an inert project service; no Python or hardware starts.
    #[must_use]
    pub fn new(project: ProjectHandle, application: Arc<Mutex<AppService>>) -> Self {
        Self {
            project,
            engine: ScriptEngine::default(),
            application,
            entries: BTreeMap::new(),
            manual: BTreeSet::new(),
            manual_live: BTreeSet::new(),
            manual_measurement: None,
            active: None,
            stopped: false,
        }
    }

    /// Register a configured measurement script before preparing it.
    pub fn register(&mut self, id: u64, policy: ScriptPolicy) -> Result<(), ScriptServiceError> {
        if self.active.is_some() || self.stopped || !self.manual_live.is_empty() {
            return Err(ScriptServiceError::InvalidState);
        }
        if self.entries.contains_key(&id) || self.manual.contains(&id) {
            return Err(ScriptServiceError::Duplicate);
        }
        if self.entries.len() + self.manual.len() >= MAX_SCRIPT_SESSIONS {
            return Err(ScriptServiceError::Capacity);
        }
        self.entries.insert(
            id,
            Entry {
                policy,
                started: false,
                state: Readiness::Pending,
            },
        );
        Ok(())
    }

    /// Bind an exact read-only capture scope selected by the trusted desktop
    /// host. The current capture worker owns a separate AppService. This
    /// compatibility bridge grants nothing and never starts a capture.
    /// Prepared measurement plans still require the primary service identity.
    /// A different live scope cannot replace one with unreclaimed workers.
    pub fn bind_manual_measurement(
        &mut self,
        access: &ScriptAccess,
    ) -> Result<(), ScriptServiceError> {
        if self.stopped || self.active.is_some() || !self.entries.is_empty() {
            return Err(ScriptServiceError::InvalidState);
        }
        let session = access.session.ok_or(ScriptServiceError::InvalidScope)?;
        if session.project() != access.project
            || (!self.manual_live.is_empty()
                && self
                    .manual_measurement
                    .as_ref()
                    .is_none_or(|bound| !bound.matches(access)))
        {
            return Err(ScriptServiceError::InvalidScope);
        }
        if access
            .service
            .lock()
            .map_err(|_| ScriptServiceError::InvalidScope)?
            .capture(session)
            .is_none()
        {
            return Err(ScriptServiceError::InvalidScope);
        }
        self.manual_measurement = Some(ManualMeasurement {
            project: access.project,
            session,
            application: Arc::downgrade(&access.service),
        });
        Ok(())
    }

    fn validate_manual(
        &self,
        id: u64,
        access: &ScriptAccess,
    ) -> Result<Option<ManualMeasurement>, ScriptServiceError> {
        if self.stopped
            || (access.session.is_some() && self.active.is_none() && !self.entries.is_empty())
        {
            return Err(ScriptServiceError::InvalidState);
        }
        // A live manual worker reserves its exact scope until its slot is
        // reclaimed, including after cancellation or measurement stop.
        if access.session.is_some()
            && !self.manual_live.is_empty()
            && self
                .manual_measurement
                .as_ref()
                .is_none_or(|bound| !bound.matches(access))
        {
            return Err(ScriptServiceError::InvalidScope);
        }
        let primary = access.project == self.project
            && Arc::ptr_eq(&access.service, &self.application)
            && access
                .session
                .is_none_or(|session| session.project() == self.project)
            && self
                .active
                .is_none_or(|active| access.session.is_none_or(|session| session == active));
        let attached = self.entries.is_empty()
            && self.active.is_none()
            && self
                .manual_measurement
                .as_ref()
                .is_some_and(|bound| bound.matches(access));
        if !primary && !attached {
            return Err(ScriptServiceError::InvalidScope);
        }
        if self.entries.contains_key(&id) || self.manual.contains(&id) {
            return Err(ScriptServiceError::Duplicate);
        }
        if self.entries.len() + self.manual.len() >= MAX_SCRIPT_SESSIONS {
            return Err(ScriptServiceError::Capacity);
        }
        Ok(access.session.map(|session| ManualMeasurement {
            project: access.project,
            session,
            application: Arc::downgrade(&access.service),
        }))
    }

    fn retain_manual(&mut self, id: u64, measurement: Option<ManualMeasurement>) {
        self.manual.insert(id);
        if let Some(measurement) = measurement {
            self.manual_live.insert(id);
            self.manual_measurement = Some(measurement);
        }
    }

    /// Launch an explicitly approved manual SDK script using the same project
    /// identity, application service and worker budget as prepared scripts.
    pub fn start_sdk(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
        access: ScriptAccess,
    ) -> Result<u32, ScriptServiceError> {
        let measurement = self.validate_manual(id, &access)?;
        let pid = self
            .engine
            .start_sdk(id, project, script, interpreter, approval, access)
            .map_err(ScriptServiceError::Worker)?;
        self.retain_manual(id, measurement);
        Ok(pid)
    }

    /// Discover or run test functions through the same bounded supervisor.
    pub fn start_tests(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
        launch: TestLaunch,
    ) -> Result<u32, ScriptServiceError> {
        let measurement = self.validate_manual(id, &launch.access)?;
        let pid = self
            .engine
            .start_tests(id, project, script, interpreter, approval, launch)
            .map_err(ScriptServiceError::Worker)?;
        self.retain_manual(id, measurement);
        Ok(pid)
    }

    /// Poll one worker on the control thread, enforcing its lifecycle fences.
    pub fn poll(&mut self, id: u64) -> Result<ScriptState, ScriptError> {
        self.engine.poll(id)
    }

    /// Cancel one worker without stopping capture or other workers.
    pub fn stop(&mut self, id: u64) -> Result<ScriptState, ScriptError> {
        self.engine.stop(id)
    }

    /// Reclaim a finished manual or test worker. Prepared workers remain
    /// registered until the measurement plan is reset.
    pub fn remove_manual(&mut self, id: u64) -> Result<(), ScriptServiceError> {
        if !self.manual.contains(&id) {
            return Err(ScriptServiceError::UnknownScript);
        }
        self.engine.remove(id).map_err(ScriptServiceError::Worker)?;
        self.manual.remove(&id);
        if self.manual_live.remove(&id) && self.manual_live.is_empty() {
            self.manual_measurement = None;
        }
        Ok(())
    }

    /// Launch authorized preparation for an already registered script.
    pub fn prepare(
        &mut self,
        id: u64,
        project: &ProjectPathContext,
        script: &str,
        interpreter: &Path,
        approval: LaunchApproval,
        launch: PrepareLaunch,
    ) -> Result<u32, ScriptServiceError> {
        if self.active.is_some() || self.stopped {
            return Err(ScriptServiceError::InvalidState);
        }
        if launch.access.project != self.project
            || !Arc::ptr_eq(&launch.access.service, &self.application)
        {
            return Err(ScriptServiceError::InvalidScope);
        }
        let entry = self
            .entries
            .get_mut(&id)
            .ok_or(ScriptServiceError::UnknownScript)?;
        if entry.started || entry.state == Readiness::Disabled {
            return Err(ScriptServiceError::InvalidState);
        }
        match self
            .engine
            .prepare(id, project, script, interpreter, approval, launch)
        {
            Ok(pid) => {
                entry.started = true;
                entry.state = Readiness::Preparing;
                Ok(pid)
            }
            Err(error) => {
                entry.state = Readiness::Failed;
                Err(ScriptServiceError::Worker(error))
            }
        }
    }

    /// Explicitly exclude an optional script before measurement activation.
    pub fn disable_optional(&mut self, id: u64) -> Result<(), ScriptServiceError> {
        if self.active.is_some() || self.stopped {
            return Err(ScriptServiceError::InvalidState);
        }
        let entry = self
            .entries
            .get_mut(&id)
            .ok_or(ScriptServiceError::UnknownScript)?;
        if entry.policy == ScriptPolicy::Required {
            return Err(ScriptServiceError::Required);
        }
        if entry.started {
            self.engine.stop(id).map_err(ScriptServiceError::Worker)?;
        }
        entry.state = Readiness::Disabled;
        Ok(())
    }

    /// Refresh preparation snapshots on the control worker.
    pub fn readiness(&mut self) -> Vec<(u64, Readiness)> {
        for (&id, entry) in &mut self.entries {
            if !entry.started || entry.state == Readiness::Disabled {
                continue;
            }
            if self.active.is_some() {
                continue;
            }
            entry.state = match self.engine.poll(id) {
                Ok(ScriptState::Running) => match self.engine.preparation_status(id) {
                    Ok(Some(status)) => match status.phase {
                        PreparationPhase::Preparing => Readiness::Preparing,
                        PreparationPhase::Ready => Readiness::Ready,
                        _ => Readiness::Failed,
                    },
                    _ => Readiness::Failed,
                },
                _ => Readiness::Failed,
            };
        }
        self.entries
            .iter()
            .map(|(&id, entry)| (id, entry.state))
            .collect()
    }

    /// Refuse activation until every non-disabled script is Ready and bound
    /// exactly once to the owner's current session. Ingress must still be held.
    pub fn activate(
        &mut self,
        session: SessionHandle,
        requests: Vec<PreparedActivation>,
    ) -> Result<(), ScriptServiceError> {
        if self.active.is_some() || self.stopped {
            return Err(ScriptServiceError::InvalidState);
        }
        if session.project() != self.project {
            return Err(ScriptServiceError::InvalidScope);
        }
        let blocked: Vec<_> = self
            .readiness()
            .into_iter()
            .filter_map(|(id, state)| {
                (!matches!(state, Readiness::Ready | Readiness::Disabled)).then_some(id)
            })
            .collect();
        if !blocked.is_empty() {
            return Err(ScriptServiceError::NotReady(blocked));
        }
        let enabled = self
            .entries
            .values()
            .filter(|entry| entry.state == Readiness::Ready)
            .count();
        if requests.len() != enabled
            || requests.iter().enumerate().any(|(index, request)| {
                request.access.session != Some(session)
                    || request.access.project != self.project
                    || !Arc::ptr_eq(&request.access.service, &self.application)
                    || self
                        .entries
                        .get(&request.id)
                        .is_none_or(|entry| entry.state != Readiness::Ready)
                    || requests[..index].iter().any(|prior| prior.id == request.id)
            })
        {
            return Err(ScriptServiceError::InvalidScope);
        }
        if self
            .application
            .lock()
            .map_err(|_| ScriptServiceError::InvalidScope)?
            .capture(session)
            .is_none()
        {
            return Err(ScriptServiceError::InvalidScope);
        }
        if let Err(error) = self.engine.activate_prepared_group(requests) {
            self.stopped = true;
            return Err(ScriptServiceError::Activation(error));
        }
        self.active = Some(session);
        Ok(())
    }

    /// Drive independent process lifetimes without controlling acquisition.
    pub fn poll_all(&mut self) -> Vec<(u64, Result<ScriptState, ScriptError>)> {
        self.engine.poll_all()
    }

    /// Stop all workers independently; caller revokes native jobs in the
    /// application service first. The measurement itself is not stopped here.
    pub fn stop_all(&mut self) -> Vec<(u64, Result<ScriptState, ScriptError>)> {
        self.active = None;
        self.stopped = true;
        self.engine.stop_all()
    }

    /// Read bounded worker output, diagnostics and test snapshots.
    #[must_use]
    pub fn engine(&self) -> &ScriptEngine {
        &self.engine
    }

    /// Reclaim finished slots before registering the next measurement plan.
    /// A draining or unreaped process prevents reuse, not capacity expansion.
    pub fn reset(&mut self) -> Result<(), ScriptServiceError> {
        if !self.stopped {
            return Err(ScriptServiceError::InvalidState);
        }
        for (&id, entry) in &mut self.entries {
            if entry.started {
                self.engine.remove(id).map_err(ScriptServiceError::Worker)?;
                entry.started = false;
            }
        }
        let manual: Vec<_> = self.manual.iter().copied().collect();
        for id in manual {
            self.remove_manual(id)?;
        }
        self.entries.clear();
        self.manual_measurement = None;
        self.stopped = false;
        Ok(())
    }
}
