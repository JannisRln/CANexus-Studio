//! REQ-XCP-UX-010/011/012: supervised XCP connect, health check, loss and
//! fresh-generation recovery through the real CAN host, TX scheduler and
//! virtual ECU. Scenario coverage is partial (virtual fixture only).

use std::time::Duration;

use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{TargetKind, TxAuthorization, TxConfig, TxScheduler},
    xcp::{
        calibration::{Config as CalibrationConfig, TxContext},
        can_host::{CanHost, Dispatch, Error as HostError, Failure, Receive, Report},
        can_lifecycle::Timeouts,
        can_transport::{CanEndpoint, Config, TxPadding},
        connection_policy::{
            Command, ConnectionSupervisor, Eligibility, PolicyConfig, State, Suppression,
        },
        dwarf::Limits,
        metadata::Definitions,
        supervised::{Step, SupervisedEndpoint},
        virtual_ecu::{Config as EcuConfig, MemoryRegion, ReadAccess, VirtualEcu},
        AddressGranularity, ByteOrder, Padding, State as SessionState,
    },
    SourceId,
};

const ENDPOINT: u64 = 7;
const STEP: Duration = Duration::from_millis(100);
const HOST_TIMEOUTS: Timeouts = Timeouts {
    queue: Duration::from_millis(100),
    response: Duration::from_millis(300),
};
const READY: Eligibility = Eligibility {
    measurement_running: true,
    tx_authorized: true,
    endpoint_owned: true,
    route_healthy: true,
    listen_only: false,
};
const CONTEXT: TxContext = TxContext {
    endpoint: ENDPOINT,
    revision: 1,
    armed: true,
};

fn elf() -> [u8; 64] {
    // Valid little-endian ELF64 executable header without sections; enough
    // for the CONNECT/GET_STATUS lifecycle, which needs no symbols.
    let mut elf = [0; 64];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    elf[16] = 2;
    elf[20] = 1;
    elf[52] = 64;
    elf
}

fn route() -> CanEndpoint {
    CanEndpoint::new(Config {
        source: SourceId::new(1),
        channel: ChannelId::new(3),
        request_id: CanId::standard(0x7e0).unwrap(),
        response_id: CanId::standard(0x7e8).unwrap(),
        format: CanFormat::Classic,
        bit_rate_switch: false,
        max_dlc: 8,
        padding: TxPadding::Minimal { byte: 0 },
    })
    .unwrap()
}

fn calibration() -> CalibrationConfig<'static> {
    CalibrationConfig {
        endpoint: ENDPOINT,
        maps: &[],
        identity_contract: None,
        max_cto: 8,
        max_dto: 8,
        padding: Padding::AllowTrailing,
        dwarf_limits: Limits::default(),
        ieee754_and_canonical_bool: false,
    }
}

fn virtual_ecu<'a>(regions: &'a [MemoryRegion<'a>]) -> VirtualEcu<'a> {
    VirtualEcu::new(
        EcuConfig {
            byte_order: ByteOrder::LittleEndian,
            granularity: AddressGranularity::Byte,
            max_cto: 8,
            max_dto: 8,
            calibration_locked: false,
        },
        regions,
    )
    .unwrap()
}

fn observed(packet: &[u8]) -> Observed<CanFrame> {
    let cfg = route().config();
    Observed {
        id: RawEventId {
            source: cfg.source,
            sequence: 0,
        },
        channel: cfg.channel,
        direction: EventDirection::Rx,
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        value: CanFrame::new(
            cfg.response_id,
            CanFrameFlags::CLASSIC,
            packet.len() as u8,
            packet,
        )
        .unwrap(),
    }
}

/// Deterministic host loop: supervisor step, scheduler dispatch, virtual ECU.
struct Bench<'a> {
    host: CanHost<'a>,
    scheduler: TxScheduler,
    auth: TxAuthorization,
    ecu: VirtualEcu<'a>,
    ecu_powered: bool,
    now: Duration,
    sent: Vec<u8>,
    artifact: &'a [u8],
    cal: CalibrationConfig<'static>,
}

