//! Virtual UDS server for tests and simulation.
//!
//! It maps one request message to the ordered list of response messages the
//! server would send, including simulated NRC 0x78 chains. It owns no clock;
//! the test harness decides when each message is delivered.

use std::time::Duration;

use super::codec::{
    sid, DtcRecord, Nrc, RoutineControlType, SessionType, SUPPRESS_POSITIVE_RESPONSE,
};
use super::DEFAULT_MAX_PAYLOAD;

/// Write policy for a data identifier.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DidAccess {
    ReadOnly,
    Writable {
        /// Writes outside the extended session get NRC 0x7F.
        extended_only: bool,
    },
}

/// One simulated data identifier. Writes must keep the data length.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DidEntry {
    pub did: u16,
    pub data: Vec<u8>,
    pub access: DidAccess,
}

/// Static server behavior.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerConfig {
    pub dids: Vec<DidEntry>,
    pub dtcs: Vec<DtcRecord>,
    pub status_availability_mask: u8,
    pub p2: Duration,
    pub p2_star: Duration,
    /// Responses longer than this become NRC 0x14.
    pub max_response: usize,
    /// For each listed SID, number of NRC 0x78 messages sent before the answer.
    pub pending: Vec<(u8, u8)>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            dids: Vec::new(),
            dtcs: Vec::new(),
            status_availability_mask: 0xff,
            p2: Duration::from_millis(50),
            p2_star: Duration::from_millis(5000),
            max_response: DEFAULT_MAX_PAYLOAD,
            pending: Vec::new(),
        }
    }
}

/// Deterministic test key algorithm: `(requestSeed level, seed) -> key`.
pub type KeyAlgorithm = Box<dyn Fn(u8, &[u8]) -> Vec<u8> + Send>;

/// SecurityAccess behavior of the virtual server (REQ-SIM-001).
///
/// The key algorithm is supplied by the test; nothing secret is built in.
pub struct SecurityConfig {
    /// Supported requestSeed levels (odd) with the fixed seed returned for each.
    pub levels: Vec<(u8, Vec<u8>)>,
    pub key_algorithm: KeyAlgorithm,
    /// Wrong keys tolerated before NRC 0x36 and the lockout; at least 1.
    pub max_attempts: u8,
    /// Lockout duration. Seed requests inside it get NRC 0x37.
    pub delay: Duration,
    /// Allow SecurityAccess in the default session (otherwise NRC 0x7F).
    pub allow_default_session: bool,
}

impl SecurityConfig {
    /// Three attempts, 10 s delay, not allowed in the default session.
    #[must_use]
    pub fn new(levels: Vec<(u8, Vec<u8>)>, key_algorithm: KeyAlgorithm) -> Self {
        Self {
            levels,
            key_algorithm,
            max_attempts: 3,
            delay: Duration::from_secs(10),
            allow_default_session: false,
        }
    }
}

impl std::fmt::Debug for SecurityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecurityConfig")
            .field(
                "levels",
                &self.levels.iter().map(|l| l.0).collect::<Vec<_>>(),
            )
            .field("max_attempts", &self.max_attempts)
            .field("delay", &self.delay)
            .finish_non_exhaustive()
    }
}

/// One simulated routine.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoutineConfig {
    pub id: u16,
    /// Only the extended session may control it (else NRC 0x7F).
    pub extended_only: bool,
    /// requestSeed level that must be unlocked (else NRC 0x33).
    pub security_level: Option<u8>,
    /// routineStatusRecord returned by start.
    pub start_status: Vec<u8>,
    /// routineStatusRecord returned by stop.
    pub stop_status: Vec<u8>,
    /// routineStatusRecord returned by requestResults.
    pub results: Vec<u8>,
}

impl RoutineConfig {
    /// Open routine with empty records.
    #[must_use]
    pub fn new(id: u16) -> Self {
        Self {
            id,
            extended_only: false,
            security_level: None,
            start_status: Vec::new(),
            stop_status: Vec::new(),
            results: Vec::new(),
        }
    }
}

struct RoutineState {
    config: RoutineConfig,
    started: bool,
    running: bool,
}

