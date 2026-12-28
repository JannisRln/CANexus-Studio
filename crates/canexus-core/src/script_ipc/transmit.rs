//! Bounded CAN transmission requests of approved scripts (DEV-042).
//!
//! A worker never reaches an adapter or the scheduler. `canexus.send` is
//! validated here, checked against the worker's own `Transmit` approval and
//! handed to the queue of the measurement host. The host checks the approval
//! again at dispatch, so Stop all, disarm and revocation always win over a
//! request that is already queued.

use super::cyclic::{data_frame, ScriptCyclic};
use super::sequence::ScriptSequence;
use super::uds::ScriptUds;
use super::{channel_index, error_name, Binding, CanEvents};
use crate::app_service::{
    AppService, ClientHandle, ErrorKind, Permission, SessionHandle, TxEndpoint,
};
use crate::can::{CanFormat, CanFrame, CanFrameFlags, CanId};
use crate::event::ChannelId;
use serde::Deserialize;
use std::sync::{atomic::Ordering, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

/// Longest wait for a service that the measurement worker is using.
const SERVICE_WAIT: Duration = Duration::from_millis(100);
/// Most signal values in one `send_signals` request.
const MAX_SEND_SIGNALS: usize = 64;

/// What an approved worker wants to send.
#[derive(Debug)]
pub enum ScriptTxAction {
    /// One frame.
    Frame(CanFrame),
    /// One message with a period kept by the host.
    Cyclic(ScriptCyclic),
    /// Steps the host sends and waits for on its own.
    Sequence(ScriptSequence),
    /// A reading diagnostic request with its answer.
    Uds(ScriptUds),
}

/// One validated transmission of one approved worker.
#[derive(Debug)]
pub struct ScriptTxRequest {
    /// The worker's service client; dispatch verifies its approval again.
    pub client: ClientHandle,
    /// Exact measurement generation the transmission belongs to.
    pub session: SessionHandle,
    /// Approved transmit endpoint.
    pub endpoint: TxEndpoint,
    /// Runtime channel of the measurement.
    pub channel: ChannelId,
    /// Validated content.
    pub action: ScriptTxAction,
}

/// Why the host did not accept a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptTxRefusal {
    /// The bounded queue is full; nothing was accepted.
    QueueFull,
    /// The measurement ended.
    Closed,
}

/// Transmit queue of a measurement host.
pub trait ScriptTransmit: Send + Sync {
    /// Queues one transmission without blocking. Acceptance is not a bus-level
    /// confirmation; the sent frame is observed with direction `tx`.
    ///
    /// # Errors
    ///
    /// The queue is full or the measurement ended; nothing was queued.
    fn submit(&self, request: ScriptTxRequest) -> Result<(), ScriptTxRefusal>;

    /// Asks the host to look at changed or stopped cyclic messages now.
    fn wake(&self);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SendParams {
    channel: Option<String>,
    can_id: u32,
    extended: bool,
    fd: bool,
    brs: bool,
    remote: bool,
    /// Requested length of a remote frame; data frames derive it.
    dlc: Option<u8>,
    data: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SendSignalsParams {
    channel: Option<String>,
    can_id: u32,
    extended: bool,
    fd: bool,
    brs: bool,
    signals: Vec<(String, f64)>,
}

pub(super) fn can_id(raw: u32, extended: bool) -> Result<CanId, &'static str> {
    if extended {
        CanId::extended(raw)
    } else {
        u16::try_from(raw).ok().and_then(CanId::standard)
    }
    .ok_or("invalid_frame")
}

pub(super) fn frame_flags(fd: bool, brs: bool, remote: bool) -> CanFrameFlags {
    CanFrameFlags {
        format: if fd {
            CanFormat::Fd
        } else {
            CanFormat::Classic
        },
        remote,
        bit_rate_switch: brs,
        error_state_indicator: false,
    }
}

impl SendParams {
    fn frame(&self) -> Result<CanFrame, &'static str> {
        let flags = frame_flags(self.fd, self.brs, self.remote);
        let id = can_id(self.can_id, self.extended)?;
        if self.remote {
            return CanFrame::new(id, flags, self.dlc.unwrap_or(0), &self.data)
                .map_err(|_| "invalid_frame");
        }
        if self.dlc.is_some() {
            return Err("invalid_frame");
        }
        data_frame(id, flags, &self.data)
    }
}