impl<'a> Bench<'a> {
    fn new(artifact: &'a [u8], regions: &'a [MemoryRegion<'a>]) -> Self {
        Self::with(artifact, virtual_ecu(regions), calibration())
    }

    fn with(artifact: &'a [u8], ecu: VirtualEcu<'a>, cal: CalibrationConfig<'static>) -> Self {
        let mut host = CanHost::new();
        host.register(
            route(),
            artifact,
            Definitions::default(),
            cal,
            HOST_TIMEOUTS,
        )
        .unwrap();
        let channel = route().config().channel;
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(channel, TargetKind::Virtual)
            .unwrap();
        Self {
            host,
            scheduler,
            auth: TxAuthorization::new([channel]),
            ecu,
            ecu_powered: true,
            now: Duration::ZERO,
            sent: Vec::new(),
            artifact,
            cal,
        }
    }

    fn renewer(&self) -> impl FnOnce(&mut CanHost<'a>) -> Result<(), Failure> {
        let artifact = self.artifact;
        let now = self.now;
        let cal = self.cal;
        move |host: &mut CanHost<'a>| {
            host.renew(
                route(),
                artifact,
                Definitions::default(),
                cal,
                HOST_TIMEOUTS,
                now,
            )
        }
    }

    /// One supervisor step followed by delivery of any admitted request.
    fn step(&mut self, sup: &mut SupervisedEndpoint, gates: &Eligibility) -> Step {
        for failure in self.host.tick(&mut self.scheduler, self.now) {
            sup.on_failure(&failure, self.now).unwrap();
        }
        let renew = self.renewer();
        let step = sup
            .drive(
                &mut self.host,
                &mut self.scheduler,
                &self.auth,
                CONTEXT,
                gates,
                self.now,
                renew,
            )
            .unwrap();
        self.deliver(sup);
        step
    }

    fn deliver(&mut self, sup: &mut SupervisedEndpoint) {
        let requests = self.scheduler.poll(self.now).unwrap();
        for request in requests {
            let dispatch = self
                .host
                .dispatch(
                    &request,
                    |_| Some(CONTEXT),
                    &mut self.scheduler,
                    &self.auth,
                    self.now,
                )
                .unwrap();
            assert_eq!(dispatch, Dispatch::Xcp { endpoint: ENDPOINT });
            let data = request.frame.data().to_vec();
            self.sent.push(data[0]);
            let reply = if self.ecu_powered {
                self.ecu.process(&data)
            } else {
                None
            };
            let report = self
                .host
                .confirm(
                    request.request,
                    &mut self.scheduler,
                    self.now,
                    self.now,
                    TimestampOrigin::Synthetic,
                )
                .unwrap();
            assert!(matches!(report, Report::Confirmed { response: None, .. }));
            if let Some(reply) = reply {
                match self
                    .host
                    .receive(observed(reply.as_bytes()), &mut self.scheduler, self.now)
                {
                    Ok(Receive::Event(notice)) => {
                        assert!(sup.on_notice(&notice, self.now).unwrap());
                    }
                    Ok(other) => panic!("unexpected receive {other:?}"),
                    Err(failure) => {
                        sup.on_failure(&failure, self.now).unwrap();
                    }
                }
            }
        }
    }

    fn advance(&mut self) {
        self.now += STEP;
    }

    fn run(&mut self, sup: &mut SupervisedEndpoint, gates: &Eligibility, steps: usize) {
        for _ in 0..steps {
            self.step(sup, gates);
            self.advance();
        }
    }
}

fn supervised(auto_connect: bool) -> SupervisedEndpoint {
    SupervisedEndpoint::new(
        ENDPOINT,
        ConnectionSupervisor::new(PolicyConfig {
            auto_connect,
            ..PolicyConfig::default()
        })
        .unwrap(),
    )
}

fn region(memory: &[u8]) -> [MemoryRegion<'_>; 1] {
    [MemoryRegion {
        extension: 0,
        base: 0x1000,
        data: memory,
        access: ReadAccess::Allowed,
    }]
}

const CONNECT: u8 = 0xff;
const GET_STATUS: u8 = 0xfd;

