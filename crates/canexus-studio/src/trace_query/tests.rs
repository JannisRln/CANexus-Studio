use super::*;
use crate::{
    spill_pages::fixture::{evicted_history, BATCH_EVENTS, RAM_BATCHES},
    trace_controls::ModeControls,
    trace_projection::project_rows,
};
use canexus_core::{
    can::{CanFormat, CanFrameFlags},
    event::{EventDirection, RawEventId},
    ingest::{BoundedIngest, IngestConfig, OverflowPolicy, SharedBatch},
    time::{ClockDomainId, TimestampOrigin, TimestampQuality, TimestampResolution},
    trace_history::{HistoryLimits, TraceHistory},
};
use std::{
    sync::{atomic::AtomicBool, Mutex},
    thread,
    time::Instant,
};

const SOURCE: SourceId = SourceId::new(1);

/// Deterministic traffic with several IDs, channels, payloads, formats and
/// directions, so every filter and sort column has distinct values.
pub(crate) fn traffic(sequence: u64) -> Observed<CanFrame> {
    let id = 0x100 + (sequence * 7) % 13;
    let fd = sequence.is_multiple_of(11);
    let len = if fd { 12 } else { (sequence % 8) as usize };
    let data: Vec<u8> = (0..len)
        .map(|i| (sequence.wrapping_mul(31) as u8).wrapping_add(i as u8 * 3))
        .collect();
    Observed {
        id: RawEventId {
            source: SOURCE,
            sequence,
        },
        channel: ChannelId::new((sequence % 3) as u32),
        direction: if sequence.is_multiple_of(5) {
            EventDirection::Tx
        } else {
            EventDirection::Rx
        },
        timestamp: EventTimestamp::new(
            10 * sequence + sequence % 4,
            ClockDomainId::new(1),
            TimestampResolution::new(1_000_000, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        value: CanFrame::new(
            CanId::standard(id as u16).unwrap(),
            if fd {
                CanFrameFlags::FD
            } else {
                CanFrameFlags::CLASSIC
            },
            if fd { 9 } else { len as u8 },
            &data,
        )
        .unwrap(),
    }
}

pub(crate) fn batch_of(events: &[Observed<CanFrame>]) -> SharedBatch<CanFrame> {
    let config = IngestConfig::new(events.len(), 1, 1).unwrap();
    let mut ingest = BoundedIngest::new(SOURCE, config);
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 1).unwrap();
    ingest.start().unwrap();
    for event in events {
        ingest.push(*event).unwrap();
    }
    ingest.shutdown().unwrap();
    receiver.recv().unwrap()
}

fn limits() -> HistoryLimits {
    HistoryLimits::new(1 << 40, 1 << 20, 2048).unwrap()
}

pub(crate) fn history_of(count: u64, batch: u64) -> TraceHistory<CanFrame> {
    history_range(0..count, batch)
}

fn history_range(range: std::ops::Range<u64>, batch: u64) -> TraceHistory<CanFrame> {
    let mut history = TraceHistory::new(SOURCE, limits());
    let events: Vec<_> = range.map(traffic).collect();
    for chunk in events.chunks(batch as usize) {
        history.append(batch_of(chunk)).unwrap();
    }
    history
}

pub(crate) fn archive_source(history: TraceHistory<CanFrame>) -> HistorySource {
    HistorySource {
        ram: RamSource::Archive(Arc::new(StoppedHistory::for_test(history))),
        spill: None,
        transfers: TransferLog::default(),
    }
}

fn controls(edit: impl FnOnce(&mut ModeControls)) -> ModeControls {
    let mut controls = ModeControls::default();
    edit(&mut controls);
    controls
}

pub(crate) fn spec(mode: TraceMode, controls: &ModeControls, cap: usize) -> QuerySpec {
    QuerySpec {
        mode,
        filters: controls.parse_filters().unwrap(),
        sort: controls.sort,
        descending: controls.descending,
        then: controls.then.clone(),
        related: controls.related,
        need_delta: controls.sort_place(Column::Delta).is_some(),
        need_previous: false,
        max_results: cap,
        keep_last: false,
        first_visible: 0,
    }
}

pub(crate) fn request(spec: QuerySpec, source: HistorySource) -> QueryRequest {
    QueryRequest {
        spec,
        origins: TimeOrigins::default(),
        dbc: Vec::new(),
        source,
        cancel: CancelToken::new(),
        progress: Arc::new(Progress::default()),
        observer: None,
    }
}

/// The reference implementation: project, filter and sort the whole event
/// list with the same primitives the single-page path uses.
fn brute_force(
    events: &[Observed<CanFrame>],
    mode: TraceMode,
    controls: &ModeControls,
) -> Vec<(u64, u64, u64)> {
    let filters = controls.parse_filters().unwrap();
    let ctx = ViewContext::default();
    let mut rows = project_rows(events.iter(), mode);
    if mode == TraceMode::Chronological && controls.sort_place(Column::Delta).is_some() {
        crate::trace_projection::annotate_same_id_deltas(&mut rows, &mut Default::default());
    }
    rows.retain(|row| filters.matches(row, &ctx));
    let first = |row: &TraceRow<'_>| row.first_sequence;
    // The least important order first; every later sort keeps it for equal rows.
    rows.sort_by_key(first);
    if controls.descending {
        rows.reverse();
    }
    let levels: Vec<_> = controls.sort_columns().collect();
    for level in levels.iter().rev().filter(|_| !controls.then.is_empty()) {
        rows.sort_by(|a, b| {
            let order = match level.column {
                Column::Data => a.event.value.data().cmp(b.event.value.data()),
                Column::Sequence if mode == TraceMode::Fixed => first(a).cmp(&first(b)),
                column => numeric_sort_key(column, a).cmp(&numeric_sort_key(column, b)),
            };
            if level.descending {
                order.reverse()
            } else {
                order
            }
        });
    }
    if !controls.then.is_empty() {
        return rows
            .iter()
            .map(|row| (row.event.id.sequence, row.first_sequence, row.count))
            .collect();
    }
    match controls.sort {
        Column::Data => rows.sort_by(|a, b| {
            (a.event.value.data(), first(a)).cmp(&(b.event.value.data(), first(b)))
        }),
        Column::Sequence if mode == TraceMode::Fixed => rows.sort_by_key(first),
        column => rows.sort_by_key(|row| (numeric_sort_key(column, row), first(row))),
    }
    if controls.descending {
        rows.reverse();
    }
    rows.iter()
        .map(|row| (row.event.id.sequence, row.first_sequence, row.count))
        .collect()
}

fn all_pages(result: &QueryResult, source: &HistorySource) -> Vec<(u64, u64, u64)> {
    let cancel = CancelToken::new();
    let mut out = Vec::new();
    let mut start = 0;
    while start < result.entries.len() {
        let page = fetch_page(result, source, start, 2048, &cancel).unwrap();
        assert_eq!(page.released, 0);
        out.extend(
            page.events
                .iter()
                .zip(page.stats.iter())
                .map(|(event, stat)| (event.id.sequence, stat.first_sequence, stat.count)),
        );
        start += 2048;
    }
    out
}

fn sort_cases(delta: bool) -> Vec<(Column, bool)> {
    [
        Column::Sequence,
        Column::Time,
        Column::Channel,
        Column::Id,
        Column::Format,
        Column::Data,
        Column::Dir,
        Column::Dlc,
        Column::Length,
        Column::Flags,
        Column::Delta,
    ]
    .into_iter()
    .filter(|column| delta || *column != Column::Delta)
    .flat_map(|column| [(column, false), (column, true)])
    .collect()
}

#[test]
fn chronological_query_matches_a_brute_force_filter_and_sort_beyond_one_page() {
    let count = 6_000;
    let events: Vec<_> = (0..count).map(traffic).collect();
    let source = archive_source(history_of(count, 100));
    let filters: [fn(&mut ModeControls); 4] = [
        |_| {},
        |c| c.id = "100..107".into(),
        |c| {
            c.channel = "2".into();
            c.dir = Some(EventDirection::Rx);
        },
        |c| c.format = Some(CanFormat::Fd),
    ];
    for (filter_index, filter) in filters.iter().enumerate() {
        for (sort, descending) in sort_cases(true) {
            let view = controls(|c| {
                filter(c);
                c.sort = sort;
                c.descending = descending;
            });
            let result = run(request(
                spec(TraceMode::Chronological, &view, 10_000),
                source.clone(),
            ))
            .unwrap();
            let expected = brute_force(&events, TraceMode::Chronological, &view);
            assert!(filter_index != 0 || expected.len() > 2048);
            assert_eq!(result.total_matches as usize, expected.len());
            assert!(!result.truncated());
            assert_eq!(result.scanned_events, count);
            assert_eq!(
                all_pages(&result, &source)
                    .iter()
                    .map(|row| row.0)
                    .collect::<Vec<_>>(),
                expected.iter().map(|row| row.0).collect::<Vec<_>>(),
                "filter {filter_index} sort {sort:?} descending {descending}"
            );
        }
    }
}

#[test]
fn fixed_query_aggregates_the_whole_history_not_one_page() {
    let count = 6_000;
    let events: Vec<_> = (0..count).map(traffic).collect();
    let source = archive_source(history_of(count, 128));
    for (sort, descending) in sort_cases(false) {
        for filter in [
            (|_: &mut ModeControls| {}) as fn(&mut ModeControls),
            |c: &mut ModeControls| c.count = "400..2000".into(),
        ] {
            let view = controls(|c| {
                filter(c);
                c.sort = sort;
                c.descending = descending;
            });
            let result = run(request(
                spec(TraceMode::Fixed, &view, 10_000),
                source.clone(),
            ))
            .unwrap();
            let expected = brute_force(&events, TraceMode::Fixed, &view);
            assert_eq!(all_pages(&result, &source), expected);
        }
    }
    // Counts span all 6000 events, far beyond one 2048-row page.
    let view = controls(|_| {});
    let result = run(request(spec(TraceMode::Fixed, &view, 1000), source.clone())).unwrap();
    let page = fetch_page(&result, &source, 0, 2048, &CancelToken::new()).unwrap();
    assert_eq!(page.stats.iter().map(|stat| stat.count).sum::<u64>(), count);
    assert!(page.stats.iter().any(|stat| stat.cycle_ticks.is_some()));
}

#[test]
fn further_sort_columns_order_the_rows_the_ones_before_leave_equal() {
    let count = 6_000;
    let events: Vec<_> = (0..count).map(traffic).collect();
    let source = archive_source(history_of(count, 128));
    let level = |column, descending| SortLevel { column, descending };
    let cases = [
        (level(Column::Channel, false), vec![level(Column::Id, true)]),
        (level(Column::Id, true), vec![level(Column::Data, false)]),
        (
            level(Column::Data, false),
            vec![level(Column::Dir, true), level(Column::Sequence, true)],
        ),
        (
            level(Column::Format, true),
            vec![level(Column::Dlc, true), level(Column::Data, true)],
        ),
        (
            level(Column::Channel, true),
            vec![level(Column::Name, false)],
        ),
    ];
    for (primary, then) in cases {
        for mode in [TraceMode::Chronological, TraceMode::Fixed] {
            let view = controls(|c| {
                c.sort_only(primary.column, primary.descending);
                c.then.clone_from(&then);
            });
            let expected = brute_force(&events, mode, &view);
            // All rows, and the first ones of a full result. The cap of a
            // Fixed view also limits its messages.
            let caps: &[usize] = if mode == TraceMode::Fixed {
                &[10_000]
            } else {
                &[10_000, 50]
            };
            for &cap in caps {
                let result = run(request(spec(mode, &view, cap), source.clone())).unwrap();
                let shown = all_pages(&result, &source);
                let first: Vec<_> = expected.iter().take(cap).map(|row| row.0).collect();
                let shown: Vec<_> = shown.iter().map(|row| row.0).collect();
                assert_eq!(shown, first, "{mode:?} {primary:?} {then:?}");
            }
        }
    }
    let view = controls(|c| {
        c.sort_only(Column::Id, false);
        c.cycle_sort(Column::Delta);
    });
    let query = spec(TraceMode::Chronological, &view, 10_000);
    let result = run(request(query, source.clone())).unwrap();
    let expected = brute_force(&events, TraceMode::Chronological, &view);
    assert_eq!(
        all_pages(&result, &source)
            .iter()
            .map(|row| row.0)
            .collect::<Vec<_>>(),
        expected.iter().map(|row| row.0).collect::<Vec<_>>()
    );
}

/// The Change column of a filtered view compares with the frame that was
/// really before, also if the filter leaves that one out (REQ-TRACE-069).
#[test]
fn pages_of_a_filtered_view_carry_the_frame_before_each_row() {
    let events: Vec<_> = (0..6_000).map(traffic).collect();
    let mut expected = project_rows(&events, TraceMode::Chronological);
    crate::trace_projection::annotate_previous(&mut expected);
    let source = archive_source(history_of(6_000, 128));
    let cancel = CancelToken::new();
    for (sort, descending) in [(Column::Sequence, false), (Column::Data, true)] {
        let view = controls(|c| {
            c.id = "100..103".into();
            c.data = "1?".into();
            c.sort_only(sort, descending);
        });
        let query = |need_previous| QuerySpec {
            need_previous,
            ..spec(TraceMode::Chronological, &view, 10_000)
        };
        let result = run(request(query(true), source.clone())).unwrap();
        assert!(result.entries.len() > 100, "{}", result.entries.len());
        let mut left_out = 0;
        for start in (0..result.entries.len()).step_by(50) {
            let page = fetch_page(&result, &source, start, 50, &cancel).unwrap();
            for (event, stat) in page.events.iter().zip(page.stats.iter()) {
                let row = &expected[event.id.sequence as usize];
                assert_eq!(stat.previous.as_ref(), row.previous);
                let shown = |seq| result.entries.iter().any(|entry| entry.seq == seq);
                left_out += usize::from(row.previous.is_some_and(|p| !shown(p.id.sequence)));
            }
        }
        assert!(left_out > 0);

        let result = run(request(query(false), source.clone())).unwrap();
        let page = fetch_page(&result, &source, 0, 50, &cancel).unwrap();
        assert!(page.stats.iter().all(|stat| stat.previous.is_none()));
    }
}

#[test]
fn fixed_history_predecessors_follow_aggregate_identity_across_result_pages() {
    let events: Vec<_> = (0..6_000).map(traffic).collect();
    let expected = project_rows(&events, TraceMode::Fixed);
    let source = archive_source(history_of(6_000, 128));
    let view = controls(|c| {
        c.id = "100..107".into();
        c.sort = Column::Data;
        c.descending = true;
    });
    let mut result = run(request(spec(TraceMode::Fixed, &view, 1000), source.clone())).unwrap();
    assert!(result.entries.len() > 7);
    assert!(result.fixed_previous.len() <= MAX_IDENTITIES);
    let cancel = CancelToken::new();
    for start in (0..result.entries.len()).step_by(7) {
        let page = fetch_page(&result, &source, start, 7, &cancel).unwrap();
        for (event, stat) in page.events.iter().zip(page.stats.iter()) {
            let row = expected
                .iter()
                .find(|row| row.event.id == event.id)
                .unwrap();
            assert_eq!(stat.previous.as_ref(), row.previous);
            assert!(!stat.gap_since_previous);
        }
    }

    let page = fetch_page(&result, &source, 7, 1, &cancel).unwrap();
    let previous = page.stats[0].previous.as_ref().unwrap();
    let current = &page.events[0];
    assert!(current.id.sequence > previous.id.sequence + 1);
    result.gaps.push(SpillGap {
        first_sequence: previous.id.sequence + 1,
        last_sequence: previous.id.sequence + 1,
        events: 1,
        reason: canexus_core::trace_spill::GapReason::Unavailable,
    });
    let fenced = fetch_page(&result, &source, 7, 1, &cancel).unwrap();
    assert!(fenced.stats[0].gap_since_previous);
    let mut row = TraceRow::new(&fenced.events[0]);
    row.previous = fenced.stats[0].previous.as_ref();
    row.gap_since_previous = fenced.stats[0].gap_since_previous;
    assert!(matches!(
        crate::trace_change::row_change(&[], None, &row),
        crate::trace_change::Change::Unknown(_)
    ));
}

#[test]
fn spilled_and_ram_history_are_searched_together() {
    let dir = tempfile::tempdir().unwrap();
    let (spill, history) = evicted_history(dir.path(), 40, 16 << 20);
    let total = 40 * BATCH_EVENTS as u64;
    let ram_oldest = total - (RAM_BATCHES * BATCH_EVENTS) as u64;
    assert_eq!(history.oldest().unwrap().sequence, ram_oldest);
    let source = HistorySource {
        ram: RamSource::Archive(Arc::new(StoppedHistory::for_test(history))),
        spill: Some(spill),
        transfers: TransferLog::default(),
    };
    // The fixture's payload is the low byte of the sequence.
    let view = controls(|c| {
        c.sort = Column::Data;
        c.descending = true;
        c.data = "!=00".into();
    });
    let result = run(request(
        spec(TraceMode::Chronological, &view, 10_000),
        source.clone(),
    ))
    .unwrap();
    let mut expected: Vec<u64> = (0..total).filter(|sequence| sequence % 256 != 0).collect();
    expected.sort_by_key(|sequence| (*sequence as u8, *sequence));
    expected.reverse();
    assert_eq!(result.scanned_events, total);
    assert_eq!(result.total_matches, expected.len() as u64);
    assert!(result.gaps.is_empty());
    let got: Vec<u64> = all_pages(&result, &source)
        .iter()
        .map(|row| row.0)
        .collect();
    assert_eq!(got, expected);
    // Disk rows were copied, RAM rows stay references.
    assert!(result.entries.iter().any(|entry| entry.slot != IN_RAM));
    assert!(result.entries.iter().any(|entry| entry.slot == IN_RAM));
    assert!(result.memory_bytes >= result.entries.len() * size_of::<Entry>());
}

#[test]
fn quota_evicted_disk_ranges_are_reported_as_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let (spill, history) = evicted_history(dir.path(), 400, 16 * 1024);
    let source = HistorySource {
        ram: RamSource::Archive(Arc::new(StoppedHistory::for_test(history))),
        spill: Some(spill),
        transfers: TransferLog::default(),
    };
    let view = controls(|_| {});
    let result = run(request(
        spec(TraceMode::Chronological, &view, 10_000),
        source,
    ))
    .unwrap();
    assert!(
        result
            .gaps
            .iter()
            .any(|gap| gap.reason == canexus_core::trace_spill::GapReason::QuotaEvicted),
        "a quota-limited cache must report where data was deleted"
    );
    assert!(result.total_matches < 400 * BATCH_EVENTS as u64);
    assert_eq!(result.total_matches, result.scanned_events);
}

