//! Owner-selected local package operations and diagnostics. No native code is loaded.

use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::ExitCode,
};

use canexus_core::{
    plugin_host::{Requirement, Version},
    plugin_package::{
        self,
        trust::{Pin, Store, TrustError},
        Package, Sha256Digest, Target, MAX_ROOTS,
    },
};
use canexus_project::{load, PluginState, Severity};

const HELP: &str = "canexus-cli plugins check PROJECT --root ABSOLUTE_DIRECTORY [--root DIRECTORY ...] [--trust-store ABSOLUTE_FILE] [--verify-integrity]\n\
    canexus-cli plugins inspect ABSOLUTE_PACKAGE_DIRECTORY\n\
    Check exit 0: compatible and approved (and integrity verified if requested); 1: unavailable/unapproved/invalid declaration or failed integrity; 2: usage or catalog/store failure.\n\
    Inspect verifies all declared artifact digests without approving them (0: valid, 1: invalid, 2: usage).\n\
    canexus-cli plugins list ABSOLUTE_ROOT [--trust-store ABSOLUTE_FILE] [--verify-integrity]\n\
    canexus-cli plugins install ABSOLUTE_ROOT ABSOLUTE_SOURCE\n\
    canexus-cli plugins update ABSOLUTE_ROOT ABSOLUTE_SOURCE EXPECTED_MANIFEST_SHA256\n\
    canexus-cli plugins uninstall ABSOLUTE_ROOT ID MAJOR.MINOR.PATCH EXPECTED_MANIFEST_SHA256\n\
    canexus-cli plugins trust-list ABSOLUTE_STORE\n\
    canexus-cli plugins approve ABSOLUTE_STORE ABSOLUTE_PACKAGE EXPECTED_MANIFEST_SHA256\n\
    canexus-cli plugins revoke ABSOLUTE_STORE ID MAJOR.MINOR.PATCH MANIFEST_SHA256\n\
    Mutations require owner-protected local paths and stopped affected runtimes.\n\
    Approve only after independent review of the exact native release and its dependencies.\n\
    Approval is not a project grant or an activation. No command validates the executable ABI or executes plugins.";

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
    if let Some(result) = management(arguments) {
        return result;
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

fn usage_error() -> ExitCode {
    eprintln!("{HELP}");
    ExitCode::from(2)
}

fn operation(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("canexus-cli: {error}");
            ExitCode::from(1)
        }
    }
}

fn digest(argument: &OsStr) -> Option<Sha256Digest> {
    Sha256Digest::parse(argument.to_str()?).ok()
}

