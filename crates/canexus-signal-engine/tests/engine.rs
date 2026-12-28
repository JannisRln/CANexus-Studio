//! Engine integration tests: navigation, differential search against the
//! exhaustive oracle, tree pages, caches, persistence, cancellation and
//! generation fences. No application crate is involved.

mod common;

use canexus_signal_engine::fixture::{
    count_signals, dataset, encoding, Fixture, Item, Member, Shape, Ty,
};
use canexus_signal_engine::oracle::{exhaustive, Reference};
use canexus_signal_engine::{
    persist, Access, AddressMap, Annotation, AnnotationsBuilder, CancellationToken,
    CandidateSource, EngineError, SearchEngine, SearchFields, SearchMode, SearchOptions,
    SearchQuery, SignalIndex, TreeRequest, TypeCategory,
};
use common::{build, rich_fixture};
use std::collections::BTreeSet;
use std::sync::Arc;

fn expected_signals(f: &canexus_signal_engine::fixture::Fixture) -> u64 {
    fn walk(f: &canexus_signal_engine::fixture::Fixture, list: &[Item]) -> u64 {
        list.iter()
            .map(|item| match item {
                Item::Variable { ty, .. } | Item::Extern { ty, .. } => count_signals(f, *ty),
                Item::Namespace { items, .. }
                | Item::Function { items, .. }
                | Item::Block { items } => walk(f, items),
            })
            .sum()
    }
    f.units.iter().map(|u| walk(f, &u.items)).sum()
}

#[test]
fn ordinals_paths_children_and_lookup_round_trip() {
    let fixture = rich_fixture();
    let index = build(&fixture);
    assert_eq!(index.signal_count(), expected_signals(&fixture));
    // The unnamed union member is skipped, so discovery is incomplete
    // (unchanged rule of the former hierarchy walk).
    assert!(!index.is_complete());
    assert!(build(&dataset(Shape::Arrays, 1000, 1)).is_complete());
    let mut paths = Vec::new();
    for ordinal in 0..index.signal_count() {
        let id = index.signal(ordinal).unwrap();
        let meta = index.metadata(id).unwrap();
        // Children are contiguous in preorder: first child follows directly.
        let children: Vec<_> = index.children(id).unwrap().collect();
        assert_eq!(children.len() as u64, meta.child_count);
        if let Some(first) = children.first() {
            assert_eq!(first.ordinal, ordinal + 1);
        }
        for child in &children {
            assert_eq!(index.parent(*child).unwrap(), Some(id));
        }
        let ancestors = index.ancestors(id).unwrap();
        assert_eq!(ancestors.len(), meta.depth);
        assert!(index.find_path(&meta.path).contains(&id), "{}", meta.path);
        paths.push(meta.path);
    }
    assert!(paths.contains(&"car.wheels[3].limit".to_string()));
    assert!(paths.contains(&"car.grid[1][2]".to_string()));
    assert!(paths.contains(&"car.nested[1][2]".to_string()));
    assert!(paths.contains(&"ctrl::engineRpm".to_string()));
    assert!(paths.contains(&"fleet[299].pressure".to_string()));
    assert_eq!(
        index.find_path("engineRpm").len(),
        2,
        "duplicate across units"
    );
    assert!(index.find_path("car.wheels[4]").is_empty());
    assert!(index.find_path("car.wheels[03]").is_empty());
    assert!(index.find_path("car.whee").is_empty());
    let speed = index.find_path("car.wheels[2].speed")[0];
    let meta = index.metadata(speed).unwrap();
    assert_eq!(meta.leaf(), "speed");
    assert_eq!(meta.address, Some(0x1000 + 2 * 10));
    assert!(meta.scalar && !meta.read_only);
    let limit = index
        .metadata(index.find_path("car.wheels[1].limit")[0])
        .unwrap();
    assert!(limit.read_only, "const member");
    let element = index
        .metadata(index.find_path("car.grid[1][2]")[0])
        .unwrap();
    assert_eq!(element.leaf(), "grid[1][2]");
    assert_eq!(element.address, Some(0x1000 + 40 + (3 + 2) * 2));
    let selector = element.selector.unwrap();
    assert_eq!(selector.unit.as_deref(), Some("a.c"));
    assert_eq!(
        format!("{:?}", selector.steps.last().unwrap()),
        "Element { ordinals: [1, 2] }"
    );
    let pointer = index.metadata(index.find_path("active")[0]).unwrap();
    assert!(!pointer.expandable, "pointers are never followed");
    let missing = index.metadata(index.find_path("noLocation")[0]).unwrap();
    assert_eq!(missing.address, None);
    assert!(!missing.scalar);
    // The virtual elements are not materialized: 300 elements, 1 template.
    let stats = index.statistics();
    assert!(stats.templates < 60, "{stats:?}");
    assert!(stats.materialized_path_bytes_estimate > stats.string_bytes as u128);
}

