//! Numeric ODX fields share a single, explicitly armed 0x22 read per DID.
//! No scheduler or authorization state is serialized.
use super::*;
use crate::{
    project_ui::ProjectUi,
    signal_store::SignalHub,
    signals::{self, SignalWorkspace},
};
use canexus_core::{measurement::UdsSignalKey as Key, uds::Request};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub(super) const RATES: [u64; 3] = [100, 500, 1000];

#[derive(Default)]
pub(super) struct Sampling {
    session: Option<(u64, u64, u64, String)>,
    running: BTreeMap<u16, Read>,
    pending: Option<u16>,
    prompt: Option<(Key, u64)>,
    notice: Option<String>,
    search: Option<(u64, String, Vec<usize>)>,
}

struct Read {
    row: usize,
    // The catalog revision is pinned by the armed session. Never reparse
    // field identities on each repaint.
    fields: Vec<Key>,
    active: Vec<usize>,
    next: Instant,
    interval: Duration,
}

impl Sampling {
    pub(super) fn idle(&self) -> bool {
        self.pending.is_none()
    }

    fn stop(&mut self, did: u16, hub: &SignalHub) {
        if let Some(read) = self.running.remove(&did) {
            if let Some((epoch, ..)) = self.session {
                hub.submit_uds_response(
                    epoch,
                    read.active.iter().map(|&i| (read.fields[i].clone(), None)),
                );
            }
        }
        if self.pending == Some(did) {
            self.pending = None;
        }
    }

    fn due(&self, now: Instant) -> Option<u16> {
        self.running
            .iter()
            .filter(|(_, r)| r.next <= now)
            .min_by_key(|(_, r)| r.next)
            .map(|(&did, _)| did)
    }
}

impl parameters::Browser {
    fn resolve(&self, key: &Key) -> Option<usize> {
        if self.ecu != key.ecu || self.loading() {
            return None;
        }
        let mut matches = self.catalog.rows.iter().enumerate().filter(|(_, row)| {
            row.did == key.did
                && row.source == key.source
                && row.layout.as_ref().is_ok_and(|layout| {
                    layout
                        .keys(&self.ecu, &row.source, row.did)
                        .any(|k| k == *key)
                })
        });
        let (index, _) = matches.next()?;
        matches.next().is_none().then_some(index)
    }
}

impl DiagnosticsPanel {
    pub(crate) fn explorer(
        &mut self,
        ui: &mut egui::Ui,
        project: &mut ProjectUi,
        search: &str,
    ) -> usize {
        self.parameters.poll(ui);
        let browser = &self.parameters;
        if browser.catalog.rows.is_empty() {
            components::tree_branch(ui, "signals-uds", "UDS · ODX / PDX", |ui| {
                self.show_odx(ui, project)
            });
            return 0;
        }
        let cache = &mut self.sampling.search;
        if cache
            .as_ref()
            .is_none_or(|(rev, term, _)| *rev != browser.revision || term != search)
        {
            *cache = Some((browser.revision, search.into(), browser.find(search)));
        }
        let hits = &self.sampling.search.as_ref().unwrap().2;
        if hits.is_empty() {
            return 0;
        }
        let label = format!("UDS · {} · {} DIDs", browser.ecu, hits.len());
        let mut selected = None;
        let response = egui::CollapsingHeader::new(label)
            .id_salt(("signals-uds", search.is_empty()))
            .default_open(!search.is_empty())
            .show(ui, |ui| {
                let height = ui.spacing().interact_size.y;
                egui::ScrollArea::vertical()
                    .id_salt("uds-results")
                    .max_height(120.)
                    .show_rows(ui, height, hits.len(), |ui, range| {
                        for &index in &hits[range] {
                            let row = &browser.catalog.rows[index];
                            if ui
                                .selectable_label(
                                    browser.selected == Some(index),
                                    format!("0x{:04X} · {}", row.did, row.name),
                                )
                                .on_hover_text(&row.source)
                                .clicked()
                            {
                                selected = Some(index);
                            }
                        }
                    });
            });
        let count = hits.len();
        let show = response.body_returned.is_some()
            && selected
                .or(browser.selected)
                .is_some_and(|index| hits.binary_search(&index).is_ok());
        if let Some(index) = selected {
            self.parameters.selected = Some(index);
            self.prepare(Service::ReadDid);
            self.form.did = format!("{:04X}", self.parameters.catalog.rows[index].did);
        }
        if show {
            egui::ScrollArea::vertical()
                .id_salt("uds-fields")
                .max_height(160.)
                .show(ui, |ui| self.odx_fields(ui));
        }
        count
    }

