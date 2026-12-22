//! Immutable DBC snapshots and the rule that selects a definition for a frame.
//!
//! [`find_message`] is the one rule shared by the decoder and every view: the
//! first enabled DBC in priority order that matches the frame wins. A DBC
//! matches by exact identifier or, for J1939 parameter groups, by PGN (see
//! [`DbcEntry::match_frame`]).
use crate::{
    can::CanId,
    dbc::{
        import::{import_dbc, DbcDiagnostic, DbcImportError, DbcMessage},
        DbcSourceId,
    },
    event::ChannelId,
    protocol_plugin::j1939::{Header, Pgn},
};
use std::{collections::HashMap, path::PathBuf, sync::Arc};

/// J1939 null address. Definitions use it when any controller may send them.
const ANY_SENDER: u8 = 0xfe;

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
    /// Whether frames match by J1939 parameter group (REQ-J1939-008).
    pub j1939: bool,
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
    /// J1939 source address of a frame decoded with this definition; `None`
    /// for definitions that belong to one CAN identifier.
    #[must_use]
    pub fn sender(&self, frame: CanId) -> Option<u8> {
        self.j1939
            .then(|| parameter_group(frame))
            .flatten()
            .map(|header| header.source)
    }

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
    /// Positions in `messages` of the J1939 definitions of each PGN.
    groups: Arc<HashMap<Pgn, Vec<usize>>>,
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

    /// Finds the definition of a received frame: the exact identifier, else
    /// the J1939 definition of its parameter group.
    ///
    /// Priority never matters. If the file defines the group several times,
    /// the definition with the frame's source address wins, then one for any
    /// sender (`0xFE`); an equal destination decides between those. Without a
    /// single best definition nothing is selected. The content of a
    /// proprietary group depends on its sender, so a definition of another
    /// source address never applies to it.
    #[must_use]
    pub fn match_frame(&self, can_id: CanId) -> Option<&DbcMessageRef> {
        if let Some(exact) = self.message(can_id) {
            return Some(exact);
        }
        if self.groups.is_empty() {
            return None;
        }
        let frame = parameter_group(can_id)?;
        let mut best = None;
        let mut unique = false;
        for &index in self.groups.get(&frame.pgn)? {
            let message = &self.messages[index];
            let Some(defined) = parameter_group(message.can_id) else {
                continue;
            };
            let sender = if defined.source == frame.source {
                2
            } else {
                u8::from(defined.source == ANY_SENDER)
            };
            if sender == 0 && frame.pgn.is_proprietary() {
                continue;
            }
            let rank = (sender, defined.destination == frame.destination);
            match best {
                Some((highest, _)) if rank < highest => {}
                Some((highest, _)) if rank == highest => unique = false,
                _ => {
                    best = Some((rank, message));
                    unique = true;
                }
            }
        }
        best.filter(|_| unique).map(|(_, message)| message)
    }

    /// Finds a definition by its declared identifier. Use
    /// [`match_frame`](Self::match_frame) for received frames.
    #[must_use]
    pub fn message(&self, can_id: CanId) -> Option<&DbcMessageRef> {
        self.messages
            .binary_search_by_key(&sort_key(can_id), |message| sort_key(message.can_id))
            .ok()
            .map(|index| &self.messages[index])
    }
}

