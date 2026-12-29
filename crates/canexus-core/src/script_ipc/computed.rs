//! Computed signals of the project for scripts that read them (REQ-SCR-017).
//!
//! They come from the signal store of the measurement host, which computes
//! what a script asks for also without a display. As for measured values, a
//! script does not start a measurement of ECU variables.

use super::values::{Selector, MAX_WATCHED};
use super::{signals::Signals, ScriptStatus};
use crate::app_service::ClientHandle;
use crate::measurement::runtime::computed::{ComputedSet, ComputedSignal};
use crate::measurement::runtime::watch::{ValueWatch, WatchedValue};
use crate::measurement::runtime::{SeriesMeta, SignalFeed};
use crate::measurement::MeasurementObjectKey;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// Values kept for a script that has not read them yet.
const CAPACITY: usize = 65_536;

/// A signal a script asked for and which of its selectors mean it.
#[derive(Debug)]
pub(super) struct Asked {
    pub(super) name: String,
    pub(super) unit: String,
    pub(super) positions: Vec<usize>,
}

/// What one script reads.
pub(super) struct Reader {
    /// Signals with a handler.
    heard: ValueWatch,
    /// Signals the script asks for the newest value of.
    polled: ValueWatch,
    names: Vec<String>,
    polled_for: Arc<ComputedSet>,
    /// What `asked` was made for.
    selectors: Vec<Selector>,
    set: Arc<ComputedSet>,
    pub(super) asked: HashMap<MeasurementObjectKey, Asked>,
    pub(super) waiting: VecDeque<WatchedValue>,
    pub(super) read: u64,
    pub(super) lost: u64,
}

/// The computed signal a name means, if any.
fn named<'a>(set: &'a ComputedSet, name: &str) -> Result<Option<&'a ComputedSignal>, &'static str> {
    let mut named = set.signals().filter(|signal| signal.name == name);
    let found = named.next();
    match named.next() {
        Some(_) => Err("ambiguous_value"),
        None => Ok(found),
    }
}

impl Reader {
    pub(super) fn new(feed: &SignalFeed) -> Option<Self> {
        Some(Self {
            heard: feed.watch()?,
            polled: feed.hold()?,
            names: Vec::new(),
            polled_for: Arc::default(),
            selectors: Vec::new(),
            set: Arc::default(),
            asked: HashMap::new(),
            waiting: VecDeque::new(),
            read: 0,
            lost: 0,
        })
    }

    /// Listens to exactly the computed signals the selectors mean.
    fn listen(
        &mut self,
        selectors: &[Selector],
        set: Arc<ComputedSet>,
    ) -> Result<(), &'static str> {
        if self.selectors == selectors && Arc::ptr_eq(&self.set, &set) {
            return Ok(());
        }
        let mut asked: HashMap<_, Asked> = HashMap::new();
        let mut signals = Vec::new();
        for (position, selector) in selectors.iter().enumerate() {
            let Some(signal) = selector.computed_in(&set)? else {
                continue;
            };
            let entry = asked.entry(signal.meta.key.clone()).or_insert_with(|| {
                signals.push(signal.meta.clone());
                Asked {
                    name: signal.name.clone(),
                    unit: signal.meta.unit.clone(),
                    positions: Vec::new(),
                }
            });
            entry.positions.push(position);
        }
        self.heard.set_signals(signals);
        self.asked = asked;
        self.selectors = selectors.to_vec();
        self.set = set;
        Ok(())
    }

    /// Takes the values decoded so far, sorted by their time.
    fn collect(&mut self) {
        let mut taken = Vec::new();
        self.lost += self.heard.take(&mut taken);
        taken.sort_by(|a, b| a.t.total_cmp(&b.t));
        self.waiting.extend(taken);
        while self.waiting.len() > CAPACITY {
            self.waiting.pop_front();
            self.lost += 1;
        }
    }

    fn discard(&mut self) {
        self.heard.take(&mut Vec::new());
    }

    /// A new event loop gets only values from now on.
    pub(super) fn restart(&mut self) {
        self.discard();
        self.waiting.clear();
        self.lost = 0;
    }

    /// Keeps a signal computed whose newest value is asked for.
    fn poll(
        &mut self,
        signal: &ComputedSignal,
        set: &Arc<ComputedSet>,
    ) -> Result<(), &'static str> {
        let known = self.names.contains(&signal.name);
        if known && Arc::ptr_eq(&self.polled_for, set) {
            return Ok(());
        }
        if !known {
            if self.names.len() >= MAX_WATCHED {
                return Err("too_many_values");
            }
            self.names.push(signal.name.clone());
        }
        let signals = set.signals();
        let signals = signals.filter(|signal| self.names.contains(&signal.name));
        let signals: Vec<SeriesMeta> = signals.map(|signal| signal.meta.clone()).collect();
        self.polled.set_signals(signals);
        self.polled_for = Arc::clone(set);
        Ok(())
    }

    pub(super) fn backlog(&self) -> u64 {
        (self.waiting.len() + self.heard.waiting()) as u64
    }
}

impl Selector {
    /// The computed signal it means: one without ECU and file.
    pub(super) fn computed_in<'a>(
        &self,
        set: &'a ComputedSet,
    ) -> Result<Option<&'a ComputedSignal>, &'static str> {
        if self.ecu.is_some() || self.file.is_some() {
            return Ok(None);
        }
        named(set, &self.name)
    }
}

impl Signals {
    /// The computed signals of the project; `None` without a signal store.
    pub(super) fn computed(&self) -> Option<Arc<ComputedSet>> {
        self.feed().map(|feed| feed.computed())
    }

    /// Newest value of a computed signal. It is computed only while it is
    /// shown or a script asks for it by its name.
    pub(super) fn newest(&self, signal: &ComputedSignal) -> Option<WatchedValue> {
        self.feed()?.newest(&signal.meta.key)
    }

    /// Computes the signal from now on, for [`Self::newest`].
    pub(super) fn poll(
        &self,
        client: ClientHandle,
        signal: &ComputedSignal,
        set: &Arc<ComputedSet>,
    ) -> Result<(), &'static str> {
        self.with_reader(client, |reader| reader.poll(signal, set))
            .unwrap_or(Ok(()))
    }

    /// The values the script has not read, after those of now were added.
    pub(super) fn read<R>(
        &self,
        client: ClientHandle,
        selectors: &[Selector],
        read: impl FnOnce(&mut Reader) -> R,
    ) -> Result<Option<R>, &'static str> {
        let Some(set) = self.computed() else {
            return Ok(None);
        };
        let wanted = selectors.iter().map(|selector| selector.computed_in(&set));
        let wanted = wanted.collect::<Result<Vec<_>, _>>()?;
        if wanted.iter().all(Option::is_none) && !self.has_reader(client) {
            return Ok(None);
        }
        self.with_reader(client, |reader| {
            reader.collect();
            reader.listen(selectors, set)?;
            Ok(read(reader))
        })
        .transpose()
    }
}

impl ScriptStatus {
    /// Whether a script listens to computed signals.
    #[must_use]
    pub fn reads_computed(&self) -> bool {
        self.signals
            .each_reader(|reader| !reader.asked.is_empty())
            .contains(&true)
    }

    /// Keeps the values decoded so far for the scripts. A replay calls it
    /// before its signal store starts again.
    pub fn collect_computed(&self) {
        self.signals.each_reader(Reader::collect);
    }

    /// Drops the values decoded since the last collection, which belong to
    /// frames that were not played.
    pub fn discard_computed(&self) {
        self.signals.each_reader(Reader::discard);
    }
}
