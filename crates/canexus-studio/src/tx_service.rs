//! Desktop side of the application service's active-operation contract
//! (DEV-017, DEV-DEC-021, DEV-DEC-027).
//!
//! The capture worker owns the [`AppService`]. This module holds everything
//! the desktop adds around it:
//!
//! - [`DesktopTxAuthority`] is the [`TxAuthority`] hook: it applies arm,
//!   disarm and stop-all to the adapters' transmit handles and tells the
//!   worker (through [`GateShared`]) when the engine has to follow.
//! - [`TxGate`] is the measurement owner's GUI client. It establishes TX
//!   readiness at successful capture start and re-checks service approval
//!   before every job start and worker pass. The scheduler and adapter
//!   checks stay a second gate.
//! - [`DesktopTraceProvider`] and [`DesktopProjectInfo`] serve the bounded
//!   read-only queries of the service.
//! - [`SdoGate`] gives the virtual CANopen explorer an approval on the capture
//!   worker's own service and the operation registry for SDO request/response.
//!
//! Readiness and approvals are never persisted across measurements.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock, PoisonError,
    },
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{
        AppService, ClientHandle, Command, ErrorKind, HostError, OperationId, Origin, Permission,
        ProjectDetails, ProjectHandle, ProjectInfoProvider, ResourceInfo, ResourceStatus, Scope,
        ServiceError, SessionHandle, TraceProvider, TraceQuery, TraceRow, TraceSelector,
        TxArmRequest, TxAuthority, TxEndpoint, SERVICE_VERSION,
    },
    can::CanFrame,
    event::{EventDirection, Observed},
    trace_query::RetainedView,
};
use canexus_hardware::worker::TxHandle;
use canexus_project::{LoadedProject, ResourceChange, ResourceStatus as FileStatus};

use crate::{
    hardware_source::{describe_tx_fault, HardwareRequest},
    send_engine::{
        canopen::{SdoPhase, SdoRequest},
        TxEngine, TxTarget, VIRTUAL_CHANNELS,
    },
    service_link::LiveService,
};

/// How long the GUI client of one capture stays connected. An approval ends
/// with its client, so a longer arm is dropped and reflected in the engine.
const GUI_LEASE: Duration = Duration::from_secs(24 * 60 * 60);
/// A lease that ends within this margin is renewed by the next arm.
const LEASE_MARGIN: Duration = Duration::from_secs(60);

/// The adapter side of arming for one hardware channel, abstracted so tests
/// need no driver. [`TxHandle`] implements it.
pub trait AdapterPort: Send + Sync {
    /// Arms the adapter queue; the text names the refusal.
    fn arm(&self) -> Result<(), String>;
    /// Disarms immediately; always possible.
    fn disarm(&self);
}

impl AdapterPort for TxHandle {
    fn arm(&self) -> Result<(), String> {
        TxHandle::arm(self).map_err(describe_tx_fault)
    }

    fn disarm(&self) {
        TxHandle::disarm(self);
    }
}

struct Port {
    endpoint: TxEndpoint,
    handle: Arc<dyn AdapterPort>,
}

/// State shared between the service's [`TxAuthority`] hook and the worker.
#[derive(Default)]
pub struct GateShared {
    ports: Mutex<Vec<Port>>,
    /// The service disarmed something; the engine must follow.
    disarmed: AtomicBool,
}

impl GateShared {
    /// Registers the transmit handle of one hardware channel for `endpoint`.
    pub fn add_port(&self, endpoint: TxEndpoint, handle: Arc<dyn AdapterPort>) {
        self.ports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Port { endpoint, handle });
    }

    /// Forgets every adapter handle (the device was closed).
    pub fn clear_ports(&self) {
        self.ports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn take_disarmed(&self) -> bool {
        self.disarmed.swap(false, Ordering::SeqCst)
    }

    fn disarm_endpoint(&self, endpoint: Option<TxEndpoint>) {
        for port in self
            .ports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|port| endpoint.is_none_or(|e| e == port.endpoint))
        {
            port.handle.disarm();
        }
        self.disarmed.store(true, Ordering::SeqCst);
    }
}

/// [`TxAuthority`] of the desktop: applies the service's decisions to the
/// adapters. Disarm and stop-all are idempotent and tolerate an endpoint that
/// was never armed or only partly armed.
pub struct DesktopTxAuthority {
    shared: Arc<GateShared>,
}

impl DesktopTxAuthority {
    /// An authority over the handles registered in `shared`.
    #[must_use]
    pub const fn new(shared: Arc<GateShared>) -> Self {
        Self { shared }
    }
}

impl TxAuthority for DesktopTxAuthority {
    fn arm(&mut self, request: TxArmRequest) -> Result<(), HostError> {
        // A virtual endpoint has no adapter queue: the engine is its only
        // transmit path and follows the service state through the gate.
        let ports = self
            .shared
            .ports
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut armed: Vec<&Port> = Vec::new();
        for port in ports
            .iter()
            .filter(|port| port.endpoint == request.endpoint)
        {
            if let Err(reason) = port.handle.arm() {
                for done in armed {
                    done.handle.disarm();
                }
                port.handle.disarm();
                return Err(HostError(reason));
            }
            armed.push(port);
        }
        if armed.is_empty() && matches!(request.endpoint, TxEndpoint::Physical(_)) {
            return Err(HostError("The hardware channel is not open".into()));
        }
        Ok(())
    }

    fn disarm(&mut self, _session: SessionHandle, endpoint: TxEndpoint) {
        self.shared.disarm_endpoint(Some(endpoint));
    }

    fn stop_all(&mut self, _project: ProjectHandle) {
        self.shared.disarm_endpoint(None);
    }
}

/// Text of a refused service call for the panel.
pub(crate) fn describe(error: &ServiceError) -> String {
    match error {
        ServiceError::Host(HostError(text)) => text.clone(),
        other => format!("refused by the application service ({:?})", other.kind()),
    }
}

/// The GUI client of one capture session's service. All methods take the
/// service explicitly: the worker owns both.
pub struct TxGate {
    project: ProjectHandle,
    session: SessionHandle,
    /// Distinct transmit-capable endpoints, armed all-or-nothing.
    endpoints: Vec<TxEndpoint>,
    /// Desktop channel to its endpoint.
    channels: Vec<(u32, TxEndpoint)>,
    client: Option<(ClientHandle, Instant)>,
    shared: Arc<GateShared>,
    /// Whether the service believes every endpoint is armed.
    armed: bool,
    /// Exactly one explicit physical SDO operation, with its independent grant.
    canopen: Option<(ClientHandle, OperationId, Permission)>,
    nmt: Option<(ClientHandle, OperationId, Permission)>,
    /// The running UDS request, and the session kept active meanwhile.
    uds: Option<(ClientHandle, OperationId, Permission)>,
    uds_session: Option<(ClientHandle, OperationId, Permission)>,
    j1939: Option<(ClientHandle, OperationId, Permission)>,
    xcp: Option<(
        ClientHandle,
        OperationId,
        Permission,
        crate::send_engine::xcp::Probe,
    )>,
}

impl TxGate {
    /// A gate for the endpoints of `target`. `request` is the hardware
    /// request of a physical capture (its transmit-capable channels).
    #[must_use]
    pub fn new(
        project: ProjectHandle,
        session: SessionHandle,
        target: &TxTarget,
        request: Option<&HardwareRequest>,
        shared: Arc<GateShared>,
    ) -> Self {
        let mut channels: Vec<(u32, TxEndpoint)> = Vec::new();
        match (target, request) {
            (TxTarget::Physical { .. }, Some(request)) => {
                for channel in request.channels.iter().filter(|c| c.transmit()) {
                    channels.push((
                        channel.desktop_channel,
                        TxEndpoint::Physical(channel.endpoint()),
                    ));
                }
            }
            (TxTarget::Virtual, _) => {
                for channel in VIRTUAL_CHANNELS {
                    channels.push((channel, TxEndpoint::Virtual(channel)));
                }
            }
            (TxTarget::Physical { .. }, None) => {}
        }
        let mut endpoints: Vec<TxEndpoint> = Vec::new();
        for (_, endpoint) in &channels {
            if !endpoints.contains(endpoint) {
                endpoints.push(*endpoint);
            }
        }
        Self {
            project,
            session,
            endpoints,
            channels,
            client: None,
            shared,
            armed: false,
            canopen: None,
            nmt: None,
            uds: None,
            uds_session: None,
            j1939: None,
            xcp: None,
        }
    }

    /// The GUI client, once it connected (an arm connects it).
    #[must_use]
    pub fn client(&self) -> Option<ClientHandle> {
        self.client.map(|(client, _)| client)
    }

