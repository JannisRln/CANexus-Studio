//! Correlation is source-local and happens before view filtering or sorting.
use crate::names::{echo, payload, suppressed, Label, Stage};
use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, Observed, RawEventId},
    time::EventTimestamp,
    uds::codec::{sid, SUPPRESS_POSITIVE_RESPONSE},
};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

/// Testers send it while they wait for the answer to another request.
const KEEP_ALIVE: [u8; 2] = [sid::TESTER_PRESENT, SUPPRESS_POSITIVE_RESPONSE];
/// How long an ECU may be silent after a request or "response pending".
const WINDOW: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Route {
    pub channel: ChannelId,
    pub request: CanId,
    pub response: CanId,
}
impl Route {
    pub fn conventional(channel: ChannelId, index: u16) -> Option<Self> {
        if index >= 8 {
            return None;
        }
        Some(Self {
            channel,
            request: CanId::standard(0x7e0 + index)?,
            response: CanId::standard(0x7e8 + index)?,
        })
    }

    /// The functional route to every ECU of a channel (ISO 15765-4): `7DF`
    /// or, with 29-bit identifiers, `18DB33F1`. Both identifiers are equal.
    #[must_use]
    pub fn all_ecus(channel: ChannelId, extended: bool) -> Option<Self> {
        let id = if extended {
            CanId::extended(0x18db_33f1)?
        } else {
            CanId::standard(0x7df)?
        };
        Some(Self {
            channel,
            request: id,
            response: id,
        })
    }

    /// The usual route an identifier belongs to: `7E0` to `7EF` or, with
    /// 29-bit identifiers, `18DAxxF1` and `18DAF1xx` for the ECU `xx`.
    #[must_use]
    pub fn usual(channel: ChannelId, id: CanId) -> Option<Self> {
        let raw = id.raw();
        let response = match id.is_extended() {
            false if (0x7e0..=0x7ef).contains(&raw) => CanId::standard(raw as u16 | 8)?,
            true if raw & 0x1fff_ff00 == 0x18da_f100 => id,
            true if raw & 0x1fff_00ff == 0x18da_00f1 => {
                CanId::extended(0x18da_f100 | (raw >> 8 & 0xff))?
            }
            _ => return None,
        };
        // The address F1 is that of the tester itself.
        Self::answering(channel, response).filter(|route| route.request != route.response)
    }

    /// The route of a functional request to the ECU of this usual route.
    fn functional(self) -> Option<Self> {
        let everyone = Self::all_ecus(self.channel, self.response.is_extended())?;
        (Self::usual(self.channel, self.response) == Some(self)).then_some(Self {
            request: everyone.request,
            ..self
        })
    }

    /// Whether other ECUs get the same request.
    fn is_shared(self) -> bool {
        Self::all_ecus(self.channel, self.request.is_extended())
            .is_some_and(|all| all.request == self.request)
    }

    /// Whether this is a route from [`Self::all_ecus`].
    #[must_use]
    pub fn is_functional(self) -> bool {
        Self::all_ecus(self.channel, self.request.is_extended()) == Some(self)
    }

    /// The route of the ECU that answers functional requests on `response`.
    pub(crate) fn answering(channel: ChannelId, response: CanId) -> Option<Self> {
        let raw = response.raw();
        if !response.is_extended() {
            return Self::conventional(channel, u16::try_from(raw.checked_sub(0x7e8)?).ok()?);
        }
        (raw & 0x1fff_ff00 == 0x18da_f100).then_some(())?;
        Some(Self {
            channel,
            request: CanId::extended(0x18da_00f1 | (raw & 0xff) << 8)?,
            response,
        })
    }
}

/// Short, project-supplied descriptions. No executable expressions.
#[derive(Clone, Debug)]
pub struct Catalog {
    pub did: HashMap<u16, String>,
    pub dtc: HashMap<u32, String>,
}
impl Default for Catalog {
    fn default() -> Self {
        Self {
            did: HashMap::from([(0xf190, "VIN".into()), (0xf195, "Software version".into())]),
            dtc: HashMap::new(),
        }
    }
}

