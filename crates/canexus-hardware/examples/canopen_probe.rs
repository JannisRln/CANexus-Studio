//! First physical CANopen bench test. No NMT, writes, scanning or retries.
//! The sole active operation is an explicitly armed, expedited identity read.

use canexus_core::{
    can::CanFrame,
    canopen::{
        sdo::{
            client::{Authorization, Config, Endpoint, Permission, Request},
            scheduler::{Dispatch, Drive, Live, Owner, Receive, Report},
            Object,
        },
        Heartbeat, NetworkMonitor, NodeId, Presence,
    },
    event::{ChannelId, EventDirection, Observed},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality},
    transmit::{TargetKind, TxAuthorization, TxConfig, TxRequest, TxScheduler},
    SourceId,
};
use canexus_hardware::{Adapter, BusHealth, BusState, Channel, OpenMode, Poll, Timing, TxOutcome};
use std::{
    env, thread,
    time::{Duration, Instant},
};

const SOURCE: SourceId = SourceId::new(1);
const CHANNEL: ChannelId = ChannelId::new(0);
const GENERATION: u64 = 1;
const HELP: &str = "CANopen Classic CAN bench probe (Vector XL, Windows x64)\n\
  canopen_probe list\n\
  canopen_probe monitor CHANNEL SERIAL CONTROLLER BITRATE SECONDS HEARTBEAT_MS\n\
  canopen_probe read CHANNEL SERIAL CONTROLLER BITRATE SECONDS HEARTBEAT_MS NODE OBJECT --bench --arm-tx\n\
Monitor is listen-only (no ACK). Read opens receive+transmit, observes the bus first, then sends at most one SDO upload.\n\
Read requires a dedicated, terminated bench bus, no other SDO master, known default SDO support and fresh heartbeat.\n\
OBJECT: 1000:00 (device type) or 1018:01..04 (identity); hex. No writes or NMT.\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Selection {
    channel: u32,
    serial: u32,
    controller: u32,
    bitrate: u32,
    observe: Duration,
    heartbeat: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Command {
    Help,
    List,
    Monitor(Selection),
    Read(Selection, NodeId, Object),
}

fn parse_object(text: &str) -> Option<Object> {
    let (index, sub) = text.split_once(':')?;
    if index.len() != 4 || sub.len() != 2 {
        return None;
    }
    let index = u16::from_str_radix(index, 16).ok()?;
    let subindex = u8::from_str_radix(sub, 16).ok()?;
    if !matches!((index, subindex), (0x1000, 0) | (0x1018, 1..=4)) {
        return None;
    }
    Some(Object { index, subindex })
}

fn parse(args: &[String]) -> Result<Command, String> {
    match args {
        [] => return Ok(Command::Help),
        [arg] if arg == "--help" || arg == "-h" => return Ok(Command::Help),
        [arg] if arg == "list" => return Ok(Command::List),
        _ => {}
    }
    let Some((command, args)) = args.split_first() else {
        return Err("Missing command".into());
    };
    let [channel, serial, controller, bitrate, seconds, heartbeat, rest @ ..] = args else {
        return Err(
            "Specify channel, serial, controller, bitrate, seconds and heartbeat timeout".into(),
        );
    };
    let number = |name: &str, value: &str| {
        value
            .parse::<u32>()
            .map_err(|_| format!("Invalid {name}: {value}"))
    };
    let bitrate = number("bitrate", bitrate)?;
    if !matches!(
        bitrate,
        10_000 | 20_000 | 50_000 | 100_000 | 125_000 | 250_000 | 500_000 | 800_000 | 1_000_000
    ) {
        return Err("Specify a supported Classic CAN nominal bitrate".into());
    }
    let seconds = number("seconds", seconds)?;
    let heartbeat = number("heartbeat timeout", heartbeat)?;
    if !(1..=60).contains(&seconds) || !(100..=10_000).contains(&heartbeat) {
        return Err("Observe 1..60 seconds; heartbeat timeout 100..10000 ms".into());
    }
    let selection = Selection {
        channel: number("channel", channel)?,
        serial: number("serial", serial)?,
        controller: number("controller", controller)?,
        bitrate,
        observe: Duration::from_secs(u64::from(seconds)),
        heartbeat: Duration::from_millis(u64::from(heartbeat)),
    };
    match (command.as_str(), rest) {
        ("monitor", []) => Ok(Command::Monitor(selection)),
        ("read", [node, object, bench, arm]) if bench == "--bench" && arm == "--arm-tx" => {
            let node = node
                .parse::<u8>()
                .ok()
                .and_then(NodeId::new)
                .ok_or("Node must be 1..127")?;
            let object =
                parse_object(object).ok_or("Only 1000:00 and 1018:01..04 are supported")?;
            Ok(Command::Read(selection, node, object))
        }
        _ => Err("Invalid command or missing explicit --bench --arm-tx".into()),
    }
}

