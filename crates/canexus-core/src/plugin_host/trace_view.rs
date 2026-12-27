//! Experimental, toolkit-neutral Trace View descriptors (REQ-TRACE-067).
//!
//! A plugin *describes* a Trace View; it never renders, owns or mutates
//! rows. The host keeps table rendering, virtualization, filtering,
//! sorting, selection, time navigation, themes, persistence and
//! authorization. Descriptors are bounded, validated against the live
//! manifest and carry only typed references to host-owned fields, typed
//! plugin-computed columns and existing bounded plugin actions. This is not
//! a frozen SDK or ABI.

mod rows;

pub use rows::{
    Value, ValueColumn, ValueKind, MAX_ROWS, MAX_ROWS_REQUEST_BYTES, MAX_VALUE_COLUMNS,
    MAX_VALUE_TEXT, ROWS_ACTION,
};

use super::{
    panel::{self, live_manifest},
    trace_observer, CommandBinding, Error as HostError, Handle, Host, ServiceAccess, Version,
};
use crate::{app_service::ProjectHandle, plugin_package::valid_id};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Descriptor schema revision understood by this host.
pub const TRACE_VIEW_SCHEMA_VERSION: u16 = 1;
/// Optional plugin action returning the descriptor; no request bytes.
pub const DESCRIBE_ACTION: &str = "trace_view.describe";
pub const MAX_TRACE_VIEWS: usize = 8;
pub const MAX_COLUMNS: usize = 24;
pub const MAX_ACTIONS: usize = 8;
/// Upper bound of a descriptor reply, independent of the manifest.
pub const MAX_DESCRIPTOR_BYTES: usize = 16 * 1024;
/// Upper bound of opaque per-instance provider settings.
pub const MAX_SETTINGS_BYTES: usize = 4096;
/// Upper bound of a context action's fixed request and declared reply.
pub const MAX_ACTION_BYTES: usize = 4096;
const MAX_TITLE: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Host(HostError),
    WrongProject,
    /// The plugin does not offer [`DESCRIBE_ACTION`] with a bounded reply.
    MissingDescribeAction,
    InvalidSchema,
    IncompatibleSchema(u16),
    InvalidView,
    InvalidColumn,
    InvalidAction,
    InvalidBinding,
    /// The catalog is not bound to this live instance or project.
    Unbound,
    UnknownView,
    UnknownAction,
    InvalidReply,
    /// Plugin-computed columns need the declared `receive_capture` capability.
    MissingRowCapability,
    /// No frames, too many frames, or a view without plugin columns.
    InvalidRowRequest,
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

/// Typed reference to a host-owned Trace field. The host decides how each
/// field is computed, formatted, filtered and sorted, and omits a field in
/// a mode where it does not apply (for example `count` in Chronological).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Field {
    Sequence,
    Time,
    Delta,
    Channel,
    Direction,
    Id,
    Name,
    Format,
    Flags,
    Dlc,
    Length,
    Data,
    Count,
    Cycle,
    Interpretation,
    Age,
    Status,
}

impl Field {
    /// Fields defined only for the Fixed (latest per identity) mode.
    #[must_use]
    pub const fn fixed_only(self) -> bool {
        matches!(self, Self::Count | Self::Cycle | Self::Age | Self::Status)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Chronological,
    Fixed,
}

/// Collapsed-row signal summary requested for the `interpretation` field.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Summary {
    None,
    #[default]
    Selected,
    All,
}

/// Where the values of a column come from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Source {
    /// A field the host computes, sorts and filters.
    Field(Field),
    /// A typed value the plugin computes per frame.
    Value(ValueColumn),
}

/// JSON form: `{"field":"name"}` or `{"value":{"id":...,"kind":...}}`, each
/// with a `title` that is optional only for host fields.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "RawColumn", into = "RawColumn")]
pub struct Column {
    pub source: Source,
    /// Header text; a host field without one uses the host label.
    pub title: Option<String>,
}

