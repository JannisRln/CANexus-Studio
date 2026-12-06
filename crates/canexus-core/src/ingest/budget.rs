//! Shared accounting for live batch allocations.

use std::sync::{
    atomic::{AtomicUsize, Ordering::Relaxed},
    Arc,
};

/// A byte limit shared by producers and every batch they hand out.
///
/// Clone this handle when constructing producers that must share one limit.
#[derive(Clone, Debug)]
pub struct BatchBudget(Arc<Usage>);

#[derive(Debug)]
struct Usage {
    target: usize,
    limit: usize,
    live: AtomicUsize,
    peak: AtomicUsize,
    pools: Option<AdmissionPools>,
}

impl BatchBudget {
    /// Creates a budget whose byte target and admission limit are the same.
    #[must_use]
    pub fn new(limit_bytes: usize) -> Self {
        Self::with_burst_reserve(limit_bytes, limit_bytes)
            .expect("equal target and limit are valid")
    }

    /// Creates a budget that can temporarily exceed its target up to the admission limit.
    /// Returns `None` if the byte target exceeds the limit.
    #[must_use]
    pub fn with_burst_reserve(target_bytes: usize, limit_bytes: usize) -> Option<Self> {
        (target_bytes <= limit_bytes).then(|| {
            Self(Arc::new(Usage {
                target: target_bytes,
                limit: limit_bytes,
                live: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                pools: None,
            }))
        })
    }

    /// Soft target for shared batch bytes. Admission continues up to the limit.
    #[must_use]
    pub fn target_bytes(&self) -> usize {
        self.0.target
    }

    /// Maximum charge across all producers sharing this budget.
    #[must_use]
    pub fn limit_bytes(&self) -> usize {
        self.0.limit
    }

    /// Current charge, including storage pinned outside subscriber queues.
    #[must_use]
    pub fn live_bytes(&self) -> usize {
        self.0.live.load(Relaxed)
    }

    /// Approximate additional admission capacity at the time of observation.
    ///
    /// Other classes may consume common capacity immediately afterwards.
    /// Use this to schedule pressure relief, not as a reservation guarantee.
    #[must_use]
    pub fn available_bytes(&self) -> usize {
        let local = self.0.limit - self.live_bytes();
        self.0
            .pools
            .as_ref()
            .map_or(local, |pools| local.min(pools.available_bytes()))
    }

    /// Highest charge reached since creation (including concurrent provisional charges).
    #[must_use]
    pub fn peak_bytes(&self) -> usize {
        self.0.peak.load(Relaxed)
    }

    /// Reserves managed bytes for non-batch allocations such as caches or writer
    /// buffers. Hold the returned lease until the backing allocation is freed.
    /// The caller must charge actual capacity, not just initialized length.
    #[must_use]
    pub fn try_reserve_bytes(&self, bytes: usize) -> Option<MemoryReservation> {
        self.reserve(bytes)
            .map(|lease| MemoryReservation { _lease: lease })
    }

    pub(super) fn reserve(&self, bytes: usize) -> Option<BatchLease> {
        let previous = self
            .0
            .live
            .try_update(Relaxed, Relaxed, |live| {
                live.checked_add(bytes).filter(|&next| next <= self.0.limit)
            })
            .ok()?;
        let reserved_bytes = match &self.0.pools {
            Some(pools) => match pools.claim(bytes) {
                Some(reserved) => reserved,
                None => {
                    self.0.live.fetch_sub(bytes, Relaxed);
                    return None;
                }
            },
            None => 0,
        };
        self.0.peak.fetch_max(previous + bytes, Relaxed);
        Some(BatchLease {
            budget: self.clone(),
            bytes,
            reserved_bytes,
        })
    }
}

/// Owns one charge, moved from the producer to the shared batch.
#[derive(Debug)]
pub(super) struct BatchLease {
    budget: BatchBudget,
    bytes: usize,
    reserved_bytes: usize,
}

impl BatchLease {
    pub(super) fn belongs_to(&self, budget: &BatchBudget) -> bool {
        Arc::ptr_eq(&self.budget.0, &budget.0)
    }
}

impl Drop for BatchLease {
    fn drop(&mut self) {
        if let Some(pools) = &self.budget.0.pools {
            pools.release(self.bytes, self.reserved_bytes);
        }
        self.budget.0.live.fetch_sub(self.bytes, Relaxed);
    }
}

/// Lifetime charge for a managed non-batch allocation.
///
/// Dropping it returns the credit. Moving it does not duplicate the charge.
/// Declare it after the backing storage so Rust drops the storage first.
#[derive(Debug)]
pub struct MemoryReservation {
    _lease: BatchLease,
}

/// Machine-local managed RAM profile. No memory is preallocated by this type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryProfile {
    total: usize,
    capture_reserve: usize,
    recorder_reserve: usize,
}

