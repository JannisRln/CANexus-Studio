//! Correlation is source-local and happens before view filtering or sorting.
use crate::names::{payload, Label, Stage};
use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, Observed, RawEventId},
    time::EventTimestamp,
    uds::codec::sid,
};
use std::{collections::HashMap, time::Duration};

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

struct Outstanding {
    request: Label,
    start: EventTimestamp,
    first: Option<EventTimestamp>,
    since: Duration,
    sid: u8,
    /// The request itself, except for SecurityAccess.
    data: Option<Vec<u8>>,
    echo: Vec<u8>,
    pending: u32,
    group: Group,
    last: EventTimestamp,
}
#[derive(Default)]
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
}
impl Tracker {
    pub fn clear(&mut self) {
        self.outstanding.clear();
        self.fragments.clear();
    }
    pub fn drop_route(&mut self, route: Route) {
        self.outstanding.remove(&route);
        self.fragments.remove(&route);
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
            self.drop_route(route);
        }
        let label = payload(data, response, Stage::Complete)?;
        if !response {
            let echo = match data {
                [sid::READ_DID, hi, lo] | [sid::WRITE_DID, hi, lo, ..] => vec![*hi, *lo],
                [sid::READ_DID, ..] => return None,
                [sid::ROUTINE_CONTROL, sub, a, b, ..] => vec![sub & 0x7f, *a, *b],
                [sid::CLEAR_DTC, ..] => vec![],
                [_, sub, ..] => vec![sub & 0x7f],
                _ => return None,
            };
            self.outstanding.insert(
                route,
                Outstanding {
                    request: label,
                    start: event.timestamp,
                    first: None,
                    since: now,
                    sid: data[0],
                    data: (data[0] != sid::SECURITY_ACCESS).then(|| data.to_vec()),
                    echo,
                    pending: 0,
                    group,
                    last: event.timestamp,
                },
            );
            return None;
        }
        let item = self.outstanding.get_mut(&route)?;
        if now.saturating_sub(item.since) >= Duration::from_secs(5)
            || elapsed(item.last, first).is_some_and(|ns| ns >= 5_000_000_000)
            || first.delta_ticks(item.last).is_some_and(|ticks| ticks < 0)
        {
            self.drop_route(route);
            return None;
        }
        let negative = data[0] == sid::NEGATIVE;
        if negative {
            if data[1] != item.sid {
                return None;
            }
        } else if data[0] != item.sid + sid::POSITIVE_OFFSET || !data[1..].starts_with(&item.echo) {
            return None;
        }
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
