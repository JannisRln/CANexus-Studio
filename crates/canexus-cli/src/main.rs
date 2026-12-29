use std::{
    env,
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{BufReader, BufWriter, Read},
    mem::size_of,
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

use canexus_core::{
    app_service::{AppService, Command, Origin, Permission, Reply, Scope, SERVICE_VERSION},
    can::{CanFormat, CanFrame},
    dbc::{
        import::{decode_dbc_text, import_dbc, DbcImportError, DbcSeverity, MAX_DBC_TEXT_BYTES},
        DbcCatalog, DbcChannel, DbcSourceId,
    },
    event::{ChannelId, EventDirection, Observed},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, SharedBatch},
    interchange::{
        asc::{AscReader, AscWriter, AscWriterOptions},
        blf::{BlfReader, BlfWriter, BlfWriterOptions},
        csv::CsvWriter,
        mdf4::{Mdf4Reader, Mdf4Writer, Mdf4WriterOptions},
        TimeOrigin,
    },
    recording::{
        pcapng::{PcapNgClock, PcapNgInterface, PcapNgWriter},
        reader::PcapNgReader,
        Recorder, RecordingPhase,
    },
    session::{
        provider::{CaptureProviders, ProviderDescriptor, ProviderId, StartedProvider, Transport},
        FlushClock, SessionConfig,
    },
    time::{ClockDomainId, TimestampResolution},
    trace_history::{HistoryLimits, PageRequest, TraceHistory},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

mod canopen_cli;
mod j1939_cli;
mod message_timing_cli;
mod plugin_cli;
mod project_cli;
mod recovery_cli;
mod replay_cli;
mod service_cli;

const SOURCE: SourceId = SourceId::new(1);
const DBC_SOURCE: DbcSourceId = DbcSourceId::new(1);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
// The offline fixture must also flush and sync its file to durable storage.
// Keep that bounded I/O budget separate from the capture response deadline.
const RECORD_FINALIZE_TIMEOUT: Duration = Duration::from_secs(10);
type CaptureStatus = std::sync::Arc<canexus_core::session::SessionStatus>;
type CaptureResult = (TraceHistory<CanFrame>, CaptureStatus);
const HELP: &str = "CANexus-Studio headless tools\n\nUsage:\n  canexus-cli                  Show the bootstrap status\n  canexus-cli virtual-trace    Capture and print the bundled virtual CAN trace\n    [--channel N] [--format classic|fd] [--direction rx|tx]\n    Filters apply only to displayed rows; capture counts remain unfiltered.\n  canexus-cli capture-providers [--include-synthetic-ethernet]\n    List built-in capture fixture capabilities without starting a provider or probing devices.\n  canexus-cli virtual-signals <DBC_FILE> <CHANNEL>\n    Import a UTF-8 or Windows-1252 DBC file (maximum 16 MiB) and decode the bundled virtual capture\n    for the selected channel. No matching messages produce a header-only table.\n  canexus-cli virtual-record <PCAPNG_FILE>\n    Capture the bundled virtual trace and write a new PCAPNG file. Existing files are never overwritten.\n    The fixture clock maps tick 0 to Unix epoch; errors may leave incomplete output at this path.\n  canexus-cli convert <INPUT> <OUTPUT>\n    Convert a CAN/CAN FD log by file extension, streaming. Input: .pcapng, .asc, .blf or .mf4.\n    Output: .asc, .blf, .mf4 or .csv (PCAPNG output is not supported: its interface table must be\n    known before the first frame). Existing outputs are never overwritten; a failed\n    conversion removes its partial output. Counts and skipped lines go to stderr.\n    PCAPNG input is rebased to start at 0 s; ASC, BLF and MF4 input keep their own times.\n    MF4 is ASAM MDF 4.1 with the CAN_DataFrame bus-logging convention (no compression).\n  canexus-cli replay <INPUT> [--speed X | --max] [--range START_S END_S] [--loop N]\n    [--channel-map FILE_CH=VIRT_CH ...] [--output FILE] [--mdf4-index-cache FILE.cnxmfi] [--json]\n    Replay a .pcapng file, recording directory, .asc, .blf or .mf4 as a paced virtual stream.\n    Native MDF4 directories must be committed and time-ordered. Optional .cnxmfi index cache outside the run.\n    No bus or hardware transmission. --output FILE (.asc/.csv/.blf/.mf4, never overwritten)\n    receives the paced frames with source timestamps unchanged (loops repeat them). Speed 0.1..100 (default 1); --max is unthrottled. Range seconds are\n    relative to the first frame; --loop N plays N iterations. Summary on stderr, --json on stdout.\n    Exit 0: ok; 1: runtime error; 2: usage error.\n  canexus-cli recording-inspect <PCAPNG_FILE>\n    Check a native CANexus PCAPNG file; clean structure is not proof of finalization.\n  canexus-cli recording-inspect-run <DIRECTORY>\n    Reconcile a stopped rolling recording directory and its completion marker.\n  canexus-cli recording-recover <SOURCE_FILE> <NEW_FILE>\n    Recover a validated packet prefix without altering the source or overwriting files.\n  canexus-cli recording-inspect-mdf4-run <DIRECTORY>\n    Reconcile a stopped native MDF4 run, including pending and damaged segments.\n  canexus-cli recording-inspect-mdf4 <UNFINALIZED_FILE>\n    Check the record prefix of a stopped native unfinalized CANexus MDF4 file.\n  canexus-cli recording-recover-mdf4 <UNFINALIZED_FILE> <NEW_FILE>\n    Finalize a salvaged prefix in a new MF4 file; never alter the source.\n  canexus-cli plugins check <PATH_TO_CANEXUS_TOML> --root <ABSOLUTE_DIRECTORY> [--root <DIRECTORY> ...] [--trust-store <ABSOLUTE_FILE>] [--verify-integrity]\n    Check declared plugin metadata and local approval; optionally verify artifact digests.\n  canexus-cli plugins inspect <ABSOLUTE_PACKAGE_DIRECTORY>\n    Inspect package metadata and verify all declared artifact digests; never load native code.\n  canexus-cli project check <PATH_TO_CANEXUS_TOML> [--strict]\n    Load a project file and report diagnostics and resolved resources on stdout.\n    Also reports personal files that were added to Git, if Git is installed.\n    --strict: a warning gives exit code 1, too, for CI and Git hooks.\n    A relative path is resolved against the current directory (only the argument;\n    project resources are always resolved against the project file). Exit 0: no error\n    diagnostics; 1: error diagnostics present; 2: load failure or usage error.\n  canexus-cli project channels <PATH_TO_CANEXUS_TOML> --map-store <FILE>\n    Print local channel mapping states (mapped, unmapped, stale-mapping, ambiguous) from the\n    per-user store. Read-only; no device is ever chosen for an unmapped channel.\n    Exit 0: all channels mapped; 1: any unmapped, stale or ambiguous; 2: load failure.\n  canexus-cli service demo\n    Drive a virtual fixture through the application service as a CLI client: start capture,\n    arm one virtual endpoint, transmit, query the trace, disarm and show the refused transmit.\n    No bus or device is touched; arming is never persisted. Exit 0: ok; 1: runtime error; 2: usage error.\n  canexus-cli canopen --help   EDS/DCF inspection, PDO decoding and virtual SDO tools\n  canexus-cli j1939 --help     Passive offline PGN, NAME, DTC and DBC analysis\n  canexus-cli message-timing --help   Offline message timing and jitter statistics\n  canexus-cli --help           Show this help\n";

const PROVENANCE_HELP: &str = "  canexus-cli recording-salvage-mdf4-provenance <COMPANION> <NEW_ARTIFACT>\n    Validate and salvage a complete companion prefix into a distinct .salvaged.cnxp artifact;\n    never alter the source or claim run completion.\n";

fn main() -> ExitCode {
    let arguments: Vec<OsString> = env::args_os().skip(1).collect();
    if arguments
        .first()
        .is_some_and(|first| first == "message-timing")
    {
        let rest: Result<Vec<String>, ()> = arguments[1..]
            .iter()
            .map(|argument| argument.to_str().map(str::to_owned).ok_or(()))
            .collect();
        return match rest {
            Ok(rest) => message_timing_cli::run(&rest),
            Err(()) => {
                eprintln!("message-timing: arguments must be valid Unicode");
                ExitCode::from(2)
            }
        };
    }
    if arguments.first().is_some_and(|first| first == "j1939") {
        return j1939_cli::run(&arguments[1..]);
    }
    if arguments.first().is_some_and(|first| first == "canopen") {
        return canopen_cli::run(&arguments[1..]);
    }
    if arguments.first().is_some_and(|first| first == "plugins") {
        return plugin_cli::run(&arguments[1..]);
    }
    if arguments.first().is_some_and(|first| first == "project") {
        return project_cli::run(&arguments[1..], HELP);
    }
    if arguments.first().is_some_and(|first| first == "service") {
        let rest: Result<Vec<String>, ()> = arguments[1..]
            .iter()
            .map(|argument| argument.to_str().map(str::to_owned).ok_or(()))
            .collect();
        return match rest {
            Ok(rest) => service_cli::run(&rest, HELP),
            Err(()) => {
                eprintln!("canexus-cli: arguments must be valid Unicode\n\n{HELP}");
                ExitCode::from(2)
            }
        };
    }
    if arguments.first().is_some_and(|first| first == "replay") {
        return replay_cli::run(&arguments[1..]);
    }
    match run(arguments.into_iter()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("canexus-cli: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(arguments: impl Iterator<Item = OsString>) -> Result<(), String> {
    let arguments = arguments
        .map(|argument| {
            argument
                .into_string()
                .map_err(|_| format!("arguments must be valid Unicode\n\n{HELP}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    match arguments.as_slice() {
        [] => {
            println!("CANexus-Studio bootstrap (source 0)");
            Ok(())
        }
        [command] if command == "--help" || command == "-h" => {
            print!("{HELP}{PROVENANCE_HELP}");
            Ok(())
        }
        [command, options @ ..] if command == "virtual-trace" => {
            virtual_trace(TraceFilter::parse(options)?)
        }
        [command] if command == "capture-providers" => capture_providers(false),
        [command, option]
            if command == "capture-providers" && option == "--include-synthetic-ethernet" =>
        {
            capture_providers(true)
        }
        [command, ..] if command == "capture-providers" => Err(format!(
            "invalid arguments for `capture-providers`\n\n{HELP}"
        )),
        [command, path, channel] if command == "virtual-signals" => {
            let channel = channel
                .parse::<u32>()
                .map_err(|_| format!("invalid channel `{channel}`\n\n{HELP}"))?;
            virtual_signals(path, ChannelId::new(channel))
        }
        [command, path] if command == "virtual-record" => virtual_record(path),
        [command, path] if command == "recording-inspect" => recovery_cli::inspect(path),
        [command, path] if command == "recording-inspect-run" => recovery_cli::inspect_run(path),
        [command, source, destination] if command == "recording-recover" => {
            recovery_cli::recover(source, destination)
        }
        [command, path] if command == "recording-inspect-mdf4-run" => {
            recovery_cli::inspect_mdf4_run(path)
        }
        [command, path] if command == "recording-inspect-mdf4" => recovery_cli::inspect_mdf4(path),
        [command, source, destination] if command == "recording-recover-mdf4" => {
            recovery_cli::recover_mdf4(source, destination)
        }
        [command, source, destination] if command == "recording-salvage-mdf4-provenance" => {
            recovery_cli::salvage_mdf4_provenance(source, destination)
        }
        [command, ..]
            if matches!(
                command.as_str(),
                "recording-inspect"
                    | "recording-inspect-run"
                    | "recording-recover"
                    | "recording-inspect-mdf4-run"
                    | "recording-inspect-mdf4"
                    | "recording-recover-mdf4"
                    | "recording-salvage-mdf4-provenance"
            ) =>
        {
            Err(format!("invalid arguments for `{command}`\n\n{HELP}"))
        }
        [command, input, output] if command == "convert" => convert(input, output),
        [command, ..] if command == "convert" => Err(format!(
            "convert requires an input and an output path\n\n{HELP}"
        )),
        [command, ..] if command == "virtual-record" => Err(format!(
            "virtual-record requires a PCAPNG output path\n\n{HELP}"
        )),
        [command, ..] if command == "virtual-signals" => Err(format!(
            "virtual-signals requires a DBC file and channel\n\n{HELP}"
        )),
        [command, trailing @ ..] if command == "--help" || command == "-h" => {
            Err(format!("unexpected argument `{}`\n\n{HELP}", trailing[0]))
        }
        [command, ..] => Err(format!("unknown command `{command}`\n\n{HELP}")),
    }
}

fn capture_providers(include_synthetic_ethernet: bool) -> Result<(), String> {
    // Discovery uses the same service as capture, with only read permission.
    // These limits are never used to allocate a capture session.
    let config = SessionConfig {
        ingest: IngestConfig::new(1, 1, 1)
            .map_err(|error| format!("Invalid discovery limits: {error:?}"))?,
        flush_after: Duration::from_millis(1),
        stop_grace: Duration::ZERO,
        clock: FlushClock::Manual,
    };
    let mut service = AppService::new(
        CaptureProviders::new(include_synthetic_ethernet),
        config,
        BatchBudget::new(1),
    );
    let project = service
        .open_project(&[SOURCE])
        .map_err(|error| format!("Cannot bind discovery project: {error:?}"))?;
    let client = service
        .connect(
            project,
            Origin::Cli,
            Instant::now() + Duration::from_secs(60),
        )
        .map_err(|error| format!("Cannot bind discovery client: {error:?}"))?;
    service
        .grant(client, Scope::Project(project), Permission::Discover)
        .map_err(|error| format!("Cannot authorize provider discovery: {error:?}"))?;
    let Reply::Providers(providers) = service
        .dispatch(client, SERVICE_VERSION, Command::Discover(project))
        .map_err(|error| format!("Cannot discover capture providers: {error:?}"))?
    else {
        return Err("Unexpected provider discovery reply".into());
    };
    println!("provider\ttransport\tcontract_version\tcapture\tphysical_transmit\tphysical_device\tsynthetic_timestamps\tloss_reporting");
    for descriptor in providers {
        print_provider(descriptor);
    }
    Ok(())
}

fn print_provider(descriptor: ProviderDescriptor) {
    println!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        provider_name(descriptor.id),
        transport_name(descriptor.transport),
        descriptor.contract_version,
        descriptor.capture,
        descriptor.transmit,
        descriptor.physical_device,
        descriptor.synthetic_timestamps,
        descriptor.loss_reporting,
    );
}

const fn provider_name(id: ProviderId) -> &'static str {
    match id {
        ProviderId::VirtualCan => "virtual-can",
        ProviderId::SyntheticEthernet => "synthetic-ethernet",
    }
}

const fn transport_name(transport: Transport) -> &'static str {
    match transport {
        Transport::Can => "can",
        Transport::Ethernet => "ethernet",
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TraceFilter {
    channel: Option<ChannelId>,
    format: Option<CanFormat>,
    direction: Option<EventDirection>,
}

impl TraceFilter {
    fn parse(options: &[String]) -> Result<Self, String> {
        let mut filter = Self::default();
        let mut arguments = options.iter();
        while let Some(option) = arguments.next() {
            let already_set = match option.as_str() {
                "--channel" => filter.channel.is_some(),
                "--format" => filter.format.is_some(),
                "--direction" => filter.direction.is_some(),
                _ => return Err(format!("unexpected argument `{option}`\n\n{HELP}")),
            };
            if already_set {
                return Err(format!("duplicate option `{option}`\n\n{HELP}"));
            }
            let value = arguments
                .next()
                .ok_or_else(|| format!("missing value for `{option}`\n\n{HELP}"))?;
            match option.as_str() {
                "--channel" => {
                    let channel = value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid channel `{value}`\n\n{HELP}"))?;
                    filter.channel = Some(ChannelId::new(channel));
                }
                "--format" => {
                    filter.format = Some(match value.as_str() {
                        "classic" => CanFormat::Classic,
                        "fd" => CanFormat::Fd,
                        _ => return Err(format!("invalid format `{value}`\n\n{HELP}")),
                    });
                }
                "--direction" => {
                    filter.direction = Some(match value.as_str() {
                        "rx" => EventDirection::Rx,
                        "tx" => EventDirection::Tx,
                        _ => return Err(format!("invalid direction `{value}`\n\n{HELP}")),
                    });
                }
                _ => unreachable!("option was validated before reading its value"),
            }
        }
        Ok(filter)
    }

    fn matches(self, event: &Observed<CanFrame>) -> bool {
        self.channel.is_none_or(|value| value == event.channel)
            && self
                .format
                .is_none_or(|value| value == event.value.flags().format)
            && self.direction.is_none_or(|value| value == event.direction)
    }
}

fn virtual_trace(filter: TraceFilter) -> Result<(), String> {
    let (history, status) = capture_virtual()?;
    print_virtual_trace(&history, &status, filter)
}

fn capture_virtual() -> Result<CaptureResult, String> {
    let (batch, status) = capture_virtual_batch()?;
    let fixtures = fixtures::mixed_classic_fd();
    let mut history = TraceHistory::new(
        SOURCE,
        HistoryLimits::new(
            size_of::<canexus_core::event::Observed<CanFrame>>() * fixtures.len(),
            1,
            fixtures.len(),
        )
        .map_err(|error| format!("Invalid Trace limits: {error:?}"))?,
    );
    history
        .append(batch)
        .map_err(|error| format!("Cannot retain capture batch: {error:?}"))?;
    if history.stats().retained_events != fixtures.len() {
        return Err("Capture, delivery, and retained Trace counts do not match".into());
    }
    Ok((history, status))
}

fn capture_virtual_batch() -> Result<(SharedBatch<CanFrame>, CaptureStatus), String> {
    let fixtures = fixtures::mixed_classic_fd();
    let ingest = IngestConfig::new(fixtures.len(), 2, 1)
        .map_err(|error| format!("Invalid capture limits: {error:?}"))?;
    let config = SessionConfig {
        ingest,
        flush_after: Duration::from_millis(1),
        stop_grace: CAPTURE_TIMEOUT,
        clock: FlushClock::Manual,
    };
    let budget_bytes = BoundedIngest::<CanFrame>::batch_bytes(ingest)
        .map_err(|error| format!("Invalid batch size: {error:?}"))?;
    let mut service = AppService::new(
        CaptureProviders::new(false),
        config,
        BatchBudget::new(budget_bytes),
    );
    let project = service
        .open_project(&[SOURCE])
        .map_err(|error| format!("Cannot open fixture project: {error:?}"))?;
    let client = service
        .connect(
            project,
            Origin::Cli,
            Instant::now() + Duration::from_secs(60),
        )
        .map_err(|error| format!("Cannot bind CLI client: {error:?}"))?;
    service
        .grant(
            client,
            Scope::Project(project),
            Permission::StartCapture(ProviderId::VirtualCan),
        )
        .map_err(|error| format!("Cannot authorize fixture capture: {error:?}"))?;
    let Reply::Started(handle) = service
        .dispatch(
            client,
            SERVICE_VERSION,
            Command::StartCapture {
                project,
                provider: ProviderId::VirtualCan,
            },
        )
        .map_err(|error| format!("Cannot start virtual capture: {error:?}"))?
    else {
        return Err("Cannot start virtual capture: unexpected service reply".into());
    };
    service
        .grant(client, Scope::Session(handle), Permission::StopCapture)
        .map_err(|error| format!("Cannot authorize fixture stop: {error:?}"))?;
    let Some(StartedProvider::Can(session)) = service.capture(handle) else {
        return Err("Cannot start virtual capture: unexpected transport".into());
    };
    let receiver = session
        .subscribe(SOURCE, 1)
        .map_err(|error| format!("Cannot subscribe to virtual capture: {error:?}"))?;
    let mut adapter = VirtualCanAdapter::new(
        SOURCE,
        ClockDomainId::new(1),
        TimestampResolution::new(1_000, 1)
            .ok_or_else(|| "Invalid fixture timestamp resolution".to_string())?,
        &fixtures,
    )
    .map_err(|error| format!("Invalid virtual CAN fixture: {error:?}"))?;
    adapter
        .start()
        .map_err(|error| format!("Cannot start virtual CAN fixture: {error:?}"))?;

    let input = session.input();
    for fixture in fixtures {
        if !input
            .poll_virtual(input.generation(), &mut adapter, fixture.at_tick)
            .map_err(|error| format!("Virtual capture failed: {error:?}"))?
        {
            return Err(format!(
                "Virtual fixture at tick {} produced no observation",
                fixture.at_tick
            ));
        }
    }
    let final_tick = adapter.now_ticks();
    if input
        .poll_virtual(input.generation(), &mut adapter, final_tick)
        .map_err(|error| format!("Virtual capture failed: {error:?}"))?
    {
        return Err("Virtual fixture produced more observations than expected".into());
    }
    adapter
        .stop()
        .map_err(|error| format!("Cannot stop virtual CAN fixture: {error:?}"))?;

    let delivery = receiver
        .recv_timeout(CAPTURE_TIMEOUT)
        .map_err(|error| format!("Capture delivery failed: {error}"))?;
    let Reply::Stopped(status) = service
        .dispatch(client, SERVICE_VERSION, Command::StopCapture(handle))
        .map_err(|error| format!("Cannot stop virtual capture: {error:?}"))?
    else {
        return Err("Cannot stop virtual capture: unexpected service reply".into());
    };
    if status.incomplete_delivery {
        return Err("Capture ended with incomplete receiver delivery".into());
    }
    let subscription = status
        .subscriptions
        .first()
        .ok_or_else(|| "Capture receiver status is unavailable".to_string())?;
    if subscription.overflow_events != 0 || subscription.discarded_events != 0 {
        return Err(format!(
            "Capture reported {} overflow and {} discarded events",
            subscription.overflow_events, subscription.discarded_events
        ));
    }
    let source = status
        .sources
        .first()
        .ok_or_else(|| "Capture source status is unavailable".to_string())?;
    if source.ingest.accepted_events as usize != fixtures.len()
        || subscription.received_events as usize != fixtures.len()
    {
        return Err("Capture and delivery counts do not match".into());
    }

    Ok((delivery.batch, status))
}

fn virtual_record(path: &str) -> Result<(), String> {
    let (batch, _) = capture_virtual_batch()?;
    let interfaces = recording_interfaces(&batch)?;
    let writer = PcapNgWriter::create_new(std::path::Path::new(path), &interfaces)
        .map_err(|error| format!("cannot create recording `{path}`: {error}"))?;
    let mut recorder = Recorder::start(writer, 1, batch.len()).map_err(|error| {
        format!("recording `{path}` incomplete: cannot start recorder: {error}")
    })?;
    let expected = batch.len() as u64;
    recorder
        .try_submit(batch)
        .map_err(|error| format!("recording `{path}` incomplete during submission: {error:?}"))?;
    let status = recorder.finish(RECORD_FINALIZE_TIMEOUT);
    if status.phase != RecordingPhase::Complete || status.written_events != expected {
        return Err(format!(
            "recording `{path}` incomplete: phase={:?}, written={} of {expected}",
            status.phase, status.written_events
        ));
    }
    println!("complete\tpath={path}\twritten={}", status.written_events);
    Ok(())
}

fn recording_interfaces(batch: &SharedBatch<CanFrame>) -> Result<Vec<PcapNgInterface>, String> {
    let first = batch
        .events()
        .first()
        .ok_or("virtual capture batch is empty")?;
    let clock = PcapNgClock {
        domain: first.timestamp.domain,
        resolution: first.timestamp.resolution,
        anchor_ticks: 0,
        anchor_unix_ns: 0,
    };
    let mut channels = batch
        .events()
        .iter()
        .map(|event| event.channel)
        .collect::<Vec<_>>();
    channels.sort_unstable_by_key(|channel| channel.get());
    channels.dedup_by_key(|channel| channel.get());
    Ok(channels
        .into_iter()
        .map(|channel| PcapNgInterface {
            source: SOURCE,
            channel,
            clock,
        })
        .collect())
}

fn print_virtual_trace(
    history: &TraceHistory<CanFrame>,
    status: &canexus_core::session::SessionStatus,
    filter: TraceFilter,
) -> Result<(), String> {
    let fixtures = fixtures::mixed_classic_fd();
    let source = status
        .sources
        .first()
        .ok_or_else(|| "Capture source status is unavailable".to_string())?;
    let subscription = status
        .subscriptions
        .first()
        .ok_or_else(|| "Capture receiver status is unavailable".to_string())?;
    let page = history
        .page_with(
            PageRequest {
                cursor: None,
                limit: fixtures.len(),
            },
            |event| filter.matches(event),
        )
        .map_err(|error| format!("Cannot query Trace history: {error:?}"))?;
    let format_name = |format| match format {
        CanFormat::Classic => "classic",
        CanFormat::Fd => "fd",
    };
    println!("seq\ttick_us\tchannel\tdirection\tid\tformat\tflags\tdlc\tdata");
    let matched = page.rows.len();
    for event in page.rows {
        let id = event.value.id();
        let id_width = if id.is_extended() { 8 } else { 3 };
        let data = event
            .value
            .data()
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join(" ");
        let direction = match event.direction {
            EventDirection::Rx => "rx",
            EventDirection::Tx => "tx",
        };
        let frame_flags = event.value.flags();
        let mut flag_names = Vec::with_capacity(3);
        if frame_flags.remote {
            flag_names.push("rtr");
        }
        if frame_flags.bit_rate_switch {
            flag_names.push("brs");
        }
        if frame_flags.error_state_indicator {
            flag_names.push("esi");
        }
        let flags = if flag_names.is_empty() {
            "-".to_string()
        } else {
            flag_names.join("|")
        };
        println!(
            "{}\t{}\t{}\t{}\t{:0id_width$X}\t{}\t{}\t{}\t{}",
            event.id.sequence,
            event.timestamp.ticks,
            event.channel.get(),
            direction,
            id.raw(),
            format_name(frame_flags.format),
            flags,
            event.value.dlc(),
            data
        );
    }
    println!(
        "summary\taccepted={}\treceived={}\tretained={}\tdropped={}\tevicted={}",
        source.ingest.accepted_events,
        subscription.received_events,
        history.stats().retained_events,
        subscription.overflow_events + subscription.discarded_events,
        history.stats().evicted_events
    );
    if filter != TraceFilter::default() {
        println!("selection\tmatched={matched}");
    }
    Ok(())
}

fn virtual_signals(path: &str, channel: ChannelId) -> Result<(), String> {
    let dbc = read_dbc(path)?;
    let channel_catalog = DbcChannel {
        source: SOURCE,
        channel,
    };
    let import = import_dbc(DBC_SOURCE, true, &dbc)
        .map_err(|error| format!("DBC import failed: {}", format_dbc_error(error)))?;
    let error_count = import
        .diagnostics
        .iter()
        .filter(|d| d.severity == DbcSeverity::Error)
        .count();
    for diagnostic in &import.diagnostics {
        eprintln!(
            "dbc {}: line {}: {:?} message={:?} signal={:?}",
            match diagnostic.severity {
                DbcSeverity::Warning => "warning",
                _ => "error",
            },
            diagnostic.line,
            diagnostic.kind,
            diagnostic.message.map(format_can_id),
            diagnostic.signal
        );
    }
    let source = import.source;
    let catalog = DbcCatalog::new(channel_catalog, vec![source])
        .map_err(|error| format!("DBC catalog failed: {error:?}"))?;
    let (history, _) = capture_virtual()?;
    let page = history
        .page_with(
            PageRequest {
                cursor: None,
                limit: history.stats().retained_events,
            },
            |_| true,
        )
        .map_err(|error| format!("Cannot query Trace history: {error:?}"))?;

    let mut rows = Vec::new();
    for event in page
        .rows
        .into_iter()
        .filter(|event| event.channel == channel)
    {
        for interpretation in catalog.interpretations(event) {
            let decoded = interpretation
                .definition
                .decode_signals(&event.value)
                .map_err(|error| {
                    format!(
                        "signal decode failed for event {}:{} message `{}`: {error:?}",
                        event.id.source.get(),
                        event.id.sequence,
                        interpretation.definition.name
                    )
                })?;
            for outcome in decoded {
                // A signal that cannot be decoded is marked unavailable and
                // does not hide the other signals of the frame.
                let (raw, physical) = match outcome.result {
                    Ok(value) => (format_raw(value.raw), value.physical.to_string()),
                    Err(error) => (format!("unavailable:{error:?}"), "nan".to_owned()),
                };
                rows.push(format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    event.id.source.get(),
                    event.id.sequence,
                    event.channel.get(),
                    format_can_id(interpretation.can_id),
                    escape_tsv(&interpretation.definition.name),
                    escape_tsv(&outcome.signal.name),
                    raw,
                    physical,
                    escape_tsv(&outcome.signal.unit)
                ));
            }
        }
    }
    println!("event_source\tevent_seq\tchannel\tframe_id\tmessage\tsignal\traw\tphysical\tunit");
    for row in rows {
        println!("{row}");
    }
    if error_count > 0 {
        return Err(format!(
            "DBC import reported {error_count} error diagnostic(s); affected definitions were excluded"
        ));
    }
    Ok(())
}

fn read_dbc(path: &str) -> Result<String, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("cannot read DBC file `{path}`: {error}"))?;
    if !metadata.is_file() {
        return Err(format!(
            "cannot read DBC file `{path}`: expected a regular file"
        ));
    }
    let file =
        File::open(path).map_err(|error| format!("cannot read DBC file `{path}`: {error}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_DBC_TEXT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read DBC file `{path}`: {error}"))?;
    if bytes.len() > MAX_DBC_TEXT_BYTES {
        return Err(format!(
            "cannot read DBC file `{path}`: exceeds the {} MiB input limit",
            MAX_DBC_TEXT_BYTES / (1024 * 1024)
        ));
    }
    let (text, lossy) = decode_dbc_text(bytes);
    if lossy {
        eprintln!("DBC file `{path}`: unknown text encoding, some characters replaced");
    }
    Ok(text)
}

fn format_dbc_error(error: DbcImportError) -> String {
    format!("line {}: {:?}", error.line, error.kind)
}

fn format_raw(value: canexus_core::dbc::signal::DbcSignalRaw) -> String {
    use canexus_core::dbc::signal::{DbcRawValue, DbcSignalRaw};
    match value {
        DbcSignalRaw::Integer(DbcRawValue::Unsigned(value)) => value.to_string(),
        DbcSignalRaw::Integer(DbcRawValue::Signed(value)) => value.to_string(),
        DbcSignalRaw::Float(value) => value.to_string(),
    }
}

fn format_can_id(id: canexus_core::can::CanId) -> String {
    let width = if id.is_extended() { 8 } else { 3 };
    format!("{:0width$X}", id.raw())
}

fn escape_tsv(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\t' => escaped.push_str("\\t"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogFormat {
    Pcapng,
    Asc,
    Blf,
    Mdf4,
    Csv,
}

fn log_format(path: &str) -> Option<LogFormat> {
    let extension = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    match extension.as_str() {
        "pcapng" => Some(LogFormat::Pcapng),
        "asc" => Some(LogFormat::Asc),
        "blf" => Some(LogFormat::Blf),
        "mf4" => Some(LogFormat::Mdf4),
        "csv" => Some(LogFormat::Csv),
        _ => None,
    }
}

enum FrameSource {
    Pcapng(Box<PcapNgReader<BufReader<File>>>, u64),
    Asc(Box<AscReader<BufReader<File>>>),
    Blf(Box<BlfReader<BufReader<File>>>),
    Mdf4(Box<Mdf4Reader<BufReader<File>>>),
}

impl FrameSource {
    fn next(&mut self) -> Result<Option<Observed<CanFrame>>, String> {
        match self {
            Self::Pcapng(reader, invalid_packets) => loop {
                match reader.next_frame() {
                    Ok(frame) => return Ok(frame.map(|frame| frame.observed)),
                    Err(error) if !error.is_fatal() => *invalid_packets += 1,
                    Err(error) => return Err(error.to_string()),
                }
            },
            Self::Asc(reader) => reader.next_frame().map_err(|error| error.to_string()),
            Self::Blf(reader) => reader.next_frame().map_err(|error| error.to_string()),
            Self::Mdf4(reader) => reader.next_frame().map_err(|error| error.to_string()),
        }
    }

    /// Items the reader skipped or could not decode so far.
    fn skipped_items(&self) -> u64 {
        match self {
            Self::Pcapng(reader, invalid_packets) => {
                *invalid_packets + reader.stats().unsupported_packets
            }
            Self::Asc(reader) => reader.stats().skipped_lines,
            Self::Blf(reader) => reader.stats().skipped_objects,
            Self::Mdf4(reader) => reader.stats().skipped_groups + reader.stats().skipped_records,
        }
    }

    fn report(&self, label: &str) {
        match self {
            Self::Pcapng(reader, invalid_packets) => {
                let stats = reader.stats();
                eprintln!(
                    "{label}: pcapng skipped_blocks={} unsupported_packets={} invalid_packets={invalid_packets}",
                    stats.skipped_blocks, stats.unsupported_packets
                );
            }
            Self::Asc(reader) => {
                let stats = reader.stats();
                eprintln!(
                    "{label}: asc lines={} skipped_lines={}",
                    stats.lines, stats.skipped_lines
                );
                for skipped in &stats.diagnostics {
                    eprintln!("{label}: skipped line {}: {}", skipped.line, skipped.reason);
                }
                if stats.skipped_lines > stats.diagnostics.len() as u64 {
                    eprintln!(
                        "{label}: {} further skipped lines not listed",
                        stats.skipped_lines - stats.diagnostics.len() as u64
                    );
                }
            }
            Self::Blf(reader) => {
                let stats = reader.stats();
                eprintln!(
                    "{label}: blf containers={} objects={} skipped_objects={}",
                    stats.containers, stats.objects, stats.skipped_objects
                );
                for skipped in &stats.diagnostics {
                    eprintln!(
                        "{label}: skipped object {} (type {}, container at offset {}): {}",
                        skipped.index, skipped.object_type, skipped.offset, skipped.reason
                    );
                }
                if stats.skipped_objects > stats.diagnostics.len() as u64 {
                    eprintln!(
                        "{label}: {} further skipped objects not listed",
                        stats.skipped_objects - stats.diagnostics.len() as u64
                    );
                }
            }
            Self::Mdf4(reader) => {
                let stats = reader.stats();
                eprintln!(
                    "{label}: mf4 data_groups={} channel_groups={} skipped_groups={} skipped_records={}",
                    stats.data_groups,
                    stats.channel_groups,
                    stats.skipped_groups,
                    stats.skipped_records
                );
                for skipped in &stats.group_diagnostics {
                    eprintln!(
                        "{label}: skipped channel group at offset {} ({} records): {}",
                        skipped.offset, skipped.records, skipped.reason
                    );
                }
                for skipped in &stats.record_diagnostics {
                    eprintln!(
                        "{label}: skipped record {} (channel group at offset {}): {}",
                        skipped.index, skipped.offset, skipped.reason
                    );
                }
                if stats.skipped_groups > stats.group_diagnostics.len() as u64 {
                    eprintln!(
                        "{label}: {} further skipped groups not listed",
                        stats.skipped_groups - stats.group_diagnostics.len() as u64
                    );
                }
                if stats.skipped_records > stats.record_diagnostics.len() as u64 {
                    eprintln!(
                        "{label}: {} further skipped records not listed",
                        stats.skipped_records - stats.record_diagnostics.len() as u64
                    );
                }
            }
        }
    }
}

enum FrameSink {
    Asc(AscWriter<BufWriter<File>>),
    Blf(BlfWriter<BufWriter<File>>),
    Mdf4(Mdf4Writer<BufWriter<File>>),
    Csv(CsvWriter<BufWriter<File>>),
}

impl FrameSink {
    fn write(&mut self, event: &Observed<CanFrame>) -> std::io::Result<()> {
        match self {
            Self::Asc(writer) => writer.write_frame(event),
            Self::Blf(writer) => writer.write_frame(event),
            Self::Mdf4(writer) => writer.write_frame(event),
            Self::Csv(writer) => writer.write_frame(event),
        }
    }

    fn finish(self) -> std::io::Result<()> {
        match self {
            Self::Asc(writer) => writer.finish()?,
            Self::Blf(writer) => writer.finish()?,
            Self::Mdf4(writer) => writer.finish()?,
            Self::Csv(writer) => writer.finish()?,
        }
        .into_inner()
        .map_err(|error| error.into_error())?
        .sync_all()
    }
}

fn open_frame_source(input: &str, format: LogFormat) -> Result<FrameSource, String> {
    let reader = BufReader::new(
        File::open(input).map_err(|error| format!("cannot read `{input}`: {error}"))?,
    );
    Ok(match format {
        LogFormat::Pcapng => FrameSource::Pcapng(Box::new(PcapNgReader::new(reader)), 0),
        LogFormat::Blf => FrameSource::Blf(Box::new(
            BlfReader::new(reader).map_err(|error| format!("cannot read `{input}`: {error}"))?,
        )),
        LogFormat::Mdf4 => FrameSource::Mdf4(Box::new(
            Mdf4Reader::new(reader).map_err(|error| format!("cannot read `{input}`: {error}"))?,
        )),
        _ => FrameSource::Asc(Box::new(AscReader::new(reader))),
    })
}

fn convert(input: &str, output: &str) -> Result<(), String> {
    let input_format = match log_format(input) {
        Some(format @ (LogFormat::Pcapng | LogFormat::Asc | LogFormat::Blf | LogFormat::Mdf4)) => {
            format
        }
        _ => {
            return Err(format!(
                "unsupported input `{input}`: expected .pcapng, .asc, .blf or .mf4"
            ))
        }
    };
    let output_format = match log_format(output) {
        Some(format @ (LogFormat::Asc | LogFormat::Blf | LogFormat::Mdf4 | LogFormat::Csv)) => {
            format
        }
        Some(LogFormat::Pcapng) => {
            return Err(format!(
                "unsupported output `{output}`: PCAPNG output is not available for convert"
            ))
        }
        None => {
            return Err(format!(
                "unsupported output `{output}`: expected .asc, .blf, .mf4 or .csv"
            ))
        }
    };
    let mut source = open_frame_source(input, input_format)?;
    let origin = if input_format == LogFormat::Pcapng {
        TimeOrigin::FirstFrame
    } else {
        TimeOrigin::Raw
    };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(|error| format!("cannot create `{output}`: {error}"))?;
    let result = convert_frames(&mut source, file, output_format, origin, input);
    source.report("convert");
    match result {
        Ok(frames) => {
            eprintln!("convert: complete frames={frames} output={output}");
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::remove_file(output);
            Err(format!("conversion of `{input}` failed: {error}"))
        }
    }
}

fn make_sink(file: File, format: LogFormat, origin: TimeOrigin) -> Result<FrameSink, String> {
    let io_error = |error: std::io::Error| format!("write failed: {error}");
    let out = BufWriter::new(file);
    Ok(match format {
        LogFormat::Asc => FrameSink::Asc(
            AscWriter::new(out, &AscWriterOptions { origin, date: None }).map_err(io_error)?,
        ),
        LogFormat::Blf => FrameSink::Blf(
            BlfWriter::new(
                out,
                &BlfWriterOptions {
                    origin,
                    ..BlfWriterOptions::default()
                },
            )
            .map_err(io_error)?,
        ),
        LogFormat::Mdf4 => FrameSink::Mdf4(
            Mdf4Writer::new(
                out,
                &Mdf4WriterOptions {
                    origin,
                    ..Mdf4WriterOptions::default()
                },
            )
            .map_err(io_error)?,
        ),
        _ => FrameSink::Csv(CsvWriter::new(out, origin).map_err(io_error)?),
    })
}

fn convert_frames(
    source: &mut FrameSource,
    file: File,
    format: LogFormat,
    origin: TimeOrigin,
    input: &str,
) -> Result<u64, String> {
    let io_error = |error: std::io::Error| format!("write failed: {error}");
    let mut sink = make_sink(file, format, origin)?;
    let mut frames = 0_u64;
    while let Some(event) = source.next()? {
        sink.write(&event).map_err(io_error)?;
        frames += 1;
    }
    if frames == 0 {
        return Err(format!("`{input}` contains no CAN frames"));
    }
    sink.finish().map_err(io_error)?;
    Ok(frames)
}
