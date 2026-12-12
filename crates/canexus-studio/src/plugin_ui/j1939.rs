//! Built-in J1939 desktop view. The optional protocol consumer runs on a
//! separate worker and borrows only the existing authorized capture service.

mod timeline;
mod workbench;

use crate::{capture::J1939_QUEUE_BATCHES, service_link::LiveService};
use canexus_core::{
    app_service::{AppService, ErrorKind, Permission, Scope},
    event::ChannelId,
    plugin_host::{
        capture::Poll, Host, Limits, Requirement, CONTRACT_VERSION, MAX_CLIENT_LIFETIME,
    },
    protocol_plugin::j1939::{
        diagnostics::Snapshot,
        live::{Live, Report, Sink, MANIFEST},
        Claim, Config, Dtc, Message, Monitor, Name,
    },
    session::provider::StartedProvider,
    SourceId,
};
use canexus_studio::design_system::components::{self as ds, ButtonKind, ChromeKind, StatusKind};
use eframe::egui;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use workbench::Preferences;

#[derive(Clone)]
struct List {
    sequence: u64,
    name: Option<Name>,
    uncertain: bool,
    lamps: u8,
    flash: u8,
    dtcs: Arc<[Dtc]>,
}

impl List {
    fn from_snapshot(snapshot: &Snapshot, previous: Option<&Self>) -> Self {
        let sequence = snapshot.last.id.sequence;
        let dtcs = previous
            .filter(|list| list.sequence == sequence)
            .map_or_else(|| Arc::from(snapshot.dtcs()), |list| list.dtcs.clone());
        Self {
            sequence,
            name: snapshot.name,
            uncertain: snapshot.uncertain,
            lamps: snapshot.lamps,
            flash: snapshot.flash,
            dtcs,
        }
    }
}

#[derive(Clone, Default)]
struct Row {
    claim: Option<Claim>,
    active: Option<List>,
    previous: Option<List>,
}

#[derive(Clone, Default)]
struct View {
    rows: BTreeMap<u8, Row>,
    messages: u64,
    malformed: u64,
    dropped: u64,
    fenced: u64,
    gaps: u64,
    pending: usize,
    expired: u64,
    traffic: workbench::Traffic,
    cannot_claim: Option<Claim>,
    timeline: timeline::Timeline,
}

type SharedView = Arc<Mutex<Arc<View>>>;

struct ViewSink {
    output: SharedView,
    view: View,
    changed: bool,
    last_publish: Instant,
    journal: timeline::Journal,
}

impl ViewSink {
    fn new(output: SharedView) -> Self {
        Self {
            output,
            view: View::default(),
            changed: true,
            last_publish: Instant::now(),
            journal: timeline::Journal::default(),
        }
    }

    fn publish(&mut self, monitor: &Monitor) {
        let mut rows = BTreeMap::<u8, Row>::new();
        for (address, claim) in monitor.claims() {
            rows.entry(address).or_default().claim = Some(claim);
        }
        for (address, ecu) in monitor.diagnostics().ecus() {
            let previous = self.view.rows.get(&address);
            let row = rows.entry(address).or_default();
            row.active = ecu.active.as_ref().map(|list| {
                List::from_snapshot(list, previous.and_then(|row| row.active.as_ref()))
            });
            row.previous = ecu.previously_active.as_ref().map(|list| {
                List::from_snapshot(list, previous.and_then(|row| row.previous.as_ref()))
            });
        }
        self.view.rows = rows;
        self.view.cannot_claim = monitor.last_cannot_claim();
        self.changed = false;
        self.last_publish = Instant::now();
        *self.output.lock().expect("J1939 view") = Arc::new(self.view.clone());
    }
}

impl Sink for ViewSink {
    fn observed(&mut self, message: &Message<'_>, monitor: &Monitor) {
        self.changed |= self
            .journal
            .observe(&mut self.view.timeline, message, monitor);
        self.view.traffic.observe(message);
        if matches!(message.pgn.raw(), 0xee00 | 0xfeca | 0xfecb) {
            self.changed = true;
        }
    }

    fn loss(&mut self, sequence: u64) {
        self.journal.loss(&mut self.view.timeline, sequence);
        self.changed = true;
    }

    fn malformed(&mut self, sequence: u64) {
        self.journal.malformed(&mut self.view.timeline, sequence);
        self.changed = true;
    }

