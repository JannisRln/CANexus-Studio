//! End-to-end acceptance of the Interactive Generator (IG-E2E-01 to 11,
//! `docs/development/DEV-012-interactive-generator-integration.md`).
//!
//! Real project files, project pages, a virtual measurement and a recording
//! work together here. A click is the [`Action`] it produces. Windows, drag and
//! drop and hardware need their own evidence.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use canexus_core::{
    can::CanFrame,
    dbc::DbcSourceId,
    event::{EventDirection, Observed},
    ingest::ResourceManager,
    recording::replay::FrameSource,
    time::TimestampOrigin,
    transmit::interactive::{MessageCounters, MessageState},
};
use canexus_project::{
    interactive_generator::WIDGET_KIND, LoadedProject, WorkspaceCommand, WorkspaceEdit,
};

use canexus_studio::interactive_generator_ui::{Draft, Message};
use craft_ui::docking::Layout;

use super::*;
use crate::{
    bus_stats::BusStatsSnapshot,
    capture::{manual_profile, Capture, PageRequests, Snapshot},
    dbc_library::{import_text, ChannelScope},
    offline_source::open_recording,
    project_pages::{ProjectPages, Views},
    recording_ui::RecordingUi,
    Panel,
};

const DBC: &str = r#"VERSION ""
BU_: E
BO_ 1280 Signed: 4 E
 SG_ Temp : 0|16@1- (0.1,0) [-100|100] "C" E
 SG_ Torque : 23|16@0+ (1,0) [0|65535] "Nm" E
BO_ 1281 Muxed: 3 E
 SG_ Sel M : 0|8@1+ (1,0) [0|1] "" E
 SG_ A m0 : 8|8@1+ (1,0) [0|255] "" E
 SG_ B m1 : 8|16@1+ (1,0) [0|65535] "" E
BO_ 1282 Fast: 12 E
 SG_ First : 0|16@1+ (1,0) [0|65535] "" E
 SG_ Last : 80|16@1+ (1,0) [0|65535] "" E
"#;
const MANIFEST: &str = r#"schema_version = 1
[project]
name = "ECU"
[channels.Body]
type = "can"
bitrate = 500000
[channels.Drive]
type = "canfd"
bitrate = 500000
data_bitrate = 2000000
"#;

/// Identifiers no fixture frame of the virtual channels has.
const MANUAL: u32 = 0x510;
const MANUAL_FD: u32 = 0x511;

/// The desktop without its window: the open project and its measurement.
struct Bench {
    directory: tempfile::TempDir,
    project: LoadedProject,
    files: WorkspaceEdit,
    dbcs: Vec<DbcSlot>,
    pages: ProjectPages,
    layout: Layout<Panel>,
    views: Views,
    host: GeneratorHost,
    recording: RecordingUi,
    recordings: tempfile::TempDir,
    measurement: Option<(Capture, TxLink, Arc<Mutex<Snapshot>>)>,
    manager: ResourceManager,
}

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Longer than several periods of every row used here.
fn quiet_time() {
    std::thread::sleep(Duration::from_millis(200));
}

