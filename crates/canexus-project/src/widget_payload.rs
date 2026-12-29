//! Text form of JSON widget configurations in page files (REQ-GIT-003).
//!
//! One setting is one line and one list entry is one line, so that version
//! control shows and merges independent settings separately. The spelling of
//! numbers and strings and the order of the fields are never changed.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::conflicts::Resolver;
use crate::contract::Contract;
use crate::Keep;

/// Encodes a widget configuration for storage in a page file.
///
/// # Errors
/// Returns the reason when the value cannot be represented as JSON.
pub fn encode<T: Serialize>(value: &T) -> Result<String, String> {
    let text = serde_json::to_string(value).map_err(|error| error.to_string())?;
    Ok(write(&Node::parse(&text)?))
}

/// Combines independent settings of two edits of the same configuration. An
/// empty configuration has no settings. Lists are never combined.
///
/// The resolver decides for settings changed on both sides. Returns `None` if
/// one of the texts is not a JSON object.
pub(crate) fn merge(
    resolver: &mut Resolver<'_>,
    original: &str,
    desired: &str,
    external: &str,
) -> Option<String> {
    let parse = |text| {
        if str::is_empty(text) {
            return Some(Node::Object(Vec::new()));
        }
        Node::parse(text)
            .ok()
            .filter(|node| matches!(node, Node::Object(_)))
    };
    let (original, desired, external) = (parse(original)?, parse(desired)?, parse(external)?);
    let node = merge_node(
        resolver,
        Some(&original),
        Some(&desired),
        Some(&external),
        "configuration",
    );
    Some(write(&node.unwrap_or(Node::Object(Vec::new()))))
}

/// JSON value that borrows the original spelling of its keys and scalars.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Node<'a> {
    Object(Vec<(&'a str, Node<'a>)>),
    Array(Vec<Node<'a>>),
    Scalar(&'a str),
}

impl<'a> Node<'a> {
    pub(crate) fn parse(text: &'a str) -> Result<Self, String> {
        // The scanner below relies on valid, depth-limited JSON.
        serde_json::from_str::<serde::de::IgnoredAny>(text).map_err(|error| error.to_string())?;
        let mut scanner = Scanner { text, at: 0 };
        scanner.node()
    }

    fn is_scalar(&self) -> bool {
        matches!(self, Self::Scalar(_))
    }
}

struct Scanner<'a> {
    text: &'a str,
    at: usize,
}

impl<'a> Scanner<'a> {
    /// Next significant byte, without consuming it.
    fn peek(&mut self) -> Option<u8> {
        let rest = &self.text.as_bytes()[self.at..];
        self.at += rest.iter().position(|byte| !byte.is_ascii_whitespace())?;
        self.text.as_bytes().get(self.at).copied()
    }

    fn scalar(&mut self) -> &'a str {
        let quoted = self.peek() == Some(b'"');
        let start = self.at;
        let bytes = self.text.as_bytes();
        if quoted {
            self.at += 1;
            while bytes.get(self.at).is_some_and(|byte| *byte != b'"') {
                self.at += if bytes[self.at] == b'\\' { 2 } else { 1 };
            }
            self.at += 1;
        } else {
            while bytes.get(self.at).is_some_and(|byte| {
                !byte.is_ascii_whitespace() && !matches!(byte, b',' | b':' | b']' | b'}')
            }) {
                self.at += 1;
            }
        }
        &self.text[start..self.at]
    }

    /// Consumes a separator and reports whether another entry follows.
    fn more(&mut self, end: u8) -> bool {
        let next = self.peek();
        if next == Some(b',') {
            self.at += 1;
            return true;
        }
        if next == Some(end) {
            self.at += 1;
            return false;
        }
        next.is_some()
    }

    fn node(&mut self) -> Result<Node<'a>, String> {
        match self.peek() {
            Some(b'{') => {
                self.at += 1;
                let mut names = BTreeSet::new();
                let mut fields = Vec::new();
                while self.more(b'}') {
                    let name = self.scalar();
                    self.peek();
                    self.at += 1; // The colon.
                    if !names.insert(name) {
                        return Err(format!("duplicate setting {name}"));
                    }
                    fields.push((name, self.node()?));
                }
                Ok(Node::Object(fields))
            }
            Some(b'[') => {
                self.at += 1;
                let mut entries = Vec::new();
                while self.more(b']') {
                    entries.push(self.node()?);
                }
                Ok(Node::Array(entries))
            }
            _ => Ok(Node::Scalar(self.scalar())),
        }
    }
}

