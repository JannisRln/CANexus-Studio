//! Shared fixtures for integration tests.
#![allow(dead_code)]

use canexus_signal_engine::fixture::Fixture;
use canexus_signal_engine::{BuildOptions, ElfArtifact, SignalIndex};

pub use canexus_signal_engine::fixture::rich as rich_fixture;

/// Builds the index of a fixture with default options.
pub fn build(fixture: &Fixture) -> SignalIndex {
    ElfArtifact::from_bytes(fixture.elf())
        .build_index(&BuildOptions::default())
        .expect("index")
}