#[test]
fn addresses_lead_to_the_innermost_signal() {
    let mut fixture = rich_fixture();
    let word = fixture.base("uint32_t", 4, encoding::UNSIGNED);
    let late = fixture.unit("late.c");
    // Removed by the linker, two names for one place, and one variable that
    // two units describe.
    fixture.variable(late, "removed", word, Some(0));
    fixture.variable(late, "left", word, Some(0x5000));
    fixture.variable(late, "right", word, Some(0x5000));
    fixture.variable(late, "shared", word, Some(0x5100));
    let other = fixture.unit("other.c");
    fixture.variable(other, "shared", word, Some(0x5100));
    let index = Arc::new(build(&fixture));
    let map = AddressMap::new(index.clone());
    let found = |address: u64, length: u64| {
        map.find(address, length).map(|found| {
            let path = index.path(found.id).unwrap();
            (path, found.offset, found.beyond)
        })
    };
    let at = |path: &str, offset, beyond| Some((path.to_owned(), offset, beyond));
    // Every value with a place of its own is found by its first byte.
    for path in [
        "engineRpm",
        "ctrl::engineRpm",
        "car.wheels[2].speed",
        "car.grid[1][2]",
        "car.nested[1][2]",
        "car.rpm",
        "fleet[299].pressure",
    ] {
        let meta = index.metadata(index.find_path(path)[0]).unwrap();
        let (address, size) = (meta.address.unwrap(), meta.byte_size.unwrap());
        assert_eq!(found(address, size), at(path, 0, false));
        assert_eq!(found(address + size - 1, 1), at(path, size - 1, false));
    }
    assert_eq!(found(0x1014, 10), at("car.wheels[2]", 0, false));
    assert_eq!(found(0x1014, 11), at("car.wheels", 20, false));
    // Parts of a union share their bytes.
    let raw = index.metadata(index.find_path("car.raw")[0]).unwrap();
    assert_eq!(found(raw.address.unwrap(), 2), at("car.raw", 0, false));
    // More than the variable, between variables, and unclear places.
    assert_eq!(found(0x2000, 8), at("engineRpm", 0, true));
    assert_eq!(found(0x2002, 1), None);
    assert_eq!(found(u64::MAX, 4), None);
    assert_eq!(found(0, 4), None);
    assert_eq!(found(0x5000, 4), None);
    assert_eq!(found(0x5100, 4), at("shared", 0, false));
}

fn queries() -> Vec<(&'static str, SearchMode)> {
    let mut all = Vec::new();
    for text in [
        "",
        "rpm",
        "eng rpm",
        "speed",
        "wheels",
        "w 3 sp",
        "kelvin",
        "ü",
        "1]",
        "car.wheels[2]",
    ] {
        for mode in [
            SearchMode::Fuzzy,
            SearchMode::Literal,
            SearchMode::Word,
            SearchMode::Exact,
            SearchMode::Prefix,
        ] {
            all.push((text, mode));
        }
    }
    for regex in [
        r"wheels\[\d+\]\.speed$",
        r"^ctrl::",
        r"(rpm|speed)",
        r"grid\[1\]\[[0-2]\]",
        r"[Ss]peed",
        r"fleet\[2[0-9]{2}\]\.limit",
        r"^$",
    ] {
        all.push((regex, SearchMode::Regex));
    }
    all
}

fn assert_page_matches_oracle(
    index: &SignalIndex,
    engine: &SearchEngine,
    request: &SearchQuery<'_>,
    options: &SearchOptions,
) {
    let reference = exhaustive(index, request).unwrap();
    check_page(engine, request, options, &reference);
}

fn check_page(
    engine: &SearchEngine,
    request: &SearchQuery<'_>,
    options: &SearchOptions,
    reference: &[canexus_signal_engine::oracle::OracleHit],
) {
    let page = engine.search(request, options).unwrap();
    assert_eq!(page.total, reference.len() as u64, "{request:?}");
    let expected: Vec<u64> = reference
        .iter()
        .skip(options.offset)
        .take(options.limit)
        .map(|h| h.ordinal)
        .collect();
    let actual: Vec<u64> = page.results.iter().map(|r| r.id.ordinal).collect();
    assert_eq!(actual, expected, "{request:?} {options:?}");
    for (result, hit) in page
        .results
        .iter()
        .zip(reference.iter().skip(options.offset))
    {
        assert_eq!(result.path, hit.path);
        assert_eq!(result.rank, hit.rank);
    }
}

