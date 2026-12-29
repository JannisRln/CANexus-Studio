//! Merge test for providers of widgets (ADR-015, REQ-GIT-020/021): takes
//! sample changes, applies them in pairs on two sides, merges the saved page
//! files with Git and opens the result.
//!
//! Compiled for tests only, with the feature `merge-test`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::contract::Scope;
use crate::personal::{PersonalView, Provider};
use crate::{
    load, widget_payload, DockNode, WidgetInstance, WorkspaceDefinition, WorkspaceEdit,
    WorkspacePage,
};

/// One change as a user makes it.
pub struct Change<'a> {
    /// What is changed. Two changes of the same thing contradict each other
    /// and are not merged.
    pub object: &'a str,
    /// Changes the complete configuration of the widget; see [`json`].
    pub apply: &'a dyn Fn(&str) -> String,
}

/// A change of a configuration in JSON.
///
/// # Panics
/// Panics if the configuration is not JSON.
pub fn json(change: impl Fn(&mut Value)) -> impl Fn(&str) -> String {
    move |text| {
        let mut value = serde_json::from_str(text).expect("configuration in JSON");
        change(&mut value);
        value.to_string()
    }
}

/// The settings of a configuration in JSON or TOML.
fn settings(text: &str) -> Result<String, String> {
    if text.is_empty() || serde_json::from_str::<Value>(text).is_ok() {
        return Ok(text.to_owned());
    }
    toml::from_str::<Value>(text)
        .map(|value| value.to_string())
        .map_err(|error| error.to_string())
}

fn same(a: &str, b: &str) -> bool {
    settings(a)
        .ok()
        .zip(settings(b).ok())
        .is_some_and(|(a, b)| widget_payload::same(&a, &b))
}

/// Result of all pairs of independent changes of the project.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Report {
    /// Merged pairs.
    pub pairs: usize,
    /// Pairs that Git could not merge.
    pub conflicts: Vec<(String, String)>,
    /// Merged pairs that do not open or lost a change.
    pub wrong: Vec<(String, String)>,
    /// Changes of the personal view.
    pub personal: usize,
}

/// Texts by the path in the folder of the page.
type Files = BTreeMap<PathBuf, String>;

struct Fixture<'a> {
    folder: tempfile::TempDir,
    provider: &'a dyn Provider,
}

impl Fixture<'_> {
    fn manifest(&self) -> PathBuf {
        self.folder.path().join("canexus.toml")
    }

    fn page(&self) -> PathBuf {
        self.folder.path().join("canexus/pages/main")
    }

    /// The files of the widget; the page has only one.
    fn read(&self) -> Result<Files, String> {
        fn visit(folder: &Path, root: &Path, files: &mut Files) -> std::io::Result<()> {
            for entry in fs::read_dir(folder)? {
                let path = entry?.path();
                if path.is_dir() {
                    visit(&path, root, files)?;
                } else if !path.ends_with("page.toml") {
                    let name = path.strip_prefix(root).unwrap_or(&path).to_owned();
                    files.insert(name, fs::read_to_string(&path)?);
                }
            }
            Ok(())
        }
        let mut files = Files::new();
        visit(&self.page(), &self.page(), &mut files).map_err(|error| error.to_string())?;
        Ok(files)
    }

    fn write(&self, files: &Files) -> Result<(), String> {
        let old = self.read()?;
        let removed = old.keys().filter(|name| !files.contains_key(*name));
        let write = || -> std::io::Result<()> {
            for name in removed {
                fs::remove_file(self.page().join(name))?;
            }
            for (name, text) in files {
                let path = self.page().join(name);
                fs::create_dir_all(path.parent().unwrap_or(&path))?;
                fs::write(path, text)?;
            }
            Ok(())
        };
        write().map_err(|error| error.to_string())
    }

    /// Configuration in the form of the provider after the changes.
    fn configure(
        &self,
        base: &WidgetInstance,
        changes: &[&Change<'_>],
    ) -> Result<WidgetInstance, String> {
        let mut widget = base.clone();
        let text = self
            .provider
            .complete(base)
            .ok_or("the provider cannot read its sample")?;
        widget.configuration = changes
            .iter()
            .fold(text, |text, change| (change.apply)(&text));
        let names = || {
            let names: Vec<_> = changes.iter().map(|change| change.object).collect();
            names.join(" and ")
        };
        widget.configuration = self
            .provider
            .complete(&widget)
            .ok_or_else(|| format!("the provider cannot read the sample change {}", names()))?;
        Ok(widget)
    }

    /// Saves the page as the application does and returns the files.
    fn save(&self, widget: &WidgetInstance) -> Result<Files, String> {
        let page = WorkspacePage {
            id: "main".into(),
            name: "Main".into(),
            floating: false,
            root: Some("tabs".into()),
            nodes: vec![DockNode::Tabs {
                id: "tabs".into(),
                widgets: vec![widget.id.clone()],
                active: 0,
            }],
            widgets: vec![widget.clone()],
            floating_groups: Vec::new(),
            minimized: Vec::new(),
            anchors: Vec::new(),
        };
        let shown = WorkspaceDefinition::new("main".into(), vec![page])
            .map_err(|error| error.to_string())?;
        let mut editor =
            WorkspaceEdit::open(&self.manifest()).map_err(|error| error.to_string())?;
        let none = PersonalView::default();
        let (project, _) = PersonalView::divide(editor.workspace(), &shown, &none, self.provider)
            .map_err(|error| error.to_string())?;
        editor
            .save(Some(&project))
            .map_err(|error| error.to_string())?;
        self.read()
    }

    /// The widget as opened from its files.
    fn open(&self, files: &Files) -> Result<WidgetInstance, String> {
        self.write(files)?;
        let project = load(&self.manifest()).map_err(|error| error.to_string())?;
        let mut widget = project
            .definition
            .workspace
            .and_then(|workspace| workspace.pages().first()?.widgets.first().cloned())
            .ok_or("the widget is missing")?;
        widget.configuration = self
            .provider
            .complete(&widget)
            .ok_or("the provider cannot read the result")?;
        Ok(widget)
    }
}

