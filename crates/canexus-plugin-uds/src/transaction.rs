//! Correlation is source-local and happens before view filtering or sorting.
use crate::names::{echo, payload, Label, Stage};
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

#[derive(Debug)]
pub struct Exchange {
    pub route: Route,
    pub request: Label,
    pub result: Label,
    pub pending: u32,
    pub first_response_ns: Option<u64>,
    pub elapsed_ns: Option<u64>,
    pub value: Option<String>,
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
        })
    }

    /// Whether an answer that starts now comes too late or from the past.
    fn expired(&self, first: EventTimestamp, now: Duration) -> bool {
        now.saturating_sub(self.since) >= Duration::from_secs(5)
            || elapsed(self.last, first).is_some_and(|ns| ns >= 5_000_000_000)
            || first.delta_ticks(self.last).is_some_and(|ticks| ticks < 0)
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
impl Group {
    fn push(&mut self, id: RawEventId) {
        if self.ids.len() < 64 {
            self.ids.push(id);
        } else {
            self.ids[63] = id;
            self.omitted += 1;
        }
    }
}
#[derive(Default)]
pub(crate) struct Tracker {
    outstanding: HashMap<Route, Outstanding>,
    fragments: HashMap<Route, Group>,
    /// The last request to all ECUs per functional identifier, with the
    /// identifiers of those it was already opened for.
    everyone: HashMap<(ChannelId, CanId), (Outstanding, HashSet<CanId>)>,
}
impl Tracker {
    pub fn clear(&mut self) {
        self.outstanding.clear();
        self.fragments.clear();
        self.everyone.clear();
    }
    /// Forgets the exchanges of an ECU whose frames cannot be followed.
    pub fn drop_route(&mut self, route: Route) {
        self.restart(route);
        if let Some(functional) = route.functional() {
            self.join(functional);
            self.outstanding.remove(&functional);
        }
    }
    /// A new request to one ECU replaces the one before.
    pub fn restart(&mut self, route: Route) {
        self.outstanding.remove(&route);
        self.fragments.remove(&route);
    }
    /// A request to all ECUs of a channel (`7DF` or `18DB33F1`). Each one
    /// that answers completes an exchange of its own.
    pub fn functional(&mut self, event: &Observed<CanFrame>, data: &[u8], now: Duration) {
        // Testers keep sessions alive with this while they wait for answers.
        // It asks for none itself, so the request before stays open.
        if data == [sid::TESTER_PRESENT, SUPPRESS_POSITIVE_RESPONSE] {
            return;
        }
        let key = (event.channel, event.value.id());
        self.outstanding
            .retain(|route, _| (route.channel, route.request) != key);
        let mut group = Group::default();
        group.push(event.id);
        match Outstanding::new(event, data, now, group) {
            Some(item) => self.everyone.insert(key, (item, HashSet::new())),
            None => self.everyone.remove(&key),
        };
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
    pub fn frame(&mut self, route: Route, id: RawEventId, first: Option<RawEventId>) {
        if first == Some(id) {
            self.fragments.insert(route, Group::default());
        }
        if let Some(group) = self.fragments.get_mut(&route) {
            group.push(id);
        }
    }
    /// The exchange an answer completes, with the service and the request.
    pub fn complete(
        &mut self,
        route: Route,
        event: &Observed<CanFrame>,
        first: EventTimestamp,
        data: &[u8],
        now: Duration,
        catalog: &Catalog,
    ) -> Option<(Exchange, u8, Option<Vec<u8>>)> {
        let group = self.fragments.remove(&route)?;
        let response = event.value.id() == route.response;
        if !response {
            self.restart(route);
            if let Some(item) = Outstanding::new(event, data, now, group) {
                self.outstanding.insert(route, item);
            }
            return None;
        }
        let label = payload(data, true, Stage::Complete)?;
        // An answer belongs to a request to this ECU before one to all.
        let functional = route.functional();
        if let Some(functional) = functional {
            self.join(functional);
        }
        let route = [Some(route), functional]
            .into_iter()
            .flatten()
            .find(|route| {
                let Some(item) = self.outstanding.get(route) else {
                    return false;
                };
                if item.expired(first, now) {
                    self.outstanding.remove(route);
                    return false;
                }
                item.answered_by(data)
            })?;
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
            return None;
        }
        let item = self.outstanding.remove(&route)?;
        let exchange = Exchange {
            route,
            request: item.request,
            result: label,
            pending: item.pending,
            first_response_ns: elapsed(item.start, item.first?),
            elapsed_ns: elapsed(item.start, event.timestamp),
            value: catalog.decode(data),
            frames: item.group.ids,
            omitted: item.group.omitted,
        };
        Some((exchange, item.sid, item.data))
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