#[test]
fn ranked_pages_equal_exhaustive_reference() {
    let index = Arc::new(build(&rich_fixture()));
    let reference = Reference::new(&index).unwrap();
    let engine = SearchEngine::new(Arc::clone(&index));
    let accesses = [
        Access::All,
        Access::Static,
        Access::Scalar,
        Access::Mutable,
        Access::Aggregate,
        Access::Pointer,
    ];
    let configs = [(1, 0, 25), (4, 0, 7), (3, 5, 40)];
    let mut case = 0usize;
    for (text, mode) in queries() {
        for case_sensitive in [false, true] {
            for (types, addresses) in [(false, false), (true, true)] {
                let fields = SearchFields {
                    mode,
                    case_sensitive,
                    types,
                    addresses,
                    ..SearchFields::default()
                };
                // Rotate filters and execution configurations across cases.
                for step in 0..2 {
                    case += 1;
                    let mut request = SearchQuery::new(text, &fields);
                    request.access = accesses[(case + step) % accesses.len()];
                    let (threads, offset, limit) = configs[case % 3];
                    let options = SearchOptions {
                        threads,
                        offset,
                        limit,
                        parallel_threshold: 0,
                        incremental: false,
                        ..SearchOptions::default()
                    };
                    let expected = reference.search(&index, &request).unwrap();
                    check_page(&engine, &request, &options, &expected);
                }
            }
        }
    }
}

#[test]
fn generated_datasets_match_reference_in_parallel() {
    for shape in [Shape::Flat, Shape::Arrays] {
        let index = Arc::new(build(&dataset(shape, 20_000, 7)));
        assert!(index.signal_count() >= 20_000);
        let engine = SearchEngine::new(Arc::clone(&index));
        for (text, mode) in [
            ("eng rpm", SearchMode::Fuzzy),
            ("tmpr", SearchMode::Fuzzy),
            ("channels", SearchMode::Literal),
            (r"channels\[\d+\]\.rpm$", SearchMode::Regex),
            ("map", SearchMode::Word),
            ("speed", SearchMode::Exact),
            ("motor_", SearchMode::Prefix),
            ("", SearchMode::Fuzzy),
        ] {
            let fields = SearchFields {
                mode,
                ..SearchFields::default()
            };
            let request = SearchQuery::new(text, &fields);
            for threads in [1, 4] {
                let options = SearchOptions {
                    threads,
                    limit: 50,
                    parallel_threshold: 0,
                    incremental: false,
                    ..SearchOptions::default()
                };
                assert_page_matches_oracle(&index, &engine, &request, &options);
            }
        }
    }
}

#[test]
fn incremental_typing_and_page_cache_are_exact() {
    let index = Arc::new(build(&dataset(Shape::Arrays, 30_000, 3)));
    let engine = SearchEngine::new(Arc::clone(&index));
    let fields = SearchFields::default();
    let cold = SearchOptions {
        incremental: false,
        limit: 30,
        ..SearchOptions::default()
    };
    let warm = SearchOptions {
        limit: 30,
        ..SearchOptions::default()
    };
    let mut sources = Vec::new();
    for text in [
        "e", "en", "eng", "eng ", "eng r", "eng rp", "eng rpm", "eng rp", "eng rpm", "eng rpm",
    ] {
        let request = SearchQuery::new(text, &fields);
        let expected = engine.search(&request, &cold).unwrap();
        let actual = engine.search(&request, &warm).unwrap();
        assert_eq!(actual.total, expected.total, "{text}");
        assert_eq!(actual.results, expected.results, "{text}");
        sources.push(actual.stats.source);
    }
    assert!(sources.contains(&CandidateSource::Incremental));
    assert!(sources.contains(&CandidateSource::Cached));
    let stats = engine.cache_statistics();
    assert!(stats.page_hits >= 1 && stats.candidate_hits >= 1);
    assert!(stats.retained_bytes <= stats.budget_bytes);
    // Regex and word edits are never narrowed from a previous result.
    for (mode, texts) in [
        (SearchMode::Regex, ["rpm", "rpm|speed"]),
        (SearchMode::Word, ["rp", "rpm"]),
    ] {
        let fields = SearchFields {
            mode,
            ..SearchFields::default()
        };
        for text in texts {
            let request = SearchQuery::new(text, &fields);
            let page = engine.search(&request, &warm).unwrap();
            assert_ne!(page.stats.source, CandidateSource::Incremental);
            assert_eq!(page.total, engine.search(&request, &cold).unwrap().total);
        }
    }
}

