//! Capture-worker-owned bridge between the shared scheduler and physical SDO.
//!
//! Scope: one hardware channel of the measurement, one SDO operation at a time. Rows, sequences,
//! NMT and XCP may send meanwhile (DEV-DEC-083); a foreign frame on the SDO
//! route ends the operation with an error instead of a wrong value. Never
//! use relay-assigned sequences or a UI snapshot as a transport drain fence.

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, EventDirection, Observed},
    time::{TimestampOrigin, TimestampQuality},
    transmit::{RequestId, TxAuthorization, TxFailure, TxRequest, TxScheduler},
    SourceId,
};
use canexus_hardware::{
    worker::{Health, Phase},
    BusState,
};
use canexus_plugin_canopen::canopen::{
    self,
    sdo::{
        client::{Authorization, Completion, Config, Permission},
        scheduler::{host::Routed, Dispatch, Live},
    },
    tools::live_read::{
        physical::{PhysicalRead, Plan, State, MAX_READ_BYTES},
        Interpretation,
    },
    Heartbeat, Message, NmtTarget,
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const PREFLIGHT_LIMIT: Duration = Duration::from_secs(3);
const QUIET_WINDOW: Duration = Duration::from_millis(250);
const FINAL_DRAIN_LIMIT: Duration = Duration::from_secs(1);

/// Explicit user request. The worker binds the immutable plan to its own
/// capture generation; the UI's generation is never used for admission.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SdoRequest {
    pub plan: Plan,
    pub heartbeat_timeout: Duration,
    pub exclusive_bench: bool,
    pub write_confirmed: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum SdoPhase {
    #[default]
    Idle,
    Preparing,
    Active(String),
    AwaitingDrain,
    Verified(Arc<VerifiedTransfer>),
    Acknowledged(Arc<VerifiedTransfer>),
    Failed(String),
}

/// Immutable upload evidence allocated once, shared by worker/UI snapshots.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VerifiedTransfer {
    pub bytes: Vec<u8>,
    pub interpretation: Interpretation,
    pub completion: Completion,
    pub echo: Observed<CanFrame>,
}

/// Immutable, bounded UI snapshot, also retained after capture stops.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SdoStatus {
    pub plan: Option<Plan>,
    pub phase: SdoPhase,
}

impl SdoStatus {
    pub fn busy(&self) -> bool {
        matches!(
            self.phase,
            SdoPhase::Preparing | SdoPhase::Active(_) | SdoPhase::AwaitingDrain
        )
    }
}

/// Actual worker context of one channel, refreshed on the capture thread.
#[derive(Clone, Copy)]
pub(crate) struct Context {
    pub source: SourceId,
    pub channel: ChannelId,
    pub generation: u64,
    pub health: Health,
    pub capture_loss: u64,
    /// Evidence comes from the in-process virtual bus, not a hardware
    /// channel: other channels share one capture sequence, and timestamps
    /// are synthetic. Loss is then taken from `capture_loss` only.
    pub virtual_bus: bool,
    /// One channel of a multi-channel hardware capture: other channels share
    /// the capture sequence. Loss is then taken from this context only.
    pub relay: bool,
}

impl Context {
    pub(super) fn healthy(self) -> bool {
        self.problem().is_none()
    }

    /// Why this channel cannot carry a verified diagnostic exchange.
    pub(super) fn problem(self) -> Option<&'static str> {
        let health = &self.health;
        if health.phase != Phase::Running || health.fault.is_some() || health.close_fault.is_some()
        {
            Some("The CAN channel is not running.")
        } else if !health.caps.is_some_and(|caps| caps.transmit) {
            Some("The CAN channel is listen-only.")
        } else if health.caps.is_some_and(|caps| caps.shared_without_init) {
            Some("Another application controls this CAN channel. Close it and restart the measurement.")
        } else if !health.tx_armed {
            Some("Transmission is not active on this CAN channel.")
        } else if health.bus.chip_state_reports == 0 {
            Some("The CAN controller state is not known yet. Try again.")
        } else if health.bus.state != BusState::ErrorActive {
            Some("The CAN controller is error-passive or bus-off. Check wiring, termination and bit rate, then restart the measurement.")
        } else if health.bus.error_frames != 0 {
            Some("CAN error frames occurred on this channel. Check bit rate, wiring and termination, then restart the measurement.")
        } else if health.driver_overflow_reports != 0
            || health.rejected_frames != 0
            || health.tx_reports_dropped != 0
            || health.received_frames != health.submitted_frames
            || self.capture_loss != 0
        {
            Some("Frames were lost in this measurement. Restart it.")
        } else {
            None
        }
    }
}

/// Every frame the driver held at one empty poll after the start has been
/// delivered. The boundary is fixed once, so a busy bus cannot move it.
struct Drain {
    after_poll: u64,
    boundary: Option<u64>,
}

impl Drain {
    fn new(context: &Context) -> Self {
        Self {
            after_poll: context.health.rx_drain.empty_polls,
            boundary: None,
        }
    }

    fn reached(&mut self, context: Context, delivered: Option<u64>) -> Option<u64> {
        if !context.healthy() {
            return None;
        }
        if self.boundary.is_none() {
            self.boundary = context.health.drained_sequence(self.after_poll);
        }
        let boundary = self.boundary?;
        delivered.filter(|last| *last >= boundary)
    }
}

struct Pending {
    started: Duration,
    drain: Option<Drain>,
}

/// Passive evidence about the nodes of one channel.
struct Nodes {
    heartbeat: [Option<(Heartbeat, Duration)>; 127],
    /// Last frame on each node's SDO route, from any sender.
    last_sdo: [Option<Duration>; 127],
}

#[derive(Default)]
pub(crate) struct Controller {
    context: Option<Context>,
    /// Newest delivered sequence of the channel's own worker, in a
    /// multi-channel capture.
    relayed: Option<u64>,
    /// Newest delivered sequence of the capture.
    last_sequence: Option<u64>,
    loss: bool,
    /// Nodes seen on each channel of the measurement.
    nodes: BTreeMap<u32, Nodes>,
    request: Option<SdoRequest>,
    pending: Option<Pending>,
    read: Option<PhysicalRead>,
    final_drain: Option<(Duration, Drain)>,
    verified: Option<Arc<VerifiedTransfer>>,
    refusal: Option<String>,
    dirty: bool,
}

impl Default for Nodes {
    fn default() -> Self {
        Self {
            heartbeat: [None; 127],
            last_sdo: [None; 127],
        }
    }
}

impl Controller {
    pub(super) fn capture_evidence(&self) -> Option<(Context, Option<u64>, bool)> {
        Some((self.context?, self.last_sequence, self.loss))
    }

    pub fn update_context(&mut self, context: Context) {
        let loss = context.capture_loss != 0
            || context.health.driver_overflow_reports != 0
            || context.health.rejected_frames != 0
            || context.health.tx_reports_dropped != 0
            || context.health.bus.error_frames != 0;
        // The counters never go back. In a multi-channel capture they belong
        // to the channel of this context, not to the next one.
        self.loss = loss || (self.loss && !context.relay);
        self.context = Some(context);
    }

    /// Evidence of one channel of a multi-channel capture. `delivered` is
    /// the worker's own sequence, never a relay number.
    pub fn update_relay(&mut self, context: Context, delivered: Option<u64>) {
        self.relayed = delivered;
        self.update_context(context);
    }

    /// Newest delivered frame in the numbering of the driver's drain reports.
    fn delivered(&self) -> Option<u64> {
        if self.context.is_some_and(|context| context.relay) {
            self.relayed
        } else {
            self.last_sequence
        }
    }

    pub fn busy(&self) -> bool {
        self.pending.is_some()
            || self.read.as_ref().is_some_and(|read| {
                matches!(read.state(), State::InProgress(_) | State::AwaitingDrain(_))
            })
    }

    pub fn take_dirty(&mut self) -> bool {
        std::mem::take(&mut self.dirty)
    }

    pub fn snapshot(&self) -> SdoStatus {
        let phase = if let Some(reason) = &self.refusal {
            SdoPhase::Failed(reason.clone())
        } else if self.pending.is_some() {
            SdoPhase::Preparing
        } else if let Some(read) = &self.read {
            match read.state() {
                State::InProgress(status) => SdoPhase::Active(format!("{status:?}")),
                State::AwaitingDrain(_) => SdoPhase::AwaitingDrain,
                State::Failed(error) => SdoPhase::Failed(format!("{error:?}")),
                State::Verified(_) => self.verified.as_ref().map_or_else(
                    || SdoPhase::Failed("Missing immutable hardware evidence".into()),
                    |result| SdoPhase::Verified(Arc::clone(result)),
                ),
                State::Acknowledged { .. } => self.verified.as_ref().map_or_else(
                    || SdoPhase::Failed("Missing immutable download evidence".into()),
                    |result| SdoPhase::Acknowledged(Arc::clone(result)),
                ),
            }
        } else {
            SdoPhase::Idle
        };
        SdoStatus {
            plan: self.request.map(|request| request.plan),
            phase,
        }
    }

    pub fn begin(
        &mut self,
        mut request: SdoRequest,
        armed: bool,
        now: Duration,
    ) -> Result<(), String> {
        if self.busy() {
            return Err("An SDO operation is still running".into());
        }
        self.request = Some(request);
        self.refusal = None;
        self.dirty = true;
        let result = (|| {
            if !request.exclusive_bench {
                return Err("Explicit CANopen confirmation required");
            }
            if request.plan.is_write() && !request.write_confirmed {
                return Err("Separate write confirmation required");
            }
            if !armed {
                return Err("Transmission is not armed");
            }
            let context = self
                .context
                .ok_or("The CAN channel is not part of this measurement")?;
            let endpoint = request.plan.endpoint();
            if endpoint.source != context.source || endpoint.channel != context.channel {
                return Err("SDO target does not belong to this capture");
            }
            if !(Duration::from_millis(100)..=Duration::from_secs(10))
                .contains(&request.heartbeat_timeout)
            {
                return Err("Invalid heartbeat timeout");
            }
            if let Some(problem) = context.problem() {
                return Err(problem);
            }
            if self.loss {
                return Err("Frames were lost in this measurement. Restart it.");
            }
            request.plan = request.plan.with_generation(context.generation);
            Ok(())
        })();
        if let Err(reason) = result {
            self.refusal = Some(reason.into());
            return Err(reason.into());
        }
        self.request = Some(request);
        self.pending = Some(Pending {
            started: now,
            drain: None,
        });
        Ok(())
    }

    fn auth(request: SdoRequest, armed: bool) -> TxAuthorization {
        TxAuthorization::new([request.plan.endpoint().channel]).with_allow_physical(armed)
    }

