//! DWARF DIE catalog, provided by the shared firmware reader.
//!
//! The catalog never evaluates arbitrary location expressions or reads ECU
//! memory. DIE identities are artifact-local, not persistent symbol keys.

pub use canexus_firmware_debug::dwarf::*;

/// Bounded semantic comparison of selected symbols across firmware builds.
pub mod compare;