#[test]
fn cancellation_and_generation_fences() {
    let index = Arc::new(build(&dataset(Shape::Arrays, 50_000, 5)));
    let engine = SearchEngine::new(Arc::clone(&index));
    let fields = SearchFields::default();
    let request = SearchQuery::new("zz", &fields);
    let cancel = CancellationToken::new();
    cancel.cancel();
    for threads in [1, 4] {
        let options = SearchOptions {
            cancel: Some(cancel.clone()),
            threads,
            parallel_threshold: 0,
            prefilter: false,
            incremental: false,
            ..SearchOptions::default()
        };
        assert_eq!(
            engine.search(&request, &options).unwrap_err(),
            EngineError::Cancelled
        );
    }
    let other = build(&rich_fixture());
    let foreign = other.signal(0).unwrap();
    assert_eq!(
        index.metadata(foreign).unwrap_err(),
        EngineError::StaleGeneration
    );
    let annotations = AnnotationsBuilder::new().build(&other);
    let mut request = SearchQuery::new("x", &fields);
    request.annotations = Some(&annotations);
    assert_eq!(
        engine
            .search(&request, &SearchOptions::default())
            .unwrap_err(),
        EngineError::StaleGeneration
    );
    // A rebuilt index of identical bytes has a new generation.
    let again = build(&rich_fixture());
    assert_ne!(again.generation(), other.generation());
    // Build cancellation.
    let token = CancellationToken::new();
    token.cancel();
    let artifact =
        canexus_signal_engine::ElfArtifact::from_bytes(dataset(Shape::Flat, 5_000, 1).elf());
    let options = canexus_signal_engine::BuildOptions {
        cancel: Some(token),
        ..Default::default()
    };
    assert_eq!(
        artifact.build_index(&options).unwrap_err(),
        EngineError::Cancelled
    );
}

#[test]
fn build_limits_fail_without_partial_index() {
    let artifact = canexus_signal_engine::ElfArtifact::from_bytes(rich_fixture().elf());
    for limits in [
        canexus_signal_engine::IndexLimits {
            max_templates: 5,
            ..Default::default()
        },
        canexus_signal_engine::IndexLimits {
            max_signals: 10,
            ..Default::default()
        },
        canexus_signal_engine::IndexLimits {
            max_memory_bytes: 1000,
            ..Default::default()
        },
    ] {
        let options = canexus_signal_engine::BuildOptions {
            limits,
            ..Default::default()
        };
        assert!(matches!(
            artifact.build_index(&options),
            Err(EngineError::LimitExceeded(_))
        ));
    }
}

#[test]
fn annotations_aliases_and_descriptive_entries() {
    let index = Arc::new(build(&rich_fixture()));
    let mut builder = AnnotationsBuilder::new();
    builder.annotate(
        "ECU1",
        "car.rpm",
        Annotation {
            unit: "1/min".into(),
            description: "Crank speed".into(),
            aliases: vec!["motorDrehzahl".into()],
        },
    );
    builder.annotate(
        "ECU1",
        "OnlyInA2L",
        Annotation {
            description: "Calibration only".into(),
            ..Annotation::default()
        },
    );
    builder.descriptive("ECU1", "OnlyInA2L");
    builder.descriptive("ECU1", "car.rpm"); // a real path: skipped
    builder.descriptive("ECU2", "Other");
    let annotations = builder.build(&index);
    assert_eq!(annotations.descriptive_entries().len(), 2);
    let engine = SearchEngine::new(Arc::clone(&index));
    let ecu1 = annotations.context("ECU1");
    for (text, descriptions) in [
        ("drehzahl", false),
        ("crank", true),
        ("calibration", true),
        ("OnlyIn", false),
        ("Other", false),
    ] {
        let fields = SearchFields {
            descriptions,
            ..SearchFields::default()
        };
        let mut request = SearchQuery::new(text, &fields);
        request.annotations = Some(&annotations);
        request.context = ecu1;
        assert_page_matches_oracle(
            &index,
            &engine,
            &request,
            &SearchOptions {
                incremental: false,
                ..SearchOptions::default()
            },
        );
    }
    let fields = SearchFields::default();
    let mut request = SearchQuery::new("drehzahl", &fields);
    request.annotations = Some(&annotations);
    request.context = ecu1;
    let page = engine.search(&request, &SearchOptions::default()).unwrap();
    assert_eq!(page.results.len(), 1);
    assert_eq!(page.results[0].evidence, "Alias: motorDrehzahl");
    request.text = "OnlyIn";
    let page = engine.search(&request, &SearchOptions::default()).unwrap();
    assert!(page.results[0].descriptive);
    request.context = annotations.context("ECU2");
    assert_eq!(
        engine
            .search(&request, &SearchOptions::default())
            .unwrap()
            .total,
        0
    );
}

/// Reference tree projection over all rows (the former Explorer algorithm).
fn reference_tree(
    index: &SignalIndex,
    request: &SearchQuery<'_>,
    expanded: &BTreeSet<u64>,
    collapsed: &BTreeSet<u64>,
) -> Vec<u64> {
    let matches: BTreeSet<u64> = exhaustive(index, request)
        .unwrap()
        .into_iter()
        .map(|h| h.ordinal)
        .collect();
    let filtered = request.filtered();
    let mut rows = Vec::new();
    let mut last: Option<u64> = None;
    let mut stack: Vec<u64> = Vec::new();
    for ordinal in 0..index.signal_count() {
        let meta = index.metadata(index.signal(ordinal).unwrap()).unwrap();
        stack.truncate(meta.depth);
        if matches.contains(&ordinal) {
            let mut hidden = false;
            for &parent in &stack {
                if filtered && last.is_none_or(|l| l < parent) {
                    rows.push(parent);
                    last = Some(parent);
                }
                let closed = if filtered {
                    collapsed.contains(&parent)
                } else {
                    !expanded.contains(&parent)
                };
                if closed {
                    hidden = true;
                    break;
                }
            }
            if !hidden {
                rows.push(ordinal);
                last = Some(ordinal);
            }
        }
        stack.push(ordinal);
    }
    rows
}

