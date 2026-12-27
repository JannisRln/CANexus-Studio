//! Experimental toolkit-neutral host-rendered plugin panels.
//!
//! All foreign calls run on the owner worker via the existing qualified
//! command dispatcher. Views never own a plugin runtime, capture feed,
//! grant or toolkit object. The owner persists only local layout/view state.

use super::{CommandBinding, Error as HostError, Handle, Host, Kind, Manifest, ServiceAccess};
use crate::{app_service::ProjectHandle, plugin_package::valid_id};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicU64, Ordering},
};

pub const PANEL_SCHEMA_VERSION: u16 = 1;
pub const WORKSPACE_SCHEMA_VERSION: u16 = 1;
pub const DESCRIBE_ACTION: &str = "panel.describe";
pub const MAX_PANEL_TYPES: usize = 8;
pub const MAX_CONTROLS: usize = 32;
pub const MAX_VIEWS: usize = 32;
pub const MAX_STATE_BYTES: usize = 4096;
pub const MAX_CONTROL_BYTES: usize = 4096;
pub const MAX_WORKSPACE_BYTES: usize = 640 * 1024;
static NEXT_VIEW: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Host(HostError),
    WrongProject,
    NotPanelPlugin,
    MissingDescribeAction,
    InvalidSchema,
    IncompatibleSchema(u16),
    InvalidControl,
    InvalidReply,
    InvalidWorkspace,
    IncompatibleWorkspace(u16),
    InvalidIdentity,
    DuplicateView,
    ViewLimit,
    StateLimit,
    UnknownView,
    UnknownPanel,
    IncompatibleState { saved: u16, current: u16 },
    Hidden,
    Unbound,
    StaleView,
    UnknownControl,
    ViewExhausted,
}

impl From<HostError> for Error {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

/// A host-rendered control. Only explicit owner requests invoke commands.
/// Request bytes are fixed by the validated descriptor, never by layout data.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Control {
    Text {
        id: String,
        text: String,
    },
    Button {
        id: String,
        label: String,
        action: String,
        request: Vec<u8>,
    },
    Readout {
        id: String,
        label: String,
        action: String,
        request: Vec<u8>,
    },
}

