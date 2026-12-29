//! Compares a measurement with the replay of its recording, over the whole
//! way: capture, live decoder, recorder, file, reader, player and decoder
//! (DEV-032).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    event::{ChannelId, RawEventId},
    ingest::{BatchBudget, ResourceManager},
    measurement::{
        formula::Formula,
        runtime::{
            computed::{ComputedSet, ComputedSignal},
            Sample,
        },
        xcp::XcpSignalDescriptor,
        xcp_replay::XcpDaqDecodeContext,
        MeasurementReading, SampleProvenance,
    },
    recording::{
        reader::CancelToken,
        replay::{ReplayState, Speed},
    },
};

use crate::{
    capture::{manual_profile, Capture, CaptureSource, PageRequests, Snapshot},
    dbc_library::{import_text, ChannelScope, DbcLibrary, DbcSlot},
    offline_source::{open_recording_in, OfflinePlayer, Progress},
    recording_controller::{RecordingFormat, RecordingPhaseView, RecordingTap},
    recording_ui::RecordingUi,
    signal_store::{FeedOrigin, SeriesMeta, SignalFeed, SignalHub},
};

/// Samples by signal name and capture sequence.
type Samples = BTreeMap<(String, u64), Sample>;

fn readings(samples: &Samples) -> BTreeMap<&(String, u64), MeasurementReading> {
    let reading = |sample: &Sample| sample.observation.reading;
    samples
        .iter()
        .map(|(at, sample)| (at, reading(sample)))
        .collect()
}

fn sent_by_daq(sample: &Sample) -> bool {
    matches!(
        sample.observation.provenance,
        SampleProvenance::XcpDaq { .. }
    )
}

/// The signals of a comparison.
#[derive(Clone, Default)]
struct Signals {
    slots: Arc<Vec<DbcSlot>>,
    metas: Vec<SeriesMeta>,
    computed: Arc<ComputedSet>,
}

impl Signals {
    fn xcp(signals: &[XcpSignalDescriptor]) -> Self {
        let metas = signals
            .iter()
            .enumerate()
            .map(|(color, signal)| SeriesMeta {
                key: signal.key.clone().into_object(),
                message_name: "XCP".into(),
                unit: signal.unit.clone(),
                labels: Vec::new(),
                color,
            })
            .collect();
        Self {
            metas,
            ..Self::default()
        }
    }

    /// Every signal of a DBC file on every channel.
    fn dbc(text: &str) -> Self {
        let mut library = DbcLibrary::default();
        let id = library.allocate_id();
        let entry = import_text(id, "compared".into(), None, text, false).unwrap();
        library.add(entry, ChannelScope::All).unwrap();
        let slots = library.snapshot();
        let metas = slots[0]
            .entry
            .messages
            .iter()
            .flat_map(|message| {
                let signals = message.message.signals.iter();
                signals.map(|signal| {
                    SeriesMeta::new(id.get(), message.can_id, &message.message, signal)
                })
            })
            .collect();
        Self {
            slots,
            metas,
            ..Self::default()
        }
    }

    /// Adds a computed signal over signals given by their names.
    fn compute(&mut self, name: &str, formula: &str) {
        let formula = Formula::parse(formula).unwrap();
        let meta = crate::computed_signals::meta(name, "");
        let input = |name: &String| {
            let mut metas = self.metas.iter();
            metas.find(|meta| meta.key.name() == name).unwrap().clone()
        };
        let signal = ComputedSignal {
            meta: meta.clone(),
            name: name.to_owned(),
            inputs: formula.inputs().iter().map(input).collect(),
            formula: Some(formula),
        };
        let mut signals: Vec<_> = self.computed.signals().cloned().collect();
        signals.push(signal);
        let (set, left) = ComputedSet::new(signals);
        assert!(left.is_empty());
        self.computed = Arc::new(set);
        self.metas.push(meta);
    }

    fn hub(&self) -> SignalHub {
        let hub = SignalHub::with_capacity(1 << 16).unwrap();
        hub.with_state(|state| {
            state.set_dbc(Arc::clone(&self.slots));
            state.set_computed(Arc::clone(&self.computed));
            for meta in &self.metas {
                state.select(meta.clone()).unwrap();
            }
        });
        hub
    }
}

/// `number` gives the capture sequence of a frame.
fn samples(hub: &SignalHub, number: &impl Fn((RawEventId, ChannelId)) -> u64) -> Samples {
    hub.with_state(|state| {
        let mut all = Samples::new();
        for series in state.series() {
            let key = &series.meta.key;
            let name = match (key.as_xcp(), key.as_dbc()) {
                (Some(xcp), _) => xcp.name().to_owned(),
                (_, Some(dbc)) => format!(
                    "CAN {} {}.{}",
                    series.bus.channel, series.meta.message_name, dbc.signal
                ),
                _ if key.as_computed().is_some() => key.name().to_owned(),
                _ => panic!("{key:?}"),
            };
            for sample in series.samples() {
                let (SampleProvenance::Computed {
                    event_id: Some(event_id),
                    channel,
                    ..
                }
                | SampleProvenance::XcpDaq {
                    event_id, channel, ..
                }
                | SampleProvenance::XcpPoll {
                    event_id, channel, ..
                }
                | SampleProvenance::CanFrame {
                    event_id, channel, ..
                }) = sample.observation.provenance
                else {
                    panic!("{:?}", sample.observation.provenance);
                };
                all.insert((name.clone(), number((event_id, channel))), *sample);
            }
        }
        all
    })
}

