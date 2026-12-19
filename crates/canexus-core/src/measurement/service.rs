//! Headless, single-owner measurement delivery. Providers supply observations;
//! this module owns no hardware, thread, protocol implementation or GUI.
//!
//! The control owner must apply the plan through the authorized provider and
//! fence its route handles on disconnect/generation change. The recorder owns
//! durable completion separately; a failed delivery is never a successful log.

mod lifecycle;
pub use lifecycle::*;

use super::{
    history::{fair_capacity, HistorySample, LiveHistory, PushOutcome},
    subscriptions::{
        Acquisition, Capabilities, DeliveryMode, PlanError, PlannedAcquisition, Registry, Request,
        SubscriptionId,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    mem::size_of,
};

/// A process-local acquisition token, never supplied by an external provider.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct RouteId(u64);

/// Item and inline-byte limits. Metadata and allocation overhead are separate.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_acquisitions: usize,
    pub max_subscriptions: usize,
    pub history_bytes: usize,
    pub history_per_series: usize,
    pub delivery_bytes: usize,
    pub every_sample_capacity: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_acquisitions: 1024,
            max_subscriptions: 4096,
            history_bytes: super::history::DEFAULT_HISTORY_BYTES,
            history_per_series: 16_384,
            delivery_bytes: 64 * 1024 * 1024,
            every_sample_capacity: 1024,
        }
    }
}

/// Configured memory reservations per context. Control includes temporary
/// planning maps and old/new plan overlap. Indirect key/owner data requires
/// a provider-specific bound supplied at admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryBudget {
    pub history: usize,
    pub delivery: usize,
    pub control: usize,
    pub total: usize,
}

/// EverySample overflow behavior, independent of view coalescing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverflowPolicy {
    /// Reject new samples and report a delivery gap.
    ReportGap,
    /// Fence input after first loss; the recording owner must finalize incomplete.
    FailClosed,
}

/// A request and its independent loss policy.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsumerRequest<K, O> {
    pub request: Request<K, O>,
    pub overflow: OverflowPolicy,
}

/// Out-of-band counters remain accessible even if a queue is full.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeliveryStatus {
    pub accepted: u64,
    pub delivered: u64,
    pub coalesced: u64,
    pub lost: u64,
    pub pending: usize,
    pub peak_pending: usize,
    pub failed: bool,
}

/// Input and retention counters are not delivery or capture-loss counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Metrics {
    pub received: u64,
    pub history_evictions: u64,
    pub history_rejected: u64,
    pub stale_route_rejections: u64,
}

/// Retirement reports queue depth at the fence. Undrained EverySample items
/// are included in loss and force a fail-closed recording to be incomplete.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetiredDelivery {
    pub subscription: SubscriptionId,
    pub status: DeliveryStatus,
}

#[derive(Debug)]
struct Delivery<S> {
    route: RouteId,
    mode: DeliveryMode,
    interval_ns: u64,
    overflow: OverflowPolicy,
    queue: VecDeque<S>,
    last_delivery_ns: Option<u64>,
    status: DeliveryStatus,
    capacity: usize,
}

impl<S: Copy> Delivery<S> {
    fn retire(mut self, subscription: SubscriptionId) -> RetiredDelivery {
        if self.mode == DeliveryMode::EverySample && !self.queue.is_empty() {
            self.status.lost = self.status.lost.saturating_add(self.queue.len() as u64);
            self.status.failed |= self.overflow == OverflowPolicy::FailClosed;
        }
        RetiredDelivery {
            subscription,
            status: self.status,
        }
    }

    fn push(&mut self, sample: S) {
        if self.status.failed {
            self.status.lost = self.status.lost.saturating_add(1);
            return;
        }
        if self.queue.len() == self.capacity {
            if self.mode == DeliveryMode::EverySample {
                self.status.lost = self.status.lost.saturating_add(1);
                self.status.failed = self.overflow == OverflowPolicy::FailClosed;
                return;
            }
            self.queue.pop_front();
            self.status.coalesced = self.status.coalesced.saturating_add(1);
        }
        self.queue.push_back(sample);
        self.status.accepted = self.status.accepted.saturating_add(1);
        self.status.pending = self.queue.len();
        self.status.peak_pending = self.status.peak_pending.max(self.queue.len());
    }