    pub(crate) fn show_odx(&mut self, ui: &mut egui::Ui, project: &mut ProjectUi) {
        self.profiles.follow(project);
        design_system::native_scope(ui, |ui| {
            self.parameters.poll(ui);
            ui.strong("Read Data By Identifier · 0x22");
            ui.label(&self.parameters.ecu);
            egui::ScrollArea::vertical()
                .id_salt("odx-content")
                .show(ui, |ui| {
                    let open = self.parameters.open;
                    self.parameters.open = true;
                    let choice = self.parameters.show(ui, self.form.service, &self.form.did);
                    self.parameters.open = open;
                    if let Some(did) = choice {
                        self.prepare(Service::ReadDid);
                        self.form.did = format!("{did:04X}");
                    }
                    self.odx_fields(ui);
                });
        });
    }

    pub(super) fn odx_fields(&mut self, ui: &mut egui::Ui) {
        let browser = &self.parameters;
        let Some(row) = browser.selected.and_then(|i| browser.catalog.rows.get(i)) else {
            return;
        };
        if browser.loading()
            || self.form.service != Service::ReadDid
            || !self
                .form
                .did
                .eq_ignore_ascii_case(&format!("{:04X}", row.did))
        {
            return;
        }
        let Ok(layout) = &row.layout else {
            components::note(ui, "Raw response only. No supported numeric layout.");
            return;
        };
        ui.strong(format!("0x{:04X} · {}", row.did, row.name));
        let mut numeric = false;
        for key in layout.keys(&browser.ecu, &row.source, row.did) {
            numeric = true;
            let response = ui
                .add(
                    egui::Label::new(format!("⠿  {}  {}", key.field, key.unit))
                        .sense(egui::Sense::drag()),
                )
                .on_hover_cursor(egui::CursorIcon::Grab)
                .on_hover_text("Drag to Graphics, Numeric Display or XY Plot");
            signals::uds_drag(&response, key);
        }
        if !numeric {
            components::note(
                ui,
                "No unique numeric field to plot. Use Diagnostics for the response.",
            );
        } else if let Some(read) = self.sampling.running.get(&row.did) {
            ui.label(format!("Polling every {} ms", read.interval.as_millis()));
        } else if components::button(ui, ButtonKind::Secondary, "Configure polling…", true)
            .clicked()
        {
            if let Some(key) = layout.keys(&browser.ecu, &row.source, row.did).next() {
                self.sampling.prompt = Some((key, self.profiles.interval(row.did)));
            }
        }
    }

    pub(crate) fn update_sampling(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &Snapshot,
        tx: Option<&TxLink>,
        project: &mut ProjectUi,
        signals: &mut SignalWorkspace,
    ) {
        self.profiles.follow(project);
        self.bus.resolve_profile_channel(&self.profiles.channels);
        let completed = self.bus.sync(snapshot, tx, &mut self.controller);
        let live = tx.filter(|_| !self.demo);
        let address = if live.is_some() {
            self.bus.measurement_address(&self.profiles.channels)
        } else {
            Some("Demo ECU".into())
        };
        let ecu = format!(
            "{} · {}",
            self.profiles.ecu().unwrap_or("UDS"),
            address
                .as_deref()
                .unwrap_or("Select a single ECU in Diagnostics")
        );
        self.parameters.ecu.clone_from(&ecu);
        let dropped = signals.take_uds_drop();
        let Some(hub) = signals.uds_hub() else {
            return;
        };
        let session = hub
            .uds_epoch()
            .filter(|_| address.is_some() && !self.parameters.loading())
            .map(|epoch| (epoch, snapshot.epoch, self.parameters.revision, ecu));
        let state = &mut self.sampling;
        let was_poll = state.pending;
        if session != state.session {
            if !state.running.is_empty() {
                state.notice =
                    Some("Polling stopped. The measurement, target or catalog changed.".into());
            }
            while let Some(&did) = state.running.keys().next() {
                state.stop(did, hub);
            }
            state.prompt = None;
            state.session = session;
        }
        if let Some(number) = completed {
            if let Some(did) = was_poll {
                state.pending = None;
                self.publish(did, number, hub);
            } else {
                self.selected = Some(number);
                self.parameters.complete(number, &self.controller);
            }
        }
        let state = &mut self.sampling;
        if let Some(key) = dropped {
            if let Some(read) = state.running.get(&key.did) {
                if self.parameters.resolve(&key) != Some(read.row) {
                    state.notice = Some("Stop this DID before changing its description.".into());
                }
            } else {
                let interval = self.profiles.interval(key.did);
                state.prompt = Some((key, interval));
            }
        }
        if state.running.is_empty() && state.prompt.is_none() && state.notice.is_none() {
            return;
        }
        let bound = signals.uds_keys().collect::<std::collections::HashSet<_>>();
        let mut removed = Vec::new();
        for (&did, read) in &mut state.running {
            read.active.clear();
            read.active.extend(
                read.fields
                    .iter()
                    .enumerate()
                    .filter_map(|(i, k)| bound.contains(k).then_some(i)),
            );
            if read.active.is_empty() {
                removed.push(did);
            }
        }
        for did in removed {
            state.stop(did, hub);
        }
        self.sampling_dialog(ui, live, project, &bound);
        self.polling_status(ui, hub);
        let state = &mut self.sampling;
        if state.running.is_empty() {
            return;
        }
        ui.ctx().request_repaint_after(Duration::from_millis(25));
        if self.bus.busy() {
            return;
        }
        let now = Instant::now();
        if let Some(did) = state.due(now) {
            let read = state.running.get_mut(&did).unwrap();
            read.next = now + read.interval;
            let request = Request::ReadDataByIdentifier { dids: vec![did] };
            if let Some(tx) = live {
                match self.bus.send(request, snapshot, tx, &mut self.controller) {
                    Ok(None) => state.pending = Some(did),
                    Ok(Some(number)) => self.publish(did, number, hub),
                    Err(error) => {
                        state.stop(did, hub);
                        state.notice = Some(error);
                    }
                }
            } else {
                let number = self.controller.submit(request);
                self.publish(did, number, hub);
            }
        }
    }