#[test]
fn manual_default_sends_nothing_while_measurement_runs() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(false);
    sup.measurement_started(bench.now).unwrap();
    sup.passive_activity(bench.now).unwrap();
    bench.run(&mut sup, &READY, 100);
    assert!(bench.sent.is_empty(), "no unapproved TX: {:?}", bench.sent);
    assert_eq!(sup.status().state, State::Disconnected);
    assert!(sup.status().passive_hint);
}

#[test]
fn explicit_connect_then_bounded_health_checks() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(false);
    let renew = bench.renewer();
    let step = sup
        .connect(
            &mut bench.host,
            &mut bench.scheduler,
            &bench.auth,
            CONTEXT,
            &READY,
            bench.now,
            renew,
        )
        .unwrap();
    assert!(matches!(
        step,
        Step::Submitted {
            command: Command::Connect,
            ..
        }
    ));
    bench.deliver(&mut sup);
    assert_eq!(sup.status().state, State::Connected);
    assert!(matches!(
        bench.host.view(ENDPOINT).unwrap().state,
        SessionState::Connected(_)
    ));
    bench.advance();
    // Five seconds connected: at most one GET_STATUS per health interval.
    bench.run(&mut sup, &READY, 50);
    let status_count = bench.sent.iter().filter(|&&pid| pid == GET_STATUS).count();
    assert!((4..=5).contains(&status_count), "{:?}", bench.sent);
    assert_eq!(bench.sent.iter().filter(|&&pid| pid == CONNECT).count(), 1);
    assert_eq!(sup.status().state, State::Connected);
}

#[test]
fn unauthorized_or_listen_only_routes_never_transmit() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(true);
    sup.measurement_started(bench.now).unwrap();
    for gates in [
        Eligibility {
            tx_authorized: false,
            ..READY
        },
        Eligibility {
            listen_only: true,
            ..READY
        },
    ] {
        bench.run(&mut sup, &gates, 30);
    }
    assert!(bench.sent.is_empty());
    assert_eq!(sup.status().failed_attempts, 0);
}

#[test]
fn auto_connect_joins_after_ecu_boot_with_fresh_generations() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    bench.ecu_powered = false;
    let mut sup = supervised(true);
    sup.measurement_started(bench.now).unwrap();
    // ECU off for 8 s: bounded attempts with backoff, never connected.
    bench.run(&mut sup, &READY, 80);
    let attempts = bench.sent.iter().filter(|&&pid| pid == CONNECT).count();
    assert!(
        (2..=5).contains(&attempts),
        "bounded backoff, got {attempts} CONNECTs"
    );
    assert_eq!(sup.status().state, State::WaitingForEcu);
    let before = sup.status().generation.unwrap();
    // ECU boots; the next scheduled attempt renews the owner and connects.
    bench.ecu_powered = true;
    bench.run(&mut sup, &READY, 120);
    let status = sup.status();
    assert_eq!(status.state, State::Connected);
    assert!(status.generation.unwrap() > before);
    assert_eq!(status.failed_attempts, 0);
}

#[test]
fn ecu_reset_is_detected_and_recovered_in_a_new_generation() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(true);
    sup.measurement_started(bench.now).unwrap();
    bench.run(&mut sup, &READY, 5);
    assert_eq!(sup.status().state, State::Connected);
    let first = sup.status().generation.unwrap();
    // Reset: the ECU drops its session and ignores GET_STATUS.
    bench.ecu.reset();
    bench.sent.clear();
    bench.run(&mut sup, &READY, 60);
    let status = sup.status();
    assert_eq!(status.state, State::Connected);
    assert!(status.generation.unwrap() > first);
    assert!(bench.sent.contains(&GET_STATUS));
    assert!(bench.sent.contains(&CONNECT));
}

#[test]
fn stop_all_fences_host_and_suppresses_until_new_measurement() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(true);
    sup.measurement_started(bench.now).unwrap();
    bench.run(&mut sup, &READY, 5);
    assert_eq!(sup.status().state, State::Connected);
    sup.stop_all(&mut bench.host, &mut bench.scheduler, bench.now)
        .unwrap();
    assert_eq!(
        bench.host.view(ENDPOINT).unwrap().state,
        SessionState::RecoveryRequired
    );
    assert_eq!(sup.status().suppression, Some(Suppression::StopAll));
    bench.sent.clear();
    bench.run(&mut sup, &READY, 50);
    assert!(bench.sent.is_empty(), "{:?}", bench.sent);
    // A deliberate new measurement may connect again in a new generation.
    sup.measurement_started(bench.now).unwrap();
    bench.run(&mut sup, &READY, 20);
    assert_eq!(sup.status().state, State::Connected);
}

