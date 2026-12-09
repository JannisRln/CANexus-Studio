//! Streaming, read-only message timing analysis of a single selected stream.

use std::{process::ExitCode, time::Duration};

use canexus_core::{
    can::{CanFormat, CanId},
    event::{ChannelId, EventDirection},
    statistics::{
        message_timing::{MessageKey, MessageTimingMonitor, TimingConfig},
        traffic::TrafficChannel,
    },
    time::{EventTimestamp, TimestampQuality},
    SourceId,
};

use crate::{log_format, open_frame_source, LogFormat};

const HELP: &str = "message-timing LOG SOURCE CHANNEL ID standard|extended rx|tx classic|fd|remote [EXPECTED_MS [TIMEOUT_MS]]\n\
    ID is hexadecimal (optional 0x prefix); SOURCE and CHANNEL are decimal.\n\
    ASC/BLF/MDF4 imports use source 0 and zero-based channels.\n\
    Read-only observation statistics in nanoseconds. Exit 1 for skipped input,\n\
    clock discontinuity, no matching observations or reader errors; 2 for usage.\n";

struct Options<'a> {
    path: &'a str,
    config: TimingConfig,
}

fn parse(args: &[String]) -> Result<Options<'_>, String> {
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
    Ok(Options {
        path,
        config: TimingConfig {
            key: MessageKey {
                channel: TrafficChannel {
                    source: SourceId::new(source.parse().map_err(|_| "invalid source")?),
                    channel: ChannelId::new(channel.parse().map_err(|_| "invalid channel")?),
                },
                id,
                direction,
                format,
                remote,
            },
            expected_period: duration(0)?,
            timeout: duration(1)?,
        },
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
    let mut monitor =
        MessageTimingMonitor::new(&[options.config]).map_err(|error| format!("{error:?}"))?;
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
        let route = options.config.key.channel;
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
    let row = monitor.rows()[0];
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
    input.report("message-timing");
    Ok(skipped == 0 && row.discontinuities == 0 && row.observations > 0)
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
