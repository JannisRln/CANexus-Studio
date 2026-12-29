//! Values of a running XCP measurement and of computed signals for scripts
//! (REQ-SCR-003, REQ-SCR-005, REQ-SCR-017, DEV-DEC-109).
//!
//! The measurement host hands over every batch it decoded. Scripts only
//! listen: nothing here starts, changes or prolongs an XCP measurement. The
//! host never waits; a script that falls behind loses the oldest samples.

use super::{computed::Reader, Binding, ScriptStatus};
use crate::event::ChannelId;
use crate::measurement::runtime::watch::WatchedValue;
use crate::measurement::xcp::{XcpAcquisition, XcpBatch, XcpSignalDescriptor};
use crate::measurement::{
    MeasurementObjectKey, MeasurementObservation, MeasurementReading, MeasurementScalar,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Samples kept for scripts that have not read them yet.
const CAPACITY: usize = 65_536;
/// Samples one request looks at.
const SCAN: usize = 16_384;
/// Encoded bytes of one answer, well below the response limit.
const PAGE_BYTES: usize = 40_000;
/// Values one script can listen to.
pub(super) const MAX_WATCHED: usize = 64;
/// Longest name, ECU key or file of a selector.
const MAX_TEXT: usize = 1024;

/// Reading of one measured value, without what scripts do not need.
#[derive(Clone, Copy, Debug)]
struct Reading {
    signal: usize,
    reading: MeasurementReading,
    time_ns: Option<u64>,
}

impl Reading {
    fn new(signal: usize, observation: &MeasurementObservation) -> Self {
        Self {
            signal,
            reading: observation.reading,
            time_ns: observation.timestamp.elapsed_ns(),
        }
    }

    /// Value, raw value, label and time.
    fn json(&self, descriptor: &XcpSignalDescriptor) -> Value {
        let raw = self.reading.raw();
        json!([
            self.reading.physical().map(scalar),
            raw.map(scalar),
            raw.and_then(|raw| label(descriptor, raw)),
            self.time_ns,
        ])
    }
}

/// Integers stay exact; a number JSON does not know becomes `null`.
pub(super) fn scalar(value: MeasurementScalar) -> Value {
    match value {
        MeasurementScalar::Signed(value) => json!(value),
        MeasurementScalar::Unsigned(value) => json!(value),
        MeasurementScalar::Bool(value) => json!(value),
        other => json!(other.as_f64()),
    }
}

fn label(descriptor: &XcpSignalDescriptor, raw: MeasurementScalar) -> Option<&str> {
    let raw = raw.integer_key()?;
    let labels = &descriptor.labels;
    let index = labels.binary_search_by_key(&raw, |entry| entry.raw).ok()?;
    Some(&labels[index].label)
}

/// Samples of one handover. Numbers count samples, also those that got lost.
#[derive(Debug)]
struct Chunk {
    first: u64,
    acquisition: Arc<XcpAcquisition>,
    readings: Vec<Reading>,
}

impl Chunk {
    fn end(&self) -> u64 {
        self.first + self.readings.len() as u64
    }
}

#[derive(Debug, Default)]
struct Inner {
    /// Number of the next sample.
    next: u64,
    kept: usize,
    chunks: VecDeque<Arc<Chunk>>,
    current: Option<Arc<XcpAcquisition>>,
    /// Newest reading of every signal of `current`.
    latest: Vec<Option<Reading>>,
}

/// Measured values of one measurement session.
#[derive(Debug, Default)]
pub(super) struct Values {
    /// A script was bound to this measurement; until then nothing is kept.
    used: AtomicBool,
    inner: Mutex<Inner>,
    pub(super) readers: super::backlog::Readers,
}

impl Values {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Number of the next sample.
    pub(super) fn next(&self) -> u64 {
        self.lock().next
    }

    pub(super) fn enable(&self) {
        self.used.store(true, Ordering::Release);
    }

    pub(super) fn enabled(&self) -> bool {
        self.used.load(Ordering::Acquire)
    }

    fn push(&self, batch: &XcpBatch) {
        if !self.enabled() {
            return;
        }
        let count = batch.acquisition.descriptors().len();
        // Copied before the lock, so a reading script never waits for it.
        let readings: Vec<Reading> = batch
            .samples
            .iter()
            .filter(|(signal, _)| *signal < count)
            .map(|(signal, observation)| Reading::new(*signal, observation))
            .collect();
        let mut inner = self.lock();
        if !inner
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &batch.acquisition))
        {
            inner.current = Some(Arc::clone(&batch.acquisition));
            inner.latest = vec![None; count];
        }
        for reading in &readings {
            inner.latest[reading.signal] = Some(*reading);
        }
        inner.next = inner.next.saturating_add(batch.dropped);
        if readings.is_empty() {
            return;
        }
        inner.kept += readings.len();
        let chunk = Chunk {
            first: inner.next,
            acquisition: Arc::clone(&batch.acquisition),
            readings,
        };
        inner.next = chunk.end();
        inner.chunks.push_back(Arc::new(chunk));
        while inner.kept > CAPACITY && inner.chunks.len() > 1 {
            if let Some(oldest) = inner.chunks.pop_front() {
                inner.kept -= oldest.readings.len();
            }
        }
    }

    /// Chunks from sample `after` on, as many as one request looks at.
    fn chunks(&self, after: u64) -> (Vec<Arc<Chunk>>, u64) {
        let inner = self.lock();
        let start = inner.chunks.partition_point(|chunk| chunk.end() <= after);
        let mut samples = 0;
        let chunks = inner
            .chunks
            .iter()
            .skip(start)
            .take_while(|chunk| {
                let take = samples < SCAN;
                samples += chunk.readings.len();
                take
            })
            .cloned()
            .collect();
        (chunks, inner.next)
    }

    /// The running acquisition with the newest readings.
    fn latest(&self) -> Option<(Arc<XcpAcquisition>, Vec<Option<Reading>>)> {
        let inner = self.lock();
        let current = inner.current.as_ref().filter(|current| current.is_active());
        current.map(|current| (Arc::clone(current), inner.latest.clone()))
    }
}