#[test]
fn entries_released_from_ram_after_the_query_show_as_a_gap() {
    let source = archive_source(history_of(1_000, 50));
    let view = controls(|c| c.sort = Column::Id);
    let result = run(request(
        spec(TraceMode::Chronological, &view, 10_000),
        source,
    ))
    .unwrap();
    // The same history later lost its oldest 500 events.
    let later = archive_source(history_range(500..1_000, 50));
    let page = fetch_page(&result, &later, 0, 2048, &CancelToken::new()).unwrap();
    assert_eq!(page.released, 500);
    assert_eq!(page.events.len(), 500);
    assert_eq!(page.stats.len(), 500);
    assert_eq!(page.released_range, Some((0, 499)));
    assert!(page.events.iter().all(|event| event.id.sequence >= 500));
}

#[test]
fn result_cap_keeps_the_first_n_in_sort_order_and_reports_every_match() {
    let count = 6_000;
    let events: Vec<_> = (0..count).map(traffic).collect();
    let source = archive_source(history_of(count, 100));
    for (sort, descending) in [
        (Column::Id, false),
        (Column::Id, true),
        (Column::Data, true),
        (Column::Sequence, true),
        (Column::Time, false),
    ] {
        let view = controls(|c| {
            c.sort = sort;
            c.descending = descending;
        });
        let result = run(request(
            spec(TraceMode::Chronological, &view, 250),
            source.clone(),
        ))
        .unwrap();
        let expected = brute_force(&events, TraceMode::Chronological, &view);
        assert_eq!(result.total_matches as usize, expected.len());
        assert!(result.truncated());
        assert_eq!(result.entries.len(), 250);
        assert_eq!(
            all_pages(&result, &source)
                .iter()
                .map(|row| row.0)
                .collect::<Vec<_>>(),
            expected
                .iter()
                .take(250)
                .map(|row| row.0)
                .collect::<Vec<_>>(),
            "sort {sort:?} descending {descending}"
        );
        assert!(result.memory_bytes <= 250 * (size_of::<Entry>() + 8));
    }
    // Fixed identities beyond the cap are reported, not silently dropped.
    let view = controls(|_| {});
    let result = run(request(spec(TraceMode::Fixed, &view, 5), source)).unwrap();
    assert_eq!(result.entries.len(), 5);
    assert!(result.notes.iter().any(|note| note.contains("identities")));
}

