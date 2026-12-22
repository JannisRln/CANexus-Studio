//! Local logical-channel mappings of the open project (DEV-029, DEV-DEC-020).
//!
//! The store `channel-map.toml` lives in the per-user state directory (see
//! [`crate::workspace_layout::state_dir`]), never inside an ECU project. All
//! store I/O (load, set, remove, save) runs on a short-lived worker thread;
//! the UI thread only polls the result and re-resolves the declared channels.
//!
//! A mapping only says where a channel would be connected. Automatic mapping
//! may fill unambiguous missing assignments but never opens a channel, starts
//! a measurement or authorizes transmission (REQ-TX-020).

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
};

use canexus_project::{
    ChannelDefinition, ChannelState, DeviceSelector, LoadedProject, LocalChannelMap, MapError,
    ProjectKey, ResolvedChannel,
};
use eframe::egui;

use crate::{
    design_system::{
        self,
        components::{self, ButtonKind, StatusKind},
        Radius, Spacing, TypographyRole,
    },
    hardware_source::{
        project_channels, resolve_vector_mapping, vector_channel_timing, ChannelRequest,
        ChannelRow, MAX_HARDWARE_CHANNELS,
    },
    toolbar_icons::ToolbarIcon,
};

/// Backends offered in the combo box (identifiers accepted by `channel_map`).
pub(crate) const KNOWN_BACKENDS: [&str; 4] = ["virtual", "socketcan", "pcan", "vector"];

/// File name of the store inside the per-user state directory.
const STORE_FILE: &str = "channel-map.toml";

/// Safety hint shown next to the mapping editor.
pub(crate) const SAFETY_HINT: &str = "Mappings do not authorize transmission.";

/// Default store location, next to the workspace layout.
pub(crate) fn default_store_path() -> Option<PathBuf> {
    Some(crate::workspace_layout::state_dir()?.join(STORE_FILE))
}

/// Mapping state label; text, not colour, carries the meaning.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StateLabel {
    Mapped,
    Unmapped,
    Stale,
    Ambiguous,
}

impl StateLabel {
    fn text(self) -> &'static str {
        match self {
            Self::Mapped => "Mapped",
            Self::Unmapped => "Unmapped",
            Self::Stale => "Stale",
            Self::Ambiguous => "Ambiguous",
        }
    }
}

/// Display form of one resolved channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct DisplayRow {
    pub name: String,
    pub label: StateLabel,
    /// Backend / device / channel or an explanation.
    pub detail: String,
    /// Current mapping, used to prefill the editor.
    pub selector: Option<DeviceSelector>,
    /// True if the project declares the channel (stale rows are not editable
    /// except for removal).
    pub declared: bool,
}

fn selector_text(selector: &DeviceSelector) -> String {
    format!(
        "backend {} / device {} / channel {}",
        selector.backend(),
        selector.device(),
        selector.channel().unwrap_or("(whole device)")
    )
}

/// Compact form for the hardware column; the detail has the full selector.
fn short_selector_text(selector: &DeviceSelector) -> String {
    let device = match selector.backend() {
        "vector" => format!("Vector SN {}", selector.device()),
        backend => format!("{backend} {}", selector.device()),
    };
    match selector.channel() {
        Some(channel) => format!("{device} · {}", channel.replace(':', " ")),
        None => device,
    }
}

/// Request of the hardware choice that its host carries out.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HardwareAction {
    /// Look for connected hardware.
    Discover,
    /// Open the manual device editor.
    Edit,
}

/// Converts resolver output to display rows.
pub(crate) fn display_rows(rows: &[ResolvedChannel]) -> Vec<DisplayRow> {
    rows.iter()
        .map(|row| {
            let (label, detail, selector, declared) = match &row.state {
                ChannelState::Mapped(s) => (StateLabel::Mapped, selector_text(s), Some(s), true),
                ChannelState::Unmapped => (
                    StateLabel::Unmapped,
                    "no device assigned".to_owned(),
                    None,
                    true,
                ),
                ChannelState::MappingRefersToUnknownChannel(s) => (
                    StateLabel::Stale,
                    format!(
                        "{}; the project does not declare this channel (entry kept)",
                        selector_text(s)
                    ),
                    Some(s),
                    false,
                ),
                ChannelState::Ambiguous { selector, channels } => (
                    StateLabel::Ambiguous,
                    format!(
                        "{}; overlaps with: {}",
                        selector_text(selector),
                        channels
                            .iter()
                            .filter(|c| **c != row.name)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                    Some(selector),
                    true,
                ),
                // `ChannelState` is non-exhaustive: treat future states as unmapped.
                _ => (StateLabel::Unmapped, "unknown state".to_owned(), None, true),
            };
            DisplayRow {
                name: row.name.clone(),
                label,
                detail,
                selector: selector.cloned(),
                declared,
            }
        })
        .collect()
}

/// Evidence about the saved Vector capture plan, not about an active session.
#[derive(Debug)]
enum VectorPlanEvidence {
    NoChannels,
    OtherBackend,
    Validated(Vec<ChannelRequest>),
    Invalid(String),
}

/// Uses the capture path's own validator without opening or reserving hardware.
fn vector_plan_evidence(
    project: &LoadedProject,
    rows: &[DisplayRow],
    devices: &[ChannelRow],
) -> VectorPlanEvidence {
    if project.definition.channels.is_empty() {
        return VectorPlanEvidence::NoChannels;
    }
    if rows.iter().any(|row| {
        row.declared
            && row.label == StateLabel::Mapped
            && row
                .selector
                .as_ref()
                .is_some_and(|selector| selector.backend() != "vector")
    }) {
        return VectorPlanEvidence::OtherBackend;
    }
    match project_channels(project, rows, devices) {
        Ok(plan) => VectorPlanEvidence::Validated(plan),
        Err(error) => VectorPlanEvidence::Invalid(error),
    }
}

/// Checks an individual saved endpoint even if a different channel blocks the full plan.
fn vector_mapping_evidence<'a>(
    name: &str,
    definition: &ChannelDefinition,
    selector: &DeviceSelector,
    devices: &'a [ChannelRow],
) -> Result<&'a ChannelRow, String> {
    let endpoint = resolve_vector_mapping(name, selector, devices)?;
    vector_channel_timing(name, definition, endpoint)?;
    Ok(endpoint)
}

/// Returns one adapter's uniquely identified controllers in stable physical order.
/// Without an existing adapter identity, multiple adapters are ambiguous.
fn unique_vector_rows(devices: &[ChannelRow], adapter: Option<u32>) -> Option<Vec<&ChannelRow>> {
    let serial = adapter.or_else(|| devices.first().map(|row| row.device.device_id))?;
    if adapter.is_none() && devices.iter().any(|row| row.device.device_id != serial) {
        return None;
    }
    let mut rows: Vec<_> = devices
        .iter()
        .filter(|row| row.device.device_id == serial)
        .collect();
    rows.sort_by_key(|row| row.device.controller);
    if rows.is_empty()
        || rows.iter().enumerate().any(|(index, row)| {
            rows[..index].iter().any(|other| {
                other.device.controller == row.device.controller
                    || other.device.channel == row.device.channel
            })
        })
    {
        return None;
    }
    Some(rows)
}

fn vector_selector(row: &ChannelRow) -> Option<DeviceSelector> {
    DeviceSelector::new(
        "vector",
        &row.device.device_id.to_string(),
        Some(&format!("controller:{}", row.device.controller)),
    )
    .ok()
}