    fn take(&mut self, now_ns: u64) -> Option<S> {
        if self
            .last_delivery_ns
            .is_some_and(|last| now_ns.saturating_sub(last) < self.interval_ns)
        {
            return None;
        }
        let sample = self.queue.pop_front()?;
        self.last_delivery_ns = Some(now_ns);
        self.status.pending = self.queue.len();
        self.status.delivered = self.status.delivered.saturating_add(1);
        Some(sample)
    }
}

/// Actual acquisition facts measured at the host delivery boundary.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RouteStatus {
    pub acquisition: Acquisition,
    pub observed_samples: u64,
    pub observed_hz: Option<f64>,
}

#[derive(Debug)]
struct Series<K, S> {
    key: K,
    acquisition: Acquisition,
    history: LiveHistory<S>,
    subscriptions: Vec<SubscriptionId>,
    first_ns: Option<u64>,
    last_ns: Option<u64>,
    observed: u64,
}

/// A bounded routing service parameterized by a qualified source key and a
/// typed sample with an explicitly chosen per-series timeline. There is no
/// synchronization on the hot path: a single host worker owns this state.
/// The provider boundary must verify source provenance before publishing.
#[derive(Debug)]
pub struct Service<K, O, S> {
    registry: Registry<K, O>,
    routes: HashMap<RouteId, Series<K, S>>,
    deliveries: HashMap<SubscriptionId, Delivery<S>>,
    limits: Limits,
    history_capacity: usize,
    queue_capacity: usize,
    metrics: Metrics,
}

impl<K: Clone + Eq + Hash, O: DeliveryOwner, S: HistorySample> Service<K, O, S> {
    /// Account for inline storage and bounded dynamic metadata. The control
    /// estimate allows sixteen copies per entry for hash slack, indexing,
    /// candidate plans and replacement. This is not a process RSS reading.
    pub fn budget(limits: Limits, indirect_per_entry: usize) -> Option<MemoryBudget> {
        let entry = size_of::<(
            Series<K, S>,
            Delivery<S>,
            Request<K, O>,
            PlannedAcquisition<K>,
        )>()
        .checked_add(indirect_per_entry)?;
        let control = limits
            .max_acquisitions
            .checked_add(limits.max_subscriptions)?
            .checked_mul(entry)?
            .checked_mul(16)?;
        let total = limits
            .history_bytes
            .checked_add(limits.delivery_bytes)?
            .checked_add(control)?;
        (total <= isize::MAX as usize).then_some(MemoryBudget {
            history: limits.history_bytes,
            delivery: limits.delivery_bytes,
            control,
            total,
        })
    }

    /// Reject impossible quotas before allocating any data queues.
    pub fn new(limits: Limits) -> Option<Self> {
        Self::budget(limits, 0)?;
        let history_capacity = fair_capacity::<S>(
            limits.history_bytes,
            limits.max_acquisitions,
            limits.history_per_series,
        )?;
        let queue_capacity = limits
            .delivery_bytes
            .checked_div(limits.max_subscriptions)?
            .checked_div(size_of::<S>().max(1))?
            .min(limits.every_sample_capacity);
        if queue_capacity == 0 {
            return None;
        }
        Some(Self {
            registry: Registry::new(limits.max_subscriptions, limits.max_acquisitions),
            routes: HashMap::new(),
            deliveries: HashMap::new(),
            limits,
            history_capacity,
            queue_capacity,
            metrics: Metrics::default(),
        })
    }

    /// Reassign a passive shard's share when another bus appears.
    pub(super) fn set_single_route_capacity(&mut self, capacity: usize) -> u64 {
        debug_assert_eq!(self.limits.max_acquisitions, 1);
        self.limits.history_bytes = (capacity + 1) * size_of::<S>().max(1);
        self.limits.history_per_series = capacity;
        self.history_capacity = capacity;
        let evicted = self
            .routes
            .values_mut()
            .map(|series| series.history.resize(capacity))
            .sum();
        self.metrics.history_evictions = self.metrics.history_evictions.saturating_add(evicted);
        evicted
    }