#[test]
fn explicit_disconnect_stops_retries_of_an_unreachable_ecu() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    bench.ecu_powered = false;
    let mut sup = supervised(true);
    sup.measurement_started(bench.now).unwrap();
    bench.run(&mut sup, &READY, 5);
    let step = sup
        .disconnect(
            &mut bench.host,
            &mut bench.scheduler,
            &bench.auth,
            CONTEXT,
            &READY,
            bench.now,
        )
        .unwrap();
    assert_eq!(step, Step::LocalOnly, "never connected: no DISCONNECT");
    bench.sent.clear();
    bench.ecu_powered = true;
    bench.run(&mut sup, &READY, 100);
    assert!(bench.sent.is_empty());
    assert_eq!(
        sup.status().suppression,
        Some(Suppression::ExplicitDisconnect)
    );
}

#[test]
fn renewal_requires_invalidated_owner_same_route_and_quiet_wire() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    fn renew<'a>(
        host: &mut CanHost<'a>,
        artifact: &'a [u8],
        route: CanEndpoint,
        now: Duration,
    ) -> Result<(), Failure> {
        host.renew(
            route,
            artifact,
            Definitions::default(),
            calibration(),
            HOST_TIMEOUTS,
            now,
        )
    }
    assert_eq!(
        renew(&mut bench.host, &artifact, route(), bench.now)
            .unwrap_err()
            .error,
        HostError::NotRecovering
    );
    // Connect once so the wire has recent traffic.
    let mut sup = supervised(false);
    let r = bench.renewer();
    sup.connect(
        &mut bench.host,
        &mut bench.scheduler,
        &bench.auth,
        CONTEXT,
        &READY,
        bench.now,
        r,
    )
    .unwrap();
    bench.deliver(&mut sup);
    let wire = bench.now;
    bench
        .host
        .invalidate_endpoint(ENDPOINT, &mut bench.scheduler)
        .unwrap();
    let other = CanEndpoint::new(Config {
        response_id: CanId::standard(0x7e9).unwrap(),
        ..route().config()
    })
    .unwrap();
    assert_eq!(
        renew(
            &mut bench.host,
            &artifact,
            other,
            wire + Duration::from_secs(1)
        )
        .unwrap_err()
        .error,
        HostError::RenewalMismatch
    );
    assert_eq!(
        renew(
            &mut bench.host,
            &artifact,
            route(),
            wire + Duration::from_millis(299)
        )
        .unwrap_err()
        .error,
        HostError::RouteNotQuiet {
            until: wire + HOST_TIMEOUTS.response
        }
    );
    renew(
        &mut bench.host,
        &artifact,
        route(),
        wire + HOST_TIMEOUTS.response,
    )
    .unwrap();
    assert_eq!(
        bench.host.view(ENDPOINT).unwrap().state,
        SessionState::Disconnected
    );
}

const DISCONNECT: u8 = 0xfe;

#[test]
fn explicit_disconnect_of_connected_session_sends_one_disconnect() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(true);
    sup.measurement_started(bench.now).unwrap();
    bench.run(&mut sup, &READY, 3);
    assert_eq!(sup.status().state, State::Connected);
    bench.sent.clear();
    let step = sup
        .disconnect(
            &mut bench.host,
            &mut bench.scheduler,
            &bench.auth,
            CONTEXT,
            &READY,
            bench.now,
        )
        .unwrap();
    assert!(matches!(step, Step::DisconnectSubmitted { .. }));
    bench.deliver(&mut sup);
    assert_eq!(bench.sent, [DISCONNECT]);
    assert!(!bench.ecu.is_connected());
    assert_eq!(
        bench.host.view(ENDPOINT).unwrap().state,
        SessionState::Disconnected
    );
    assert_eq!(
        sup.status().suppression,
        Some(Suppression::ExplicitDisconnect)
    );
    bench.advance();
    bench.run(&mut sup, &READY, 50);
    assert_eq!(
        bench.sent,
        [DISCONNECT],
        "no retry after explicit disconnect"
    );
    // Deliberate reconnect reuses the cleanly disconnected owner directly.
    let renew = bench.renewer();
    sup.connect(
        &mut bench.host,
        &mut bench.scheduler,
        &bench.auth,
        CONTEXT,
        &READY,
        bench.now,
        renew,
    )
    .unwrap();
    bench.deliver(&mut sup);
    assert_eq!(sup.status().state, State::Connected);
}