fn describe(error: canexus_hardware::Error) -> String {
    match error {
        canexus_hardware::Error::DriverNotFound => {
            "Vector XL driver vxlapi64.dll not found; install the Vector driver".into()
        }
        canexus_hardware::Error::Driver(code) => format!(
            "Driver status {code:#x}: {}",
            canexus_hardware::status::describe(code).unwrap_or("vendor status")
        ),
        other => format!("{other:?}"),
    }
}

struct Monitor {
    network: NetworkMonitor,
    frames: u64,
    overflows: u64,
    malformed: u64,
    last_sequence: Option<u64>,
    route_busy: bool,
}

impl Monitor {
    fn new() -> Self {
        Self {
            network: NetworkMonitor::new(SOURCE, CHANNEL),
            frames: 0,
            overflows: 0,
            malformed: 0,
            last_sequence: None,
            route_busy: false,
        }
    }

    fn observe(&mut self, frame: &Observed<CanFrame>, now: Duration) {
        self.frames = self.frames.saturating_add(1);
        self.last_sequence = Some(frame.id.sequence);
        if frame.timestamp.quality == TimestampQuality::Discontinuous {
            self.malformed = self.malformed.saturating_add(1);
            self.network.note_loss_through(frame.id.sequence);
        }
        if frame.direction == EventDirection::Rx && self.network.observe(frame, now).is_err() {
            self.malformed = self.malformed.saturating_add(1);
            self.network.note_loss_through(frame.id.sequence);
        }
    }

    fn overflow(&mut self) {
        self.overflows = self.overflows.saturating_add(1);
        self.network
            .note_loss_through(self.last_sequence.unwrap_or(0));
    }

    fn good(&self) -> bool {
        self.overflows == 0 && self.malformed == 0
    }

    fn state(&self, node: NodeId, now: Duration, timeout: Duration) -> Option<Heartbeat> {
        if self.good()
            && matches!(
                self.network.presence(node, now, timeout),
                Ok(Presence::Fresh { .. })
            )
        {
            self.network
                .node(node)?
                .heartbeat
                .map(|report| report.value)
        } else {
            None
        }
    }

    fn print(&self, now: Duration, timeout: Duration, health: BusHealth) {
        println!("rx/tx frames={} overflow_reports={} malformed_or_discontinuous={} bus={:?} error_frames={}",
            self.frames, self.overflows, self.malformed, health.state, health.error_frames);
        for (node, snapshot) in self.network.nodes() {
            println!(
                "node={} heartbeat={:?} presence={:?} emcy={:?}",
                node.get(),
                snapshot.heartbeat.map(|report| report.value),
                self.network.presence(node, now, timeout),
                snapshot.emergency.map(|report| report.value)
            );
        }
    }
}

fn route(frame: &CanFrame, node: NodeId) -> bool {
    !frame.id().is_extended()
        && [0x600 + u32::from(node.get()), 0x580 + u32::from(node.get())]
            .contains(&frame.id().raw())
}

