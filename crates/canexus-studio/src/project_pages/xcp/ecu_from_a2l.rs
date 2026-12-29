//! Takes what the A2L file says about an ECU itself: how it is reached and
//! which event channels it has (DEV-DEC-166).
//!
//! The user sees the values next to the present ones and takes them once.
//! From then on they are ordinary values of the ECU definition; measuring
//! does not need the file.

use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::Duration,
};

use canexus_core::symbol_search::a2l::{self, CanRoute};
use canexus_project::xcp_ecu::{DaqEvent, MAX_DAQ_EVENTS};
use canexus_studio::design_system::components::{self, ButtonKind, StatusKind};
use eframe::egui;

use super::measurement_lists::period_seconds;

/// Longest name of a rate in an ECU definition.
const MAX_RATE_NAME: usize = 64;

/// The identifiers of an ECU definition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Ids {
    pub(super) master: u32,
    pub(super) slave: u32,
    pub(super) extended: bool,
}

impl Ids {
    fn of(route: &CanRoute) -> Self {
        Self {
            master: route.master,
            slave: route.slave,
            extended: route.extended,
        }
    }

    /// `7F0 / 7F1`, with the number of bits if it is the larger one.
    fn text(self) -> String {
        let bits = if self.extended { " (29-bit)" } else { "" };
        format!("{:X} / {:X}{bits}", self.master, self.slave)
    }
}

/// What the ECU definition holds now.
pub(super) struct Current<'a> {
    pub(super) ids: Option<Ids>,
    pub(super) rates: &'a [DaqEvent],
    /// Event channels that signals or the default rate use.
    pub(super) used: Vec<u16>,
    /// Bit rate of the chosen channel.
    pub(super) bitrate: Option<u32>,
}

/// What the user takes from the file.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Taken {
    pub(super) ids: Option<Ids>,
    pub(super) rates: Option<Vec<DaqEvent>>,
}

#[derive(Debug, Default, PartialEq)]
struct Facts {
    routes: Vec<CanRoute>,
    rates: Vec<DaqEvent>,
    /// The file has more event channels than a definition can hold.
    cut: bool,
}

impl Facts {
    fn new(file: a2l::A2l) -> Self {
        Self {
            routes: file.routes,
            rates: file
                .events
                .iter()
                .take(MAX_DAQ_EVENTS)
                .map(|event| DaqEvent {
                    id: event.number,
                    name: rate_name(event),
                })
                .collect(),
            cut: file.events.len() > MAX_DAQ_EVENTS,
        }
    }
}

/// The name of an event channel, with its time if the name does not tell it.
fn rate_name(event: &a2l::Event) -> String {
    let time = event
        .period_ns()
        .filter(|_| period_seconds(&event.name).is_none())
        .map(|ns| {
            let (number, unit) = match ns {
                ns if ns.is_multiple_of(1_000_000_000) => (ns / 1_000_000_000, "s"),
                ns if ns.is_multiple_of(1_000_000) => (ns / 1_000_000, "ms"),
                // Rates are not stated in nanoseconds.
                ns => (ns.div_ceil(1_000), "us"),
            };
            format!(" ({number} {unit})")
        })
        .unwrap_or_default();
    let room = MAX_RATE_NAME - time.len();
    let name: String = event.name.trim().chars().take(room).collect();
    format!("{}{time}", name.trim_end())
}

struct Offer {
    facts: Facts,
    /// The chosen one of several routes.
    route: usize,
    take_ids: bool,
    take_rates: bool,
}

/// The button and what it found, part of the form of an ECU.
#[derive(Default)]
pub(super) struct EcuFromA2l {
    reading: Option<(PathBuf, mpsc::Receiver<Result<Facts, String>>)>,
    offer: Option<(PathBuf, Offer)>,
    note: Option<(StatusKind, String)>,
}

