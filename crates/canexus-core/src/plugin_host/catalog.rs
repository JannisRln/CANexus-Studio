//! Shared, non-executing lookup of statically linked protocol factories and
//! external packages. The two ABI revisions remain distinct; discovery is not
//! activation, approval, or a permission grant.

use crate::{
    plugin_package::{self, Package, ResolveError, Target},
    protocol_plugin::{self, Manifest},
};

use super::{Requirement, Version};

/// Metadata origin retains the actual contract instead of pretending that
/// native binaries and typed Rust factories implement the same ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Provider<'a> {
    Builtin(Manifest),
    Native(&'a Package),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    InvalidRequirement,
    Duplicate,
    BuiltinContract { requested: u16, supported: u16 },
    BuiltinVersion { installed: Version },
    Native(ResolveError),
}

/// An owner-supplied snapshot; the catalog never discovers on its own or
/// initializes a factory. The application supplies manifests from real linked
/// factories, not hardcoded version strings or project-controlled metadata.
pub struct Catalog<'a> {
    builtins: &'a [Manifest],
    packages: &'a plugin_package::Catalog,
}

impl<'a> Catalog<'a> {
    #[must_use]
    pub const fn new(builtins: &'a [Manifest], packages: &'a plugin_package::Catalog) -> Self {
        Self { builtins, packages }
    }

    /// Resolve a unique identity and version without loading native code.
    /// A native entry (even malformed) with a built-in ID fails closed.
    pub fn resolve(
        &self,
        requirement: Requirement<'_>,
        target: Target,
    ) -> Result<Provider<'a>, Error> {
        if !plugin_package::valid_id(requirement.id)
            || requirement
                .maximum_exclusive
                .is_some_and(|maximum| maximum <= requirement.minimum)
        {
            return Err(Error::InvalidRequirement);
        }
        let mut matches = self
            .builtins
            .iter()
            .filter(|manifest| manifest.id == requirement.id);
        let Some(manifest) = matches.next() else {
            return self
                .packages
                .resolve(requirement, target)
                .map(Provider::Native)
                .map_err(Error::Native);
        };
        if matches.next().is_some()
            || self
                .packages
                .entries()
                .iter()
                .any(|entry| entry.id.as_deref() == Some(requirement.id))
        {
            return Err(Error::Duplicate);
        }
        if manifest.contract_version != protocol_plugin::CONTRACT_VERSION {
            return Err(Error::BuiltinContract {
                requested: manifest.contract_version,
                supported: protocol_plugin::CONTRACT_VERSION,
            });
        }
        let installed = manifest.version;
        if installed < requirement.minimum
            || requirement
                .maximum_exclusive
                .is_some_and(|maximum| installed >= maximum)
        {
            return Err(Error::BuiltinVersion { installed });
        }
        Ok(Provider::Builtin(*manifest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol_plugin::{builtin::Xcp, ProtocolPlugin};

    fn requirement() -> Requirement<'static> {
        Requirement {
            id: Xcp::MANIFEST.id,
            minimum: Xcp::MANIFEST.version,
            maximum_exclusive: None,
        }
    }

    #[test]
    fn builtin_resolution_uses_real_factory_metadata_and_rejects_duplicates() {
        let packages = plugin_package::Catalog::default();
        let target = Target::LinuxX86_64;
        let builtins = [Xcp::MANIFEST];
        let catalog = Catalog::new(&builtins, &packages);
        assert_eq!(
            catalog.resolve(requirement(), target),
            Ok(Provider::Builtin(Xcp::MANIFEST))
        );
        let mut incompatible = requirement();
        incompatible.minimum = [u16::MAX; 3];
        assert_eq!(
            catalog.resolve(incompatible, target),
            Err(Error::BuiltinVersion {
                installed: Xcp::MANIFEST.version
            })
        );
        let duplicate = [Xcp::MANIFEST, Xcp::MANIFEST];
        assert_eq!(
            Catalog::new(&duplicate, &packages).resolve(requirement(), target),
            Err(Error::Duplicate)
        );
    }
}