fn version(argument: &OsStr) -> Option<Version> {
    let mut parts = argument.to_str()?.split('.');
    let mut version = [0; 3];
    for component in &mut version {
        let part = parts.next()?;
        if part.is_empty()
            || !part.bytes().all(|byte| byte.is_ascii_digit())
            || (part.len() > 1 && part.starts_with('0'))
        {
            return None;
        }
        *component = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

fn management(arguments: &[OsString]) -> Option<ExitCode> {
    let command = arguments.first()?.to_str()?;
    let result = match command {
        "list" => list(arguments),
        "install" => match arguments {
            [_, root, source]
                if Path::new(root).is_absolute() && Path::new(source).is_absolute() =>
            {
                operation(
                    plugin_package::install(Path::new(root), Path::new(source))
                        .map(|package| {
                            print_package(&package);
                            println!("installed; not approved or activated by installation");
                        })
                        .map_err(|error| format!("install: {error:?}")),
                )
            }
            _ => usage_error(),
        },
        "update" => match arguments {
            [_, root, source, expected]
                if Path::new(root).is_absolute() && Path::new(source).is_absolute() =>
            {
                let Some(expected) = digest(expected) else {
                    return Some(usage_error());
                };
                operation(
                    plugin_package::update(Path::new(root), Path::new(source), expected)
                        .map(|update| {
                            print_package(&update.package);
                            println!("updated; no approval or activation inherited");
                            report_retained(update.retained_previous.as_deref());
                        })
                        .map_err(|error| format!("update: {error:?}")),
                )
            }
            _ => usage_error(),
        },
        "uninstall" => match arguments {
            [_, root, id, release, expected] if Path::new(root).is_absolute() => {
                let (Some(id), Some(release), Some(expected)) =
                    (id.to_str(), version(release), digest(expected))
                else {
                    return Some(usage_error());
                };
                operation(
                    plugin_package::uninstall_exact(Path::new(root), id, release, expected)
                        .map(|removal| {
                            println!("{id} uninstalled; trust pins unchanged");
                            report_retained(removal.retained_stage.as_deref());
                        })
                        .map_err(|error| format!("uninstall: {error:?}")),
                )
            }
            _ => usage_error(),
        },
        "trust-list" => match arguments {
            [_, store] if Path::new(store).is_absolute() => operation(
                Store::load(Path::new(store))
                    .map(|store| {
                        for pin in store.approvals() {
                            print_pin(pin);
                        }
                    })
                    .map_err(|error| format!("local trust: {error:?}")),
            ),
            _ => usage_error(),
        },
        "approve" => match arguments {
            [_, store, package, expected]
                if Path::new(store).is_absolute() && Path::new(package).is_absolute() =>
            {
                let Some(expected) = digest(expected) else {
                    return Some(usage_error());
                };
                operation(approve(Path::new(store), Path::new(package), expected))
            }
            _ => usage_error(),
        },
        "revoke" => match arguments {
            [_, store, id, release, expected] if Path::new(store).is_absolute() => {
                let (Some(id), Some(release), Some(expected)) =
                    (id.to_str(), version(release), digest(expected))
                else {
                    return Some(usage_error());
                };
                operation(revoke(Path::new(store), id, release, expected))
            }
            _ => usage_error(),
        },
        _ => return None,
    };
    Some(result)
}

fn report_retained(path: Option<&Path>) {
    if let Some(path) = path {
        eprintln!("owner cleanup required: {}", path.display());
    }
}

fn print_pin(pin: &Pin) {
    let [major, minor, patch] = pin.version();
    println!(
        "{} {major}.{minor}.{patch} {:?} approved-metadata manifest-sha256={}",
        pin.id(),
        pin.target(),
        pin.manifest_sha256()
    );
}

fn approve(store: &Path, directory: &Path, expected: Sha256Digest) -> Result<(), String> {
    let target = Target::current().ok_or("unsupported plugin target")?;
    let package =
        plugin_package::inspect_package(directory).map_err(|error| format!("{error:?}"))?;
    if package.manifest_digest() != expected {
        return Err("manifest identity changed; inspect the package again".into());
    }
    let manifest = package.manifest();
    package
        .check(
            Requirement {
                id: manifest.id(),
                minimum: manifest.version(),
                maximum_exclusive: None,
            },
            target,
        )
        .map_err(|error| format!("metadata compatibility: {error:?}"))?;
    let pin = Pin::candidate(&package, target).map_err(|error| format!("{error:?}"))?;
    Store::edit(store, |store| {
        plugin_package::verify_integrity(&package)?;
        store.approve(pin.clone())
    })
    .map_err(|error| format!("approve: {error:?}"))?;
    print_pin(&pin);
    println!("local content approval only; no ABI validation, project grant or activation");
    Ok(())
}

fn revoke(store: &Path, id: &str, version: Version, digest: Sha256Digest) -> Result<(), String> {
    let target = Target::current().ok_or("unsupported plugin target")?;
    let pin = Pin::new(id, version, target, digest).map_err(|error| format!("{error:?}"))?;
    Store::edit(store, |store| {
        if store.revoke(&pin) {
            Ok(())
        } else {
            Err(TrustError::Unapproved)
        }
    })
    .map_err(|error| format!("revoke: {error:?}"))?;
    println!("{id} local approval revoked; no live runtime was stopped");
    Ok(())
}

fn list(arguments: &[OsString]) -> ExitCode {
    let [_, root, options @ ..] = arguments else {
        return usage_error();
    };
    let root = PathBuf::from(root);
    if !root.is_absolute() {
        return usage_error();
    }
    let mut verify = false;
    let mut trust = None;
    let mut options = options.iter();
    while let Some(option) = options.next() {
        if option == "--verify-integrity" && !verify {
            verify = true;
        } else if option == "--trust-store" && trust.is_none() {
            let Some(path) = options.next().map(PathBuf::from) else {
                return usage_error();
            };
            if !path.is_absolute() {
                return usage_error();
            }
            trust = Some(path);
        } else {
            return usage_error();
        }
    }
    operation(list_packages(root, trust.as_deref(), verify))
}

fn list_packages(root: PathBuf, trust: Option<&Path>, verify: bool) -> Result<(), String> {
    let target = Target::current().ok_or("unsupported plugin target")?;
    let trust = trust
        .map(Store::load)
        .transpose()
        .map_err(|error| format!("local trust: {error:?}"))?
        .unwrap_or_default();
    let catalog = plugin_package::discover(&[root])
        .map_err(|error| format!("catalog: {:?}: {:?}", error.path, error.problem))?;
    let mut clean = true;
    println!("external package inventory; dependency plan, runtime and project authorization not queried");
    for entry in catalog.entries() {
        match &entry.result {
            Ok(package) => {
                print_package(package);
                let manifest = package.manifest();
                match package.check(
                    Requirement {
                        id: manifest.id(),
                        minimum: manifest.version(),
                        maximum_exclusive: None,
                    },
                    target,
                ) {
                    Ok(()) => println!("  metadata-compatible; executable ABI not validated"),
                    Err(error) => {
                        println!("  metadata-incompatible: {error:?}");
                        clean = false;
                    }
                }
                let approved =
                    Pin::candidate(package, target).is_ok_and(|pin| trust.is_approved(&pin));
                println!(
                    "  {}",
                    if approved {
                        "approved-metadata"
                    } else {
                        "unapproved"
                    }
                );
                if verify {
                    match plugin_package::verify_integrity(package) {
                        Ok(()) => println!("  integrity-verified"),
                        Err(error) => {
                            println!("  integrity-failed: {error:?}");
                            clean = false;
                        }
                    }
                } else {
                    println!("  integrity-not-checked");
                }
            }
            Err(error) => {
                println!("{:?} invalid-package: {error:?}", entry.path);
                clean = false;
            }
        }
    }
    if clean {
        Ok(())
    } else {
        Err("one or more installed packages are invalid or incompatible".into())
    }
}

fn print_package(package: &Package) {
    let manifest = package.manifest();
    let [major, minor, patch] = manifest.version();
    println!(
        "{} {major}.{minor}.{patch} {:?} host-contract={} manifest-sha256={}",
        manifest.id(),
        manifest.kind(),
        manifest.host_contract(),
        package.manifest_digest()
    );
    println!("  requested-capabilities={:?}", manifest.capabilities());
    for dependency in manifest.dependencies() {
        let requirement = dependency.requirement();
        println!(
            "  requires {} minimum={:?} maximum-exclusive={:?}",
            requirement.id, requirement.minimum, requirement.maximum_exclusive
        );
    }
    for folder in manifest.project_folders() {
        println!("  project-folder={folder}");
    }
    for artifact in manifest.artifacts() {
        println!(
            "{:?} {} bytes sha256={}",
            artifact.target, artifact.size, artifact.sha256
        );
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
    print_package(&package);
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

fn check_plan(
    catalog: &plugin_package::Catalog,
    roots: &[Requirement<'_>],
    target: Target,
    trust: &Store,
    verify_integrity: bool,
) -> bool {
    if roots.is_empty() {
        return true;
    }
    let packages = match catalog.plan(roots, target) {
        Ok(packages) => packages,
        Err(error) => {
            println!("dependency-plan unavailable: {error:?}");
            return false;
        }
    };
    println!("dependency-plan (metadata only; dependencies first):");
    let mut clean = true;
    for package in packages {
        let id = package.manifest().id();
        println!("  {id}");
        if roots.iter().any(|root| root.id == id) {
            // The project check below already reports each declared root.
            continue;
        }
        let approved = Pin::candidate(package, target).is_ok_and(|pin| trust.is_approved(&pin));
        println!(
            "  {id} transitive {}",
            if approved {
                "approved-metadata"
            } else {
                "unapproved"
            }
        );
        clean &= approved;
        if verify_integrity {
            match plugin_package::verify_integrity(package) {
                Ok(()) => println!("  {id} integrity-verified"),
                Err(error) => {
                    println!("  {id} integrity-failed {error:?}");
                    clean = false;
                }
            }
        }
    }
    clean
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
    let requirements: Vec<_> = project
        .definition
        .plugins
        .iter()
        .map(|requirement| requirement.requirement())
        .collect();
    let mut clean = check_plan(
        &catalog,
        &requirements,
        target,
        &trust,
        options.verify_integrity,
    );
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