impl Bench {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("canexus.toml"), MANIFEST).unwrap();
        Self::open(directory)
    }

    fn open(directory: tempfile::TempDir) -> Self {
        let manifest = directory.path().join("canexus.toml");
        let (project, files) = WorkspaceEdit::open_project(&manifest).unwrap();
        assert_eq!(project.definition.channels.len(), 2);
        let model = project.definition.workspace.clone();
        let (pages, layout, views) =
            ProjectPages::open(model, directory.path().to_path_buf()).unwrap();
        let mut recording = RecordingUi::new();
        // Recordings are refused inside a project.
        let recordings = tempfile::tempdir().unwrap();
        recording.set_directory(&recordings.path().display().to_string());
        let mut bench = Self {
            directory,
            project,
            files,
            dbcs: Vec::new(),
            pages,
            layout,
            views,
            host: GeneratorHost::default(),
            recording,
            recordings,
            measurement: None,
            manager: ResourceManager::new(manual_profile(64).unwrap()),
        };
        bench.load_dbc(DBC);
        bench
    }

    /// Assigns the DBC to the second channel, "Drive".
    fn load_dbc(&mut self, text: &str) {
        let path = self.directory.path().join("dbc/bus.dbc");
        let entry =
            import_text(DbcSourceId::new(1), "bus".into(), Some(path), text, false).unwrap();
        self.dbcs = vec![DbcSlot {
            entry: Arc::new(entry),
            enabled: true,
            scope: ChannelScope::Channel(1),
        }];
    }

    /// Saves the pages, closes the project and opens it again.
    fn reopen(mut self) -> Self {
        self.capture();
        self.files.save(Some(self.pages.model())).unwrap();
        assert!(self.measurement.is_none());
        Self::open(self.directory)
    }

    /// Takes the state of the shown widgets into the pages, as the desktop
    /// does before every page command and every save.
    fn capture(&mut self) {
        self.pages.capture(&self.layout, &self.views).unwrap();
    }

    fn change_pages(
        &mut self,
        change: impl FnOnce(&mut ProjectPages) -> Result<(Layout<Panel>, Views), String>,
    ) {
        self.capture();
        (self.layout, self.views) = change(&mut self.pages).unwrap();
    }

    fn apply(&mut self, command: WorkspaceCommand) {
        self.change_pages(|pages| pages.apply(command));
    }

    fn add_page(&mut self, name: &str) {
        self.apply(WorkspaceCommand::AddPage {
            id: name.to_lowercase(),
            name: name.into(),
        });
    }

    fn show_page(&mut self, name: &str) {
        self.apply(WorkspaceCommand::SelectPage {
            page: name.to_lowercase(),
        });
    }

    /// Adds a widget from the catalog and returns its ID.
    fn add_generator(&mut self) -> String {
        let command = self.pages.builtin_widget_command(WIDGET_KIND).unwrap();
        let before = self.widgets();
        self.apply(command);
        let mut after = self.widgets();
        after.retain(|id| !before.contains(id));
        after.pop().unwrap()
    }

    fn widgets(&self) -> Vec<String> {
        let sources = self.pages.generators();
        sources.iter().map(|s| s.widget.to_owned()).collect()
    }

    fn tx(&self) -> &TxLink {
        &self.measurement.as_ref().unwrap().1
    }

    /// One frame of the desktop for one shown widget, with these clicks.
    /// Returns the message the widget shows.
    fn frame(&mut self, id: &str, actions: Vec<Action>) -> Option<String> {
        let tx = self.measurement.as_ref().map(|(_, tx, _)| tx.clone());
        let snapshot = tx.as_ref().and_then(|tx| tx.interactive_status().1);
        let project = Project::new(&self.project, &self.dbcs);
        let (_, bindings) = self.pages.render_parts();
        let widget = bindings.iter_mut().filter_map(|b| b.generator());
        let (_, widget) = widget.into_iter().find(|(key, _)| *key == id).unwrap();
        let (mut ids, runs) = self.host.attach(snapshot.as_ref());
        if let Some(ids) = ids.as_mut() {
            ids.register(id, &widget.config).unwrap();
        }
        let live = Live {
            ids,
            runs,
            snapshot: snapshot.as_ref(),
            published: &sequences::Published::new(),
            tx: tx.as_ref(),
        };
        widget.message = None;
        widget.execute(id, &project, live, actions, Vec::new(), |_| {});
        widget.message.clone()
    }

    fn act(&mut self, id: &str, action: Action) {
        assert_eq!(self.frame(id, vec![action]), None);
    }

    /// The rows as the table shows them.
    fn rows(&mut self, id: &str) -> Vec<Message> {
        let project = Project::new(&self.project, &self.dbcs);
        let (_, bindings) = self.pages.render_parts();
        let mut widgets = bindings.iter_mut().filter_map(|b| b.generator());
        let (_, widget) = widgets.find(|(key, _)| *key == id).unwrap();
        let rows = widget.config.messages.iter();
        rows.map(|row| host::project_message(row, None, false, project.resolve(row).as_ref()))
            .collect()
    }

    /// Adds a frame with **Use** on; returns the ID of the row.
    fn add(&mut self, id: &str, add: Action, change: impl FnOnce(&mut Draft)) -> String {
        self.act(id, add);
        let row = self.rows(id).pop().unwrap();
        let mut draft = row.draft;
        assert!(!draft.enabled, "a new frame is off");
        draft.enabled = true;
        change(&mut draft);
        self.act(id, Action::Edit(row.id.clone(), draft));
        row.id
    }

    fn add_dbc(&mut self, id: &str, message: &str, change: impl FnOnce(&mut Draft)) -> String {
        let choices = Project::new(&self.project, &self.dbcs).choices();
        let choice = choices.into_iter().find(|c| c.key.message == message);
        self.add(id, Action::AddDbc(choice.unwrap().key), change)
    }

    fn set(&mut self, id: &str, row: &str, signal: &str, value: f64) -> Option<String> {
        let action = Action::SignalValue(row.into(), signal.into(), value);
        self.frame(id, vec![action])
    }

    fn start_measurement(&mut self) {
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let capture = Capture::start(
            Arc::clone(&snapshot),
            self.manager.clone(),
            Arc::new(Mutex::new(PageRequests::default())),
            self.recording.tap(),
            None,
        )
        .unwrap();
        let tx = capture.tx();
        wait_until("readiness", || {
            let (ready, snapshot) = tx.interactive_status();
            ready && snapshot.is_some()
        });
        self.measurement = Some((capture, tx, snapshot));
    }

    /// Returns the final statistics and everything Trace holds.
    fn stop_measurement(&mut self) -> (BusStatsSnapshot, Snapshot) {
        let (mut capture, _, snapshot) = self.measurement.take().unwrap();
        capture.stop();
        wait_until("the end of the measurement", || capture.is_finished());
        let snapshot = snapshot.lock().unwrap().clone();
        (capture.bus_statistics(), snapshot)
    }

    fn start_recording(&mut self) {
        let tap = self.recording.tap();
        wait_until("the time base", || tap.epoch().is_some());
        let budget = self.manager.recorder_budget();
        self.recording.start_recording(budget);
        wait_until("the recording", || {
            let _ = self.recording.tick(true);
            self.recording.is_recording()
        });
    }

    /// Ends the recording and reads all its frames from the disk.
    fn read_recording(&mut self) -> Vec<Observed<CanFrame>> {
        self.recording.stop_recording();
        wait_until("the end of the recording", || {
            let _ = self.recording.tick(true);
            !self.recording.is_active()
        });
        let directory = std::fs::read_dir(self.recordings.path()).unwrap();
        let path = directory.last().unwrap().unwrap().path();
        let mut opened = open_recording(&path, &Default::default(), &Arc::default()).unwrap();
        assert!(opened.warnings.is_empty(), "{:?}", opened.warnings);
        let mut frames = Vec::new();
        while let Some(frame) = opened.source.next_frame().unwrap() {
            frames.push(frame.observed);
        }
        frames
    }

    /// Frames of this ID that Trace shows.
    fn trace(&self, can_id: u32) -> Vec<Observed<CanFrame>> {
        let snapshot = self.measurement.as_ref().unwrap().2.lock().unwrap();
        let rows = snapshot.rows.iter().copied();
        rows.filter(|row| row.value.id().raw() == can_id).collect()
    }

    fn status(&mut self, id: &str, row: &str) -> Option<(MessageState, MessageCounters)> {
        let snapshot = self.tx().interactive_status().1.unwrap();
        let ids = self.host.attach(Some(&snapshot)).0.unwrap();
        let status = ids.status(&snapshot, id, row)?;
        Some((status.state, status.counters))
    }

    fn confirmed(&mut self, id: &str, row: &str) -> u64 {
        self.status(id, row)
            .map_or(0, |(_, c)| c.synthetic_confirmed)
    }

    fn wait_confirmed(&mut self, id: &str, row: &str, count: u64) {
        wait_until("confirmed frames", || self.confirmed(id, row) >= count);
    }

    fn wait_active(&mut self, id: &str, jobs: usize) {
        wait_until("active jobs", || self.active(id) == jobs);
    }

    fn active(&mut self, id: &str) -> usize {
        let snapshot = self.tx().interactive_status().1.unwrap();
        let ids = self.host.attach(Some(&snapshot)).0.unwrap();
        ids.active_jobs(&snapshot, id)
    }
}

