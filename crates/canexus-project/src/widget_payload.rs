//! Text form of JSON widget configurations in page files (REQ-GIT-003).
//!
//! One setting is one line and one list entry is one line, so that version
//! control shows and merges independent settings separately. The spelling of
//! numbers and strings and the order of the fields are never changed.

use std::collections::BTreeSet;

use serde::Serialize;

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
/// Returns `None` if one of the texts is not a JSON object, and otherwise the
/// combined text or the path of the first setting changed on both sides.
pub(crate) fn merge(
    original: &str,
    desired: &str,
    external: &str,
) -> Option<Result<String, String>> {
    let parse = |text| {
        if str::is_empty(text) {
            return Some(Node::Object(Vec::new()));
        }
        Node::parse(text)
            .ok()
            .filter(|node| matches!(node, Node::Object(_)))
    };
    let (original, desired, external) = (parse(original)?, parse(desired)?, parse(external)?);
    Some(
        merge_node(Some(&original), Some(&desired), Some(&external), "").map(|node| {
            let node = node.unwrap_or(Node::Object(Vec::new()));
            write(&node)
        }),
    )
}

/// JSON value that borrows the original spelling of its keys and scalars.
#[derive(Clone, Debug, PartialEq)]
enum Node<'a> {
    Object(Vec<(&'a str, Node<'a>)>),
    Array(Vec<Node<'a>>),
    Scalar(&'a str),
}

impl<'a> Node<'a> {
    fn parse(text: &'a str) -> Result<Self, String> {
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

fn write(node: &Node<'_>) -> String {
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
                out.push_str(name);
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
                out.push_str(name);
                out.push_str(": ");
                write_inline(out, value);
            }
            out.push('}');
        }
    }
}

fn merge_node<'a>(
    original: Option<&Node<'a>>,
    desired: Option<&Node<'a>>,
    external: Option<&Node<'a>>,
    path: &str,
) -> Result<Option<Node<'a>>, String> {
    if desired == original || desired == external {
        return Ok(external.cloned());
    }
    if external == original {
        return Ok(desired.cloned());
    }
    let (Some(Node::Object(a)), Some(Node::Object(b)), Some(Node::Object(c))) =
        (original, desired, external)
    else {
        return Err(path.to_owned());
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
            get(a, name).as_ref(),
            get(b, name).as_ref(),
            get(c, name).as_ref(),
            &path,
        )?;
        if let Some(value) = merged {
            fields.push((name, value));
        }
    }
    Ok(Some(Node::Object(fields)))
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
    fn independent_settings_merge_and_the_same_setting_does_not() {
        let base = r#"{"a":1,"v":{"x":1.50,"y":2},"list":[1,2]}"#;
        let run = |b, c| merge(base, b, c).unwrap();
        assert_eq!(
            run(
                r#"{"a":1,"new":0,"v":{"x":9,"y":2},"list":[1,2]}"#,
                r#"{"a":1,"v":{"x":1.50,"y":3,"z":4}}"#
            ),
            Ok(lines(r#"{"a":1,"new":0,"v":{"x":9,"y":3,"z":4}}"#))
        );
        assert_eq!(
            run(
                r#"{"a":1,"v":{"x":7,"y":2},"list":[1,2]}"#,
                r#"{"a":1,"v":{"x":8,"y":2},"list":[1,2]}"#
            ),
            Err("v.x".into())
        );
        assert_eq!(
            run(
                r#"{"a":1,"v":{"x":1.50,"y":2},"list":[1]}"#,
                r#"{"a":1,"v":{"x":1.50,"y":2},"list":[1,2,3]}"#
            ),
            Err("list".into())
        );
        assert_eq!(
            merge("", r#"{"a":1}"#, r#"{"b":2}"#).unwrap(),
            Ok(lines(r#"{"b":2,"a":1}"#))
        );
        assert_eq!(merge("schema = 1", "{}", "{}"), None);
    }
}