impl MemoryProfile {
    /// Validates a nonzero budget and disjoint critical reservations.
    /// Zero reservations are permitted for callers who explicitly opt out.
    #[must_use]
    pub fn new(total: usize, capture_reserve: usize, recorder_reserve: usize) -> Option<Self> {
        let reserved = capture_reserve.checked_add(recorder_reserve)?;
        (total > 0 && reserved <= total).then_some(Self {
            total,
            capture_reserve,
            recorder_reserve,
        })
    }

    /// Suggests a profile from the available RAM reported by the host.
    ///
    /// Uses half of the supplied capacity and reserves one sixteenth of that
    /// managed budget for each critical class. This is a sizing policy, not an
    /// OS memory-pressure detector or a process RSS guarantee.
    #[must_use]
    pub fn automatic(available_bytes: usize) -> Option<Self> {
        let total = available_bytes / 2;
        Self::new(total, total / 16, total / 16)
    }

    /// Total managed capacity, excluding unaccounted process overhead.
    #[must_use]
    pub const fn total_bytes(self) -> usize {
        self.total
    }

    /// Capacity protected from recorder and flexible allocations.
    #[must_use]
    pub const fn capture_reserve_bytes(self) -> usize {
        self.capture_reserve
    }

    /// Capacity protected from capture and flexible allocations.
    #[must_use]
    pub const fn recorder_reserve_bytes(self) -> usize {
        self.recorder_reserve
    }

    /// Capacity available on demand to all allocation classes.
    #[must_use]
    pub const fn shared_bytes(self) -> usize {
        self.total - self.capture_reserve - self.recorder_reserve
    }
}

#[derive(Debug)]
struct Pool {
    limit: usize,
    live: AtomicUsize,
    peak: AtomicUsize,
}

impl Pool {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            live: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        })
    }

    fn claim(&self, bytes: usize) -> bool {
        let Ok(previous) = self.live.try_update(Relaxed, Relaxed, |live| {
            live.checked_add(bytes).filter(|&next| next <= self.limit)
        }) else {
            return false;
        };
        self.peak.fetch_max(previous + bytes, Relaxed);
        true
    }

    fn claim_up_to(&self, bytes: usize) -> usize {
        let previous = self
            .live
            .try_update(Relaxed, Relaxed, |live| {
                Some(live + bytes.min(self.limit - live))
            })
            .expect("partial admission always has a valid result");
        let taken = bytes.min(self.limit - previous);
        self.peak.fetch_max(previous + taken, Relaxed);
        taken
    }

    fn release(&self, bytes: usize) {
        self.live.fetch_sub(bytes, Relaxed);
    }

    fn available_bytes(&self) -> usize {
        self.limit - self.live.load(Relaxed)
    }

    fn snapshot(&self) -> PoolUsage {
        PoolUsage {
            capacity_bytes: self.limit,
            live_bytes: self.live.load(Relaxed),
            peak_bytes: self.peak.load(Relaxed),
        }
    }
}

#[derive(Debug)]
struct AdmissionPools {
    shared: Arc<Pool>,
    reserved: Option<Arc<Pool>>,
}

impl AdmissionPools {
    fn available_bytes(&self) -> usize {
        self.shared.available_bytes()
            + self
                .reserved
                .as_ref()
                .map_or(0, |pool| pool.available_bytes())
    }

    fn claim(&self, bytes: usize) -> Option<usize> {
        let Some(reserved) = &self.reserved else {
            return self.shared.claim(bytes).then_some(0);
        };
        // Use the common capacity first; critical headroom is a burst reserve.
        // A request may span both pools without allocating an additional lease.
        let common = self.shared.claim_up_to(bytes);
        let remainder = bytes - common;
        if reserved.claim(remainder) {
            Some(remainder)
        } else {
            self.shared.release(common);
            None
        }
    }

    fn release(&self, bytes: usize, reserved_bytes: usize) {
        if let Some(reserved) = &self.reserved {
            reserved.release(reserved_bytes);
        }
        self.shared.release(bytes - reserved_bytes);
    }
}

/// Diagnostic snapshot of one admission pool.
///
/// Concurrent observations are approximate. Peaks include provisional
/// reservations during admission; they are not process RSS measurements.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoolUsage {
    /// Maximum charged capacity.
    pub capacity_bytes: usize,
    /// Currently charged capacity.
    pub live_bytes: usize,
    /// Highest observed charge, including provisional admissions.
    pub peak_bytes: usize,
}

/// Independent pool snapshots. Individual peaks need not occur simultaneously.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ResourceUsage {
    /// Common on-demand capacity.
    pub shared: PoolUsage,
    /// Protected capture-class headroom.
    pub capture_reserve: PoolUsage,
    /// Protected recorder-class headroom.
    pub recorder_reserve: PoolUsage,
}

