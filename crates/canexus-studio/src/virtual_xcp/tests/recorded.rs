//! Compares a measurement with the replay of its recording.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    ingest::BatchBudget,
    measurement::{
        xcp::XcpSignalDescriptor, xcp_replay::XcpDaqDecodeContext, MeasurementReading,
        SampleProvenance,
    },
    recording::{
        reader::CancelToken,
        replay::{ReplayState, Speed},
    },
};

use crate::{
    offline_source::{open_recording_in, OfflinePlayer, Progress},
    recording_controller::{RecordingPhaseView, RecordingTap},
    recording_ui::RecordingUi,
    signal_store::{FeedOrigin, SeriesMeta, SignalFeed, SignalHub},
};

/// Reading by signal name and capture sequence, and whether DAQ sent it.
type Samples = BTreeMap<(String, u64), (MeasurementReading, bool)>;

fn hub() -> SignalHub {
    SignalHub::with_capacity(1 << 16).unwrap()
}

fn select(hub: &SignalHub, signals: &[XcpSignalDescriptor]) {
    hub.with_state(|state| {
        for (color, signal) in signals.iter().enumerate() {
            state
                .select(SeriesMeta {
                    key: signal.key.clone().into_object(),
                    message_name: "XCP".into(),
                    unit: signal.unit.clone(),
                    labels: Vec::new(),
                    color,
                })
                .unwrap();
        }
    });
}

fn samples(hub: &SignalHub) -> Samples {
    hub.with_state(|state| {
        let mut all = Samples::new();
        for series in state.series() {
            for sample in series.samples() {
                let (event, daq) = match sample.observation.provenance {
                    SampleProvenance::XcpDaq { event_id, .. } => (event_id, true),
                    SampleProvenance::XcpPoll { event_id, .. } => (event_id, false),
                    other => panic!("{other:?}"),
                };
                let name = series.meta.key.as_xcp().unwrap().name().to_owned();
                let sample = (sample.observation.reading, daq);
                all.insert((name, event.sequence), sample);
            }
        }
        all
    })
}

/// The samples once the decoder has caught up.
fn settled(hub: &SignalHub) -> Samples {
    let mut before = samples(hub);
    loop {
        thread::sleep(Duration::from_millis(200));
        let now = samples(hub);
        if now == before {
            return now;
        }
        before = now;
    }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// A running measurement and its recording.
pub(super) struct Recorded {
    ui: RecordingUi,
    live: SignalHub,
    directory: tempfile::TempDir,
    signals: Vec<XcpSignalDescriptor>,
}

impl Recorded {
    pub(super) fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut ui = RecordingUi::new();
        ui.set_directory(&directory.path().display().to_string());
        Self {
            ui,
            live: hub(),
            directory,
            signals: Vec::new(),
        }
    }

    pub(super) fn tap(&self) -> Arc<RecordingTap> {
        self.ui.tap()
    }

    pub(super) fn feed(&self) -> SignalFeed {
        self.live.feed(FeedOrigin::Live)
    }

    /// Records from now on, before the ECU session starts.
    pub(super) fn start(&mut self, budget: BatchBudget, signals: &[XcpSignalDescriptor]) {
        self.signals = signals.to_vec();
        select(&self.live, signals);
        self.ui.start_recording(budget);
        wait("the recording", || {
            self.ui.tick(true);
            self.ui.recording_view().phase == RecordingPhaseView::Recording
        });
    }

    /// Ends the recording after the ECU session and compares every sample.
    pub(super) fn finish(mut self) {
        self.ui.stop_recording();
        wait("the complete recording", || {
            self.ui.tick(true);
            let view = self.ui.recording_view();
            assert_eq!(view.error, None);
            view.phase == RecordingPhaseView::Complete
        });
        let run = self.ui.recording_view().directory.unwrap();
        let temporary = self.directory.path();
        let (contexts, mut replayed) = replay(&run, temporary, &self.signals);
        let [context] = &contexts[..] else {
            panic!("{} contexts", contexts.len());
        };
        // Until it noticed a changed pointer, the session showed what the ECU
        // sent of the old object. The recording knows better.
        let moved: BTreeSet<(String, u64)> = context
            .changes
            .iter()
            .filter(|change| change.sequence > context.from_sequence)
            .map(|change| {
                let signal = &self.signals[change.signal as usize - 1];
                (signal.key.name().to_owned(), change.sequence)
            })
            .collect();
        let old = |(name, sequence): &(String, u64), daq: bool| {
            daq && moved
                .iter()
                .any(|(moved, since)| moved == name && sequence > since)
        };
        let mut measured = settled(&self.live);
        measured.retain(|at, (_, daq)| !old(at, *daq));
        // The ECU still sends its lists while the session already ends.
        if let Some(last) = measured.keys().map(|(_, sequence)| *sequence).max() {
            replayed.retain(|(_, sequence), _| *sequence <= last);
        }
        let missing = measured.iter().find(|(at, _)| !replayed.contains_key(*at));
        assert_eq!(missing, None, "measured but not replayed");
        let extra = replayed.iter().find(|(at, _)| !measured.contains_key(*at));
        assert_eq!(extra, None, "replayed but not measured");
        assert_eq!(measured, replayed);
        // A changed pointer does not end the values in the recording.
        assert!(moved.iter().all(|(name, since)| replayed
            .iter()
            .any(|((of, sequence), (_, daq))| of == name && sequence > since && !daq)));
    }
}

/// Plays the recording twice: once to learn its signals, then to its end.
fn replay(
    run: &Path,
    temporary: &Path,
    signals: &[XcpSignalDescriptor],
) -> (Vec<XcpDaqDecodeContext>, Samples) {
    let progress = Arc::new(Progress::default());
    let opened = open_recording_in(run, temporary, &CancelToken::new(), &progress).unwrap();
    assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
    let contexts = opened.xcp_contexts.clone();
    let mut player = OfflinePlayer::new(opened.source, opened.frames, 512).unwrap();
    player.set_xcp_contexts(opened.xcp_contexts).unwrap();
    let hub = hub();
    hub.set_active_origin(FeedOrigin::Replay);
    select(&hub, signals);
    player
        .set_signal_feed(Some(hub.feed(FeedOrigin::Replay)))
        .unwrap();
    player.set_speed(Duration::ZERO, Speed::Unbounded);
    player.play(Duration::ZERO);
    while player.status(Duration::ZERO).state != ReplayState::Finished {
        player.poll(Duration::ZERO);
        thread::sleep(Duration::from_millis(1));
    }
    (contexts, settled(&hub))
}
