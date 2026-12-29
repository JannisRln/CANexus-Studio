//! Opt-in project scripts during offline replay (DEV-042, REQ-SCR-014,
//! DEV-DEC-118).
//!
//! While the user has enabled "Run scripts during replay" (off by default),
//! the replay worker owns a capture session without any device and submits the
//! replayed frames to it. Scripts bind to that session as they bind to a
//! measurement, so the script API is the same.
//!
//! Replay is virtual: no channel has a transmit endpoint and the transmit
//! queue is closed, so a script cannot send.
//!
//! The events of protocol modules come from collectors of their own, which see
//! the same frames. Recorded XCP measurements are handed over decoded.
//!
//! A replay can be much faster than a script. [`ReplayScripts::ready`] holds
//! the next frames back until every script has nearly read what it asks
//! for, so a run gives the same events at every speed. A script
//! that reads nothing for [`HOLD_LIMIT`] no longer holds the replay; its loss
//! is then counted as in a measurement.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, ClientHandle, Command, Origin, Permission, Reply, Scope, SessionHandle,
        SERVICE_VERSION,
    },
    can::{bus_event::CanBusEvent, CanFrame},
    event::{ChannelId, Observed},
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    measurement::xcp::XcpBatch,
    recording::reader::RecordedFrame,
    script_engine::MAX_SCRIPT_SESSIONS,
    script_ipc::{ScriptList, ScriptStatus, MAX_SCRIPT_CAN_CHANNELS},
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, Generation, SessionConfig, SubscriptionId,
    },
};
use canexus_plugin_canopen::observer::{Networks, Recognizer};

use crate::{
    capture::SOURCE,
    replay_bus::ReplayBus,
    script_modules::{uds_listener, CanopenEvents},
    script_tx::ScriptTxQueue,
    service_link::{LiveService, ScriptPort, SharedService},
    signal_store::SignalFeed,
    uds_capture::{Collector, Completions},
};

/// Frames per published batch.
const BATCH_EVENTS: usize = 64;
/// Frames that may wait for a script when the next ones are submitted. Each
/// waiting batch holds at least one, so the queue has room for one more poll.
const WAITING_FRAMES: usize = 32;
/// Protocol events that may wait for a script. The host keeps 1024, and one
/// frame seldom ends more than one exchange.
const WAITING_EVENTS: u64 = 256;
/// Measured values that may wait for a script; the host keeps 65 536.
const WAITING_VALUES: u64 = 16 * 1024;
/// State changes that may wait for a script; the host keeps 256.
const WAITING_STATES: u64 = 32;
/// Longest wait for the store to compute the signals of one step.
const COMPUTED_WAIT: Duration = Duration::from_secs(1);
/// Batches one script channel may have waiting.
const QUEUE_BATCHES: usize =
    WAITING_FRAMES + crate::offline_source::POLL_BATCH.div_ceil(BATCH_EVENTS) + 2;
/// Longest time the replay waits for a script that takes no frames.
const HOLD_LIMIT: Duration = Duration::from_secs(1);

/// The published session of the replay for scripts.
pub(crate) type ReplayLive = Arc<Mutex<Option<LiveService>>>;

/// Script session owned by the replay worker.
pub(crate) struct ReplayScripts {
    enabled: Arc<AtomicBool>,
    live: ReplayLive,
    /// Channels of the recording, as numbered in the Trace.
    channels: Vec<u32>,
    bus: ReplayBus,
    runtime: Option<Runtime>,
    /// The session could not be started; tried again after switching off.
    failed: bool,
}

struct Runtime {
    service: SharedService,
    session: SessionHandle,
    status: Arc<ScriptStatus>,
    protocols: Protocols,
    /// The store that computes signals for the scripts.
    signals: Option<SignalFeed>,
    /// It read frames that are not played for the scripts.
    skipped: bool,
    /// Time of the last frame.
    last_ns: u64,
    /// What holds the replay: how far it was read and since when no further.
    holds: HashMap<Reader, (u64, Instant)>,
}

/// One queue or list a script reads.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Reader {
    Frames(SubscriptionId),
    List(ClientHandle, ScriptList),
}

