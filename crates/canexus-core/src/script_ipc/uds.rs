//! Reading diagnostic requests of approved scripts (REQ-SCR-005, DEV-DEC-116).
//!
//! `canexus.read_did` and `canexus.read_dtcs` hand one request to the
//! measurement host, which runs ISO-TP and UDS for it. A script needs the same
//! approval as for `canexus.send`. Only the two reading services exist here;
//! nothing a script passes can turn into a state-changing one.

use super::transmit::{can_id, ScriptTxAction};
use super::Binding;
use crate::can::CanId;
use crate::uds::{Nrc, ReadDtc, Request};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

/// Longest wait of one query; the script asks again.
const POLL_WAIT: Duration = Duration::from_millis(100);
/// Longest wait for the first frame of an answer.
const MAX_TIMEOUT_MS: u32 = 60_000;

/// How a request ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UdsAnswer {
    /// Bytes from the service identifier on, positive or negative.
    Response(Vec<u8>),
    /// There is no usable answer, for this reason.
    Failed(String),
    /// The host dropped the request: Stop all, disarm or measurement end.
    Stopped,
}

#[derive(Debug, Default)]
struct Shared {
    answer: Mutex<Option<UdsAnswer>>,
    changed: Condvar,
}

impl Shared {
    fn set(&self, answer: UdsAnswer) {
        let mut slot = self.answer.lock().unwrap_or_else(PoisonError::into_inner);
        slot.get_or_insert(answer);
        self.changed.notify_all();
    }
}

/// Connects the two sides of a new request.
#[must_use]
pub fn uds_link() -> (UdsWait, UdsReply) {
    let shared = Arc::<Shared>::default();
    (UdsWait(Arc::clone(&shared)), UdsReply(shared))
}

/// Script side of one request.
#[derive(Clone, Debug)]
pub struct UdsWait(Arc<Shared>);

impl UdsWait {
    /// Waits up to `limit` for the end of the request.
    #[must_use]
    pub fn wait(&self, limit: Duration) -> Option<UdsAnswer> {
        let slot = self.0.answer.lock().unwrap_or_else(PoisonError::into_inner);
        let (slot, _) = self
            .0
            .changed
            .wait_timeout_while(slot, limit, |slot| slot.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        slot.clone()
    }
}

/// Host side of one request. Dropping it on any path tells the script that
/// the request was stopped.
#[derive(Debug)]
pub struct UdsReply(Arc<Shared>);

impl UdsReply {
    /// The final answer of the ECU, from its service identifier on.
    pub fn answer(self, response: Vec<u8>) {
        self.0.set(UdsAnswer::Response(response));
    }

    /// There is no usable answer, for the reason in `text`.
    pub fn fail(self, text: String) {
        self.0.set(UdsAnswer::Failed(text));
    }
}

impl Drop for UdsReply {
    fn drop(&mut self) {
        self.0.set(UdsAnswer::Stopped);
    }
}

/// One validated reading request for the transmit engine.
#[derive(Debug)]
pub struct ScriptUds {
    /// Identifier the ECU listens to.
    pub request_id: CanId,
    /// Identifier the ECU answers with.
    pub response_id: CanId,
    /// Send CAN FD frames.
    pub fd: bool,
    /// ReadDataByIdentifier or ReadDTCInformation.
    pub request: Request,
    /// Longest wait for the first frame of the answer.
    pub timeout: Duration,
    /// Link to the waiting script.
    pub reply: UdsReply,
}

/// The request a script waits for.
#[derive(Debug, Default)]
pub(super) struct Waiting(Option<UdsWait>);

/// What a script may read.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Read {
    Did(u16),
    /// Trouble codes with one of these status bits.
    Dtcs(u8),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StartParams {
    channel: Option<String>,
    request_id: u32,
    response_id: u32,
    extended: bool,
    fd: bool,
    read: Read,
    timeout_ms: u32,
}

impl Binding {
    /// Queues a request. The script asks for its answer with `poll_uds`.
    pub(super) fn start_uds(&self, params: &StartParams) -> Result<(), &'static str> {
        let request_id = can_id(params.request_id, params.extended)?;
        let response_id = can_id(params.response_id, params.extended)?;
        if request_id == response_id || !(1..=MAX_TIMEOUT_MS).contains(&params.timeout_ms) {
            return Err("invalid_params");
        }
        let (channel, endpoint) = self.transmit_route(params.channel.as_deref())?;
        // Held until the request is queued: one at a time.
        let mut waiting = self.uds.lock().map_err(|_| "unavailable")?;
        if waiting.0.is_some() {
            return Err("uds_busy");
        }
        let (wait, reply) = uds_link();
        self.submit(
            channel,
            endpoint,
            ScriptTxAction::Uds(ScriptUds {
                request_id,
                response_id,
                fd: params.fd,
                request: match params.read {
                    Read::Did(did) => Request::ReadDataByIdentifier { dids: vec![did] },
                    Read::Dtcs(mask) => Request::ReadDtcInformation(ReadDtc::ByStatusMask { mask }),
                },
                timeout: Duration::from_millis(params.timeout_ms.into()),
                reply,
            }),
        )?;
        waiting.0 = Some(wait);
        Ok(())
    }

    /// The answer, or `done: false` after a short wait.
    pub(super) fn poll_uds(&self) -> Result<Value, &'static str> {
        let waiting = {
            let waiting = self.uds.lock().map_err(|_| "unavailable")?;
            waiting.0.clone().ok_or("invalid_params")?
        };
        let Some(answer) = waiting.wait(POLL_WAIT) else {
            return Ok(json!({"done": false}));
        };
        self.uds.lock().map_err(|_| "unavailable")?.0 = None;
        match answer {
            UdsAnswer::Response(response) => {
                let nrc = match response[..] {
                    [0x7f, _, code] => Some(code),
                    _ => None,
                };
                Ok(json!({
                    "done": true,
                    "response": response,
                    "nrc": nrc,
                    "error": nrc.map(|code| format!("{:?}", Nrc::from_code(code))),
                }))
            }
            UdsAnswer::Failed(text) => Ok(json!({"done": true, "failed": text})),
            UdsAnswer::Stopped => Err("tx_stopped"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_end_of_a_request_counts() {
        let (wait, reply) = uds_link();
        assert_eq!(wait.wait(Duration::ZERO), None);
        reply.answer(vec![0x62]);
        assert_eq!(
            wait.wait(Duration::ZERO),
            Some(UdsAnswer::Response(vec![0x62]))
        );
        let (wait, reply) = uds_link();
        reply.fail("why".into());
        assert_eq!(
            wait.wait(Duration::ZERO),
            Some(UdsAnswer::Failed("why".into()))
        );
        let (wait, reply) = uds_link();
        drop(reply);
        assert_eq!(wait.wait(Duration::ZERO), Some(UdsAnswer::Stopped));
    }

    #[test]
    fn a_script_can_only_name_the_reading_services() {
        let params = |read: Value| {
            serde_json::from_value::<StartParams>(json!({
                "channel": null, "request_id": 0x7e0, "response_id": 0x7e8,
                "extended": false, "fd": false, "read": read, "timeout_ms": 1000,
            }))
        };
        assert!(params(json!({"did": 0xf190})).is_ok());
        assert!(params(json!({"dtcs": 0xff})).is_ok());
        for other in [
            json!({"raw": [0x11, 0x01]}),
            json!({"did": [0x2e]}),
            json!({"did": 0xf190, "data": [1]}),
            json!([0x2e, 0xf1, 0x90, 1]),
        ] {
            assert!(params(other.clone()).is_err(), "{other}");
        }
    }
}
