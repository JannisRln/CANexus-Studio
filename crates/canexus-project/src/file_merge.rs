//! Merges three versions of one project file for Git, by the same rules as a
//! save of the application (REQ-GIT-022).

use crate::{
    conflicts::Resolver,
    objects::{merge, parse},
    ConflictChoices, FileConflict, Keep, WorkspaceSaveError,
};
use std::collections::BTreeSet;

/// Result of [`merge_file_versions`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileMerge {
    /// The text has the changes of both sides.
    Merged(String),
    /// The same values were changed differently.
    Conflicts {
        /// Changes of both sides, with the values of `ours` where they
        /// contradict each other.
        ours: String,
        /// The same with the values of `theirs`.
        theirs: String,
        /// `mine` is the value of `ours`, `disk` the one of `theirs`.
        conflicts: Vec<FileConflict>,
    },
}

/// Merges the values of two versions that both come from `base` into the text
/// of `ours`.
///
/// # Errors
///
/// If a version is not valid TOML, or if a comment would be lost. The caller
/// has to merge the lines then.
pub fn merge_file_versions(
    path: &str,
    base: &str,
    ours: &str,
    theirs: &str,
) -> Result<FileMerge, WorkspaceSaveError> {
    let desired = parse(theirs).map_err(|error| WorkspaceSaveError::Edit(error.to_string()))?;
    // The file "on disk" is `ours`: its text is kept and patched.
    let with = |choices: &ConflictChoices| {
        let mut resolver = Resolver::new(choices);
        path.clone_into(&mut resolver.path);
        let text = merge(base, &desired, ours, &mut resolver)?;
        resolver.finish().map(|()| text)
    };
    let result = match with(&ConflictChoices::default()) {
        Ok(text) => FileMerge::Merged(text),
        Err(WorkspaceSaveError::Conflicts(conflicts)) => FileMerge::Conflicts {
            ours: with(&ConflictChoices::all(Keep::Disk))?,
            theirs: with(&ConflictChoices::all(Keep::Mine))?,
            conflicts: conflicts
                .into_iter()
                .map(|found| FileConflict {
                    mine: found.disk,
                    disk: found.mine,
                    ..found
                })
                .collect(),
        },
        Err(error) => return Err(error),
    };
    let texts: &[&str] = match &result {
        FileMerge::Merged(text) => &[text],
        FileMerge::Conflicts { ours, theirs, .. } => &[ours, theirs],
    };
    let kept: BTreeSet<_> = texts.iter().flat_map(|text| commented(text)).collect();
    let known: BTreeSet<_> = commented(base).collect();
    let mut added = commented(ours).chain(commented(theirs));
    if added.any(|line| !known.contains(line) && !kept.contains(line)) {
        return Err(WorkspaceSaveError::Edit("a comment would be lost".into()));
    }
    Ok(result)
}

/// Lines that can have a comment.
fn commented(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| line.contains('#'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::personal::tests::Random;
    use std::{collections::BTreeMap, fmt::Write as _};

    const BASE: &str =
        "schema_version = 1\nname = \"Start\" # shown\n\n[signals]\nb = \"1\"\nd = \"1\"\n";

    fn merged(ours: &str, theirs: &str) -> FileMerge {
        merge_file_versions("canexus/x.toml", BASE, ours, theirs).unwrap()
    }

    #[test]
    fn neighbouring_entries_of_both_sides_are_kept_in_order() {
        let ours = BASE.replace("d =", "ca = \"2\"\nd =");
        let theirs = BASE.replace("d =", "cb = \"3\"\nd =");
        let both = BASE.replace("d =", "ca = \"2\"\ncb = \"3\"\nd =");
        assert_eq!(merged(&ours, &theirs), FileMerge::Merged(both));
    }

    #[test]
    fn a_contradiction_leaves_two_texts_that_differ_only_there() {
        let ours = BASE
            .replace("Start", "Ours")
            .replace("b = \"1\"", "b = \"2\"");
        let theirs = BASE
            .replace("Start", "Theirs")
            .replace("d = \"1\"", "d = \"2\"");
        let FileMerge::Conflicts {
            ours,
            theirs,
            conflicts,
        } = merged(&ours, &theirs)
        else {
            panic!("no conflict");
        };
        let both = BASE.replace("\"1\"", "\"2\"");
        assert_eq!(ours, both.replace("Start", "Ours"));
        assert_eq!(theirs, both.replace("Start", "Theirs"));
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].to_string(), "canexus/x.toml: name");
        assert_eq!(conflicts[0].mine.as_deref(), Some("\"Ours\""));
        assert_eq!(conflicts[0].disk.as_deref(), Some("\"Theirs\""));
    }

    #[test]
    fn a_comment_is_never_lost() {
        let ours = BASE.replace("Start", "Ours");
        let theirs = BASE.replace("[signals]", "# important\n[signals]\na = \"1\"");
        assert!(merge_file_versions("x", BASE, &ours, &theirs).is_err());
        // The other way round, the text with the comment is the one kept.
        let FileMerge::Merged(text) = merged(&theirs, &ours) else {
            panic!("conflict");
        };
        assert_eq!(text, theirs.replace("Start", "Ours"));
        assert!(merge_file_versions("x", BASE, &ours, "<<<<<<<").is_err());
    }

    /// Two people each change or add one of the 12 entries of a list, as in a
    /// parameter set. Git alone cannot merge neighbouring lines.
    #[test]
    fn different_entries_of_a_list_always_merge() {
        const PAIRS: usize = 200;
        let folder = tempfile::tempdir().unwrap();
        let git = |base: &str, ours: &str, theirs: &str| {
            for (name, text) in [("base", base), ("ours", ours), ("theirs", theirs)] {
                std::fs::write(folder.path().join(name), text).unwrap();
            }
            let output = std::process::Command::new("git")
                .args(["merge-file", "-p", "-q", "ours", "base", "theirs"])
                .current_dir(&folder)
                .output()
                .unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            output.status.success().then_some(text)
        };
        let text = |entries: &BTreeMap<usize, u32>| {
            let mut text = "schema_version = 1\n\n[values]\n".to_owned();
            for (name, value) in entries {
                writeln!(text, "p{name:03} = \"{value}\"").unwrap();
            }
            text
        };
        let mut random = Random(7);
        for (name, add) in [("changes", false), ("adds", true)] {
            let mut conflicts = 0;
            for _ in 0..PAIRS {
                let base: BTreeMap<_, _> = (0..12).map(|index| (index * 10, 1)).collect();
                let mut entry = || random.next(12) * 10 + if add { 1 + random.next(9) } else { 0 };
                let ours = entry();
                let theirs = loop {
                    let entry = entry();
                    if entry != ours {
                        break entry;
                    }
                };
                let with = |changes: &[(usize, u32)]| {
                    let mut entries = base.clone();
                    entries.extend(changes.iter().copied());
                    text(&entries)
                };
                let (a, b) = (with(&[(ours, 2)]), with(&[(theirs, 3)]));
                let both = with(&[(ours, 2), (theirs, 3)]);
                let merged = merge_file_versions("x", &text(&base), &a, &b).unwrap();
                assert_eq!(merged, FileMerge::Merged(both.clone()));
                match git(&text(&base), &a, &b) {
                    Some(text) => assert_eq!(text, both),
                    None => conflicts += 1,
                }
            }
            println!("each {name} an entry: {conflicts} of {PAIRS} conflict without the driver");
        }
    }
}