#[test]
fn name_filter_and_sort_without_a_dbc_match_nothing_and_keep_capture_order() {
    let source = archive_source(history_of(300, 50));
    let view = controls(|c| c.name = "speed".into());
    let result = run(request(
        spec(TraceMode::Chronological, &view, 100),
        source.clone(),
    ))
    .unwrap();
    assert_eq!(result.total_matches, 0);
    let sorted = controls(|c| c.sort = Column::Name);
    let result = run(request(
        spec(TraceMode::Chronological, &sorted, 1000),
        source,
    ))
    .unwrap();
    let order: Vec<u64> = result.entries.iter().map(|entry| entry.seq).collect();
    assert_eq!(order, (0..300).collect::<Vec<_>>());
}

#[test]
fn a_cancelled_query_ends_without_a_result() {
    let source = archive_source(history_of(20_000, 500));
    let view = controls(|_| {});
    let request = request(spec(TraceMode::Chronological, &view, 100), source);
    request.cancel.cancel();
    assert_eq!(run(request).err(), Some(QueryError::Cancelled));
}

#[test]
fn capture_loop_is_not_blocked_by_a_query_over_a_million_events() {
    const PREFILL: u64 = 1_000_000;
    let mut history = history_of(PREFILL, 1024);
    let probe = HistoryProbe::<CanFrame>::new();
    let stop = Arc::new(AtomicBool::new(false));
    let (worker_probe, worker_stop) = (probe.clone(), Arc::clone(&stop));
    // The worker mimics the capture loop: append small batches, answer the
    // probe, and record the longest pass and when each pass ran.
    let worker = thread::spawn(move || {
        let mut next = PREFILL;
        let mut longest = Duration::ZERO;
        let mut passes = Vec::new();
        while !worker_stop.load(Ordering::Relaxed) {
            let pass = Instant::now();
            let events: Vec<_> = (next..next + 64).map(traffic).collect();
            history.append(batch_of(&events)).unwrap();
            next += 64;
            if worker_probe.has_request() {
                worker_probe.serve(&history);
            }
            longest = longest.max(pass.elapsed());
            passes.push(Instant::now());
            thread::sleep(Duration::from_millis(1));
        }
        (longest, next - PREFILL, passes)
    });
    let view = controls(|c| {
        c.id = "100..103".into();
        c.sort = Column::Data;
        c.descending = true;
    });
    let source = HistorySource {
        ram: RamSource::Live(probe),
        spill: None,
        transfers: TransferLog::default(),
    };
    let begin = Instant::now();
    let result = run(request(
        spec(TraceMode::Chronological, &view, 50_000),
        source,
    ))
    .unwrap();
    let end = Instant::now();
    stop.store(true, Ordering::Relaxed);
    let (longest, appended, passes) = worker.join().unwrap();
    assert!(result.scanned_events >= PREFILL);
    assert!(result.newest_sequence.unwrap() >= PREFILL - 1);
    let during = passes
        .iter()
        .filter(|at| **at >= begin && **at <= end)
        .count();
    eprintln!(
        "query over {} events took {:?}; {during} capture passes during it, longest pass \
         {longest:?}, {appended} events appended",
        result.scanned_events,
        end - begin
    );
    // Ingest kept running while the query scanned, and no pass waited for it.
    // The bound is loose on purpose for shared CI machines: a blocked loop
    // would stall for the query's whole duration.
    assert!(
        during >= 3,
        "capture only ran {during} passes during the query"
    );
    assert!(
        longest < Duration::from_millis(400),
        "longest capture pass {longest:?}"
    );
    assert!(appended > 0);
}

