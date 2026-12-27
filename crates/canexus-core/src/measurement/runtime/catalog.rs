//! Immutable DBC snapshots and channel-specific decoder catalogs.
use crate::{
    can::CanId,
    dbc::{
        import::{import_dbc, DbcDiagnostic, DbcImportError, DbcMessage},
        DbcCatalog, DbcChannel, DbcSource, DbcSourceId,
    },
    event::ChannelId,
    protocol_plugin::j1939::{Header, Pgn},
    trigger::IdMatch,
    SourceId,
};
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};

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

    /// Short label such as `all channels` or `CAN 1` (channel 0), numbered as
    /// in the Trace.
    #[must_use]
    pub fn label(self) -> String {
        match self {
            Self::All => "all channels".to_owned(),
            Self::Channel(channel) => format!("CAN {}", u64::from(channel) + 1),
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
    /// Parameter group of a message the DBC declares as J1939. Frames of the
    /// same group from other senders use this definition too (DEV-046).
    pub pgn: Option<Pgn>,
    /// One-based line of the `BO_` declaration; 0 when unknown.
    pub line: usize,
    /// Description from the first valid `CM_ BO_` declaration.
    pub description: Option<Arc<str>>,
    /// Source line and description per signal, in the order of
    /// `message.signals`.
    pub signal_docs: Arc<[SignalDoc]>,
    /// Computed on first use.
    definition: OnceLock<String>,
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
    /// [`DbcMessage::definition_id`], computed once.
    #[must_use]
    pub fn definition_id(&self) -> &str {
        self.definition.get_or_init(|| self.message.definition_id())
    }

    /// Documentation of signal `index`, if any was retained.
    #[must_use]
    pub fn signal_doc(&self, index: usize) -> Option<&SignalDoc> {
        self.signal_docs.get(index)
    }
}

/// How one DBC defines a received frame.
#[derive(Clone, Copy, Debug)]
pub enum FrameMatch<'a> {
    /// The DBC does not define the frame.
    None,
    /// A message with exactly this identifier.
    Exact(&'a DbcMessageRef),
    /// The only J1939 message for this parameter group, or for this group and
    /// sender; priority, sender or destination differ.
    Pgn(&'a DbcMessageRef),
    /// Several J1939 messages share the parameter group and none is the only
    /// one for this sender, so no definition is chosen.
    AmbiguousPgn(Pgn, usize),
}

impl<'a> FrameMatch<'a> {
    /// The chosen definition, if any.
    #[must_use]
    pub const fn message(self) -> Option<&'a DbcMessageRef> {
        match self {
            Self::Exact(message) | Self::Pgn(message) => Some(message),
            Self::None | Self::AmbiguousPgn(..) => None,
        }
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
    /// Parameter group, sender and message index of every J1939 message,
    /// sorted for lookup by group and by group and sender.
    j1939: Arc<[(u32, u8, usize)]>,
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

    /// Finds the definition of a received frame: the exact identifier first,
    /// then the parameter group of messages the DBC declares as J1939.
    #[must_use]
    pub fn frame_match(&self, can_id: CanId) -> FrameMatch<'_> {
        if let Some(message) = self.message(can_id) {
            return FrameMatch::Exact(message);
        }
        if self.j1939.is_empty() {
            return FrameMatch::None;
        }
        match parameter_group(can_id) {
            Some((pgn, sender)) => self.group_match(pgn, sender),
            None => FrameMatch::None,
        }
    }

    /// Whether the DBC declares at least one J1939 message.
    #[must_use]
    pub fn is_j1939(&self) -> bool {
        !self.j1939.is_empty()
    }

    /// Every J1939 message with its parameter group, sorted by group.
    pub fn j1939_messages(&self) -> impl Iterator<Item = (Pgn, &DbcMessageRef)> {
        self.j1939
            .iter()
            .filter_map(|&(pgn, _, index)| Some((Pgn::new(pgn)?, self.messages.get(index)?)))
    }

    /// Finds the J1939 message for a parameter group from `sender`, e.g. of a
    /// reassembled payload, which has no CAN identifier of its own.
    #[must_use]
    pub fn group_match(&self, pgn: Pgn, sender: u8) -> FrameMatch<'_> {
        let start = self.j1939.partition_point(|entry| entry.0 < pgn.raw());
        let group = &self.j1939[start..];
        let group = &group[..group.partition_point(|entry| entry.0 == pgn.raw())];
        let same_sender = &group[group.partition_point(|entry| entry.1 < sender)..];
        let same_sender = &same_sender[..same_sender.partition_point(|entry| entry.1 == sender)];
        match (group, same_sender) {
            ([], _) => FrameMatch::None,
            ([only], _) | (_, [only]) => FrameMatch::Pgn(&self.messages[only.2]),
            _ => FrameMatch::AmbiguousPgn(pgn, group.len()),
        }
    }

    /// The identifiers whose frames `message` describes. For a J1939 message
    /// these are all of its parameter group, or those of its sender if the
    /// DBC defines the group several times.
    #[must_use]
    pub fn id_match(&self, message: &DbcMessageRef) -> IdMatch {
        const SENDER: u32 = 0xFF;
        const PDU1_GROUP: u32 = 0x03FF_0000;
        const PDU2_GROUP: u32 = 0x03FF_FF00;
        let exact = IdMatch::exact(message.can_id);
        let Some(pgn) = message.pgn else {
            return exact;
        };
        let sender = message.can_id.raw() & SENDER;
        let same_group = |entry: &&(u32, u8, usize)| entry.0 == pgn.raw();
        let group = self.j1939.iter().filter(same_group);
        let mask = match group.clone().count() {
            0 | 1 => 0,
            _ if group.filter(|entry| u32::from(entry.1) == sender).count() == 1 => SENDER,
            _ => return exact,
        };
        let mask = mask
            | if pgn.is_pdu1() {
                PDU1_GROUP
            } else {
                PDU2_GROUP
            };
        IdMatch::masked(message.can_id, mask).unwrap_or(exact)
    }

    /// Definition chosen by [`frame_match`](Self::frame_match).
    #[must_use]
    pub fn frame_message(&self, can_id: CanId) -> Option<&DbcMessageRef> {
        self.frame_match(can_id).message()
    }

    /// Finds a message by its declared identifier.
    #[must_use]
    pub fn message(&self, can_id: CanId) -> Option<&DbcMessageRef> {
        self.messages
            .binary_search_by_key(&sort_key(can_id), |message| sort_key(message.can_id))
            .ok()
            .map(|index| &self.messages[index])
    }
}

