//! Loaded DBC resources for the Signal Explorer (REQ-DBC-002/003/008).
//!
//! A [`DbcLibrary`] owns an ordered list of imported DBC files. The order is
//! the priority order of the DEV-035 [`canexus_core::dbc::DbcCatalog`]: when several enabled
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
    sync::mpsc,
    thread,
};

use canexus_core::dbc::{import::MAX_DBC_TEXT_BYTES, DbcSourceId};
pub use canexus_core::measurement::runtime::catalog::*;
#[cfg(test)]
use canexus_core::{can::CanId, event::ChannelId, SourceId};
use canexus_project::RevisionedInput;

/// Built-in demo DBC matching the virtual capture fixtures (fabricated text).
///
/// The text is embedded from `assets/demo.dbc`, which can also be loaded from
/// disk. `0x123` is the constant Classic frame on channel 0, `0x1ABCDE`
/// (extended, DBC ID `0x80000000 | 0x1ABCDE`) the 64-byte FD frame on channel
/// 1 whose `FdWord`, `FdCounter`, `FdFlag` and `FdTriangle` signals vary with
/// the virtual clock (see `demo_traffic`), `0x456` the remote frame (never
/// decodable).
pub const DEMO_DBC: &str = include_str!("../assets/demo.dbc");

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
            let catalog =
                build_catalog(slots, SourceId::new(1), channel, [id].into_iter()).unwrap();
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
