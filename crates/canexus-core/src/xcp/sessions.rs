//! Project-owned multi-ECU XCP sessions on one shared CAN host
//! (REQ-XCP-UX-002, REQ-XCP-UX-010/011/012).
//!
//! Each logical ECU has a stable, validated key, its own route reservation,
//! artifact, definitions and connection policy. Sessions are independent:
//! a timeout, reset, disconnect or artifact change of one ECU never stops,
//! fences or retargets another. Global measurement Start/Stop and Stop all
//! fan out to every session. All TX still passes the shared scheduler and
//! the host's live authorization; this type owns no worker, adapter, timer
//! or permission, and it never persists runtime state.

use std::time::Duration;

use crate::{
    can::CanFrame,
    event::Observed,
    time::TimestampOrigin,
    transmit::{RequestId, TxAuthorization, TxFailure, TxRequest, TxScheduler},
};

use super::{
    calibration::{self, TxContext},
    can_host::{self, CanHost, Dispatch, Failure, Receive, Report, SessionView},
    can_lifecycle::Timeouts,
    can_transport::CanEndpoint,
    connection_policy::{self, ConnectionSupervisor, Eligibility, PolicyConfig, Status},
    metadata::Definitions,
    supervised::{self, Step, SupervisedEndpoint},
};

/// Maximum number of logical ECUs, bounded by the host's route table.
pub const MAX_ECUS: usize = can_host::MAX_SESSIONS;

/// Maximum byte length of a logical ECU key.
pub const MAX_KEY_BYTES: usize = 64;

/// Stable logical ECU identity as stored in the project (never an address,
/// route or runtime handle). ASCII letters, digits, `_`, `-` and `.`.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct EcuKey(String);

impl EcuKey {
    pub fn new(key: &str) -> Result<Self, Error> {
        let valid = !key.is_empty()
            && key.len() <= MAX_KEY_BYTES
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
        if valid {
            Ok(Self(key.to_owned()))
        } else {
            Err(Error::InvalidKey)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Everything needed to (re)create one ECU's host owner.
#[derive(Clone, Debug)]
pub struct EcuSpec<'a> {
    pub key: EcuKey,
    pub route: CanEndpoint,
    pub artifact: &'a [u8],
    pub definitions: Definitions,
    /// Its `endpoint` field is assigned by [`Sessions::add`].
    pub calibration: calibration::Config<'a>,
    pub timeouts: Timeouts,
    pub policy: PolicyConfig,
    /// Opt-in identity check and predefined DAQ start, repeated from this
    /// configuration after every successful CONNECT of the ECU.
    pub preparation: supervised::Preparation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidKey,
    DuplicateEcu,
    UnknownEcu,
    Capacity,
    Config(connection_policy::ConfigError),
    Host(Failure),
    Session(supervised::Error),
}

impl From<supervised::Error> for Error {
    fn from(value: supervised::Error) -> Self {
        Self::Session(value)
    }
}

struct Entry<'a> {
    spec: EcuSpec<'a>,
    endpoint: u64,
    session: SupervisedEndpoint,
}

impl<'a> Entry<'a> {
    fn renewer(&self, now: Duration) -> impl FnOnce(&mut CanHost<'a>) -> Result<(), Failure> {
        let spec = self.spec.clone();
        move |host: &mut CanHost<'a>| {
            host.renew(
                spec.route,
                spec.artifact,
                spec.definitions,
                spec.calibration,
                spec.timeouts,
                now,
            )
        }
    }
}

/// Per-ECU result of a fan-out operation.
pub type EcuStep = (EcuKey, Step);

/// Independent supervised sessions sharing one host and scheduler.
#[derive(Default)]
pub struct Sessions<'a> {
    host: CanHost<'a>,
    entries: Vec<Entry<'a>>,
    next_endpoint: u64,
}