#[test]
fn tree_pages_equal_reference_projection() {
    let index = Arc::new(build(&rich_fixture()));
    let engine = SearchEngine::new(Arc::clone(&index));
    let car = index.find_path("car")[0].ordinal;
    let wheels = index.find_path("car.wheels")[0].ordinal;
    let wheel2 = index.find_path("car.wheels[2]")[0].ordinal;
    let fleet = index.find_path("fleet")[0].ordinal;
    let states: Vec<(BTreeSet<u64>, BTreeSet<u64>)> = vec![
        (BTreeSet::new(), BTreeSet::new()),
        ([car, wheels].into(), BTreeSet::new()),
        ([car, wheels, wheel2, fleet].into(), [wheel2].into()),
        (BTreeSet::new(), [car].into()),
        (BTreeSet::new(), [wheels, fleet].into()),
    ];
    for (text, mode) in [
        ("", SearchMode::Fuzzy),
        ("speed", SearchMode::Fuzzy),
        (r"\[2\]", SearchMode::Regex),
        ("rpm", SearchMode::Literal),
    ] {
        let fields = SearchFields {
            mode,
            ..SearchFields::default()
        };
        for access in [Access::All, Access::Scalar] {
            let mut request = SearchQuery::new(text, &fields);
            request.access = access;
            for (expanded, collapsed) in &states {
                let reference = reference_tree(&index, &request, expanded, collapsed);
                for page_size in [7usize, 1000] {
                    for offset in [0usize, 7] {
                        let tree = TreeRequest {
                            expanded,
                            collapsed,
                            offset,
                            page_size,
                            reveal: None,
                        };
                        let page = engine
                            .tree_page(&request, &tree, &SearchOptions::default())
                            .unwrap();
                        assert_eq!(
                            page.total,
                            reference.len() as u64,
                            "{text} {expanded:?} {collapsed:?}"
                        );
                        let expected: Vec<u64> = reference
                            .iter()
                            .copied()
                            .skip(offset)
                            .take(page_size)
                            .collect();
                        let actual: Vec<u64> = page.rows.iter().map(|r| r.id.ordinal).collect();
                        assert_eq!(
                            actual, expected,
                            "{text} {access:?} {expanded:?} {collapsed:?}"
                        );
                    }
                }
            }
        }
    }
    // Reveal moves the page so that the row is in its middle.
    let fields = SearchFields::default();
    let request = SearchQuery::new("", &fields);
    let expanded: BTreeSet<u64> = [fleet].into();
    let target = index.find_path("fleet[250]")[0].ordinal;
    let tree = TreeRequest {
        expanded: &expanded,
        collapsed: &BTreeSet::new(),
        offset: 0,
        page_size: 50,
        reveal: Some(target),
    };
    let page = engine
        .tree_page(&request, &tree, &SearchOptions::default())
        .unwrap();
    assert_eq!(page.rows.len(), 50);
    assert_eq!(page.rows[25].id.ordinal, target);
    // The offset is the one that shows the same rows without a reveal.
    let same = TreeRequest {
        offset: page.offset,
        reveal: None,
        ..tree
    };
    let same = engine
        .tree_page(&request, &same, &SearchOptions::default())
        .unwrap();
    assert_eq!((same.rows, same.total), (page.rows, page.total));
    // A row near the start does not leave a gap, a hidden one is ignored.
    let first = TreeRequest {
        offset: 7,
        reveal: index.roots().next().map(|id| id.ordinal),
        ..tree
    };
    let page = engine
        .tree_page(&request, &first, &SearchOptions::default())
        .unwrap();
    assert_eq!((page.offset, page.rows.len()), (0, 50));
    let hidden = TreeRequest {
        expanded: &BTreeSet::new(),
        offset: 1,
        ..tree
    };
    let page = engine
        .tree_page(&request, &hidden, &SearchOptions::default())
        .unwrap();
    assert_eq!(page.offset, 1);
    assert_eq!(page.rows.len() as u64, page.total - 1);
}

