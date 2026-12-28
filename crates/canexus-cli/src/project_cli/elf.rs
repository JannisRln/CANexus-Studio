//! Read-only, bounded inspection of an explicitly selected project ELF.
//! Logical selectors never persist artifact-local offsets or authorize XCP.

use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

use canexus_core::xcp::{
    dwarf::{
        self,
        compare::{self, BindingFacts, Outcome},
        Catalog, Fact, Kind, Node,
    },
    identity::elf_build_id,
    metadata::{self, Step, SymbolKey},
    symbols,
    toolchain::Toolchain,
};
use canexus_project::{load, ElfArtifact, MAX_ELF_BYTES};

use super::absolute_argument;

pub(super) const HELP: &str = "\
  canexus-cli project elf-list <PROJECT> <ELF_INDEX>\n\
    [--table dwarf|elf] [--filter TEXT] [--offset N] [--limit N]\n\
    List project-local DWARF variables (default) or named ELF symbols.\n\
    Case-sensitive substring filter on raw names; limit 1..1000 (default 100).\n\
  canexus-cli project elf-info <PROJECT> <ELF_INDEX>\n\
    Target and the compilers of the units, as the firmware names them.\n\
  canexus-cli project elf-resolve <PROJECT> <ELF_INDEX> <ROOT>\n\
    [--unit NAME] [--root-scope | --scope NAME ...]\n\
    [--member NAME | --element N[,N] ...]\n\
    Resolve an exact logical DWARF selector, including members and packed arrays.\n\
    Indices and array ordinals are zero-based. No hardware access or pointer traversal.\n\
  canexus-cli project elf-compare <BEFORE_PROJECT> <BEFORE_INDEX> <AFTER_PROJECT> <AFTER_INDEX> <ROOT>\n\
    [--unit NAME] [--root-scope | --scope NAME ...]\n\
    [--member NAME | --element N[,N] ...]\n\
    Compare the same logical selection in two offline snapshots.\n\
    Compare exit 0: unchanged or address-only; 1: changed, unresolved or indeterminate.\n\
    Other reports exit 0 on success; 1 on resource or resolution error.\n\
    Exit 2: usage, project load or output failure.";

const MAX_PAGE: usize = 1000;
const MAX_FILTER_BYTES: usize = 512;
const MAX_SELECTOR_PARTS: usize = 32;

#[derive(Clone, Copy, Default)]
enum Table {
    #[default]
    Dwarf,
    Elf,
}

struct ListOptions<'a> {
    table: Table,
    filter: &'a str,
    offset: usize,
    limit: usize,
}

impl Default for ListOptions<'_> {
    fn default() -> Self {
        Self {
            table: Table::Dwarf,
            filter: "",
            offset: 0,
            limit: 100,
        }
    }
}

#[derive(Debug)]
enum Failure {
    Usage(&'static str),
    Project(String),
    Resource(String),
    Output(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Output(error)
    }
}

fn finish(result: Result<(), Failure>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => {
            eprintln!("canexus-cli: {message}\n\n{HELP}");
            ExitCode::from(2)
        }
        Err(Failure::Project(message)) => {
            eprintln!("canexus-cli: {message}");
            ExitCode::from(2)
        }
        Err(Failure::Resource(message)) => {
            eprintln!("canexus-cli: {message}");
            ExitCode::from(1)
        }
        Err(Failure::Output(error)) => {
            eprintln!("canexus-cli: cannot write ELF report: {error}");
            ExitCode::from(2)
        }
    }
}

fn text(value: &OsStr) -> Result<&str, Failure> {
    value
        .to_str()
        .ok_or(Failure::Usage("option values must be UTF-8"))
}

fn number(value: &OsStr) -> Result<usize, Failure> {
    text(value)?
        .parse()
        .map_err(|_| Failure::Usage("expected a nonnegative integer"))
}

fn selected(args: &[OsString]) -> Result<(&Path, usize, &[OsString]), Failure> {
    let [path, index, rest @ ..] = args else {
        return Err(Failure::Usage("expected project path and ELF index"));
    };
    Ok((Path::new(path), number(index)?, rest))
}

