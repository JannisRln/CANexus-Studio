//! Computed signals: series calculated from other series (REQ-SIG-013).
//!
//! A selected computed signal selects its inputs as well, without showing
//! them. The decode thread computes it after each batch of decoded samples,
//! so no view and no capture worker ever waits for a formula. A new value
//! appears whenever an input has one, at its time and with the last value of
//! the other inputs. Samples of one time count together.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use super::{
    Bus, Freshness, MeasurementObservation, MeasurementReading, MeasurementScalar,
    MeasurementSessionId, PushOutcome, Sample, SampleProvenance, SeriesMeta, SignalKey, StoreState,
    MAX_SERIES, NO_LABEL,
};
use crate::measurement::{formula::Formula, ComputedSignalKey};

/// Most computed signals of one decoder context.
pub const MAX_COMPUTED: usize = 256;
/// Most measured signals one computed signal can need, also through others.
pub const MAX_SOURCES: usize = 64;
/// XCP values of a running measurement reach the store after the frames that
/// carried them. A formula with inputs of both kinds waits this long for them.
const LIVE_HOLD_S: f64 = 0.1;

/// One computed signal with its inputs.
#[derive(Clone, Debug)]
pub struct ComputedSignal {
    /// Unit of the result; the identity is a [`ComputedSignalKey`].
    pub meta: SeriesMeta,
    /// Name shown to the user.
    pub name: String,
    /// What is computed; `None` for a signal a script sets.
    pub formula: Option<Formula>,
    /// The signal of every input of the formula, in its order.
    pub inputs: Vec<SeriesMeta>,
}

#[derive(Debug)]
struct Entry {
    signal: ComputedSignal,
    /// The measured signals it needs, also through other computed ones.
    sources: Vec<SignalKey>,
    /// Its inputs reach the store on different ways: from frames, from XCP
    /// or from scripts.
    mixed: bool,
    /// It needs a value that a script sets.
    script: bool,
}

/// Computed signals in an order in which each comes after its inputs.
#[derive(Debug, Default)]
pub struct ComputedSet {
    entries: Vec<Entry>,
    index: HashMap<SignalKey, usize>,
}

impl ComputedSet {
    /// Orders the signals. The second part are those left out because they
    /// need themselves, a missing computed signal or no input at all, or
    /// because of a limit.
    #[must_use]
    pub fn new(signals: Vec<ComputedSignal>) -> (Self, Vec<ComputedSignalKey>) {
        let mut set = Self::default();
        let mut open = signals;
        loop {
            let mut later = Vec::new();
            let before = set.entries.len();
            for signal in open {
                // A script sets the signal itself, so that is what is needed.
                let by_script = signal.formula.is_none();
                let wanted = signal.formula.as_ref().map_or(0, |f| f.inputs().len());
                let ready = signal.meta.key.as_computed().is_some()
                    && signal.meta.fits_budget()
                    && !set.index.contains_key(&signal.meta.key)
                    && set.entries.len() < MAX_COMPUTED
                    && by_script == signal.inputs.is_empty()
                    && signal.inputs.len() == wanted
                    && signal.inputs.iter().all(|input| {
                        input.fits_budget()
                            && (input.key.as_computed().is_none()
                                || set.index.contains_key(&input.key))
                    });
                let mut sources: Vec<SignalKey> = Vec::new();
                if by_script {
                    sources.push(signal.meta.key.clone());
                }
                for input in signal.inputs.iter().filter(|_| ready) {
                    let own = std::slice::from_ref(&input.key);
                    let needed = match input.key.as_computed() {
                        Some(_) => set.sources(&input.key),
                        None => own,
                    };
                    for key in needed {
                        if !sources.contains(key) {
                            sources.push(key.clone());
                        }
                    }
                }
                if !ready || sources.len() > MAX_SOURCES {
                    later.push(signal);
                    continue;
                }
                let xcp = sources.iter().filter(|key| key.as_xcp().is_some()).count();
                let scripts = sources
                    .iter()
                    .filter(|key| key.as_computed().is_some())
                    .count();
                let other = sources.len() - scripts;
                set.index.insert(signal.meta.key.clone(), set.entries.len());
                set.entries.push(Entry {
                    signal,
                    mixed: scripts > 1 || (scripts > 0 && other > 0) || (xcp > 0 && xcp < other),
                    script: scripts > 0,
                    sources,
                });
            }
            if set.entries.len() == before || later.is_empty() {
                let left = later
                    .into_iter()
                    .filter_map(|signal| match signal.meta.key {
                        SignalKey::Computed(key) => Some(key),
                        _ => None,
                    });
                return (set, left.collect());
            }
            open = later;
        }
    }

