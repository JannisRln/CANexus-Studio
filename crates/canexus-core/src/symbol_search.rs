//! Offline symbol queries. Compile once per worker request, then check
//! cancellation between records. No addresses are resolved by the matcher.
//!
//! The matcher is owned by the isolated `canexus-signal-engine` crate; this
//! module re-exports it so that existing Core and application users share
//! one implementation.

pub mod a2l;

pub use canexus_signal_engine::matcher::{Fields, Hit, Mode, Options, Query, MAX_QUERY_BYTES};
