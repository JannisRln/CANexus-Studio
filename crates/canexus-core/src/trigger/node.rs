//! Compiled, stateful condition nodes.

use std::{collections::VecDeque, sync::Arc, time::Duration};

use super::condition::{
    BusCondition, Condition, FrameCondition, SignalCondition, SignalTest, TimeCondition,
    ValueCondition,
};
use crate::{
    can::{bus_event::CanBusEvent, CanFrame},
    event::{ChannelId, Observed},
    measurement::runtime::watch::WatchedValue,
    SourceId,
};

/// Result of evaluating one node for one event.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Out {
    pub(crate) level: bool,
    pub(crate) pulse: bool,
}

/// Evaluation context shared by all nodes of one event.
pub(crate) struct Ctx<'a> {
    pub(crate) now: Duration,
    pub(crate) epoch: Duration,
    pub(crate) frame: Option<&'a Observed<CanFrame>>,
    pub(crate) bus: Option<&'a Observed<CanBusEvent>>,
    pub(crate) value: Option<&'a WatchedValue>,
    pub(crate) signal_decode_errors: u64,
    /// Per-frame decode cache keyed by message address; one decode per message.
    pub(crate) cache: &'a mut Vec<(usize, Vec<Sample>)>,
}

/// Decoded state of one signal for the current frame.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Sample {
    /// Not active for this frame (multiplexed out).
    Absent,
    /// Decode failed or value is not finite.
    Invalid,
    /// Physical value.
    Value(f64),
}

#[derive(Debug)]
pub(crate) enum Node {
    Absolute(Duration),
    AfterStart(Duration),
    Periodic {
        period: Duration,
        next: Option<Duration>,
    },
    Frame(FrameCondition),
    Bus(BusCondition),
    Signal {
        cond: Box<SignalCondition>,
        last: Option<f64>,
    },
    Value {
        cond: ValueCondition,
        /// Valid values by the bus they come from.
        last: Vec<(SourceId, ChannelId, f64)>,
    },
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Count {
        child: Box<Node>,
        n: usize,
        window: Duration,
        prev_level: bool,
        hits: VecDeque<Duration>,
    },
    Within {
        child: Box<Node>,
        window: Duration,
        last_true: Option<Duration>,
    },
}

impl Node {
    /// Compiles a validated condition.
    pub(crate) fn compile(condition: &Condition) -> Self {
        match condition {
            Condition::Time(TimeCondition::Absolute(t)) => Self::Absolute(*t),
            Condition::Time(TimeCondition::AfterStart(t)) => Self::AfterStart(*t),
            Condition::Time(TimeCondition::Periodic(p)) => Self::Periodic {
                period: *p,
                next: None,
            },
            Condition::Frame(f) => Self::Frame(f.clone()),
            Condition::Signal(s) => Self::Signal {
                cond: Box::new(s.clone()),
                last: None,
            },
            Condition::Value(v) => Self::Value {
                cond: v.clone(),
                last: Vec::new(),
            },
            Condition::Bus(b) => Self::Bus(*b),
            Condition::And(c) => Self::And(c.iter().map(Self::compile).collect()),
            Condition::Or(c) => Self::Or(c.iter().map(Self::compile).collect()),
            Condition::Not(c) => Self::Not(Box::new(Self::compile(c))),
            Condition::Count { child, n, window } => Self::Count {
                child: Box::new(Self::compile(child)),
                n: *n,
                window: *window,
                prev_level: false,
                hits: VecDeque::new(),
            },
            Condition::Within { child, window } => Self::Within {
                child: Box::new(Self::compile(child)),
                window: *window,
                last_true: None,
            },
        }
    }

