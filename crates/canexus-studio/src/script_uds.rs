//! Diagnostic exchanges for scripts (DEV-042, DEV-DEC-110).
//!
//! The passive UDS collector recognises them; this only describes them for
//! `canexus.on_uds`.

use crate::uds_capture::{Completed, Listener};
use canexus_core::script_ipc::ScriptStatus;
use canexus_core::uds::codec::Nrc;
use canexus_plugin_uds::names::Label;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// Module name of the events in the script API.
const KIND: &str = "uds";

/// Hands completed exchanges to the scripts of a measurement.
pub fn listener(status: &Arc<ScriptStatus>) -> Listener {
    let status = Arc::clone(status);
    Box::new(move |completed| {
        if status.has_listeners() {
            let channel = completed.exchange.route.channel;
            let fits = status.push_module_event(channel, KIND, describe(completed));
            debug_assert!(fits, "ISO-TP limits the payloads");
        }
    })
}

fn describe(completed: &Completed<'_>) -> Map<String, Value> {
    let exchange = completed.exchange;
    let (name, did) = match exchange.request {
        Label::Service { name, did, .. } => (Some(name), did),
        _ => (None, None),
    };
    let nrc = match exchange.result {
        Label::Negative(_, code) => Some(code),
        _ => None,
    };
    let value = json!({
        "request_id": exchange.route.request.raw(),
        "response_id": exchange.route.response.raw(),
        "extended": exchange.route.request.is_extended(),
        "service": completed.service,
        "name": name,
        "did": did,
        "request": completed.payloads.map(|(request, _)| hex(request)),
        "response": completed.payloads.map(|(_, response)| hex(response)),
        "nrc": nrc,
        "error": nrc.map(|code| format!("{:?}", Nrc::from_code(code))),
        "pending": exchange.pending,
        "duration_ns": exchange.elapsed_ns,
        "timestamp_ns": completed.timestamp.elapsed_ns(),
    });
    match value {
        Value::Object(map) => map,
        _ => unreachable!("the literal above is an object"),
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}
