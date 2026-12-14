//! Streaming, read-only message timing analysis of a single selected stream.

use std::{process::ExitCode, time::Duration};

use canexus_core::{
    can::{CanFormat, CanId},
    dbc::{import::import_dbc, DbcSourceId},
    event::{ChannelId, EventDirection},
    statistics::{
        dbc_timing::{dbc_timing_configs, TimeoutPolicy},
        message_timing::{MessageKey, MessageTiming, MessageTimingMonitor, TimingConfig},
        traffic::TrafficChannel,
    },
    time::{EventTimestamp, TimestampQuality},
    SourceId,
};

use crate::{log_format, open_frame_source, LogFormat};

const HELP: &str = "message-timing LOG SOURCE CHANNEL ID standard|extended rx|tx classic|fd|remote [EXPECTED_MS [TIMEOUT_MS]]\n\
message-timing LOG SOURCE CHANNEL rx|tx --dbc DBC_FILE [--timeout-percent N | --timeout-ms N]\n\
    ID is hexadecimal (optional 0x prefix); SOURCE and CHANNEL are decimal.\n\
    With --dbc, every message with a valid GenMsgCycleTime is analysed with that\n\
    cycle time as expected period; the timeout is off unless chosen explicitly\n\
    (N percent of the cycle time, 100..=100000, or N ms for every message).\n\
    Payloads over 8 bytes select CAN FD, others classic data frames.\n\
    ASC/BLF/MDF4 imports use source 0 and zero-based channels.\n\
    Read-only observation statistics in nanoseconds. Exit 1 for skipped input,\n\
    clock discontinuity, no matching observations or reader errors; 2 for usage.\n";

struct Options<'a> {
    path: &'a str,
    route: TrafficChannel,
    /// Message names (DBC form only) and configurations.
    configs: Vec<(Option<String>, TimingConfig)>,
}

fn route(source: &str, channel: &str) -> Result<TrafficChannel, String> {
    Ok(TrafficChannel {
        source: SourceId::new(source.parse().map_err(|_| "invalid source")?),
        channel: ChannelId::new(channel.parse().map_err(|_| "invalid channel")?),
    })
}

fn positive(value: &str) -> Result<u64, String> {
    match value.parse::<u64>() {
        Ok(0) | Err(_) => Err("expected a positive integer".into()),
        Ok(value) => Ok(value),
    }
}

fn parse(args: &[String]) -> Result<Options<'_>, String> {
    if args.iter().any(|arg| arg == "--dbc") {
        parse_dbc(args)
    } else {
        parse_single(args)
    }
}

fn parse_dbc(args: &[String]) -> Result<Options<'_>, String> {
    let [path, source, channel, direction, flag, dbc, rest @ ..] = args else {
        return Err("missing arguments".into());
    };
    if flag != "--dbc" {
        return Err("expected --dbc after the direction".into());
    }
    let direction = match direction.as_str() {
        "rx" => EventDirection::Rx,
        "tx" => EventDirection::Tx,
        _ => return Err("invalid direction".into()),
    };
    let policy = match rest {
        [] => TimeoutPolicy::None,
        [flag, value] if flag == "--timeout-percent" => TimeoutPolicy::CycleMultiple {
            percent: u32::try_from(positive(value)?).map_err(|_| "percent out of range")?,
        },
        [flag, value] if flag == "--timeout-ms" => {
            TimeoutPolicy::Fixed(Duration::from_millis(positive(value)?))
        }
        _ => return Err("expected --timeout-percent N or --timeout-ms N".into()),
    };
    let route = route(source, channel)?;
    let text = crate::read_dbc(dbc)?;
    let import = import_dbc(DbcSourceId::new(1), true, &text)
        .map_err(|error| format!("DBC import failed at line {}: {:?}", error.line, error.kind))?;
    let entries = dbc_timing_configs(&import, route, direction, policy)
        .map_err(|error| format!("no timing configuration: {error:?}"))?;
    Ok(Options {
        path,
        route,
        configs: entries
            .into_iter()
            .map(|entry| (Some(entry.name), entry.config))
            .collect(),
    })
}

fn parse_single(args: &[String]) -> Result<Options<'_>, String> {
    let [path, source, channel, id, width, direction, format, rest @ ..] = args else {
        return Err("missing message identity arguments".into());
    };
    if rest.len() > 2 {
        return Err("too many arguments".into());
    }
    let raw = u32::from_str_radix(id.strip_prefix("0x").unwrap_or(id), 16)
        .map_err(|_| "invalid hexadecimal identifier")?;
    let id = match width.as_str() {
        "standard" => u16::try_from(raw).ok().and_then(CanId::standard),
        "extended" => CanId::extended(raw),
        _ => None,
    }
    .ok_or("invalid identifier or identifier width")?;
    let direction = match direction.as_str() {
        "rx" => EventDirection::Rx,
        "tx" => EventDirection::Tx,
        _ => return Err("invalid direction".into()),
    };
    let (format, remote) = match format.as_str() {
        "classic" => (CanFormat::Classic, false),
        "fd" => (CanFormat::Fd, false),
        "remote" => (CanFormat::Classic, true),
        _ => return Err("invalid frame format".into()),
    };
    let duration = |index: usize| -> Result<Option<Duration>, String> {
        rest.get(index)
            .map(|value| {
                let ms = value.parse::<u64>().map_err(|_| "invalid duration")?;
                if ms == 0 {
                    return Err("duration must be positive");
                }
                Ok(Duration::from_millis(ms))
            })
            .transpose()
            .map_err(str::to_owned)
    };
    let route = route(source, channel)?;
    Ok(Options {
        path,
        route,
        configs: vec![(
            None,
            TimingConfig {
                key: MessageKey {
                    channel: route,
                    id,
                    direction,
                    format,
                    remote,
                },
                expected_period: duration(0)?,
                timeout: duration(1)?,
            },
        )],
    })
}