/// Merges two sets of files as Git does; `None` is a conflict.
fn merge(
    folder: &Path,
    base: &Files,
    left: &Files,
    right: &Files,
) -> Result<Option<Files>, String> {
    let names: BTreeSet<_> = base.keys().chain(left.keys()).chain(right.keys()).collect();
    let mut merged = Files::new();
    for name in names {
        let (base, left, right) = (base.get(name), left.get(name), right.get(name));
        let text = if left == right || right == base {
            left.cloned()
        } else if left == base {
            right.cloned()
        } else if let (Some(base), Some(left), Some(right)) = (base, left, right) {
            let Some(text) = merge_file(folder, base, left, right)? else {
                return Ok(None);
            };
            Some(text)
        } else {
            // Added twice, or deleted and changed.
            return Ok(None);
        };
        if let Some(text) = text {
            merged.insert(name.clone(), text);
        }
    }
    Ok(Some(merged))
}

fn merge_file(
    folder: &Path,
    base: &str,
    left: &str,
    right: &str,
) -> Result<Option<String>, String> {
    for (name, text) in [("base", base), ("left", left), ("right", right)] {
        fs::write(folder.join(name), text).map_err(|error| error.to_string())?;
    }
    let output = Command::new("git")
        .current_dir(folder)
        .args(["merge-file", "-p", "left", "base", "right"])
        .output()
        .map_err(|error| format!("git: {error}"))?;
    match output.status.code() {
        Some(0) => String::from_utf8(output.stdout)
            .map(Some)
            .map_err(|error| error.to_string()),
        // The number of conflicts, at most 127.
        Some(1..=127) => Ok(None),
        _ => Err(String::from_utf8_lossy(&output.stderr).into_owned()),
    }
}