impl Column {
    /// The referenced host field, if the plugin does not compute the value.
    #[must_use]
    pub const fn field(&self) -> Option<Field> {
        match self.source {
            Source::Field(field) => Some(field),
            Source::Value(_) => None,
        }
    }

    fn applies_in(&self, mode: Mode) -> bool {
        mode == Mode::Fixed || !self.field().is_some_and(Field::fixed_only)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawColumn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    field: Option<Field>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<ValueColumn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
}

impl TryFrom<RawColumn> for Column {
    type Error = &'static str;

    fn try_from(raw: RawColumn) -> Result<Self, Self::Error> {
        let source = match (raw.field, raw.value) {
            (Some(field), None) => Source::Field(field),
            (None, Some(value)) => Source::Value(value),
            _ => return Err("a column needs exactly one of `field` and `value`"),
        };
        Ok(Self {
            source,
            title: raw.title,
        })
    }
}

impl From<Column> for RawColumn {
    fn from(column: Column) -> Self {
        let (field, value) = match column.source {
            Source::Field(field) => (Some(field), None),
            Source::Value(value) => (None, Some(value)),
        };
        Self {
            field,
            value,
            title: column.title,
        }
    }
}

/// A checked row context action. Only an explicit user request invokes it,
/// through the ordinary bounded command dispatcher; it never receives
/// capture data, raw-bus access or additional transmit authority.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContextAction {
    pub id: String,
    pub label: String,
    pub action: String,
    #[serde(default)]
    pub request: Vec<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub id: String,
    pub title: String,
    /// Revision of the opaque per-instance settings this view accepts.
    pub settings_version: u16,
    pub modes: Vec<Mode>,
    pub columns: Vec<Column>,
    #[serde(default)]
    pub summary: Summary,
    #[serde(default)]
    pub actions: Vec<ContextAction>,
}

impl View {
    /// Whether the view declares the mode.
    #[must_use]
    pub fn supports(&self, mode: Mode) -> bool {
        self.modes.contains(&mode)
    }