fn execute(options: Options<'_>) -> Result<bool, String> {
    let format = match log_format(options.path) {
        Some(format @ (LogFormat::Pcapng | LogFormat::Asc | LogFormat::Blf | LogFormat::Mdf4)) => {
            format
        }
        _ => return Err("expected .pcapng, .asc, .blf or .mf4".into()),
    };
    if !std::fs::metadata(options.path)
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("recording must be a regular file".into());
    }
    let mut input = open_frame_source(options.path, format)?;
    let configs: Vec<TimingConfig> = options.configs.iter().map(|(_, config)| *config).collect();
    let mut monitor = MessageTimingMonitor::new(&configs).map_err(|error| format!("{error:?}"))?;
    let mut skipped = 0;
    let mut last_stamp: Option<EventTimestamp> = None;
    loop {
        let next = input.next()?;
        let current_skipped = input.skipped_items();
        if current_skipped != skipped {
            monitor.mark_gap();
            last_stamp = None;
            skipped = current_skipped;
        }
        let Some(event) = next else {
            break;
        };
        let route = options.route;
        if event.id.source != route.source || event.channel != route.channel {
            continue;
        }
        if event.timestamp.quality == TimestampQuality::Discontinuous
            || last_stamp.is_some_and(|last| {
                last.origin != event.timestamp.origin
                    || event
                        .timestamp
                        .delta_ticks(last)
                        .is_none_or(|delta| delta < 0)
            })
        {
            monitor.mark_gap();
        }
        monitor.observe(&event);
        last_stamp = Some(event.timestamp);
    }
    let rows = monitor.rows();
    if let [(None, _)] = options.configs.as_slice() {
        report_single(rows[0], skipped, last_stamp);
    } else {
        println!("messages={} skipped={skipped}", rows.len());
        for ((name, _), row) in options.configs.iter().zip(rows) {
            report_row(name.as_deref().unwrap_or(""), *row, last_stamp);
        }
    }
    input.report("message-timing");
    Ok(skipped == 0
        && rows.iter().all(|row| row.discontinuities == 0)
        && rows.iter().any(|row| row.observations > 0))
}

fn report_single(row: MessageTiming, skipped: u64, last_stamp: Option<EventTimestamp>) {
    println!(
        "observations={} discontinuities={} skipped={skipped}",
        row.observations, row.discontinuities
    );
    if let Some(periods) = row.periods {
        println!(
            "periods={} min_ns={} max_ns={} mean_ns={} jitter_stddev_ns={} jitter_peak_to_peak_ns={}",
            periods.count,
            periods.minimum_ns,
            periods.maximum_ns,
            periods.mean_ns,
            periods.jitter_stddev_ns(),
            periods.jitter_peak_to_peak_ns()
        );
    } else {
        println!("periods=0");
    }
    if let Some(error) = row.mean_error_ns() {
        println!("mean_error_ns={error}");
    }
    if let Some(stamp) = last_stamp {
        println!("timeout_at_last_route_frame={:?}", row.timeout_state(stamp));
    } else {
        println!("timeout_at_last_route_frame=Unknown");
    }
}

/// One line per DBC message: identity, expected period and statistics.
fn report_row(name: &str, row: MessageTiming, last_stamp: Option<EventTimestamp>) {
    let key = row.config.key;
    let ms = |value: Option<Duration>| {
        value.map_or_else(|| "-".to_owned(), |value| value.as_millis().to_string())
    };
    let mut line = format!(
        "message={name} id=0x{:X}{} format={:?} expected_ms={} timeout_ms={} observations={} discontinuities={}",
        key.id.raw(),
        if key.id.is_extended() { "x" } else { "" },
        key.format,
        ms(row.config.expected_period),
        ms(row.config.timeout),
        row.observations,
        row.discontinuities
    );
    if let Some(periods) = row.periods {
        line.push_str(&format!(
            " periods={} min_ns={} max_ns={} mean_ns={} jitter_stddev_ns={}",
            periods.count,
            periods.minimum_ns,
            periods.maximum_ns,
            periods.mean_ns,
            periods.jitter_stddev_ns()
        ));
    } else {
        line.push_str(" periods=0");
    }
    if let Some(error) = row.mean_error_ns() {
        line.push_str(&format!(" mean_error_ns={error}"));
    }
    let timeout = last_stamp.map_or_else(
        || "Unknown".to_owned(),
        |stamp| format!("{:?}", row.timeout_state(stamp)),
    );
    line.push_str(&format!(" timeout_at_last_route_frame={timeout}"));
    println!("{line}");
}

pub(crate) fn run(args: &[String]) -> ExitCode {
    if matches!(args, [flag] if flag == "--help" || flag == "-h") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let options = match parse(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("message-timing: {error}\n{HELP}");
            return ExitCode::from(2);
        }
    };
    match execute(options) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("message-timing: {error}");
            ExitCode::FAILURE
        }
    }
}