/// The measurement worker holds the service only for short passes, so a script
/// request waits a bounded moment instead of failing. Only the script's own
/// IPC thread waits here, never the capture.
pub(super) fn lock_service(
    service: &Mutex<AppService>,
) -> Result<MutexGuard<'_, AppService>, &'static str> {
    let deadline = Instant::now() + SERVICE_WAIT;
    loop {
        match service.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_micros(100));
            }
            Err(_) => return Err("unavailable"),
        }
    }
}

/// Without a name the only transmit-capable channel is meant. Several are
/// ambiguous: never guess the bus of a transmission.
fn send_index(events: &[CanEvents], channel: Option<&str>) -> Result<usize, &'static str> {
    if channel.is_some() {
        return channel_index(events, channel, true);
    }
    let mut capable = events
        .iter()
        .enumerate()
        .filter(|(_, state)| state.channel.transmit.is_some());
    match (capable.next(), capable.next()) {
        (Some((index, _)), None) => Ok(index),
        (None, _) => Err("receive_only_channel"),
        _ => Err("channel_required"),
    }
}

impl Binding {
    pub(super) fn send(&self, params: &SendParams) -> Result<(), &'static str> {
        let (channel, endpoint) = self.transmit_route(params.channel.as_deref())?;
        self.submit(channel, endpoint, ScriptTxAction::Frame(params.frame()?))
    }

    /// Encodes physical DBC values. Bits of signals that are not named stay
    /// zero; the DBC is the first enabled definition used by decoding.
    pub(super) fn send_signals(&self, params: &SendSignalsParams) -> Result<(), &'static str> {
        let (channel, endpoint) = self.transmit_route(params.channel.as_deref())?;
        let frame = self.encode_signals(
            channel,
            can_id(params.can_id, params.extended)?,
            frame_flags(params.fd, params.brs, false),
            &params.signals,
        )?;
        self.submit(channel, endpoint, ScriptTxAction::Frame(frame))
    }

    pub(super) fn encode_signals(
        &self,
        channel: ChannelId,
        id: CanId,
        flags: CanFrameFlags,
        signals: &[(String, f64)],
    ) -> Result<CanFrame, &'static str> {
        if signals.is_empty() || signals.len() > MAX_SEND_SIGNALS {
            return Err("invalid_params");
        }
        let dbc = self
            .events
            .lock()
            .map_err(|_| "unavailable")?
            .iter()
            .find(|state| state.channel.channel == channel)
            .and_then(|state| state.channel.dbc.clone())
            .ok_or("missing_dbc")?;
        let message = dbc
            .sources()
            .iter()
            .filter(|source| source.is_enabled())
            .find_map(|source| source.message(id))
            .ok_or("unknown_message")?;
        let values: Vec<(&str, f64)> = signals
            .iter()
            .map(|(name, value)| (name.as_str(), *value))
            .collect();
        message
            .encode_frame(id, flags, &values)
            .map_err(|error| match error {
                crate::dbc::codec::DbcMessageEncodeError::UnknownSignal(_) => "unknown_signal",
                crate::dbc::codec::DbcMessageEncodeError::Signal { .. } => "invalid_signal_value",
                _ => "invalid_frame",
            })
    }

    pub(super) fn transmit_route(
        &self,
        channel: Option<&str>,
    ) -> Result<(ChannelId, TxEndpoint), &'static str> {
        self.session.ok_or("no_measurement")?;
        let events = self.events.lock().map_err(|_| "unavailable")?;
        let index = send_index(&events, channel)?;
        let channel = &events[index].channel;
        let endpoint = channel.transmit.ok_or("receive_only_channel")?;
        Ok((channel.channel, endpoint))
    }

    /// The approval existed when this worker connected, so a missing one means
    /// Stop all, disarm or revocation since then.
    pub(super) fn verify_transmit(
        &self,
        endpoint: TxEndpoint,
    ) -> Result<SessionHandle, &'static str> {
        let session = self.session.ok_or("no_measurement")?;
        let service = self.service.upgrade().ok_or("stale_handle")?;
        let service = lock_service(&service)?;
        if self.closed.load(Ordering::Acquire) {
            return Err("unknown_client");
        }
        service
            .verify_approval(self.client, session, Permission::Transmit(endpoint))
            .map_err(|error| match error.kind() {
                ErrorKind::PermissionDenied => "tx_stopped",
                kind => error_name(kind),
            })?;
        Ok(session)
    }

    pub(super) fn submit(
        &self,
        channel: ChannelId,
        endpoint: TxEndpoint,
        action: ScriptTxAction,
    ) -> Result<(), &'static str> {
        let transmit = self.transmit.as_ref().ok_or("receive_only_channel")?;
        let session = self.verify_transmit(endpoint)?;
        transmit
            .submit(ScriptTxRequest {
                client: self.client,
                session,
                endpoint,
                channel,
                action,
            })
            .map_err(|refusal| match refusal {
                ScriptTxRefusal::QueueFull => "tx_queue_full",
                ScriptTxRefusal::Closed => "stale_handle",
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Request, ScriptAccess, ScriptCanChannel, IPC_VERSION};
    use super::*;
    use crate::app_service::{
        Command, HostError, Origin, ProjectHandle, Reply, Scope, TxArmRequest, TxAuthority,
        SERVICE_VERSION,
    };
    use crate::dbc::{import::parse_dbc_source, DbcCatalog, DbcChannel, DbcSourceId};
    use crate::ingest::{BatchBudget, IngestConfig};
    use crate::project_path::ProjectPathContext;
    use crate::script_engine::{LaunchApproval, OutputStream, ScriptEngine, ScriptState};
    use crate::session::{
        provider::{CaptureProviders, ProviderId},
        FlushClock, SessionConfig,
    };
    use crate::SourceId;
    use serde_json::{json, Value};
    use std::sync::{atomic::AtomicUsize, Arc};

    const SOURCE: SourceId = SourceId::new(1);
    const LIMIT: usize = 8;

    struct Authority;

    impl TxAuthority for Authority {
        fn arm(&mut self, _: TxArmRequest) -> Result<(), HostError> {
            Ok(())
        }
        fn disarm(&mut self, _: SessionHandle, _: TxEndpoint) {}
        fn stop_all(&mut self, _: ProjectHandle) {}
    }

    #[derive(Default)]
    struct Queue(Mutex<Vec<ScriptTxRequest>>, AtomicUsize);

    impl Queue {
        fn frame(&self, index: usize) -> CanFrame {
            match &self.0.lock().unwrap()[index].action {
                ScriptTxAction::Frame(frame) => *frame,
                ScriptTxAction::Cyclic(cyclic) => cyclic.frame,
                _ => panic!("expected a frame"),
            }
        }

        fn take_cyclic(&self) -> ScriptCyclic {
            match self.0.lock().unwrap().remove(0).action {
                ScriptTxAction::Cyclic(cyclic) => cyclic,
                _ => panic!("expected a cyclic message"),
            }
        }
    }

    impl ScriptTransmit for Queue {
        fn submit(&self, request: ScriptTxRequest) -> Result<(), ScriptTxRefusal> {
            let mut queue = self.0.lock().unwrap();
            if queue.len() >= LIMIT {
                return Err(ScriptTxRefusal::QueueFull);
            }
            queue.push(request);
            Ok(())
        }

        fn wake(&self) {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct Rig {
        service: Arc<Mutex<AppService>>,
        project: ProjectHandle,
        session: SessionHandle,
        queue: Arc<Queue>,
        status: Arc<super::super::ScriptStatus>,
    }

    impl Rig {
        /// A running virtual measurement with TX readiness on CAN1 only.
        fn new() -> Self {
            let mut service = AppService::new(
                CaptureProviders::new(false),
                SessionConfig {
                    ingest: IngestConfig::new(1, 4, 4).unwrap(),
                    flush_after: Duration::from_millis(5),
                    stop_grace: Duration::ZERO,
                    clock: FlushClock::RealTime,
                },
                BatchBudget::new(64 * 1024),
            );
            service.set_tx_authority(Box::new(Authority));
            let project = service.open_project(&[SOURCE]).unwrap();
            let expiry = Instant::now() + Duration::from_secs(60);
            let owner = service.connect(project, Origin::Gui, expiry).unwrap();
            let provider = ProviderId::VirtualCan;
            service
                .grant(
                    owner,
                    Scope::Project(project),
                    Permission::StartCapture(provider),
                )
                .unwrap();
            let Reply::Started(session) = service
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::StartCapture { project, provider },
                )
                .unwrap()
            else {
                panic!("expected virtual measurement");
            };
            let endpoint = TxEndpoint::Virtual(0);
            service
                .grant(
                    owner,
                    Scope::Session(session),
                    Permission::ArmTransmit(endpoint),
                )
                .unwrap();
            service
                .dispatch(
                    owner,
                    SERVICE_VERSION,
                    Command::ArmTransmit { session, endpoint },
                )
                .unwrap();
            Self {
                service: Arc::new(Mutex::new(service)),
                project,
                session,
                queue: Arc::default(),
                status: Arc::default(),
            }
        }

        /// CAN1 may send, CAN2 is receive-only.
        fn access(&self) -> ScriptAccess {
            let channel = ChannelId::new(0);
            let dbc = DbcCatalog::new(
                DbcChannel {
                    source: SOURCE,
                    channel,
                },
                vec![parse_dbc_source(
                    DbcSourceId::new(1),
                    true,
                    "BO_ 291 Engine: 2 ECU\n SG_ Speed : 0|8@1+ (0.5,0) [0|127.5] \"\" ECU\n",
                )
                .unwrap()],
            )
            .unwrap();
            ScriptAccess {
                service: Arc::clone(&self.service),
                project: self.project,
                session: Some(self.session),
                expires_at: Instant::now() + Duration::from_secs(60),
                project_info: false,
                trace: false,
                can_channels: vec![
                    ScriptCanChannel {
                        name: "CAN1".into(),
                        source: SOURCE,
                        channel,
                        dbc: Some(Arc::new(dbc)),
                        transmit: Some(TxEndpoint::Virtual(0)),
                    },
                    ScriptCanChannel {
                        name: "CAN2".into(),
                        source: SOURCE,
                        channel: ChannelId::new(1),
                        dbc: None,
                        transmit: None,
                    },
                ],
                queue_batches: 4,
                status: Some(Arc::clone(&self.status)),
                transmit: Some(Arc::clone(&self.queue) as Arc<dyn ScriptTransmit>),
            }
        }
    }

    fn call(binding: &Binding, method: &str, params: Value) -> Result<Value, &'static str> {
        binding.execute(&Request {
            version: IPC_VERSION,
            id: 1,
            method: method.into(),
            params,
        })
    }

    fn frame(channel: &str, data: &[u8]) -> Value {
        json!({"channel": channel, "can_id": 0x123, "extended": false, "fd": false,
            "brs": false, "remote": false, "dlc": null, "data": data})
    }

    #[test]
    fn send_requires_the_exact_approved_channel_and_a_valid_frame() {
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        call(&binding, "send", frame("CAN1", &[1, 2])).unwrap();
        {
            let queue = rig.queue.0.lock().unwrap();
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].channel, ChannelId::new(0));
            assert_eq!(queue[0].endpoint, TxEndpoint::Virtual(0));
        }
        assert_eq!(rig.queue.frame(0).data(), [1, 2]);
        for (params, code) in [
            (frame("CAN2", &[1]), "receive_only_channel"),
            (frame("CAN9", &[1]), "unknown_channel"),
            (frame("CAN1", &[0; 9]), "invalid_frame"),
        ] {
            assert_eq!(call(&binding, "send", params), Err(code));
        }
        let mut no_channel = frame("CAN1", &[1]);
        no_channel["channel"] = Value::Null;
        // Only one channel can transmit, so it needs no name.
        call(&binding, "send", no_channel.clone()).unwrap();
        let mut both = rig.access();
        both.can_channels[1].transmit = Some(TxEndpoint::Virtual(1));
        let both = Binding::connect(both, None).unwrap();
        assert_eq!(call(&both, "send", no_channel), Err("channel_required"));
        let mut out_of_range = frame("CAN1", &[1]);
        out_of_range["can_id"] = json!(0x800);
        assert_eq!(call(&binding, "send", out_of_range), Err("invalid_frame"));
        let channels = call(&binding, "channels", json!({})).unwrap();
        assert_eq!(channels[0]["transmit"], true);
        assert_eq!(channels[1]["transmit"], false);
        assert_eq!(rig.queue.0.lock().unwrap().len(), 2);
        // Backpressure is explicit; nothing is dropped silently.
        for _ in 2..LIMIT {
            call(&binding, "send", frame("CAN1", &[1])).unwrap();
        }
        assert_eq!(
            call(&binding, "send", frame("CAN1", &[1])),
            Err("tx_queue_full")
        );
    }

    #[test]
    fn a_short_service_contention_does_not_fail_the_start_of_a_script() {
        let rig = Rig::new();
        let access = rig.access();
        let service = Arc::clone(&access.service);
        let binding = Binding::connect(access, None).unwrap();
        let (locked, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let _guard = service.lock().unwrap();
                locked.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            });
            ready.recv().unwrap();
            // run() without a channel starts with this query.
            assert!(call(&binding, "channels", json!({})).is_ok());
        });
    }

    #[test]
    fn send_signals_encodes_with_the_channel_dbc() {
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        let send = |channel: &str, id: u32, signals: Value| {
            call(
                &binding,
                "send_signals",
                json!({"channel": channel, "can_id": id, "extended": false,
                    "fd": false, "brs": false, "signals": signals}),
            )
        };
        send("CAN1", 291, json!([["Speed", 50.0]])).unwrap();
        assert_eq!(rig.queue.frame(0).data(), [100, 0]);
        assert_eq!(
            send("CAN1", 292, json!([["Speed", 1.0]])),
            Err("unknown_message")
        );
        assert_eq!(
            send("CAN1", 291, json!([["Nope", 1.0]])),
            Err("unknown_signal")
        );
        assert_eq!(
            send("CAN1", 291, json!([["Speed", 1e9]])),
            Err("invalid_signal_value")
        );
        assert_eq!(send("CAN1", 291, json!([])), Err("invalid_params"));
        assert_eq!(
            send("CAN2", 291, json!([["Speed", 1.0]])),
            Err("receive_only_channel")
        );
        assert_eq!(rig.queue.0.lock().unwrap().len(), 1);
    }

    fn cyclic(id: u32, content: Value, period_ms: u32) -> Value {
        json!({"channel": "CAN1", "can_id": id, "extended": false, "fd": false,
            "brs": false, "content": content, "period_ms": period_ms, "delay_ms": 5,
            "count": 3})
    }

    fn state(binding: &Binding, job: u64) -> Value {
        call(binding, "cyclic_state", json!({"job": job})).unwrap()["state"].clone()
    }

    #[test]
    fn a_measurement_that_is_gone_ends_the_script_and_a_busy_one_does_not() {
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        let calls = [
            ("channels", json!({})),
            ("status_changes", json!({"after": 0})),
            (
                "wait_can",
                json!({"limit": 1, "channel": "CAN1", "timeout_ms": 1}),
            ),
        ];
        let guard = rig.service.lock().unwrap();
        for (method, params) in &calls {
            assert_eq!(
                call(&binding, method, params.clone()),
                Err("unavailable"),
                "{method}"
            );
        }
        drop(guard);
        drop(rig);
        for (method, params) in &calls {
            assert_eq!(
                call(&binding, method, params.clone()),
                Err("stale_handle"),
                "{method}"
            );
        }
    }

    #[test]
    fn a_script_reads_the_time_of_a_replay_but_not_of_a_measurement() {
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        let clock = || call(&binding, "replay_clock", json!({})).unwrap();
        let channel = ChannelId::new(0);
        rig.status.announce_replay_frame(channel, 1, Some(1));
        assert_eq!(clock(), Value::Null);
        rig.status.restart_replay();
        assert_eq!(clock()["time_ns"], Value::Null);
        rig.status.announce_replay_frame(channel, 70, Some(100));
        assert_eq!(clock()["submitting"], true);
        rig.status.set_replay_position(90);
        let read = clock();
        assert_eq!(read["submitting"], false);
        let part = |name: &str| read[name].as_u64().unwrap();
        assert_eq!(
            (part("pass"), part("start_ns"), part("time_ns")),
            (1, 70, 90)
        );
        let channels = read["channels"].as_object().unwrap();
        assert!(channels.values().any(|entry| entry["offset_ns"] == -30));
        assert!(channels.values().all(|entry| entry["behind"] == false));
        rig.status.restart_replay();
        assert_eq!(clock()["pass"], 2);
        assert_eq!(clock()["start_ns"], Value::Null);
    }

    #[test]
    fn the_host_sees_how_far_a_script_is_behind() {
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        let push = || {
            let channel = ChannelId::new(0);
            assert!(rig
                .status
                .push_module_event(channel, "uds", Default::default()));
        };
        let read = |after: Value| {
            call(&binding, "module_events", json!({"after": after})).unwrap();
            let backlogs = rig.status.backlogs();
            assert_eq!(backlogs.len(), 1);
            (backlogs[0].position, backlogs[0].waiting)
        };
        push();
        // Nobody listens yet, so nothing waits.
        assert!(rig.status.backlogs().is_empty());
        assert_eq!(read(Value::Null), (1, 0));
        push();
        push();
        // The answer counts once the script comes back for more.
        assert_eq!(read(json!(1)), (1, 2));
        assert_eq!(read(json!(3)), (3, 0));
        binding.close();
        assert!(rig.status.backlogs().is_empty());
    }

    #[test]
    fn status_changes_follow_the_position_and_the_channels_of_the_script() {
        use crate::can::bus_event::CanBusState;
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        let read = |after: Value| call(&binding, "status_changes", json!({"after": after}));
        // What happened before the script asked is only the current state.
        rig.status
            .set_channel(ChannelId::new(0), CanBusState::ErrorPassive);
        assert_eq!(
            read(Value::Null).unwrap(),
            json!({"next": 1, "lost": 0, "changes": []})
        );
        let channels = call(&binding, "channels", json!({})).unwrap();
        assert_eq!(channels[0]["state"], "error_passive");
        assert_eq!(channels[1]["state"], "error_active");
        rig.status
            .set_channel(ChannelId::new(0), CanBusState::BusOff);
        // Channel 7 belongs to the measurement, but not to this script.
        rig.status
            .set_channel(ChannelId::new(7), CanBusState::BusOff);
        rig.status.set_recording(true);
        assert_eq!(
            read(json!(1)).unwrap(),
            json!({"next": 4, "lost": 0, "changes": [
                {"channel": "CAN1", "old": "error_passive", "new": "bus_off"},
                {"recording": true},
            ]})
        );
        assert_eq!(read(json!(4)).unwrap()["changes"], json!([]));
        assert_eq!(read(json!(5)), Err("invalid_params"));
        // A script that stopped reading learns how much it missed.
        for index in 0..300 {
            rig.status.set_recording(index % 2 == 1);
        }
        let page = read(json!(4)).unwrap();
        assert_eq!(page["lost"], 300 - 256);
        assert_eq!(page["changes"].as_array().unwrap().len(), 32);
        assert_eq!(page["next"], 4 + (300 - 256) + 32);
        // The end of the measurement is the end of the changes.
        let ended = Binding::connect(rig.access(), None).unwrap();
        rig.service
            .lock()
            .unwrap()
            .stop_capture(rig.session)
            .unwrap();
        assert!(call(&ended, "status_changes", json!({"after": 0})).is_err());
    }

    #[test]
    fn a_cyclic_message_is_queued_once_and_follows_its_host() {
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        let start = |content| call(&binding, "send_cyclic", cyclic(291, content, 100));
        let update = |job: u64, content: Value| {
            call(
                &binding,
                "cyclic_update",
                json!({"job": job, "content": content}),
            )
        };
        assert_eq!(start(json!({"data": [1, 2]})).unwrap(), json!({"job": 0}));
        assert_eq!(state(&binding, 0), "starting");
        let host = rig.queue.take_cyclic();
        assert_eq!(host.frame.data(), [1, 2]);
        assert_eq!(host.period, Duration::from_millis(100));
        assert_eq!(host.initial_delay, Duration::from_millis(5));
        assert_eq!(host.repetitions, Some(3));
        host.lease.running();
        assert_eq!(state(&binding, 0), "running");
        // Only the newest payload counts, and it needs no queue entry.
        update(0, json!({"data": [3, 4]})).unwrap();
        update(0, json!({"data": [5, 6]})).unwrap();
        assert!(rig.queue.0.lock().unwrap().is_empty());
        assert_eq!(rig.queue.1.load(Ordering::Relaxed), 2);
        assert_eq!(host.lease.take_update().unwrap().data(), [5, 6]);
        assert!(host.lease.take_update().is_none());
        assert_eq!(update(0, json!({"data": [1]})), Err("invalid_frame"));
        assert_eq!(update(9, json!({"data": [1, 2]})), Err("unknown_job"));
        assert!(!host.lease.stop_requested());
        call(&binding, "cyclic_stop", json!({"job": 0})).unwrap();
        assert!(host.lease.stop_requested());
        drop(host);
        assert_eq!(state(&binding, 0), "stopped");
        assert_eq!(update(0, json!({"data": [1, 2]})), Err("cyclic_ended"));
        call(&binding, "cyclic_stop", json!({"job": 0})).unwrap();
        // Signals use the DBC of the channel, also for a change.
        let signals = |value: f64| json!({"signals": [["Speed", value]]});
        assert_eq!(start(signals(50.0)).unwrap(), json!({"job": 1}));
        let host = rig.queue.take_cyclic();
        assert_eq!(host.frame.data(), [100, 0]);
        update(1, signals(10.0)).unwrap();
        assert_eq!(host.lease.take_update().unwrap().data(), [20, 0]);
        assert_eq!(update(1, signals(1e9)), Err("invalid_signal_value"));
        host.lease.finished();
        assert_eq!(state(&binding, 1), "finished");
        assert_eq!(start(signals(1.0)).unwrap(), json!({"job": 2}));
        rig.queue.take_cyclic().lease.refused();
        assert_eq!(state(&binding, 2), "refused");
        // Stop all discards what is queued and answers like `send`.
        start(signals(1.0)).unwrap();
        rig.service.lock().unwrap().stop_all_tx(rig.project);
        rig.queue.0.lock().unwrap().clear();
        assert_eq!(state(&binding, 3), "stopped");
        assert_eq!(update(3, signals(2.0)), Err("tx_stopped"));
        assert_eq!(start(signals(1.0)), Err("tx_stopped"));
    }

    #[test]
    fn cyclic_messages_are_validated_and_limited_per_script() {
        let rig = Rig::new();
        let binding = Binding::connect(rig.access(), None).unwrap();
        let data = json!({"data": [1]});
        let start = |params: Value| call(&binding, "send_cyclic", params);
        let with = |key: &str, value: Value| {
            let mut params = cyclic(1, data.clone(), 10);
            params[key] = value;
            params
        };
        for (params, code) in [
            (with("period_ms", json!(0)), "invalid_params"),
            (with("period_ms", json!(3_600_001)), "invalid_params"),
            (with("delay_ms", json!(3_600_001)), "invalid_params"),
            (with("count", json!(0)), "invalid_params"),
            (with("channel", json!("CAN2")), "receive_only_channel"),
            (with("can_id", json!(0x800)), "invalid_frame"),
            (
                with("content", json!({"data": vec![0; 9]})),
                "invalid_frame",
            ),
            (
                with("content", json!({"signals": [["Speed", 1.0]]})),
                "unknown_message",
            ),
        ] {
            assert_eq!(start(params), Err(code));
        }
        let mut hosts = Vec::new();
        for _ in 0..super::super::MAX_SCRIPT_CYCLIC {
            start(cyclic(1, data.clone(), 10)).unwrap();
            hosts.push(rig.queue.take_cyclic());
        }
        assert_eq!(start(cyclic(1, data.clone(), 10)), Err("too_many_cyclic"));
        // An ended message makes room; another script has its own limit.
        hosts.pop();
        start(cyclic(1, data.clone(), 10)).unwrap();
        let other = Binding::connect(rig.access(), None).unwrap();
        call(&other, "send_cyclic", cyclic(1, data, 10)).unwrap();
    }

    #[test]
    fn stop_all_ends_sending_of_running_scripts_but_not_of_new_ones() {
        let rig = Rig::new();
        let running = Binding::connect(rig.access(), None).unwrap();
        call(&running, "send", frame("CAN1", &[1])).unwrap();
        let queued = rig.queue.0.lock().unwrap().remove(0);
        rig.service
            .lock()
            .unwrap()
            .revoke_script_transmit(rig.session);
        assert_eq!(
            call(&running, "send", frame("CAN1", &[1])),
            Err("tx_stopped")
        );
        // The host's dispatch check refuses what was queued before the stop.
        assert!(rig
            .service
            .lock()
            .unwrap()
            .verify_approval(
                queued.client,
                queued.session,
                Permission::Transmit(queued.endpoint)
            )
            .is_err());
        // Receiving continues, and a new start is a new approval.
        assert!(call(&running, "poll_can", json!({"limit": 1, "channel": "CAN1"})).is_ok());
        let restarted = Binding::connect(rig.access(), None).unwrap();
        call(&restarted, "send", frame("CAN1", &[1])).unwrap();
        rig.service.lock().unwrap().stop_all_tx(rig.project);
        assert_eq!(
            call(&restarted, "send", frame("CAN1", &[1])),
            Err("tx_stopped")
        );
    }

    #[test]
    fn a_host_without_transmit_queue_is_receive_only() {
        let rig = Rig::new();
        let mut access = rig.access();
        access.transmit = None;
        let binding = Binding::connect(access, None).unwrap();
        assert_eq!(
            call(&binding, "send", frame("CAN1", &[1])),
            Err("receive_only_channel")
        );
        assert!(rig.service.lock().unwrap().active_approvals().len() == 1);
        let channels = call(&binding, "channels", json!({})).unwrap();
        assert_eq!(channels[0]["transmit"], false);
    }

    #[test]
    #[ignore = "requires Python; executed by script-engine CI"]
    fn real_worker_sends_raw_and_signal_frames() {
        let rig = Rig::new();
        let dir = std::env::temp_dir().join(format!("canexus-script-send-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("send.py"),
            r#"import canexus

def refused(code, call, *args, **options):
    try:
        call(*args, **options)
    except canexus.ScriptApiError as error:
        assert error.code == code, error.code
    else:
        raise AssertionError(code)

sent = []

@canexus.on_timer(interval_ms=10)
def tick():
    canexus.send(0x123, [1, 2, 3], channel="CAN1")
    canexus.send(0x1ABCDE, b"\x00" * 12, channel="CAN1", extended=True, fd=True, brs=True)
    canexus.send(0x7FF, remote=True, dlc=8)
    canexus.send_signals(291, {"Speed": 50}, channel="CAN1")
    sent.append(True)

canexus.run(stop=lambda: bool(sent))
refused("receive_only_channel", canexus.send, 1, [1], channel="CAN2")
refused("unknown_signal", canexus.send_signals, 291, {"Nope": 1}, channel="CAN1")
"#,
        )
        .unwrap();
        let python = std::process::Command::new("python")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .expect("script-engine integration tests require Python on PATH");
        let python = String::from_utf8(python.stdout).unwrap();
        let mut engine = ScriptEngine::default();
        engine
            .start_sdk(
                1,
                &ProjectPathContext::new(&dir.join("canexus.toml")).unwrap(),
                "send.py",
                std::path::Path::new(python.trim()),
                LaunchApproval::TrustedScript,
                rig.access(),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while matches!(engine.poll(1).unwrap(), ScriptState::Running) {
            assert!(Instant::now() < deadline, "script did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut output = Vec::new();
        while let Some(chunk) = engine.read_output(1, OutputStream::Stderr).unwrap() {
            output.extend(chunk);
        }
        assert_eq!(
            engine.poll(1).unwrap(),
            ScriptState::Exited {
                success: true,
                code: Some(0)
            },
            "{}",
            String::from_utf8_lossy(&output)
        );
        assert_eq!(rig.queue.0.lock().unwrap().len(), 4);
        let frame = |index| rig.queue.frame(index);
        assert_eq!(frame(0).data(), [1, 2, 3]);
        assert!(frame(1).id().is_extended() && frame(1).flags().bit_rate_switch);
        assert_eq!(frame(1).data_len(), 12);
        assert!(frame(2).flags().remote && frame(2).dlc() == 8);
        assert_eq!(frame(3).data(), [100, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