    /// Moves remembered times to another clock.
    pub(crate) fn rebase(&mut self, shift: &impl Fn(Duration) -> Duration) {
        match self {
            Self::Absolute(_)
            | Self::AfterStart(_)
            | Self::Frame(_)
            | Self::Bus(_)
            | Self::Signal { .. }
            | Self::Value { .. } => {}
            Self::Periodic { next, .. } => *next = next.map(shift),
            Self::And(children) | Self::Or(children) => {
                for child in children {
                    child.rebase(shift);
                }
            }
            Self::Not(child) => child.rebase(shift),
            Self::Count { child, hits, .. } => {
                child.rebase(shift);
                for hit in hits {
                    *hit = shift(*hit);
                }
            }
            Self::Within {
                child, last_true, ..
            } => {
                child.rebase(shift);
                *last_true = last_true.map(shift);
            }
        }
    }

    pub(crate) fn eval(&mut self, ctx: &mut Ctx<'_>) -> Out {
        match self {
            Self::Absolute(t) => level(ctx.now >= *t),
            Self::AfterStart(d) => level(ctx.now.saturating_sub(ctx.epoch) >= *d),
            Self::Periodic { period, next } => {
                let due = *next.get_or_insert_with(|| ctx.epoch.saturating_add(*period));
                if ctx.now >= due {
                    // Collapse missed periods into one pulse and resync.
                    let elapsed = ctx.now.saturating_sub(ctx.epoch).as_nanos();
                    let periods = elapsed / period.as_nanos().max(1) + 1;
                    let ns = period.as_nanos().saturating_mul(periods);
                    let ns = u64::try_from(ns).unwrap_or(u64::MAX);
                    *next = Some(ctx.epoch.saturating_add(Duration::from_nanos(ns)));
                    pulse()
                } else {
                    Out::default()
                }
            }
            Self::Frame(f) => match ctx.frame {
                Some(obs) if frame_matches(f, obs) => pulse(),
                _ => Out::default(),
            },
            Self::Bus(b) => match ctx.bus {
                Some(event) if b.matches(event) => pulse(),
                _ => Out::default(),
            },
            Self::Signal { cond, last } => eval_signal(cond, last, ctx),
            Self::Value { cond, last } => eval_value(cond, last, ctx),
            Self::And(children) => {
                let mut all = true;
                let mut any_pulse = false;
                for c in children {
                    let o = c.eval(ctx);
                    all &= o.level;
                    any_pulse |= o.pulse;
                }
                Out {
                    level: all,
                    pulse: all && any_pulse,
                }
            }
            Self::Or(children) => {
                let mut any = false;
                let mut any_pulse = false;
                for c in children {
                    let o = c.eval(ctx);
                    any |= o.level;
                    any_pulse |= o.pulse;
                }
                Out {
                    level: any,
                    pulse: any_pulse,
                }
            }
            Self::Not(child) => level(!child.eval(ctx).level),
            Self::Count {
                child,
                n,
                window,
                prev_level,
                hits,
            } => {
                let o = child.eval(ctx);
                let activated = o.pulse || (o.level && !*prev_level);
                *prev_level = o.level;
                if !activated {
                    return Out::default();
                }
                while hits
                    .front()
                    .is_some_and(|t| ctx.now.saturating_sub(*t) > *window)
                {
                    hits.pop_front();
                }
                hits.push_back(ctx.now);
                if hits.len() >= *n {
                    hits.clear();
                    pulse()
                } else {
                    Out::default()
                }
            }
            Self::Within {
                child,
                window,
                last_true,
            } => {
                let o = child.eval(ctx);
                if o.level || o.pulse {
                    *last_true = Some(ctx.now);
                }
                level(last_true.is_some_and(|t| ctx.now.saturating_sub(t) <= *window))
            }
        }
    }
}

const fn level(level: bool) -> Out {
    Out {
        level,
        pulse: false,
    }
}

const fn pulse() -> Out {
    Out {
        level: true,
        pulse: true,
    }
}

fn frame_matches(f: &FrameCondition, obs: &Observed<CanFrame>) -> bool {
    f.channel.is_none_or(|c| c == obs.channel)
        && f.direction.is_none_or(|d| d == obs.direction)
        && f.id.as_ref().is_none_or(|m| m.matches(obs.value.id()))
        && f.data.as_ref().is_none_or(|m| m.matches(obs.value.data()))
}

