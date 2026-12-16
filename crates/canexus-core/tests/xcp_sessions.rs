//! REQ-XCP-UX-002/010/011/012: independent multi-ECU XCP sessions on one
//! shared CAN host and scheduler, against two virtual ECUs (partial A02,
//! A10–A12; virtual fixture only).

use std::time::Duration;

use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    transmit::{TargetKind, TxAuthorization, TxConfig, TxFailure, TxScheduler},
    xcp::{
        calibration::{Config as CalibrationConfig, TxContext},
        can_host::{Dispatch, Error as HostError, Receive},
        can_lifecycle::Timeouts,
        can_transport::{CanEndpoint, Config, TxPadding},
        connection_policy::{Eligibility, PolicyConfig, State, Suppression},
        daq::ListSpec,
        dwarf::Limits,
        metadata::Definitions,
        sessions::{EcuKey, EcuSpec, Error, Sessions},
        supervised::{Preparation, Readiness},
        virtual_ecu::{Config as EcuConfig, MemoryRegion, ReadAccess, VirtualEcu},
        AddressGranularity, ByteOrder, Padding,
    },
    SourceId,
};

const STEP: Duration = Duration::from_millis(100);
const CHANNEL: u32 = 4;
const TIMEOUTS: Timeouts = Timeouts {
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
const CONNECT: u8 = 0xff;

fn elf() -> [u8; 64] {
    let mut elf = [0; 64];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    elf[16] = 2;
    elf[20] = 1;
    elf[52] = 64;
    elf
}

fn route(request: u16, response: u16) -> CanEndpoint {
    CanEndpoint::new(Config {
        source: SourceId::new(1),
        channel: ChannelId::new(CHANNEL),
        request_id: CanId::standard(request).unwrap(),
        response_id: CanId::standard(response).unwrap(),
        format: CanFormat::Classic,
        bit_rate_switch: false,
        max_dlc: 8,
        padding: TxPadding::Minimal { byte: 0 },
    })
    .unwrap()
}

fn calibration() -> CalibrationConfig<'static> {
    CalibrationConfig {
        endpoint: 0,
        maps: &[],
        identity_contract: None,
        max_cto: 8,
        max_dto: 8,
        padding: Padding::AllowTrailing,
        dwarf_limits: Limits::default(),
        ieee754_and_canonical_bool: false,
    }
}

fn spec<'a>(key: &str, route: CanEndpoint, artifact: &'a [u8], auto: bool) -> EcuSpec<'a> {
    EcuSpec {
        key: EcuKey::new(key).unwrap(),
        route,
        artifact,
        definitions: Definitions::default(),
        calibration: calibration(),
        timeouts: TIMEOUTS,
        policy: PolicyConfig {
            auto_connect: auto,
            ..PolicyConfig::default()
        },
        preparation: Preparation::default(),
    }
}

fn observed(route: CanEndpoint, packet: &[u8]) -> Observed<CanFrame> {
    let cfg = route.config();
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

struct Node<'a> {
    route: CanEndpoint,
    ecu: VirtualEcu<'a>,
    powered: bool,
    sent: Vec<u8>,
}

struct Bench<'a> {
    sessions: Sessions<'a>,
    scheduler: TxScheduler,
    auth: TxAuthorization,
    nodes: Vec<Node<'a>>,
    now: Duration,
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