    fn live<'a>(&self, request: SdoRequest, tx: &'a TxAuthorization, now: Duration) -> Live<'a> {
        let endpoint = request.plan.endpoint();
        let state = self.fresh_state(request, now);
        Live {
            device: Authorization {
                endpoint,
                permission: if request.plan.is_write() && request.write_confirmed {
                    Permission::ReadWrite
                } else {
                    Permission::ReadOnly
                },
                state,
            },
            revision: endpoint.generation,
            transmit: tx,
        }
    }

    fn fresh_state(&self, request: SdoRequest, now: Duration) -> Option<Heartbeat> {
        let endpoint = request.plan.endpoint();
        self.nodes.get(&endpoint.channel.get())?.heartbeat[usize::from(endpoint.node.get() - 1)]
            .filter(|(_, observed)| now.saturating_sub(*observed) < request.heartbeat_timeout)
            .map(|(state, _)| state)
    }

    fn ready_state(plan: Plan, state: Option<Heartbeat>) -> bool {
        if plan.is_write() {
            state == Some(Heartbeat::PreOperational)
        } else {
            matches!(
                state,
                Some(Heartbeat::Operational | Heartbeat::PreOperational)
            )
        }
    }

    pub fn reject(&mut self, reason: &str, scheduler: &mut TxScheduler) {
        self.pending = None;
        if let Some(read) = &mut self.read {
            read.cancel(scheduler);
        }
        self.refusal = Some(reason.into());
        self.dirty = true;
    }

    pub fn cancel(&mut self, scheduler: &mut TxScheduler) {
        if self.busy() {
            self.reject(
                "Cancelled by central stop, disarm or capture shutdown",
                scheduler,
            );
        }
    }

    pub fn tick(&mut self, scheduler: &mut TxScheduler, armed: bool, now: Duration) {
        if !self.busy() {
            return;
        }
        self.dirty = true;
        let Some(request) = self.request else {
            self.reject("Missing operation selection", scheduler);
            return;
        };
        let Some(context) = self.context else {
            self.reject("Physical capture context lost", scheduler);
            return;
        };
        if !armed || self.loss {
            self.reject("Transmission disarmed or capture evidence lost", scheduler);
            return;
        }
        let auth = Self::auth(request, armed);
        let live = self.live(request, &auth, now);
        let delivered = self.delivered();
        if let Some(pending) = &mut self.pending {
            let drain = pending.drain.get_or_insert_with(|| Drain::new(&context));
            let drained = drain.reached(context, delivered);
            let elapsed = now.saturating_sub(pending.started);
            let endpoint = request.plan.endpoint();
            let last_sdo = self
                .nodes
                .get(&endpoint.channel.get())
                .and_then(|nodes| nodes.last_sdo[usize::from(endpoint.node.get() - 1)]);
            // An SDO response names no request, so a late answer to another
            // client must not be taken for ours: wait for a quiet route.
            let quiet = last_sdo.is_none_or(|last| now.saturating_sub(last) >= QUIET_WINDOW);
            let ready = Self::ready_state(request.plan, live.device.state);
            if elapsed >= PREFLIGHT_LIMIT {
                let reason = if !ready {
                    "No fresh heartbeat with the required node state"
                } else if !quiet {
                    "Another sender keeps using the SDO channel of this node"
                } else {
                    context
                        .problem()
                        .unwrap_or("Timeout reading the received frames")
                };
                self.reject(reason, scheduler);
                return;
            }
            if elapsed < QUIET_WINDOW || !quiet || !ready {
                return;
            }
            let Some(sequence) = drained.and(self.last_sequence) else {
                return;
            };
            let config = Config {
                endpoint: request.plan.endpoint(),
                max_payload: MAX_READ_BYTES,
                confirmation_timeout: Duration::from_millis(750),
                response_timeout: Duration::from_millis(750),
                transfer_timeout: Duration::from_secs(30),
            };
            match PhysicalRead::start(request.plan, config, live, scheduler, now, sequence) {
                Ok(read) => {
                    self.read = Some(read);
                    self.final_drain = None;
                    self.verified = None;
                    self.pending = None;
                }
                Err(error) => {
                    self.reject(&format!("SDO admission: {error:?}"), scheduler);
                    return;
                }
            }
        }
        if !context.healthy() {
            self.reject(
                "CAN controller problem or transmit permission lost",
                scheduler,
            );
            return;
        }
        let Some(read) = &mut self.read else {
            return;
        };
        if read.drive(live, scheduler, now).is_err() {
            return;
        }
        if matches!(read.state(), State::AwaitingDrain(_)) {
            let (started, drain) = self
                .final_drain
                .get_or_insert_with(|| (now, Drain::new(&context)));
            if now.saturating_sub(*started) >= FINAL_DRAIN_LIMIT {
                self.reject("Final hardware and subscriber drain timed out", scheduler);
                return;
            }
            if let Some(sequence) = drain.reached(context, delivered).and(self.last_sequence) {
                if read.verify_drained(sequence, live, scheduler, now).is_ok() {
                    if let Some(echo) = read.final_echo() {
                        self.verified = match read.state() {
                            State::Verified(result) => Some(Arc::new(VerifiedTransfer {
                                bytes: result.bytes.to_vec(),
                                interpretation: result.interpretation,
                                completion: result.completion,
                                echo,
                            })),
                            State::Acknowledged { plan, completion } => {
                                Some(Arc::new(VerifiedTransfer {
                                    bytes: plan.bytes().to_vec(),
                                    interpretation: Interpretation::Scalar(plan.value()),
                                    completion,
                                    echo,
                                }))
                            }
                            _ => None,
                        };
                    }
                }
            }
        }
    }

    /// Must receive the original requests before conversion to desktop
    /// emissions. A refused SDO request never falls through to the bridge.
    pub fn dispatch(
        &mut self,
        request: &TxRequest,
        scheduler: &mut TxScheduler,
        armed: bool,
        now: Duration,
    ) -> bool {
        // Other senders are never blocked, not even on the SDO route.
        if self
            .read
            .as_ref()
            .is_none_or(|read| !read.owns_job(request.job))
        {
            return true;
        }
        let Some(selection) = self.request else {
            return false;
        };
        let auth = Self::auth(selection, armed);
        let live = self.live(selection, &auth, now);
        let Some(read) = &mut self.read else {
            return true;
        };
        match read.dispatch(request, live, scheduler, now) {
            Ok(Routed::Unrelated)
            | Ok(Routed::Endpoint {
                result: Dispatch::Authorized,
                ..
            }) => true,
            _ => {
                self.dirty = true;
                false
            }
        }
    }

    /// Consume every report owned by SDO, including retired requests.
    /// No generic confirmation is allowed for these request IDs.
    pub fn report(
        &mut self,
        id: RequestId,
        result: Result<(), TxFailure>,
        scheduler: &mut TxScheduler,
        armed: bool,
        now: Duration,
    ) -> bool {
        if self.read.as_ref().is_none_or(|read| !read.owns_request(id)) {
            return false;
        }
        let selection = self.request.expect("registered read selection");
        let auth = Self::auth(selection, armed);
        let live = self.live(selection, &auth, now);
        let read = self.read.as_mut().expect("owned request");
        let _ = read.driver_report(id, result, live, scheduler, now);
        self.dirty = true;
        true
    }

    /// Track original source order and passive preflight evidence independent
    /// of panel visibility, then feed exact observations to the active read.
    pub fn observe(
        &mut self,
        frames: &[Observed<CanFrame>],
        scheduler: &mut TxScheduler,
        armed: bool,
        now: Duration,
    ) {
        // Channels of a multi-channel capture share a merged sequence; their
        // loss is part of the channel's context.
        let single = self.context.filter(|context| !context.relay);
        for frame in frames {
            if let Some(context) = single {
                if context.virtual_bus && frame.channel != context.channel {
                    // The virtual capture interleaves its channels in one sequence.
                    continue;
                }
                if frame.id.source != context.source || frame.channel != context.channel {
                    self.loss = true;
                    continue;
                }
                if context.virtual_bus {
                    self.loss |= self
                        .last_sequence
                        .is_some_and(|last| frame.id.sequence <= last);
                } else {
                    let expected = self
                        .last_sequence
                        .map_or(Some(0), |last| last.checked_add(1));
                    self.loss |= expected != Some(frame.id.sequence)
                        || frame.timestamp.origin != TimestampOrigin::Hardware
                        || frame.timestamp.quality == TimestampQuality::Discontinuous;
                }
            }
            self.last_sequence = Some(frame.id.sequence);
            if !frame.value.id().is_extended() {
                let id = frame.value.id().raw();
                let nodes = self.nodes.entry(frame.channel.get()).or_default();
                if let Some(node) = match id {
                    0x601..=0x67f => Some(id - 0x601),
                    0x581..=0x5ff => Some(id - 0x581),
                    _ => None,
                } {
                    nodes.last_sdo[node as usize] = Some(now);
                }
                if id == 0 || (0x701..=0x77f).contains(&id) {
                    match canopen::decode(&frame.value) {
                        Ok(Some(Message::Heartbeat(node, state)))
                            if frame.direction == EventDirection::Rx =>
                        {
                            nodes.heartbeat[usize::from(node.get() - 1)] = Some((state, now));
                        }
                        Ok(Some(Message::Nmt(target, _))) => match target {
                            NmtTarget::All => nodes.heartbeat.fill(None),
                            NmtTarget::Node(node) => {
                                nodes.heartbeat[usize::from(node.get() - 1)] = None;
                            }
                        },
                        Err(_) => {
                            // A malformed heartbeat/NMT cannot preserve readiness.
                            nodes.heartbeat.fill(None);
                        }
                        _ => {}
                    }
                }
            }
            if self.loss && self.busy() {
                self.reject("Capture sequence or timestamp evidence lost", scheduler);
                continue;
            }
            if !self.busy() || self.pending.is_some() || self.read.is_none() {
                continue;
            }
            let selection = self.request.expect("registered read selection");
            let endpoint = selection.plan.endpoint();
            if frame.channel != endpoint.channel {
                continue;
            }
            if !Self::ready_state(selection.plan, self.fresh_state(selection, now)) {
                self.reject("Required fresh heartbeat state lost", scheduler);
                continue;
            }
            let node = u32::from(endpoint.node.get());
            let id = frame.value.id().raw();
            if frame.value.id().is_extended()
                || (id != 0x580 + node && id != 0x600 + node && id != 0x700 + node)
            {
                continue;
            }
            let auth = Self::auth(selection, armed);
            let live = self.live(selection, &auth, now);
            let read = self.read.as_mut().expect("active read");
            let _ = read.observe(endpoint.generation, frame, live, scheduler, now);
            self.dirty = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hardware_source::{BridgeChannel, TxBackend, TxBridge},
        send_engine::{PhysicalChannel, RowJob, Schedule, TxCommand, TxEngine, TxTarget},
    };
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::RawEventId,
        time::{ClockDomainId, EventTimestamp, TimestampResolution},
    };
    use canexus_hardware::{
        worker::{TxFault, TxReport},
        BusHealth, ChannelCaps,
    };
    use canexus_plugin_canopen::canopen::{
        dictionary::Address, sdo::client::Endpoint, tools::live_read::ReadPlan, NodeId,
    };
    use std::{cell::RefCell, collections::VecDeque, time::Instant};

    const SOURCE: SourceId = SourceId::new(1);
    const CHANNEL: ChannelId = ChannelId::new(2);
    const GENERATION: u64 = 9;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    fn request() -> SdoRequest {
        SdoRequest {
            plan: ReadPlan::raw(
                Endpoint {
                    source: SOURCE,
                    channel: CHANNEL,
                    node: NodeId::new(3).unwrap(),
                    generation: 0,
                },
                Address::new(0x2000, 0),
            )
            .unwrap()
            .into(),
            heartbeat_timeout: ms(1000),
            exclusive_bench: true,
            write_confirmed: false,
        }
    }

    fn frame(id: u16, data: &[u8]) -> CanFrame {
        CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            u8::try_from(data.len()).unwrap(),
            data,
        )
        .unwrap()
    }

    #[derive(Default)]
    struct Mock {
        armed: bool,
        queued: VecDeque<(RequestId, CanFrame)>,
        reports: VecDeque<TxReport>,
    }

    impl TxBackend for RefCell<Mock> {
        fn arm(&self) -> Result<(), TxFault> {
            self.borrow_mut().armed = true;
            Ok(())
        }

        fn disarm(&self) {
            self.borrow_mut().armed = false;
        }

        fn is_armed(&self) -> bool {
            self.borrow().armed
        }

        fn submit(&self, request: RequestId, frame: CanFrame) -> Result<(), TxFault> {
            let mut state = self.borrow_mut();
            if !state.armed {
                return Err(TxFault::Disarmed);
            }
            state.queued.push_back((request, frame));
            Ok(())
        }

        fn withdraw_stale(&self, pending: &mut dyn FnMut(RequestId) -> bool) -> usize {
            let mut state = self.borrow_mut();
            let before = state.queued.len();
            state.queued.retain(|(id, _)| pending(*id));
            before - state.queued.len()
        }

        fn take_reports(&self, max: usize) -> Vec<TxReport> {
            let mut state = self.borrow_mut();
            let count = max.min(state.reports.len());
            state.reports.drain(..count).collect()
        }
    }

    struct Fixture {
        engine: TxEngine,
        bridge: TxBridge<RefCell<Mock>>,
        health: Health,
        next: u64,
        loss: u64,
    }

    impl Fixture {
        fn new() -> Self {
            let mut engine = TxEngine::with_target(&TxTarget::Physical {
                channels: vec![PhysicalChannel {
                    channel: CHANNEL.get(),
                    label: "fixture".into(),
                    transmit: true,
                    fd: false,
                }],
            });
            let bridge = TxBridge::with_channels(vec![BridgeChannel {
                channel: CHANNEL.get(),
                label: "fixture".into(),
                transmit: true,
                backend: RefCell::new(Mock::default()),
            }]);
            bridge.apply(&mut engine, TxCommand::Arm(true), Duration::ZERO);
            let health = Health {
                phase: Phase::Running,
                caps: Some(ChannelCaps {
                    transmit: true,
                    shared_without_init: false,
                }),
                bus: BusHealth {
                    state: BusState::ErrorActive,
                    chip_state_reports: 1,
                    ..BusHealth::default()
                },
                ..Health::default()
            };
            let mut fixture = Self {
                engine,
                bridge,
                health,
                next: 0,
                loss: 0,
            };
            fixture.refresh();
            fixture.observe(EventDirection::Rx, frame(0x703, &[127]), 0);
            fixture.empty_poll();
            fixture
        }

        fn refresh(&mut self) {
            self.health.tx_armed = self.bridge.backend().is_armed();
            self.engine.update_canopen_context(Context {
                source: SOURCE,
                channel: CHANNEL,
                generation: GENERATION,
                health: self.health,
                capture_loss: self.loss,
                virtual_bus: false,
                relay: false,
            });
        }

        fn event(
            &mut self,
            direction: EventDirection,
            value: CanFrame,
            at: u64,
        ) -> Observed<CanFrame> {
            let event = Observed {
                id: RawEventId {
                    source: SOURCE,
                    sequence: self.next,
                },
                channel: CHANNEL,
                timestamp: EventTimestamp::new(
                    at,
                    ClockDomainId::new(1),
                    TimestampResolution::new(1_000_000, 1).unwrap(),
                    TimestampOrigin::Hardware,
                    TimestampQuality::Uncorrelated,
                ),
                direction,
                value,
            };
            self.health.last_received_sequence = Some(self.next);
            self.next += 1;
            self.health.received_frames = self.next;
            self.health.submitted_frames = self.next;
            event
        }

        fn observe(&mut self, direction: EventDirection, value: CanFrame, at: u64) {
            let event = self.event(direction, value, at);
            self.engine.feed_frames(&[event], ms(at));
        }

        fn empty_poll(&mut self) {
            self.health.rx_drain.empty_polls += 1;
            self.health.rx_drain.through_sequence = self.health.last_received_sequence;
        }

        fn start(&mut self) {
            self.engine.apply(TxCommand::CanopenSdo(request()), ms(0));
            self.tick(0);
        }

        fn tick(&mut self, now: u64) {
            self.refresh();
            let emissions = self.engine.step(ms(now), 16);
            self.bridge.execute(&mut self.engine, emissions, ms(now));
        }

        fn admit(&mut self) {
            self.start();
            self.empty_poll();
            self.tick(250);
            assert_eq!(self.bridge.backend().borrow().queued.len(), 1);
        }

        fn accept(&mut self, now: u64) -> CanFrame {
            let (request, frame) = self
                .bridge
                .backend()
                .borrow_mut()
                .queued
                .pop_front()
                .unwrap();
            self.bridge
                .backend()
                .borrow_mut()
                .reports
                .push_back(TxReport {
                    request,
                    at: Instant::now(),
                    result: Ok(()),
                });
            self.health.tx_accepted += 1;
            self.bridge.pump_reports(&mut self.engine, ms(now));
            frame
        }

        fn candidate(&mut self) {
            self.admit();
            let request = self.accept(251);
            assert_eq!(self.engine.snapshot().totals.pending, 1);
            self.observe(EventDirection::Tx, request, 252);
            self.observe(
                EventDirection::Rx,
                frame(0x583, &[0x4f, 0, 0x20, 0, 42, 0, 0, 0]),
                253,
            );
            assert_eq!(
                self.engine.snapshot().canopen.phase,
                SdoPhase::AwaitingDrain
            );
            self.tick(254);
        }
    }

    #[test]
    fn read_uses_actual_bridge_and_requires_fresh_preflight_and_final_drain() {
        let mut fixture = Fixture::new();
        fixture.start();
        fixture.tick(250);
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
        fixture.empty_poll();
        fixture.tick(251);
        let sent = fixture.accept(252);
        assert_eq!(sent.data(), &[0x40, 0, 0x20, 0, 0, 0, 0, 0]);
        assert_eq!(fixture.engine.snapshot().totals.pending, 1);
        fixture.observe(EventDirection::Tx, sent, 253);
        fixture.observe(
            EventDirection::Rx,
            frame(0x583, &[0x4f, 0, 0x20, 0, 42, 0, 0, 0]),
            254,
        );
        fixture.tick(255);
        fixture.tick(256);
        assert_eq!(
            fixture.engine.snapshot().canopen.phase,
            SdoPhase::AwaitingDrain
        );
        // Driver has drained a newer frame, but the subscriber has not yet
        // delivered that sequence. A driver-empty report alone is insufficient.
        fixture.health.last_received_sequence = Some(fixture.next);
        fixture.health.received_frames += 1;
        fixture.health.submitted_frames += 1;
        fixture.empty_poll();
        fixture.tick(257);
        assert_eq!(
            fixture.engine.snapshot().canopen.phase,
            SdoPhase::AwaitingDrain
        );
        fixture.observe(EventDirection::Rx, frame(0x123, &[1]), 258);
        fixture.tick(259);
        let status = fixture.engine.snapshot();
        let SdoPhase::Verified(result) = status.canopen.phase else {
            panic!("expected verified physical read");
        };
        assert_eq!(result.bytes, [42]);
        assert_eq!(result.completion.response.event.sequence, 2);
        assert_eq!(result.echo.id.sequence, 1);
        assert_eq!(
            status.canopen.plan.unwrap().endpoint().generation,
            GENERATION
        );
        assert_eq!(status.totals.pending, 0);
        assert_eq!(
            status
                .log
                .iter()
                .filter(|entry| entry.text.contains("confirmed #"))
                .count(),
            1
        );
        fixture
            .engine
            .apply(TxCommand::CanopenSdo(request()), ms(260));
        // Another read in the same measurement waits for a quiet SDO route.
        assert_eq!(fixture.engine.snapshot().canopen.phase, SdoPhase::Preparing);
        fixture.tick(261);
        fixture.empty_poll();
        fixture.tick(400);
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
        fixture.tick(520);
        let sent = fixture.accept(521);
        fixture.observe(EventDirection::Tx, sent, 522);
        fixture.observe(
            EventDirection::Rx,
            frame(0x583, &[0x4f, 0, 0x20, 0, 43, 0, 0, 0]),
            523,
        );
        fixture.tick(524);
        fixture.empty_poll();
        fixture.tick(525);
        let SdoPhase::Verified(result) = fixture.engine.snapshot().canopen.phase else {
            panic!("expected the second verified read");
        };
        assert_eq!(result.bytes, [43]);
    }

    /// Evidence of the SDO channel in a multi-channel capture: `delivered`
    /// counts in the worker's own sequence.
    fn sdo_relay_tick(f: &mut Fixture, now: u64, delivered: Option<u64>) {
        f.health.tx_armed = true;
        f.engine.update_canopen_relay(
            Context {
                source: SOURCE,
                channel: CHANNEL,
                generation: GENERATION,
                health: f.health,
                capture_loss: f.loss,
                virtual_bus: false,
                relay: true,
            },
            delivered,
        );
        let emissions = f.engine.step(ms(now), 16);
        f.bridge.execute(&mut f.engine, emissions, ms(now));
    }

    /// A frame of the merged capture, numbered independently of the worker.
    fn merged(f: &mut Fixture, sequence: u64, channel: u32, value: CanFrame, at: u64) {
        let direction = if value.id().raw() == 0x603 && channel == CHANNEL.get() {
            EventDirection::Tx
        } else {
            EventDirection::Rx
        };
        let counters = (f.health, f.next);
        let mut event = f.event(direction, value, at);
        if channel != CHANNEL.get() {
            // Other channels have their own worker.
            (f.health, f.next) = counters;
        }
        event.channel = ChannelId::new(channel);
        event.id.sequence = sequence;
        f.engine.feed_frames(&[event], ms(at));
    }

    #[test]
    fn sdo_runs_on_one_channel_of_a_multi_channel_capture() {
        let other = CHANNEL.get() + 1;
        let answer = |value| frame(0x583, &[0x4f, 0, 0x20, 0, value, 0, 0, 0]);
        let mut f = Fixture::new();
        f.next = 0;
        f.health.received_frames = 0;
        f.health.submitted_frames = 0;
        f.health.last_received_sequence = None;
        f.engine.canopen = Controller::default();
        // The same node number on another channel is another node.
        merged(&mut f, 100, other, frame(0x703, &[127]), 0);
        sdo_relay_tick(&mut f, 0, None);
        f.engine.apply(TxCommand::CanopenSdo(request()), ms(0));
        for now in [10, 1500, 3000] {
            f.empty_poll();
            sdo_relay_tick(&mut f, now, None);
            assert!(f.bridge.backend().borrow().queued.is_empty());
        }
        let phase = f.engine.snapshot().canopen.phase;
        assert!(
            matches!(&phase, SdoPhase::Failed(reason) if reason.contains("heartbeat")),
            "{phase:?}"
        );

        merged(&mut f, 101, CHANNEL.get(), frame(0x703, &[127]), 3100);
        f.engine.apply(TxCommand::CanopenSdo(request()), ms(3100));
        sdo_relay_tick(&mut f, 3101, Some(0));
        merged(&mut f, 102, other, answer(1), 3340);
        f.empty_poll();
        // Its worker's frame 0 is still on the way through the merge.
        sdo_relay_tick(&mut f, 3351, None);
        assert!(f.bridge.backend().borrow().queued.is_empty());
        sdo_relay_tick(&mut f, 3352, Some(0));
        assert_eq!(f.bridge.backend().borrow().queued.len(), 1);
        let sent = f.accept(3353);
        merged(&mut f, 103, CHANNEL.get(), sent, 3354);
        // The answer of the other channel's node is not ours.
        merged(&mut f, 104, other, answer(1), 3355);
        merged(&mut f, 105, CHANNEL.get(), answer(42), 3356);
        sdo_relay_tick(&mut f, 3357, Some(1));
        f.empty_poll();
        sdo_relay_tick(&mut f, 3358, Some(1));
        let phase = f.engine.snapshot().canopen.phase;
        assert_eq!(phase, SdoPhase::AwaitingDrain, "answer not yet drained");
        sdo_relay_tick(&mut f, 3359, Some(2));
        let SdoPhase::Verified(result) = f.engine.snapshot().canopen.phase else {
            panic!("{:?}", f.engine.snapshot().canopen.phase);
        };
        assert_eq!(result.bytes, [42]);
        assert_eq!(result.completion.response.event.sequence, 105);

        // Loss in the shared capture ends an SDO operation with a reason.
        f.loss = 1;
        sdo_relay_tick(&mut f, 3400, Some(2));
        f.engine.apply(TxCommand::CanopenSdo(request()), ms(3400));
        let phase = f.engine.snapshot().canopen.phase;
        assert!(
            matches!(&phase, SdoPhase::Failed(reason) if reason.contains("Frames were lost")),
            "{phase:?}"
        );
    }

    #[test]
    fn stop_all_withdraws_unclaimed_sdo_from_actual_bridge_queue() {
        let mut fixture = Fixture::new();
        fixture.admit();
        fixture
            .bridge
            .apply(&mut fixture.engine, TxCommand::StopAll, ms(251));
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
        assert_eq!(fixture.engine.snapshot().totals.pending, 0);
        assert!(matches!(
            fixture.engine.snapshot().canopen.phase,
            SdoPhase::Failed(_)
        ));
        fixture.tick(252);
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
    }

    #[test]
    fn loss_disarm_or_stopped_capture_invalidates_provisional_response() {
        for case in 0..3 {
            let mut fixture = Fixture::new();
            fixture.candidate();
            fixture.empty_poll();
            match case {
                0 => fixture.loss = 1,
                1 => fixture
                    .bridge
                    .apply(&mut fixture.engine, TxCommand::Arm(false), ms(255)),
                _ => fixture
                    .engine
                    .dispose(canexus_core::transmit::DisposeReason::AdapterDisconnected),
            }
            fixture.tick(256);
            assert!(matches!(
                fixture.engine.snapshot().canopen.phase,
                SdoPhase::Failed(_)
            ));
        }
    }

    #[test]
    fn competing_master_and_missing_arm_fail_without_transmitting() {
        let mut fixture = Fixture::new();
        fixture.start();
        for now in (0..=3000).step_by(100) {
            let foreign = frame(0x603, &[0x40, 0, 0x20, 0, 0, 0, 0, 0]);
            fixture.observe(EventDirection::Rx, foreign, now);
            fixture.observe(EventDirection::Rx, frame(0x703, &[127]), now);
            fixture.empty_poll();
            fixture.tick(now);
            assert!(fixture.bridge.backend().borrow().queued.is_empty());
        }
        let phase = fixture.engine.snapshot().canopen.phase;
        assert!(
            matches!(&phase, SdoPhase::Failed(reason) if reason.contains("Another sender")),
            "{phase:?}"
        );

        let mut fixture = Fixture::new();
        fixture
            .bridge
            .apply(&mut fixture.engine, TxCommand::Arm(false), ms(0));
        fixture.start();
        assert!(matches!(
            fixture.engine.snapshot().canopen.phase,
            SdoPhase::Failed(_)
        ));
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
    }

    fn row(id: u16, data: &[u8], schedule: Schedule) -> RowJob {
        RowJob::Frame {
            channel: CHANNEL,
            frame: frame(id, data),
            schedule,
        }
    }

    fn every(period: u64) -> Schedule {
        Schedule::Cyclic {
            initial_delay: Duration::ZERO,
            period: ms(period),
            repetitions: None,
        }
    }

    impl Fixture {
        fn send_row(&mut self, number: u64, job: RowJob, now: u64) {
            let command = TxCommand::Start { row: number, job };
            self.bridge.apply(&mut self.engine, command, ms(now));
        }

        /// Accepts and echoes everything queued, except requests on `held`.
        fn echo_rows(&mut self, held: u32, now: u64) -> usize {
            let mut kept = VecDeque::new();
            let mut echoed = 0;
            while !self.bridge.backend().borrow().queued.is_empty() {
                let front = self.bridge.backend().borrow().queued[0];
                if front.1.id().raw() == held {
                    self.bridge.backend().borrow_mut().queued.pop_front();
                    kept.push_back(front);
                    continue;
                }
                let sent = self.accept(now);
                self.observe(EventDirection::Tx, sent, now);
                echoed += 1;
            }
            self.bridge.backend().borrow_mut().queued = kept;
            echoed
        }
    }

    /// Rows and NMT send before and while an SDO read runs (DEV-DEC-083).
    #[test]
    fn rows_and_nmt_send_before_and_during_an_sdo_read() {
        use canexus_plugin_canopen::canopen::NmtCommand;
        let mut fixture = Fixture::new();
        fixture.send_row(1, row(0x123, &[1], every(10)), 0);
        fixture.tick(0);
        assert_eq!(fixture.echo_rows(0x603, 0), 1);
        fixture.start();
        fixture.send_row(2, row(0x124, &[2], every(10)), 1);
        assert_eq!(fixture.engine.row_error(2), None);
        let nmt = super::super::nmt::Request {
            serial: 1,
            channel: CHANNEL,
            target: NmtTarget::Node(NodeId::new(9).unwrap()),
            command: NmtCommand::Start,
            broadcast_confirmed: false,
            heartbeat_timeout: ms(1000),
        };
        let mut rows = 0;
        let mut answered = None;
        for now in (10..=400).step_by(10) {
            if now == 100 {
                fixture.engine.begin_nmt(nmt, SOURCE, ms(now));
                assert!(fixture.engine.nmt_status().busy());
            }
            fixture.empty_poll();
            fixture.tick(now);
            rows += fixture.echo_rows(0x603, now);
            if answered.is_none() && !fixture.bridge.backend().borrow().queued.is_empty() {
                answered = Some(now);
                let sent = fixture.accept(now);
                fixture.observe(EventDirection::Tx, sent, now);
                fixture.observe(
                    EventDirection::Rx,
                    frame(0x583, &[0x4f, 0, 0x20, 0, 42, 0, 0, 0]),
                    now + 1,
                );
            }
        }
        assert!(answered.is_some());
        assert_eq!(
            fixture.engine.nmt_status().phase,
            super::super::nmt::Phase::DriverAccepted
        );
        let status = fixture.engine.snapshot();
        assert!(
            matches!(status.canopen.phase, SdoPhase::Verified(_)),
            "{:?}",
            status.canopen.phase
        );
        assert!(rows > 70, "{rows}");
        assert_eq!(status.active.len(), 2, "both rows keep sending");
    }

    /// A row on the SDO route is sent; the read then reports the disturbance.
    #[test]
    fn a_row_on_the_sdo_route_is_sent_and_ends_the_read() {
        let mut fixture = Fixture::new();
        fixture.admit();
        let request = &[0x40, 0, 0x10, 0, 0, 0, 0, 0];
        fixture.send_row(1, row(0x603, request, Schedule::OneShot), 251);
        fixture.tick(251);
        assert_eq!(fixture.bridge.backend().borrow().queued.len(), 2);
        let sent = fixture.accept(252);
        fixture.observe(EventDirection::Tx, sent, 252);
        let foreign = fixture.accept(253);
        assert_eq!(foreign.data(), request);
        fixture.observe(EventDirection::Tx, foreign, 253);
        let phase = fixture.engine.snapshot().canopen.phase;
        assert!(matches!(phase, SdoPhase::Failed(_)), "{phase:?}");
        assert!(fixture.engine.is_armed());
        // The next read first waits until the route is quiet.
        fixture
            .engine
            .apply(TxCommand::CanopenSdo(super::tests::request()), ms(260));
        fixture.tick(260);
        fixture.send_row(2, row(0x603, request, every(100)), 260);
        for now in (270..3400).step_by(10) {
            fixture.empty_poll();
            if now % 500 == 0 {
                fixture.observe(EventDirection::Rx, frame(0x703, &[127]), now);
            }
            fixture.tick(now);
            fixture.echo_rows(0, now);
        }
        let phase = fixture.engine.snapshot().canopen.phase;
        assert!(
            matches!(&phase, SdoPhase::Failed(reason) if reason.contains("Another sender")),
            "{phase:?}"
        );
    }

    #[test]
    fn unknown_bus_health_cannot_admit_read() {
        let mut fixture = Fixture::new();
        fixture.health.bus.state = BusState::Unknown;
        fixture.start();
        fixture.empty_poll();
        fixture.tick(250);
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
        fixture.tick(3000);
        assert!(matches!(
            fixture.engine.snapshot().canopen.phase,
            SdoPhase::Failed(_)
        ));
    }

    fn write_request() -> SdoRequest {
        use canexus_plugin_canopen::canopen::{
            eds::{Description, Format, Limits},
            tools::live_write::WritePlan,
        };
        let mut request = request();
        let endpoint = request.plan.endpoint();
        let description = Description::parse(
            include_bytes!("../canopen_fixture.eds"),
            Format::Eds,
            Some(endpoint.node),
            Limits::default(),
        )
        .unwrap();
        request.plan = Plan::Write(
            WritePlan::described(endpoint, &description, Address::new(0x2000, 0), "42").unwrap(),
        );
        request.write_confirmed = true;
        request
    }

    #[test]
    fn typed_download_through_actual_bridge_shows_only_acknowledgement() {
        let mut fixture = Fixture::new();
        fixture
            .engine
            .apply(TxCommand::CanopenSdo(write_request()), ms(0));
        fixture.tick(0);
        fixture.empty_poll();
        fixture.tick(250);
        let sent = fixture.accept(251);
        assert_eq!(sent.data(), &[0x23, 0, 0x20, 0, 42, 0, 0, 0]);
        assert_eq!(fixture.engine.snapshot().totals.pending, 1);
        fixture.observe(EventDirection::Tx, sent, 252);
        fixture.observe(
            EventDirection::Rx,
            frame(0x583, &[0x60, 0, 0x20, 0, 0, 0, 0, 0]),
            253,
        );
        fixture.tick(254);
        assert_eq!(
            fixture.engine.canopen_status().phase,
            SdoPhase::AwaitingDrain
        );
        fixture.empty_poll();
        fixture.tick(255);
        let SdoPhase::Acknowledged(result) = fixture.engine.canopen_status().phase else {
            panic!("expected drained write acknowledgement, not readback");
        };
        assert_eq!(result.bytes, [42, 0, 0, 0]);
    }

    #[test]
    fn download_without_separate_confirmation_or_preoperational_state_does_not_send() {
        let mut fixture = Fixture::new();
        let mut request = write_request();
        request.write_confirmed = false;
        fixture.engine.apply(TxCommand::CanopenSdo(request), ms(0));
        fixture.tick(0);
        assert!(matches!(
            fixture.engine.canopen_status().phase,
            SdoPhase::Failed(_)
        ));
        assert!(fixture.bridge.backend().borrow().queued.is_empty());

        let mut fixture = Fixture::new();
        fixture.observe(EventDirection::Rx, frame(0x703, &[5]), 0);
        fixture
            .engine
            .apply(TxCommand::CanopenSdo(write_request()), ms(0));
        fixture.tick(0);
        fixture.empty_poll();
        fixture.tick(250);
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
        fixture.tick(3000);
        assert!(matches!(
            fixture.engine.canopen_status().phase,
            SdoPhase::Failed(_)
        ));
    }

    #[test]
    fn changing_heartbeat_state_withdraws_queued_download() {
        let mut fixture = Fixture::new();
        fixture
            .engine
            .apply(TxCommand::CanopenSdo(write_request()), ms(0));
        fixture.tick(0);
        fixture.empty_poll();
        fixture.tick(250);
        assert_eq!(fixture.bridge.backend().borrow().queued.len(), 1);
        fixture.observe(EventDirection::Rx, frame(0x703, &[5]), 251);
        fixture.tick(252);
        assert!(fixture.bridge.backend().borrow().queued.is_empty());
        assert!(matches!(
            fixture.engine.canopen_status().phase,
            SdoPhase::Failed(_)
        ));
    }
    fn probe() -> crate::send_engine::xcp::Probe {
        crate::send_engine::xcp::Probe {
            mode: crate::send_engine::xcp::Mode::Check,
            identity: None,
            source: SOURCE,
            generation: GENERATION,
            channel: CHANNEL,
            master: CanId::standard(0x600).unwrap(),
            slave: CanId::standard(0x601).unwrap(),
            exclusive_confirmed: true,
            allocation_confirmed: false,
        }
    }

    fn probe_fixture() -> Fixture {
        let mut f = Fixture::new();
        f.engine.begin_probe(probe(), ms(0));
        f.tick(249);
        assert!(f.bridge.backend().borrow().queued.is_empty());
        f.empty_poll();
        f.tick(250);
        assert_eq!(f.bridge.backend().borrow().queued.len(), 1);
        f
    }

    #[test]
    fn xcp_check_uses_bridge_echo_and_drain_for_both_exchanges() {
        use crate::send_engine::xcp::Phase as XcpPhase;
        let mut f = probe_fixture();
        let connect = f.accept(251);
        assert_eq!(connect.data(), &[0xff, 0]);
        f.observe(EventDirection::Tx, connect, 252);
        f.observe(
            EventDirection::Rx,
            frame(0x601, &[0xff, 1, 0, 8, 8, 0, 1, 1]),
            253,
        );
        f.tick(254);
        assert!(f.bridge.backend().borrow().queued.is_empty());
        f.empty_poll();
        f.tick(255);
        let disconnect = f.accept(256);
        assert_eq!(disconnect.data(), &[0xfe]);
        f.observe(EventDirection::Tx, disconnect, 257);
        f.observe(EventDirection::Rx, frame(0x601, &[0xff]), 258);
        f.tick(259);
        assert!(f.engine.probe_status().busy());
        f.empty_poll();
        f.tick(260);
        assert!(
            matches!(f.engine.probe_status().phase, XcpPhase::Verified(info) if info.max_cto == 8)
        );
        assert_eq!(f.engine.snapshot().totals.pending, 0);
        // A finished session allows a new, separately requested attempt in
        // the same capture; it again waits for quiet and fresh drain evidence.
        f.engine.begin_probe(probe(), ms(261));
        assert!(
            f.engine.probe_status().busy(),
            "{:?}",
            f.engine.probe_status()
        );
        f.tick(600);
        assert!(f.bridge.backend().borrow().queued.is_empty());
        f.empty_poll();
        f.tick(601);
        assert_eq!(f.accept(602).data(), &[0xff, 0]);
        // While it runs, a further request is not admitted.
        let mut other = probe();
        other.master = CanId::standard(0x610).unwrap();
        f.engine.begin_probe(other, ms(603));
        assert_eq!(f.engine.probe_status().probe, Some(probe()));
    }

    /// Evidence of one channel of a multi-channel capture: `delivered` counts
    /// in the worker's own sequence.
    fn relay_tick(f: &mut Fixture, now: u64, delivered: Option<u64>) {
        f.health.tx_armed = true;
        f.engine.update_xcp_relay(
            Context {
                source: SOURCE,
                channel: CHANNEL,
                generation: GENERATION,
                health: f.health,
                capture_loss: f.loss,
                virtual_bus: false,
                relay: true,
            },
            delivered,
        );
        let emissions = f.engine.step(ms(now), 16);
        f.bridge.execute(&mut f.engine, emissions, ms(now));
    }

    fn other_channel(f: &mut Fixture, id: u16, at: u64) {
        let mut event = f.event(EventDirection::Rx, frame(id, &[0xff, 0]), at);
        event.channel = ChannelId::new(CHANNEL.get() + 1);
        event.id.sequence += 1000;
        f.engine.feed_frames(&[event], ms(at));
    }

    #[test]
    fn xcp_check_runs_on_one_busy_channel_of_a_multi_channel_capture() {
        use crate::send_engine::xcp::Phase as XcpPhase;
        let mut f = Fixture::new();
        relay_tick(&mut f, 0, Some(0));
        f.engine.begin_probe(probe(), ms(0));
        relay_tick(&mut f, 1, Some(0));
        // Even the session's own IDs on another channel are not its traffic.
        other_channel(&mut f, 0x600, 2);
        other_channel(&mut f, 0x601, 3);
        let newest = f.health.last_received_sequence.unwrap();
        f.empty_poll();
        // Frames up to the empty driver queue are still on their way.
        relay_tick(&mut f, 250, Some(newest - 1));
        assert!(f.bridge.backend().borrow().queued.is_empty());
        // Newer traffic, never fully caught up, does not hold the session.
        f.health.last_received_sequence = Some(newest + 5);
        f.empty_poll();
        relay_tick(&mut f, 260, Some(newest));
        assert_eq!(f.bridge.backend().borrow().queued.len(), 1);
        for (at, request, reply) in [
            (270, &[0xff, 0][..], &[0xff, 1, 0, 8, 8, 0, 1, 1][..]),
            (280, &[0xfe], &[0xff]),
        ] {
            let sent = f.accept(at);
            assert_eq!(sent.data(), request);
            f.observe(EventDirection::Tx, sent, at + 1);
            other_channel(&mut f, 0x601, at + 2);
            f.observe(EventDirection::Rx, frame(0x601, reply), at + 3);
            f.empty_poll();
            let newest = f.health.last_received_sequence;
            relay_tick(&mut f, at + 4, newest);
        }
        assert!(
            matches!(f.engine.probe_status().phase, XcpPhase::Verified(_)),
            "{:?}",
            f.engine.probe_status()
        );
        // The finished result can be cleared before the same test is repeated.
        f.engine.apply(TxCommand::XcpForget(probe()), ms(300));
        assert_eq!(f.engine.probe_status().phase, XcpPhase::Idle);
    }

    #[test]
    fn xcp_refusals_name_the_channel_problem() {
        use crate::send_engine::xcp::Phase as XcpPhase;
        for (case, expected) in [
            (0, "listen-only"),
            (1, "error frames"),
            (2, "error-passive"),
            (3, "Frames were lost"),
        ] {
            let mut f = Fixture::new();
            match case {
                0 => {
                    f.health.caps = Some(ChannelCaps {
                        transmit: false,
                        shared_without_init: false,
                    });
                }
                1 => f.health.bus.error_frames = 1,
                2 => f.health.bus.state = BusState::ErrorPassive,
                _ => f.loss = 1,
            }
            relay_tick(&mut f, 0, Some(0));
            f.engine.begin_probe(probe(), ms(0));
            let phase = f.engine.probe_status().phase.clone();
            assert!(
                matches!(&phase, XcpPhase::Failed(reason) if reason.contains(expected)),
                "{expected}: {phase:?}"
            );
        }
    }

    #[test]
    fn xcp_silence_names_the_missing_step() {
        use crate::send_engine::xcp::Phase as XcpPhase;
        for (echo, expected) in [
            (false, "no node acknowledged"),
            (true, "did not answer CONNECT"),
        ] {
            let mut f = probe_fixture();
            let connect = f.accept(251);
            if echo {
                f.observe(EventDirection::Tx, connect, 252);
            }
            f.tick(2300);
            let phase = f.engine.probe_status().phase.clone();
            assert!(
                matches!(&phase, XcpPhase::Failed(reason) if reason.contains(expected)),
                "{expected}: {phase:?}"
            );
        }
    }

    /// A script frame shares the TX queue with a running XCP session.
    #[test]
    fn a_script_sends_during_xcp_without_ending_it() {
        let mut f = Fixture::new();
        f.engine.begin_probe(probe(), ms(0));
        assert!(f.engine.probe_status().busy());
        f.engine
            .send_script(probe().channel, frame(0x123, &[1]), ms(1))
            .unwrap();
        f.tick(1);
        assert_eq!(f.accept(1).data(), &[1]);
        assert!(f.engine.probe_status().busy());
    }

    /// Rows send before and during an XCP session; only a frame on the
    /// session's own request ID ends it (DEV-DEC-083).
    #[test]
    fn rows_send_before_and_during_xcp_and_end_it_only_on_its_request_id() {
        use crate::send_engine::xcp::{Mode, Phase as XcpPhase};
        let mut f = Fixture::new();
        f.send_row(1, row(0x123, &[1], every(10)), 0);
        f.tick(0);
        assert_eq!(f.echo_rows(0x600, 0), 1);
        let mut target = probe();
        target.mode = Mode::Session;
        f.engine.begin_probe(target, ms(1));
        assert!(
            f.engine.probe_status().busy(),
            "{:?}",
            f.engine.probe_status()
        );
        f.send_row(2, row(0x124, &[2], every(10)), 1);
        assert_eq!(f.engine.row_error(2), None);
        let mut rows = 0;
        for now in (10..=500).step_by(10) {
            f.empty_poll();
            f.tick(now);
            rows += f.echo_rows(0x600, now);
            if !f.bridge.backend().borrow().queued.is_empty() {
                let sent = f.accept(now);
                assert_eq!(sent.data(), &[0xff, 0]);
                f.observe(EventDirection::Tx, sent, now);
                let reply = frame(0x601, &[0xff, 1, 0, 8, 8, 0, 1, 1]);
                f.observe(EventDirection::Rx, reply, now + 1);
            }
        }
        let phase = f.engine.probe_status().phase.clone();
        assert!(matches!(phase, XcpPhase::Online(_)), "{phase:?}");
        assert!(rows > 90, "{rows}");
        f.send_row(3, row(0x600, &[0xfe], Schedule::OneShot), 505);
        f.tick(505);
        f.echo_rows(0x600, 505);
        let sent = f.accept(505);
        assert_eq!(sent.data(), &[0xfe]);
        f.observe(EventDirection::Tx, sent, 506);
        let phase = f.engine.probe_status().phase.clone();
        assert!(
            matches!(&phase, XcpPhase::Failed(reason) if reason.contains("Another sender")),
            "{phase:?}"
        );
        // The rows continue, and a new session may connect at once.
        f.tick(520);
        assert_eq!(f.echo_rows(0x600, 520), 3, "due at 510, 511 and 520 ms");
        assert!(f.bridge.backend().borrow().queued.is_empty());
        assert!(f.engine.is_armed());
        f.engine.begin_probe(target, ms(521));
        assert!(f.engine.probe_status().busy());
    }

    #[test]
    fn xcp_no_implicit_authority_or_stale_route() {
        let mut f = Fixture::new();
        f.engine.apply(TxCommand::XcpProbe(probe()), ms(0));
        assert!(!f.engine.probe_status().busy());
        let mut stale = probe();
        stale.generation += 1;
        f.engine.begin_probe(stale, ms(0));
        assert!(!f.engine.probe_status().busy());
        f.engine.begin_probe(probe(), ms(0));
        f.observe(EventDirection::Rx, frame(0x600, &[0xff, 0]), 1);
        f.empty_poll();
        f.tick(300);
        assert!(!f.engine.probe_status().busy());
        assert!(f.bridge.backend().borrow().queued.is_empty());
    }

    #[test]
    fn xcp_stop_loss_missing_echo_and_timeout_never_retry() {
        use crate::send_engine::xcp::Phase as XcpPhase;
        for case in 0..4 {
            let mut f = probe_fixture();
            match case {
                0 => f.bridge.apply(&mut f.engine, TxCommand::StopAll, ms(251)),
                1 => {
                    f.loss = 1;
                    f.tick(251);
                }
                2 => {
                    f.accept(251);
                    f.observe(
                        EventDirection::Rx,
                        frame(0x601, &[0xff, 1, 0, 8, 8, 0, 1, 1]),
                        252,
                    );
                }
                _ => {
                    f.accept(251);
                    f.tick(2251);
                }
            }
            f.bridge.reconcile(&mut f.engine, ms(2300));
            assert!(matches!(f.engine.probe_status().phase, XcpPhase::Failed(_)));
            f.tick(2500);
            assert!(f.bridge.backend().borrow().queued.is_empty());
            assert_eq!(f.engine.snapshot().totals.pending, 0);
        }
    }
    #[test]
    fn xcp_drain_baseline_must_follow_capture_context_refresh() {
        let mut f = Fixture::new();
        f.empty_poll(); // happened after startup, before operator confirmation
        f.engine.begin_probe(probe(), ms(0));
        f.tick(260);
        assert!(f.bridge.backend().borrow().queued.is_empty());
        f.empty_poll();
        f.tick(261);
        assert_eq!(f.bridge.backend().borrow().queued.len(), 1);
    }

    #[test]
    fn xcp_rejects_duplicate_response_before_dispatching_disconnect() {
        let mut f = probe_fixture();
        let connect = f.accept(251);
        f.observe(EventDirection::Tx, connect, 252);
        for at in [253, 254] {
            f.observe(
                EventDirection::Rx,
                frame(0x601, &[0xff, 1, 0, 8, 8, 0, 1, 1]),
                at,
            );
        }
        f.empty_poll();
        f.tick(255);
        assert!(matches!(
            f.engine.probe_status().phase,
            crate::send_engine::xcp::Phase::Failed(_)
        ));
        assert!(f.bridge.backend().borrow().queued.is_empty());
    }
    mod xcp_sessions {
        use super::{frame, ms, probe, EventDirection, Fixture, TxCommand};
        use crate::send_engine::xcp::{ContextNews, Expected, Mode, Phase, Probe};
        use canexus_core::xcp::{
            daq::{ListSpec, RESOURCE},
            identity::Compatibility,
        };

        const SPEC: ListSpec = ListSpec {
            list: 1,
            event: 3,
            prescaler: 1,
            timestamp: false,
        };

        fn connect(target: Probe) -> Fixture {
            let mut f = Fixture::new();
            f.engine.begin_probe(target, ms(0));
            f.tick(1);
            f.empty_poll();
            f.tick(250);
            exchange(&mut f, 251, &[0xff, 0], &[0xff, RESOURCE, 0, 8, 8, 0, 1, 1]);
            f
        }

        fn exchange(f: &mut Fixture, at: u64, expected: &[u8], reply: &[u8]) {
            assert_eq!(
                f.bridge.backend().borrow().queued.len(),
                1,
                "{:?}",
                f.engine.probe_status()
            );
            let request = f.accept(at);
            assert_eq!(request.data(), expected);
            f.observe(EventDirection::Tx, request, at + 1);
            f.observe(EventDirection::Rx, frame(0x601, reply), at + 2);
            f.empty_poll();
            f.tick(at + 3);
        }

        fn end(f: &mut Fixture, target: Probe, at: u64) {
            f.engine.apply(TxCommand::XcpEnd(target), ms(at));
            f.tick(at + 1);
            f.empty_poll();
            f.tick(at + 2);
        }

        fn identity() -> Expected {
            Expected::new(128, &[0xab, 0xcd]).unwrap()
        }

        #[test]
        fn xcp_session_admits_matching_identity_and_only_ends_on_exact_request() {
            let target = Probe {
                mode: Mode::Session,
                identity: Some(identity()),
                ..probe()
            };
            let mut f = connect(target);
            exchange(&mut f, 260, &[0xfa, 128], &[0xff, 0, 0, 0, 4, 0, 0, 0]);
            exchange(&mut f, 270, &[0xf5, 4], b"\xffAbCd");
            assert_eq!(
                f.engine.probe_status().compatibility,
                Some(Compatibility::Match)
            );
            // No pending CTO deadline applies to an established idle session.
            f.tick(3000);
            assert!(matches!(f.engine.probe_status().phase, Phase::Online(_)));
            end(
                &mut f,
                Probe {
                    generation: target.generation + 1,
                    ..target
                },
                3010,
            );
            assert!(f.bridge.backend().borrow().queued.is_empty());
            end(&mut f, target, 3020);
            exchange(&mut f, 3030, &[0xfe], &[0xff]);
            assert!(matches!(f.engine.probe_status().phase, Phase::Verified(_)));
            assert!(!f.engine.probe_status().busy());
        }

        #[test]
        fn xcp_mismatched_build_disconnects_before_daq() {
            let target = Probe {
                mode: Mode::Daq(SPEC),
                identity: Some(identity()),
                ..probe()
            };
            let mut f = connect(target);
            exchange(&mut f, 260, &[0xfa, 128], &[0xff, 0, 0, 0, 4, 0, 0, 0]);
            exchange(&mut f, 270, &[0xf5, 4], b"\xff0000");
            exchange(&mut f, 280, &[0xfe], &[0xff]);
            assert_eq!(
                f.engine.probe_status().compatibility,
                Some(Compatibility::Mismatch)
            );
            assert!(!f.engine.probe_status().busy());
            assert!(f.bridge.backend().borrow().queued.is_empty());
        }

        #[test]
        fn xcp_protected_daq_disconnects_without_a_start_command() {
            let mut f = connect(Probe {
                mode: Mode::Daq(SPEC),
                ..probe()
            });
            exchange(&mut f, 260, &[0xfd], &[0xff, 0, RESOURCE, 0, 0, 0]);
            exchange(&mut f, 270, &[0xfe], &[0xff]);
            assert!(!f.engine.probe_status().busy());
            assert!(f.engine.probe_status().reason.is_some());
            assert!(f.bridge.backend().borrow().queued.is_empty());
        }

        #[test]
        fn xcp_daq_unsupported_relative_odt_identification_never_starts() {
            let mut f = connect(Probe {
                mode: Mode::Daq(SPEC),
                ..probe()
            });
            exchange(&mut f, 260, &[0xfd], &[0xff, 0, 0, 0, 0, 0]);
            exchange(&mut f, 270, &[0xda], &[0xff, 0, 4, 0, 8, 0, 2, 0x40]);
            exchange(&mut f, 280, &[0xfe], &[0xff]);
            assert!(!f.engine.probe_status().busy());
            assert!(f.engine.probe_status().reason.is_some());
        }

        #[test]
        fn xcp_rejects_dto_before_start_acknowledgement() {
            let mut f = ready_for_start();
            let start = f.accept(300);
            f.observe(EventDirection::Tx, start, 301);
            f.observe(EventDirection::Rx, frame(0x601, &[0x21, 7]), 302);
            f.empty_poll();
            f.tick(303);
            assert!(matches!(f.engine.probe_status().phase, Phase::Failed(_)));
            assert!(f.bridge.backend().borrow().queued.is_empty());
        }

        /// Plan and target of the ELF variable `speed`, polled or in one DAQ
        /// list.
        fn plan_fixture(
            polled: bool,
        ) -> (
            tempfile::TempDir,
            std::sync::Arc<crate::send_engine::xcp::DynamicPlan>,
            Probe,
        ) {
            use canexus_core::xcp::{
                calibration::{CalibrationSession, Config, MemoryMap},
                dynamic_daq::Signal,
                identity::BuildIdContract,
                metadata::{Definitions, SymbolKey, SymbolRef},
                scalar::ElementMap,
                AddressGranularity, Padding,
            };
            let dir = tempfile::tempdir().unwrap();
            let manifest = dir.path().join("canexus.toml");
            std::fs::write(&manifest, "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n").unwrap();
            let elf = crate::xcp_fixture::identified_fixture(0x2000);
            std::fs::write(dir.path().join("firmware.elf"), elf).unwrap();
            let project = canexus_project::load(&manifest).unwrap();
            let artifact =
                canexus_project::ElfArtifact::load(&project, 0, canexus_project::MAX_ELF_BYTES)
                    .unwrap();
            let maps = [MemoryMap {
                mapping: ElementMap::new(0x2000, 64, 2, 0x100, AddressGranularity::Byte).unwrap(),
                readable: true,
                writable: false,
            }];
            let session = CalibrationSession::new(
                artifact.bytes(),
                Definitions::load(&[], Default::default()).unwrap(),
                Config {
                    endpoint: probe().generation,
                    maps: &maps,
                    identity_contract: BuildIdContract::new(128),
                    max_cto: 8,
                    max_dto: 8,
                    padding: Padding::AllowTrailing,
                    dwarf_limits: Default::default(),
                    ieee754_and_canonical_bool: false,
                },
            )
            .unwrap();
            let symbol = SymbolRef::Direct {
                selector: SymbolKey {
                    root: "speed".into(),
                    unit: Some("motor.c".into()),
                    scope: Some(vec![]),
                    steps: vec![],
                },
            };
            let prepared = session
                .prepare_daq(&[Signal {
                    id: 1,
                    symbol: &symbol,
                }])
                .unwrap();
            let prepared = if polled {
                prepared.with_polled(vec![1], 8).unwrap()
            } else {
                prepared
            };
            let route = Probe {
                mode: if polled {
                    Mode::Poll(0)
                } else {
                    Mode::Daq(ListSpec { list: 0, ..SPEC })
                },
                identity: Some(identity()),
                exclusive_confirmed: false,
                ..probe()
            };
            let plan = crate::send_engine::xcp::DynamicPlan::new(
                route,
                prepared,
                artifact.monitor(),
                vec![canexus_core::measurement::xcp::XcpSignalDescriptor {
                    key: canexus_core::measurement::xcp::XcpSignalKey::new(
                        "fixture".into(),
                        None,
                        route.channel,
                        route.master,
                        route.slave,
                        canexus_core::xcp::metadata::SymbolKey {
                            root: "speed".into(),
                            unit: Some("motor.c".into()),
                            scope: Some(vec![]),
                            steps: vec![],
                        },
                    )
                    .unwrap(),
                    unit: String::new(),
                    labels: Vec::new(),
                    meaning: None,
                }],
            );
            let target = Probe {
                mode: if polled {
                    Mode::Poll(plan.id)
                } else {
                    Mode::Dynamic(ListSpec { list: 0, ..SPEC }, plan.id)
                },
                allocation_confirmed: !polled,
                identity: Some(identity()),
                ..probe()
            };
            (dir, plan, target)
        }

        fn dynamic_fixture() -> (
            tempfile::TempDir,
            std::sync::Arc<crate::send_engine::xcp::DynamicPlan>,
            Probe,
            Fixture,
        ) {
            let (dir, plan, target) = plan_fixture(false);
            let mut f = Fixture::new();
            f.engine.begin_dynamic(target, plan.clone(), ms(0));
            f.tick(1);
            f.empty_poll();
            f.tick(250);
            exchange(&mut f, 251, &[0xff, 0], &[0xff, RESOURCE, 0, 8, 8, 0, 1, 1]);
            exchange(&mut f, 260, &[0xfa, 128], &[0xff, 0, 0, 0, 4, 0, 0, 0]);
            (dir, plan, target, f)
        }

        fn dynamic_discover(f: &mut Fixture) {
            exchange(f, 270, &[0xf5, 4], b"\xffAbCd");
            exchange(f, 280, &[0xda], &[0xff, 1, 0, 0, 4, 0, 0, 0]);
            exchange(f, 290, &[0xd9], &[0xff, 1, 4, 0, 0, 0, 0, 0]);
            exchange(f, 300, &[0xd7, 0, 3, 0], &[0xff, 4, 1, 0, 10, 6, 0]);
            exchange(f, 310, &[0xfd], &[0xff, 0, 0, 0, 0, 0]);
        }

        #[test]
        fn xcp_dynamic_rejects_retargeting_or_missing_consent() {
            let (_dir, plan, target, _f) = dynamic_fixture();
            for changed in [
                Probe {
                    master: super::CanId::standard(0x612).unwrap(),
                    ..target
                },
                Probe {
                    mode: Mode::Dynamic(
                        ListSpec {
                            list: 0,
                            event: 7,
                            ..SPEC
                        },
                        plan.id,
                    ),
                    ..target
                },
                Probe {
                    allocation_confirmed: false,
                    ..target
                },
            ] {
                let mut f = Fixture::new();
                f.engine.begin_dynamic(changed, plan.clone(), ms(0));
                assert!(!f.engine.probe_status().busy());
                assert!(matches!(f.engine.probe_status().phase, Phase::Failed(_)));
            }
        }
        #[test]
        fn xcp_dynamic_names_an_event_channel_the_ecu_does_not_have() {
            let (_dir, _plan, _, mut f) = dynamic_fixture();
            exchange(&mut f, 270, &[0xf5, 4], b"\xffAbCd");
            // MAX_EVENT_CHANNEL 3: channels 0 to 2 exist, the rate uses 3.
            exchange(&mut f, 280, &[0xda], &[0xff, 1, 0, 0, 3, 0, 0, 0]);
            exchange(&mut f, 290, &[0xfe], &[0xff]);
            let status = f.engine.probe_status();
            assert!(status.reason.unwrap().contains("no event channel"));
            assert!(f.bridge.backend().borrow().queued.is_empty());
        }

        #[test]
        fn xcp_dynamic_mismatch_disconnects_before_free_daq() {
            let (_dir, _plan, _, mut f) = dynamic_fixture();
            exchange(&mut f, 270, &[0xf5, 4], b"\xff0000");
            exchange(&mut f, 280, &[0xfe], &[0xff]);
            assert_eq!(
                f.engine.probe_status().compatibility,
                Some(Compatibility::Mismatch)
            );
            assert!(f.bridge.backend().borrow().queued.is_empty());
        }

        #[test]
        fn xcp_dynamic_revocation_withdraws_queued_free_daq() {
            let (_dir, plan, _, mut f) = dynamic_fixture();
            dynamic_discover(&mut f);
            assert_eq!(f.bridge.backend().borrow().queued[0].1.data(), &[0xd6]);
            plan.monitor.invalidate();
            f.tick(314);
            f.bridge.reconcile(&mut f.engine, ms(315));
            assert!(matches!(f.engine.probe_status().phase, Phase::Failed(_)));
            assert!(f.bridge.backend().borrow().queued.is_empty());
            assert_eq!(f.engine.snapshot().totals.pending, 0);
        }

        /// ADR-008 acceptance case 13: capture loss during DAQ ends the
        /// acquisition; bound series become unavailable and later DTOs are
        /// never reported as fresh samples.
        #[test]
        fn xcp_dynamic_capture_loss_makes_samples_unavailable() {
            let (_dir, _plan, _target, mut f) = dynamic_fixture();
            dynamic_discover(&mut f);
            for (i, request) in [
                &[0xd6][..],
                &[0xd5, 0, 1, 0],
                &[0xd4, 0, 0, 0, 1],
                &[0xd3, 0, 0, 0, 0, 1],
                &[0xe2, 0, 0, 0, 0, 0],
                &[0xe1, 0xff, 4, 2, 0x38, 1, 0, 0],
                &[0xe0, 0, 0, 0, 3, 0, 1, 0],
            ]
            .into_iter()
            .enumerate()
            {
                exchange(&mut f, 320 + i as u64 * 10, request, &[0xff]);
            }
            exchange(&mut f, 390, &[0xdf, 0, 0, 0], &[0xff, 0, 0, 0, 3, 0, 1, 0]);
            exchange(&mut f, 400, &[0xde, 1, 0, 0], &[0xff, 0x21]);
            f.observe(
                EventDirection::Rx,
                frame(0x601, &[0x21, 0x34, 0x12, 0, 0]),
                405,
            );
            f.tick(406);
            let batch = f.engine.take_xcp_measurements().unwrap();
            let acquisition = batch.acquisition.clone();
            use crate::signal_store::{Freshness, SeriesMeta, SignalHub};
            let hub = SignalHub::with_capacity(8).unwrap();
            let (_service, feed) = crate::signal_store::live_fixture(&hub);
            let descriptor = &acquisition.descriptors()[0];
            hub.with_state(|state| {
                state
                    .select(SeriesMeta {
                        key: descriptor.key.clone().into_object(),
                        message_name: "XCP".into(),
                        unit: descriptor.unit.clone(),
                        labels: Vec::new(),
                        color: 0,
                    })
                    .unwrap();
            });
            feed.submit_xcp(batch);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while hub.with_state(|state| state.series().is_empty()) {
                assert!(std::time::Instant::now() < deadline, "sample not delivered");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            // The capture reports loss: the session ends without a fresh value.
            f.loss = 1;
            f.tick(410);
            assert!(matches!(f.engine.probe_status().phase, Phase::Failed(_)));
            assert!(!acquisition.is_active());
            assert!(f.engine.snapshot().xcp.signals.is_empty());
            f.observe(
                EventDirection::Rx,
                frame(0x601, &[0x21, 0x78, 0x56, 0, 0]),
                415,
            );
            f.tick(416);
            assert!(f.engine.take_xcp_measurements().is_none());
            hub.with_state(|state| {
                let series = &state.series()[0];
                assert_eq!(state.freshness(series), Freshness::Unavailable);
                assert_eq!(series.samples().len(), 1, "no sample after the loss");
            });
        }

        #[test]
        fn xcp_dynamic_maps_elf_speed_and_decodes_only_acknowledged_samples() {
            let (_dir, _plan, target, mut f) = dynamic_fixture();
            dynamic_discover(&mut f);
            assert!(f.engine.take_xcp_measurements().is_none());
            for (i, request) in [
                &[0xd6][..],
                &[0xd5, 0, 1, 0],
                &[0xd4, 0, 0, 0, 1],
                &[0xd3, 0, 0, 0, 0, 1],
                &[0xe2, 0, 0, 0, 0, 0],
                // speed at 0x2038 maps to extension 2, address 0x138.
                &[0xe1, 0xff, 4, 2, 0x38, 1, 0, 0],
                &[0xe0, 0, 0, 0, 3, 0, 1, 0],
            ]
            .into_iter()
            .enumerate()
            {
                exchange(&mut f, 320 + i as u64 * 10, request, &[0xff]);
            }
            exchange(&mut f, 390, &[0xdf, 0, 0, 0], &[0xff, 0, 0, 0, 3, 0, 1, 0]);
            exchange(&mut f, 400, &[0xde, 1, 0, 0], &[0xff, 0x21]);
            let dto = f.event(
                EventDirection::Rx,
                frame(0x601, &[0x21, 0x34, 0x12, 0, 0]),
                405,
            );
            f.engine.feed_frames(&[dto], ms(405));
            f.tick(406);
            assert_eq!(
                f.engine.snapshot().xcp.signals.as_ref(),
                &[("speed".to_owned(), Some(4660.0))]
            );
            // DEV-DEC-049: the decode context is handed out once and decodes
            // the recorded raw DTO to the same value as the live session.
            let Some(ContextNews::Started(Ok(context))) = f.engine.take_xcp_context() else {
                panic!("no decode context");
            };
            assert!(f.engine.take_xcp_context().is_none());
            assert!(context.from_sequence < dto.id.sequence);
            let mut replay =
                canexus_core::measurement::xcp_replay::XcpReplayDecoder::new(vec![*context])
                    .unwrap();
            replay.offer(&dto, None, 7);
            let replayed = replay.take_batches();
            assert_eq!(replayed.len(), 1);
            assert_eq!(replayed[0].1, vec![7]);
            assert_eq!(
                replayed[0].0.samples[0]
                    .1
                    .reading
                    .physical()
                    .unwrap()
                    .as_f64(),
                4660.0
            );
            let batch = f.engine.take_xcp_measurements().unwrap();
            assert_eq!(batch.samples.len(), 1);
            assert_eq!(batch.dropped, 0);
            let acquisition = batch.acquisition.clone();
            assert!(acquisition.is_active());
            let observation = batch.samples[0].1;
            assert_eq!(observation.reading.physical().unwrap().as_f64(), 4660.0);
            assert_eq!(observation.reading.raw().unwrap().as_f64(), 4660.0);
            assert!(matches!(
                observation.provenance,
                canexus_core::measurement::SampleProvenance::XcpDaq { .. }
            ));
            use crate::signal_store::{Freshness, SeriesMeta, SignalHub};
            let hub = SignalHub::with_capacity(8).unwrap();
            let (_service, feed) = crate::signal_store::live_fixture(&hub);
            let descriptor = &acquisition.descriptors()[0];
            hub.with_state(|state| {
                state
                    .select(SeriesMeta {
                        key: descriptor.key.clone().into_object(),
                        message_name: "XCP".into(),
                        unit: descriptor.unit.clone(),
                        labels: Vec::new(),
                        color: 0,
                    })
                    .unwrap();
            });
            feed.submit_xcp(batch);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while hub.with_state(|state| state.series().is_empty()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "DAQ sample not delivered"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            hub.with_state(|state| {
                let series = &state.series()[0];
                assert_eq!(series.latest().unwrap().observation, observation);
                assert_eq!(
                    series.measurement_key().unwrap().source.artifact_revision,
                    acquisition.generation()
                );
                assert_eq!(state.freshness(series), Freshness::Fresh);
            });
            end(&mut f, target, 410);
            exchange(&mut f, 420, &[0xde, 0, 0, 0], &[0xff, 0x21]);
            exchange(&mut f, 430, &[0xfe], &[0xff]);
            assert!(matches!(f.engine.probe_status().phase, Phase::Verified(_)));
            assert!(f.engine.snapshot().xcp.signals.is_empty());
            assert!(!acquisition.is_active());
            assert!(f.engine.take_xcp_measurements().is_none());
            hub.with_state(|state| {
                assert_eq!(state.freshness(&state.series()[0]), Freshness::Unavailable);
            });
        }

        /// The ECU's busy answer is retried in the next round; another error
        /// marks the variable unreadable and is not repeated.
        #[test]
        fn xcp_poll_retries_busy_and_stops_after_a_refusal() {
            let (_dir, plan, target) = plan_fixture(true);
            assert!(matches!(target.mode, Mode::Poll(_)));
            let mut f = Fixture::new();
            f.engine.begin_dynamic(target, plan, ms(0));
            f.tick(1);
            f.empty_poll();
            f.tick(250);
            // No DAQ resource: polling needs none.
            exchange(&mut f, 251, &[0xff, 0], &[0xff, 1, 0, 8, 8, 0, 1, 1]);
            exchange(&mut f, 260, &[0xfa, 128], &[0xff, 0, 0, 0, 4, 0, 0, 0]);
            exchange(&mut f, 270, &[0xf5, 4], b"\xffAbCd");
            assert!(matches!(
                f.engine.probe_status().phase,
                Phase::Measuring { .. }
            ));
            const READ: &[u8] = &[0xf4, 4, 0, 2, 0x38, 1, 0, 0];
            f.tick(280);
            exchange(&mut f, 281, READ, &[0xff, 0x34, 0x12, 0, 0]);
            assert_eq!(
                f.engine.snapshot().xcp.signals.as_ref(),
                &[("speed".to_owned(), Some(4660.0))]
            );
            let batch = f.engine.take_xcp_measurements().unwrap();
            assert!(matches!(
                batch.samples[0].1.provenance,
                canexus_core::measurement::SampleProvenance::XcpPoll { signal: 1, .. }
            ));
            // A recording needs to know which signal is at the address.
            let Some(ContextNews::Started(Ok(context))) = f.engine.take_xcp_context() else {
                panic!("no decode context");
            };
            assert!(context.lists.is_empty() && context.changes.is_empty());
            assert_eq!(context.polls[0].address, Some((0x138, 2)));
            assert!(context.from_sequence > 0);
            assert!(f.engine.take_xcp_context().is_none());
            // Not before the period is over.
            f.tick(300);
            assert!(f.bridge.backend().borrow().queued.is_empty());
            f.tick(400);
            exchange(&mut f, 401, READ, &[0xfe, 0x10]);
            assert_eq!(f.engine.probe_status().refused, 0);
            f.tick(520);
            f.tick(521);
            exchange(&mut f, 522, READ, &[0xfe, 0x24]);
            assert_eq!(f.engine.probe_status().refused, 1);
            assert_eq!(f.engine.snapshot().xcp.signals[0].1, None);
            for at in [640, 800, 960] {
                f.tick(at);
                assert!(f.bridge.backend().borrow().queued.is_empty());
            }
            end(&mut f, target, 970);
            exchange(&mut f, 980, &[0xfe], &[0xff]);
            assert!(matches!(f.engine.probe_status().phase, Phase::Verified(_)));
        }

        fn ready_for_start() -> Fixture {
            let mut f = connect(Probe {
                mode: Mode::Daq(SPEC),
                ..probe()
            });
            exchange(&mut f, 260, &[0xfd], &[0xff, 0, 0, 0, 0, 0]);
            exchange(&mut f, 270, &[0xda], &[0xff, 0, 4, 0, 8, 0, 2, 0]);
            exchange(&mut f, 280, &[0xd9], &[0xff, 1, 8, 0, 0, 0, 0, 0]);
            exchange(&mut f, 290, &[0xdf, 0, 1, 0], &[0xff, 0, 0, 0, 3, 0, 1, 0]);
            f
        }

        #[test]
        fn xcp_daq_routes_interleaved_data_without_consuming_command_replies() {
            let mut f = ready_for_start();
            for (at, mode) in [(300, 1), (500, 0)] {
                let cmd = f.accept(at);
                assert_eq!(cmd.data(), &[0xde, mode, 1, 0]);
                f.observe(EventDirection::Tx, cmd, at + 1);
                let dto = frame(0x601, &[0x21, 7]);
                let reply = frame(0x601, &[0xff, 0x21]);
                let [first, second] = if mode == 1 {
                    [reply, dto]
                } else {
                    [dto, reply]
                };
                let batch = [
                    f.event(EventDirection::Rx, first, at + 2),
                    f.event(EventDirection::Rx, second, at + 3),
                ];
                f.engine.feed_frames(&batch, ms(at + 3));
                f.empty_poll();
                f.tick(at + 4);
                if mode == 1 {
                    assert!(matches!(f.engine.probe_status().phase,
                        Phase::Measuring { first_pid: 0x21, packets: 1, latest: Some(last) } if last == dto
                    ));
                    let dto = frame(0x601, &[0x21, 9]);
                    f.observe(EventDirection::Rx, dto, 310);
                    f.tick(311);
                    assert!(matches!(f.engine.probe_status().phase,
                        Phase::Measuring { first_pid: 0x21, packets: 2, latest: Some(last) } if last == dto
                    ));
                    end(
                        &mut f,
                        Probe {
                            mode: Mode::Daq(SPEC),
                            ..probe()
                        },
                        490,
                    );
                }
            }
            exchange(&mut f, 510, &[0xfe], &[0xff]);
            assert!(matches!(f.engine.probe_status().phase, Phase::Verified(_)));
            assert!(f.bridge.backend().borrow().queued.is_empty());
            assert_eq!(f.engine.snapshot().totals.pending, 0);
        }
        #[test]
        fn xcp_disconnect_waits_for_undelivered_receive_evidence() {
            let target = Probe {
                mode: Mode::Session,
                ..probe()
            };
            let mut f = connect(target);
            let foreign = f.event(EventDirection::Rx, frame(0x600, &[0xff, 0]), 260);
            end(&mut f, target, 261);
            assert!(f.bridge.backend().borrow().queued.is_empty());
            f.engine.feed_frames(&[foreign], ms(264));
            f.tick(265);
            assert!(matches!(f.engine.probe_status().phase, Phase::Failed(_)));
        }

        #[test]
        fn xcp_live_history_is_bounded_and_excludes_post_stop_data() {
            let mut f = ready_for_start();
            exchange(&mut f, 300, &[0xde, 1, 1, 0], &[0xff, 0x21]);
            for i in 0..300u64 {
                f.observe(EventDirection::Rx, frame(0x601, &[0x21, i as u8]), 310 + i);
            }
            f.tick(640);
            let samples = f.engine.snapshot().xcp.samples;
            assert_eq!(samples.len(), 256);
            assert_eq!(samples[0].1.data(), &[0x21, 44]);
            end(
                &mut f,
                Probe {
                    mode: Mode::Daq(SPEC),
                    ..probe()
                },
                650,
            );
            let stop = f.accept(654);
            f.observe(EventDirection::Tx, stop, 655);
            f.observe(EventDirection::Rx, frame(0x601, &[0xff, 0x21]), 656);
            f.observe(EventDirection::Rx, frame(0x601, &[0x21, 1]), 657);
            assert!(matches!(f.engine.probe_status().phase, Phase::Failed(_)));
            assert!(f.engine.snapshot().xcp.samples.is_empty());
        }

        #[test]
        fn xcp_overload_and_truncated_timestamp_invalidate_stream() {
            for pid in [0xa1, 0x21] {
                let mut f = connect(Probe {
                    mode: Mode::Daq(ListSpec {
                        timestamp: true,
                        ..SPEC
                    }),
                    ..probe()
                });
                exchange(&mut f, 260, &[0xfd], &[0xff, 0, 0, 0, 0, 0]);
                exchange(&mut f, 270, &[0xda], &[0xff, 0x50, 4, 0, 8, 0, 2, 0]);
                exchange(&mut f, 280, &[0xd9], &[0xff, 1, 8, 0, 0, 4, 1, 0]);
                exchange(
                    &mut f,
                    290,
                    &[0xdf, 0, 1, 0],
                    &[0xff, 0x10, 0, 0, 3, 0, 1, 0],
                );
                exchange(&mut f, 300, &[0xde, 1, 1, 0], &[0xff, 0x21]);
                assert_eq!(f.engine.probe_status().data_offset, 5);
                let bytes = [pid, 0, 0, 0, 0, 1];
                f.observe(
                    EventDirection::Rx,
                    frame(0x601, if pid == 0x21 { &bytes[..5] } else { &bytes }),
                    310,
                );
                assert!(matches!(f.engine.probe_status().phase, Phase::Failed(_)));
            }
        }
    }
}