impl EcuFromA2l {
    fn read(&mut self, path: PathBuf) {
        let (sender, receiver) = mpsc::sync_channel(1);
        let file = path.clone();
        let started = thread::Builder::new()
            .name("ecu-from-a2l".into())
            .spawn(move || {
                let _ = sender.send(a2l::load(&file).map(Facts::new));
            });
        self.offer = None;
        self.note = None;
        match started {
            Ok(_) => self.reading = Some((path, receiver)),
            Err(error) => self.note = Some((StatusKind::Error, error.to_string())),
        }
    }

    /// Takes the result of a finished read.
    fn poll(&mut self) {
        let Some((path, receiver)) = &self.reading else {
            return;
        };
        let facts = match receiver.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Reading the file failed".into()),
            Ok(facts) => facts,
        };
        match facts {
            Ok(facts) if facts.routes.is_empty() && facts.rates.is_empty() => {
                self.note = Some((
                    StatusKind::Warning,
                    "The A2L file has no CAN IDs or event channels for XCP.".into(),
                ));
            }
            Ok(facts) => {
                let offer = Offer {
                    facts,
                    route: 0,
                    take_ids: true,
                    take_rates: true,
                };
                self.offer = Some((path.clone(), offer));
            }
            Err(error) => self.note = Some((StatusKind::Error, format!("A2L file: {error}"))),
        }
        self.reading = None;
    }

    /// Whether the user has to choose what to take.
    pub(super) fn is_offering(&self) -> bool {
        self.offer.is_some()
    }

    /// Shows the button for the file at `a2l` and returns what was taken.
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        directory: &Path,
        a2l: &str,
        current: &Current<'_>,
    ) -> Option<Taken> {
        let path = directory.join(a2l);
        // Another file was chosen meanwhile.
        if self.reading.as_ref().is_some_and(|(read, _)| *read != path) {
            self.reading = None;
        }
        if self.offer.as_ref().is_some_and(|(read, _)| *read != path) {
            self.offer = None;
        }
        self.poll();
        if self.reading.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.small("Reading the A2L file…");
            });
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        } else if self.offer.is_none()
            && components::button(
                ui,
                ButtonKind::Secondary,
                "CAN IDs and rates from A2L",
                !a2l.is_empty(),
            )
            .on_hover_text("Shows what the A2L file says about this ECU. You choose what to take.")
            .on_disabled_hover_text("Choose the A2L file of this ECU first")
            .clicked()
        {
            self.read(path);
        }
        if let Some((kind, note)) = &self.note {
            components::status(ui, *kind, note);
        }
        let (_, offer) = self.offer.as_mut()?;
        let choice = egui::Frame::group(ui.style())
            .show(ui, |ui| offer.show(ui, current))
            .inner?;
        self.offer = None;
        self.note = choice.as_ref().map(|taken| {
            let what = match (&taken.ids, &taken.rates) {
                (Some(_), Some(_)) => "CAN IDs and rates",
                (Some(_), None) => "CAN IDs",
                _ => "Rates",
            };
            (
                StatusKind::Success,
                format!("{what} taken from the A2L file."),
            )
        });
        choice
    }
}

impl Offer {
    fn ids(&self) -> Option<Ids> {
        self.facts.routes.get(self.route).map(Ids::of)
    }

    /// What is ticked and differs from the present values.
    fn taken(&self, current: &Current<'_>) -> Taken {
        let ids = self.ids().filter(|_| self.take_ids);
        let rates = (self.take_rates && !self.facts.rates.is_empty()).then_some(&self.facts.rates);
        Taken {
            ids: ids.filter(|ids| current.ids != Some(*ids)),
            rates: rates.filter(|rates| *rates != current.rates).cloned(),
        }
    }

