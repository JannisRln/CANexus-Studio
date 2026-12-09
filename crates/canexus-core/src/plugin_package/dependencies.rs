//! Deterministic, non-executing dependency planning over a unique-provider
//! resolver. The application can supply its common built-in/native catalog;
//! the local package catalog supplies the same resolver for external packages.

use super::{valid_id, Package, Problem, MAX_ENTRIES};
use crate::plugin_host::{Requirement, Version};
use serde::Deserialize;
use std::collections::BTreeSet;

/// Maximum direct dependencies declared by one provider.
pub const MAX_DEPENDENCIES: usize = 32;

/// A portable numeric release range. The upper bound is exclusive.
/// The existing three-component host version contract is preserved.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Dependency {
    id: String,
    minimum: Version,
    maximum_exclusive: Option<Version>,
}

impl Dependency {
    pub fn new(
        id: &str,
        minimum: Version,
        maximum_exclusive: Option<Version>,
    ) -> Result<Self, Problem> {
        let dependency = Self {
            id: id.to_owned(),
            minimum,
            maximum_exclusive,
        };
        dependency.validate()?;
        Ok(dependency)
    }

    pub(super) fn validate(&self) -> Result<(), Problem> {
        if !valid_id(&self.id)
            || self
                .maximum_exclusive
                .is_some_and(|maximum| maximum <= self.minimum)
        {
            return Err(Problem::InvalidDependency);
        }
        Ok(())
    }

    #[must_use]
    pub fn requirement(&self) -> Requirement<'_> {
        Requirement {
            id: &self.id,
            minimum: self.minimum,
            maximum_exclusive: self.maximum_exclusive,
        }
    }
}

/// A resolved provider retains its original metadata and contract. The
/// implementation must not load code, grant permission or choose between
/// duplicate identities when answering a requirement.
pub trait Provider {
    fn id(&self) -> &str;
    fn dependencies(&self) -> &[Dependency];
}

impl Provider for &Package {
    fn id(&self) -> &str {
        self.manifest().id()
    }

    fn dependencies(&self) -> &[Dependency] {
        self.manifest().dependencies()
    }
}

/// Structured, deterministic failure for a complete dependency plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PlanError<E> {
    Limit,
    InvalidDependency {
        required_by: String,
    },
    DuplicateDependency {
        required_by: String,
        id: String,
    },
    IdentityMismatch {
        expected: String,
        actual: String,
    },
    Resolution {
        id: String,
        required_by: Option<String>,
        error: E,
    },
    /// Closed cycle, including the repeated start identity.
    Cycle(Vec<String>),
}

/// Return dependencies before their dependents, once per identity. Each
/// requirement is checked even when the provider was already visited, so
/// incompatible ranges cannot be hidden behind a previously resolved edge.
///
/// This is a metadata plan, not an activation order authorization or proof
/// of native ABI compatibility. The resolver must be one immutable snapshot.
pub fn plan<P, E>(
    requirements: &[Requirement<'_>],
    mut resolve: impl FnMut(Requirement<'_>) -> Result<P, E>,
) -> Result<Vec<P>, PlanError<E>>
where
    P: Provider,
{
    if requirements.len() > MAX_ENTRIES {
        return Err(PlanError::Limit);
    }
    let mut roots = requirements.to_vec();
    roots.sort_by_key(|requirement| {
        (
            requirement.id,
            requirement.minimum,
            requirement.maximum_exclusive,
        )
    });
    let mut state = State {
        visiting: Vec::new(),
        complete: BTreeSet::new(),
        ordered: Vec::new(),
    };
    for root in roots {
        state.visit(root, &mut resolve)?;
    }
    Ok(state.ordered)
}

struct State<P> {
    visiting: Vec<String>,
    complete: BTreeSet<String>,
    ordered: Vec<P>,
}

impl<P: Provider> State<P> {
    fn visit<E>(
        &mut self,
        requirement: Requirement<'_>,
        resolve: &mut impl FnMut(Requirement<'_>) -> Result<P, E>,
    ) -> Result<(), PlanError<E>> {
        let provider = resolve(requirement).map_err(|error| PlanError::Resolution {
            id: requirement.id.to_owned(),
            required_by: self.visiting.last().cloned(),
            error,
        })?;
        let id = provider.id();
        if id != requirement.id {
            return Err(PlanError::IdentityMismatch {
                expected: requirement.id.to_owned(),
                actual: id.to_owned(),
            });
        }
        if let Some(start) = self
            .visiting
            .iter()
            .position(|active| active.as_str() == id)
        {
            let mut cycle = self.visiting[start..].to_vec();
            cycle.push(id.to_owned());
            return Err(PlanError::Cycle(cycle));
        }
        if self.complete.contains(id) {
            return Ok(());
        }
        if self.complete.len() + self.visiting.len() >= MAX_ENTRIES
            || provider.dependencies().len() > MAX_DEPENDENCIES
        {
            return Err(PlanError::Limit);
        }
        let mut dependencies: Vec<_> = provider.dependencies().iter().collect();
        dependencies.sort_by(|left, right| left.id.cmp(&right.id));
        let mut ids = BTreeSet::new();
        for dependency in &dependencies {
            dependency
                .validate()
                .map_err(|_| PlanError::InvalidDependency {
                    required_by: id.to_owned(),
                })?;
            if !ids.insert(dependency.id.as_str()) {
                return Err(PlanError::DuplicateDependency {
                    required_by: id.to_owned(),
                    id: dependency.id.clone(),
                });
            }
        }
        drop(ids);
        self.visiting.push(id.to_owned());
        for dependency in dependencies {
            self.visit(dependency.requirement(), resolve)?;
        }
        let _ = self.visiting.pop();
        self.complete.insert(id.to_owned());
        self.ordered.push(provider);
        Ok(())
    }
}
