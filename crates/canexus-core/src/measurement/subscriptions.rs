//! Owner-scoped acquisition planning, independent of GUI and transport.
//!
//! The planner is deliberately pure: it never opens a device, sends a
//! command, or grants authority. A trusted provider applies a validated
//! candidate atomically, or reports failure while retaining its old plan.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    num::NonZeroU32,
};

/// Stable, process-local identity of one consumer subscription.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SubscriptionId(u64);

/// Reserve disjoint identities across independently owned service instances.
pub(super) fn reserve_ids(count: usize) -> Result<u64, PlanError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let count = u64::try_from(count).map_err(|_| PlanError::IdentityExhausted)?;
    NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| {
        id.checked_add(count)
    })
    .map_err(|_| PlanError::IdentityExhausted)
}

/// Acquisition requirement, independent of UI delivery frequency.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestedRate {
    /// Observe already available data, without starting active acquisition.
    Passive,
    /// At least this many source observations per second.
    AtLeast(NonZeroU32),
    /// An exact configured acquisition frequency.
    Exact(NonZeroU32),
}

/// Consumer delivery semantics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryMode {
    /// Latest observation; intermediate values may be coalesced.
    Latest,
    /// Every sample, with loss accounted by the consumer.
    EverySample,
    /// Retained live history.
    History,
}

/// Actual acquisition method selected from provider capabilities.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Acquisition {
    /// Passive traffic or replay.
    Passive,
    /// Provider-configured DAQ at this frequency.
    Daq(NonZeroU32),
    /// Explicitly permitted polling at this frequency.
    Polling(NonZeroU32),
}

impl Acquisition {
    /// Configured source frequency, not an observed rate or delivery cap.
    #[must_use]
    pub fn configured_hz(self) -> Option<NonZeroU32> {
        match self {
            Self::Passive => None,
            Self::Daq(hz) | Self::Polling(hz) => Some(hz),
        }
    }
}

/// Capability snapshot for one object. Frequency lists contain supported,
/// authorized configurations, not estimated or promised observed rates.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Capabilities {
    /// A passive provider can observe without configuring acquisition.
    pub passive: bool,
    /// Feasible DAQ rates for this object in its current provider context.
    pub daq: Vec<NonZeroU32>,
    /// Feasible polling rates, empty unless fallback is permitted.
    pub polling: Vec<NonZeroU32>,
    /// Maximum simultaneous incompatible acquisitions of this object.
    pub max_acquisitions: usize,
}

impl Capabilities {
    /// Capability of an existing passive CAN/DBC or replay feed.
    #[must_use]
    pub fn passive() -> Self {
        Self {
            passive: true,
            daq: Vec::new(),
            polling: Vec::new(),
            max_acquisitions: 1,
        }
    }

    fn supports(&self, acquisition: Acquisition) -> bool {
        match acquisition {
            Acquisition::Passive => self.passive,
            Acquisition::Daq(hz) => self.daq.contains(&hz),
            Acquisition::Polling(hz) => self.polling.contains(&hz),
        }
    }

    fn choose(&self, requirement: RequestedRate) -> Option<Acquisition> {
        let eligible = |hz: &&NonZeroU32| match requirement {
            RequestedRate::Passive => false,
            RequestedRate::AtLeast(min) => **hz >= min,
            RequestedRate::Exact(exact) => **hz == exact,
        };
        match requirement {
            RequestedRate::Passive => self.passive.then_some(Acquisition::Passive),
            _ => self
                .daq
                .iter()
                .filter(eligible)
                .min()
                .copied()
                .map(Acquisition::Daq)
                .or_else(|| {
                    self.polling
                        .iter()
                        .filter(eligible)
                        .min()
                        .copied()
                        .map(Acquisition::Polling)
                }),
        }
    }
}

/// One independent consumer's logical object and delivery request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request<K, O> {
    /// Stable owner identity, not a physical acquisition owner.
    pub owner: O,
    /// Provider-qualified object identity.
    pub key: K,
    /// Requested acquisition rate.
    pub rate: RequestedRate,
    /// Delivery semantics.
    pub delivery: DeliveryMode,
    /// Optional maximum delivery frequency, never applied to EverySample.
    pub delivery_hz: Option<NonZeroU32>,
}

/// One admitted consumer subscription.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Subscription<K, O> {
    /// Stable ID retained while the same owner/object pair remains present.
    pub id: SubscriptionId,
    /// Current request.
    pub request: Request<K, O>,
}

/// One shared physical acquisition and the subscriptions it serves.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlannedAcquisition<K> {
    /// Object resolved by its provider.
    pub key: K,
    /// Acquisition configuration.
    pub acquisition: Acquisition,
    /// All owners served by this acquisition.
    pub subscriptions: Vec<SubscriptionId>,
}

