//! Lexical resolution of literal project-relative resource paths.
//!
//! The opened project file determines the base directory. No filesystem
//! access, current-directory lookup, variable expansion or Git dependency
//! occurs during resolution. Paths stay relative to the project file but may
//! leave its directory with `..` (DEV-DEC-052); existence, type and
//! permissions are checked by the resource-opening service.

use std::path::{Path, PathBuf};

/// Invalid project context or literal resource path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProjectPathError {
    /// The caller did not supply an absolute project file location.
    ProjectFileNotAbsolute,
    /// The supplied project location does not identify a file name.
    MissingProjectFileName,
    /// The absolute project location contains parent-directory components.
    ProjectFileHasParentComponents,
    /// The resource is rooted rather than project-relative.
    ResourceNotRelative,
    /// The literal names no file (for example `.` or `data/..`).
    EmptyResource,
    /// Parent components climb above the filesystem root.
    AboveFilesystemRoot,
    /// A workspace expression needs the future expression-resolution layer.
    UnsupportedExpression,
    /// A component contains an ambiguous or nonportable path character.
    InvalidComponent,
}

/// Independent lexical context for one opened project file location.
///
/// The caller supplies the resolved absolute location of the opened project
/// file. Parent-directory components are rejected to keep the lexical base
/// unambiguous. Construction does not open or validate the file, resolve
/// symlinks/reparse points, or create directories. A project loader owns that
/// lifecycle separately.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectPathContext {
    project_dir: PathBuf,
}

fn is_windows_device_name(component: &str) -> bool {
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches([' ', '.']);
    let stem = stem.to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(stem.as_str(), "CONIN$" | "CONOUT$")
        || (stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|number| {
                matches!(
                    number,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            }))
}

impl ProjectPathContext {
    /// Constructs a context from an absolute project file location.
    pub fn new(project_file: &Path) -> Result<Self, ProjectPathError> {
        if !project_file.is_absolute() {
            return Err(ProjectPathError::ProjectFileNotAbsolute);
        }
        if project_file
            .components()
            .any(|component| component == std::path::Component::ParentDir)
        {
            return Err(ProjectPathError::ProjectFileHasParentComponents);
        }
        if project_file.file_name().is_none() {
            return Err(ProjectPathError::MissingProjectFileName);
        }
        let project_dir = project_file
            .parent()
            .ok_or(ProjectPathError::MissingProjectFileName)?
            .to_path_buf();
        Ok(Self { project_dir })
    }

    /// Returns the base directory for all literal project resources.
    #[must_use]
    pub fn project_dir(&self) -> &Path {
        &self.project_dir
    }