impl<'a> Bench<'a> {
    fn new(
        artifact: &'a [u8],
        regions: &'a [MemoryRegion<'a>],
        auto: [bool; 2],
    ) -> (Self, EcuKey, EcuKey) {
        Self::build(
            [
                spec("engine", route(0x600, 0x601), artifact, auto[0]),
                spec("gearbox", route(0x610, 0x611), artifact, auto[1]),
            ],
            [virtual_ecu(regions), virtual_ecu(regions)],
        )
    }

    fn build(specs: [EcuSpec<'a>; 2], ecus: [VirtualEcu<'a>; 2]) -> (Self, EcuKey, EcuKey) {
        let routes = [specs[0].route, specs[1].route];
        let mut sessions = Sessions::new();
        for spec in specs {
            sessions.add(spec).unwrap();
        }
        let channel = ChannelId::new(CHANNEL);
        let mut scheduler = TxScheduler::new(TxConfig::default()).unwrap();
        scheduler
            .register_channel(channel, TargetKind::Virtual)
            .unwrap();
        let nodes = routes
            .into_iter()
            .zip(ecus)
            .map(|(route, ecu)| Node {
                route,
                ecu,
                powered: true,
                sent: Vec::new(),
            })
            .collect();
        (
            Self {
                sessions,
                scheduler,
                auth: TxAuthorization::new([channel]),
                nodes,
                now: Duration::ZERO,
            },
            EcuKey::new("engine").unwrap(),
            EcuKey::new("gearbox").unwrap(),
        )
    }

    fn context(endpoint: u64) -> TxContext {
        TxContext {
            endpoint,
            revision: 1,
            armed: true,
        }
    }

    fn step(&mut self, gates: impl Fn(&EcuKey) -> Eligibility) {
        self.sessions
            .poll(
                &mut self.scheduler,
                &self.auth,
                |key, _| gates(key),
                |_, endpoint| Some(Self::context(endpoint)),
                self.now,
            )
            .unwrap();
        self.deliver();
        self.now += STEP;
    }

    fn deliver(&mut self) {
        for request in self.scheduler.poll(self.now).unwrap() {
            let dispatch = self
                .sessions
                .dispatch(
                    &request,
                    |endpoint| Some(Self::context(endpoint)),
                    &mut self.scheduler,
                    &self.auth,
                    self.now,
                )
                .unwrap()
                .unwrap();
            assert!(matches!(dispatch, Dispatch::Xcp { .. }));
            let node = self
                .nodes
                .iter_mut()
                .find(|node| node.route.config().request_id == request.frame.id())
                .expect("request addressed to a configured ECU");
            let data = request.frame.data().to_vec();
            node.sent.push(data[0]);
            let reply = if node.powered {
                node.ecu.process(&data)
            } else {
                None
            };
            let route = node.route;
            self.sessions
                .confirm(
                    request.request,
                    &mut self.scheduler,
                    self.now,
                    self.now,
                    TimestampOrigin::Synthetic,
                )
                .unwrap()
                .unwrap();
            if let Some(reply) = reply {
                let received = self
                    .sessions
                    .receive(
                        observed(route, reply.as_bytes()),
                        &mut self.scheduler,
                        self.now,
                    )
                    .unwrap();
                assert!(matches!(received, Ok(Receive::Event(_))), "{received:?}");
            }
        }
    }

    fn run(&mut self, steps: usize) {
        for _ in 0..steps {
            self.step(|_| READY);
        }
    }

    fn state(&self, key: &EcuKey) -> State {
        self.sessions.status(key).unwrap().state
    }
}

fn regions(memory: &[u8]) -> [MemoryRegion<'_>; 1] {
    [MemoryRegion {
        extension: 0,
        base: 0x1000,
        data: memory,
        access: ReadAccess::Allowed,
    }]
}

#[test]
fn registration_rejects_duplicates_and_overlapping_routes() {
    let artifact = elf();
    let mut sessions = Sessions::new();
    sessions
        .add(spec("engine", route(0x600, 0x601), &artifact, false))
        .unwrap();
    assert_eq!(
        sessions.add(spec("engine", route(0x620, 0x621), &artifact, false)),
        Err(Error::DuplicateEcu)
    );
    let overlap = sessions.add(spec("body", route(0x601, 0x630), &artifact, false));
    assert!(matches!(
        overlap,
        Err(Error::Host(failure)) if matches!(failure.error, HostError::RouteConflict { .. })
    ));
    assert_eq!(sessions.keys().count(), 1);
    let unknown = EcuKey::new("missing").unwrap();
    assert_eq!(sessions.status(&unknown), None);
}

#[test]
fn opted_in_and_manual_ecus_are_independent() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let (mut bench, engine, gearbox) = Bench::new(&artifact, &regions, [true, false]);
    bench.sessions.measurement_started(bench.now).unwrap();
    bench.run(30);
    assert_eq!(bench.state(&engine), State::Connected);
    assert_eq!(bench.state(&gearbox), State::Disconnected);
    assert!(bench.nodes[1].sent.is_empty(), "manual ECU never probed");
    // Explicit connect of the manual ECU does not touch the first session.
    let endpoint = bench.sessions.endpoint(&gearbox).unwrap();
    bench
        .sessions
        .connect(
            &gearbox,
            &mut bench.scheduler,
            &bench.auth,
            Bench::context(endpoint),
            &READY,
            bench.now,
        )
        .unwrap();
    bench.deliver();
    assert_eq!(bench.state(&gearbox), State::Connected);
    assert_eq!(bench.state(&engine), State::Connected);
    let engine_connects = bench.nodes[0]
        .sent
        .iter()
        .filter(|&&p| p == CONNECT)
        .count();
    assert_eq!(engine_connects, 1);
}