fn manual(can_id: u32, payload: &str) -> impl FnOnce(&mut Draft) + use<'_> {
    move |draft| {
        draft.can_id = format!("{can_id:X}");
        draft.payload = payload.into();
    }
}

fn cyclic(draft: &mut Draft, cycle_ms: u64, repetitions: u32) {
    draft.mode = Mode::Cyclic;
    draft.cycle_ms = cycle_ms;
    draft.repetitions = repetitions;
}

/// IG-E2E-01 and 02: a project without pages does nothing, and two widgets of
/// one catalog entry are independent.
#[test]
fn a_new_project_is_empty_and_two_widgets_are_independent() {
    let mut bench = Bench::new();
    assert!(!bench.pages.has_pages());
    assert!(bench.widgets().is_empty());
    bench.start_measurement();
    quiet_time();
    assert!(bench
        .tx()
        .interactive_status()
        .1
        .unwrap()
        .messages
        .is_empty());
    bench.stop_measurement();

    bench.add_page("Test");
    let first = bench.add_generator();
    let second = bench.add_generator();
    assert_ne!(first, second);
    let a = bench.add(&first, Action::AddManual, manual(MANUAL, "01"));
    let b = bench.add(&second, Action::AddManual, manual(MANUAL, "02"));
    assert_ne!(a, b);
    let mut draft = bench.rows(&first)[0].draft.clone();
    draft.payload = "0A 0B".into();
    bench.act(&first, Action::Edit(a, draft));
    assert_eq!(bench.rows(&first)[0].draft.payload, "0A 0B");
    assert_eq!(bench.rows(&second)[0].draft.payload, "02");
}