    /// Atomically replace the requested owner set. Existing data/deliveries
    /// survive if the actual acquisition and delivery configuration survive.
    /// Provider failure leaves all previously applied state untouched.
    pub fn replace(
        &mut self,
        requests: Vec<ConsumerRequest<K, O>>,
        capabilities: impl Fn(&K) -> Option<Capabilities>,
        apply: impl FnOnce(&[PlannedAcquisition<K>]) -> bool,
    ) -> Result<Vec<RetiredDelivery>, PlanError> {
        if requests.len() > self.limits.max_subscriptions {
            return Err(PlanError::Capacity);
        }
        // Preflight enough identities even if every acquisition changes.
        let mut next_route =
            super::subscriptions::reserve_ids(requests.len().min(self.limits.max_acquisitions))?;
        let mut policies = Vec::with_capacity(requests.len());
        let mut plain = Vec::with_capacity(requests.len());
        for entry in requests {
            if (entry.request.owner.requires_recording()
                && entry.overflow != OverflowPolicy::FailClosed)
                || (entry.overflow == OverflowPolicy::FailClosed
                    && entry.request.delivery != DeliveryMode::EverySample)
            {
                return Err(PlanError::InvalidDelivery);
            }
            policies.push(entry.overflow);
            plain.push(entry.request);
        }
        self.registry.replace(plain, capabilities, apply)?;
        let mut old_routes = std::mem::take(&mut self.routes);
        let by_object: HashMap<_, _> = old_routes
            .iter()
            .map(|(id, series)| ((series.key.clone(), series.acquisition), *id))
            .collect();
        // Release obsolete rings before reserving replacements. Retained
        // plus newly allocated rings never exceed max_acquisitions.
        let retained: std::collections::HashSet<_> = self
            .registry
            .active()
            .iter()
            .filter_map(|plan| {
                by_object
                    .get(&(plan.key.clone(), plan.acquisition))
                    .copied()
            })
            .collect();
        old_routes.retain(|id, _| retained.contains(id));
        if let Some(capacity) = fair_capacity::<S>(
            self.limits.history_bytes,
            self.registry.active().len(),
            self.limits.history_per_series,
        ) {
            self.history_capacity = capacity;
            for series in old_routes.values_mut() {
                let removed = series.history.resize(capacity);
                self.metrics.history_evictions =
                    self.metrics.history_evictions.saturating_add(removed);
            }
        }
        let mut sub_routes = HashMap::new();
        for plan in self.registry.active() {
            let id = by_object
                .get(&(plan.key.clone(), plan.acquisition))
                .copied()
                .unwrap_or_else(|| {
                    let id = RouteId(next_route);
                    next_route += 1;
                    id
                });
            let mut series = old_routes.remove(&id).unwrap_or_else(|| Series {
                key: plan.key.clone(),
                acquisition: plan.acquisition,
                history: LiveHistory::new(self.history_capacity),
                subscriptions: Vec::new(),
                first_ns: None,
                last_ns: None,
                observed: 0,
            });
            series.subscriptions.clone_from(&plan.subscriptions);
            for sub in &series.subscriptions {
                sub_routes.insert(*sub, id);
            }
            self.routes.insert(id, series);
        }
        let mut old_deliveries = std::mem::take(&mut self.deliveries);
        let mut retired = Vec::new();
        let mut pending = Vec::new();
        for (subscription, overflow) in self.registry.subscriptions().iter().zip(policies) {
            let route = sub_routes[&subscription.id];
            let mode = subscription.request.delivery;
            let interval_ns = subscription
                .request
                .delivery_hz
                .map_or(0, |hz| 1_000_000_000_u64.div_ceil(u64::from(hz.get())));
            let capacity = if mode == DeliveryMode::EverySample {
                self.queue_capacity
            } else {
                1
            };
            let previous = old_deliveries.remove(&subscription.id);
            let delivery = match previous {
                Some(mut delivery)
                    if (delivery.route == route || mode == DeliveryMode::EverySample)
                        && delivery.mode == mode
                        && delivery.interval_ns == interval_ns
                        && delivery.overflow == overflow =>
                {
                    // A shared rate change fences the producer but the same
                    // owner/key still owes every queued item to its writer.
                    delivery.route = route;
                    delivery
                }
                previous => {
                    if let Some(delivery) = previous {
                        retired.push(delivery.retire(subscription.id));
                    }
                    pending.push((
                        subscription.id,
                        route,
                        mode,
                        interval_ns,
                        overflow,
                        capacity,
                    ));
                    continue;
                }
            };
            self.deliveries.insert(subscription.id, delivery);
        }
        // Drain (and drop) all obsolete queues before reserving new ones.
        retired.extend(
            old_deliveries
                .into_iter()
                .map(|(subscription, delivery)| delivery.retire(subscription)),
        );
        for (id, route, mode, interval_ns, overflow, capacity) in pending {
            self.deliveries.insert(
                id,
                Delivery {
                    route,
                    mode,
                    interval_ns,
                    overflow,
                    queue: VecDeque::with_capacity(capacity),
                    last_delivery_ns: None,
                    status: DeliveryStatus::default(),
                    capacity,
                },
            );
        }
        Ok(retired)
    }

