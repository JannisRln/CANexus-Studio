//! Differential parity between the legacy `xcp::hierarchy::walk` and the
//! isolated signal engine index on identical firmware fixtures.

use canexus_core::xcp::dwarf::{Catalog, Limits};
use canexus_core::xcp::hierarchy::walk;
use canexus_signal_engine::fixture::{dataset, rich, Shape};
use canexus_signal_engine::{BuildOptions, ElfArtifact};

/// Asserts that the engine enumerates exactly the legacy hierarchy rows, in
/// the same order and with the same paths, types, depths, expandability,
/// address candidates, selectors and completeness.
fn assert_parity(bytes: &[u8]) -> u64 {
    let catalog = Catalog::parse(bytes, Limits::default()).expect("catalog");
    let mut rows = Vec::new();
    let complete = walk(&catalog, |entry| {
        rows.push(entry);
        true
    });
    let index = ElfArtifact::from_bytes(bytes.to_vec())
        .build_index(&BuildOptions::default())
        .expect("index");
    assert_eq!(index.is_complete(), complete, "completeness");
    assert_eq!(index.signal_count(), rows.len() as u64, "signal count");
    for (ordinal, row) in rows.iter().enumerate() {
        let id = index.signal(ordinal as u64).expect("ordinal");
        let meta = index.metadata(id).expect("metadata");
        assert_eq!(meta.path, row.path, "path of ordinal {ordinal}");
        assert_eq!(meta.leaf(), row.leaf, "leaf of {}", row.path);
        assert_eq!(meta.type_name, row.ty, "type of {}", row.path);
        assert_eq!(meta.depth, row.depth, "depth of {}", row.path);
        assert_eq!(meta.expandable, row.expandable, "expandable {}", row.path);
        assert_eq!(meta.address, row.address, "address of {}", row.path);
        assert_eq!(meta.selector, row.key, "selector of {}", row.path);
    }
    rows.len() as u64
}

#[test]
fn engine_matches_legacy_hierarchy_on_rich_fixture() {
    assert!(assert_parity(&rich().elf()) > 1000);
}

#[test]
fn engine_matches_legacy_hierarchy_on_generated_datasets() {
    for (shape, signals, seed) in [
        (Shape::Flat, 4_000, 1),
        (Shape::Flat, 2_500, 7),
        (Shape::Arrays, 6_000, 3),
        (Shape::Arrays, 3_000, 11),
    ] {
        let count = assert_parity(&dataset(shape, signals, seed).elf());
        assert!(count >= signals, "{shape:?} {count} < {signals}");
    }
}