    /// Notes about the chosen route that the user has to act on.
    fn warnings(&self, current: &Current<'_>) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(route) = self.facts.routes.get(self.route) {
            if let (Some(file), Some(channel)) = (route.bitrate, current.bitrate) {
                if file != channel {
                    warnings.push(format!(
                        "The A2L file says {} kbit/s, the chosen channel has {} kbit/s.",
                        f64::from(file) / 1e3,
                        f64::from(channel) / 1e3
                    ));
                }
            }
            if route.fd {
                warnings.push(
                    "This route uses CAN FD. CANexus speaks XCP with Classic CAN frames only."
                        .into(),
                );
            }
        }
        if self.take_rates && !self.facts.rates.is_empty() {
            let known = |id: &u16| self.facts.rates.iter().any(|rate| rate.id == *id);
            let mut lost: Vec<_> = current.used.iter().filter(|id| !known(id)).collect();
            lost.sort_unstable();
            lost.dedup();
            if !lost.is_empty() {
                let lost: Vec<_> = lost.into_iter().map(ToString::to_string).collect();
                warnings.push(format!(
                    "Signals use event {}, which the A2L file does not have. Their rate stays without a name.",
                    lost.join(", ")
                ));
            }
        }
        if self.facts.cut {
            warnings.push(format!(
                "The A2L file has more event channels: the first {MAX_DAQ_EVENTS} are taken."
            ));
        }
        warnings
    }

    /// `Some` once the user decided; the inner `None` is a cancel.
    fn show(&mut self, ui: &mut egui::Ui, current: &Current<'_>) -> Option<Option<Taken>> {
        ui.set_min_width(ui.available_width().min(420.0));
        ui.strong("From the A2L file");
        self.show_ids(ui, current.ids);
        let rates = &self.facts.rates;
        if rates.is_empty() {
            ui.weak("No event channels in the file; the rates stay.");
        } else if rates == current.rates {
            ui.weak("The rates are the same already.");
        } else {
            components::checkbox(ui, &mut self.take_rates, "Rates");
            change(ui, &names(current.rates), &names(rates));
        }
        for warning in self.warnings(current) {
            components::status(ui, StatusKind::Warning, &warning);
        }
        let taken = self.taken(current);
        ui.horizontal(|ui| {
            let any = taken != Taken::default();
            if components::button(ui, ButtonKind::Primary, "Take", any).clicked() {
                return Some(Some(taken));
            }
            components::button(ui, ButtonKind::Secondary, "Cancel", true)
                .clicked()
                .then_some(None)
        })
        .inner
    }

    fn show_ids(&mut self, ui: &mut egui::Ui, current: Option<Ids>) {
        let Some(ids) = self.ids() else {
            ui.weak("No CAN IDs in the file; they stay.");
            return;
        };
        let several = self.facts.routes.len() > 1;
        if several {
            ui.horizontal(|ui| {
                ui.label("Route");
                let label = |route: &CanRoute| {
                    let ids = Ids::of(route).text();
                    match &route.name {
                        Some(name) => format!("{name} · {ids}"),
                        None => ids,
                    }
                };
                egui::ComboBox::from_id_salt("ecu-a2l-route")
                    .selected_text(label(&self.facts.routes[self.route]))
                    .show_ui(ui, |ui| {
                        for (index, route) in self.facts.routes.iter().enumerate() {
                            ui.selectable_value(&mut self.route, index, label(route));
                        }
                    });
            });
        }
        if current == Some(ids) {
            ui.weak("The CAN IDs are the same already.");
        } else {
            components::checkbox(ui, &mut self.take_ids, "CAN IDs (master / slave)");
            let before = current.map_or_else(|| "none".to_owned(), Ids::text);
            change(ui, &before, &ids.text());
        }
    }
}

fn change(ui: &mut egui::Ui, before: &str, after: &str) {
    ui.indent("change", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.weak(before);
            ui.weak("→");
            ui.label(after);
        });
    });
}