/// Returns true only for a proven healthy controller: at least one chip-state
/// report was received, the latest state is error active and no error frame was
/// counted. `BusState::Unknown` is never treated as healthy, so the probe does
/// not arm or transmit without a controller health report.
fn health_ok(health: BusHealth) -> bool {
    health.error_frames == 0
        && health.chip_state_reports > 0
        && matches!(health.state, BusState::ErrorActive)
}

fn context(endpoint: Endpoint, state: Option<Heartbeat>, tx: &TxAuthorization) -> Live<'_> {
    Live {
        device: Authorization {
            endpoint,
            permission: Permission::ReadOnly,
            state,
        },
        revision: 1,
        transmit: tx,
    }
}

/// One operation, one scheduler request, one matching hardware TX completion.
/// A segmented server response is rejected; no second frame is ever emitted.
struct Read {
    owner: Owner<'static>,
    scheduler: TxScheduler,
    tx: TxAuthorization,
    request: TxRequest,
    echo: Option<EventTimestamp>,
}

impl Read {
    fn start(
        node: NodeId,
        object: Object,
        state: Option<Heartbeat>,
        now: Duration,
    ) -> Result<Self, String> {
        let endpoint = Endpoint {
            source: SOURCE,
            channel: CHANNEL,
            node,
            generation: GENERATION,
        };
        let tx = TxAuthorization::new([CHANNEL]).with_allow_physical(true);
        let mut scheduler = TxScheduler::new(TxConfig::default()).map_err(debug)?;
        scheduler
            .register_channel(CHANNEL, TargetKind::Physical)
            .map_err(debug)?;
        let live = context(endpoint, state, &tx);
        let mut owner = Owner::new(
            Config {
                endpoint,
                max_payload: 4,
                confirmation_timeout: Duration::from_millis(750),
                response_timeout: Duration::from_millis(750),
                transfer_timeout: Duration::from_millis(1500),
            },
            object,
            Request::Upload,
            live,
            &scheduler,
            now,
        )
        .map_err(debug)?;
        let Drive::Queued(job) = owner.drive(live, &mut scheduler, now).map_err(debug)? else {
            return Err("SDO did not queue a request".into());
        };
        let requests = scheduler.poll(now).map_err(debug)?;
        let [request] = requests.as_slice() else {
            return Err("Expected exactly one scheduler request".into());
        };
        if request.job != job || request.frame.data().first() != Some(&0x40) {
            return Err("Refusing unexpected non-upload request".into());
        }
        if owner
            .dispatch(request, live, &mut scheduler, now)
            .map_err(debug)?
            != Dispatch::Authorized
        {
            return Err("Scheduler did not authorize dispatch".into());
        }
        Ok(Self {
            owner,
            scheduler,
            tx,
            request: *request,
            echo: None,
        })
    }

    fn tick(&mut self, state: Option<Heartbeat>, now: Duration) -> Result<(), String> {
        let live = context(self.owner.endpoint(), state, &self.tx);
        match self
            .owner
            .drive(live, &mut self.scheduler, now)
            .map_err(debug)?
        {
            Drive::Pending => Ok(()),
            _ => Err("Unexpected additional SDO proposal or completion".into()),
        }
    }

    fn finish(&mut self, result: Receive) -> Result<Option<u32>, String> {
        match result {
            Receive::Ignored | Receive::Buffered => Ok(None),
            Receive::Progress => {
                self.owner.cancel(&mut self.scheduler);
                Err("Segmented upload refused: this bench probe never sends a second frame".into())
            }
            Receive::Complete(_) => {
                let (completion, bytes) = self.owner.uploaded().ok_or("Missing upload data")?;
                if self.echo.is_none() || completion.size != Some(4) {
                    return Err(
                        "Expected a size-indicated four-byte identity value and hardware TX echo"
                            .into(),
                    );
                }
                let bytes: [u8; 4] = bytes.try_into().map_err(|_| "Wrong identity value size")?;
                Ok(Some(u32::from_le_bytes(bytes)))
            }
        }
    }

