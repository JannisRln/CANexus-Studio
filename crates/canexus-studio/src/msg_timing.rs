//! Live DBC message timing for the Bus Statistics panel (DEV-032).
//!
//! REQ-CAN-013 and REQ-TIME-001/002/003: per-message cycle-time statistics of
//! received frames, measured on the source-local timestamps of the capture,
//! never on UI or host arrival time. The expected period of a message is its
//! validated DBC `GenMsgCycleTime`; the timeout is an explicit user choice
//! ([`TimeoutChoice`]) and never implied by the period.
//!
//! Data flow: the UI publishes the current DBC priority set and timeout
//! choice into a [`TimingRequest`] (latest wins, revisioned). The capture
//! thread's [`TimingCollector`] picks it up at the statistics tick, builds one
//! bounded [`MessageTimingMonitor`] per observed channel (at most the
//! desktop channel limit) and feeds it every delivered batch before any view
//! filtering. Upstream or relay loss fences every stream, so no period
//! bridges a gap. A new configuration revision or a new capture session
//! starts new monitors.
//!
//! Selection follows the DEV-035 catalog semantics: per channel, the
//! highest-priority enabled DBC whose scope applies defines a message; those
//! with a cycle time are monitored from the start, at most
//! [`MAX_DBC_TIMING_MESSAGES`] over all channels. Keys use the declared
//! payload length (more than 8 bytes selects CAN FD), as in
//! [`canexus_core::statistics::dbc_timing`]. Only received frames are
//! monitored; transmit echoes are not.
//!
//! A message the DBC declares as J1939 also defines the frames of its
//! parameter group from other senders (DEV-046). Which senders exist is not
//! known in advance, so each one gets its own row with its first frame, at most
//! [`MAX_SENDER_ROWS`] over all channels in addition to the messages above. A
//! sender that never transmits is therefore not reported.
//!
//! Every other received data frame is timed too, without an expected period
//! and a timeout: its row also starts with the first frame, at most
//! [`MAX_OTHER_ROWS`] over all channels.
//!
//! The timeout state is evaluated at the newest frame observed on the same
//! channel (same source clock). A channel that falls completely silent
//! therefore keeps its last state; this is observation evidence, not proof
//! that a frame was never transmitted.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use canexus_core::{
    can::{CanFormat, CanFrame, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    statistics::{
        dbc_timing::{timeout_for, TimeoutPolicy, MAX_DBC_TIMING_MESSAGES},
        message_timing::{
            MessageKey, MessageTimingMonitor, PeriodStatistics, RecentTiming, TimeoutState,
            TimingConfig,
        },
        traffic::TrafficChannel,
    },
    time::EventTimestamp,
};

use crate::{
    dbc_library::{set_key, ChannelScope, DbcMessageRef, DbcSet, DbcSlot, FrameMatch},
    send_engine::MAX_DESKTOP_CHANNELS,
};

/// Most channels with their own monitor; further channels are not timed.
const MAX_CHANNELS: usize = MAX_DESKTOP_CHANNELS as usize;

/// Most J1939 identifiers over all channels that are timed in addition to the
/// identifiers in the DBC. The separate limit keeps the latter complete.
pub const MAX_SENDER_ROWS: usize = 1024;

/// Most messages without a cycle time over all channels that are timed.
pub const MAX_OTHER_ROWS: usize = 1024;

/// Timeout policy offered in the panel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TimeoutChoice {
    /// No timeout; only period statistics and the deviation.
    #[default]
    Off,
    /// 1.5 cycle times.
    Cycles150,
    /// Two cycle times.
    Cycles200,
    /// Three cycle times.
    Cycles300,
}

impl TimeoutChoice {
    /// Choices in menu order.
    pub const ALL: [Self; 4] = [Self::Off, Self::Cycles150, Self::Cycles200, Self::Cycles300];

    /// Menu label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Cycles150 => "1.5 \u{d7} cycle time",
            Self::Cycles200 => "2 \u{d7} cycle time",
            Self::Cycles300 => "3 \u{d7} cycle time",
        }
    }

    /// Core policy of this choice.
    #[must_use]
    pub const fn policy(self) -> TimeoutPolicy {
        match self {
            Self::Off => TimeoutPolicy::None,
            Self::Cycles150 => TimeoutPolicy::CycleMultiple { percent: 150 },
            Self::Cycles200 => TimeoutPolicy::CycleMultiple { percent: 200 },
            Self::Cycles300 => TimeoutPolicy::CycleMultiple { percent: 300 },
        }
    }
}

/// Frames that count for the measured periods of a table.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Period {
    /// All since the start of the measurement, or the last jump of a replay.
    #[default]
    Start,
    /// The last ten seconds.
    Last10,
    /// The last minute.
    Last60,
}

/// Lengths of the windows that every monitor keeps, see [`Period::window`].
const WINDOWS: [Duration; 2] = [Duration::from_secs(10), Duration::from_secs(60)];

impl Period {
    /// Choices in menu order.
    pub const ALL: [Self; 3] = [Self::Start, Self::Last10, Self::Last60];

    /// Menu label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Start => "Since start",
            Self::Last10 => "Last 10 s",
            Self::Last60 => "Last 60 s",
        }
    }

    /// Index in [`WINDOWS`].
    const fn window(self) -> Option<usize> {
        match self {
            Self::Start => None,
            Self::Last10 => Some(0),
            Self::Last60 => Some(1),
        }
    }
}

/// What the user chose for the timing table.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TimingChoice {
    /// Limit; a change starts the statistics again.
    pub timeout: TimeoutChoice,
    /// Shown period; only a matter of presentation.
    pub period: Period,
}

/// One configuration published by the UI.
#[derive(Debug)]
pub struct TimingSetup {
    /// DBC priority set; shared, never copied per frame.
    pub dbc: Arc<DbcSet>,
    /// Timeout policy of every monitored message.
    pub policy: TimeoutPolicy,
}

type SetKey = (Vec<(u64, bool, ChannelScope)>, TimeoutChoice);

#[derive(Default)]
struct RequestState {
    revision: u64,
    key: Option<SetKey>,
    setup: Option<Arc<TimingSetup>>,
}

/// UI-to-capture handoff of the timing configuration; the latest wins.
#[derive(Clone, Default)]
pub struct TimingRequest {
    inner: Arc<Mutex<RequestState>>,
}

impl TimingRequest {
    /// Offers the current DBC set and choice; a new revision is published
    /// only when either changed. Cheap enough to call every frame.
    pub fn offer(&self, dbc: &[DbcSlot], choice: TimeoutChoice) -> bool {
        let key = (set_key(dbc), choice);
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if state.key.as_ref() == Some(&key) {
            return false;
        }
        state.revision = state.revision.wrapping_add(1);
        state.key = Some(key);
        state.setup = Some(Arc::new(TimingSetup {
            dbc: Arc::new(dbc.to_vec()),
            policy: choice.policy(),
        }));
        true
    }