#[test]
fn explicit_disconnect_without_authorization_fences_locally() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(false);
    let renew = bench.renewer();
    sup.connect(
        &mut bench.host,
        &mut bench.scheduler,
        &bench.auth,
        CONTEXT,
        &READY,
        bench.now,
        renew,
    )
    .unwrap();
    bench.deliver(&mut sup);
    bench.sent.clear();
    let step = sup
        .disconnect(
            &mut bench.host,
            &mut bench.scheduler,
            &bench.auth,
            CONTEXT,
            &Eligibility {
                tx_authorized: false,
                ..READY
            },
            bench.now,
        )
        .unwrap();
    assert_eq!(step, Step::LocalOnly);
    bench.deliver(&mut sup);
    assert!(bench.sent.is_empty());
    assert_eq!(
        bench.host.view(ENDPOINT).unwrap().state,
        SessionState::RecoveryRequired
    );
}

#[test]
fn due_health_check_defers_to_an_in_flight_command_of_the_same_owner() {
    use canexus_core::xcp::can_lifecycle::Operation;
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = region(&memory);
    let mut bench = Bench::new(&artifact, &regions);
    let mut sup = supervised(false);
    let renew = bench.renewer();
    sup.connect(
        &mut bench.host,
        &mut bench.scheduler,
        &bench.auth,
        CONTEXT,
        &READY,
        bench.now,
        renew,
    )
    .unwrap();
    bench.deliver(&mut sup);
    bench.sent.clear();
    // Health is due; an independently authorized command is already queued.
    bench.now += Duration::from_millis(1_100);
    bench
        .host
        .submit(
            Operation::Status,
            CONTEXT,
            &mut bench.scheduler,
            &bench.auth,
            bench.now,
        )
        .unwrap();
    let renew = bench.renewer();
    let step = sup
        .drive(
            &mut bench.host,
            &mut bench.scheduler,
            &bench.auth,
            CONTEXT,
            &READY,
            bench.now,
            renew,
        )
        .unwrap();
    assert!(matches!(step, Step::Deferred(_)), "{step:?}");
    assert_eq!(
        sup.status().state,
        State::Connected,
        "busy owner is not a loss"
    );
    assert_eq!(sup.status().outstanding, None);
    bench.deliver(&mut sup);
    assert_eq!(
        bench.sent,
        [GET_STATUS],
        "only the in-flight command was sent"
    );
    assert_eq!(sup.status().state, State::Connected);
}

mod preparation {
    use super::*;
    use canexus_core::xcp::{
        daq::ListSpec,
        identity::{BuildIdContract, Compatibility, UnknownReason},
        supervised::{Blocked, PrepCommand, Preparation, Readiness},
    };

    const START_STOP_DAQ: u8 = 0xde;
    const GET_DAQ_PROCESSOR_INFO: u8 = 0xda;
    const GET_DAQ_LIST_MODE: u8 = 0xdf;
    const GET_ID: u8 = 0xfa;
    const LIST: ListSpec = ListSpec {
        list: 1,
        event: 0,
        prescaler: 1,
        timestamp: false,
    };

    fn prepared(preparation: Preparation) -> SupervisedEndpoint {
        supervised(true).with_preparation(preparation)
    }