/// IG-E2E-03, 04, 05 and 07: known bytes reach the bus only after Start, each
/// row sends its own number of frames, and Trace, the statistics and the
/// reopened recording agree on every one of them.
#[test]
fn frames_of_two_widgets_are_the_same_in_trace_statistics_and_recording() {
    let mut bench = Bench::new();
    bench.add_page("Test");
    let first = bench.add_generator();
    let second = bench.add_generator();

    let classic = bench.add(&first, Action::AddManual, |draft| {
        manual(MANUAL, "DE AD")(draft);
        cyclic(draft, 10, 5);
    });
    let signed = bench.add_dbc(&first, "Signed", |_| {});
    bench.set(&first, &signed, "Temp", -12.3);
    bench.set(&first, &signed, "Torque", 4660.0);
    let fd_bytes = "00 11 22 33 44 55 66 77 88 99 AA BB";
    let fd = bench.add(&second, Action::AddManual, |draft| {
        manual(MANUAL_FD, fd_bytes)(draft);
        draft.fd = true;
        draft.brs = true;
    });
    let muxed = bench.add_dbc(&second, "Muxed", |draft| cyclic(draft, 15, 3));
    bench.set(&second, &muxed, "Sel", 1.0);
    bench.set(&second, &muxed, "B", 513.0);
    let expected: [(&str, &str, u32, &[u8], u64); 4] = [
        (&first, &classic, MANUAL, &[0xDE, 0xAD], 5),
        (&first, &signed, 1280, &[0x85, 0xFF, 0x12, 0x34], 1),
        (
            &second,
            &fd,
            MANUAL_FD,
            &[
                0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB,
            ],
            1,
        ),
        (&second, &muxed, 1281, &[1, 1, 2], 3),
    ];

    bench.start_measurement();
    bench.start_recording();
    bench.frame(&first, Vec::new());
    bench.frame(&second, Vec::new());
    quiet_time();
    for (_, _, can_id, _, _) in expected {
        assert!(bench.trace(can_id).is_empty(), "nothing before Start");
    }

    bench.act(&first, Action::Start(vec![classic.clone(), signed.clone()]));
    bench.act(&second, Action::Start(vec![fd.clone(), muxed.clone()]));
    for (widget, row, _, _, count) in expected {
        bench.wait_confirmed(widget, row, count);
    }
    wait_until("Trace", || {
        expected
            .iter()
            .all(|(_, _, can_id, _, count)| bench.trace(*can_id).len() as u64 >= *count)
    });
    quiet_time();
    let snapshot = bench.tx().interactive_status().1.unwrap();
    assert_eq!(snapshot.messages.len(), 4, "one job per started row");

    let traces: Vec<_> = expected.iter().map(|e| bench.trace(e.2)).collect();
    let recorded = bench.read_recording();
    for ((widget, row, can_id, bytes, count), trace) in expected.into_iter().zip(traces) {
        assert_eq!(trace.len() as u64, count, "0x{can_id:X}");
        let (state, counters) = bench.status(widget, row).unwrap();
        assert_eq!(state, MessageState::Completed);
        assert_eq!(
            (counters.requested, counters.synthetic_confirmed),
            (count, count)
        );
        assert_eq!((counters.failed, counters.hardware_confirmed), (0, 0));
        for frame in &trace {
            assert_eq!(frame.value.data(), bytes, "0x{can_id:X}");
            assert_eq!(frame.direction, EventDirection::Tx);
            assert_eq!(frame.timestamp.origin, TimestampOrigin::Synthetic);
        }
        let saved = recorded.iter().filter(|f| f.value.id().raw() == can_id);
        let saved: Vec<_> = saved.copied().collect();
        assert_eq!(saved.len(), trace.len(), "0x{can_id:X} in the recording");
        for (saved, shown) in saved.iter().zip(&trace) {
            assert_eq!((saved.value, saved.channel), (shown.value, shown.channel));
            assert_eq!((saved.direction, saved.id), (shown.direction, shown.id));
            assert_eq!(saved.timestamp, shown.timestamp);
        }
    }

    // The reopened frames decode to the values that were entered.
    let message = &bench.dbcs[0].entry.messages;
    let value = |can_id: u32, name: &str| {
        let frame = recorded.iter().find(|f| f.value.id().raw() == can_id);
        let message = message.iter().find(|m| m.can_id.raw() == can_id).unwrap();
        let signals = message.message.decode(&frame.unwrap().value).unwrap();
        let signal = signals.iter().find(|s| s.signal.name == name);
        signal.map(|s| s.physical)
    };
    assert!((value(1280, "Temp").unwrap() + 12.3).abs() < 1e-9);
    assert_eq!(value(1280, "Torque"), Some(4660.0));
    assert_eq!((value(1281, "A"), value(1281, "B")), (None, Some(513.0)));

    let (statistics, trace) = bench.stop_measurement();
    assert_eq!(trace.rows.len(), trace.retained, "Trace shows every frame");
    for channel in &statistics.channels {
        let sent = trace.rows.iter().filter(|row| {
            row.channel.get() == channel.channel && row.direction == EventDirection::Tx
        });
        assert_eq!(channel.tx_total, sent.count() as u64);
    }
    let sent: u64 = statistics.channels.iter().map(|c| c.tx_total).sum();
    assert!(sent >= 10);
}

