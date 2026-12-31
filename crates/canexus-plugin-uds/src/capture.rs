//! Passive hardware capture. Trace gets the names of completed messages and,
//! while it keeps an exchange, both of its messages, but never those of
//! SecurityAccess and Authentication.
use crate::names::{payload, Label, Stage};
use crate::{
    transaction::{Finished, Tracker},
    Catalog, Exchange, Route,
};
use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    session::Generation,
    uds::DEFAULT_MAX_PAYLOAD,
    SourceId,
};
use canexus_plugin_isotp::{
    monitor::{Monitor, Notice, StreamConfig, MAX_STREAMS},
    Addressing, Outcome,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

const LIMIT: usize = 4096;
/// Most frames linked to exchanges; the oldest exchanges are dropped first.
/// Needs about 10 MiB when full, and at most 64 bytes more per frame for the
/// messages.
const MAX_LINKED_FRAMES: usize = 65_536;
type Key = (RawEventId, ChannelId);

#[derive(Debug, Default)]
struct History {
    order: VecDeque<Key>,
    labels: HashMap<Key, Label>,
    transactions: VecDeque<Arc<Exchange>>,
    index: HashMap<Key, Arc<Exchange>>,
    /// Frames of all `transactions`.
    linked: usize,
    /// Exchanges published so far.
    published: u64,
    custom: Option<Route>,
    catalog: Arc<Catalog>,
}

#[derive(Clone, Debug, Default)]
pub struct Completions(Arc<Mutex<History>>, Arc<std::sync::atomic::AtomicBool>);

impl Completions {
    /// Whether a route outside the usual diagnostic IDs is configured.
    pub fn routed(&self) -> bool {
        self.1.load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Extend the session catalog for subsequent completions.
    pub fn describe(&self, code: &str, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty()
            || name.len() > 64
            || name.chars().any(char::is_control)
            || !code.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return false;
        }
        let mut h = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let catalog = Arc::make_mut(&mut h.catalog);
        if catalog.did.len() + catalog.dtc.len() >= 256 {
            return false;
        }
        match code.len() {
            4 => {
                catalog.did.insert(
                    u16::from_str_radix(code, 16).expect("four hex digits"),
                    name.to_owned(),
                );
            }
            6 => {
                catalog.dtc.insert(
                    u32::from_str_radix(code, 16).expect("six hex digits"),
                    name.to_owned(),
                );
            }
            _ => return false,
        }
        true
    }
    pub fn configure(&self, route: Route) -> bool {
        if route.request == route.response
            || [route.request, route.response]
                .iter()
                .any(|id| Route::usual(route.channel, *id).is_some() || functional(*id))
        {
            return false;
        }
        self.1.store(true, std::sync::atomic::Ordering::Relaxed);
        self.0.lock().unwrap_or_else(|e| e.into_inner()).custom = Some(route);
        true
    }
    pub fn custom(&self) -> Option<Route> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).custom
    }
    pub fn exchange(&self, event: &Observed<CanFrame>) -> Option<Arc<Exchange>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .index
            .get(&(event.id, event.channel))
            .cloned()
    }
    /// The last exchange before `exchange` with the same ECU for which `same`
    /// is true. `None` if it is no longer kept.
    #[must_use]
    pub fn previous(
        &self,
        exchange: &Arc<Exchange>,
        same: impl Fn(&Exchange) -> bool,
    ) -> Option<Arc<Exchange>> {
        let history = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mut newest_first = history.transactions.iter().rev();
        newest_first.find(|other| Arc::ptr_eq(other, exchange))?;
        newest_first
            .find(|other| other.route == exchange.route && same(other))
            .cloned()
    }
    pub fn recent(&self, channel: ChannelId) -> Vec<Arc<Exchange>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .transactions
            .iter()
            .rev()
            .filter(|x| x.route.channel == channel)
            .take(64)
            .cloned()
            .collect()
    }
    /// All exchanges that are still kept, oldest first.
    #[must_use]
    pub fn exchanges(&self) -> Vec<Arc<Exchange>> {
        let history = self.0.lock().unwrap_or_else(|e| e.into_inner());
        history.transactions.iter().cloned().collect()
    }
    /// Counts the exchanges that ended so far.
    #[must_use]
    pub fn published(&self) -> u64 {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).published
    }
    /// Drops everything found so far but keeps the configured route and the
    /// names. For a replay that starts again with other frames.
    pub fn forget(&self) {
        let mut h = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *h = History {
            published: h.published.wrapping_add(1),
            custom: h.custom,
            catalog: Arc::clone(&h.catalog),
            ..History::default()
        };
    }
    fn publish(&self, x: Exchange) {
        self.publish_within(x, MAX_LINKED_FRAMES);
    }
    fn publish_within(&self, x: Exchange, limit: usize) {
        let mut h = self.0.lock().unwrap_or_else(|e| e.into_inner());
        h.published = h.published.wrapping_add(1);
        h.linked += x.frames.len();
        while h.transactions.len() >= LIMIT || h.linked > limit {
            let Some(old) = h.transactions.pop_front() else {
                break;
            };
            h.linked -= old.frames.len();
            for id in &old.frames {
                // Exchanges of one request to all ECUs share its frame.
                let key = (*id, old.route.channel);
                if h.index.get(&key).is_some_and(|x| Arc::ptr_eq(x, &old)) {
                    h.index.remove(&key);
                }
            }
        }
        let x = Arc::new(x);
        for id in &x.frames {
            h.index.insert((*id, x.route.channel), x.clone());
        }
        h.transactions.push_back(x);
    }
    fn insert(&self, key: Key, label: Label) {
        let mut history = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if history.order.len() == LIMIT {
            if let Some(old) = history.order.pop_front() {
                history.labels.remove(&old);
            }
        }
        history.order.push_back(key);
        history.labels.insert(key, label);
    }

    pub fn get(&self, event: &Observed<CanFrame>) -> Option<Label> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .labels
            .get(&(event.id, event.channel))
            .copied()
    }
}