struct SecurityState {
    config: SecurityConfig,
    unlocked: Option<u8>,
    pending: Option<u8>,
    attempts: u8,
    locked_until: Option<Duration>,
}

/// Virtual ECU diagnostic server.
pub struct VirtualServer {
    config: ServerConfig,
    session: SessionType,
    reset_count: u32,
    now: Duration,
    security: Option<SecurityState>,
    routines: Vec<RoutineState>,
    did_read_gates: Vec<(u16, u8)>,
    did_write_gates: Vec<(u16, u8)>,
    service_gates: Vec<(u8, u8)>,
}

fn negative(sid: u8, nrc: Nrc) -> Vec<u8> {
    vec![sid::NEGATIVE, sid, nrc.code()]
}

impl VirtualServer {
    /// Creates a server in the default session.
    #[must_use]
    pub fn new(config: ServerConfig) -> Self {
        Self {
            config,
            session: SessionType::Default,
            reset_count: 0,
            now: Duration::ZERO,
            security: None,
            routines: Vec::new(),
            did_read_gates: Vec::new(),
            did_write_gates: Vec::new(),
            service_gates: Vec::new(),
        }
    }

    /// Enables SecurityAccess (0x27). Starts locked.
    #[must_use]
    pub fn with_security(mut self, config: SecurityConfig) -> Self {
        self.security = Some(SecurityState {
            config,
            unlocked: None,
            pending: None,
            attempts: 0,
            locked_until: None,
        });
        self
    }

    /// Adds a routine for RoutineControl (0x31).
    #[must_use]
    pub fn with_routine(mut self, routine: RoutineConfig) -> Self {
        self.routines.push(RoutineState {
            config: routine,
            started: false,
            running: false,
        });
        self
    }

    /// Reads of `did` need the given requestSeed level unlocked (NRC 0x33).
    #[must_use]
    pub fn require_security_for_did_read(mut self, did: u16, level: u8) -> Self {
        self.did_read_gates.push((did, level));
        self
    }

    /// Writes of `did` need the given requestSeed level unlocked (NRC 0x33).
    #[must_use]
    pub fn require_security_for_did_write(mut self, did: u16, level: u8) -> Self {
        self.did_write_gates.push((did, level));
        self
    }

    /// Any request to `service` needs the level unlocked (NRC 0x33).
    #[must_use]
    pub fn require_security_for_service(mut self, service: u8, level: u8) -> Self {
        self.service_gates.push((service, level));
        self
    }

    /// Currently unlocked requestSeed level, if any.
    #[must_use]
    pub fn security_unlocked(&self) -> Option<u8> {
        self.security.as_ref().and_then(|s| s.unlocked)
    }

    /// Handles a request at monotonic time `now` (used for lockout delays).
    /// Time never moves backwards; earlier values are ignored.
    pub fn handle_at(&mut self, request: &[u8], now: Duration) -> Vec<Vec<u8>> {
        self.now = self.now.max(now);
        self.handle(request)
    }

    fn lock_security(&mut self) {
        if let Some(sec) = self.security.as_mut() {
            sec.unlocked = None;
            sec.pending = None;
        }
    }

    fn is_unlocked(&self, level: u8) -> bool {
        self.security_unlocked() == Some(level)
    }

    /// Current diagnostic session.
    #[must_use]
    pub fn session(&self) -> SessionType {
        self.session
    }

    /// Number of ECU resets performed.
    #[must_use]
    pub fn reset_count(&self) -> u32 {
        self.reset_count
    }

    /// Current data of a DID.
    #[must_use]
    pub fn did_data(&self, did: u16) -> Option<&[u8]> {
        self.config
            .dids
            .iter()
            .find(|entry| entry.did == did)
            .map(|entry| entry.data.as_slice())
    }

    /// Remaining stored DTCs.
    #[must_use]
    pub fn dtcs(&self) -> &[DtcRecord] {
        &self.config.dtcs
    }

