//! Experimental contract of Trace observers in plugins (REQ-TRACE-074).
//!
//! A plugin says what frames mean to its protocol in the same terms as the
//! built-in [`Observer`](crate::observer::Observer)s: a name, a role, a
//! status, optionally a symbol and one line of text. Unlike a Trace View
//! column, the answer may depend on earlier frames, for example whether a
//! response belongs to a request. The host therefore hands over the frames of
//! the stream in order and says when it is interrupted.
//!
//! Calls run through the ordinary command dispatcher on the owner worker,
//! never while rendering or capturing. The host draws the result, chooses all
//! colors and lets the user switch the observer off. This is not a frozen SDK
//! or ABI.

use serde::Deserialize;

use super::{
    panel::{self, live_manifest},
    wire, CommandBinding, Error as HostError, Handle, Host, ServiceAccess,
};
use crate::{
    app_service::ProjectHandle,
    can::CanFrame,
    event::Observed,
    observer::{Info, Meaning, Name, Role, Status, Symbol, MAX_FORMATTED_NAME},
};

/// Descriptor schema revision understood by this host.
pub const TRACE_OBSERVER_SCHEMA_VERSION: u16 = 1;
/// Optional plugin action returning the descriptor; no request bytes.
pub const DESCRIBE_ACTION: &str = "trace_observer.describe";
/// Plugin action telling what a batch of frames means.
pub const OBSERVE_ACTION: &str = "trace_observer.observe";
/// Upper bound of a descriptor reply, independent of the manifest.
pub const MAX_DESCRIPTOR_BYTES: usize = 4096;
/// Frames of one request.
pub const MAX_FRAMES: usize = 64;
const FLAG_BYTES: usize = 4;
/// Request size a provider must accept: flags, header and [`MAX_FRAMES`]
/// CAN FD frames.
pub const MAX_REQUEST_BYTES: usize =
    FLAG_BYTES + wire::HEADER_BYTES + MAX_FRAMES * (wire::RECORD_BYTES + 64);
/// Request flag: the first frame does not follow the last one of the previous
/// request. Frames are missing in between, or the position has jumped.
pub const FLAG_RESTART: u32 = 1;
pub const MAX_NAME: usize = MAX_FORMATTED_NAME;
/// Longest line of text on the content of a frame.
pub const MAX_TEXT: usize = 256;
const MAX_TITLE: usize = 64;
const MAX_DESCRIPTION: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Host(HostError),
    WrongProject,
    /// The describe or observe action is missing or its bounds do not fit.
    InvalidAction,
    InvalidSchema,
    IncompatibleSchema(u16),
    /// Reading frames needs the declared `receive_capture` capability.
    MissingCapability,
    /// The descriptor belongs to another plugin instance.
    Unbound,
    /// No frames or too many frames.
    InvalidRequest,
    InvalidReply,
}

impl From<HostError> for Error {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

impl From<panel::Error> for Error {
    fn from(error: panel::Error) -> Self {
        match error {
            panel::Error::Host(error) => Self::Host(error),
            panel::Error::WrongProject => Self::WrongProject,
            _ => Self::InvalidSchema,
        }
    }
}

/// Validated description of the observer of one live plugin instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Descriptor {
    origin: (ProjectHandle, Handle),
    plugin_id: String,
    title: String,
    description: String,
}

/// What the plugin says about one frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observation {
    pub name: String,
    pub role: Role,
    pub status: Status,
    pub symbol: Option<Symbol>,
    /// One line on the content of the frame.
    pub text: Option<String>,
}