    fn latest(&self) -> Option<(u64, Arc<TimingSetup>)> {
        let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .setup
            .as_ref()
            .map(|setup| (state.revision, Arc::clone(setup)))
    }
}

/// Display metadata of one monitored message.
#[derive(Clone, Debug, PartialEq)]
struct RowName {
    name: Arc<str>,
    dbc: Arc<str>,
}

/// Monitor configuration of one channel, in identifier order.
struct ChannelPlan {
    configs: Vec<TimingConfig>,
    names: Vec<RowName>,
    truncated: bool,
}

/// Enabled DBCs that apply to `channel`, highest priority first.
fn channel_slots(set: &DbcSet, channel: ChannelId) -> impl Iterator<Item = &DbcSlot> + Clone {
    set.iter()
        .filter(move |slot| slot.enabled && slot.scope.applies_to(channel))
}

/// Monitor configuration of received frames `id` that `message` defines;
/// `None` without a cycle time.
fn timing_config(
    traffic: TrafficChannel,
    id: CanId,
    message: &DbcMessageRef,
    policy: TimeoutPolicy,
) -> Option<TimingConfig> {
    let cycle = message.cycle_time?;
    let format = if message.message.length > 8 {
        CanFormat::Fd
    } else {
        CanFormat::Classic
    };
    Some(TimingConfig {
        key: MessageKey {
            channel: traffic,
            id,
            direction: EventDirection::Rx,
            format,
            remote: false,
        },
        expected_period: Some(cycle),
        timeout: timeout_for(cycle, policy),
    })
}

/// Configuration and definition of a frame that its DBC matches only by J1939
/// parameter group. As in the Trace, the first DBC that interprets the frame
/// decides.
fn sender_config<'a>(
    setup: &'a TimingSetup,
    event: &Observed<CanFrame>,
) -> Option<(TimingConfig, &'a DbcSlot, &'a DbcMessageRef)> {
    let key = MessageKey::from_observation(event);
    let (slot, found) = channel_slots(&setup.dbc, event.channel)
        .map(|slot| (slot, slot.entry.frame_match(key.id)))
        .find(|(_, found)| found.message().is_some())?;
    let FrameMatch::Pgn(message) = found else {
        return None;
    };
    let config = timing_config(key.channel, key.id, message, setup.policy)?;
    // As for the other rows, the declared length selects the frame format.
    (config.key == key).then_some((config, slot, message))
}

/// Name of a received message without a cycle time, empty if no DBC has it.
fn other_name(setup: &TimingSetup, event: &Observed<CanFrame>) -> RowName {
    let id = event.value.id();
    let found = channel_slots(&setup.dbc, event.channel)
        .find_map(|slot| Some((slot, slot.entry.frame_match(id).message()?)));
    let (name, dbc) = found.map_or(("", ""), |(slot, message)| {
        (message.message.name.as_str(), slot.entry.label.as_str())
    });
    RowName {
        name: Arc::from(name),
        dbc: Arc::from(dbc),
    }
}

/// Selects the cycle-time messages a channel's catalog would interpret.
fn plan_channel(
    set: &DbcSet,
    traffic: TrafficChannel,
    policy: TimeoutPolicy,
    limit: usize,
) -> ChannelPlan {
    let mut selected: Vec<(TimingConfig, RowName)> = Vec::new();
    let mut truncated = false;
    let slots = channel_slots(set, traffic.channel);
    for (index, slot) in slots.clone().enumerate() {
        let dbc: Arc<str> = Arc::from(slot.entry.label.as_str());
        for message in slot.entry.messages.iter() {
            let Some(config) = timing_config(traffic, message.can_id, message, policy) else {
                continue;
            };
            // A higher-priority definition hides this one, with or without
            // a cycle time of its own.
            if slots
                .clone()
                .take(index)
                .any(|earlier| earlier.entry.frame_message(message.can_id).is_some())
            {
                continue;
            }
            if selected.len() >= limit {
                truncated = true;
                continue;
            }
            selected.push((
                config,
                RowName {
                    name: Arc::from(message.message.name.as_str()),
                    dbc: Arc::clone(&dbc),
                },
            ));
        }
    }
    selected.sort_by_key(|(config, _)| (config.key.id.is_extended(), config.key.id.raw()));
    let (configs, names) = selected.into_iter().unzip();
    ChannelPlan {
        configs,
        names,
        truncated,
    }
}

/// Number of distinct (channel scope independent) messages with a cycle
/// time in the enabled DBCs; zero means nothing can ever be monitored.
fn cycle_messages(set: &DbcSet) -> usize {
    let mut ids = HashSet::new();
    for slot in set.iter().filter(|slot| slot.enabled) {
        for message in slot.entry.messages.iter() {
            if message.cycle_time.is_some() {
                ids.insert(message.can_id);
            }
        }
    }
    ids.len()
}

/// Monitor of the messages that also keeps the last seconds.
fn monitor(configs: &[TimingConfig]) -> Option<MessageTimingMonitor> {
    let monitor = MessageTimingMonitor::new(configs).ok()?;
    Some(monitor.with_windows(&WINDOWS))
}

struct ChannelTiming {
    traffic: TrafficChannel,
    monitor: Option<MessageTimingMonitor>,
    names: Vec<RowName>,
    /// Rows from the DBC plan; the following ones started with a frame.
    planned: usize,
    /// A DBC of this channel declares J1939 messages.
    j1939: bool,
    /// Newest frame time of this channel: the "now" of its timeout state.
    newest: Option<EventTimestamp>,
}

/// One row of the published timing table.
#[derive(Clone, Debug, PartialEq)]
pub struct TimingRow {
    /// Desktop channel id (0 is "CAN 1").
    pub channel: u32,
    /// Message name in the defining DBC.
    pub name: Arc<str>,
    /// Label of the defining DBC; empty, as the name, if none defines it.
    pub dbc: Arc<str>,
    /// Identifier.
    pub id: CanId,
    /// Monitored frame format.
    pub format: CanFormat,
    /// DBC cycle time.
    pub expected: Option<Duration>,
    /// Timeout limit, `None` when off.
    pub timeout: Option<Duration>,
    /// Matching received frames.
    pub observations: u64,
    /// Loss or clock fences of this stream.
    pub discontinuities: u64,
    /// Period statistics, `None` before the second comparable frame.
    pub periods: Option<PeriodStatistics>,
    /// The same for the last seconds before the newest frame of the channel,
    /// see [`Self::measured`].
    pub recent: [RecentTiming; WINDOWS.len()],
    /// The newest received frame of the message.
    pub newest: Option<RawEventId>,
    /// Timeout state at the newest frame of the channel.
    pub state: TimeoutState,
}