    /// The signals, each after its inputs.
    pub fn signals(&self) -> impl Iterator<Item = &ComputedSignal> {
        self.entries.iter().map(|entry| &entry.signal)
    }

    /// The measured signals a computed one needs.
    #[must_use]
    pub fn sources(&self, key: &SignalKey) -> &[SignalKey] {
        self.index
            .get(key)
            .and_then(|index| self.entries.get(*index))
            .map_or(&[], |entry| &entry.sources)
    }

    pub(super) fn get(&self, key: &SignalKey) -> Option<&ComputedSignal> {
        let index = *self.index.get(key)?;
        self.entries.get(index).map(|entry| &entry.signal)
    }
}

/// What a computed series has taken from one input series.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Held {
    /// Identity of the input series.
    serial: u64,
    /// Samples taken from it, counted from its first one.
    taken: u64,
    /// Last sample that was not a gap marker.
    latest: Option<Sample>,
}

impl StoreState {
    /// Replaces the computed signals. Their values are computed again as far
    /// as the inputs are still kept.
    pub fn set_computed(&mut self, set: Arc<ComputedSet>) {
        if Arc::ptr_eq(&self.computed, &set) {
            return;
        }
        let kept = |state: &Self, key: &SignalKey| {
            // Nobody can compute the values of a script again.
            state.is_script(key) && set.get(key).is_some_and(|signal| signal.formula.is_none())
        };
        let mut series = std::mem::take(&mut self.series);
        series.retain(|series| {
            let key = &series.meta.key;
            key.as_computed().is_none() || kept(self, key)
        });
        for series in &mut series {
            if let Some(signal) = set.get(&series.meta.key) {
                series.meta.unit.clone_from(&signal.meta.unit);
            }
        }
        self.series = series;
        self.computed = set;
        self.computed_revision += 1;
        for meta in &mut self.selection {
            if let Some(signal) = self.computed.get(&meta.key) {
                meta.unit.clone_from(&signal.meta.unit);
            }
        }
        if self.selection[..self.visible]
            .iter()
            .any(|meta| meta.key.as_computed().is_some())
        {
            // A paused replay has to deliver the new inputs.
            self.added += 1;
        }
        self.revision += 1;
        self.settle_inputs();
    }

    /// The computed signals of the project.
    #[must_use]
    pub fn computed(&self) -> &Arc<ComputedSet> {
        &self.computed
    }

    /// Selects the watched signals and the inputs of the selected computed
    /// signals behind the visible selection and drops the series that nothing needs any more.
    pub(super) fn settle_inputs(&mut self) {
        self.selection.truncate(self.visible);
        let mut known: HashSet<SignalKey> =
            self.selection.iter().map(|meta| meta.key.clone()).collect();
        self.add_hidden(&mut known, self.watched());
        let mut at = 0;
        while let Some(meta) = self.selection.get(at) {
            at += 1;
            let Some(signal) = self.computed.get(&meta.key) else {
                continue;
            };
            let inputs = signal.inputs.clone();
            self.add_hidden(&mut known, inputs);
        }
        self.series
            .retain(|series| known.contains(&series.meta.key));
        self.computed_open = true;
    }

    fn add_hidden(&mut self, known: &mut HashSet<SignalKey>, signals: Vec<SeriesMeta>) {
        for mut meta in signals {
            if self.selection.len() >= self.visible + MAX_SERIES || !known.insert(meta.key.clone())
            {
                continue;
            }
            // No visible signal loses its color to a hidden one.
            meta.color = MAX_SERIES + self.selection.len() - self.visible;
            self.recolor(&meta.key, meta.color);
            self.selection.push(meta);
        }
    }

    /// Whether every input can currently have values.
    pub(super) fn computed_available(&self, key: &SignalKey) -> bool {
        let sources = self.computed.sources(key);
        !sources.is_empty() && sources.iter().all(|source| self.object_available(source))
    }

    /// The worst state of the signals it needs.
    pub(super) fn computed_freshness(&self, key: &SignalKey, bus: Bus) -> Freshness {
        let rank = |freshness| match freshness {
            Freshness::Fresh => 0,
            Freshness::Stale => 1,
            Freshness::NoData => 2,
            Freshness::Unavailable => 3,
        };
        self.computed
            .sources(key)
            .iter()
            .map(|source| match self.input_series(source, bus) {
                Some(index) => self.freshness(&self.series[index]),
                None if self.object_available(source) => Freshness::NoData,
                None => Freshness::Unavailable,
            })
            .max_by_key(|freshness| rank(*freshness))
            .unwrap_or(Freshness::Unavailable)
    }