#[test]
fn a_ranked_page_is_found_around_one_of_its_results() {
    let index = Arc::new(build(&rich_fixture()));
    let engine = SearchEngine::new(Arc::clone(&index));
    let fields = SearchFields::default();
    let request = SearchQuery::new("speed", &fields);
    let all = engine
        .search(
            &request,
            &SearchOptions {
                limit: 1000,
                ..SearchOptions::default()
            },
        )
        .unwrap();
    assert!(all.results.len() > 100);
    for at in [0usize, 3, 60, all.results.len() - 1] {
        // Twice, so that the second page comes from the cache.
        for _ in 0..2 {
            let options = SearchOptions {
                limit: 20,
                around: Some(all.results[at].id.ordinal),
                ..SearchOptions::default()
            };
            let page = engine.search(&request, &options).unwrap();
            assert_eq!(page.offset, at.saturating_sub(10));
            assert_eq!(page.total, all.total);
            let end = (page.offset + 20).min(all.results.len());
            assert_eq!(page.results, all.results[page.offset..end]);
        }
    }
    // A signal that is no result leaves the page where it was asked for.
    let options = SearchOptions {
        offset: 5,
        limit: 20,
        around: Some(index.find_path("fleet")[0].ordinal),
        ..SearchOptions::default()
    };
    let page = engine.search(&request, &options).unwrap();
    assert_eq!(page.offset, 5);
    assert_eq!(page.results, all.results[5..25]);
}

#[test]
fn function_locals_are_excluded_on_request() {
    let mut fixture = rich_fixture();
    let ty = fixture.base("counter_t", 4, 7);
    let record = fixture.record("State", &[("engineRpm", ty)]);
    let variable = |name: &str, ty, address| Item::Variable {
        name: name.into(),
        ty,
        address,
    };
    fixture.units[0].items.push(Item::Function {
        name: "task".into(),
        items: vec![
            variable("state", record, Some(0x9000)),
            variable("engineRpm", ty, None),
            variable("scratch", record, None),
            Item::Block {
                items: vec![
                    variable("blockRpm", ty, None),
                    variable("blockTotal", ty, Some(0x9010)),
                ],
            },
        ],
    });
    let artifact = canexus_signal_engine::ElfArtifact::from_bytes(fixture.elf());
    let built = artifact.build_index(&Default::default()).unwrap();
    let loaded = persist::decode(&persist::encode(&built), artifact.source()).unwrap();
    for index in [Arc::new(built), Arc::new(loaded)] {
        let reference = Reference::new(&index).unwrap();
        let engine = SearchEngine::new(Arc::clone(&index));
        let local = |path: &str| {
            let id = index.find_path(path)[0];
            index.metadata(id).unwrap().local
        };
        assert!(local("task::engineRpm") && local("blockRpm"));
        assert!(local("task::scratch") && local("task::scratch.engineRpm"));
        // Static function variables have a fixed address like global ones.
        assert!(!local("task::state") && !local("task::state.engineRpm"));
        assert!(!local("blockTotal"));
        // A namespace is a scope too, but its variables are global.
        assert!(!local("ctrl::engineRpm") && !local("car.rpm"));
        let fields = SearchFields::default();
        for text in ["", "rpm", "task::state", "blockRpm"] {
            // Both orders, so that neither reuses the other's cached page.
            for locals in [true, false, true] {
                let mut request = SearchQuery::new(text, &fields);
                request.locals = locals;
                let expected = reference.search(&index, &request).unwrap();
                check_page(&engine, &request, &SearchOptions::default(), &expected);
            }
        }
        // The unfiltered tree omits the local roots only.
        let mut request = SearchQuery::new("", &fields);
        let none = BTreeSet::new();
        let tree = TreeRequest {
            expanded: &none,
            collapsed: &none,
            offset: 0,
            page_size: 100,
            reveal: None,
        };
        let options = SearchOptions::default();
        let all = engine.tree_page(&request, &tree, &options).unwrap();
        request.locals = false;
        let global = engine.tree_page(&request, &tree, &options).unwrap();
        assert_eq!(all.total, global.total + 3);
        assert!(global
            .rows
            .iter()
            .all(|row| !index.metadata(row.id).unwrap().local));
    }
}

