//! Virtual UDS server for tests and simulation.
//!
//! It maps one request message to the ordered list of response messages the
//! server would send, including simulated NRC 0x78 chains. It owns no clock;
//! the test harness decides when each message is delivered.

use std::time::Duration;

use super::codec::{sid, DtcRecord, Nrc, SessionType, SUPPRESS_POSITIVE_RESPONSE};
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

/// Virtual ECU diagnostic server.
pub struct VirtualServer {
    config: ServerConfig,
    session: SessionType,
    reset_count: u32,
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
        }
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
        match service {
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
