//! Read-only package and project dependency inspection. No library or device is loaded.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::ExitCode,
};

use canexus_core::plugin_package::{self, trust::Store, Target, MAX_ROOTS};
use canexus_project::{load, PluginState, Severity};

const HELP: &str = "canexus-cli plugins check PROJECT --root ABSOLUTE_DIRECTORY [--root DIRECTORY ...] [--trust-store ABSOLUTE_FILE] [--verify-integrity]\n\
    canexus-cli plugins inspect ABSOLUTE_PACKAGE_DIRECTORY\n\
    Check exit 0: compatible and approved (and integrity verified if requested); 1: unavailable/unapproved/invalid declaration or failed integrity; 2: usage or catalog/store failure.\n\
    Inspect verifies all declared artifact digests without approving them (0: valid, 1: invalid, 2: usage).\n\
    Neither command validates the executable ABI or executes plugins.";

struct Options {
    project: PathBuf,
    roots: Vec<PathBuf>,
    trust: Option<PathBuf>,
    verify_integrity: bool,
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
    let mut verify_integrity = false;
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        if flag == "--verify-integrity" {
            if verify_integrity {
                return Err(());
            }
            verify_integrity = true;
            continue;
        }
        let path = PathBuf::from(options.next().ok_or(())?);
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
        verify_integrity,
    })
}

pub fn run(arguments: &[OsString]) -> ExitCode {
    if matches!(arguments, [arg] if arg == "--help" || arg == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if let [sub, directory] = arguments {
        if sub == "inspect" {
            let directory = PathBuf::from(directory);
            if !directory.is_absolute() {
                eprintln!("{HELP}");
                return ExitCode::from(2);
            }
            return inspect(&directory);
        }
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

fn inspect(directory: &Path) -> ExitCode {
    let package = match plugin_package::inspect_package(directory) {
        Ok(package) => package,
        Err(error) => {
            eprintln!("invalid package: {error:?}");
            return ExitCode::from(1);
        }
    };
    let manifest = package.manifest();
    let [major, minor, patch] = manifest.version();
    println!(
        "{} {}.{}.{} {:?} host-contract={} manifest-sha256={}",
        manifest.id(),
        major,
        minor,
        patch,
        manifest.kind(),
        manifest.host_contract(),
        package.manifest_digest()
    );
    for artifact in manifest.artifacts() {
        println!(
            "{:?} {} bytes sha256={}",
            artifact.target, artifact.size, artifact.sha256
        );
    }
    match plugin_package::verify_integrity(&package) {
        Ok(()) => {
            println!("integrity-verified; no approval or ABI validation; no code executed");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("integrity-failed: {error:?}");
            ExitCode::from(1)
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
                if options.verify_integrity {
                    let result = catalog
                        .resolve(row.requirement.requirement(), target)
                        .and_then(|package| {
                            plugin_package::verify_integrity(package)
                                .map_err(plugin_package::ResolveError::InvalidPackage)
                        });
                    match result {
                        Ok(()) => println!("{} integrity-verified", pin.id()),
                        Err(error) => {
                            println!("{} integrity-failed {error:?}", pin.id());
                            clean = false;
                        }
                    }
                }
            }
        }
    }
    println!(
        "{} requirement(s); no code executed",
        project.definition.plugins.len()
    );
    Ok(clean)
}