fn snapshot(path: &Path, index: usize) -> Result<ElfArtifact, Failure> {
    let absolute = absolute_argument(path)
        .map_err(|error| Failure::Project(format!("cannot resolve project {path:?}: {error}")))?;
    let project = load(&absolute)
        .map_err(|error| Failure::Project(format!("cannot load project {absolute:?}: {error}")))?;
    ElfArtifact::load(&project, index, MAX_ELF_BYTES)
        .map_err(|error| Failure::Resource(format!("resources.elf[{index}]: {error:?}")))
}

fn parse_list(args: &[OsString]) -> Result<ListOptions<'_>, Failure> {
    let mut options = ListOptions::default();
    let mut seen = 0u8;
    let (pairs, remainder) = args.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(Failure::Usage("missing elf-list option value"));
    }
    for pair in pairs {
        let bit = match text(&pair[0])? {
            "--table" => {
                options.table = match text(&pair[1])? {
                    "dwarf" => Table::Dwarf,
                    "elf" => Table::Elf,
                    _ => return Err(Failure::Usage("table must be dwarf or elf")),
                };
                1
            }
            "--filter" => {
                options.filter = text(&pair[1])?;
                if options.filter.len() > MAX_FILTER_BYTES {
                    return Err(Failure::Usage("filter exceeds 512 bytes"));
                }
                2
            }
            "--offset" => {
                options.offset = number(&pair[1])?;
                4
            }
            "--limit" => {
                options.limit = number(&pair[1])?;
                if !(1..=MAX_PAGE).contains(&options.limit) {
                    return Err(Failure::Usage("limit must be between 1 and 1000"));
                }
                8
            }
            _ => return Err(Failure::Usage("unknown elf-list option")),
        };
        if seen & bit != 0 {
            return Err(Failure::Usage("duplicate elf-list option"));
        }
        seen |= bit;
    }
    Ok(options)
}

fn parse_selector(args: &[OsString]) -> Result<SymbolKey, Failure> {
    let [root, rest @ ..] = args else {
        return Err(Failure::Usage("expected exact root variable name"));
    };
    let root = text(root)?;
    if root.len() > MAX_FILTER_BYTES {
        return Err(Failure::Usage("root name exceeds 512 bytes"));
    }
    let mut selector = SymbolKey {
        root: root.to_owned(),
        unit: None,
        scope: None,
        steps: Vec::new(),
    };
    let mut root_scope = false;
    let mut args = rest.iter();
    while let Some(flag) = args.next() {
        if flag == "--root-scope" {
            if selector.scope.is_some() {
                return Err(Failure::Usage("conflicting scope options"));
            }
            root_scope = true;
            selector.scope = Some(Vec::new());
            continue;
        }
        let value = text(
            args.next()
                .ok_or(Failure::Usage("missing selector option value"))?,
        )?;
        // Bound each argument before allocating selector parts.
        if value.len() > MAX_FILTER_BYTES {
            return Err(Failure::Usage("selector component exceeds 512 bytes"));
        }
        match text(flag)? {
            "--unit" if selector.unit.is_none() => selector.unit = Some(value.to_owned()),
            "--scope" if !root_scope => {
                let scope = selector.scope.get_or_insert_with(Vec::new);
                if scope.len() == MAX_SELECTOR_PARTS {
                    return Err(Failure::Usage("too many scope components"));
                }
                scope.push(value.to_owned());
            }
            "--member" | "--element" => {
                if selector.steps.len() == MAX_SELECTOR_PARTS {
                    return Err(Failure::Usage("too many selector steps"));
                }
                let step = if flag == "--member" {
                    Step::Member {
                        name: value.to_owned(),
                    }
                } else {
                    let mut ordinals = Vec::new();
                    for ordinal in value.split(',') {
                        if ordinals.len() == MAX_SELECTOR_PARTS {
                            return Err(Failure::Usage("too many array dimensions"));
                        }
                        ordinals.push(
                            ordinal
                                .parse::<u64>()
                                .map_err(|_| Failure::Usage("invalid array ordinal"))?,
                        );
                    }
                    Step::Element { ordinals }
                };
                selector.steps.push(step);
            }
            _ => return Err(Failure::Usage("unknown or conflicting selector option")),
        }
    }
    if !selector.is_valid() {
        return Err(Failure::Usage("invalid logical symbol selector"));
    }
    Ok(selector)
}