    /// Handles one request and returns messages in transmission order.
    /// Uses the last time given to `handle_at`; a security lockout delay only
    /// expires through `handle_at` with a later time.
    /// An empty vector means that nothing is sent. Never panics.
    pub fn handle(&mut self, request: &[u8]) -> Vec<Vec<u8>> {
        let Some(&service) = request.first() else {
            return Vec::new();
        };
        let count = self
            .config
            .pending
            .iter()
            .find(|(s, _)| *s == service)
            .map_or(0, |(_, n)| *n);
        // After NRC 0x78 the final response is mandatory, even with suppressPosRsp.
        let result = self.dispatch(service, request, count == 0);
        let mut out: Vec<Vec<u8>> = Vec::new();
        // The pending chain is only emitted for requests that passed validation.
        if result.is_ok() {
            for _ in 0..count {
                out.push(negative(service, Nrc::ResponsePending));
            }
        }
        out.extend(match result {
            Ok(Some(positive)) if positive.len() > self.config.max_response => {
                Some(negative(service, Nrc::ResponseTooLong))
            }
            Ok(positive) => positive,
            Err(nrc) => Some(negative(service, nrc)),
        });
        out
    }

    /// Returns `Ok(None)` for a suppressed positive response.
    fn dispatch(
        &mut self,
        service: u8,
        request: &[u8],
        allow_suppress: bool,
    ) -> Result<Option<Vec<u8>>, Nrc> {
        let positive = service.wrapping_add(sid::POSITIVE_OFFSET);
        let suppress = allow_suppress
            && request
                .get(1)
                .is_some_and(|b| b & SUPPRESS_POSITIVE_RESPONSE != 0);
        let sub = request.get(1).map(|b| b & 0x7f);
        if service != sid::SECURITY_ACCESS {
            if let Some((_, level)) = self.service_gates.iter().find(|(s, _)| *s == service) {
                if !self.is_unlocked(*level) {
                    return Err(Nrc::SecurityAccessDenied);
                }
            }
        }
        match service {
            sid::SECURITY_ACCESS => self.security_access(positive, request).map(Some),
            sid::ROUTINE_CONTROL => self.routine_control(positive, request).map(Some),
            sid::SESSION_CONTROL => {
                let Some(sub) = sub else {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                };
                let session = SessionType::from_code(sub);
                if !matches!(
                    session,
                    SessionType::Default | SessionType::Programming | SessionType::Extended
                ) {
                    return Err(Nrc::SubFunctionNotSupported);
                }
                let [_, _] = request else {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                };
                if session != self.session {
                    self.lock_security();
                }
                self.session = session;
                let p2 = u16::try_from(self.config.p2.as_millis()).unwrap_or(u16::MAX);
                let p2s = u16::try_from(self.config.p2_star.as_millis() / 10).unwrap_or(u16::MAX);
                let mut reply = vec![positive, session.code()];
                reply.extend_from_slice(&p2.to_be_bytes());
                reply.extend_from_slice(&p2s.to_be_bytes());
                Ok((!suppress).then_some(reply))
            }
            sid::ECU_RESET => {
                let Some(code) = sub else {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                };
                if !(1..=3).contains(&code) {
                    return Err(Nrc::SubFunctionNotSupported);
                }
                let [_, _] = request else {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                };
                self.session = SessionType::Default;
                self.lock_security();
                self.reset_count = self.reset_count.saturating_add(1);
                Ok((!suppress).then(|| vec![positive, code]))
            }
            sid::TESTER_PRESENT => {
                if sub.is_none() {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                }
                if sub != Some(0) {
                    return Err(Nrc::SubFunctionNotSupported);
                }
                let [_, _] = request else {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                };
                Ok((!suppress).then(|| vec![positive, 0]))
            }
            sid::READ_DID => self.read_did(positive, request).map(Some),
            sid::WRITE_DID => self.write_did(positive, request).map(Some),
            sid::READ_DTC => {
                self.read_dtc(positive, request, sub)
                    .map(|reply| if suppress { None } else { reply })
            }
            sid::CLEAR_DTC => {
                let [_, a, b, c] = request else {
                    return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
                };
                let group = u32::from_be_bytes([0, *a, *b, *c]);
                if group == 0x00ff_ffff {
                    self.config.dtcs.clear();
                } else if self.config.dtcs.iter().any(|d| d.code == group) {
                    self.config.dtcs.retain(|d| d.code != group);
                } else {
                    return Err(Nrc::RequestOutOfRange);
                }
                Ok(Some(vec![positive]))
            }
            _ => Err(Nrc::ServiceNotSupported),
        }
    }