#[test]
fn follow_keeps_the_newest_matches_when_the_cap_is_exceeded() {
    let source = archive_source(history_of(6_000, 100));
    let view = controls(|c| c.id = "100..10C".into());
    let mut spec = spec(TraceMode::Chronological, &view, 250);
    spec.keep_last = true;
    let result = run(request(spec, source.clone())).unwrap();
    assert!(result.truncated() && result.kept_last);
    assert_eq!(result.total_matches, 6_000);
    let kept: Vec<u64> = all_pages(&result, &source).iter().map(|r| r.0).collect();
    assert_eq!(kept, (5_750..6_000).collect::<Vec<_>>());
}

#[test]
fn working_set_is_bounded_by_the_cap_and_reported() {
    use crate::trace_query::{Cand, DataKey, NumKey};
    assert!(size_of::<Cand<NumKey>>() < size_of::<Cand<DataKey>>());
    let source = archive_source(history_of(6_000, 100));
    let view = controls(|c| c.sort = Column::Id);
    let result = run(request(
        spec(TraceMode::Chronological, &view, 250),
        source.clone(),
    ))
    .unwrap();
    // At most cap * 1.5 candidates are alive at once.
    let bound = (250 + 125 + 2) * size_of::<Cand<NumKey>>();
    assert!(result.peak_bytes >= result.memory_bytes);
    assert!(
        result.peak_bytes <= bound.next_power_of_two() * 2,
        "{}",
        result.peak_bytes
    );
    assert!(result.peak_bytes < 6_000 * size_of::<Cand<NumKey>>());
    let fixed = run(request(
        spec(TraceMode::Fixed, &controls(|_| {}), 250),
        source,
    ))
    .unwrap();
    assert!(fixed.peak_bytes > fixed.memory_bytes, "aggregates count");
}