/// Decodes each message at most once per frame.
fn samples<'c>(
    cond: &SignalCondition,
    frame: &CanFrame,
    cache: &'c mut Vec<(usize, Vec<Sample>)>,
) -> &'c [Sample] {
    let key = Arc::as_ptr(&cond.message) as usize;
    let index = match cache.iter().position(|(k, _)| *k == key) {
        Some(i) => i,
        None => {
            let msg = &cond.message;
            let mut out = vec![Sample::Absent; msg.signals.len()];
            match msg.decode_signals(frame) {
                Err(_) => out.fill(Sample::Invalid),
                Ok(outcomes) => {
                    for o in outcomes {
                        let Some(i) = msg.signals.iter().position(|s| std::ptr::eq(s, o.signal))
                        else {
                            continue;
                        };
                        out[i] = match o.result {
                            Ok(v) if v.physical.is_finite() => Sample::Value(v.physical),
                            _ => Sample::Invalid,
                        };
                    }
                }
            }
            cache.push((key, out));
            cache.len() - 1
        }
    };
    &cache[index].1
}

/// Signal evaluation. Any frame for the message that yields no valid sample
/// for the signal (decode error, non-finite value, or multiplexed out)
/// invalidates the remembered value: `Compare` becomes false and the next
/// valid sample cannot form an edge. Remote frames carry no data and are
/// ignored.
fn eval_signal(cond: &SignalCondition, last: &mut Option<f64>, ctx: &mut Ctx<'_>) -> Out {
    let mut edge = false;
    if let Some(obs) = ctx.frame {
        if obs.channel == cond.channel
            && cond.id.matches(obs.value.id())
            && cond.direction.is_none_or(|d| d == obs.direction)
            && !obs.value.flags().remote
        {
            match samples(cond, &obs.value, ctx.cache)[cond.signal_index] {
                Sample::Value(cur) => {
                    let prev = last.replace(cur);
                    edge = prev.is_some_and(|p| edge_test(cond.test, p, cur));
                }
                Sample::Absent => *last = None,
                Sample::Invalid => {
                    *last = None;
                    ctx.signal_decode_errors += 1;
                }
            }
        }
    }
    match cond.test {
        SignalTest::Compare(op, rhs) => level(last.is_some_and(|v| op.apply(v, rhs))),
        _ if edge => pulse(),
        _ => Out::default(),
    }
}

/// Like [`eval_signal`] for values the host measured. The buses are bounded by
/// the series of the store that decodes them.
fn eval_value(
    cond: &ValueCondition,
    last: &mut Vec<(SourceId, ChannelId, f64)>,
    ctx: &Ctx<'_>,
) -> Out {
    let mut edge = false;
    if let Some(new) = ctx.value.filter(|new| new.signal == cond.signal.key) {
        let known = last
            .iter()
            .position(|(source, channel, _)| (*source, *channel) == (new.source, new.channel));
        match (known, new.value) {
            (Some(index), Some(value)) => {
                let previous = std::mem::replace(&mut last[index].2, value);
                edge = edge_test(cond.test, previous, value);
            }
            (Some(index), None) => {
                last.swap_remove(index);
            }
            (None, Some(value)) => last.push((new.source, new.channel, value)),
            (None, None) => {}
        }
    }
    match cond.test {
        SignalTest::Compare(op, rhs) => level(last.iter().any(|(.., v)| op.apply(*v, rhs))),
        _ if edge => pulse(),
        _ => Out::default(),
    }
}

fn edge_test(test: SignalTest, prev: f64, cur: f64) -> bool {
    match test {
        SignalTest::Compare(..) => false,
        SignalTest::Rising(t) => prev < t && t <= cur,
        SignalTest::Falling(t) => prev >= t && t > cur,
        SignalTest::Crossing(t) => (prev < t && t <= cur) || (prev >= t && t > cur),
        SignalTest::Change => prev != cur,
    }
}
