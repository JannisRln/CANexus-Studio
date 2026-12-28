//! # canexus-signal-engine
//!
//! Headless, GUI-independent signal index and search engine for firmware
//! ELF/DWARF debug information.
//!
//! Pipeline: [`ElfArtifact`] (immutable bytes and content identity) →
//! [`DwarfCatalog`] (shared bounded parser from `canexus-firmware-debug`) →
//! [`SignalIndex`] (compact, interned, generation-bound template tree with
//! virtual array elements) → [`SearchEngine`] (exact, prefix, literal, word,
//! fuzzy and regex search with ranking, highlighting, top-K pages, tree
//! pages, parallel workers, incremental reuse and cancellation).
//!
//! ## Guarantees
//!
//! - **Exactness:** every candidate is evaluated by the shared [`matcher`];
//!   pruning is sound (no false negatives) and results equal an exhaustive
//!   evaluation ([`oracle::exhaustive`]) in concrete mode; generic mode
//!   intentionally matches array definitions once rather than all instances.
//! - **Determinism:** ranking uses a total key `(rank, secondary score,
//!   depth, path, compilation unit, ordinal)`; pages are identical for any
//!   thread count.
//! - **Safe invalidation:** every index build or cache load gets a fresh
//!   [`IndexGeneration`]; [`SignalId`]s and [`Annotations`] of another
//!   generation are rejected.
//! - **Bounded resources:** [`IndexLimits`] cap construction, result windows
//!   are capped by [`search::MAX_WINDOW`], query caches by a byte budget.
//!   Array elements are never materialized.
//! - **No authority:** addresses are offline ELF candidates. The engine has
//!   no device, transport, XCP or GUI dependency; live access checks stay in
//!   the application.
//!
//! The crate forbids `unsafe` code (workspace lint). SIMD acceleration comes
//! from `memchr`/`regex` (runtime-detected, safe APIs) and auto-vectorized
//! mask filtering.

pub mod annotations;
pub mod artifact;
mod error;
pub mod fixture;
pub mod index;
pub mod mask;
pub mod matcher;
pub mod oracle;
pub mod persist;
pub mod search;
pub mod strings;
mod sync;

pub use annotations::{Annotation, Annotations, AnnotationsBuilder, ContextId};
pub use artifact::{source_identity, DwarfCatalog, ElfArtifact};
pub use canexus_firmware_debug::dwarf::Limits as DwarfLimits;
pub use canexus_firmware_debug::selector::{Step as SelectorStep, SymbolKey as SignalSelector};
pub use error::{EngineError, Result};
pub use index::{
    AddressMap, BuildOptions, BuildTimings, IndexLimits, IndexStatistics, Located, SignalIndex,
    SignalKind, SignalMetadata, SourceIdentity, TemplateClass, TemplateFacts, TypeCategory,
};
pub use matcher::{Mode as SearchMode, Options as SearchFields};
pub use search::{
    Access, CacheStatistics, CandidateSource, ScoreInput, SearchEngine, SearchOptions, SearchPage,
    SearchQuery, SearchResult, SearchStats, TreePage, TreeRequest, TreeRow, LOCATE_WINDOW,
};
pub use sync::{CancellationToken, IndexGeneration, SignalId};
