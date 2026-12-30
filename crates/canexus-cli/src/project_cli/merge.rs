//! `canexus-cli project merge`: optional merge driver for Git (REQ-GIT-022).
//!
//! Git calls it for a file that both sides changed. It never does worse than
//! Git alone: what merges line by line stays as Git merges it.

use super::{absolute_argument, strip_verbatim};
use canexus_project::{
    discovery::Kind, load, merge_file_versions, FileMerge, MAX_PROJECT_FILE_BYTES,
};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

pub(super) const HELP: &str = "\
  canexus-cli project merge --setup <PATH_TO_CANEXUS_TOML>
    Let Git merge the project files of this clone by value, with this program. Sets
    merge.canexus in the configuration of the clone and names the files in .gitattributes
    beside the project file. Every clone needs it once; without it, Git merges line by line.
  canexus-cli project merge <BASE> <OURS> <THEIRS> <MARKER_SIZE> <PATH>
    The merge driver, called by Git. Writes the result to OURS. Exit 0: merged;
    1: values were changed differently and are marked in the file; 129: not merged.";

/// Tells Git that the driver failed. A smaller number would mean a conflict,
/// and Git would leave a file without the changes of the other side.
const FAILED: u8 = 129;

pub(super) fn run(arguments: &[OsString]) -> ExitCode {
    let result = match arguments {
        [flag, project] if flag == "--setup" => match setup(Path::new(project)) {
            Ok(report) => {
                println!("{report}");
                return ExitCode::SUCCESS;
            }
            Err(error) => {
                eprintln!("canexus-cli: {error}");
                return ExitCode::from(2);
            }
        },
        [base, ours, theirs, size, path] => merge(
            [base, ours, theirs].map(Path::new),
            size,
            &path.to_string_lossy(),
        ),
        _ => {
            eprintln!("canexus-cli: usage:\n{HELP}");
            return ExitCode::from(FAILED);
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("canexus-cli: project merge: {error}");
            ExitCode::from(FAILED)
        }
    }
}

/// Merges three versions into the file of the second one. Returns whether
/// nothing is left to decide.
fn merge(files: [&Path; 3], size: &OsStr, path: &str) -> io::Result<bool> {
    let lines = merge_lines(files, size)?;
    if lines.clean && std::str::from_utf8(&lines.text).is_ok_and(readable) {
        fs::write(files[1], &lines.text)?;
        return Ok(true);
    }
    let [base, ours, theirs] = files.map(read);
    let (base, ours, theirs) = (base?, ours?, theirs?);
    // Two new files with the same name are not two versions of one thing.
    let merged = match (base, ours, theirs) {
        (Some(base), Some(ours), Some(theirs)) if !base.trim().is_empty() => {
            merge_file_versions(path, &base, &ours, &theirs).ok()
        }
        _ => None,
    };
    match merged {
        Some(FileMerge::Merged(text)) => {
            fs::write(files[1], text)?;
            Ok(true)
        }
        Some(FileMerge::Conflicts {
            ours,
            theirs,
            conflicts,
        }) => {
            let marked = marked(files[1], size, &ours, &theirs)?;
            fs::write(files[1], marked)?;
            for conflict in conflicts {
                eprintln!("canexus-cli: changed on both sides: {conflict}");
            }
            Ok(false)
        }
        None => {
            fs::write(files[1], &lines.text)?;
            if lines.clean {
                eprintln!("canexus-cli: {path}: not valid after the merge");
            }
            Ok(false)
        }
    }
}

fn readable(text: &str) -> bool {
    // An unchanged file merged with itself is only read.
    merge_file_versions("", text, text, text).is_ok()
}

