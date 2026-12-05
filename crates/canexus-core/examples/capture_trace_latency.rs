//! Measures paced synthetic CaptureSession-to-RAM-Trace delivery latency.
//!
//! This headless benchmark uses four synthetic sources and a bounded receiver
//! and Trace history per source. It measures from a monotonic marker sampled
//! before each event is constructed through shared-batch publication,
//! receiver dequeue, and Trace append. It does not measure physical adapter
//! timing, GUI presentation, or recording latency. Latency uses a fixed-size
//! histogram with 1-us bins through 1 ms, then 10-us bins through 10 ms and a
//! bounded overflow bucket, so measurement memory does not grow with duration.

use std::{
    env,
    process::ExitCode,
    sync::mpsc::RecvTimeoutError,
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, SharedBatch},
    session::{CaptureSession, FlushClock, SessionConfig, Subscription},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, PageRequest, TraceHistory},
    SourceId,
};

const SOURCE_COUNT: usize = 4;
const DEFAULT_RATE: u64 = 50_000;
const MAX_RATE: u64 = 250_000;
const DEFAULT_DURATION_MS: u64 = 1_000;
const MIN_DURATION_MS: u64 = 100;
const MAX_DURATION_MS: u64 = 30 * 60 * 1_000;
const BATCH_EVENTS: usize = 64;
const QUEUE_BATCHES: usize = 256;
const TARGET_QUEUE_BATCHES: usize = 32;
const MAX_QUEUE_BATCHES: usize = 1_024;
const HISTORY_BYTES_PER_SOURCE: usize = 8 * 1024 * 1024;
const HISTORY_BATCHES_PER_SOURCE: usize = 256;
const TRACE_PAGE_ROWS: usize = 64;
const FLUSH_AFTER: Duration = Duration::from_millis(1);
const STOP_GRACE: Duration = Duration::from_millis(500);
const FINE_HISTOGRAM_BUCKETS: usize = 1_000;
const COARSE_HISTOGRAM_BUCKETS: usize = 900;
const HISTOGRAM_BUCKETS: usize = FINE_HISTOGRAM_BUCKETS + COARSE_HISTOGRAM_BUCKETS + 1;
const HISTOGRAM_OVERFLOW_BUCKET: usize = HISTOGRAM_BUCKETS - 1;
const FINE_HISTOGRAM_WIDTH_NS: u64 = 1_000;
const COARSE_HISTOGRAM_WIDTH_NS: u64 = 10_000;
const FINE_HISTOGRAM_LIMIT_NS: u64 = 1_000_000;
const HISTOGRAM_OVERFLOW_THRESHOLD_NS: u64 =
    FINE_HISTOGRAM_LIMIT_NS + COARSE_HISTOGRAM_BUCKETS as u64 * COARSE_HISTOGRAM_WIDTH_NS;
const MAX_CATCH_UP_STREAK: u64 = 4;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum PacingMode {
    #[default]
    ResetOnLateness,
    BoundedCatchUp,
}

impl PacingMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::ResetOnLateness => "reset",
            Self::BoundedCatchUp => "catch-up",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Config {
    rate: u64,
    duration_ms: u64,
    pacing_mode: PacingMode,
    queue_batches: usize,
}

fn per_source_capture_budget(
    retained_history_budget: usize,
    batch_bytes: usize,
    queue_batches: usize,
) -> Result<usize, String> {
    // Reserve the bounded receiver queue, the producer's staging batch, and
    // one batch temporarily held by the consumer while appending to Trace.
    let queued_and_staging_batches = queue_batches
        .checked_add(2)
        .ok_or_else(|| "Capture queue capacity overflow".to_owned())?;
    let queued_and_staging_bytes = batch_bytes
        .checked_mul(queued_and_staging_batches)
        .ok_or_else(|| "Capture queue budget overflow".to_owned())?;
    retained_history_budget
        .checked_add(queued_and_staging_bytes)
        .ok_or_else(|| "Capture budget overflow".to_owned())
}

#[derive(Clone, Copy, Debug, Default)]
struct PacingStats {
    late_deadline_events: u64,
    max_completion_lateness_ns: u64,
    catch_up_events: u64,
    max_catch_up_streak: u64,
    schedule_rebases: u64,
}

#[derive(Clone, Copy, Debug)]
struct PacingSchedule {
    mode: PacingMode,
    period_ns: u64,
    next_deadline_ns: u64,
    catch_up_streak: u64,
    stats: PacingStats,
}

impl PacingSchedule {
    fn new(period_ns: u64, mode: PacingMode) -> Self {
        Self {
            mode,
            period_ns,
            next_deadline_ns: period_ns,
            catch_up_streak: 0,
            stats: PacingStats::default(),
        }
    }

    fn event_started(&mut self, deadline_ns: u64, start_ns: u64) {
        if self.mode == PacingMode::BoundedCatchUp && start_ns > deadline_ns {
            self.stats.catch_up_events = self.stats.catch_up_events.saturating_add(1);
            self.catch_up_streak = self.catch_up_streak.saturating_add(1);
            self.stats.max_catch_up_streak =
                self.stats.max_catch_up_streak.max(self.catch_up_streak);
        } else {
            self.catch_up_streak = 0;
        }
    }

