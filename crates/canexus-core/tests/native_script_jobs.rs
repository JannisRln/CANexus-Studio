//! Native script ownership on the existing virtual measurement scheduler.

use std::time::{Duration, Instant};

use canexus_core::{
    app_service::{
        AppService, ClientHandle, Command, HostError, OperationId, OperationState, Origin,
        Permission, ProjectHandle, Reply, Scope, SessionHandle, TxArmRequest, TxAuthority,
        TxEndpoint, SERVICE_VERSION,
    },
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{
        import::{import_dbc, DbcMessage},
        DbcCatalog, DbcChannel, DbcSourceId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, IngestConfig},
    script_engine::native_jobs::{
        LogicalTxRoute, NativeTxBinding, NativeTxDefinition, NativeTxJobs, PreparedTxAction,
        PreparedTxBatch, PreparedTxDeclaration, PreparedTxStep,
    },
    session::{
        provider::{CaptureProviders, ProviderId},
        FlushClock, SessionConfig,
    },
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{TargetKind, TxConfig, TxJobSpec, TxScheduler, TxStep},
    SourceId,
};

const CHANNEL: ChannelId = ChannelId::new(1);
const ENDPOINT: TxEndpoint = TxEndpoint::Virtual(1);

struct Authority;

impl TxAuthority for Authority {
    fn arm(&mut self, _: TxArmRequest) -> Result<(), HostError> {
        Ok(())
    }

    fn disarm(&mut self, _: SessionHandle, _: TxEndpoint) {}

    fn stop_all(&mut self, _: ProjectHandle) {}
}

fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn frame() -> CanFrame {
    CanFrame::new(
        CanId::standard(0x123).unwrap(),
        CanFrameFlags::CLASSIC,
        1,
        &[0x42],
    )
    .unwrap()
}

fn definition(spec: TxJobSpec, deadline: Option<Duration>) -> NativeTxDefinition {
    NativeTxDefinition {
        binding: NativeTxBinding {
            channel: CHANNEL,
            endpoint: ENDPOINT,
        },
        spec,
        deadline,
    }
}

fn cyclic(repetitions: Option<u32>) -> NativeTxDefinition {
    definition(
        TxJobSpec::Cyclic {
            channel: CHANNEL,
            frame: frame(),
            initial_delay: ms(10),
            period: ms(10),
            repetitions,
        },
        None,
    )
}

struct Rig {
    service: AppService,
    project: ProjectHandle,
    session: SessionHandle,
    scheduler: TxScheduler,
    jobs: NativeTxJobs,
}

impl Rig {
    fn new() -> Self {
        Self::with_config(TxConfig::default())
    }

    fn with_config(config: TxConfig) -> Self {
        let mut service = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 2).unwrap(),
                flush_after: ms(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        );
        service.set_tx_authority(Box::new(Authority));
        let project = service.open_project(&[SourceId::new(1)]).unwrap();
        let owner = service
            .connect(
                project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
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
        // This fixture supplies the current service's internal readiness gate.
        // No script is granted ArmTransmit or capture-control permission.
        service
            .grant(
                owner,
                Scope::Session(session),
                Permission::ArmTransmit(ENDPOINT),
            )
            .unwrap();
        service
            .dispatch(
                owner,
                SERVICE_VERSION,
                Command::ArmTransmit {
                    session,
                    endpoint: ENDPOINT,
                },
            )
            .unwrap();
        let mut scheduler = TxScheduler::new(config).unwrap();
        scheduler
            .register_channel(CHANNEL, TargetKind::Virtual)
            .unwrap();
        Self {
            service,
            project,
            session,
            scheduler,
            jobs: NativeTxJobs::new(session),
        }
    }

    fn worker(&mut self, grant: bool) -> ClientHandle {
        self.worker_until(grant, Instant::now() + Duration::from_secs(60))
    }

    fn worker_until(&mut self, grant: bool, expires: Instant) -> ClientHandle {
        let client = self
            .service
            .connect(self.project, Origin::Script, expires)
            .unwrap();
        if grant {
            self.service
                .grant(
                    client,
                    Scope::Session(self.session),
                    Permission::Transmit(ENDPOINT),
                )
                .unwrap();
        }
        client
    }

    fn start(
        &mut self,
        client: ClientHandle,
        spec: NativeTxDefinition,
        now: Duration,
    ) -> OperationId {
        self.jobs
            .start(&mut self.service, &mut self.scheduler, client, spec, now)
            .unwrap()
    }