impl ScriptStatus {
    /// Hands the values of a running XCP measurement to the scripts of this
    /// session. Never waits for a script and keeps nothing without one.
    pub fn push_values(&self, batch: &XcpBatch) {
        self.values.push(batch);
    }
}

/// Which value a script means. The name alone suffices while it is unique.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Selector {
    pub(super) name: String,
    pub(super) ecu: Option<String>,
    pub(super) file: Option<String>,
}

impl Selector {
    fn valid(&self) -> bool {
        [Some(&self.name), self.ecu.as_ref(), self.file.as_ref()]
            .into_iter()
            .flatten()
            .all(|text| !text.is_empty() && text.len() <= MAX_TEXT)
    }

    fn matches(&self, descriptor: &XcpSignalDescriptor) -> bool {
        let key = &descriptor.key;
        self.name == key.name()
            && self
                .ecu
                .as_deref()
                .is_none_or(|ecu| key.ecu().is_some_and(|key| key.as_str() == ecu))
            && self.file.as_deref().is_none_or(|file| {
                key.symbol()
                    .unit
                    .as_deref()
                    .is_some_and(|unit| ends_with(unit, file))
            })
    }
}

/// Whether `file` names `path` or its last components.
fn ends_with(path: &str, file: &str) -> bool {
    path.strip_suffix(file)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with(['/', '\\']))
}

/// Values the event loop of one script listens to.
#[derive(Debug, Default)]
pub(super) struct Watch {
    selectors: Vec<Selector>,
    /// Acquisition the script was told the missing values of.
    checked: Option<Arc<XcpAcquisition>>,
}