impl Control {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Text { id, .. } | Self::Button { id, .. } | Self::Readout { id, .. } => id,
        }
    }

    fn command(&self) -> Option<(&str, &[u8])> {
        match self {
            Self::Text { .. } => None,
            Self::Button {
                action, request, ..
            }
            | Self::Readout {
                action, request, ..
            } => Some((action, request)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    pub id: String,
    pub title: String,
    pub state_version: u16,
    pub controls: Vec<Control>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Schema {
    schema_version: u16,
    panels: Vec<Panel>,
}

/// A validated, immutable schema bound to the exact runtime that described
/// it. Neither a saved layout nor an unrelated instance can forge a catalog.
pub struct Catalog {
    project: ProjectHandle,
    instance: Handle,
    plugin_id: String,
    panels: Vec<Panel>,
}

pub(super) fn live_manifest<'project>(
    host: &Host<'project>,
    service: &dyn ServiceAccess,
    project: ProjectHandle,
    handle: Handle,
) -> Result<Manifest<'project>, Error> {
    if project != host.project {
        return Err(Error::WrongProject);
    }
    let instance = host.instances.get(&handle).ok_or(HostError::StaleHandle)?;
    super::validate_instance(service, project, instance).map_err(HostError::Service)?;
    let entry = host
        .plugins
        .get(instance.plugin_id)
        .ok_or(HostError::MissingPlugin)?;
    if !entry.enabled {
        return Err(HostError::Disabled.into());
    }
    Ok(entry.manifest)
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
}

fn validate(schema: Schema, manifest: Manifest<'_>) -> Result<Vec<Panel>, Error> {
    if schema.schema_version != PANEL_SCHEMA_VERSION {
        return Err(Error::IncompatibleSchema(schema.schema_version));
    }
    if schema.panels.is_empty() || schema.panels.len() > MAX_PANEL_TYPES {
        return Err(Error::InvalidSchema);
    }
    let mut ids = BTreeSet::new();
    for panel in &schema.panels {
        if !valid_id(&panel.id)
            || !ids.insert(panel.id.as_str())
            || !valid_text(&panel.title, 256)
            || panel.state_version == 0
            || panel.controls.len() > MAX_CONTROLS
        {
            return Err(Error::InvalidSchema);
        }
        let mut controls = BTreeSet::new();
        for control in &panel.controls {
            if !valid_id(control.id()) || !controls.insert(control.id()) {
                return Err(Error::InvalidControl);
            }
            match control {
                Control::Text { text, .. } => {
                    if !valid_text(text, 1024) {
                        return Err(Error::InvalidControl);
                    }
                }
                Control::Button {
                    label,
                    action,
                    request,
                    ..
                }
                | Control::Readout {
                    label,
                    action,
                    request,
                    ..
                } => {
                    let descriptor = manifest
                        .actions
                        .iter()
                        .find(|item| item.id == action)
                        .ok_or(Error::InvalidControl)?;
                    if action == DESCRIBE_ACTION
                        || !valid_text(label, 256)
                        || request.len() > MAX_CONTROL_BYTES
                        || request.len() > descriptor.max_request_bytes
                        || descriptor.max_reply_bytes > MAX_CONTROL_BYTES
                    {
                        return Err(Error::InvalidControl);
                    }
                }
            }
        }
    }
    Ok(schema.panels)
}

impl Catalog {
    /// Explicit owner operation. Read the bounded schema through the same
    /// command dispatcher used for every other plugin command.
    pub fn query(
        host: &mut Host<'_>,
        service: &mut dyn ServiceAccess,
        instance: Handle,
    ) -> Result<Self, Error> {
        let project = host.project;
        let manifest = live_manifest(host, service, project, instance)?;
        if manifest.kind != Kind::Panel {
            return Err(Error::NotPanelPlugin);
        }
        let declares = |id| manifest.actions.iter().find(|action| action.id == id);
        if declares(DESCRIBE_ACTION).is_none()
            && (declares(super::trace_view::DESCRIBE_ACTION).is_some()
                || declares(super::trace_observer::DESCRIBE_ACTION).is_some())
        {
            // A plugin may contribute only to the Trace and no panel type.
            return Ok(Self {
                project,
                instance,
                plugin_id: manifest.id.to_owned(),
                panels: Vec::new(),
            });
        }
        let action = *declares(DESCRIBE_ACTION)
            .filter(|a| a.max_request_bytes == 0 && a.max_reply_bytes > 0)
            .ok_or(Error::MissingDescribeAction)?;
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
        let schema = serde_json::from_slice(&bytes[..size]).map_err(|_| Error::InvalidSchema)?;
        Ok(Self {
            project,
            instance,
            plugin_id: manifest.id.to_owned(),
            panels: validate(schema, manifest)?,
        })
    }

    #[must_use]
    pub fn panels(&self) -> &[Panel] {
        &self.panels
    }

    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
}

/// Desired placement only. Native docking geometry and monitor fallback
/// remain owned by the desktop adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    Docked,
    Floating,
}

/// Stable, portable identifiers and opaque *view* state. This is local
/// workspace data, not a protocol session or a plugin trust/grant snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPanel {
    id: String,
    plugin_id: String,
    panel_id: String,
    state_version: u16,
    state: Vec<u8>,
    placement: Placement,
    visible: bool,
}

impl SavedPanel {
    pub fn new(
        id: &str,
        plugin_id: &str,
        panel_id: &str,
        state_version: u16,
        placement: Placement,
    ) -> Result<Self, Error> {
        let saved = Self {
            id: id.to_owned(),
            plugin_id: plugin_id.to_owned(),
            panel_id: panel_id.to_owned(),
            state_version,
            state: Vec::new(),
            placement,
            visible: true,
        };
        saved.validate()?;
        Ok(saved)
    }