impl ResourceUsage {
    /// Sum of sampled pool usage, not an atomic cross-pool snapshot.
    #[must_use]
    pub const fn live_bytes(self) -> usize {
        self.shared.live_bytes + self.capture_reserve.live_bytes + self.recorder_reserve.live_bytes
    }
}

/// Application-owned RAM admission manager.
///
/// All sessions must receive clones of these budget handles from the same
/// manager. Shared batches keep their original capture charge across consumers;
/// do not charge the same backing allocation again in Trace or recording.
/// Flexible clients compete for common capacity, while the two critical classes
/// can additionally consume their own protected reserve. No pool is preallocated.
/// Admission performs atomic accounting, not allocation, eviction or I/O.
///
/// A capture-class reserve is protected from other classes, not from already
/// pinned capture batches. The history worker must trim retained data before
/// the capture ceiling is reached; this manager never invalidates live handles.
#[derive(Clone, Debug)]
pub struct ResourceManager {
    profile: MemoryProfile,
    shared: Arc<Pool>,
    capture_reserve: Arc<Pool>,
    recorder_reserve: Arc<Pool>,
    capture: BatchBudget,
    recorder: BatchBudget,
    flexible: BatchBudget,
}

impl ResourceManager {
    /// Creates a single admission domain for the supplied profile.
    #[must_use]
    pub fn new(profile: MemoryProfile) -> Self {
        let shared = Pool::new(profile.shared_bytes());
        let capture_reserve = Pool::new(profile.capture_reserve);
        let recorder_reserve = Pool::new(profile.recorder_reserve);
        let budget = |reserved: Option<&Arc<Pool>>| {
            let reserve = reserved.map_or(0, |pool| pool.limit);
            BatchBudget(Arc::new(Usage {
                target: shared.limit,
                limit: shared.limit + reserve,
                live: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                pools: Some(AdmissionPools {
                    shared: Arc::clone(&shared),
                    reserved: reserved.cloned(),
                }),
            }))
        };
        let capture = budget(Some(&capture_reserve));
        let recorder = budget(Some(&recorder_reserve));
        let flexible = budget(None);
        Self {
            profile,
            shared,
            capture_reserve,
            recorder_reserve,
            capture,
            recorder,
            flexible,
        }
    }

    /// Returns the active profile; replacing it requires a new admission domain.
    #[must_use]
    pub const fn profile(&self) -> MemoryProfile {
        self.profile
    }

    /// Shared batch backing budget for every capture session.
    #[must_use]
    pub fn capture_budget(&self) -> BatchBudget {
        self.capture.clone()
    }

    /// Budget for additional writer buffers, not shared batch references.
    #[must_use]
    pub fn recorder_budget(&self) -> BatchBudget {
        self.recorder.clone()
    }

    /// Shared budget for expendable caches and other noncritical allocations.
    #[must_use]
    pub fn flexible_budget(&self) -> BatchBudget {
        self.flexible.clone()
    }