pub(crate) fn write(node: &Node<'_>) -> String {
    let mut out = String::new();
    write_lines(&mut out, node, 0);
    if out.contains('\n') {
        // The closing TOML quotes get their own line.
        out.push('\n');
    }
    out
}

fn write_lines(out: &mut String, node: &Node<'_>, level: usize) {
    let line = |out: &mut String, index: usize, level: usize| {
        out.push_str(if index == 0 { "\n" } else { ",\n" });
        out.push_str(&"  ".repeat(level));
    };
    match node {
        Node::Object(fields) if !fields.is_empty() => {
            out.push('{');
            for (index, (name, value)) in fields.iter().enumerate() {
                line(out, index, level + 1);
                write_name(out, name);
                out.push_str(": ");
                write_lines(out, value, level + 1);
            }
            line(out, 0, level);
            out.push('}');
        }
        Node::Array(entries) if !entries.iter().all(Node::is_scalar) => {
            out.push('[');
            for (index, entry) in entries.iter().enumerate() {
                line(out, index, level + 1);
                write_inline(out, entry);
            }
            line(out, 0, level);
            out.push(']');
        }
        _ => write_inline(out, node),
    }
}

/// Names keep their quotes when they are read; those from a path have none.
fn write_name(out: &mut String, name: &str) {
    if name.starts_with('"') {
        out.push_str(name);
    } else {
        out.push('"');
        out.push_str(name);
        out.push('"');
    }
}

fn write_inline(out: &mut String, node: &Node<'_>) {
    match node {
        Node::Scalar(text) => out.push_str(text),
        Node::Array(entries) => {
            out.push('[');
            for (index, entry) in entries.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                write_inline(out, entry);
            }
            out.push(']');
        }
        Node::Object(fields) => {
            out.push('{');
            for (index, (name, value)) in fields.iter().enumerate() {
                if index != 0 {
                    out.push_str(", ");
                }
                write_name(out, name);
                out.push_str(": ");
                write_inline(out, value);
            }
            out.push('}');
        }
    }
}

fn merge_node<'a>(
    resolver: &mut Resolver<'_>,
    original: Option<&Node<'a>>,
    desired: Option<&Node<'a>>,
    external: Option<&Node<'a>>,
    path: &str,
) -> Option<Node<'a>> {
    if desired == original || desired == external {
        return external.cloned();
    }
    if external == original {
        return desired.cloned();
    }
    let (Some(Node::Object(a)), Some(Node::Object(b)), Some(Node::Object(c))) =
        (original, desired, external)
    else {
        let text = |node: Option<&Node<'a>>| {
            node.map(|node| {
                let mut text = String::new();
                write_inline(&mut text, node);
                text
            })
        };
        return match resolver.pick(path, text(desired), text(external)) {
            Keep::Mine => desired.cloned(),
            Keep::Disk => external.cloned(),
        };
    };
    let get = |fields: &[(&'a str, Node<'a>)], name: &str| {
        fields
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.clone())
    };
    // Field order of the edit; settings only the other side has follow the
    // setting they follow there.
    let mut names: Vec<&str> = b.iter().map(|(name, _)| *name).collect();
    let mut after = 0;
    for (name, _) in c {
        if let Some(index) = names.iter().position(|known| known == name) {
            after = index + 1;
        } else {
            names.insert(after, name);
            after += 1;
        }
    }
    let mut fields = Vec::with_capacity(names.len());
    for name in names {
        let path = if path.is_empty() {
            name.trim_matches('"').to_owned()
        } else {
            format!("{path}.{}", name.trim_matches('"'))
        };
        let merged = merge_node(
            resolver,
            get(a, name).as_ref(),
            get(b, name).as_ref(),
            get(c, name).as_ref(),
            &path,
        );
        if let Some(value) = merged {
            fields.push((name, value));
        }
    }
    Some(Node::Object(fields))
}