#[test]
fn a_query_held_before_its_ram_view_does_not_pin_the_disk_scan_and_capture_is_not_refused() {
    use canexus_core::ingest::{MemoryProfile, ResourceManager};
    use std::sync::atomic::AtomicUsize;
    let config = IngestConfig::new(64, 4, 1).unwrap();
    let charge = BoundedIngest::<CanFrame>::batch_bytes(config).unwrap();
    let manager = ResourceManager::new(MemoryProfile::new(16 * charge, charge, charge).unwrap());
    let budget = manager.capture_budget();
    let mut ingest = BoundedIngest::with_budget(SOURCE, config, budget.clone()).unwrap();
    let (_, receiver) = ingest.subscribe(OverflowPolicy::DropNewest, 4).unwrap();
    ingest.start().unwrap();
    let mut history =
        TraceHistory::new(SOURCE, HistoryLimits::new(usize::MAX / 4, 4, 2048).unwrap());
    let probe = HistoryProbe::<CanFrame>::new();
    let stop = Arc::new(AtomicBool::new(false));
    let appended = Arc::new(AtomicUsize::new(0));
    let (worker_probe, worker_stop, worker_appended) =
        (probe.clone(), Arc::clone(&stop), Arc::clone(&appended));
    let worker = thread::spawn(move || {
        let mut next = 0;
        let mut refused = 0_u64;
        while !worker_stop.load(Ordering::Relaxed) {
            for _ in 0..64 {
                if ingest.push(traffic(next)).is_err() {
                    refused += 1;
                }
                next += 1;
            }
            while let Ok(batch) = receiver.try_recv() {
                history.append(batch).unwrap();
                worker_appended.fetch_add(1, Ordering::Relaxed);
            }
            if worker_probe.has_request() {
                worker_probe.serve(&history);
            }
            thread::sleep(Duration::from_micros(200));
        }
        ingest.shutdown().unwrap();
        (refused, ingest.stats().rejected_events)
    });
    while appended.load(Ordering::Relaxed) < 8 {
        thread::sleep(Duration::from_millis(1));
    }
    // The observer stands in for a long disk scan: capture keeps evicting
    // while the query is between its disk part and its RAM view.
    let held = Arc::new(Mutex::new(None));
    let (observed_budget, observed_appended, observed_held) =
        (budget.clone(), Arc::clone(&appended), Arc::clone(&held));
    let mut request = request(
        spec(
            TraceMode::Chronological,
            &controls(|c| c.sort = Column::Id),
            1000,
        ),
        HistorySource {
            ram: RamSource::Live(probe),
            spill: None,
            transfers: TransferLog::default(),
        },
    );
    request.observer = Some(Arc::new(move |_| {
        let target = observed_appended.load(Ordering::Relaxed) + 60;
        while observed_appended.load(Ordering::Relaxed) < target {
            thread::sleep(Duration::from_millis(1));
        }
        *observed_held.lock().unwrap() = Some(observed_budget.live_bytes());
    }));
    let result = run(request).unwrap();
    stop.store(true, Ordering::Relaxed);
    let (refused, rejected) = worker.join().unwrap();
    let live_during_hold = held.lock().unwrap().expect("observer ran");
    // 4 retained batches plus at most the batch being built or queued.
    assert!(
        live_during_hold <= 6 * charge,
        "{live_during_hold} bytes live, charge {charge}"
    );
    assert_eq!((refused, rejected), (0, 0), "capture was refused");
    assert!(result.total_matches > 0);
}

