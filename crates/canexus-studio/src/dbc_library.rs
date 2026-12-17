//! Loaded DBC resources for the Signal Explorer (REQ-DBC-002/003/008).
//!
//! A [`DbcLibrary`] owns an ordered list of imported DBC files. The order is
//! the priority order of the DEV-035 [`DbcCatalog`]: when several enabled
//! DBCs define the same message ID on a channel, the first one wins. Each DBC
//! applies to all channels or to one channel ([`ChannelScope`]); a catalog is
//! built per observed `(source, channel)` pair by [`build_catalog`].
//!
//! Files are read and parsed on a background thread ([`DbcLoadJob`]); the UI
//! thread only polls the result. Source files are never modified
//! (REQ-SIG-008): the path is kept for display and linking.

use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
};

use canexus_core::{
    can::CanId,
    dbc::{
        import::{import_dbc, DbcDiagnostic, DbcImportError, DbcMessage, MAX_DBC_TEXT_BYTES},
        DbcCatalog, DbcChannel, DbcSource, DbcSourceId,
    },
    event::ChannelId,
    SourceId,
};

use canexus_project::RevisionedInput;

/// Upper bound for the number of DBC files loaded at once.
pub const MAX_DBC_FILES: usize = 16;

/// Built-in demo DBC matching the virtual capture fixtures (fabricated text).
///
/// The text is embedded from `assets/demo.dbc`, which can also be loaded from
/// disk. `0x123` is the constant Classic frame on channel 0, `0x1ABCDE`
/// (extended, DBC ID `0x80000000 | 0x1ABCDE`) the 64-byte FD frame on channel
/// 1 whose `FdWord`, `FdCounter`, `FdFlag` and `FdTriangle` signals vary with
/// the virtual clock (see `demo_traffic`), `0x456` the remote frame (never
/// decodable).
pub const DEMO_DBC: &str = include_str!("../assets/demo.dbc");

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
    /// The file was not valid UTF-8 and was decoded lossily.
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
        if self.slots.len() >= MAX_DBC_FILES * canexus_project::MAX_CHANNELS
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

