//! Diagnostic requests and their answers in replayed frames.
//!
//! The Trace then shows for a recording what it shows for a running capture:
//! result, value and timing of an exchange, and the names of messages that
//! need several frames.

use std::time::Duration;

use canexus_core::{
    can::CanFrame,
    event::{ChannelId, Observed},
    session::Generation,
    SourceId,
};

use crate::uds_capture::{Collector, Completions};

/// Most channels a collector follows.
const MAX_CHANNELS: usize = 8;

pub(crate) struct ReplayUds {
    channels: Vec<ChannelId>,
    log: Completions,
    /// Started with the first frame, whose source it follows.
    collector: Option<(SourceId, Collector)>,
    losses: u64,
}

impl ReplayUds {
    /// Finds exchanges on the first eight of `channels` for `log`.
    pub(crate) fn new(channels: &[u32], log: Completions) -> Self {
        let channels = channels.iter().take(MAX_CHANNELS);
        Self {
            channels: channels.copied().map(ChannelId::new).collect(),
            log,
            collector: None,
            losses: 0,
        }
    }

    /// Frames are missing before the next one.
    pub(crate) fn note_gap(&mut self) {
        self.losses += 1;
        if let Some((_, collector)) = &mut self.collector {
            collector.note_loss(self.losses);
        }
    }

    /// Consumes the next frame, with the number the views show.
    pub(crate) fn observe(&mut self, event: &Observed<CanFrame>, timeline_ns: u64) {
        let source = event.id.source;
        if self.collector.as_ref().is_none_or(|(of, _)| *of != source) {
            self.collector = Generation::unique()
                .and_then(|generation| {
                    let channels = self.channels.iter().copied();
                    Collector::new(generation, source, channels, self.log.clone())
                })
                .map(|collector| (source, collector));
            self.losses = 0;
        }
        if let Some((_, collector)) = &mut self.collector {
            let now = Duration::from_nanos(timeline_ns);
            collector.tick(now);
            collector.observe(std::slice::from_ref(event), now);
        }
    }

    /// The position moved: the views start with new frames, which can have
    /// the numbers of earlier ones.
    pub(crate) fn restart(&mut self) {
        self.collector = None;
        self.log.forget();
    }
}
