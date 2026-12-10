//! Reproducible retained-history query measurements without a GUI or adapter.
//!
//! The large tests are opt-in. The small test validates the same fixture in CI.

use std::{
    hint::black_box,
    mem::size_of,
    thread,
    time::{Duration, Instant},
};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, IngestConfig, OverflowPolicy},
    recording::reader::CancelToken,
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, TraceHistory},
    trace_query::{HistoryProbe, RetainedView},
    SourceId,
};

const BATCH_EVENTS: usize = 256;
const PERIOD: usize = 512;
const SEEK_SEED: u64 = 0x0043_414e_4558_5553;

fn fixture_event(sequence: usize) -> Observed<CanFrame> {
    let fd = !(sequence / 4).is_multiple_of(2);
    let (flags, dlc, len) = if fd {
        (CanFrameFlags::FD, 15, 64)
    } else {
        (CanFrameFlags::CLASSIC, 8, 8)
    };
    let bytes = [sequence as u8; 64];
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: sequence as u64,
        },
        channel: ChannelId::new((sequence % 4) as u32),
        timestamp: EventTimestamp::new(
            sequence as u64,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: if (sequence / PERIOD).is_multiple_of(2) {
            EventDirection::Rx
        } else {
            EventDirection::Tx
        },
        value: CanFrame::new(
            CanId::standard(0x100 + (sequence / 8 % 64) as u16).unwrap(),
            flags,
            dlc,
            &bytes[..len],
        )
        .unwrap(),
    }
}

fn fixture(count: usize) -> (TraceHistory<CanFrame>, BatchBudget, Duration) {
    let config = IngestConfig::new(BATCH_EVENTS, 2, 1).unwrap();
    let batch_bytes = BoundedIngest::<CanFrame>::batch_bytes(config).unwrap();
    let retention = count.div_ceil(BATCH_EVENTS) * batch_bytes;
    let budget = BatchBudget::new(retention + 2 * batch_bytes);
    let limits = HistoryLimits::from_ingest_budget::<CanFrame>(retention, config, 2048).unwrap();
    let source = SourceId::new(1);
    let mut history = TraceHistory::new(source, limits);
    let mut ingest = BoundedIngest::with_budget(source, config, budget.clone()).unwrap();
    let (consumer, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 2).unwrap();
    ingest.start().unwrap();

    let started = Instant::now();
    for sequence in 0..count {
        ingest.push(fixture_event(sequence)).unwrap();
        if (sequence + 1) % BATCH_EVENTS == 0 {
            let batch = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
            history.append(batch).unwrap();
        }
    }
    ingest.shutdown().unwrap();
    for batch in receiver {
        history.append(batch).unwrap();
    }
    let elapsed = started.elapsed();
    assert_eq!(ingest.stats().accepted_events, count as u64);
    assert_eq!(ingest.stats().rejected_events, 0);
    assert_eq!(
        ingest
            .consumer_snapshot(consumer)
            .unwrap()
            .stats
            .dropped_events,
        0
    );
    assert_eq!(history.stats().retained_events, count);
    assert_eq!(history.stats().evicted_events, 0);
    assert_eq!(budget.live_bytes(), retention);
    (history, budget, elapsed)
}

fn expected_matches(count: usize, channel: usize, id: usize) -> usize {
    // Every 512 events contain two frames for each channel/ID pair.
    count / PERIOD * 2
        + (0..count % PERIOD)
            .filter(|sequence| sequence % 4 == channel && sequence / 8 == id)
            .count()
}

fn scan(view: &RetainedView<CanFrame>, channel: usize, id: usize) -> usize {
    let channel = ChannelId::new(channel as u32);
    let id = CanId::standard(0x100 + id as u16).unwrap();
    view.batches()
        .iter()
        .flat_map(|batch| batch.events())
        .filter(|event| event.channel == channel && event.value.id() == id)
        .count()
}

fn percentile(samples: &mut [Duration], percent: usize) -> Duration {
    samples.sort_unstable();
    samples[(samples.len() * percent).div_ceil(100) - 1]
}

