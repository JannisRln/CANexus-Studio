//! Measures bounded typed CAN batch admission and one draining consumer.
//!
//! Timing includes per-event fixture construction and mixing, checksum work,
//! typed batch admission, publication, draining, and per-event identity and
//! payload validation. The sink is drained synchronously on the producer
//! thread. This executable does not measure adapters, real input pacing, Trace
//! queries, GUI work, durable recording, or hardware.

use std::{env, process::ExitCode, sync::mpsc::Receiver, time::Instant};

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    ingest::{BatchBudget, BoundedIngest, ConsumerId, IngestConfig, OverflowPolicy, SharedBatch},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

const SOURCE_COUNT: usize = 4;
const BATCH_EVENTS: usize = 256;
const QUEUE_BATCHES: usize = 8;
const MAX_CONSUMERS: usize = 1;
const DEFAULT_EVENTS: u64 = 1_000_000;
const WARMUP_EVENTS: u64 = 10_000;
const FIXTURE_SEED: u64 = 0x0043_414e_4558_5553;

struct Producer {
    source: SourceId,
    channel: ChannelId,
    consumer: ConsumerId,
    next_delivery_sequence: u64,
    ingest: BoundedIngest<CanFrame>,
    sink: Receiver<SharedBatch<CanFrame>>,
}

#[derive(Default)]
struct Totals {
    offered: u64,
    accepted: u64,
    rejected: u64,
    batches: u64,
    delivered: u64,
    checksum: u64,
    expected_checksum: u64,
    checksum_mismatches: u64,
    queue_drops: u64,
}

fn main() -> ExitCode {
    match parse_event_count().and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            eprintln!("Usage: cargo run --release -p canexus-core --example ingest_throughput -- [EVENT_COUNT]");
            ExitCode::FAILURE
        }
    }
}

fn parse_event_count() -> Result<u64, String> {
    let mut args = env::args().skip(1);
    let Some(value) = args.next() else {
        return Ok(DEFAULT_EVENTS);
    };
    if args.next().is_some() {
        return Err("Expected at most one event count".into());
    }
    let count = value
        .parse::<u64>()
        .map_err(|_| "Event count must be an integer in 1..=u64::MAX")?;
    if count == 0 {
        return Err("Event count must be greater than zero".into());
    }
    Ok(count)
}

