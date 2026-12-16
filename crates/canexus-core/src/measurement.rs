//! Provider-qualified measurement object identities (ADR-008).
//!
//! A selected object is not yet a runtime sample identity: the owning
//! project/session, concrete acquisition source/channel and generation must
//! qualify it when binding acquisition. Never persist process-local catalog IDs.

use crate::{can::CanId, dbc::DbcSourceId};

/// A signal within one loaded DBC resource, independent of catalog priority.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct DbcSignalKey {
    /// Catalog-local resource identity.
    pub dbc: DbcSourceId,
    /// Typed message identifier; standard and extended IDs remain distinct.
    pub message: CanId,
    /// Signal name within the message.
    pub signal: String,
}

/// Provider-qualified object identity shared by measurement consumers.
///
/// DBC is the first provider. New providers add distinct variants rather than
/// overloading CAN identifiers or using display names as cross-source keys.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum MeasurementObjectKey {
    /// A signal decoded from CAN/CAN FD using a DBC definition.
    Dbc(DbcSignalKey),
}

impl MeasurementObjectKey {
    /// Constructs a DBC measurement object identity.
    #[must_use]
    pub fn dbc(dbc: DbcSourceId, message: CanId, signal: String) -> Self {
        Self::Dbc(DbcSignalKey {
            dbc,
            message,
            signal,
        })
    }

    /// Returns the DBC-specific identity only for DBC objects.
    #[must_use]
    pub fn as_dbc(&self) -> Option<&DbcSignalKey> {
        match self {
            Self::Dbc(key) => Some(key),
        }
    }

    /// Returns the DBC resource identity, if applicable.
    #[must_use]
    pub fn dbc_source(&self) -> Option<DbcSourceId> {
        self.as_dbc().map(|key| key.dbc)
    }

    /// Human-readable object name, not a unique identifier.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Dbc(key) => &key.signal,
        }
    }

    /// Human-readable provider/resource label, not a unique identifier.
    #[must_use]
    pub fn source_label(&self) -> String {
        match self {
            Self::Dbc(key) => format!("DBC #{}", key.dbc.get()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn dbc_identity_includes_resource_typed_message_and_signal() {
        let standard = CanId::standard(0x123).unwrap();
        let extended = CanId::extended(0x123).unwrap();
        let key = |dbc, message, signal: &str| {
            MeasurementObjectKey::dbc(DbcSourceId::new(dbc), message, signal.into())
        };
        let original = key(1, standard, "Speed");
        let keys = HashSet::from([
            original.clone(),
            key(2, standard, "Speed"),
            key(1, extended, "Speed"),
            key(1, CanId::standard(0x124).unwrap(), "Speed"),
            key(1, standard, "Other"),
            key(1, standard, "Speed"),
        ]);
        assert_eq!(keys.len(), 5);
        assert!(keys.contains(&original));
        assert_eq!(original.name(), "Speed");
        assert_eq!(original.source_label(), "DBC #1");
        assert_eq!(original.dbc_source(), Some(DbcSourceId::new(1)));
        assert_eq!(original.as_dbc().unwrap().message, standard);
    }
}