/// Builds the DEV-035 catalog for one runtime channel.
///
/// Only DBCs whose scope applies to `channel` participate; disabled ones keep
/// their position so priority is preserved.
pub fn build_catalog(
    slots: &[DbcSlot],
    source: SourceId,
    channel: ChannelId,
) -> Result<DbcCatalog<Arc<DbcMessage>>, String> {
    let mut sources = Vec::new();
    for slot in slots.iter().filter(|slot| slot.scope.applies_to(channel)) {
        let messages = slot
            .entry
            .messages
            .iter()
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

/// Reads at most [`MAX_DBC_TEXT_BYTES`] bytes of `path` as text.
pub fn read_text(path: &Path) -> Result<(String, bool), String> {
    let file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    read_open_file(file, path)
}

fn read_open_file(file: impl Read, path: &Path) -> Result<(String, bool), String> {
    let mut bytes = Vec::new();
    file.take(MAX_DBC_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() > MAX_DBC_TEXT_BYTES {
        return Err(format!(
            "{} exceeds the {} MiB DBC limit",
            path.display(),
            MAX_DBC_TEXT_BYTES / (1024 * 1024)
        ));
    }
    Ok(match String::from_utf8(bytes) {
        Ok(text) => (text, false),
        // DBC files are frequently Windows-1252; keep ASCII structure intact.
        Err(error) => (String::from_utf8_lossy(error.as_bytes()).into_owned(), true),
    })
}

/// Result of a background import.
pub type DbcLoadResult = Result<DbcEntry, String>;

/// A DBC import running on its own thread.
pub struct DbcLoadJob {
    receiver: mpsc::Receiver<DbcLoadResult>,
    /// What is being loaded, for the status line.
    pub label: String,
    /// Channel scope requested when the job was started.
    pub scope: ChannelScope,
}

impl DbcLoadJob {
    /// Reads and imports a file in the background.
    pub fn start_file(id: DbcSourceId, path: PathBuf, scope: ChannelScope) -> Self {
        let label = path.display().to_string();
        Self::spawn(label, scope, move || {
            let (text, lossy) = read_text(&path)?;
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into(),
            );
            import_text(id, name, Some(path), &text, lossy)
        })
    }

    /// Opens a scoped project input on the worker, rechecking links at use time.
    pub fn start_project_file(
        id: DbcSourceId,
        input: RevisionedInput,
        scope: ChannelScope,
    ) -> Self {
        let label = input.path().display().to_string();
        Self::spawn(label, scope, move || {
            let path = input.path();
            let mut file = input
                .open()
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let (text, lossy) = read_open_file(&mut file, path)?;
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into(),
            );
            let entry = import_text(id, name, Some(path.to_path_buf()), &text, lossy)?;
            input
                .verify(&file)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            Ok(entry)
        })
    }

    /// Imports the built-in demo DBC in the background.
    pub fn start_demo(id: DbcSourceId, scope: ChannelScope) -> Self {
        Self::spawn("demo DBC".to_owned(), scope, move || {
            import_text(id, "demo (built-in)".to_owned(), None, DEMO_DBC, false)
        })
    }

    fn spawn(
        label: String,
        scope: ChannelScope,
        work: impl FnOnce() -> DbcLoadResult + Send + 'static,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let failed = sender.clone();
        let spawned = thread::Builder::new()
            .name("dbc-import".into())
            .spawn(move || {
                let _ = sender.send(work());
            });
        if let Err(error) = spawned {
            let _ = failed.send(Err(format!("Cannot start DBC import: {error}")));
        }
        Self {
            receiver,
            label,
            scope,
        }
    }

    /// Takes the finished result, if any. A vanished worker is an error.
    pub fn poll(&self) -> Option<DbcLoadResult> {
        match self.receiver.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("DBC import worker stopped unexpectedly".to_owned()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrame, CanFrameFlags},
        dbc::import::MAX_MESSAGES,
        event::{EventDirection, Observed, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
    };
    use std::fmt::Write as _;

    fn entry(id: u64, text: &str) -> DbcEntry {
        import_text(DbcSourceId::new(id), format!("dbc{id}"), None, text, false).unwrap()
    }

    #[test]
    fn demo_dbc_imports_all_messages_without_diagnostics() {
        let demo = entry(1, DEMO_DBC);
        assert!(demo.diagnostics.is_empty(), "{:?}", demo.diagnostics);
        assert_eq!(demo.messages.len(), 3);
        assert_eq!(demo.signal_count(), 11);
        assert!(demo.message(CanId::standard(0x123).unwrap()).is_some());
        assert!(demo.message(CanId::extended(0x1abcde).unwrap()).is_some());
        // Standard and extended identifiers with equal numbers are distinct.
        assert!(demo.message(CanId::standard(0x456).unwrap()).is_some());
        assert!(demo.message(CanId::extended(0x456).unwrap()).is_none());
    }

    #[test]
    fn comment_declarations_cannot_exhaust_the_message_limit() {
        let mut text = String::from("CM_ \"ignored\n");
        for id in 0..MAX_MESSAGES {
            writeln!(text, "BO_ {} Fake: 1 X", 0x8000_0000usize + id).unwrap();
        }
        text.push_str("\";\nBO_ 291 Real: 1 X\n");
        let imported = entry(1, &text);
        assert!(imported.diagnostics.is_empty());
        assert_eq!(imported.messages.len(), 1);
        assert_eq!(
            imported
                .message(CanId::standard(291).unwrap())
                .unwrap()
                .message
                .name,
            "Real"
        );
    }

    #[test]
    fn duplicate_library_identity_is_rejected_without_replacing_the_import() {
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        library
            .add(entry(id.get(), DEMO_DBC), ChannelScope::All)
            .unwrap();
        let generation = library.slots()[0].entry.generation;
        assert!(library
            .add(entry(id.get(), DEMO_DBC), ChannelScope::Channel(0))
            .is_err());
        assert_eq!(library.slots().len(), 1);
        assert_eq!(library.slots()[0].entry.generation, generation);
        assert_eq!(library.slots()[0].scope, ChannelScope::All);
    }

    #[test]
    fn import_errors_are_reported_not_panicked() {
        let error = import_text(
            DbcSourceId::new(1),
            "x".into(),
            None,
            "BO_ 1 X: 99 Y\n SG_ broken",
            false,
        )
        .unwrap_err();
        assert!(error.contains("line"), "{error}");
    }

    #[test]
    fn scope_matching_and_overlap() {
        let c0 = ChannelId::new(0);
        assert!(ChannelScope::All.applies_to(c0));
        assert!(ChannelScope::Channel(0).applies_to(c0));
        assert!(!ChannelScope::Channel(1).applies_to(c0));
        assert!(ChannelScope::Channel(1).overlaps(ChannelScope::All));
        assert!(!ChannelScope::Channel(1).overlaps(ChannelScope::Channel(2)));
    }

    #[test]
    fn priority_order_decides_collisions_per_channel() {
        let other = "BO_ 291 Other: 2 X\n SG_ Alt : 0|16@1+ (1,0) [0|0] \"\" X\n";
        let mut library = DbcLibrary::default();
        let first = library.allocate_id();
        library
            .add(entry(first.get(), DEMO_DBC), ChannelScope::All)
            .unwrap();
        let second = library.allocate_id();
        library
            .add(entry(second.get(), other), ChannelScope::Channel(0))
            .unwrap();
        let id = CanId::standard(0x123).unwrap();
        let slots = library.snapshot();
        assert_eq!(shadowed_by(&slots, 1, id), Some(0));
        assert_eq!(shadowed_by(&slots, 0, id), None);

        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 2, &[1, 2]).unwrap();
        let probe = |channel: u32, slots: &DbcSet| {
            let channel = ChannelId::new(channel);
            let catalog = build_catalog(slots, SourceId::new(1), channel).unwrap();
            let observed = Observed {
                id: RawEventId {
                    source: SourceId::new(1),
                    sequence: 0,
                },
                channel,
                timestamp: EventTimestamp::new(
                    0,
                    ClockDomainId::new(1),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                direction: EventDirection::Rx,
                value: frame,
            };
            catalog
                .default_interpretation(&observed)
                .map(|i| i.dbc_source)
        };
        assert_eq!(probe(0, &slots), Some(first));
        // After moving the second DBC up it wins on channel 0 only.
        library.move_up(second);
        let slots = library.snapshot();
        assert_eq!(probe(0, &slots), Some(second));
        assert_eq!(probe(1, &slots), Some(first));
        library.set_enabled(second, false);
        assert_eq!(probe(0, &library.snapshot()), Some(first));
        library.remove(first);
        assert_eq!(probe(0, &library.snapshot()), None);
    }

    #[test]
    fn library_limit_and_background_job() {
        let mut library = DbcLibrary::default();
        for _ in 0..MAX_DBC_FILES {
            let id = library.allocate_id();
            library
                .add(entry(id.get(), DEMO_DBC), ChannelScope::All)
                .unwrap();
        }
        let id = library.allocate_id();
        assert!(library
            .add(entry(id.get(), DEMO_DBC), ChannelScope::All)
            .is_err());

        let job = DbcLoadJob::start_demo(DbcSourceId::new(99), ChannelScope::All);
        let result = loop {
            if let Some(result) = job.poll() {
                break result;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!(result.unwrap().messages.len(), 3);
        let missing = DbcLoadJob::start_file(
            DbcSourceId::new(100),
            PathBuf::from("/definitely/not/here.dbc"),
            ChannelScope::All,
        );
        let result = loop {
            if let Some(result) = missing.poll() {
                break result;
            }
            thread::sleep(std::time::Duration::from_millis(2));
        };
        assert!(result.unwrap_err().contains("here.dbc"));
    }
}
