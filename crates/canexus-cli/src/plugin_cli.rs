//! Read-only project dependency inspection. No library or device is loaded.

use std::{ffi::OsString, path::PathBuf, process::ExitCode};

use canexus_core::plugin_package::{self, trust::Store, Target, MAX_ROOTS};
use canexus_project::{load, PluginState, Severity};

const HELP: &str = "canexus-cli plugins check PROJECT --root ABSOLUTE_DIRECTORY [--root DIRECTORY ...] [--trust-store ABSOLUTE_FILE]\n\
    Exit 0: all declared metadata compatible and approved; 1: unavailable/unapproved/invalid declaration; 2: usage or I/O failure.\n\
    Approval is metadata only, not binary integrity or ABI validation. Never executes plugins.";

struct Options {
    project: PathBuf,
    roots: Vec<PathBuf>,
    trust: Option<PathBuf>,
}

fn parse(arguments: &[OsString]) -> Result<Options, ()> {
    let [sub, project, options @ ..] = arguments else {
        return Err(());
    };
    if sub != "check" {
        return Err(());
    }
    let mut roots = Vec::new();
    let mut trust = None;
    let (pairs, rest) = options.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(());
    }
    for [flag, path] in pairs {
        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err(());
        }
        if flag == "--root" && roots.len() < MAX_ROOTS {
            roots.push(path);
        } else if flag == "--trust-store" && trust.is_none() {
            trust = Some(path);
        } else {
            return Err(());
        }
    }
    if roots.is_empty() {
        return Err(());
    }
    Ok(Options {
        project: PathBuf::from(project),
        roots,
        trust,
    })
}

pub fn run(arguments: &[OsString]) -> ExitCode {
    if matches!(arguments, [arg] if arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let Ok(options) = parse(arguments) else {
        eprintln!("{HELP}");
        return ExitCode::from(2);
    };
    match check(options) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(error) => {
            eprintln!("canexus-cli: {error}");
            ExitCode::from(2)
        }
    }
}

fn check(options: Options) -> Result<bool, String> {
    let file = crate::project_cli::absolute_argument(&options.project)
        .map_err(|error| error.to_string())?;
    let project = load(&file).map_err(|error| error.to_string())?;
    let target = Target::current().ok_or("unsupported plugin target")?;
    let catalog = plugin_package::discover(&options.roots)
        .map_err(|error| format!("catalog: {:?}: {:?}", error.path, error.problem))?;
    let trust = options
        .trust
        .as_deref()
        .map(Store::load)
        .transpose()
        .map_err(|error| format!("local trust: {error:?}"))?
        .unwrap_or_default();
    let mut clean = true;
    for diagnostic in &project.diagnostics {
        if diagnostic.severity == Severity::Error
            && (diagnostic.key_path == "plugins" || diagnostic.key_path.starts_with("plugins."))
        {
            eprintln!("invalid declaration: {diagnostic}");
            clean = false;
        }
    }
    for row in project.definition.plugins.resolve(&catalog, target, &trust) {
        match row.state {
            PluginState::Unavailable(error) => {
                println!("{} unavailable {error:?}", row.requirement.id());
                clean = false;
            }
            PluginState::Available { pin, approved } => {
                let [major, minor, patch] = pin.version();
                println!(
                    "{} {}.{}.{} {:?} {} manifest-sha256={}",
                    pin.id(),
                    major,
                    minor,
                    patch,
                    pin.target(),
                    if approved {
                        "approved-metadata"
                    } else {
                        "unapproved"
                    },
                    pin.manifest_sha256()
                );
                clean &= approved;
            }
        }
    }
    println!(
        "{} requirement(s); no code executed",
        project.definition.plugins.len()
    );
    Ok(clean)
}