    fn security_access(&mut self, positive: u8, request: &[u8]) -> Result<Vec<u8>, Nrc> {
        let now = self.now;
        let session = self.session;
        let Some(sec) = self.security.as_mut() else {
            return Err(Nrc::ServiceNotSupported);
        };
        let [_, sub, rest @ ..] = request else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        if session == SessionType::Default && !sec.config.allow_default_session {
            return Err(Nrc::ServiceNotSupportedInActiveSession);
        }
        if sub & SUPPRESS_POSITIVE_RESPONSE != 0 {
            return Err(Nrc::SubFunctionNotSupported);
        }
        let sub = *sub;
        if !sub.is_multiple_of(2) {
            let seed = sec
                .config
                .levels
                .iter()
                .find(|(l, _)| *l == sub)
                .map(|(_, seed)| seed.clone())
                .ok_or(Nrc::SubFunctionNotSupported)?;
            let _ = rest; // securityAccessDataRecord is accepted and ignored.
            match sec.locked_until {
                Some(until) if now < until => return Err(Nrc::RequiredTimeDelayNotExpired),
                Some(_) => {
                    sec.locked_until = None;
                    sec.attempts = 0;
                }
                None => {}
            }
            let mut reply = vec![positive, sub];
            if sec.unlocked == Some(sub) {
                reply.resize(2 + seed.len(), 0);
            } else {
                sec.pending = Some(sub);
                reply.extend_from_slice(&seed);
            }
            Ok(reply)
        } else {
            if rest.is_empty() {
                return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
            }
            let level = sub.wrapping_sub(1);
            let seed = sec
                .config
                .levels
                .iter()
                .find(|(l, _)| *l == level)
                .map(|(_, seed)| seed.clone())
                .ok_or(Nrc::SubFunctionNotSupported)?;
            if sec.pending.take() != Some(level) {
                return Err(Nrc::RequestSequenceError);
            }
            if sec.locked_until.is_some_and(|until| now < until) {
                return Err(Nrc::RequiredTimeDelayNotExpired);
            }
            if (sec.config.key_algorithm)(level, &seed) == rest {
                sec.unlocked = Some(level);
                sec.attempts = 0;
                return Ok(vec![positive, sub]);
            }
            sec.attempts = sec.attempts.saturating_add(1);
            if sec.attempts >= sec.config.max_attempts.max(1) {
                sec.locked_until = Some(now.saturating_add(sec.config.delay));
                Err(Nrc::ExceededNumberOfAttempts)
            } else {
                Err(Nrc::InvalidKey)
            }
        }
    }

    fn routine_control(&mut self, positive: u8, request: &[u8]) -> Result<Vec<u8>, Nrc> {
        let [_, sub, hi, lo, _option @ ..] = request else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        let control = RoutineControlType::from_code(*sub);
        if matches!(control, RoutineControlType::Other(_)) {
            return Err(Nrc::SubFunctionNotSupported);
        }
        let id = u16::from_be_bytes([*hi, *lo]);
        let session = self.session;
        let unlocked = self.security_unlocked();
        let routine = self
            .routines
            .iter_mut()
            .find(|r| r.config.id == id)
            .ok_or(Nrc::RequestOutOfRange)?;
        if routine.config.extended_only && session != SessionType::Extended {
            return Err(Nrc::ServiceNotSupportedInActiveSession);
        }
        if routine
            .config
            .security_level
            .is_some_and(|level| unlocked != Some(level))
        {
            return Err(Nrc::SecurityAccessDenied);
        }
        let status = match control {
            RoutineControlType::Start => {
                routine.started = true;
                routine.running = true;
                &routine.config.start_status
            }
            RoutineControlType::Stop => {
                if !routine.running {
                    return Err(Nrc::RequestSequenceError);
                }
                routine.running = false;
                &routine.config.stop_status
            }
            _ => {
                if !routine.started {
                    return Err(Nrc::RequestSequenceError);
                }
                &routine.config.results
            }
        };
        let mut reply = vec![positive, control.code(), *hi, *lo];
        reply.extend_from_slice(status);
        Ok(reply)
    }

