//! Immutable DBC snapshots and channel-specific decoder catalogs.
use crate::{
    can::CanId,
    dbc::{
        import::{import_dbc, DbcDiagnostic, DbcImportError, DbcMessage},
        DbcCatalog, DbcChannel, DbcSource, DbcSourceId,
    },
    event::ChannelId,
    SourceId,
};
use std::{path::PathBuf, sync::Arc};

/// Upper bound for the number of DBC files loaded at once.
pub const MAX_DBC_FILES: usize = 16;

/// Maximum number of priority entries, including channel-specific aliases.
pub const MAX_DBC_SLOTS: usize = MAX_DBC_FILES * 32;

/// Channels a DBC applies to.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ChannelScope {
    /// Every channel of every source.
    All,
    /// Only this channel.
    Channel(u32),
}

impl ChannelScope {
    /// Whether frames of `channel` are interpreted by a DBC with this scope.
    #[must_use]
    pub const fn applies_to(self, channel: ChannelId) -> bool {
        match self {
            Self::All => true,
            Self::Channel(only) => only == channel.get(),
        }
    }

    /// Whether the two scopes can ever select the same channel.
    #[must_use]
    pub const fn overlaps(self, other: Self) -> bool {
        match (self, other) {
            (Self::Channel(a), Self::Channel(b)) => a == b,
            _ => true,
        }
    }

    /// Short label such as `all channels` or `channel 1`.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::All => "all channels".to_owned(),
            Self::Channel(channel) => format!("channel {channel}"),
        }
    }
}

/// One message of an imported DBC.
#[derive(Clone, Debug)]
pub struct DbcMessageRef {
    /// Typed CAN identifier (standard or extended).
    pub can_id: CanId,
    /// Imported definition, shared with the decoder thread.
    pub message: Arc<DbcMessage>,
    /// Validated `GenMsgCycleTime` period, if the DBC declares one
    /// (DEV-032 message timing).
    pub cycle_time: Option<std::time::Duration>,
    /// One-based line of the `BO_` declaration; 0 when unknown.
    pub line: usize,
    /// Description from the first valid `CM_ BO_` declaration.
    pub description: Option<Arc<str>>,
    /// Source line and description per signal, in the order of
    /// `message.signals`.
    pub signal_docs: Arc<[SignalDoc]>,
}

/// Source documentation of one imported signal (DEV-011).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignalDoc {
    /// One-based line of the `SG_` declaration; 0 when unknown.
    pub line: usize,
    /// Description from the first valid `CM_ SG_` declaration.
    pub description: Option<Arc<str>>,
}

impl DbcMessageRef {
    /// Documentation of signal `index`, if any was retained.
    #[must_use]
    pub fn signal_doc(&self, index: usize) -> Option<&SignalDoc> {
        self.signal_docs.get(index)
    }
}

/// Immutable result of importing one DBC file.
#[derive(Clone, Debug)]
pub struct DbcEntry {
    /// Catalog identity, unique within the library.
    pub id: DbcSourceId,
    /// Display name (file name or `demo`).
    pub label: String,
    /// Source file, `None` for the built-in demo (REQ-SIG-008).
    pub path: Option<PathBuf>,
    /// Messages sorted by identifier.
    pub messages: Arc<[DbcMessageRef]>,
    signal_count: usize,
    /// Import findings, at most the core limit.
    pub diagnostics: Arc<[DbcDiagnostic]>,
    /// More findings existed than were retained.
    pub diagnostics_truncated: bool,
    /// The file is neither UTF-8 nor Windows-1252; some text was replaced.
    pub lossy_text: bool,
    /// Process-unique number of this import; a reload or re-import never
    /// reuses it, unlike an `Arc` address. Keys derived caches.
    pub generation: u64,
}

impl DbcEntry {
    /// Number of signals over all messages.
    #[must_use]
    pub fn signal_count(&self) -> usize {
        self.signal_count
    }

    /// Finds a message by identifier.
    #[must_use]
    pub fn message(&self, can_id: CanId) -> Option<&DbcMessageRef> {
        self.messages
            .binary_search_by_key(&sort_key(can_id), |message| sort_key(message.can_id))
            .ok()
            .map(|index| &self.messages[index])
    }
}

fn sort_key(id: CanId) -> (bool, u32) {
    (id.is_extended(), id.raw())
}

/// One position in the priority order with its user settings.
#[derive(Clone, Debug)]
pub struct DbcSlot {
    /// Imported resource.
    pub entry: Arc<DbcEntry>,
    /// Channels this DBC applies to.
    pub scope: ChannelScope,
    /// Disabled DBCs keep their priority but never interpret frames.
    pub enabled: bool,
}

/// Immutable priority-ordered snapshot shared with the decoder thread.
pub type DbcSet = Vec<DbcSlot>;

/// Ordered DBC list, highest priority first.
#[derive(Debug, Default)]
pub struct DbcLibrary {
    slots: Vec<DbcSlot>,
    next_id: u64,
}

impl DbcLibrary {
    /// Allocates the next catalog identity.
    pub fn allocate_id(&mut self) -> DbcSourceId {
        self.next_id += 1;
        DbcSourceId::new(self.next_id)
    }

    /// Slots in priority order.
    #[must_use]
    pub fn slots(&self) -> &[DbcSlot] {
        &self.slots
    }

    /// Cheap copy for the decoder thread.
    #[must_use]
    pub fn snapshot(&self) -> Arc<DbcSet> {
        Arc::new(self.slots.clone())
    }