    fn tick(&mut self, now: Duration) -> usize {
        self.jobs
            .reconcile(&mut self.service, &mut self.scheduler, now);
        let requests = self.scheduler.poll(now).unwrap();
        for request in &requests {
            self.jobs
                .validate_dispatch(&self.service, &self.scheduler, request, now)
                .unwrap();
            self.scheduler
                .confirm(request.request, now, TimestampOrigin::Synthetic)
                .unwrap();
        }
        self.deliver();
        requests.len()
    }

    fn deliver(&mut self) {
        for event in self.scheduler.drain_events(usize::MAX) {
            self.jobs.observe(&event);
        }
        self.jobs.finish(&mut self.service, &self.scheduler);
    }

    fn result(&self, client: ClientHandle, id: OperationId) -> serde_json::Value {
        let status = self.service.operation_status(client, id).unwrap();
        assert_eq!(status.state, OperationState::Done);
        serde_json::from_slice(&status.result.unwrap().bytes).unwrap()
    }
}

#[test]
fn no_grant_or_implicit_start() {
    let mut rig = Rig::new();
    let worker = rig.worker(false);
    let prepared = cyclic(Some(3));
    assert_eq!(rig.tick(ms(0)), 0);
    assert!(rig
        .jobs
        .start(
            &mut rig.service,
            &mut rig.scheduler,
            worker,
            prepared,
            ms(0)
        )
        .is_err());
    assert_eq!(rig.tick(ms(100)), 0);
}

#[test]
fn cyclic_progress_without_worker_calls_and_confirmation_evidence() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let id = rig.start(worker, cyclic(Some(3)), ms(0));
    // No Python callback, IPC or worker interaction during these periods.
    assert_eq!(rig.tick(ms(9)), 0);
    for now in [10, 20, 30] {
        assert_eq!(rig.tick(ms(now)), 1);
    }
    let result = rig.result(worker, id);
    assert_eq!(result["outcome"], "completed");
    assert_eq!(result["evidence"]["requested"], 3);
    assert_eq!(result["evidence"]["confirmed"], 3);
    assert_eq!(result["evidence"]["hardware_confirmed"], 0);
}

#[test]
fn worker_disconnect_withdraws_pending_and_preserves_another_job() {
    let mut rig = Rig::new();
    let dead = rig.worker(true);
    let live = rig.worker(true);
    let dead_id = rig.start(dead, cyclic(None), ms(0));
    let live_id = rig.start(live, cyclic(Some(2)), ms(0));
    assert!(!rig
        .jobs
        .cancel(&mut rig.service, &mut rig.scheduler, live, dead_id));
    let pending = rig.scheduler.poll(ms(10)).unwrap();
    assert_eq!(pending.len(), 2);
    // Models the service disconnect after the worker supervisor detects exit.
    rig.service.disconnect(dead);
    rig.jobs
        .reconcile(&mut rig.service, &mut rig.scheduler, ms(10));
    assert!(!rig.scheduler.is_request_pending(pending[0].request));
    assert!(rig
        .jobs
        .validate_dispatch(&rig.service, &rig.scheduler, &pending[0], ms(10))
        .is_err());
    assert!(rig.scheduler.is_request_pending(pending[1].request));
    rig.scheduler
        .confirm(pending[1].request, ms(10), TimestampOrigin::Synthetic)
        .unwrap();
    rig.deliver();
    assert_eq!(rig.tick(ms(20)), 1);
    assert_eq!(rig.result(live, live_id)["outcome"], "completed");
}

#[test]
fn deadline_withdraws_pending_one_shot_before_dispatch() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let id = rig.start(
        worker,
        definition(
            TxJobSpec::OneShot {
                channel: CHANNEL,
                frame: frame(),
            },
            Some(ms(5)),
        ),
        ms(0),
    );
    let pending = rig.scheduler.poll(ms(0)).unwrap();
    assert_eq!(rig.jobs.next_deadline(), Some(ms(5)));
    assert!(rig
        .jobs
        .validate_dispatch(&rig.service, &rig.scheduler, &pending[0], ms(5))
        .is_err());
    rig.jobs
        .reconcile(&mut rig.service, &mut rig.scheduler, ms(5));
    assert!(!rig.scheduler.is_request_pending(pending[0].request));
    rig.deliver();
    assert_eq!(rig.result(worker, id)["outcome"], "deadline_expired");
}