/// IG-E2E-03: values the message cannot hold never become other bytes.
#[test]
fn a_value_that_cannot_be_encoded_is_named_and_not_sent() {
    let mut bench = Bench::new();
    bench.add_page("Test");
    let widget = bench.add_generator();
    let row = bench.add_dbc(&widget, "Signed", |_| {});
    bench.start_measurement();
    bench.set(&widget, &row, "Temp", 1e6);
    assert!(bench.rows(&widget)[0].problem.is_some());
    let message = bench.frame(&widget, vec![Action::Start(vec![row.clone()])]);
    assert!(message.is_some());
    assert!(bench.set(&widget, &row, "Temp", f64::NAN).is_some());
    let mut draft = bench.rows(&widget)[0].draft.clone();
    draft.enabled = false;
    bench.set(&widget, &row, "Temp", 1.0);
    bench.act(&widget, Action::Edit(row.clone(), draft));
    let message = bench.frame(&widget, vec![Action::Start(vec![row])]);
    assert!(message.is_some(), "Use is off");
    quiet_time();
    assert!(bench.trace(1280).is_empty());
    bench.stop_measurement();
}

/// IG-E2E-06: an edit reaches the running job as a whole; there is no frame
/// with the first signal new and the last one old, and no second job.
#[test]
fn an_edited_signal_changes_the_running_job_completely() {
    let mut bench = Bench::new();
    bench.add_page("Test");
    let widget = bench.add_generator();
    let other = bench.add_generator();
    let row = bench.add_dbc(&widget, "Fast", |draft| cyclic(draft, 5, 0));
    bench.set(&widget, &row, "First", 1.0);
    bench.set(&widget, &row, "Last", 1.0);
    let steady = bench.add(&other, Action::AddManual, |draft| {
        manual(MANUAL, "77")(draft);
        cyclic(draft, 5, 0);
    });
    bench.start_measurement();
    bench.start_recording();
    bench.frame(&widget, Vec::new());
    bench.act(&widget, Action::Start(vec![row.clone()]));
    bench.act(&other, Action::Start(vec![steady.clone()]));
    bench.wait_confirmed(&widget, &row, 5);
    let run = |bench: &Bench| {
        let snapshot = bench.tx().interactive_status().1.unwrap();
        let ids = bench.host.ids.as_ref().unwrap();
        ids.status(&snapshot, &widget, &row).unwrap().run
    };
    let before = run(&bench);
    for value in 2..=20_u32 {
        let value = f64::from(value);
        let set = |name: &str| Action::SignalValue(row.clone(), name.into(), value);
        assert_eq!(bench.frame(&widget, vec![set("First"), set("Last")]), None);
        std::thread::sleep(Duration::from_millis(7));
    }
    // The desktop goes on drawing, so the newest value always arrives.
    wait_until("the last value", || {
        bench.frame(&widget, Vec::new());
        let frame = bench.trace(1282).pop();
        frame.is_some_and(|frame| frame.value.data()[0] == 20)
    });
    // A value that does not fit is named; the last good one keeps running.
    bench.set(&widget, &row, "Last", 1e9);
    assert!(bench.rows(&widget)[0].problem.is_some());
    let sent = bench.confirmed(&widget, &row);
    bench.wait_confirmed(&widget, &row, sent + 10);
    assert_eq!(run(&bench), before, "the same job");
    let steady_sent = bench.confirmed(&other, &steady);
    bench.wait_confirmed(&other, &steady, steady_sent + 3);

    let recorded = bench.read_recording();
    let values: Vec<_> = recorded
        .iter()
        .filter(|frame| frame.value.id().raw() == 1282)
        .map(|frame| {
            let data = frame.value.data();
            assert_eq!(data[..2], data[10..], "one revision per frame");
            u16::from_le_bytes([data[0], data[1]])
        })
        .collect();
    assert!(values.is_sorted(), "{values:?}");
    assert_eq!((values[0], *values.last().unwrap()), (1, 20));
    let mut steady = recorded.iter().filter(|f| f.value.id().raw() == MANUAL);
    assert!(steady.all(|frame| frame.value.data() == [0x77]));
    bench.stop_measurement();
}

