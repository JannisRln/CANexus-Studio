//! What a widget provider declares about its saved settings (ADR-015).
//!
//! The host writes, splits and merges settings by these declarations, so that
//! providers never decide on files, form or merging themselves.

use crate::widget_payload;

/// Who a setting belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scope {
    /// Content of the project, the same for everybody and versioned.
    Project,
    /// View of one person. The project holds only the default.
    Personal,
}

/// How a setting is changed, which decides how it can be merged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shape {
    /// One value, or a group of independent values with fixed names.
    Value,
    /// Entries in an order the user can see, one line each.
    Sequence,
    /// Named entries that are edited alone. The path is `objects.` and the
    /// name of the folder; each entry is a file of its own.
    Object,
    /// Data that only makes sense as a whole.
    Atomic,
}

/// Declaration of one setting and of everything below its path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Setting<'a> {
    /// Field names from the top of the configuration, separated by dots.
    pub path: &'a str,
    pub scope: Scope,
    pub shape: Shape,
    /// Name for the user, for example "Column widths".
    pub label: &'a str,
}

impl<'a> Setting<'a> {
    #[must_use]
    pub const fn project(path: &'a str, shape: Shape, label: &'a str) -> Self {
        Self {
            path,
            scope: Scope::Project,
            shape,
            label,
        }
    }

    #[must_use]
    pub const fn personal(path: &'a str, label: &'a str) -> Self {
        Self {
            path,
            scope: Scope::Personal,
            shape: Shape::Value,
            label,
        }
    }
}

/// All settings of one widget kind. A more specific path wins.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Contract<'a> {
    pub settings: &'a [Setting<'a>],
}

/// Whether `path` is `parent` or lies below it.
fn within(path: &str, parent: &str) -> bool {
    path.strip_prefix(parent)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

impl<'a> Contract<'a> {
    #[must_use]
    pub const fn new(settings: &'a [Setting<'a>]) -> Self {
        Self { settings }
    }

    /// The declaration that applies to `path`.
    #[must_use]
    pub fn setting(&self, path: &str) -> Option<&'a Setting<'a>> {
        self.settings
            .iter()
            .filter(|setting| within(path, setting.path))
            .max_by_key(|setting| setting.path.len())
    }

    /// An undeclared setting belongs to the project: nothing is hidden from
    /// the others by mistake.
    pub(crate) fn personal(&self, path: &str) -> bool {
        self.setting(path)
            .is_some_and(|setting| setting.scope == Scope::Personal)
    }

    /// Whether settings below `path` are declared on their own.
    pub(crate) fn divided(&self, path: &str) -> bool {
        self.settings.iter().any(|setting| {
            path.is_empty() || (setting.path.len() > path.len() && within(setting.path, path))
        })
    }

    pub(crate) fn has_personal(&self) -> bool {
        self.settings
            .iter()
            .any(|setting| setting.scope == Scope::Personal)
    }

    /// Checks that every setting of a configuration is declared.
    ///
    /// # Errors
    /// Returns the undeclared paths, or the reason why the text is unreadable.
    pub fn check(&self, configuration: &str) -> Result<(), String> {
        let undeclared = widget_payload::undeclared(configuration, self)?;
        if undeclared.is_empty() {
            Ok(())
        } else {
            Err(format!("undeclared settings: {}", undeclared.join(", ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_most_specific_declaration_applies() {
        let settings = [
            Setting::project("view", Shape::Value, "View"),
            Setting::personal("view.sort", "Sorting"),
        ];
        let contract = Contract::new(&settings);
        assert!(contract.personal("view.sort.column"));
        assert!(!contract.personal("view.sorting"));
        assert!(!contract.personal("other"));
        assert!(contract.divided("view") && !contract.divided("view.sort"));
        assert_eq!(contract.check(r#"{"view":{"a":1,"sort":{"b":2}}}"#), Ok(()));
        assert_eq!(
            contract.check(r#"{"view":{},"views":1}"#),
            Err("undeclared settings: views".into())
        );
        assert_eq!(contract.check(""), Ok(()));
    }
}