#[test]
fn stop_all_and_revocation_prevent_stale_work() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let id = rig.start(worker, cyclic(None), ms(0));
    rig.scheduler.stop_all();
    rig.service.stop_measurement_tx_jobs(rig.session);
    assert_eq!(rig.tick(ms(10)), 0);
    assert_eq!(
        rig.service.operation_status(worker, id).unwrap().state,
        OperationState::Cancelled
    );
    let id = rig.start(worker, cyclic(None), ms(10));
    rig.service.revoke(
        worker,
        Scope::Session(rig.session),
        Permission::Transmit(ENDPOINT),
    );
    assert_eq!(rig.tick(ms(20)), 0);
    assert_eq!(
        rig.service.operation_status(worker, id).unwrap().state,
        OperationState::Cancelled
    );
}

#[test]
fn stopped_measurement_refuses_stale_generation() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    rig.start(worker, cyclic(None), ms(0));
    rig.service.stop_capture(rig.session).unwrap();
    assert_eq!(rig.tick(ms(10)), 0);
    assert!(rig
        .jobs
        .start(
            &mut rig.service,
            &mut rig.scheduler,
            worker,
            cyclic(None),
            ms(10)
        )
        .is_err());
}

#[test]
fn native_sequence_wait_and_adapter_timeout_are_not_success() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let id = rig.start(
        worker,
        definition(
            TxJobSpec::Sequence {
                steps: vec![
                    TxStep::Wait(ms(10)),
                    TxStep::SendFrame {
                        channel: CHANNEL,
                        frame: frame(),
                    },
                ],
            },
            None,
        ),
        ms(0),
    );
    assert!(rig.scheduler.poll(ms(0)).unwrap().is_empty());
    let pending = rig.scheduler.poll(ms(10)).unwrap();
    assert_eq!(pending.len(), 1);
    rig.scheduler
        .expire_pending(Duration::from_secs(6))
        .unwrap();
    // A final scheduler step may still be needed to complete the sequence.
    assert_eq!(rig.tick(Duration::from_secs(6)), 0);
    let result = rig.result(worker, id);
    assert_eq!(result["outcome"], "failed");
    assert_eq!(result["evidence"]["adapter_timeouts"], 1);
}

fn declaration(id: u32, name: &str, action: PreparedTxAction) -> PreparedTxDeclaration {
    PreparedTxDeclaration {
        id,
        logical_channel: name.into(),
        action,
        deadline_after: Some(ms(500)),
    }
}

fn route(name: &str, channel: ChannelId) -> LogicalTxRoute {
    LogicalTxRoute {
        name: name.into(),
        binding: NativeTxBinding {
            channel,
            endpoint: TxEndpoint::Virtual(channel.get()),
        },
    }
}

#[test]
fn prepare_is_inert_and_activation_resolves_logical_routes() {
    let fd = CanFrame::new(
        CanId::extended(0x123456).unwrap(),
        CanFrameFlags::FD,
        15,
        &[0xA5; 64],
    )
    .unwrap();
    let batch = PreparedTxBatch::new(vec![declaration(
        7,
        "powertrain",
        PreparedTxAction::Sequence(vec![PreparedTxStep::Wait(ms(10)), PreparedTxStep::Send(fd)]),
    )])
    .unwrap();
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    assert_eq!(rig.tick(ms(100)), 0);
    let started = rig
        .jobs
        .activate_prepared(
            &mut rig.service,
            &mut rig.scheduler,
            worker,
            batch,
            &[route("powertrain", CHANNEL)],
            ms(100),
        )
        .unwrap();
    assert_eq!(started[0].0, 7);
    assert_eq!(rig.jobs.next_deadline(), Some(ms(600)));
    assert_eq!(rig.tick(ms(100)), 0);
    let pending = rig.scheduler.poll(ms(110)).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].frame, fd);
    rig.jobs
        .validate_dispatch(&rig.service, &rig.scheduler, &pending[0], ms(110))
        .unwrap();
    rig.scheduler
        .confirm(pending[0].request, ms(110), TimestampOrigin::Synthetic)
        .unwrap();
    assert_eq!(rig.tick(ms(110)), 0);
    assert_eq!(rig.result(worker, started[0].1)["outcome"], "completed");
}