/// IG-E2E-08: pages, minimizing and duplicating start and stop nothing; only
/// removing a widget stops its frames.
#[test]
fn the_workspace_neither_starts_nor_stops_frames_until_a_widget_is_removed() {
    let mut bench = Bench::new();
    bench.add_page("Test");
    let first = bench.add_generator();
    let second = bench.add_generator();
    bench.add_page("Other");
    bench.show_page("Test");
    let mut rows = Vec::new();
    for (widget, can_id) in [(&first, MANUAL), (&second, MANUAL_FD)] {
        rows.push(bench.add(widget, Action::AddManual, |draft| {
            manual(can_id, "01")(draft);
            cyclic(draft, 5, 0);
        }));
    }
    bench.start_measurement();
    bench.act(&first, Action::Start(vec![rows[0].clone()]));
    bench.act(&second, Action::Start(vec![rows[1].clone()]));
    bench.wait_active(&first, 1);
    bench.wait_active(&second, 1);
    let jobs = |bench: &Bench| {
        let snapshot = bench.tx().interactive_status().1.unwrap();
        let runs = snapshot.messages.values().map(|status| status.run);
        runs.collect::<Vec<_>>()
    };
    let started = jobs(&bench);

    let minimize = WorkspaceCommand::MinimizeWidget {
        widget: first.clone(),
    };
    let steps: [&dyn Fn(&mut Bench); 4] = [
        &|bench| bench.apply(minimize.clone()),
        &|bench| bench.show_page("Other"),
        &|bench| bench.show_page("Test"),
        &|bench| {
            bench.change_pages(|pages| pages.restore_widget(&first));
        },
    ];
    for step in steps {
        step(&mut bench);
        bench.settle();
        let sent = [
            bench.confirmed(&first, &rows[0]),
            bench.confirmed(&second, &rows[1]),
        ];
        bench.wait_confirmed(&first, &rows[0], sent[0] + 3);
        bench.wait_confirmed(&second, &rows[1], sent[1] + 3);
        assert_eq!(jobs(&bench), started);
    }

    let before = bench.widgets();
    bench.change_pages(|pages| pages.duplicate_widget(&first));
    let copy = bench.widgets().into_iter().find(|id| !before.contains(id));
    let copy = copy.unwrap();
    bench.frame(&copy, Vec::new());
    bench.settle();
    assert_eq!(bench.active(&copy), 0, "a copy sends nothing");
    assert_eq!(jobs(&bench), started);

    bench.apply(WorkspaceCommand::RemoveWidget {
        widget: first.clone(),
    });
    bench.settle();
    bench.wait_active(&first, 0);
    let sent = bench.confirmed(&second, &rows[1]);
    bench.wait_confirmed(&second, &rows[1], sent + 3);
    assert_eq!(bench.active(&second), 1);
    bench.stop_measurement();
}