    #[test]
    fn predefined_daq_starts_after_connect_and_restarts_in_each_new_generation() {
        let artifact = elf();
        let memory = [0u8; 8];
        let regions = region(&memory);
        let ecu = virtual_ecu(&regions).with_predefined_daq_lists(2).unwrap();
        let mut bench = Bench::with(&artifact, ecu, calibration());
        let mut sup = prepared(Preparation {
            start_daq: Some(LIST),
            ..Preparation::default()
        });
        assert_eq!(sup.readiness(), Readiness::NotConnected);
        sup.measurement_started(bench.now).unwrap();
        bench.run(&mut sup, &READY, 20);
        assert_eq!(
            bench.sent[..4],
            [
                CONNECT,
                GET_DAQ_PROCESSOR_INFO,
                GET_DAQ_LIST_MODE,
                START_STOP_DAQ
            ],
            "fresh capability and mode evidence precede the start"
        );
        assert_eq!(sup.readiness(), Readiness::Measuring { first_pid: 4 });
        assert_eq!(bench.ecu.running_daq_lists(), 0b10);
        let first = sup.status().generation.unwrap();
        // Reset stops the ECU's DAQ; recovery prepares the new generation
        // from configuration again instead of replaying old work.
        bench.ecu.reset();
        bench.sent.clear();
        bench.run(&mut sup, &READY, 60);
        assert!(sup.status().generation.unwrap() > first);
        assert_eq!(sup.readiness(), Readiness::Measuring { first_pid: 4 });
        assert_eq!(bench.ecu.running_daq_lists(), 0b10);
        assert_eq!(
            bench.sent.iter().filter(|&&p| p == START_STOP_DAQ).count(),
            1,
            "exactly one start per generation"
        );
    }

    #[test]
    fn missing_daq_resource_blocks_locally_but_keeps_the_connection() {
        let artifact = elf();
        let memory = [0u8; 8];
        let regions = region(&memory);
        let mut bench = Bench::with(&artifact, virtual_ecu(&regions), calibration());
        let mut sup = prepared(Preparation {
            start_daq: Some(LIST),
            ..Preparation::default()
        });
        sup.measurement_started(bench.now).unwrap();
        bench.run(&mut sup, &READY, 20);
        assert_eq!(
            sup.readiness(),
            Readiness::Blocked(Blocked::Refused(PrepCommand::DaqProcessor))
        );
        assert_eq!(sup.status().state, State::Connected);
        assert_eq!(bench.sent[0], CONNECT);
        assert!(
            bench.sent[1..].iter().all(|&p| p == GET_STATUS),
            "nothing but health checks after a local refusal: {:x?}",
            bench.sent
        );
    }

    #[test]
    fn unsupported_list_is_never_started() {
        let artifact = elf();
        let memory = [0u8; 8];
        let regions = region(&memory);
        let ecu = virtual_ecu(&regions).with_predefined_daq_lists(2).unwrap();
        let mut bench = Bench::with(&artifact, ecu, calibration());
        // The fixture offers only event channel 0.
        let mut sup = prepared(Preparation {
            start_daq: Some(ListSpec { event: 1, ..LIST }),
            ..Preparation::default()
        });
        sup.measurement_started(bench.now).unwrap();
        bench.run(&mut sup, &READY, 20);
        assert_eq!(sup.readiness(), Readiness::Blocked(Blocked::DaqUnsupported));
        assert!(bench.sent.contains(&GET_DAQ_PROCESSOR_INFO));
        assert!(!bench.sent.contains(&START_STOP_DAQ));
        assert_eq!(bench.ecu.running_daq_lists(), 0);
        assert_eq!(sup.status().state, State::Connected);
    }

    #[test]
    fn already_running_list_blocks_instead_of_restarting() {
        let artifact = elf();
        let memory = [0u8; 8];
        let regions = region(&memory);
        let ecu = virtual_ecu(&regions).with_predefined_daq_lists(2).unwrap();
        let mut bench = Bench::with(&artifact, ecu, calibration());
        let mut sup = prepared(Preparation {
            start_daq: Some(LIST),
            ..Preparation::default()
        });
        sup.measurement_started(bench.now).unwrap();
        bench.run(&mut sup, &READY, 20);
        assert_eq!(sup.readiness(), Readiness::Measuring { first_pid: 4 });
        // Fence the owner without resetting the ECU: its list keeps running.
        sup.stop_all(&mut bench.host, &mut bench.scheduler, bench.now)
            .unwrap();
        bench.sent.clear();
        // Let the route become quiet so the owner can be renewed.
        for _ in 0..10 {
            bench.advance();
        }
        let renew = bench.renewer();
        sup.connect(
            &mut bench.host,
            &mut bench.scheduler,
            &bench.auth,
            CONTEXT,
            &READY,
            bench.now,
            renew,
        )
        .unwrap();
        bench.deliver(&mut sup);
        bench.run(&mut sup, &READY, 60);
        assert_eq!(sup.readiness(), Readiness::Blocked(Blocked::DaqUnsupported));
        assert_eq!(
            bench.sent.iter().filter(|&&p| p == START_STOP_DAQ).count(),
            0,
            "a list found running is reported, not restarted"
        );
    }