    /// Whether the service holds every endpoint armed for this gate.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub const fn is_armed(&self) -> bool {
        self.armed
    }

    fn ensure_client(&mut self, service: &mut AppService) -> Result<ClientHandle, String> {
        let now = Instant::now();
        if let Some((client, end)) = self.client {
            if end > now + LEASE_MARGIN {
                return Ok(client);
            }
            service.disconnect(client);
            self.client = None;
        }
        let end = now + GUI_LEASE;
        let client = service
            .connect(self.project, Origin::Gui, end)
            .map_err(|error| describe(&error))?;
        self.client = Some((client, end));
        Ok(client)
    }

    /// The user's explicit arm: grants the exact approvals to the GUI client
    /// and arms every endpoint through the service, all or none. Returns the
    /// refusal text when the service or an adapter refuses; nothing stays
    /// armed then.
    ///
    /// # Errors
    ///
    /// A readable refusal.
    pub fn arm(&mut self, service: &mut AppService) -> Result<(), String> {
        if self.endpoints.is_empty() {
            return Err(
                "Every hardware channel is listen-only; restart the capture as Receive + Transmit"
                    .into(),
            );
        }
        let client = self.ensure_client(service)?;
        let scope = Scope::Session(self.session);
        let result = self.arm_endpoints(service, client, scope);
        if result.is_err() {
            self.disarm(service);
        } else {
            self.armed = true;
            self.shared.take_disarmed();
        }
        result
    }

    /// The worker's handling of an explicit `Arm(true)`: first reconcile
    /// with the engine, then drop any arm the service still holds, so a
    /// stale armed state (for example after a bridge self-disarm that the
    /// worker has not seen yet) can never hide that the adapters need to be
    /// armed again. The arm that follows always reaches the adapters.
    ///
    /// # Errors
    ///
    /// A readable refusal; nothing stays armed then.
    #[cfg(test)]
    pub fn arm_fresh(
        &mut self,
        service: &mut AppService,
        engine: &mut TxEngine,
        now: Duration,
    ) -> Result<(), String> {
        self.reconcile(service, engine, now);
        if self.armed {
            self.disarm(service);
        }
        self.arm(service)
    }

    fn arm_endpoints(
        &self,
        service: &mut AppService,
        client: ClientHandle,
        scope: Scope,
    ) -> Result<(), String> {
        for &endpoint in &self.endpoints {
            for permission in [
                Permission::ArmTransmit(endpoint),
                Permission::Transmit(endpoint),
            ] {
                service
                    .grant(client, scope, permission)
                    .map_err(|error| describe(&error))?;
            }
        }
        for &endpoint in &self.endpoints {
            service
                .dispatch(
                    client,
                    SERVICE_VERSION,
                    Command::ArmTransmit {
                        session: self.session,
                        endpoint,
                    },
                )
                .map_err(|error| describe(&error))?;
        }
        Ok(())
    }

    /// Disarms every endpoint through the service. If the GUI client cannot
    /// do it (expired, gone) the owner stop-all runs instead, so this always
    /// ends disarmed.
    pub fn disarm(&mut self, service: &mut AppService) {
        let by_client = self.client().is_some_and(|client| {
            self.endpoints.iter().all(|&endpoint| {
                service
                    .dispatch(
                        client,
                        SERVICE_VERSION,
                        Command::DisarmTransmit {
                            session: self.session,
                            endpoint,
                        },
                    )
                    .is_ok()
            })
        });
        if !by_client {
            service.stop_all_tx(self.project);
        }
        self.armed = false;
        self.shared.take_disarmed();
    }

    /// Central stop through the service, with the owner stop as fallback. It
    /// always ends disarmed (the service defines stop-all that way).
    pub fn stop_all(&mut self, service: &mut AppService) {
        let by_client = self.client().is_some_and(|client| {
            service
                .dispatch(client, SERVICE_VERSION, Command::StopAllTx(self.project))
                .is_ok()
        });
        if !by_client {
            service.stop_all_tx(self.project);
        }
        self.armed = false;
        self.shared.take_disarmed();
    }

    /// The transmit endpoint of a desktop channel, `None` if it only receives.
    pub fn endpoint_of(&self, channel: u32) -> Option<TxEndpoint> {
        self.channels
            .iter()
            .find(|(c, _)| *c == channel)
            .map(|(_, endpoint)| *endpoint)
    }

    /// Dispatch-time check before a row, sequence or trigger start: the
    /// service must still approve `Transmit` on the endpoint of every channel.
    ///
    /// # Errors
    ///
    /// A readable refusal; nothing was started.
    pub fn check_start(&self, service: &AppService, channels: &[u32]) -> Result<(), String> {
        let Some(client) = self.client() else {
            return Err("Transmission is not authorized by the application service".into());
        };
        for &channel in channels {
            let Some(endpoint) = self.endpoint_of(channel) else {
                return Err(format!("CAN {} has no transmit endpoint", channel + 1));
            };
            service
                .verify_approval(client, self.session, Permission::Transmit(endpoint))
                .map_err(|error| {
                    format!(
                        "Transmit on CAN {} is not approved by the application service ({:?})",
                        channel + 1,
                        error.kind()
                    )
                })?;
        }
        Ok(())
    }

    /// Admit one explicit physical SDO command through its own service class.
    /// A generic Transmit approval never implies a diagnostic or write grant.
    pub(crate) fn begin_canopen(
        &mut self,
        service: &mut AppService,
        request: SdoRequest,
    ) -> Result<(), String> {
        if self.canopen.is_some() {
            return Err("An SDO operation is still running".into());
        }
        if !request.exclusive_bench || (request.plan.is_write() && !request.write_confirmed) {
            return Err("Explicit CANopen operation confirmation is missing".into());
        }
        let channel = request.plan.endpoint().channel.get();
        self.check_start(service, &[channel])?;
        let client = self.client().ok_or("No live TX client")?;
        let endpoint = self.endpoint_of(channel).ok_or("No physical TX endpoint")?;
        if !matches!(endpoint, TxEndpoint::Physical(_)) {
            return Err("Physical SDO requires a physical endpoint".into());
        }
        let scope = Scope::Session(self.session);
        let permission = if request.plan.is_write() {
            Permission::CalibrationWrite(endpoint)
        } else {
            Permission::DiagnosticRequest(endpoint)
        };
        service
            .grant(client, scope, permission)
            .map_err(|error| describe(&error))?;
        let admitted = (|| {
            let id = service.begin_operation(client, SERVICE_VERSION, scope, permission)?;
            service.start_operation(client, id)?;
            Ok::<_, ServiceError>(id)
        })();
        match admitted {
            Ok(id) => {
                self.canopen = Some((client, id, permission));
                Ok(())
            }
            Err(error) => {
                self.release_grant(service, client, permission);
                Err(describe(&error))
            }
        }
    }

    /// Grant one explicit NMT intent the exact physical diagnostic endpoint.
    pub(crate) fn begin_nmt(
        &mut self,
        service: &mut AppService,
        request: crate::send_engine::nmt::Request,
    ) -> Result<(), String> {
        if self.nmt.is_some() {
            return Err("An NMT command is still pending".into());
        }
        if !request.valid() {
            return Err("Invalid NMT confirmation or heartbeat timeout".into());
        }
        self.nmt = Some(self.begin_diagnostic(service, request.channel.get(), false)?);
        Ok(())
    }

    pub(crate) fn begin_probe(
        &mut self,
        service: &mut AppService,
        probe: crate::send_engine::xcp::Probe,
    ) -> Result<(), String> {
        if !probe.valid() || self.xcp.is_some() {
            return Err("Missing XCP confirmation or an XCP session is already running".into());
        }
        // XCP may also reach the simulated ECU on the in-process virtual bus.
        let (client, id, permission) = self.begin_diagnostic(service, probe.channel.get(), true)?;
        self.xcp = Some((client, id, permission, probe));
        Ok(())
    }

    /// Ends the grant of one finished operation. SDO, NMT, UDS, J1939 and XCP can
    /// share the permission of one endpoint; it lasts until the last of them ends.
    fn release_grant(
        &self,
        service: &mut AppService,
        client: ClientHandle,
        permission: Permission,
    ) {
        let xcp = self
            .xcp
            .map(|(client, id, permission, _)| (client, id, permission));
        let shared = [
            self.canopen,
            self.nmt,
            self.uds,
            self.uds_session,
            self.j1939,
            xcp,
        ]
        .into_iter()
        .flatten()
        .any(|(other, _, held)| other == client && held == permission);
        if !shared {
            service.revoke(client, Scope::Session(self.session), permission);
        }
    }

    fn begin_diagnostic(
        &mut self,
        service: &mut AppService,
        channel: u32,
        allow_virtual: bool,
    ) -> Result<(ClientHandle, OperationId, Permission), String> {
        self.check_start(service, &[channel])?;
        let client = self.client().ok_or("No live TX client")?;
        let endpoint = self.endpoint_of(channel).ok_or("No physical TX endpoint")?;
        if !(matches!(endpoint, TxEndpoint::Physical(_))
            || (allow_virtual && matches!(endpoint, TxEndpoint::Virtual(_))))
        {
            return Err("Diagnostic request requires a physical endpoint".into());
        }
        let scope = Scope::Session(self.session);
        let permission = Permission::DiagnosticRequest(endpoint);
        service
            .grant(client, scope, permission)
            .map_err(|error| describe(&error))?;
        let admitted = (|| {
            let id = service.begin_operation(client, SERVICE_VERSION, scope, permission)?;
            service.start_operation(client, id)?;
            Ok::<_, ServiceError>(id)
        })();
        match admitted {
            Ok(id) => Ok((client, id, permission)),
            Err(error) => {
                self.release_grant(service, client, permission);
                Err(describe(&error))
            }
        }
    }

    pub(crate) fn reconcile_probe(
        &mut self,
        service: &mut AppService,
        engine: &mut TxEngine,
        now: Duration,
    ) {
        let Some((client, id, permission, probe)) = self.xcp else {
            if engine.probe_status().busy() {
                self.stop_all(service);
                engine.force_disarm("Missing XCP diagnostic operation", now);
            }
            return;
        };
        if engine.probe_status().busy() && !engine.probe_current() {
            // A rebuilt ELF ends this session only, not other transmission.
            engine.cancel_probe("ELF binding revoked. Verify ECU allocation before retrying.");
        }
        let approved = engine.probe_status().probe == Some(probe)
            && self.armed
            && service.operation_status(client, id).is_ok_and(|op| {
                op.state == canexus_core::app_service::OperationState::Running
                    && op.scope == Scope::Session(self.session)
                    && op.permission == permission
            })
            && service
                .verify_approval(client, self.session, permission)
                .is_ok();
        // Stop all already ended the session; that keeps the measurement ready.
        if !approved && engine.probe_status().busy() {
            self.stop_all(service);
            engine.cancel_probe("Diagnostic permission revoked");
            engine.force_disarm("XCP approval lost", now);
        }
        if engine.probe_status().busy() {
            return;
        }
        let scope = Scope::Session(self.session);
        let verified = matches!(
            engine.probe_status().phase,
            crate::send_engine::xcp::Phase::Verified(_)
        );
        let result = if approved && verified && engine.probe_status().reason.is_none() {
            service.complete_operation(id, scope, Vec::new())
        } else {
            service.fail_operation(id, scope, ErrorKind::ProviderFailure)
        };
        if verified && (!approved || result.is_err()) {
            if let Some(probe) = engine.probe_status().probe {
                engine.refuse_probe(probe, "Application service rejected the check result");
            }
        }
        self.xcp = None;
        self.release_grant(service, client, permission);
    }

    /// Admits one UDS request on a physical or virtual channel.
    pub(crate) fn begin_uds(
        &mut self,
        service: &mut AppService,
        channel: u32,
    ) -> Result<(), String> {
        if self.uds.is_some() {
            return Err("A UDS request is still running".into());
        }
        self.uds = Some(self.begin_diagnostic(service, channel, true)?);
        Ok(())
    }

    /// Admits the periodic TesterPresent for one channel. It replaces an
    /// earlier one.
    pub(crate) fn begin_uds_session(
        &mut self,
        service: &mut AppService,
        channel: u32,
    ) -> Result<(), String> {
        let next = self.begin_diagnostic(service, channel, true)?;
        let previous = self.uds_session.replace(next);
        self.end_diagnostic(service, previous, true);
        Ok(())
    }

    fn end_diagnostic(
        &self,
        service: &mut AppService,
        operation: Option<(ClientHandle, OperationId, Permission)>,
        completed: bool,
    ) {
        let Some((client, id, permission)) = operation else {
            return;
        };
        let scope = Scope::Session(self.session);
        // The operation can already be gone with its client; the panel shows
        // the result of the exchange either way.
        let _ = if completed {
            service.complete_operation(id, scope, Vec::new())
        } else {
            service.fail_operation(id, scope, ErrorKind::ProviderFailure)
        };
        self.release_grant(service, client, permission);
    }

    /// Rechecks both UDS operations before every scheduler pass and ends
    /// those whose work is done.
    pub(crate) fn reconcile_uds(&mut self, service: &mut AppService, engine: &mut TxEngine) {
        let approved = |operation: Option<(ClientHandle, OperationId, Permission)>| {
            operation.is_some_and(|(client, _, permission)| {
                service
                    .verify_approval(client, self.session, permission)
                    .is_ok()
            })
        };
        let (request, session) = (approved(self.uds), approved(self.uds_session));
        if engine.uds_status().busy() && !request {
            engine.cancel_uds("Diagnostic permission revoked");
        }
        if engine.uds_status().keep_alive.is_some() && !session {
            engine.end_uds_keep_alive("Diagnostic permission revoked");
        }
        if !engine.uds_status().busy() {
            let operation = self.uds.take();
            let completed = matches!(
                &engine.uds_status().phase,
                crate::send_engine::uds::Phase::Done(reports)
                    if reports.iter().all(|report| report.result.is_ok())
            );
            self.end_diagnostic(service, operation, completed);
        }
        if engine.uds_status().keep_alive.is_none() {
            let operation = self.uds_session.take();
            let completed = engine.uds_status().keep_alive_ended.is_none();
            self.end_diagnostic(service, operation, completed);
        }
    }

    /// Admits one J1939 request with the flow control of its answer.
    pub(crate) fn begin_j1939(
        &mut self,
        service: &mut AppService,
        channel: u32,
    ) -> Result<(), String> {
        if self.j1939.is_some() {
            return Err("Another J1939 request is still running".into());
        }
        self.j1939 = Some(self.begin_diagnostic(service, channel, true)?);
        Ok(())
    }

    /// Rechecks the operation before every scheduler pass and ends it with
    /// its request.
    pub(crate) fn reconcile_j1939(&mut self, service: &mut AppService, engine: &mut TxEngine) {
        let approved = self.j1939.is_some_and(|(client, _, permission)| {
            service
                .verify_approval(client, self.session, permission)
                .is_ok()
        });
        if engine.j1939_status().busy() && !approved {
            engine.cancel_j1939("Diagnostic permission revoked");
        }
        if !engine.j1939_status().busy() {
            let operation = self.j1939.take();
            let completed = matches!(
                engine.j1939_status().results.back(),
                Some((_, crate::send_engine::j1939::Outcome::Done(report)))
                    if report.result.is_ok()
            );
            self.end_diagnostic(service, operation, completed);
        }
    }

    /// Rechecks the UDS and J1939 requests.
    pub(crate) fn reconcile_requests(&mut self, service: &mut AppService, engine: &mut TxEngine) {
        self.reconcile_uds(service, engine);
        self.reconcile_j1939(service, engine);
    }

    /// Recheck the operation-specific grant before every scheduler pass.
    pub(crate) fn reconcile_nmt(&mut self, service: &mut AppService, engine: &mut TxEngine) {
        if let Some((client, _, permission)) = self.nmt {
            if let Err(error) = service.verify_approval(client, self.session, permission) {
                engine.cancel_nmt(&format!("NMT approval lost: {}", describe(&error)));
                self.finish_nmt(service, engine);
            }
        } else if engine.nmt_status().busy() {
            engine.cancel_nmt("No live application-service NMT operation");
        }
    }

    /// Record adapter acceptance (not ECU state) and release the exact grant.
    pub(crate) fn finish_nmt(&mut self, service: &mut AppService, engine: &mut TxEngine) {
        let Some((client, id, permission)) = self.nmt else {
            return;
        };
        let status = engine.nmt_status();
        if status.busy() {
            return;
        }
        let scope = Scope::Session(self.session);
        let result = if status.phase == crate::send_engine::nmt::Phase::DriverAccepted {
            service.complete_operation(id, scope, Vec::new())
        } else {
            service.fail_operation(id, scope, ErrorKind::ProviderFailure)
        };
        self.nmt = None;
        if let Err(error) = result {
            engine.invalidate_nmt(&format!(
                "NMT result not accepted by service: {}",
                describe(&error)
            ));
        }
        self.release_grant(service, client, permission);
    }

    /// Check the exact service approval on every worker pass, before the
    /// protocol may dispatch another frame or accept a terminal result.
    pub(crate) fn reconcile_canopen(
        &mut self,
        service: &mut AppService,
        engine: &mut TxEngine,
        now: Duration,
    ) {
        if let Some((client, _, permission)) = self.canopen {
            if let Err(error) = service.verify_approval(client, self.session, permission) {
                let reason = format!("CANopen approval lost: {}", describe(&error));
                engine.refuse_canopen(&reason);
                self.finish_canopen(service, engine);
                self.stop_all(service);
                engine.force_disarm(&reason, now);
            }
        } else if engine.canopen_busy() {
            engine.refuse_canopen("No live application-service SDO operation");
            self.stop_all(service);
            engine.force_disarm("CANopen approval missing", now);
        }
    }

    /// Audit completion before publishing the local result. A revoked or
    /// stale service operation must not surface a verified ECU response.
    /// Release the operation-specific grant after every terminal outcome.
    pub(crate) fn finish_canopen(&mut self, service: &mut AppService, engine: &mut TxEngine) {
        let Some((client, id, permission)) = self.canopen else {
            return;
        };
        let status = engine.canopen_status();
        if status.busy() {
            return;
        }
        let scope = Scope::Session(self.session);
        let result = match status.phase {
            SdoPhase::Verified(result) | SdoPhase::Acknowledged(result) => {
                service.complete_operation(id, scope, result.bytes.clone())
            }
            _ => service.fail_operation(id, scope, ErrorKind::ProviderFailure),
        };
        self.canopen = None;
        if let Err(error) = result {
            engine.refuse_canopen(&format!(
                "SDO result not accepted by service: {}",
                describe(&error)
            ));
        }
        self.release_grant(service, client, permission);
    }

    /// Keeps engine and service in step; call once per worker pass, before
    /// the engine emits.
    ///
    /// - Expired clients are swept (their approvals end).
    /// - A disarm made inside the service (expiry, revoke, session end)
    ///   disarms the engine.
    /// - An engine that disarmed itself (fault, bus-off, disconnect) revokes
    ///   the approvals, so `active_approvals()` matches reality.
    /// - A revoked `Transmit` approval stops all further emission.
    ///
    /// Returns whether anything changed.
    pub fn reconcile(
        &mut self,
        service: &mut AppService,
        engine: &mut TxEngine,
        now: Duration,
    ) -> bool {
        service.sweep_expired();
        let mut changed = false;
        if self.shared.take_disarmed() && self.armed {
            // One endpoint was disarmed inside the service: the transmit
            // state is all-or-nothing, so disarm the others, their approvals
            // and their adapters too (idempotent).
            self.disarm(service);
            if engine.is_armed() {
                engine.force_disarm("Transmission was disarmed by the application service", now);
            }
            changed = true;
        }
        if self.armed {
            if !engine.is_armed() {
                self.disarm(service);
                changed = true;
            } else if let Err(reason) = self.check_start(service, &self.all_channels()) {
                self.disarm(service);
                engine.force_disarm(&format!("{reason}. Transmission was disarmed."), now);
                changed = true;
            }
        }
        changed
    }

    fn all_channels(&self) -> Vec<u32> {
        self.channels.iter().map(|(channel, _)| *channel).collect()
    }

    /// Ends the gate's client (capture end). Approvals are revoked by the
    /// service when the session stops; this also drops the client.
    pub fn close(&mut self, service: &mut AppService) {
        if self.armed {
            self.disarm(service);
        }
        if let Some((client, _)) = self.client.take() {
            service.disconnect(client);
        }
    }
}