/// Personal settings that differ from the default, by path. A value is JSON;
/// `None` means that the setting is absent.
pub(crate) type Differences = BTreeMap<String, Option<String>>;

/// Divides a shown configuration into the part of the project and the
/// personal differences. `None` if a text is not a JSON object.
pub(crate) fn divide(
    default: &str,
    shown: &str,
    contract: &Contract<'_>,
) -> Option<(String, Differences)> {
    let (default, shown) = (object(default)?, object(shown)?);
    let mut personal = Differences::new();
    differences(Some(&default), Some(&shown), "", contract, &mut personal);
    let project = project_part(Some(&default), Some(&shown), "", contract)
        .unwrap_or(Node::Object(Vec::new()));
    Some((write(&project), personal))
}

/// Applies personal differences to a default. What the contract does not
/// declare as personal is ignored: the file with the differences may come
/// from someone else.
pub(crate) fn overlay(
    default: &str,
    personal: &Differences,
    contract: &Contract<'_>,
) -> Option<String> {
    let mut node = object(default)?;
    for (path, value) in personal {
        if !contract.personal(path) {
            continue;
        }
        let value = match value {
            Some(text) => Some(Node::parse(text).ok()?),
            None => None,
        };
        set(&mut node, path, value);
    }
    Some(write(&node))
}

/// Whether both configurations have the same settings, whatever their order.
pub(crate) fn same(a: &str, b: &str) -> bool {
    fn equal(a: &Node<'_>, b: &Node<'_>) -> bool {
        match (a, b) {
            (Node::Object(a), Node::Object(b)) => {
                a.len() == b.len()
                    && a.iter().all(|(name, value)| {
                        b.iter()
                            .any(|(other, node)| other == name && equal(value, node))
                    })
            }
            _ => a == b,
        }
    }
    a == b || object(a).zip(object(b)).is_some_and(|(a, b)| equal(&a, &b))
}

pub(crate) fn undeclared(text: &str, contract: &Contract<'_>) -> Result<Vec<String>, String> {
    fn visit(node: &Node<'_>, path: &str, contract: &Contract<'_>, found: &mut Vec<String>) {
        match node {
            Node::Object(fields) if path.is_empty() || contract.setting(path).is_none() => {
                for (name, value) in fields {
                    visit(value, &join(path, name), contract, found);
                }
            }
            _ if contract.setting(path).is_none() => found.push(path.to_owned()),
            _ => {}
        }
    }
    let mut found = Vec::new();
    if !text.is_empty() {
        visit(&Node::parse(text)?, "", contract, &mut found);
    }
    Ok(found)
}

/// Reads a configuration; an empty one has no settings.
pub(crate) fn object(text: &str) -> Option<Node<'_>> {
    if text.is_empty() {
        return Some(Node::Object(Vec::new()));
    }
    Node::parse(text)
        .ok()
        .filter(|node| matches!(node, Node::Object(_)))
}

