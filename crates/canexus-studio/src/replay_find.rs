//! Search for a frame in the whole opened recording (REQ-CAN-007, DEV-032).
//!
//! A view hands a [`Query`] to the [`Finder`] in its snapshot. The replay
//! worker reads the file for it (`offline_source::find`), moves the position
//! to the match and reports it here. Nothing is read on the UI thread, and
//! only one search runs at a time: a new one replaces it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use canexus_core::{
    can::CanFrame,
    event::{Observed, RawEventId},
};

use canexus_studio::design_system::components::{self, ButtonKind};
use eframe::egui;

use crate::{
    dbc_library::DbcSlot,
    j1939_transport::TransferLog,
    trace_controls::{Column, ModeControls, TraceFilters},
    trace_format::{NumberBase, TimeMode, TimeOrigins, ViewContext, Zone},
    trace_projection::TraceRow,
    trace_search::{contains_ignore_case, hex_matches, SearchState},
};

/// What the text of the search box asks for.
#[derive(Clone)]
pub(crate) enum Text {
    /// Lowercase text in the cells of these columns.
    Cells {
        needle: String,
        columns: Vec<Column>,
    },
    /// Bytes in the payload.
    Bytes(Vec<Option<u8>>),
}

/// One search, with everything its worker needs.
pub(crate) struct Query {
    pub(crate) forward: bool,
    /// Frame of the view to start behind or before. Without one the search
    /// starts at the position of the replay.
    pub(crate) from: Option<RawEventId>,
    /// Filters of the view; a match passes them.
    pub(crate) filters: TraceFilters,
    /// `None` finds every frame that passes the filters.
    pub(crate) text: Option<Text>,
    pub(crate) dbc: Vec<DbcSlot>,
    pub(crate) time_mode: TimeMode,
    pub(crate) base: NumberBase,
    pub(crate) zone: Zone,
}

impl Query {
    /// Whether `event` is a match. `transfers` has the multi-frame messages
    /// read up to it.
    pub(crate) fn matches(
        &self,
        event: &Observed<CanFrame>,
        origins: &TimeOrigins,
        transfers: &TransferLog,
    ) -> bool {
        let view = ViewContext {
            origins: Some(origins),
            zone: self.zone,
            dbc: &self.dbc,
            transfers: Some(transfers),
            time_mode: self.time_mode,
            base: self.base,
            xcp: &self.filters.xcp,
            observers: &self.filters.observers,
            ..ViewContext::default()
        };
        let row = TraceRow::new(event);
        self.filters.matches(&row, &view)
            && match &self.text {
                None => true,
                Some(Text::Bytes(bytes)) => hex_matches(bytes, event.value.data()),
                Some(Text::Cells { needle, columns }) => columns.iter().any(|&column| {
                    contains_ignore_case(&crate::trace_cell(&row, column, &view), needle)
                }),
            }
    }
}

/// State of the last search.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Status {
    #[default]
    Idle,
    /// Searched part, 0 to 1.
    Running(f32),
    /// The replay stands at this frame. It is in the window of this epoch.
    Found {
        event: Observed<CanFrame>,
        epoch: u64,
    },
    NotFound,
}

#[derive(Default)]
struct Shared {
    /// Number of the last search.
    last: u64,
    waiting: Option<Query>,
    status: Status,
    cancelled: bool,
    /// The replay moved to a match, and the app did not react yet.
    moved: bool,
}

/// Shared between the replay worker and the views.
#[derive(Clone, Default)]
pub(crate) struct Finder(Arc<Mutex<Shared>>);

impl Finder {
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a search and returns its number.
    pub(crate) fn start(&self, query: Query) -> u64 {
        let mut shared = self.lock();
        shared.last += 1;
        shared.waiting = Some(query);
        shared.status = Status::Running(0.0);
        shared.cancelled = false;
        shared.last
    }

    /// Ends the search with this number. The replay stays where it is.
    pub(crate) fn cancel(&self, number: u64) {
        let mut shared = self.lock();
        if shared.last == number && matches!(shared.status, Status::Running(_)) {
            shared.waiting = None;
            shared.status = Status::Idle;
            shared.cancelled = true;
        }
    }