/// The samples once the decoder has caught up.
fn settled(hub: &SignalHub, number: impl Fn((RawEventId, ChannelId)) -> u64) -> Samples {
    let mut before = samples(hub, &number);
    loop {
        thread::sleep(Duration::from_millis(200));
        let now = samples(hub, &number);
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
pub(crate) struct Recorded {
    ui: RecordingUi,
    live: SignalHub,
    directory: tempfile::TempDir,
    signals: Signals,
}

impl Recorded {
    /// Prepares the comparison of the signals of a DBC file.
    fn dbc(text: &str, format: RecordingFormat) -> Self {
        let mut recorded = Self::with(Signals::dbc(text));
        recorded.ui.set_format(format);
        recorded
    }

    /// Prepares the comparison of XCP signals, given with [`Self::select`].
    pub(crate) fn new() -> Self {
        Self::with(Signals::default())
    }

    fn with(signals: Signals) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut ui = RecordingUi::new();
        ui.set_directory(&directory.path().display().to_string());
        Self {
            ui,
            live: signals.hub(),
            directory,
            signals,
        }
    }

    pub(crate) fn tap(&self) -> Arc<RecordingTap> {
        self.ui.tap()
    }

    pub(crate) fn feed(&self) -> SignalFeed {
        self.live.feed(FeedOrigin::Live)
    }

    pub(crate) fn set_format(&mut self, format: RecordingFormat) {
        self.ui.set_format(format);
    }

    pub(crate) fn select(&mut self, signals: &[XcpSignalDescriptor]) {
        self.signals = Signals::xcp(signals);
        self.live.with_state(|state| {
            for meta in &self.signals.metas {
                state.select(meta.clone()).unwrap();
            }
        });
    }

    /// Records from now on.
    pub(crate) fn start(&mut self, budget: BatchBudget) {
        self.ui.start_recording(budget);
        wait("the recording", || {
            self.ui.tick(true);
            self.ui.recording_view().phase == RecordingPhaseView::Recording
        });
    }

    fn stop(&mut self) {
        self.ui.stop_recording();
        wait("the complete recording", || {
            self.ui.tick(true);
            let view = self.ui.recording_view();
            assert_eq!(view.error, None);
            view.phase == RecordingPhaseView::Complete
        });
    }

    fn replayed(&self) -> (Vec<XcpDaqDecodeContext>, Samples) {
        let run = self.ui.recording_view().directory.unwrap();
        replay(&run, self.directory.path(), &self.signals.hub())
    }

    /// Ends the recording after an ECU session it contains completely, and
    /// compares every sample.
    pub(crate) fn finish(mut self) {
        self.stop();
        let (contexts, mut replayed) = self.replayed();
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
                let signal = &self.signals.metas[change.signal as usize - 1];
                let name = signal.key.as_xcp().unwrap().name();
                (name.to_owned(), change.sequence)
            })
            .collect();
        let after = |(name, sequence): &(String, u64)| {
            moved
                .iter()
                .any(|(moved, since)| moved == name && sequence > since)
        };
        let mut measured = settled(&self.live, |frame| frame.0.sequence);
        measured.retain(|at, sample| !(sent_by_daq(sample) && after(at)));
        // The ECU still sends its lists while the session already ends.
        if let Some(last) = measured.keys().map(|(_, sequence)| *sequence).max() {
            replayed.retain(|(_, sequence), _| *sequence <= last);
        }
        assert_same(&measured, &replayed);
        // A changed pointer does not end the values in the recording.
        assert!(moved.iter().all(|(name, since)| replayed.iter().any(
            |((of, sequence), sample)| of == name && sequence > since && !sent_by_daq(sample)
        )));
    }
}

/// Compares every reading and the distances in time.
fn assert_same(measured: &Samples, replayed: &Samples) {
    let missing = measured.keys().find(|at| !replayed.contains_key(*at));
    assert_eq!(missing, None, "measured but not replayed");
    let extra = replayed.keys().find(|at| !measured.contains_key(*at));
    assert_eq!(extra, None, "replayed but not measured");
    assert_eq!(readings(measured), readings(replayed));
    // The time of a recording starts with its first frame.
    let offsets = measured.iter().map(|(at, live)| live.t - replayed[at].t);
    let (low, high) = offsets.fold((f64::MAX, f64::MIN), |(low, high), offset| {
        (low.min(offset), high.max(offset))
    });
    assert!(
        measured.is_empty() || high - low < 1e-6,
        "time differs by {low} to {high} s"
    );
}