/// One-message DBC for the spill fixture: ID 0x100, one payload byte.
fn spill_dbc(signal_line: &str) -> Vec<crate::dbc_library::DbcSlot> {
    let text = format!(
        "VERSION \"t\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\nBO_ 256 Tiny: 2 ECU\n {signal_line}\n"
    );
    let entry = crate::dbc_library::import_text(
        canexus_core::dbc::DbcSourceId::new(1),
        "tiny.dbc".into(),
        None,
        &text,
        false,
    )
    .expect("fixture imports");
    vec![crate::dbc_library::DbcSlot {
        entry: Arc::new(entry),
        scope: crate::dbc_library::ChannelScope::All,
        enabled: true,
    }]
}

fn signal_request(
    text: &str,
    dbc: Vec<crate::dbc_library::DbcSlot>,
    source: HistorySource,
    cap: usize,
) -> QueryRequest {
    let view = controls(|c| c.signal = text.into());
    let mut spec = spec(TraceMode::Chronological, &view, cap);
    spec.filters = view.parse_filters_with(&dbc).unwrap();
    let mut request = request(spec, source);
    request.dbc = dbc;
    request
}

#[test]
fn signal_filter_covers_the_spill_and_ram() {
    let dir = tempfile::tempdir().unwrap();
    let (spill, history) = evicted_history(dir.path(), 40, 16 << 20);
    let total = 40 * BATCH_EVENTS as u64;
    let source = HistorySource {
        ram: RamSource::Archive(Arc::new(StoppedHistory::for_test(history))),
        spill: Some(spill),
        transfers: TransferLog::default(),
    };
    // The fixture's payload is the low byte of the sequence; RAM holds the
    // last 32 of 320 events (low bytes 32..63), the rest is on disk.
    let dbc = spill_dbc("SG_ Low : 0|8@1+ (1,0) [0|255] \"\" ECU");
    let result = run(signal_request(
        "Low >= 40",
        dbc.clone(),
        source.clone(),
        10_000,
    ))
    .unwrap();
    let expected: Vec<u64> = (0..total).filter(|sequence| sequence % 256 >= 40).collect();
    assert_eq!(result.scanned_events, total);
    assert_eq!(result.total_matches, expected.len() as u64);
    assert!(result.notes.is_empty(), "{:?}", result.notes);
    let got: Vec<u64> = all_pages(&result, &source)
        .iter()
        .map(|row| row.0)
        .collect();
    assert_eq!(got, expected);
    // Matches came from disk (copied rows) and from RAM (references).
    assert!(result.entries.iter().any(|entry| entry.slot != IN_RAM));
    assert!(result.entries.iter().any(|entry| entry.slot == IN_RAM));
    // A range gives the same rows as the equivalent comparison pair.
    let ranged = run(signal_request("Tiny.Low 10..12", dbc, source, 10_000)).unwrap();
    assert_eq!(
        ranged.total_matches,
        (0..total)
            .filter(|sequence| (10..=12).contains(&(sequence % 256)))
            .count() as u64
    );
}