    fn event_completed(&mut self, deadline_ns: u64, completed_ns: u64) -> Result<(), String> {
        let late = completed_ns > deadline_ns;
        if late {
            let lateness = completed_ns - deadline_ns;
            self.stats.late_deadline_events = self.stats.late_deadline_events.saturating_add(1);
            self.stats.max_completion_lateness_ns =
                self.stats.max_completion_lateness_ns.max(lateness);
        }

        let rebase = match self.mode {
            PacingMode::ResetOnLateness => late,
            PacingMode::BoundedCatchUp => self.catch_up_streak >= MAX_CATCH_UP_STREAK,
        };
        let base_ns = if rebase { completed_ns } else { deadline_ns };
        self.next_deadline_ns = base_ns
            .checked_add(self.period_ns)
            .ok_or_else(|| "Pacing deadline exceeded u64 nanoseconds".to_owned())?;
        if rebase {
            self.stats.schedule_rebases = self.stats.schedule_rebases.saturating_add(1);
            self.catch_up_streak = 0;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
struct LatencyHistogram {
    buckets: [u64; HISTOGRAM_BUCKETS],
    samples: u64,
    overflows: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PercentileEstimate {
    UpperBound(u64),
    AtLeast(u64),
}

#[derive(Clone, Copy, Debug, Default)]
struct SequenceTracker {
    last_sequence: Option<u64>,
    forward_gap_observations: u64,
    order_errors: u64,
}

struct ReaderSummary {
    source: SourceId,
    sequence: SequenceTracker,
    delivered: u64,
    checksum: u64,
    validation_mismatches: u64,
    payload_mismatches: u64,
    metadata_mismatches: u64,
    clock_anomalies: u64,
    histogram: LatencyHistogram,
    history: TraceHistory<CanFrame>,
}

fn main() -> ExitCode {
    match parse_config().and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            eprintln!(
                "Usage: cargo run --release -p canexus-core --example capture_trace_latency -- [EVENTS_PER_SECOND] [DURATION_MS] [reset|catch-up] [QUEUE_BATCHES]"
            );
            eprintln!(
                "DURATION_MS is a nominal pacing schedule from 100 to 1800000 ms (30 minutes maximum)."
            );
            ExitCode::FAILURE
        }
    }
}

fn parse_config() -> Result<Config, String> {
    let args: Vec<_> = env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    parse_args(&args)
}

fn run(config: Config) -> Result<(), String> {
    let requested = requested_events(config)?;
    if requested == 0 {
        return Err("Requested pacing window is too short to include one event".into());
    }

    let ingest = IngestConfig::new(BATCH_EVENTS, config.queue_batches, 1)
        .map_err(|error| format!("Invalid ingest settings: {error:?}"))?;
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(ingest)
        .map_err(|error| format!("Batch size overflow: {error:?}"))?;
    let retained_batch_bytes = batch_bytes
        .checked_mul(HISTORY_BATCHES_PER_SOURCE)
        .ok_or_else(|| "Capture budget overflow".to_owned())?;
    let retained_history_budget = retained_batch_bytes;
    let target_per_source_budget = per_source_capture_budget(
        retained_history_budget,
        batch_bytes,
        config.queue_batches.min(TARGET_QUEUE_BATCHES),
    )?;
    let limit_per_source_budget =
        per_source_capture_budget(retained_history_budget, batch_bytes, config.queue_batches)?;
    let target_budget_bytes = target_per_source_budget
        .checked_mul(SOURCE_COUNT)
        .ok_or_else(|| "Capture target budget overflow".to_owned())?;
    let budget_bytes = limit_per_source_budget
        .checked_mul(SOURCE_COUNT)
        .ok_or_else(|| "Capture budget overflow".to_owned())?;
    let session_config = SessionConfig {
        ingest,
        flush_after: FLUSH_AFTER,
        stop_grace: STOP_GRACE,
        clock: FlushClock::RealTime,
    };
    let sources: Vec<_> = (0..SOURCE_COUNT)
        .map(|index| SourceId::new(index as u64 + 1))
        .collect();
    let budget = BatchBudget::with_burst_reserve(target_budget_bytes, budget_bytes)
        .ok_or_else(|| "Invalid capture budget target and limit".to_owned())?;
    let budget_for_report = budget.clone();
    let session = CaptureSession::start(session_config, budget, &sources)
        .map_err(|error| format!("Cannot start capture session: {error:?}"))?;
    let input = session.input();
    let generation = input.generation();
    let history_limits = HistoryLimits::new(
        HISTORY_BYTES_PER_SOURCE,
        HISTORY_BATCHES_PER_SOURCE,
        TRACE_PAGE_ROWS,
    )
    .map_err(|error| format!("Invalid Trace limits: {error:?}"))?;
    let mut subscriptions = Vec::with_capacity(SOURCE_COUNT);
    for &source in &sources {
        let subscription = session
            .subscribe(source, config.queue_batches)
            .map_err(|error| format!("Cannot subscribe to source {}: {error:?}", source.get()))?;
        subscriptions.push((
            source,
            subscription,
            TraceHistory::new(source, history_limits),
        ));
    }

    let started = Instant::now();
    thread::scope(|scope| {
        let mut readers = Vec::with_capacity(SOURCE_COUNT);
        for (source, subscription, history) in subscriptions {
            let origin = started;
            readers
                .push(scope.spawn(move || receive_source(source, subscription, history, origin)));
        }

        let producer_result = (|| {
            let mut sequence = [0_u64; SOURCE_COUNT];
            let mut accepted_checksum = 0_u64;
            let mut accepted = 0_u64;
            let mut offered = 0_u64;
            let mut producer_rejections = 0_u64;
            let event_period_ns = 1_000_000_000_u64 / config.rate;
            let mut pacing_schedule = PacingSchedule::new(event_period_ns, config.pacing_mode);
            for event_index in 0..requested {
                let pacing_deadline_ns = pacing_schedule.next_deadline_ns;
                let pacing_deadline = started
                    .checked_add(Duration::from_nanos(pacing_deadline_ns))
                    .ok_or_else(|| "Pacing deadline exceeds Instant range".to_owned())?;
                wait_until(pacing_deadline);

                let source_index = (event_index % SOURCE_COUNT as u64) as usize;
                let source = sources[source_index];
                let channel = ChannelId::new(source_index as u32);
                let source_sequence = sequence[source_index];
                let now_ns = elapsed_ns(started)?;
                pacing_schedule.event_started(pacing_deadline_ns, now_ns);
                let event = make_event(source, channel, source_sequence, now_ns);
                offered += 1;
                match input.submit(generation, event) {
                    Ok(()) => {
                        accepted += 1;
                        accepted_checksum = accepted_checksum.wrapping_add(event_checksum(&event));
                    }
                    Err(canexus_core::session::SessionError::Ingest(
                        canexus_core::ingest::IngestError::BatchBudgetExhausted,
                    )) => producer_rejections += 1,
                    Err(error) => return Err(format!("Capture input failed: {error:?}")),
                }
                sequence[source_index] = source_sequence.saturating_add(1);
                pacing_schedule.event_completed(pacing_deadline_ns, elapsed_ns(started)?)?;
            }
            Ok((
                offered,
                accepted,
                producer_rejections,
                accepted_checksum,
                sequence,
                pacing_schedule.stats,
            ))
        })();
        let submission_elapsed = started.elapsed();
        let final_status = session.stop();
        let mut summaries = Vec::with_capacity(SOURCE_COUNT);
        let mut reader_error = None;
        for reader in readers {
            match reader.join() {
                Ok(Ok(summary)) => summaries.push(summary),
                Ok(Err(error)) => {
                    reader_error.get_or_insert(error);
                }
                Err(_) => {
                    reader_error
                        .get_or_insert_with(|| "A Trace receiver worker panicked".to_owned());
                }
            };
        }
        let (
            offered,
            accepted,
            producer_rejections,
            accepted_checksum,
            sequence_counts,
            pacing_stats,
        ) = producer_result?;
        if let Some(error) = reader_error {
            return Err(error);
        }
        #[cfg(feature = "publication-benchmark")]
        report_publication_latency(&session, accepted)?;
        report(
            config,
            requested,
            offered,
            accepted,
            producer_rejections,
            accepted_checksum,
            submission_elapsed,
            &final_status,
            &summaries,
            &sequence_counts,
            pacing_stats,
            started,
            &budget_for_report,
        )
    })
}

#[cfg(feature = "publication-benchmark")]
fn report_publication_latency(session: &CaptureSession, accepted: u64) -> Result<(), String> {
    let metric = session.publication_latency();
    println!("publication_latency_boundary=submit_entry_to_session_batch_fanout_complete");
    println!("publication_latency_samples={}", metric.samples());
    println!("publication_latency_bucket_width_us=100");
    println!("publication_latency_overflow_threshold_us=10000");
    println!("publication_latency_overflows={}", metric.overflows());
    for percentile in [50, 95, 99] {
        match metric.percentile_bounds_us(percentile) {
            Some((_, Some(upper))) => {
                println!("publication_latency_p{percentile}_upper_bound_us={upper}")
            }
            Some((lower, None)) => {
                println!("publication_latency_p{percentile}_at_least_us={lower}")
            }
            None => println!("publication_latency_p{percentile}_upper_bound_us=unavailable"),
        }
    }
    if metric.samples() != accepted {
        return Err("Publication latency sample count did not match accepted events".into());
    }
    Ok(())
}

fn receive_source(
    source: SourceId,
    subscription: Subscription,
    history: TraceHistory<CanFrame>,
    origin: Instant,
) -> Result<ReaderSummary, String> {
    let mut summary = ReaderSummary {
        source,
        sequence: SequenceTracker::default(),
        delivered: 0,
        checksum: 0,
        validation_mismatches: 0,
        payload_mismatches: 0,
        metadata_mismatches: 0,
        clock_anomalies: 0,
        histogram: LatencyHistogram::default(),
        history,
    };
    loop {
        match subscription.recv_timeout(Duration::from_secs(1)) {
            Ok(delivery) => {
                let batch: SharedBatch<CanFrame> = delivery.batch;
                summary
                    .history
                    .append(batch.clone())
                    .map_err(|error| format!("Trace history append failed: {error:?}"))?;
                let trace_elapsed_ns = elapsed_ns(origin)?;
                for event in batch.events() {
                    record_event(&mut summary, event, trace_elapsed_ns);
                }
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(summary)
}

fn record_event(summary: &mut ReaderSummary, event: &Observed<CanFrame>, trace_elapsed_ns: u64) {
    summary.delivered += 1;
    summary.sequence.observe(event.id.sequence);
    let expected = expected_delivery_event(summary.source, event);
    let (payload_mismatch, metadata_mismatch) = event_mismatches(&expected, event);
    summary.payload_mismatches += u64::from(payload_mismatch);
    summary.metadata_mismatches += u64::from(metadata_mismatch);
    if payload_mismatch || metadata_mismatch {
        summary.validation_mismatches += 1;
    }
    summary.checksum = summary.checksum.wrapping_add(event_checksum(event));
    if trace_elapsed_ns < event.timestamp.ticks {
        summary.clock_anomalies += 1;
    } else {
        summary
            .histogram
            .record(trace_elapsed_ns - event.timestamp.ticks);
    }
}

fn expected_delivery_event(source: SourceId, event: &Observed<CanFrame>) -> Observed<CanFrame> {
    make_event(
        source,
        ChannelId::new((source.get() - 1) as u32),
        event.id.sequence,
        event.timestamp.ticks,
    )
}

fn event_mismatches(expected: &Observed<CanFrame>, actual: &Observed<CanFrame>) -> (bool, bool) {
    let payload_mismatch = actual.value != expected.value;
    let metadata_mismatch = actual.id.source != expected.id.source
        || actual.channel != expected.channel
        || actual.timestamp != expected.timestamp
        || actual.direction != expected.direction;
    (payload_mismatch, metadata_mismatch)
}

impl SequenceTracker {
    fn observe(&mut self, sequence: u64) {
        match self.last_sequence {
            None => {
                self.forward_gap_observations =
                    self.forward_gap_observations.saturating_add(sequence)
            }
            Some(last) if sequence > last => {
                self.forward_gap_observations = self
                    .forward_gap_observations
                    .saturating_add(sequence - last - 1);
            }
            Some(_) => self.order_errors = self.order_errors.saturating_add(1),
        }
        if self.last_sequence.is_none_or(|last| sequence > last) {
            self.last_sequence = Some(sequence);
        }
    }

    fn missing_through(self, offered: u64) -> Option<u64> {
        if self.order_errors != 0 {
            return None;
        }
        let next_sequence = self.last_sequence.map_or(0, |last| last.saturating_add(1));
        Some(
            self.forward_gap_observations
                .saturating_add(offered.saturating_sub(next_sequence)),
        )
    }
}

fn make_event(
    source: SourceId,
    channel: ChannelId,
    sequence: u64,
    elapsed_ns: u64,
) -> Observed<CanFrame> {
    let is_fd = sequence.is_multiple_of(2);
    let (flags, dlc, payload): (CanFrameFlags, u8, &[u8]) = if is_fd {
        (CanFrameFlags::FD, 15, &[0xa5; 64])
    } else {
        (CanFrameFlags::CLASSIC, 8, &[0x12; 8])
    };
    let frame = CanFrame::new(
        if is_fd {
            CanId::extended(0x1ab_cde).expect("fixed valid FD ID")
        } else {
            CanId::standard(0x123).expect("fixed valid Classic ID")
        },
        flags,
        dlc,
        payload,
    )
    .expect("fixed valid synthetic CAN frame");
    Observed {
        id: RawEventId { source, sequence },
        channel,
        timestamp: EventTimestamp::new(
            elapsed_ns,
            ClockDomainId::new(source.get()),
            TimestampResolution::new(1, 1).expect("positive clock resolution"),
            TimestampOrigin::Host,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: frame,
    }
}

fn event_checksum(event: &Observed<CanFrame>) -> u64 {
    let mut checksum = 0xcbf2_9ce4_8422_2325_u64;
    for byte in event
        .id
        .source
        .get()
        .to_le_bytes()
        .into_iter()
        .chain(event.id.sequence.to_le_bytes())
        .chain(event.channel.get().to_le_bytes())
        .chain(event.timestamp.ticks.to_le_bytes())
        .chain(event.value.id().raw().to_le_bytes())
    {
        checksum = (checksum ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    for byte in event.value.data() {
        checksum = (checksum ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    checksum
}

fn elapsed_ns(origin: Instant) -> Result<u64, String> {
    u64::try_from(origin.elapsed().as_nanos())
        .map_err(|_| "Monotonic benchmark clock exceeded u64 nanoseconds".to_owned())
}

fn wait_until(deadline: Instant) {
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining > Duration::from_micros(100) {
            thread::sleep(remaining - Duration::from_micros(50));
        } else if remaining.is_zero() {
            break;
        } else {
            std::hint::spin_loop();
        }
    }
}

impl LatencyHistogram {
    fn record(&mut self, latency_ns: u64) {
        let bucket = if latency_ns < FINE_HISTOGRAM_LIMIT_NS {
            usize::try_from(latency_ns / FINE_HISTOGRAM_WIDTH_NS).unwrap_or(usize::MAX)
        } else if latency_ns < HISTOGRAM_OVERFLOW_THRESHOLD_NS {
            FINE_HISTOGRAM_BUCKETS
                + usize::try_from(
                    (latency_ns - FINE_HISTOGRAM_LIMIT_NS) / COARSE_HISTOGRAM_WIDTH_NS,
                )
                .unwrap_or(usize::MAX)
        } else {
            HISTOGRAM_OVERFLOW_BUCKET
        };
        self.buckets[bucket] += 1;
        self.samples += 1;
        if bucket == HISTOGRAM_OVERFLOW_BUCKET {
            self.overflows += 1;
        }
    }

    fn merge(&mut self, other: Self) {
        for (bucket, count) in self.buckets.iter_mut().zip(other.buckets) {
            *bucket += count;
        }
        self.samples += other.samples;
        self.overflows += other.overflows;
    }

    fn percentile_estimate(self, percentile: u64) -> Option<PercentileEstimate> {
        if self.samples == 0 {
            return None;
        }
        let rank = self.samples.saturating_mul(percentile).div_ceil(100).max(1);
        let mut seen = 0_u64;
        for (bucket, count) in self.buckets.iter().enumerate() {
            seen = seen.saturating_add(*count);
            if seen >= rank {
                return Some(if bucket == HISTOGRAM_OVERFLOW_BUCKET {
                    PercentileEstimate::AtLeast(HISTOGRAM_OVERFLOW_THRESHOLD_NS)
                } else if bucket < FINE_HISTOGRAM_BUCKETS {
                    PercentileEstimate::UpperBound((bucket as u64 + 1) * FINE_HISTOGRAM_WIDTH_NS)
                } else {
                    let coarse_bucket = bucket - FINE_HISTOGRAM_BUCKETS;
                    PercentileEstimate::UpperBound(
                        FINE_HISTOGRAM_LIMIT_NS
                            + (coarse_bucket as u64 + 1) * COARSE_HISTOGRAM_WIDTH_NS,
                    )
                });
            }
        }
        None
    }
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; HISTOGRAM_BUCKETS],
            samples: 0,
            overflows: 0,
        }
    }
}

fn parse_args(args: &[&str]) -> Result<Config, String> {
    if args.len() > 4 {
        return Err(
            "Expected rate, duration, pacing mode and optional receiver queue batch count".into(),
        );
    }
    let rate = args.first().map_or(Ok(DEFAULT_RATE), |value| {
        value
            .parse::<u64>()
            .map_err(|_| "Event rate must be a positive integer".to_owned())
    })?;
    let duration_ms = args.get(1).map_or(Ok(DEFAULT_DURATION_MS), |value| {
        value
            .parse::<u64>()
            .map_err(|_| "Duration must be an integer".to_owned())
    })?;
    let pacing_mode = args
        .get(2)
        .map_or(Ok(PacingMode::default()), |value| match *value {
            "reset" => Ok(PacingMode::ResetOnLateness),
            "catch-up" => Ok(PacingMode::BoundedCatchUp),
            _ => Err("Pacing mode must be reset or catch-up".to_owned()),
        })?;
    let queue_batches = args.get(3).map_or(Ok(QUEUE_BATCHES), |value| {
        value
            .parse::<usize>()
            .map_err(|_| "Receiver queue batch count must be an integer".to_owned())
    })?;
    if !(1..=MAX_RATE).contains(&rate)
        || !(MIN_DURATION_MS..=MAX_DURATION_MS).contains(&duration_ms)
    {
        return Err("Invalid rate or duration".into());
    }
    if !(1..=MAX_QUEUE_BATCHES).contains(&queue_batches) {
        return Err(format!(
            "Receiver queue batch count must be in 1..={MAX_QUEUE_BATCHES}"
        ));
    }
    Ok(Config {
        rate,
        duration_ms,
        pacing_mode,
        queue_batches,
    })
}

fn requested_events(config: Config) -> Result<u64, String> {
    config
        .rate
        .checked_mul(config.duration_ms)
        .and_then(|value| value.checked_div(1_000))
        .ok_or_else(|| "Requested event count exceeds u64".to_owned())
}

fn checked_counter_sum(values: impl IntoIterator<Item = u64>, name: &str) -> Result<u64, String> {
    values
        .into_iter()
        .try_fold(0_u64, u64::checked_add)
        .ok_or_else(|| format!("{name} counter exceeded u64"))
}

#[allow(clippy::too_many_arguments)]
fn report(
    config: Config,
    requested: u64,
    offered: u64,
    accepted: u64,
    producer_rejections: u64,
    accepted_checksum: u64,
    submission_elapsed: Duration,
    final_status: &canexus_core::session::SessionStatus,
    summaries: &[ReaderSummary],
    offered_per_source: &[u64; SOURCE_COUNT],
    pacing_stats: PacingStats,
    started: Instant,
    budget: &BatchBudget,
) -> Result<(), String> {
    let mut delivered = 0_u64;
    let mut delivered_checksum = 0_u64;
    let mut validation_mismatches = 0_u64;
    let mut payload_mismatches = 0_u64;
    let mut metadata_mismatches = 0_u64;
    let mut forward_gap_observations = 0_u64;
    let mut missing_sequence_events = Some(0_u64);
    let mut sequence_order_errors = 0_u64;
    let mut clock_anomalies = 0_u64;
    let mut history_admitted = 0_u64;
    let mut history_retained = 0_u64;
    let mut history_evicted = 0_u64;
    let mut history_pages = 0_u64;
    let mut histogram = LatencyHistogram::default();
    for summary in summaries {
        delivered += summary.delivered;
        delivered_checksum = delivered_checksum.wrapping_add(summary.checksum);
        validation_mismatches += summary.validation_mismatches;
        payload_mismatches += summary.payload_mismatches;
        metadata_mismatches += summary.metadata_mismatches;
        forward_gap_observations += summary.sequence.forward_gap_observations;
        missing_sequence_events = match (
            missing_sequence_events,
            summary
                .sequence
                .missing_through(offered_per_source[(summary.source.get() - 1) as usize]),
        ) {
            (Some(total), Some(source_missing)) => Some(total.saturating_add(source_missing)),
            _ => None,
        };
        sequence_order_errors += summary.sequence.order_errors;
        clock_anomalies += summary.clock_anomalies;
        history_admitted += summary.history.stats().admitted_events;
        history_retained += summary.history.stats().retained_events as u64;
        history_evicted += summary.history.stats().evicted_events;
        history_pages += summary
            .history
            .page_with(
                PageRequest {
                    cursor: None,
                    limit: TRACE_PAGE_ROWS,
                },
                |_| true,
            )
            .map_err(|error| format!("Trace page query failed: {error:?}"))?
            .rows
            .len() as u64;
        histogram.merge(summary.histogram);
    }

    let receiver_overflow = final_status
        .subscriptions
        .iter()
        .map(|subscription| subscription.overflow_events)
        .sum::<u64>();
    let stop_discarded = final_status
        .subscriptions
        .iter()
        .map(|subscription| subscription.discarded_events)
        .sum::<u64>();
    let budget_rejections = final_status
        .sources
        .iter()
        .map(|source| source.budget_rejections)
        .sum::<u64>();
    let detached_overflow = final_status
        .sources
        .iter()
        .map(|source| source.detached_overflow_events)
        .sum::<u64>();
    let detached_discarded = final_status
        .sources
        .iter()
        .map(|source| source.detached_discarded_events)
        .sum::<u64>();
    let session_accepted = final_status
        .sources
        .iter()
        .map(|source| source.ingest.accepted_events)
        .sum::<u64>();
    let session_rejected = final_status
        .sources
        .iter()
        .map(|source| source.ingest.rejected_events)
        .sum::<u64>();
    let known_missing_events = checked_counter_sum(
        [
            producer_rejections,
            receiver_overflow,
            stop_discarded,
            detached_overflow,
            detached_discarded,
        ],
        "Known missing event",
    )?;
    let reconciled_sequence_gaps =
        missing_sequence_events.map(|missing| missing == known_missing_events);
    let unaccounted_sequence_gaps =
        missing_sequence_events.map(|missing| missing.saturating_sub(known_missing_events));
    let known_missing_without_sequence_gap =
        missing_sequence_events.map(|missing| known_missing_events.saturating_sub(missing));
    let elapsed_seconds = submission_elapsed.as_secs_f64();
    let offered_rate = if elapsed_seconds > 0.0 {
        offered as f64 / elapsed_seconds
    } else {
        0.0
    };
    let completed_elapsed = started.elapsed();

    println!("measurement=paced_capture_session_trace_history");
    println!(
        "build_profile={}",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "optimized"
        }
    );
    println!("target_events_per_second={}", config.rate);
    println!("duration_ms={}", config.duration_ms);
    println!("duration_semantics=nominal_pacing_schedule_not_wall_deadline");
    println!("pacing_mode={}", config.pacing_mode.as_str());
    println!("pacing_period_ns={}", 1_000_000_000_u64 / config.rate);
    println!(
        "pacing_late_deadline_events={}",
        pacing_stats.late_deadline_events
    );
    println!(
        "pacing_max_completion_lateness_ns={}",
        pacing_stats.max_completion_lateness_ns
    );
    println!("pacing_schedule_rebases={}", pacing_stats.schedule_rebases);
    println!("pacing_catch_up_events={}", pacing_stats.catch_up_events);
    println!(
        "pacing_max_catch_up_streak={}",
        pacing_stats.max_catch_up_streak
    );
    println!("pacing_catch_up_streak_limit={MAX_CATCH_UP_STREAK}");
    println!("pacing_lateness_boundary=submit_completion_vs_scheduled_deadline");
    println!("pacing_catch_up_boundary=event_start_after_deadline");
    println!("sources={SOURCE_COUNT}");
    println!("process_id={}", std::process::id());
    println!("platform_os={}", std::env::consts::OS);
    println!("platform_arch={}", std::env::consts::ARCH);
    println!(
        "available_parallelism={}",
        thread::available_parallelism().map_or(0, usize::from)
    );
    println!("requested_events={requested}");
    println!("events_offered={offered}");
    println!("events_accepted={accepted}");
    println!("session_accepted_events={session_accepted}");
    println!("session_rejected_events={session_rejected}");
    println!("events_delivered={delivered}");
    println!("producer_rejections={producer_rejections}");
    println!("shared_budget_rejections={budget_rejections}");
    println!("receiver_overflow_events={receiver_overflow}");
    println!("stop_discarded_events={stop_discarded}");
    println!("detached_overflow_events={detached_overflow}");
    println!("detached_discarded_events={detached_discarded}");
    println!("known_missing_events={known_missing_events}");
    println!("forward_sequence_gap_observations={forward_gap_observations}");
    match missing_sequence_events {
        Some(missing) => println!("missing_sequence_events={missing}"),
        None => println!("missing_sequence_events=unavailable_due_to_order_errors"),
    }
    println!(
        "sequence_gaps_match_known_loss={}",
        reconciled_sequence_gaps
            .map_or_else(|| "unavailable".to_owned(), |value| value.to_string())
    );
    println!(
        "unaccounted_sequence_gap_events={}",
        unaccounted_sequence_gaps
            .map_or_else(|| "unavailable".to_owned(), |value| value.to_string())
    );
    println!(
        "known_missing_without_sequence_gap={}",
        known_missing_without_sequence_gap
            .map_or_else(|| "unavailable".to_owned(), |value| value.to_string())
    );
    println!("sequence_order_errors={sequence_order_errors}");
    println!("payload_mismatches={payload_mismatches}");
    println!("metadata_mismatches={metadata_mismatches}");
    println!("validation_mismatches={validation_mismatches}");
    println!("clock_anomalies={clock_anomalies}");
    println!("trace_history_admitted={history_admitted}");
    println!("trace_history_retained={history_retained}");
    println!("trace_history_evicted={history_evicted}");
    println!("trace_page_rows={history_pages}");
    println!("accepted_checksum=0x{accepted_checksum:016x}");
    println!("delivered_checksum=0x{delivered_checksum:016x}");
    println!(
        "checksum_matches={}",
        accepted_checksum == delivered_checksum
    );
    println!("submission_elapsed_seconds={elapsed_seconds:.6}");
    println!("observed_offered_events_per_second={offered_rate:.0}");
    println!(
        "completion_elapsed_seconds={:.6}",
        completed_elapsed.as_secs_f64()
    );
    println!("capture_batch_events={BATCH_EVENTS}");
    println!("capture_flush_deadline_ms={}", FLUSH_AFTER.as_millis());
    println!("receiver_queue_batches={}", config.queue_batches);
    for subscription in &final_status.subscriptions {
        println!(
            "source_{}_receiver_peak_pending_batches={}",
            subscription.source.get(),
            subscription.peak_pending_batches,
        );
    }
    println!("trace_history_max_bytes_per_source={HISTORY_BYTES_PER_SOURCE}");
    let peak_budget_bytes = budget.peak_bytes();
    println!("shared_batch_budget_target_bytes={}", budget.target_bytes());
    println!("shared_batch_budget_bytes={}", budget.limit_bytes());
    println!("shared_batch_budget_peak_bytes={peak_budget_bytes}");
    println!(
        "shared_batch_budget_over_target_bytes={}",
        peak_budget_bytes.saturating_sub(budget.target_bytes())
    );
    println!("latency_samples={}", histogram.samples);
    println!("latency_histogram_fine_resolution_ns={FINE_HISTOGRAM_WIDTH_NS}");
    println!("latency_histogram_fine_limit_ns={FINE_HISTOGRAM_LIMIT_NS}");
    println!("latency_histogram_coarse_resolution_ns={COARSE_HISTOGRAM_WIDTH_NS}");
    println!("latency_histogram_overflow_threshold_ns={HISTOGRAM_OVERFLOW_THRESHOLD_NS}");
    println!("latency_histogram_overflows={}", histogram.overflows);
    for percentile in [50, 95, 99] {
        match histogram.percentile_estimate(percentile) {
            Some(PercentileEstimate::UpperBound(upper_ns)) => {
                println!("trace_latency_p{percentile}_upper_bound_ns={upper_ns}")
            }
            Some(PercentileEstimate::AtLeast(lower_ns)) => {
                println!("trace_latency_p{percentile}_at_least_ns={lower_ns}")
            }
            None => println!("trace_latency_p{percentile}_upper_bound_ns=unavailable"),
        }
    }
    println!("latency_boundary=before_fixture_construction_to_trace_history_append");
    println!(
        "latency_interval_includes=fixture_construction_submission_publication_flush_dequeue_trace_append"
    );
    println!("run_workload_includes=scheduled_pacing_checksums_validation_and_latency_measurement");
    println!("timing_excludes=gui_adapter_io_recording_and_hardware");

    if offered != requested
        || accepted > offered
        || session_accepted != accepted
        || session_rejected != producer_rejections
        || delivered > accepted
        || history_admitted != delivered
        || known_missing_events != 0
        || missing_sequence_events != Some(known_missing_events)
        || sequence_order_errors != 0
        || validation_mismatches != 0
        || payload_mismatches != 0
        || metadata_mismatches != 0
        || clock_anomalies != 0
        || accepted_checksum != delivered_checksum
        || pacing_stats.max_catch_up_streak > MAX_CATCH_UP_STREAK
        || (config.pacing_mode == PacingMode::ResetOnLateness && pacing_stats.catch_up_events != 0)
        || receiver_overflow != 0
        || stop_discarded != 0
        || budget_rejections != 0
    {
        return Err("Capture had known loss or validation inconsistencies".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing_accepts_defaults_and_bounded_duration() {
        assert_eq!(
            parse_args(&[]),
            Ok(Config {
                rate: DEFAULT_RATE,
                duration_ms: DEFAULT_DURATION_MS,
                pacing_mode: PacingMode::ResetOnLateness,
                queue_batches: QUEUE_BATCHES,
            })
        );
        assert_eq!(
            parse_args(&["40000", "500"]),
            Ok(Config {
                rate: 40_000,
                duration_ms: 500,
                pacing_mode: PacingMode::ResetOnLateness,
                queue_batches: QUEUE_BATCHES,
            })
        );
        assert_eq!(
            parse_args(&["50000", "1800000"]),
            Ok(Config {
                rate: 50_000,
                duration_ms: MAX_DURATION_MS,
                pacing_mode: PacingMode::ResetOnLateness,
                queue_batches: QUEUE_BATCHES,
            })
        );
        assert_eq!(
            parse_args(&["50000", "1000", "catch-up"]),
            Ok(Config {
                rate: 50_000,
                duration_ms: 1_000,
                pacing_mode: PacingMode::BoundedCatchUp,
                queue_batches: QUEUE_BATCHES,
            })
        );
        assert!(parse_args(&["0"]).is_err());
        assert!(parse_args(&["50000", "99"]).is_err());
        assert!(parse_args(&["50000", "1800001"]).is_err());
        assert!(parse_args(&["1", "100", "extra"]).is_err());
        assert_eq!(
            parse_args(&["50000", "1000", "catch-up", "64"])
                .unwrap()
                .queue_batches,
            64
        );
        assert_eq!(
            parse_args(&["50000", "1000", "catch-up", "1024"])
                .unwrap()
                .queue_batches,
            MAX_QUEUE_BATCHES
        );
        assert!(parse_args(&["50000", "1000", "catch-up", "0"]).is_err());
        assert!(parse_args(&["50000", "1000", "catch-up", "1025"]).is_err());
        assert!(parse_args(&["50000", "1000", "catch-up", "many"]).is_err());
        assert!(parse_args(&["50000", "1000", "catch-up", "32", "extra"]).is_err());
    }

    #[test]
    fn queue_capacity_budget_tracks_config_and_rejects_overflow() {
        assert_eq!(per_source_capture_budget(1_000, 100, 32), Ok(4_400));
        assert_eq!(per_source_capture_budget(1_000, 100, 64), Ok(7_600));
        assert_eq!(per_source_capture_budget(1_000, 100, 256), Ok(26_800));
        assert!(per_source_capture_budget(0, usize::MAX, 1).is_err());
        assert!(per_source_capture_budget(usize::MAX, 1, 0).is_err());
    }

    #[test]
    fn bounded_catch_up_rebases_after_four_late_starts() {
        let mut schedule = PacingSchedule::new(10, PacingMode::BoundedCatchUp);
        for (start, completed) in [(20, 25), (25, 25), (35, 35), (45, 45)] {
            let deadline = schedule.next_deadline_ns;
            schedule.event_started(deadline, start);
            schedule.event_completed(deadline, completed).unwrap();
        }
        assert_eq!(schedule.stats.catch_up_events, MAX_CATCH_UP_STREAK);
        assert_eq!(schedule.stats.max_catch_up_streak, MAX_CATCH_UP_STREAK);
        assert_eq!(schedule.stats.schedule_rebases, 1);
        assert_eq!(schedule.next_deadline_ns, 55);

        let deadline = schedule.next_deadline_ns;
        schedule.event_started(deadline, deadline);
        schedule.event_completed(deadline, deadline).unwrap();
        assert_eq!(schedule.stats.max_catch_up_streak, MAX_CATCH_UP_STREAK);
        assert_eq!(schedule.stats.schedule_rebases, 1);
    }

    #[test]
    fn reset_mode_rebases_after_each_late_completion() {
        let mut schedule = PacingSchedule::new(10, PacingMode::ResetOnLateness);
        for (deadline, start, completed, next) in [(10, 10, 14, 24), (24, 24, 28, 38)] {
            schedule.event_started(deadline, start);
            schedule.event_completed(deadline, completed).unwrap();
            assert_eq!(schedule.next_deadline_ns, next);
        }
        assert_eq!(schedule.stats.catch_up_events, 0);
        assert_eq!(schedule.stats.schedule_rebases, 2);
    }

    #[test]
    fn sequence_gaps_are_separate_from_payload_corruption_and_order_errors() {
        let source = SourceId::new(1);
        let channel = ChannelId::new(0);
        let mut sequence = SequenceTracker::default();
        sequence.observe(0);
        let after_gap = make_event(source, channel, 3, 30);
        sequence.observe(after_gap.id.sequence);

        let expected = expected_delivery_event(source, &after_gap);
        assert_eq!(event_mismatches(&expected, &after_gap), (false, false));
        assert_eq!(sequence.forward_gap_observations, 2);

        let mut corrupted = after_gap;
        corrupted.value = CanFrame::new(
            CanId::standard(0x124).unwrap(),
            CanFrameFlags::CLASSIC,
            8,
            &[0x13; 8],
        )
        .unwrap();
        assert_eq!(event_mismatches(&expected, &corrupted), (true, false));

        sequence.observe(2);
        sequence.observe(4);
        assert_eq!(sequence.forward_gap_observations, 2);
        assert_eq!(sequence.order_errors, 1);
        assert_eq!(sequence.missing_through(6), None);
    }

    #[test]
    fn monotonically_ordered_stream_reports_exact_interior_and_trailing_gaps() {
        let mut sequence = SequenceTracker::default();
        for value in [0, 3, 4] {
            sequence.observe(value);
        }
        assert_eq!(sequence.forward_gap_observations, 2);
        assert_eq!(sequence.order_errors, 0);
        assert_eq!(sequence.missing_through(6), Some(3));
    }

    #[test]
    fn duplicate_sequence_makes_missing_count_unavailable() {
        let mut sequence = SequenceTracker::default();
        for value in [0, 1, 1, 2] {
            sequence.observe(value);
        }
        assert_eq!(sequence.forward_gap_observations, 0);
        assert_eq!(sequence.order_errors, 1);
        assert_eq!(sequence.missing_through(4), None);
    }

    #[test]
    fn maximum_nominal_soak_count_fits_and_event_arithmetic_rejects_overflow() {
        assert_eq!(
            requested_events(Config {
                rate: MAX_RATE,
                duration_ms: MAX_DURATION_MS,
                pacing_mode: PacingMode::ResetOnLateness,
                queue_batches: QUEUE_BATCHES,
            }),
            Ok(450_000_000)
        );
        assert!(requested_events(Config {
            rate: u64::MAX,
            duration_ms: MAX_DURATION_MS,
            pacing_mode: PacingMode::ResetOnLateness,
            queue_batches: QUEUE_BATCHES,
        })
        .is_err());
    }

    #[test]
    fn latency_histogram_preserves_fine_bins_and_extends_to_ten_milliseconds() {
        let mut histogram = LatencyHistogram::default();
        histogram.record(999_000);
        histogram.record(1_000_000);
        assert_eq!(histogram.buckets[999], 1);
        assert_eq!(histogram.buckets[FINE_HISTOGRAM_BUCKETS], 1);

        let mut coarse = LatencyHistogram::default();
        coarse.record(5_000_000);
        coarse.record(HISTOGRAM_OVERFLOW_THRESHOLD_NS - 1);
        assert_eq!(coarse.buckets[FINE_HISTOGRAM_BUCKETS + 400], 1);
        assert_eq!(coarse.buckets[HISTOGRAM_OVERFLOW_BUCKET - 1], 1);

        let mut overflow = LatencyHistogram::default();
        overflow.record(HISTOGRAM_OVERFLOW_THRESHOLD_NS);
        assert_eq!(overflow.overflows, 1);
        assert_eq!(overflow.buckets[HISTOGRAM_OVERFLOW_BUCKET], 1);

        histogram.merge(coarse);
        histogram.merge(overflow);
        assert_eq!(histogram.samples, 5);
        assert_eq!(histogram.overflows, 1);
        assert_eq!(
            histogram.percentile_estimate(20),
            Some(PercentileEstimate::UpperBound(1_000_000))
        );
        assert_eq!(
            histogram.percentile_estimate(40),
            Some(PercentileEstimate::UpperBound(1_010_000))
        );
        assert_eq!(
            histogram.percentile_estimate(60),
            Some(PercentileEstimate::UpperBound(5_010_000))
        );
        assert_eq!(
            histogram.percentile_estimate(80),
            Some(PercentileEstimate::UpperBound(10_000_000))
        );
        assert_eq!(
            histogram.percentile_estimate(100),
            Some(PercentileEstimate::AtLeast(HISTOGRAM_OVERFLOW_THRESHOLD_NS))
        );
        assert_eq!(LatencyHistogram::default().percentile_estimate(99), None);
    }
}