/// Explicit failure; existing applied plan stays unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanError {
    /// Subscription or acquisition capacity exceeded.
    Capacity,
    /// Same owner/object appeared more than once.
    Duplicate,
    /// Provider has no capability snapshot for the object.
    Unavailable,
    /// No feasible requested rate or acquisition combination.
    Unsupported,
    /// EverySample cannot silently be delivery-rate capped.
    InvalidDelivery,
    /// No unused subscription ID remains.
    IdentityExhausted,
    /// Provider refused the candidate or failed to apply it.
    ApplyFailed,
}

/// Bounded transactional registry. Views own subscriptions, not sessions.
///
/// A provider must atomically apply the entire candidate (or leave its old
/// active configuration unchanged). The registry never reports the desired
/// candidate as active before the provider acknowledges it.
#[derive(Debug)]
pub struct Registry<K, O> {
    subscriptions: Vec<Subscription<K, O>>,
    active: Vec<PlannedAcquisition<K>>,
    max_subscriptions: usize,
    max_acquisitions: usize,
}

impl<K: Clone + Eq + Hash, O: Clone + Eq + Hash> Registry<K, O> {
    /// Creates an empty registry with explicit bounds.
    #[must_use]
    pub fn new(max_subscriptions: usize, max_acquisitions: usize) -> Self {
        Self {
            subscriptions: Vec::new(),
            active: Vec::new(),
            max_subscriptions,
            max_acquisitions,
        }
    }

    /// The currently admitted subscriptions.
    #[must_use]
    pub fn subscriptions(&self) -> &[Subscription<K, O>] {
        &self.subscriptions
    }

    /// The last provider-acknowledged acquisition plan.
    #[must_use]
    pub fn active(&self) -> &[PlannedAcquisition<K>] {
        &self.active
    }

    /// Replaces the complete requested owner set as one transaction.
    ///
    /// The capability and apply functions are called by the trusted host,
    /// never directly by a consumer with unvalidated permissions.
    pub fn replace(
        &mut self,
        requests: Vec<Request<K, O>>,
        capabilities: impl Fn(&K) -> Option<Capabilities>,
        apply: impl FnOnce(&[PlannedAcquisition<K>]) -> bool,
    ) -> Result<(), PlanError> {
        if requests.len() > self.max_subscriptions {
            return Err(PlanError::Capacity);
        }
        let old_ids: HashMap<_, _> = self
            .subscriptions
            .iter()
            .map(|s| ((&s.request.owner, &s.request.key), s.id))
            .collect();
        let mut seen = HashSet::with_capacity(requests.len());
        let mut subscriptions = Vec::with_capacity(requests.len());
        for request in requests {
            if request.delivery == DeliveryMode::EverySample && request.delivery_hz.is_some() {
                return Err(PlanError::InvalidDelivery);
            }
            if !seen.insert((request.owner.clone(), request.key.clone())) {
                return Err(PlanError::Duplicate);
            }
            let id = if let Some(&old) = old_ids.get(&(&request.owner, &request.key)) {
                old
            } else {
                SubscriptionId(reserve_ids(1)?)
            };
            subscriptions.push(Subscription { id, request });
        }

        let mut active: Vec<PlannedAcquisition<K>> = Vec::new();
        let mut available = HashMap::new();
        // Index only the object-local plans. Global scans multiplied the
        // number of subscriptions by the number of unrelated objects.
        let mut active_by_key: HashMap<&K, Vec<usize>> = HashMap::new();
        let mut old_by_key: HashMap<&K, Vec<&PlannedAcquisition<K>>> = HashMap::new();
        for old in &self.active {
            old_by_key.entry(&old.key).or_default().push(old);
        }
        // Exact and highest minimum-rate requirements go first, so compatible
        // lower-rate consumers reuse an existing feasible acquisition.
        let mut ordered: Vec<_> = subscriptions.iter().collect();
        ordered.sort_by_key(|s| match s.request.rate {
            RequestedRate::Exact(hz) => (0, std::cmp::Reverse(hz.get())),
            RequestedRate::AtLeast(hz) => (1, std::cmp::Reverse(hz.get())),
            RequestedRate::Passive => (2, std::cmp::Reverse(0)),
        });
        for subscription in ordered {
            let request = &subscription.request;
            let caps = match available.entry(&request.key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(capabilities(&request.key).ok_or(PlanError::Unavailable)?)
                }
            };
            let compatible = |acquisition: Acquisition| {
                caps.supports(acquisition)
                    && match request.rate {
                        RequestedRate::Passive => acquisition == Acquisition::Passive,
                        RequestedRate::AtLeast(min) => {
                            acquisition.configured_hz().is_some_and(|hz| hz >= min)
                        }
                        RequestedRate::Exact(exact) => acquisition.configured_hz() == Some(exact),
                    }
            };
            let indices = active_by_key.entry(&request.key).or_default();
            let existing = indices
                .iter()
                .copied()
                .find(|&index| compatible(active[index].acquisition));
            if let Some(index) = existing {
                active[index].subscriptions.push(subscription.id);
                continue;
            }
            if active.len() >= self.max_acquisitions {
                return Err(PlanError::Capacity);
            }
            if indices.len() >= caps.max_acquisitions {
                return Err(PlanError::Unsupported);
            }
            let acquisition = old_by_key
                .get(&request.key)
                .into_iter()
                .flatten()
                .find(|p| compatible(p.acquisition))
                .map(|p| p.acquisition)
                .or_else(|| caps.choose(request.rate))
                .ok_or(PlanError::Unsupported)?;
            indices.push(active.len());
            active.push(PlannedAcquisition {
                key: request.key.clone(),
                acquisition,
                subscriptions: vec![subscription.id],
            });
        }
        let same_configuration = active.len() == self.active.len()
            && active.iter().all(|candidate| {
                old_by_key.get(&candidate.key).is_some_and(|old| {
                    old.iter()
                        .any(|plan| plan.acquisition == candidate.acquisition)
                })
            });
        if !same_configuration && !apply(&active) {
            return Err(PlanError::ApplyFailed);
        }
        self.subscriptions = subscriptions;
        self.active = active;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hz(rate: u32) -> NonZeroU32 {
        NonZeroU32::new(rate).unwrap()
    }