    fn validate(&self) -> Result<(), Error> {
        if !valid_id(&self.id)
            || !valid_id(&self.plugin_id)
            || !valid_id(&self.panel_id)
            || self.state_version == 0
        {
            return Err(Error::InvalidIdentity);
        }
        if self.state.len() > MAX_STATE_BYTES {
            return Err(Error::StateLimit);
        }
        Ok(())
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
    #[must_use]
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
    #[must_use]
    pub fn panel_id(&self) -> &str {
        &self.panel_id
    }
    #[must_use]
    pub const fn state_version(&self) -> u16 {
        self.state_version
    }
    #[must_use]
    pub fn state(&self) -> &[u8] {
        &self.state
    }
    #[must_use]
    pub const fn placement(&self) -> Placement {
        self.placement
    }
    #[must_use]
    pub const fn visible(&self) -> bool {
        self.visible
    }
}

/// Ephemeral rendering identity. A native viewport recreation, close or
/// rebind invalidates its old token, including across workspace reload.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewToken(u64);

fn next_view() -> Result<ViewToken, Error> {
    NEXT_VIEW
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
        .map(ViewToken)
        .map_err(|_| Error::ViewExhausted)
}

struct Bound {
    instance: Handle,
    token: ViewToken,
    panel: Panel,
}

struct Entry {
    saved: SavedPanel,
    bound: Option<Bound>,
    problem: Option<Error>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Hidden,
    Placeholder(Option<Error>),
    Bound(ViewToken),
}

pub struct Presentation<'a> {
    pub saved: &'a SavedPanel,
    pub status: Status,
    pub panel: Option<&'a Panel>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Reply {
    Command(Vec<u8>),
    Readout(String),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    schema_version: u16,
    panels: Vec<SavedPanel>,
}

/// Owner-local view collection scoped to one project. Dropping this
/// collection does not close any plugin runtime or capture subscription.
pub struct Workspace {
    project: ProjectHandle,
    entries: BTreeMap<String, Entry>,
}

impl Workspace {
    #[must_use]
    pub fn new(project: ProjectHandle) -> Self {
        Self {
            project,
            entries: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, saved: SavedPanel) -> Result<(), Error> {
        saved.validate()?;
        if self.entries.contains_key(saved.id()) {
            return Err(Error::DuplicateView);
        }
        if self.entries.len() >= MAX_VIEWS {
            return Err(Error::ViewLimit);
        }
        self.entries.insert(
            saved.id.clone(),
            Entry {
                saved,
                bound: None,
                problem: None,
            },
        );
        Ok(())
    }

    /// Explicit destructive layout edit. Close/hide is non-destructive.
    pub fn remove(&mut self, id: &str) -> Result<SavedPanel, Error> {
        self.entries
            .remove(id)
            .map(|entry| entry.saved)
            .ok_or(Error::UnknownView)
    }

    /// Presentation metadata only. Call prune before producing a fresh
    /// renderer snapshot. Every invocation independently rechecks liveness.
    pub fn presentation(&self, id: &str) -> Result<Presentation<'_>, Error> {
        let entry = self.entries.get(id).ok_or(Error::UnknownView)?;
        let status = if !entry.saved.visible {
            Status::Hidden
        } else if let Some(bound) = &entry.bound {
            Status::Bound(bound.token)
        } else {
            Status::Placeholder(entry.problem)
        };
        Ok(Presentation {
            saved: &entry.saved,
            status,
            panel: entry.bound.as_ref().map(|bound| &bound.panel),
        })
    }

    pub fn saved(&self) -> impl ExactSizeIterator<Item = &SavedPanel> {
        self.entries.values().map(|entry| &entry.saved)
    }

