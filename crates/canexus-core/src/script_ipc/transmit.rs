//! Bounded CAN transmission requests of approved scripts (DEV-042).
//!
//! A worker never reaches an adapter or the scheduler. `canexus.send` is
//! validated here, checked against the worker's own `Transmit` approval and
//! handed to the queue of the measurement host. The host checks the approval
//! again at dispatch, so Stop all, disarm and revocation always win over a
//! request that is already queued.

use super::{channel_index, error_name, Binding, CanEvents};
use crate::app_service::{
    AppService, ClientHandle, ErrorKind, Permission, SessionHandle, TxEndpoint,
};
use crate::can::{payload_len_from_dlc, CanFormat, CanFrame, CanFrameFlags, CanId};
use crate::event::ChannelId;
use serde::Deserialize;
use std::sync::{atomic::Ordering, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

/// Longest wait for a service that the measurement worker is using.
const SERVICE_WAIT: Duration = Duration::from_millis(100);
/// Most signal values in one `send_signals` request.
const MAX_SEND_SIGNALS: usize = 64;

/// One validated frame of one approved worker.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScriptTxRequest {
    /// The worker's service client; dispatch verifies its approval again.
    pub client: ClientHandle,
    /// Exact measurement generation the frame belongs to.
    pub session: SessionHandle,
    /// Approved transmit endpoint.
    pub endpoint: TxEndpoint,
    /// Runtime channel of the measurement.
    pub channel: ChannelId,
    /// Validated frame.
    pub frame: CanFrame,
}

/// Why the host did not accept a request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScriptTxRefusal {
    /// The bounded queue is full; the frame was not accepted.
    QueueFull,
    /// The measurement ended.
    Closed,
}

/// Transmit queue of a measurement host.
pub trait ScriptTransmit: Send + Sync {
    /// Queues one frame without blocking. Acceptance is not a bus-level
    /// confirmation; the sent frame is observed with direction `tx`.
    ///
    /// # Errors
    ///
    /// The queue is full or the measurement ended; nothing was queued.
    fn submit(&self, request: ScriptTxRequest) -> Result<(), ScriptTxRefusal>;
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

fn can_id(raw: u32, extended: bool) -> Result<CanId, &'static str> {
    if extended {
        CanId::extended(raw)
    } else {
        u16::try_from(raw).ok().and_then(CanId::standard)
    }
    .ok_or("invalid_frame")
}

fn frame_flags(fd: bool, brs: bool, remote: bool) -> CanFrameFlags {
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
        let dlc = match (self.remote, self.dlc) {
            (true, dlc) => dlc.unwrap_or(0),
            (false, Some(_)) => return Err("invalid_frame"),
            (false, None) => (0..=15)
                .find(|&dlc| {
                    payload_len_from_dlc(flags.format, dlc).map(usize::from)
                        == Some(self.data.len())
                })
                .ok_or("invalid_frame")?,
        };
        CanFrame::new(can_id(self.can_id, self.extended)?, flags, dlc, &self.data)
            .map_err(|_| "invalid_frame")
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
        self.submit(channel, endpoint, params.frame()?)
    }

    /// Encodes physical DBC values. Bits of signals that are not named stay
    /// zero; the DBC is the first enabled definition used by decoding.
    pub(super) fn send_signals(&self, params: &SendSignalsParams) -> Result<(), &'static str> {
        if params.signals.is_empty() || params.signals.len() > MAX_SEND_SIGNALS {
            return Err("invalid_params");
        }
        let (channel, endpoint) = self.transmit_route(params.channel.as_deref())?;
        let id = can_id(params.can_id, params.extended)?;
        let dbc = {
            let events = self.events.lock().map_err(|_| "unavailable")?;
            let index = send_index(&events, params.channel.as_deref())?;
            events[index].channel.dbc.clone().ok_or("missing_dbc")?
        };
        let message = dbc
            .sources()
            .iter()
            .filter(|source| source.is_enabled())
            .find_map(|source| source.message(id))
            .ok_or("unknown_message")?;
        let values: Vec<(&str, f64)> = params
            .signals
            .iter()
            .map(|(name, value)| (name.as_str(), *value))
            .collect();
        let frame = message
            .encode_frame(id, frame_flags(params.fd, params.brs, false), &values)
            .map_err(|error| match error {
                crate::dbc::codec::DbcMessageEncodeError::UnknownSignal(_) => "unknown_signal",
                crate::dbc::codec::DbcMessageEncodeError::Signal { .. } => "invalid_signal_value",
                _ => "invalid_frame",
            })?;
        self.submit(channel, endpoint, frame)
    }

    fn transmit_route(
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

    fn submit(
        &self,
        channel: ChannelId,
        endpoint: TxEndpoint,
        frame: CanFrame,
    ) -> Result<(), &'static str> {
        let transmit = self.transmit.as_ref().ok_or("receive_only_channel")?;
        let session = self.session.ok_or("no_measurement")?;
        let service = self.service.upgrade().ok_or("unavailable")?;
        {
            let service = lock_service(&service)?;
            if self.closed.load(Ordering::Acquire) {
                return Err("unknown_client");
            }
            // The approval existed when this worker connected, so a missing
            // one means Stop all, disarm or revocation since then.
            service
                .verify_approval(self.client, session, Permission::Transmit(endpoint))
                .map_err(|error| match error.kind() {
                    ErrorKind::PermissionDenied => "tx_stopped",
                    kind => error_name(kind),
                })?;
        }
        transmit
            .submit(ScriptTxRequest {
                client: self.client,
                session,
                endpoint,
                channel,
                frame,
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
    use std::sync::Arc;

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
    struct Queue(Mutex<Vec<ScriptTxRequest>>);

    impl ScriptTransmit for Queue {
        fn submit(&self, request: ScriptTxRequest) -> Result<(), ScriptTxRefusal> {
            let mut queue = self.0.lock().unwrap();
            if queue.len() >= LIMIT {
                return Err(ScriptTxRefusal::QueueFull);
            }
            queue.push(request);
            Ok(())
        }
    }

    struct Rig {
        service: Arc<Mutex<AppService>>,
        project: ProjectHandle,
        session: SessionHandle,
        queue: Arc<Queue>,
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
            assert_eq!(queue[0].frame.data(), [1, 2]);
        }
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
        assert_eq!(rig.queue.0.lock().unwrap()[0].frame.data(), [100, 0]);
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

    #[test]
    fn stop_all_ends_sending_of_running_scripts_but_not_of_new_ones() {
        let rig = Rig::new();
        let running = Binding::connect(rig.access(), None).unwrap();
        call(&running, "send", frame("CAN1", &[1])).unwrap();
        let queued = rig.queue.0.lock().unwrap()[0];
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
        let queue = rig.queue.0.lock().unwrap();
        assert_eq!(queue.len(), 4);
        assert_eq!(queue[0].frame.data(), [1, 2, 3]);
        assert!(queue[1].frame.id().is_extended() && queue[1].frame.flags().bit_rate_switch);
        assert_eq!(queue[1].frame.data_len(), 12);
        assert!(queue[2].frame.flags().remote && queue[2].frame.dlc() == 8);
        assert_eq!(queue[3].frame.data(), [100, 0]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
