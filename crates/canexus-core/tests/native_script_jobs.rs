//! Native script ownership on the existing virtual measurement scheduler.

use std::time::{Duration, Instant};

use canexus_core::{
    app_service::{
        AppService, ClientHandle, Command, HostError, OperationId, OperationState, Origin,
        Permission, ProjectHandle, Reply, Scope, SessionHandle, TxArmRequest, TxAuthority,
        TxEndpoint, SERVICE_VERSION,
    },
    can::{CanFrame, CanFrameFlags, CanId},
    event::ChannelId,
    ingest::{BatchBudget, IngestConfig},
    script_engine::native_jobs::{NativeTxBinding, NativeTxDefinition, NativeTxJobs},
    session::{provider::CaptureProviders, provider::ProviderId, FlushClock, SessionConfig},
    time::TimestampOrigin,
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
            .connect(project, Origin::Gui, Instant::now() + Duration::from_secs(60))
            .unwrap();
        let provider = ProviderId::VirtualCan;
        service
            .grant(owner, Scope::Project(project), Permission::StartCapture(provider))
            .unwrap();
        let Reply::Started(session) = service
            .dispatch(owner, SERVICE_VERSION, Command::StartCapture { project, provider })
            .unwrap()
        else {
            panic!("expected virtual measurement");
        };
        // This fixture supplies the current service's internal readiness gate.
        // No script is granted ArmTransmit or capture-control permission.
        service
            .grant(owner, Scope::Session(session), Permission::ArmTransmit(ENDPOINT))
            .unwrap();
        service
            .dispatch(owner, SERVICE_VERSION, Command::ArmTransmit {
                session,
                endpoint: ENDPOINT,
            })
            .unwrap();
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler.register_channel(CHANNEL, TargetKind::Virtual).unwrap();
        Self {
            service,
            project,
            session,
            scheduler,
            jobs: NativeTxJobs::new(session),
        }
    }

    fn worker(&mut self, grant: bool) -> ClientHandle {
        let client = self.service
            .connect(self.project, Origin::Script, Instant::now() + Duration::from_secs(60))
            .unwrap();
        if grant {
            self.service
                .grant(client, Scope::Session(self.session), Permission::Transmit(ENDPOINT))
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
        self.jobs.reconcile(&mut self.service, &mut self.scheduler, now);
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
    assert!(rig.jobs
        .start(&mut rig.service, &mut rig.scheduler, worker, prepared, ms(0))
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
    assert!(!rig.jobs.cancel(&mut rig.service, &mut rig.scheduler, live, dead_id));
    let pending = rig.scheduler.poll(ms(10)).unwrap();
    assert_eq!(pending.len(), 2);
    // Models the service disconnect after the worker supervisor detects exit.
    rig.service.disconnect(dead);
    rig.jobs.reconcile(&mut rig.service, &mut rig.scheduler, ms(10));
    assert!(!rig.scheduler.is_request_pending(pending[0].request));
    assert!(rig.jobs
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
    let id = rig.start(worker, definition(TxJobSpec::OneShot {
        channel: CHANNEL,
        frame: frame(),
    }, Some(ms(5))), ms(0));
    let pending = rig.scheduler.poll(ms(0)).unwrap();
    assert_eq!(rig.jobs.next_deadline(), Some(ms(5)));
    assert!(rig.jobs
        .validate_dispatch(&rig.service, &rig.scheduler, &pending[0], ms(5))
        .is_err());
    rig.jobs.reconcile(&mut rig.service, &mut rig.scheduler, ms(5));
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
    rig.service.revoke(worker, Scope::Session(rig.session), Permission::Transmit(ENDPOINT));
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
    assert!(rig.jobs
        .start(&mut rig.service, &mut rig.scheduler, worker, cyclic(None), ms(10))
        .is_err());
}

#[test]
fn native_sequence_wait_and_adapter_timeout_are_not_success() {
    let mut rig = Rig::new();
    let worker = rig.worker(true);
    let id = rig.start(worker, definition(TxJobSpec::Sequence {
        steps: vec![TxStep::Wait(ms(10)), TxStep::SendFrame {
            channel: CHANNEL,
            frame: frame(),
        }],
    }, None), ms(0));
    assert!(rig.scheduler.poll(ms(0)).unwrap().is_empty());
    let pending = rig.scheduler.poll(ms(10)).unwrap();
    assert_eq!(pending.len(), 1);
    rig.scheduler.expire_pending(Duration::from_secs(6)).unwrap();
    // A final scheduler step may still be needed to complete the sequence.
    assert_eq!(rig.tick(Duration::from_secs(6)), 0);
    let result = rig.result(worker, id);
    assert_eq!(result["outcome"], "failed");
    assert_eq!(result["evidence"]["adapter_timeouts"], 1);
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
    println!("{count} native periods in {elapsed:?}; {:.0} periods/s",
        f64::from(count) / elapsed.as_secs_f64());
}