    fn request(owner: u32, rate: RequestedRate, delivery: DeliveryMode) -> Request<u32, u32> {
        Request {
            owner,
            key: 42,
            rate,
            delivery,
            delivery_hz: None,
        }
    }

    fn capabilities(_: &u32) -> Option<Capabilities> {
        Some(Capabilities {
            passive: false,
            daq: vec![hz(100), hz(1000)],
            polling: vec![hz(10)],
            max_acquisitions: 2,
        })
    }

    #[test]
    fn compatible_consumers_share_acquisition_and_release_independently() {
        let mut registry = Registry::new(8, 4);
        let plot = request(1, RequestedRate::AtLeast(hz(1000)), DeliveryMode::History);
        let mut numeric = request(2, RequestedRate::AtLeast(hz(20)), DeliveryMode::Latest);
        numeric.delivery_hz = Some(hz(20));
        let recorder = request(
            3,
            RequestedRate::AtLeast(hz(100)),
            DeliveryMode::EverySample,
        );
        registry
            .replace(
                vec![plot.clone(), numeric.clone(), recorder.clone()],
                capabilities,
                |_| true,
            )
            .unwrap();
        assert_eq!(registry.active().len(), 1);
        assert_eq!(registry.active()[0].acquisition, Acquisition::Daq(hz(1000)));
        assert_eq!(registry.active()[0].subscriptions.len(), 3);
        let recorder_id = registry.subscriptions()[2].id;
        registry
            .replace(vec![numeric, recorder], capabilities, |_| {
                panic!("removing a compatible owner must not reconfigure acquisition")
            })
            .unwrap();
        assert_eq!(registry.active().len(), 1);
        assert_eq!(registry.active()[0].acquisition, Acquisition::Daq(hz(1000)));
        assert_eq!(registry.active()[0].subscriptions.len(), 2);
        assert_eq!(registry.subscriptions()[1].id, recorder_id);
        registry
            .replace(Vec::new(), capabilities, |_| true)
            .unwrap();
        assert!(registry.active().is_empty());
    }

    #[test]
    fn exact_rates_polling_and_failed_apply_are_explicit() {
        let mut registry = Registry::new(8, 4);
        let first = request(1, RequestedRate::Exact(hz(100)), DeliveryMode::History);
        let second = request(2, RequestedRate::Exact(hz(10)), DeliveryMode::Latest);
        registry
            .replace(vec![first.clone()], capabilities, |_| true)
            .unwrap();
        let old = registry.active().to_vec();
        assert_eq!(
            registry.replace(vec![first.clone(), second.clone()], capabilities, |_| false),
            Err(PlanError::ApplyFailed)
        );
        assert_eq!(registry.active(), old);
        registry
            .replace(vec![first, second], capabilities, |_| true)
            .unwrap();
        assert_eq!(registry.active().len(), 2);
        assert_eq!(
            registry.active()[1].acquisition,
            Acquisition::Polling(hz(10))
        );
        let impossible = request(3, RequestedRate::Exact(hz(999)), DeliveryMode::History);
        assert_eq!(
            registry.replace(vec![impossible], capabilities, |_| true),
            Err(PlanError::Unsupported)
        );
        assert_eq!(registry.active().len(), 2);
    }

    #[test]
    fn passive_providers_never_invent_periodic_acquisition() {
        let mut registry = Registry::new(8, 4);
        let first = request(1, RequestedRate::Passive, DeliveryMode::History);
        let second = request(2, RequestedRate::Passive, DeliveryMode::Latest);
        registry
            .replace(
                vec![first, second],
                |_| Some(Capabilities::passive()),
                |_| true,
            )
            .unwrap();
        assert_eq!(registry.active().len(), 1);
        assert_eq!(registry.active()[0].acquisition, Acquisition::Passive);
        assert_eq!(registry.active()[0].subscriptions.len(), 2);
        let periodic = request(1, RequestedRate::AtLeast(hz(1)), DeliveryMode::History);
        assert_eq!(
            registry.replace(vec![periodic], |_| Some(Capabilities::passive()), |_| true),
            Err(PlanError::Unsupported)
        );
    }
}
