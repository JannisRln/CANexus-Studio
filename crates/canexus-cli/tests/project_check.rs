use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus-project-check-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn check(path: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["project", "check"])
        .arg(path)
        .output()
        .expect("CLI process starts")
}

fn check_from(path: &std::path::Path, cwd: &std::path::Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .args(["project", "check"])
        .arg(path)
        .current_dir(cwd)
        .output()
        .expect("CLI process starts")
}

fn out(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn err(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const CLEAN: &str = "schema_version = 1\n[project]\nname = \"demo\"\n[resources]\ndbc = [\"${workspaceFolder}/a.dbc\"]\n";

#[test]
fn clean_project_exits_zero() {
    let dir = Dir::new();
    dir.write("a.dbc", "");
    let file = dir.write("canexus.toml", CLEAN);
    let output = check(&file);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        out(&output),
        err(&output)
    );
    let text = out(&output);
    assert!(text.contains("dbc ${workspaceFolder}/a.dbc -> "), "{text}");
    assert!(text.contains("a.dbc [present]"), "{text}");
    assert!(
        text.contains("summary: 0 error(s), 0 warning(s), 1 resource(s)"),
        "{text}"
    );
}

#[test]
fn project_copies_resolve_resources_independently_from_unrelated_cwd() {
    let dir = Dir::new();
    let copy_a = dir.0.join("copy-a");
    let copy_b = dir.0.join("copy-b");
    let unrelated = dir.0.join("unrelated");
    fs::create_dir_all(copy_a.join("resources")).unwrap();
    fs::create_dir_all(copy_b.join("resources")).unwrap();
    fs::create_dir_all(&unrelated).unwrap();

    let manifest = "schema_version = 1\n[project]\nname = \"same-project\"\n[resources]\ndbc = [\"resources/network.dbc\"]\n";
    let project_a = copy_a.join("canexus.toml");
    let project_b = copy_b.join("canexus.toml");
    fs::write(&project_a, manifest).unwrap();
    fs::write(&project_b, manifest).unwrap();
    fs::write(copy_a.join("resources/network.dbc"), "from copy a").unwrap();
    fs::write(copy_b.join("resources/network.dbc"), "from copy b").unwrap();

    let output_a = check_from(&project_a, &unrelated);
    let output_b = check_from(&project_b, &unrelated);
    assert_eq!(output_a.status.code(), Some(0), "{}", out(&output_a));
    assert_eq!(output_b.status.code(), Some(0), "{}", out(&output_b));
    let resource_a = PathBuf::from("copy-a")
        .join("resources")
        .join("network.dbc")
        .display()
        .to_string();
    let resource_b = PathBuf::from("copy-b")
        .join("resources")
        .join("network.dbc")
        .display()
        .to_string();
    assert!(out(&output_a).contains(&format!("{resource_a} [present]")));
    assert!(out(&output_b).contains(&format!("{resource_b} [present]")));
    assert!(!out(&output_a).contains(&resource_b));
    assert!(!out(&output_b).contains(&resource_a));

    fs::remove_file(copy_b.join("resources/network.dbc")).unwrap();
    let output_b_missing = check_from(&project_b, &unrelated);
    assert_eq!(
        output_b_missing.status.code(),
        Some(1),
        "{}",
        out(&output_b_missing)
    );
    assert!(out(&output_b_missing).contains(&format!("{resource_b} [missing]")));
    assert!(!out(&output_b_missing).contains(&resource_a));
}

#[test]
fn missing_resource_is_an_error_with_exit_one() {
    let dir = Dir::new();
    let file = dir.write("canexus.toml", CLEAN);
    let output = check(&file);
    assert_eq!(output.status.code(), Some(1));
    let text = out(&output);
    assert!(
        text.contains("error missing-resource resources.dbc[0]: "),
        "{text}"
    );
    assert!(text.contains("[missing]"), "{text}");
}

#[test]
fn unknown_key_is_a_warning_with_exit_zero() {
    let dir = Dir::new();
    dir.write("a.dbc", "");
    let file = dir.write("canexus.toml", &format!("{CLEAN}[extra]\nx = 1\n"));
    let output = check(&file);
    assert_eq!(output.status.code(), Some(0), "{}", out(&output));
    let text = out(&output);
    assert!(text.contains("warning unknown-key extra"), "{text}");
    assert!(text.contains("1 warning(s)"), "{text}");
}

#[test]
fn malformed_toml_exits_two_with_line_number() {
    let dir = Dir::new();
    let file = dir.write("canexus.toml", "schema_version = 1\n[project\n");
    let output = check(&file);
    assert_eq!(output.status.code(), Some(2));
    assert!(err(&output).contains("line 2"), "{}", err(&output));
    assert!(out(&output).is_empty());
}

#[test]
fn nonexistent_file_exits_two() {
    let dir = Dir::new();
    let output = check(&dir.0.join("missing.toml"));
    assert_eq!(output.status.code(), Some(2));
    assert!(err(&output).contains("cannot load"), "{}", err(&output));
}

#[test]
fn usage_errors_exit_two() {
    for args in [
        vec!["project"],
        vec!["project", "check"],
        vec!["project", "nope", "x"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(err(&output).contains("Usage"), "{args:?}");
    }
}

#[test]
fn relative_path_is_resolved_against_the_current_directory() {
    let dir = Dir::new();
    dir.write("a.dbc", "");
    dir.write("canexus.toml", CLEAN);
    fs::create_dir(dir.0.join("sub")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .current_dir(&dir.0)
        .args(["project", "check", "./sub/../canexus.toml"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", err(&output));
    assert!(out(&output).contains("[present]"));
}

#[test]
fn parent_resource_outside_the_project_is_resolved() {
    // DEV-DEC-052: `..` may leave the project folder.
    let dir = Dir::new();
    fs::create_dir(dir.0.join("ecu")).unwrap();
    dir.write("shared.dbc", "");
    let file = dir.write(
        "ecu/canexus.toml",
        "schema_version = 1\n[project]\nname = \"demo\"\n[resources]\ndbc = [\"${workspaceFolder}/../shared.dbc\"]\n",
    );
    let output = check(&file);
    assert_eq!(output.status.code(), Some(0), "{}", out(&output));
    assert!(
        out(&output).contains("shared.dbc [present] (outside the project folder, not portable)"),
        "{}",
        out(&output)
    );
}

#[test]
fn nonexistent_parent_directory_exits_two() {
    let dir = Dir::new();
    let output = check(&dir.0.join("nope").join("canexus.toml"));
    assert_eq!(output.status.code(), Some(2));
}

#[cfg(unix)]
#[test]
fn symlinked_directory_with_dotdot_checks_the_os_target() {
    // real/inner/link -> real/other ; `inner/link/../canexus.toml` means
    // real/canexus.toml for the OS, not real/inner/canexus.toml.
    let dir = Dir::new();
    let inner = dir.0.join("real/inner");
    fs::create_dir_all(&inner).unwrap();
    fs::create_dir_all(dir.0.join("real/other/deep")).unwrap();
    std::os::unix::fs::symlink(dir.0.join("real/other/deep"), inner.join("link")).unwrap();
    // OS target of inner/link/.. is real/other.
    fs::write(dir.0.join("real/other/canexus.toml"), CLEAN).unwrap();
    fs::write(dir.0.join("real/other/a.dbc"), "").unwrap();
    // A decoy at the lexical location with a missing resource.
    fs::write(inner.join("canexus.toml"), CLEAN).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .current_dir(&dir.0)
        .args(["project", "check", "real/inner/link/../canexus.toml"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        out(&output),
        err(&output)
    );
    assert!(
        out(&output).contains("real/other/a.dbc [present]"),
        "{}",
        out(&output)
    );
}

#[cfg(unix)]
#[test]
fn linked_resource_is_followed() {
    let dir = Dir::new();
    let other = Dir::new();
    let foreign = other.write("foreign.dbc", "outside");
    dir.write("ok.dbc", "local");
    std::os::unix::fs::symlink(foreign, dir.0.join("a.dbc")).unwrap();
    let file = dir.write(
        "canexus.toml",
        "schema_version = 1\n[project]\nname = \"demo\"\n[resources]\ndbc = [\"a.dbc\", \"ok.dbc\"]\n",
    );
    let output = check(&file);
    assert_eq!(output.status.code(), Some(0), "{}", out(&output));
    let text = out(&output);
    assert!(text.contains("a.dbc [present]"), "{text}");
    assert!(text.contains("ok.dbc [present]"), "{text}");
}

fn git(dir: &Dir, arguments: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(arguments)
        .current_dir(&dir.0)
        .output()
        .expect("Git starts");
    assert!(output.status.success(), "{arguments:?}: {}", err(&output));
}

/// REQ-GIT-016: personal files that somebody forced into Git are an error.
#[test]
fn personal_files_in_git_are_reported() {
    let dir = Dir::new();
    dir.write("a.dbc", "");
    let sub = dir.0.join("ecu/canexus/local/pages");
    fs::create_dir_all(&sub).unwrap();
    dir.write("ecu/canexus/local/.gitignore", "*\n");
    dir.write("ecu/canexus/local/pages/main.toml", "schema_version = 1\n");
    let file = dir.write(
        "ecu/canexus.toml",
        "schema_version = 1\n[project]\nname = \"demo\"\n",
    );
    // Without a repository, and as long as Git ignores the folder.
    assert_eq!(check(&file).status.code(), Some(0));
    git(&dir, &["init", "-q"]);
    git(&dir, &["add", "-A"]);
    let output = check(&file);
    assert_eq!(output.status.code(), Some(0), "{}", out(&output));
    git(&dir, &["add", "-f", "ecu/canexus/local/pages"]);
    let output = check(&file);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    let text = out(&output);
    let line = "error personal-file-in-git canexus/local/pages/main.toml: ";
    assert!(text.contains(line), "{text}");
    // The advice works.
    let advice = ["rm", "-q", "-r", "--cached", "ecu/canexus/local"];
    git(&dir, &advice);
    assert_eq!(check(&file).status.code(), Some(0));
    assert!(sub.join("main.toml").is_file());
}

#[test]
fn strict_fails_on_a_warning() {
    let dir = Dir::new();
    let file = dir.write(
        "canexus.toml",
        "schema_version = 1\nextra = 1\n[project]\nname = \"demo\"\n",
    );
    assert_eq!(check(&file).status.code(), Some(0));
    let strict = |path: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
            .args(["project", "check"])
            .arg(path)
            .arg("--strict")
            .output()
            .unwrap()
    };
    let output = strict(&file);
    assert_eq!(output.status.code(), Some(1), "{}", out(&output));
    dir.write("a.dbc", "");
    let clean = dir.write("canexus.toml", CLEAN);
    assert_eq!(strict(&clean).status.code(), Some(0));
}