fn report(label: &str, samples: &mut [Duration]) {
    let p50 = percentile(samples, 50).as_nanos();
    let p95 = percentile(samples, 95).as_nanos();
    let p99 = percentile(samples, 99).as_nanos();
    println!("{label}_p50_ns={p50} {label}_p95_ns={p95} {label}_p99_ns={p99}");
}

fn run_scale(count: usize, trials: usize) {
    let (history, budget, load_time) = fixture(count);
    let probe = HistoryProbe::new();
    let cancel = CancelToken::new();
    println!("measurement=retained_trace_query");
    println!(
        "os={} arch={}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("debug_assertions={}", cfg!(debug_assertions));
    println!("fixture_version=1 events={count} channels=4 sources=1");
    println!("fixture_pattern=mixed_classic8_fd64_1024_keys");
    println!("load_elapsed_ns={}", load_time.as_nanos());
    println!(
        "inline_bytes_per_frame={} backing_bytes={} budget_bytes={} peak_bytes={}",
        size_of::<Observed<CanFrame>>(),
        budget.live_bytes(),
        budget.limit_bytes(),
        budget.peak_bytes()
    );

    for readers in [1, 2, 8, 32] {
        let mut handoff = Vec::with_capacity(trials);
        let mut roundtrip = Vec::with_capacity(trials);
        for _ in 0..trials {
            let started = Instant::now();
            let tickets: Vec<_> = (0..readers).map(|_| probe.request().unwrap()).collect();
            let serve_started = Instant::now();
            probe.serve(&history);
            handoff.push(serve_started.elapsed());
            let views: Vec<_> = tickets
                .iter()
                .map(|ticket| ticket.wait(&cancel, Duration::from_secs(2)).unwrap())
                .collect();
            roundtrip.push(started.elapsed());
            assert!(views.iter().all(|view| view.len() == count));
            black_box(&views);
        }
        report(&format!("readers_{readers}_serve"), &mut handoff);
        report(&format!("readers_{readers}_roundtrip"), &mut roundtrip);
    }

    let view = RetainedView::from_history(&history);
    let mut seed = SEEK_SEED;
    let mut seeks = Vec::with_capacity(trials);
    for _ in 0..trials {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let sequence = seed % count as u64;
        let started = Instant::now();
        let event = black_box(view.event_by_sequence(black_box(sequence))).unwrap();
        seeks.push(started.elapsed());
        assert_eq!(*event, fixture_event(sequence as usize));
    }
    println!("seek_seed=0x{SEEK_SEED:016x}");
    report("indexed_sequence_seek", &mut seeks);

    // Independent filters over the same backing batches; the timing includes
    // scoped thread creation and joining, not acquisition or GUI publication.
    for readers in [1, 2, 8] {
        let started = Instant::now();
        thread::scope(|scope| {
            let jobs: Vec<_> = (0..readers)
                .map(|index| {
                    let view = &view;
                    scope.spawn(move || scan(view, index % 4, index * 7))
                })
                .collect();
            for (index, job) in jobs.into_iter().enumerate() {
                assert_eq!(
                    job.join().unwrap(),
                    expected_matches(count, index % 4, index * 7)
                );
            }
        });
        println!(
            "readers_{readers}_filter_wall_ns={}",
            started.elapsed().as_nanos()
        );
    }

    assert_eq!(
        budget.live_bytes(),
        history.stats().retained_batches
            * BoundedIngest::<CanFrame>::batch_bytes(
                IngestConfig::new(BATCH_EVENTS, 2, 1).unwrap()
            )
            .unwrap()
    );
    // A retained view keeps the existing budget charge even after history drops.
    let retained = budget.live_bytes();
    drop(history);
    assert_eq!(budget.live_bytes(), retained);
    drop(view);
    assert_eq!(budget.live_bytes(), 0);
}

#[test]
fn scale_fixture_small() {
    run_scale(1027, 4);
}

#[test]
#[ignore = "large retained history; run explicitly in release mode"]
fn scale_1m() {
    run_scale(1_000_000, 100);
}

#[test]
#[ignore = "large retained history; run explicitly on a suitable reference host"]
fn scale_10m() {
    run_scale(10_000_000, 100);
}