/// Dispatch-time start check, abstracted so the trigger dispatcher needs no
/// service type.
pub trait StartGate {
    /// Whether a start on `channels` may go ahead.
    ///
    /// # Errors
    ///
    /// The refusal shown to the user.
    fn allow(&mut self, channels: &[u32]) -> Result<(), String>;
}

/// A [`StartGate`] backed by the live service.
pub struct ServiceStartGate<'a> {
    /// The worker's gate.
    pub gate: &'a TxGate,
    /// The worker's service.
    pub service: &'a AppService,
}

impl StartGate for ServiceStartGate<'_> {
    fn allow(&mut self, channels: &[u32]) -> Result<(), String> {
        self.gate.check_start(self.service, channels)
    }
}

/// Retained Trace history published for one query at a time.
#[derive(Clone, Default)]
pub struct TraceView(Arc<Mutex<Option<RetainedView<CanFrame>>>>);

impl TraceView {
    /// Publishes a view of the retained history (cheap: batch handles).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn set(&self, view: Option<RetainedView<CanFrame>>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = view;
    }
}

/// [`TraceProvider`] over the worker's retained history. The worker publishes
/// a [`RetainedView`] right before it dispatches a query and drops it after,
/// so no batch stays pinned and the history is never locked.
pub struct DesktopTraceProvider {
    view: TraceView,
}

impl DesktopTraceProvider {
    /// A provider reading the view published in `view`.
    #[must_use]
    pub const fn new(view: TraceView) -> Self {
        Self { view }
    }
}

fn row_of(event: &Observed<CanFrame>) -> TraceRow {
    let resolution = event.timestamp.resolution;
    let nanoseconds = u128::from(event.timestamp.ticks) * u128::from(resolution.numerator_ns())
        / u128::from(resolution.denominator());
    TraceRow {
        sequence: event.id.sequence,
        source: event.id.source,
        timestamp_ns: u64::try_from(nanoseconds).unwrap_or(u64::MAX),
        kind: u32::from(event.direction == EventDirection::Tx),
        data: event.value.data().to_vec(),
        truncated: false,
    }
}

impl TraceProvider for DesktopTraceProvider {
    fn query(
        &self,
        _session: SessionHandle,
        query: TraceQuery,
        max_rows: usize,
    ) -> Result<Vec<TraceRow>, HostError> {
        let guard = self.view.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(view) = guard.as_ref() else {
            return Err(HostError("No retained Trace history is available".into()));
        };
        let mut events = view
            .batches()
            .iter()
            .flat_map(|batch| batch.events().iter());
        let mut rows: Vec<TraceRow> = Vec::new();
        match query.selector {
            TraceSelector::Range { first, last } => {
                for event in events {
                    if event.id.sequence > last || rows.len() >= max_rows {
                        break;
                    }
                    if event.id.sequence >= first {
                        rows.push(row_of(event));
                    }
                }
            }
            TraceSelector::After { anchor } => {
                for event in events.filter(|e| e.id.sequence > anchor).take(max_rows) {
                    rows.push(row_of(event));
                }
            }
            TraceSelector::Before { anchor } => {
                let mut tail: std::collections::VecDeque<TraceRow> =
                    std::collections::VecDeque::with_capacity(max_rows.min(1024));
                for event in events.take_while(|e| e.id.sequence < anchor) {
                    if tail.len() == max_rows {
                        tail.pop_front();
                    }
                    tail.push_back(row_of(event));
                }
                rows.extend(tail);
            }
            TraceSelector::Newest => {
                let mut tail: std::collections::VecDeque<TraceRow> =
                    std::collections::VecDeque::with_capacity(max_rows.min(1024));
                for event in &mut events {
                    if tail.len() == max_rows {
                        tail.pop_front();
                    }
                    tail.push_back(row_of(event));
                }
                rows.extend(tail);
            }
        }
        Ok(rows)
    }
}

/// Facts about the open project, published by the UI thread when a project
/// loads or its resources change. One desktop process has one open project.
#[derive(Clone, Default)]
pub struct ProjectFacts(Arc<Mutex<Option<ProjectDetails>>>);

impl ProjectFacts {
    /// Replaces the published facts (`None`: no project open).
    pub fn publish(&self, details: Option<ProjectDetails>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = details;
    }

    /// Publishes the resources and status of a loaded project; resources
    /// whose file changed since load are `Stale`.
    pub fn publish_project(&self, project: &LoadedProject, changes: &[ResourceChange]) {
        let resources = project
            .resources
            .iter()
            .map(|resource| ResourceInfo {
                kind: format!("{:?}", resource.kind).to_lowercase(),
                path: resource.expression.clone(),
                status: if changes
                    .iter()
                    .any(|c| c.kind == resource.kind && c.index == resource.index)
                {
                    ResourceStatus::Stale
                } else if resource.status == FileStatus::Present {
                    ResourceStatus::Present
                } else if resource.status == FileStatus::Missing {
                    ResourceStatus::Missing
                } else {
                    ResourceStatus::Invalid
                },
            })
            .collect();
        self.publish(Some(ProjectDetails {
            name: project.definition.name.clone(),
            resources,
        }));
    }

