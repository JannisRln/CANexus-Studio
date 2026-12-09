//! Streaming offline J1939 inspection through the internal protocol registry.

use crate::{escape_tsv, format_raw, log_format, open_frame_source, read_dbc, LogFormat};
use canexus_core::{
    dbc::{import::import_dbc, DbcChannel, DbcSourceId},
    event::ChannelId,
    protocol_plugin::{
        j1939::{dbc::Catalog, Config, Error, Message, Outcome, J1939},
        Registry, CONTRACT_VERSION,
    },
    time::EventTimestamp,
    SourceId,
};
use std::{
    ffi::OsString,
    io::{BufWriter, Write},
    process::ExitCode,
    time::Duration,
};

const HELP: &str = "canexus-cli j1939 monitor LOG --source N --channel N [--dbc FILE]\n\
Reads .asc, .blf, .mf4 or .pcapng; imported ASC/BLF/MDF4 source is 0.\n\
Select an explicit J1939 route; ASC channel 1 is logical channel 0.\n\
Streams completed PGNs, DM1/DM2, optional PGN DBC signals and end-of-log NAME claims.\n\
No hardware, transmission or modification of input. Exit 0: complete observation;\n\
1: malformed/incomplete evidence or runtime error; 2: invalid arguments.\n";

struct Options<'a> {
    path: &'a str,
    route: DbcChannel,
    dbc: Option<&'a str>,
}