#[test]
fn prepared_batch_rolls_back_if_later_endpoint_is_not_authorized() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let second = ChannelId::new(2);
    rig.scheduler
        .register_channel(second, TargetKind::Virtual)
        .unwrap();
    let batch = PreparedTxBatch::new(vec![
        declaration(1, "powertrain", PreparedTxAction::OneShot(frame())),
        declaration(2, "body", PreparedTxAction::OneShot(frame())),
    ])
    .unwrap();
    assert!(rig
        .jobs
        .activate_prepared(
            &mut rig.service,
            &mut rig.scheduler,
            worker,
            batch,
            &[route("powertrain", CHANNEL), route("body", second)],
            ms(0),
        )
        .is_err());
    assert_eq!(rig.tick(ms(0)), 0);
    assert!(rig.scheduler.active_jobs().is_empty());
}

#[test]
fn invalid_prepared_definitions_fail_before_any_binding() {
    assert!(PreparedTxBatch::new(vec![
        declaration(1, "", PreparedTxAction::OneShot(frame()),)
    ])
    .is_err());
    assert!(PreparedTxBatch::new(vec![
        declaration(1, "a", PreparedTxAction::OneShot(frame())),
        declaration(1, "b", PreparedTxAction::OneShot(frame())),
    ])
    .is_err());
    assert!(PreparedTxBatch::new(vec![declaration(
        1,
        "a",
        PreparedTxAction::Cyclic {
            frame: frame(),
            initial_delay: Duration::ZERO,
            period: Duration::ZERO,
            repetitions: None,
        },
    )])
    .is_err());
}

#[test]
fn project_close_and_worker_cancellation_withdraw_jobs() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let id = rig.start(worker, cyclic(None), ms(0));
    rig.jobs
        .cancel_worker(&mut rig.service, &mut rig.scheduler, worker);
    assert_eq!(
        rig.service.operation_status(worker, id).unwrap().state,
        OperationState::Cancelled
    );
    assert_eq!(rig.tick(ms(10)), 0);
    rig.start(worker, cyclic(None), ms(10));
    rig.service.close_project(rig.project);
    assert_eq!(rig.tick(ms(20)), 0);
}

#[test]
fn lease_expiry_withdraws_pending_without_worker_commands() {
    let mut rig = Rig::new();
    let expires = Instant::now() + Duration::from_secs(2);
    let worker = rig.worker_until(true, expires);
    rig.start(worker, cyclic(None), ms(0));
    let pending = rig.scheduler.poll(ms(10)).unwrap();
    assert_eq!(pending.len(), 1);
    std::thread::sleep(expires.saturating_duration_since(Instant::now()) + ms(1));
    rig.jobs
        .reconcile(&mut rig.service, &mut rig.scheduler, ms(10));
    assert!(!rig.scheduler.is_request_pending(pending[0].request));
    assert_eq!(rig.tick(ms(20)), 0);
}

#[test]
fn event_loss_does_not_report_false_tx_success() {
    let mut rig = Rig::with_config(TxConfig {
        max_events: 2,
        safety_reserve: 1,
        ..TxConfig::default()
    });
    let worker = rig.worker(true);
    let id = rig.start(worker, cyclic(Some(1)), ms(0));
    assert_eq!(rig.tick(ms(10)), 1);
    let result = rig.result(worker, id);
    assert_eq!(result["outcome"], "indeterminate");
    assert_eq!(result["event_loss"], true);
}

fn speed_message() -> DbcMessage {
    let text = "VERSION \"\"\nNS_ :\nBS_:\nBU_: ECU\n\nBO_ 291 Engine: 8 ECU\n SG_ Speed : 0|16@1+ (0.1,-40) [0|1000] \"km/h\" ECU\n";
    let source = import_dbc(DbcSourceId::new(1), true, text).unwrap().source;
    let channel = DbcChannel {
        source: SourceId::new(1),
        channel: CHANNEL,
    };
    let catalog = DbcCatalog::new(channel, vec![source]).unwrap();
    let observed = Observed {
        id: RawEventId {
            source: channel.source,
            sequence: 0,
        },
        channel: CHANNEL,
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(291).unwrap(),
            CanFrameFlags::CLASSIC,
            0,
            &[],
        )
        .unwrap(),
    };
    catalog
        .default_interpretation(&observed)
        .unwrap()
        .definition
        .clone()
}