    fn observe(
        &mut self,
        frame: &Observed<CanFrame>,
        state: Option<Heartbeat>,
        now: Duration,
    ) -> Result<Option<u32>, String> {
        let endpoint = self.owner.endpoint();
        let live = context(endpoint, state, &self.tx);
        if frame.id.source != endpoint.source
            || frame.channel != endpoint.channel
            || frame.timestamp.origin != TimestampOrigin::Hardware
            || frame.timestamp.quality == TimestampQuality::Discontinuous
        {
            return Err("Unexpected observation route or timestamp provenance".into());
        }
        if frame.direction == EventDirection::Tx {
            if self.echo.is_some() || frame.value != self.request.frame {
                return Err("Unexpected hardware TX echo".into());
            }
            self.echo = Some(frame.timestamp);
            let Report::Confirmed(result) = self
                .owner
                .report(
                    self.request.request,
                    Ok(TimestampOrigin::Hardware),
                    live,
                    &mut self.scheduler,
                    now,
                )
                .map_err(debug)?
            else {
                return Err("Unmatched hardware TX echo".into());
            };
            return self.finish(result);
        }
        if !frame.value.id().is_extended()
            && frame.value.id().raw() == 0x600 + u32::from(endpoint.node.get())
        {
            return Err("Another SDO master is active on the selected route".into());
        }
        let result = self
            .owner
            .receive(GENERATION, frame, live, &mut self.scheduler, now)
            .map_err(debug)?;
        self.finish(result)
    }

    fn cancel(&mut self) {
        self.owner.cancel(&mut self.scheduler);
    }
}

fn debug(error: impl std::fmt::Debug) -> String {
    format!("{error:?}")
}

fn preflight(
    port: &mut Channel,
    selection: Selection,
    node: Option<NodeId>,
    monitor: &mut Monitor,
    start: Instant,
) -> Result<(), String> {
    // At the deadline require a drained driver queue before arming.
    // Continuous backlog is a refusal, not evidence of fresh bus state.
    let mut drained = false;
    while start.elapsed() < selection.observe {
        match port.poll().map_err(describe)? {
            Poll::Empty => {
                drained = true;
                thread::sleep(Duration::from_millis(1));
            }
            Poll::Frame(frame) => {
                drained = false;
                monitor.observe(&frame, start.elapsed());
                if node.is_some_and(|node| route(&frame.value, node))
                    || frame.direction == EventDirection::Tx
                {
                    monitor.route_busy = true;
                }
            }
            Poll::Overflow(_) => {
                drained = false;
                monitor.overflow();
            }
            Poll::BusStatus(_) | Poll::Other(_) => {
                drained = false;
            }
        }
    }
    monitor.print(start.elapsed(), selection.heartbeat, port.bus_health());
    if !monitor.good() {
        return Err(
            "Capture had overflow, malformed CANopen traffic or discontinuous timestamps".into(),
        );
    }
    if node.is_some() && (!drained || monitor.route_busy || !health_ok(port.bus_health())) {
        return Err(
            "Read refused: undrained queue, active SDO route, unexpected TX, or bus errors".into(),
        );
    }
    Ok(())
}