fn parse(arguments: &[OsString]) -> Result<Options<'_>, String> {
    let [command, path, rest @ ..] = arguments else {
        return Err("expected monitor and log path".into());
    };
    if command != "monitor" {
        return Err("unknown J1939 command".into());
    }
    let path = path.to_str().ok_or("log path must be Unicode")?;
    let mut source = None;
    let mut channel = None;
    let mut dbc = None;
    let (pairs, remainder) = rest.as_chunks::<2>();
    for [key, value] in pairs {
        let key = key.to_str().ok_or("invalid option encoding")?;
        let value = value.to_str().ok_or("invalid option value encoding")?;
        let invalid = || format!("invalid or duplicate option {key:?}: {value:?}");
        match key {
            "--source" if source.is_none() => {
                source = Some(SourceId::new(value.parse().map_err(|_| invalid())?));
            }
            "--channel" if channel.is_none() => {
                channel = Some(ChannelId::new(value.parse().map_err(|_| invalid())?));
            }
            "--dbc" if dbc.is_none() && !value.is_empty() => dbc = Some(value),
            _ => return Err(invalid()),
        }
    }
    if !remainder.is_empty() {
        return Err("missing option value".into());
    }
    Ok(Options {
        path,
        route: DbcChannel {
            source: source.ok_or("missing --source")?,
            channel: channel.ok_or("missing --channel")?,
        },
        dbc,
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

fn load_catalog(options: &Options<'_>) -> Result<Option<Catalog>, String> {
    let Some(path) = options.dbc else {
        return Ok(None);
    };
    let text = read_dbc(path)?;
    let import = import_dbc(DbcSourceId::new(1), true, &text)
        .map_err(|error| format!("DBC import: {error:?}"))?;
    if let Some(error) = import.first_error {
        return Err(format!("DBC contains invalid definitions: {error:?}"));
    }
    for diagnostic in &import.diagnostics {
        eprintln!("j1939 DBC: {diagnostic:?}");
    }
    Catalog::new(options.route, vec![import.source])
        .map(Some)
        .map_err(|error| format!("PGN catalog: {error:?}"))
}

fn report_message(
    out: &mut impl Write,
    message: &Message<'_>,
    catalog: Option<&Catalog>,
) -> std::io::Result<bool> {
    writeln!(
        out,
        "message pgn=0x{:05X} sa={} da={:?} first={} last={} bytes={}",
        message.pgn.raw(),
        message.source,
        message.destination,
        message.first.id.sequence,
        message.last.id.sequence,
        message.payload.len()
    )?;
    let mut valid = true;
    for (kind, result) in [("DM1", message.dm1()), ("DM2", message.dm2())] {
        match result {
            Ok(Some(list)) => {
                writeln!(
                    out,
                    "{kind} sa={} lamps=0x{:02X} flash=0x{:02X} count={}",
                    message.source,
                    list.lamps,
                    list.flash,
                    list.dtcs().count()
                )?;
                for dtc in list.dtcs() {
                    writeln!(
                        out,
                        "dtc kind={kind} sa={} spn={} fmi={} occurrence={:?}",
                        message.source, dtc.spn, dtc.fmi, dtc.occurrence_count
                    )?;
                }
            }
            Ok(None) => {}
            Err(error) => {
                writeln!(out, "invalid {kind} sa={} error={error:?}", message.source)?;
                valid = false;
            }
        }
    }
    match message.requested_pgn() {
        Ok(Some(pgn)) => writeln!(out, "request sa={} pgn=0x{:05X}", message.source, pgn.raw())?,
        Ok(None) => {}
        Err(error) => {
            writeln!(out, "invalid request sa={} error={error:?}", message.source)?;
            valid = false;
        }
    }
    if let Some(interpretation) =
        catalog.and_then(|catalog| catalog.default_interpretation(message))
    {
        match interpretation.decode() {
            Ok(signals) => {
                for signal in signals {
                    let value = match signal.result {
                        Ok(value) => {
                            format!("raw={} physical={}", format_raw(value.raw), value.physical)
                        }
                        Err(error) => {
                            valid = false;
                            format!("unavailable={error:?}")
                        }
                    };
                    writeln!(
                        out,
                        "signal pgn=0x{:05X} sa={} name={:?} {} unit={:?}",
                        message.pgn.raw(),
                        message.source,
                        escape_tsv(&signal.signal.name),
                        value,
                        escape_tsv(&signal.signal.unit)
                    )?;
                }
            }
            Err(error) => {
                writeln!(out, "invalid DBC pgn=0x{:05X} {error:?}", message.pgn.raw())?;
                valid = false;
            }
        }
    }
    Ok(valid)
}

fn execute(out: &mut impl Write, options: Options<'_>) -> Result<bool, String> {
    let format = match log_format(options.path) {
        Some(format @ (LogFormat::Pcapng | LogFormat::Asc | LogFormat::Blf | LogFormat::Mdf4)) => {
            format
        }
        _ => return Err("expected .asc, .blf, .mf4 or .pcapng".into()),
    };
    if !std::fs::metadata(options.path)
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("recording must be a regular file".into());
    }
    let catalog = load_catalog(&options)?;
    let mut input = open_frame_source(options.path, format)?;
    let mut registry = Registry::new(1, 1);
    registry.register::<J1939>().map_err(|e| format!("{e:?}"))?;
    let handle = registry
        .open::<J1939>(
            CONTRACT_VERSION,
            Config {
                source: options.route.source,
                channel: options.route.channel,
                max_transfers: 254,
            },
        )
        .map_err(|e| format!("{e:?}"))?;
    let monitor = registry
        .get_mut::<J1939>(handle)
        .map_err(|e| format!("{e:?}"))?;
    let mut first = None;
    let mut last_time = Duration::ZERO;
    let mut last_stamp = None;
    let mut last_sequence = None;
    let mut skipped = 0;
    let mut discarded = 0_usize;
    let mut selected = 0_u64;
    let mut messages = 0_u64;
    let mut invalid = 0_u64;
    writeln!(
        out,
        "offline-only source={} channel={} plugin=org.canexus.j1939",
        options.route.source.get(),
        options.route.channel.get()
    )
    .map_err(|e| e.to_string())?;
    loop {
        let next = input.next()?;
        let new_skipped = input.skipped_items();
        if new_skipped != skipped {
            if let Some(last) = last_sequence {
                discarded = discarded.saturating_add(monitor.note_loss_through(last));
            }
            skipped = new_skipped;
        }
        let Some(event) = next else {
            break;
        };
        if event.id.source != options.route.source || event.channel != options.route.channel {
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
            Ok(Outcome::Message(message)) => {
                messages = messages.saturating_add(1);
                if !report_message(out, &message, catalog.as_ref()).map_err(|e| e.to_string())? {
                    invalid = invalid.saturating_add(1);
                }
            }
            Ok(Outcome::Ignored | Outcome::Pending) => {}
            Err(Error::NonMonotonicTime | Error::StaleObservation) => {
                return Err("invalid capture continuity".into());
            }
            Err(error) => {
                invalid = invalid.saturating_add(1);
                writeln!(
                    out,
                    "invalid sequence={} error={error:?}",
                    event.id.sequence
                )
                .map_err(|e| e.to_string())?;
            }
        }
    }
    let last = last_sequence.ok_or("no frames for selected source/channel")?;
    input.report("j1939 monitor");
    let incomplete = monitor.pending();
    let expired = monitor.expired_total();
    if skipped > 0 {
        discarded = discarded.saturating_add(monitor.note_loss_through(last));
    }
    for (address, claim) in monitor.claims() {
        writeln!(
            out,
            "claim sa={address} name=0x{:016X} contested={} uncertain={} seq={}",
            claim.name.0, claim.contested, claim.uncertain, claim.observation.id.sequence
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(claim) = monitor.last_cannot_claim() {
        writeln!(
            out,
            "cannot-claim name=0x{:016X} uncertain={} seq={}",
            claim.name.0, claim.uncertain, claim.observation.id.sequence
        )
        .map_err(|e| e.to_string())?;
    }
    for (address, ecu) in monitor.diagnostics().ecus() {
        for snapshot in [&ecu.active, &ecu.previously_active].into_iter().flatten() {
            writeln!(
                out,
                "diagnostic-snapshot sa={address} kind={:?} name={:?} count={} uncertain={} seq={}",
                snapshot.kind,
                snapshot.name.map(|name| name.0),
                snapshot.dtcs().len(),
                snapshot.uncertain,
                snapshot.last.id.sequence
            )
            .map_err(|e| e.to_string())?;
        }
    }
    writeln!(
        out,
        "summary selected={selected} messages={messages} invalid={invalid} skipped={skipped} expired={expired} incomplete={incomplete} discarded={discarded}"
    )
    .map_err(|e| e.to_string())?;
    registry.close(handle).map_err(|e| format!("{e:?}"))?;
    Ok(invalid == 0 && skipped == 0 && expired == 0 && incomplete == 0 && discarded == 0)
}

pub(crate) fn run(arguments: &[OsString]) -> ExitCode {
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