impl Bench {
    /// What the desktop does in every frame after drawing.
    fn settle(&mut self) {
        let tx = self.tx().clone();
        let pages = &self.pages;
        self.host
            .stop_removed(Some(&tx), |widget| pages.contains_widget(widget));
    }
}

/// IG-E2E-09: Stop all reaches widgets that are not shown and leaves the
/// measurement ready; the end of the measurement ends all starts.
#[test]
fn stop_all_reaches_hidden_widgets_and_only_a_new_start_sends_again() {
    let mut bench = Bench::new();
    bench.add_page("Test");
    let widget = bench.add_generator();
    bench.add_page("Other");
    bench.show_page("Test");
    let row = bench.add(&widget, Action::AddManual, |draft| {
        manual(MANUAL, "01")(draft);
        cyclic(draft, 5, 0);
    });
    // Still waiting for its first frame when everything is stopped.
    let waiting = bench.add(&widget, Action::AddManual, |draft| {
        manual(MANUAL_FD, "02")(draft);
        cyclic(draft, 5, 0);
        draft.delay_ms = 3_000;
    });
    bench.start_measurement();
    let both = Action::Start(vec![row.clone(), waiting.clone()]);
    bench.act(&widget, both);
    bench.wait_active(&widget, 2);
    bench.wait_confirmed(&widget, &row, 3);
    bench.show_page("Other");
    bench.tx().request_stop_all();
    bench.wait_active(&widget, 0);
    let sent = bench.confirmed(&widget, &row);
    quiet_time();
    assert_eq!(bench.confirmed(&widget, &row), sent);
    assert!(bench.trace(MANUAL_FD).is_empty());

    bench.show_page("Test");
    bench.frame(&widget, Vec::new());
    quiet_time();
    assert_eq!(bench.active(&widget), 0, "drawing starts nothing");
    bench.act(&widget, Action::Start(vec![row.clone()]));
    bench.wait_active(&widget, 1);

    let old = bench.tx().clone();
    let generation = old.interactive_status().1.unwrap().generation;
    bench.stop_measurement();
    let (ready, closed) = old.interactive_status();
    assert!(!ready);
    assert!(closed.is_none_or(|snapshot| snapshot.closed));
    bench.start_measurement();
    let snapshot = bench.tx().interactive_status().1.unwrap();
    assert_ne!(snapshot.generation, generation);
    bench.frame(&widget, Vec::new());
    quiet_time();
    assert!(bench.trace(MANUAL).is_empty(), "no start is carried over");
    assert_eq!(bench.active(&widget), 0);
    bench.stop_measurement();
}