/// Complete the finite observation window, including any delayed overflow
/// indication. A permanently backlogged driver is not successful evidence.
fn finish_capture(
    port: &mut Channel,
    monitor: &mut Monitor,
    node: NodeId,
    selection: Selection,
    start: Instant,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        let event = port.poll().map_err(describe)?;
        match event {
            Poll::Empty => {
                if health_ok(port.bus_health())
                    && matches!(
                        monitor.state(node, start.elapsed(), selection.heartbeat),
                        Some(Heartbeat::Operational | Heartbeat::PreOperational)
                    )
                {
                    return Ok(());
                }
                return Err("Bus or heartbeat invalidated final verification".into());
            }
            Poll::Frame(frame) => {
                monitor.observe(&frame, start.elapsed());
                if frame.direction == EventDirection::Tx || route(&frame.value, node) {
                    return Err("Unexpected SDO or TX traffic after candidate completion".into());
                }
                if !monitor.good() || !health_ok(port.bus_health()) {
                    return Err("Capture evidence invalidated after candidate completion".into());
                }
            }
            Poll::Overflow(_) => {
                monitor.overflow();
                return Err("Driver overflow after candidate SDO response".into());
            }
            Poll::BusStatus(_) | Poll::Other(_) => {
                if !health_ok(port.bus_health()) {
                    return Err("Bus fault after candidate SDO response".into());
                }
            }
        }
    }
    Err("Could not drain final driver observations within 100 ms".into())
}

fn read_once(
    port: &mut Channel,
    selection: Selection,
    node: NodeId,
    object: Object,
    monitor: &mut Monitor,
    start: Instant,
) -> Result<u32, String> {
    let now = start.elapsed();
    let state = monitor.state(node, now, selection.heartbeat);
    let mut read = Read::start(node, object, state, now)?;
    let result = (|| {
        port.arm_tx().map_err(describe)?;
        // Driver acceptance is not bus completion. Do not confirm here.
        match port.transmit(&read.request.frame).map_err(describe)? {
            TxOutcome::Accepted => println!(
                "one SDO upload accepted by driver; waiting for hardware TX echo and response"
            ),
            TxOutcome::QueueFull => return Err("Driver queue full; no retry".into()),
        }
        loop {
            let now = start.elapsed();
            if !health_ok(port.bus_health()) || !monitor.good() {
                return Err("Bus health or capture evidence invalidated the read".into());
            }
            let state = monitor.state(node, now, selection.heartbeat);
            read.tick(state, now)?;
            match port.poll().map_err(describe)? {
                Poll::Empty => thread::sleep(Duration::from_millis(1)),
                Poll::Frame(frame) => {
                    let now = start.elapsed();
                    monitor.observe(&frame, now);
                    if !monitor.good() || !health_ok(port.bus_health()) {
                        return Err("Capture or bus error during SDO".into());
                    }
                    let state = monitor.state(node, now, selection.heartbeat);
                    if let Some(value) = read.observe(&frame, state, now)? {
                        // Vector can report a pending overflow on the next poll,
                        // even when the immediately preceding event was a frame.
                        // Withhold success until the receive queue is drained.
                        finish_capture(port, monitor, node, selection, start)?;
                        let echo = read.echo.ok_or("Missing TX echo timestamp")?;
                        let (completion, _) =
                            read.owner.uploaded().ok_or("Missing response evidence")?;
                        println!(
                            "hardware TX echo: ticks={} domain={:?} resolution={:?}",
                            echo.ticks, echo.domain, echo.resolution
                        );
                        println!(
                            "SDO response: sequence={} ticks={} domain={:?} resolution={:?}",
                            completion.response.event.sequence,
                            completion.response.timestamp.ticks,
                            completion.response.timestamp.domain,
                            completion.response.timestamp.resolution
                        );
                        println!("hardware TX echo and correlated 4-byte SDO response verified");
                        return Ok(value);
                    }
                }
                Poll::Overflow(_) => {
                    monitor.overflow();
                    return Err("Driver overflow during SDO".into());
                }
                Poll::BusStatus(_) | Poll::Other(_) => {}
            }
        }
    })();
    read.cancel();
    port.disarm_tx();
    result
}