    fn batch(&mut self, monitor: &Monitor, report: Report) {
        self.view.messages = self.view.messages.saturating_add(report.messages as u64);
        self.view.malformed = self.view.malformed.saturating_add(report.malformed as u64);
        self.view.dropped = self.view.dropped.saturating_add(report.dropped);
        self.view.fenced = self.view.fenced.saturating_add(report.fenced as u64);
        self.view.gaps = self.view.gaps.saturating_add(report.gaps as u64);
        self.changed |= report.malformed != 0
            || report.dropped != 0
            || report.gaps != 0
            || self.view.pending != monitor.pending()
            || self.view.expired != monitor.expired_total();
        self.view.pending = monitor.pending();
        self.view.expired = monitor.expired_total();
        // Changes to diagnostic evidence publish immediately; ordinary traffic
        // only updates counters at a bounded display rate. DTC arrays are shared.
        if self.changed || self.last_publish.elapsed() >= Duration::from_millis(100) {
            self.publish(monitor);
        }
    }

    fn closed(&mut self, _: &Monitor) {
        // Never show a previous generation as live after detach or revoke.
        *self.output.lock().expect("J1939 view") = Arc::new(View::default());
    }
}

fn producer_rejections(
    service: &AppService,
    live: &LiveService,
    source: SourceId,
) -> Result<u64, String> {
    let Some(StartedProvider::Can(capture)) = service.capture(live.session) else {
        return Err("CAN capture ended or transport is not CAN".into());
    };
    capture
        .status()
        .sources
        .iter()
        .find(|status| status.source == source)
        .map(|status| {
            status
                .ingest
                .rejected_events
                .saturating_add(status.payload_rejections)
        })
        .ok_or_else(|| "Source is not part of this capture session".into())
}

fn with_service<T>(
    live: &LiveService,
    stop: &AtomicBool,
    mut call: impl FnMut(&mut AppService) -> Result<T, String>,
) -> Result<T, String> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Err("Monitor stopped".into());
        }
        match live.with(&mut call) {
            Ok(result) => return result,
            Err(ErrorKind::Unavailable) => thread::sleep(Duration::from_millis(2)),
            Err(error) => return Err(format!("Capture service: {error:?}")),
        }
    }
}

