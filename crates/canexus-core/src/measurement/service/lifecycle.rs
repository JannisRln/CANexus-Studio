//! Control-plane operations for the single-owner measurement service.

use super::*;
use crate::recording::{Recorder, RecordingPhase, RecordingStatus};
use std::time::{Duration, Instant};

/// Stable process-local owner. A widget keeps its ID across page and dock moves.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ConsumerId {
    /// Widget instance, independent of visibility.
    Widget(u64),
    /// Recording input.
    Recorder(u64),
    /// Script session.
    Script(u64),
    /// Host-defined consumer.
    Other(u64),
}

/// Admission constraints for a service owner's delivery contract.
pub trait DeliveryOwner: Clone + Eq + Hash {
    /// Whether this owner requires fail-closed, uncapped EverySample delivery.
    fn requires_recording(&self) -> bool;
}

impl DeliveryOwner for ConsumerId {
    fn requires_recording(&self) -> bool {
        matches!(self, Self::Recorder(_))
    }
}

/// Successful mutation. Inspect every retirement, including those resulting
/// from a rate change shared by other consumers.
#[derive(Debug)]
#[must_use]
pub struct Change {
    /// Applied subscription.
    pub id: SubscriptionId,
    /// Delivery queues fenced during the transaction.
    pub retired: Vec<RetiredDelivery>,
}

/// Project shutdown result. A missing writer or unsuccessful finalization
/// cannot be mistaken for successful recording.
#[derive(Debug)]
#[must_use]
pub struct CloseReport {
    /// Every queue retired at the project fence.
    pub retired: Vec<RetiredDelivery>,
    /// Final state of each fail-closed input. No status means no writer.
    pub recordings: Vec<(SubscriptionId, Option<RecordingStatus>)>,
}

impl CloseReport {
    /// True only when every expected writer acknowledges complete output.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.recordings.iter().all(|(id, status)| {
            status.is_some_and(|s| {
                s.phase == RecordingPhase::Complete
                    && s.worker_exited
                    && self.retired.iter().any(|d| {
                        d.subscription == *id
                            && !d.status.failed
                            && d.status.lost == 0
                            && d.status.delivered == s.written_events
                    })
            })
        })
    }
}

impl<K: Clone + Eq + Hash, O: DeliveryOwner, S: HistorySample> Service<K, O, S> {
    fn requests_except(
        &self,
        remove: impl Fn(SubscriptionId, &Request<K, O>) -> bool,
    ) -> Vec<ConsumerRequest<K, O>> {
        self.registry
            .subscriptions()
            .iter()
            .filter(|s| !remove(s.id, &s.request))
            .map(|s| ConsumerRequest {
                request: s.request.clone(),
                overflow: self.deliveries[&s.id].overflow,
            })
            .collect()
    }

    /// Add one owner/object pair. Duplicate requests leave the old plan intact.
    pub fn subscribe(
        &mut self,
        request: ConsumerRequest<K, O>,
        capabilities: impl Fn(&K) -> Option<Capabilities>,
        apply: impl FnOnce(&[PlannedAcquisition<K>]) -> bool,
    ) -> Result<Change, PlanError> {
        if self.registry.subscriptions().len() >= self.limits.max_subscriptions {
            return Err(PlanError::Capacity);
        }
        let mut requests = self.requests_except(|_, _| false);
        requests.push(request);
        let retired = self.replace(requests, capabilities, apply)?;
        let id = self
            .registry
            .subscriptions()
            .last()
            .expect("appended subscription")
            .id;
        Ok(Change { id, retired })
    }