/// IG-E2E-10: a reopened project has the same rows and sends nothing, and a
/// DBC that is missing or changed blocks a row until it is repaired.
#[test]
fn a_reopened_project_keeps_its_rows_and_sends_nothing() {
    let mut bench = Bench::new();
    bench.add_page("Test");
    let widget = bench.add_generator();
    let row = bench.add_dbc(&widget, "Signed", |draft| cyclic(draft, 5, 0));
    bench.set(&widget, &row, "Temp", -1.0);
    bench.add(&widget, Action::AddManual, |draft| {
        manual(MANUAL, "01")(draft);
        cyclic(draft, 5, 0);
    });
    bench.capture();
    bench.start_measurement();
    bench.act(&widget, Action::Start(vec![row.clone()]));
    bench.wait_active(&widget, 1);
    bench.stop_measurement();
    let config = bench.saved_config(&widget);

    let mut bench = bench.reopen();
    assert_eq!(bench.widgets(), std::slice::from_ref(&widget));
    assert_eq!(bench.saved_config(&widget), config);
    let page = bench.directory.path().join("canexus/pages/test");
    let text = || -> std::collections::BTreeMap<_, _> {
        let files = std::fs::read_dir(&page).unwrap();
        files
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), std::fs::read_to_string(path).unwrap()))
            .collect()
    };
    let before = text();
    bench.capture();
    bench.files.save(Some(bench.pages.model())).unwrap();
    assert_eq!(text(), before, "no-op save");

    bench.start_measurement();
    bench.frame(&widget, Vec::new());
    quiet_time();
    assert!(bench.trace(1280).is_empty() && bench.trace(MANUAL).is_empty());

    let start = || vec![Action::Start(vec![row.clone()])];
    let good = std::mem::take(&mut bench.dbcs);
    assert!(bench.rows(&widget)[0].problem.is_some());
    assert!(bench.frame(&widget, start()).is_some(), "missing DBC");
    bench.load_dbc(&DBC.replace("(0.1,0)", "(0.2,0)"));
    assert!(bench.rows(&widget)[0].dbc_changed);
    assert!(bench.frame(&widget, start()).is_some(), "changed DBC");
    quiet_time();
    assert!(bench.trace(1280).is_empty());
    bench.dbcs = good;
    assert_eq!(bench.frame(&widget, start()), None);
    bench.wait_confirmed(&widget, &row, 1);
    bench.stop_measurement();
}

impl Bench {
    fn saved_config(&self, id: &str) -> String {
        let pages = self.pages.model().pages().iter();
        let mut widgets = pages.flat_map(|page| &page.widgets);
        let widget = widgets.find(|widget| widget.id == id).unwrap();
        widget.configuration.clone()
    }
}

/// IG-E2E-11: a full command queue cannot keep a frame on the bus, and a
/// withdrawn permission ends a running frame for good.
#[test]
fn a_full_queue_or_a_withdrawn_permission_stops_frames_without_a_restart() {
    let mut bench = Bench::new();
    bench.add_page("Test");
    let widget = bench.add_generator();
    let row = bench.add(&widget, Action::AddManual, |draft| {
        manual(MANUAL, "01")(draft);
        cyclic(draft, 5, 0);
    });
    let start = || Action::Start(vec![row.clone()]);
    bench.start_measurement();
    bench.act(&widget, start());
    bench.wait_active(&widget, 1);
    let tx = bench.tx().clone();
    while tx.send(TxCommand::Stop(RowId::MAX)).is_ok() {}
    // Refused or not, the stop takes effect.
    bench.frame(&widget, vec![Action::Stop(vec![row.clone()])]);
    bench.wait_active(&widget, 0);
    let sent = bench.confirmed(&widget, &row);
    quiet_time();
    assert_eq!(bench.confirmed(&widget, &row), sent);

    bench.act(&widget, start());
    bench.wait_active(&widget, 1);
    tx.request_disarm();
    bench.wait_active(&widget, 0);
    let sent = bench.confirmed(&widget, &row);
    bench.frame(&widget, Vec::new());
    bench.frame(&widget, vec![start()]);
    quiet_time();
    bench.frame(&widget, Vec::new());
    assert_eq!(bench.confirmed(&widget, &row), sent);
    assert_eq!(bench.active(&widget), 0);
    bench.stop_measurement();
}