/// The messages of an exchange, from the service identifier on.
#[derive(Debug, PartialEq)]
pub struct Messages {
    pub request: Vec<u8>,
    /// The final answer; `None` if there was none.
    pub response: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct Exchange {
    pub route: Route,
    pub request: Label,
    /// `None` if no answer came.
    pub result: Option<Label>,
    pub pending: u32,
    pub first_response_ns: Option<u64>,
    pub elapsed_ns: Option<u64>,
    pub value: Option<String>,
    /// `None` for SecurityAccess and Authentication, whose secrets are not
    /// kept.
    pub messages: Option<Messages>,
    pub frames: Vec<RawEventId>,
    pub omitted: usize,
}

/// Bus time between two captured frames of one clock.
pub(crate) fn elapsed(start: EventTimestamp, end: EventTimestamp) -> Option<u64> {
    if start.origin != end.origin || end.delta_ticks(start)? < 0 {
        return None;
    }
    end.elapsed_ns()?.checked_sub(start.elapsed_ns()?)
}

#[derive(Clone)]
struct Outstanding {
    request: Label,
    start: EventTimestamp,
    first: Option<EventTimestamp>,
    since: Duration,
    sid: u8,
    /// The request itself, except for services that prove an identity.
    data: Option<Vec<u8>>,
    echo: Vec<u8>,
    pending: u32,
    group: Group,
    last: EventTimestamp,
    /// The ECU was asked not to confirm success.
    suppressed: bool,
    /// The ECU started a message since; it may be an answer this observer
    /// does not recognize.
    heard: bool,
}
impl Outstanding {
    /// `None` for a request whose answer could not be recognized.
    fn new(event: &Observed<CanFrame>, data: &[u8], now: Duration, group: Group) -> Option<Self> {
        Some(Self {
            request: payload(data, false, Stage::Complete)?,
            start: event.timestamp,
            first: None,
            since: now,
            sid: data[0],
            data: (!matches!(data[0], sid::SECURITY_ACCESS | sid::AUTHENTICATION))
                .then(|| data.to_vec()),
            echo: echo(data)?,
            pending: 0,
            group,
            last: event.timestamp,
            suppressed: suppressed(data),
            heard: false,
        })
    }

    /// Whether an answer that starts at `first` comes too late.
    fn expired(&self, first: EventTimestamp, now: Duration) -> bool {
        now.saturating_sub(self.since) >= WINDOW
            || elapsed(self.last, first).is_some_and(|ns| u128::from(ns) >= WINDOW.as_nanos())
    }