fn worker(
    mut live: LiveService,
    config: Config,
    stop: Arc<AtomicBool>,
    output: SharedView,
    ready: Arc<AtomicBool>,
) -> Result<(), String> {
    let mut host = Host::new(live.project, Limits::default()).map_err(|e| format!("{e:?}"))?;
    let session = live.session;
    let sink_output = output.clone();
    host.register(MANIFEST, move || {
        Live::new(session, config, ViewSink::new(sink_output.clone()))
            .map_err(|_| canexus_core::plugin_host::Fault(1))
    })
    .map_err(|e| format!("{e:?}"))?;
    host.set_enabled(MANIFEST.id, true)
        .map_err(|e| format!("{e:?}"))?;
    let instance = host
        .open_measurement(
            &mut live,
            session,
            Requirement {
                id: MANIFEST.id,
                minimum: MANIFEST.version,
                maximum_exclusive: None,
            },
            CONTRACT_VERSION,
            MAX_CLIENT_LIFETIME,
        )
        .map_err(|e| format!("{e:?}"))?;
    let result = (|| {
        let (feed, baseline) = with_service(&live, &stop, |service| {
            let baseline = producer_rejections(service, &live, config.source)?;
            host.grant(
                service,
                instance,
                Scope::Session(session),
                Permission::ReceiveCapture(config.source),
            )
            .map_err(|e| format!("{e:?}"))?;
            let feed = host
                .subscribe_capture(
                    service,
                    instance,
                    session,
                    config.source,
                    J1939_QUEUE_BATCHES,
                )
                .map_err(|e| format!("Cannot subscribe: {e:?}"))?;
            Ok((feed, baseline))
        })?;
        ready.store(true, Ordering::Release);
        while !stop.load(Ordering::Acquire) {
            // The only callback under the short service lock is the trusted
            // built-in J1939 decoder. It has no service or GUI callback access.
            let poll = with_service(&live, &stop, |service| {
                if producer_rejections(service, &live, config.source)? != baseline {
                    return Err("Producer loss: reactivate monitor for fresh evidence".into());
                }
                let poll = host
                    .poll_capture(service, instance, feed)
                    .map_err(|e| format!("Capture feed: {e:?}"))?;
                let status = host
                    .capture_status(instance, feed)
                    .map_err(|e| format!("{e:?}"))?;
                let reported = output.lock().expect("J1939 view").dropped;
                if status.delivery.dropped_events != reported {
                    // Loss after the callback snapshot (or while the queue is
                    // empty) is not yet reflected in the protocol inventory.
                    return Err("Unobserved subscriber loss: reactivate monitor".into());
                }
                if producer_rejections(service, &live, config.source)? != baseline {
                    return Err("Producer loss: reactivate monitor for fresh evidence".into());
                }
                Ok(poll)
            })?;
            if poll == Poll::Empty {
                thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(())
    })();
    let closed = host
        .close(&mut live, instance)
        .map_err(|e| format!("{e:?}"));
    result.and(closed)
}

struct Job {
    live: LiveService,
    stop: Arc<AtomicBool>,
    output: SharedView,
    ready: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(), String>>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

pub(super) struct Panel {
    open: bool,
    source: String,
    channel: String,
    preferences: Preferences,
    job: Option<Job>,
    retiring: bool,
    view: Arc<View>,
    notice: String,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            open: false,
            source: "1".into(),
            channel: "0".into(),
            preferences: Preferences::default(),
            job: None,
            retiring: false,
            view: Arc::new(View::default()),
            notice: "Select a J1939 capture route explicitly.".into(),
        }
    }
}

impl Panel {
    pub(super) fn open(&mut self) {
        self.open = true;
    }

    pub(super) fn retire(&mut self) {
        if let Some(job) = &self.job {
            job.stop.store(true, Ordering::Release);
            self.retiring = true;
        }
        self.view = Arc::new(View::default());
        self.preferences.clear_selection();
        self.notice = "Monitor stopped; activate on the current capture.".into();
    }

    fn start(&mut self, live: LiveService) {
        if self.job.is_some() {
            return;
        }
        let (Ok(source), Ok(channel)) = (self.source.parse::<u64>(), self.channel.parse::<u32>())
        else {
            self.notice = "Enter numeric source and channel IDs.".into();
            return;
        };
        let config = Config {
            source: SourceId::new(source),
            channel: ChannelId::new(channel),
            max_transfers: 32,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let output = Arc::new(Mutex::new(Arc::new(View::default())));
        let (worker_live, worker_stop, worker_output) =
            (live.clone(), stop.clone(), output.clone());
        let ready = Arc::new(AtomicBool::new(false));
        let worker_ready = ready.clone();
        match thread::Builder::new()
            .name("canexus-j1939-monitor".into())
            .spawn(move || {
                worker(
                    worker_live,
                    config,
                    worker_stop,
                    worker_output,
                    worker_ready,
                )
            }) {
            Ok(thread) => {
                self.job = Some(Job {
                    live,
                    stop,
                    output,
                    ready,
                    thread: Some(thread),
                });
                self.retiring = false;
                self.preferences.clear_selection();
                self.notice = "Opening authorized capture subscription…".into();
            }
            Err(error) => self.notice = format!("Cannot start monitor: {error}"),
        }
    }

    pub(super) fn poll(&mut self, ctx: &egui::Context, live: Option<LiveService>) {
        if let Some(job) = &self.job {
            if !live.is_some_and(|live| live.same_session(&job.live) && live.is_alive()) {
                self.retire();
            }
        }
        if let Some(job) = &self.job {
            if job.thread.as_ref().is_some_and(JoinHandle::is_finished) {
                let mut job = self.job.take().expect("finished job");
                let result = job.thread.take().expect("worker thread").join();
                self.retiring = false;
                self.view = Arc::new(View::default());
                self.preferences.clear_selection();
                self.notice = match result {
                    Ok(Ok(())) => "Monitor ended; activate again to resume.".into(),
                    Ok(Err(error)) => error,
                    Err(_) => "J1939 worker failed; activate again to resume.".into(),
                };
            } else {
                if !self.retiring {
                    if job.ready.load(Ordering::Acquire) {
                        self.notice = "Monitoring selected route; observations only.".into();
                    }
                    if let Ok(view) = job.output.try_lock() {
                        self.view = view.clone();
                    }
                }
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    pub(super) fn window(&mut self, ctx: &egui::Context, live: Option<LiveService>) {
        if !self.open {
            return;
        }
        let mut open = self.open;
        egui::Window::new("J1939 Network & Diagnostics")
            .open(&mut open)
            .default_width(960.0)
            .default_height(650.0)
            .show(ctx, |ui| self.render(ui, live));
        self.open = open;
        if !open {
            self.retire();
        }
    }

    fn render(&mut self, ui: &mut egui::Ui, live: Option<LiveService>) {
        let capture_available = live.is_some();
        let route_valid = self.source.parse::<u64>().is_ok() && self.channel.parse::<u32>().is_ok();
        let running = self
            .job
            .as_ref()
            .is_some_and(|job| job.ready.load(Ordering::Acquire) && !self.retiring);
        let status = if self.retiring {
            "Stopping"
        } else if running {
            "Monitoring"
        } else if self.job.is_some() {
            "Connecting"
        } else if live.is_some() {
            "Ready to connect"
        } else {
            "No capture"
        };
        ds::chrome(ui, ChromeKind::WidgetToolbar, |ui| {
            let kind = if running {
                StatusKind::Success
            } else if self.job.is_some() {
                StatusKind::Info
            } else {
                StatusKind::Neutral
            };
            ds::status(ui, kind, status);
            ui.label("Read-only · J1939-21 · selected route");
        });
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(self.job.is_none(), |ui| {
                let source_invalid = self.source.parse::<u64>().is_err();
                let channel_invalid = self.channel.parse::<u32>().is_err();
                ds::text_field(
                    ui,
                    "Source ID",
                    egui::TextEdit::singleline(&mut self.source)
                        .char_limit(20)
                        .desired_width(90.0),
                    source_invalid,
                );
                ds::text_field(
                    ui,
                    "Channel ID",
                    egui::TextEdit::singleline(&mut self.channel)
                        .char_limit(10)
                        .desired_width(60.0),
                    channel_invalid,
                );
                if ds::button(
                    ui,
                    ButtonKind::Primary,
                    "Connect",
                    live.is_some() && route_valid,
                )
                .on_hover_text("Subscribe to the selected CAN capture without transmitting")
                .clicked()
                {
                    if let Some(live) = live {
                        self.start(live);
                    }
                }
            });
            if ds::button(
                ui,
                ButtonKind::Secondary,
                "Disconnect",
                self.job.is_some() && !self.retiring,
            )
            .clicked()
            {
                self.retire();
            }
        });
        if !route_valid {
            ds::status(
                ui,
                StatusKind::Error,
                "Enter a decimal source ID and channel ID.",
            );
        } else if !capture_available && self.job.is_none() {
            ds::empty_state(
                ui,
                "Start a CAN measurement, then connect to its J1939 route.",
            );
        }
        ui.label(&self.notice);
        ui.separator();
        let view = Arc::clone(&self.view);
        self.preferences.render(ui, &view, running);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service_link::SharedService;
    use canexus_core::{
        app_service::{Command, Origin, Reply, SERVICE_VERSION},
        can::{CanFrame, CanFrameFlags, CanId},
        event::{EventDirection, Observed, RawEventId},
        ingest::{BatchBudget, IngestConfig},
        session::{
            provider::{CaptureProviders, ProviderId},
            FlushClock, SessionConfig,
        },
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
    };

    const SOURCE: SourceId = SourceId::new(1);

    pub(super) fn event(sequence: u64, id: u32, bytes: &[u8]) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SOURCE,
                sequence,
            },
            channel: ChannelId::new(0),
            direction: EventDirection::Rx,
            timestamp: EventTimestamp::new(
                sequence * 50_000_000,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            value: CanFrame::new(
                CanId::extended(id).unwrap(),
                CanFrameFlags::CLASSIC,
                bytes.len() as u8,
                bytes,
            )
            .unwrap(),
        }
    }

    fn wait(mut ready: impl FnMut() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !ready() {
            assert!(Instant::now() < until, "J1939 worker did not respond");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn diagnostic_view_reuses_unchanged_dtc_array_and_marks_loss() {
        let output = Arc::new(Mutex::new(Arc::new(View::default())));
        let mut sink = ViewSink::new(output.clone());
        let mut monitor = Monitor::new(Config {
            source: SOURCE,
            channel: ChannelId::new(0),
            max_transfers: 2,
        })
        .unwrap();
        let claim = event(0, 0x18eeff01, &42_u64.to_le_bytes());
        let dm1 = event(1, 0x18feca01, &[0, 0xff, 1, 0, 3, 1, 0xff, 0xff]);
        monitor.observe(&claim, Duration::ZERO).unwrap();
        monitor.observe(&dm1, Duration::from_millis(50)).unwrap();
        sink.publish(&monitor);
        let first = output.lock().unwrap().clone();
        let first = first.rows[&1].active.as_ref().unwrap();
        monitor.note_loss_through(2);
        sink.batch(
            &monitor,
            Report {
                dropped: 1,
                ..Report::default()
            },
        );
        let second = output.lock().unwrap().clone();
        let second = second.rows[&1].active.as_ref().unwrap();
        assert!(Arc::ptr_eq(&first.dtcs, &second.dtcs));
        assert!(second.uncertain);
        assert!(!first.uncertain);
        assert_eq!(second.name, Some(Name(42)));
        sink.closed(&monitor);
        assert!(output.lock().unwrap().rows.is_empty());
    }

    #[test]
    fn desktop_worker_coexists_with_trace_and_retires_on_capture_change() {
        let mut service = AppService::new(
            CaptureProviders::new(false),
            SessionConfig {
                ingest: IngestConfig::new(1, 32, 2).unwrap(),
                flush_after: Duration::from_millis(10),
                stop_grace: Duration::ZERO,
                clock: FlushClock::Manual,
            },
            BatchBudget::new(64 * 1024),
        );
        let project = service.open_project(&[SOURCE]).unwrap();
        let client = service
            .connect(
                project,
                Origin::Gui,
                Instant::now() + Duration::from_secs(60),
            )
            .unwrap();
        service
            .grant(
                client,
                Scope::Project(project),
                Permission::StartCapture(ProviderId::VirtualCan),
            )
            .unwrap();
        let Reply::Started(session) = service
            .dispatch(
                client,
                SERVICE_VERSION,
                Command::StartCapture {
                    project,
                    provider: ProviderId::VirtualCan,
                },
            )
            .unwrap()
        else {
            panic!("expected virtual capture");
        };
        let Some(StartedProvider::Can(capture)) = service.capture(session) else {
            panic!("expected CAN capture");
        };
        let trace = capture.subscribe(SOURCE, 4).unwrap();
        let input = capture.input();
        let shared = SharedService::new(service);
        let live = LiveService::new(&shared, project, session, None);
        let ctx = egui::Context::default();
        let mut panel = Panel::default();
        panel.start(live.clone());
        wait(|| {
            let service = shared.lock();
            let Some(StartedProvider::Can(capture)) = service.capture(session) else {
                return false;
            };
            capture.status().subscriptions.len() == 2
        });
        for event in [
            event(0, 0x18eeff01, &42_u64.to_le_bytes()),
            event(1, 0x18feca01, &[0, 0xff, 1, 0, 3, 1, 0xff, 0xff]),
        ] {
            input.submit(session.generation(), event).unwrap();
            let delivery = trace.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(delivery.batch.events()[0].id, event.id);
        }
        wait(|| {
            panel.poll(&ctx, Some(live.clone()));
            panel
                .view
                .rows
                .get(&1)
                .is_some_and(|row| row.active.is_some())
        });
        assert_eq!(panel.view.rows[&1].active.as_ref().unwrap().dtcs[0].spn, 1);
        assert_eq!(panel.view.timeline.len(), 1);
        // Project/capture replacement must clear old evidence before the
        // worker finishes and must never implicitly reactivate it.
        panel.poll(&ctx, None);
        assert!(panel.view.rows.is_empty());
        wait(|| {
            panel.poll(&ctx, None);
            panel.job.is_none()
        });
        let mut service = shared.lock();
        let Some(StartedProvider::Can(capture)) = service.capture(session) else {
            panic!("expected CAN capture");
        };
        assert_eq!(capture.status().subscriptions.len(), 1);
        service.stop_capture(session).unwrap();
    }
}
