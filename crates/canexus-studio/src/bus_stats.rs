//! Per-channel bus statistics model (REQ-CAN-013).
//!
//! Toolkit-independent and bounded: a fixed number of channels
//! ([`MAX_DESKTOP_CHANNELS`]), a handful of counters each, no per-frame
//! storage. The capture thread owns a [`BusStatsCollector`], feeds it every
//! delivered batch, ticks it with its own monotonic clock and publishes the
//! resulting [`BusStatsSnapshot`] for the UI, which only reads it.
//!
//! Rates are frames per second of *delivered* observations over the last
//! window (about [`UPDATE_INTERVAL`]); Tx counts are transmit echoes. Bus
//! load is the estimate of [`canexus_core::statistics::bus_load`] and is
//! `None` whenever the bit rate is not known (virtual sources, and hardware
//! channels shared without init access, whose bit rate belongs to another
//! application). Controller state, TEC/REC and error frames come from the
//! hardware chip-state reports and are `None` for sources without a
//! controller.
//!
//! [`ReplayStatistics`] does the same for a replayed recording, measured in
//! the time of the recording instead of the time of the computer.

use std::time::Duration;

use canexus_core::{
    can::CanFrame,
    event::{EventDirection, Observed},
    statistics::bus_load::{BusBitrates, BusLoadAccumulator, FrameBits, StuffEstimate},
};
use canexus_hardware::{worker::Health, BusState};

use crate::{
    msg_timing::{TimingCollector, TimingRequest, TimingSnapshot},
    send_engine::MAX_DESKTOP_CHANNELS,
};

/// Window length after which rates and load are recomputed (about 2 Hz).
pub const UPDATE_INTERVAL: Duration = Duration::from_millis(500);

/// Most channels tracked; frames of further channels are counted as
/// unattributed.
const MAX_CHANNELS: usize = MAX_DESKTOP_CHANNELS as usize;

/// What the capture knows about one channel before frames arrive.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelSetup {
    /// Desktop channel id (0 is "CAN 1").
    pub channel: u32,
    /// Device label, empty for demo channels.
    pub label: String,
    /// Configured bit rates, `None` when unknown.
    pub rates: Option<BusBitrates>,
}

/// Controller health of a hardware channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ControllerStats {
    /// Chip error state.
    pub state: BusState,
    /// Transmit error counter.
    pub tx_errors: u8,
    /// Receive error counter.
    pub rx_errors: u8,
    /// Error frames seen on the bus.
    pub error_frames: u64,
    /// Chip-state reports received; zero means the state was never reported.
    pub chip_state_reports: u64,
    /// Driver receive-queue overflow reports.
    pub driver_overflow_reports: u64,
}

/// One row of the Bus Statistics panel.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelStats {
    /// Desktop channel id (0 is "CAN 1").
    pub channel: u32,
    /// Device label, empty for demo channels.
    pub label: String,
    /// Received frames per second over the last window.
    pub rx_fps: f64,
    /// Transmit echoes per second over the last window.
    pub tx_fps: f64,
    /// Received frames since the session started.
    pub rx_total: u64,
    /// Transmit echoes since the session started.
    pub tx_total: u64,
    /// Bit rates used for the load estimate, if known.
    pub rates: Option<BusBitrates>,
    /// Estimated bus load in percent, `None` when unavailable.
    pub bus_load_percent: Option<f64>,
    /// Hardware controller health, `None` without a controller.
    pub controller: Option<ControllerStats>,
}

/// Published statistics of one capture session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BusStatsSnapshot {
    /// The capture is running; after Stop the last totals stay, rates are 0.
    pub live: bool,
    /// The rows count replayed frames, not a measurement.
    pub replay: bool,
    /// Rows in channel order.
    pub channels: Vec<ChannelStats>,
    /// Frames of channels beyond the tracked limit.
    pub unattributed_frames: u64,
    /// DBC cycle-time statistics of received messages (DEV-032).
    pub timing: TimingSnapshot,
}