fn run(measured_events: u64) -> Result<(), String> {
    let config = IngestConfig::new(BATCH_EVENTS, QUEUE_BATCHES, MAX_CONSUMERS)
        .map_err(|error| format!("Invalid ingest configuration: {error:?}"))?;
    let sources: Vec<_> = (0..SOURCE_COUNT)
        .map(|source| SourceId::new(source as u64))
        .collect();
    let total_events = measured_events
        .checked_add(WARMUP_EVENTS)
        .ok_or_else(|| "Event count plus warmup overflows".to_owned())?;
    let batch_count_per_source = total_events
        .div_ceil(SOURCE_COUNT as u64)
        .div_ceil(BATCH_EVENTS as u64);
    let batch_slots = (QUEUE_BATCHES as u64 + 1).min(batch_count_per_source);
    let budget_bytes = batch_bytes::<CanFrame>(config)?
        .checked_mul(SOURCE_COUNT)
        .and_then(|bytes| bytes.checked_mul(batch_slots as usize))
        .ok_or_else(|| "The requested bounded budget exceeds addressable memory".to_owned())?;
    let budget = BatchBudget::new(budget_bytes);
    let mut producers = Vec::with_capacity(SOURCE_COUNT);

    for (index, &source) in sources.iter().enumerate() {
        let channel = ChannelId::new(index as u32);
        let mut ingest = BoundedIngest::with_budget(source, config, budget.clone())
            .map_err(|error| format!("Cannot reserve producer {index}: {error:?}"))?;
        let (consumer, sink) = ingest
            .subscribe(OverflowPolicy::DropNewest, QUEUE_BATCHES)
            .map_err(|error| format!("Cannot register draining sink: {error:?}"))?;
        ingest
            .start()
            .map_err(|error| format!("Cannot start producer: {error:?}"))?;
        producers.push(Producer {
            source,
            channel,
            consumer,
            next_delivery_sequence: 0,
            ingest,
            sink,
        });
    }

    let mut totals = Totals::default();
    let mut sequence = [0_u64; SOURCE_COUNT];

    if total_events > WARMUP_EVENTS {
        drive(
            &mut producers,
            &mut sequence,
            WARMUP_EVENTS,
            &mut totals,
            false,
        )?;
        for producer in &mut producers {
            producer
                .ingest
                .flush()
                .map_err(|error| format!("Cannot flush warmup tail: {error:?}"))?;
        }
        drain(&mut producers, &mut totals)?;
        println!("warmup_drained_events={}", totals.delivered);
        totals = Totals::default();
    }

    let started = Instant::now();
    drive(
        &mut producers,
        &mut sequence,
        measured_events,
        &mut totals,
        true,
    )?;
    for producer in &mut producers {
        producer
            .ingest
            .shutdown()
            .map_err(|error| format!("Cannot shut down producer: {error:?}"))?;
    }
    drain(&mut producers, &mut totals)?;
    totals.queue_drops = producers
        .iter()
        .map(|producer| {
            producer
                .ingest
                .consumer_snapshot(producer.consumer)
                .map_or(0, |stats| stats.stats.dropped_events)
        })
        .sum();
    let elapsed = started.elapsed();

    let seconds = elapsed.as_secs_f64();
    let events_per_second = if seconds > 0.0 {
        totals.delivered as f64 / seconds
    } else {
        0.0
    };
    println!("measurement=headless_typed_ingest_drain");
    println!(
        "build_profile={}",
        if cfg!(debug_assertions) {
            "debug_assertions_enabled"
        } else {
            "debug_assertions_disabled"
        }
    );
    println!("sources={SOURCE_COUNT}");
    println!("seed=0x{FIXTURE_SEED:014x}");
    println!("pattern=50_percent_classic_8_byte_50_percent_fd_64_byte");
    println!("events_offered={}", totals.offered);
    println!("events_admitted={}", totals.accepted);
    println!("events_rejected={}", totals.rejected);
    println!("batches_published={}", totals.batches);
    println!("events_delivered={}", totals.delivered);
    println!("consumer_queue_drops={}", totals.queue_drops);
    println!("payload_identity_mismatches={}", totals.checksum_mismatches);
    println!("checksum=0x{:016x}", totals.checksum);
    println!("expected_checksum=0x{:016x}", totals.expected_checksum);
    println!("elapsed_seconds={seconds:.6}");
    println!("delivered_events_per_second={events_per_second:.0}");
    println!("bounded_batch_budget_bytes={budget_bytes}");
    println!("timing_includes=fixture_construction_and_mixing,checksum,identity_and_payload_validation,push,publication,synchronous_consumer_drain,shutdown_and_tail_drain");
    println!("timing_excludes=warmup,setup,adapter_io,real_input_pacing,trace_queries,gui,recording,hardware");

    let expected_events = measured_events;
    if totals.offered != expected_events
        || totals.accepted != expected_events
        || totals.rejected != 0
        || totals.delivered != expected_events
        || totals.queue_drops != 0
        || totals.checksum_mismatches != 0
        || totals.checksum != totals.expected_checksum
    {
        return Err("Measured run did not deliver the offered fixture exactly".into());
    }
    Ok(())
}

fn drive(
    producers: &mut [Producer],
    sequence: &mut [u64; SOURCE_COUNT],
    count: u64,
    totals: &mut Totals,
    measured: bool,
) -> Result<(), String> {
    for global_index in 0..count {
        let source_index = (global_index % SOURCE_COUNT as u64) as usize;
        let source_sequence = sequence[source_index];
        let source = producers[source_index].source;
        let event = fixture_event(source, producers[source_index].channel, source_sequence);
        if measured {
            totals.offered += 1;
            totals.expected_checksum ^= payload_checksum(&event);
        }
        match producers[source_index].ingest.push(event) {
            Ok(()) => {
                sequence[source_index] += 1;
                if measured {
                    totals.accepted += 1;
                }
            }
            Err(error) => {
                if measured {
                    totals.rejected += 1;
                }
                return Err(format!("Fixture admission failed: {error:?}"));
            }
        }
        if (source_sequence + 1).is_multiple_of(BATCH_EVENTS as u64) {
            drain(producers, totals)?;
        }
    }
    Ok(())
}

fn drain(producers: &mut [Producer], totals: &mut Totals) -> Result<(), String> {
    for producer in producers {
        while let Ok(batch) = producer.sink.try_recv() {
            totals.batches += 1;
            for event in batch.events() {
                totals.delivered += 1;
                totals.checksum ^= payload_checksum(event);
                if !validate_and_advance_delivery(event, producer) {
                    totals.checksum_mismatches += 1;
                }
            }
        }
    }
    Ok(())
}

fn validate_and_advance_delivery(event: &Observed<CanFrame>, producer: &mut Producer) -> bool {
    let expected = fixture_event(
        producer.source,
        producer.channel,
        producer.next_delivery_sequence,
    );
    if event != &expected {
        return false;
    }
    producer.next_delivery_sequence += 1;
    true
}

