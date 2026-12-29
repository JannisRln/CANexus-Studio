//! The merge driver in real Git repositories (REQ-GIT-022).

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);
const PROJECT: &str = "schema_version = 1\n\n[project]\nname = \"Merge\"\n";
const PAGE: &str = "schema_version = 1\nname = \"Start\"\n\n[signals]\nb = \"1\"\nd = \"1\"\n";
const FILE: &str = "canexus/notes/a b's.toml";

struct Repository(PathBuf);

impl Repository {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus merge's {}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("canexus/notes")).unwrap();
        let repository = Self(path);
        repository.done(&["init", "-q", "-b", "main"]);
        // A checkout must not depend on the settings of the computer.
        repository.done(&["config", "core.autocrlf", "false"]);
        repository.write("canexus.toml", PROJECT);
        repository.write(FILE, PAGE);
        repository
    }

    fn git(&self, arguments: &[&str]) -> Output {
        Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .current_dir(&self.0)
            .output()
            .expect("Git starts")
    }

    fn done(&self, arguments: &[&str]) {
        let output = self.git(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap()
    }

    fn setup(&self) -> Output {
        cli(&["project", "merge", "--setup", "canexus.toml"], &self.0)
    }

    /// Commits two versions of a file on two branches and merges them.
    fn merge(&self, ours: &str, theirs: &str) -> Output {
        self.done(&["add", "."]);
        self.done(&["commit", "-qm", "base"]);
        self.done(&["checkout", "-qb", "other"]);
        self.write(FILE, theirs);
        self.done(&["commit", "-qam", "theirs"]);
        self.done(&["checkout", "-q", "main"]);
        self.write(FILE, ours);
        self.done(&["commit", "-qam", "ours"]);
        self.git(&["merge", "-q", "--no-edit", "other"])
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Repository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn cli(arguments: &[&str], folder: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(arguments)
        .current_dir(folder)
        .output()
        .expect("CLI process starts")
}

#[test]
fn neighbouring_changes_merge_only_with_the_driver() {
    let ours = PAGE.replace("d =", "ca = \"2\"\nd =");
    let theirs = PAGE.replace("d =", "cb = \"3\"\nd =");
    let plain = Repository::new();
    assert!(!plain.merge(&ours, &theirs).status.success());

    let repository = Repository::new();
    let output = repository.setup();
    assert!(output.status.success(), "{output:?}");
    let attributes = repository.read(".gitattributes");
    assert_eq!(
        attributes,
        "canexus.toml merge=canexus\ncanexus/**/*.toml merge=canexus\n"
    );
    let output = repository.merge(&ours, &theirs);
    assert!(output.status.success(), "{output:?}");
    let both = PAGE.replace("d =", "ca = \"2\"\ncb = \"3\"\nd =");
    assert_eq!(repository.read(FILE), both);
    // A second time changes nothing.
    assert!(repository.setup().status.success());
    assert_eq!(repository.read(".gitattributes"), attributes);
}

#[test]
fn only_a_contradiction_is_marked() {
    let repository = Repository::new();
    assert!(repository.setup().status.success());
    let before = repository.files();
    let output = repository.merge(
        &PAGE
            .replace("Start", "Ours")
            .replace("d =", "ca = \"2\"\nd ="),
        &PAGE
            .replace("Start", "Theirs")
            .replace("d =", "cb = \"3\"\nd ="),
    );
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("changed on both sides: "), "{error}");
    assert!(error.contains(": name"), "{error}");
    let marked = "<<<<<<< ours\nname = \"Ours\"\n=======\nname = \"Theirs\"\n>>>>>>> theirs\n";
    let expected = PAGE
        .replace("name = \"Start\"\n", marked)
        .replace("d =", "ca = \"2\"\ncb = \"3\"\nd =");
    assert_eq!(repository.read(FILE), expected);
    let status = repository.git(&["status", "--porcelain"]);
    assert!(status.stdout.starts_with(b"UU "), "{status:?}");
    assert_eq!(repository.files(), before, "temporary files are left");
}

#[test]
fn a_lost_comment_or_an_unreadable_file_is_left_to_git() {
    for (ours, theirs) in [
        (
            PAGE.replace("Start", "Ours"),
            PAGE.replace("name", "# important\nname")
                .replace("Start", "Theirs"),
        ),
        (PAGE.replace("Start", "Ours"), PAGE.replace("name", "<<")),
    ] {
        let repository = Repository::new();
        assert!(repository.setup().status.success());
        assert!(!repository.merge(&ours, &theirs).status.success());
        let text = repository.read(FILE);
        for (side, other) in [(&ours, "<<<<<<< ours"), (&theirs, ">>>>>>> theirs")] {
            assert!(text.contains(other), "{text}");
            for line in side.lines() {
                assert!(text.contains(line), "{line} is lost in {text}");
            }
        }
    }
}

#[test]
fn a_failure_keeps_the_merge_open() {
    let repository = Repository::new();
    let name = |name: &str| repository.0.join(name).to_str().unwrap().to_owned();
    for arguments in [
        vec!["project".into(), "merge".into()],
        vec![
            "project".into(),
            "merge".into(),
            name("missing"),
            name(FILE),
            name(FILE),
            "7".into(),
            FILE.into(),
        ],
    ] {
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        assert_eq!(cli(&arguments, &repository.0).status.code(), Some(129));
    }
    assert_eq!(repository.read(FILE), PAGE);
}

#[test]
fn outside_of_a_repository_there_is_nothing_to_set_up() {
    let alone = Repository::new();
    fs::rename(alone.0.join(".git"), alone.0.join("no-repository")).unwrap();
    let output = alone.setup();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(!alone.0.join(".gitattributes").exists());
}