impl Watch {
    /// Values the acquisition does not contain, once for each acquisition,
    /// with a measured one that ends with the name.
    fn missing(
        &mut self,
        acquisition: &Arc<XcpAcquisition>,
        asked: &[Option<Asked>],
        computed: &[usize],
    ) -> Vec<(usize, Option<String>)> {
        if self
            .checked
            .as_ref()
            .is_some_and(|seen| Arc::ptr_eq(seen, acquisition))
        {
            return Vec::new();
        }
        self.checked = Some(Arc::clone(acquisition));
        (0..self.selectors.len())
            .filter(|index| !computed.contains(index))
            .filter(|index| {
                !asked
                    .iter()
                    .flatten()
                    .any(|(_, positions)| positions.contains(index))
            })
            .map(|index| {
                let name = &self.selectors[index].name;
                let mut names = acquisition.descriptors().iter().map(|d| d.key.name());
                (
                    index,
                    names.find(|full| is_member(full, name)).map(Into::into),
                )
            })
            .collect()
    }
}

/// Whether `path` is a longer path to the member `name`. Views show only the
/// last part of a path, so this is what users write first.
fn is_member(path: &str, name: &str) -> bool {
    path.strip_suffix(name)
        .is_some_and(|rest| rest.ends_with(['.', '>', ':']))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WatchParams {
    value: Selector,
    /// Forget the values of an earlier event loop.
    first: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadParams {
    after: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListParams {
    /// Position in the measurement; the answer names the next one.
    start: usize,
    only: Option<Selector>,
}

/// What a handler gets besides the reading itself.
fn describe(descriptor: &XcpSignalDescriptor, channel: &str) -> Value {
    let key = &descriptor.key;
    json!({
        "name": key.name(),
        "ecu": key.ecu().map(crate::xcp::sessions::EcuKey::as_str),
        "file": key.symbol().unit,
        "channel": channel,
        "unit": descriptor.unit,
    })
}

fn encoded_len(value: &Value) -> usize {
    serde_json::to_vec(value).map_or(PAGE_BYTES, |bytes| bytes.len() + 8)
}

/// Collects one answer: signals once, samples with a reference to them.
#[derive(Default)]
struct Page {
    signals: Vec<Value>,
    samples: Vec<Value>,
    bytes: usize,
}

impl Page {
    fn full(&self) -> bool {
        self.bytes >= PAGE_BYTES
    }

    fn signal(&mut self, value: Value) -> usize {
        self.bytes += encoded_len(&value);
        self.signals.push(value);
        self.signals.len() - 1
    }

    fn sample(&mut self, signal: usize, reading: Value) {
        self.bytes += encoded_len(&reading);
        self.samples.push(json!([signal, reading]));
    }
}

/// A signal a script asked for: its channel and which selectors mean it.
type Asked = (String, Vec<usize>);

/// Signals of one acquisition the selectors mean. A name that means several
/// is an error, so a script never mixes up two variables.
fn watched(
    acquisition: &XcpAcquisition,
    selectors: &[Selector],
    names: &HashMap<ChannelId, String>,
) -> Result<Vec<Option<Asked>>, &'static str> {
    let descriptors = acquisition.descriptors();
    let mut result: Vec<Option<Asked>> = vec![None; descriptors.len()];
    for (position, selector) in selectors.iter().enumerate() {
        let mut found = false;
        for (index, descriptor) in descriptors.iter().enumerate() {
            let Some(channel) = names.get(&descriptor.key.channel()) else {
                continue;
            };
            if selector.matches(descriptor) {
                if std::mem::replace(&mut found, true) {
                    return Err("ambiguous_value");
                }
                result[index]
                    .get_or_insert_with(|| (channel.clone(), Vec::new()))
                    .1
                    .push(position);
            }
        }
    }
    Ok(result)
}

impl Binding {
    fn values(&self) -> Result<&Values, &'static str> {
        self.session.ok_or("no_measurement")?;
        let status = self.status.as_ref().ok_or("no_measurement")?;
        Ok(&status.values)
    }

    /// Adds a value to those `read_values` delivers from the returned
    /// position on.
    pub(super) fn watch_value(&self, params: WatchParams) -> Result<Value, &'static str> {
        let values = self.values()?;
        if !params.value.valid() {
            return Err("invalid_params");
        }
        let mut watched = self.watched.lock().map_err(|_| "unavailable")?;
        if params.first {
            *watched = Watch::default();
            self.read_computed(&[], Reader::restart)?;
        }
        if !watched.selectors.contains(&params.value) {
            if watched.selectors.len() >= MAX_WATCHED {
                return Err("too_many_values");
            }
            watched.selectors.push(params.value);
        }
        self.read_computed(&watched.selectors, |_| ())?;
        let next = values.next();
        values.readers.note(self.client, next);
        Ok(json!({"next": next}))
    }

    /// Samples of the watched values from a position on.
    pub(super) fn read_values(&self, params: &ReadParams) -> Result<Value, &'static str> {
        let values = self.values()?;
        let names = self.readable_channels()?;
        let mut watch = self.watched.lock().map_err(|_| "unavailable")?;
        // Which selectors mean a computed signal.
        let computed: Vec<usize> = self
            .read_computed(&watch.selectors, |reader| {
                let asked = reader.asked.values();
                asked.flat_map(|asked| asked.positions.clone()).collect()
            })?
            .unwrap_or_default();
        let mut missing = Vec::new();
        let (chunks, end) = values.chunks(params.after);
        if params.after > end {
            return Err("invalid_params");
        }
        values.readers.note(self.client, params.after);
        let mut page = Page::default();
        let mut next = params.after;
        let mut lost = 0;
        // References of the signals of the acquisition seen last.
        let mut acquisition: Option<&Arc<XcpAcquisition>> = None;
        let mut references: Vec<Option<Result<usize, Asked>>> = Vec::new();
        'chunks: for chunk in &chunks {
            if !acquisition.is_some_and(|seen| Arc::ptr_eq(seen, &chunk.acquisition)) {
                acquisition = Some(&chunk.acquisition);
                let asked = watched(&chunk.acquisition, &watch.selectors, &names)?;
                let mut found = asked.iter().flatten().flat_map(|(_, positions)| positions);
                if found.any(|position| computed.contains(position)) {
                    return Err("ambiguous_value");
                }
                missing.extend(watch.missing(&chunk.acquisition, &asked, &computed));
                references = asked.into_iter().map(|asked| asked.map(Err)).collect();
            }
            lost += chunk.first.saturating_sub(next);
            next = next.max(chunk.first);
            let skip = usize::try_from(next - chunk.first).unwrap_or(usize::MAX);
            for reading in chunk.readings.iter().skip(skip) {
                if page.full() {
                    break 'chunks;
                }
                next += 1;
                let descriptor = &chunk.acquisition.descriptors()[reading.signal];
                let signal = match &references[reading.signal] {
                    None => continue,
                    Some(Ok(signal)) => *signal,
                    Some(Err((channel, asked))) => {
                        let signal = page.signal(json!([asked, describe(descriptor, channel)]));
                        references[reading.signal] = Some(Ok(signal));
                        signal
                    }
                };
                page.sample(signal, reading.json(descriptor));
            }
        }
        let more = !chunks.is_empty() && next < end;
        let left = self.read_computed(&watch.selectors, |reader| {
            lost += std::mem::take(&mut reader.lost);
            computed_page(reader, &names, &mut page);
            !reader.waiting.is_empty()
        })?;
        Ok(json!({
            "next": next,
            "lost": lost,
            "missing": missing,
            "more": more || left == Some(true),
            "signals": page.signals,
            "samples": page.samples,
        }))
    }

    /// Values of the running XCP measurement with their newest reading.
    pub(super) fn list_values(&self, params: &ListParams) -> Result<Value, &'static str> {
        if params.only.as_ref().is_some_and(|only| !only.valid()) {
            return Err("invalid_params");
        }
        let names = self.readable_channels()?;
        let running = self.values()?.latest();
        let (descriptors, latest) = match &running {
            Some((acquisition, latest)) => (acquisition.descriptors(), latest.as_slice()),
            None => (&[][..], &[][..]),
        };
        let selected = match (&params.only, &running) {
            (Some(only), Some((acquisition, _))) => {
                watched(acquisition, std::slice::from_ref(only), &names)?
            }
            _ => descriptors
                .iter()
                .map(|descriptor| {
                    let channel = names.get(&descriptor.key.channel())?;
                    Some((channel.clone(), Vec::new()))
                })
                .collect(),
        };
        let mut page = Page::default();
        let mut next = None;
        for (index, asked) in selected.iter().enumerate().skip(params.start) {
            let Some((channel, asked)) = asked else {
                continue;
            };
            if page.full() {
                next = Some(index);
                break;
            }
            let descriptor = &descriptors[index];
            let signal = page.signal(json!([asked, describe(descriptor, channel)]));
            let reading = latest[index].map_or_else(
                || json!([null, null, null, null]),
                |reading| reading.json(descriptor),
            );
            page.sample(signal, reading);
        }
        if next.is_none() {
            let found = selected.iter().any(Option::is_some);
            next = self.list_computed(params, found, descriptors.len(), &names, &mut page)?;
        }
        Ok(json!({"next": next, "signals": page.signals, "samples": page.samples}))
    }
}

