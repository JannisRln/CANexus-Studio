//! Trace observers of plugins (REQ-TRACE-074).
//!
//! The capture or replay worker copies every frame into a bounded [`Stream`].
//! It never waits for a plugin: when one falls behind, the oldest frames are
//! dropped, counted and reported to it as an interruption. A [`Feeder`] passes
//! the frames of the stream to one plugin in order and stores its answers with
//! exact frames, so that every view and background query can look them up like
//! those of a built-in observer. An answer stays when its plugin ends.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, PoisonError,
    },
};

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed, RawEventId},
    observer::{Info, Meaning, Observer},
    plugin_host::trace_observer::Observation,
};
use canexus_plugin_native::panel_session::{Operation, MAX_OBSERVED_FRAMES};

use crate::{trace_profile::bounded, trace_projection::MessageIdentity};

/// Frames a plugin may be behind; about 2 MiB when full. A plugin activated
/// later also starts with these. Twice the window of a replay.
const MAX_STREAM: usize = 16 * 1024;
/// Answers kept per plugin; the oldest are dropped first.
const MAX_ANSWERS: usize = 128 * 1024;
/// Bound of their names and texts in bytes.
const MAX_ANSWER_BYTES: usize = 16 * 1024 * 1024;
/// Messages whose last answer is remembered for the Fixed view.
const MAX_MESSAGES: usize = 4096;
/// Different plugins of one capture or replay.
const MAX_PLUGINS: usize = 32;
/// Consecutive failed requests after which a plugin is no longer asked.
const MAX_FAILURES: u8 = 3;
/// Keeps plugins apart from built-in observers; no plugin ID has a colon.
const ID_PREFIX: &str = "plugin:";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The latest frames in the order of the capture or replay.
#[derive(Default)]
struct Stream {
    frames: VecDeque<Observed<CanFrame>>,
    /// Position of the first kept frame, counted from the start.
    first: u64,
    /// Positions of frames that do not continue the one before.
    interruptions: VecDeque<u64>,
}

/// Consecutive frames for one plugin.
#[derive(Debug, Eq, PartialEq)]
struct Batch {
    frames: Vec<Observed<CanFrame>>,
    /// The first frame does not continue the previous batch.
    restart: bool,
    /// Frames that were dropped before the plugin could read them.
    skipped: u64,
    next: u64,
}

impl Stream {
    fn end(&self) -> u64 {
        self.first + self.frames.len() as u64
    }

    fn push(&mut self, events: &[Observed<CanFrame>]) {
        let end = self.end() + events.len() as u64;
        // Only the tail of a larger batch would survive.
        let kept = &events[events.len().saturating_sub(MAX_STREAM)..];
        let room = MAX_STREAM - kept.len();
        self.frames.drain(..self.frames.len().saturating_sub(room));
        self.frames.extend(kept);
        self.first = end - self.frames.len() as u64;
        while self
            .interruptions
            .front()
            .is_some_and(|&position| position < self.first)
        {
            self.interruptions.pop_front();
        }
    }

    fn interrupt(&mut self) {
        let position = self.end();
        if self.interruptions.back() != Some(&position) {
            self.interruptions.push_back(position);
        }
    }

    /// The frames from `position` to the next interruption, at most `limit`.
    fn read(&self, position: u64, limit: usize) -> Option<Batch> {
        let start = position.max(self.first);
        let index = self.interruptions.partition_point(|&at| at < start);
        let interrupted = self.interruptions.get(index) == Some(&start);
        let stop = self
            .interruptions
            .get(index + usize::from(interrupted))
            .map_or(self.end(), |&at| at.min(self.end()))
            .min(start + limit as u64);
        if start >= stop {
            return None;
        }
        let range = (start - self.first) as usize..(stop - self.first) as usize;
        Some(Batch {
            frames: self.frames.range(range).copied().collect(),
            restart: interrupted || start > position,
            skipped: start - position,
            next: stop,
        })
    }
}

type FrameKey = (RawEventId, ChannelId);

fn frame_key(event: &Observed<CanFrame>) -> FrameKey {
    (event.id, event.channel)
}

/// Last judged frame of a message: its sequence and what it meant.
type Latest = (u64, Option<Arc<Observation>>);

/// What a plugin has said so far.
#[derive(Default)]
struct Answers {
    frames: HashMap<FrameKey, (u64, Arc<Observation>)>,
    /// Oldest first, with the serial number of the answer. An entry whose
    /// number differs was replaced, as when a replay repeats a frame.
    order: VecDeque<(FrameKey, u64)>,
    serial: u64,
    bytes: usize,
    latest: HashMap<MessageIdentity, Latest>,
    active: bool,
    skipped: u64,
    problem: Option<String>,
}