/// Creates the initial logical names for a new project from one supported
/// adapter. Controller order, not the driver's global channel index, is stable.
/// No bitrate or CAN FD bus mode is inferred from adapter capabilities.
pub(crate) fn initial_vector_assignments(devices: &[ChannelRow]) -> Vec<(String, DeviceSelector)> {
    let Some(rows) = unique_vector_rows(devices, None) else {
        return Vec::new();
    };
    if rows.len() > MAX_HARDWARE_CHANNELS {
        return Vec::new();
    }
    rows.iter()
        .enumerate()
        .map(|(index, row)| Some((format!("CAN{}", index + 1), vector_selector(row)?)))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

/// Fills a complete, uniquely determined set of missing assignments only.
/// Existing mapped channels pin the adapter and retain their exact selectors.
/// A forced choice can remove a candidate from another channel (e.g. FD vs
/// Classic CAN); if ambiguity remains, publish nothing instead of guessing.
fn automatic_vector_assignments(
    project: &LoadedProject,
    rows: &[DisplayRow],
    devices: &[ChannelRow],
) -> Vec<(String, DeviceSelector)> {
    if project.definition.channels.len() > MAX_HARDWARE_CHANNELS
        || project
            .diagnostics
            .iter()
            .any(|d| d.key_path == "channels" || d.key_path.starts_with("channels."))
    {
        return Vec::new();
    }

    let mut adapter = None;
    let mut reserved = Vec::new();
    let mut missing = Vec::new();
    for row in rows {
        if let Some(selector) = &row.selector {
            reserved.push(selector);
        }
        if !row.declared {
            continue;
        }
        let Some(definition) = project.definition.channels.get(&row.name) else {
            return Vec::new();
        };
        match (row.label, row.selector.as_ref()) {
            (StateLabel::Mapped, Some(selector)) => {
                let Ok(endpoint) =
                    vector_mapping_evidence(&row.name, definition, selector, devices)
                else {
                    return Vec::new();
                };
                let serial = endpoint.device.device_id;
                if adapter.is_some_and(|existing| existing != serial) {
                    return Vec::new();
                }
                adapter = Some(serial);
            }
            (StateLabel::Unmapped, None) => missing.push((&row.name, definition)),
            _ => return Vec::new(),
        }
    }
    if missing.is_empty() {
        return Vec::new();
    }
    let Some(endpoints) = unique_vector_rows(devices, adapter) else {
        return Vec::new();
    };
    let mut choices: Vec<_> = missing
        .into_iter()
        .map(|(name, definition)| {
            let candidates: Vec<_> = endpoints
                .iter()
                .filter(|row| vector_channel_timing(name, definition, row).is_ok())
                .filter_map(|row| vector_selector(row))
                .filter(|selector| !reserved.iter().any(|used| selector.overlaps(used)))
                .collect();
            (name, candidates)
        })
        .collect();
    let mut assignments = Vec::new();
    while !choices.is_empty() {
        if choices.iter().any(|(_, candidates)| candidates.is_empty()) {
            return Vec::new();
        }
        let Some(index) = choices
            .iter()
            .position(|(_, candidates)| candidates.len() == 1)
        else {
            return Vec::new();
        };
        let (name, mut candidates) = choices.remove(index);
        let Some(selector) = candidates.pop() else {
            return Vec::new();
        };
        for (_, remaining) in &mut choices {
            remaining.retain(|candidate| !candidate.overlaps(&selector));
        }
        assignments.push((name.clone(), selector));
    }
    assignments
}

/// Persists newly generated assignments in one machine-local store publication.
/// A reused project path may already have local mappings; never overwrite them.
pub(crate) fn save_initial_assignments(
    path: &Path,
    project: &LoadedProject,
    assignments: &[(String, DeviceSelector)],
) -> Result<bool, MapError> {
    let key = ProjectKey::from_project(project)?;
    let mut map = LocalChannelMap::load(path)?;
    if map
        .resolve(project)?
        .iter()
        .any(|row| !matches!(row.state, ChannelState::Unmapped))
    {
        return Ok(false);
    }
    for (name, selector) in assignments {
        map.set_mapping(&key, Some(&project.definition.name), name, selector.clone())?;
    }
    if ProjectKey::from_project(project)? != key {
        return Err(MapError::InvalidKey(
            "project location changed during mapping operation; reload project".into(),
        ));
    }
    map.save(path)?;
    Ok(true)
}

/// User-facing text for a store error. Failed loads and saves never modify the
/// file, which the text says explicitly where it matters.
pub(crate) fn error_text(error: &MapError, path: &Path) -> String {
    let file = path.display();
    match error {
        MapError::Corrupt { .. } | MapError::NewerSchema { .. } | MapError::TooLarge => {
            format!("Mapping file {file} was not overwritten: {error}")
        }
        other => format!("Mapping file {file}: {other}"),
    }
}

/// One store operation executed on the worker.
#[derive(Clone, Debug)]
enum Op {
    Load,
    Set {
        channel: String,
        selector: DeviceSelector,
    },
    Remove {
        channel: String,
    },
    AutoAssign {
        devices: Vec<ChannelRow>,
    },
}

/// Worker outcome: resolved channel states for the immutable project snapshot.
type JobResult = Result<Vec<ResolvedChannel>, MapError>;

/// One queued store operation for the current project snapshot.
struct Request {
    project: Arc<LoadedProject>,
    op: Op,
}

/// Builds the project key (touches the filesystem) and runs `op` against the
/// store at `path`. Set/remove re-read the file first, so a concurrent edit by
/// another instance is not lost wholesale (last writer wins per operation).
fn run_op(path: &Path, request: &Request) -> JobResult {
    let key = ProjectKey::from_project(&request.project)?;
    let mut map = LocalChannelMap::load(path)?;
    match &request.op {
        Op::Load => {}
        Op::Set { channel, selector } => {
            map.set_mapping(
                &key,
                Some(&request.project.definition.name),
                channel,
                selector.clone(),
            )?;
            map.save(path)?;
        }
        Op::Remove { channel } => {
            map.remove_mapping(&key, channel);
            map.save(path)?;
        }
        Op::AutoAssign { devices } => {
            // Recompute from the current store, not a stale UI snapshot.
            let before = map.resolve(&request.project)?;
            let assignments =
                automatic_vector_assignments(&request.project, &display_rows(&before), devices);
            if assignments.is_empty() {
                return Ok(before);
            }
            for (name, selector) in assignments {
                map.set_mapping(
                    &key,
                    Some(&request.project.definition.name),
                    &name,
                    selector,
                )?;
            }
            let after = map.resolve(&request.project)?;
            if project_channels(&request.project, &display_rows(&after), devices).is_err() {
                return Ok(before);
            }
            if ProjectKey::from_project(&request.project)? != key {
                return Err(MapError::InvalidKey(
                    "project location changed during mapping operation; reload project".into(),
                ));
            }
            map.save(path)?;
        }
    }
    // Resolution canonicalizes the project parent; keep that filesystem I/O
    // on this worker as well, never in the UI poll.
    let rows = map.resolve(&request.project)?;
    if ProjectKey::from_project(&request.project)? != key {
        return Err(MapError::InvalidKey(
            "project location changed during mapping operation; reload project".into(),
        ));
    }
    Ok(rows)
}

/// Editable text of one channel row.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Draft {
    pub backend: String,
    pub device: String,
    pub channel: String,
}

impl Draft {
    fn from_selector(selector: Option<&DeviceSelector>) -> Self {
        match selector {
            Some(s) => Self {
                backend: s.backend().to_owned(),
                device: s.device().to_owned(),
                channel: s.channel().unwrap_or_default().to_owned(),
            },
            None => Self {
                backend: KNOWN_BACKENDS[0].to_owned(),
                ..Self::default()
            },
        }
    }

    /// Whether this draft differs from its last saved local selector.
    fn is_dirty(&self, saved: Option<&DeviceSelector>) -> bool {
        *self != Self::from_selector(saved)
    }

    /// Resets only the editable text; no store operation is submitted.
    fn discard(&mut self, saved: Option<&DeviceSelector>) {
        *self = Self::from_selector(saved);
    }

    /// Validated selector; an empty channel field means the whole device.
    pub(crate) fn selector(&self) -> Result<DeviceSelector, MapError> {
        let channel = self.channel.trim();
        DeviceSelector::new(
            self.backend.trim(),
            self.device.trim(),
            (!channel.is_empty()).then_some(channel),
        )
    }
}

/// State of the mapping editor for the currently open project.
///
/// At most one worker thread runs at a time. A newer request replaces a queued
/// one; a result whose generation is outdated (another project was opened in
/// the meantime) is discarded.
#[derive(Default)]
pub(crate) struct ChannelMapUi {
    store_path: Option<PathBuf>,
    project: Option<Arc<LoadedProject>>,
    generation: u64,
    revision: u64,
    worker: Option<(u64, mpsc::Receiver<JobResult>)>,
    queued: Option<Request>,
    pending_auto: Option<Vec<ChannelRow>>,
    loaded: bool,
    rows: Vec<DisplayRow>,
    drafts: BTreeMap<String, Draft>,
    message: Option<String>,
    error: Option<String>,
}

impl ChannelMapUi {
    /// Creates the editor with an explicit store path (`None`: no per-user
    /// directory is known, mappings are unavailable).
    pub(crate) fn new(store_path: Option<PathBuf>) -> Self {
        Self {
            store_path,
            ..Self::default()
        }
    }