#[test]
fn signal_update_is_owned_and_preserves_scheduler_phase() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let other = rig.worker(true);
    let id = rig.start(
        worker,
        definition(
            TxJobSpec::SignalDriven {
                channel: CHANNEL,
                id: CanId::standard(0x123).unwrap(),
                flags: CanFrameFlags::CLASSIC,
                message: speed_message(),
                values: vec![("Speed".into(), 60.0)],
                initial_delay: Duration::ZERO,
                period: ms(10),
                repetitions: Some(2),
            },
            None,
        ),
        ms(0),
    );
    let first = rig.scheduler.poll(ms(0)).unwrap();
    assert_eq!(&first[0].frame.data()[..2], &[0xe8, 0x03]);
    rig.scheduler
        .confirm(first[0].request, ms(0), TimestampOrigin::Synthetic)
        .unwrap();
    rig.deliver();
    assert!(rig
        .jobs
        .update_signal(
            &rig.service,
            &mut rig.scheduler,
            other,
            id,
            ("Speed", 0.0),
            ms(5)
        )
        .is_err());
    rig.jobs
        .update_signal(
            &rig.service,
            &mut rig.scheduler,
            worker,
            id,
            ("Speed", 100.0),
            ms(5),
        )
        .unwrap();
    assert!(rig.scheduler.poll(ms(9)).unwrap().is_empty());
    let last = rig.scheduler.poll(ms(10)).unwrap();
    assert_eq!(&last[0].frame.data()[..2], &[0x78, 0x05]);
    rig.scheduler
        .confirm(last[0].request, ms(10), TimestampOrigin::Hardware)
        .unwrap();
    rig.deliver();
    let result = rig.result(worker, id);
    assert_eq!(result["outcome"], "completed");
    // Synthetic fixture of the provenance path, not physical hardware proof.
    assert_eq!(result["evidence"]["hardware_confirmed"], 1);
}

#[test]
fn revocation_and_regrant_cannot_resurrect_a_pending_operation() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let old = rig.start(worker, cyclic(None), ms(0));
    let pending = rig.scheduler.poll(ms(10)).unwrap();
    let scope = Scope::Session(rig.session);
    let permission = Permission::Transmit(ENDPOINT);
    rig.service.revoke(worker, scope, permission);
    rig.service.grant(worker, scope, permission).unwrap();
    assert!(rig
        .jobs
        .validate_dispatch(&rig.service, &rig.scheduler, &pending[0], ms(10))
        .is_err());
    rig.jobs
        .reconcile(&mut rig.service, &mut rig.scheduler, ms(10));
    assert!(!rig.scheduler.is_request_pending(pending[0].request));
    assert_eq!(
        rig.service.operation_status(worker, old).unwrap().state,
        OperationState::Cancelled
    );
    let new = rig.start(worker, cyclic(Some(1)), ms(10));
    assert_ne!(old, new);
    assert_eq!(rig.tick(ms(20)), 1);
    assert_eq!(rig.result(worker, new)["outcome"], "completed");
}

#[test]
fn duplicate_fanout_is_indeterminate_not_success() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let id = rig.start(worker, cyclic(Some(1)), ms(0));
    let pending = rig.scheduler.poll(ms(10)).unwrap();
    rig.scheduler
        .confirm(pending[0].request, ms(10), TimestampOrigin::Synthetic)
        .unwrap();
    let events = rig.scheduler.drain_events(usize::MAX);
    for event in &events {
        rig.jobs.observe(event);
        rig.jobs.observe(event);
    }
    rig.jobs.finish(&mut rig.service, &rig.scheduler);
    let result = rig.result(worker, id);
    assert_eq!(result["outcome"], "indeterminate");
    assert_eq!(result["event_loss"], true);
}

#[test]
#[ignore = "release-mode microbenchmark; run explicitly"]
fn benchmark_native_periods_without_worker_ipc() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let count = 100_000;
    rig.start(worker, cyclic(Some(count)), ms(0));
    let began = Instant::now();
    for index in 1..=count {
        assert_eq!(rig.tick(ms(u64::from(index) * 10)), 1);
    }
    let elapsed = began.elapsed();
    println!(
        "{count} native periods in {elapsed:?}; {:.0} periods/s",
        f64::from(count) / elapsed.as_secs_f64()
    );
}