    /// State of the search with this number, if it is the last one.
    pub(crate) fn status(&self, number: u64) -> Status {
        let shared = self.lock();
        if shared.last == number {
            shared.status.clone()
        } else {
            Status::Idle
        }
    }

    /// True once after the replay moved to a match.
    pub(crate) fn take_moved(&self) -> bool {
        std::mem::take(&mut self.lock().moved)
    }

    /// Worker side: a search to start; it replaces the running one.
    pub(crate) fn take_waiting(&self) -> Option<Query> {
        self.lock().waiting.take()
    }

    #[cfg(test)]
    pub(crate) fn is_waiting(&self) -> bool {
        self.lock().waiting.is_some()
    }

    /// Worker side: whether the running search was cancelled.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    /// Worker side: state of the search it runs. Dropped if that one was
    /// cancelled or another waits.
    pub(crate) fn report(&self, status: Status) {
        let mut shared = self.lock();
        shared.moved |= matches!(status, Status::Found { .. });
        if shared.waiting.is_none() && !shared.cancelled {
            shared.status = status;
        }
    }
}

/// What a view lends to its [`FindBar`].
pub(crate) struct BarInput<'a> {
    pub(crate) epoch: u64,
    pub(crate) search: &'a SearchState,
    pub(crate) controls: &'a ModeControls,
    pub(crate) columns: &'a [(Column, &'a str, f32)],
    pub(crate) view: &'a ViewContext<'a>,
    pub(crate) from: Option<RawEventId>,
}

impl BarInput<'_> {
    fn query(&self, forward: bool) -> Result<Query, &'static str> {
        let filters = self.controls.parse_filters_with(self.view.dbc)?;
        let text = self.search.recording_text(self.columns)?;
        if text.is_none() && !self.controls.any_filter_active() {
            return Err("Enter a text to find or set a filter first.");
        }
        Ok(Query {
            forward,
            from: self.from,
            filters,
            text,
            dbc: self.view.dbc.to_vec(),
            time_mode: self.view.time_mode,
            base: self.view.base,
            zone: self.view.zone,
        })
    }
}

/// The part of a view's search box that searches the whole recording.
#[derive(Default)]
pub(crate) struct FindBar {
    number: Option<u64>,
}

impl FindBar {
    /// Buttons, progress and result. Returns a match once the replay shows it.
    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        finder: &Finder,
        input: &BarInput<'_>,
    ) -> Option<Observed<CanFrame>> {
        let status = self
            .number
            .map_or(Status::Idle, |number| finder.status(number));
        let running = matches!(status, Status::Running(_));
        // The buttons stay in place while the texts behind them change.
        for (label, forward) in [
            ("Previous in recording", false),
            ("Next in recording", true),
        ] {
            let query = input.query(forward);
            let hint = match &query {
                _ if running => "The search is running.",
                Err(reason) => reason,
                Ok(_) => "",
            };
            let enabled = query.is_ok() && !running;
            let clicked = components::button(ui, ButtonKind::Secondary, label, enabled)
                .on_hover_text(
                    "Search the whole recording for a frame that passes the filters of this \
                     view and has the text, and jump there. Starts at the selected frame, \
                     otherwise at the position of the replay.",
                )
                .on_disabled_hover_text(hint)
                .clicked();
            if let Some(query) = query.ok().filter(|_| clicked) {
                self.number = Some(finder.start(query));
                ui.ctx().request_repaint();
            }
        }
        ui.separator();
        match status {
            Status::Running(part) => {
                if components::button(ui, ButtonKind::Secondary, "Cancel search", true).clicked() {
                    if let Some(number) = self.number.take() {
                        finder.cancel(number);
                    }
                }
                let percent = (part * 100.0).floor();
                ui.label(format!("Searching the recording… {percent}%"));
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(50));
            }
            Status::NotFound => {
                ui.label("No match in the recording");
            }
            Status::Found { event, epoch } if epoch == input.epoch => {
                self.number = None;
                return Some(event);
            }
            _ => {}
        }
        None
    }
}