    /// Columns the host draws in `mode`, in descriptor order.
    pub fn columns_in(&self, mode: Mode) -> impl Iterator<Item = &Column> {
        self.columns
            .iter()
            .filter(move |column| column.applies_in(mode))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schema {
    schema_version: u16,
    views: Vec<View>,
}

fn valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_TITLE && !text.chars().any(char::is_control)
}

fn validate_view(view: &View, actions: &[super::Action<'_>]) -> Result<(), Error> {
    let modes: BTreeSet<_> = view.modes.iter().collect();
    if !valid_id(&view.id)
        || !valid_text(&view.title)
        || view.settings_version == 0
        || view.modes.is_empty()
        || modes.len() != view.modes.len()
    {
        return Err(Error::InvalidView);
    }
    let mut fields = BTreeSet::new();
    let mut values = BTreeSet::new();
    if view.columns.is_empty() || view.columns.len() > MAX_COLUMNS {
        return Err(Error::InvalidColumn);
    }
    for column in &view.columns {
        let valid = match &column.source {
            Source::Field(field) => fields.insert(*field),
            Source::Value(value) => {
                value.valid() && column.title.is_some() && values.insert(value.id.as_str())
            }
        };
        if !valid || column.title.as_deref().is_some_and(|t| !valid_text(t)) {
            return Err(Error::InvalidColumn);
        }
    }
    if values.len() > MAX_VALUE_COLUMNS {
        return Err(Error::InvalidColumn);
    }
    if !values.is_empty() && rows::rows_action(actions).is_none() {
        return Err(Error::InvalidAction);
    }
    // Every declared mode must still show at least one column.
    if view
        .modes
        .iter()
        .any(|&mode| view.columns_in(mode).next().is_none())
    {
        return Err(Error::InvalidColumn);
    }
    if view.actions.len() > MAX_ACTIONS {
        return Err(Error::InvalidAction);
    }
    let mut ids = BTreeSet::new();
    for item in &view.actions {
        let declared = actions
            .iter()
            .find(|declared| declared.id == item.action)
            .ok_or(Error::InvalidAction)?;
        if !valid_id(&item.id)
            || !ids.insert(item.id.as_str())
            || !valid_text(&item.label)
            || item.action == DESCRIBE_ACTION
            || item.action == ROWS_ACTION
            || item.action == trace_observer::DESCRIBE_ACTION
            || item.action == trace_observer::OBSERVE_ACTION
            || item.action == panel::DESCRIBE_ACTION
            || item.request.len() > MAX_ACTION_BYTES
            || item.request.len() > declared.max_request_bytes
            || declared.max_reply_bytes > MAX_ACTION_BYTES
        {
            return Err(Error::InvalidAction);
        }
    }
    Ok(())
}

/// Validate a descriptor reply against the plugin's declared actions.
pub fn validate(bytes: &[u8], actions: &[super::Action<'_>]) -> Result<Vec<View>, Error> {
    if bytes.len() > MAX_DESCRIPTOR_BYTES {
        return Err(Error::InvalidSchema);
    }
    let schema: Schema = serde_json::from_slice(bytes).map_err(|_| Error::InvalidSchema)?;
    if schema.schema_version != TRACE_VIEW_SCHEMA_VERSION {
        return Err(Error::IncompatibleSchema(schema.schema_version));
    }
    if schema.views.is_empty() || schema.views.len() > MAX_TRACE_VIEWS {
        return Err(Error::InvalidSchema);
    }
    let mut ids = BTreeSet::new();
    for view in &schema.views {
        if !ids.insert(view.id.as_str()) {
            return Err(Error::InvalidView);
        }
        validate_view(view, actions)?;
    }
    Ok(schema.views)
}

/// Validated views of one live provider instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Catalog {
    /// Exact runtime that described the views; `None` for detached catalogs.
    origin: Option<(ProjectHandle, Handle)>,
    plugin_id: String,
    plugin_version: Version,
    views: Vec<View>,
}

impl Catalog {
    /// Explicit owner operation. Returns `Ok(None)` when the plugin does not
    /// describe Trace Views at all; an invalid descriptor is an error and
    /// contributes nothing.
    pub fn query(
        host: &mut Host<'_>,
        service: &mut dyn ServiceAccess,
        instance: Handle,
    ) -> Result<Option<Self>, Error> {
        let project = host.project;
        let manifest = live_manifest(host, service, project, instance)?;
        let Some(action) = manifest
            .actions
            .iter()
            .find(|action| action.id == DESCRIBE_ACTION)
            .copied()
        else {
            return Ok(None);
        };
        if action.max_request_bytes != 0
            || action.max_reply_bytes == 0
            || action.max_reply_bytes > MAX_DESCRIPTOR_BYTES
        {
            return Err(Error::MissingDescribeAction);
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
        let views = validate(&bytes[..size], manifest.actions)?;
        if !manifest.capabilities.receive_capture
            && views
                .iter()
                .any(|view| view.value_columns().next().is_some())
        {
            return Err(Error::MissingRowCapability);
        }
        Ok(Some(Self {
            origin: Some((project, instance)),
            plugin_id: manifest.id.to_owned(),
            plugin_version: manifest.version,
            views,
        }))
    }

    /// Build a catalog from an already validated descriptor, for hosts that
    /// receive the reply through another bounded dispatcher.
    pub fn from_reply(
        plugin_id: &str,
        plugin_version: Version,
        bytes: &[u8],
        actions: &[super::Action<'_>],
    ) -> Result<Self, Error> {
        if !valid_id(plugin_id) {
            return Err(Error::InvalidSchema);
        }
        Ok(Self {
            origin: None,
            plugin_id: plugin_id.to_owned(),
            plugin_version,
            views: validate(bytes, actions)?,
        })
    }

    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    #[must_use]
    pub const fn plugin_version(&self) -> Version {
        self.plugin_version
    }

    #[must_use]
    pub fn views(&self) -> &[View] {
        &self.views
    }

    /// Explicit user request for a checked row context action. The request
    /// bytes are fixed by the validated descriptor; row data is never sent.
    /// The reply is bounded single-line text for host presentation.
    pub fn invoke(
        &self,
        host: &mut Host<'_>,
        service: &mut dyn ServiceAccess,
        view: &str,
        action: &str,
    ) -> Result<String, Error> {
        let Some((project, instance)) = self.origin else {
            return Err(Error::Unbound);
        };
        if project != host.project {
            return Err(Error::WrongProject);
        }
        let manifest = live_manifest(host, service, project, instance)?;
        if manifest.id != self.plugin_id {
            return Err(Error::Unbound);
        }
        let item = self
            .views
            .iter()
            .find(|candidate| candidate.id == view)
            .ok_or(Error::UnknownView)?
            .actions
            .iter()
            .find(|candidate| candidate.id == action)
            .ok_or(Error::UnknownAction)?;
        let declared = manifest
            .actions
            .iter()
            .find(|declared| declared.id == item.action)
            .copied()
            .filter(|declared| {
                item.request.len() <= declared.max_request_bytes
                    && declared.max_reply_bytes <= MAX_ACTION_BYTES
            })
            .ok_or(Error::InvalidAction)?;
        let mut bytes = vec![0; declared.max_reply_bytes];
        let size = host.invoke_command(
            service,
            CommandBinding {
                instance,
                plugin_id: manifest.id,
                action: declared,
            },
            &item.request,
            &mut bytes,
        )?;
        bytes.truncate(size);
        let text = String::from_utf8(bytes).map_err(|_| Error::InvalidReply)?;
        if text.chars().any(char::is_control) {
            return Err(Error::InvalidReply);
        }
        Ok(text)
    }
}

/// Persisted selection of a provider view by one Trace instance. Settings
/// are opaque to the host and preserved verbatim while the provider is
/// missing or incompatible.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub plugin_id: String,
    pub view_id: String,
    pub settings_version: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<u8>,
}

impl Binding {
    /// Bind to the current revision of a described view, without settings.
    #[must_use]
    pub fn new(catalog: &Catalog, view: &View) -> Self {
        Self {
            plugin_id: catalog.plugin_id.clone(),
            view_id: view.id.clone(),
            settings_version: view.settings_version,
            settings: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        if valid_id(&self.plugin_id)
            && valid_id(&self.view_id)
            && self.settings_version != 0
            && self.settings.len() <= MAX_SETTINGS_BYTES
        {
            Ok(())
        } else {
            Err(Error::InvalidBinding)
        }
    }
}

/// Outcome of resolving a saved binding against the currently live
/// providers. Every variant except `Ready` is a recoverable fallback.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Resolution<'a> {
    Ready(&'a View),
    MissingProvider,
    MissingView,
    IncompatibleSettings { saved: u16, current: u16 },
}

/// Find the binding's view among live catalogs.
pub fn resolve<'a>(
    catalogs: impl IntoIterator<Item = &'a Catalog>,
    binding: &Binding,
) -> Resolution<'a> {
    let Some(catalog) = catalogs
        .into_iter()
        .find(|catalog| catalog.plugin_id == binding.plugin_id)
    else {
        return Resolution::MissingProvider;
    };
    match catalog.views.iter().find(|view| view.id == binding.view_id) {
        None => Resolution::MissingView,
        Some(view) if view.settings_version != binding.settings_version => {
            Resolution::IncompatibleSettings {
                saved: binding.settings_version,
                current: view.settings_version,
            }
        }
        Some(view) => Resolution::Ready(view),
    }
}