struct Channel {
    setup: ChannelSetup,
    /// Bit rate is another application's: no load estimate.
    shared_rates: bool,
    rx_total: u64,
    tx_total: u64,
    rx_window: u64,
    tx_window: u64,
    load: BusLoadAccumulator,
    controller: Option<ControllerStats>,
    last: ChannelStats,
}

impl Channel {
    fn new(setup: ChannelSetup) -> Self {
        let last = ChannelStats {
            channel: setup.channel,
            label: setup.label.clone(),
            rx_fps: 0.0,
            tx_fps: 0.0,
            rx_total: 0,
            tx_total: 0,
            rates: setup.rates,
            bus_load_percent: None,
            controller: None,
        };
        Self {
            setup,
            shared_rates: false,
            rx_total: 0,
            tx_total: 0,
            rx_window: 0,
            tx_window: 0,
            load: BusLoadAccumulator::default(),
            controller: None,
            last,
        }
    }

    fn rates(&self) -> Option<BusBitrates> {
        if self.shared_rates {
            None
        } else {
            self.setup.rates
        }
    }

    /// Closes the window of `elapsed` (zero for the final, rate-less row).
    fn close_window(&mut self, elapsed: Duration) {
        let seconds = elapsed.as_secs_f64();
        let rate = |count: u64| {
            if seconds > 0.0 {
                count as f64 / seconds
            } else {
                0.0
            }
        };
        let load = self.load.take();
        self.last = ChannelStats {
            channel: self.setup.channel,
            label: self.setup.label.clone(),
            rx_fps: rate(self.rx_window),
            tx_fps: rate(self.tx_window),
            rx_total: self.rx_total,
            tx_total: self.tx_total,
            rates: self.rates(),
            bus_load_percent: self
                .rates()
                .and_then(|rates| load.load_percent(elapsed, rates)),
            controller: self.controller,
        };
        self.rx_window = 0;
        self.tx_window = 0;
    }
}

/// Capture-thread accumulator; a new one is created for every session, so a
/// new capture never inherits counts.
pub struct BusStatsCollector {
    channels: Vec<Channel>,
    unattributed: u64,
    window_start: Duration,
    stuffing: StuffEstimate,
    timing: TimingCollector,
}

impl BusStatsCollector {
    /// Creates a collector with the known `setups` (hardware channels) at
    /// capture time `now`. Channels not listed are added when their first
    /// frame arrives, up to the channel limit.
    #[must_use]
    pub fn new(setups: Vec<ChannelSetup>, now: Duration) -> Self {
        Self {
            channels: setups
                .into_iter()
                .take(MAX_CHANNELS)
                .map(Channel::new)
                .collect(),
            unattributed: 0,
            window_start: now,
            stuffing: StuffEstimate::default(),
            timing: TimingCollector::default(),
        }
    }

    /// Follows the DBC timing configuration the UI publishes in `request`;
    /// the first revision is applied immediately.
    #[must_use]
    pub fn with_timing(mut self, request: TimingRequest) -> Self {
        self.timing = TimingCollector::new(request);
        self.timing.refresh();
        self
    }

    /// Fences message timing when the cumulative capture loss `total` grew.
    pub fn note_loss(&mut self, total: u64) {
        self.timing.note_loss(total);
    }

    /// Counts delivered frames; no allocation except the first frame of an
    /// unlisted channel.
    pub fn observe(&mut self, events: &[Observed<CanFrame>]) {
        self.timing.observe(events);
        for event in events {
            let id = event.channel.get();
            let index = match self.channels.iter().position(|c| c.setup.channel == id) {
                Some(index) => index,
                None if self.channels.len() < MAX_CHANNELS => {
                    self.channels.push(Channel::new(ChannelSetup {
                        channel: id,
                        label: String::new(),
                        rates: None,
                    }));
                    self.channels.sort_by_key(|c| c.setup.channel);
                    self.channels
                        .iter()
                        .position(|c| c.setup.channel == id)
                        .unwrap_or(0)
                }
                None => {
                    self.unattributed = self.unattributed.saturating_add(1);
                    continue;
                }
            };
            let channel = &mut self.channels[index];
            match event.direction {
                EventDirection::Rx => {
                    channel.rx_total = channel.rx_total.saturating_add(1);
                    channel.rx_window = channel.rx_window.saturating_add(1);
                }
                EventDirection::Tx => {
                    channel.tx_total = channel.tx_total.saturating_add(1);
                    channel.tx_window = channel.tx_window.saturating_add(1);
                }
            }
            channel.load.add(FrameBits::of(&event.value, self.stuffing));
        }
    }