/// Merges each two independent changes of a widget.
///
/// # Errors
/// Returns why the sample itself is unusable, which setting is not declared,
/// or which personal change would change a file of the project.
pub fn run(
    provider: &dyn Provider,
    widget: &WidgetInstance,
    changes: &[Change<'_>],
) -> Result<Report, String> {
    let fixture = Fixture {
        folder: tempfile::tempdir().map_err(|error| error.to_string())?,
        provider,
    };
    fs::write(
        fixture.manifest(),
        "schema_version = 1\n\n[project]\nname = \"Merge test\"\n",
    )
    .map_err(|error| error.to_string())?;
    let widget = fixture.configure(widget, &[])?;
    let contract = provider.contract(&widget.kind);
    contract.check(&settings(&widget.configuration)?)?;
    let base = fixture.save(&widget)?;
    let mut report = Report::default();
    let mut sides = Vec::new();
    for change in changes {
        let changed = fixture.configure(&widget, &[change])?;
        if same(&changed.configuration, &widget.configuration) {
            return Err(format!("{} changes nothing", change.object));
        }
        contract.check(&settings(&changed.configuration)?)?;
        fixture.write(&base)?;
        let text = fixture.save(&changed)?;
        let personal = contract
            .setting(change.object)
            .is_some_and(|setting| setting.scope == Scope::Personal);
        if personal != (text == base) {
            return Err(format!(
                "{} is declared {}, but its file was {}",
                change.object,
                if personal { "personal" } else { "project" },
                if personal { "changed" } else { "not changed" },
            ));
        }
        if personal {
            report.personal += 1;
        } else {
            sides.push((change, text));
        }
    }
    for (index, (left, left_text)) in sides.iter().enumerate() {
        for (right, right_text) in &sides[index + 1..] {
            if left.object == right.object {
                continue;
            }
            report.pairs += 1;
            let names = (left.object.to_owned(), right.object.to_owned());
            let Some(text) = merge(fixture.folder.path(), &base, left_text, right_text)? else {
                report.conflicts.push(names);
                continue;
            };
            let result = fixture.open(&text);
            // Entries added on both sides may be in either order.
            let complete = [[left, right], [right, left]].iter().any(|order| {
                let expected = fixture.configure(&widget, &[order[0], order[1]]);
                expected.is_ok_and(|expected| {
                    result
                        .as_ref()
                        .is_ok_and(|result| same(&result.configuration, &expected.configuration))
                })
            });
            if !complete {
                report.wrong.push(names);
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{Contract, Setting, Shape};

    struct Sample(&'static [Setting<'static>]);

    impl Provider for Sample {
        fn contract(&self, _: &str) -> Contract<'_> {
            Contract::new(self.0)
        }

        fn complete(&self, widget: &WidgetInstance) -> Option<String> {
            let value: Value = serde_json::from_str(&widget.configuration).ok()?;
            // Stands for a provider that refuses two signals of one name.
            let names = value["list"].as_array()?;
            (names.iter().filter(|name| **name == "twice").count() < 2)
                .then(|| widget_payload::encode(&value).ok())
                .flatten()
        }
    }

    const DECLARED: &[Setting<'static>] = &[
        Setting::project("a", Shape::Value, "A"),
        Setting::project("list", Shape::Sequence, "List"),
        Setting::project("z", Shape::Value, "Z"),
        Setting::personal("width", "Width"),
    ];

    fn check(
        settings: &'static [Setting<'static>],
        changes: &[Change<'_>],
    ) -> Result<Report, String> {
        let widget = WidgetInstance {
            id: "w".into(),
            kind: "sample".into(),
            title: "Sample".into(),
            configuration_version: 1,
            configuration: r#"{"a":1,"list":["x",[1],"y",[2]],"width":1,"z":1}"#.into(),
        };
        run(&Sample(settings), &widget, changes)
    }

    #[test]
    fn conflicts_and_wrong_results_are_reported() {
        let set = |name: &'static str| json(move |value| value[name] = 2.into());
        let insert = |at: usize| {
            json(move |value| {
                let list = value["list"].as_array_mut().unwrap();
                list.insert(at.min(list.len()), "twice".into());
            })
        };
        let (a, z, width) = (set("a"), set("z"), set("width"));
        let (first, last, end) = (insert(0), insert(9), insert(9));
        let change = |object, apply| Change { object, apply };
        let report = check(
            DECLARED,
            &[
                change("a", &a),
                change("z", &z),
                change("width", &width),
                change("list/first", &first),
                change("list/last", &last),
                change("list/end", &end),
            ],
        )
        .unwrap();
        assert_eq!((report.pairs, report.personal), (10, 1));
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert!(report.wrong.contains(&pair("list/first", "list/last")));
        assert!(!report.wrong.contains(&pair("a", "z")));

        let error = |settings, changes: &[Change<'_>]| check(settings, changes).unwrap_err();
        assert!(error(&DECLARED[1..], &[]).contains("undeclared settings: a"));
        let nothing = json(|_| {});
        assert!(error(DECLARED, &[change("a", &nothing)]).contains("changes nothing"));
        // The declaration and the file have to agree.
        assert!(error(DECLARED, &[change("a", &width)]).contains("not changed"));
    }
}