#[test]
fn persistent_index_round_trip_and_corruption() {
    let fixture = dataset(Shape::Arrays, 10_000, 11);
    let artifact = canexus_signal_engine::ElfArtifact::from_bytes(fixture.elf());
    let index = artifact.build_index(&Default::default()).unwrap();
    let image = persist::encode(&index);
    let loaded = persist::decode(&image, artifact.source()).unwrap();
    assert!(loaded.from_cache());
    assert_ne!(loaded.generation(), index.generation());
    assert_eq!(loaded.signal_count(), index.signal_count());
    let fields = SearchFields {
        mode: SearchMode::Regex,
        ..SearchFields::default()
    };
    let request = SearchQuery::new(r"input\.(rpm|speed)", &fields);
    let a = SearchEngine::new(Arc::new(index))
        .search(&request, &SearchOptions::default())
        .unwrap();
    let b = SearchEngine::new(Arc::new(loaded))
        .search(&request, &SearchOptions::default())
        .unwrap();
    assert_eq!(a.total, b.total);
    assert_eq!(
        a.results
            .iter()
            .map(|r| (&r.path, r.id.ordinal))
            .collect::<Vec<_>>(),
        b.results
            .iter()
            .map(|r| (&r.path, r.id.ordinal))
            .collect::<Vec<_>>()
    );
    // Wrong artifact.
    let other = canexus_signal_engine::ElfArtifact::from_bytes(rich_fixture().elf());
    assert_eq!(
        persist::decode(&image, other.source()).unwrap_err(),
        EngineError::InvalidCache("artifact mismatch")
    );
    // Truncation and bit flips anywhere are rejected.
    for cut in [0, 7, image.len() / 2, image.len() - 1] {
        assert!(persist::decode(&image[..cut], artifact.source()).is_err());
    }
    for at in (0..image.len()).step_by(image.len() / 97 + 1) {
        let mut corrupt = image.clone();
        corrupt[at] ^= 0x40;
        assert!(
            persist::decode(&corrupt, artifact.source()).is_err(),
            "flip at {at}"
        );
    }
    // Atomic store and load_or_build fallback.
    let dir = std::env::temp_dir().join(format!("canexus-engine-cache-{}", std::process::id()));
    let path = dir.join("index.cxidx");
    let _ = std::fs::remove_dir_all(&dir);
    let build = || artifact.build_index(&Default::default());
    let (_, outcome) = persist::load_or_build(&path, artifact.source(), build).unwrap();
    assert_eq!(outcome, persist::CacheOutcome::Miss);
    let (_, outcome) = persist::load_or_build(&path, artifact.source(), build).unwrap();
    assert_eq!(outcome, persist::CacheOutcome::Hit);
    std::fs::write(&path, b"garbage").unwrap();
    let (_, outcome) = persist::load_or_build(&path, artifact.source(), build).unwrap();
    assert!(matches!(outcome, persist::CacheOutcome::Rebuilt(_)));
    let leftovers = std::fs::read_dir(&dir).unwrap().count();
    assert_eq!(leftovers, 1, "no temporary files remain");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn favorites_restriction_and_secondary_score() {
    let index = Arc::new(build(&rich_fixture()));
    let engine = SearchEngine::new(Arc::clone(&index));
    let only: BTreeSet<u64> = (0..index.signal_count()).step_by(3).collect();
    let fields = SearchFields::default();
    let mut request = SearchQuery::new("e", &fields);
    request.only = Some(&only);
    let score = |input: &canexus_signal_engine::ScoreInput<'_>| (input.path.len() % 5) as u32;
    request.secondary = Some(&score);
    let options = SearchOptions {
        limit: 1000,
        ..SearchOptions::default()
    };
    assert_page_matches_oracle(&index, &engine, &request, &options);
    let page = engine.search(&request, &options).unwrap();
    assert_eq!(page.stats.source, CandidateSource::Restricted);
    assert!(page.results.iter().all(|r| only.contains(&r.id.ordinal)));
}

#[test]
fn highlight_spans_lie_within_paths() {
    let index = Arc::new(build(&rich_fixture()));
    let engine = SearchEngine::new(Arc::clone(&index));
    let fields = SearchFields::default();
    let request = SearchQuery::new("w sp", &fields);
    let page = engine.search(&request, &SearchOptions::default()).unwrap();
    assert!(page.total > 0);
    for result in &page.results {
        assert!(!result.spans.is_empty());
        for span in &result.spans {
            assert!(
                result.path.is_char_boundary(span.start) && result.path.is_char_boundary(span.end)
            );
        }
        assert!(result.path[result.leaf_start..].len() <= result.path.len());
    }
}

#[test]
fn generic_array_search_and_tree_visit_templates_not_elements() {
    let index = Arc::new(build(&rich_fixture()));
    let engine = SearchEngine::new(Arc::clone(&index));
    let fields = SearchFields::default();
    let mut query = SearchQuery::new("pressure", &fields);
    query.generic_arrays = true;
    let page = engine.search(&query, &SearchOptions::default()).unwrap();
    assert!(page.results.iter().any(|r| r.path == "fleet[*].pressure"));
    assert!(page.stats.visited <= index.statistics().templates as u64);
    assert!(!page.results.iter().any(|r| r.path.contains("fleet[299]")));
    let concrete = engine
        .search(
            &SearchQuery::new("pressure", &fields),
            &SearchOptions::default(),
        )
        .unwrap();
    assert!(concrete.total > page.total);
    let id = index.find_path("fleet[299].pressure")[0];
    assert_eq!(index.generic_path(id).unwrap().0, "fleet[*].pressure");

    let expanded = BTreeSet::from([index.find_path("fleet")[0].ordinal]);
    let collapsed = BTreeSet::new();
    let mut browse = SearchQuery::new("", &fields);
    browse.generic_arrays = true;
    let tree = engine
        .tree_page(
            &browse,
            &TreeRequest {
                expanded: &expanded,
                collapsed: &collapsed,
                offset: 0,
                page_size: 100,
                reveal: None,
            },
            &SearchOptions::default(),
        )
        .unwrap();
    assert!(tree.total <= index.statistics().templates as u64);
}

#[test]
fn billion_element_array_search_and_explicit_indices_remain_bounded() {
    use canexus_signal_engine::fixture::{encoding, Fixture};

    let mut fixture = Fixture::default();
    let scalar = fixture.base("uint16_t", 2, encoding::UNSIGNED);
    let sample = fixture.record("Sample", &[("rpm", scalar)]);
    let array = fixture.array(sample, &[1_000_000_000, 2]);
    let unit = fixture.unit("fixture.c");
    fixture.variable(unit, "samples", array, Some(0x1000));
    let index = Arc::new(build(&fixture));
    let engine = SearchEngine::new(Arc::clone(&index));
    let fields = SearchFields::default();
    let mut query = SearchQuery::new("rpm", &fields);
    query.generic_arrays = true;
    let page = engine.search(&query, &SearchOptions::default()).unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.stats.visited, 3);
    assert_eq!(page.results[0].path, "samples[*][*].rpm");
    let template = page.results[0].id;
    assert_eq!(
        index.array_dimensions(template).unwrap(),
        vec![1_000_000_000, 2]
    );
    let concrete = index.instantiate(template, &[999_999_999, 1]).unwrap();
    assert_eq!(index.array_indices(concrete).unwrap(), [999_999_999, 1]);
    let metadata = index.metadata(concrete).unwrap();
    assert_eq!(metadata.path, "samples[999999999][1].rpm");
    assert_eq!(metadata.address, Some(0x1000 + 3_999_999_998));
    assert_eq!(index.find_path(&metadata.path), vec![concrete]);
    assert!(index.instantiate(template, &[1_000_000_000, 0]).is_err());
    assert!(index.instantiate(template, &[0, 2]).is_err());
    assert!(index.instantiate(template, &[0]).is_err());
    assert!(index.instantiate(template, &[0, 0, 0]).is_err());
}

