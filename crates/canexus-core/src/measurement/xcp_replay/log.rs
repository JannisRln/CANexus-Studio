//! The file with the decode contexts of one recording.
//!
//! It is written while the recording runs, so an interrupted recording keeps
//! the layout of its XCP packets. Each line is one record: a context, or the
//! pointer changes that the last context saw since.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};

use super::{AddressChange, XcpDaqDecodeContext, MAX_CONTEXTS};

/// Companion file name inside a recording run directory (JSON lines).
pub const CONTEXT_FILE: &str = "xcp-daq-contexts.jsonl";
/// Bound of the companion file that a reader accepts.
pub const MAX_CONTEXT_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// One line of the file.
#[derive(Clone, Debug, PartialEq)]
pub enum ContextRecord {
    /// A started acquisition with everything known of it so far.
    Context(Arc<XcpDaqDecodeContext>),
    /// What the last context saw since the record before.
    Changes {
        /// Changed places, in order.
        changes: Vec<AddressChange>,
        /// See [`XcpDaqDecodeContext::changes_cut`].
        cut: bool,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Line<'a> {
    Context(&'a XcpDaqDecodeContext),
    Changes {
        changes: &'a [AddressChange],
        cut: bool,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReadLine {
    Context(Box<XcpDaqDecodeContext>),
    Changes {
        changes: Vec<AddressChange>,
        cut: bool,
    },
}

/// Appends to the companion file of a running recording.
#[derive(Debug)]
pub struct ContextLog {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    contexts: usize,
    changes: usize,
    cut: bool,
}

impl ContextLog {
    /// The file is created with the first record.
    #[must_use]
    pub fn new(run_dir: &Path) -> Self {
        Self {
            path: run_dir.join(CONTEXT_FILE),
            file: None,
            size: 0,
            contexts: 0,
            changes: 0,
            cut: false,
        }
    }

    /// What the file does not have yet. `contexts` are all contexts of the
    /// recording; only the last one may still change. Memory only.
    #[must_use]
    pub fn news(&self, contexts: &[Arc<XcpDaqDecodeContext>]) -> Vec<ContextRecord> {
        let mut news = Vec::new();
        if let Some(last) = self.contexts.checked_sub(1).and_then(|at| contexts.get(at)) {
            let changes = last.changes.get(self.changes..).unwrap_or_default();
            if !changes.is_empty() || last.changes_cut != self.cut {
                news.push(ContextRecord::Changes {
                    changes: changes.to_vec(),
                    cut: last.changes_cut,
                });
            }
        }
        let new = contexts.iter().skip(self.contexts);
        news.extend(new.cloned().map(ContextRecord::Context));
        news
    }

    /// Writes and syncs records of [`Self::news`]. After an error the file
    /// ends with the last complete record, and the rest can be tried again.
    pub fn append(&mut self, records: &[ContextRecord]) -> io::Result<()> {
        for record in records {
            if matches!(record, ContextRecord::Context(_)) && self.contexts >= MAX_CONTEXTS {
                return Err(io::Error::other(
                    "too many XCP DAQ contexts in one recording",
                ));
            }
            let line = match record {
                ContextRecord::Context(context) => Line::Context(context),
                ContextRecord::Changes { changes, cut } => Line::Changes { changes, cut: *cut },
            };
            let mut line = serde_json::to_vec(&line).map_err(io::Error::other)?;
            line.push(b'\n');
            let size = self.size + line.len() as u64;
            if size > MAX_CONTEXT_FILE_BYTES {
                // Otherwise the earlier ones could not be read any more either.
                return Err(io::Error::other(
                    "the XCP DAQ contexts of one recording are too large",
                ));
            }
            if self.file.is_none() {
                // Not `append`: Windows then refuses `set_len`.
                let file = OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&self.path)?;
                self.file = Some(file);
            }
            let Some(file) = &mut self.file else {
                continue;
            };
            // Also removes what an earlier failed attempt left.
            file.set_len(self.size)?;
            file.seek(SeekFrom::Start(self.size))?;
            if let Err(error) = file.write_all(&line).and_then(|()| file.sync_data()) {
                let _ = file.set_len(self.size);
                return Err(error);
            }
            self.size = size;
            match record {
                ContextRecord::Context(context) => {
                    self.contexts += 1;
                    self.changes = context.changes.len();
                    self.cut = context.changes_cut;
                }
                ContextRecord::Changes { changes, cut } => {
                    self.changes += changes.len();
                    self.cut = *cut;
                }
            }
        }
        Ok(())
    }

    /// [`Self::news`] and [`Self::append`] in one step.
    pub fn sync(&mut self, contexts: &[Arc<XcpDaqDecodeContext>]) -> io::Result<()> {
        let news = self.news(contexts);
        self.append(&news)
    }

    /// Removes the file: without the layout of a later acquisition its
    /// packets would be decoded with an earlier one.
    pub fn discard(self) -> io::Result<()> {
        if self.file.is_none() {
            return Ok(());
        }
        drop(self.file);
        fs::remove_file(self.path)
    }
}

/// Loads the contexts of a recording run directory. A missing companion is
/// an empty list; a malformed or oversized one is an error, never ignored.
/// Only a recording without a completion marker may end within a record,
/// which is then left out.
pub fn load_contexts(run_dir: &Path) -> io::Result<Vec<XcpDaqDecodeContext>> {
    let invalid = |message: &str| io::Error::new(io::ErrorKind::InvalidData, message);
    // Opened once: a running recording can delete the file at any time.
    let mut file = match File::open(run_dir.join(CONTEXT_FILE)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() > MAX_CONTEXT_FILE_BYTES {
        return Err(invalid("XCP DAQ context companion is too large"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let complete = bytes.iter().rposition(|&byte| byte == b'\n');
    let complete = complete.map_or(0, |end| end + 1);
    if complete < bytes.len() {
        if crate::recording::is_marked_complete(run_dir)? {
            return Err(invalid("XCP DAQ context companion is cut off"));
        }
        bytes.truncate(complete);
    }
    let text = String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut contexts = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let line: ReadLine = serde_json::from_str(line)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        match line {
            ReadLine::Context(context) => {
                if contexts.len() == MAX_CONTEXTS {
                    return Err(invalid("too many XCP DAQ contexts"));
                }
                contexts.push(*context);
            }
            ReadLine::Changes { changes, cut } => {
                let Some(last) = contexts.last_mut() else {
                    return Err(invalid("XCP DAQ pointer changes without a context"));
                };
                last.changes.extend(changes);
                last.changes_cut |= cut;
            }
        }
    }
    for context in &contexts {
        context
            .prepare()
            .map_err(|_| invalid("invalid XCP DAQ context"))?;
    }
    Ok(contexts)
}

#[cfg(test)]
mod tests {
    use super::{super::tests::context, super::ContextPlace, super::ContextPoll, *};

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            let thread = std::thread::current().id();
            let name = format!("canexus-context-log-{}-{thread:?}", std::process::id());
            let dir = Self(std::env::temp_dir().join(name));
            let _ = fs::remove_dir_all(&dir.0);
            fs::create_dir_all(&dir.0).unwrap();
            dir
        }

        fn load(&self) -> io::Result<Vec<XcpDaqDecodeContext>> {
            load_contexts(&self.0)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Reads one signal behind a pointer instead of measuring it.
    fn following(from_sequence: u64) -> XcpDaqDecodeContext {
        let mut context = context(from_sequence, false);
        let entry = context.lists[0].odts[0][0];
        context.lists.clear();
        context.polls = vec![ContextPoll {
            entry,
            address: None,
        }];
        context
    }

    fn moved(sequence: u64) -> AddressChange {
        AddressChange {
            sequence,
            signal: 1,
            place: ContextPlace::At(0x2000, 0),
        }
    }

    /// The writer of a running recording deletes the file when a context is
    /// missing. Only on Unix, because on Windows another program that looks at
    /// the file, like a virus scanner, can get in the way of the many
    /// deletions.
    #[cfg(unix)]
    #[test]
    fn a_file_that_is_deleted_meanwhile_holds_no_contexts() {
        let dir = Dir::new();
        let path = dir.0.join(CONTEXT_FILE);
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..2_000 {
                    fs::write(&path, b"").unwrap();
                    fs::remove_file(&path).unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                assert_eq!(load_contexts(&dir.0).unwrap(), []);
            }
        });
    }

    #[test]
    fn every_state_of_a_running_recording_can_be_read() {
        let dir = Dir::new();
        assert!(dir.load().unwrap().is_empty());
        let mut log = ContextLog::new(&dir.0);
        log.sync(&[]).unwrap();
        assert!(!dir.0.join(CONTEXT_FILE).exists());
        let mut contexts = vec![Arc::new(following(0))];
        let check = |log: &mut ContextLog, contexts: &[Arc<XcpDaqDecodeContext>]| {
            log.sync(contexts).unwrap();
            let size = log.size;
            assert!(log.news(contexts).is_empty());
            log.sync(contexts).unwrap();
            assert_eq!(size, log.size, "nothing is written twice");
            let loaded: Vec<_> = dir.load().unwrap().into_iter().map(Arc::new).collect();
            assert_eq!(loaded, contexts);
        };
        check(&mut log, &contexts);
        Arc::make_mut(&mut contexts[0]).follow(&[moved(3), moved(4)]);
        check(&mut log, &contexts);
        // The rest of an acquisition, and the next one with its first changes.
        let last = Arc::make_mut(&mut contexts[0]);
        last.changes.push(moved(5));
        last.changes_cut = true;
        let mut next = following(7);
        next.changes = vec![moved(8)];
        contexts.push(Arc::new(next));
        check(&mut log, &contexts);
        Arc::make_mut(&mut contexts[1]).follow(&[moved(9)]);
        check(&mut log, &contexts);
        log.discard().unwrap();
        assert!(dir.load().unwrap().is_empty());
    }

    #[test]
    fn only_an_unfinished_recording_may_end_within_a_record() {
        let dir = Dir::new();
        let contexts = [Arc::new(context(0, true)), Arc::new(context(7, false))];
        let path = dir.0.join(CONTEXT_FILE);
        let mut log = ContextLog::new(&dir.0);
        log.sync(&contexts[..1]).unwrap();
        // A failed attempt left a part of its record.
        log.file.as_mut().unwrap().write_all(b"{\"cont").unwrap();
        assert_eq!(dir.load().unwrap().len(), 1);
        log.sync(&contexts).unwrap();
        let whole = fs::read(&path).unwrap();
        let first = whole.iter().position(|&byte| byte == b'\n').unwrap() + 1;
        for end in [1, first - 1, first, first + 1, whole.len() - 1] {
            fs::write(&path, &whole[..end]).unwrap();
            assert_eq!(dir.load().unwrap().len(), usize::from(end >= first));
        }
        for marker in ["recording.complete", "mdf4-recording.complete"] {
            fs::write(dir.0.join(marker), "").unwrap();
            let error = dir.load().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            fs::write(&path, &whole).unwrap();
            assert_eq!(dir.load().unwrap().len(), 2);
            fs::remove_file(dir.0.join(marker)).unwrap();
            fs::write(&path, &whole[..first + 1]).unwrap();
        }
    }

    #[test]
    fn damaged_records_are_refused() {
        let dir = Dir::new();
        let path = dir.0.join(CONTEXT_FILE);
        for text in [
            "not json\n",
            "{\"context\":{\"version\":1}}\n",
            "{\"changes\":{\"changes\":[],\"cut\":false}}\n",
        ] {
            fs::write(&path, text).unwrap();
            let error = dir.load().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{text}");
        }
    }

    #[test]
    fn the_file_stays_small_enough_to_be_read() {
        let dir = Dir::new();
        let contexts = [Arc::new(context(0, false)), Arc::new(context(1, false))];
        let mut log = ContextLog::new(&dir.0);
        log.sync(&contexts[..1]).unwrap();
        let written = log.size;
        log.size = MAX_CONTEXT_FILE_BYTES - 100;
        assert!(log.sync(&contexts).is_err());
        assert_eq!(dir.load().unwrap().len(), 1);
        // The refused one is still news.
        log.size = written;
        log.sync(&contexts).unwrap();
        assert_eq!(dir.load().unwrap().len(), 2);
    }
}