/// Recognizes exchanges and node states for `canexus.on_uds` and
/// `canexus.on_canopen_…` in the replayed frames.
struct Protocols {
    networks: Networks,
    recognizer: Recognizer,
    canopen: CanopenEvents,
    uds: Option<Collector>,
    /// Gap-free number of the next frame; a loss skips one.
    next: u64,
    losses: u64,
}

impl Protocols {
    fn new(generation: Generation, channels: &[u32], status: &Arc<ScriptStatus>) -> Self {
        let channels = channels.iter().copied().map(ChannelId::new);
        Self {
            networks: Networks::default(),
            recognizer: Recognizer::default(),
            canopen: CanopenEvents::new(status),
            uds: Collector::new(generation, SOURCE, channels, Completions::default())
                .map(|collector| collector.with_listener(uds_listener(status))),
            next: 0,
            losses: 0,
        }
    }

    /// Frames are missing before the next one.
    fn note_gap(&mut self) {
        self.next += 1;
        self.losses += 1;
        self.recognizer.interrupt(&self.networks);
        if let Some(uds) = &mut self.uds {
            uds.note_loss(self.losses);
        }
    }

    fn observe(&mut self, mut event: Observed<CanFrame>, timeline_ns: u64) {
        event.id.sequence = self.next;
        self.next += 1;
        let events = std::slice::from_ref(&event);
        self.recognizer.observe(&self.networks, events);
        self.canopen.observe(&self.networks, events);
        if let Some(uds) = &mut self.uds {
            let now = Duration::from_nanos(timeline_ns);
            uds.tick(now);
            uds.observe(events, now);
        }
    }
}

impl ReplayScripts {
    /// A runtime for the channels of a recording with its shared switch
    /// (initially off) and the slot scripts find the session in.
    pub(crate) fn new(channels: Vec<u32>) -> (Self, ReplayLive, Arc<AtomicBool>) {
        let enabled = Arc::new(AtomicBool::new(false));
        let live = ReplayLive::default();
        let scripts = Self {
            enabled: Arc::clone(&enabled),
            live: Arc::clone(&live),
            channels,
            bus: ReplayBus::default(),
            runtime: None,
            failed: false,
        };
        (scripts, live, enabled)
    }

    fn publish(&self, live: Option<LiveService>) {
        *self.live.lock().unwrap_or_else(PoisonError::into_inner) = live;
    }