    #[test]
    fn unknown_identity_blocks_daq_when_a_match_is_required() {
        let artifact = elf();
        let memory = [0u8; 8];
        let regions = region(&memory);
        let ecu = virtual_ecu(&regions)
            .with_identity(128, b"abcdef01")
            .unwrap()
            .with_predefined_daq_lists(2)
            .unwrap();
        let cal = CalibrationConfig {
            identity_contract: BuildIdContract::new(128),
            ..calibration()
        };
        let mut bench = Bench::with(&artifact, ecu, cal);
        let mut sup = prepared(Preparation {
            verify_identity: true,
            start_daq: Some(LIST),
            require_match: true,
        });
        sup.measurement_started(bench.now).unwrap();
        bench.run(&mut sup, &READY, 20);
        // The fixture ELF has no build identity: compatibility is unknown.
        assert_eq!(
            sup.readiness(),
            Readiness::Blocked(Blocked::Identity(Compatibility::Unknown(
                UnknownReason::MissingArtifactIdentity
            )))
        );
        assert!(bench.sent.contains(&GET_ID));
        assert!(
            !bench.sent.contains(&START_STOP_DAQ),
            "no DAQ without match"
        );
        assert_eq!(bench.ecu.running_daq_lists(), 0);
        assert_eq!(sup.status().state, State::Connected);
    }

    #[test]
    fn identity_only_reports_ready_with_compatibility() {
        let artifact = elf();
        let memory = [0u8; 8];
        let regions = region(&memory);
        let ecu = virtual_ecu(&regions)
            .with_identity(128, b"abcdef01")
            .unwrap();
        let cal = CalibrationConfig {
            identity_contract: BuildIdContract::new(128),
            ..calibration()
        };
        let mut bench = Bench::with(&artifact, ecu, cal);
        let mut sup = prepared(Preparation {
            verify_identity: true,
            ..Preparation::default()
        });
        sup.measurement_started(bench.now).unwrap();
        bench.run(&mut sup, &READY, 20);
        assert!(matches!(
            sup.readiness(),
            Readiness::Ready {
                compatibility: Some(Compatibility::Unknown(_))
            }
        ));
        // Stop all: readiness of the fenced generation is no longer reported.
        sup.stop_all(&mut bench.host, &mut bench.scheduler, bench.now)
            .unwrap();
        assert_eq!(sup.readiness(), Readiness::NotConnected);
    }

    #[test]
    fn preparation_waits_for_gates() {
        let artifact = elf();
        let memory = [0u8; 8];
        let regions = region(&memory);
        let ecu = virtual_ecu(&regions).with_predefined_daq_lists(2).unwrap();
        let mut bench = Bench::with(&artifact, ecu, calibration());
        let mut sup = prepared(Preparation {
            start_daq: Some(LIST),
            ..Preparation::default()
        });
        sup.measurement_started(bench.now).unwrap();
        bench.run(&mut sup, &READY, 1);
        assert_eq!(sup.status().state, State::Connected);
        let unauthorized = Eligibility {
            tx_authorized: false,
            ..READY
        };
        bench.sent.clear();
        bench.run(&mut sup, &unauthorized, 10);
        assert!(
            bench.sent.is_empty(),
            "no preparation without authorization"
        );
        assert_eq!(sup.readiness(), Readiness::StartingDaq);
        bench.run(&mut sup, &READY, 4);
        assert_eq!(sup.readiness(), Readiness::Measuring { first_pid: 4 });
    }
}