    fn current(&self) -> Option<ProjectDetails> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// The process-wide project facts the capture workers report.
#[must_use]
pub fn project_facts() -> ProjectFacts {
    static FACTS: OnceLock<ProjectFacts> = OnceLock::new();
    FACTS.get_or_init(ProjectFacts::default).clone()
}

/// [`ProjectInfoProvider`] over [`ProjectFacts`].
pub struct DesktopProjectInfo {
    facts: ProjectFacts,
}

impl DesktopProjectInfo {
    /// A provider reporting `facts`.
    #[must_use]
    pub const fn new(facts: ProjectFacts) -> Self {
        Self { facts }
    }
}

impl ProjectInfoProvider for DesktopProjectInfo {
    fn project_info(&self, _project: ProjectHandle) -> Result<ProjectDetails, HostError> {
        Ok(self.facts.current().unwrap_or_else(|| ProjectDetails {
            name: "(no project open)".to_owned(),
            resources: Vec::new(),
        }))
    }
}

/// A dispatched SDO request. The scope pins the session generation, so a
/// response after revocation or a session change is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SdoTicket {
    operation: OperationId,
    scope: Scope,
}

struct SdoSession {
    live: LiveService,
    client: ClientHandle,
    endpoint: TxEndpoint,
}

const SDO_PERMISSIONS: fn(TxEndpoint) -> [Permission; 2] = |endpoint| {
    [
        Permission::Transmit(endpoint),
        Permission::DiagnosticRequest(endpoint),
    ]
};

/// Approval and operation registry of the virtual CANopen explorer, a GUI
/// client of the **capture worker's** service.
///
/// The explorer has no service of its own: it needs the running virtual
/// capture and shares its service, session and virtual endpoint. A click on an
/// NMT or SDO action is the explicit user action (DEV-DEC-065): it grants
/// `Transmit` (NMT) and `DiagnosticRequest` (SDO) for the already-ready
/// virtual endpoint. This client cannot establish TX readiness. Stop all
/// cancels operations and revokes diagnostic approval, and each SDO request is an
/// operation whose response is delivered under the scope it started in, so a
/// stale response is refused. User actions wait at most 20 ms per call for a
/// busy worker, then fail explicitly; display queries never wait. A hardware capture is
/// refused: this explorer simulates a virtual node and never arms a real bus.
#[derive(Default)]
pub struct SdoGate {
    inner: Option<SdoSession>,
    /// Last known answer, shown while the worker holds the service.
    last_approved: std::cell::Cell<bool>,
}

impl SdoGate {
    /// A gate without approval.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The user authorizes virtual NMT and SDO on the running capture.
    ///
    /// # Errors
    ///
    /// A readable refusal; nothing is approved then. Without a running
    /// virtual capture there is no service session to approve on.
    pub fn approve(&mut self, live: Option<&LiveService>) -> Result<(), String> {
        let live = live.ok_or_else(|| {
            "Start the virtual capture first: SDO is authorized on its service session".to_owned()
        })?;
        if let Some(inner) = &self.inner {
            if inner.live.same_session(live) && inner.live.is_alive() {
                let approved = live
                    .with_action(|service| {
                        SDO_PERMISSIONS(inner.endpoint)
                            .into_iter()
                            .all(|permission| {
                                service
                                    .verify_approval(inner.client, live.session, permission)
                                    .is_ok()
                            })
                    })
                    .map_err(|kind| format!("The capture service is not available ({kind:?})"))?;
                if approved {
                    self.last_approved.set(true);
                    return Ok(());
                }
            }
            // A changed capture or a revoked grant is not an approval.
            self.revoke();
        }
        let endpoint = live.virtual_endpoint.ok_or_else(|| {
            "The virtual CANopen explorer needs the virtual capture, not a hardware capture"
                .to_owned()
        })?;
        let session = live.session;
        let project = live.project;
        let client = live
            .with_action(|service| {
                if !service.armed_endpoints(session).contains(&endpoint) {
                    return Err("Measurement TX readiness is unavailable".to_owned());
                }
                let client = service
                    .connect(project, Origin::Gui, Instant::now() + GUI_LEASE)
                    .map_err(|error| describe(&error))?;
                let scope = Scope::Session(session);
                let result = SDO_PERMISSIONS(endpoint)
                    .into_iter()
                    .try_for_each(|permission| service.grant(client, scope, permission));
                match result {
                    Ok(()) => Ok(client),
                    Err(error) => {
                        service.disconnect(client);
                        Err(describe(&error))
                    }
                }
            })
            .map_err(|kind| format!("The capture service is not available ({kind:?})"))??;
        self.inner = Some(SdoSession {
            live: live.clone(),
            client,
            endpoint,
        });
        self.last_approved.set(true);
        Ok(())
    }

    /// Ends this client's approvals and disconnects, cancelling open requests.
    /// Measurement TX readiness is owned by the worker and is not changed.
    pub fn revoke(&mut self) {
        self.last_approved.set(false);
        let Some(inner) = self.inner.take() else {
            return;
        };
        let SdoSession {
            live,
            client,
            endpoint,
        } = inner;
        let session = live.session;
        let result = live.with(|service| {
            let scope = Scope::Session(session);
            for permission in SDO_PERMISSIONS(endpoint) {
                service.revoke(client, scope, permission);
            }
            service.disconnect(client);
        });
        if result == Err(ErrorKind::Unavailable) {
            live.defer_disconnect(client);
        }
    }

    /// Drop any old capture approval as soon as the explorer changes session.
    pub(crate) fn retain_session(&mut self, live: Option<&LiveService>) {
        if self
            .inner
            .as_ref()
            .is_some_and(|inner| live.is_none_or(|current| !inner.live.same_session(current)))
        {
            self.revoke();
        }
    }

    /// A current decision for a virtual NMT dispatch, never a cached UI flag.
    pub(crate) fn verify_transmit(&self) -> bool {
        self.inner.as_ref().is_some_and(|inner| {
            inner.live.with_action(|service| {
                service
                    .verify_approval(
                        inner.client,
                        inner.live.session,
                        Permission::Transmit(inner.endpoint),
                    )
                    .is_ok()
            }) == Ok(true)
        })
    }

    /// Whether `permission` is still approved right now. While the worker
    /// holds the service this reports the last known answer; `begin` and
    /// `complete` are always authoritative.
    #[must_use]
    pub fn is_approved(&self, diagnostic: bool) -> bool {
        let Some(inner) = &self.inner else {
            return false;
        };
        let permission = if diagnostic {
            Permission::DiagnosticRequest(inner.endpoint)
        } else {
            Permission::Transmit(inner.endpoint)
        };
        let session = inner.live.session;
        let client = inner.client;
        match inner
            .live
            .with(|service| service.verify_approval(client, session, permission).is_ok())
        {
            Ok(approved) => {
                self.last_approved.set(approved);
                approved
            }
            Err(ErrorKind::Unavailable) => self.last_approved.get(),
            Err(_) => false,
        }
    }

    /// Starts one SDO request as an operation of the capture's service.
    ///
    /// # Errors
    ///
    /// The approval was revoked, the capture ended, the service was busy or a
    /// limit was reached.
    pub fn begin(&mut self) -> Result<SdoTicket, ErrorKind> {
        let inner = self.inner.as_ref().ok_or(ErrorKind::PermissionDenied)?;
        let scope = Scope::Session(inner.live.session);
        let permission = Permission::DiagnosticRequest(inner.endpoint);
        let client = inner.client;
        inner
            .live
            .with_action(|service| {
                let operation = service
                    .begin_operation(client, SERVICE_VERSION, scope, permission)
                    .map_err(|error| error.kind())?;
                service
                    .start_operation(client, operation)
                    .map_err(|error| error.kind())?;
                Ok(SdoTicket { operation, scope })
            })
            .and_then(|result| result)
    }

    /// Delivers the response. A stale ticket (approval revoked by anyone,
    /// session ended or replaced) is refused and the response is dropped.
    ///
    /// # Errors
    ///
    /// The response was stale or the service was busy.
    pub fn complete(&mut self, ticket: SdoTicket, response: Vec<u8>) -> Result<(), ErrorKind> {
        let inner = self.inner.as_ref().ok_or(ErrorKind::StaleHandle)?;
        inner
            .live
            .with_action(|service| {
                service
                    .complete_operation(ticket.operation, ticket.scope, response)
                    .map_err(|error| error.kind())
            })
            .and_then(|result| result)
    }

    /// Reports a failed request. Stale tickets are ignored.
    pub fn fail(&mut self, ticket: SdoTicket, kind: ErrorKind) {
        if let Some(inner) = &self.inner {
            let _ = inner.live.with_action(|service| {
                let _ = service.fail_operation(ticket.operation, ticket.scope, kind);
            });
        }
    }
}

impl Drop for SdoGate {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{path::PathBuf, sync::atomic::AtomicUsize};

    use canexus_core::{
        app_service::{
            ApprovalInfo, PhysicalStartError, PhysicalStartRequest, PhysicalStarter, Reply,
        },
        can::{CanFrameFlags, CanId},
        event::ChannelId,
        ingest::{BatchBudget, IngestConfig},
        session::{
            provider::{CaptureProviders, ProviderId, StartedProvider, Transport},
            CaptureSession, FlushClock, SessionConfig,
        },
        transmit::sequence::{SequenceDefinition, SequenceLimits, SequenceStep, SequenceTimeout},
        trigger::{Condition, FrameCondition, IdMatch},
        SourceId,
    };
    use canexus_hardware::{Device, OpenMode, Timing};

    use super::*;
    use crate::{
        hardware_source::{ChannelRequest, DriverSource, VECTOR_BACKEND},
        send_engine::{RowJob, Schedule, TxCommand},
        service_link::SharedService,
    };

    const SOURCE: SourceId = SourceId::new(1);

    struct FakePort {
        armed: AtomicBool,
        refuse: AtomicBool,
        arms: AtomicUsize,
    }

