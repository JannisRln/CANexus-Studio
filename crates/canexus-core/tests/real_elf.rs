//! Optional qualification against a real firmware ELF supplied by the user.
//! Runs only with `CANEXUS_REAL_ELF=/path/to/firmware.elf` and `--ignored`;
//! the firmware itself is never part of the repository.

use canexus_core::xcp::identity::{elf_build_id, find_epk_candidate};
use std::time::Instant;

#[test]
#[ignore = "needs CANEXUS_REAL_ELF"]
fn real_elf_identity_and_catalog() {
    let Ok(path) = std::env::var("CANEXUS_REAL_ELF") else {
        return;
    };
    let bytes = std::fs::read(&path).unwrap();
    eprintln!("size {} bytes", bytes.len());
    eprintln!("build id: {:?}", elf_build_id(&bytes));
    let start = Instant::now();
    let epk = find_epk_candidate(&bytes);
    eprintln!("epk candidate: {epk:?} in {:?}", start.elapsed());
    let start = Instant::now();
    let catalog = canexus_core::xcp::dwarf::Catalog::parse(&bytes, Default::default());
    eprintln!(
        "dwarf catalog ok={} in {:?}",
        catalog.is_ok(),
        start.elapsed()
    );
    if let Err(error) = &catalog {
        eprintln!("dwarf error: {error:?}");
    }
}

/// Prepares a dynamic DAQ plan with EPK identity for global DSPR0 scalars of
/// the supplied ELF, exactly as Studio does after "Validate dynamic DAQ mapping".
/// `CANEXUS_REAL_ELF_SYMBOLS` lists comma-separated global variable names.
#[test]
#[ignore = "needs CANEXUS_REAL_ELF"]
fn real_elf_dynamic_daq_plan_with_epk() {
    use canexus_core::xcp::{
        calibration::{CalibrationSession, Config, MemoryMap},
        dynamic_daq::Signal,
        identity::DaqIdentity,
        metadata::{Definitions, SymbolKey, SymbolRef},
        scalar::ElementMap,
        AddressGranularity, Padding,
    };
    let (Ok(path), Ok(names)) = (
        std::env::var("CANEXUS_REAL_ELF"),
        std::env::var("CANEXUS_REAL_ELF_SYMBOLS"),
    ) else {
        return;
    };
    let bytes = std::fs::read(&path).unwrap();
    let epk = find_epk_candidate(&bytes).expect("EPK candidate");
    let maps = [MemoryMap {
        mapping: ElementMap::new(
            0x7000_0000,
            0x4_0000,
            0,
            0x7000_0000,
            AddressGranularity::Byte,
        )
        .unwrap(),
        readable: true,
        writable: false,
    }];
    let start = Instant::now();
    let session = CalibrationSession::new(
        &bytes,
        Definitions::default(),
        Config {
            endpoint: 1,
            maps: &maps,
            identity_contract: None,
            max_cto: 8,
            max_dto: 8,
            padding: Padding::AllowTrailing,
            dwarf_limits: Default::default(),
            ieee754_and_canonical_bool: true,
        },
    )
    .expect("calibration session");
    eprintln!("session in {:?}", start.elapsed());
    // Like the Symbol Explorer: select the defining compilation unit (the
    // variable with a static location directly below its unit).
    let catalog = canexus_core::xcp::dwarf::Catalog::parse(&bytes, Default::default()).unwrap();
    let symbols: Vec<_> = names
        .split(',')
        .map(|name| {
            let name = name.trim();
            let unit = catalog
                .variables(name.as_bytes())
                .filter(|node| {
                    matches!(
                        node.location,
                        canexus_core::xcp::dwarf::Location::StaticCandidate(_)
                    )
                })
                .find_map(|node| catalog.get(node.parent?))
                .filter(|parent| parent.kind == canexus_core::xcp::dwarf::Kind::CompilationUnit)
                .and_then(|unit| unit.name)
                .map(|unit| String::from_utf8_lossy(unit).into_owned());
            eprintln!("{name}: unit {unit:?}");
            SymbolRef::Direct {
                selector: SymbolKey {
                    root: name.into(),
                    unit,
                    scope: Some(Vec::new()),
                    steps: Vec::new(),
                },
            }
        })
        .collect();
    let signals: Vec<_> = symbols
        .iter()
        .enumerate()
        .map(|(i, symbol)| Signal {
            id: i as u64 + 1,
            symbol,
        })
        .collect();
    let plan = session
        .prepare_daq_with(
            &signals,
            DaqIdentity::Epk {
                address: epk.address,
                extension: 0,
                length: u8::try_from(epk.bytes.len()).unwrap(),
            },
            &bytes,
        )
        .expect("dynamic DAQ plan");
    eprintln!(
        "plan ok · EPK {:08X} {} bytes · {:?}",
        epk.address,
        epk.bytes.len(),
        plan.epk_request()
    );
}

/// Parses a local A2L (`CANEXUS_REAL_A2L`) as the Symbol Explorer does.
#[test]
#[ignore = "needs a local A2L via CANEXUS_REAL_A2L"]
fn real_a2l_descriptions() {
    let Ok(path) = std::env::var("CANEXUS_REAL_A2L") else {
        return;
    };
    let started = std::time::Instant::now();
    let a2l = canexus_core::symbol_search::a2l::load(std::path::Path::new(&path)).unwrap();
    println!(
        "A2L: {} descriptions, EPK {:?} in {:?}",
        a2l.descriptions.len(),
        a2l.epk,
        started.elapsed()
    );
    let entries = a2l.descriptions;
    assert!(!entries.is_empty());
}