fn size(answer: &Observation) -> usize {
    answer.name.len() + answer.text.as_ref().map_or(0, String::len)
}

impl Answers {
    fn remove(&mut self, key: &FrameKey) {
        if let Some((_, old)) = self.frames.remove(key) {
            self.bytes -= size(&old);
        }
    }

    /// Stores the answer to `event`; returns whether it differs from before.
    fn insert(&mut self, event: &Observed<CanFrame>, answer: Option<Observation>) -> bool {
        let answer = answer.map(Arc::new);
        if self.latest.len() >= MAX_MESSAGES {
            self.latest.clear();
        }
        self.latest.insert(
            MessageIdentity::from(event),
            (event.id.sequence, answer.clone()),
        );
        let key = frame_key(event);
        let before = self.frames.get(&key).map(|(_, old)| old);
        let changed = before != answer.as_ref();
        self.remove(&key);
        if let Some(answer) = answer {
            self.serial += 1;
            self.bytes += size(&answer);
            self.frames.insert(key, (self.serial, answer));
            self.order.push_back((key, self.serial));
        }
        while self.order.len() > MAX_ANSWERS || self.bytes > MAX_ANSWER_BYTES {
            let Some((key, serial)) = self.order.pop_front() else {
                break;
            };
            if self.frames.get(&key).is_some_and(|(now, _)| *now == serial) {
                self.remove(&key);
            }
        }
        changed
    }
}

/// The observer of one plugin with its answers for one capture or replay.
pub(crate) struct External {
    id: String,
    title: String,
    description: String,
    answers: Mutex<Answers>,
}

impl External {
    /// What the plugin said about `event`. In a view of the latest frames
    /// (`latest`), a frame the plugin has not judged yet keeps the answer to
    /// the previous one of its message; a cyclic message would otherwise never
    /// show an answer.
    fn answer(&self, event: &Observed<CanFrame>, latest: bool) -> Option<Arc<Observation>> {
        let answers = lock(&self.answers);
        if let Some((_, found)) = answers.frames.get(&frame_key(event)) {
            return Some(Arc::clone(found));
        }
        let (judged, previous) = latest
            .then(|| answers.latest.get(&MessageIdentity::from(event)))
            .flatten()?;
        previous
            .as_ref()
            .filter(|_| *judged < event.id.sequence)
            .map(Arc::clone)
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Why the plugin may have left frames out, for the user.
    pub(crate) fn note(&self) -> Option<String> {
        let answers = lock(&self.answers);
        let mut notes = Vec::new();
        if let Some(problem) = &answers.problem {
            notes.push(format!("Stopped after repeated errors: {problem}"));
        } else if !answers.active {
            notes.push("The plugin is not active. New frames are not recognized.".to_owned());
        }
        if answers.skipped > 0 {
            notes.push(format!(
                "{} frames were not checked, because the plugin was too slow or failed.",
                answers.skipped
            ));
        }
        (!notes.is_empty()).then(|| notes.join(" "))
    }
}

/// Adapter of an [`External`] to one view.
pub(crate) struct ExternalObserver<'a> {
    pub(crate) external: &'a External,
    /// The view shows the latest frame of each message.
    pub(crate) latest: bool,
}

impl<'a> Observer<'a> for ExternalObserver<'a> {
    fn info(&self) -> Info<'a> {
        Info {
            id: &self.external.id,
            title: &self.external.title,
            description: &self.external.description,
        }
    }

    fn observe(&self, event: &Observed<CanFrame>) -> Option<Meaning<'a>> {
        Some(self.external.answer(event, self.latest)?.meaning())
    }

    fn detail(&self, event: &Observed<CanFrame>) -> Option<String> {
        let answer = self.external.answer(event, self.latest)?;
        answer.text.clone().map(bounded)
    }
}

/// Stream and plugin observers of one capture or replay, shared by its worker,
/// the views and their queries.
#[derive(Clone, Default)]
pub(crate) struct Externals {
    stream: Arc<Mutex<Stream>>,
    /// Filled from the front and never removed, so that a view can borrow an
    /// observer without a lock.
    plugins: Arc<[OnceLock<External>; MAX_PLUGINS]>,
    revision: Arc<AtomicU64>,
}

impl std::fmt::Debug for Externals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Externals").finish_non_exhaustive()
    }
}