    /// The series of an input for a result on `bus`: the one of the same bus,
    /// or the only one. Several others cannot be told apart.
    fn input_series(&self, key: &SignalKey, bus: Bus) -> Option<usize> {
        let mut found = self
            .series
            .iter()
            .enumerate()
            .filter(|(_, series)| &series.meta.key == key);
        let (first, series) = found.next()?;
        if series.bus == bus {
            return Some(first);
        }
        let mut others = found.peekable();
        if others.peek().is_none() {
            return Some(first);
        }
        others
            .find(|(_, series)| series.bus == bus)
            .map(|(index, _)| index)
    }

    /// Whether a selected formula waits for values that may still arrive, or
    /// was not computed from the kept ones yet.
    pub(super) fn computed_waits(&self) -> bool {
        self.computed_open
            || self.computed.entries.iter().any(|entry| {
                entry.mixed
                    && self
                        .selection
                        .iter()
                        .any(|meta| meta.key == entry.signal.meta.key)
            })
    }

    /// Computes everything that the decoded samples allow. `idle`: no more
    /// input is on the way.
    pub(super) fn compute(&mut self, idle: bool) {
        self.computed_open = false;
        if self.computed.entries.is_empty() {
            return;
        }
        let live = matches!(self.session, Some(MeasurementSessionId::Live(_)));
        let hold = match self.newest_frame_t {
            _ if idle => f64::INFINITY,
            None => f64::NEG_INFINITY,
            Some(t) => t - LIVE_HOLD_S,
        };
        // XCP values of a recording are queued before its frames; scripts
        // answer later there too.
        let recorded = self.newest_frame_t.unwrap_or(f64::NEG_INFINITY);
        let set = Arc::clone(&self.computed);
        for entry in &set.entries {
            let key = &entry.signal.meta.key;
            let Some(selection) = self.selection.iter().position(|meta| &meta.key == key) else {
                continue;
            };
            let Some(first) = entry.signal.inputs.first().map(|input| &input.key) else {
                continue;
            };
            let buses: Vec<Bus> = self
                .series
                .iter()
                .filter(|series| &series.meta.key == first)
                .map(|series| series.bus)
                .collect();
            let horizon = match entry.mixed {
                false => f64::INFINITY,
                true if live || entry.script => hold,
                true => recorded,
            };
            for bus in buses {
                self.compute_on(&entry.signal, selection, bus, horizon);
            }
        }
    }

    /// Until when an input has values: a recording shows where its XCP
    /// measurement stopped, and one that stopped live ends with its last value.
    pub(super) fn input_end(&self, key: &SignalKey, series: usize) -> f64 {
        if !self.object_available(key) {
            let last = self.series[series].latest();
            return last.map_or(f64::NEG_INFINITY, |sample| sample.t);
        }
        let xcp = self.xcp.as_ref().filter(|_| key.as_xcp().is_some());
        let origin = self.origin.map_or(0, |(_, ns)| ns);
        xcp.and_then(|xcp| xcp.ended_ns())
            .map_or(f64::INFINITY, |ns| ns.saturating_sub(origin) as f64 / 1e9)
    }