    fn read_did(&self, positive: u8, request: &[u8]) -> Result<Vec<u8>, Nrc> {
        let body = &request[1..];
        if body.is_empty() || !body.len().is_multiple_of(2) {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        }
        let mut reply = vec![positive];
        for pair in body.as_chunks::<2>().0 {
            let did = u16::from_be_bytes(*pair);
            let entry = self
                .config
                .dids
                .iter()
                .find(|e| e.did == did)
                .ok_or(Nrc::RequestOutOfRange)?;
            if let Some((_, level)) = self.did_read_gates.iter().find(|(d, _)| *d == did) {
                if !self.is_unlocked(*level) {
                    return Err(Nrc::SecurityAccessDenied);
                }
            }
            reply.extend_from_slice(&did.to_be_bytes());
            reply.extend_from_slice(&entry.data);
            if reply.len() > self.config.max_response {
                return Err(Nrc::ResponseTooLong);
            }
        }
        Ok(reply)
    }

    fn write_did(&mut self, positive: u8, request: &[u8]) -> Result<Vec<u8>, Nrc> {
        let [_, hi, lo, data @ ..] = request else {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        };
        if data.is_empty() {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        }
        let did = u16::from_be_bytes([*hi, *lo]);
        let session = self.session;
        let gate = self
            .did_write_gates
            .iter()
            .find(|(d, _)| *d == did)
            .map(|(_, level)| *level);
        let unlocked = gate.is_none_or(|level| self.is_unlocked(level));
        let entry = self
            .config
            .dids
            .iter_mut()
            .find(|e| e.did == did)
            .ok_or(Nrc::RequestOutOfRange)?;
        match entry.access {
            DidAccess::ReadOnly => return Err(Nrc::RequestOutOfRange),
            DidAccess::Writable { extended_only }
                if extended_only && session != SessionType::Extended =>
            {
                return Err(Nrc::ServiceNotSupportedInActiveSession);
            }
            DidAccess::Writable { .. } => {}
        }
        if !unlocked {
            return Err(Nrc::SecurityAccessDenied);
        }
        if data.len() != entry.data.len() {
            return Err(Nrc::IncorrectMessageLengthOrInvalidFormat);
        }
        entry.data.copy_from_slice(data);
        Ok(vec![positive, *hi, *lo])
    }

    fn read_dtc(
        &self,
        positive: u8,
        request: &[u8],
        sub: Option<u8>,
    ) -> Result<Option<Vec<u8>>, Nrc> {
        let mask = self.config.status_availability_mask;
        let list = |filter: Option<u8>| {
            let mut reply = vec![positive, sub.unwrap_or(0), mask];
            for dtc in &self.config.dtcs {
                if filter.is_none_or(|m| dtc.status & m & mask != 0) {
                    reply.extend_from_slice(&dtc.code.to_be_bytes()[1..]);
                    reply.push(dtc.status);
                }
            }
            reply
        };
        match (sub, request) {
            (Some(0x01), [_, _, m]) => {
                let count = self
                    .config
                    .dtcs
                    .iter()
                    .filter(|d| d.status & m & mask != 0)
                    .count();
                let count = u16::try_from(count).unwrap_or(u16::MAX);
                let mut reply = vec![positive, 0x01, mask, 0x01];
                reply.extend_from_slice(&count.to_be_bytes());
                Ok(Some(reply))
            }
            (Some(0x02), [_, _, m]) => Ok(Some(list(Some(*m)))),
            (Some(0x0a), [_, _]) => Ok(Some(list(None))),
            (Some(0x01 | 0x02 | 0x0a), _) => Err(Nrc::IncorrectMessageLengthOrInvalidFormat),
            (None, _) => Err(Nrc::IncorrectMessageLengthOrInvalidFormat),
            _ => Err(Nrc::SubFunctionNotSupported),
        }
    }
}