    /// Obtain the actual applied acquisition registry, never desired rates.
    pub fn registry(&self) -> &Registry<K, O> {
        &self.registry
    }

    /// Resolve a consumer's applied acquisition token for provider routing.
    pub fn route(&self, subscription: SubscriptionId) -> Option<RouteId> {
        Some(self.deliveries.get(&subscription)?.route)
    }

    /// Publish only to a currently admitted token and its exact qualified key.
    /// A history ordering rejection does not suppress EverySample delivery.
    pub fn publish(&mut self, route: RouteId, key: &K, sample: S, received_ns: u64) -> bool {
        self.admit(route, key, sample, received_ns).is_some()
    }

    pub(super) fn admit(
        &mut self,
        route: RouteId,
        key: &K,
        sample: S,
        received_ns: u64,
    ) -> Option<PushOutcome> {
        let Some(series) = self
            .routes
            .get_mut(&route)
            .filter(|series| &series.key == key)
        else {
            self.metrics.stale_route_rejections =
                self.metrics.stale_route_rejections.saturating_add(1);
            return None;
        };
        self.metrics.received = self.metrics.received.saturating_add(1);
        series.first_ns.get_or_insert(received_ns);
        series.last_ns = Some(
            series
                .last_ns
                .map_or(received_ns, |last| last.max(received_ns)),
        );
        series.observed = series.observed.saturating_add(1);
        let outcome = series.history.push(sample);
        match outcome {
            PushOutcome::Evicted => {
                self.metrics.history_evictions = self.metrics.history_evictions.saturating_add(1)
            }
            PushOutcome::OutOfOrder => {
                self.metrics.history_rejected = self.metrics.history_rejected.saturating_add(1)
            }
            PushOutcome::Stored => {}
        }
        for id in &series.subscriptions {
            let delivery = self
                .deliveries
                .get_mut(id)
                .expect("applied plan has a delivery");
            if outcome != PushOutcome::OutOfOrder || delivery.mode == DeliveryMode::EverySample {
                delivery.push(sample);
            }
        }
        Some(outcome)
    }

    /// Observed host arrival rate is not the configured ECU/DAQ rate.
    pub fn route_status(&self, route: RouteId) -> Option<RouteStatus> {
        let series = self.routes.get(&route)?;
        let observed_hz = series
            .last_ns
            .zip(series.first_ns)
            .and_then(|(last, first)| {
                let elapsed = last.saturating_sub(first);
                (elapsed > 0)
                    .then(|| (series.observed.saturating_sub(1) as f64) * 1e9 / elapsed as f64)
            });
        Some(RouteStatus {
            acquisition: series.acquisition,
            observed_samples: series.observed,
            observed_hz,
        })
    }

