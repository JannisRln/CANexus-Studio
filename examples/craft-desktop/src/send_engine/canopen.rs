//! Capture-worker-owned bridge between the shared scheduler and physical SDO.
//!
//! First bench scope: one physical channel, one admitted read per capture,
//! no previous local TX or observed SDO traffic on the selected route. Never
//! use relay-assigned sequences or a UI snapshot as a transport drain fence.

use canexus_core::{
    can::CanFrame,
    canopen::{
        self,
        sdo::{
            client::{Authorization, Completion, Config, Permission},
            scheduler::{host::Routed, Dispatch, Live},
        },
        tools::live_read::{
            physical::{PhysicalRead, State, MAX_READ_BYTES},
            Interpretation, ReadPlan,
        },
        Heartbeat, Message, NmtTarget,
    },
    event::{ChannelId, EventDirection, Observed},
    time::{TimestampOrigin, TimestampQuality},
    transmit::{RequestId, TxAuthorization, TxFailure, TxRequest, TxScheduler},
    SourceId,
};
use canexus_hardware::{
    worker::{Health, Phase},
    BusState,
};
use std::time::Duration;

const PREFLIGHT_LIMIT: Duration = Duration::from_secs(3);
const QUIET_WINDOW: Duration = Duration::from_millis(250);
const FINAL_DRAIN_LIMIT: Duration = Duration::from_secs(1);

/// Explicit user request. The worker binds the immutable plan to its own
/// capture generation; the UI's generation is never used for admission.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadRequest {
    pub plan: ReadPlan,
    pub heartbeat_timeout: Duration,
    pub exclusive_bench: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum ReadPhase {
    #[default]
    Idle,
    Preparing,
    Active(String),
    AwaitingDrain,
    Verified {
        bytes: Vec<u8>,
        interpretation: Interpretation,
        completion: Completion,
        echo: Observed<CanFrame>,
    },
    Failed(String),
}

/// Immutable, bounded UI snapshot, also retained after capture stops.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ReadStatus {
    pub plan: Option<ReadPlan>,
    pub phase: ReadPhase,
    pub used: bool,
}

impl ReadStatus {
    pub fn busy(&self) -> bool {
        matches!(
            self.phase,
            ReadPhase::Preparing | ReadPhase::Active(_) | ReadPhase::AwaitingDrain
        )
    }
}

/// Actual single-channel worker context, refreshed on the capture thread.
#[derive(Clone, Copy)]
pub(crate) struct Context {
    pub source: SourceId,
    pub channel: ChannelId,
    pub generation: u64,
    pub health: Health,
    pub queue_empty: bool,
    pub capture_loss: u64,
}

impl Context {
    fn healthy(self) -> bool {
        self.health.phase == Phase::Running
            && self.health.fault.is_none()
            && self.health.close_fault.is_none()
            && self
                .health
                .caps
                .is_some_and(|caps| caps.transmit && !caps.shared_without_init)
            && self.health.tx_armed
            && self.health.bus.state == BusState::ErrorActive
            && self.health.bus.chip_state_reports > 0
            && self.health.bus.error_frames == 0
            && self.health.driver_overflow_reports == 0
            && self.health.rejected_frames == 0
            && self.health.tx_reports_dropped == 0
            && self.health.received_frames == self.health.submitted_frames
            && self.capture_loss == 0
    }

    fn drained(self, after_poll: u64, delivered: Option<u64>) -> Option<u64> {
        if !self.healthy() || !self.queue_empty {
            return None;
        }
        let sequence = self.health.drained_sequence(after_poll)?;
        (delivered == Some(sequence)).then_some(sequence)
    }
}

struct Pending {
    started: Duration,
    first_poll: Option<u64>,
}

pub(crate) struct Controller {
    context: Option<Context>,
    last_sequence: Option<u64>,
    loss: bool,
    heartbeat: [Option<(Heartbeat, Duration)>; 127],
    seen_sdo: [bool; 127],
    request: Option<ReadRequest>,
    pending: Option<Pending>,
    read: Option<PhysicalRead>,
    final_drain: Option<(Duration, u64)>,
    refusal: Option<String>,
    dirty: bool,
}

impl Default for Controller {
    fn default() -> Self {
        Self {
            context: None,
            last_sequence: None,
            loss: false,
            heartbeat: [None; 127],
            seen_sdo: [false; 127],
            request: None,
            pending: None,
            read: None,
            final_drain: None,
            refusal: None,
            dirty: false,
        }
    }
}