impl TimingRow {
    /// Frames and period statistics within `period`.
    #[must_use]
    pub fn measured(&self, period: Period) -> RecentTiming {
        period.window().map_or(
            RecentTiming {
                observations: self.observations,
                periods: self.periods,
            },
            |window| self.recent[window],
        )
    }

    /// Signed mean deviation from the cycle time in ns within `period`.
    #[must_use]
    pub fn mean_error_ns(&self, period: Period) -> Option<f64> {
        let mean = self.measured(period).periods?.mean_ns;
        Some(mean - self.expected?.as_nanos() as f64)
    }
}

/// Published timing table of one capture session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TimingSnapshot {
    /// A DBC configuration reached the capture.
    pub configured: bool,
    /// Messages with a cycle time in the enabled DBCs.
    pub cycle_messages: usize,
    /// Timeout policy of the rows.
    pub policy: Option<TimeoutPolicy>,
    /// Rows in channel, then identifier order; shared, so the UI copies a
    /// snapshot every frame without copying the rows.
    pub rows: Arc<[TimingRow]>,
    /// More cycle-time messages existed than [`MAX_DBC_TIMING_MESSAGES`].
    pub truncated: bool,
    /// More J1939 senders were received than [`MAX_SENDER_ROWS`].
    pub senders_truncated: bool,
    /// More messages without a cycle time were received than
    /// [`MAX_OTHER_ROWS`].
    pub others_truncated: bool,
    /// Capture loss events that fenced every stream.
    pub loss_fences: u64,
    /// Channels seen beyond the timed channel limit.
    pub untimed_channels: bool,
    /// The rows come from an offline replay, not a live measurement.
    pub replay: bool,
    /// Period that a view shows. The capture always publishes all of them;
    /// the host sets the one the user chose.
    pub period: Period,
}

/// Capture-thread consumer; a new one is created for every session.
#[derive(Default)]
pub struct TimingCollector {
    request: Option<TimingRequest>,
    revision: Option<u64>,
    setup: Option<Arc<TimingSetup>>,
    cycle_messages: usize,
    channels: Vec<ChannelTiming>,
    truncated: bool,
    /// Rows of further J1939 senders over all channels.
    senders: usize,
    senders_truncated: bool,
    /// Rows without a cycle time over all channels.
    others: usize,
    others_truncated: bool,
    loss_seen: u64,
    loss_fences: u64,
    untimed_channels: bool,
    replay: bool,
}

impl TimingCollector {
    /// Creates a collector that follows `request`.
    #[must_use]
    pub fn new(request: TimingRequest) -> Self {
        Self {
            request: Some(request),
            ..Self::default()
        }
    }

    /// Creates a collector for an offline replay that follows `request`.
    #[must_use]
    pub fn for_replay(request: TimingRequest) -> Self {
        Self {
            replay: true,
            ..Self::new(request)
        }
    }

    /// Discards every stream (replay seek or range change): the next frames
    /// start new monitors with the current configuration.
    pub fn restart(&mut self) {
        self.channels.clear();
        self.truncated = false;
        self.forget_received();
        self.untimed_channels = false;
        self.loss_fences = 0;
    }

    /// The rows that started with a received frame are gone.
    fn forget_received(&mut self) {
        self.senders = 0;
        self.senders_truncated = false;
        self.others = 0;
        self.others_truncated = false;
    }

    /// Applies a newer configuration revision, if any, with new monitors;
    /// returns whether one was applied.
    pub fn refresh(&mut self) -> bool {
        let Some((revision, setup)) = self.request.as_ref().and_then(TimingRequest::latest) else {
            return false;
        };
        if self.revision == Some(revision) {
            return false;
        }
        self.revision = Some(revision);
        self.cycle_messages = cycle_messages(&setup.dbc);
        self.setup = Some(setup);
        self.truncated = false;
        self.forget_received();
        let mut budget = MAX_DBC_TIMING_MESSAGES;
        for index in 0..self.channels.len() {
            budget = self.rebuild(index, budget);
        }
        true
    }

    /// Rebuilds the monitor of channel `index` with at most `budget` keys;
    /// returns the remaining budget.
    fn rebuild(&mut self, index: usize, budget: usize) -> usize {
        let channel = &mut self.channels[index];
        channel.monitor = None;
        channel.names.clear();
        channel.planned = 0;
        channel.j1939 = false;
        let Some(setup) = &self.setup else {
            return budget;
        };
        let plan = plan_channel(&setup.dbc, channel.traffic, setup.policy, budget);
        self.truncated |= plan.truncated;
        let used = plan.configs.len();
        // An empty plan is valid: this channel has no cycle-time message.
        channel.monitor = monitor(&plan.configs);
        channel.names = plan.names;
        channel.planned = used;
        channel.j1939 = channel_slots(&setup.dbc, channel.traffic.channel).any(|slot| {
            slot.entry
                .messages
                .iter()
                .any(|message| message.pgn.is_some())
        });
        budget - used
    }

    fn planned(&self) -> usize {
        self.channels.iter().map(|channel| channel.planned).sum()
    }

    fn row_count(&self) -> usize {
        self.channels
            .iter()
            .map(|channel| channel.names.len())
            .sum()
    }

    /// Starts a row on channel `index` for a message that is not in the plan:
    /// of a further J1939 sender or without a cycle time. The frame is its
    /// first observation.
    fn add_received(&mut self, index: usize, event: &Observed<CanFrame>, shown: RawEventId) {
        let Some(setup) = &self.setup else {
            return;
        };
        let channel = &mut self.channels[index];
        let sender = channel
            .j1939
            .then(|| sender_config(setup, event))
            .flatten()
            .map(|(config, slot, message)| {
                let name = RowName {
                    name: Arc::from(message.message.name.as_str()),
                    dbc: Arc::from(slot.entry.label.as_str()),
                };
                (config, name)
            });
        let (rows, limit, truncated) = if sender.is_some() {
            (
                &mut self.senders,
                MAX_SENDER_ROWS,
                &mut self.senders_truncated,
            )
        } else {
            (&mut self.others, MAX_OTHER_ROWS, &mut self.others_truncated)
        };
        if *rows >= limit {
            *truncated = true;
            return;
        }
        let (config, name) = sender.unwrap_or_else(|| {
            let config = TimingConfig {
                key: MessageKey::from_observation(event),
                expected_period: None,
                timeout: None,
            };
            (config, other_name(setup, event))
        });
        let added = match &mut channel.monitor {
            Some(monitor) => monitor.add(config).is_ok(),
            // No message of this channel may have a cycle time.
            None => {
                channel.monitor = monitor(&[config]);
                channel.monitor.is_some()
            }
        };
        if added {
            *rows += 1;
            channel.names.push(name);
            if let Some(monitor) = &mut channel.monitor {
                monitor.observe_as(event, shown);
            }
        }
    }