    /// Records the latest worker health of the hardware channel feeding
    /// desktop channel `channel`.
    pub fn set_hardware(&mut self, channel: u32, health: &Health) {
        let Some(entry) = self
            .channels
            .iter_mut()
            .find(|c| c.setup.channel == channel)
        else {
            return;
        };
        entry.shared_rates = health.caps.is_some_and(|caps| caps.shared_without_init);
        entry.controller = Some(ControllerStats {
            state: health.bus.state,
            tx_errors: health.bus.tx_errors,
            rx_errors: health.bus.rx_errors,
            error_frames: health.bus.error_frames,
            chip_state_reports: health.bus.chip_state_reports,
            driver_overflow_reports: health.driver_overflow_reports,
        });
    }

    /// Closes the window and returns a snapshot once [`UPDATE_INTERVAL`] has
    /// elapsed since the previous one; `None` earlier.
    pub fn tick(&mut self, now: Duration) -> Option<BusStatsSnapshot> {
        let elapsed = self.elapsed(now)?;
        self.window_start = now;
        self.close_windows(elapsed);
        // A configuration change takes effect between batches.
        self.timing.refresh();
        Some(self.snapshot(true))
    }

    /// Length of the current window once it is complete.
    fn elapsed(&self, now: Duration) -> Option<Duration> {
        let elapsed = now.checked_sub(self.window_start)?;
        (elapsed >= UPDATE_INTERVAL).then_some(elapsed)
    }

    fn close_windows(&mut self, elapsed: Duration) {
        for channel in &mut self.channels {
            channel.close_window(elapsed);
        }
    }

    /// Final snapshot at stop: totals stay, rates and load read zero or
    /// unavailable because nothing is flowing any more.
    pub fn finish(&mut self) -> BusStatsSnapshot {
        self.close_windows(Duration::ZERO);
        self.snapshot(false)
    }

    fn snapshot(&self, live: bool) -> BusStatsSnapshot {
        BusStatsSnapshot {
            live,
            replay: false,
            channels: self.channels.iter().map(|c| c.last.clone()).collect(),
            unattributed_frames: self.unattributed,
            timing: self.timing.snapshot(),
        }
    }
}

/// Statistics of the replayed frames since the start of the recording or the
/// last jump. All times are positions in the recording, so the rates do not
/// depend on the replay speed and stay readable while it is paused.
#[derive(Default)]
pub struct ReplayStatistics {
    /// Created by the first frame after a jump.
    collector: Option<BusStatsCollector>,
}

impl ReplayStatistics {
    /// Counts `event`, recorded at `position`.
    pub fn observe(&mut self, event: &Observed<CanFrame>, position: Duration) {
        self.advance(position);
        self.collector
            .get_or_insert_with(|| BusStatsCollector::new(Vec::new(), position))
            .observe(std::slice::from_ref(event));
    }

    /// Moves to `position` without a frame; `true` if the rates changed.
    pub fn advance(&mut self, position: Duration) -> bool {
        let Some(collector) = &mut self.collector else {
            return false;
        };
        let Some(elapsed) = collector.elapsed(position) else {
            return false;
        };
        collector.window_start = position;
        if elapsed >= 2 * UPDATE_INTERVAL {
            // The frames lie in the first part of a silent stretch. Spreading
            // them over all of it would show a rate that never existed.
            collector.close_windows(UPDATE_INTERVAL);
            collector.close_windows(elapsed - UPDATE_INTERVAL);
        } else {
            collector.close_windows(elapsed);
        }
        true
    }