#[test]
fn absent_ecu_does_not_block_or_disturb_the_other() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let (mut bench, engine, gearbox) = Bench::new(&artifact, &regions, [true, true]);
    bench.nodes[1].powered = false;
    bench.sessions.measurement_started(bench.now).unwrap();
    bench.run(80);
    assert_eq!(bench.state(&engine), State::Connected);
    assert_eq!(bench.state(&gearbox), State::WaitingForEcu);
    let gearbox_attempts = bench.nodes[1]
        .sent
        .iter()
        .filter(|&&p| p == CONNECT)
        .count();
    assert!((2..=5).contains(&gearbox_attempts), "{gearbox_attempts}");
    assert_eq!(
        bench.nodes[0]
            .sent
            .iter()
            .filter(|&&p| p == CONNECT)
            .count(),
        1,
        "healthy ECU never reconnected"
    );
    bench.nodes[1].powered = true;
    bench.run(120);
    assert_eq!(bench.state(&gearbox), State::Connected);
    assert_eq!(bench.state(&engine), State::Connected);
}

#[test]
fn preparation_is_per_ecu_and_repeated_only_for_the_reset_ecu() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let list = ListSpec {
        list: 0,
        event: 0,
        prescaler: 1,
        timestamp: false,
    };
    let engine_spec = EcuSpec {
        preparation: Preparation {
            start_daq: Some(list),
            ..Preparation::default()
        },
        ..spec("engine", route(0x600, 0x601), &artifact, true)
    };
    let (mut bench, engine, gearbox) = Bench::build(
        [
            engine_spec,
            spec("gearbox", route(0x610, 0x611), &artifact, true),
        ],
        [
            virtual_ecu(&regions).with_predefined_daq_lists(1).unwrap(),
            virtual_ecu(&regions),
        ],
    );
    assert_eq!(
        bench.sessions.readiness(&engine),
        Some(Readiness::NotConnected)
    );
    bench.sessions.measurement_started(bench.now).unwrap();
    bench.run(20);
    assert_eq!(
        bench.sessions.readiness(&engine),
        Some(Readiness::Measuring { first_pid: 0 })
    );
    assert_eq!(
        bench.sessions.readiness(&gearbox),
        Some(Readiness::Ready {
            compatibility: None
        })
    );
    assert_eq!(bench.nodes[0].ecu.running_daq_lists(), 1);
    assert!(
        !bench.nodes[1].sent.contains(&0xde),
        "no DAQ on the gearbox"
    );
    let gearbox_gen = bench.sessions.status(&gearbox).unwrap().generation;
    bench.nodes[0].ecu.reset();
    bench.nodes[0].sent.clear();
    bench.run(60);
    assert_eq!(
        bench.sessions.readiness(&engine),
        Some(Readiness::Measuring { first_pid: 0 })
    );
    assert_eq!(
        bench.nodes[0].sent.iter().filter(|&&p| p == 0xde).count(),
        1,
        "one start in the engine's new generation"
    );
    assert_eq!(
        bench.sessions.status(&gearbox).unwrap().generation,
        gearbox_gen
    );
}

#[test]
fn reset_of_one_ecu_recovers_only_that_session() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let (mut bench, engine, gearbox) = Bench::new(&artifact, &regions, [true, true]);
    bench.sessions.measurement_started(bench.now).unwrap();
    bench.run(10);
    let engine_gen = bench.sessions.status(&engine).unwrap().generation;
    let gearbox_gen = bench.sessions.status(&gearbox).unwrap().generation;
    bench.nodes[1].ecu.reset();
    bench.run(60);
    assert_eq!(bench.state(&gearbox), State::Connected);
    assert!(bench.sessions.status(&gearbox).unwrap().generation > gearbox_gen);
    assert_eq!(
        bench.sessions.status(&engine).unwrap().generation,
        engine_gen,
        "unaffected session keeps its generation"
    );
}

