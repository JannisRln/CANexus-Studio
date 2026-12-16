//! ECU context of XCP widgets (REQ-XCP-UX-002), independent of any toolkit.
//!
//! A page may supply a default ECU. Each widget either inherits it, names
//! one ECU explicitly, or works with several ECUs. The effective context
//! only selects the ECU for *new* bindings and filters presentation;
//! existing signal, write and draft bindings always carry their own ECU and
//! are never rewritten when the page default or the widget mode changes.

use std::collections::BTreeSet;

/// Maximum ECUs a multi-ECU widget may list.
pub const MAX_CONTEXT_ECUS: usize = 16;

/// Persisted per-widget context mode.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum ContextMode {
    /// Follow the page default ECU (default).
    #[default]
    Inherited,
    /// Use exactly this ECU, independent of the page.
    Explicit(String),
    /// Work with these ECUs; new bindings need an explicit ECU choice.
    Multiple(BTreeSet<String>),
}

/// Why a context configuration is rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContextError {
    EmptyEcu,
    EmptyMultiple,
    TooManyEcus,
}

impl ContextMode {
    pub fn validate(&self) -> Result<(), ContextError> {
        match self {
            Self::Inherited => Ok(()),
            Self::Explicit(ecu) if ecu.is_empty() => Err(ContextError::EmptyEcu),
            Self::Explicit(_) => Ok(()),
            Self::Multiple(ecus) if ecus.is_empty() => Err(ContextError::EmptyMultiple),
            Self::Multiple(ecus) if ecus.len() > MAX_CONTEXT_ECUS => Err(ContextError::TooManyEcus),
            Self::Multiple(ecus) if ecus.iter().any(String::is_empty) => {
                Err(ContextError::EmptyEcu)
            }
            Self::Multiple(_) => Ok(()),
        }
    }
}

/// Effective context after applying the page default.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Effective {
    /// Inherited, but the page names no default ECU.
    Unassigned,
    /// Exactly one ECU; `inherited` tells whether it came from the page.
    Single { ecu: String, inherited: bool },
    /// Several ECUs.
    Multiple(BTreeSet<String>),
}

impl Effective {
    /// Resolves the widget mode against the optional page default.
    pub fn resolve(page_default: Option<&str>, mode: &ContextMode) -> Self {
        match mode {
            ContextMode::Inherited => match page_default {
                Some(ecu) if !ecu.is_empty() => Self::Single {
                    ecu: ecu.to_owned(),
                    inherited: true,
                },
                _ => Self::Unassigned,
            },
            ContextMode::Explicit(ecu) => Self::Single {
                ecu: ecu.clone(),
                inherited: false,
            },
            ContextMode::Multiple(ecus) => Self::Multiple(ecus.clone()),
        }
    }

    /// The ECU that a newly added binding receives without asking, if the
    /// context is unambiguous.
    pub fn target_for_new_binding(&self) -> Option<&str> {
        match self {
            Self::Single { ecu, .. } => Some(ecu),
            Self::Unassigned | Self::Multiple(_) => None,
        }
    }

    pub fn contains(&self, ecu: &str) -> bool {
        match self {
            Self::Unassigned => false,
            Self::Single { ecu: own, .. } => own == ecu,
            Self::Multiple(ecus) => ecus.contains(ecu),
        }
    }
}

/// Presentation state of one existing binding; the binding itself is never
/// modified by context changes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingContext {
    /// Bound ECU is in the effective context and known to the project.
    InContext,
    /// Bound ECU is valid but outside the current context; shown with its
    /// ECU label, never retargeted.
    OutOfContext,
    /// Bound ECU is not (or no longer) defined in the project; retained.
    MissingEcu,
}

/// Classifies one binding's own ECU against the context and the project's
/// known ECUs.
pub fn classify(
    binding_ecu: &str,
    effective: &Effective,
    known: &BTreeSet<String>,
) -> BindingContext {
    if !known.contains(binding_ecu) {
        BindingContext::MissingEcu
    } else if effective.contains(binding_ecu) {
        BindingContext::InContext
    } else {
        BindingContext::OutOfContext
    }
}

/// Context ECUs that the project does not define (diagnostic only).
pub fn unknown_context_ecus(mode: &ContextMode, known: &BTreeSet<String>) -> Vec<String> {
    match mode {
        ContextMode::Inherited => Vec::new(),
        ContextMode::Explicit(ecu) => (!known.contains(ecu))
            .then(|| ecu.clone())
            .into_iter()
            .collect(),
        ContextMode::Multiple(ecus) => ecus
            .iter()
            .filter(|e| !known.contains(*e))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn inherited_follows_page_default_and_explicit_ignores_it() {
        let inherited = ContextMode::Inherited;
        assert_eq!(Effective::resolve(None, &inherited), Effective::Unassigned);
        assert_eq!(
            Effective::resolve(Some("motor"), &inherited),
            Effective::Single {
                ecu: "motor".into(),
                inherited: true
            }
        );
        let explicit = ContextMode::Explicit("battery".into());
        for page in [None, Some("motor")] {
            assert_eq!(
                Effective::resolve(page, &explicit).target_for_new_binding(),
                Some("battery")
            );
        }
    }

    #[test]
    fn multiple_requires_an_explicit_choice_for_new_bindings() {
        let mode = ContextMode::Multiple(set(&["motor", "battery"]));
        let effective = Effective::resolve(Some("motor"), &mode);
        assert_eq!(effective.target_for_new_binding(), None);
        assert!(effective.contains("battery"));
        assert!(!effective.contains("gateway"));
        assert_eq!(Effective::Unassigned.target_for_new_binding(), None);
    }

    #[test]
    fn page_default_change_never_retargets_existing_bindings() {
        let known = set(&["motor", "battery"]);
        let mode = ContextMode::Inherited;
        // A draft was created while the page default was "motor".
        let draft_ecu = Effective::resolve(Some("motor"), &mode)
            .target_for_new_binding()
            .unwrap()
            .to_owned();
        // The page default changes: the draft keeps its ECU and is only
        // presented as out of context.
        let after = Effective::resolve(Some("battery"), &mode);
        assert_eq!(draft_ecu, "motor");
        assert_eq!(
            classify(&draft_ecu, &after, &known),
            BindingContext::OutOfContext
        );
        assert_eq!(after.target_for_new_binding(), Some("battery"));
        // Removing the ECU object retains the binding as missing.
        assert_eq!(
            classify(&draft_ecu, &after, &set(&["battery"])),
            BindingContext::MissingEcu
        );
    }

    #[test]
    fn validation_and_unknown_context_diagnostics() {
        assert_eq!(ContextMode::Inherited.validate(), Ok(()));
        assert_eq!(
            ContextMode::Explicit(String::new()).validate(),
            Err(ContextError::EmptyEcu)
        );
        assert_eq!(
            ContextMode::Multiple(BTreeSet::new()).validate(),
            Err(ContextError::EmptyMultiple)
        );
        let many: BTreeSet<String> = (0..=MAX_CONTEXT_ECUS).map(|i| format!("e{i}")).collect();
        assert_eq!(
            ContextMode::Multiple(many).validate(),
            Err(ContextError::TooManyEcus)
        );
        let known = set(&["motor"]);
        assert_eq!(
            unknown_context_ecus(&ContextMode::Multiple(set(&["motor", "ghost"])), &known),
            ["ghost"]
        );
        assert!(unknown_context_ecus(&ContextMode::Explicit("motor".into()), &known).is_empty());
    }
}