fn matches(name: &[u8], filter: &str) -> bool {
    filter.is_empty()
        || name
            .windows(filter.len())
            .any(|window| window == filter.as_bytes())
}

/// Losslessly escapes raw names including non-UTF-8 and terminal controls.
fn name(value: Option<&[u8]>) -> String {
    match value {
        None => "<unnamed>".into(),
        Some(bytes) => {
            let mut escaped = String::from("\"");
            for byte in bytes {
                for part in std::ascii::escape_default(*byte) {
                    escaped.push(char::from(part));
                }
            }
            escaped.push('"');
            escaped
        }
    }
}

/// A line for people without terminal controls from the firmware.
fn name_text(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

fn context(catalog: &Catalog<'_>, node: &Node<'_>) -> (String, String) {
    let mut scope = Vec::new();
    let mut scope_bytes = 0usize;
    let mut scope_omitted = false;
    let mut parent = node.parent;
    let mut unit = String::from("<unknown>");
    // DWARF parser bounds depth to 128; no traversal of type references.
    for _ in 0..=128 {
        let Some(ancestor) = parent.and_then(|id| catalog.get(id)) else {
            break;
        };
        if ancestor.kind == Kind::CompilationUnit {
            unit = name(ancestor.name);
            break;
        }
        if !scope_omitted {
            let part = name(ancestor.name);
            scope_bytes += part.len() + 2;
            if scope_bytes > 4096 {
                scope_omitted = true;
                scope.clear();
            } else {
                scope.push(part);
            }
        }
        parent = ancestor.parent;
    }
    scope.reverse();
    let scope = if scope_omitted {
        "<scope-too-long>".into()
    } else {
        format!("[{}]", scope.join(", "))
    };
    (unit, scope)
}

fn verified_identity(artifact: &ElfArtifact) -> Result<String, Failure> {
    let build_id = elf_build_id(artifact.bytes())
        .map_err(|error| Failure::Resource(format!("ELF build identity: {error:?}")))?;
    artifact
        .verify_contents()
        .map_err(|error| Failure::Resource(format!("ELF snapshot no longer current: {error:?}")))?;
    Ok(build_id.map_or_else(
        || "unavailable".into(),
        |id| {
            use std::fmt::Write as _;
            let mut hex = String::new();
            for byte in id {
                let _ = write!(hex, "{byte:02x}");
            }
            hex
        },
    ))
}

fn header(out: &mut impl Write, artifact: &ElfArtifact, index: usize) -> Result<(), Failure> {
    let build_id = verified_identity(artifact)?;
    writeln!(
        out,
        "elf-index={index} bytes={} build-id={build_id}",
        artifact.revision().length()
    )?;
    writeln!(
        out,
        "offline snapshot; addresses are candidates, not XCP bindings"
    )?;
    Ok(())
}

fn list_dwarf(
    out: &mut impl Write,
    artifact: &ElfArtifact,
    index: usize,
    options: &ListOptions<'_>,
) -> Result<(), Failure> {
    let catalog = Catalog::parse(artifact.bytes(), dwarf::Limits::default())
        .map_err(|error| Failure::Resource(format!("DWARF catalog: {error:?}; try --table elf")))?;
    header(out, artifact, index)?;
    writeln!(out, "table=dwarf byte-order={:?}", catalog.byte_order())?;
    let mut total = 0;
    let mut shown = 0;
    for node in catalog.nodes().iter().filter(|node| {
        node.kind == Kind::Variable && node.name.is_some_and(|n| matches(n, options.filter))
    }) {
        let position = total;
        total += 1;
        if position < options.offset || shown == options.limit {
            continue;
        }
        let (unit, scope) = context(&catalog, node);
        let ty = match node.type_ref {
            Fact::Value(id) => catalog.underlying_type(id).ok(),
            _ => None,
        };
        let size = match node.type_ref {
            Fact::Value(id) => catalog.type_byte_size(id).ok(),
            _ => None,
        };
        writeln!(
            out,
            "name={} unit={unit} scope={scope} die=0x{:x} location={:?} type={:?} type-name={} size={size:?} declaration={:?}",
            name(node.name),
            node.id.0,
            node.location,
            ty.map(|ty| ty.kind),
            name(ty.and_then(|ty| ty.name)),
            node.declaration,
        )?;
        shown += 1;
    }
    writeln!(
        out,
        "summary: matched={total} shown={shown} offset={}",
        options.offset
    )?;
    if catalog.nodes().is_empty() {
        writeln!(
            out,
            "DWARF unavailable or empty; use --table elf for named ELF symbols"
        )?;
    }
    Ok(())
}

fn list_elf(
    out: &mut impl Write,
    artifact: &ElfArtifact,
    index: usize,
    options: &ListOptions<'_>,
) -> Result<(), Failure> {
    let catalog = symbols::Catalog::parse(artifact.bytes(), symbols::Limits::default())
        .map_err(|error| Failure::Resource(format!("ELF symbol catalog: {error:?}")))?;
    header(out, artifact, index)?;
    writeln!(
        out,
        "table=elf source={:?} byte-order={:?}",
        catalog.table_kind(),
        catalog.byte_order()
    )?;
    let mut total = 0;
    let mut shown = 0;
    for symbol in catalog
        .symbols()
        .iter()
        .filter(|s| matches(s.name, options.filter))
    {
        let position = total;
        total += 1;
        if position < options.offset || shown == options.limit {
            continue;
        }
        writeln!(
            out,
            "name={} table-section={} entry={} kind={:?} location={:?} size={} type=unavailable",
            name(Some(symbol.name)),
            symbol.id.table_section,
            symbol.id.entry,
            symbol.kind,
            symbol.location,
            symbol.size,
        )?;
        shown += 1;
    }
    writeln!(
        out,
        "summary: matched={total} shown={shown} offset={}",
        options.offset
    )?;
    Ok(())
}

fn run_list(args: &[OsString]) -> Result<(), Failure> {
    let (path, index, rest) = selected(args)?;
    let options = parse_list(rest)?;
    let artifact = snapshot(path, index)?;
    let mut output = io::BufWriter::new(io::stdout().lock());
    match options.table {
        Table::Dwarf => list_dwarf(&mut output, &artifact, index, &options)?,
        Table::Elf => list_elf(&mut output, &artifact, index, &options)?,
    }
    output.flush()?;
    Ok(())
}

fn run_info(args: &[OsString]) -> Result<(), Failure> {
    let (path, index, rest) = selected(args)?;
    if !rest.is_empty() {
        return Err(Failure::Usage("elf-info has no options"));
    }
    let artifact = snapshot(path, index)?;
    let catalog = Catalog::parse(artifact.bytes(), dwarf::Limits::default())
        .map_err(|error| Failure::Resource(format!("DWARF catalog: {error:?}")))?;
    let toolchain = Toolchain::of(&catalog);
    let mut out = io::BufWriter::new(io::stdout().lock());
    header(&mut out, &artifact, index)?;
    writeln!(
        out,
        "target={} machine={} flags=0x{:x}",
        toolchain.target_label(),
        toolchain.target.machine,
        toolchain.target.flags,
    )?;
    for group in &toolchain.groups {
        let raw = match group.compiler {
            Fact::Value(compiler) => name(Some(compiler.text.as_bytes())),
            _ => name(None),
        };
        writeln!(
            out,
            "compiler={} address-size={} first-producer={raw}",
            name_text(&group.label()),
            group.address_size,
        )?;
    }
    for finding in &toolchain.findings {
        let kind = if finding.is_conflict() {
            "conflict"
        } else {
            "note"
        };
        writeln!(out, "{kind}: {finding}")?;
    }
    writeln!(
        out,
        "summary: units={} groups={}",
        catalog.units().len(),
        toolchain.groups.len()
    )?;
    out.flush()?;
    Ok(())
}

fn run_resolve(args: &[OsString]) -> Result<(), Failure> {
    let (path, index, rest) = selected(args)?;
    let selector = parse_selector(rest)?;
    let artifact = snapshot(path, index)?;
    let catalog = Catalog::parse(artifact.bytes(), dwarf::Limits::default())
        .map_err(|error| Failure::Resource(format!("DWARF catalog: {error:?}")))?;
    let resolved = metadata::resolve(&catalog, &selector)
        .map_err(|error| Failure::Resource(format!("symbol resolution: {error:?}")))?;
    let (unit, scope) = context(&catalog, resolved.root());
    let mut out = io::BufWriter::new(io::stdout().lock());
    header(&mut out, &artifact, index)?;
    writeln!(
        out,
        "root={} unit={unit} scope={scope} address-candidate=0x{:x} size={} type={:?} type-name={} byte-order={:?} const-qualified={}{}",
        name(resolved.root().name),
        resolved.address_candidate(),
        resolved.byte_size(),
        resolved.ty().kind,
        name(resolved.ty().name),
        resolved.byte_order(),
        resolved.read_only(),
        resolved.bits().map_or_else(String::new, |bits| format!(
            " first-bit={} bit-size={}",
            bits.shift(),
            bits.width()
        )),
    )?;
    out.flush()?;
    Ok(())
}

pub(super) fn list(args: &[OsString]) -> ExitCode {
    finish(run_list(args))
}

pub(super) fn info(args: &[OsString]) -> ExitCode {
    finish(run_info(args))
}

pub(super) fn resolve(args: &[OsString]) -> ExitCode {
    finish(run_resolve(args))
}

fn comparison_side(
    out: &mut impl Write,
    label: &str,
    index: usize,
    artifact: &ElfArtifact,
    build_id: &str,
    facts: Result<BindingFacts, metadata::ResolutionError>,
) -> Result<(), Failure> {
    writeln!(
        out,
        "{label} elf-index={index} bytes={} build-id={build_id}",
        artifact.revision().length()
    )?;
    match facts {
        Ok(facts) => writeln!(
            out,
            "{label} address-candidate=0x{:x} root-address-candidate=0x{:x} root-offset={} size={} type={:?} byte-order={:?} const-qualified={}",
            facts.address_candidate,
            facts.root_address_candidate,
            facts.root_offset(),
            facts.byte_size,
            facts.kind,
            facts.byte_order,
            facts.const_qualified,
        )?,
        Err(error) => writeln!(out, "{label} resolution-error={error:?}")?,
    }
    Ok(())
}

fn on_side<T>(label: &str, result: Result<T, Failure>) -> Result<T, Failure> {
    result.map_err(|error| match error {
        Failure::Project(message) => Failure::Project(format!("{label}: {message}")),
        Failure::Resource(message) => Failure::Resource(format!("{label}: {message}")),
        other => other,
    })
}

fn run_compare(args: &[OsString]) -> Result<Outcome, Failure> {
    let (before_path, before_index, rest) = selected(args)?;
    let (after_path, after_index, rest) = selected(rest)?;
    let selector = parse_selector(rest)?;
    // Two independently bounded immutable snapshots, even for the same
    // project. No hardware access, no implicit fallback to another ELF.
    let before = on_side("before", snapshot(before_path, before_index))?;
    let after = on_side("after", snapshot(after_path, after_index))?;
    let before_catalog = Catalog::parse(before.bytes(), dwarf::Limits::default())
        .map_err(|error| Failure::Resource(format!("before DWARF catalog: {error:?}")))?;
    let after_catalog = Catalog::parse(after.bytes(), dwarf::Limits::default())
        .map_err(|error| Failure::Resource(format!("after DWARF catalog: {error:?}")))?;
    let result = compare::compare(
        &before_catalog,
        &after_catalog,
        &selector,
        compare::Limits::default(),
    );
    // Both checks must succeed before any report is emitted. This is
    // snapshot evidence, not an atomic two-file filesystem transaction.
    let before_id = on_side("before", verified_identity(&before))?;
    let after_id = on_side("after", verified_identity(&after))?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    writeln!(
        out,
        "offline comparison; addresses are candidates, not XCP bindings"
    )?;
    writeln!(out, "selector={selector:?}")?;
    comparison_side(
        &mut out,
        "before",
        before_index,
        &before,
        &before_id,
        result.before,
    )?;
    comparison_side(
        &mut out,
        "after",
        after_index,
        &after,
        &after_id,
        result.after,
    )?;
    writeln!(out, "outcome={:?}", result.outcome)?;
    out.flush()?;
    Ok(result.outcome)
}

pub(super) fn compare(args: &[OsString]) -> ExitCode {
    match run_compare(args) {
        Ok(Outcome::Unchanged | Outcome::AddressOnly) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::from(1),
        Err(error) => finish(Err(error)),
    }
}