    fn compute_on(&mut self, signal: &ComputedSignal, selection: usize, bus: Bus, horizon: f64) {
        let Some(formula) = &signal.formula else {
            return;
        };
        let inputs: Option<Vec<usize>> = signal
            .inputs
            .iter()
            .map(|input| self.input_series(&input.key, bus))
            .collect();
        let Some(inputs) = inputs else {
            return;
        };
        let Some(own) = self.series_index_from_selection(selection, bus) else {
            return;
        };
        let mut held = std::mem::take(&mut self.series[own].held);
        held.resize(inputs.len(), Held::default());
        for (held, &index) in held.iter_mut().zip(&inputs) {
            if held.serial != self.series[index].serial {
                *held = Held {
                    serial: self.series[index].serial,
                    ..Held::default()
                };
            }
        }
        let limits: Vec<f64> = signal
            .inputs
            .iter()
            .map(|input| self.update_deadline(&input.key))
            .collect();
        let ends: Vec<f64> = signal
            .inputs
            .iter()
            .zip(&inputs)
            .map(|(input, &index)| self.input_end(&input.key, index))
            .collect();
        let mut last = self.series[own].latest().map(|sample| sample.t);
        let mut results = Vec::new();
        let mut values = vec![0.0; inputs.len()];
        loop {
            let next = held
                .iter()
                .zip(&inputs)
                .filter_map(|(held, &index)| held.next(&self.series[index]))
                .map(|sample| sample.t)
                .min_by(f64::total_cmp);
            let Some(t) = next.filter(|t| *t <= horizon) else {
                break;
            };
            let mut gap = None;
            let mut newest = None;
            for (held, &index) in held.iter_mut().zip(&inputs) {
                while let Some(sample) = held.next(&self.series[index]).filter(|s| s.t <= t) {
                    held.taken += 1 + held.skipped(&self.series[index]);
                    if sample.observation.reading == MeasurementReading::Gap {
                        gap = Some(sample);
                    } else {
                        held.latest = Some(sample);
                        newest = Some(sample);
                    }
                }
            }
            // It arrived after a value for a later time.
            if last.is_some_and(|last| t < last) {
                continue;
            }
            if let Some(gap) = gap {
                results.push(result(
                    &gap,
                    MeasurementReading::Gap,
                    gap.observation.uncertainty_ns,
                ));
                last = Some(t);
            }
            let (Some(newest), true) = (newest, held.iter().all(|held| held.latest.is_some()))
            else {
                continue;
            };
            let mut reading = None;
            let mut uncertainty = Some(0);
            let limits = limits.iter().zip(&ends);
            for ((held, (limit, end)), value) in held.iter().zip(limits).zip(&mut values) {
                let Some(sample) = held.latest else { continue };
                uncertainty = uncertainty
                    .zip(sample.observation.uncertainty_ns)
                    .map(|(a, b)| a.max(b));
                match sample.observation.reading {
                    _ if t > *end => reading = Some(MeasurementReading::Unavailable),
                    _ if t - sample.t > *limit => {
                        reading.get_or_insert(MeasurementReading::Stale);
                    }
                    MeasurementReading::Valid { physical, .. } => *value = physical.as_f64(),
                    MeasurementReading::Stale => {
                        reading.get_or_insert(MeasurementReading::Stale);
                    }
                    MeasurementReading::Unavailable => {
                        reading = Some(MeasurementReading::Unavailable);
                    }
                    _ => {
                        reading.get_or_insert(MeasurementReading::Invalid);
                    }
                }
            }
            let reading = reading.unwrap_or_else(|| {
                let value = formula.compute(&values);
                if value.is_finite() {
                    MeasurementReading::Valid {
                        raw: None,
                        physical: MeasurementScalar::Float(value),
                    }
                } else {
                    MeasurementReading::Invalid
                }
            });
            results.push(result(&newest, reading, uncertainty));
            last = Some(t);
        }
        let series = &mut self.series[own];
        series.held = held;
        for sample in results {
            match series.push(sample) {
                PushOutcome::Stored => {}
                PushOutcome::Evicted => self.counters.evicted_samples += 1,
                PushOutcome::OutOfOrder => self.counters.out_of_order += 1,
            }
        }
    }
}

impl Held {
    /// First sample of the input that was not taken yet.
    fn next(&self, input: &super::Series) -> Option<Sample> {
        let at = self.taken.saturating_sub(input.evicted());
        input.samples().get(usize::try_from(at).ok()?).copied()
    }

    /// Samples that left the history before they were taken.
    fn skipped(&self, input: &super::Series) -> u64 {
        input.evicted().saturating_sub(self.taken)
    }
}

