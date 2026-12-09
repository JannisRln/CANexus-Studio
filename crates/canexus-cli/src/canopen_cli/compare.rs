//! Explicit read-only description comparison.

use super::{address_text, read, value_text};
use canexus_plugin_canopen::canopen::{
    tools::compare::{rows, Kind, Selected},
    NodeId,
};
use std::{
    ffi::OsString,
    io::{BufWriter, Write},
    path::Path,
    process::ExitCode,
};

const HELP: &str = "canexus-cli canopen compare BASE.eds|BASE.dcf TARGET.eds|TARGET.dcf --node N\n";

fn text(value: Option<Selected>) -> String {
    match value {
        None => "absent".into(),
        Some(Selected::Value(value)) => value_text(value),
        Some(other) => format!("{other:?}"),
    }
}

fn execute(out: &mut impl Write, base: &Path, target: &Path, node: NodeId) -> Result<bool, String> {
    let base = read(base, Some(node))?;
    let target = read(target, Some(node))?;
    let mut candidates = 0;
    let mut unchanged = 0;
    let mut blocked = 0;
    let base_errors = base.validate();
    let target_errors = target.validate();
    let invalid = base_errors
        .iter()
        .chain(&target_errors)
        .filter(|diagnostic| {
            diagnostic.error.problem != canexus_plugin_canopen::canopen::eds::Problem::Unsupported
        })
        .count();
    writeln!(
        out,
        "offline-only node={} source=description-not-live not-a-transmission-plan",
        node.get()
    )
    .map_err(|error| error.to_string())?;
    for row in rows(&base, &target).map_err(|error| format!("{error:?}"))? {
        match row.kind {
            Kind::Equal => unchanged += 1,
            Kind::Candidate => candidates += 1,
            _ => blocked += 1,
        }
        writeln!(
            out,
            "{} kind={:?} base={} target={} base_line={:?} target_line={:?}",
            address_text(row.address),
            row.kind,
            text(row.base),
            text(row.target),
            row.base_line,
            row.target_line,
        )
        .map_err(|error| error.to_string())?;
    }
    writeln!(
        out,
        "summary candidates={candidates} unchanged={unchanged} blocked={blocked} invalid={invalid}"
    )
    .map_err(|error| error.to_string())?;
    Ok(blocked == 0 && invalid == 0)
}

pub(super) fn run(arguments: &[OsString]) -> ExitCode {
    if matches!(arguments, [arg] if arg == "--help" || arg == "-h") {
        print!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let [base, target, flag, node] = arguments else {
        eprintln!("{HELP}");
        return ExitCode::from(2);
    };
    let Some(node) = node
        .to_str()
        .and_then(|v| v.parse::<u8>().ok())
        .and_then(NodeId::new)
    else {
        eprintln!("{HELP}");
        return ExitCode::from(2);
    };
    if flag != "--node" {
        eprintln!("{HELP}");
        return ExitCode::from(2);
    }
    let mut out = BufWriter::new(std::io::stdout().lock());
    let result = execute(&mut out, Path::new(base), Path::new(target), node);
    if let Err(error) = out.flush() {
        eprintln!("canexus-cli: output: {error}");
        return ExitCode::FAILURE;
    }
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("canexus-cli: compare: {error}");
            ExitCode::FAILURE
        }
    }
}
