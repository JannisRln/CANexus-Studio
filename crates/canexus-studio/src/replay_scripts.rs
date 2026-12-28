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
//! A replay can be much faster than a script. [`ReplayScripts::ready`] holds
//! the next frames back until every script that reads frames has nearly
//! emptied its queue, so a run gives the same events at every speed. A script
//! that takes nothing for [`HOLD_LIMIT`] no longer holds the replay; its loss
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
        AppService, Command, Origin, Permission, Reply, Scope, SessionHandle, SERVICE_VERSION,
    },
    can::CanFrame,
    event::Observed,
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    recording::reader::RecordedFrame,
    script_engine::MAX_SCRIPT_SESSIONS,
    script_ipc::MAX_SCRIPT_CAN_CHANNELS,
    session::{
        provider::{CaptureProviders, ProviderId, StartedProvider},
        FlushClock, SessionConfig, SubscriptionId,
    },
};

use crate::{
    capture::SOURCE,
    script_tx::ScriptTxQueue,
    service_link::{LiveService, ScriptPort, SharedService},
};

/// Frames per published batch.
const BATCH_EVENTS: usize = 64;
/// Frames that may wait for a script when the next ones are submitted. Each
/// waiting batch holds at least one, so the queue has room for one more poll.
const WAITING_FRAMES: usize = 32;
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
    runtime: Option<Runtime>,
    /// The session could not be started; tried again after switching off.
    failed: bool,
}

struct Runtime {
    service: SharedService,
    session: SessionHandle,
    /// Per subscription: frames taken so far and since when it holds the
    /// replay without taking more.
    holds: HashMap<SubscriptionId, (u64, Instant)>,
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
    pub(crate) fn sync(&mut self) -> Result<(), String> {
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
            Ok((runtime, live)) => {
                self.runtime = Some(runtime);
                self.publish(Some(live));
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }

    /// Whether the scripts have room for the frames of one more poll.
    pub(crate) fn ready(&mut self, now: Instant) -> bool {
        self.runtime
            .as_mut()
            .is_none_or(|runtime| runtime.ready(now))
    }

    /// Submits replayed frames in replay order.
    pub(crate) fn feed(&self, frames: &[RecordedFrame]) {
        if let Some(runtime) = &self.runtime {
            runtime.feed(frames);
        }
    }
}

impl Drop for ReplayScripts {
    fn drop(&mut self) {
        self.publish(None);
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
            holds: HashMap::new(),
        };
        Ok((runtime, live))
    }

    fn ready(&mut self, now: Instant) -> bool {
        let status = match self.service.lock().capture(self.session) {
            Some(StartedProvider::Can(session)) => session.status(),
            _ => return true,
        };
        let mut ready = true;
        self.holds
            .retain(|id, _| status.subscriptions.iter().any(|entry| entry.id == *id));
        for entry in &status.subscriptions {
            // A channel the script never reads holds nothing back.
            if !entry.asked || entry.pending_events <= WAITING_FRAMES as u64 {
                self.holds.remove(&entry.id);
                continue;
            }
            let (taken, since) = self
                .holds
                .entry(entry.id)
                .or_insert((entry.received_events, now));
            if *taken != entry.received_events {
                (*taken, *since) = (entry.received_events, now);
            }
            ready &= now.duration_since(*since) >= HOLD_LIMIT;
        }
        ready
    }

    fn feed(&self, frames: &[RecordedFrame]) {
        let input = match self.service.lock().capture(self.session) {
            Some(StartedProvider::Can(session)) => session.input(),
            _ => return,
        };
        for frame in frames {
            let mut event: Observed<CanFrame> = frame.observed;
            // Channels are numbered across all sources of a recording.
            event.id.source = SOURCE;
            // A full budget is counted as a rejection by the session.
            let _ = input.submit(self.session.generation(), event);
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
        scripts.sync().unwrap();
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
        scripts.sync().unwrap();
        scripts.feed(&frames(0, 3));
        assert!(live.lock().unwrap().is_none());
        assert!(scripts.ready(Instant::now()));
        switch.store(true, Ordering::Release);
        scripts.sync().unwrap();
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
        scripts.sync().unwrap();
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
            scripts.feed(&frames(poll * batch, batch));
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
        scripts.feed(&frames(0, 512));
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