/// A result at the time and with the origin of the sample that caused it.
fn result(cause: &Sample, reading: MeasurementReading, uncertainty_ns: Option<u64>) -> Sample {
    let (source, channel, event_id) = match cause.observation.provenance {
        SampleProvenance::CanFrame {
            event_id, channel, ..
        }
        | SampleProvenance::J1939Transfer {
            event_id, channel, ..
        }
        | SampleProvenance::XcpDaq {
            event_id, channel, ..
        }
        | SampleProvenance::XcpPoll {
            event_id, channel, ..
        } => (event_id.source, channel, Some(event_id)),
        SampleProvenance::Uds {
            source, channel, ..
        }
        | SampleProvenance::External {
            source, channel, ..
        } => (source, channel, None),
        SampleProvenance::Computed {
            source,
            channel,
            event_id,
        } => (source, channel, event_id),
    };
    Sample {
        observation: MeasurementObservation {
            timestamp: cause.observation.timestamp,
            uncertainty_ns,
            provenance: SampleProvenance::Computed {
                source,
                channel,
                event_id,
            },
            reading,
        },
        t: cause.t,
        label: NO_LABEL,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::{
        catalog::{import_text, ChannelScope, DbcLibrary},
        test_support::{observed, SRC},
        Decoder,
    };
    use super::*;
    use crate::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::{ChannelId, Observed, RawEventId},
        measurement::{
            xcp::{XcpAcquisition, XcpBatch, XcpSignalBinding, XcpSignalDescriptor},
            ReplaySessionId,
        },
    };

    const DBC: &str = "BO_ 1 Engine: 8 ECU\n \
        SG_ Speed : 0|8@1+ (1,0) [0|255] \"rpm\" ECU\n \
        SG_ Torque : 8|8@1+ (2,0) [0|510] \"Nm\" ECU\n\n\
        BO_ 2 Wheel: 8 ECU\n SG_ Slip : 0|8@1+ (1,0) [0|255] \"%\" ECU\n\n\
        BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 10000;\n\
        BA_ \"GenMsgCycleTime\" BO_ 2 100;\n";

    struct Rig {
        state: StoreState,
        decoder: Decoder,
        signals: HashMap<String, SeriesMeta>,
    }

    impl Rig {
        fn new(capacity: usize) -> Self {
            let mut library = DbcLibrary::default();
            let id = library.allocate_id();
            let entry = import_text(id, "engine".into(), None, DBC, false).unwrap();
            library.add(entry, ChannelScope::All).unwrap();
            let slots = library.snapshot();
            let mut state = StoreState::new(capacity);
            state.set_dbc(Arc::clone(&slots));
            state.session = Some(MeasurementSessionId::Replay(
                ReplaySessionId::allocate().unwrap(),
            ));
            let signals = slots[0]
                .entry
                .messages
                .iter()
                .flat_map(|message| {
                    let id = (id.get(), message.can_id);
                    let signals = message.message.signals.iter();
                    signals.map(move |signal| {
                        let meta = SeriesMeta::new(id.0, id.1, &message.message, signal);
                        (signal.name.clone(), meta)
                    })
                })
                .collect();
            Self {
                state,
                decoder: Decoder::default(),
                signals,
            }
        }

        /// Defines computed signals, each with a name and a formula over
        /// the names of the others.
        fn define(&mut self, formulas: &[(&str, &str)]) -> Vec<ComputedSignalKey> {
            for (name, _) in formulas {
                self.signals.insert((*name).to_owned(), meta(name));
            }
            let signals = formulas
                .iter()
                .map(|(name, text)| {
                    let formula = Formula::parse(text).unwrap();
                    ComputedSignal {
                        meta: meta(name),
                        name: (*name).to_owned(),
                        inputs: formula
                            .inputs()
                            .iter()
                            .map(|input| self.signals[input].clone())
                            .collect(),
                        formula: Some(formula),
                    }
                })
                .collect();
            let (set, left) = ComputedSet::new(signals);
            self.state.set_computed(Arc::new(set));
            left
        }

        fn select(&mut self, name: &str) {
            self.state.select(self.signals[name].clone()).unwrap();
        }

        fn feed(&mut self, frames: &[Observed<CanFrame>]) {
            self.decoder.process(&mut self.state, frames);
        }

        fn series(&self, name: &str) -> &super::super::Series {
            let key = &self.signals[name].key;
            let series = self.state.series().iter();
            series.into_iter().find(|s| &s.meta.key == key).unwrap()
        }

        /// Time in milliseconds and value, or the quality without a value.
        fn values(&self, name: &str) -> Vec<(u64, Result<f64, MeasurementReading>)> {
            let samples = self.series(name).samples().iter();
            samples
                .map(|sample| {
                    let reading = sample.observation.reading;
                    let value = reading.physical().map(MeasurementScalar::as_f64);
                    ((sample.t * 1e3).round() as u64, value.ok_or(reading))
                })
                .collect()
        }
    }

    fn meta(name: &str) -> SeriesMeta {
        SeriesMeta {
            key: SignalKey::Computed(ComputedSignalKey {
                id: name.to_lowercase(),
            }),
            message_name: "Computed".into(),
            unit: "kW".into(),
            labels: Vec::new(),
            color: 0,
        }
    }

    fn frame(id: u16, channel: u32, ms: u64, data: &[u8]) -> Observed<CanFrame> {
        let mut payload = [0; 8];
        payload[..data.len()].copy_from_slice(data);
        let id = CanId::standard(id).unwrap();
        let frame = CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &payload).unwrap();
        observed(frame, channel, ms, ms)
    }

    #[test]
    fn a_formula_follows_its_inputs_which_stay_hidden() {
        let mut rig = Rig::new(100);
        let left = rig.define(&[("Power", "Speed * Torque / 100"), ("Double", "2 * Power")]);
        assert!(left.is_empty());
        rig.select("Double");
        assert_eq!(rig.state.selection().len(), 1);
        assert!(!rig.state.is_selected(&rig.signals["Speed"].key));
        // One value per frame, although it has two inputs.
        rig.feed(&[frame(1, 0, 0, &[10, 5]), frame(1, 0, 10, &[20, 5])]);
        rig.feed(&[frame(1, 0, 20, &[20, 10])]);
        assert_eq!(
            rig.values("Double"),
            [(0, Ok(2.0)), (10, Ok(4.0)), (20, Ok(8.0))]
        );
        let sample = rig.series("Double").latest().unwrap();
        assert_eq!(sample.event_id().unwrap().sequence, 20);
        assert_eq!(rig.series("Double").meta.unit, "kW");
        assert_eq!(rig.state.signal_name(&rig.signals["Double"].key), "Double");
        // An input can be shown as well, and hidden again.
        rig.select("Speed");
        assert_eq!(rig.values("Speed").len(), 3);
        rig.state.deselect(&rig.signals["Speed"].key.clone());
        assert_eq!(rig.values("Speed").len(), 3);
        rig.state.deselect(&rig.signals["Double"].key.clone());
        assert!(rig.state.series().is_empty());
    }

    #[test]
    fn a_changed_formula_is_computed_again_from_the_kept_inputs() {
        let mut rig = Rig::new(100);
        rig.define(&[("Power", "Speed + 1")]);
        rig.select("Power");
        rig.feed(&[frame(1, 0, 0, &[10]), frame(1, 0, 10, &[20])]);
        rig.define(&[("Power", "Speed + 2")]);
        rig.feed(&[frame(1, 0, 20, &[30])]);
        assert_eq!(
            rig.values("Power"),
            [(0, Ok(12.0)), (10, Ok(22.0)), (20, Ok(32.0))]
        );
        // Without another frame, the idle decode thread does it.
        assert!(!rig.state.computed_waits());
        rig.define(&[("Power", "Speed + 3")]);
        assert!(rig.state.computed_waits());
        rig.state.compute(true);
        assert_eq!(rig.values("Power").last(), Some(&(20, Ok(33.0))));
        assert!(!rig.state.computed_waits());
    }

    #[test]
    fn a_missing_or_old_input_gives_no_value() {
        let mut rig = Rig::new(100);
        rig.define(&[("Both", "Speed + Slip"), ("Ratio", "Torque / Speed")]);
        rig.select("Both");
        rig.select("Ratio");
        rig.feed(&[frame(1, 0, 0, &[10])]);
        assert!(rig.state.series().iter().all(|s| s.len() < 2));
        rig.feed(&[frame(2, 0, 100, &[1]), frame(1, 0, 400, &[20])]);
        // The wheel is due every 100 ms and stopped.
        rig.feed(&[frame(1, 0, 401, &[0, 7]), frame(2, 0, 500, &[2])]);
        assert_eq!(
            rig.values("Both"),
            [
                (100, Ok(11.0)),
                (400, Ok(21.0)),
                (401, Err(MeasurementReading::Stale)),
                (500, Ok(2.0)),
            ]
        );
        assert_eq!(
            rig.values("Ratio").last(),
            Some(&(401, Err(MeasurementReading::Invalid)))
        );
        let both = rig.series("Both");
        assert_eq!(rig.state.freshness(both), Freshness::Fresh);
        rig.feed(&[frame(1, 0, 900, &[1])]);
        let both = rig.series("Both");
        assert_eq!(rig.state.freshness(both), Freshness::Stale);
    }

    #[test]
    fn lost_frames_and_undecodable_ones_reach_the_result() {
        let mut rig = Rig::new(100);
        rig.define(&[("Power", "Speed + 1")]);
        rig.select("Power");
        rig.feed(&[frame(1, 0, 0, &[10])]);
        rig.state.mark_gap(Some(SRC));
        let mut short = frame(1, 0, 20, &[]);
        let id = CanId::standard(1).unwrap();
        short.value = CanFrame::new(id, CanFrameFlags::CLASSIC, 0, &[]).unwrap();
        rig.feed(&[frame(1, 0, 10, &[20]), short]);
        assert_eq!(
            rig.values("Power"),
            [
                (0, Ok(11.0)),
                (10, Err(MeasurementReading::Gap)),
                (10, Ok(21.0)),
                (20, Err(MeasurementReading::Invalid)),
            ]
        );
    }

    #[test]
    fn each_bus_of_the_first_input_has_its_own_result() {
        let mut rig = Rig::new(100);
        rig.define(&[("Same", "Speed + Torque"), ("Other", "Slip + Speed")]);
        rig.select("Same");
        rig.select("Other");
        rig.feed(&[
            frame(1, 0, 0, &[1, 1]),
            frame(1, 1, 1, &[10, 10]),
            frame(2, 2, 2, &[100]),
        ]);
        let key = &rig.signals["Same"].key;
        let mut buses: Vec<_> = rig
            .state
            .series()
            .iter()
            .filter(|series| &series.meta.key == key)
            .map(|series| (series.bus.channel, series.latest().unwrap().value()))
            .collect();
        buses.sort_by_key(|(channel, _)| *channel);
        assert_eq!(buses, [(0, 3.0), (1, 30.0)]);
        // The speed exists on two other channels, so it cannot be told.
        let other = &rig.signals["Other"].key;
        assert!(rig.state.series().iter().all(|s| &s.meta.key != other));
    }

    #[test]
    fn cycles_and_missing_inputs_are_refused() {
        let mut rig = Rig::new(10);
        let left = rig.define(&[
            ("A", "B + 1"),
            ("B", "C + 1"),
            ("C", "A + Speed"),
            ("Own", "Own + 1"),
            ("Behind", "A * 2"),
            ("Constant", "1 + 1"),
            ("Good", "Later * 2"),
            ("Later", "Speed"),
        ]);
        let left: Vec<_> = left.iter().map(|key| key.id.as_str()).collect();
        assert_eq!(left, ["a", "b", "c", "own", "behind", "constant"]);
        rig.select("A");
        rig.select("Good");
        rig.feed(&[frame(1, 0, 0, &[4])]);
        assert_eq!(rig.values("Good"), [(0, Ok(8.0))]);
        assert!(!rig.state.object_available(&rig.signals["A"].key));
        assert!(rig.state.object_available(&rig.signals["Good"].key));
    }

    #[test]
    fn a_long_chain_costs_no_more_than_its_length() {
        let mut rig = Rig::new(10);
        let names: Vec<_> = (0..MAX_COMPUTED).map(|n| format!("S{n}")).collect();
        let formulas: Vec<_> = (0..MAX_COMPUTED)
            .map(|n| match n {
                0 => "Speed + Torque".to_owned(),
                _ => format!("S{} / 2 + S{} / 2 + Slip * 0", n - 1, n.saturating_sub(2)),
            })
            .collect();
        let pairs: Vec<_> = names
            .iter()
            .zip(&formulas)
            .map(|(name, text)| (name.as_str(), text.as_str()))
            .collect();
        assert!(rig.define(&pairs).is_empty());
        let last = names.last().unwrap();
        rig.select(last);
        rig.feed(&[frame(2, 0, 0, &[1]), frame(1, 0, 1, &[1, 1])]);
        assert_eq!(rig.values(last), [(1, Ok(3.0))]);
        assert_eq!(rig.state.freshness(rig.series(last)), Freshness::Fresh);
    }

    #[test]
    fn a_short_history_loses_values_but_never_mixes_them() {
        let mut rig = Rig::new(4);
        rig.define(&[("Power", "Speed * 2")]);
        rig.select("Power");
        let frames: Vec<_> = (0..20).map(|n| frame(1, 0, n, &[n as u8])).collect();
        rig.feed(&frames);
        rig.feed(&[frame(1, 0, 20, &[20])]);
        let values = rig.values("Power");
        let wanted: Vec<_> = (17..=20).map(|n| (n, Ok(2.0 * n as f64))).collect();
        assert_eq!(values, wanted);
    }

    pub(crate) fn xcp() -> (Arc<XcpAcquisition>, SeriesMeta) {
        let binding: XcpSignalBinding = serde_json::from_value(serde_json::json!({
            "artifact": "firmware", "ecu": "ecu1", "channel": 1,
            "master": 1536, "slave": 1537, "extended": false,
            "root": "load", "unit": "main.c", "scope": []
        }))
        .unwrap();
        let key = binding.resolve().unwrap();
        let acquisition = Arc::new(XcpAcquisition::new(
            1,
            Arc::from([XcpSignalDescriptor {
                key: key.clone(),
                unit: "%".into(),
                labels: Vec::new(),
                meaning: None,
            }]),
        ));
        acquisition.activate();
        let meta = SeriesMeta {
            key: key.into_object(),
            message_name: "XCP".into(),
            unit: String::new(),
            labels: Vec::new(),
            color: 0,
        };
        (acquisition, meta)
    }

    /// Polled values of the first signal, by time in milliseconds.
    pub(crate) fn xcp_samples(values: &[(u64, u64)]) -> Vec<(usize, MeasurementObservation)> {
        values
            .iter()
            .map(|(ms, value)| {
                let event = frame(0x601, 1, *ms, &[]);
                let observation = MeasurementObservation {
                    timestamp: event.timestamp,
                    uncertainty_ns: None,
                    provenance: SampleProvenance::XcpPoll {
                        event_id: RawEventId {
                            source: SRC,
                            sequence: *ms,
                        },
                        channel: ChannelId::new(1),
                        message: event.value.id(),
                        signal: 1,
                    },
                    reading: MeasurementReading::Valid {
                        raw: None,
                        physical: MeasurementScalar::Unsigned(*value),
                    },
                };
                (0, observation)
            })
            .collect()
    }

    #[test]
    fn xcp_and_bus_values_meet_in_the_order_of_their_times() {
        let (acquisition, load) = xcp();
        let batch = |values: &[(u64, u64)]| XcpBatch {
            acquisition: Arc::clone(&acquisition),
            samples: xcp_samples(values),
            dropped: 0,
        };
        let times = |values: &[u64]| values.iter().map(|ms| ms * 1_000_000).collect::<Vec<_>>();
        let mut rig = Rig::new(100);
        rig.signals.insert("Load".into(), load);
        rig.define(&[("Mixed", "Load * 1000 + Speed")]);
        rig.select("Mixed");
        // As a replay queues them: the XCP values before their frames.
        rig.state
            .process_xcp(batch(&[(0, 1), (15, 2)]), Some(&times(&[0, 15])));
        rig.decoder.process_timed(
            &mut rig.state,
            &[frame(1, 0, 10, &[1]), frame(1, 0, 20, &[2])],
            Some(&times(&[10, 20])),
        );
        rig.state
            .process_xcp(batch(&[(25, 3), (28, 4)]), Some(&times(&[25, 28])));
        rig.decoder.process_timed(
            &mut rig.state,
            &[frame(1, 0, 26, &[3]), frame(1, 0, 30, &[4])],
            Some(&times(&[26, 30])),
        );
        assert_eq!(
            rig.values("Mixed"),
            [
                (10, Ok(1001.0)),
                (15, Ok(2001.0)),
                (20, Ok(2002.0)),
                (25, Ok(3002.0)),
                (26, Ok(3003.0)),
                (28, Ok(4003.0)),
                (30, Ok(4004.0)),
            ]
        );
        assert!(rig.state.object_available(&rig.signals["Mixed"].key));
        // The recording shows that the measurement stopped at 32 ms.
        acquisition.end_at(32_000_000);
        let later = [frame(1, 0, 32, &[5]), frame(1, 0, 34, &[6])];
        rig.decoder
            .process_timed(&mut rig.state, &later, Some(&times(&[32, 34])));
        let unavailable = Err(MeasurementReading::Unavailable);
        let values = rig.values("Mixed");
        assert_eq!(values[7..], [(32, Ok(4005.0)), (34, unavailable)]);
        acquisition.retire();
        rig.decoder.process_timed(
            &mut rig.state,
            &[frame(1, 0, 40, &[5])],
            Some(&times(&[40])),
        );
        assert_eq!(rig.values("Mixed").last(), Some(&(40, unavailable)));
        let mixed = rig.series("Mixed");
        assert_eq!(rig.state.freshness(mixed), Freshness::Unavailable);
        // Computed again afterwards, the values up to the last XCP value stay.
        rig.define(&[("Mixed", "Load * 1000 + Speed")]);
        rig.state.compute(true);
        let values = rig.values("Mixed");
        assert_eq!(values[5..7], [(28, Ok(4003.0)), (30, unavailable)]);
    }
}