impl Externals {
    /// Worker side: the next frames of the stream.
    pub(crate) fn push(&self, events: &[Observed<CanFrame>]) {
        lock(&self.stream).push(events);
    }

    /// Worker side: the next frame does not continue the last one.
    pub(crate) fn interrupt(&self) {
        lock(&self.stream).interrupt();
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &External> {
        self.plugins.iter().map_while(OnceLock::get)
    }

    /// Changes whenever an answer does.
    pub(crate) fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn changed(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    /// Index of the observer of a plugin. Only the GUI thread adds one.
    fn register(&self, plugin: Info<'_>) -> Option<usize> {
        let id = format!("{ID_PREFIX}{}", plugin.id);
        if let Some(index) = self.iter().position(|external| external.id == id) {
            return Some(index);
        }
        let index = self.iter().count();
        self.plugins.get(index)?.get_or_init(|| External {
            id,
            title: plugin.title.to_owned(),
            description: plugin.description.to_owned(),
            answers: Mutex::default(),
        });
        self.changed();
        Some(index)
    }
}

/// Where one active plugin is in the stream.
#[derive(Default)]
pub(crate) struct Feeder {
    target: Option<(Externals, usize)>,
    next: u64,
    /// The plugin missed frames since its last answer.
    missed: bool,
    failures: u8,
    batch: Option<Batch>,
}

impl Feeder {
    fn answers(&self) -> Option<MutexGuard<'_, Answers>> {
        let (log, index) = self.target.as_ref()?;
        Some(lock(&log.plugins[*index].get()?.answers))
    }

    /// Whether the plugin is working on a batch.
    pub(crate) fn waiting(&self) -> bool {
        self.batch.is_some()
    }

    /// Follows `log`, from its oldest frame if it is another capture or replay.
    fn follow(&mut self, log: &Externals, plugin: Info<'_>) {
        let same = self
            .target
            .as_ref()
            .is_some_and(|(current, _)| Arc::ptr_eq(&current.stream, &log.stream));
        // A batch in flight still belongs to the previous log.
        if same || self.batch.is_some() {
            return;
        }
        self.leave();
        let Some(index) = log.register(plugin) else {
            return;
        };
        let first = lock(&log.stream).first;
        self.target = Some((log.clone(), index));
        self.next = first;
        self.missed = true;
        self.failures = 0;
        if let Some(mut answers) = self.answers() {
            answers.active = true;
            answers.problem = None;
        }
    }

    fn leave(&mut self) {
        if let Some(mut answers) = self.answers() {
            answers.active = false;
        }
    }

    /// The next request to the plugin, if there are new frames for it.
    pub(crate) fn request(&mut self, log: &Externals, plugin: Info<'_>) -> Option<Operation> {
        self.follow(log, plugin);
        if self.batch.is_some() || self.failures >= MAX_FAILURES {
            return None;
        }
        let (log, _) = self.target.as_ref()?;
        let batch = lock(&log.stream).read(self.next, MAX_OBSERVED_FRAMES)?;
        let operation = Operation::Observe {
            restart: batch.restart || self.missed,
            frames: batch.frames.clone(),
        };
        self.batch = Some(batch);
        Some(operation)
    }

    /// The request was not accepted; the same frames are asked for again.
    pub(crate) fn cancel(&mut self) {
        self.batch = None;
    }

    /// Stores the answers to the last request.
    pub(crate) fn finish(&mut self, result: Result<Vec<Option<Observation>>, String>) {
        let Some(batch) = self.batch.take() else {
            return;
        };
        self.next = batch.next;
        let result = result.and_then(|found| {
            if found.len() == batch.frames.len() {
                Ok(found)
            } else {
                Err("Incomplete answer".to_owned())
            }
        });
        self.missed = result.is_err();
        self.failures = if self.missed { self.failures + 1 } else { 0 };
        let stopped = self.failures >= MAX_FAILURES;
        let Some(mut answers) = self.answers() else {
            return;
        };
        answers.skipped += batch.skipped;
        if batch.skipped > 0 || result.is_err() {
            // Nothing says that these messages still mean the same.
            answers.latest.clear();
        }
        let mut changed = false;
        match result {
            Ok(found) => {
                for (event, answer) in batch.frames.iter().zip(found) {
                    changed |= answers.insert(event, answer);
                }
            }
            Err(error) => {
                answers.skipped += batch.frames.len() as u64;
                if stopped {
                    answers.problem = Some(error);
                }
            }
        }
        drop(answers);
        if changed {
            if let Some((log, _)) = &self.target {
                log.changed();
            }
        }
    }
}

impl Drop for Feeder {
    fn drop(&mut self) {
        self.leave();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{trace_observers::look, trace_style::RowKind, xcp_names::tests::frame};
    use canexus_core::observer::{Role, Status};

    pub(crate) const PLUGIN: Info<'static> = Info {
        id: "com.example.demo",
        title: "Demo",
        description: "Frames of the demo.",
    };