impl<'a> Sessions<'a> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            host: CanHost::new(),
            entries: Vec::new(),
            next_endpoint: 1,
        }
    }

    /// Registers one ECU. Its route must not overlap another ECU's route on
    /// the same channel. Nothing is transmitted.
    pub fn add(&mut self, mut spec: EcuSpec<'a>) -> Result<u64, Error> {
        if self.entries.iter().any(|entry| entry.spec.key == spec.key) {
            return Err(Error::DuplicateEcu);
        }
        if self.entries.len() >= MAX_ECUS {
            return Err(Error::Capacity);
        }
        let supervisor = ConnectionSupervisor::new(spec.policy).map_err(Error::Config)?;
        let preparation = spec.preparation;
        let endpoint = self.next_endpoint;
        spec.calibration.endpoint = endpoint;
        self.entries.try_reserve(1).map_err(|_| Error::Capacity)?;
        self.host
            .register(
                spec.route,
                spec.artifact,
                spec.definitions.clone(),
                spec.calibration,
                spec.timeouts,
            )
            .map_err(Error::Host)?;
        self.next_endpoint = self.next_endpoint.checked_add(1).ok_or(Error::Capacity)?;
        self.entries.push(Entry {
            spec,
            endpoint,
            session: SupervisedEndpoint::new(endpoint, supervisor).with_preparation(preparation),
        });
        Ok(endpoint)
    }

    /// Logical keys in registration order.
    pub fn keys(&self) -> impl Iterator<Item = &EcuKey> {
        self.entries.iter().map(|entry| &entry.spec.key)
    }

    pub fn endpoint(&self, key: &EcuKey) -> Option<u64> {
        self.entry(key).map(|entry| entry.endpoint)
    }

    pub fn key_of(&self, endpoint: u64) -> Option<&EcuKey> {
        self.entries
            .iter()
            .find(|entry| entry.endpoint == endpoint)
            .map(|entry| &entry.spec.key)
    }

    pub fn status(&self, key: &EcuKey) -> Option<Status> {
        self.entry(key).map(|entry| entry.session.status())
    }

    /// Preparation readiness of the ECU's current generation.
    pub fn readiness(&self, key: &EcuKey) -> Option<supervised::Readiness> {
        self.entry(key).map(|entry| entry.session.readiness())
    }

    pub fn view(&self, key: &EcuKey) -> Option<SessionView> {
        self.host.view(self.endpoint(key)?)
    }

    /// Read-only access to the shared host, e.g. for DAQ layouts.
    pub fn host(&self) -> &CanHost<'a> {
        &self.host
    }

    /// Global measurement start: opted-in sessions begin waiting for an
    /// eligible attempt; manual sessions stay disconnected.
    pub fn measurement_started(&mut self, now: Duration) -> Result<(), Error> {
        for entry in &mut self.entries {
            entry.session.measurement_started(now)?;
        }
        Ok(())
    }

    /// Global measurement stop: revoke and fence every session.
    pub fn measurement_stopped(
        &mut self,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Vec<EcuStep>, Error> {
        let mut steps = Vec::with_capacity(self.entries.len());
        for entry in &mut self.entries {
            let step = entry
                .session
                .measurement_stopped(&mut self.host, scheduler, now)?;
            steps.push((entry.spec.key.clone(), step));
        }
        Ok(steps)
    }

    /// Global Stop all: fence every session and latch suppression.
    pub fn stop_all(
        &mut self,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Vec<EcuStep>, Error> {
        let mut steps = Vec::with_capacity(self.entries.len());
        for entry in &mut self.entries {
            let step = entry.session.stop_all(&mut self.host, scheduler, now)?;
            steps.push((entry.spec.key.clone(), step));
        }
        Ok(steps)
    }

    /// Explicit Connect of one ECU.
    pub fn connect(
        &mut self,
        key: &EcuKey,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        gates: &Eligibility,
        now: Duration,
    ) -> Result<Step, Error> {
        let index = self.index(key)?;
        let renew = self.entries[index].renewer(now);
        let entry = &mut self.entries[index];
        Ok(entry
            .session
            .connect(&mut self.host, scheduler, auth, context, gates, now, renew)?)
    }

    /// Explicit Disconnect of one ECU; other sessions are unaffected.
    pub fn disconnect(
        &mut self,
        key: &EcuKey,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        context: TxContext,
        gates: &Eligibility,
        now: Duration,
    ) -> Result<Step, Error> {
        let index = self.index(key)?;
        let entry = &mut self.entries[index];
        Ok(entry
            .session
            .disconnect(&mut self.host, scheduler, auth, context, gates, now)?)
    }

    /// Passive matching traffic for one ECU (hint only).
    pub fn passive_activity(&mut self, key: &EcuKey, now: Duration) -> Result<(), Error> {
        let index = self.index(key)?;
        Ok(self.entries[index].session.passive_activity(now)?)
    }

    /// Drives host deadlines and every session once. `gates` and `context`
    /// are evaluated per ECU; a missing context makes that ECU ineligible
    /// for this step without affecting the others.
    pub fn poll(
        &mut self,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        gates: impl Fn(&EcuKey, &CanEndpoint) -> Eligibility,
        context: impl Fn(&EcuKey, u64) -> Option<TxContext>,
        now: Duration,
    ) -> Result<Vec<EcuStep>, Error> {
        for failure in self.host.tick(scheduler, now) {
            self.route_failure(&failure, now)?;
        }
        let mut steps = Vec::new();
        for index in 0..self.entries.len() {
            let renew = self.entries[index].renewer(now);
            let entry = &mut self.entries[index];
            let key = &entry.spec.key;
            let mut eligibility = gates(key, &entry.spec.route);
            let tx = context(key, entry.endpoint).unwrap_or(TxContext {
                endpoint: entry.endpoint,
                revision: 0,
                armed: false,
            });
            if tx.endpoint != entry.endpoint || !tx.armed {
                eligibility.tx_authorized = false;
            }
            let step = entry.session.drive(
                &mut self.host,
                scheduler,
                auth,
                tx,
                &eligibility,
                now,
                renew,
            )?;
            if step != Step::Idle {
                steps.push((key.clone(), step));
            }
        }
        Ok(steps)
    }

    /// Routes an original scheduler request through the host. A failure is
    /// attributed to its ECU before it is returned.
    pub fn dispatch(
        &mut self,
        request: &TxRequest,
        context: impl Fn(u64) -> Option<TxContext>,
        scheduler: &mut TxScheduler,
        auth: &TxAuthorization,
        now: Duration,
    ) -> Result<Result<Dispatch, Failure>, Error> {
        let result = self.host.dispatch(request, context, scheduler, auth, now);
        if let Err(failure) = &result {
            self.route_failure(failure, now)?;
        }
        Ok(result)
    }

    /// Routes an RX observation; session notices update their supervisor
    /// and are returned unchanged for measurement consumers.
    pub fn receive(
        &mut self,
        frame: Observed<CanFrame>,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Result<Receive, Failure>, Error> {
        let result = self.host.receive(frame, scheduler, now);
        match &result {
            Ok(Receive::Event(notice)) => self.route_notice(notice, now)?,
            Err(failure) => self.route_failure(failure, now)?,
            Ok(_) => {}
        }
        Ok(result)
    }

    /// Routes a successful adapter report and any buffered response.
    pub fn confirm(
        &mut self,
        request: RequestId,
        scheduler: &mut TxScheduler,
        now: Duration,
        at: Duration,
        origin: TimestampOrigin,
    ) -> Result<Result<Report, Failure>, Error> {
        let result = self.host.confirm(request, scheduler, now, at, origin);
        match &result {
            Ok(Report::Confirmed {
                response: Some(notice),
                ..
            }) => self.route_notice(notice, now)?,
            Err(failure) => self.route_failure(failure, now)?,
            Ok(_) => {}
        }
        Ok(result)
    }

    /// Routes a negative adapter report.
    pub fn adapter_failed(
        &mut self,
        request: RequestId,
        failure: TxFailure,
        scheduler: &mut TxScheduler,
        now: Duration,
    ) -> Result<Result<bool, Failure>, Error> {
        let endpoint = self.host.awaiting(request);
        let result = self.host.adapter_failed(request, failure, scheduler);
        match (&result, endpoint) {
            (Err(failure), _) => self.route_failure(failure, now)?,
            (Ok(true), Some(endpoint)) => {
                // The host invalidated exactly the owner awaiting this report.
                let failure = Failure {
                    endpoint: Some(endpoint),
                    error: can_host::Error::ReservedRoute,
                };
                self.route_failure(&failure, now)?;
            }
            _ => {}
        }
        Ok(result)
    }

    /// Earliest host time at which [`Self::poll`] should run again.
    pub fn next_wake(&self) -> Option<Duration> {
        let host = self.host.next_deadline();
        let sessions = self
            .entries
            .iter()
            .filter_map(|entry| entry.session.next_wake())
            .min();
        match (host, sessions) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Project close or adapter disposal: fence every owner. Supervisors
    /// are stopped as by a measurement stop.
    pub fn close(&mut self, scheduler: &mut TxScheduler, now: Duration) -> Result<(), Error> {
        self.measurement_stopped(scheduler, now)?;
        self.host.invalidate_all(scheduler);
        Ok(())
    }

    fn entry(&self, key: &EcuKey) -> Option<&Entry<'a>> {
        self.entries.iter().find(|entry| &entry.spec.key == key)
    }

    fn index(&self, key: &EcuKey) -> Result<usize, Error> {
        self.entries
            .iter()
            .position(|entry| &entry.spec.key == key)
            .ok_or(Error::UnknownEcu)
    }

    fn route_notice(&mut self, notice: &can_host::Notice, now: Duration) -> Result<(), Error> {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.endpoint == notice.endpoint)
        {
            entry.session.on_notice(notice, now)?;
        }
        Ok(())
    }

    fn route_failure(&mut self, failure: &Failure, now: Duration) -> Result<(), Error> {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| Some(entry.endpoint) == failure.endpoint)
        {
            entry.session.on_failure(failure, now)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ecu_keys_are_validated() {
        assert!(EcuKey::new("engine_ecu-1.main").is_ok());
        for bad in ["", "with space", "ümlaut", "a/b", &"x".repeat(65)] {
            assert_eq!(EcuKey::new(bad), Err(Error::InvalidKey), "{bad:?}");
        }
        assert!(EcuKey::new(&"x".repeat(64)).is_ok());
    }
}