    /// True while a store operation runs or is queued (repaint hint).
    pub(crate) fn is_busy(&self) -> bool {
        self.worker.is_some() || self.queued.is_some()
    }

    /// Changes on every project load or submitted store edit.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Clears the current project without changing the persistent store.
    /// The caller must wait for submitted mapping operations to finish.
    pub(crate) fn close_project(&mut self) {
        debug_assert!(!self.is_busy());
        self.generation += 1;
        self.revision += 1;
        self.project = None;
        self.pending_auto = None;
        self.loaded = false;
        self.rows.clear();
        self.drafts.clear();
        self.message = None;
        self.error = None;
    }

    /// Machine-local store path, for the new-project creation worker.
    pub(crate) fn store_path(&self) -> Option<&Path> {
        self.store_path.as_deref()
    }

    /// Current saved mapping rows.
    pub(crate) fn rows(&self) -> &[DisplayRow] {
        &self.rows
    }

    /// Last error text.
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Mutable draft of one channel (the same data the text fields edit).
    #[cfg(test)]
    pub(crate) fn draft_mut(&mut self, channel: &str) -> Option<&mut Draft> {
        self.drafts.get_mut(channel)
    }

    /// Resets the editor for a newly opened project and queues the store load.
    /// Nothing here touches the filesystem; the key is built on the worker.
    pub(crate) fn start_load(&mut self, project: &LoadedProject) {
        self.pending_auto = None;
        self.generation += 1;
        self.revision += 1;
        self.loaded = false;
        self.rows.clear();
        self.drafts.clear();
        self.message = None;
        self.error = None;
        let project = Arc::new(project.clone());
        self.project = Some(Arc::clone(&project));
        self.queued = Some(Request {
            project,
            op: Op::Load,
        });
        self.pump();
    }

    /// Starts the queued request if no worker is running.
    fn pump(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let Some(request) = self.queued.take() else {
            return;
        };
        let Some(path) = self.store_path.clone() else {
            self.error = Some("No per-user state directory is available".to_owned());
            return;
        };
        let (sender, receiver) = mpsc::sync_channel(1);
        let failed = sender.clone();
        let spawned = thread::Builder::new()
            .name("channel-map".into())
            .spawn(move || {
                let _ = sender.send(run_op(&path, &request));
            });
        if let Err(error) = spawned {
            let _ = failed.send(Err(MapError::Io {
                kind: error.kind(),
                message: format!("cannot start worker: {error}"),
            }));
        }
        self.worker = Some((self.generation, receiver));
    }