    fn answered_by(&self, data: &[u8]) -> bool {
        if data[0] == sid::NEGATIVE {
            data[1] == self.sid
        } else {
            data[0] == self.sid + sid::POSITIVE_OFFSET && data[1..].starts_with(&self.echo)
        }
    }
}
#[derive(Clone, Default)]
struct Group {
    ids: Vec<RawEventId>,
    omitted: usize,
}
/// Most frames kept per exchange. A message of 4095 bytes on classic CAN
/// takes 585 frames.
const MAX_FRAMES: usize = 1024;
impl Group {
    fn push(&mut self, id: RawEventId) {
        if self.ids.len() < MAX_FRAMES {
            self.ids.push(id);
        } else {
            self.ids[MAX_FRAMES - 1] = id;
            self.omitted += 1;
        }
    }
}
#[derive(Default)]
pub(crate) struct Tracker {
    outstanding: HashMap<Route, Outstanding>,
    /// Messages in progress, separately for requests and answers (`true`).
    fragments: HashMap<(Route, bool), Group>,
    /// The last request to all ECUs per functional identifier, with the
    /// identifiers of those it was already opened for.
    everyone: HashMap<(ChannelId, CanId), (Outstanding, HashSet<CanId>)>,
    unanswered: Vec<Finished>,
}
/// An exchange that is over, with the service and the request.
pub(crate) struct Finished {
    pub exchange: Exchange,
    pub service: u8,
    pub request: Option<Vec<u8>>,
    /// Last frame of the answer or, without one, of the request.
    pub timestamp: EventTimestamp,
}
impl Finished {
    fn unanswered(route: Route, item: Outstanding) -> Self {
        Self {
            exchange: Exchange {
                route,
                request: item.request,
                result: None,
                pending: item.pending,
                first_response_ns: item.first.and_then(|first| elapsed(item.start, first)),
                elapsed_ns: None,
                value: None,
                messages: item.data.clone().map(|request| Messages {
                    request,
                    response: None,
                }),
                frames: item.group.ids,
                omitted: item.group.omitted,
            },
            service: item.sid,
            request: item.data,
            timestamp: item.start,
        }
    }
}
impl Tracker {
    pub fn clear(&mut self) {
        self.outstanding.clear();
        self.fragments.clear();
        self.everyone.clear();
    }
    /// Requests that are over without an answer since the last call.
    pub fn take_unanswered(&mut self) -> Vec<Finished> {
        std::mem::take(&mut self.unanswered)
    }
    /// Forgets the exchanges of an ECU whose frames cannot be followed.
    pub fn drop_route(&mut self, route: Route) {
        self.outstanding.remove(&route);
        self.fragments.remove(&(route, false));
        self.fragments.remove(&(route, true));
        if let Some(functional) = route.functional() {
            self.join(functional);
            self.outstanding.remove(&functional);
        }
    }
    /// Ends the wait for an answer to a request. Silence is a result only if
    /// an answer was due and nothing from the ECU could have been one.
    fn close(&mut self, route: Route) {
        let Some(item) = self.outstanding.remove(&route) else {
            return;
        };
        let due = item.pending > 0 || !(item.suppressed || route.is_shared());
        if due && !item.heard {
            self.unanswered.push(Finished::unanswered(route, item));
        }
    }
    /// Ends the wait of all ECUs for a request with this identifier.
    fn close_everyone(&mut self, key: (ChannelId, CanId)) {
        let shared: Vec<_> = self
            .outstanding
            .keys()
            .filter(|route| (route.channel, route.request) == key)
            .copied()
            .collect();
        for route in shared {
            self.close(route);
        }
        if let Some((item, joined)) = self.everyone.remove(&key) {
            if joined.is_empty() && !item.heard && !item.suppressed {
                let (channel, id) = key;
                let route = Route {
                    channel,
                    request: id,
                    response: id,
                };
                self.unanswered.push(Finished::unanswered(route, item));
            }
        }
    }
    /// Ends requests nobody reacted to for too long. Call it only when all
    /// frames that arrived before `now` were observed.
    pub fn expire(&mut self, now: Duration) {
        let late = |item: &Outstanding| now.saturating_sub(item.since) >= WINDOW;
        let everyone: Vec<_> = self
            .everyone
            .iter()
            .filter_map(|(key, (item, _))| late(item).then_some(*key))
            .collect();
        for key in everyone {
            // Those that asked for more time have a wait of their own.
            if let Some((item, joined)) = self.everyone.remove(&key) {
                if joined.is_empty() {
                    self.everyone.insert(key, (item, joined));
                    self.close_everyone(key);
                }
            }
        }
        let routes: Vec<_> = self
            .outstanding
            .iter()
            .filter_map(|(route, item)| late(item).then_some(*route))
            .collect();
        for route in routes {
            self.close(route);
        }
    }
    /// A request to all ECUs of a channel (`7DF` or `18DB33F1`). Each one
    /// that answers completes an exchange of its own.
    pub fn functional(&mut self, event: &Observed<CanFrame>, data: &[u8], now: Duration) {
        // It asks for no answer itself, so the request before stays open.
        if data == KEEP_ALIVE {
            return;
        }
        let key = (event.channel, event.value.id());
        self.close_everyone(key);
        let mut group = Group::default();
        group.push(event.id);
        if let Some(item) = Outstanding::new(event, data, now, group) {
            self.everyone.insert(key, (item, HashSet::new()));
        }
    }
    /// Opens the last request to all ECUs for the one of this route, once.
    fn join(&mut self, functional: Route) {
        let key = (functional.channel, functional.request);
        if let Some((item, joined)) = self.everyone.get_mut(&key) {
            if joined.insert(functional.response) {
                self.outstanding.insert(functional, item.clone());
            }
        }
    }
    /// Notes a frame of a route. `first` is the start of its message, absent
    /// for flow control.
    pub fn frame(
        &mut self,
        route: Route,
        event: &Observed<CanFrame>,
        first: Option<RawEventId>,
        now: Duration,
    ) {
        let answer = event.value.id() == route.response;
        // Flow control belongs to the message of the other side.
        let key = (route, answer == first.is_some());
        if first == Some(event.id) {
            self.fragments.insert(key, Group::default());
        }
        if let Some(group) = self.fragments.get_mut(&key) {
            group.push(event.id);
        }
        if !answer || first.is_none() {
            return;
        }
        let starts = first == Some(event.id);
        let functional = route.functional();
        let physical = self.outstanding.contains_key(&route);
        for route in [Some(route), functional].into_iter().flatten() {
            if let Some(item) = self.outstanding.get_mut(&route) {
                item.heard |= starts;
                item.since = now;
            }
        }
        if let Some(functional) = functional.filter(|_| !physical) {
            let key = (functional.channel, functional.request);
            if let Some((item, _)) = self.everyone.get_mut(&key) {
                item.heard |= starts;
                item.since = now;
            }
        }
    }
    /// The exchange an answer completes.
    pub fn complete(
        &mut self,
        route: Route,
        event: &Observed<CanFrame>,
        first: EventTimestamp,
        data: &[u8],
        now: Duration,
        catalog: &Catalog,
    ) -> Option<Finished> {
        let response = event.value.id() == route.response;
        let group = self.fragments.remove(&(route, response))?;
        if !response {
            if data == KEEP_ALIVE && self.outstanding.contains_key(&route) {
                return None;
            }
            self.close(route);
            if let Some(item) = Outstanding::new(event, data, now, group) {
                self.outstanding.insert(route, item);
            }
            return None;
        }
        let label = payload(data, true, Stage::Complete)?;
        // An answer belongs to a request to this ECU before one to all.
        let route = if self.answers(route, first, data, now) {
            route
        } else {
            let functional = route.functional()?;
            self.join(functional);
            if !self.answers(functional, first, data, now) {
                return None;
            }
            functional
        };
        let item = self.outstanding.get_mut(&route)?;
        let negative = data[0] == sid::NEGATIVE;
        for id in group.ids {
            item.group.push(id);
        }
        item.group.omitted += group.omitted;
        item.first.get_or_insert(first);
        if negative && data[2] == 0x78 {
            item.pending = item.pending.saturating_add(1);
            item.since = now;
            item.last = event.timestamp;
            // What was announced has to follow.
            item.heard = false;
            return None;
        }
        let item = self.outstanding.remove(&route)?;
        Some(Finished {
            exchange: Exchange {
                route,
                request: item.request,
                result: Some(label),
                pending: item.pending,
                first_response_ns: elapsed(item.start, item.first?),
                elapsed_ns: elapsed(item.start, event.timestamp),
                value: catalog.decode(data),
                messages: item.data.clone().map(|request| Messages {
                    request,
                    response: Some(data.to_vec()),
                }),
                frames: item.group.ids,
                omitted: item.group.omitted,
            },
            service: item.sid,
            request: item.data,
            timestamp: event.timestamp,
        })
    }
    /// Whether an answer belongs to the open request of a route. One that
    /// comes too late ends the request.
    fn answers(&mut self, route: Route, first: EventTimestamp, data: &[u8], now: Duration) -> bool {
        let Some(item) = self.outstanding.get(&route) else {
            return false;
        };
        // The rest of an answer to a request before this one.
        if first.delta_ticks(item.last).is_some_and(|ticks| ticks < 0) {
            return false;
        }
        if item.expired(first, now) {
            self.outstanding.remove(&route);
            return false;
        }
        item.answered_by(data)
    }
}
impl Catalog {
    fn decode(&self, data: &[u8]) -> Option<String> {
        match data {
            [0x62, hi, lo, bytes @ ..] => {
                let did = u16::from_be_bytes([*hi, *lo]);
                let name = self.did.get(&did)?;
                if bytes.len() > 64
                    || !bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ')
                    || (did == 0xf190 && bytes.len() != 17)
                {
                    return None;
                }
                Some(format!("{} · {}", name, std::str::from_utf8(bytes).ok()?))
            }
            [0x59, 1, _, _, hi, lo] => Some(format!("{} DTCs", u16::from_be_bytes([*hi, *lo]))),
            [0x59, 2 | 10, _, records @ ..] if records.len().is_multiple_of(4) => {
                let mut summary = format!("{} DTCs", records.len() / 4);
                for r in records.as_chunks::<4>().0.iter().take(4) {
                    let code = u32::from_be_bytes([0, r[0], r[1], r[2]]);
                    summary.push_str(&format!(" · {code:06X} [{:02X}]", r[3]));
                    if let Some(name) = self.dtc.get(&code) {
                        summary.push(' ');
                        summary.push_str(name);
                    }
                }
                Some(summary)
            }
            _ => None,
        }
    }
}