impl Observation {
    /// The same in the terms of every observer. The name is copied, so that it
    /// outlives a lock around this observation.
    #[must_use]
    pub fn meaning(&self) -> Meaning<'static> {
        Meaning {
            name: Name::format(format_args!("{}", self.name)),
            role: self.role,
            status: self.status,
            symbol: self.symbol,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDescriptor {
    schema_version: u16,
    title: String,
    description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    frames: Vec<RawObservation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawObservation {
    index: usize,
    name: String,
    role: Role,
    #[serde(default = "neutral")]
    status: Status,
    #[serde(default)]
    symbol: Option<Symbol>,
    #[serde(default)]
    text: Option<String>,
}

const fn neutral() -> Status {
    Status::Neutral
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

/// Request bytes: flags (u32), then one CXB2 CAN chunk. A stream can mix
/// sources, so the chunk header names none.
fn request(restart: bool, frames: &[Observed<CanFrame>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAX_REQUEST_BYTES);
    let flags = if restart { FLAG_RESTART } else { 0 };
    out.extend_from_slice(&flags.to_le_bytes());
    let count = frames.len() as u32;
    wire::Header {
        transport: wire::TRANSPORT_CAN,
        ..wire::Header::default()
    }
    .write(&mut out, count, 0, count);
    for frame in frames {
        wire::write_event(&mut out, frame);
    }
    out
}

/// One entry per requested frame. Any flaw rejects the whole reply, so nothing
/// is attributed to the wrong frame.
fn parse(bytes: &[u8], frames: usize) -> Result<Vec<Option<Observation>>, Error> {
    let reply: Reply = serde_json::from_slice(bytes).map_err(|_| Error::InvalidReply)?;
    let mut found = vec![None; frames];
    let mut next = 0;
    for raw in reply.frames {
        let valid = raw.index >= next
            && raw.index < frames
            && valid_text(&raw.name, MAX_NAME)
            && raw
                .text
                .as_deref()
                .is_none_or(|text| valid_text(text, MAX_TEXT));
        if !valid {
            return Err(Error::InvalidReply);
        }
        next = raw.index + 1;
        found[raw.index] = Some(Observation {
            name: raw.name,
            role: raw.role,
            status: raw.status,
            symbol: raw.symbol,
            text: raw.text,
        });
    }
    Ok(found)
}

impl Descriptor {
    /// Explicit owner operation. Returns `Ok(None)` when the plugin offers no
    /// observer; an invalid descriptor is an error and contributes nothing.
    pub fn query(
        host: &mut Host<'_>,
        service: &mut dyn ServiceAccess,
        instance: Handle,
    ) -> Result<Option<Self>, Error> {
        let project = host.project;
        let manifest = live_manifest(host, service, project, instance)?;
        let declared = |id| {
            manifest
                .actions
                .iter()
                .find(|action| action.id == id)
                .copied()
        };
        let Some(action) = declared(DESCRIBE_ACTION) else {
            return Ok(None);
        };
        if action.max_request_bytes != 0
            || action.max_reply_bytes == 0
            || action.max_reply_bytes > MAX_DESCRIPTOR_BYTES
            || declared(OBSERVE_ACTION).is_none_or(|observe| {
                observe.max_request_bytes < MAX_REQUEST_BYTES || observe.max_reply_bytes == 0
            })
        {
            return Err(Error::InvalidAction);
        }
        if !manifest.capabilities.receive_capture {
            return Err(Error::MissingCapability);
        }
        let mut bytes = vec![0; action.max_reply_bytes];
        let size = host.invoke_command(
            service,
            CommandBinding {
                instance,
                plugin_id: manifest.id,
                action,
            },
            &[],
            &mut bytes,
        )?;
        let raw: RawDescriptor =
            serde_json::from_slice(&bytes[..size]).map_err(|_| Error::InvalidSchema)?;
        if raw.schema_version != TRACE_OBSERVER_SCHEMA_VERSION {
            return Err(Error::IncompatibleSchema(raw.schema_version));
        }
        if !valid_text(&raw.title, MAX_TITLE) || !valid_text(&raw.description, MAX_DESCRIPTION) {
            return Err(Error::InvalidSchema);
        }
        Ok(Some(Self {
            origin: (project, instance),
            plugin_id: manifest.id.to_owned(),
            title: raw.title,
            description: raw.description,
        }))
    }

    /// The ID is that of the plugin.
    #[must_use]
    pub fn info(&self) -> Info<'_> {
        Info {
            id: &self.plugin_id,
            title: &self.title,
            description: &self.description,
        }
    }

    /// Asks what at most [`MAX_FRAMES`] frames mean. Consecutive calls pass
    /// the stream in order; `restart` says that `frames` does not continue it.
    /// Returns one entry per frame, `None` for one the plugin does not know.
    pub fn observe(
        &self,
        host: &mut Host<'_>,
        service: &mut dyn ServiceAccess,
        restart: bool,
        frames: &[Observed<CanFrame>],
    ) -> Result<Vec<Option<Observation>>, Error> {
        let (project, instance) = self.origin;
        if project != host.project {
            return Err(Error::WrongProject);
        }
        if frames.is_empty() || frames.len() > MAX_FRAMES {
            return Err(Error::InvalidRequest);
        }
        let manifest = live_manifest(host, service, project, instance)?;
        if manifest.id != self.plugin_id {
            return Err(Error::Unbound);
        }
        if !manifest.capabilities.receive_capture {
            return Err(Error::MissingCapability);
        }
        let action = manifest
            .actions
            .iter()
            .find(|action| action.id == OBSERVE_ACTION)
            .copied()
            .ok_or(Error::InvalidAction)?;
        let mut bytes = vec![0; action.max_reply_bytes];
        let size = host.invoke_command(
            service,
            CommandBinding {
                instance,
                plugin_id: manifest.id,
                action,
            },
            &request(restart, frames),
            &mut bytes,
        )?;
        parse(&bytes[..size], frames.len())
    }
}