fn execute(command: Command) -> Result<(), String> {
    if command == Command::Help {
        print!("{HELP}");
        return Ok(());
    }
    // SAFETY: only the installed trusted Vector driver is loaded. See the HAL
    // documentation; an explicit CANEXUS_VECTOR_DLL can pin the vendor file.
    let adapter = unsafe { Adapter::load_vector_driver() }.map_err(describe)?;
    let devices = adapter.discover().map_err(describe)?;
    if command == Command::List {
        println!("Vector channels: {devices:#?}");
        return Ok(());
    }
    let (selection, read) = match command {
        Command::Monitor(selection) => (selection, None),
        Command::Read(selection, node, object) => (selection, Some((node, object))),
        _ => unreachable!(),
    };
    let device = devices
        .into_iter()
        .find(|device| {
            device.channel == selection.channel
                && device.device_id == selection.serial
                && device.controller == selection.controller
        })
        .ok_or("Selected exact Vector channel not found; run list again")?;
    let mode = if read.is_some() {
        OpenMode::Transmit
    } else {
        OpenMode::ListenOnly
    };
    let mut port = adapter
        .open_with_mode(
            device,
            Timing {
                nominal_bitrate: selection.bitrate,
                ..Timing::default()
            },
            mode,
            SOURCE,
            CHANNEL,
            ClockDomainId::new(1),
        )
        .map_err(describe)?;
    println!("opened {mode:?} channel={device:?} caps={:?}", port.caps());
    let result = (|| {
        if port.caps().shared_without_init {
            println!("warning: shared channel, requested timing was NOT applied");
            if read.is_some() {
                return Err("SDO requires exclusive channel initialization".into());
            }
        }
        let start = Instant::now();
        let mut monitor = Monitor::new();
        preflight(
            &mut port,
            selection,
            read.map(|(node, _)| node),
            &mut monitor,
            start,
        )?;
        if let Some((node, object)) = read {
            let value = read_once(&mut port, selection, node, object, &mut monitor, start)?;
            println!(
                "node={} object={:04X}:{:02X} value={} (0x{value:08X})",
                node.get(),
                object.index,
                object.subindex,
                value
            );
        } else {
            println!("passive observation complete; no transmission requested");
        }
        Ok(())
    })();
    port.disarm_tx();
    let close = port.close().map_err(describe);
    result.and(close)
}