fn fixture_event(source: SourceId, channel: ChannelId, sequence: u64) -> Observed<CanFrame> {
    let fd = sequence % 2 == 1;
    let data_len = if fd { 64 } else { 8 };
    let mut payload = [0_u8; 64];
    for (index, byte) in payload[..data_len].iter_mut().enumerate() {
        *byte = mix(FIXTURE_SEED ^ sequence ^ ((source.get() << 32) | index as u64)) as u8;
    }
    let frame = CanFrame::new(
        CanId::standard((sequence % 2048) as u16).expect("masked standard CAN ID"),
        if fd {
            CanFrameFlags::FD
        } else {
            CanFrameFlags::CLASSIC
        },
        if fd { 15 } else { 8 },
        &payload[..data_len],
    )
    .expect("fixed valid fixture frame");
    Observed {
        id: RawEventId { source, sequence },
        channel,
        timestamp: EventTimestamp::new(
            sequence,
            ClockDomainId::new(source.get()),
            TimestampResolution::new(1, 1).expect("positive resolution"),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: frame,
    }
}

fn payload_checksum(event: &Observed<CanFrame>) -> u64 {
    let mut checksum = mix(event.id.sequence ^ event.id.source.get().rotate_left(17));
    checksum ^= mix(u64::from(event.channel.get()) ^ event.timestamp.ticks.rotate_left(11));
    checksum ^= mix(u64::from(event.value.id().raw()) ^ u64::from(event.value.dlc()));
    for (index, byte) in event.value.data().iter().enumerate() {
        checksum = checksum.rotate_left(5) ^ mix(u64::from(*byte) | ((index as u64) << 8));
    }
    checksum
}

fn mix(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn batch_bytes<T>(config: IngestConfig) -> Result<usize, String> {
    let batch = BoundedIngest::<T>::batch_bytes(config)
        .map_err(|error| format!("Batch size overflow: {error:?}"))?;
    Ok(batch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::can::CanFormat;

    #[test]
    fn fixture_is_reproducible_and_alternates_classic_and_fd() {
        let source = SourceId::new(2);
        for sequence in 0..4 {
            let first = fixture_event(source, ChannelId::new(2), sequence);
            let second = fixture_event(source, ChannelId::new(2), sequence);
            assert_eq!(first, second);
            assert_eq!(
                first.value.data().len(),
                if sequence % 2 == 0 { 8 } else { 64 }
            );
            assert_eq!(
                first.value.flags().format,
                if sequence % 2 == 0 {
                    CanFormat::Classic
                } else {
                    CanFormat::Fd
                }
            );
            assert_eq!(payload_checksum(&first), payload_checksum(&second));
        }
    }

    #[test]
    fn delivery_validation_requires_exact_next_identity_and_payload() {
        let source = SourceId::new(2);
        let channel = ChannelId::new(2);
        let mut ingest = BoundedIngest::new(
            source,
            IngestConfig::new(BATCH_EVENTS, QUEUE_BATCHES, MAX_CONSUMERS).unwrap(),
        );
        let (consumer, sink) = ingest
            .subscribe(OverflowPolicy::DropNewest, QUEUE_BATCHES)
            .unwrap();
        ingest.start().unwrap();
        let mut producer = Producer {
            source,
            channel,
            consumer,
            next_delivery_sequence: 0,
            ingest,
            sink,
        };

        let duplicate = fixture_event(source, channel, 1);
        assert!(!validate_and_advance_delivery(&duplicate, &mut producer));
        assert_eq!(producer.next_delivery_sequence, 0);

        let mut corrupted = fixture_event(source, channel, 0);
        corrupted.value = fixture_event(source, channel, 1).value;
        assert!(!validate_and_advance_delivery(&corrupted, &mut producer));
        assert_eq!(producer.next_delivery_sequence, 0);

        let expected = fixture_event(source, channel, 0);
        assert!(validate_and_advance_delivery(&expected, &mut producer));
        assert_eq!(producer.next_delivery_sequence, 1);
    }

    #[test]
    fn accepts_only_a_single_positive_event_count() {
        fn parse(args: &[&str]) -> Result<u64, String> {
            if args.is_empty() {
                return Ok(DEFAULT_EVENTS);
            }
            if args.len() > 1 {
                return Err("Expected at most one event count".into());
            }
            let count = args[0]
                .parse::<u64>()
                .map_err(|_| "Event count must be an integer".to_owned())?;
            if count == 0 {
                return Err("Event count must be greater than zero".into());
            }
            Ok(count)
        }
        assert_eq!(parse(&["25"]), Ok(25));
        assert_eq!(parse(&[]), Ok(DEFAULT_EVENTS));
        assert!(parse(&["0"]).is_err());
        assert!(parse(&["abc"]).is_err());
        assert!(parse(&["1", "2"]).is_err());
    }
}