    /// Polls the worker; no filesystem access takes place here.
    pub(crate) fn poll(&mut self) {
        if let Some((generation, receiver)) = &self.worker {
            let result = match receiver.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Err(MapError::Io {
                    kind: std::io::ErrorKind::Other,
                    message: "mapping worker stopped unexpectedly".to_owned(),
                })),
            };
            if let Some(result) = result {
                let current = *generation == self.generation;
                self.worker = None;
                if current {
                    self.apply(result);
                }
            }
        }
        self.pump();
        self.try_auto_mapping();
    }

    /// A successful discovery or new project-open event offers one snapshot.
    /// No polling loop reassigns a channel deliberately removed by the user.
    pub(crate) fn offer_auto_mapping(&mut self, devices: &[ChannelRow]) {
        if self.project.is_none()
            || devices.is_empty()
            || self.error.is_some()
            || (self.loaded && self.is_busy())
        {
            return;
        }
        self.pending_auto = Some(devices.to_vec());
        self.try_auto_mapping();
    }

    fn try_auto_mapping(&mut self) {
        if self.is_busy() || !self.loaded {
            return;
        }
        let Some(devices) = self.pending_auto.take() else {
            return;
        };
        let Some(project) = &self.project else {
            return;
        };
        if self.error.is_some()
            || self.rows.iter().any(|row| {
                self.drafts
                    .get(&row.name)
                    .is_some_and(|draft| draft.is_dirty(row.selector.as_ref()))
            })
            || automatic_vector_assignments(project, &self.rows, &devices).is_empty()
        {
            return;
        }
        self.message = Some("Automatically assigning detected hardware".into());
        self.submit(Op::AutoAssign { devices });
    }

    fn apply(&mut self, result: JobResult) {
        let path = self.store_path.clone().unwrap_or_default();
        match result {
            Ok(rows) => {
                self.loaded = true;
                self.error = None;
                self.rebuild_rows(&rows);
            }
            Err(error) => self.error = Some(error_text(&error, &path)),
        }
    }

    /// Rebuilds rows. A row whose mapping did not change keeps its draft, so
    /// unsaved edits of other channels survive a save.
    fn rebuild_rows(&mut self, rows: &[ResolvedChannel]) {
        let previous: BTreeMap<String, Option<DeviceSelector>> = self
            .rows
            .iter()
            .map(|r| (r.name.clone(), r.selector.clone()))
            .collect();
        let mut old_drafts = std::mem::take(&mut self.drafts);
        self.rows = display_rows(rows);
        for row in &self.rows {
            let unchanged = previous.get(&row.name) == Some(&row.selector);
            let draft = match old_drafts.remove(&row.name) {
                Some(draft) if unchanged => draft,
                _ => Draft::from_selector(row.selector.as_ref()),
            };
            self.drafts.insert(row.name.clone(), draft);
        }
    }

    fn submit(&mut self, op: Op) {
        let Some(project) = self.project.clone() else {
            return;
        };
        self.revision += 1;
        self.queued = Some(Request { project, op });
        self.pump();
    }

    /// Validates the draft of `channel` and saves it in the background.
    /// Ignored while another operation is in flight.
    pub(crate) fn save_mapping(&mut self, channel: &str) {
        if self.is_busy() {
            return;
        }
        self.pending_auto = None;
        let Some(draft) = self.drafts.get(channel) else {
            return;
        };
        match draft.selector() {
            Ok(selector) => {
                self.message = Some(format!("Saving mapping of {channel}"));
                self.error = None;
                self.submit(Op::Set {
                    channel: channel.to_owned(),
                    selector,
                });
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    /// Removes the mapping of `channel` in the background. Ignored while
    /// another operation is in flight.
    pub(crate) fn remove_mapping(&mut self, channel: &str) {
        if self.is_busy() {
            return;
        }
        self.pending_auto = None;
        self.message = Some(format!("Removing mapping of {channel}"));
        self.error = None;
        self.submit(Op::Remove {
            channel: channel.to_owned(),
        });
    }

    /// Stores `selector` for `channel` in the background; ignored while
    /// another operation is in flight.
    fn assign(&mut self, channel: &str, selector: DeviceSelector) {
        if self.is_busy() {
            return;
        }
        self.drafts
            .insert(channel.to_owned(), Draft::from_selector(Some(&selector)));
        self.save_mapping(channel);
    }

    /// Whether saved assignments are known and can be changed now.
    fn is_editable(&self) -> bool {
        self.loaded && !self.is_busy()
    }

    /// State of one channel's assignment: severity, short text and detail.
    /// `definition` is the edited channel; it never claims that the hardware
    /// is available or opened.
    pub(crate) fn assignment(
        &self,
        name: &str,
        definition: &ChannelDefinition,
        devices: &[ChannelRow],
        required: bool,
    ) -> (StatusKind, &'static str, String) {
        // Missing hardware only matters if the next measurement uses it.
        let problem = |kind| if required { kind } else { StatusKind::Neutral };
        if let Some(error) = &self.error {
            return (StatusKind::Error, "Unavailable", error.clone());
        }
        if self.is_busy() || !self.loaded {
            return (
                StatusKind::Neutral,
                "Loading…",
                "The assignment is being loaded or saved.".into(),
            );
        }
        let Some(row) = self.rows.iter().find(|row| row.name == name) else {
            return (
                StatusKind::Neutral,
                "Unknown",
                "No assignment information for this channel.".into(),
            );
        };
        match (row.label, row.selector.as_ref()) {
            (StateLabel::Ambiguous, _) => {
                (problem(StatusKind::Error), "Used twice", row.detail.clone())
            }
            (StateLabel::Mapped, Some(selector))
                if selector.backend() == "vector" && !devices.is_empty() =>
            {
                match vector_mapping_evidence(name, definition, selector, devices) {
                    Ok(endpoint) => (
                        StatusKind::Success,
                        "Detected",
                        format!("Matches the last discovery: {}", endpoint.label()),
                    ),
                    Err(error) => (problem(StatusKind::Warning), "Check hardware", error),
                }
            }
            (StateLabel::Mapped, _) => (StatusKind::Neutral, "Assigned", row.detail.clone()),
            (StateLabel::Unmapped | StateLabel::Stale, _) => (
                problem(StatusKind::Warning),
                "Not assigned",
                "Choose the hardware this channel is connected to.".into(),
            ),
        }
    }

    /// Hardware choice of one channel. Picking an entry stores it at once in
    /// the per-user store; the project is not changed and nothing is opened.
    pub(crate) fn hardware_combo(
        &mut self,
        ui: &mut egui::Ui,
        name: &str,
        requires_fd: bool,
        devices: &[ChannelRow],
        width: f32,
    ) -> Option<HardwareAction> {
        let current = self
            .rows
            .iter()
            .find(|row| row.name == name)
            .and_then(|row| row.selector.clone());
        let mut action = None;
        let mut assign = None;
        let mut unassign = false;
        let enabled = self.is_editable();
        ui.add_enabled_ui(enabled, |ui| {
            let text = current
                .as_ref()
                .map_or_else(|| "Choose hardware…".to_owned(), short_selector_text);
            egui::ComboBox::from_id_salt(("channel-hardware", name))
                .width(width)
                .truncate()
                .selected_text(text)
                .show_ui(ui, |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    for device in devices.iter().take(64) {
                        let Some(selector) = vector_selector(device) else {
                            continue;
                        };
                        let blocker = self.endpoint_blocker(name, device, devices, requires_fd);
                        let response = ui
                            .add_enabled_ui(blocker.is_none(), |ui| {
                                ui.selectable_label(
                                    current.as_ref() == Some(&selector),
                                    device.label(),
                                )
                            })
                            .inner;
                        if response
                            .on_disabled_hover_text(blocker.unwrap_or_default())
                            .clicked()
                        {
                            assign = Some(selector);
                        }
                    }
                    if devices.is_empty() {
                        ui.weak("No hardware discovered yet");
                        if ui.selectable_label(false, "Discover hardware").clicked() {
                            action = Some(HardwareAction::Discover);
                        }
                    }
                    ui.separator();
                    if ui
                        .selectable_label(false, "Other device…")
                        .on_hover_text("Enter backend, device and channel yourself")
                        .clicked()
                    {
                        action = Some(HardwareAction::Edit);
                    }
                    if current.is_some() && ui.selectable_label(false, "Not assigned").clicked() {
                        unassign = true;
                    }
                })
                .response
                .accessible_name(format!("Hardware of {name}"));
        });
        if let Some(selector) = assign.filter(|selector| current.as_ref() != Some(selector)) {
            self.assign(name, selector);
        }
        if unassign {
            self.remove_mapping(name);
        }
        action
    }

    /// Why a discovered endpoint cannot be chosen for `name`, if it cannot.
    fn endpoint_blocker(
        &self,
        name: &str,
        device: &ChannelRow,
        devices: &[ChannelRow],
        requires_fd: bool,
    ) -> Option<String> {
        if requires_fd && !device.device.supports_fd() {
            return Some("This hardware channel does not support CAN FD.".into());
        }
        if !selectable_vector(device, devices, requires_fd) {
            return Some("This hardware channel cannot be identified uniquely.".into());
        }
        let selector = vector_selector(device)?;
        self.rows
            .iter()
            .filter(|row| row.declared && row.name != name)
            .find(|row| {
                row.selector
                    .as_ref()
                    .is_some_and(|used| selector.overlaps(used))
            })
            .map(|row| format!("Already assigned to {}.", row.name))
    }

    /// Manual entry for hardware that discovery does not list. Returns true
    /// when the editor is finished.
    pub(crate) fn device_editor(&mut self, ui: &mut egui::Ui, name: &str) -> bool {
        let enabled = self.is_editable();
        let saved = self
            .rows
            .iter()
            .find(|row| row.name == name)
            .and_then(|row| row.selector.clone());
        let Some(draft) = self.drafts.get_mut(name) else {
            // Keep the editor while assignments are being reloaded.
            return self.loaded;
        };
        let mut save = false;
        let mut cancel = false;
        components::section(
            ui,
            None,
            ToolbarIcon::Connect,
            &format!("Device of {name}"),
            None,
            |ui| {
                ui.add_enabled_ui(enabled, |ui| {
                    components::form_row(ui, "Backend", |ui, _| {
                        backend_combo(ui, name, &mut draft.backend);
                    });
                    components::form_row(ui, "Device ID", |ui, label| {
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.device)
                                .desired_width(180.0)
                                .hint_text("e.g. serial number"),
                        )
                        .labelled_by(label);
                    });
                    components::form_row(ui, "Device channel", |ui, label| {
                        ui.add(
                            egui::TextEdit::singleline(&mut draft.channel)
                                .desired_width(180.0)
                                .hint_text("optional"),
                        )
                        .labelled_by(label);
                    });
                });
                let dirty = draft.is_dirty(saved.as_ref());
                let validation = draft.selector();
                if let (true, Err(error)) = (dirty, &validation) {
                    components::status(ui, StatusKind::Error, &error.to_string());
                }
                ui.horizontal(|ui| {
                    save = components::button(
                        ui,
                        ButtonKind::Primary,
                        "Assign",
                        enabled && dirty && validation.is_ok(),
                    )
                    .on_hover_text("Stored on this computer, not in the project")
                    .clicked();
                    cancel =
                        components::button(ui, ButtonKind::Secondary, "Cancel", true).clicked();
                });
            },
        );
        if cancel {
            draft.discard(saved.as_ref());
        }
        if save {
            self.save_mapping(name);
        }
        save || cancel
    }

    /// Problems of the local store and assignments left by removed channels.
    pub(crate) fn notices(&mut self, ui: &mut egui::Ui, editable: bool) {
        if self.store_path.is_none() {
            components::status(
                ui,
                StatusKind::Warning,
                "No per-user state directory: hardware assignments are unavailable.",
            );
        }
        if let Some(error) = &self.error {
            components::status(ui, StatusKind::Error, &format!("Error: {error}"));
        }
        let enabled = editable && self.is_editable();
        let mut forget = None;
        for row in self
            .rows
            .iter()
            .filter(|row| row.label == StateLabel::Stale)
        {
            ui.horizontal_wrapped(|ui| {
                components::status(
                    ui,
                    StatusKind::Neutral,
                    &format!(
                        "{} is no longer in the project but keeps its hardware.",
                        row.name
                    ),
                )
                .on_hover_text(&row.detail);
                if components::button(ui, ButtonKind::Quiet, "Forget", enabled)
                    .on_hover_text(format!("Remove the assignment of {}", row.name))
                    .clicked()
                {
                    forget = Some(row.name.clone());
                }
            });
        }
        if let Some(name) = forget {
            self.remove_mapping(&name);
        }
    }

    /// Diagnostics of the saved assignments, collapsed by default.
    pub(crate) fn details(
        &self,
        ui: &mut egui::Ui,
        project: &LoadedProject,
        devices: &[ChannelRow],
    ) {
        egui::CollapsingHeader::new("Details")
            .id_salt("channel-assignment-details")
            .show(ui, |ui| {
                components::note(
                    ui,
                    &format!(
                        "{SAFETY_HINT} A valid plan does not establish hardware availability, \
                         reservation or TX readiness. Check the configured bus bitrate; \
                         discovery does not measure it."
                    ),
                );
                if let Some(path) = &self.store_path {
                    let text = path.display().to_string();
                    components::property_rows(ui, &[("Stored in", text)]);
                }
                let resolved = self.is_editable() && self.error.is_none();
                self.vector_plan(ui, project, devices, resolved);
                self.discovery_and_topology(ui, project, devices, resolved);
            });
    }

    /// Saved Vector capture-plan evidence.
    fn vector_plan(
        &self,
        ui: &mut egui::Ui,
        project: &LoadedProject,
        devices: &[ChannelRow],
        resolved: bool,
    ) {
        ui.add_space(Spacing::GutterXs.points());
        crate::project_ui::section_label(ui, "Vector capture plan (saved configuration)");
        if resolved {
            match vector_plan_evidence(project, &self.rows, devices) {
                VectorPlanEvidence::NoChannels => {
                    components::status(ui, StatusKind::Neutral, "No logical channels");
                }
                VectorPlanEvidence::OtherBackend => {
                    components::status(
                        ui,
                        StatusKind::Neutral,
                        "Not evaluated: non-Vector mapping",
                    );
                }
                VectorPlanEvidence::Validated(plan) => {
                    components::status(
                        ui,
                        StatusKind::Success,
                        &format!("Validated {} channel(s) against last discovery", plan.len()),
                    );
                    egui::CollapsingHeader::new("Validated Vector bit timing")
                        .id_salt("vector-plan-timing")
                        .show(ui, |ui| {
                            ui.label("Computed capture-plan values, not hardware readback.");
                            for (name, channel) in project.definition.channels.keys().zip(&plan) {
                                show_vector_timing(ui, name, channel);
                            }
                        });
                }
                VectorPlanEvidence::Invalid(error) => {
                    components::status(ui, StatusKind::Warning, &error);
                }
            }
        } else {
            components::status(ui, StatusKind::Neutral, "Assignment resolution unavailable");
        }
    }

    /// Last discovery snapshot and read-only saved topology.
    fn discovery_and_topology(
        &self,
        ui: &mut egui::Ui,
        project: &LoadedProject,
        devices: &[ChannelRow],
        resolved: bool,
    ) {
        egui::CollapsingHeader::new("Discovered Vector channels")
            .id_salt("vector-discovery-snapshot")
            .show(ui, |ui| {
                ui.label("Last supplied snapshot; not current reservation or connection state.");
                for device in devices.iter().take(64) {
                    ui.label(device.label());
                }
                if devices.len() > 64 {
                    ui.label(format!("{} additional channels", devices.len() - 64));
                }
            });
        egui::CollapsingHeader::new("Saved assignment topology")
            .id_salt("saved-assignment-topology")
            .show(ui, |ui| {
                let rows = if resolved { self.rows.as_slice() } else { &[] };
                saved_topology(ui, project, rows, self.generation);
            });
    }
}