    /// Reports actual managed pool charges and individual high-water marks.
    #[must_use]
    pub fn usage(&self) -> ResourceUsage {
        ResourceUsage {
            shared: self.shared.snapshot(),
            capture_reserve: self.capture_reserve.snapshot(),
            recorder_reserve: self.recorder_reserve.snapshot(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::Barrier, thread};

    #[test]
    fn reserve_can_cross_the_target_but_not_the_limit() {
        assert!(BatchBudget::with_burst_reserve(65, 64).is_none());
        let budget = BatchBudget::with_burst_reserve(32, 64).unwrap();
        assert_eq!(budget.target_bytes(), 32);
        assert_eq!(budget.limit_bytes(), 64);
        let steady = budget.reserve(32).unwrap();
        let burst = budget.reserve(32).unwrap();
        assert!(budget.reserve(1).is_none());
        drop(burst);
        assert_eq!(budget.live_bytes(), 32);
        assert_eq!(budget.peak_bytes(), 64);
        drop(steady);
        assert_eq!(budget.live_bytes(), 0);
    }

    #[test]
    fn concurrent_reservations_cannot_overcommit() {
        let budget = BatchBudget::new(64);
        let ready = Barrier::new(2);
        let attempted = Barrier::new(2);

        let successes = thread::scope(|scope| {
            let reserve = || {
                ready.wait();
                let lease = budget.reserve(64);
                attempted.wait();
                lease.is_some()
            };
            let other = scope.spawn(reserve);
            usize::from(reserve()) + usize::from(other.join().unwrap())
        });

        assert_eq!(successes, 1);
        assert_eq!(budget.peak_bytes(), 64);
        assert_eq!(budget.live_bytes(), 0);
    }

    #[test]
    fn protected_reserves_survive_flexible_pressure() {
        let manager = ResourceManager::new(MemoryProfile::new(100, 20, 10).unwrap());
        let flexible = manager.flexible_budget();
        let capture = manager.capture_budget();
        let recorder = manager.recorder_budget();
        let cached = flexible.try_reserve_bytes(70).unwrap();
        assert!(flexible.try_reserve_bytes(1).is_none());
        let live = capture.try_reserve_bytes(20).unwrap();
        assert!(capture.try_reserve_bytes(1).is_none());
        let writing = recorder.try_reserve_bytes(10).unwrap();
        assert!(recorder.try_reserve_bytes(1).is_none());
        assert_eq!(manager.usage().live_bytes(), 100);
        assert_eq!(capture.available_bytes(), 0);
        drop(cached);
        assert_eq!(capture.available_bytes(), 70);
        let extra = recorder.try_reserve_bytes(70).unwrap();
        assert_eq!(manager.usage().live_bytes(), 100);
        drop((live, writing, extra));
        assert_eq!(manager.usage().live_bytes(), 0);
    }

    #[test]
    fn split_reservation_and_failed_admission_return_credit() {
        let manager = ResourceManager::new(MemoryProfile::new(100, 20, 10).unwrap());
        let flexible = manager.flexible_budget();
        let capture = manager.capture_budget();
        let cached = flexible.try_reserve_bytes(60).unwrap();
        assert!(capture.try_reserve_bytes(31).is_none());
        assert_eq!(manager.usage().shared.live_bytes, 60);
        assert_eq!(manager.usage().capture_reserve.live_bytes, 0);
        assert_eq!(capture.live_bytes(), 0);
        let charge = capture.try_reserve_bytes(30).unwrap();
        assert_eq!(manager.usage().shared.live_bytes, 70);
        assert_eq!(manager.usage().capture_reserve.live_bytes, 20);
        assert_eq!(capture.live_bytes(), 30);
        drop((cached, charge));
        assert_eq!(manager.usage().live_bytes(), 0);
    }

    #[test]
    fn cloned_managers_do_not_duplicate_capacity() {
        let manager = ResourceManager::new(MemoryProfile::new(100, 20, 10).unwrap());
        let other = manager.clone();
        let capture = manager.capture_budget();
        let charge = capture.try_reserve_bytes(90).unwrap();
        assert!(other.capture_budget().try_reserve_bytes(1).is_none());
        assert!(other.flexible_budget().try_reserve_bytes(1).is_none());
        let recorder = other.recorder_budget().try_reserve_bytes(10).unwrap();
        drop(manager);
        assert_eq!(other.usage().live_bytes(), 100);
        drop((charge, recorder));
        assert_eq!(other.usage().live_bytes(), 0);
    }

    #[test]
    fn concurrent_classes_cannot_overcommit_common_capacity() {
        let manager = ResourceManager::new(MemoryProfile::new(100, 20, 10).unwrap());
        let ready = Barrier::new(3);
        let admitted = Barrier::new(3);
        thread::scope(|scope| {
            for budget in [manager.capture_budget(), manager.flexible_budget()] {
                let ready = &ready;
                let admitted = &admitted;
                scope.spawn(move || {
                    ready.wait();
                    let charge = budget.try_reserve_bytes(70);
                    admitted.wait();
                    ready.wait();
                    drop(charge);
                });
            }
            ready.wait();
            admitted.wait();
            let usage = manager.usage();
            ready.wait();
            assert_eq!(usage.shared.live_bytes, 70);
            assert!(usage.live_bytes() <= 100);
        });
        assert_eq!(manager.usage().live_bytes(), 0);
    }

    #[test]
    fn automatic_and_large_profiles_do_not_preallocate() {
        assert!(MemoryProfile::new(0, 0, 0).is_none());
        assert!(MemoryProfile::new(10, usize::MAX, 1).is_none());
        assert!(MemoryProfile::new(10, 5, 6).is_none());
        let auto = MemoryProfile::automatic(1024).unwrap();
        assert_eq!(auto.total_bytes(), 512);
        assert_eq!(auto.capture_reserve_bytes(), 32);
        assert_eq!(auto.recorder_reserve_bytes(), 32);
        assert_eq!(auto.shared_bytes(), 448);
        #[cfg(target_pointer_width = "64")]
        {
            let gib = 1024_usize.pow(3);
            let profile = MemoryProfile::new(64 * gib, gib, gib).unwrap();
            let manager = ResourceManager::new(profile);
            assert_eq!(manager.usage().live_bytes(), 0);
            let lease = manager
                .capture_budget()
                .try_reserve_bytes(60 * gib)
                .unwrap();
            assert_eq!(manager.usage().live_bytes(), 60 * gib);
            drop(lease);
            assert_eq!(manager.usage().live_bytes(), 0);
        }
    }
}