    /// Forgets everything after a jump.
    pub fn restart(&mut self) {
        self.collector = None;
    }

    /// Totals up to now with the rates of the last complete window.
    #[must_use]
    pub fn snapshot(&self, timing: TimingSnapshot) -> BusStatsSnapshot {
        let collector = self.collector.as_ref();
        let rows = collector.map_or(&[][..], |collector| &collector.channels);
        BusStatsSnapshot {
            live: false,
            replay: true,
            channels: rows
                .iter()
                .map(|channel| ChannelStats {
                    rx_total: channel.rx_total,
                    tx_total: channel.tx_total,
                    ..channel.last.clone()
                })
                .collect(),
            unattributed_frames: collector.map_or(0, |collector| collector.unattributed),
            timing,
        }
    }
}

/// Publishes the final (not live) snapshot when dropped, so every exit of the
/// capture thread, including an early error return, clears stale live rates.
pub struct PublishOnDrop<'a> {
    collector: BusStatsCollector,
    output: &'a std::sync::Mutex<BusStatsSnapshot>,
}

impl<'a> PublishOnDrop<'a> {
    /// Wraps `collector`; the last snapshot goes to `output` on drop.
    #[must_use]
    pub fn new(
        collector: BusStatsCollector,
        output: &'a std::sync::Mutex<BusStatsSnapshot>,
    ) -> Self {
        Self { collector, output }
    }

    /// Publishes a periodic snapshot when a window is complete.
    pub fn publish_tick(&mut self, now: Duration) {
        if let Some(snapshot) = self.collector.tick(now) {
            *self
                .output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        }
    }
}

impl std::ops::Deref for PublishOnDrop<'_> {
    type Target = BusStatsCollector;
    fn deref(&self) -> &Self::Target {
        &self.collector
    }
}

impl std::ops::DerefMut for PublishOnDrop<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.collector
    }
}

impl Drop for PublishOnDrop<'_> {
    fn drop(&mut self) {
        let last = self.collector.finish();
        *self
            .output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = last;
    }
}

/// Text of a rate cell.
#[must_use]
pub fn fps_text(fps: f64) -> String {
    format!("{fps:.1} fps")
}

/// Text of the bus-load cell; an em dash means "not available".
#[must_use]
pub fn load_text(load: Option<f64>) -> String {
    load.map_or_else(|| "\u{2014}".to_owned(), |value| format!("{value:.1} %"))
}