#[test]
fn signals_know_the_kind_name_and_size_of_their_type() {
    let mut f = Fixture::default();
    let boolean = f.base("_Bool", 1, 2);
    let word = f.base("uint16_t", 2, encoding::UNSIGNED);
    let float = f.base("float", 4, encoding::FLOAT);
    let member = |name: &str, ty, offset| Member {
        name: Some(name.into()),
        ty,
        offset,
        bits: None,
    };
    let unnamed = f.add(Ty::Struct {
        name: None,
        size: 6,
        members: vec![member("a", word, 0), member("b", float, 2)],
    });
    let typedef = f.add(Ty::Typedef {
        name: "Engine_t".into(),
        target: unnamed,
    });
    let raw = f.add(Ty::Union {
        name: Some("Raw".into()),
        size: 4,
        members: vec![member("word", word, 0), member("real", float, 0)],
    });
    let mode = f.add(Ty::Enum {
        size: 1,
        variants: vec![("OFF".into(), 0)],
    });
    let mode_t = f.add(Ty::Typedef {
        name: "Mode_t".into(),
        target: mode,
    });
    let pointer = f.add(Ty::Pointer(word));
    let grid = f.array(word, &[2, 3]);
    let row = f.array(word, &[3]);
    let rows = f.array(row, &[2]);
    let pointers = f.array(pointer, &[4]);
    let to_grid = f.add(Ty::Pointer(grid));
    let engines = f.array(typedef, &[5]);
    let address_size = f.size_of(pointer);
    let unit = f.unit("types.c");
    use TypeCategory as C;
    let expected = [
        ("flag", boolean, C::Boolean, "_Bool", 1),
        ("count", word, C::Integer, "uint16_t", 2),
        ("real", float, C::Float, "float", 4),
        ("engine", typedef, C::Structure, "Engine_t", 6),
        ("bare", unnamed, C::Structure, "unnamed struct", 6),
        ("raw", raw, C::Union, "Raw", 4),
        ("mode", mode_t, C::Enumeration, "Mode_t", 1),
        ("pointer", pointer, C::Pointer, "uint16_t *", address_size),
        ("grid", grid, C::Array, "uint16_t[2][3]", 12),
        ("rows", rows, C::Array, "uint16_t[2][3]", 12),
        (
            "pointers",
            pointers,
            C::Array,
            "uint16_t *[4]",
            4 * address_size,
        ),
        (
            "to_grid",
            to_grid,
            C::Pointer,
            "uint16_t[2][3] *",
            address_size,
        ),
        ("engines", engines, C::Array, "Engine_t[5]", 30),
    ];
    for (i, (name, ty, ..)) in expected.iter().enumerate() {
        f.variable(unit, name, *ty, Some(0x1000 + i as u64 * 64));
    }
    let index = build(&f);
    for (name, _, category, type_name, size) in expected {
        let id = index.find_path(name)[0];
        let meta = index.metadata(id).unwrap();
        assert_eq!(meta.category, category, "{name}");
        assert_eq!(meta.type_name, type_name, "{name}");
        assert_eq!(meta.byte_size, Some(size), "{name}");
    }
}