    impl FakePort {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                armed: AtomicBool::new(false),
                refuse: AtomicBool::new(false),
                arms: AtomicUsize::new(0),
            })
        }
    }

    impl AdapterPort for FakePort {
        fn arm(&self) -> Result<(), String> {
            if self.refuse.load(Ordering::SeqCst) {
                return Err("The channel was opened listen-only".into());
            }
            self.arms.fetch_add(1, Ordering::SeqCst);
            self.armed.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn disarm(&self) {
            self.armed.store(false, Ordering::SeqCst);
        }
    }

    struct FakeStarter;

    impl PhysicalStarter for FakeStarter {
        fn backend(&self) -> &'static str {
            VECTOR_BACKEND
        }

        fn transport(&self) -> Transport {
            Transport::Can
        }

        fn start(
            &self,
            request: PhysicalStartRequest<'_>,
        ) -> Result<StartedProvider, PhysicalStartError> {
            CaptureSession::start(request.config, request.budget, request.sources)
                .map(StartedProvider::Can)
                .map_err(|error| PhysicalStartError(format!("{error:?}")))
        }
    }

    fn config() -> SessionConfig {
        SessionConfig {
            ingest: IngestConfig::new(4, 4, 1).unwrap(),
            flush_after: Duration::from_millis(15),
            stop_grace: Duration::ZERO,
            clock: FlushClock::RealTime,
        }
    }

    fn physical_request(modes: &[OpenMode]) -> HardwareRequest {
        HardwareRequest {
            driver: DriverSource::Shim(PathBuf::from("unused")),
            channels: modes
                .iter()
                .zip(0_u32..)
                .map(|(&mode, desktop_channel)| ChannelRequest {
                    device: Device {
                        channel: 42 + desktop_channel,
                        device_id: 123,
                        controller: 1,
                        capabilities: 1,
                    },
                    timing: Timing {
                        nominal_bitrate: 500_000,
                        ..Timing::default()
                    },
                    mode,
                    desktop_channel,
                })
                .collect(),
        }
    }

    struct Rig {
        service: AppService,
        gate: TxGate,
        engine: TxEngine,
        project: ProjectHandle,
        session: SessionHandle,
        ports: Vec<Arc<FakePort>>,
    }

    fn open_service() -> (AppService, ProjectHandle, ClientHandle, Arc<GateShared>) {
        let mut service = AppService::new(
            CaptureProviders::new(false),
            config(),
            BatchBudget::new(1 << 20),
        );
        let shared = Arc::new(GateShared::default());
        service.set_tx_authority(Box::new(DesktopTxAuthority::new(Arc::clone(&shared))));
        let project = service.open_project(&[SOURCE]).unwrap();
        let starter = service
            .connect(
                project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        (service, project, starter, shared)
    }

    fn virtual_rig() -> Rig {
        let (mut service, project, starter, shared) = open_service();
        service
            .grant(
                starter,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
        let Reply::Started(session) = service
            .dispatch(
                starter,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("start")
        };
        let gate = TxGate::new(
            project,
            session,
            &TxTarget::Virtual,
            None,
            Arc::clone(&shared),
        );
        Rig {
            service,
            gate,
            engine: TxEngine::new(),
            project,
            session,
            ports: Vec::new(),
        }
    }

    fn physical_rig(modes: &[OpenMode]) -> Rig {
        let request = physical_request(modes);
        let (mut service, project, starter, shared) = open_service();
        service.register_physical(Box::new(FakeStarter)).unwrap();
        let selection = request.selection().unwrap();
        for endpoint in selection.endpoints() {
            service
                .grant(
                    starter,
                    Scope::Project(project),
                    Permission::StartPhysical(*endpoint),
                )
                .unwrap();
        }
        let Reply::Started(session) = service
            .dispatch(
                starter,
                SERVICE_VERSION,
                Command::StartPhysical { project, selection },
            )
            .unwrap()
        else {
            panic!("start")
        };
        let mut ports = Vec::new();
        for channel in request.channels.iter().filter(|c| c.transmit()) {
            let port = FakePort::new();
            shared.add_port(TxEndpoint::Physical(channel.endpoint()), port.clone());
            ports.push(port);
        }
        let target = request.target();
        let gate = TxGate::new(
            project,
            session,
            &target,
            Some(&request),
            Arc::clone(&shared),
        );
        Rig {
            service,
            gate,
            engine: TxEngine::new(),
            project,
            session,
            ports,
        }
    }

    impl Rig {
        /// The worker's arm: service first, then the engine.
        fn arm(&mut self) -> Result<(), String> {
            match self.gate.arm(&mut self.service) {
                Ok(()) => {
                    self.engine.apply(TxCommand::Arm(true), Duration::ZERO);
                    Ok(())
                }
                Err(reason) => {
                    self.engine.refuse_arm(&reason);
                    Err(reason)
                }
            }
        }

        fn frame_job(channel: u32) -> RowJob {
            RowJob::Frame {
                channel: ChannelId::new(channel),
                frame: CanFrame::new(
                    CanId::standard(0x321).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[1],
                )
                .unwrap(),
                schedule: Schedule::OneShot,
            }
        }
    }

    #[test]
    fn arm_through_the_service_allows_transmit_and_lists_the_approvals() {
        let mut rig = virtual_rig();
        assert!(
            rig.gate.check_start(&rig.service, &[0]).is_err(),
            "not armed yet"
        );
        rig.arm().unwrap();
        assert!(rig.gate.is_armed() && rig.engine.is_armed());
        rig.gate.check_start(&rig.service, &[0, 1]).unwrap();
        let approvals = rig.service.active_approvals();
        // ArmTransmit and Transmit for both virtual endpoints, all armed.
        assert_eq!(approvals.len(), 4);
        assert!(approvals.iter().all(|a| a.armed && a.origin == Origin::Gui));
        assert_eq!(rig.service.armed_endpoints(rig.session).len(), 2);
        rig.engine.apply(
            TxCommand::Start {
                row: 1,
                job: Rig::frame_job(0),
            },
            Duration::ZERO,
        );
        assert_eq!(rig.engine.step(Duration::from_millis(1), 8).len(), 1);
    }

    #[test]
    fn transmit_without_arm_is_refused_by_the_service() {
        let mut rig = virtual_rig();
        assert!(rig.gate.check_start(&rig.service, &[0]).is_err());
        assert!(rig.service.active_approvals().is_empty());
        // A client that holds only a Transmit grant still cannot transmit
        // while the endpoint is not armed.
        let client = rig
            .service
            .connect(
                rig.project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        let endpoint = TxEndpoint::Virtual(0);
        rig.service
            .grant(
                client,
                Scope::Session(rig.session),
                Permission::Transmit(endpoint),
            )
            .unwrap();
        assert!(rig
            .service
            .verify_approval(client, rig.session, Permission::Transmit(endpoint))
            .is_err());
        // A channel that is not a transmit endpoint has no approval either.
        rig.arm().unwrap();
        assert!(rig.gate.check_start(&rig.service, &[7]).is_err());
    }

    #[test]
    fn a_refusing_adapter_arms_nothing_all_or_nothing() {
        let mut rig = physical_rig(&[OpenMode::Transmit, OpenMode::Transmit]);
        rig.ports[1].refuse.store(true, Ordering::SeqCst);
        let reason = rig.arm().unwrap_err();
        assert!(reason.contains("listen-only"), "{reason}");
        assert!(rig.ports.iter().all(|p| !p.armed.load(Ordering::SeqCst)));
        assert!(!rig.engine.is_armed());
        assert!(rig.service.armed_endpoints(rig.session).is_empty());
        assert!(rig.service.active_approvals().is_empty());
        // The user can try again once the adapter accepts.
        rig.ports[1].refuse.store(false, Ordering::SeqCst);
        rig.arm().unwrap();
        assert!(rig.ports.iter().all(|p| p.armed.load(Ordering::SeqCst)));
        assert_eq!(rig.service.armed_endpoints(rig.session).len(), 2);
    }

    #[test]
    fn a_listen_only_capture_cannot_be_armed() {
        let mut rig = physical_rig(&[OpenMode::ListenOnly]);
        let reason = rig.arm().unwrap_err();
        assert!(reason.contains("listen-only"), "{reason}");
        assert!(rig.service.active_approvals().is_empty());
    }

    #[test]
    fn bus_off_disarm_revokes_the_service_approvals() {
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.arm().unwrap();
        assert_eq!(rig.service.active_approvals().len(), 2);
        // The bridge disarms the engine on bus-off, fault or disconnect.
        rig.engine.force_disarm(
            "Hardware TX: bus-off. Transmission was disarmed.",
            Duration::ZERO,
        );
        assert!(rig
            .gate
            .reconcile(&mut rig.service, &mut rig.engine, Duration::ZERO));
        assert!(
            rig.service.active_approvals().is_empty(),
            "approvals match reality"
        );
        assert!(rig.service.armed_endpoints(rig.session).is_empty());
        assert!(!rig.ports[0].armed.load(Ordering::SeqCst));
        assert!(rig.gate.check_start(&rig.service, &[0]).is_err());
        // Re-arming needs a new explicit arm, which grants again.
        rig.arm().unwrap();
        assert_eq!(rig.service.active_approvals().len(), 2);
    }

    #[test]
    fn disarming_one_of_two_endpoints_disarms_the_others_too() {
        let mut rig = physical_rig(&[OpenMode::Transmit, OpenMode::Transmit]);
        rig.arm().unwrap();
        assert_eq!(rig.service.active_approvals().len(), 4);
        let client = rig.gate.client().expect("armed gate has a client");
        let endpoint = rig.gate.endpoints[0];
        rig.service
            .dispatch(
                client,
                SERVICE_VERSION,
                Command::DisarmTransmit {
                    session: rig.session,
                    endpoint,
                },
            )
            .unwrap();
        assert!(rig
            .gate
            .reconcile(&mut rig.service, &mut rig.engine, Duration::ZERO));
        assert!(!rig.engine.is_armed());
        assert!(!rig.gate.is_armed());
        assert!(rig.service.armed_endpoints(rig.session).is_empty());
        assert!(rig.service.active_approvals().is_empty());
        assert!(rig.ports.iter().all(|p| !p.armed.load(Ordering::SeqCst)));
    }

    #[test]
    fn arm_after_a_stale_self_disarm_rearms_the_adapters() {
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.arm().unwrap();
        // The bridge self-disarmed the adapters (bus-off) at the end of a
        // pass; the service and the gate still say armed.
        rig.ports[0].armed.store(false, Ordering::SeqCst);
        assert!(rig.gate.is_armed());
        rig.gate
            .arm_fresh(&mut rig.service, &mut rig.engine, Duration::ZERO)
            .unwrap();
        assert!(
            rig.ports[0].armed.load(Ordering::SeqCst),
            "adapters re-armed"
        );
        assert!(rig.gate.is_armed());
        rig.gate.check_start(&rig.service, &[0]).unwrap();
    }

    #[test]
    fn a_disarm_inside_the_service_disarms_the_engine() {
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.arm().unwrap();
        // The owner stops all transmission (for example at project close).
        rig.service.stop_all_tx(rig.project);
        assert!(rig
            .gate
            .reconcile(&mut rig.service, &mut rig.engine, Duration::ZERO));
        assert!(!rig.engine.is_armed());
        assert!(!rig.ports[0].armed.load(Ordering::SeqCst));
        assert!(rig.engine.snapshot().forced_disarms >= 1);
    }

    #[test]
    fn stop_all_and_disarm_work_when_the_service_rejects_everything_else() {
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.arm().unwrap();
        let client = rig.gate.client().unwrap();
        // Exhaust the client's command window: every other command is refused.
        rig.service
            .set_client_limits(
                client,
                canexus_core::app_service::ClientLimits {
                    max_in_flight: 1,
                    max_commands: 1,
                    window: Duration::from_secs(60),
                },
            )
            .unwrap();
        rig.service
            .grant(client, Scope::Session(rig.session), Permission::ReadHealth)
            .unwrap();
        for _ in 0..2 {
            let refused =
                rig.service
                    .dispatch(client, SERVICE_VERSION, Command::ReadHealth(rig.session));
            assert!(refused.is_err(), "the rate window is exhausted");
        }
        rig.gate.stop_all(&mut rig.service);
        assert!(!rig.ports[0].armed.load(Ordering::SeqCst));
        assert!(rig.service.armed_endpoints(rig.session).is_empty());
        assert!(rig.service.active_approvals().is_empty());
        // Arming itself is refused while the window is exhausted.
        assert!(rig.arm().is_err());
        // Even without a client the owner fallback ends disarmed.
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.arm().unwrap();
        let client = rig.gate.client().unwrap();
        rig.service.disconnect(client);
        rig.gate.disarm(&mut rig.service);
        assert!(!rig.ports[0].armed.load(Ordering::SeqCst));
        assert!(rig.service.armed_endpoints(rig.session).is_empty());
        assert!(rig.service.active_approvals().is_empty());
    }

    #[test]
    fn a_revoked_transmit_approval_stops_a_running_sequence() {
        let mut rig = virtual_rig();
        rig.arm().unwrap();
        let wait_forever = Condition::frame(
            FrameCondition::any().with_id(IdMatch::exact(CanId::standard(0x555).unwrap())),
        );
        let steps = vec![
            SequenceStep::Send {
                channel: ChannelId::new(0),
                frame: CanFrame::new(
                    CanId::standard(0x7a5).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[7],
                )
                .unwrap(),
            },
            SequenceStep::WaitFor {
                condition: wait_forever,
                timeout: Duration::from_secs(60),
                on_timeout: SequenceTimeout::Fail,
            },
            SequenceStep::Send {
                channel: ChannelId::new(0),
                frame: CanFrame::new(
                    CanId::standard(0x7a6).unwrap(),
                    CanFrameFlags::CLASSIC,
                    1,
                    &[8],
                )
                .unwrap(),
            },
        ];
        let start = TxCommand::SeqStart {
            id: 1,
            def: Box::new(SequenceDefinition::new(steps, &SequenceLimits::default()).unwrap()),
        };
        rig.gate
            .check_start(&rig.service, &crate::send_engine::start_channels(&start))
            .unwrap();
        rig.engine.apply(start, Duration::ZERO);
        assert!(rig.engine.is_sequence_running(1));
        assert_eq!(rig.engine.step(Duration::from_millis(1), 8).len(), 1);
        // The owner withdraws the Transmit approval of endpoint 0.
        let client = rig.gate.client().unwrap();
        rig.service.revoke(
            client,
            Scope::Session(rig.session),
            Permission::Transmit(TxEndpoint::Virtual(0)),
        );
        // The next worker pass reconciles before the engine emits.
        assert!(rig
            .gate
            .reconcile(&mut rig.service, &mut rig.engine, Duration::from_millis(2)));
        assert!(!rig.engine.is_armed());
        assert!(!rig.engine.is_sequence_running(1), "the sequence stopped");
        assert!(
            rig.engine.step(Duration::from_secs(1), 8).is_empty(),
            "no further emission"
        );
        assert!(rig.service.active_approvals().is_empty());
    }

    #[test]
    fn a_revoked_approval_refuses_trigger_style_starts() {
        let mut rig = virtual_rig();
        rig.arm().unwrap();
        {
            let mut gate = ServiceStartGate {
                gate: &rig.gate,
                service: &rig.service,
            };
            gate.allow(&[0]).unwrap();
        }
        let client = rig.gate.client().unwrap();
        rig.service.revoke(
            client,
            Scope::Session(rig.session),
            Permission::Transmit(TxEndpoint::Virtual(0)),
        );
        let mut gate = ServiceStartGate {
            gate: &rig.gate,
            service: &rig.service,
        };
        assert!(gate.allow(&[0]).is_err());
        // The other endpoint keeps its approval.
        gate.allow(&[1]).unwrap();
    }

    #[test]
    fn the_session_end_revokes_everything() {
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.arm().unwrap();
        rig.service.stop_capture(rig.session).unwrap();
        assert!(rig.service.active_approvals().is_empty());
        assert!(
            !rig.ports[0].armed.load(Ordering::SeqCst),
            "the service disarmed the adapter"
        );
        rig.gate.close(&mut rig.service);
    }

    #[test]
    fn the_authority_tolerates_a_disarm_of_an_endpoint_it_never_armed() {
        let shared = Arc::new(GateShared::default());
        let mut authority = DesktopTxAuthority::new(Arc::clone(&shared));
        let rig = virtual_rig();
        authority.disarm(rig.session, TxEndpoint::Virtual(9));
        authority.stop_all(rig.project);
        assert!(shared.take_disarmed());
    }

    /// Normalized audit shape: actions with identities erased and the client
    /// kind dropped, so two origins can be compared.
    fn shape(service: &AppService) -> Vec<(String, bool)> {
        service
            .audit()
            .map(|entry| {
                let text: String = format!("{:?}", entry.action)
                    .replace("(Gui)", "")
                    .replace("(Cli)", "")
                    .chars()
                    .filter(|c| !c.is_ascii_digit())
                    .collect();
                (text, entry.outcome.is_ok())
            })
            .collect()
    }

    /// The same user-visible actions for any client kind: capture, arm,
    /// transmit check, disarm, transmit refused.
    fn script(origin: Origin) -> (Vec<(String, bool)>, Vec<bool>) {
        let mut service = AppService::new(
            CaptureProviders::new(false),
            config(),
            BatchBudget::new(1 << 20),
        );
        let shared = Arc::new(GateShared::default());
        service.set_tx_authority(Box::new(DesktopTxAuthority::new(shared)));
        let project = service.open_project(&[SOURCE]).unwrap();
        let client = service
            .connect(project, origin, Instant::now() + Duration::from_secs(60))
            .unwrap();
        service
            .grant(
                client,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
        let Reply::Started(session) = service
            .dispatch(
                client,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("start")
        };
        let endpoint = TxEndpoint::Virtual(0);
        let scope = Scope::Session(session);
        let mut results = Vec::new();
        results.push(
            service
                .verify_approval(client, session, Permission::Transmit(endpoint))
                .is_ok(),
        );
        for permission in [
            Permission::ArmTransmit(endpoint),
            Permission::Transmit(endpoint),
        ] {
            service.grant(client, scope, permission).unwrap();
        }
        service
            .dispatch(
                client,
                SERVICE_VERSION,
                Command::ArmTransmit { session, endpoint },
            )
            .unwrap();
        results.push(
            service
                .verify_approval(client, session, Permission::Transmit(endpoint))
                .is_ok(),
        );
        service
            .dispatch(
                client,
                SERVICE_VERSION,
                Command::DisarmTransmit { session, endpoint },
            )
            .unwrap();
        results.push(
            service
                .verify_approval(client, session, Permission::Transmit(endpoint))
                .is_ok(),
        );
        (shape(&service), results)
    }

    #[test]
    fn gui_and_cli_clients_get_equivalent_results_and_audit() {
        let gui = script(Origin::Gui);
        let cli = script(Origin::Cli);
        assert_eq!(gui, cli);
        assert_eq!(gui.1, vec![false, true, false]);
        // Plugins cannot acquire capture control or active TX approvals.
        let (mut service, project, starter, _shared) = open_service();
        let plugin = service
            .connect(
                project,
                Origin::Plugin,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!(
            service
                .grant(
                    plugin,
                    Scope::Project(project),
                    Permission::StartCapture(ProviderId::VirtualCan),
                )
                .unwrap_err()
                .kind(),
            ErrorKind::PermissionDenied
        );
        service
            .grant(
                starter,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
        let Reply::Started(session) = service
            .dispatch(
                starter,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("start")
        };
        let endpoint = TxEndpoint::Virtual(0);
        for permission in [
            Permission::StopCapture,
            Permission::ArmTransmit(endpoint),
            Permission::Transmit(endpoint),
        ] {
            assert_eq!(
                service
                    .grant(plugin, Scope::Session(session), permission)
                    .unwrap_err()
                    .kind(),
                ErrorKind::PermissionDenied
            );
        }
        service
            .grant(starter, Scope::Session(session), Permission::StopCapture)
            .unwrap();
        service
            .dispatch(starter, SERVICE_VERSION, Command::StopCapture(session))
            .unwrap();
    }

    // ---- Providers ----

    #[test]
    fn project_facts_report_the_resources_and_status() {
        let rig = virtual_rig();
        let facts = ProjectFacts::default();
        let provider = DesktopProjectInfo::new(facts.clone());
        assert!(provider
            .project_info(rig.project)
            .unwrap()
            .resources
            .is_empty());
        facts.publish(Some(ProjectDetails {
            name: "ecu".into(),
            resources: vec![ResourceInfo {
                kind: "dbc".into(),
                path: "a.dbc".into(),
                status: ResourceStatus::Stale,
            }],
        }));
        let details = provider.project_info(rig.project).unwrap();
        assert_eq!(details.name, "ecu");
        assert_eq!(details.resources[0].status, ResourceStatus::Stale);
    }

    #[test]
    fn project_info_through_the_service_is_bounded_and_tagged_with_the_session() {
        let mut rig = virtual_rig();
        let facts = ProjectFacts::default();
        facts.publish(Some(ProjectDetails {
            name: "ecu".into(),
            resources: (0..600)
                .map(|n| ResourceInfo {
                    kind: "dbc".into(),
                    path: format!("{n}.dbc"),
                    status: ResourceStatus::Present,
                })
                .collect(),
        }));
        rig.service
            .set_project_info_provider(Box::new(DesktopProjectInfo::new(facts)));
        let client = rig
            .service
            .connect(
                rig.project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        rig.service
            .grant(client, Scope::Project(rig.project), Permission::ProjectInfo)
            .unwrap();
        let Reply::Project(report) = rig
            .service
            .dispatch(client, SERVICE_VERSION, Command::ProjectInfo(rig.project))
            .unwrap()
        else {
            panic!("project report")
        };
        assert!(report.truncated);
        assert_eq!(
            report.resources.len(),
            canexus_core::app_service::MAX_PROJECT_RESOURCES
        );
        assert_eq!(report.sessions, vec![rig.session]);
    }

    #[test]
    fn the_unused_trace_view_reports_an_error_not_a_panic() {
        let mut rig = virtual_rig();
        let view = TraceView::default();
        rig.service
            .set_trace_provider(Box::new(DesktopTraceProvider::new(view)));
        let client = rig
            .service
            .connect(
                rig.project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        rig.service
            .grant(client, Scope::Session(rig.session), Permission::QueryTrace)
            .unwrap();
        let reply = rig.service.dispatch(
            client,
            SERVICE_VERSION,
            Command::QueryTrace {
                session: rig.session,
                query: TraceQuery {
                    selector: TraceSelector::Newest,
                    limit: 8,
                },
            },
        );
        assert!(matches!(reply, Err(ServiceError::Host(_))));
    }

    // ---- SDO operation registry (shares the capture worker's service) ----

    /// The worker's service with a virtual capture, as the SDO gate sees it.
    pub(crate) struct SdoRig {
        pub(crate) service: SharedService,
        pub(crate) live: LiveService,
        pub(crate) gate: TxGate,
    }

    pub(crate) fn sdo_rig() -> SdoRig {
        let (mut service, project, starter, shared) = open_service();
        service
            .grant(
                starter,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
        let Reply::Started(session) = service
            .dispatch(
                starter,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("start")
        };
        let service = SharedService::new(service);
        let live = LiveService::new(&service, project, session, Some(TxEndpoint::Virtual(0)));
        let mut gate = TxGate::new(project, session, &TxTarget::Virtual, None, shared);
        gate.arm(&mut service.lock()).unwrap();
        SdoRig {
            service,
            live,
            gate,
        }
    }

    impl SdoRig {
        fn approvals(&self) -> Vec<ApprovalInfo> {
            self.service.lock().active_approvals()
        }

        fn only_measurement_approvals(&self) -> bool {
            self.approvals()
                .iter()
                .all(|info| Some(info.client) == self.gate.client())
        }
    }

    #[test]
    fn sdo_requests_need_the_explicit_approval() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        assert!(!gate.is_approved(true) && !gate.is_approved(false));
        assert_eq!(gate.begin().unwrap_err(), ErrorKind::PermissionDenied);
        gate.approve(Some(&rig.live)).unwrap();
        assert!(gate.is_approved(true) && gate.is_approved(false));
        let ticket = gate.begin().unwrap();
        gate.complete(ticket, vec![1, 2, 3, 4]).unwrap();
        gate.revoke();
        assert!(!gate.is_approved(true));
        assert!(gate.begin().is_err());
        assert!(rig.only_measurement_approvals());
    }

    #[test]
    fn sdo_needs_a_running_virtual_capture() {
        let mut gate = SdoGate::new();
        let error = gate.approve(None).unwrap_err();
        assert!(error.contains("capture"), "{error}");
        assert!(!gate.is_approved(false));
        // A hardware capture exposes no virtual endpoint: refused, and
        // nothing was approved on its service.
        let mut rig = sdo_rig();
        rig.live.virtual_endpoint = None;
        let error = gate.approve(Some(&rig.live)).unwrap_err();
        assert!(error.contains("virtual"), "{error}");
        assert!(rig.only_measurement_approvals());
        // A capture that ended is a stale handle, not an approval.
        let live = sdo_rig().live;
        let error = gate.approve(Some(&live)).unwrap_err();
        assert!(error.contains("not available"), "{error}");
    }

    #[test]
    fn sdo_approvals_are_listed_with_the_workers_and_end_with_the_capture() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let listed = rig.approvals();
        let endpoint = TxEndpoint::Virtual(0);
        for permission in SDO_PERMISSIONS(endpoint) {
            assert!(
                listed.iter().any(|info| info.permission == permission
                    && info.armed
                    && info.origin == Origin::Gui),
                "{permission:?} is listed"
            );
        }
        let session = rig.live.session;
        rig.service.lock().stop_capture(session).unwrap();
        assert!(rig.approvals().is_empty(), "the session end revoked them");
        assert!(!gate.is_approved(true));
        assert!(gate.begin().is_err());
    }

    #[test]
    fn the_workers_stop_all_revokes_sdo_and_rejects_the_stale_response() {
        let mut rig = sdo_rig();
        {
            let mut service = rig.service.lock();
            rig.gate.arm(&mut service).unwrap();
        }
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let ticket = gate.begin().unwrap();
        // The worker's Stop all through its own GUI client.
        {
            let mut service = rig.service.lock();
            rig.gate.stop_all(&mut service);
        }
        assert!(rig.approvals().is_empty());
        assert_eq!(
            gate.complete(ticket, vec![9]).unwrap_err(),
            ErrorKind::StaleHandle,
            "the revocation cancelled the operation"
        );
        assert!(gate.complete(ticket, vec![9]).is_err(), "not twice either");
        assert!(!gate.is_approved(true) && !gate.is_approved(false));
        assert!(gate.begin().is_err());
    }

    #[test]
    fn measurement_stop_all_cancels_sdo_without_revoking_readiness() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let ticket = gate.begin().unwrap();
        {
            let mut service = rig.service.lock();
            service.stop_measurement_tx_jobs(rig.live.session);
            assert!(rig.gate.check_start(&service, &[0]).is_ok());
        }
        assert!(!gate.is_approved(true));
        assert!(gate.complete(ticket, vec![9]).is_err());
        assert!(gate.begin().is_err());
    }

    #[test]
    fn the_workers_disarm_revokes_sdo_approvals() {
        let mut rig = sdo_rig();
        {
            let mut service = rig.service.lock();
            rig.gate.arm(&mut service).unwrap();
        }
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let ticket = gate.begin().unwrap();
        // The Send panel's gate (another client of the same service) disarms.
        {
            let mut service = rig.service.lock();
            rig.gate.disarm(&mut service);
        }
        assert!(rig.service.lock().active_approvals().is_empty());
        assert!(gate.complete(ticket, vec![1]).is_err());
        assert!(!gate.is_approved(true));
    }

    #[test]
    fn a_stale_sdo_response_after_an_owner_revocation_is_rejected() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let ticket = gate.begin().unwrap();
        let client = gate.inner.as_ref().unwrap().client;
        // The owner (for example the Access & Audit panel) revokes it.
        rig.service.lock().revoke(
            client,
            Scope::Session(rig.live.session),
            Permission::DiagnosticRequest(TxEndpoint::Virtual(0)),
        );
        assert_eq!(
            gate.complete(ticket, vec![9]).unwrap_err(),
            ErrorKind::StaleHandle
        );
        assert!(!gate.is_approved(true));
        assert!(gate.begin().is_err());
    }

    #[test]
    fn revoking_sdo_keeps_an_arm_that_the_send_panel_holds() {
        let mut rig = sdo_rig();
        {
            let mut service = rig.service.lock();
            rig.gate.arm(&mut service).unwrap();
        }
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        gate.revoke();
        let listed = rig.approvals();
        assert!(!listed.is_empty() && listed.iter().all(|info| info.armed));
        let mut service = rig.service.lock();
        assert!(rig.gate.check_start(&service, &[0]).is_ok());
        rig.gate.disarm(&mut service);
    }

    #[test]
    fn sdo_approval_cannot_restore_revoked_measurement_readiness() {
        let mut rig = sdo_rig();
        rig.gate.disarm(&mut rig.service.lock());
        let mut gate = SdoGate::new();
        assert!(gate.approve(Some(&rig.live)).is_err());
        let service = rig.service.lock();
        assert!(service.armed_endpoints(rig.live.session).is_empty());
        assert!(service.active_approvals().is_empty());
    }

    #[test]
    fn a_new_capture_session_replaces_the_stale_sdo_approval() {
        let first = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&first.live)).unwrap();
        let old = gate.begin().unwrap();
        let second = sdo_rig();
        gate.approve(Some(&second.live)).unwrap();
        assert!(first.only_measurement_approvals());
        let fresh = gate.begin().unwrap();
        assert!(gate.complete(old, vec![1]).is_err(), "stale generation");
        gate.complete(fresh, vec![2]).unwrap();
    }

    #[test]
    fn a_busy_service_is_an_explicit_failure_not_an_approval() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let guard = rig.service.lock();
        // The worker keeps the service: the call gives up after a bounded
        // wait without approving, and the display keeps the last answer.
        assert_eq!(gate.begin().unwrap_err(), ErrorKind::Unavailable);
        assert!(gate.is_approved(true));
        drop(guard);
        assert!(gate.begin().is_ok());
    }

    #[test]
    fn a_click_waits_for_a_short_worker_pass() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let (locked, ready) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let service = &rig.service;
            scope.spawn(move || {
                let guard = service.lock();
                locked.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(3));
                drop(guard);
            });
            ready.recv().unwrap();
            let ticket = gate.begin().unwrap();
            gate.complete(ticket, vec![1]).unwrap();
        });
        assert!(gate.verify_transmit());
    }

    #[test]
    fn revoked_virtual_sdo_can_be_explicitly_authorized_again() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let old = gate.begin().unwrap();
        let client = gate.inner.as_ref().unwrap().client;
        rig.service.lock().revoke(
            client,
            Scope::Session(rig.live.session),
            Permission::DiagnosticRequest(TxEndpoint::Virtual(0)),
        );
        assert!(!gate.is_approved(true));
        gate.approve(Some(&rig.live)).unwrap();
        assert_ne!(client, gate.inner.as_ref().unwrap().client);
        assert!(gate.is_approved(true));
        let fresh = gate.begin().unwrap();
        assert!(gate.complete(old, vec![1]).is_err());
        gate.complete(fresh, vec![2]).unwrap();
    }

    #[test]
    fn virtual_sdo_revoke_during_worker_lock_is_not_lost() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        let guard = rig.service.lock();
        assert!(!gate.verify_transmit());
        gate.revoke();
        assert!(!gate.is_approved(true));
        drop(guard);
        assert!(rig.only_measurement_approvals());
        assert!(!rig
            .service
            .lock()
            .armed_endpoints(rig.live.session)
            .is_empty());
        assert!(gate.begin().is_err());
        gate.approve(Some(&rig.live)).unwrap();
        assert!(gate.begin().is_ok());
    }

    #[test]
    fn many_sdo_requests_stay_within_the_operation_limits() {
        let rig = sdo_rig();
        let mut gate = SdoGate::new();
        gate.approve(Some(&rig.live)).unwrap();
        for _ in 0..40 {
            let ticket = gate.begin().unwrap();
            gate.complete(ticket, vec![0]).unwrap();
        }
        // A failed request frees its slot as well.
        let ticket = gate.begin().unwrap();
        gate.fail(ticket, ErrorKind::ProviderFailure);
        gate.begin().unwrap();
    }

    fn physical_sdo_request(write: bool) -> SdoRequest {
        use canexus_plugin_canopen::canopen::{
            dictionary::Address,
            eds::{Description, Format, Limits},
            sdo::client::Endpoint,
            tools::{
                live_read::{physical::Plan, ReadPlan},
                live_write::WritePlan,
            },
            NodeId,
        };
        let endpoint = Endpoint {
            source: SOURCE,
            channel: ChannelId::new(0),
            node: NodeId::new(3).unwrap(),
            generation: 0,
        };
        let address = Address::new(0x2000, 0);
        let plan = if write {
            let description = Description::parse(
                include_bytes!("canopen_fixture.eds"),
                Format::Eds,
                Some(endpoint.node),
                Limits::default(),
            )
            .unwrap();
            Plan::Write(WritePlan::described(endpoint, &description, address, "42").unwrap())
        } else {
            Plan::Read(ReadPlan::raw(endpoint, address).unwrap())
        };
        SdoRequest {
            plan,
            heartbeat_timeout: Duration::from_secs(1),
            exclusive_bench: true,
            write_confirmed: write,
        }
    }

    #[test]
    fn xcp_diagnostic_grant_is_explicit_scoped_and_revocable() {
        use crate::send_engine::{
            canopen::Context,
            xcp::{Phase, Probe},
        };
        use canexus_hardware::{
            worker::{Health, Phase as WorkerPhase},
            BusHealth, BusState, ChannelCaps,
        };
        for cancel in [false, true] {
            let mut rig = physical_rig(&[OpenMode::Transmit]);
            rig.engine = TxEngine::with_target(&physical_request(&[OpenMode::Transmit]).target());
            let probe = Probe {
                generation: 1,
                source: SOURCE,
                channel: ChannelId::new(0),
                mode: crate::send_engine::xcp::Mode::Check,
                identity: None,
                master: CanId::standard(0x600).unwrap(),
                slave: CanId::standard(0x601).unwrap(),
                exclusive_confirmed: true,
                allocation_confirmed: false,
            };
            assert!(rig.gate.begin_probe(&mut rig.service, probe).is_err());
            rig.arm().unwrap();
            assert!(rig
                .gate
                .begin_probe(
                    &mut rig.service,
                    Probe {
                        exclusive_confirmed: false,
                        ..probe
                    }
                )
                .is_err());
            let client = rig.gate.client().unwrap();
            let permission = Permission::DiagnosticRequest(rig.gate.endpoints[0]);
            assert!(rig
                .service
                .verify_approval(client, rig.session, permission)
                .is_err());
            rig.gate.begin_probe(&mut rig.service, probe).unwrap();
            // An SDO read may run next to it; its end keeps the shared grant.
            rig.gate
                .begin_canopen(&mut rig.service, physical_sdo_request(false))
                .unwrap();
            rig.gate.finish_canopen(&mut rig.service, &mut rig.engine);
            assert!(rig.gate.canopen.is_none());
            assert!(rig
                .service
                .verify_approval(client, rig.session, permission)
                .is_ok());
            let mut context = Context {
                source: SOURCE,
                channel: probe.channel,
                generation: 1,
                capture_loss: 0,
                virtual_bus: false,
                relay: false,
                health: Health {
                    phase: WorkerPhase::Running,
                    tx_armed: true,
                    caps: Some(ChannelCaps {
                        transmit: true,
                        shared_without_init: false,
                    }),
                    bus: BusHealth {
                        state: BusState::ErrorActive,
                        chip_state_reports: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            };
            rig.engine.update_canopen_context(context);
            rig.engine.begin_probe(probe, Duration::ZERO);
            assert!(rig.engine.step(Duration::from_millis(250), 1).is_empty());
            context.health.rx_drain.empty_polls += 1;
            rig.engine.update_canopen_context(context);
            let emissions = rig.engine.step(Duration::from_millis(251), 1);
            assert_eq!(emissions.len(), 1);
            if cancel {
                let id = rig.gate.xcp.unwrap().1;
                rig.service.cancel_operation(client, id).unwrap();
                assert!(rig
                    .service
                    .verify_approval(client, rig.session, permission)
                    .is_ok());
            } else {
                rig.service
                    .revoke(client, Scope::Session(rig.session), permission);
            }
            rig.gate.reconcile_probe(
                &mut rig.service,
                &mut rig.engine,
                Duration::from_millis(252),
            );
            assert!(!rig.engine.is_armed());
            assert!(!rig.ports[0].armed.load(Ordering::SeqCst));
            assert!(!rig.engine.may_dispatch(emissions[0].request));
            assert!(matches!(rig.engine.probe_status().phase, Phase::Failed(_)));
            assert!(rig.gate.xcp.is_none());
        }
    }

    #[test]
    fn physical_nmt_grant_is_ephemeral_and_revocation_withdraws_work() {
        use crate::send_engine::nmt::{Phase, Request};
        use canexus_plugin_canopen::canopen::{NmtCommand, NmtTarget};
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        // The shared service fixture uses a virtual engine for generic
        // gate tests. NMT must exercise the actual physical scheduler.
        let target = physical_request(&[OpenMode::Transmit]).target();
        rig.engine = TxEngine::with_target(&target);
        let request = Request {
            serial: 1,
            channel: ChannelId::new(0),
            target: NmtTarget::All,
            command: NmtCommand::EnterPreOperational,
            broadcast_confirmed: true,
            heartbeat_timeout: Duration::from_secs(1),
        };
        assert!(rig.gate.begin_nmt(&mut rig.service, request).is_err());
        rig.arm().unwrap();
        let client = rig.gate.client().unwrap();
        let permission = Permission::DiagnosticRequest(rig.gate.endpoints[0]);
        let scope = Scope::Session(rig.session);
        let mut unconfirmed = request;
        unconfirmed.broadcast_confirmed = false;
        assert!(rig.gate.begin_nmt(&mut rig.service, unconfirmed).is_err());
        assert!(rig
            .service
            .verify_approval(client, rig.session, permission)
            .is_err());
        rig.gate.begin_nmt(&mut rig.service, request).unwrap();
        rig.engine.begin_nmt(request, SOURCE, Duration::ZERO);
        assert!(
            rig.engine.nmt_status().busy(),
            "{:?}",
            rig.engine.nmt_status()
        );
        assert!(rig.gate.begin_nmt(&mut rig.service, request).is_err());
        let frames = rig.engine.step(Duration::ZERO, 1);
        assert_eq!(frames.len(), 1);
        rig.service.revoke(client, scope, permission);
        rig.gate.reconcile_nmt(&mut rig.service, &mut rig.engine);
        assert!(!rig.engine.may_dispatch(frames[0].request));
        assert!(matches!(rig.engine.nmt_status().phase, Phase::Failed(_)));
        assert!(rig.gate.nmt.is_none());
        assert!(rig
            .service
            .verify_approval(client, rig.session, permission)
            .is_err());

        // A new explicit action may proceed only with a fresh grant.
        rig.gate.begin_nmt(&mut rig.service, request).unwrap();
        rig.engine
            .begin_nmt(request, SOURCE, Duration::from_millis(1));
        let frames = rig.engine.step(Duration::from_millis(1), 1);
        assert_eq!(frames.len(), 1);
        rig.engine
            .confirm_host(frames[0].request, Duration::from_millis(2));
        rig.gate.finish_nmt(&mut rig.service, &mut rig.engine);
        assert_eq!(rig.engine.nmt_status().phase, Phase::DriverAccepted);
        assert!(rig.gate.nmt.is_none());
        assert!(rig
            .service
            .verify_approval(client, rig.session, permission)
            .is_err());
    }

    #[test]
    fn a_j1939_request_holds_its_grant_and_revocation_withdraws_it() {
        use crate::send_engine::j1939::{Outcome, Request};
        use canexus_core::protocol_plugin::j1939::{exchange::Failure, request, Pgn};
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.engine = TxEngine::with_target(&physical_request(&[OpenMode::Transmit]).target());
        let request = Request {
            ticket: 1,
            channel: ChannelId::new(0),
            request: request::Request {
                pgn: Pgn::new(0xfeec).unwrap(),
                source: 0xf9,
                destination: 0,
                priority: 6,
            },
            clear: None,
        };
        assert!(rig.gate.begin_j1939(&mut rig.service, 0).is_err());
        rig.arm().unwrap();
        assert!(rig.gate.begin_j1939(&mut rig.service, 7).is_err());
        let client = rig.gate.client().unwrap();
        let permission = Permission::DiagnosticRequest(rig.gate.endpoints[0]);
        let granted = |rig: &Rig| {
            rig.service
                .verify_approval(client, rig.session, permission)
                .is_ok()
        };
        rig.gate.begin_j1939(&mut rig.service, 0).unwrap();
        assert!(rig.gate.begin_j1939(&mut rig.service, 0).is_err());
        rig.engine.begin_j1939(request, Duration::ZERO);
        rig.gate
            .reconcile_requests(&mut rig.service, &mut rig.engine);
        assert!(rig.gate.j1939.is_some() && granted(&rig));

        // Revocation withdraws the frame that was not handed over yet.
        let frames = rig.engine.step(Duration::ZERO, 1);
        assert_eq!(frames.len(), 1);
        rig.service
            .revoke(client, Scope::Session(rig.session), permission);
        rig.gate
            .reconcile_requests(&mut rig.service, &mut rig.engine);
        assert!(!rig.engine.may_dispatch(frames[0].request));
        assert!(matches!(
            rig.engine.j1939_status().result(1),
            Some(Outcome::Done(report)) if matches!(report.result, Err(Failure::Cancelled(_)))
        ));
        assert!(rig.gate.j1939.is_none() && !granted(&rig));
    }

    #[test]
    fn uds_grants_end_with_the_request_and_revocation_withdraws_work() {
        use crate::send_engine::uds::{Phase, Request};
        use canexus_core::uds::{self, Authorization};
        use canexus_plugin_uds::{session::Format, Route};
        let mut rig = physical_rig(&[OpenMode::Transmit]);
        rig.engine = TxEngine::with_target(&physical_request(&[OpenMode::Transmit]).target());
        let route = Route::conventional(ChannelId::new(0), 0).unwrap();
        let request = |ticket| Request {
            ticket,
            route,
            format: Format::Classic,
            request: uds::Request::ReadDataByIdentifier { dids: vec![0xf190] },
            authorization: Authorization::read_only(),
            timeout: Duration::from_millis(100),
        };
        assert!(rig.gate.begin_uds(&mut rig.service, 0).is_err());
        rig.arm().unwrap();
        assert!(rig.gate.begin_uds(&mut rig.service, 7).is_err());
        let client = rig.gate.client().unwrap();
        let permission = Permission::DiagnosticRequest(rig.gate.endpoints[0]);
        let granted = |rig: &Rig| {
            rig.service
                .verify_approval(client, rig.session, permission)
                .is_ok()
        };
        assert!(!granted(&rig));

        // The request ends, the kept session still needs the shared grant.
        rig.gate.begin_uds_session(&mut rig.service, 0).unwrap();
        rig.engine
            .keep_uds_session(route, Format::Classic, Duration::ZERO);
        rig.gate.begin_uds(&mut rig.service, 0).unwrap();
        assert!(rig.gate.begin_uds(&mut rig.service, 0).is_err());
        rig.engine.begin_uds(request(1), Duration::ZERO);
        rig.gate.reconcile_uds(&mut rig.service, &mut rig.engine);
        assert!(rig.gate.uds.is_some() && granted(&rig));
        rig.engine
            .apply(TxCommand::UdsKeepAlive(None), Duration::ZERO);
        rig.gate.reconcile_uds(&mut rig.service, &mut rig.engine);
        assert!(rig.gate.uds_session.is_none() && granted(&rig));

        // Revocation withdraws the frame that was not handed over yet.
        let frames = rig.engine.step(Duration::ZERO, 1);
        assert_eq!(frames.len(), 1);
        rig.service
            .revoke(client, Scope::Session(rig.session), permission);
        rig.gate.reconcile_uds(&mut rig.service, &mut rig.engine);
        assert!(!rig.engine.may_dispatch(frames[0].request));
        assert!(matches!(&rig.engine.uds_status().phase, Phase::Done(r) if r[0].result.is_err()));
        assert!(rig.gate.uds.is_none() && !granted(&rig));

        // Revocation ends a kept session as well, with a visible reason.
        rig.gate.begin_uds_session(&mut rig.service, 0).unwrap();
        rig.engine
            .keep_uds_session(route, Format::Classic, Duration::ZERO);
        rig.service
            .revoke(client, Scope::Session(rig.session), permission);
        rig.gate.reconcile_uds(&mut rig.service, &mut rig.engine);
        assert_eq!(rig.engine.uds_status().keep_alive, None);
        assert!(rig.engine.uds_status().keep_alive_ended.is_some());
        assert!(rig.gate.uds_session.is_none() && !granted(&rig));
    }

    #[test]
    fn physical_sdo_permissions_are_separate_and_revocation_disarms() {
        for write in [false, true] {
            let mut rig = physical_rig(&[OpenMode::Transmit]);
            rig.arm().unwrap();
            let client = rig.gate.client().unwrap();
            let endpoint = rig.gate.endpoints[0];
            let diagnostic = Permission::DiagnosticRequest(endpoint);
            let calibration = Permission::CalibrationWrite(endpoint);
            assert!(rig
                .service
                .verify_approval(client, rig.session, diagnostic)
                .is_err());
            assert!(rig
                .service
                .verify_approval(client, rig.session, calibration)
                .is_err());
            let request = physical_sdo_request(write);
            if write {
                let mut unconfirmed = request;
                unconfirmed.write_confirmed = false;
                assert!(rig
                    .gate
                    .begin_canopen(&mut rig.service, unconfirmed)
                    .is_err());
            }
            rig.gate.begin_canopen(&mut rig.service, request).unwrap();
            let granted = if write { calibration } else { diagnostic };
            let denied = if write { diagnostic } else { calibration };
            assert!(rig
                .service
                .verify_approval(client, rig.session, granted)
                .is_ok());
            assert!(rig
                .service
                .verify_approval(client, rig.session, denied)
                .is_err());
            rig.service
                .revoke(client, Scope::Session(rig.session), granted);
            rig.gate
                .reconcile_canopen(&mut rig.service, &mut rig.engine, Duration::ZERO);
            assert!(!rig.engine.is_armed());
            assert!(!rig.ports[0].armed.load(Ordering::SeqCst));
            assert!(rig.gate.canopen.is_none());
            assert!(rig.service.active_approvals().is_empty());
        }
    }
}
