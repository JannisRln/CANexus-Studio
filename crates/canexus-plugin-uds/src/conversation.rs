//! One request to a single ECU or to all ECUs of a channel, without I/O.
//!
//! A functional request is one frame that every ECU receives. Each ECU that
//! answers gets its own [`ActiveRequest`] with its own flow control, deadlines
//! and [`Report`]. The host contract is that of [`ActiveRequest`].

use crate::{
    session::{is_keep_alive, ActiveRequest, Failure, Format, Progress, Report},
    Route,
};
use canexus_core::{
    can::CanFrame,
    event::{EventDirection, Observed},
    uds::{Authorization, Request, DEFAULT_MAX_PAYLOAD},
};
use std::time::Duration;

/// Known DID lengths of several ECUs, see [`ActiveRequest::begin`].
pub type DidLengths = Vec<(Route, u16, usize)>;

/// See the module documentation.
pub struct Conversation {
    /// The request itself and, for a single ECU, its answer.
    main: ActiveRequest,
    /// Answering ECUs of a functional request, in the order of their answers.
    /// One entry per response identifier, so at most 256.
    ecus: Vec<ActiveRequest>,
    /// What an answering ECU needs to continue the request.
    format: Format,
    request: Request,
    authorization: Authorization,
    timeout: Duration,
    lengths: DidLengths,
    /// The functional request on the bus.
    echo: Option<Observed<CanFrame>>,
    /// Who waits for a confirmation: an index in `ecus`, or `None` for `main`.
    proposer: Option<Option<usize>>,
    /// First ECU to ask for the next frame.
    turn: usize,
}

fn lengths_of(lengths: &DidLengths, route: Route) -> Vec<(u16, usize)> {
    let known = lengths.iter().filter(|(known, ..)| *known == route);
    known.map(|(_, did, length)| (*did, *length)).collect()
}

impl Conversation {
    /// Checks the authorization and prepares the request. Sends nothing.
    ///
    /// A route from [`Route::all_ecus`] makes the request functional. All ECUs
    /// whose answer starts within `timeout` are reported.
    ///
    /// # Errors
    ///
    /// As [`ActiveRequest::begin`], or a functional request that needs more
    /// than one frame.
    pub fn begin(
        route: Route,
        format: Format,
        request: Request,
        authorization: &Authorization,
        timeout: Duration,
        lengths: DidLengths,
        now: Duration,
    ) -> Result<Self, Failure> {
        let known = lengths_of(&lengths, route);
        let begin = if route.is_functional() {
            let size = request.encode(DEFAULT_MAX_PAYLOAD).map_or(0, |b| b.len());
            if size > format.single_capacity() {
                return Err(Failure::NotSingleFrame);
            }
            ActiveRequest::prepare
        } else {
            ActiveRequest::begin
        };
        Ok(Self {
            main: begin(
                route,
                format,
                request.clone(),
                authorization,
                timeout,
                known,
                now,
            )?,
            ecus: Vec::new(),
            format,
            request,
            authorization: authorization.clone(),
            timeout,
            lengths,
            echo: None,
            proposer: None,
            turn: 0,
        })
    }

    /// The route of the request.
    #[must_use]
    pub fn route(&self) -> Route {
        self.main.route()
    }

    /// Whether every expected answer has ended.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.main.report().is_some() && self.ecus.iter().all(|ecu| ecu.report().is_some())
    }

    /// The results of a finished request: one per answering ECU, or that of
    /// the request itself if none answered.
    #[must_use]
    pub fn into_reports(self) -> Vec<Report> {
        if self.ecus.is_empty() {
            self.main.into_report().into_iter().collect()
        } else {
            let ecus = self.ecus.into_iter();
            ecus.filter_map(ActiveRequest::into_report).collect()
        }
    }

    /// Current progress.
    #[must_use]
    pub fn progress(&self) -> Progress {
        if self.route().is_functional() && self.echo.is_some() {
            Progress::Collecting {
                ecus: self.ecus.len(),
            }
        } else {
            self.main.progress()
        }
    }

    /// Ends the request. Complete answers are kept.
    pub fn cancel(&mut self, reason: &str) {
        self.end(&Failure::Cancelled(reason.to_owned()));
    }

    fn end(&mut self, failure: &Failure) {
        for active in self.ecus.iter_mut().chain([&mut self.main]) {
            active.fail(failure.clone());
        }
    }

    /// See [`ActiveRequest::poll`].
    pub fn poll(&mut self, now: Duration) -> Option<CanFrame> {
        if self.proposer.is_some() {
            return None;
        }
        if let Some(frame) = self.main.poll(now) {
            self.proposer = Some(None);
            return Some(frame);
        }
        let count = self.ecus.len();
        for index in (0..count).map(|offset| (self.turn + offset) % count) {
            if let Some(frame) = self.ecus[index].poll(now) {
                self.turn = index + 1;
                self.proposer = Some(Some(index));
                return Some(frame);
            }
        }
        None
    }

    fn proposer(&mut self) -> Option<&mut ActiveRequest> {
        match self.proposer.take()? {
            Some(index) => self.ecus.get_mut(index),
            None => Some(&mut self.main),
        }
    }

    /// The adapter accepted the proposed frame.
    pub fn confirm(&mut self, now: Duration) {
        if let Some(active) = self.proposer() {
            active.confirm(now);
        }
    }

    /// The adapter did not send the proposed frame, or no frame could be
    /// handed over.
    pub fn send_failed(&mut self, reason: &str) {
        if let Some(active) = self.proposer() {
            active.send_failed(reason);
        }
    }

    /// Feeds one captured frame. Frames of other routes are ignored.
    pub fn observe(&mut self, event: &Observed<CanFrame>, now: Duration) {
        let route = self.route();
        if !route.is_functional() {
            return self.main.observe(event, now);
        }
        if event.channel != route.channel {
            return;
        }
        let id = event.value.id();
        if id == route.request {
            if self.echo.is_some() {
                if !is_keep_alive(&event.value) {
                    // The answers could belong to the other request.
                    self.end(&Failure::OtherSender);
                }
                return;
            }
            self.main.observe(event, now);
            if self.main.on_bus() {
                self.echo = Some(*event);
            }
            return;
        }
        if let Some(echo) = self.echo {
            let answering = Route::answering(event.channel, id)
                .filter(|_| event.direction == EventDirection::Rx)
                .filter(|ecu| ecu.request.is_extended() == route.request.is_extended())
                .filter(|ecu| self.ecus.iter().all(|known| known.route() != *ecu));
            // A later first answer is not counted.
            if let Some(ecu) = answering.filter(|_| self.main.report().is_none()) {
                let active = ActiveRequest::begin(
                    ecu,
                    self.format,
                    self.request.clone(),
                    &self.authorization,
                    self.timeout,
                    lengths_of(&self.lengths, ecu),
                    now,
                );
                if let Ok(active) = active.and_then(|active| active.already_sent(&echo, now)) {
                    self.ecus.push(active);
                }
            }
        }
        for ecu in &mut self.ecus {
            ecu.observe(event, now);
        }
    }
}