impl Binding {
    /// Runs `read` with the computed signals the selectors mean; `None` if
    /// they mean none or there is no signal store.
    fn read_computed<R>(
        &self,
        selectors: &[Selector],
        read: impl FnOnce(&mut Reader) -> R,
    ) -> Result<Option<R>, &'static str> {
        let status = self.status.as_ref().ok_or("no_measurement")?;
        status.signals.read(self.client, selectors, read)
    }

    /// Computed signals after the `before` measured values. `found` tells
    /// that the name already means one of those.
    fn list_computed(
        &self,
        params: &ListParams,
        found: bool,
        before: usize,
        names: &HashMap<ChannelId, String>,
        page: &mut Page,
    ) -> Result<Option<usize>, &'static str> {
        let status = self.status.as_ref().ok_or("no_measurement")?;
        let Some(set) = status.signals.computed() else {
            return Ok(None);
        };
        let signals: Vec<_> = match &params.only {
            Some(only) => only.computed_in(&set)?.into_iter().collect(),
            None => set.signals().collect(),
        };
        if found && params.only.is_some() && !signals.is_empty() {
            return Err("ambiguous_value");
        }
        let start = params.start.saturating_sub(before);
        for (index, signal) in signals.into_iter().enumerate().skip(start) {
            if page.full() {
                return Ok(Some(before + index));
            }
            if params.only.is_some() {
                status.signals.poll(self.client, signal, &set)?;
            }
            let newest = status.signals.newest(signal);
            let newest = newest.filter(|value| names.contains_key(&value.channel));
            let channel = newest.as_ref().and_then(|value| names.get(&value.channel));
            let described = describe_computed(&signal.name, &signal.meta.unit, channel);
            let reference = page.signal(json!([[], described]));
            page.sample(
                reference,
                newest.map_or_else(
                    || json!([null, null, null, null]),
                    |value| computed_json(&value),
                ),
            );
        }
        Ok(None)
    }
}

