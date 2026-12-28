//! Events of protocol modules for scripts (DEV-042, DEV-DEC-110).
//!
//! The passive collectors recognize them; this only describes them for
//! `canexus.on_uds`, `canexus.on_uds_unanswered`, `canexus.on_canopen_state`,
//! `canexus.on_canopen_emergency` and `canexus.on_canopen_sdo`.

use crate::uds_capture::{Completed, Listener};
use canexus_core::can::CanFrame;
use canexus_core::event::{EventDirection, Observed};
use canexus_core::script_ipc::ScriptStatus;
use canexus_core::uds::codec::Nrc;
use canexus_plugin_canopen::canopen::{emergency_description, sdo, Heartbeat};
use canexus_plugin_canopen::monitor::changes::{Change, Changes, Report};
use canexus_plugin_canopen::monitor::transactions::Outcome;
use canexus_plugin_canopen::observer::Networks;
use canexus_plugin_uds::names::Label;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// Hands UDS exchanges that are over to the scripts of a measurement.
pub fn uds_listener(status: &Arc<ScriptStatus>) -> Listener {
    let status = Arc::clone(status);
    Box::new(move |completed| {
        if status.has_listeners() {
            let channel = completed.exchange.route.channel;
            let kind = match completed.exchange.result {
                Some(_) => "uds",
                None => "uds_unanswered",
            };
            let fits = status.push_module_event(channel, kind, exchange(completed));
            debug_assert!(fits, "ISO-TP limits the payloads");
        }
    })
}

fn exchange(completed: &Completed<'_>) -> Map<String, Value> {
    let exchange = completed.exchange;
    let (name, did) = match exchange.request {
        Label::Service { name, did, .. } => (Some(name), did),
        _ => (None, None),
    };
    let nrc = match exchange.result {
        Some(Label::Negative(_, code)) => Some(code),
        _ => None,
    };
    let value = json!({
        "request_id": exchange.route.request.raw(),
        "response_id": (!exchange.route.is_functional()).then(|| exchange.route.response.raw()),
        "extended": exchange.route.request.is_extended(),
        "service": completed.service,
        "name": name,
        "did": did,
        "request": completed.request.map(hex),
        "response": completed.response.map(hex),
        "nrc": nrc,
        "error": nrc.map(|code| format!("{:?}", Nrc::from_code(code))),
        "pending": exchange.pending,
        "duration_ns": exchange.elapsed_ns,
        "timestamp_ns": completed.timestamp.elapsed_ns(),
    });
    object(value)
}

/// Hands state changes, emergencies and SDO transfers of CANopen nodes to the
/// scripts.
pub struct CanopenEvents {
    status: Arc<ScriptStatus>,
    changes: Changes,
}

impl CanopenEvents {
    pub fn new(status: &Arc<ScriptStatus>) -> Self {
        Self {
            status: Arc::clone(status),
            changes: Changes::default(),
        }
    }

    /// Consumes ordered frames after `networks` saw them.
    pub fn observe(&mut self, networks: &Networks, events: &[Observed<CanFrame>]) {
        let status = &self.status;
        // Followed without a script too, so the state before is known later.
        self.changes.observe(networks, events, |change| {
            if status.has_listeners() {
                let (kind, data) = canopen(&change);
                let fits = status.push_module_event(change.channel, kind, data);
                debug_assert!(fits, "the contents of a transfer are limited");
            }
        });
    }
}

fn canopen(change: &Change) -> (&'static str, Map<String, Value>) {
    let name = |direction| match direction {
        EventDirection::Rx => "rx",
        EventDirection::Tx => "tx",
    };
    let direction = name(change.direction);
    let node = change.node.get();
    let timestamp = change.timestamp.elapsed_ns();
    match &change.report {
        Report::State { old, new } => (
            "canopen_state",
            object(json!({
                "node": node,
                "old": old.map(state),
                "new": state(*new),
                "direction": direction,
                "timestamp_ns": timestamp,
            })),
        ),
        Report::Emergency(emergency) => (
            "canopen_emergency",
            object(json!({
                "node": node,
                "code": emergency.code,
                "name": emergency_description(emergency.code),
                "register": emergency.register,
                "data": hex(&emergency.manufacturer),
                "direction": direction,
                "timestamp_ns": timestamp,
            })),
        ),
        Report::Transfer(transfer) => {
            let (data, size, abort) = match &transfer.outcome {
                Outcome::Completed { data, size } => (data.as_deref().map(hex), *size, None),
                Outcome::Aborted { code, by } => (None, None, Some((*code, *by))),
            };
            let value = json!({
                "node": node,
                "index": transfer.object.index,
                "subindex": transfer.object.subindex,
                "operation": match transfer.operation {
                    sdo::Direction::Upload => "read",
                    sdo::Direction::Download => "write",
                },
                "data": data,
                "size": size,
                "abort": abort.map(|(code, _)| code),
                "error": abort
                    .map(|(code, _)| sdo::abort_description(code).unwrap_or("Unknown abort code")),
                "aborted_by": abort.map(|(_, by)| match by {
                    sdo::Side::Client => "client",
                    sdo::Side::Server => "node",
                }),
                "duration_ns": transfer.duration_ns,
                "direction": name(transfer.direction),
                "timestamp_ns": timestamp,
            });
            ("canopen_sdo", object(value))
        }
    }
}

const fn state(heartbeat: Heartbeat) -> &'static str {
    match heartbeat {
        Heartbeat::BootUp => "boot_up",
        Heartbeat::Stopped => "stopped",
        Heartbeat::Operational => "operational",
        Heartbeat::PreOperational => "pre_operational",
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("callers pass an object literal"),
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