/// Displays the actual timing generated by the existing Vector capture planner.
fn show_vector_timing(ui: &mut egui::Ui, name: &str, channel: &ChannelRequest) {
    let timing = &channel.timing;
    ui.push_id(name, |ui| {
        ui.strong(name);
        ui.label(channel.device_label());
        ui.monospace(format!("Nominal: {} bit/s", timing.nominal_bitrate));
        if timing.data_bitrate == 0 {
            ui.label("Classic CAN: driver selects sample point and segments");
        } else {
            ui.monospace(format!(
                "Data: {} bit/s · clock: {} Hz",
                timing.data_bitrate, timing.clock_hz
            ));
            ui.monospace(format!(
                "Nominal: BRP {} · TSEG1 {} · TSEG2 {} · SJW {}",
                timing.nominal_brp, timing.nominal_tseg1, timing.nominal_tseg2, timing.nominal_sjw
            ));
            ui.monospace(format!(
                "Data: BRP {} · TSEG1 {} · TSEG2 {} · SJW {}",
                timing.data_brp, timing.data_tseg1, timing.data_tseg2, timing.data_sjw
            ));
        }
    });
}

/// A configured association exists only for an unambiguous declared mapping.
fn topology_selector(row: Option<&DisplayRow>) -> Option<&DeviceSelector> {
    row.filter(|row| row.declared && row.label == StateLabel::Mapped)
        .and_then(|row| row.selector.as_ref())
}

/// Native, read-only view of saved configuration associations. Its zoom and
/// scroll state belong to the widget UI, not the shared project or mapping store.
fn saved_topology(
    ui: &mut egui::Ui,
    project: &LoadedProject,
    rows: &[DisplayRow],
    generation: u64,
) {
    ui.label("Configured associations only; not live data flow.");
    let id = ui.scope_id().with(("saved-topology-zoom", generation));
    let mut zoom = ui.data_mut(|data| data.get_temp::<f32>(id));
    let mut fit = false;
    ui.horizontal_wrapped(|ui| {
        if components::button(ui, ButtonKind::Secondary, "Zoom out", true).clicked() {
            zoom = Some((zoom.unwrap_or(1.0) / 1.25).max(0.75));
        }
        if components::button(ui, ButtonKind::Secondary, "Zoom in", true).clicked() {
            zoom = Some((zoom.unwrap_or(1.0) * 1.25).min(2.0));
        }
        if components::button(ui, ButtonKind::Secondary, "Fit", true).clicked() {
            zoom = None;
            fit = true;
        }
        match zoom {
            Some(value) => ui.label(format!("{:.0}%", value * 100.0)),
            None => ui.label("Fit width"),
        };
    });
    ui.data_mut(|data| match zoom {
        Some(value) => {
            data.insert_temp(id, value);
        }
        None => {
            data.remove::<f32>(id);
        }
    });
    let metrics = design_system::current_density(ui.ctx()).metrics();
    let spacing = Spacing::GutterMd.points();
    let base_width = metrics.control * 9.0;
    let available = ui.available_width();
    let connector_width = metrics.control * 4.0;
    let stacked = zoom.is_none() && available < base_width * 2.0 + connector_width + spacing * 6.0;
    let scale = zoom.unwrap_or(1.0);
    let node_width = if stacked {
        (available - spacing * 4.0).max(metrics.control)
    } else {
        base_width * scale
    };
    let mut scroll = egui::ScrollArea::both()
        .id_salt(("saved-topology-scroll", generation))
        .max_height(metrics.table_row * 14.0);
    if fit {
        scroll = scroll.scroll_offset(egui::Vec2::ZERO);
    }
    scroll.show(ui, |ui| {
        if project.definition.channels.is_empty() {
            ui.label("No logical channels");
        }
        for (name, definition) in &project.definition.channels {
            let row = rows.iter().find(|row| row.name == *name);
            let selector = topology_selector(row);
            let (title, detail, status) = match selector {
                Some(selector) => (
                    if selector.backend() == "virtual" {
                        "Saved virtual mapping"
                    } else {
                        "Saved endpoint"
                    },
                    selector_text(selector),
                    StatusKind::Neutral,
                ),
                None => match row {
                    Some(row) => (
                        row.label.text(),
                        row.detail.clone(),
                        if row.label == StateLabel::Ambiguous {
                            StatusKind::Error
                        } else {
                            StatusKind::Warning
                        },
                    ),
                    None => ("Assignment unavailable", String::new(), StatusKind::Warning),
                },
            };
            let mut channel = format!("{} · {} bit/s", definition.kind.key(), definition.bitrate);
            if let Some(data) = definition.data_bitrate {
                channel.push_str(&format!(" · data {data} bit/s"));
            }
            ui.push_id(name, |ui| {
                let contents = |ui: &mut egui::Ui| {
                    topology_node(ui, node_width, scale, title, &detail, status);
                    topology_connection(ui, selector.is_some(), stacked, connector_width);
                    topology_node(ui, node_width, scale, name, &channel, StatusKind::Neutral);
                };
                if stacked {
                    ui.vertical(contents);
                } else {
                    ui.horizontal(contents);
                }
                ui.add_space(spacing);
            });
        }
    });
}

/// Renders only a resolved configuration association, not a live flow arrow.
/// The accompanying native label carries the same meaning for keyboard and AT.
fn topology_connection(ui: &mut egui::Ui, resolved: bool, stacked: bool, width: f32) {
    if !resolved {
        components::status(ui, StatusKind::Warning, "No resolved assignment");
        return;
    }
    let theme = design_system::theme_for(ui.visuals());
    let stroke = egui::Stroke::new(design_system::chrome_metrics().separator, theme.outline);
    let extent = Spacing::GutterLg.points();
    let line = |ui: &mut egui::Ui| {
        let size = if stacked {
            egui::vec2(extent, extent)
        } else {
            egui::vec2(width, extent)
        };
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let points = if stacked {
            [rect.center_top(), rect.center_bottom()]
        } else {
            [rect.left_center(), rect.right_center()]
        };
        ui.painter().line_segment(points, stroke);
    };
    if stacked {
        ui.horizontal(|ui| {
            line(ui);
            ui.label("Assigned to");
        });
    } else {
        ui.vertical(|ui| {
            ui.label("Assigned to");
            line(ui);
        });
    }
}