fn describe_computed(name: &str, unit: &str, channel: Option<&String>) -> Value {
    json!({"name": name, "ecu": null, "file": null, "channel": channel, "unit": unit})
}

fn computed_json(value: &WatchedValue) -> Value {
    json!([value.value, value.value, null, value.timestamp.elapsed_ns()])
}

/// Moves the waiting values of computed signals into an answer.
fn computed_page(reader: &mut Reader, names: &HashMap<ChannelId, String>, page: &mut Page) {
    let mut references: HashMap<(MeasurementObjectKey, ChannelId), usize> = HashMap::new();
    while !page.full() {
        let Some(value) = reader.waiting.pop_front() else {
            break;
        };
        reader.read += 1;
        // The signal may be gone, or its channel not for this script.
        let asked = reader.asked.get(&value.signal);
        let Some((asked, channel)) = asked.zip(names.get(&value.channel)) else {
            continue;
        };
        let reading = computed_json(&value);
        let reference = references.entry((value.signal, value.channel));
        let reference = *reference.or_insert_with(|| {
            let described = describe_computed(&asked.name, &asked.unit, Some(channel));
            page.signal(json!([asked.positions, described]))
        });
        page.sample(reference, reading);
    }
}

/// An acquisition of `names`, each with ECU key and source file.
#[cfg(test)]
pub(crate) fn test_acquisition(
    generation: u64,
    channel: ChannelId,
    names: &[(&str, &str, &str)],
) -> Arc<XcpAcquisition> {
    use crate::can::CanId;
    use crate::dbc::import::DbcValueEntry;
    use crate::measurement::xcp::XcpSignalKey;
    use crate::xcp::sessions::EcuKey;
    use canexus_firmware_debug::selector::SymbolKey;

    let descriptors: Vec<_> = names
        .iter()
        .map(|&(name, ecu, file)| XcpSignalDescriptor {
            key: XcpSignalKey::new(
                "firmware.elf".into(),
                Some(EcuKey::new(ecu).unwrap()),
                channel,
                CanId::standard(0x600).unwrap(),
                CanId::standard(0x601).unwrap(),
                SymbolKey {
                    root: name.into(),
                    unit: Some(file.into()),
                    scope: Some(Vec::new()),
                    steps: Vec::new(),
                },
            )
            .unwrap(),
            unit: "rpm".into(),
            labels: vec![DbcValueEntry {
                raw: 2,
                label: "Running".into(),
            }],
            meaning: None,
        })
        .collect();
    let acquisition = Arc::new(XcpAcquisition::new(generation, descriptors.into()));
    acquisition.activate();
    acquisition
}