#[test]
fn disconnect_of_one_ecu_leaves_the_other_connected() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let (mut bench, engine, gearbox) = Bench::new(&artifact, &regions, [true, true]);
    bench.sessions.measurement_started(bench.now).unwrap();
    bench.run(10);
    let endpoint = bench.sessions.endpoint(&engine).unwrap();
    bench
        .sessions
        .disconnect(
            &engine,
            &mut bench.scheduler,
            &bench.auth,
            Bench::context(endpoint),
            &READY,
            bench.now,
        )
        .unwrap();
    bench.deliver();
    bench.run(50);
    assert_eq!(bench.state(&engine), State::Disconnected);
    assert_eq!(
        bench.sessions.status(&engine).unwrap().suppression,
        Some(Suppression::ExplicitDisconnect)
    );
    assert_eq!(bench.state(&gearbox), State::Connected);
}

#[test]
fn per_ecu_gates_and_stop_all_fan_out() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let (mut bench, engine, gearbox) = Bench::new(&artifact, &regions, [true, true]);
    bench.sessions.measurement_started(bench.now).unwrap();
    // Only the engine route is owned by this project instance.
    let engine_key = engine.clone();
    for _ in 0..20 {
        bench.step(|key| Eligibility {
            endpoint_owned: *key == engine_key,
            ..READY
        });
    }
    assert_eq!(bench.state(&engine), State::Connected);
    assert_eq!(bench.state(&gearbox), State::WaitingForEcu);
    assert!(bench.nodes[1].sent.is_empty());
    let steps = bench
        .sessions
        .stop_all(&mut bench.scheduler, bench.now)
        .unwrap();
    assert_eq!(steps.len(), 2);
    for node in &mut bench.nodes {
        node.sent.clear();
    }
    bench.run(50);
    assert!(bench.nodes.iter().all(|node| node.sent.is_empty()));
    for key in [&engine, &gearbox] {
        assert_eq!(
            bench.sessions.status(key).unwrap().suppression,
            Some(Suppression::StopAll)
        );
    }
    assert_eq!(
        bench.sessions.next_wake(),
        None,
        "nothing scheduled after Stop all"
    );
}

#[test]
fn next_wake_tracks_the_earliest_session() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let (mut bench, _, gearbox) = Bench::new(&artifact, &regions, [false, true]);
    assert_eq!(bench.sessions.next_wake(), None);
    bench.sessions.measurement_started(bench.now).unwrap();
    assert_eq!(bench.sessions.next_wake(), Some(bench.now));
    bench.run(3);
    assert_eq!(bench.state(&gearbox), State::Connected);
    let wake = bench.sessions.next_wake().unwrap();
    assert!(wake > bench.now - STEP && wake <= bench.now + Duration::from_secs(1));
}

#[test]
fn adapter_failure_is_attributed_to_the_dispatching_ecu_only() {
    let artifact = elf();
    let memory = [0u8; 8];
    let regions = regions(&memory);
    let (mut bench, engine, gearbox) = Bench::new(&artifact, &regions, [true, false]);
    let endpoint = bench.sessions.endpoint(&gearbox).unwrap();
    bench
        .sessions
        .connect(
            &gearbox,
            &mut bench.scheduler,
            &bench.auth,
            Bench::context(endpoint),
            &READY,
            bench.now,
        )
        .unwrap();
    bench.deliver();
    assert_eq!(bench.state(&gearbox), State::Connected);
    bench.sessions.measurement_started(bench.now).unwrap();
    bench
        .sessions
        .poll(
            &mut bench.scheduler,
            &bench.auth,
            |_, _| READY,
            |_, endpoint| Some(Bench::context(endpoint)),
            bench.now,
        )
        .unwrap();
    let request = bench.scheduler.poll(bench.now).unwrap().pop().unwrap();
    bench
        .sessions
        .dispatch(
            &request,
            |endpoint| Some(Bench::context(endpoint)),
            &mut bench.scheduler,
            &bench.auth,
            bench.now,
        )
        .unwrap()
        .unwrap();
    let handled = bench
        .sessions
        .adapter_failed(
            request.request,
            TxFailure::BusError,
            &mut bench.scheduler,
            bench.now,
        )
        .unwrap();
    let failure = handled.unwrap_err();
    assert_eq!(failure.endpoint, bench.sessions.endpoint(&engine));
    let status = bench.sessions.status(&engine).unwrap();
    assert_eq!(
        status.state,
        State::WaitingForEcu,
        "failed attempt backs off"
    );
    assert_eq!(status.failed_attempts, 1);
    assert_eq!(status.outstanding, None);
    assert_eq!(bench.state(&gearbox), State::Connected);
}