fn join(path: &str, name: &str) -> String {
    let name = name.trim_matches('"');
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

fn field<'n, 'a>(node: Option<&'n Node<'a>>, name: &str) -> Option<&'n Node<'a>> {
    let Some(Node::Object(fields)) = node else {
        return None;
    };
    fields
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

/// Names of both sides: those of `shown` in their order, then the others.
fn names<'a>(shown: Option<&Node<'a>>, default: Option<&Node<'a>>) -> Vec<&'a str> {
    let mut names: Vec<&str> = Vec::new();
    for node in [shown, default].into_iter().flatten() {
        if let Node::Object(fields) = node {
            for (name, _) in fields {
                if !names.contains(name) {
                    names.push(name);
                }
            }
        }
    }
    names
}

fn differences<'a>(
    default: Option<&Node<'a>>,
    shown: Option<&Node<'a>>,
    path: &str,
    contract: &Contract<'_>,
    found: &mut Differences,
) {
    if default == shown {
        return;
    }
    let object = |node: Option<&Node<'a>>| matches!(node, Some(Node::Object(_)));
    let names = names(shown, default);
    // A name with a dot cannot be written as a path; its parent is one value.
    let plain = names.iter().all(|name| !name.contains(['.', '\\']));
    // Entries that the default does not have at all are single changes, too:
    // the others that it gets later still apply.
    let added = default.is_none() && !names.is_empty();
    if ((object(default) || added) && object(shown) || contract.divided(path)) && plain {
        for name in names {
            differences(
                field(default, name),
                field(shown, name),
                &join(path, name),
                contract,
                found,
            );
        }
    } else if contract.personal(path) {
        let text = shown.map(|node| {
            let mut out = String::new();
            write_inline(&mut out, node);
            out
        });
        found.insert(path.to_owned(), text);
    }
}

fn project_part<'a>(
    default: Option<&Node<'a>>,
    shown: Option<&Node<'a>>,
    path: &str,
    contract: &Contract<'_>,
) -> Option<Node<'a>> {
    if contract.personal(path) {
        return default.cloned();
    }
    if !contract.divided(path) {
        return shown.cloned();
    }
    if !matches!(shown, None | Some(Node::Object(_))) {
        return shown.cloned();
    }
    let fields: Vec<_> = names(shown, default)
        .into_iter()
        .filter_map(|name| {
            project_part(
                field(default, name),
                field(shown, name),
                &join(path, name),
                contract,
            )
            .map(|node| (name, node))
        })
        .collect();
    // What held only personal settings is not a change of the project.
    let empty = matches!(shown, Some(Node::Object(fields)) if fields.is_empty());
    let kept = !fields.is_empty() || empty || default.is_some() && shown.is_some();
    kept.then_some(Node::Object(fields))
}