/// A batch of unsigned readings; the physical value is half the raw one.
#[cfg(test)]
pub(crate) fn test_batch(
    acquisition: &Arc<XcpAcquisition>,
    readings: &[(usize, u64)],
    dropped: u64,
) -> XcpBatch {
    use crate::measurement::SampleProvenance;
    use crate::time::{
        ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
    };

    let samples = readings
        .iter()
        .map(|&(signal, raw)| {
            let observation = MeasurementObservation {
                timestamp: EventTimestamp::new(
                    raw,
                    ClockDomainId::new(1),
                    TimestampResolution::new(1, 1).unwrap(),
                    TimestampOrigin::Synthetic,
                    TimestampQuality::Uncorrelated,
                ),
                uncertainty_ns: None,
                provenance: SampleProvenance::External {
                    source: crate::SourceId::new(1),
                    channel: ChannelId::new(1),
                    object_id: 0,
                    sequence: 0,
                    uncertainty_ns: None,
                },
                reading: crate::measurement::xcp::reading(
                    Some(crate::xcp::scalar::RawValue::Unsigned(raw)),
                    Some(raw as f64 / 2.0),
                ),
            };
            (signal, observation)
        })
        .collect();
    XcpBatch {
        acquisition: Arc::clone(acquisition),
        samples,
        dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAN: ChannelId = ChannelId::new(1);

    fn selector(name: &str, ecu: Option<&str>, file: Option<&str>) -> Selector {
        Selector {
            name: name.into(),
            ecu: ecu.map(Into::into),
            file: file.map(Into::into),
        }
    }

    #[test]
    fn nothing_is_kept_before_a_script_listens_and_the_rest_stays_bounded() {
        let values = Values::default();
        let acquisition = test_acquisition(1, CAN, &[("speed", "Motor", "src/a.c")]);
        values.push(&test_batch(&acquisition, &[(0, 1)], 0));
        assert_eq!(values.lock().next, 0);
        assert!(values.latest().is_none());

        values.enable();
        // An index the acquisition does not have is ignored.
        values.push(&test_batch(&acquisition, &[(0, 2), (7, 3)], 0));
        // Lost in the XCP driver: the gap counts, so readers can report it.
        values.push(&test_batch(&acquisition, &[], 4));
        values.push(&test_batch(&acquisition, &[(0, 5)], 0));
        let (chunks, next) = values.chunks(0);
        assert_eq!(next, 6);
        let first: Vec<u64> = chunks.iter().map(|chunk| chunk.first).collect();
        assert_eq!(first, [0, 5]);
        assert_eq!(values.chunks(1).0.len(), 1);
        assert_eq!(values.chunks(6).0.len(), 0);

        let many: Vec<(usize, u64)> = (0..4096).map(|raw| (0, raw)).collect();
        for _ in 0..20 {
            values.push(&test_batch(&acquisition, &many, 0));
        }
        assert_eq!(values.lock().kept, CAPACITY);
        let (chunks, _) = values.chunks(0);
        assert_eq!(chunks.len() * 4096, SCAN, "one request looks at a part");
        assert_eq!(chunks[0].first, 6 + 4 * 4096);
    }

    #[test]
    fn the_newest_reading_belongs_to_the_running_acquisition() {
        let values = Values::default();
        values.enable();
        let names = [
            ("speed", "Motor", "src/a.c"),
            ("torque", "Motor", "src/a.c"),
        ];
        let old = test_acquisition(1, CAN, &names);
        values.push(&test_batch(&old, &[(0, 2), (1, 3), (0, 4)], 0));
        let (_, latest) = values.latest().unwrap();
        assert_eq!(
            latest[0].unwrap().json(&old.descriptors()[0]),
            json!([2.0, 4, null, 4])
        );
        let new = test_acquisition(2, CAN, &names);
        values.push(&test_batch(&new, &[(1, 2)], 0));
        let (acquisition, latest) = values.latest().unwrap();
        assert!(Arc::ptr_eq(&acquisition, &new));
        assert!(latest[0].is_none(), "nothing of the measurement before");
        assert_eq!(
            latest[1].unwrap().json(&new.descriptors()[1]),
            json!([1.0, 2, "Running", 2])
        );
        new.retire();
        assert!(values.latest().is_none(), "the XCP measurement ended");
    }

    #[test]
    fn missing_values_are_named_once_per_acquisition() {
        let names = HashMap::from([(CAN, "Drive".to_owned())]);
        let mut watch = Watch {
            selectors: ["speed", "sped", "active"]
                .map(|name| selector(name, None, None))
                .to_vec(),
            checked: None,
        };
        let measured = ["speed", "inactive", "fault->active"].map(|name| (name, "Motor", "a.c"));
        for generation in 1..=2 {
            let acquisition = test_acquisition(generation, CAN, &measured);
            let asked = watched(&acquisition, &watch.selectors, &names).unwrap();
            assert_eq!(
                watch.missing(&acquisition, &asked, &[]),
                [(1, None), (2, Some("fault->active".into()))]
            );
            assert!(watch.missing(&acquisition, &asked, &[]).is_empty());
        }
    }

    #[test]
    fn a_name_with_several_meanings_is_refused() {
        let acquisition = test_acquisition(
            1,
            CAN,
            &[
                ("speed", "Motor", "src/motor/state.c"),
                ("speed", "Gear", "src/gear/state.c"),
                ("speed", "Gear", "src/gear/restate.c"),
            ],
        );
        let names = HashMap::from([(CAN, "Drive".to_owned())]);
        let find = |selector: Selector| {
            watched(&acquisition, &[selector], &names).map(|found| {
                found
                    .iter()
                    .position(Option::is_some)
                    .map(|index| found[index].clone().unwrap())
                    .map(|(channel, _)| channel)
            })
        };
        assert_eq!(find(selector("speed", None, None)), Err("ambiguous_value"));
        assert_eq!(
            find(selector("speed", Some("Gear"), None)),
            Err("ambiguous_value")
        );
        let drive = Ok(Some("Drive".to_owned()));
        assert_eq!(find(selector("speed", Some("Motor"), None)), drive);
        // Whole path components only: not restate.c.
        assert_eq!(
            find(selector("speed", Some("Gear"), Some("state.c"))),
            drive
        );
        assert_eq!(find(selector("speed", None, Some("gear/state.c"))), drive);
        assert_eq!(find(selector("spee", None, None)), Ok(None));
        let hidden = watched(
            &acquisition,
            &[selector("speed", None, None)],
            &HashMap::new(),
        );
        assert!(
            hidden.unwrap().iter().all(Option::is_none),
            "channel not granted"
        );
    }
}