/// Parameter group and sender of a J1939 identifier. Identifiers with the
/// extended data page belong to other protocols and have none.
fn parameter_group(id: CanId) -> Option<(Pgn, u8)> {
    const EXTENDED_DATA_PAGE: u32 = 0x2_0000;
    Header::decode(id)
        .filter(|header| header.pgn.raw() & EXTENDED_DATA_PAGE == 0)
        .map(|header| (header.pgn, header.source))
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

/// Index of the highest-priority enabled slot before `index` that interprets
/// frames of `can_id` on an overlapping channel scope, by identifier or J1939
/// parameter group; its message hides this one.
#[must_use]
pub fn shadowed_by(slots: &[DbcSlot], index: usize, can_id: CanId) -> Option<usize> {
    let scope = slots.get(index)?.scope;
    slots[..index].iter().position(|earlier| {
        earlier.enabled
            && earlier.scope.overlaps(scope)
            && earlier.entry.frame_message(can_id).is_some()
    })
}

/// Index only the selected message identifiers for one runtime channel.
///
/// Only DBCs whose scope applies to `channel` participate; disabled ones keep
/// their position so priority is preserved. A higher-priority DBC that defines
/// a selected identifier only by its J1939 parameter group takes precedence,
/// as in the Trace.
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
            .filter_map(|id| Some((id, slot.entry.frame_message(id)?)))
            .map(|(id, message)| (id, Arc::clone(&message.message)));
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
                pgn: meta
                    .filter(|meta| meta.j1939)
                    .and_then(|_| parameter_group(can_id))
                    .map(|(pgn, _)| pgn),
                line: meta.map_or(0, |meta| meta.line),
                description: meta
                    .and_then(|meta| meta.description.as_deref())
                    .map(Arc::from),
                signal_docs,
                message: Arc::new(message),
                definition: OnceLock::new(),
            }
        })
        .collect();
    messages.sort_by_key(|message| sort_key(message.can_id));
    let mut j1939: Vec<_> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let pgn = message.pgn?;
            Some((pgn.raw(), Header::decode(message.can_id)?.source, index))
        })
        .collect();
    j1939.sort_unstable();
    let signal_count = messages
        .iter()
        .map(|message| message.message.signals.len())
        .sum();
    Ok(DbcEntry {
        id,
        label,
        path,
        messages: messages.into(),
        j1939: j1939.into(),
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