/// J1939 header of an identifier. The extended data page (ISO 15765 and
/// others) is not J1939 application data.
pub(super) fn parameter_group(id: CanId) -> Option<Header> {
    Header::decode(id).filter(|header| header.pgn.raw() & 0x2_0000 == 0)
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

/// First enabled DBC in priority order whose scope covers `channel` and that
/// defines the frame `id`, with the selected definition.
#[must_use]
pub fn find_message(
    slots: &[DbcSlot],
    channel: ChannelId,
    id: CanId,
) -> Option<(&DbcSlot, &DbcMessageRef)> {
    slots
        .iter()
        .filter(|slot| slot.enabled && slot.scope.applies_to(channel))
        .find_map(|slot| slot.entry.match_frame(id).map(|message| (slot, message)))
}

/// Index of the highest-priority enabled slot before `index` that defines
/// `can_id` on an overlapping channel scope; its message hides this one.
#[must_use]
pub fn shadowed_by(slots: &[DbcSlot], index: usize, can_id: CanId) -> Option<usize> {
    let scope = slots.get(index)?.scope;
    slots[..index].iter().position(|earlier| {
        earlier.enabled
            && earlier.scope.overlaps(scope)
            && earlier.entry.match_frame(can_id).is_some()
    })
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
                j1939: meta.is_some_and(|meta| meta.j1939),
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
    let mut groups: HashMap<Pgn, Vec<usize>> = HashMap::new();
    for (index, message) in messages.iter().enumerate().filter(|(_, m)| m.j1939) {
        if let Some(header) = parameter_group(message.can_id) {
            groups.entry(header.pgn).or_default().push(index);
        }
    }
    let signal_count = messages
        .iter()
        .map(|message| message.message.signals.len())
        .sum();
    Ok(DbcEntry {
        id,
        label,
        path,
        messages: messages.into(),
        groups: Arc::new(groups),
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

#[cfg(test)]
mod tests {
    use super::*;

    const J1939_FILE: &str = "BA_DEF_ \"ProtocolType\" STRING ;\n\
         BA_DEF_DEF_ \"ProtocolType\" \"\";\nBA_ \"ProtocolType\" \"J1939\";\n";

    fn entry(messages: &[(u32, &str)], attributes: &str) -> DbcEntry {
        let mut text = String::new();
        for (id, name) in messages {
            text.push_str(&format!("BO_ {} {name}: 8 ECU\n", id | 0x8000_0000));
        }
        text.push_str(attributes);
        import_text(DbcSourceId::new(1), "t".into(), None, &text, false).unwrap()
    }

    fn name(entry: &DbcEntry, id: u32) -> Option<&str> {
        entry
            .match_frame(CanId::extended(id).unwrap())
            .map(|message| message.message.name.as_str())
    }

    #[test]
    fn any_sender_priority_and_destination_select_the_parameter_group() {
        let entry = entry(&[(0x0CF0_04FE, "EEC1"), (0x0C00_00FE, "TSC1")], J1939_FILE);
        for id in [0x0CF0_0400, 0x18F0_0421, 0x0CF0_04FE] {
            assert_eq!(name(&entry, id), Some("EEC1"), "{id:X}");
        }
        // PDU1: the second byte is the destination, not part of the PGN.
        assert_eq!(name(&entry, 0x0C00_0B03), Some("TSC1"));
        assert_eq!(name(&entry, 0x0CF0_0500), None, "another PGN");
        assert_eq!(name(&entry, 0x0DF0_0400), None, "data page");
        assert_eq!(name(&entry, 0x0EF0_0400), None, "extended data page");
        let standard = CanId::standard(0x7FE).unwrap();
        assert!(entry.match_frame(standard).is_none());
        let message = entry.match_frame(CanId::extended(0x18F0_0421).unwrap());
        assert_eq!(
            message
                .unwrap()
                .sender(CanId::extended(0x18F0_0421).unwrap()),
            Some(0x21)
        );
    }

    #[test]
    fn several_definitions_of_a_group_are_chosen_by_address_and_never_guessed() {
        let sources = entry(
            &[
                (0x18FE_EE00, "Engine1"),
                (0x18FE_EE01, "Engine2"),
                (0x18FE_EEFE, "Other"),
            ],
            J1939_FILE,
        );
        assert_eq!(name(&sources, 0x0CFE_EE01), Some("Engine2"));
        assert_eq!(name(&sources, 0x18FE_EE33), Some("Other"));
        let no_default = entry(&[(0x18FE_EE00, "A"), (0x18FE_EE01, "B")], J1939_FILE);
        assert_eq!(name(&no_default, 0x18FE_EE33), None);
        let destinations = entry(
            &[(0x0C00_0003, "ToEngine"), (0x0C00_0F03, "ToRetarder")],
            J1939_FILE,
        );
        assert_eq!(name(&destinations, 0x1800_0F03), Some("ToRetarder"));
        assert_eq!(name(&destinations, 0x0C00_2203), None);
    }

    #[test]
    fn a_proprietary_group_applies_only_to_its_sender() {
        let own = entry(&[(0x18FF_1000, "Own")], J1939_FILE);
        assert_eq!(name(&own, 0x0CFF_1000), Some("Own"));
        assert_eq!(name(&own, 0x18FF_1017), None);
        let any = entry(&[(0x18FF_10FE, "Any")], J1939_FILE);
        assert_eq!(name(&any, 0x18FF_1017), Some("Any"));
        // The content of a standard group does not depend on the sender.
        let standard = entry(&[(0x18FE_EE00, "ET1")], J1939_FILE);
        assert_eq!(name(&standard, 0x18FE_EE17), Some("ET1"));
    }

    #[test]
    fn only_declared_j1939_messages_match_by_group() {
        let plain = entry(&[(0x0CF0_04FE, "X")], "");
        assert_eq!(name(&plain, 0x0CF0_04FE), Some("X"));
        assert_eq!(name(&plain, 0x0CF0_0400), None);

        let formats = "BA_DEF_ BO_ \"VFrameFormat\" ENUM \"StandardCAN\",\"ExtendedCAN\",\"reserved\",\"J1939PG\";\n\
             BA_DEF_DEF_ \"VFrameFormat\" \"ExtendedCAN\";\n\
             BA_ \"VFrameFormat\" BO_ 2364540158 3;\n";
        let mixed = entry(
            &[(0x0CF0_04FE, "Group"), (0x0CF0_05FE, "Plain")],
            &format!("{J1939_FILE}{formats}"),
        );
        assert_eq!(name(&mixed, 0x0CF0_0400), Some("Group"));
        assert_eq!(name(&mixed, 0x0CF0_0500), None);
    }
}