impl Controller {
    pub fn update_context(&mut self, context: Context) {
        self.loss |= context.capture_loss != 0
            || context.health.driver_overflow_reports != 0
            || context.health.rejected_frames != 0
            || context.health.tx_reports_dropped != 0
            || context.health.bus.error_frames != 0;
        self.context = Some(context);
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

    pub fn snapshot(&self) -> ReadStatus {
        let phase = if let Some(reason) = &self.refusal {
            ReadPhase::Failed(reason.clone())
        } else if self.pending.is_some() {
            ReadPhase::Preparing
        } else if let Some(read) = &self.read {
            match read.state() {
                State::InProgress(status) => ReadPhase::Active(format!("{status:?}")),
                State::AwaitingDrain(_) => ReadPhase::AwaitingDrain,
                State::Failed(error) => ReadPhase::Failed(format!("{error:?}")),
                State::Verified(result) => match read.final_echo() {
                    Some(echo) => ReadPhase::Verified {
                        bytes: result.bytes.to_vec(),
                        interpretation: result.interpretation,
                        completion: result.completion,
                        echo,
                    },
                    None => ReadPhase::Failed("Missing hardware echo".into()),
                },
            }
        } else {
            ReadPhase::Idle
        };
        ReadStatus {
            plan: self.request.map(|request| request.plan),
            phase,
            used: self.read.is_some(),
        }
    }

    pub fn begin(
        &mut self,
        mut request: ReadRequest,
        armed: bool,
        other_jobs: bool,
        scheduler: &TxScheduler,
        now: Duration,
    ) -> Result<(), String> {
        if self.busy() || self.read.is_some() {
            return Err("One admitted CANopen read per capture; restart capture to read again".into());
        }
        self.request = Some(request);
        self.refusal = None;
        self.dirty = true;
        let result = (|| {
            if !request.exclusive_bench {
                return Err("Explicit exclusive CANopen bench confirmation required");
            }
            if !armed {
                return Err("Transmission is not armed");
            }
            let context = self
                .context
                .ok_or("Single physical CAN channel required (relay not supported)")?;
            let endpoint = request.plan.endpoint();
            if endpoint.source != context.source || endpoint.channel != context.channel {
                return Err("Read target does not belong to this capture");
            }
            if !(Duration::from_millis(100)..=Duration::from_secs(10))
                .contains(&request.heartbeat_timeout)
            {
                return Err("Invalid heartbeat timeout");
            }
            if other_jobs
                || scheduler.stats().requested != 0
                || scheduler.pending_requests() != 0
                || !scheduler.active_jobs().is_empty()
            {
                return Err("Read requires no preceding or active local TX in this capture");
            }
            if self.loss || self.seen_sdo[usize::from(endpoint.node.get() - 1)] {
                return Err("Capture loss or preceding SDO traffic; restart on a quiet bench");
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
            first_poll: None,
        });
        Ok(())
    }

    fn auth(request: ReadRequest, armed: bool) -> TxAuthorization {
        TxAuthorization::new([request.plan.endpoint().channel]).with_allow_physical(armed)
    }

    fn live<'a>(
        &self,
        request: ReadRequest,
        tx: &'a TxAuthorization,
        now: Duration,
    ) -> Live<'a> {
        let endpoint = request.plan.endpoint();
        let state = self.heartbeat[usize::from(endpoint.node.get() - 1)]
            .filter(|(_, observed)| now.saturating_sub(*observed) < request.heartbeat_timeout)
            .map(|(state, _)| state);
        Live {
            device: Authorization {
                endpoint,
                permission: Permission::ReadOnly,
                state,
            },
            revision: endpoint.generation,
            transmit: tx,
        }
    }

    fn reject(&mut self, reason: &str, scheduler: &mut TxScheduler) {
        self.pending = None;
        if let Some(read) = &mut self.read {
            read.cancel(scheduler);
        }
        self.refusal = Some(reason.into());
        self.dirty = true;
    }