    /// Bind an existing visible view to an explicitly selected live runtime.
    /// No implicit plugin open, migration, permission grant or state reset.
    /// Failed replacement leaves an already bound view untouched.
    pub fn bind(
        &mut self,
        host: &Host<'_>,
        service: &dyn ServiceAccess,
        id: &str,
        catalog: &Catalog,
    ) -> Result<ViewToken, Error> {
        let entry = self.entries.get_mut(id).ok_or(Error::UnknownView)?;
        let result = (|| {
            if !entry.saved.visible {
                return Err(Error::Hidden);
            }
            if self.project != catalog.project {
                return Err(Error::WrongProject);
            }
            let manifest = live_manifest(host, service, self.project, catalog.instance)?;
            if manifest.kind != Kind::Panel
                || manifest.id != catalog.plugin_id
                || entry.saved.plugin_id != catalog.plugin_id
            {
                return Err(Error::UnknownPanel);
            }
            let panel = catalog
                .panels
                .iter()
                .find(|panel| panel.id == entry.saved.panel_id)
                .ok_or(Error::UnknownPanel)?;
            if panel.state_version != entry.saved.state_version {
                return Err(Error::IncompatibleState {
                    saved: entry.saved.state_version,
                    current: panel.state_version,
                });
            }
            Ok(Bound {
                instance: catalog.instance,
                token: next_view()?,
                panel: panel.clone(),
            })
        })();
        match result {
            Ok(bound) => {
                let token = bound.token;
                entry.bound = Some(bound);
                entry.problem = None;
                Ok(token)
            }
            Err(error) => {
                if entry.bound.is_none() {
                    entry.problem = Some(error);
                }
                Err(error)
            }
        }
    }

    /// Update view state only for the current rendering token. Opaque bytes
    /// are never interpreted as an action, grant, path or plugin state.
    pub fn set_state(&mut self, token: ViewToken, state: &[u8]) -> Result<(), Error> {
        if state.len() > MAX_STATE_BYTES {
            return Err(Error::StateLimit);
        }
        let entry = self.by_token_mut(token)?;
        entry.saved.state = state.to_vec();
        Ok(())
    }

    /// Dock/float or recreate the renderer. The same runtime and saved view
    /// state survive; a new token fences queued events from the old viewport.
    pub fn recreate(&mut self, token: ViewToken, placement: Placement) -> Result<ViewToken, Error> {
        let entry = self.by_token_mut(token)?;
        let replacement = next_view()?;
        entry.saved.placement = placement;
        entry.bound.as_mut().expect("token checked").token = replacement;
        Ok(replacement)
    }

    /// Close a presentation, retaining its layout and view state.
    pub fn hide(&mut self, token: ViewToken) -> Result<(), Error> {
        let entry = self.by_token_mut(token)?;
        entry.saved.visible = false;
        entry.bound = None;
        entry.problem = None;
        Ok(())
    }

    /// Also close a missing-panel placeholder by its stable identity.
    pub fn hide_placeholder(&mut self, id: &str) -> Result<(), Error> {
        let entry = self.entries.get_mut(id).ok_or(Error::UnknownView)?;
        if entry.bound.is_some() {
            return Err(Error::InvalidWorkspace);
        }
        entry.saved.visible = false;
        entry.problem = None;
        Ok(())
    }

    pub fn show(&mut self, id: &str) -> Result<(), Error> {
        let entry = self.entries.get_mut(id).ok_or(Error::UnknownView)?;
        entry.saved.visible = true;
        Ok(())
    }

    /// Explicit owner decision to discard incompatible *view* state. Never
    /// implicitly reset on missing plugin, schema mismatch or redocking.
    pub fn reset_unbound_state(&mut self, id: &str, version: u16) -> Result<(), Error> {
        let entry = self.entries.get_mut(id).ok_or(Error::UnknownView)?;
        if entry.bound.is_some() || version == 0 {
            return Err(Error::InvalidWorkspace);
        }
        entry.saved.state_version = version;
        entry.saved.state.clear();
        entry.problem = None;
        Ok(())
    }