fn topology_node(
    ui: &mut egui::Ui,
    width: f32,
    scale: f32,
    title: &str,
    detail: &str,
    status: StatusKind,
) {
    let theme = design_system::theme_for(ui.visuals());
    let mut title_font = TypographyRole::TitleSm.font();
    title_font.size *= scale;
    let mut body_font = TypographyRole::BodySm.font();
    body_font.size *= scale;
    let foreground = status.foreground(ui.visuals());
    egui::Frame::new()
        .fill(theme.surface_container_low)
        .stroke(egui::Stroke::new(
            design_system::chrome_metrics().separator,
            theme.outline_variant,
        ))
        .corner_radius(Radius::Default.corner())
        .inner_margin(egui::Margin::same(Spacing::GutterSm.points() as i8))
        .show(ui, |ui| {
            ui.set_width(width);
            ui.label(
                egui::RichText::new(title)
                    .font(title_font)
                    .color(foreground),
            );
            if !detail.is_empty() {
                ui.label(egui::RichText::new(detail).font(body_font));
            }
        });
}

/// Checks the same identity and capability conditions used by capture.
fn selectable_vector(row: &ChannelRow, devices: &[ChannelRow], requires_fd: bool) -> bool {
    (!requires_fd || row.device.supports_fd())
        && devices
            .iter()
            .filter(|other| {
                other.device.device_id == row.device.device_id
                    && other.device.controller == row.device.controller
            })
            .count()
            == 1
}

