//! Streaming, single-channel offline CANopen network monitoring.

use crate::{log_format, open_frame_source, LogFormat};
use canexus_core::{
    can::CanFormat,
    event::ChannelId,
    time::EventTimestamp,
    SourceId,
};
use canexus_plugin_canopen::canopen::{NetworkMonitor, NodeId, ObserveError, Presence};
use std::{
    ffi::OsString,
    io::{BufWriter, Write},
    process::ExitCode,
    time::Duration,
};

const HELP: &str = "canexus-cli canopen monitor LOG --source N --channel N --timeout-ms N\n\
Reads .asc, .blf, .mf4 or .pcapng. Imported ASC/BLF/MDF4 source is 0.\n\
Select the imported source and zero-based logical channel explicitly. ASC channel 1 is logical channel 0.\n\
Reports only end-of-recording observations, never a current device state.\n";

struct Options<'a> {
    path: &'a str,
    source: SourceId,
    channel: ChannelId,
    timeout: Duration,
}

fn parse(arguments: &[OsString]) -> Result<Options<'_>, String> {
    let (path, rest) = arguments.split_first().ok_or("missing log path")?;
    let path = path.to_str().ok_or("log path must be Unicode")?;
    let mut source = None;
    let mut channel = None;
    let mut timeout = None;
    let (pairs, remainder) = rest.as_chunks::<2>();
    for pair in pairs {
        let key = pair[0].to_str().ok_or("invalid option encoding")?;
        let value = pair[1].to_str().ok_or("invalid option value encoding")?;
        let invalid = || format!("invalid or duplicate option {key:?}: {value:?}");
        match key {
            "--source" if source.is_none() => {
                source = Some(SourceId::new(value.parse().map_err(|_| invalid())?));
            }
            "--channel" if channel.is_none() => {
                channel = Some(ChannelId::new(value.parse().map_err(|_| invalid())?));
            }
            "--timeout-ms" if timeout.is_none() => {
                let ms: u64 = value.parse().map_err(|_| invalid())?;
                if ms == 0 {
                    return Err(invalid());
                }
                timeout = Some(Duration::from_millis(ms));
            }
            _ => return Err(invalid()),
        }
    }
    if !remainder.is_empty() {
        return Err("missing option value".into());
    }
    Ok(Options {
        path,
        source: source.ok_or("missing --source")?,
        channel: channel.ok_or("missing --channel")?,
        timeout: timeout.ok_or("missing --timeout-ms")?,
    })
}

fn elapsed(first: EventTimestamp, current: EventTimestamp) -> Result<Duration, String> {
    let delta = current
        .delta_ticks(first)
        .ok_or("clock domain changed or discontinuous timestamp")?;
    let delta = u128::try_from(delta).map_err(|_| "timestamp precedes recording origin")?;
    let nanos = delta * u128::from(first.resolution.numerator_ns())
        / u128::from(first.resolution.denominator());
    let seconds = u64::try_from(nanos / 1_000_000_000).map_err(|_| "elapsed time overflow")?;
    Ok(Duration::new(seconds, (nanos % 1_000_000_000) as u32))
}

