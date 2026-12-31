//! Numeric UDS observations from explicitly initiated reads. This module has
//! no transport or polling capability. A response is timestamped once.
use super::{
    lock, Bus, ChannelId, ClockDomainId, EventTimestamp, FeedOrigin, Instant,
    MeasurementObservation, MeasurementReading, MeasurementScalar, Ordering, Sample,
    SampleProvenance, SignalHub, SignalKey, SourceId, MAX_OBJECTS, NO_LABEL,
};
use crate::{
    measurement::UdsSignalKey,
    time::{TimestampOrigin, TimestampQuality, TimestampResolution},
};
use std::sync::atomic::AtomicU64;

#[derive(Debug)]
pub(super) struct Session {
    pub(super) id: u64,
    start: Instant,
    offset: f64,
    pub(super) latest: Option<(f64, Instant)>,
}

impl SignalHub {
    /// Capture before the request. A reset or change of origin invalidates
    /// outstanding replies. Replay never accepts unsolicited live readings.
    #[must_use]
    pub fn uds_epoch(&self) -> Option<u64> {
        let epoch = self.shared.epoch.load(Ordering::SeqCst);
        self.shared.active_origin(FeedOrigin::Live).then_some(epoch)
    }

    /// Synchronously publish one immediate diagnostic reading.
    /// Use [Self::submit_uds_response] for asynchronous or multi-field reads.
    pub fn submit_uds(&self, key: UdsSignalKey, value: Option<f64>) {
        if let Some(epoch) = self.uds_epoch() {
            self.submit_uds_response(epoch, [(key, value)]);
        }
    }

    /// Deliver the decoded fields of one read to the current view selection.
    /// Failed conversions are explicit invalid samples. Use the host arrival
    /// clock anchored at the current display time, never an inferred ECU clock.
    pub fn submit_uds_response(
        &self,
        epoch: u64,
        fields: impl IntoIterator<Item = (UdsSignalKey, Option<f64>)>,
    ) {
        let now = Instant::now();
        let fields: Vec<_> = fields.into_iter().take(MAX_OBJECTS + 1).collect();
        if fields.is_empty() || fields.len() > MAX_OBJECTS {
            return;
        }
        let mut state = lock(&self.shared.state);
        if self.uds_epoch() != Some(epoch) {
            return;
        }
        if state.diagnostics.is_none() {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let Ok(id) =
                NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            else {
                return;
            };
            let offset = state.newest_time().unwrap_or_default() + state.idle_s();
            state.diagnostics = Some(Session {
                id,
                start: now,
                offset,
                latest: None,
            });
        }
        let session = state.diagnostics.as_ref().unwrap();
        let elapsed = now.saturating_duration_since(session.start);
        let t = session.offset + elapsed.as_secs_f64();
        let timestamp = EventTimestamp::new(
            elapsed.as_nanos() as u64,
            ClockDomainId::new(u64::MAX - session.id),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Host,
            TimestampQuality::Uncorrelated,
        );
        // This is a logical diagnostic source, not a raw CAN event.
        let bus = Bus::UDS;
        let mut delivered = false;
        for (field, value) in fields {
            let did = field.did;
            let Some(index) = state.series_index(&SignalKey::Uds(field), bus) else {
                continue;
            };
            let reading = match value.filter(|x| x.is_finite()) {
                Some(x) => MeasurementReading::Valid {
                    raw: None,
                    physical: MeasurementScalar::Float(x),
                },
                None => MeasurementReading::Invalid,
            };
            let observation = MeasurementObservation {
                timestamp,
                uncertainty_ns: None,
                provenance: SampleProvenance::Uds {
                    source: SourceId::new(bus.source),
                    channel: ChannelId::new(bus.channel),
                    did,
                },
                reading,
            };
            state.store_frame_sample(
                index,
                Sample {
                    observation,
                    t,
                    label: NO_LABEL,
                },
            );
            delivered = true;
        }
        if delivered {
            // Keep the frame timestamp used by scripts and frame-origin
            // conversion independent of this host-only clock.
            let latest = &mut state.diagnostics.as_mut().unwrap().latest;
            if latest.is_none_or(|(last, _)| t >= last) {
                *latest = Some((t, now));
            }
            state.compute(false);
            state.forward_watched();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measurement::runtime::SeriesMeta;

    fn field(name: &str) -> UdsSignalKey {
        UdsSignalKey {
            ecu: "Engine".into(),
            source: "engine.odx-d".into(),
            did: 0x1234,
            field: name.into(),
            unit: "V".into(),
            layout: "U16".into(),
        }
    }

    fn meta(key: UdsSignalKey) -> SeriesMeta {
        SeriesMeta {
            key: SignalKey::Uds(key),
            unit: "V".into(),
            message_name: "Engine".into(),
            labels: vec![],
            color: 0,
        }
    }

    #[test]
    fn layout_is_part_of_identity_and_the_metadata_budget() {
        let hub = SignalHub::new().unwrap();
        let mut changed = field("A");
        changed.layout = "U32".into();
        hub.with_state(|s| s.select(meta(field("A"))).unwrap());
        hub.submit_uds(changed.clone(), Some(8.0));
        hub.with_state(|s| assert!(s.series().is_empty()));
        changed.layout = "x".repeat(super::super::METADATA_BYTES);
        assert!(!meta(changed).fits_budget());
        hub.submit_uds(field("A"), Some(f64::NAN));
        hub.with_state(|s| {
            let series = &s.series()[0];
            assert_eq!(series.bus.label(), "UDS");
            assert!(!series.latest().unwrap().valid());
        });
    }

    #[test]
    fn one_exchange_one_timestamp_and_only_selected_fields() {
        let hub = SignalHub::new().unwrap();
        hub.with_state(|s| {
            for name in ["A", "B"] {
                s.select(meta(field(name))).unwrap();
            }
        });
        let epoch = hub.uds_epoch().unwrap();
        hub.submit_uds_response(
            epoch,
            [
                (field("A"), Some(1.5)),
                (field("B"), None),
                (field("C"), Some(17.0)),
            ],
        );
        hub.with_state(|s| {
            assert_eq!(s.series().len(), 2);
            let a = s.series()[0].latest().unwrap();
            let b = s.series()[1].latest().unwrap();
            assert_eq!(a.observation.timestamp, b.observation.timestamp);
            assert_eq!(a.t, b.t);
            assert_eq!(s.newest_time(), Some(a.t));
            assert_eq!(s.age_of(&s.series()[0]), Some(0.0));
            assert!(s.newest_stamp.is_none());
            assert!(s.newest_t.is_none());
            assert_eq!(
                a.observation.timestamp.quality,
                TimestampQuality::Uncorrelated
            );
            assert_eq!(a.value(), 1.5);
            assert!(a.event_id().is_none());
            assert!(!b.valid());
            assert!(s.series()[0].measurement_key().is_some());
        });
        hub.reset();
        hub.submit_uds_response(epoch, [(field("A"), Some(4.0))]);
        hub.with_state(|s| assert!(s.series().is_empty()));
        hub.set_active_origin(FeedOrigin::Replay);
        assert!(hub.uds_epoch().is_none());
        hub.submit_uds(field("A"), Some(2.0));
        hub.with_state(|s| assert!(s.series().is_empty()));
    }
}
