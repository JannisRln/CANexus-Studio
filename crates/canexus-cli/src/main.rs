use std::{env, ffi::OsString, mem::size_of, process::ExitCode, time::Duration};

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{ChannelId, EventDirection, Observed},
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{ClockDomainId, TimestampResolution},
    trace_history::{HistoryLimits, PageRequest, TraceHistory},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const SOURCE: SourceId = SourceId::new(1);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(2);
const HELP: &str = "CANexus-Studio headless tools\n\nUsage:\n  canexus-cli                  Show the bootstrap status\n  canexus-cli virtual-trace    Capture and print the bundled virtual CAN trace\n    [--channel N] [--format classic|fd] [--direction rx|tx]\n    Filters apply only to displayed rows; capture counts remain unfiltered.\n  canexus-cli --help           Show this help\n";

fn main() -> ExitCode {
    match run(env::args_os().skip(1)) {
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
            print!("{HELP}");
            Ok(())
        }
        [command, options @ ..] if command == "virtual-trace" => {
            virtual_trace(TraceFilter::parse(options)?)
        }
        [command, trailing @ ..] if command == "--help" || command == "-h" =>
        {
            Err(format!("unexpected argument `{}`\n\n{HELP}", trailing[0]))
        }
        [command, ..] => Err(format!("unknown command `{command}`\n\n{HELP}")),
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
    let session = CaptureSession::start(config, BatchBudget::new(budget_bytes), &[SOURCE])
        .map_err(|error| format!("Cannot start virtual capture: {error:?}"))?;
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
        .append(delivery.batch)
        .map_err(|error| format!("Cannot retain capture batch: {error:?}"))?;

    let status = session.stop();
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
        || history.stats().retained_events != fixtures.len()
    {
        return Err("Capture, delivery, and retained Trace counts do not match".into());
    }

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