    pub(crate) fn answer(name: &str, status: Status) -> Option<Observation> {
        Some(Observation {
            name: name.to_owned(),
            role: Role::Response,
            status,
            symbol: None,
            text: Some(format!("{name} text")),
        })
    }

    fn frames(sequences: std::ops::Range<u64>) -> Vec<Observed<CanFrame>> {
        sequences.map(|at| frame(0x123, &[0], at)).collect()
    }

    /// Lets the plugin answer every outstanding frame by `answer`.
    pub(crate) fn run(
        feeder: &mut Feeder,
        log: &Externals,
        mut answer: impl FnMut(&Observed<CanFrame>) -> Option<Observation>,
    ) -> Vec<(bool, usize)> {
        let mut requests = Vec::new();
        while let Some(Operation::Observe { restart, frames }) = feeder.request(log, PLUGIN) {
            assert!(feeder.request(log, PLUGIN).is_none(), "one at a time");
            requests.push((restart, frames.len()));
            feeder.finish(Ok(frames.iter().map(&mut answer).collect()));
        }
        requests
    }

    #[test]
    fn a_plugin_reads_every_frame_once_and_learns_of_interruptions() {
        let log = Externals::default();
        let mut feeder = Feeder::default();
        assert!(feeder.request(&log, PLUGIN).is_none());
        log.push(&frames(0..3));
        assert_eq!(run(&mut feeder, &log, |_| None), [(true, 3)]);
        log.push(&frames(3..5));
        log.push(&frames(5..6));
        assert_eq!(run(&mut feeder, &log, |_| None), [(false, 3)]);
        log.push(&frames(6..7));
        log.interrupt();
        log.interrupt();
        log.push(&frames(9..11));
        assert_eq!(
            run(&mut feeder, &log, |_| None),
            [(false, 1), (true, 2)],
            "a request never spans a gap"
        );
        log.interrupt();
        assert!(run(&mut feeder, &log, |_| None).is_empty());
        log.push(&frames(20..21));
        assert_eq!(run(&mut feeder, &log, |_| None), [(true, 1)]);
        let external = log.iter().next().unwrap();
        assert_eq!(external.note(), None);

        // Another capture starts from its oldest frame.
        let next = Externals::default();
        next.push(&frames(0..MAX_OBSERVED_FRAMES as u64 + 1));
        assert_eq!(
            run(&mut feeder, &next, |_| None),
            [(true, MAX_OBSERVED_FRAMES), (false, 1)]
        );
        assert!(external.note().unwrap().contains("not active"));
    }

    #[test]
    fn a_slow_plugin_misses_frames_and_the_user_sees_how_many() {
        let log = Externals::default();
        let mut feeder = Feeder::default();
        log.push(&frames(0..1));
        run(&mut feeder, &log, |_| None);
        let end = MAX_STREAM as u64 + 101;
        for start in (1..end).step_by(500) {
            log.push(&frames(start..end.min(start + 500)));
        }
        {
            let stream = lock(&log.stream);
            assert_eq!(stream.frames.len(), MAX_STREAM);
            assert_eq!((stream.first, stream.end()), (101, end));
        }
        let requests = run(&mut feeder, &log, |_| None);
        assert!(requests[0].0 && requests[1..].iter().all(|(restart, _)| !restart));
        assert_eq!(
            requests.iter().map(|(_, count)| count).sum::<usize>(),
            MAX_STREAM
        );
        let note = log.iter().next().unwrap().note().unwrap();
        assert!(note.starts_with("100 frames were not checked"), "{note}");
        // One batch larger than the stream keeps its newest frames.
        log.push(&frames(end..end * 3));
        assert_eq!(lock(&log.stream).end(), end * 3);
        assert_eq!(lock(&log.stream).frames.len(), MAX_STREAM);
    }