    /// Starts or ends the session after the switch changed.
    ///
    /// # Errors
    ///
    /// The session cannot be started; reported once per switch.
    ///
    /// Signals that scripts set go to `signals`, which counts the time from
    /// `first_ns` on.
    pub(crate) fn sync(
        &mut self,
        signals: Option<&SignalFeed>,
        first_ns: u64,
    ) -> Result<(), String> {
        if !self.enabled.load(Ordering::Acquire) {
            self.failed = false;
            if self.runtime.is_some() {
                self.publish(None);
                self.runtime = None;
            }
            return Ok(());
        }
        if self.runtime.is_some() || self.failed {
            return Ok(());
        }
        match Runtime::start(&self.channels) {
            Ok((mut runtime, live)) => {
                runtime.signals = signals.cloned();
                if let Some((feed, &channel)) = signals.zip(self.channels.first()) {
                    let channel = ChannelId::new(channel);
                    let status = &runtime.status;
                    status.set_signal_output(feed.clone(), SOURCE, channel, first_ns);
                }
                self.runtime = Some(runtime);
                self.bus.restart();
                self.publish(Some(live));
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    /// Sets the controller states the recording contains.
    pub(crate) fn set_bus(&mut self, bus: ReplayBus) {
        self.bus = bus;
    }

    /// Everything the replay will play has been fed.
    pub(crate) fn finish(&mut self) {
        if let Some(runtime) = &mut self.runtime {
            runtime.finish(&mut self.bus);
        }
    }

    /// Whether the scripts have room for the frames of one more poll.
    pub(crate) fn ready(&mut self, now: Instant) -> bool {
        self.runtime
            .as_mut()
            .is_none_or(|runtime| runtime.ready(now))
    }

    /// Call it before the signal store gets frames, `played` or only for the
    /// views.
    pub(crate) fn prepare(&mut self, played: bool) {
        if let Some(runtime) = &mut self.runtime {
            runtime.prepare(played);
        }
    }

    /// Submits replayed frames in replay order. Frames are missing before each
    /// index in `gaps`.
    pub(crate) fn feed(&mut self, frames: &[RecordedFrame], gaps: &[usize]) {
        if let Some(runtime) = &mut self.runtime {
            runtime.feed(frames, gaps, &self.channels, &mut self.bus);
        }
    }

    /// Hands over measured values decoded from the replayed frames.
    pub(crate) fn values(&self, batch: &XcpBatch) {
        if let Some(runtime) = &self.runtime {
            runtime.status.push_values(batch);
        }
    }

    /// The position of the replay moved: unfinished exchanges and node states
    /// are forgotten.
    pub(crate) fn jumped(&mut self) {
        if let Some(runtime) = &mut self.runtime {
            runtime.restart_protocols(&self.channels);
        }
        self.bus.restart();
    }
}

impl Drop for ReplayScripts {
    fn drop(&mut self) {
        self.publish(None);
    }
}

/// Tells scripts the error state a controller reported.
fn note_state(status: &ScriptStatus, event: &Observed<CanBusEvent>) {
    if let CanBusEvent::StateChange { state, .. } = event.value {
        status.set_channel(event.channel, state);
    }
}

impl Runtime {
    fn start(channels: &[u32]) -> Result<(Self, LiveService), String> {
        let ingest = IngestConfig::new(
            BATCH_EVENTS,
            QUEUE_BATCHES,
            MAX_SCRIPT_SESSIONS * MAX_SCRIPT_CAN_CHANNELS,
        )
        .expect("fixed ingest limits");
        let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(ingest)
            .map_err(|error| format!("Cannot size the script queue: {error:?}"))?;
        // Only a limit: every queue full, a batch in each script and one in
        // the making.
        let batches = ingest.max_consumers() * (QUEUE_BATCHES + 1) + 1;
        let mut service = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest,
                flush_after: Duration::from_millis(5),
                stop_grace: Duration::ZERO,
                clock: FlushClock::RealTime,
            },
            BatchBudget::new(batch_bytes * batches),
        );
        let failed = |error| format!("Cannot start scripts for the replay: {error:?}");
        let project = service.open_project(&[SOURCE]).map_err(failed)?;
        let client = service
            .connect(
                project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .map_err(failed)?;
        let provider = ProviderId::VirtualCan;
        service
            .grant(
                client,
                Scope::Project(project),
                Permission::StartCapture(provider),
            )
            .map_err(failed)?;
        let started = service.dispatch(
            client,
            SERVICE_VERSION,
            Command::StartCapture { project, provider },
        );
        service.disconnect(client);
        let Reply::Started(session) = started.map_err(failed)? else {
            return Err("Cannot start scripts for the replay: unexpected reply".into());
        };
        let service = SharedService::new(service);
        // Nothing takes requests from this queue, so it is closed at once.
        let transmit = Arc::new(ScriptTxQueue::new(mpsc::sync_channel(1).0));
        transmit.close();
        let status = Arc::clone(&transmit.status);
        status.restart_replay();
        let live = LiveService::new(&service, project, session, None)
            .with_scripts(ScriptPort {
                channels: channels.iter().map(|&channel| (channel, None)).collect(),
                status: Arc::clone(&transmit.status),
                transmit,
                queue_batches: QUEUE_BATCHES,
            })
            .for_replay();
        let runtime = Self {
            service,
            session,
            protocols: Protocols::new(session.generation(), channels, &status),
            status,
            signals: None,
            skipped: false,
            last_ns: 0,
            holds: HashMap::new(),
        };
        Ok((runtime, live))
    }

    fn ready(&mut self, now: Instant) -> bool {
        let status = match self.service.lock().capture(self.session) {
            Some(StartedProvider::Can(session)) => session.status(),
            _ => return true,
        };
        // A channel the script never reads holds nothing back.
        let frames = status
            .subscriptions
            .iter()
            .filter(|entry| entry.asked && entry.pending_events > WAITING_FRAMES as u64)
            .map(|entry| (Reader::Frames(entry.id), entry.received_events));
        let lists = self.status.backlogs().into_iter().filter(|entry| {
            entry.waiting
                > match entry.list {
                    ScriptList::Events => WAITING_EVENTS,
                    ScriptList::Values | ScriptList::Computed => WAITING_VALUES,
                    ScriptList::States => WAITING_STATES,
                }
        });
        let behind: HashMap<Reader, u64> = frames
            .chain(lists.map(|entry| (Reader::List(entry.client, entry.list), entry.position)))
            .collect();
        self.holds.retain(|reader, _| behind.contains_key(reader));
        let mut ready = true;
        for (reader, read) in behind {
            let (known, since) = self.holds.entry(reader).or_insert((read, now));
            if *known != read {
                (*known, *since) = (read, now);
            }
            ready &= now.duration_since(*since) >= HOLD_LIMIT;
        }
        ready
    }

    /// Whether scripts listen to computed signals, once the store has decoded
    /// all it got.
    fn computed(&self) -> bool {
        let signals = self.signals.as_ref();
        let signals = signals.filter(|_| self.status.reads_computed());
        signals.is_some_and(|signals| {
            signals.drain(COMPUTED_WAIT);
            true
        })
    }

    fn prepare(&mut self, played: bool) {
        if played && std::mem::take(&mut self.skipped) && self.computed() {
            self.status.discard_computed();
        }
        self.skipped |= !played;
    }

    fn restart_protocols(&mut self, channels: &[u32]) {
        self.last_ns = 0;
        self.protocols = Protocols::new(self.session.generation(), channels, &self.status);
        self.status.restart_replay();
    }

    fn finish(&self, bus: &mut ReplayBus) {
        bus.finish(self.last_ns, |event| note_state(&self.status, &event));
    }

    fn feed(
        &mut self,
        frames: &[RecordedFrame],
        gaps: &[usize],
        channels: &[u32],
        bus: &mut ReplayBus,
    ) {
        let input = match self.service.lock().capture(self.session) {
            Some(StartedProvider::Can(session)) => session.input(),
            _ => return,
        };
        let mut gaps = gaps.iter().copied().peekable();
        for (index, frame) in frames.iter().enumerate() {
            // A loop started again.
            if frame.timeline_ns < self.last_ns {
                self.finish(bus);
                self.restart_protocols(channels);
                bus.restart();
            }
            self.last_ns = frame.timeline_ns;
            if gaps.next_if_eq(&index).is_some() {
                self.protocols.note_gap();
            }
            let mut event: Observed<CanFrame> = frame.observed;
            // Channels are numbered across all sources of a recording.
            event.id.source = SOURCE;
            bus.observe(
                event.timestamp,
                frame.timeline_ns,
                |channel, state| self.status.set_channel(channel, state),
                |event| note_state(&self.status, &event),
            );
            self.status.announce_replay_frame(
                event.channel,
                frame.timeline_ns,
                event.timestamp.elapsed_ns(),
            );
            // A full budget is counted as a rejection by the session.
            let _ = input.submit(self.session.generation(), event);
            // Without a script nothing listens.
            if self.status.has_listeners() {
                self.protocols.observe(event, frame.timeline_ns);
            }
            self.status.set_replay_position(frame.timeline_ns);
        }
        // Before the store can start again, and before `ready` counts them.
        if self.computed() {
            self.status.collect_computed();
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // Ends waiting reads, so scripts see the end of the session.
        let _ = self.service.lock().stop_capture(self.session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{app_service::ErrorKind, session::Subscription};
    use std::thread;

    fn frames(from: u64, count: u64) -> Vec<RecordedFrame> {
        (from..from + count)
            .map(|index| RecordedFrame {
                observed: crate::recording_fixtures::frame(index),
                original_provenance: None,
                timeline_ns: index * crate::recording_fixtures::STEP_NS,
                offset: 0,
            })
            .collect()
    }

    fn enabled() -> (ReplayScripts, ReplayLive, Arc<AtomicBool>) {
        let (mut scripts, live, switch) = ReplayScripts::new(vec![0, 1]);
        switch.store(true, Ordering::Release);
        scripts.sync(None, 0).unwrap();
        (scripts, live, switch)
    }

    fn subscribe(scripts: &ReplayScripts) -> Subscription {
        let runtime = scripts.runtime.as_ref().unwrap();
        let service = runtime.service.lock();
        let Some(StartedProvider::Can(session)) = service.capture(runtime.session) else {
            panic!("no session");
        };
        session.subscribe(SOURCE, QUEUE_BATCHES).unwrap()
    }

    fn take(subscription: &Subscription, sequences: &mut Vec<u64>) {
        while let Ok(batch) = subscription.recv_timeout(Duration::from_millis(20)) {
            sequences.extend(batch.batch.events().iter().map(|event| event.id.sequence));
        }
    }

    #[test]
    fn the_session_exists_only_while_switched_on_and_cannot_send() {
        let (mut scripts, live, switch) = ReplayScripts::new(vec![0, 1]);
        scripts.sync(None, 0).unwrap();
        scripts.feed(&frames(0, 3), &[]);
        assert!(live.lock().unwrap().is_none());
        assert!(scripts.ready(Instant::now()));
        switch.store(true, Ordering::Release);
        scripts.sync(None, 0).unwrap();
        let session = live.lock().unwrap().clone().unwrap();
        assert!(session.is_alive() && session.replay);
        assert_eq!(session.virtual_endpoint, None);
        let access = session
            .script_access(
                Instant::now() + Duration::from_secs(5),
                &crate::service_link::ScriptChannels::default(),
            )
            .unwrap();
        assert_eq!(access.can_channels.len(), 2);
        assert!(access.can_channels.iter().all(|c| c.transmit.is_none()));
        drop(access);
        switch.store(false, Ordering::Release);
        scripts.sync(None, 0).unwrap();
        assert!(live.lock().unwrap().is_none());
        assert_eq!(session.with(|_| ()), Err(ErrorKind::StaleHandle));
    }

    #[test]
    fn closing_the_replay_ends_the_session() {
        let (scripts, live, _switch) = enabled();
        let session = live.lock().unwrap().clone().unwrap();
        drop(scripts);
        assert!(live.lock().unwrap().is_none());
        assert!(!session.is_alive());
    }

    #[test]
    fn a_slow_reader_gets_every_frame_at_full_speed() {
        const POLLS: u64 = 40;
        let batch = crate::offline_source::POLL_BATCH as u64;
        let (mut scripts, _live, _switch) = enabled();
        let subscription = subscribe(&scripts);
        // The reader has asked before the replay starts, as run() does.
        assert!(subscription.recv_timeout(Duration::ZERO).is_err());
        let reader = thread::spawn(move || {
            let mut sequences = Vec::new();
            while (sequences.len() as u64) < POLLS * batch {
                let next = subscription.recv_timeout(Duration::from_secs(5)).unwrap();
                sequences.extend(next.batch.events().iter().map(|event| event.id.sequence));
                thread::sleep(Duration::from_micros(300));
            }
            (sequences, subscription.status().unwrap().overflow_events)
        });
        for poll in 0..POLLS {
            while !scripts.ready(Instant::now()) {
                thread::sleep(Duration::from_millis(1));
            }
            scripts.feed(&frames(poll * batch, batch), &[]);
        }
        let (sequences, lost) = reader.join().unwrap();
        assert_eq!(lost, 0);
        assert!(sequences.iter().copied().eq(0..POLLS * batch));
    }

    #[test]
    fn a_stuck_reader_holds_the_replay_only_for_a_while() {
        let (mut scripts, _live, _switch) = enabled();
        let unread = subscribe(&scripts);
        let stuck = subscribe(&scripts);
        assert!(stuck.recv_timeout(Duration::ZERO).is_err());
        let now = Instant::now();
        assert!(scripts.ready(now));
        scripts.feed(&frames(0, 512), &[]);
        assert!(!scripts.ready(now));
        assert!(!scripts.ready(now + HOLD_LIMIT / 2));
        assert!(scripts.ready(now + HOLD_LIMIT));
        // Taking frames again makes it count again.
        assert!(stuck.recv_timeout(Duration::ZERO).is_ok());
        assert!(!scripts.ready(now + HOLD_LIMIT));
        take(&stuck, &mut Vec::new());
        assert!(scripts.ready(now + HOLD_LIMIT));
        assert_eq!(unread.status().unwrap().received_events, 0);
    }
}