#[test]
fn signal_filter_counts_rows_it_could_not_decode() {
    let source = archive_source(history_of(300, 50));
    // Byte 1 is missing from payloads shorter than two bytes.
    let dbc = spill_dbc("SG_ High : 8|8@1+ (1,0) [0|255] \"\" ECU");
    let result = run(signal_request("High >= 0", dbc, source, 1000)).unwrap();
    let of_message: Vec<_> = (0..300)
        .map(traffic)
        .filter(|e| e.value.id().raw() == 0x100)
        .collect();
    let short = of_message.iter().filter(|e| e.value.data_len() < 2).count();
    assert!(short > 0 && short < of_message.len());
    assert_eq!(result.total_matches as usize, of_message.len() - short);
    let note = result
        .notes
        .iter()
        .find(|note| note.contains("could not be decoded"));
    assert_eq!(
        note.map(String::as_str),
        Some(format!("{short} rows could not be decoded for the signal filter.").as_str())
    );
}

pub(crate) mod whole_messages {
    use super::*;
    use crate::{
        j1939_transport::{
            tests::{broadcast, config_dbc, frame},
            TransferCollector,
        },
        trace_filter_groups::{FilterGroups, FilterKind, Target},
    };
    use std::time::Duration;

    /// A diagnostic request to 0x7E0 or its answer from 0x7E8.
    pub(crate) fn uds(sequence: u64, id: u16, data: &[u8]) -> Observed<CanFrame> {
        Observed {
            value: CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                data.len() as u8,
                data,
            )
            .unwrap(),
            ..frame(sequence, sequence, 0x100, &[])
        }
    }

    /// Two J1939 broadcasts, a diagnostic exchange with an answer of several
    /// frames, one without, and unrelated frames in between.
    pub(crate) fn events() -> Vec<Observed<CanFrame>> {
        let mut events: Vec<_> = broadcast(0, 0).into();
        events.push(frame(3, 110, 0x18F0_0421, &[1]));
        events.push(uds(4, 0x7e0, &[3, 0x22, 0xf1, 0x90]));
        events.push(uds(
            5,
            0x7e8,
            &[0x10, 10, 0x62, 0xf1, 0x90, b'A', b'B', b'C'],
        ));
        events.push(frame(6, 111, 0x18F0_0421, &[2]));
        events.push(uds(7, 0x7e0, &[0x30, 0, 0]));
        events.push(uds(8, 0x7e8, &[0x21, b'D', b'E', b'F', b'G', 0, 0, 0]));
        events.push(uds(9, 0x7e0, &[3, 0x22, 0xf1, 0x95]));
        events.push(uds(10, 0x7e8, &[4, 0x62, 0xf1, 0x95, 0x41]));
        events.extend(broadcast(11, 200));
        events
    }

    fn transfers(events: &[Observed<CanFrame>]) -> TransferLog {
        let mut transfers = TransferCollector::default();
        transfers.observe(events);
        let log = transfers.log().clone();
        let mut uds = crate::uds_capture::Collector::new(
            canexus_core::session::Generation::unique().unwrap(),
            events[0].id.source,
            [ChannelId::new(0)].into_iter(),
            log.uds.clone(),
        )
        .unwrap();
        uds.observe(events, Duration::ZERO);
        log
    }

    pub(crate) fn source() -> HistorySource {
        let events = events();
        let mut history = TraceHistory::new(SOURCE, limits());
        for chunk in events.chunks(4) {
            history.append(batch_of(chunk)).unwrap();
        }
        HistorySource {
            transfers: transfers(&events),
            ..archive_source(history)
        }
    }

    fn rows(edit: impl FnOnce(&mut ModeControls), cap: usize) -> (Vec<(u64, bool)>, QueryResult) {
        let view = controls(|controls| {
            controls.related = true;
            edit(controls);
        });
        let mut request = request(spec(TraceMode::Chronological, &view, cap), source());
        request.dbc = vec![config_dbc(1)];
        request.spec.filters = view.parse_filters_with(&request.dbc).unwrap();
        let result = run(request).unwrap();
        let rows = result
            .entries
            .iter()
            .map(|entry| (entry.seq, entry.accompanies))
            .collect();
        (rows, result)
    }

    #[test]
    fn a_match_brings_the_other_frames_of_its_message_or_exchange() {
        // Only the last frame has the name of the J1939 message.
        let (named, result) = rows(|c| c.name = "engineconfig".into(), 100);
        assert_eq!(
            named,
            [
                (0, true),
                (1, true),
                (2, false),
                (11, true),
                (12, true),
                (13, false)
            ]
        );
        assert_eq!((result.total_matches, result.related), (6, 4));
        assert_eq!(result.scanned_events, 14);
        // The flow control belongs to the exchange as well.
        let (answer, _) = rows(|c| c.data = "21 44".into(), 100);
        assert_eq!(answer, [(4, true), (5, true), (7, true), (8, false)]);
        // A frame of its own brings nothing.
        let (alone, result) = rows(|c| c.id = "18F00421".into(), 100);
        assert_eq!(alone, [(3, false), (6, false)]);
        assert_eq!(result.related, 0);
        let (none, _) = rows(|c| c.id = "123".into(), 100);
        assert!(none.is_empty());
    }

    #[test]
    fn the_option_is_off_by_default_and_unknown_to_fixed_mode() {
        let (direct, result) = rows(
            |c| {
                c.related = false;
                c.name = "engineconfig".into();
            },
            100,
        );
        assert_eq!(direct, [(2, false), (13, false)]);
        assert_eq!(result.related, 0);
        let view = controls(|c| {
            c.related = true;
            c.id = "7E8".into();
        });
        let fixed = run(request(spec(TraceMode::Fixed, &view, 10), source())).unwrap();
        assert_eq!((fixed.entries.len(), fixed.related), (1, 0));
    }

    #[test]
    fn a_stop_rule_and_cleared_frames_stay_out() {
        let stop = |c: &mut ModeControls| {
            let mut groups = FilterGroups::starter();
            groups.groups[0].enabled = true;
            let request = events()[4];
            groups
                .add_targets(1, FilterKind::Stop, &[Target::frame(&request)])
                .unwrap();
            c.groups = groups;
            c.data = "21 44".into();
        };
        let (rows, _) = rows(stop, 100);
        assert_eq!(rows, [(5, true), (8, false)]);

        let view = controls(|c| {
            c.related = true;
            c.data = "21 44".into();
        });
        let mut request = request(spec(TraceMode::Chronological, &view, 100), source());
        request.spec.first_visible = 5;
        let result = run(request).unwrap();
        let seen: Vec<_> = result.entries.iter().map(|entry| entry.seq).collect();
        assert_eq!(seen, [5, 7, 8]);
    }

    #[test]
    fn the_result_limit_and_the_progress_cover_both_passes() {
        let (kept, result) = rows(|c| c.name = "engineconfig".into(), 4);
        assert_eq!(kept.len(), 4);
        assert_eq!(result.total_matches, 6);
        let view = controls(|c| {
            c.related = true;
            c.data = "21 44".into();
        });
        let mut request = request(spec(TraceMode::Chronological, &view, 10), source());
        let progress = Arc::clone(&request.progress);
        request.spec.keep_last = true;
        let result = run(request).unwrap();
        assert_eq!(result.entries.len(), 4);
        assert!((progress.fraction() - 1.0).abs() < f32::EPSILON);
    }

    #[test]
    fn one_match_among_many_answers_brings_the_request_to_all_ecus() {
        // Two ECUs answer the same request.
        let events = [
            uds(0, 0x7df, &[2, 0x3e, 0]),
            uds(1, 0x7e8, &[2, 0x7e, 0]),
            uds(2, 0x7e9, &[2, 0x7e, 0]),
        ];
        let found = |matching: &Observed<CanFrame>| {
            let mut collector = Collector::new(&transfers(&events), &[]);
            for event in &events {
                collector.note(event, || event.id == matching.id);
            }
            let related = collector.finish();
            events.map(|event| related.contains(&event))
        };
        assert_eq!(found(&events[1]), [true, true, false]);
        assert_eq!(found(&events[2]), [true, false, true]);
        assert_eq!(found(&events[0]), [true; 3]);
    }

    /// The frames that `matching` brings, itself included.
    fn brought(
        events: &[Observed<CanFrame>],
        xcp: &[crate::xcp_names::Route],
        matching: usize,
    ) -> Vec<usize> {
        let mut transfers = TransferCollector::default();
        transfers.observe(events);
        let mut collector = Collector::new(transfers.log(), xcp);
        for event in events {
            collector.note(event, || event.id == events[matching].id);
        }
        let related = collector.finish();
        let related = |index: &usize| related.contains(&events[*index]);
        (0..events.len()).filter(related).collect()
    }

    #[test]
    fn an_xcp_command_belongs_to_its_answers() {
        use crate::xcp_names::tests::{frame, routes};
        let events = [
            frame(0x7f0, &[0xff, 0], 0),
            frame(0x7f1, &[0xff, 0x15, 0xc0, 8, 8, 0, 1, 1], 1),
            // A block upload has several answers, with measured data between.
            frame(0x7f0, &[0xf5, 14], 2),
            frame(0x7f1, &[0xff, 1, 2, 3, 4, 5, 6, 7], 3),
            frame(0x7f1, &[0, 0, 0, 0], 4),
            frame(0x7f1, &[0xff, 8, 9, 10, 11, 12, 13, 14], 5),
            frame(0x7f0, &[0xf0, 1, 2], 6),
            frame(0x7f1, &[0xfe, 0x24], 7),
        ];
        let routes = routes();
        assert_eq!(brought(&events, &routes, 0), [0, 1]);
        for matching in [2, 3, 5] {
            assert_eq!(brought(&events, &routes, matching), [2, 3, 5]);
        }
        assert_eq!(brought(&events, &routes, 7), [6, 7], "the refused command");
        assert!(brought(&events, &routes, 4).is_empty());
        // Without the ECU in the project the frames can be anything.
        assert!(brought(&events, &[], 2).is_empty());
    }

    #[test]
    fn an_sdo_access_brings_all_its_frames() {
        let sdo = |sequence, id, data: &[u8]| uds(sequence, id, data);
        let events = [
            sdo(0, 0x605, &[0x40, 8, 0x10, 0, 0, 0, 0, 0]),
            sdo(1, 0x585, &[0x41, 8, 0x10, 0, 9, 0, 0, 0]),
            sdo(2, 0x606, &[0x40, 0, 0x10, 0, 0, 0, 0, 0]),
            sdo(3, 0x605, &[0x60, 0, 0, 0, 0, 0, 0, 0]),
            sdo(4, 0x585, &[0, b'D', b'r', b'i', b'v', b'e', 0, 0]),
            sdo(5, 0x585, &[0x80, 0, 0x20, 0, 0, 0, 2, 6]),
            sdo(6, 0x605, &[0x40, 0, 0x20, 0, 0, 0, 0, 0]),
            sdo(7, 0x585, &[0x80, 0, 0x20, 0, 0, 0, 2, 6]),
        ];
        assert_eq!(brought(&events, &[], 4), [0, 1, 3, 4, 5]);
        assert_eq!(brought(&events, &[], 2), [2]);
        assert_eq!(brought(&events, &[], 7), [6, 7]);
        // Without evidence of CANopen nothing belongs together.
        assert!(brought(&events[2..5], &[], 0).is_empty());
    }
}