/// The first names of rates.
fn names(rates: &[DaqEvent]) -> String {
    const SHOWN: usize = 6;
    if rates.is_empty() {
        return "none".to_owned();
    }
    let shown = rates.iter().take(SHOWN).map(|rate| rate.name.as_str());
    let mut text = shown.collect::<Vec<_>>().join(", ");
    if rates.len() > SHOWN {
        text += &format!(" and {} more", rates.len() - SHOWN);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// An A2L file with two routes and three event channels.
    pub(crate) const FILE: &str = include_str!("../../../assets/tests/xcp_on_can.a2l");

    fn event(number: u16, name: &str, cycle: Option<(u8, u8)>) -> a2l::Event {
        a2l::Event {
            number,
            name: name.into(),
            short_name: None,
            cycle,
        }
    }

    fn offer() -> Offer {
        Offer {
            facts: Facts::new(a2l::parse(FILE).unwrap()),
            route: 0,
            take_ids: true,
            take_rates: true,
        }
    }

    #[test]
    fn a_rate_is_named_with_its_time() {
        let cases = [
            (
                event(0, "100ms time synchronous", Some((100, 6))),
                "100ms time synchronous",
            ),
            (event(0, "Task_A", Some((10, 6))), "Task_A (10 ms)"),
            (
                event(0, "Core1 fast", Some((250, 3))),
                "Core1 fast (250 us)",
            ),
            (event(0, "slow", Some((1, 9))), "slow (1 s)"),
            (event(0, "crank", Some((0, 0))), "crank"),
            (event(0, "crank", None), "crank"),
        ];
        for (event, name) in cases {
            assert_eq!(rate_name(&event), name);
        }
        let long = rate_name(&event(0, &"ä".repeat(90), Some((10, 6))));
        assert_eq!(long.chars().count(), MAX_RATE_NAME);
        assert!(long.ends_with("ä (10 ms)"));
        let many = (0..300).map(|number| event(number, "e", None)).collect();
        let facts = Facts::new(a2l::A2l {
            events: many,
            ..Default::default()
        });
        assert!(facts.cut);
        assert_eq!(facts.rates.len(), MAX_DAQ_EVENTS);
    }

    #[test]
    fn only_ticked_differences_are_taken() {
        let mut offer = offer();
        let mut current = Current {
            ids: None,
            rates: &[],
            used: vec![1, 9, 9],
            bitrate: Some(250_000),
        };
        let taken = offer.taken(&current);
        let ids = taken.ids.unwrap();
        assert_eq!(ids.text(), "600 / 601");
        let rates = taken.rates.unwrap();
        assert_eq!(names(&rates), "1 ms task, 10 ms task, crank");
        let warnings = offer.warnings(&current);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("500 kbit/s"), "{warnings:?}");
        assert!(warnings[1].contains("event 9,"), "{warnings:?}");

        current.ids = Some(ids);
        current.rates = &rates;
        assert_eq!(offer.taken(&current), Taken::default());
        offer.route = 1;
        let other = offer.taken(&current).ids.unwrap();
        assert_eq!(other.text(), "18DAF100 / 18DA00F1 (29-bit)");
        assert!(offer
            .warnings(&current)
            .iter()
            .any(|w| w.contains("CAN FD")));
        offer.take_ids = false;
        assert_eq!(offer.taken(&current), Taken::default());
    }

    #[test]
    fn a_file_is_read_and_offered_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ecu.a2l"), FILE).unwrap();
        std::fs::write(
            dir.path().join("empty.a2l"),
            "ASAP2_VERSION 1 71 /begin PROJECT p \"\" /begin MODULE m \"\" /end MODULE /end PROJECT",
        )
        .unwrap();
        let read = |name: &str| {
            let mut state = EcuFromA2l::default();
            state.read(dir.path().join(name));
            let deadline = Instant::now() + Duration::from_secs(10);
            while state.reading.is_some() {
                state.poll();
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(2));
            }
            state
        };
        assert!(read("ecu.a2l").offer.is_some());
        for (name, kind) in [
            ("empty.a2l", StatusKind::Warning),
            ("missing.a2l", StatusKind::Error),
        ] {
            let state = read(name);
            assert!(state.offer.is_none());
            assert_eq!(state.note.unwrap().0, kind, "{name}");
        }
    }
}