    /// Update rate and delivery in place. Changing owner or qualified object
    /// requires an explicit replacement transaction with a fresh identity.
    pub fn update(
        &mut self,
        id: SubscriptionId,
        request: ConsumerRequest<K, O>,
        capabilities: impl Fn(&K) -> Option<Capabilities>,
        apply: impl FnOnce(&[PlannedAcquisition<K>]) -> bool,
    ) -> Result<Change, PlanError> {
        let index = self
            .registry
            .subscriptions()
            .iter()
            .position(|s| {
                s.id == id
                    && s.request.owner == request.request.owner
                    && s.request.key == request.request.key
            })
            .ok_or(PlanError::Unavailable)?;
        let mut requests = self.requests_except(|_, _| false);
        requests[index] = request;
        let retired = self.replace(requests, capabilities, apply)?;
        Ok(Change { id, retired })
    }

    /// Fence one subscription, stopping only acquisitions no longer needed.
    pub fn unsubscribe(
        &mut self,
        id: SubscriptionId,
        capabilities: impl Fn(&K) -> Option<Capabilities>,
        apply: impl FnOnce(&[PlannedAcquisition<K>]) -> bool,
    ) -> Result<Vec<RetiredDelivery>, PlanError> {
        if !self.deliveries.contains_key(&id) {
            return Err(PlanError::Unavailable);
        }
        let requests = self.requests_except(|sub, _| sub == id);
        self.replace(requests, capabilities, apply)
    }

    /// Cancel all interests of one owner in one provider transaction.
    pub fn cancel_owner(
        &mut self,
        owner: &O,
        capabilities: impl Fn(&K) -> Option<Capabilities>,
        apply: impl FnOnce(&[PlannedAcquisition<K>]) -> bool,
    ) -> Result<Vec<RetiredDelivery>, PlanError> {
        let requests = self.requests_except(|_, r| &r.owner == owner);
        self.replace(requests, capabilities, apply)
    }