fn backend_combo(ui: &mut egui::Ui, channel: &str, backend: &mut String) {
    egui::ComboBox::from_id_salt(("channel-map-backend", channel))
        .selected_text(backend.as_str())
        .show_ui(ui, |ui| {
            for known in KNOWN_BACKENDS {
                ui.selectable_value(backend, known.to_owned(), known);
            }
            if !KNOWN_BACKENDS.contains(&backend.as_str()) {
                let current = backend.clone();
                ui.selectable_value(backend, current.clone(), current);
            }
        })
        .response
        .accessible_name("Backend")
        .on_hover_text(format!("Backend for logical channel {channel}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    const PROJECT: &str = "schema_version = 1\n[project]\nname = \"ecu\"\n\
        [channels.CAN1]\ntype = \"can\"\nbitrate = 500000\n\
        [channels.CAN2]\ntype = \"can\"\nbitrate = 500000\n";

    fn project(dir: &Path) -> LoadedProject {
        let file = dir.join("canexus.toml");
        fs::write(&file, PROJECT).unwrap();
        canexus_project::load(&file).expect("project loads")
    }

    fn settle(ui: &mut ChannelMapUi) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while ui.is_busy() {
            ui.poll();
            assert!(Instant::now() < deadline, "worker timed out");
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn fill(ui: &mut ChannelMapUi, channel: &str, backend: &str, device: &str) {
        let draft = ui.draft_mut(channel).unwrap();
        draft.backend = backend.to_owned();
        draft.device = device.to_owned();
    }

    fn detected(serial: u32, channel: u32, controller: u32, capabilities: u32) -> ChannelRow {
        ChannelRow {
            device: canexus_hardware::Device {
                device_id: serial,
                channel,
                controller,
                capabilities,
            },
        }
    }

    #[test]
    fn new_project_assignments_follow_stable_controller_order() {
        let high = detected(4711, 1, 4, 1);
        let low = detected(4711, 17, 0, 0);
        let assignments = initial_vector_assignments(&[high, low]);
        assert_eq!(
            assignments,
            [
                (
                    "CAN1".to_owned(),
                    DeviceSelector::new("vector", "4711", Some("controller:0")).unwrap(),
                ),
                (
                    "CAN2".to_owned(),
                    DeviceSelector::new("vector", "4711", Some("controller:4")).unwrap(),
                ),
            ]
        );
        assert_eq!(initial_vector_assignments(&[low, high]), assignments);
        assert!(initial_vector_assignments(&[low, low]).is_empty());
        assert!(initial_vector_assignments(&[low, detected(42, 2, 0, 0)]).is_empty());
        assert!(initial_vector_assignments(&[]).is_empty());
    }

    #[test]
    fn existing_project_auto_maps_only_a_unique_complete_plan() {
        let pdir = tempfile::tempdir().unwrap();
        let file = pdir.path().join("canexus.toml");
        fs::write(
            &file,
            r#"schema_version = 1
[project]
name = "ECU"
[channels.Drive]
type = "can"
bitrate = 250000
[channels.Power]
type = "canfd"
bitrate = 500000
data_bitrate = 2000000
"#,
        )
        .unwrap();
        let project = canexus_project::load(&file).unwrap();
        let rows = display_rows(&LocalChannelMap::new().resolve(&project).unwrap());
        let classic = detected(4711, 3, 0, 0);
        let fd = detected(4711, 9, 1, 1);
        let assignments = automatic_vector_assignments(&project, &rows, &[classic, fd]);
        assert_eq!(
            assignments,
            [
                (
                    "Power".to_owned(),
                    DeviceSelector::new("vector", "4711", Some("controller:1")).unwrap(),
                ),
                (
                    "Drive".to_owned(),
                    DeviceSelector::new("vector", "4711", Some("controller:0")).unwrap(),
                ),
            ]
        );
        assert!(automatic_vector_assignments(&project, &rows, &[classic]).is_empty());
        assert!(automatic_vector_assignments(&project, &rows, &[fd, fd]).is_empty());
        assert!(
            automatic_vector_assignments(&project, &rows, &[detected(4711, 3, 0, 1), fd])
                .is_empty()
        );
    }

    #[test]
    fn auto_mapping_worker_preserves_saved_selector_and_unsaved_drafts() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        let key = ProjectKey::from_project(&project).unwrap();
        let mut map = LocalChannelMap::new();
        let saved = DeviceSelector::new("vector", "4711", Some("controller:0")).unwrap();
        map.set_mapping(&key, None, "CAN1", saved.clone()).unwrap();
        map.save(&store).unwrap();
        let before = fs::read(&store).unwrap();
        let devices = [detected(4711, 5, 0, 0), detected(4711, 7, 1, 0)];
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        settle(&mut ui);

        fill(&mut ui, "CAN2", "pcan", "draft");
        ui.offer_auto_mapping(&devices);
        settle(&mut ui);
        assert_eq!(fs::read(&store).unwrap(), before);
        assert_eq!(ui.rows()[1].label, StateLabel::Unmapped);
        ui.draft_mut("CAN2").unwrap().discard(None);

        ui.offer_auto_mapping(&devices);
        settle(&mut ui);
        assert!(ui.error().is_none());
        assert_eq!(ui.rows()[0].selector.as_ref(), Some(&saved));
        assert_eq!(ui.rows()[1].label, StateLabel::Mapped);
        assert_eq!(
            ui.rows()[1].selector.as_ref().unwrap().channel(),
            Some("controller:1")
        );
        let persisted = LocalChannelMap::load(&store).unwrap();
        assert_eq!(
            display_rows(&persisted.resolve(&project).unwrap()),
            ui.rows()
        );
        assert!(project_channels(&project, ui.rows(), &devices)
            .unwrap()
            .iter()
            .all(|request| !request.transmit()));
        ui.remove_mapping("CAN2");
        settle(&mut ui);
        ui.poll();
        assert_eq!(ui.rows()[1].label, StateLabel::Unmapped);
        assert_eq!(fs::read_dir(pdir.path()).unwrap().count(), 1);
    }

    #[test]
    fn ambiguous_discovery_never_creates_a_local_store() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        // Discovery can finish before the initial mapping load.
        ui.offer_auto_mapping(&[detected(4711, 0, 0, 0), detected(4711, 1, 1, 0)]);
        settle(&mut ui);
        assert!(!store.exists());
        assert!(ui
            .rows()
            .iter()
            .all(|row| row.label == StateLabel::Unmapped));
    }

    #[test]
    fn endpoints_in_use_ambiguous_or_incompatible_cannot_be_chosen() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut ui = ChannelMapUi::new(Some(sdir.path().join(STORE_FILE)));
        ui.start_load(&project(pdir.path()));
        settle(&mut ui);
        let (first, second) = (detected(4711, 0, 0, 0), detected(4711, 1, 1, 0));
        let blocker = |ui: &ChannelMapUi, name, device, devices: &[ChannelRow], fd| {
            ui.endpoint_blocker(name, &device, devices, fd)
        };
        assert_eq!(blocker(&ui, "CAN1", first, &[first, second], false), None);
        assert!(blocker(&ui, "CAN1", first, &[first], true)
            .unwrap()
            .contains("CAN FD"));
        assert!(blocker(&ui, "CAN1", first, &[first, first], false)
            .unwrap()
            .contains("uniquely"));

        ui.assign("CAN1", vector_selector(&first).unwrap());
        settle(&mut ui);
        assert!(blocker(&ui, "CAN2", first, &[first, second], false)
            .unwrap()
            .contains("CAN1"));
        assert_eq!(blocker(&ui, "CAN1", first, &[first, second], false), None);
        assert_eq!(blocker(&ui, "CAN2", second, &[first, second], false), None);
    }

    #[test]
    fn choosing_hardware_is_stored_at_once_and_reported_per_channel() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let manifest = fs::read(pdir.path().join("canexus.toml")).unwrap();
        let store = sdir.path().join(STORE_FILE);
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        let definition = &project.definition.channels["CAN1"];
        let state = |ui: &ChannelMapUi, devices: &[ChannelRow], required| {
            let (kind, text, _) = ui.assignment("CAN1", definition, devices, required);
            (kind, text)
        };
        assert_eq!(state(&ui, &[], true).1, "Loading…");
        settle(&mut ui);
        assert_eq!(state(&ui, &[], true), (StatusKind::Warning, "Not assigned"));
        // A virtual source does not need hardware, so nothing is wrong.
        assert_eq!(
            state(&ui, &[], false),
            (StatusKind::Neutral, "Not assigned")
        );

        let device = detected(4711, 0, 0, 0);
        ui.assign("CAN1", vector_selector(&device).unwrap());
        settle(&mut ui);
        let saved = LocalChannelMap::load(&store).unwrap();
        assert_eq!(display_rows(&saved.resolve(&project).unwrap()), ui.rows());
        assert_eq!(state(&ui, &[], true), (StatusKind::Neutral, "Assigned"));
        assert_eq!(
            state(&ui, &[device], true),
            (StatusKind::Success, "Detected")
        );
        assert_eq!(
            state(&ui, &[detected(42, 0, 0, 0)], true),
            (StatusKind::Warning, "Check hardware")
        );
        assert_eq!(
            fs::read(pdir.path().join("canexus.toml")).unwrap(),
            manifest
        );
    }

    #[test]
    fn saved_vector_plan_uses_capture_validation_and_never_treats_virtual_as_vector() {
        let project = canexus_project::load_str(
            &std::env::temp_dir().join("canexus.toml"),
            r#"schema_version = 1
[project]
name = "Bench"
[channels.Drive]
type = "can"
bitrate = 250000
[channels.Power]
type = "canfd"
bitrate = 500000
data_bitrate = 2000000
"#,
        )
        .unwrap();
        let mapped = |name: &str, backend: &str, device: &str, controller: &str| DisplayRow {
            name: name.into(),
            label: StateLabel::Mapped,
            detail: String::new(),
            selector: Some(DeviceSelector::new(backend, device, Some(controller)).unwrap()),
            declared: true,
        };
        let row = |channel, capabilities| ChannelRow {
            device: canexus_hardware::Device {
                device_id: 4711,
                channel,
                controller: channel,
                capabilities,
            },
        };
        let mappings = [
            mapped("Drive", "vector", "4711", "controller:0"),
            mapped("Power", "vector", "4711", "controller:1"),
        ];
        let discovered = [row(0, 0), row(1, 1)];
        let VectorPlanEvidence::Validated(plan) =
            vector_plan_evidence(&project, &mappings, &discovered)
        else {
            panic!("expected a validated Vector plan");
        };
        assert_eq!(plan.len(), 2);
        assert_eq!(plan[0].timing.nominal_bitrate, 250_000);
        assert_eq!(plan[0].timing.data_bitrate, 0);
        assert_eq!(plan[1].timing.nominal_bitrate, 500_000);
        assert_eq!(plan[1].timing.data_bitrate, 2_000_000);
        assert_eq!(plan[1].timing.clock_hz, 80_000_000);
        assert!(plan[1].timing.nominal_tseg1 > 0);
        assert!(plan[1].timing.data_tseg1 > 0);
        assert!(plan.iter().all(|channel| !channel.transmit()));
        for devices in [
            vec![],
            vec![row(0, 0), row(1, 0)],
            vec![row(0, 0), row(1, 1), row(1, 1)],
        ] {
            assert!(matches!(
                vector_plan_evidence(&project, &mappings, &devices),
                VectorPlanEvidence::Invalid(_)
            ));
        }
        let drive = &project.definition.channels["Drive"];
        let power = &project.definition.channels["Power"];
        let incompatible = [row(0, 0), row(1, 0)];
        assert!(vector_mapping_evidence(
            "Drive",
            drive,
            mappings[0].selector.as_ref().unwrap(),
            &incompatible,
        )
        .is_ok());
        let error = vector_mapping_evidence(
            "Power",
            power,
            mappings[1].selector.as_ref().unwrap(),
            &incompatible,
        )
        .unwrap_err();
        assert!(error.contains("not CAN FD capable"));

        let mut missing = mappings.clone();
        missing[1].label = StateLabel::Unmapped;
        missing[1].selector = None;
        assert!(matches!(
            vector_plan_evidence(&project, &missing, &discovered),
            VectorPlanEvidence::Invalid(_)
        ));
        missing[1].label = StateLabel::Ambiguous;
        assert!(matches!(
            vector_plan_evidence(&project, &missing, &discovered),
            VectorPlanEvidence::Invalid(_)
        ));
        let virtual_mappings = [
            mapped("Drive", "virtual", "v0", "0"),
            mapped("Power", "virtual", "v1", "1"),
        ];
        assert!(matches!(
            vector_plan_evidence(&project, &virtual_mappings, &[]),
            VectorPlanEvidence::OtherBackend
        ));
    }

    #[test]
    fn discard_mapping_draft_restores_saved_selector_without_store_write() {
        let saved = DeviceSelector::new("vector", "4711", Some("controller:0")).unwrap();
        let mut draft = Draft::from_selector(Some(&saved));
        assert!(!draft.is_dirty(Some(&saved)));
        draft.device.clear();
        assert!(draft.is_dirty(Some(&saved)));
        assert!(draft.selector().is_err());
        draft.discard(Some(&saved));
        assert!(!draft.is_dirty(Some(&saved)));
        assert_eq!(draft.selector().unwrap(), saved);

        draft.discard(None);
        assert!(!draft.is_dirty(None));
    }

    #[test]
    fn topology_view_state_is_independent_and_rendering_does_not_save() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let manifest = pdir.path().join("canexus.toml");
        let before = fs::read(&manifest).unwrap();
        let store = sdir.path().join(STORE_FILE);
        let mut mapping = ChannelMapUi::new(Some(store.clone()));
        mapping.start_load(&project);
        settle(&mut mapping);
        let rows = mapping.rows().to_vec();
        let graph_rows = display_rows(&[
            ResolvedChannel {
                name: "CAN1".into(),
                state: ChannelState::Mapped(DeviceSelector::new("virtual", "v0", None).unwrap()),
            },
            ResolvedChannel {
                name: "CAN2".into(),
                state: ChannelState::Unmapped,
            },
        ]);
        assert!(topology_selector(Some(&graph_rows[0])).is_some());
        assert!(topology_selector(Some(&graph_rows[1])).is_none());
        let context = egui::Context::default();
        design_system::configure_theme(&context);
        for theme in [egui::Theme::Light, egui::Theme::Dark] {
            context.set_theme(theme);
            for density in [
                design_system::Density::Compact,
                design_system::Density::Comfortable,
            ] {
                design_system::configure_density(&context, density);
                for (width, scale) in [(320.0, 1.0), (800.0, 1.5), (1100.0, 2.0)] {
                    let mut input = egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 900.0),
                        )),
                        ..Default::default()
                    };
                    input
                        .viewports
                        .entry(egui::ViewportId::ROOT)
                        .or_default()
                        .native_pixels_per_point = Some(scale);
                    let mut output = context.run_ui(input, |ui| {
                        ui.push_id("first-topology", |ui| {
                            let id = ui.scope_id().with(("saved-topology-zoom", 1u64));
                            ui.data_mut(|data| data.insert_temp(id, 1.25f32));
                            saved_topology(ui, &project, &graph_rows, 1);
                            assert_eq!(ui.data_mut(|data| data.get_temp::<f32>(id)), Some(1.25));
                        });
                        ui.push_id("second-topology", |ui| {
                            let id = ui.scope_id().with(("saved-topology-zoom", 1u64));
                            saved_topology(ui, &project, &graph_rows, 1);
                            assert_eq!(ui.data_mut(|data| data.get_temp::<f32>(id)), None);
                        });
                        ui.push_id("locked-mapping", |ui| {
                            ui.add_enabled_ui(false, |ui| {
                                mapping.hardware_combo(ui, "CAN1", false, &[], 200.0);
                                mapping.notices(ui, false);
                                mapping.details(ui, &project, &[]);
                            });
                        });
                    });
                    output.textures_delta.clear();
                    assert_eq!(mapping.rows(), rows.as_slice());
                    assert!(!mapping.is_busy());
                    assert!(!store.exists());
                    assert_eq!(fs::read(&manifest).unwrap(), before);
                }
            }
        }
    }

    #[test]
    fn store_path_is_in_state_dir_and_not_in_a_project() {
        let dir = crate::workspace_layout::state_dir();
        let path = default_store_path();
        assert_eq!(path, dir.as_ref().map(|d| d.join(STORE_FILE)));
        if let Some(path) = path {
            assert_eq!(path.file_name().unwrap(), STORE_FILE);
        }
    }

    #[test]
    fn rows_show_every_state_with_text_labels() {
        let sel = |b: &str, d: &str| DeviceSelector::new(b, d, None).unwrap();
        let rows = vec![
            ResolvedChannel {
                name: "A".into(),
                state: ChannelState::Mapped(sel("pcan", "1")),
            },
            ResolvedChannel {
                name: "B".into(),
                state: ChannelState::Unmapped,
            },
            ResolvedChannel {
                name: "C".into(),
                state: ChannelState::Ambiguous {
                    selector: sel("virtual", "v0"),
                    channels: vec!["C".into(), "D".into()],
                },
            },
            ResolvedChannel {
                name: "Old".into(),
                state: ChannelState::MappingRefersToUnknownChannel(sel("vector", "9")),
            },
        ];
        let out = display_rows(&rows);
        let labels: Vec<_> = out.iter().map(|r| r.label).collect();
        assert_eq!(
            labels,
            [
                StateLabel::Mapped,
                StateLabel::Unmapped,
                StateLabel::Ambiguous,
                StateLabel::Stale
            ]
        );
        assert!(out[0].detail.contains("backend pcan / device 1"));
        assert!(out[2].detail.contains("overlaps with: D"));
        assert!(!out[2].detail.contains("overlaps with: C"));
        assert!(!out[3].declared && out[3].selector.is_some());
        assert!(out[1].selector.is_none());
        assert_eq!(topology_selector(Some(&out[0])), out[0].selector.as_ref());
        for row in &out[1..] {
            assert!(topology_selector(Some(row)).is_none());
        }
        assert!(topology_selector(None).is_none());
    }

    #[test]
    fn save_then_remove_roundtrip_through_the_store() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join("nested").join(STORE_FILE);
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        settle(&mut ui);
        assert!(ui.error().is_none());
        assert!(ui.rows().iter().all(|r| r.label == StateLabel::Unmapped));

        fill(&mut ui, "CAN1", "virtual", "v0");
        ui.save_mapping("CAN1");
        settle(&mut ui);
        assert!(store.is_file());
        assert_eq!(ui.rows()[0].label, StateLabel::Mapped);
        // Same device on CAN2 is ambiguous for both.
        fill(&mut ui, "CAN2", "virtual", "v0");
        ui.save_mapping("CAN2");
        settle(&mut ui);
        assert!(ui.rows().iter().all(|r| r.label == StateLabel::Ambiguous));
        ui.remove_mapping("CAN2");
        settle(&mut ui);
        assert_eq!(ui.rows()[0].label, StateLabel::Mapped);
        assert_eq!(ui.rows()[1].label, StateLabel::Unmapped);
        // Nothing was written into the project directory.
        assert_eq!(fs::read_dir(pdir.path()).unwrap().count(), 1);
    }

    #[test]
    fn invalid_draft_is_reported_without_touching_the_store() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        settle(&mut ui);
        fill(&mut ui, "CAN1", "Bad Backend", "");
        ui.save_mapping("CAN1");
        assert!(!ui.is_busy());
        assert!(ui.error().is_some());
        assert!(!store.exists());
    }

    #[test]
    fn corrupt_and_newer_stores_are_kept_and_reported() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        for text in ["not [toml", "schema_version = 99\n"] {
            fs::write(&store, text).unwrap();
            let mut ui = ChannelMapUi::new(Some(store.clone()));
            ui.start_load(&project);
            settle(&mut ui);
            let error = ui.error().expect("load error").to_owned();
            assert!(error.contains("was not overwritten"), "{error}");
            assert!(error.contains(&store.display().to_string()), "{error}");
            assert!(ui.rows().is_empty());
            // Editing after a good load, then the file turning bad: the save
            // fails the same way and leaves the bytes alone.
            let good = sdir.path().join("good.toml");
            let _ = fs::remove_file(&good);
            let mut ui = ChannelMapUi::new(Some(good.clone()));
            ui.start_load(&project);
            settle(&mut ui);
            assert!(ui.error().is_none());
            fs::write(&good, text).unwrap();
            fill(&mut ui, "CAN1", "virtual", "v0");
            ui.save_mapping("CAN1");
            settle(&mut ui);
            assert!(ui.error().unwrap().contains("was not overwritten"));
            assert_eq!(fs::read_to_string(&good).unwrap(), text);
        }
    }

    #[test]
    fn oversize_store_is_reported_as_too_large() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        fs::File::create(&store)
            .unwrap()
            .set_len(canexus_project::MAX_MAP_FILE_BYTES + 1)
            .unwrap();
        let mut ui = ChannelMapUi::new(Some(store.clone()));
        ui.start_load(&project);
        settle(&mut ui);
        assert!(ui.error().unwrap().contains("exceeds"));
        assert!(ui.error().unwrap().contains("not overwritten"));
    }

    #[test]
    fn stale_entries_are_listed_and_kept() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let store = sdir.path().join(STORE_FILE);
        let key = ProjectKey::from_project(&project).unwrap();
        let mut map = LocalChannelMap::new();
        map.set_mapping(
            &key,
            None,
            "Gone",
            DeviceSelector::new("pcan", "1", None).unwrap(),
        )
        .unwrap();
        map.save(&store).unwrap();
        let mut ui = ChannelMapUi::new(Some(store));
        ui.start_load(&project);
        settle(&mut ui);
        let stale = ui.rows().iter().find(|r| r.name == "Gone").unwrap();
        assert_eq!(stale.label, StateLabel::Stale);
        // Saving another channel keeps the stale entry.
        fill(&mut ui, "CAN1", "virtual", "v0");
        ui.save_mapping("CAN1");
        settle(&mut ui);
        assert!(ui.rows().iter().any(|r| r.label == StateLabel::Stale));
    }

    #[test]
    fn missing_state_directory_reports_an_error() {
        let pdir = tempfile::tempdir().unwrap();
        let project = project(pdir.path());
        let mut ui = ChannelMapUi::new(None);
        ui.start_load(&project);
        assert!(!ui.is_busy());
        assert!(ui.error().is_some());
    }

    #[test]
    fn saving_one_channel_keeps_unsaved_edits_of_another() {
        let (pdir, sdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = project(pdir.path());
        let mut ui = ChannelMapUi::new(Some(sdir.path().join(STORE_FILE)));
        ui.start_load(&project);
        settle(&mut ui);
        fill(&mut ui, "CAN2", "pcan", "unsaved");
        fill(&mut ui, "CAN1", "virtual", "v0");
        ui.save_mapping("CAN1");
        settle(&mut ui);
        assert_eq!(ui.rows()[0].label, StateLabel::Mapped);
        let draft = ui.draft_mut("CAN2").unwrap();
        assert_eq!(
            (draft.backend.as_str(), draft.device.as_str()),
            ("pcan", "unsaved")
        );
    }

    #[test]
    fn result_of_a_previous_project_is_not_applied_after_reopen() {
        let (a, b, sdir) = (
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
            tempfile::tempdir().unwrap(),
        );
        let project_a = project(a.path());
        let file_b = b.path().join("canexus.toml");
        fs::write(
            &file_b,
            "schema_version = 1\n[project]\nname = \"b\"\n\
             [channels.OnlyB]\ntype = \"can\"\nbitrate = 500000\n",
        )
        .unwrap();
        let project_b = canexus_project::load(&file_b).unwrap();
        let mut ui = ChannelMapUi::new(Some(sdir.path().join(STORE_FILE)));
        ui.start_load(&project_a); // worker for A is in flight
        ui.start_load(&project_b); // B is queued behind it, never two workers
        assert!(ui.is_busy());
        settle(&mut ui);
        let names: Vec<_> = ui.rows().iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["OnlyB"]);
    }
}