    /// Resolves a literal slash-separated path relative to this project
    /// directory.
    ///
    /// Repeated separators and dot components are normalized. Parent
    /// components cancel earlier components and may then leave the project
    /// directory, for example `../build/ecu.elf` next to the checkout
    /// (DEV-DEC-052). Absolute paths, Windows drive/stream syntax,
    /// backslashes, trailing component dots/spaces and workspace expressions
    /// are rejected rather than reinterpreted differently on another host.
    ///
    /// This is lexical resolution only. The returned path may not exist and
    /// symlinks are resolved by the operating system when it is opened.
    pub fn resolve_literal(&self, resource: &str) -> Result<PathBuf, ProjectPathError> {
        if resource.starts_with('/') || resource.starts_with('\\') {
            return Err(ProjectPathError::ResourceNotRelative);
        }
        if resource.contains("${") {
            return Err(ProjectPathError::UnsupportedExpression);
        }

        let mut relative = PathBuf::new();
        let mut ups = 0usize;
        for component in resource.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    if !relative.pop() {
                        ups += 1;
                    }
                }
                _ => {
                    if component.ends_with(' ')
                        || component.ends_with('.')
                        || is_windows_device_name(component)
                        || component.chars().any(|character| {
                            character.is_control()
                                || matches!(
                                    character,
                                    '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*'
                                )
                        })
                    {
                        return Err(ProjectPathError::InvalidComponent);
                    }
                    relative.push(component);
                }
            }
        }

        if relative.as_os_str().is_empty() {
            return Err(ProjectPathError::EmptyResource);
        }
        let mut base = self.project_dir.clone();
        for _ in 0..ups {
            if !base.pop() {
                return Err(ProjectPathError::AboveFilesystemRoot);
            }
        }
        Ok(base.join(relative))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> PathBuf {
        std::env::current_dir()
            .unwrap()
            .join("project-path-fixture")
    }

    fn context(directory: &str) -> ProjectPathContext {
        ProjectPathContext::new(&root().join(directory).join("canexus.toml")).unwrap()
    }

    #[test]
    fn separate_checkouts_resolve_the_same_reference_independently() {
        let a = context("checkout-a");
        let b = context("checkout-b");
        let reference = "network/engine.dbc";
        assert_eq!(
            a.resolve_literal(reference).unwrap(),
            root().join("checkout-a").join("network").join("engine.dbc")
        );
        assert_eq!(
            b.resolve_literal(reference).unwrap(),
            root().join("checkout-b").join("network").join("engine.dbc")
        );
        assert_ne!(
            a.resolve_literal(reference).unwrap(),
            b.resolve_literal(reference).unwrap()
        );
    }

    #[test]
    fn resolves_from_the_project_file_directory_not_the_process_directory() {
        let file = root().join("ecu").join("configs").join("custom.toml");
        let context = ProjectPathContext::new(&file).unwrap();
        assert_eq!(context.project_dir(), file.parent().unwrap());
        assert_eq!(
            context.resolve_literal("data/engine.dbc").unwrap(),
            root()
                .join("ecu")
                .join("configs")
                .join("data")
                .join("engine.dbc")
        );
    }

    #[test]
    fn normalizes_without_requiring_any_files_to_exist() {
        let context = context("relocated");
        assert_eq!(
            context
                .resolve_literal("./network//sub/../engine.dbc")
                .unwrap(),
            context.project_dir().join("network").join("engine.dbc")
        );
        assert_eq!(
            context.resolve_literal("data/../engine.dbc").unwrap(),
            context.project_dir().join("engine.dbc")
        );
    }

    #[test]
    fn parent_components_may_leave_the_project_directory() {
        let context = context("ecu");
        let parent = context.project_dir().parent().unwrap();
        assert_eq!(
            context.resolve_literal("../build/ecu.elf").unwrap(),
            parent.join("build").join("ecu.elf")
        );
        assert_eq!(
            context.resolve_literal("a/../../other.dbc").unwrap(),
            parent.join("other.dbc")
        );
        assert_eq!(
            context.resolve_literal("../ecu/engine.dbc").unwrap(),
            context.project_dir().join("engine.dbc")
        );
        let deep = "../".repeat(64) + "engine.dbc";
        assert_eq!(
            context.resolve_literal(&deep),
            Err(ProjectPathError::AboveFilesystemRoot)
        );
        for resource in ["..", "../..", "a/../.."] {
            assert_eq!(
                context.resolve_literal(resource),
                Err(ProjectPathError::EmptyResource)
            );
        }
    }

    #[test]
    fn rejects_empty_rooted_and_ambiguous_platform_paths() {
        let context = context("ecu");
        for resource in ["", ".", "./", "data/.."] {
            assert_eq!(
                context.resolve_literal(resource),
                Err(ProjectPathError::EmptyResource)
            );
        }
        for resource in ["/etc/engine.dbc", "\\server\\share", "//server/share"] {
            assert_eq!(
                context.resolve_literal(resource),
                Err(ProjectPathError::ResourceNotRelative)
            );
        }
        for resource in [
            "C:/engine.dbc",
            "C:engine.dbc",
            "data\\engine.dbc",
            "data/.. /engine.dbc",
            "data/file.",
            "data/file:stream",
            "data/engine\0.dbc",
        ] {
            assert_eq!(
                context.resolve_literal(resource),
                Err(ProjectPathError::InvalidComponent)
            );
        }
    }

    #[test]
    fn rejects_windows_reserved_device_names_but_accepts_similar_names() {
        let context = context("ecu");
        for resource in [
            "CON",
            "con.txt",
            "NUL.dbc",
            "dir/AuX.log",
            "PRN",
            "COM1",
            "com9.dbc",
            "LPT1",
            "lpt9.txt",
            "COM¹",
            "LPT².log",
            "CONIN$",
            "CONOUT$.txt",
        ] {
            assert_eq!(
                context.resolve_literal(resource),
                Err(ProjectPathError::InvalidComponent),
                "{resource:?} should be rejected",
            );
        }
        for resource in ["CONSOLE.dbc", "printer.txt", "COM0", "LPT10", "NULS"] {
            assert!(
                context.resolve_literal(resource).is_ok(),
                "{resource:?} should remain valid",
            );
        }
    }

    #[test]
    fn rejects_project_file_paths_with_parent_components() {
        let base = if cfg!(windows) {
            Path::new(r"C:\work")
        } else {
            Path::new("/work")
        };
        let ambiguous = base
            .join("ecu")
            .join("..")
            .join("other")
            .join("canexus.toml");
        assert!(ambiguous.is_absolute());
        assert_eq!(
            ProjectPathContext::new(&ambiguous),
            Err(ProjectPathError::ProjectFileHasParentComponents)
        );
        assert!(ProjectPathContext::new(&base.join("ecu").join("canexus.toml")).is_ok());
    }

    #[test]
    fn rejects_unresolved_expressions_and_relative_project_file_locations() {
        let context = context("ecu");
        for resource in ["${workspaceFolder}/engine.dbc", "data/${unknown}.dbc"] {
            assert_eq!(
                context.resolve_literal(resource),
                Err(ProjectPathError::UnsupportedExpression)
            );
        }
        assert_eq!(
            ProjectPathContext::new(Path::new("canexus.toml")),
            Err(ProjectPathError::ProjectFileNotAbsolute)
        );
    }
}
