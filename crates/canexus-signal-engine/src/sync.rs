//! Cancellation and index generations.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Cooperative cancellation shared between a caller and a running build or
/// search. Cloning shares the flag. Workers poll it at bounded intervals, so
/// cancellation latency is bounded by one polling interval per worker.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    /// Creates a token that is not cancelled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests cancellation. Idempotent.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// True once [`CancellationToken::cancel`] was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Process-unique identity of one immutable index instance.
///
/// Every build or cache load receives a fresh generation. [`crate::SignalId`]
/// values carry their generation, so an identity from a revoked or rebuilt
/// index is rejected instead of silently naming another signal.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct IndexGeneration(pub u64);

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

impl IndexGeneration {
    /// Allocates the next generation.
    #[must_use]
    pub fn next() -> Self {
        Self(NEXT_GENERATION.fetch_add(1, Ordering::Relaxed))
    }
}

/// Generation-bound identity of one concrete signal.
///
/// The ordinal is the signal's position in the deterministic preorder of the
/// complete hierarchy (roots in DWARF order, members in declaration order,
/// array elements in row-major order). It is stable within its generation
/// and must never be persisted or sent to a device.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SignalId {
    pub generation: IndexGeneration,
    pub ordinal: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generations_are_unique_and_tokens_shared() {
        let a = IndexGeneration::next();
        let b = IndexGeneration::next();
        assert_ne!(a, b);
        let token = CancellationToken::new();
        let shared = token.clone();
        assert!(!shared.is_cancelled());
        token.cancel();
        assert!(shared.is_cancelled());
    }
}