    /// Stop a project's acquisitions, then finalize dependent recorders off
    /// the acquisition/UI thread within one shared wait budget. The host
    /// matches live and replay keys against its project instance and owns
    /// one recorder per fail-closed subscription. Drain into the recorder
    /// before closing for clean completion. Undrained or unsubmitted events
    /// explicitly fail the recording. A rejected provider stop leaves the
    /// active plan and writers untouched and must be retried by the host.
    pub fn close_project<T: Send + Sync + 'static>(
        &mut self,
        matches: impl Fn(&K) -> bool,
        apply: impl FnOnce(&[PlannedAcquisition<K>]) -> bool,
        writers: &mut HashMap<SubscriptionId, Recorder<T>>,
        timeout: Duration,
    ) -> Result<CloseReport, PlanError> {
        let requests = self.requests_except(|_, r| matches(&r.key));
        let inputs: std::collections::HashSet<_> = self
            .deliveries
            .iter()
            .filter(|(_, d)| d.overflow == OverflowPolicy::FailClosed)
            .map(|(&id, _)| id)
            .collect();
        // Removing whole keys must never renegotiate another project's
        // rates or depend on a fresh capability query to a failing device.
        let mut unchanged = HashMap::new();
        for plan in self.registry.active() {
            let caps = unchanged
                .entry(plan.key.clone())
                .or_insert_with(|| Capabilities {
                    passive: false,
                    daq: Vec::new(),
                    polling: Vec::new(),
                    max_acquisitions: 0,
                });
            caps.max_acquisitions += 1;
            match plan.acquisition {
                Acquisition::Passive => caps.passive = true,
                Acquisition::Daq(hz) => caps.daq.push(hz),
                Acquisition::Polling(hz) => caps.polling.push(hz),
            }
        }
        let retired = self.replace(requests, |key| unchanged.get(key).cloned(), apply)?;
        let mut recordings = Vec::new();
        for d in &retired {
            if inputs.contains(&d.subscription) {
                if let Some(writer) = writers.get_mut(&d.subscription) {
                    let submitted = writer.status().accepted_events;
                    let missing = d.status.delivered.abs_diff(submitted);
                    writer.report_upstream_loss(d.status.lost.saturating_add(missing));
                    writer.request_finish();
                }
                recordings.push((d.subscription, None));
            }
        }
        let start = Instant::now();
        for (id, status) in &mut recordings {
            if let Some(mut writer) = writers.remove(id) {
                *status = Some(writer.finish(timeout.saturating_sub(start.elapsed())));
            }
        }
        Ok(CloseReport {
            retired,
            recordings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ingest::SharedBatch,
        measurement::subscriptions::RequestedRate,
        recording::{RecordingFailure, RecordingWriter},
    };
    use std::{io, num::NonZeroU32};

    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    struct Key {
        project: u32,
        session: u32,
        epoch: u32,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    struct Point(u64);

    impl HistorySample for Point {
        fn time(&self) -> f64 {
            self.0 as f64 / 1e9
        }

        fn is_valid(&self) -> bool {
            true
        }
    }

    type Engine = Service<Key, ConsumerId, Point>;

    #[derive(Default)]
    struct VirtualProvider {
        starts: usize,
        active: HashMap<Key, Acquisition>,
        refuse: bool,
        tick_ns: u64,
    }

    fn hz(rate: u32) -> NonZeroU32 {
        NonZeroU32::new(rate).unwrap()
    }

    impl VirtualProvider {
        fn capabilities(_: &Key) -> Option<Capabilities> {
            Some(Capabilities {
                passive: false,
                daq: vec![hz(10), hz(100)],
                polling: vec![],
                max_acquisitions: 1,
            })
        }

        fn apply(&mut self, plan: &[PlannedAcquisition<Key>]) -> bool {
            if self.refuse {
                return false;
            }
            self.starts += plan
                .iter()
                .filter(|p| self.active.get(&p.key) != Some(&p.acquisition))
                .count();
            self.active = plan.iter().map(|p| (p.key, p.acquisition)).collect();
            true
        }

        fn emit(&mut self, service: &mut Engine, key: Key, route: RouteId) {
            let rate = self.active[&key].configured_hz().unwrap();
            self.tick_ns += 1_000_000_000 / u64::from(rate.get());
            assert!(service.publish(route, &key, Point(self.tick_ns), self.tick_ns));
        }
    }

    fn engine() -> Engine {
        Service::new(Limits {
            max_acquisitions: 4,
            max_subscriptions: 8,
            history_bytes: 4096,
            history_per_series: 3,
            delivery_bytes: 4096,
            every_sample_capacity: 4,
        })
        .unwrap()
    }

    fn request(key: Key, owner: ConsumerId) -> ConsumerRequest<Key, ConsumerId> {
        let recorder = matches!(owner, ConsumerId::Recorder(_));
        ConsumerRequest {
            request: Request {
                owner,
                key,
                rate: RequestedRate::AtLeast(hz(10)),
                delivery: if recorder {
                    DeliveryMode::EverySample
                } else {
                    DeliveryMode::Latest
                },
                delivery_hz: None,
            },
            overflow: if recorder {
                OverflowPolicy::FailClosed
            } else {
                OverflowPolicy::ReportGap
            },
        }
    }

    const FIRST: Key = Key {
        project: 1,
        session: 2,
        epoch: 3,
    };

    #[test]
    fn recorder_keeps_queue_and_failure_across_shared_rate_changes() {
        let mut service = engine();
        let mut provider = VirtualProvider::default();
        let caps = VirtualProvider::capabilities;
        let recorder = request(FIRST, ConsumerId::Recorder(1));
        let mut unsafe_request = recorder.clone();
        unsafe_request.overflow = OverflowPolicy::ReportGap;
        assert_eq!(
            service
                .subscribe(unsafe_request, caps, |_| panic!())
                .unwrap_err(),
            PlanError::InvalidDelivery
        );
        let id = service
            .subscribe(recorder, caps, |p| provider.apply(p))
            .unwrap()
            .id;
        let old = service.route(id).unwrap();
        for _ in 0..5 {
            provider.emit(&mut service, FIRST, old);
        }
        let mut faster = request(FIRST, ConsumerId::Script(2));
        faster.request.rate = RequestedRate::Exact(hz(100));
        let change = service
            .subscribe(faster, caps, |p| provider.apply(p))
            .unwrap();
        assert!(change.retired.is_empty());
        assert_ne!(service.route(id), Some(old));
        assert!(!service.publish(old, &FIRST, Point(0), 0));
        let status = service.delivery_status(id).unwrap();
        assert!(status.failed);
        assert_eq!((status.pending, status.lost), (4, 1));
        assert_eq!(service.take(id, 0), Some(Point(100_000_000)));
    }

    #[test]
    fn compatible_owners_share_acquisition_across_moves_then_fence_on_stop() {
        let mut service = engine();
        let mut provider = VirtualProvider::default();
        let caps = VirtualProvider::capabilities;
        let owner = ConsumerId::Widget(7);
        let widget = request(FIRST, owner);
        let widget_id = service
            .subscribe(widget.clone(), caps, |p| provider.apply(p))
            .unwrap()
            .id;
        let script = service
            .subscribe(request(FIRST, ConsumerId::Script(7)), caps, |p| {
                provider.apply(p)
            })
            .unwrap()
            .id;
        let route = service.route(widget_id).unwrap();
        assert_eq!(service.route(script), Some(route));
        assert_eq!(
            service
                .update(widget_id, widget.clone(), caps, |_| panic!())
                .unwrap()
                .id,
            widget_id
        );
        for _ in 0..10 {
            provider.emit(&mut service, FIRST, route);
        }
        assert_eq!(provider.starts, 1);
        assert_eq!(service.route_status(route).unwrap().observed_hz, Some(10.));
        assert_eq!(service.delivery_status(script).unwrap().coalesced, 9);
        let mut faster = widget;
        faster.request.rate = RequestedRate::Exact(hz(100));
        provider.refuse = true;
        assert_eq!(
            service
                .update(widget_id, faster.clone(), caps, |p| provider.apply(p))
                .unwrap_err(),
            PlanError::ApplyFailed
        );
        assert_eq!(service.take(widget_id, 0), Some(Point(1_000_000_000)));
        provider.refuse = false;
        let change = service
            .update(widget_id, faster, caps, |p| provider.apply(p))
            .unwrap();
        assert_eq!(change.retired.len(), 2);
        assert!(!service.publish(route, &FIRST, Point(0), 0));
        service.cancel_owner(&owner, caps, |_| panic!()).unwrap();
        assert_eq!(service.route(widget_id), None);
        let current = service.route(script).unwrap();
        provider.emit(&mut service, FIRST, current);
        assert_eq!(service.take(script, 0), Some(Point(1_010_000_000)));
        service
            .unsubscribe(script, caps, |p| provider.apply(p))
            .unwrap();
        assert!(provider.active.is_empty());
        assert!(!service.publish(current, &FIRST, Point(0), 0));
        let next = Key { epoch: 4, ..FIRST };
        let id = service
            .subscribe(request(next, owner), caps, |p| provider.apply(p))
            .unwrap()
            .id;
        assert_ne!(id, widget_id);
        assert!(!service.publish(current, &next, Point(0), 0));
    }

    struct Writer(bool);
    impl RecordingWriter<Point> for Writer {
        fn write_batch(&mut self, _: &SharedBatch<Point>) -> io::Result<()> {
            Ok(())
        }

        fn finalize(&mut self) -> io::Result<()> {
            if self.0 {
                Err(io::Error::other("injected"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn project_stop_is_atomic_and_shutdown_reports_loss_and_writer_failure() {
        for (samples, fail, expected) in [
            (0, false, RecordingPhase::Complete),
            (
                0,
                true,
                RecordingPhase::Incomplete(RecordingFailure::Finalize(io::ErrorKind::Other)),
            ),
            (
                1,
                false,
                RecordingPhase::Incomplete(RecordingFailure::UpstreamLoss),
            ),
            (
                1000,
                false,
                RecordingPhase::Incomplete(RecordingFailure::UpstreamLoss),
            ),
        ] {
            let mut service = engine();
            let mut provider = VirtualProvider::default();
            let caps = VirtualProvider::capabilities;
            let recorder = service
                .subscribe(request(FIRST, ConsumerId::Recorder(1)), caps, |p| {
                    provider.apply(p)
                })
                .unwrap()
                .id;
            let other = Key {
                project: 2,
                ..FIRST
            };
            let widget = service
                .subscribe(request(other, ConsumerId::Widget(1)), caps, |p| {
                    provider.apply(p)
                })
                .unwrap()
                .id;
            let route = service.route(recorder).unwrap();
            for _ in 0..samples {
                provider.emit(&mut service, FIRST, route);
            }
            let mut writers =
                HashMap::from([(recorder, Recorder::start(Writer(fail), 1, 4).unwrap())]);
            let first_project = |key: &Key| key.project == 1;
            let timeout = Duration::from_secs(3);
            assert_eq!(
                service
                    .close_project(first_project, |_| false, &mut writers, timeout)
                    .unwrap_err(),
                PlanError::ApplyFailed
            );
            assert_eq!(writers[&recorder].status().phase, RecordingPhase::Recording);
            let report = service
                .close_project(first_project, |p| provider.apply(p), &mut writers, timeout)
                .unwrap();
            assert_eq!(report.recordings[0].1.unwrap().phase, expected);
            assert_eq!(report.complete(), expected == RecordingPhase::Complete);
            assert_eq!(report.retired[0].status.lost, samples);
            assert!(writers.is_empty());
            assert!(!service.publish(route, &FIRST, Point(0), 0));
            let other_route = service.route(widget).unwrap();
            provider.emit(&mut service, other, other_route);
            assert_eq!(provider.active.len(), 1);
        }
    }

    #[test]
    fn drained_input_completes_only_after_recorder_acknowledgement() {
        use crate::{
            event::{ChannelId, EventDirection, Observed, RawEventId},
            ingest::{BoundedIngest, IngestConfig, OverflowPolicy as IngestOverflow},
            time::{
                ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality,
                TimestampResolution,
            },
            SourceId,
        };

        let mut service = engine();
        let mut provider = VirtualProvider::default();
        let id = service
            .subscribe(
                request(FIRST, ConsumerId::Recorder(1)),
                VirtualProvider::capabilities,
                |p| provider.apply(p),
            )
            .unwrap()
            .id;
        let route = service.route(id).unwrap();
        let source = SourceId::new(1);
        let mut ingest = BoundedIngest::new(source, IngestConfig::new(4, 1, 1).unwrap());
        let (_, batches) = ingest.subscribe(IngestOverflow::DropNewest, 1).unwrap();
        ingest.start().unwrap();
        for sequence in 0..4 {
            provider.emit(&mut service, FIRST, route);
            let value = service.take(id, 0).unwrap();
            ingest
                .push(Observed {
                    id: RawEventId { source, sequence },
                    channel: ChannelId::new(2),
                    timestamp: EventTimestamp::new(
                        value.0,
                        ClockDomainId::new(1),
                        TimestampResolution::new(1, 1).unwrap(),
                        TimestampOrigin::Synthetic,
                        TimestampQuality::Uncorrelated,
                    ),
                    direction: EventDirection::Rx,
                    value,
                })
                .unwrap();
        }
        let mut writer = Recorder::start(Writer(false), 1, 4).unwrap();
        writer.try_submit(batches.try_recv().unwrap()).unwrap();
        let mut writers = HashMap::from([(id, writer)]);
        let report = service
            .close_project(
                |_| true,
                |p| provider.apply(p),
                &mut writers,
                Duration::from_secs(3),
            )
            .unwrap();
        assert!(report.complete());
        assert_eq!(report.recordings[0].1.unwrap().written_events, 4);
        assert!(provider.active.is_empty());
    }
}