    /// Observes delivered frames in order. Without a configuration this is a
    /// no-op; otherwise only the first frame of a new channel or message
    /// allocates.
    pub fn observe(&mut self, events: &[Observed<CanFrame>]) {
        self.observe_as(events.iter().map(|event| (event, event.id)));
    }

    /// [`observe`](Self::observe) for frames that the views show with other
    /// numbers.
    pub fn observe_as<'a>(
        &mut self,
        events: impl IntoIterator<Item = (&'a Observed<CanFrame>, RawEventId)>,
    ) {
        if self.setup.is_none() {
            return;
        }
        for (event, shown) in events {
            let traffic = TrafficChannel {
                source: event.id.source,
                channel: event.channel,
            };
            let index = match self.channels.iter().position(|c| c.traffic == traffic) {
                Some(index) => index,
                None if self.channels.len() < MAX_CHANNELS => {
                    self.channels.push(ChannelTiming {
                        traffic,
                        monitor: None,
                        names: Vec::new(),
                        planned: 0,
                        j1939: false,
                        newest: None,
                    });
                    let index = self.channels.len() - 1;
                    let budget = MAX_DBC_TIMING_MESSAGES.saturating_sub(self.planned());
                    self.rebuild(index, budget);
                    index
                }
                None => {
                    self.untimed_channels = true;
                    continue;
                }
            };
            let channel = &mut self.channels[index];
            channel.newest = Some(event.timestamp);
            if event.direction == EventDirection::Rx {
                let timed = channel
                    .monitor
                    .as_mut()
                    .is_some_and(|monitor| monitor.observe_as(event, shown));
                if !timed && !event.value.flags().remote {
                    self.add_received(index, event, shown);
                }
            }
        }
    }

    /// Fences every stream when the cumulative capture loss `total` grew;
    /// the affected channel is unknown, so no stream may bridge the gap.
    pub fn note_loss(&mut self, total: u64) {
        if total <= self.loss_seen {
            return;
        }
        self.loss_seen = total;
        self.note_gap();
    }

    /// Fences every stream at one known gap in the input, such as a replayed
    /// record that could not be read; counted with the loss fences.
    pub fn note_gap(&mut self) {
        self.loss_fences = self.loss_fences.saturating_add(1);
        for channel in &mut self.channels {
            if let Some(monitor) = &mut channel.monitor {
                monitor.mark_gap();
            }
        }
    }

    /// Current table in channel, then identifier order.
    #[must_use]
    pub fn snapshot(&self) -> TimingSnapshot {
        let mut channels: Vec<&ChannelTiming> = self.channels.iter().collect();
        channels
            .sort_by_key(|channel| (channel.traffic.channel.get(), channel.traffic.source.get()));
        let mut rows = Vec::with_capacity(self.row_count());
        for channel in channels {
            let Some(monitor) = &channel.monitor else {
                continue;
            };
            let first = rows.len();
            for (index, (timing, name)) in monitor.rows().iter().zip(&channel.names).enumerate() {
                let state = match (timing.config.timeout, channel.newest) {
                    (None, _) => TimeoutState::Disabled,
                    (Some(_), None) => TimeoutState::Unknown,
                    (Some(_), Some(now)) => timing.timeout_state(now),
                };
                rows.push(TimingRow {
                    channel: channel.traffic.channel.get(),
                    name: Arc::clone(&name.name),
                    dbc: Arc::clone(&name.dbc),
                    id: timing.config.key.id,
                    format: timing.config.key.format,
                    expected: timing.config.expected_period,
                    timeout: timing.config.timeout,
                    observations: timing.observations,
                    discontinuities: timing.discontinuities,
                    periods: timing.periods,
                    recent: std::array::from_fn(|window| {
                        channel.newest.map_or_else(RecentTiming::default, |now| {
                            monitor.recent(index, window, now)
                        })
                    }),
                    newest: timing.newest,
                    state,
                });
            }
            // The received messages were appended in order of arrival.
            rows[first..].sort_by_key(|row: &TimingRow| (row.id.is_extended(), row.id.raw()));
        }
        TimingSnapshot {
            configured: self.setup.is_some(),
            cycle_messages: self.cycle_messages,
            policy: self.setup.as_ref().map(|setup| setup.policy),
            rows: rows.into(),
            truncated: self.truncated,
            senders_truncated: self.senders_truncated,
            others_truncated: self.others_truncated,
            loss_fences: self.loss_fences,
            untimed_channels: self.untimed_channels,
            replay: self.replay,
            period: Period::default(),
        }
    }
}

/// Identifier text, `0x123` or `0x1ABCDE x` for extended identifiers.
#[must_use]
pub fn id_text(id: CanId) -> String {
    if id.is_extended() {
        format!("0x{:X} x", id.raw())
    } else {
        format!("0x{:X}", id.raw())
    }
}

/// Milliseconds with two decimals; an em dash when unavailable.
#[must_use]
pub fn ms_text(ns: Option<f64>) -> String {
    ns.filter(|value| value.is_finite())
        .map_or_else(|| "\u{2014}".to_owned(), |ns| format!("{:.2} ms", ns / 1e6))
}

/// Signed deviation in milliseconds; an em dash when unavailable.
#[must_use]
pub fn deviation_text(ns: Option<f64>) -> String {
    ns.filter(|value| value.is_finite()).map_or_else(
        || "\u{2014}".to_owned(),
        |ns| format!("{:+.2} ms", ns / 1e6),
    )
}

/// Text of the timeout cell.
#[must_use]
pub fn state_text(row: &TimingRow) -> &'static str {
    match row.state {
        TimeoutState::Disabled => "\u{2014}",
        TimeoutState::Unknown if row.observations == 0 => "Not seen",
        TimeoutState::Unknown => "Unknown (gap)",
        TimeoutState::WithinLimit => "OK",
        TimeoutState::Exceeded => "Timeout",
    }
}

/// Whether a row matches a case-insensitive name, DBC or identifier query.
#[must_use]
pub fn row_matches(row: &TimingRow, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let query = query.to_lowercase();
    row.name.to_lowercase().contains(&query)
        || row.dbc.to_lowercase().contains(&query)
        || id_text(row.id).to_lowercase().contains(&query)
}

