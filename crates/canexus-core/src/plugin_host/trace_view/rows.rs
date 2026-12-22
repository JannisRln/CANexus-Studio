//! Plugin-computed Trace View columns (REQ-TRACE-067).
//!
//! The host asks for the values of a bounded batch of frames through the
//! ordinary command dispatcher, on the owner worker and never while
//! rendering or capturing. Rows stay host-owned: the reply holds only typed
//! cell values, in request order.

use super::{live_manifest, Catalog, Error, Source, View};
use crate::{
    can::CanFrame,
    event::Observed,
    plugin_host::{wire, Action, CommandBinding, Host, ServiceAccess},
};
use serde::{Deserialize, Serialize};

/// Plugin action computing the values of [`ValueColumn`]s.
pub const ROWS_ACTION: &str = "trace_view.rows";
pub const MAX_VALUE_COLUMNS: usize = 8;
/// Frames of one request.
pub const MAX_ROWS: usize = 64;
/// Request size a provider must accept: view ID, header and [`MAX_ROWS`]
/// CAN FD frames.
pub const MAX_ROWS_REQUEST_BYTES: usize =
    2 + 128 + wire::HEADER_BYTES + MAX_ROWS * (wire::RECORD_BYTES + 64);
/// Longest text value or invalid reason.
pub const MAX_VALUE_TEXT: usize = 256;
const MAX_UNIT: usize = 16;
const MAX_DECIMALS: u8 = 9;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueKind {
    Boolean,
    Integer,
    Number,
    Text,
}

impl ValueKind {
    /// Whether values line up by digit.
    #[must_use]
    pub const fn numeric(self) -> bool {
        matches!(self, Self::Integer | Self::Number)
    }
}

/// A typed column whose values the plugin computes per frame. The host
/// formats them, so the unit and decimals never change the value.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ValueColumn {
    pub id: String,
    pub kind: ValueKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Displayed decimals of a `number`; the shortest exact form otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u8>,
}

impl ValueColumn {
    pub(super) fn valid(&self) -> bool {
        crate::plugin_package::valid_id(&self.id)
            && self
                .unit
                .as_deref()
                .is_none_or(|unit| super::valid_text(unit) && unit.len() <= MAX_UNIT)
            && self
                .decimals
                .is_none_or(|count| self.kind == ValueKind::Number && count <= MAX_DECIMALS)
    }
}

/// One cell of a plugin column.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// The column does not apply to the frame.
    Missing,
    Boolean(bool),
    Integer(i128),
    Number(f64),
    Text(String),
    /// The column applies, but the frame does not yield a valid value.
    Invalid(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    rows: Vec<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invalid {
    invalid: String,
}

fn valid_value_text(text: &str) -> bool {
    text.len() <= MAX_VALUE_TEXT && !text.chars().any(char::is_control)
}

fn value(kind: ValueKind, cell: serde_json::Value) -> Option<Value> {
    use serde_json::Value as Json;
    match (kind, cell) {
        (_, Json::Null) => Some(Value::Missing),
        (_, cell @ Json::Object(_)) => serde_json::from_value::<Invalid>(cell)
            .ok()
            .map(|cell| cell.invalid)
            .filter(|reason| !reason.trim().is_empty() && valid_value_text(reason))
            .map(Value::Invalid),
        (ValueKind::Boolean, Json::Bool(value)) => Some(Value::Boolean(value)),
        (ValueKind::Integer, Json::Number(number)) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from))
            .map(Value::Integer),
        (ValueKind::Number, Json::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(Value::Number),
        (ValueKind::Text, Json::String(text)) if valid_value_text(&text) => Some(Value::Text(text)),
        _ => None,
    }
}

/// Request bytes: view ID (u16 length and UTF-8), then one CXB2 CAN chunk.
/// A Trace can mix sources, so the chunk header names none.
fn request(view: &str, rows: &[Observed<CanFrame>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAX_ROWS_REQUEST_BYTES);
    out.extend_from_slice(&(view.len() as u16).to_le_bytes());
    out.extend_from_slice(view.as_bytes());
    let count = rows.len() as u32;
    wire::Header {
        transport: wire::TRANSPORT_CAN,
        ..wire::Header::default()
    }
    .write(&mut out, count, 0, count);
    for row in rows {
        wire::write_event(&mut out, row);
    }
    out
}

/// The declared rows action, when its bounds fit the contract.
pub(super) fn rows_action<'a>(actions: &[Action<'a>]) -> Option<Action<'a>> {
    actions
        .iter()
        .find(|action| action.id == ROWS_ACTION)
        .copied()
        .filter(|action| {
            action.max_request_bytes >= MAX_ROWS_REQUEST_BYTES && action.max_reply_bytes > 0
        })
}

impl View {
    /// Plugin-computed columns, in the cell order of a rows reply.
    pub fn value_columns(&self) -> impl Iterator<Item = &ValueColumn> {
        self.columns
            .iter()
            .filter_map(|column| match &column.source {
                Source::Value(value) => Some(value),
                Source::Field(_) => None,
            })
    }
}

impl Catalog {
    /// Compute the plugin columns of `view` for at most [`MAX_ROWS`] frames.
    ///
    /// This hands frame contents to the plugin. It requires the declared
    /// `receive_capture` capability; the owner must additionally hold the
    /// user's explicit consent for this activation. An invalid reply fails
    /// as a whole, so no value can be attributed to the wrong frame.
    pub fn rows(
        &self,
        host: &mut Host<'_>,
        service: &mut dyn ServiceAccess,
        view: &str,
        rows: &[Observed<CanFrame>],
    ) -> Result<Vec<Vec<Value>>, Error> {
        let (project, instance) = self.origin.ok_or(Error::Unbound)?;
        if project != host.project {
            return Err(Error::WrongProject);
        }
        let manifest = live_manifest(host, service, project, instance)?;
        if manifest.id != self.plugin_id {
            return Err(Error::Unbound);
        }
        if !manifest.capabilities.receive_capture {
            return Err(Error::MissingRowCapability);
        }
        let view = self
            .views
            .iter()
            .find(|candidate| candidate.id == view)
            .ok_or(Error::UnknownView)?;
        let kinds: Vec<_> = view.value_columns().map(|column| column.kind).collect();
        if kinds.is_empty() || rows.is_empty() || rows.len() > MAX_ROWS {
            return Err(Error::InvalidRowRequest);
        }
        let action = rows_action(manifest.actions).ok_or(Error::InvalidAction)?;
        let mut bytes = vec![0; action.max_reply_bytes];
        let size = host.invoke_command(
            service,
            CommandBinding {
                instance,
                plugin_id: manifest.id,
                action,
            },
            &request(&view.id, rows),
            &mut bytes,
        )?;
        let reply: Reply =
            serde_json::from_slice(&bytes[..size]).map_err(|_| Error::InvalidReply)?;
        if reply.rows.len() != rows.len() {
            return Err(Error::InvalidReply);
        }
        reply
            .rows
            .into_iter()
            .map(|cells| {
                if cells.len() != kinds.len() {
                    return Err(Error::InvalidReply);
                }
                kinds
                    .iter()
                    .zip(cells)
                    .map(|(&kind, cell)| value(kind, cell).ok_or(Error::InvalidReply))
                    .collect()
            })
            .collect()
    }
}