pub struct Config {
    pub generation: Generation,
    pub source: SourceId,
    pub channels: Vec<ChannelId>,
    pub catalog: Catalog,
    pub log: Completions,
}

/// A request with its final answer or without one, only valid while a
/// [`Listener`] runs.
pub struct Completed<'a> {
    pub exchange: &'a Exchange,
    /// Service identifier of the request.
    pub service: u8,
    /// The request from the service identifier on; `None` for SecurityAccess
    /// and Authentication, whose secrets stay in the plugin.
    pub request: Option<&'a [u8]>,
    /// The answer in the same way; also `None` if there was none.
    pub response: Option<&'a [u8]>,
    /// Time of the last frame of the answer or, without one, of the request.
    pub timestamp: canexus_core::time::EventTimestamp,
}

/// Called for every exchange when it is over. It runs on the thread
/// that feeds the collector and must not block.
pub type Listener = Box<dyn FnMut(&Completed<'_>) + Send>;

pub struct Collector {
    generation: Generation,
    source: SourceId,
    monitors: Vec<Monitor>,
    /// Usual 29-bit identifiers. There are too many to prepare for all, so
    /// a stream starts with the first frame of its identifier.
    extended: Monitor,
    custom: Option<(Route, Monitor)>,
    log: Completions,
    tracker: Tracker,
    catalog: Arc<Catalog>,
    loss: u64,
    previous: Option<u64>,
    listener: Option<Listener>,
}

/// Whether requests with this identifier go to every ECU.
fn functional(id: CanId) -> bool {
    Route::all_ecus(ChannelId::new(0), id.is_extended()).is_some_and(|all| all.request == id)
}

fn stream(channel: ChannelId, direction: EventDirection, id: CanId) -> StreamConfig {
    StreamConfig {
        channel,
        direction,
        id,
        addressing: Addressing::Normal,
        capacity: DEFAULT_MAX_PAYLOAD,
        timeout: Duration::from_secs(1),
    }
}

fn streams(route: Route) -> impl Iterator<Item = StreamConfig> {
    [route.request, route.response]
        .into_iter()
        .flat_map(move |id| {
            [EventDirection::Rx, EventDirection::Tx]
                .map(|direction| stream(route.channel, direction, id))
        })
}
impl Collector {
    pub fn new(
        generation: Generation,
        source: SourceId,
        channels: impl Iterator<Item = ChannelId>,
        log: Completions,
    ) -> Option<Self> {
        use canexus_core::protocol_plugin::ProtocolPlugin;
        crate::Uds::create(Config {
            generation,
            source,
            channels: channels.take(9).collect(),
            catalog: Catalog::default(),
            log,
        })
        .ok()
    }
    pub(crate) fn open(config: Config) -> Option<Self> {
        let Config {
            generation,
            source,
            channels,
            catalog,
            log,
        } = config;
        if channels.is_empty()
            || channels.len() > 8
            || channels
                .iter()
                .enumerate()
                .any(|(i, c)| channels[..i].contains(c))
        {
            return None;
        }
        let mut routes = Vec::new();
        let mut extended = Vec::new();
        for channel in channels {
            for i in 0..8 {
                routes.extend(streams(Route::conventional(channel, i)?));
            }
            // Request and answer have the same identifier here: one stream
            // for each direction.
            routes.extend(streams(Route::all_ecus(channel, false)?).take(2));
            extended.extend(streams(Route::all_ecus(channel, true)?).take(2));
        }
        let monitors = routes
            .chunks(MAX_STREAMS)
            .map(|chunk| Monitor::new(generation, source, chunk, MAX_STREAMS * DEFAULT_MAX_PAYLOAD))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let budget = MAX_STREAMS * DEFAULT_MAX_PAYLOAD;
        let extended = Monitor::new(generation, source, &extended, budget).ok()?;
        let catalog = Arc::new(catalog);
        log.0.lock().unwrap_or_else(|e| e.into_inner()).catalog = catalog.clone();
        Some(Self {
            generation,
            source,
            monitors,
            extended,
            custom: None,
            log,
            catalog,
            loss: 0,
            previous: None,
            tracker: Tracker::default(),
            listener: None,
        })
    }
    /// Reports every exchange that is over to `listener`.
    #[must_use]
    pub fn with_listener(mut self, listener: Listener) -> Self {
        self.listener = Some(listener);
        self
    }
    fn reset(&mut self) {
        self.tracker.clear();
        for monitor in self
            .monitors
            .iter_mut()
            .chain([&mut self.extended])
            .chain(self.custom.iter_mut().map(|(_, m)| m))
        {
            let _ = monitor.notify_loss(self.generation, |_| {});
        }
    }
    pub fn note_loss(&mut self, total: u64) {
        if total > self.loss {
            self.loss = total;
            self.reset();
        }
    }
    pub fn observe(&mut self, events: &[Observed<CanFrame>], now: Duration) {
        let custom = {
            let h = self.log.0.lock().unwrap_or_else(|e| e.into_inner());
            self.catalog = h.catalog.clone();
            h.custom
        };
        if self.custom.as_ref().map(|(r, _)| *r) != custom {
            if let Some((old, _)) = self.custom.take() {
                self.tracker.drop_route(old);
            }
            self.custom = custom.and_then(|r| {
                Monitor::new(
                    self.generation,
                    self.source,
                    &streams(r).collect::<Vec<_>>(),
                    4 * DEFAULT_MAX_PAYLOAD,
                )
                .ok()
                .map(|m| (r, m))
            });
        }
        for event in events {
            if event.id.source != self.source
                || self.previous.is_some_and(|p| event.id.sequence <= p)
            {
                self.reset();
                continue;
            }
            if self
                .previous
                .is_some_and(|p| p.checked_add(1) != Some(event.id.sequence))
            {
                self.tracker.clear();
            }
            self.previous = Some(event.id.sequence);
            let id = event.value.id();
            let usual = Route::usual(event.channel, id);
            if usual.is_some()
                && id.is_extended()
                && !self.extended.follows(event.channel, event.direction, id)
            {
                // Without a free stream the frames keep their own names only.
                let _ = self
                    .extended
                    .add(stream(event.channel, event.direction, id));
            }
            let endpoint = usual.or_else(|| {
                custom
                    .filter(|r| r.channel == event.channel && (id == r.request || id == r.response))
            });
            for monitor in self
                .monitors
                .iter_mut()
                .chain([&mut self.extended])
                .chain(self.custom.iter_mut().map(|(_, m)| m))
            {
                let result = monitor.observe(self.generation, event, now, |notice| {
                    let Some(route) = endpoint else {
                        // Only a single frame can address all ECUs.
                        if let Notice::Frame {
                            current,
                            first: Some(first),
                            result: Ok(Outcome::Complete { data, .. }),
                            ..
                        } = notice
                        {
                            if first.id == current.id && functional(id) {
                                self.tracker.functional(event, data, now);
                            }
                        }
                        return;
                    };
                    match notice {
                        Notice::Reset { .. } | Notice::Frame { result: Err(_), .. } => {
                            self.tracker.drop_route(route)
                        }
                        Notice::Frame {
                            current,
                            first,
                            result: Ok(outcome),
                            ..
                        } => {
                            self.tracker.frame(route, event, first.map(|p| p.id), now);
                            if let (Some(first), Outcome::Complete { data, .. }) = (first, outcome)
                            {
                                if first.id != current.id || usual.is_none() {
                                    let stage = if first.id == current.id {
                                        Stage::Single
                                    } else {
                                        Stage::Complete
                                    };
                                    if let Some(label) = payload(data, id == route.response, stage)
                                    {
                                        self.log.insert((current.id, event.channel), label);
                                    }
                                }
                                if let Some(done) = self.tracker.complete(
                                    route,
                                    event,
                                    first.timestamp,
                                    data,
                                    now,
                                    &self.catalog,
                                ) {
                                    report(&self.log, &mut self.listener, done, Some(data));
                                }
                            }
                        }
                    }
                });
                if result.is_err() {
                    self.tracker.clear();
                    let _ = monitor.notify_loss(self.generation, |_| {});
                }
            }
            self.report_unanswered();
        }
    }
    /// Ends requests that waited too long for an answer. Call it regularly,
    /// after all frames that arrived before `now` were observed.
    pub fn tick(&mut self, now: Duration) {
        self.tracker.expire(now);
        self.report_unanswered();
    }
    fn report_unanswered(&mut self) {
        for done in self.tracker.take_unanswered() {
            report(&self.log, &mut self.listener, done, None);
        }
    }
}

fn report(
    log: &Completions,
    listener: &mut Option<Listener>,
    done: Finished,
    response: Option<&[u8]>,
) {
    if let Some(listener) = listener {
        listener(&Completed {
            exchange: &done.exchange,
            service: done.service,
            request: done.request.as_deref(),
            response: response.filter(|_| done.request.is_some()),
            timestamp: done.timestamp,
        });
    }
    log.publish(done.exchange);
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        ingest::{BatchBudget, IngestConfig},
        session::{CaptureSession, FlushClock, SessionConfig},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
    };

    type Seen = (u32, u32, u8, Option<(Vec<u8>, Option<Vec<u8>>)>, u64);

    /// What a listener gets for frames that arrive 1 ns apart from 1 on:
    /// request and response identifier, service, payloads and time.
    fn listened(frames: &[(u32, &[u8])]) -> (Vec<Seen>, Completions) {
        let frames: Vec<_> = frames.iter().map(|(id, data)| (0, *id, *data)).collect();
        delivered(&frames, 0)
    }

    /// [`listened`] for frames that are delivered at the given milliseconds,
    /// until `end`.
    fn delivered(frames: &[(u64, u32, &[u8])], end: u64) -> (Vec<Seen>, Completions) {
        let source = SourceId::new(1);
        let channel = ChannelId::new(0);
        let session = CaptureSession::start(
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 1).unwrap(),
                flush_after: Duration::from_millis(15),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(4096),
            &[source],
        )
        .unwrap();
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let sink = Arc::clone(&seen);
        let log = Completions::default();
        let mut collector = Collector::new(
            session.input().generation(),
            source,
            [channel].into_iter(),
            log.clone(),
        )
        .unwrap()
        .with_listener(Box::new(move |completed| {
            sink.lock().unwrap().push((
                completed.exchange.route.request.raw(),
                completed.exchange.route.response.raw(),
                completed.service,
                completed
                    .request
                    .map(|request| (request.to_vec(), completed.response.map(<[u8]>::to_vec))),
                completed.timestamp.ticks,
            ));
        }));
        let events: Vec<_> = (1..)
            .zip(frames)
            .map(|(sequence, (at, id, data))| {
                (
                    Duration::from_millis(*at),
                    Observed {
                        id: RawEventId { source, sequence },
                        channel,
                        timestamp: EventTimestamp::new(
                            sequence,
                            ClockDomainId::new(1),
                            TimestampResolution::new(1, 1).unwrap(),
                            TimestampOrigin::Synthetic,
                            TimestampQuality::Uncorrelated,
                        ),
                        direction: EventDirection::Rx,
                        value: CanFrame::new(
                            u16::try_from(*id)
                                .map_or_else(|_| CanId::extended(*id), CanId::standard)
                                .unwrap(),
                            CanFrameFlags::CLASSIC,
                            data.len() as u8,
                            data,
                        )
                        .unwrap(),
                    },
                )
            })
            .collect();
        for (now, event) in events {
            collector.tick(now);
            collector.observe(&[event], now);
        }
        collector.tick(Duration::from_millis(end));
        session.stop();
        let seen = std::mem::take(&mut *seen.lock().unwrap());
        (seen, log)
    }

    fn bytes(request: &[u8], response: &[u8]) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
        Some((request.to_vec(), Some(response.to_vec())))
    }

    #[test]
    fn a_listener_gets_the_payloads_except_secrets() {
        let (seen, log) = listened(&[
            (0x7e0, &[3, 0x22, 0xf1, 0x90]),
            (0x7e8, &[0x10, 9, 0x62, 0xf1, 0x90, 1, 2, 3]),
            (0x7e0, &[0x30, 0, 0]),
            (0x7e8, &[0x21, 4, 5, 6]),
            (0x7e0, &[2, 0x27, 1]),
            (0x7e8, &[4, 0x67, 1, 0xaa, 0xbb]),
            (0x7e0, &[2, 0x10, 3]),
            (0x7e8, &[3, 0x7f, 0x10, 0x78]),
            (0x7e8, &[3, 0x7f, 0x10, 0x22]),
            // The block counter is no sub-function: 0x81 must not match 0x01.
            (0x7e0, &[3, 0x36, 0x81, 0xaa]),
            (0x7e8, &[2, 0x76, 0x01]),
            (0x7e8, &[2, 0x76, 0x81]),
            (0x7e0, &[1, 0x37]),
            (0x7e8, &[1, 0x77]),
            (0x7e0, &[2, 0x29, 8]),
            (0x7e8, &[3, 0x69, 8, 0]),
            (0x7e0, &[3, 0x28, 0x83, 1]),
        ]);
        let vin = bytes(&[0x22, 0xf1, 0x90], &[0x62, 0xf1, 0x90, 1, 2, 3, 4, 5, 6]);
        // The history keeps what a listener gets.
        let kept: Vec<_> = log
            .exchanges()
            .iter()
            .map(|exchange| {
                let messages = exchange.messages.as_ref()?;
                Some((messages.request.clone(), messages.response.clone()))
            })
            .collect();
        let heard: Vec<_> = seen.iter().map(|seen| seen.3.clone()).collect();
        assert_eq!(kept, heard);
        assert_eq!(
            seen,
            [
                (0x7e0, 0x7e8, 0x22, vin, 4),
                (0x7e0, 0x7e8, 0x27, None, 6),
                (
                    0x7e0,
                    0x7e8,
                    0x10,
                    bytes(&[0x10, 3], &[0x7f, 0x10, 0x22]),
                    9
                ),
                (
                    0x7e0,
                    0x7e8,
                    0x36,
                    bytes(&[0x36, 0x81, 0xaa], &[0x76, 0x81]),
                    12
                ),
                (0x7e0, 0x7e8, 0x37, bytes(&[0x37], &[0x77]), 14),
                (0x7e0, 0x7e8, 0x29, None, 16),
            ]
        );
    }

    #[test]
    fn every_ecu_answers_a_functional_request_for_itself() {
        let (seen, log) = listened(&[
            // To one ECU, still open when all are asked for the same.
            (0x7e1, &[3, 0x22, 0xf1, 0x95]),
            (0x7df, &[3, 0x22, 0xf1, 0x90]),
            (0x7e8, &[3, 0x7f, 0x22, 0x78]),
            (0x7e9, &[4, 0x62, 0xf1, 0x90, 1]),
            (0x7e9, &[4, 0x62, 0xf1, 0x95, 2]),
            // A keep-alive to all does not disturb open requests.
            (0x7e2, &[2, 0x11, 1]),
            (0x7df, &[2, 0x3e, 0x80]),
            (0x7ea, &[2, 0x51, 1]),
            (0x7e8, &[4, 0x62, 0xf1, 0x90, 3]),
            (0x7df, &[2, 0x3e, 0]),
            (0x7eb, &[4, 0x62, 0xf1, 0x90, 4]),
            // A request to all has one frame; this is something else.
            (0x7df, &[0x10, 9, 0x22, 0xf1, 0x90, 0xf1, 0x91, 0xf1]),
        ]);
        let vin = &[0x22, 0xf1, 0x90];
        assert_eq!(
            seen,
            [
                (0x7df, 0x7e9, 0x22, bytes(vin, &[0x62, 0xf1, 0x90, 1]), 4),
                (
                    0x7e1,
                    0x7e9,
                    0x22,
                    bytes(&[0x22, 0xf1, 0x95], &[0x62, 0xf1, 0x95, 2]),
                    5
                ),
                (0x7e2, 0x7ea, 0x11, bytes(&[0x11, 1], &[0x51, 1]), 8),
                (0x7df, 0x7e8, 0x22, bytes(vin, &[0x62, 0xf1, 0x90, 3]), 9),
            ]
        );
        let recent = log.recent(ChannelId::new(0));
        assert_eq!(recent.len(), 4);
        assert_eq!((recent[0].elapsed_ns, recent[0].pending), (Some(7), 1));
        assert_eq!((recent[3].elapsed_ns, recent[3].pending), (Some(2), 0));
        assert_eq!(
            recent[3]
                .frames
                .iter()
                .map(|id| id.sequence)
                .collect::<Vec<_>>(),
            [2, 4]
        );
    }

    #[test]
    fn usual_29_bit_identifiers_need_no_setup() {
        let vin = &[0x22, 0xf1, 0x90];
        let (seen, log) = listened(&[
            (0x18da_10f1, &[3, 0x22, 0xf1, 0x90]),
            (0x18da_f110, &[0x10, 9, 0x62, 0xf1, 0x90, 1, 2, 3]),
            (0x18da_10f1, &[0x30, 0, 0]),
            // Another ECU in between, and one that starts with a rest.
            (0x18da_28f1, &[2, 0x3e, 0]),
            (0x18da_f133, &[0x21, 1, 2, 3]),
            (0x18da_f110, &[0x21, 4, 5, 6]),
            (0x18da_f128, &[2, 0x7e, 0]),
            // To all: ISO 15765-4 has one identifier for each size.
            (0x7df, &[2, 0x3e, 0]),
            (0x18db_33f1, &[3, 0x22, 0xf1, 0x90]),
            (0x18da_f1fe, &[4, 0x62, 0xf1, 0x90, 1]),
            (0x18da_f128, &[3, 0x7f, 0x22, 0x31]),
            (0x18da_f128, &[4, 0x62, 0xf1, 0x90, 1]),
            (0x7e8, &[2, 0x7e, 0]),
            // Another tester address is no usual one.
            (0x18da_10f9, &[2, 0x3e, 0]),
            (0x18da_f910, &[2, 0x7e, 0]),
        ]);
        assert_eq!(
            seen,
            [
                (
                    0x18da_10f1,
                    0x18da_f110,
                    0x22,
                    bytes(vin, &[0x62, 0xf1, 0x90, 1, 2, 3, 4, 5, 6]),
                    6
                ),
                (
                    0x18da_28f1,
                    0x18da_f128,
                    0x3e,
                    bytes(&[0x3e, 0], &[0x7e, 0]),
                    7
                ),
                (
                    0x18db_33f1,
                    0x18da_f1fe,
                    0x22,
                    bytes(vin, &[0x62, 0xf1, 0x90, 1]),
                    10
                ),
                (
                    0x18db_33f1,
                    0x18da_f128,
                    0x22,
                    bytes(vin, &[0x7f, 0x22, 0x31]),
                    11
                ),
                (0x7df, 0x7e8, 0x3e, bytes(&[0x3e, 0], &[0x7e, 0]), 13),
            ]
        );
        assert_eq!(log.recent(ChannelId::new(0)).len(), 5);
    }

    /// Requests that ended without an answer, in the form of [`listened`].
    fn silent(seen: Vec<Seen>) -> Vec<(u32, u32, u8, u64)> {
        seen.into_iter()
            .filter(|seen| !matches!(seen.3, Some((_, Some(_)))))
            .map(|(request, response, service, _, time)| (request, response, service, time))
            .collect()
    }

    #[test]
    fn the_oldest_exchanges_make_room_for_new_ones() {
        let (_, log) = listened(&[(0x7e0, &[2, 0x3e, 0]), (0x7e8, &[2, 0x7e, 0])]);
        let first = log.exchanges().remove(0);
        let source = first.frames[0].source;
        let exchange = |from: u64| Exchange {
            route: first.route,
            request: first.request,
            result: first.result,
            pending: 0,
            first_response_ns: None,
            elapsed_ns: None,
            value: None,
            messages: None,
            frames: (from..from + 4)
                .map(|sequence| RawEventId { source, sequence })
                .collect(),
            omitted: 0,
        };
        let published = log.published();
        log.publish_within(exchange(100), 8);
        // Two and four frames fit, not four more.
        assert_eq!(log.exchanges().len(), 2);
        log.publish_within(exchange(200), 8);
        let kept: Vec<_> = log
            .exchanges()
            .iter()
            .map(|exchange| exchange.frames[0].sequence)
            .collect();
        assert_eq!(kept, [100, 200]);
        assert_eq!(log.published(), published + 2);
        log.forget();
        assert!(log.exchanges().is_empty());
        assert_ne!(log.published(), published + 2);
    }

    #[test]
    fn a_request_without_an_answer_ends_with_the_next_one() {
        let (seen, log) = listened(&[
            (0x7e0, &[3, 0x22, 0xf1, 0x90]),
            // Neither a keep-alive nor another ECU ends the wait.
            (0x7e0, &[2, 0x3e, 0x80]),
            (0x7e1, &[2, 0x10, 3]),
            (0x7e9, &[3, 0x7f, 0x10, 0x78]),
            (0x7e0, &[2, 0x3e, 0]),
            // The ECU may have answered in a way unknown here.
            (0x7e8, &[2, 0x7e, 1]),
            // No answer is due if this one succeeds.
            (0x7e0, &[2, 0x10, 0x83]),
            // The final answer after "response pending" is due.
            (0x7e1, &[2, 0x27, 1]),
            (0x7e0, &[2, 0x11, 1]),
            (0x7e1, &[2, 0x11, 1]),
        ]);
        assert_eq!(
            silent(seen),
            [
                (0x7e0, 0x7e8, 0x22, 1),
                (0x7e1, 0x7e9, 0x10, 3),
                (0x7e1, 0x7e9, 0x27, 8),
            ]
        );
        let recent = log.recent(ChannelId::new(0));
        assert!(recent.iter().all(|x| x.result.is_none()));
        assert_eq!(
            (recent[1].pending, recent[1].first_response_ns),
            (1, Some(1))
        );
        assert_eq!(recent[1].elapsed_ns, None);
        assert_eq!(
            crate::observer::summary(&recent[1]),
            "ECU 0x7E9 · No final answer · 1 pending"
        );
        assert_eq!(
            crate::observer::summary(&recent[2]),
            "ECU 0x7E8 · No answer"
        );
    }

    #[test]
    fn a_request_to_all_ecus_is_unanswered_only_if_nobody_reacts() {
        let (seen, log) = listened(&[
            (0x7df, &[2, 0x3e, 0]),
            (0x7df, &[3, 0x22, 0xf1, 0x90]),
            (0x7ea, &[4, 0x62, 0xf1, 0x90, 1]),
            (0x18db_33f1, &[3, 0x22, 0xf1, 0x90]),
            (0x18da_f110, &[3, 0x7f, 0x22, 0x78]),
            (0x18db_33f1, &[2, 0x3e, 0]),
            (0x7df, &[2, 0x10, 0x83]),
            (0x7df, &[2, 0x3e, 0]),
        ]);
        assert_eq!(
            silent(seen),
            [(0x7df, 0x7df, 0x3e, 1), (0x18db_33f1, 0x18da_f110, 0x22, 4),]
        );
        let first = log.recent(ChannelId::new(0)).pop().unwrap();
        assert_eq!(crate::observer::summary(&first), "All ECUs · No answer");
    }

    #[test]
    fn an_answer_survives_a_keep_alive_and_a_slow_transfer() {
        let (seen, _) = listened(&[
            (0x7e0, &[3, 0x22, 0xf1, 0x90]),
            (0x7e8, &[0x10, 9, 0x62, 0xf1, 0x90, 1, 2, 3]),
            (0x7e0, &[0x30, 0, 0]),
            (0x7e0, &[2, 0x3e, 0x80]),
            (0x7e8, &[0x21, 4, 5, 6]),
        ]);
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].4, 5);
    }

    #[test]
    fn silence_ends_a_request_after_five_seconds() {
        let request: &[u8] = &[3, 0x22, 0xf1, 0x90];
        for (end, expected) in [(4_999, 0), (5_000, 2)] {
            let (seen, _) = delivered(&[(0, 0x7e0, request), (0, 0x7df, request)], end);
            assert_eq!(silent(seen).len(), expected);
        }
        // "Response pending" starts a wait of its own.
        let pending: &[u8] = &[3, 0x7f, 0x22, 0x78];
        for id in [0x7e0, 0x7df] {
            let frames = [(0, id, request), (4_000, 0x7e8, pending)];
            assert!(silent(delivered(&frames, 8_999).0).is_empty());
            assert_eq!(silent(delivered(&frames, 9_000).0), [(id, 0x7e8, 0x22, 1)]);
        }
        // After the end an answer changes nothing.
        let answer: &[u8] = &[4, 0x62, 0xf1, 0x90, 1];
        let (seen, _) = delivered(&[(0, 0x7e0, request), (6_000, 0x7e8, answer)], 20_000);
        assert_eq!(seen.len(), 1);
        assert_eq!(silent(seen).len(), 1);
    }

    #[test]
    fn an_answer_may_take_longer_than_the_wait_for_it() {
        for id in [0x7e0, 0x7df] {
            let mut frames: Vec<(u64, u32, &[u8])> = vec![
                (0, id, &[3, 0x22, 0xf1, 0x90]),
                (900, 0x7e8, &[0x10, 53, 0x62, 0xf1, 0x90, 1, 2, 3]),
            ];
            let rest: Vec<_> = (1..=7).map(|n| [0x20 | n, 0, 0, 0, 0, 0, 0, 0]).collect();
            for (at, data) in (2..).zip(&rest) {
                frames.push((at * 900, 0x7e8, data));
            }
            let (seen, _) = delivered(&frames, 20_000);
            assert_eq!(seen.len(), 1);
            assert_eq!((seen[0].0, seen[0].4), (id, 9));
        }
    }

    #[test]
    fn more_29_bit_identifiers_than_streams_do_no_harm() {
        let mut frames: Vec<(u32, &[u8])> = Vec::new();
        for ecu in 0..=0xff {
            frames.push((0x18da_00f1 | ecu << 8, &[2, 0x3e, 0]));
            frames.push((0x18da_f100 | ecu, &[2, 0x7e, 0]));
        }
        frames.push((0x7e0, &[2, 0x3e, 0]));
        frames.push((0x7e8, &[2, 0x7e, 0]));
        let (seen, _) = listened(&frames);
        // Two streams wait for requests to all ECUs, two serve each ECU.
        assert_eq!(seen.len(), (MAX_STREAMS - 2) / 2 + 1);
        assert_eq!(seen[62].1, 0x18da_f13e);
        assert_eq!(seen[63].1, 0x7e8);
    }

    #[test]
    fn completion_requires_an_unbroken_stream_on_the_same_channel() {
        let source = SourceId::new(1);
        let channel = ChannelId::new(0);
        let session = CaptureSession::start(
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 1).unwrap(),
                flush_after: Duration::from_millis(15),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(4096),
            &[source],
        )
        .unwrap();
        let log = Completions::default();
        let mut collector = Collector::new(
            session.input().generation(),
            source,
            (0..8).map(ChannelId::new),
            log.clone(),
        )
        .unwrap();
        let event = |sequence, data: &[u8]| Observed {
            id: RawEventId { source, sequence },
            channel,
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x7e8).unwrap(),
                CanFrameFlags::CLASSIC,
                data.len() as u8,
                data,
            )
            .unwrap(),
        };
        let start = |seq| event(seq, &[0x10, 9, 0x62, 0xf1, 0x90, 1, 2, 3]);
        let end = |seq| event(seq, &[0x21, 4, 5, 6]);
        let mut other = end(2);
        other.channel = ChannelId::new(1);
        collector.observe(&[start(1), other, end(3)], Duration::ZERO);
        assert!(log.get(&other).is_none());
        assert_eq!(
            log.get(&end(3)).unwrap().to_string(),
            "UDS ReadDataByIdentifier response DID 0xF190 (ISO-TP complete)"
        );
        collector.observe(&[start(4)], Duration::ZERO);
        collector.note_loss(1);
        collector.observe(&[end(5), start(6), end(8), start(9)], Duration::ZERO);
        collector.observe(&[end(10)], Duration::from_secs(1));
        for seq in [5, 8, 10] {
            assert!(log.get(&end(seq)).is_none());
        }
        let mut last_channel = [start(11), end(12)];
        for event in &mut last_channel {
            event.channel = ChannelId::new(7);
        }
        collector.observe(&last_channel, Duration::from_secs(2));
        assert!(log.get(&last_channel[1]).is_some());
        let request = |seq| Observed {
            value: CanFrame::new(
                CanId::standard(0x7e0).unwrap(),
                CanFrameFlags::CLASSIC,
                4,
                &[3, 0x22, 0xf1, 0x95],
            )
            .unwrap(),
            ..event(seq, &[])
        };
        let answer = |seq| event(seq, &[5, 0x62, 0xf1, 0x95, 0x41, 0x42]);
        let now = Duration::from_secs(3);
        collector.observe(
            &[
                request(13),
                event(14, &[3, 0x7f, 0x22, 0x78]),
                event(15, &[4, 0x62, 0xf1, 0x90, 1]),
                answer(16),
            ],
            now,
        );
        let x = log.exchange(&request(13)).unwrap();
        assert_eq!(x.first_response_ns, Some(1));
        assert_eq!(x.elapsed_ns, Some(3));
        assert_eq!(x.pending, 1);
        assert_eq!(x.value.as_deref(), Some("Software version · AB"));
        assert_eq!(
            x.frames.iter().map(|id| id.sequence).collect::<Vec<_>>(),
            [13, 14, 16]
        );
        collector.observe(&[request(17), answer(19)], now);
        assert!(log.exchange(&answer(19)).is_none());
        collector.observe(&[request(20)], now);
        collector.note_loss(2);
        collector.observe(&[answer(21)], now);
        assert!(log.exchange(&answer(21)).is_none());
        let custom = Route {
            channel,
            request: CanId::extended(0x18da_10f9).unwrap(),
            response: CanId::extended(0x18da_f910).unwrap(),
        };
        // Usual identifiers have their fixed partner.
        for (extended, request) in [(true, 0x18da_10f1), (true, 0x18db_33f1), (false, 0x7e1)] {
            let request = if extended {
                CanId::extended(request)
            } else {
                CanId::standard(request as u16)
            };
            assert!(!log.configure(Route {
                request: request.unwrap(),
                ..custom
            }));
        }
        assert!(log.configure(custom));
        let probe = CanFrame::new(
            custom.request,
            CanFrameFlags::CLASSIC,
            8,
            &[3, 0x19, 1, 0xff, 0, 0, 0, 0],
        )
        .unwrap();
        let reply = Observed {
            value: CanFrame::new(
                custom.response,
                CanFrameFlags::CLASSIC,
                7,
                &[6, 0x59, 1, 0xff, 1, 0, 3],
            )
            .unwrap(),
            ..event(23, &[])
        };
        collector.observe(
            &[
                Observed {
                    value: probe,
                    ..event(22, &[])
                },
                reply,
            ],
            now,
        );
        assert_eq!(
            log.exchange(&reply).unwrap().value.as_deref(),
            Some("3 DTCs")
        );
        assert!(log.describe("F195", "Revision"));
        assert!(!log.describe("xyz", "Invalid"));
        collector.observe(&[request(24), answer(25)], now);
        assert_eq!(
            log.exchange(&answer(25)).unwrap().value.as_deref(),
            Some("Revision · AB")
        );
        session.stop();
    }
}