/// Text of the bus-state cell with TEC/REC; an em dash means "no controller".
#[must_use]
pub fn state_text(controller: Option<&ControllerStats>) -> String {
    let Some(c) = controller else {
        return "\u{2014}".to_owned();
    };
    let state = match c.state {
        BusState::Unknown => return "not reported".to_owned(),
        BusState::ErrorActive => "Error active",
        BusState::ErrorWarning => "Error warning",
        BusState::ErrorPassive => "Error passive",
        BusState::BusOff => "Bus-off",
    };
    format!("{state} (TEC {}, REC {})", c.tx_errors, c.rx_errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    fn event(channel: u32, direction: EventDirection, sequence: u64) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(channel),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            ),
            direction,
            value: CanFrame::new(
                CanId::standard(0x100).unwrap(),
                CanFrameFlags::CLASSIC,
                8,
                &[0; 8],
            )
            .unwrap(),
        }
    }

    fn setup(channel: u32, nominal: Option<u32>) -> ChannelSetup {
        ChannelSetup {
            channel,
            label: format!("ch{channel}"),
            rates: nominal.map(|nominal| BusBitrates {
                nominal,
                data: None,
            }),
        }
    }

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    #[test]
    fn rates_follow_the_window_and_split_rx_from_tx_echoes() {
        let mut stats = BusStatsCollector::new(vec![setup(0, Some(500_000))], ms(100));
        let mut batch = Vec::new();
        for n in 0..100 {
            batch.push(event(0, EventDirection::Rx, n));
        }
        for n in 100..120 {
            batch.push(event(0, EventDirection::Tx, n));
        }
        stats.observe(&batch);
        assert_eq!(stats.tick(ms(400)), None, "window not complete");
        let snapshot = stats.tick(ms(600)).expect("500 ms elapsed");
        let row = &snapshot.channels[0];
        assert!(snapshot.live);
        assert!((row.rx_fps - 200.0).abs() < 1e-9);
        assert!((row.tx_fps - 40.0).abs() < 1e-9);
        assert_eq!((row.rx_total, row.tx_total), (100, 20));
        // 120 frames * 123 bits / (0.5 s * 500 kbit/s) = 5.904 %.
        assert!((row.bus_load_percent.unwrap() - 5.904).abs() < 1e-9);
        // An idle window reads zero rates; totals stay.
        let idle = stats.tick(ms(1100)).unwrap();
        let row = &idle.channels[0];
        assert_eq!((row.rx_fps, row.tx_fps), (0.0, 0.0));
        assert_eq!(row.bus_load_percent, Some(0.0));
        assert_eq!((row.rx_total, row.tx_total), (100, 20));
    }

    #[test]
    fn unknown_bitrate_gives_no_load_and_no_controller_gives_no_state() {
        let mut stats = BusStatsCollector::new(Vec::new(), Duration::ZERO);
        stats.observe(&[event(1, EventDirection::Rx, 0)]);
        let snapshot = stats.tick(ms(500)).unwrap();
        let row = &snapshot.channels[0];
        assert_eq!(row.channel, 1, "unlisted channels appear on first frame");
        assert_eq!(row.bus_load_percent, None);
        assert_eq!(row.controller, None);
        assert_eq!(load_text(row.bus_load_percent), "\u{2014}");
        assert_eq!(state_text(row.controller.as_ref()), "\u{2014}");
        assert!((row.rx_fps - 2.0).abs() < 1e-9);
    }

    #[test]
    fn shared_channel_without_init_access_has_no_load() {
        let mut stats = BusStatsCollector::new(vec![setup(0, Some(500_000))], Duration::ZERO);
        let health = Health {
            caps: Some(canexus_hardware::ChannelCaps {
                transmit: false,
                shared_without_init: true,
            }),
            ..Health::default()
        };
        stats.set_hardware(0, &health);
        stats.observe(&[event(0, EventDirection::Rx, 0)]);
        let snapshot = stats.tick(ms(500)).unwrap();
        assert_eq!(snapshot.channels[0].bus_load_percent, None);
        assert_eq!(snapshot.channels[0].rates, None);
    }

    #[test]
    fn hardware_health_is_copied_into_the_row() {
        let mut stats = BusStatsCollector::new(vec![setup(0, Some(250_000))], Duration::ZERO);
        let mut health = Health {
            driver_overflow_reports: 3,
            bus: canexus_hardware::BusHealth {
                state: BusState::ErrorPassive,
                tx_errors: 130,
                rx_errors: 7,
                error_frames: 11,
                chip_state_reports: 4,
                last_chip_state_ticks: Some(1),
            },
            ..Health::default()
        };
        stats.set_hardware(0, &health);
        let snapshot = stats.tick(ms(500)).unwrap();
        let controller = snapshot.channels[0].controller.unwrap();
        assert_eq!(controller.state, BusState::ErrorPassive);
        assert_eq!(controller.error_frames, 11);
        assert_eq!(controller.driver_overflow_reports, 3);
        assert_eq!(
            state_text(Some(&controller)),
            "Error passive (TEC 130, REC 7)"
        );
        // A channel that never reported a state is not shown as healthy.
        health.bus = canexus_hardware::BusHealth::default();
        stats.set_hardware(0, &health);
        let snapshot = stats.tick(ms(1000)).unwrap();
        assert_eq!(
            state_text(snapshot.channels[0].controller.as_ref()),
            "not reported"
        );
    }

    #[test]
    fn a_new_session_starts_from_zero_and_channels_are_bounded() {
        let mut first = BusStatsCollector::new(Vec::new(), Duration::ZERO);
        first.observe(&[event(0, EventDirection::Rx, 0)]);
        assert_eq!(first.tick(ms(500)).unwrap().channels[0].rx_total, 1);
        // The next capture constructs a fresh collector: nothing carries over.
        let mut second = BusStatsCollector::new(Vec::new(), Duration::ZERO);
        assert!(second.tick(ms(500)).unwrap().channels.is_empty());
        let batch: Vec<_> = (0..12)
            .map(|n| event(n, EventDirection::Rx, u64::from(n)))
            .collect();
        second.observe(&batch);
        let snapshot = second.tick(ms(1000)).unwrap();
        assert_eq!(snapshot.channels.len(), MAX_CHANNELS);
        assert_eq!(snapshot.unattributed_frames, 4);
    }

    #[test]
    fn dropping_the_guard_on_an_error_exit_clears_live_rates() {
        let output = std::sync::Mutex::new(BusStatsSnapshot::default());
        {
            let mut guard = PublishOnDrop::new(
                BusStatsCollector::new(vec![setup(0, Some(500_000))], Duration::ZERO),
                &output,
            );
            guard.observe(&[event(0, EventDirection::Rx, 0)]);
            guard.publish_tick(ms(500));
            let live = output.lock().unwrap().clone();
            assert!(live.live && live.channels[0].rx_fps > 0.0);
            // Leaving the scope models an early `?` return of the worker.
        }
        let last = output.lock().unwrap().clone();
        assert!(!last.live);
        assert_eq!(last.channels[0].rx_fps, 0.0);
        assert_eq!(last.channels[0].bus_load_percent, None);
        assert_eq!(last.channels[0].rx_total, 1);
    }

    #[test]
    fn replay_rates_follow_the_time_of_the_recording() {
        let mut stats = ReplayStatistics::default();
        let show = |stats: &ReplayStatistics| stats.snapshot(TimingSnapshot::default());
        assert!(show(&stats).channels.is_empty());
        // 100 frames per second on CAN 1 for one second, from second 7 on.
        for index in 0..=100_u64 {
            let event = event(0, EventDirection::Rx, index);
            stats.observe(&event, ms(7_000 + 10 * index));
        }
        let shown = show(&stats);
        assert!(shown.replay && !shown.live);
        assert_eq!(shown.channels.len(), 1);
        assert_eq!(shown.channels[0].rx_total, 101, "including the open window");
        assert!((shown.channels[0].rx_fps - 100.0).abs() < 1e-9);
        assert_eq!(shown.channels[0].bus_load_percent, None, "no bit rate");

        // The rate of the open window counts until silence replaces it.
        assert!(!stats.advance(ms(8_100)));
        assert!(stats.advance(ms(8_500)));
        assert!(show(&stats).channels[0].rx_fps > 0.0);
        stats.observe(&event(0, EventDirection::Tx, 102), ms(20_000));
        let shown = show(&stats);
        assert_eq!(shown.channels[0].rx_fps, 0.0, "after a long silence");
        assert_eq!(
            (shown.channels[0].rx_total, shown.channels[0].tx_total),
            (101, 1)
        );

        // A position before the window, as in an unsorted log, is only counted.
        stats.observe(&event(1, EventDirection::Rx, 103), ms(10));
        assert_eq!(show(&stats).channels[1].rx_total, 1);
        stats.restart();
        assert!(show(&stats).channels.is_empty());
    }

    #[test]
    fn stop_keeps_totals_and_zeroes_rates() {
        let mut stats = BusStatsCollector::new(vec![setup(0, Some(500_000))], Duration::ZERO);
        stats.observe(&[event(0, EventDirection::Rx, 0)]);
        stats.tick(ms(500)).unwrap();
        stats.observe(&[event(0, EventDirection::Rx, 1)]);
        let last = stats.finish();
        assert!(!last.live);
        assert_eq!(last.channels[0].rx_total, 2);
        assert_eq!(last.channels[0].rx_fps, 0.0);
        assert_eq!(last.channels[0].bus_load_percent, None);
    }
}
