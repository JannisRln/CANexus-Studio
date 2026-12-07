//! Read-only description tools and explicitly in-memory CANopen simulation.

use canexus_core::{
    can::{CanFrame, CanFrameFlags},
    canopen::{
        dictionary::{Address, Value},
        eds::{Description, Format, Limits, Problem},
        pdo::{Kind, Number},
        tools::{self, Fault},
        NodeId,
    },
    event::ChannelId,
    SourceId,
};
use std::{
    ffi::OsString,
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    process::ExitCode,
    time::Duration,
};

mod compare;
mod monitor;

const HELP: &str = "CANopen tools (no hardware transmission)\n\
  canexus-cli canopen inspect FILE.eds|FILE.dcf [--node N]\n\
  canexus-cli canopen pdo FILE.eds|FILE.dcf --node N --kind tx|rx --number N [--data HEX]\n\
  canexus-cli canopen simulate FILE.eds|FILE.dcf --node N --object HEX:HEX [--write VALUE] [--fault disconnect|lost-ack]\n\
  canexus-cli canopen monitor LOG --source N --channel N --timeout-ms N\n\
  canexus-cli canopen compare BASE.eds|BASE.dcf TARGET.eds|TARGET.dcf --node N\n\
Node IDs: 1..127 decimal; a DCF commissioning node may supply the node instead.\n\
PDO numbers: 1..512 decimal; HEX is contiguous hexadecimal bytes, at most eight.\n\
Object indices/subindices are hexadecimal, optionally prefixed 0x.\n\
Simulation reads/writes only a fresh local virtual scalar; no file changes.\n\
Exit 0: success; 1: resource/protocol/validation failure; 2: invalid arguments.\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Inspect,
    Pdo,
    Simulate,
}

#[derive(Default)]
struct Options {
    node: Option<NodeId>,
    kind: Option<Kind>,
    number: Option<Number>,
    data: Option<Vec<u8>>,
    address: Option<Address>,
    write: Option<String>,
    fault: Option<Fault>,
}

fn hex(text: &str) -> &str {
    text.strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text)
}