fn execute(out: &mut impl Write, options: Options<'_>) -> Result<bool, String> {
    let format = match log_format(options.path) {
        Some(format @ (LogFormat::Pcapng | LogFormat::Asc | LogFormat::Blf | LogFormat::Mdf4)) => {
            format
        }
        _ => return Err("expected .asc, .blf, .mf4 or .pcapng".into()),
    };
    if !std::fs::metadata(options.path)
        .map_err(|e| e.to_string())?
        .is_file()
    {
        return Err("recording must be a regular file".into());
    }
    let mut input = open_frame_source(options.path, format)?;
    let mut monitor = NetworkMonitor::new(options.source, options.channel);
    let mut first = None;
    let mut last_time = Duration::ZERO;
    let mut last_stamp = None;
    let mut last_sequence = None;
    let mut selected = 0_u64;
    let mut invalid = 0_u64;
    let mut sdo = [0_u64; 127];
    while let Some(event) = input.next()? {
        if event.id.source != options.source || event.channel != options.channel {
            continue;
        }
        let origin = *first.get_or_insert(event.timestamp);
        let at = elapsed(origin, event.timestamp)?;
        if last_stamp.is_some_and(|stamp| {
            event
                .timestamp
                .delta_ticks(stamp)
                .is_none_or(|delta| delta < 0)
        }) || at < last_time
            || last_sequence.is_some_and(|seq| event.id.sequence <= seq)
        {
            return Err("recording has regressing time or sequence on selected route".into());
        }
        last_stamp = Some(event.timestamp);
        last_time = at;
        last_sequence = Some(event.id.sequence);
        selected = selected.saturating_add(1);
        match monitor.observe(&event, at) {
            Ok(_) => {}
            Err(ObserveError::Decode(_)) => invalid = invalid.saturating_add(1),
            Err(error) => return Err(format!("network observation: {error:?}")),
        }
        let frame = event.value;
        if !frame.id().is_extended()
            && frame.flags().format == CanFormat::Classic
            && !frame.flags().remote
            && frame.data_len() == 8
        {
            let id = frame.id().raw();
            let node = match id {
                0x581..=0x5ff => Some(id - 0x580),
                0x601..=0x67f => Some(id - 0x600),
                _ => None,
            };
            if let Some(node) = node {
                let count = &mut sdo[node as usize - 1];
                *count = count.saturating_add(1);
            }
        }
    }
    let last = last_sequence.ok_or("no frames for selected source/channel")?;
    let skipped = input.skipped_items();
    input.report("canopen monitor");
    if skipped > 0 || invalid > 0 {
        // Readers may skip unknown items anywhere, including after the last
        // returned frame. Never claim fresh presence from incomplete evidence.
        monitor.note_loss_through(last);
    }
    writeln!(
        out,
        "offline-only source={} channel={} end_ns={} heartbeat_timeout_ms={}",
        options.source.get(),
        options.channel.get(),
        last_time.as_nanos(),
        options.timeout.as_millis()
    )
    .map_err(|e| e.to_string())?;
    for raw in 1..=127 {
        let node = NodeId::new(raw).ok_or("invalid node")?;
        let count = sdo[usize::from(raw - 1)];
        let snapshot = monitor.node(node);
        let command = monitor.last_command(node);
        // A broadcast NMT alone must not invent 127 discovered nodes.
        if snapshot.is_none() && count == 0 {
            continue;
        }
        let heartbeat = snapshot.and_then(|s| s.heartbeat);
        let emergency = snapshot.and_then(|s| s.emergency);
        let presence = monitor
            .presence(node, last_time, options.timeout)
            .map_err(|e| format!("presence: {e:?}"))?;
        let presence = match presence {
            Presence::Unknown => "unknown",
            Presence::Uncertain => "uncertain",
            Presence::Fresh { .. } => "fresh-at-end",
            Presence::TimedOut { .. } => "timed-out-at-end",
        };
        writeln!(out, "node={} discovered={} heartbeat={:?} heartbeat_seq={:?} presence={} nmt_request={:?} sdo_frames={} emcy={}",
            raw, snapshot.is_some(), heartbeat.map(|h| h.value), heartbeat.map(|h| h.event.sequence),
            presence, command.map(|c| c.value), count,
            emergency.map_or_else(|| "-".into(), |e| format!("0x{:04X} register=0x{:02X} manufacturer={:02X?} seq={}", e.value.code, e.value.register, e.value.manufacturer, e.event.sequence)))
            .map_err(|e| e.to_string())?;
    }
    writeln!(out, "summary selected={selected} discovered={} malformed={invalid} skipped={skipped} sdo_activity=raw-default-id-counts",
        monitor.nodes().count()).map_err(|e| e.to_string())?;
    Ok(invalid == 0 && skipped == 0)
}

pub(super) fn run(arguments: &[OsString]) -> ExitCode {
    if matches!(arguments, [arg] if arg == "--help" || arg == "-h") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let options = match parse(arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("canexus-cli: {error}\n{HELP}");
            return ExitCode::from(2);
        }
    };
    let mut out = BufWriter::new(std::io::stdout().lock());
    let result = execute(&mut out, options);
    if let Err(error) = out.flush() {
        eprintln!("canexus-cli: output: {error}");
        return ExitCode::FAILURE;
    }
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("canexus-cli: {error}");
            ExitCode::FAILURE
        }
    }
}