fn main() -> std::process::ExitCode {
    let result = parse(&env::args().skip(1).collect::<Vec<_>>()).and_then(execute);
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("CANopen bench probe failed: {error}\n{HELP}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::RawEventId,
        time::{EventTimestamp, TimestampResolution},
    };

    const OBJECT: Object = Object {
        index: 0x1000,
        subindex: 0,
    };
    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }
    fn node() -> NodeId {
        NodeId::new(3).unwrap()
    }
    fn ready() -> Option<Heartbeat> {
        Some(Heartbeat::PreOperational)
    }

    fn frame(id: u16, bytes: &[u8]) -> CanFrame {
        CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            bytes.len() as u8,
            bytes,
        )
        .unwrap()
    }

    fn observed(sequence: u64, direction: EventDirection, value: CanFrame) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SOURCE,
                sequence,
            },
            channel: CHANNEL,
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value,
        }
    }

    fn response() -> CanFrame {
        frame(0x583, &[0x43, 0, 0x10, 0, 42, 0, 0, 0])
    }

    #[test]
    fn read_requires_explicit_arm_and_known_standard_identity_object() {
        let args = |s: &str| {
            s.split_ascii_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        assert!(parse(&args("read 0 123 0 500000 3 1000 3 1000:00")).is_err());
        assert!(parse(&args(
            "read 0 123 0 500000 3 1000 3 2000:00 --bench --arm-tx"
        ))
        .is_err());
        assert!(parse(&args(
            "read 0 123 0 500000 3 1000 0 1000:00 --bench --arm-tx"
        ))
        .is_err());
        assert!(matches!(
            parse(&args(
                "read 0 123 0 500000 3 1000 3 1018:01 --bench --arm-tx"
            )),
            Ok(Command::Read(..))
        ));
        assert!(matches!(
            parse(&args("monitor 0 123 0 500000 3 1000")),
            Ok(Command::Monitor(_))
        ));
        assert!(Read::start(node(), OBJECT, None, ms(0)).is_err());
        assert!(Read::start(node(), OBJECT, Some(Heartbeat::Stopped), ms(0)).is_err());
    }

    #[test]
    fn early_response_requires_hardware_echo_and_exact_value() {
        let mut read = Read::start(node(), OBJECT, ready(), ms(0)).unwrap();
        assert_eq!(read.request.frame.data(), &[0x40, 0, 0x10, 0, 0, 0, 0, 0]);
        assert_eq!(
            read.observe(&observed(1, EventDirection::Rx, response()), ready(), ms(1))
                .unwrap(),
            None
        );
        let echo = observed(2, EventDirection::Tx, read.request.frame);
        assert_eq!(read.observe(&echo, ready(), ms(2)).unwrap(), Some(42));
    }

    #[test]
    fn missing_echo_timeout_wrong_echo_and_external_master_are_not_success() {
        let mut read = Read::start(node(), OBJECT, ready(), ms(0)).unwrap();
        assert_eq!(
            read.observe(&observed(1, EventDirection::Rx, response()), ready(), ms(1))
                .unwrap(),
            None
        );
        assert!(read
            .tick(ready(), ms(750))
            .unwrap_err()
            .contains("ConfirmationTimeout"));
        let mut read = Read::start(node(), OBJECT, ready(), ms(0)).unwrap();
        assert!(read
            .observe(&observed(1, EventDirection::Tx, response()), ready(), ms(1))
            .is_err());
        let mut read = Read::start(node(), OBJECT, ready(), ms(0)).unwrap();
        let external = observed(1, EventDirection::Rx, read.request.frame);
        assert!(read.observe(&external, ready(), ms(1)).is_err());
    }

    #[test]
    fn abort_and_segmented_read_never_trigger_another_send() {
        for bytes in [
            [0x80, 0, 0x10, 0, 0, 0, 2, 6],
            [0x41, 0, 0x10, 0, 4, 0, 0, 0],
        ] {
            let mut read = Read::start(node(), OBJECT, ready(), ms(0)).unwrap();
            let echo = observed(1, EventDirection::Tx, read.request.frame);
            assert_eq!(read.observe(&echo, ready(), ms(1)).unwrap(), None);
            assert!(read
                .observe(
                    &observed(2, EventDirection::Rx, frame(0x583, &bytes)),
                    ready(),
                    ms(2)
                )
                .is_err());
            read.cancel();
            assert!(read.scheduler.poll(ms(3)).unwrap().is_empty());
        }
    }

    #[test]
    fn heartbeat_timeout_overflow_and_unhealthy_bus_revoke_readiness() {
        let mut monitor = Monitor::new();
        monitor.observe(
            &observed(1, EventDirection::Rx, frame(0x703, &[127])),
            ms(0),
        );
        assert_eq!(monitor.state(node(), ms(99), ms(100)), ready());
        assert_eq!(monitor.state(node(), ms(100), ms(100)), None);
        monitor.overflow();
        assert_eq!(monitor.state(node(), ms(1), ms(100)), None);
        assert!(!health_ok(BusHealth {
            state: BusState::BusOff,
            ..Default::default()
        }));
        // Unknown controller health is never proof of health.
        assert!(!health_ok(BusHealth::default()));
        assert!(!health_ok(BusHealth {
            state: BusState::ErrorActive,
            ..Default::default()
        }));
        assert!(health_ok(BusHealth {
            state: BusState::ErrorActive,
            chip_state_reports: 1,
            ..Default::default()
        }));
        let mut read = Read::start(node(), OBJECT, ready(), ms(0)).unwrap();
        assert!(read.tick(None, ms(1)).is_err());
    }
}