    #[test]
    fn repeated_errors_stop_the_plugin_and_keep_what_it_said() {
        let log = Externals::default();
        let mut feeder = Feeder::default();
        log.push(&frames(0..1));
        run(&mut feeder, &log, |_| answer("Known", Status::Good));
        for at in 1..=u64::from(MAX_FAILURES) {
            log.push(&frames(at..at + 1));
            assert!(feeder.request(&log, PLUGIN).is_some());
            feeder.finish(if at == 1 {
                Ok(Vec::new())
            } else {
                Err("Boom".into())
            });
        }
        log.push(&frames(9..10));
        assert!(feeder.request(&log, PLUGIN).is_none());
        let external = log.iter().next().unwrap();
        let note = external.note().unwrap();
        assert!(note.contains("Boom") && note.contains("3 frames"), "{note}");
        assert!(external.answer(&frame(0x123, &[0], 0), false).is_some());
        assert!(external.answer(&frame(0x123, &[0], 9), true).is_none());

        // Activated again, it starts over and sees the stream as new.
        let mut feeder = Feeder::default();
        assert_eq!(run(&mut feeder, &log, |_| None), [(true, 5)]);
        assert_eq!(log.iter().count(), 1);
        assert!(external.answer(&frame(0x123, &[0], 0), false).is_none());
    }

    #[test]
    fn only_a_view_of_the_latest_frames_keeps_the_previous_answer() {
        let log = Externals::default();
        let mut feeder = Feeder::default();
        log.push(&frames(0..1));
        run(&mut feeder, &log, |_| answer("Cyclic", Status::Good));
        let external = log.iter().next().unwrap();
        let known = |event: &Observed<CanFrame>, latest| external.answer(event, latest).is_some();
        let next = frame(0x123, &[0], 1);
        assert!(!known(&next, false));
        assert!(known(&next, true));
        assert!(!known(&frame(0x124, &[0], 1), true));
        log.push(&[next]);
        run(&mut feeder, &log, |_| None);
        assert!(!known(&next, true), "the plugin does not know this one");
    }

    #[test]
    fn answers_are_bounded_by_number_and_size() {
        let mut answers = Answers::default();
        let long = |status| {
            Some(Observation {
                text: Some("x".repeat(1 << 20)),
                ..answer("N", status).unwrap()
            })
        };
        for at in 0..20 {
            assert!(answers.insert(&frame(1, &[0], at), long(Status::Good)));
        }
        assert!(answers.bytes <= MAX_ANSWER_BYTES);
        assert_eq!(answers.frames.len(), 15);
        // The same answer again changes nothing, another one replaces it.
        assert!(!answers.insert(&frame(1, &[0], 19), long(Status::Good)));
        assert!(answers.insert(&frame(1, &[0], 19), long(Status::Bad)));
        let total: usize = answers.frames.values().map(|(_, one)| size(one)).sum();
        assert_eq!(answers.bytes, total);
        for at in 0..20 {
            answers.insert(&frame(1, &[0], at), None);
        }
        assert_eq!((answers.frames.len(), answers.bytes), (0, 0));
    }

    #[test]
    fn a_plugin_is_an_observer_like_the_built_in_ones() {
        use crate::{
            j1939_transport::TransferLog, trace_format::ViewContext, trace_observers::Settings,
        };
        let transfers = TransferLog::default();
        // UDS recognizes this frame too; the activated plugin goes first.
        let event = frame(0x7e8, &[2, 0x7e, 0], 1);
        let other = frame(0x7e8, &[2, 0x7e, 0], 2);
        transfers.external.push(&[event, other]);
        run(&mut Feeder::default(), &transfers.external, |event| {
            (event.id.sequence == 1)
                .then(|| answer("Plugin answer", Status::Bad))
                .flatten()
        });
        let show = |settings: &Settings, event| {
            let view = ViewContext {
                transfers: Some(&transfers),
                observers: settings,
                ..ViewContext::default()
            };
            (
                view.frame_name(event).unwrap().to_string(),
                look(&view, event).kind,
                look(&view, event).source.map(str::to_owned),
                crate::trace_observers::detail(&view, event),
            )
        };
        let uds = || {
            (
                "UDS TesterPresent response".to_owned(),
                RowKind::Observed(Role::Response, Status::Good),
                Some("UDS and ISO-TP".to_owned()),
                None,
            )
        };
        let mut settings = Settings::default();
        assert_eq!(
            show(&settings, &event),
            (
                "Plugin answer".to_owned(),
                RowKind::Observed(Role::Response, Status::Bad),
                Some("Demo".to_owned()),
                Some("Plugin answer text".to_owned()),
            )
        );
        assert_eq!(show(&settings, &other), uds());
        settings.set_enabled_in("plugin:com.example.demo", false, &transfers);
        assert_eq!(settings.disabled(&transfers), 1);
        assert_eq!(show(&settings, &event), uds());
    }
}