    fn by_token_mut(&mut self, token: ViewToken) -> Result<&mut Entry, Error> {
        self.entries
            .values_mut()
            .find(|entry| entry.bound.as_ref().is_some_and(|b| b.token == token))
            .ok_or(Error::StaleView)
    }

    /// Drop invalid presentation bindings, not saved records or runtimes.
    pub fn prune(&mut self, host: &Host<'_>, service: &dyn ServiceAccess) -> usize {
        let mut count = 0;
        for entry in self.entries.values_mut() {
            if let Some(bound) = &entry.bound {
                if let Err(error) = live_manifest(host, service, self.project, bound.instance) {
                    entry.bound = None;
                    entry.problem = Some(error);
                    count += 1;
                }
            }
        }
        count
    }

    /// The one command path for controls. A renderer supplies only the
    /// current view token and control ID, never a foreign handle or action.
    pub fn invoke(
        &mut self,
        host: &mut Host<'_>,
        service: &mut dyn ServiceAccess,
        token: ViewToken,
        control_id: &str,
    ) -> Result<Reply, Error> {
        let project = self.project;
        let entry = self.by_token_mut(token)?;
        let bound = entry.bound.as_ref().ok_or(Error::Unbound)?;
        let manifest = match live_manifest(host, service, project, bound.instance) {
            Ok(manifest) => manifest,
            Err(error) => {
                entry.bound = None;
                entry.problem = Some(error);
                return Err(error);
            }
        };
        let control = bound
            .panel
            .controls
            .iter()
            .find(|control| control.id() == control_id)
            .ok_or(Error::UnknownControl)?;
        let (action, request) = control.command().ok_or(Error::UnknownControl)?;
        let action = *manifest
            .actions
            .iter()
            .find(|candidate| candidate.id == action)
            .ok_or(Error::InvalidControl)?;
        let mut bytes = vec![0; action.max_reply_bytes];
        let size = host.invoke_command(
            service,
            CommandBinding {
                instance: bound.instance,
                plugin_id: manifest.id,
                action,
            },
            request,
            &mut bytes,
        )?;
        bytes.truncate(size);
        if matches!(control, Control::Readout { .. }) {
            let text = String::from_utf8(bytes).map_err(|_| Error::InvalidReply)?;
            if text.chars().any(char::is_control) {
                return Err(Error::InvalidReply);
            }
            Ok(Reply::Readout(text))
        } else {
            Ok(Reply::Command(bytes))
        }
    }

    /// Deterministic local workspace snapshot. No ephemeral handles,
    /// commands, schema descriptors, package paths, or approvals are saved.
    pub fn encode(&self) -> Result<Vec<u8>, Error> {
        let bytes = serde_json::to_vec(&Snapshot {
            schema_version: WORKSPACE_SCHEMA_VERSION,
            panels: self.saved().cloned().collect(),
        })
        .map_err(|_| Error::InvalidWorkspace)?;
        if bytes.len() > MAX_WORKSPACE_BYTES {
            return Err(Error::StateLimit);
        }
        Ok(bytes)
    }

    /// Restore only saved view records. Every visible view initially shows
    /// a placeholder until the owner explicitly attaches a compatible catalog.
    pub fn decode(project: ProjectHandle, bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_WORKSPACE_BYTES {
            return Err(Error::StateLimit);
        }
        let snapshot: Snapshot =
            serde_json::from_slice(bytes).map_err(|_| Error::InvalidWorkspace)?;
        if snapshot.schema_version != WORKSPACE_SCHEMA_VERSION {
            return Err(Error::IncompatibleWorkspace(snapshot.schema_version));
        }
        if snapshot.panels.len() > MAX_VIEWS {
            return Err(Error::ViewLimit);
        }
        let mut workspace = Self::new(project);
        for saved in snapshot.panels {
            workspace.insert(saved)?;
        }
        Ok(workspace)
    }
}
