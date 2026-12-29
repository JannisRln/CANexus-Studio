//! Writes the XCP decode contexts of a running recording to its directory.
//!
//! The raw XCP packets of a recording can be decoded only with them, so an
//! interrupted recording needs them as well. The capture worker only notes
//! them in memory; a thread of the recording writes what is new.

use std::{
    path::Path,
    sync::{mpsc, Weak},
    thread,
    time::Duration,
};

use canexus_core::{measurement::xcp_replay::ContextLog, session::Generation};

use super::{lock, DaqContexts, RecordingTap};

/// Longest time that a context waits for being written.
const INTERVAL: Duration = Duration::from_millis(500);

/// Handle of the writing thread, which ends with it.
pub(super) struct ContextWriter {
    last: mpsc::SyncSender<DaqContexts>,
    thread: thread::JoinHandle<Result<(), String>>,
}

impl ContextWriter {
    pub(super) fn start(
        tap: Weak<RecordingTap>,
        generation: Generation,
        directory: &Path,
    ) -> Result<Self, String> {
        let mut log = Some(ContextLog::new(directory));
        let (last, stopped) = mpsc::sync_channel::<DaqContexts>(1);
        let thread = thread::Builder::new()
            .name("recording-xcp".into())
            .spawn(move || loop {
                match stopped.recv_timeout(INTERVAL) {
                    // Without a finished recording nobody asks for the result.
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let news = tap.upgrade().and_then(|tap| {
                            tap.with_recorded_contexts(generation, |contexts| {
                                contexts.news(log.as_ref())
                            })
                        });
                        if let Some(news) = news {
                            // What fails here is tried again.
                            let _ = write(&mut log, news);
                        }
                    }
                    Ok(contexts) => {
                        let news = contexts.news(log.as_ref());
                        write(&mut log, news)?;
                        return contexts.error.map_or(Ok(()), Err);
                    }
                }
            })
            .map_err(|error| format!("Cannot start the XCP context writer: {error}"))?;
        Ok(Self { last, thread })
    }

    /// Writes the rest and waits for it. Fails if the recording lacks a
    /// context.
    pub(super) fn finish(self, contexts: DaqContexts) -> Result<(), String> {
        let sent = self.last.send(contexts);
        let result = self.thread.join();
        match (sent, result) {
            (Ok(()), Ok(result)) => result,
            _ => Err("The XCP context writer ended early".into()),
        }
    }
}

/// `None`: a context is missing, so none is kept.
type News = Option<Vec<canexus_core::measurement::xcp_replay::ContextRecord>>;

impl DaqContexts {
    fn news(&self, log: Option<&ContextLog>) -> News {
        self.error
            .is_none()
            .then(|| log.map_or_else(Vec::new, |log| log.news(&self.contexts)))
    }
}

fn write(log: &mut Option<ContextLog>, news: News) -> Result<(), String> {
    let result = match (news, log.as_mut()) {
        (Some(news), Some(log)) => log.append(&news),
        (None, _) => log.take().map_or(Ok(()), ContextLog::discard),
        (Some(_), None) => Ok(()),
    };
    result.map_err(|error| format!("XCP DAQ decode context not written: {error}"))
}

impl RecordingTap {
    /// Runs `read` with the contexts of the recording in this capture
    /// generation, if it is installed. Short work under the locks.
    fn with_recorded_contexts<T>(
        &self,
        generation: Generation,
        read: impl FnOnce(&DaqContexts) -> T,
    ) -> Option<T> {
        let recorder = lock(&self.recorder);
        let recorder = recorder
            .as_ref()
            .filter(|recorder| recorder.generation == generation)?;
        Some(match &recorder.daq_contexts {
            Some(ended) => read(ended),
            None => read(&lock(&self.daq_contexts)),
        })
    }
}

#[cfg(test)]
pub(super) fn wait_for(directory: &Path, contexts: usize) {
    use canexus_core::measurement::xcp_replay::load_contexts;
    let start = std::time::Instant::now();
    while load_contexts(directory).unwrap().len() != contexts {
        assert!(start.elapsed() < Duration::from_secs(10), "not written");
        thread::sleep(Duration::from_millis(10));
    }
}

/// The directory of a recording that was cut off now: its files, without the
/// completion that a real interruption prevents.
#[cfg(test)]
pub(super) fn cut_off(directory: &Path, copy: &Path) {
    std::fs::create_dir(copy).unwrap();
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
    }
}