/// Display order (stable within a rank, so channel and identifier order
/// remain): timeouts, streams after a gap, received streams, and last the
/// messages never seen on a channel. A DBC that applies to every channel
/// lists each message per channel, so unseen rows are often expected.
#[must_use]
pub fn attention_rank(row: &TimingRow) -> u8 {
    match row.state {
        TimeoutState::Exceeded => 0,
        _ if row.observations == 0 => 3,
        TimeoutState::Unknown => 1,
        _ => 2,
    }
}

/// Channel identity of a row for the panel, for example `CAN 1`.
#[must_use]
pub fn channel_text(channel: u32) -> String {
    format!("CAN {}", channel.saturating_add(1))
}

/// Sortable columns of the timing table, in header order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingColumn {
    Channel,
    Message,
    Id,
    Cycle,
    Received,
    Mean,
    Min,
    Max,
    Jitter,
    Deviation,
    Timeout,
}

impl TimingColumn {
    /// Every column, in header order.
    pub const ALL: [Self; 11] = [
        Self::Channel,
        Self::Message,
        Self::Id,
        Self::Cycle,
        Self::Received,
        Self::Mean,
        Self::Min,
        Self::Max,
        Self::Jitter,
        Self::Deviation,
        Self::Timeout,
    ];
}

/// Display order of one timing table view. The default (no column) puts
/// timeouts first and never-seen messages last.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TimingSort {
    /// Sorted column, `None` for the default attention order.
    pub column: Option<TimingColumn>,
    /// Descending instead of ascending.
    pub descending: bool,
}

impl TimingSort {
    /// Next order after a click on `column`: ascending, then descending,
    /// then back to the default order.
    #[must_use]
    pub fn clicked(self, column: TimingColumn) -> Self {
        match (self.column == Some(column), self.descending) {
            (false, _) => Self {
                column: Some(column),
                descending: false,
            },
            (true, false) => Self {
                column: Some(column),
                descending: true,
            },
            (true, true) => Self::default(),
        }
    }
}

/// Orders by present values in the requested direction; rows without a
/// value always follow, whatever the direction.
fn present_first<T>(
    a: Option<T>,
    b: Option<T>,
    descending: bool,
    compare: impl FnOnce(&T, &T) -> std::cmp::Ordering,
) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Some(a), Some(b)) => {
            let order = compare(&a, &b);
            if descending {
                order.reverse()
            } else {
                order
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite())
}

fn compare_rows(
    a: &TimingRow,
    b: &TimingRow,
    TimingSort { descending, .. }: TimingSort,
    column: TimingColumn,
    period: Period,
) -> std::cmp::Ordering {
    let compare = |a, b| present_first(finite(a), finite(b), descending, f64::total_cmp);
    let float = |value: fn(PeriodStatistics) -> f64| {
        let of = |row: &TimingRow| row.measured(period).periods.map(value);
        compare(of(a), of(b))
    };
    match column {
        TimingColumn::Channel => {
            present_first(Some(a.channel), Some(b.channel), descending, Ord::cmp)
        }
        TimingColumn::Message => present_first(Some(&a.name), Some(&b.name), descending, |a, b| {
            a.chars()
                .flat_map(char::to_lowercase)
                .cmp(b.chars().flat_map(char::to_lowercase))
        }),
        TimingColumn::Id => present_first(
            Some((a.id.raw(), a.id.is_extended())),
            Some((b.id.raw(), b.id.is_extended())),
            descending,
            Ord::cmp,
        ),
        TimingColumn::Cycle => present_first(a.expected, b.expected, descending, Ord::cmp),
        TimingColumn::Received => present_first(
            Some(a.measured(period).observations),
            Some(b.measured(period).observations),
            descending,
            Ord::cmp,
        ),
        TimingColumn::Mean => float(|periods| periods.mean_ns),
        TimingColumn::Min => float(|periods| periods.minimum_ns),
        TimingColumn::Max => float(|periods| periods.maximum_ns),
        TimingColumn::Jitter => float(PeriodStatistics::jitter_stddev_ns),
        TimingColumn::Deviation => compare(a.mean_error_ns(period), b.mean_error_ns(period)),
        TimingColumn::Timeout => {
            let rank = |row: &TimingRow| (row.observations > 0).then(|| attention_rank(row));
            present_first(rank(a), rank(b), descending, Ord::cmp)
        }
    }
}