    pub fn cancel(&mut self, scheduler: &mut TxScheduler) {
        if self.busy() {
            self.reject("Cancelled by central stop, disarm or capture shutdown", scheduler);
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
        if let Some(pending) = &mut self.pending {
            let first_poll = *pending
                .first_poll
                .get_or_insert(context.health.rx_drain.empty_polls);
            let elapsed = now.saturating_sub(pending.started);
            if elapsed >= PREFLIGHT_LIMIT {
                self.reject("Preflight timed out: require fresh heartbeat, exclusive healthy channel and drained capture", scheduler);
                return;
            }
            if self.seen_sdo[usize::from(request.plan.endpoint().node.get() - 1)]
                || context.health.tx_accepted != 0
                || context.health.tx_failed != 0
                || scheduler.stats().requested != 0
                || scheduler.pending_requests() != 0
                || !scheduler.active_jobs().is_empty()
            {
                self.reject("SDO route busy or previous local TX observed", scheduler);
                return;
            }
            if elapsed < QUIET_WINDOW
                || !matches!(
                    live.device.state,
                    Some(Heartbeat::Operational | Heartbeat::PreOperational)
                )
            {
                return;
            }
            let Some(sequence) = context.drained(first_poll, self.last_sequence) else {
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
                    self.pending = None;
                }
                Err(error) => {
                    self.reject(&format!("Read admission: {error:?}"), scheduler);
                    return;
                }
            }
        }
        if !context.healthy() {
            self.reject("Physical controller health or exclusive TX permission lost", scheduler);
            return;
        }
        let Some(read) = &mut self.read else {
            return;
        };
        if read.drive(live, scheduler, now).is_err() {
            return;
        }
        if matches!(read.state(), State::AwaitingDrain(_)) {
            let (started, poll) = *self
                .final_drain
                .get_or_insert((now, context.health.rx_drain.empty_polls));
            if now.saturating_sub(started) >= FINAL_DRAIN_LIMIT {
                self.reject("Final hardware and subscriber drain timed out", scheduler);
                return;
            }
            if let Some(sequence) = context.drained(poll, self.last_sequence) {
                let _ = read.verify_drained(sequence, live, scheduler, now);
            }
        }
    }

    /// Must receive the original requests before conversion to desktop
    /// emissions. Reserved-route rejection never falls through to the bridge.
    pub fn dispatch(
        &mut self,
        request: &TxRequest,
        scheduler: &mut TxScheduler,
        armed: bool,
        now: Duration,
    ) -> bool {
        let Some(selection) = self.request else {
            return true;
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
        if !self.read.as_ref().is_some_and(|read| read.owns_request(id)) {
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
        let Some(context) = self.context else {
            return;
        };
        for frame in frames {
            if frame.id.source != context.source || frame.channel != context.channel {
                self.loss = true;
                continue;
            }
            let expected = self.last_sequence.map_or(Some(0), |last| last.checked_add(1));
            self.loss |= expected != Some(frame.id.sequence)
                || frame.timestamp.origin != TimestampOrigin::Hardware
                || frame.timestamp.quality == TimestampQuality::Discontinuous;
            self.last_sequence = Some(frame.id.sequence);
            if !frame.value.id().is_extended() {
                let id = frame.value.id().raw();
                if let Some(node) = match id {
                    0x601..=0x67f => Some(id - 0x601),
                    0x581..=0x5ff => Some(id - 0x581),
                    _ => None,
                } {
                    self.seen_sdo[node as usize] = true;
                }
                match canopen::decode(&frame.value) {
                    Ok(Some(Message::Heartbeat(node, state)))
                        if frame.direction == EventDirection::Rx =>
                    {
                        self.heartbeat[usize::from(node.get() - 1)] = Some((state, now));
                    }
                    Ok(Some(Message::Nmt(target, _))) => match target {
                        NmtTarget::All => self.heartbeat.fill(None),
                        NmtTarget::Node(node) => {
                            self.heartbeat[usize::from(node.get() - 1)] = None;
                        }
                    },
                    Err(_) => {
                        // A malformed heartbeat/NMT cannot preserve readiness.
                        self.heartbeat.fill(None);
                    }
                    _ => {}
                }
            }
            if self.loss && self.busy() {
                self.reject("Capture sequence or timestamp evidence lost", scheduler);
                continue;
            }
            if !self.busy() || self.read.is_none() {
                continue;
            }
            let selection = self.request.expect("registered read selection");
            let auth = Self::auth(selection, armed);
            let live = self.live(selection, &auth, now);
            if !matches!(
                live.device.state,
                Some(Heartbeat::Operational | Heartbeat::PreOperational)
            ) {
                self.reject("Fresh operational/pre-operational heartbeat lost", scheduler);
                continue;
            }
            let read = self.read.as_mut().expect("active read");
            let _ = read.observe(context.generation, frame, live, scheduler, now);
            self.dirty = true;
        }
    }
}