/// Plays a recording to its end.
fn replay(run: &Path, temporary: &Path, hub: &SignalHub) -> (Vec<XcpDaqDecodeContext>, Samples) {
    let progress = Arc::new(Progress::default());
    let opened = open_recording_in(run, temporary, &CancelToken::new(), &progress).unwrap();
    assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
    let contexts = opened.xcp_contexts.clone();
    let mut player = OfflinePlayer::new(opened.source, opened.frames, 512).unwrap();
    player.set_xcp_contexts(opened.xcp_contexts).unwrap();
    hub.set_active_origin(FeedOrigin::Replay);
    player
        .set_signal_feed(Some(hub.feed(FeedOrigin::Replay)))
        .unwrap();
    player.set_speed(Duration::ZERO, Speed::Unbounded);
    player.play(Duration::ZERO);
    while player.status(Duration::ZERO).state != ReplayState::Finished {
        player.poll(Duration::ZERO);
        thread::sleep(Duration::from_millis(1));
    }
    // An MDF4 file numbers its frames anew.
    let snapshot = player.snapshot(PageRequests::default());
    let original = &snapshot.original_provenance;
    let number = |frame: (RawEventId, ChannelId)| {
        original
            .get(&frame)
            .map_or(frame.0.sequence, |found| found.id.sequence)
    };
    (contexts, settled(hub, number))
}

/// Every signal of the demo vehicle, with multiplexed ones and CAN FD.
fn the_demo_vehicle_is_replayed_as_measured(format: RecordingFormat) {
    let mut recorded = Recorded::dbc(crate::vehicle_sim::DEMO_VEHICLE_DBC, format);
    assert_eq!(recorded.signals.metas.len(), 30);
    // From one message, from two of them, and from another computed signal.
    let formulas = [
        ("Power", "BatteryVoltage * BatteryCurrent"),
        (
            "Ratio",
            "if(EngineSpeed > 0, VehicleSpeed / EngineSpeed, 0)",
        ),
        ("Slip", "max(WheelSpeedFL, WheelSpeedFR) - VehicleSpeed"),
        ("Undefined", "1 / (Gear - Gear)"),
        ("Both", "Power + Slip"),
    ];
    for (name, formula) in formulas {
        recorded.signals.compute(name, formula);
    }
    recorded.live = recorded.signals.hub();
    let signals = recorded.signals.metas.len();
    let manager = ResourceManager::new(manual_profile(32).unwrap());
    let snapshot = Arc::new(Mutex::new(Snapshot::default()));
    let mut capture = Capture::start_with_source(
        Arc::clone(&snapshot),
        manager.clone(),
        Arc::new(Mutex::new(PageRequests::default())),
        recorded.tap(),
        Some(recorded.feed()),
        None,
        CaptureSource::VirtualVehicle,
    )
    .unwrap();
    let accepted = || snapshot.lock().unwrap().accepted;
    wait("frames before the recording", || accepted() > 100);
    recorded.start(manager.recorder_budget());
    let start = accepted();
    // The slowest message has four pages, one every 200 ms.
    wait("frames of the recording", || accepted() > start + 1500);
    recorded.stop();
    capture.stop();
    wait("the end of the capture", || capture.is_finished());
    assert_eq!(accepted(), snapshot.lock().unwrap().accepted);

    let (contexts, replayed) = recorded.replayed();
    assert!(contexts.is_empty());
    let sequences = || replayed.keys().map(|(_, sequence)| *sequence);
    let (first, last) = (sequences().min().unwrap(), sequences().max().unwrap());
    let names: BTreeSet<_> = replayed.keys().map(|(name, _)| name).collect();
    assert_eq!(names.len(), signals, "{names:?}");
    // The measurement began before the recording and ended after it.
    let mut measured = settled(&recorded.live, |frame| frame.0.sequence);
    assert!(measured.keys().any(|(_, sequence)| *sequence < first));
    measured.retain(|(_, sequence), _| (first..=last).contains(sequence));
    // The measurement already knew values from before the recording.
    for (name, _) in formulas {
        let own = replayed.keys().filter(|(of, _)| of == name);
        let first = own.map(|(_, sequence)| *sequence).min().unwrap();
        measured.retain(|(of, sequence), _| of != name || *sequence >= first);
    }
    assert_same(&measured, &replayed);
    let counters = recorded.live.counters();
    assert_eq!((counters.decode_errors, counters.out_of_order), (0, 0));
}

#[test]
fn the_demo_vehicle_is_replayed_from_pcapng_as_measured() {
    the_demo_vehicle_is_replayed_as_measured(RecordingFormat::Pcapng);
}

#[test]
fn the_demo_vehicle_is_replayed_from_mdf4_as_measured() {
    the_demo_vehicle_is_replayed_as_measured(RecordingFormat::Mdf4);
}