    /// Counts distinct imported resources, not their channel assignments.
    pub fn resource_count(&self) -> usize {
        self.slots
            .iter()
            .map(|slot| slot.entry.generation)
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    /// Adds a DBC at the lowest priority.
    pub fn add(&mut self, entry: DbcEntry, scope: ChannelScope) -> Result<(), String> {
        if self.slots.len() >= MAX_DBC_SLOTS
            || (self.resource_count() >= MAX_DBC_FILES
                && !self
                    .slots
                    .iter()
                    .any(|slot| slot.entry.generation == entry.generation))
        {
            return Err(format!("At most {MAX_DBC_FILES} DBC files can be loaded"));
        }
        if self.position(entry.id).is_some() {
            return Err(format!("Duplicate DBC source identity {}", entry.id.get()));
        }
        self.slots.push(DbcSlot {
            entry: Arc::new(entry),
            scope,
            enabled: true,
        });
        Ok(())
    }

    /// Removes a DBC.
    pub fn remove(&mut self, id: DbcSourceId) {
        self.slots.retain(|slot| slot.entry.id != id);
    }

    /// Moves a DBC one step towards the highest priority.
    pub fn move_up(&mut self, id: DbcSourceId) {
        if let Some(index) = self.position(id).filter(|&index| index > 0) {
            self.slots.swap(index, index - 1);
        }
    }

    /// Moves a DBC one step towards the lowest priority.
    pub fn move_down(&mut self, id: DbcSourceId) {
        if let Some(index) = self
            .position(id)
            .filter(|&index| index + 1 < self.slots.len())
        {
            self.slots.swap(index, index + 1);
        }
    }

    /// Enables or disables a DBC without changing its priority.
    pub fn set_enabled(&mut self, id: DbcSourceId, enabled: bool) {
        if let Some(index) = self.position(id) {
            self.slots[index].enabled = enabled;
        }
    }

    /// Changes the channel scope of a DBC.
    pub fn set_scope(&mut self, id: DbcSourceId, scope: ChannelScope) {
        if let Some(index) = self.position(id) {
            self.slots[index].scope = scope;
        }
    }

    fn position(&self, id: DbcSourceId) -> Option<usize> {
        self.slots.iter().position(|slot| slot.entry.id == id)
    }
}

/// Index of the highest-priority enabled slot before `index` that defines
/// `can_id` on an overlapping channel scope; its message hides this one.
#[must_use]
pub fn shadowed_by(slots: &[DbcSlot], index: usize, can_id: CanId) -> Option<usize> {
    let scope = slots.get(index)?.scope;
    slots[..index].iter().position(|earlier| {
        earlier.enabled && earlier.scope.overlaps(scope) && earlier.entry.message(can_id).is_some()
    })
}

/// Index only the selected message identifiers for one runtime channel.
///
/// Only DBCs whose scope applies to `channel` participate; disabled ones keep
/// their position so priority is preserved.
pub fn build_catalog(
    slots: &[DbcSlot],
    source: SourceId,
    channel: ChannelId,
    selected: impl Iterator<Item = CanId> + Clone,
) -> Result<DbcCatalog<Arc<DbcMessage>>, String> {
    let mut sources = Vec::new();
    for slot in slots.iter().filter(|slot| slot.scope.applies_to(channel)) {
        let messages = selected
            .clone()
            .filter_map(|id| slot.entry.message(id))
            .map(|message| (message.can_id, Arc::clone(&message.message)));
        sources.push(
            DbcSource::new(slot.entry.id, slot.enabled, messages)
                .map_err(|error| format!("{error:?}"))?,
        );
    }
    DbcCatalog::new(DbcChannel { source, channel }, sources).map_err(|error| format!("{error:?}"))
}

/// Imports DBC text. Blocking; run it on a worker thread.
pub fn import_text(
    id: DbcSourceId,
    label: String,
    path: Option<PathBuf>,
    text: &str,
    lossy_text: bool,
) -> Result<DbcEntry, String> {
    let import = import_dbc(id, true, text).map_err(describe_import_error)?;
    let diagnostics = import.diagnostics;
    let diagnostics_truncated = import.diagnostics_truncated;
    let metadata = import.metadata;
    // The parser owns declaration recognition and limits. Transfer only the
    // definitions it actually imported, without rescanning or probe frames.
    let mut messages: Vec<_> = import
        .source
        .into_messages()
        .map(|(can_id, message)| {
            let meta = metadata.get(&can_id);
            let signal_docs = message
                .signals
                .iter()
                .map(|signal| {
                    meta.and_then(|meta| meta.signals.get(&signal.name))
                        .map_or_else(SignalDoc::default, |doc| SignalDoc {
                            line: doc.line,
                            description: doc.description.as_deref().map(Arc::from),
                        })
                })
                .collect();
            DbcMessageRef {
                can_id,
                cycle_time: meta.and_then(|meta| meta.cycle_time),
                line: meta.map_or(0, |meta| meta.line),
                description: meta
                    .and_then(|meta| meta.description.as_deref())
                    .map(Arc::from),
                signal_docs,
                message: Arc::new(message),
            }
        })
        .collect();
    messages.sort_by_key(|message| sort_key(message.can_id));
    let signal_count = messages
        .iter()
        .map(|message| message.message.signals.len())
        .sum();
    Ok(DbcEntry {
        id,
        label,
        path,
        messages: messages.into(),
        signal_count,
        diagnostics: diagnostics.into(),
        diagnostics_truncated,
        lossy_text,
        generation: NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    })
}

static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Identity of a DBC set for caches: import generation, enabled flag and
/// scope of every slot in priority order.
#[must_use]
pub fn set_key(slots: &[DbcSlot]) -> Vec<(u64, bool, ChannelScope)> {
    slots
        .iter()
        .map(|slot| (slot.entry.generation, slot.enabled, slot.scope))
        .collect()
}

fn describe_import_error(error: DbcImportError) -> String {
    format!("DBC import failed at line {}: {:?}", error.line, error.kind)
}
