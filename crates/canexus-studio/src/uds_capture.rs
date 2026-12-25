//! Passive hardware capture. Only completed service metadata is shared with
//! Trace. Payloads, including SecurityAccess data, stay in the plugin buffers.
use crate::uds_names::{payload, Label, Stage};
use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    session::Generation,
    uds::DEFAULT_MAX_PAYLOAD,
    SourceId,
};
use canexus_plugin_isotp::{
    monitor::{Monitor, Notice, StreamConfig, MAX_STREAMS},
    Addressing, Outcome,
};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

const LIMIT: usize = 4096;
type Key = (RawEventId, ChannelId);

#[derive(Debug, Default)]
struct History {
    order: VecDeque<Key>,
    labels: HashMap<Key, Label>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Completions(Arc<Mutex<History>>);

impl Completions {
    fn insert(&self, key: Key, label: Label) {
        let mut history = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if history.order.len() == LIMIT {
            if let Some(old) = history.order.pop_front() {
                history.labels.remove(&old);
            }
        }
        history.order.push_back(key);
        history.labels.insert(key, label);
    }

    pub(crate) fn get(&self, event: &Observed<CanFrame>) -> Option<Label> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .labels
            .get(&(event.id, event.channel))
            .copied()
    }
}

pub(crate) struct Collector {
    generation: Generation,
    monitors: Vec<Monitor>,
    log: Completions,
    loss: u64,
}

impl Collector {
    pub(crate) fn new(
        generation: Generation,
        source: SourceId,
        channels: impl Iterator<Item = ChannelId>,
        log: Completions,
    ) -> Option<Self> {
        let mut routes = Vec::new();
        // 16 physical IDs in both directions per channel. Functional
        // addressing is single-frame only.
        for channel in channels {
            for id in 0x7e0..=0x7ef {
                for direction in [EventDirection::Rx, EventDirection::Tx] {
                    routes.push(StreamConfig {
                        channel,
                        direction,
                        id: CanId::standard(id)?,
                        addressing: Addressing::Normal,
                        capacity: DEFAULT_MAX_PAYLOAD,
                        timeout: Duration::from_secs(1),
                    });
                }
            }
        }
        // A monitor accepts at most 128 streams. Every monitor receives
        // the entire ordered source, including other channels, so sequence
        // gap detection remains meaningful across channel boundaries.
        let monitors = routes
            .chunks(MAX_STREAMS)
            .map(|chunk| Monitor::new(generation, source, chunk, MAX_STREAMS * DEFAULT_MAX_PAYLOAD))
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        Some(Self {
            generation,
            monitors,
            log,
            loss: 0,
        })
    }

    pub(crate) fn note_loss(&mut self, total: u64) {
        if total > self.loss {
            self.loss = total;
            for monitor in &mut self.monitors {
                let _ = monitor.notify_loss(self.generation, |_| {});
            }
        }
    }

    pub(crate) fn observe(&mut self, events: &[Observed<CanFrame>], now: Duration) {
        for monitor in &mut self.monitors {
            for event in events {
                let result = monitor.observe(self.generation, event, now, |notice| {
                    if let Notice::Frame {
                        current,
                        first: Some(first),
                        result: Ok(Outcome::Complete { data, .. }),
                        ..
                    } = notice
                    {
                        if first.id != current.id {
                            if let Some(label) =
                                payload(data, event.value.id().raw() >= 0x7e8, Stage::Complete)
                            {
                                self.log.insert((current.id, event.channel), label);
                            }
                        }
                    }
                });
                if result.is_err() {
                    let _ = monitor.notify_loss(self.generation, |_| {});
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::CanFrameFlags,
        ingest::{BatchBudget, IngestConfig},
        session::{CaptureSession, FlushClock, SessionConfig},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
    };

    #[test]
    fn completion_requires_an_unbroken_stream_on_the_same_channel() {
        let source = SourceId::new(1);
        let channel = ChannelId::new(0);
        let session = CaptureSession::start(
            SessionConfig {
                ingest: IngestConfig::new(1, 4, 1).unwrap(),
                flush_after: Duration::from_millis(15),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(4096),
            &[source],
        )
        .unwrap();
        let log = Completions::default();
        let mut collector = Collector::new(
            session.input().generation(),
            source,
            (0..8).map(ChannelId::new),
            log.clone(),
        )
        .unwrap();
        let event = |sequence, data: &[u8]| Observed {
            id: RawEventId { source, sequence },
            channel,
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x7e8).unwrap(),
                CanFrameFlags::CLASSIC,
                data.len() as u8,
                data,
            )
            .unwrap(),
        };
        let start = |seq| event(seq, &[0x10, 9, 0x62, 0xf1, 0x90, 1, 2, 3]);
        let end = |seq| event(seq, &[0x21, 4, 5, 6]);
        let mut other = end(2);
        other.channel = ChannelId::new(1);
        collector.observe(&[start(1), other, end(3)], Duration::ZERO);
        assert!(log.get(&other).is_none());
        assert_eq!(
            log.get(&end(3)).unwrap().to_string(),
            "UDS ReadDataByIdentifier response DID 0xF190 (ISO-TP complete)"
        );
        collector.observe(&[start(4)], Duration::ZERO);
        collector.note_loss(1);
        collector.observe(&[end(5), start(6), end(8), start(9)], Duration::ZERO);
        collector.observe(&[end(10)], Duration::from_secs(1));
        for seq in [5, 8, 10] {
            assert!(log.get(&end(seq)).is_none());
        }
        let mut last_channel = [start(11), end(12)];
        for event in &mut last_channel {
            event.channel = ChannelId::new(7);
        }
        collector.observe(&last_channel, Duration::from_secs(2));
        assert!(log.get(&last_channel[1]).is_some());
        session.stop();
    }
}