fn set<'a>(node: &mut Node<'a>, path: &'a str, value: Option<Node<'a>>) {
    let (name, rest) = path
        .split_once('.')
        .map_or((path, None), |(name, rest)| (name, Some(rest)));
    if !matches!(node, Node::Object(_)) {
        *node = Node::Object(Vec::new());
    }
    let Node::Object(fields) = node else {
        return;
    };
    let index = fields
        .iter()
        .position(|(key, _)| key.trim_matches('"') == name);
    match (rest, value, index) {
        (Some(rest), value, Some(index)) => set(&mut fields[index].1, rest, value),
        (None, Some(value), Some(index)) => fields[index].1 = value,
        (None, None, Some(index)) => {
            fields.remove(index);
        }
        (_, None, None) => {}
        (rest, Some(value), None) => {
            let mut added = value;
            if let Some(rest) = rest {
                let mut parent = Node::Object(Vec::new());
                set(&mut parent, rest, Some(added));
                added = parent;
            }
            fields.push((name, added));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> String {
        write(&Node::parse(text).unwrap())
    }

    #[test]
    fn a_setting_and_a_list_entry_are_one_line_each() {
        let text = r#"{"on":true,"view":{"w":263.1,"none":{},"order":["a","b"]},"list":[{"id":1,"at":[{"x":"}],\"'"}]},[2]],"empty":[]}"#;
        let written = lines(text);
        assert_eq!(
            written,
            concat!(
                "{\n  \"on\": true,\n  \"view\": {\n    \"w\": 263.1,\n    \"none\": {},\n",
                "    \"order\": [\"a\", \"b\"]\n  },\n  \"list\": [\n",
                "    {\"id\": 1, \"at\": [{\"x\": \"}],\\\"'\"}]},\n    [2]\n  ],\n",
                "  \"empty\": []\n}\n"
            )
        );
        assert_eq!(lines(&written), written);
        assert_eq!(lines(" { } "), "{}");
        assert!(Node::parse(r#"{"a":1,"a":2}"#).is_err());
        assert!(Node::parse("{\"a\":1\n<<<<<<< HEAD\n}").is_err());
    }

    #[test]
    fn personal_entries_are_kept_by_name_and_leave_no_trace_in_the_project() {
        use crate::contract::Setting;
        let settings = [Setting::personal("p.groups.on", "Active")];
        let contract = Contract::new(&settings);
        let default = r#"{"p":{"a":1}}"#;
        let shown = r#"{"p":{"a":1,"groups":{"on":{"x":true,"y":true}}}}"#;
        let (project, personal) = divide(default, shown, &contract).unwrap();
        assert!(same(&project, default), "{project}");
        let paths: Vec<_> = personal.keys().map(String::as_str).collect();
        assert_eq!(paths, ["p.groups.on.x", "p.groups.on.y"]);
        assert!(same(
            &overlay(default, &personal, &contract).unwrap(),
            shown
        ));
        // Entries that the default gets later apply beside them.
        let later = r#"{"p":{"a":1,"groups":{"on":{"z":true}}}}"#;
        let all = r#"{"p":{"a":1,"groups":{"on":{"x":true,"y":true,"z":true}}}}"#;
        assert!(same(&overlay(later, &personal, &contract).unwrap(), all));
    }

    #[test]
    fn independent_settings_merge_and_the_same_setting_does_not() {
        let base = r#"{"a":1,"v":{"x":1.50,"y":2},"list":[1,2]}"#;
        let choices = crate::ConflictChoices::default();
        // The combined text, or the settings changed on both sides.
        let merge = |a: &str, b: &str, c: &str| {
            let mut resolver = Resolver::new(&choices);
            let merged = merge(&mut resolver, a, b, c)?;
            Some(match resolver.finish() {
                Ok(()) => Ok(merged),
                Err(error) => Err(error.to_string()),
            })
        };
        let run = |b, c| merge(base, b, c).unwrap();
        assert_eq!(
            run(
                r#"{"a":1,"new":0,"v":{"x":9,"y":2},"list":[1,2]}"#,
                r#"{"a":1,"v":{"x":1.50,"y":3,"z":4}}"#
            ),
            Ok(lines(r#"{"a":1,"new":0,"v":{"x":9,"y":3,"z":4}}"#))
        );
        let both = run(
            r#"{"a":1,"v":{"x":7,"y":2},"list":[1]}"#,
            r#"{"a":1,"v":{"x":8,"y":2},"list":[1,2,3]}"#,
        )
        .unwrap_err();
        assert!(both.contains("configuration.v.x, "), "{both}");
        assert!(both.ends_with("configuration.list"), "{both}");
        assert_eq!(
            merge("", r#"{"a":1}"#, r#"{"b":2}"#).unwrap(),
            Ok(lines(r#"{"b":2,"a":1}"#))
        );
        assert_eq!(merge("schema = 1", "{}", "{}"), None);
    }

    #[test]
    fn personal_settings_are_divided_from_the_project_and_applied_again() {
        use crate::contract::{Setting, Shape};
        let settings = [
            Setting::project("signals", Shape::Sequence, "Signals"),
            Setting::project("view", Shape::Value, "View"),
            Setting::personal("view.sort", "Sorting"),
            Setting::personal("columns", "Columns"),
            Setting::personal("side", "Side"),
        ];
        let contract = Contract::new(&settings);
        let default =
            r#"{"signals":[1],"view":{"unit":"V"},"columns":{"w":90.0,"on":true},"side":true}"#;
        let shown =
            r#"{"signals":[1,2],"view":{"unit":"A","sort":"id"},"columns":{"w":120.50,"on":true}}"#;
        let (project, personal) = divide(default, shown, &contract).unwrap();
        assert!(same(
            &project,
            r#"{"signals":[1,2],"view":{"unit":"A"},"columns":{"w":90.0,"on":true},"side":true}"#
        ));
        let expected = [
            ("columns.w", Some("120.50")),
            ("side", None),
            ("view.sort", Some("\"id\"")),
        ];
        assert_eq!(
            personal,
            expected
                .map(|(path, value)| (path.to_owned(), value.map(str::to_owned)))
                .into()
        );
        assert!(same(
            &overlay(&project, &personal, &contract).unwrap(),
            shown
        ));
        // Only declared personal settings are taken from the file.
        let foreign = Differences::from([("signals".to_owned(), Some("[]".to_owned()))]);
        assert!(same(
            &overlay(default, &foreign, &contract).unwrap(),
            default
        ));
    }
}