    /// Read the current value and quality without touching the ring.
    pub fn latest(&self, route: RouteId) -> Option<&S> {
        self.history(route)?.latest()
    }

    /// Read the shared timeline only for an active History subscription.
    pub fn timeline(&self, id: SubscriptionId) -> Option<&LiveHistory<S>> {
        let delivery = self.deliveries.get(&id)?;
        if delivery.mode != DeliveryMode::History {
            return None;
        }
        self.history(delivery.route)
    }

    /// Latest slot and history are independent of individual view cadence.
    pub fn history(&self, route: RouteId) -> Option<&LiveHistory<S>> {
        Some(&self.routes.get(&route)?.history)
    }

    /// Drain one delivery using the host monotonic time, not provider ticks.
    pub fn take(&mut self, subscription: SubscriptionId, now_ns: u64) -> Option<S> {
        self.deliveries.get_mut(&subscription)?.take(now_ns)
    }

    /// Nonblocking health, including sticky failure on recorder input loss.
    pub fn delivery_status(&self, subscription: SubscriptionId) -> Option<DeliveryStatus> {
        Some(self.deliveries.get(&subscription)?.status)
    }

    pub fn metrics(&self) -> Metrics {
        self.metrics
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measurement::subscriptions::RequestedRate;
    use std::{cell::Cell, num::NonZeroU32};

    #[derive(Clone, Copy, Debug, PartialEq)]
    struct Reading {
        tick: u32,
        valid: bool,
    }

    impl HistorySample for Reading {
        fn time(&self) -> f64 {
            f64::from(self.tick)
        }
        fn is_valid(&self) -> bool {
            self.valid
        }
    }

    impl DeliveryOwner for u32 {
        fn requires_recording(&self) -> bool {
            false
        }
    }

    type TestService = Service<(u64, u64), u32, Reading>;

    fn hz(rate: u32) -> NonZeroU32 {
        NonZeroU32::new(rate).unwrap()
    }
    fn service() -> TestService {
        TestService::new(Limits {
            max_acquisitions: 4,
            max_subscriptions: 8,
            history_bytes: 4 * size_of::<Reading>() * 4,
            history_per_series: 3,
            delivery_bytes: 8 * size_of::<Reading>() * 2,
            every_sample_capacity: 2,
        })
        .unwrap()
    }
    fn request(
        owner: u32,
        key: (u64, u64),
        rate: u32,
        mode: DeliveryMode,
        cap: Option<u32>,
        overflow: OverflowPolicy,
    ) -> ConsumerRequest<(u64, u64), u32> {
        ConsumerRequest {
            request: Request {
                owner,
                key,
                rate: RequestedRate::AtLeast(hz(rate)),
                delivery: mode,
                delivery_hz: cap.map(hz),
            },
            overflow,
        }
    }
    fn caps(_: &(u64, u64)) -> Option<Capabilities> {
        Some(Capabilities {
            passive: false,
            daq: vec![hz(1000)],
            polling: vec![],
            max_acquisitions: 1,
        })
    }
    fn reading(tick: u32) -> Reading {
        Reading { tick, valid: true }
    }

    #[test]
    fn fair_rebalance_retains_latest_and_context_tokens_never_alias() {
        let mut limits = service().limits;
        limits.history_per_series = 100;
        let budget = TestService::budget(limits, 32).unwrap();
        assert_eq!(
            budget.total,
            budget.control + budget.history + budget.delivery
        );
        assert!(TestService::budget(limits, usize::MAX).is_none());
        let mut a = TestService::new(limits).unwrap();
        let mut b = TestService::new(limits).unwrap();
        let key = (1, 1);
        let first = request(
            1,
            key,
            100,
            DeliveryMode::History,
            None,
            OverflowPolicy::ReportGap,
        );
        let id = a.subscribe(first.clone(), caps, |_| true).unwrap().id;
        let foreign = b.subscribe(first, caps, |_| true).unwrap().id;
        let route = a.route(id).unwrap();
        assert!(a.route(foreign).is_none());
        assert!(!b.publish(route, &key, reading(1), 1));
        for tick in 1..=15 {
            assert!(a.publish(route, &key, reading(tick), tick.into()));
        }
        assert_eq!(a.timeline(id).unwrap().samples().len(), 15);
        let second = request(
            2,
            (2, 1),
            100,
            DeliveryMode::Latest,
            None,
            OverflowPolicy::ReportGap,
        );
        let other = a.subscribe(second, caps, |_| true).unwrap().id;
        assert!(a.timeline(other).is_none());
        assert_eq!(a.timeline(id).unwrap().samples().len(), 7);
        assert_eq!(a.latest(route), Some(&reading(15)));
        assert_eq!(a.metrics().history_evictions, 8);
    }

    #[test]
    fn independent_delivery_rates_and_dashboard_churn_preserve_acquisition_and_recording_input() {
        let mut service = service();
        let key = (1, 1);
        let plot = request(
            1,
            key,
            1000,
            DeliveryMode::History,
            Some(100),
            OverflowPolicy::ReportGap,
        );
        let numeric = request(
            2,
            key,
            20,
            DeliveryMode::Latest,
            Some(20),
            OverflowPolicy::ReportGap,
        );
        let slow = request(
            3,
            key,
            5,
            DeliveryMode::Latest,
            Some(5),
            OverflowPolicy::ReportGap,
        );
        let recorder = request(
            4,
            key,
            1000,
            DeliveryMode::EverySample,
            None,
            OverflowPolicy::FailClosed,
        );
        let applies = Cell::new(0);
        service
            .replace(
                vec![plot, numeric.clone(), slow.clone(), recorder.clone()],
                caps,
                |plan| {
                    applies.set(applies.get() + 1);
                    assert_eq!(plan.len(), 1);
                    assert_eq!(plan[0].acquisition, Acquisition::Daq(hz(1000)));
                    true
                },
            )
            .unwrap();
        let ids: Vec<_> = service
            .registry()
            .subscriptions()
            .iter()
            .map(|sub| sub.id)
            .collect();
        let route = service.route(ids[0]).unwrap();
        let mut delivered = [0; 4];
        for tick in 0..1000 {
            let now = u64::from(tick) * 1_000_000;
            assert!(service.publish(route, &key, reading(tick), now));
            // Deliberately never drain the plot in this half of the run.
            for i in 1..4 {
                delivered[i] += usize::from(service.take(ids[i], now).is_some());
            }
            if tick == 499 {
                let retired = service
                    .replace(
                        vec![numeric.clone(), slow.clone(), recorder.clone()],
                        caps,
                        |_| panic!("removing plot must not replan"),
                    )
                    .unwrap();
                assert_eq!(retired.len(), 1);
                assert_eq!(retired[0].subscription, ids[0]);
                assert!(retired[0].status.coalesced > 0);
                assert_eq!(service.route(ids[3]), Some(route));
            }
        }
        assert_eq!(applies.get(), 1);
        assert_eq!(delivered, [0, 20, 5, 1000]);
        assert_eq!(service.delivery_status(ids[3]).unwrap().lost, 0);
        assert_eq!(
            service.history(route).unwrap().latest(),
            Some(&reading(999))
        );
        assert_eq!(
            service.history(route).unwrap().time_range(),
            Some((997., 999.))
        );
        assert_eq!(service.metrics().history_evictions, 997);
        assert_eq!(
            service.route_status(route).unwrap().observed_hz,
            Some(1000.)
        );
    }

    #[test]
    fn late_sample_reaches_recorder_without_rewinding_widgets() {
        let mut service = service();
        let key = (1, 1);
        let plot = request(
            1,
            key,
            1000,
            DeliveryMode::History,
            Some(100),
            OverflowPolicy::ReportGap,
        );
        let numeric = request(
            2,
            key,
            20,
            DeliveryMode::Latest,
            Some(20),
            OverflowPolicy::ReportGap,
        );
        let recorder = request(
            3,
            key,
            1000,
            DeliveryMode::EverySample,
            None,
            OverflowPolicy::FailClosed,
        );
        service
            .replace(vec![plot, numeric, recorder], caps, |_| true)
            .unwrap();
        let ids: Vec<_> = service
            .registry()
            .subscriptions()
            .iter()
            .map(|sub| sub.id)
            .collect();
        let route = service.route(ids[0]).unwrap();
        assert!(service.publish(route, &key, reading(10), 100));
        assert!(service.publish(route, &key, reading(9), 101));
        assert_eq!(service.metrics().history_rejected, 1);
        for &widget in &ids[..2] {
            assert_eq!(service.take(widget, 101), Some(reading(10)));
            assert_eq!(service.take(widget, 1_000_000_000), None);
        }
        assert_eq!(service.take(ids[2], 101), Some(reading(10)));
        assert_eq!(service.take(ids[2], 102), Some(reading(9)));
        assert_eq!(service.delivery_status(ids[2]).unwrap().lost, 0);
    }

    #[test]
    fn recorder_input_overflow_is_sticky_and_never_starves_other_consumers() {
        let mut service = service();
        let key = (1, 1);
        let recording = request(
            1,
            key,
            1000,
            DeliveryMode::EverySample,
            None,
            OverflowPolicy::FailClosed,
        );
        let healthy = request(
            2,
            key,
            20,
            DeliveryMode::EverySample,
            None,
            OverflowPolicy::ReportGap,
        );
        let slow = request(
            3,
            key,
            20,
            DeliveryMode::EverySample,
            None,
            OverflowPolicy::ReportGap,
        );
        service
            .replace(vec![recording, healthy, slow], caps, |_| true)
            .unwrap();
        let ids: Vec<_> = service
            .registry()
            .subscriptions()
            .iter()
            .map(|sub| sub.id)
            .collect();
        let route = service.route(ids[0]).unwrap();
        for tick in 0..8 {
            assert!(service.publish(route, &key, reading(tick), u64::from(tick)));
            assert_eq!(service.take(ids[1], u64::from(tick)), Some(reading(tick)));
        }
        let status = service.delivery_status(ids[0]).unwrap();
        assert!(status.failed);
        assert_eq!((status.accepted, status.pending, status.lost), (2, 2, 6));
        assert_eq!(service.take(ids[0], 8), Some(reading(0)));
        assert!(service.publish(route, &key, reading(8), 8));
        assert_eq!(service.delivery_status(ids[0]).unwrap().lost, 7);
        let slow = service.delivery_status(ids[2]).unwrap();
        assert!(!slow.failed);
        assert_eq!(slow.lost, 7);
        assert_eq!(service.delivery_status(ids[1]).unwrap().lost, 0);
        let retired = service.replace(vec![], caps, |_| true).unwrap();
        assert!(retired.iter().any(|entry| entry.subscription == ids[0]
            && entry.status.failed
            && entry.status.pending == 1));
        assert!(!service.publish(route, &key, reading(9), 9));
        assert_eq!(service.metrics().stale_route_rejections, 1);
    }

    #[test]
    fn failed_plan_is_transactional_and_generations_are_isolated() {
        let mut service = service();
        let first = request(
            1,
            (1, 1),
            20,
            DeliveryMode::Latest,
            None,
            OverflowPolicy::ReportGap,
        );
        let other = request(
            2,
            (2, 1),
            20,
            DeliveryMode::Latest,
            None,
            OverflowPolicy::ReportGap,
        );
        service
            .replace(vec![first.clone(), other.clone()], caps, |_| true)
            .unwrap();
        let ids: Vec<_> = service
            .registry()
            .subscriptions()
            .iter()
            .map(|sub| sub.id)
            .collect();
        let route = service.route(ids[0]).unwrap();
        let other_route = service.route(ids[1]).unwrap();
        assert!(service.publish(route, &(1, 1), reading(1), 1));
        assert!(!service.publish(route, &(2, 1), reading(99), 2));
        assert!(service.history(other_route).unwrap().latest().is_none());
        let next = request(
            1,
            (1, 2),
            20,
            DeliveryMode::Latest,
            None,
            OverflowPolicy::ReportGap,
        );
        assert_eq!(
            service.replace(vec![next.clone(), other.clone()], caps, |_| false),
            Err(PlanError::ApplyFailed)
        );
        assert_eq!(service.route(ids[0]), Some(route));
        assert_eq!(service.history(route).unwrap().latest(), Some(&reading(1)));
        service.replace(vec![next, other], caps, |_| true).unwrap();
        assert!(!service.publish(route, &(1, 1), reading(2), 2));
        assert!(service.history(route).is_none());
        assert_eq!(service.route(ids[1]), Some(other_route));
        let new_id = service.registry().subscriptions()[0].id;
        let new_route = service.route(new_id).unwrap();
        assert_ne!(new_route, route);
        assert!(service.history(new_route).unwrap().latest().is_none());
        assert!(service.publish(
            new_route,
            &(1, 2),
            Reading {
                tick: 3,
                valid: false
            },
            3
        ));
        assert_eq!(service.history(new_route).unwrap().invalid(), 1);
    }

    #[test]
    fn rejects_impossible_rate_and_only_uses_explicit_polling_fallback() {
        let mut service = service();
        let request = request(
            1,
            (1, 1),
            20,
            DeliveryMode::Latest,
            None,
            OverflowPolicy::ReportGap,
        );
        let lacks_daq = |_: &(u64, u64)| {
            Some(Capabilities {
                passive: false,
                daq: vec![],
                polling: vec![],
                max_acquisitions: 1,
            })
        };
        assert_eq!(
            service.replace(vec![request.clone()], lacks_daq, |_| panic!("infeasible")),
            Err(PlanError::Unsupported)
        );
        service
            .replace(
                vec![request],
                |_| {
                    Some(Capabilities {
                        passive: false,
                        daq: vec![],
                        polling: vec![hz(25)],
                        max_acquisitions: 1,
                    })
                },
                |plan| {
                    assert_eq!(plan[0].acquisition, Acquisition::Polling(hz(25)));
                    true
                },
            )
            .unwrap();
    }
    #[test]
    fn closing_with_undrained_recorder_input_cannot_report_success() {
        let mut service = service();
        let key = (1, 1);
        let recording = request(
            1,
            key,
            1000,
            DeliveryMode::EverySample,
            None,
            OverflowPolicy::FailClosed,
        );
        service.replace(vec![recording], caps, |_| true).unwrap();
        let id = service.registry().subscriptions()[0].id;
        let route = service.route(id).unwrap();
        assert!(service.publish(route, &key, reading(1), 1));
        let retired = service
            .replace(Vec::new(), caps, |plan| plan.is_empty())
            .unwrap();
        assert_eq!(retired[0].status.lost, 1);
        assert!(retired[0].status.failed);
        assert!(!service.publish(route, &key, reading(2), 2));
    }
    #[test]
    fn full_generation_churn_retires_old_queues_and_preserves_quotas() {
        let mut service = service();
        for generation in 0..32 {
            let owners = (0..8)
                .map(|owner| {
                    request(
                        owner,
                        (u64::from(owner / 2), generation),
                        1000,
                        DeliveryMode::EverySample,
                        None,
                        OverflowPolicy::FailClosed,
                    )
                })
                .collect();
            let retired = service.replace(owners, caps, |_| true).unwrap();
            assert_eq!(retired.len(), if generation == 0 { 0 } else { 8 });
            assert!(retired
                .iter()
                .all(|r| r.status.failed && r.status.lost == 1));
            assert_eq!(service.routes.len(), 4);
            assert_eq!(service.deliveries.len(), 8);
            for object in 0..4 {
                let sub = service.registry().subscriptions()[object * 2].id;
                let route = service.route(sub).unwrap();
                assert!(service.publish(route, &(object as u64, generation), reading(1), 1));
            }
        }
    }
}