fn payload(text: &str) -> Option<Vec<u8>> {
    let text = hex(text);
    if text.len() > 16 || !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn address(text: &str) -> Option<Address> {
    let (index, sub) = text.split_once(':')?;
    let index = u16::from_str_radix(hex(index), 16).ok()?;
    let sub = u8::from_str_radix(hex(sub), 16).ok()?;
    (index != 0).then_some(Address::new(index, sub))
}

fn parse(mode: Mode, arguments: &[OsString]) -> Result<Options, String> {
    let mut options = Options::default();
    let mut pairs = arguments.chunks_exact(2);
    for pair in &mut pairs {
        let key = pair[0].to_str().ok_or("invalid option encoding")?;
        let value = pair[1].to_str().ok_or("invalid option value encoding")?;
        let invalid = || format!("invalid or duplicate option {key:?}: {value:?}");
        match key {
            "--node" if options.node.is_none() => {
                options.node = Some(
                    value
                        .parse::<u8>()
                        .ok()
                        .and_then(NodeId::new)
                        .ok_or_else(invalid)?,
                );
            }
            "--kind" if mode == Mode::Pdo && options.kind.is_none() => {
                options.kind = Some(match value {
                    "tx" => Kind::Transmit,
                    "rx" => Kind::Receive,
                    _ => return Err(invalid()),
                });
            }
            "--number" if mode == Mode::Pdo && options.number.is_none() => {
                options.number = Some(
                    value
                        .parse::<u16>()
                        .ok()
                        .and_then(Number::new)
                        .ok_or_else(invalid)?,
                );
            }
            "--data" if mode == Mode::Pdo && options.data.is_none() => {
                options.data = Some(payload(value).ok_or_else(invalid)?);
            }
            "--object" if mode == Mode::Simulate && options.address.is_none() => {
                options.address = Some(address(value).ok_or_else(invalid)?);
            }
            "--write" if mode == Mode::Simulate && options.write.is_none() => {
                options.write = Some(value.to_owned());
            }
            "--fault" if mode == Mode::Simulate && options.fault.is_none() => {
                options.fault = Some(match value {
                    "disconnect" => Fault::Disconnect,
                    "lost-ack" => Fault::LostAck,
                    _ => return Err(invalid()),
                });
            }
            _ => return Err(invalid()),
        }
    }
    if !pairs.remainder().is_empty() {
        return Err("missing option value".into());
    }
    if mode == Mode::Pdo && (options.kind.is_none() || options.number.is_none()) {
        return Err("pdo requires --kind and --number".into());
    }
    if mode == Mode::Simulate && options.address.is_none() {
        return Err("simulate requires --object".into());
    }
    if options.fault.is_some() && options.write.is_none() {
        return Err("--fault requires --write".into());
    }
    Ok(options)
}

fn read(path: &Path, node: Option<NodeId>) -> Result<Description, String> {
    let format = match path.extension().and_then(|ext| ext.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("eds") => Format::Eds,
        Some(ext) if ext.eq_ignore_ascii_case("dcf") => Format::Dcf,
        _ => return Err("expected .eds or .dcf extension".into()),
    };
    // This is an explicitly selected input, not a project resource reference.
    // Reject devices/directories/pipes instead of reading arbitrary streams.
    let metadata = std::fs::metadata(path).map_err(|e| format!("cannot inspect input: {e}"))?;
    if !metadata.is_file() {
        return Err("description must be a regular file".into());
    }
    let limits = Limits::default();
    if metadata.len() > limits.bytes as u64 {
        return Err("description exceeds input byte limit".into());
    }
    let file = File::open(path).map_err(|e| format!("cannot open input: {e}"))?;
    Description::read(file, format, node, limits).map_err(|e| format!("description: {e:?}"))
}

fn value_text(value: Value) -> String {
    match value {
        Value::Boolean(v) => v.to_string(),
        Value::Signed(v) => v.to_string(),
        Value::Unsigned(v) => v.to_string(),
        Value::Real32Bits(v) => format!("{} (0x{v:08X})", f32::from_bits(v)),
        Value::Real64Bits(v) => format!("{} (0x{v:016X})", f64::from_bits(v)),
    }
}

fn address_text(address: Address) -> String {
    format!("{:04X}:{:02X}", address.index, address.subindex)
}

fn inspect(out: &mut impl Write, description: &Description) -> std::io::Result<bool> {
    writeln!(
        out,
        "format={:?} node={:?} source=description-not-live",
        description.format(),
        description.node().map(NodeId::get)
    )?;
    writeln!(
        out,
        "address\ttype\taccess\tpdo\tname\tselected_expression\tvalue"
    )?;
    for object in description.objects() {
        let raw = object
            .effective(description.format())
            .map(|p| p.value.as_str());
        let value = match object.value(description.format(), description.node()) {
            Ok(Some(value)) => value_text(value),
            Ok(None) => "missing".into(),
            Err(error) => format!("invalid:{:?}", error.problem),
        };
        writeln!(
            out,
            "{}\t0x{:04X}\t{:?}\t{:?}\t{:?}\t{:?}\t{}",
            address_text(object.address),
            object.type_code,
            object.access,
            object.pdo,
            object.name,
            raw,
            value
        )?;
    }
    let diagnostics = description.validate();
    let mut errors = 0;
    for diagnostic in &diagnostics {
        let unsupported = diagnostic.error.problem == Problem::Unsupported;
        errors += usize::from(!unsupported);
        writeln!(
            out,
            "{} line={} object={} problem={:?}",
            if unsupported { "warning" } else { "error" },
            diagnostic.error.line,
            diagnostic.address.map_or_else(|| "-".into(), address_text),
            diagnostic.error.problem
        )?;
    }
    writeln!(
        out,
        "summary objects={} errors={} warnings={}",
        description.objects().count(),
        errors,
        diagnostics.len() - errors
    )?;
    Ok(errors == 0)
}

fn pdo(out: &mut impl Write, description: &Description, options: Options) -> Result<(), String> {
    let kind = options.kind.ok_or("missing --kind")?;
    let number = options.number.ok_or("missing --number")?;
    let mapping = description
        .compile_pdo(SourceId::new(1), ChannelId::new(1), kind, number, 0)
        .map_err(|e| format!("PDO mapping: {e:?}"))?;
    let Some(mapping) = mapping else {
        writeln!(out, "PDO disabled or unmapped; source=description-not-live")
            .map_err(|e| e.to_string())?;
        if options.data.is_some() {
            return Err("cannot decode a disabled or unmapped PDO".into());
        }
        return Ok(());
    };
    let route = mapping.route();
    writeln!(out, "node={} kind={:?} number={} id=0x{:X} extended={} bits={} bytes={} source=description-not-live",
        route.node.get(), route.kind, route.number.get(), route.id.raw(), route.id.is_extended(),
        mapping.payload_bits(), mapping.payload_len()).map_err(|e| e.to_string())?;
    for (i, field) in mapping.fields().enumerate() {
        writeln!(
            out,
            "slot={} address={} bit={} width={} dummy={}",
            i + 1,
            address_text(field.descriptor.address),
            field.bit_offset,
            field.descriptor.bits,
            field.entry.is_none()
        )
        .map_err(|e| e.to_string())?;
    }
    if let Some(bytes) = options.data {
        let frame = CanFrame::new(route.id, CanFrameFlags::CLASSIC, bytes.len() as u8, &bytes)
            .map_err(|e| format!("PDO frame: {e:?}"))?;
        let event = tools::observation(frame, 0);
        let decoded = mapping
            .decode(&event, Duration::ZERO)
            .map_err(|e| format!("PDO decode: {e:?}"))?
            .ok_or("PDO route mismatch")?;
        for sample in decoded.samples() {
            writeln!(
                out,
                "value slot={} address={} value={}",
                sample.slot,
                address_text(sample.entry.address),
                value_text(sample.value)
            )
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn execute(
    out: &mut impl Write,
    mode: Mode,
    path: &Path,
    options: Options,
) -> Result<bool, String> {
    let description = read(path, options.node)?;
    match mode {
        Mode::Inspect => inspect(out, &description).map_err(|e| e.to_string()),
        Mode::Pdo => {
            pdo(out, &description, options)?;
            Ok(true)
        }
        Mode::Simulate => {
            let report = tools::simulate_scalar(
                &description,
                options.address.ok_or("missing --object")?,
                options.write.as_deref(),
                options.fault.unwrap_or_default(),
            )
            .map_err(|e| format!("virtual SDO: {e:?}; no successful write verified"))?;
            writeln!(
                out,
                "virtual-only before={} requested={} verified={}",
                value_text(report.before),
                report.requested.map_or_else(|| "-".into(), value_text),
                value_text(report.verified)
            )
            .map_err(|e| e.to_string())?;
            Ok(true)
        }
    }
}

/// Dispatches explicitly selected CANopen tools without opening a CAN adapter.
pub fn run(arguments: &[OsString]) -> ExitCode {
    if matches!(arguments, [arg] if arg == "--help" || arg == "-h") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if arguments.first().is_some_and(|arg| arg == "compare") {
        return compare::run(&arguments[1..]);
    }
    if arguments.first().is_some_and(|arg| arg == "monitor") {
        return monitor::run(&arguments[1..]);
    }
    let parsed: Result<_, String> = (|| {
        let [command, path, rest @ ..] = arguments else {
            return Err("missing subcommand or description path".into());
        };
        let mode = match command.to_str() {
            Some("inspect") => Mode::Inspect,
            Some("pdo") => Mode::Pdo,
            Some("simulate") => Mode::Simulate,
            _ => return Err("unknown CANopen subcommand".into()),
        };
        Ok((mode, Path::new(path), parse(mode, rest)?))
    })();
    let (mode, path, options) = match parsed {
        Ok(value) => value,
        Err(error) => {
            eprintln!("canexus-cli: {error}\n{HELP}");
            return ExitCode::from(2);
        }
    };
    let mut out = BufWriter::new(std::io::stdout().lock());
    let result = execute(&mut out, mode, path, options);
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