    fn sampling_dialog(
        &mut self,
        ui: &mut egui::Ui,
        live: Option<&TxLink>,
        project: &mut ProjectUi,
        bound: &std::collections::HashSet<&Key>,
    ) {
        let state = &mut self.sampling;
        if let Some((key, mut ms)) = state.prompt.take() {
            let index = self.parameters.resolve(&key);
            let fields: Vec<_> = index
                .and_then(|i| self.parameters.catalog.rows[i].layout.as_ref().ok())
                .map(|layout| layout.keys(&key.ecu, &key.source, key.did).collect())
                .unwrap_or_default();
            let active: Vec<_> = fields
                .iter()
                .enumerate()
                .filter_map(|(i, k)| bound.contains(k).then_some(i))
                .collect();
            let reason = if state.session.is_none() || index.is_none() {
                Some("Select the matching catalog and single ECU outside replay.".to_owned())
            } else if active.is_empty() {
                Some("Drag a field into an active measurement widget first.".into())
            } else if state.running.len() >= 32 {
                Some("Limit of 32 polled DIDs reached.".into())
            } else {
                live.and_then(|tx| self.bus.problem(tx))
            };
            let mut open = true;
            let mut close = false;
            let warning = if live.is_some() {
                "Start sends periodic 0x22 requests on the measurement bus. Fields from this DID share one request."
            } else {
                "Demo ECU only. No bus traffic."
            };
            egui::Window::new("UDS sampling")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.strong(&key.ecu);
                    ui.label(format!("0x{:04X} · {}", key.did, key.source));
                    components::note(ui, warning);
                    ui.horizontal(|ui| {
                        for rate in RATES {
                            ui.selectable_value(&mut ms, rate, format!("{rate} ms"));
                        }
                    });
                    if let Some(reason) = &reason {
                        components::note(ui, reason);
                    }
                    if self.profiles.ecu().is_some()
                        && components::button(
                            ui,
                            ButtonKind::Quiet,
                            "Stage interval in ECU profile",
                            index.is_some(),
                        )
                        .clicked()
                    {
                        state.notice =
                            Some(match self.profiles.stage_interval(project, key.did, ms) {
                                Ok(()) => "Interval staged. Save the project to keep it.".into(),
                                Err(e) => e,
                            });
                    }
                    ui.horizontal(|ui| {
                        if components::button(ui, ButtonKind::Primary, "Start", reason.is_none())
                            .clicked()
                        {
                            if let Some(row) = index {
                                state.running.insert(
                                    key.did,
                                    Read {
                                        row,
                                        fields,
                                        active,
                                        next: Instant::now(),
                                        interval: Duration::from_millis(ms),
                                    },
                                );
                                close = true;
                            }
                        }
                        close |=
                            components::button(ui, ButtonKind::Quiet, "Cancel", true).clicked();
                    });
                });
            if open && !close {
                state.prompt = Some((key, ms));
            }
        }
    }

    fn polling_status(&mut self, ui: &mut egui::Ui, hub: &SignalHub) {
        let state = &mut self.sampling;
        if !state.running.is_empty() || state.notice.is_some() {
            egui::Window::new("UDS polling")
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    if let Some(note) = &state.notice {
                        ui.label(note);
                        if ui.button("Dismiss").clicked() {
                            state.notice = None;
                        }
                    }
                    if !state.running.is_empty() {
                        ui.label(&self.parameters.ecu);
                        components::note(ui, "Host receipt time · not synchronized with the ECU");
                        let mut stop = None;
                        egui::ScrollArea::vertical()
                            .max_height(180.)
                            .show(ui, |ui| {
                                for (&did, read) in &state.running {
                                    ui.horizontal(|ui| {
                                        ui.label(format!(
                                            "0x{did:04X} · {} ms",
                                            read.interval.as_millis()
                                        ));
                                        if components::button(
                                            ui,
                                            ButtonKind::Secondary,
                                            "Stop",
                                            true,
                                        )
                                        .clicked()
                                        {
                                            stop = Some(did);
                                        }
                                    });
                                }
                            });
                        if let Some(did) = stop {
                            state.stop(did, hub);
                        }
                        if state.running.len() > 1
                            && components::button(ui, ButtonKind::Secondary, "Stop all", true)
                                .clicked()
                        {
                            while let Some(&did) = state.running.keys().next() {
                                state.stop(did, hub);
                            }
                        }
                    }
                });
        }
    }

    fn publish(&mut self, did: u16, number: u64, hub: &SignalHub) {
        let Some((epoch, ..)) = self.sampling.session else {
            return;
        };
        let Some(read) = self.sampling.running.get(&did) else {
            return;
        };
        let row = &self.parameters.catalog.rows[read.row];
        let [hi, lo] = did.to_be_bytes();
        let data = self
            .controller
            .history()
            .iter()
            .find(|e| e.number == number)
            .filter(|e| {
                matches!(e.outcome, Outcome::Positive(_)) && e.request_bytes == [0x22, hi, lo]
            })
            .and_then(|e| e.response_bytes.strip_prefix(&[0x62, hi, lo]));
        let layout = row.layout.as_ref().ok();
        let samples: Vec<_> = read
            .active
            .iter()
            .map(|&i| {
                let key = &read.fields[i];
                let value = data.and_then(|data| layout?.sample(&key.field, data));
                (key.clone(), value)
            })
            .collect();
        if samples.iter().all(|(_, v)| v.is_none()) {
            self.sampling.stop(did, hub);
            self.sampling.notice = Some(format!(
                "0x{did:04X} stopped. No valid numeric response. Check Diagnostics history."
            ));
        } else {
            hub.submit_uds_response(epoch, samples);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        plot::{PlotPreferences, SignalBinding},
        signals::DisplayKind,
        Panel,
    };

    #[test]
    fn one_demo_exchange_feeds_three_fields_and_reset_disarms() {
        let ctx = egui::Context::default();
        let mut panel = DiagnosticsPanel::default();
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("assets/demo-project/demo-values.odx-d");
        panel.parameters.catalog = odx::load(&file).unwrap();
        assert_eq!(panel.parameters.find("0100 channel2"), [0]);
        let mut signals = SignalWorkspace::new();
        let mut project = ProjectUi::new();
        let target = Panel::ProjectWidget(1);
        signals.install_project_graphics(
            vec![(target, PlotPreferences::default())],
            vec![(target, "Graphics".into(), DisplayKind::Graphics)],
            |_| true,
            false,
        );
        let mut tick = |panel: &mut DiagnosticsPanel, signals: &mut SignalWorkspace| {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                panel.update_sampling(ui, &Snapshot::default(), None, &mut project, signals)
            });
            output.textures_delta.clear();
        };
        tick(&mut panel, &mut signals);
        let row = &panel.parameters.catalog.rows[0];
        let keys: Vec<_> = row
            .layout
            .as_ref()
            .unwrap()
            .keys(&panel.parameters.ecu, &row.source, row.did)
            .collect();
        assert_eq!(keys.len(), 3);
        let mut changed = keys[0].clone();
        changed.layout.push('x');
        assert!(panel.parameters.resolve(&changed).is_none());
        assert_eq!(panel.parameters.resolve(&keys[0]), Some(0));
        signals
            .add_project_bindings(
                target,
                &keys
                    .iter()
                    .cloned()
                    .map(SignalBinding::Uds)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        tick(&mut panel, &mut signals);
        assert!(panel.controller.history().is_empty());
        assert!(panel.sampling.prompt.take().is_some());
        panel.sampling.running.insert(
            0x100,
            Read {
                row: 0,
                active: (0..keys.len()).collect(),
                fields: keys,
                next: Instant::now(),
                interval: Duration::from_secs(1),
            },
        );
        tick(&mut panel, &mut signals);
        assert_eq!(panel.controller.history().len(), 1);
        let hub = signals.uds_hub().unwrap();
        hub.with_state(|s| {
            assert_eq!(s.series().len(), 3);
            for (index, series) in s.series().iter().enumerate() {
                let sample = series.latest().unwrap();
                assert_eq!(sample.value(), (index + 1) as f64);
                assert_eq!(sample.t, s.series()[0].latest().unwrap().t);
            }
        });
        hub.reset();
        tick(&mut panel, &mut signals);
        assert!(panel.sampling.running.is_empty());
        assert_eq!(panel.controller.history().len(), 1);
    }
}