/// Sorts `rows` (in snapshot order) for display: attention order first, so
/// equal values of a sorted column keep it, then the sorted column if any.
pub fn order_rows(rows: &mut [&TimingRow], sort: TimingSort, period: Period) {
    rows.sort_by_key(|row| attention_rank(row));
    if let Some(column) = sort.column {
        rows.sort_by(|a, b| compare_rows(a, b, sort, column, period));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbc_library::{import_text, DEMO_DBC};
    use canexus_core::{
        can::CanFrameFlags,
        dbc::DbcSourceId,
        event::RawEventId,
        time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
        SourceId,
    };

    const CYCLES: &str = r#"VERSION ""
NS_ :
BS_:
BU_: ECU
BO_ 256 Fast: 8 ECU
 SG_ A : 0|8@1+ (1,0) [0|255] "" Vector__XXX
BO_ 512 Slow: 8 ECU
 SG_ B : 0|8@1+ (1,0) [0|255] "" Vector__XXX
BO_ 768 NoCycle: 8 ECU
 SG_ C : 0|8@1+ (1,0) [0|255] "" Vector__XXX
BA_DEF_ BO_ "GenMsgCycleTime" INT 0 65535;
BA_DEF_DEF_ "GenMsgCycleTime" 0;
BA_ "GenMsgCycleTime" BO_ 256 10;
BA_ "GenMsgCycleTime" BO_ 512 100;
"#;

    fn slot(id: u64, text: &str, scope: ChannelScope, enabled: bool) -> DbcSlot {
        DbcSlot {
            entry: Arc::new(
                import_text(DbcSourceId::new(id), format!("dbc{id}"), None, text, false).unwrap(),
            ),
            scope,
            enabled,
        }
    }

    fn frame(channel: u32, id: u16, ms: u64, sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(channel),
            timestamp: EventTimestamp::new(
                ms,
                ClockDomainId::new(1),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                8,
                &[0; 8],
            )
            .unwrap(),
        }
    }

    /// J1939 DBC with one sender (address 0) of parameter group 0xF004.
    fn j1939(name: &str, cycle: u32) -> String {
        format!(
            "BO_ 2565866496 {name}: 8 ECU\n SG_ Speed : 0|8@1+ (1,0) [0|250] \"\" ECU\n\n\
             BA_DEF_ \"ProtocolType\" STRING ;\n\
             BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 10000;\n\
             BA_ \"ProtocolType\" \"J1939\";\n\
             BA_ \"GenMsgCycleTime\" BO_ 2565866496 {cycle};\n"
        )
    }

    fn extended(channel: u32, id: u32, ms: u64, sequence: u64) -> Observed<CanFrame> {
        let id = CanId::extended(id).unwrap();
        Observed {
            value: CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &[0; 8]).unwrap(),
            ..frame(channel, 0, ms, sequence)
        }
    }

    fn collector(set: DbcSet, choice: TimeoutChoice) -> (TimingCollector, TimingRequest) {
        let request = TimingRequest::default();
        assert!(request.offer(&set, choice));
        let mut collector = TimingCollector::new(request.clone());
        collector.refresh();
        (collector, request)
    }

    /// The rows with a cycle time.
    fn cyclic(timing: &TimingCollector) -> Vec<TimingRow> {
        let rows = timing.snapshot().rows;
        let rows = rows.iter().filter(|row| row.expected.is_some());
        rows.cloned().collect()
    }

    #[test]
    fn messages_without_a_cycle_time_are_timed_from_their_first_frame() {
        let set = vec![slot(1, CYCLES, ChannelScope::Channel(0), true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Cycles150);
        let mut remote = frame(0, 0x400, 1, 1);
        let flags = CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        };
        remote.value = CanFrame::new(remote.value.id(), flags, 0, &[]).unwrap();
        timing.observe(&[
            frame(0, 0x300, 0, 0),
            remote,
            frame(1, 0x100, 2, 2),
            frame(0, 0x300, 7, 3),
            frame(0, 0x300, 20, 4),
        ]);
        let snapshot = timing.snapshot();
        let others: Vec<_> = snapshot
            .rows
            .iter()
            .filter(|row| row.expected.is_none())
            .map(|row| (row.channel, row.id.raw(), &*row.name, row.observations))
            .collect();
        // The DBC does not apply to the second channel.
        assert_eq!(others, [(0, 0x300, "NoCycle", 3), (1, 0x100, "", 1)]);
        let row = snapshot.rows.iter().find(|row| row.id.raw() == 0x300);
        let row = row.unwrap();
        assert_eq!(row.periods.unwrap().mean_ns, 10e6);
        assert_eq!(row.periods.unwrap().maximum_at.sequence, 4);
        assert_eq!(row.mean_error_ns(Period::Start), None);
        assert_eq!(row.state, TimeoutState::Disabled);

        // They are bounded and do not take the place of others.
        timing.restart();
        let flood: Vec<_> = (0..=MAX_OTHER_ROWS as u16)
            .map(|n| frame(1, n, u64::from(n), u64::from(n)))
            .collect();
        timing.observe(&flood[..MAX_OTHER_ROWS]);
        assert!(!timing.snapshot().others_truncated);
        timing.observe(&flood[MAX_OTHER_ROWS..]);
        timing.observe(&[frame(0, 0x100, 5_000, 5_000)]);
        let snapshot = timing.snapshot();
        assert!(snapshot.others_truncated && !snapshot.truncated);
        assert_eq!(snapshot.rows.len(), MAX_OTHER_ROWS + 2);
        assert_eq!(cyclic(&timing)[0].observations, 1);
    }

    #[test]
    fn dbc_cycle_times_become_rows_with_period_statistics() {
        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Cycles150);
        let batch: Vec<_> = [0, 10, 21, 30]
            .into_iter()
            .enumerate()
            .map(|(n, ms)| frame(0, 0x100, ms, n as u64))
            .collect();
        timing.observe(&batch);
        let snapshot = timing.snapshot();
        assert!(snapshot.configured);
        assert_eq!(snapshot.cycle_messages, 2);
        // NoCycle (0x300) is not monitored.
        let names: Vec<_> = snapshot.rows.iter().map(|row| &*row.name).collect();
        assert_eq!(names, ["Fast", "Slow"]);
        let fast = &snapshot.rows[0];
        assert_eq!(fast.observations, 4);
        assert_eq!(fast.expected, Some(Duration::from_millis(10)));
        assert_eq!(fast.timeout, Some(Duration::from_millis(15)));
        let periods = fast.periods.unwrap();
        assert_eq!(periods.count, 3);
        assert!((periods.minimum_ns - 9e6).abs() < 1.0);
        assert!((periods.maximum_ns - 11e6).abs() < 1.0);
        assert_eq!(fast.newest, Some(batch[3].id));
        assert!(batch.iter().any(|event| event.id == periods.maximum_at));
        assert!(fast.mean_error_ns(Period::Start).unwrap().abs() < 1.0);
        assert_eq!(fast.state, TimeoutState::WithinLimit);
        assert_eq!(state_text(fast), "OK");
        assert_eq!(ms_text(Some(periods.mean_ns)), "10.00 ms");
        // The Trace names the same values.
        let shown = crate::trace_timing::details(Some(&snapshot), &batch[0]).unwrap();
        let shown: Vec<_> = shown.iter().map(|(_, value)| value.as_str()).collect();
        assert_eq!(
            shown,
            [
                "10.00 ms",
                "10.00 ms (9.00 ms to 11.00 ms)",
                "+0.00 ms",
                "0.82 ms",
                "OK (limit 15.00 ms, 1.5 \u{d7} cycle time)",
                "4"
            ]
        );
        // Slow was never received on this channel.
        assert_eq!(snapshot.rows[1].state, TimeoutState::Unknown);
        assert_eq!(state_text(&snapshot.rows[1]), "Not seen");
        assert_eq!(attention_rank(&snapshot.rows[1]), 3);
    }

    #[test]
    fn the_last_seconds_show_a_disturbance_that_the_totals_hide() {
        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        // A minute at 10 ms, then twenty seconds at 14 ms.
        let times = (0..6_000).map(|n| n * 10);
        let times = times.chain((0..1_400).map(|n| 60_000 + n * 14));
        for (n, ms) in times.enumerate() {
            timing.observe(&[frame(0, 0x100, ms, n as u64)]);
        }
        let mut snapshot = timing.snapshot();
        let fast = snapshot.rows[0].clone();
        let mean = |period| fast.measured(period).periods.unwrap().mean_ns / 1e6;
        assert_eq!(fast.measured(Period::Start).observations, 7_400);
        assert!((mean(Period::Start) - 10.75).abs() < 0.01);
        assert!((mean(Period::Last10) - 14.0).abs() < 1e-6);
        assert!((fast.mean_error_ns(Period::Last10).unwrap() - 4e6).abs() < 1.0);
        let received = fast.measured(Period::Last10).observations;
        assert!((9_500 / 14..=10_000 / 14 + 1).contains(&received));
        assert!((57_000 / 14 / 4..6_000).contains(&fast.measured(Period::Last60).observations));
        // The Trace shows the chosen period too.
        snapshot.period = Period::Last10;
        let event = frame(0, 0x100, 0, 0);
        let shown = crate::trace_timing::details(Some(&snapshot), &event).unwrap();
        assert_eq!(shown[1], ("Period", "Last 10 s".to_owned()));
        assert_eq!(shown[2].1, "14.00 ms (14.00 ms to 14.00 ms)");
        // Silent for a while, the message leaves the last seconds.
        timing.observe(&[frame(0, 0x200, 95_000, 9_999)]);
        let recent = timing.snapshot().rows[0].measured(Period::Last10);
        assert_eq!(recent, RecentTiming::default());
    }

    #[test]
    fn timeout_is_judged_at_the_newest_frame_of_the_channel() {
        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Cycles200);
        timing.observe(&[frame(0, 0x100, 0, 0), frame(0, 0x100, 10, 1)]);
        // Another message keeps the channel clock running past 2 x 10 ms.
        timing.observe(&[frame(0, 0x200, 31, 2)]);
        let snapshot = timing.snapshot();
        let fast = &snapshot.rows[0];
        assert_eq!(fast.state, TimeoutState::Exceeded);
        assert_eq!(state_text(fast), "Timeout");
        assert_eq!(attention_rank(fast), 0);
        // Exactly on the limit is still within it.
        timing.observe(&[frame(0, 0x100, 40, 3), frame(0, 0x200, 60, 4)]);
        assert_eq!(timing.snapshot().rows[0].state, TimeoutState::WithinLimit);
    }

    #[test]
    fn off_reports_no_timeout_and_loss_fences_every_stream() {
        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        timing.observe(&[frame(0, 0x100, 0, 0), frame(0, 0x100, 10, 1)]);
        timing.note_loss(3);
        // The period across the gap (500 ms) must not be counted.
        timing.observe(&[frame(0, 0x100, 510, 2), frame(0, 0x100, 520, 3)]);
        timing.note_loss(3);
        let snapshot = timing.snapshot();
        let fast = &snapshot.rows[0];
        assert_eq!(fast.state, TimeoutState::Disabled);
        assert_eq!(state_text(fast), "\u{2014}");
        assert_eq!(fast.periods.unwrap().count, 2);
        assert!((fast.periods.unwrap().maximum_ns - 10e6).abs() < 1.0);
        assert_eq!(fast.discontinuities, 1);
        assert_eq!(snapshot.loss_fences, 1, "unchanged totals do not fence");
    }

    #[test]
    fn priority_scope_and_enable_follow_the_catalog() {
        // dbc2 redefines 0x100 without a cycle time and has priority on
        // channel 1 only; a disabled DBC never claims a message.
        let other = r#"VERSION ""
NS_ :
BS_:
BU_: ECU
BO_ 256 Other: 8 ECU
 SG_ A : 0|8@1+ (1,0) [0|255] "" Vector__XXX
"#;
        let set = vec![
            slot(3, other, ChannelScope::All, false),
            slot(2, other, ChannelScope::Channel(1), true),
            slot(1, CYCLES, ChannelScope::All, true),
        ];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        timing.observe(&[frame(0, 0x100, 0, 0), frame(1, 0x100, 0, 1)]);
        let snapshot = timing.snapshot();
        let rows: Vec<_> = snapshot
            .rows
            .iter()
            .map(|row| (row.channel, &*row.name))
            .collect();
        // Received there, so it is timed without a cycle time.
        assert_eq!(rows, [(0, "Fast"), (0, "Slow"), (1, "Other"), (1, "Slow")]);
    }

    #[test]
    fn a_new_revision_restarts_monitors_and_unchanged_offers_are_ignored() {
        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let (mut timing, request) = collector(set.clone(), TimeoutChoice::Off);
        timing.observe(&[frame(0, 0x100, 0, 0), frame(0, 0x100, 10, 1)]);
        assert!(!request.offer(&set, TimeoutChoice::Off), "same key");
        timing.refresh();
        assert_eq!(timing.snapshot().rows[0].observations, 2);
        assert!(request.offer(&set, TimeoutChoice::Cycles300));
        timing.refresh();
        let snapshot = timing.snapshot();
        assert_eq!(snapshot.rows[0].observations, 0);
        assert_eq!(snapshot.rows[0].timeout, Some(Duration::from_millis(30)));
        assert_eq!(
            snapshot.policy,
            Some(TimeoutPolicy::CycleMultiple { percent: 300 })
        );
    }

    #[test]
    fn restart_discards_streams_but_keeps_the_configuration() {
        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let request = TimingRequest::default();
        request.offer(&set, TimeoutChoice::Cycles150);
        let mut timing = TimingCollector::for_replay(request);
        timing.refresh();
        timing.observe(&[frame(0, 0x100, 0, 0), frame(0, 0x100, 10, 1)]);
        timing.note_loss(1);
        timing.restart();
        let empty = timing.snapshot();
        assert!(empty.replay && empty.configured && empty.rows.is_empty());
        assert_eq!(empty.loss_fences, 0);
        // Jumping back in time after a seek is not a period.
        timing.observe(&[frame(0, 0x100, 5, 2), frame(0, 0x100, 15, 3)]);
        let rows = timing.snapshot().rows;
        assert_eq!(rows[0].observations, 2);
        assert_eq!(rows[0].periods.unwrap().count, 1);
        assert_eq!(rows[0].timeout, Some(Duration::from_millis(15)));
    }

    #[test]
    fn unconfigured_collector_ignores_frames_and_tx_is_not_timed() {
        let mut timing = TimingCollector::default();
        timing.observe(&[frame(0, 0x100, 0, 0)]);
        assert_eq!(timing.snapshot(), TimingSnapshot::default());

        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        let mut echo = frame(0, 0x100, 0, 0);
        echo.direction = EventDirection::Tx;
        timing.observe(&[echo]);
        assert_eq!(timing.snapshot().rows[0].observations, 0);
    }

    #[test]
    fn every_j1939_sender_gets_its_own_row_with_its_first_frame() {
        let set = vec![slot(1, &j1939("Eec1", 10), ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Cycles200);
        timing.observe(&[
            extended(0, 0x18F0_0400, 0, 0),
            extended(0, 0x18F0_0421, 5, 1),
            extended(0, 0x18F0_0403, 6, 2),
            extended(0, 0x18F0_0400, 10, 3),
            extended(0, 0x18F0_0421, 17, 4),
            // Another parameter group and a standard identifier.
            extended(0, 0x18FE_F121, 18, 5),
            frame(0, 0x100, 27, 6),
        ]);
        let senders = cyclic(&timing);
        let rows: Vec<_> = senders
            .iter()
            .map(|row| (row.id.raw(), &*row.name, row.observations, row.state))
            .collect();
        // In identifier order, not in order of arrival. A sender that goes
        // silent is a timeout although the others still transmit.
        assert_eq!(
            rows,
            [
                (0x18F0_0400, "Eec1", 2, TimeoutState::WithinLimit),
                (0x18F0_0403, "Eec1", 1, TimeoutState::Exceeded),
                (0x18F0_0421, "Eec1", 2, TimeoutState::WithinLimit),
            ]
        );
        let period = |index: usize| senders[index].periods.map(|p| p.mean_ns.round());
        assert_eq!(period(0), Some(10e6), "senders do not share a period");
        assert_eq!(period(1), None);
        assert_eq!(period(2), Some(12e6));

        // Loss fences the added rows too, and a restart removes them.
        timing.note_loss(1);
        let fenced = timing.snapshot().rows;
        assert!(fenced.iter().all(|row| row.discontinuities == 1));
        timing.restart();
        timing.observe(&[extended(0, 0x18F0_0400, 50, 7)]);
        assert_eq!(timing.snapshot().rows.len(), 1);
    }

    #[test]
    fn senders_need_a_j1939_dbc_the_declared_format_and_reception() {
        let plain = j1939("Plain", 10).replace("\"J1939\"", "\"CAN\"");
        let set = vec![slot(1, &plain, ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        timing.observe(&[extended(0, 0x18F0_0421, 0, 0)]);
        assert_eq!(cyclic(&timing).len(), 1, "exact identifiers only");

        let set = vec![slot(1, &j1939("Eec1", 10), ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        let mut echo = extended(0, 0x18F0_0421, 0, 0);
        echo.direction = EventDirection::Tx;
        let mut fd = extended(0, 0x18F0_0421, 1, 1);
        let flags = CanFrameFlags {
            format: CanFormat::Fd,
            ..CanFrameFlags::CLASSIC
        };
        fd.value = CanFrame::new(fd.value.id(), flags, 8, &[0; 8]).unwrap();
        timing.observe(&[echo, fd]);
        assert_eq!(cyclic(&timing).len(), 1);
    }

    #[test]
    fn a_higher_priority_parameter_group_hides_an_exact_identifier() {
        // Both define the group; the second one has the received identifier.
        let exact = j1939("Exact", 10).replace("2565866496", "2565866529");
        let rows = |first_cycle: u32| -> Vec<(u32, String, u64)> {
            let set = vec![
                slot(1, &j1939("First", first_cycle), ChannelScope::All, true),
                slot(2, &exact, ChannelScope::All, true),
            ];
            let (mut timing, _) = collector(set, TimeoutChoice::Off);
            timing.observe(&[extended(0, 0x18F0_0421, 0, 0)]);
            cyclic(&timing)
                .iter()
                .map(|row| (row.id.raw(), row.name.to_string(), row.observations))
                .collect()
        };
        assert_eq!(
            rows(20),
            [
                (0x18F0_0400, "First".to_owned(), 0),
                (0x18F0_0421, "First".to_owned(), 1),
            ]
        );
        // Without a cycle time it still hides the later definition.
        assert!(rows(0).is_empty());
    }

    #[test]
    fn a_new_revision_drops_senders_until_their_next_frame() {
        // The same DBC in two slots defines each identifier once.
        let entry = slot(1, &j1939("Eec1", 10), ChannelScope::Channel(0), true);
        let mut everywhere = entry.clone();
        everywhere.scope = ChannelScope::All;
        let set = vec![entry, everywhere];
        let (mut timing, request) = collector(set.clone(), TimeoutChoice::Off);
        timing.observe(&[extended(0, 0x18F0_0421, 0, 0)]);
        assert_eq!(timing.snapshot().rows.len(), 2);
        assert!(request.offer(&set, TimeoutChoice::Cycles200));
        timing.refresh();
        assert_eq!(timing.snapshot().rows.len(), 1);
        timing.observe(&[extended(0, 0x18F0_0421, 10, 1)]);
        let rows = timing.snapshot().rows;
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[1].id.raw(), rows[1].observations), (0x18F0_0421, 1));
        assert_eq!(rows[1].timeout, Some(Duration::from_millis(20)));
    }

    #[test]
    fn further_senders_are_bounded_and_leave_the_dbc_rows_complete() {
        let set = vec![slot(1, &j1939("Eec1", 10), ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        // 255 other senders with each of the eight priorities.
        let ids = (0..8u32).flat_map(|priority| {
            (1..=255u32).map(move |sender| (priority << 26) | 0xF0_0400 | sender)
        });
        let flood: Vec<_> = (0u64..)
            .zip(ids)
            .map(|(n, id)| extended(0, id, n, n))
            .collect();
        timing.observe(&flood[..MAX_SENDER_ROWS]);
        assert!(!timing.snapshot().senders_truncated);
        timing.observe(&flood[MAX_SENDER_ROWS..]);
        // A channel that starts later still gets its DBC message.
        timing.observe(&[extended(1, 0x18F0_0400, 9_000, 9_000)]);
        let snapshot = timing.snapshot();
        assert!(snapshot.senders_truncated && !snapshot.truncated);
        assert_eq!(snapshot.rows.len(), MAX_SENDER_ROWS + 2);
        let last = snapshot.rows.last().unwrap();
        assert_eq!((last.channel, last.observations), (1, 1));
        timing.restart();
        assert!(!timing.snapshot().senders_truncated);
    }

    #[test]
    fn demo_dbc_declares_the_virtual_cadence() {
        let entry = import_text(DbcSourceId::new(1), "demo".into(), None, DEMO_DBC, false).unwrap();
        let cycle = |id| entry.message(id).and_then(|message| message.cycle_time);
        assert_eq!(
            cycle(CanId::standard(0x123).unwrap()),
            Some(Duration::from_millis(300))
        );
        assert_eq!(
            cycle(CanId::extended(0x1A_BCDE).unwrap()),
            Some(Duration::from_millis(300))
        );
        assert_eq!(cycle(CanId::standard(0x456).unwrap()), None);
    }

    #[test]
    fn filter_and_text_helpers() {
        let set = vec![slot(1, CYCLES, ChannelScope::All, true)];
        let (mut timing, _) = collector(set, TimeoutChoice::Off);
        timing.observe(&[frame(0, 0x100, 0, 0)]);
        let rows = timing.snapshot().rows;
        assert!(row_matches(&rows[0], " fast "));
        assert!(row_matches(&rows[0], "0x100"));
        assert!(row_matches(&rows[0], "DBC1"));
        assert!(!row_matches(&rows[0], "slow"));
        assert_eq!(id_text(CanId::extended(0x1A_BCDE).unwrap()), "0x1ABCDE x");
        assert_eq!(deviation_text(Some(-250_000.0)), "-0.25 ms");
        assert_eq!(ms_text(None), "\u{2014}");
        assert_eq!(channel_text(0), "CAN 1");
    }
}