/// Text of a file, if it can be one of a project.
fn read(path: &Path) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(MAX_PROJECT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PROJECT_FILE_BYTES {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

struct Lines {
    text: Vec<u8>,
    clean: bool,
}

/// What Git does without a driver.
fn merge_lines([base, ours, theirs]: [&Path; 3], size: &OsStr) -> io::Result<Lines> {
    let size = size
        .to_str()
        .and_then(|size| size.parse::<u16>().ok())
        .ok_or_else(|| io::Error::other("the marker size is not a number"))?;
    let output = Command::new("git")
        .args(["merge-file", "-p", "-q", "--marker-size", &size.to_string()])
        .args(["-L", "ours", "-L", "base", "-L", "theirs"])
        .arg("--")
        .args([ours, base, theirs])
        .stdin(Stdio::null())
        .output()?;
    match output.status.code() {
        Some(conflicts @ 0..=127) => Ok(Lines {
            text: output.stdout,
            clean: conflicts == 0,
        }),
        _ => Err(io::Error::other(format!(
            "git merge-file: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
    }
}

/// One text with conflict markers around the lines that differ.
fn marked(beside: &Path, size: &OsStr, ours: &str, theirs: &str) -> io::Result<Vec<u8>> {
    // Without a common text, Git marks just the lines that are not the same.
    let base = Temporary::new(beside, "base", "")?;
    let ours = Temporary::new(beside, "ours", ours)?;
    let theirs = Temporary::new(beside, "theirs", theirs)?;
    Ok(merge_lines([&base.0, &ours.0, &theirs.0], size)?.text)
}

/// A file beside the temporary files of Git, deleted after use.
struct Temporary(PathBuf);

impl Temporary {
    fn new(beside: &Path, name: &str, text: &str) -> io::Result<Self> {
        let mut path = beside.as_os_str().to_owned();
        path.push(format!(".{}.{name}", std::process::id()));
        let path = PathBuf::from(path);
        let mut file = fs::File::create_new(&path)?;
        let temporary = Self(path);
        file.write_all(text.as_bytes())?;
        Ok(temporary)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Registers the driver in the clone and the files in `.gitattributes`.
fn setup(project: &Path) -> Result<String, String> {
    let file = absolute_argument(project)
        .map_err(|error| format!("cannot resolve `{}`: {error}", project.display()))?;
    let loaded =
        load(&file).map_err(|error| format!("cannot load `{}`: {error}", file.display()))?;
    let folder = file.parent().ok_or("the project has no folder")?;
    let program = std::env::current_exe()
        .map(strip_verbatim)
        .map_err(|error| format!("cannot find this program: {error}"))?;
    let program = program
        .to_str()
        .ok_or("the path of this program is not valid Unicode")?;
    // Git runs the command in a shell, also on Windows.
    let program = if cfg!(windows) {
        program.replace('\\', "/")
    } else {
        program.to_owned()
    };
    let program = program.replace('\'', "'\\''");
    let name = file.file_name().and_then(OsStr::to_str).unwrap_or_default();
    let mut wanted = vec![attribute(name)];
    for root in Kind::ALL
        .into_iter()
        .flat_map(|kind| loaded.definition.discovery.roots(kind))
    {
        // One line for all usual folders.
        let folder = if root.starts_with("canexus/") {
            "canexus"
        } else {
            &root
        };
        let line = attribute(&format!("{folder}/**/*.toml"));
        if !wanted.contains(&line) {
            wanted.push(line);
        }
    }

    for (key, value) in [
        ("merge.canexus.name", "CANexus project files".to_owned()),
        (
            "merge.canexus.driver",
            format!("'{program}' project merge %O %A %B %L %P"),
        ),
    ] {
        let output = Command::new("git")
            .args(["config", "--local", key, &value])
            .current_dir(folder)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("cannot run Git: {error}"))?;
        if !output.status.success() {
            let error = String::from_utf8_lossy(&output.stderr);
            return Err(format!("git config: {}", error.trim()));
        }
    }
    let attributes = folder.join(".gitattributes");
    let added = add_lines(&attributes, &wanted)
        .map_err(|error| format!("cannot change `{}`: {error}", attributes.display()))?;
    Ok(format!(
        "Git merges the project files of this clone by value.\n{}: {}",
        attributes.display(),
        if added {
            "changed; commit it, so that other clones only need this command"
        } else {
            "unchanged"
        }
    ))
}

fn attribute(pattern: &str) -> String {
    if pattern.contains([' ', '"', '\\']) {
        let quoted = pattern.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{quoted}\" merge=canexus")
    } else {
        format!("{pattern} merge=canexus")
    }
}

/// Appends the lines that a file does not have yet.
fn add_lines(path: &Path, wanted: &[String]) -> io::Result<bool> {
    let text = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
        Ok(metadata) if !metadata.is_file() => {
            return Err(io::Error::other("it is not a regular file"))
        }
        Ok(_) => fs::read_to_string(path)?,
    };
    let ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut added = String::new();
    for line in wanted {
        if !text.lines().any(|known| known.trim() == line) {
            if added.is_empty() && !text.is_empty() && !text.ends_with('\n') {
                added.push_str(ending);
            }
            added.push_str(line);
            added.push_str(ending);
        }
    }
    if added.is_empty() {
        return Ok(false);
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    file.write_all(added.as_bytes())?;
    Ok(true)
}
