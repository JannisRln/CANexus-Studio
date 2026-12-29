//! Arrays and data blocks of a prepared plan against the demo firmware and
//! the simulated ECU (REQ-XCP-ELF-004, REQ-CAL-011/013).

use canexus_core::xcp::{
    calibration::{
        BlockError, CalibrationSession, Config, Error, MemoryMap, PreparedDaq, TxContext,
        WriteBlock,
    },
    dwarf::{Catalog, Limits},
    identity::{DaqIdentity, IdentityEvidence},
    metadata::{Definitions, Step, SymbolKey},
    scalar::{ElementMap, RawValue, ScalarType, Width},
    sim_ecu::{SimConfig, SimEcu, SimRegion},
    AddressGranularity, ByteOrder, Command, Padding, Response, Session,
};

/// One address for every use: the catalog is bound to these exact bytes.
static ELF: &[u8] = include_bytes!("../../canexus-studio/assets/demo-firmware/demo_ecu.elf");
const EPK: &[u8] = b"CANEXUS-DEMO-TC3XX 1.0.0\0\0\0\0\0\0\0\0";
const RAM: u32 = 0x7000_0000;
const FLASH: u32 = 0x8000_0000;
const CONTEXT: TxContext = TxContext {
    endpoint: 1,
    revision: 7,
    armed: true,
};

fn variable(root: &str) -> SymbolKey {
    SymbolKey {
        root: root.into(),
        unit: Some("demo_ecu.c".into()),
        scope: Some(Vec::new()),
        steps: Vec::new(),
    }
}

fn plan(ranges: &[(u32, u64)], identity: DaqIdentity, blocks: &[SymbolKey]) -> PreparedDaq {
    plan_with(true, ranges, identity, blocks)
}

fn plan_with(
    writable: bool,
    ranges: &[(u32, u64)],
    identity: DaqIdentity,
    blocks: &[SymbolKey],
) -> PreparedDaq {
    let catalog = Catalog::parse(ELF, Limits::default()).unwrap();
    let maps: Vec<_> = ranges
        .iter()
        .map(|&(start, length)| MemoryMap {
            mapping: ElementMap::new(start.into(), length, 0, start, AddressGranularity::Byte)
                .unwrap(),
            readable: true,
            writable,
        })
        .collect();
    let session = CalibrationSession::new_prepared(
        ELF,
        &catalog,
        Definitions::default(),
        Config {
            endpoint: CONTEXT.endpoint,
            maps: &maps,
            identity_contract: None,
            max_cto: 8,
            max_dto: 8,
            padding: Padding::AllowTrailing,
            dwarf_limits: Limits::default(),
            ieee754_and_canonical_bool: true,
        },
    )
    .unwrap();
    let blocks = blocks
        .iter()
        .map(|block| session.prepare_block(block, ELF))
        .collect();
    session
        .prepare_daq_with(&[], identity, ELF)
        .unwrap()
        .with_blocks(blocks)
}

fn epk() -> DaqIdentity {
    DaqIdentity::Epk {
        address: FLASH + 0x14,
        extension: 0,
        length: 32,
    }
}

const ALL: &[(u32, u64)] = &[(RAM, 0xa0), (FLASH, 0x34)];

fn online() -> (Session, SimEcu) {
    let mut ecu = SimEcu::new(
        SimConfig {
            byte_order: ByteOrder::LittleEndian,
            max_cto: 8,
            max_dto: 8,
            event_periods_ms: &[10],
            max_odts: 252,
        },
        vec![SimRegion {
            extension: 0,
            base: RAM,
            data: (0..0xa0).collect(),
            writable: true,
        }],
    )
    .unwrap();
    let mut session = Session::new(8, 8, Padding::AllowTrailing).unwrap();
    let connect = session.connect().unwrap();
    exchange(&mut session, &mut ecu, &connect);
    (session, ecu)
}

fn exchange(session: &mut Session, ecu: &mut SimEcu, command: &Command) -> Vec<u8> {
    let reply = ecu.process(command.as_bytes(), 0).unwrap();
    match session.receive(&reply).unwrap() {
        Response::Read(bytes) => bytes.to_vec(),
        Response::Rejected { code, .. } => panic!("rejected {code:#x}"),
        _ => Vec::new(),
    }
}

#[test]
fn shape_type_and_access_come_from_the_firmware() {
    let element = |root: &str, ordinals: &[u64]| {
        let mut key = variable(root);
        key.steps.push(Step::Element {
            ordinals: ordinals.to_vec(),
        });
        key
    };
    let plan = plan(
        ALL,
        epk(),
        &[
            variable("cal_boost_curve_hpa"),
            variable("cal_ignition_map_ddeg"),
            variable("cal_injector_trim"),
            variable("epk"),
            variable("engine"),
            variable("cal_fan_on_temp_c"),
            variable("missing"),
            element("cal_injector_trim", &[4]),
        ],
    );
    let curve = plan.block(0).unwrap();
    assert_eq!(curve.kind(), ScalarType::Unsigned(Width::Two));
    assert_eq!((curve.len(), curve.address()), (8, RAM + 0x20));
    assert_eq!((curve.read_chunk(8), curve.write_chunk()), (3, 3));
    assert_eq!((curve.write(), curve.raw()), (Ok(()), false));
    let map = plan.block(1).unwrap();
    assert_eq!(map.kind(), ScalarType::Signed(Width::Two));
    assert_eq!((map.len(), &map.dimensions()[..]), (48, &[6, 8][..]));
    let trim = plan.block(2).unwrap();
    assert_eq!((trim.kind(), trim.len()), (ScalarType::Float32, 4));
    assert_eq!((trim.read_chunk(8), trim.write_chunk()), (1, 1));
    let flash = plan.block(3).unwrap();
    assert_eq!(
        (flash.len(), flash.write()),
        (32, Err(WriteBlock::ReadOnly))
    );
    // Memory that only permits measuring is read, not written.
    let measured = plan_with(
        false,
        ALL,
        epk(),
        &[variable("cal_boost_curve_hpa"), variable("epk")],
    );
    let write = |block| measured.block(block).unwrap().write();
    assert_eq!(write(0), Err(WriteBlock::MeasureOnly));
    assert_eq!(write(1), Err(WriteBlock::ReadOnly));
    // A structure is shown as its bytes; they cannot be written.
    let bytes = plan.block(4).unwrap();
    assert_eq!((bytes.len(), bytes.raw()), (8, true));
    assert_eq!(bytes.kind(), ScalarType::Unsigned(Width::One));
    assert_eq!(bytes.write(), Err(WriteBlock::UnsupportedType));
    // A single value is a block of one element.
    let single = plan.block(5).unwrap();
    assert_eq!((single.len(), single.dimensions().len()), (1, 0));
    assert_eq!(plan.blocks()[6], Err(BlockError::Unresolved));
    assert_eq!(plan.blocks()[7], Err(BlockError::Unresolved));
}

#[test]
fn a_block_needs_one_range_that_covers_it_completely() {
    let map = [variable("cal_ignition_map_ddeg")];
    // The map is at +0x30..+0x90.
    for ranges in [
        &[(RAM, 0x8f)][..],
        &[(RAM + 0x31, 0x60)],
        &[(RAM, 0x40), (RAM + 0x80, 0x20)],
    ] {
        let plan = plan(ranges, epk(), &map);
        assert_eq!(plan.blocks()[0], Err(BlockError::NotMapped), "{ranges:?}");
    }
    assert!(plan(&[(RAM + 0x30, 0x60)], epk(), &map).block(0).is_some());
}

#[test]
fn elements_are_read_and_written_exactly_and_nothing_beside_them() {
    let plan = plan(ALL, epk(), &[variable("cal_boost_curve_hpa")]);
    let identity = IdentityEvidence::Epk(EPK);
    let (mut session, mut ecu) = online();
    let block = plan.block(0).unwrap();
    let read = plan.read_block(&mut session, 0, 5, 3, identity).unwrap();
    let bytes = exchange(&mut session, &mut ecu, &read);
    assert_eq!(bytes, [0x2a, 0x2b, 0x2c, 0x2d, 0x2e, 0x2f]);
    assert_eq!(
        block.decode(&bytes).unwrap(),
        [0x2b2a, 0x2d2c, 0x2f2e].map(RawValue::Unsigned)
    );
    assert!(block.decode(&bytes[..3]).is_err(), "never half an element");

    let values = [0x1111, 0x2222].map(RawValue::Unsigned);
    let address = plan
        .prepare_block_write(&mut session, 0, 2, &values, identity, CONTEXT)
        .unwrap();
    exchange(&mut session, &mut ecu, &address);
    let data = plan.commit_write(&mut session, identity, CONTEXT).unwrap();
    exchange(&mut session, &mut ecu, &data);
    assert_eq!(
        ecu.read(0, RAM + 0x22, 8).unwrap(),
        [0x22, 0x23, 0x11, 0x11, 0x22, 0x22, 0x28, 0x29]
    );
}

#[test]
fn reads_and_writes_outside_the_block_or_the_rules_are_refused() {
    let blocks = [variable("cal_boost_curve_hpa"), variable("epk")];
    let identity = IdentityEvidence::Epk(EPK);
    let checked = plan(ALL, epk(), &blocks);
    let (mut session, _ecu) = online();
    let one = [RawValue::Unsigned(1)];
    for (first, count) in [(8, 1), (6, 3), (0, 0), (usize::MAX, 2)] {
        assert!(checked
            .read_block(&mut session, 0, first, count, identity)
            .is_err());
    }
    let mut write = |plan: &PreparedDaq, block, first, values: &[RawValue], evidence, context| {
        plan.prepare_block_write(&mut session, block, first, values, evidence, context)
            .map(|_| ())
    };
    assert!(write(&checked, 0, 8, &one, identity, CONTEXT).is_err());
    let large = [RawValue::Unsigned(0x1_0000)];
    assert!(write(&checked, 0, 0, &large, identity, CONTEXT).is_err());
    let many = [RawValue::Unsigned(1); 4];
    assert!(write(&checked, 0, 0, &many, identity, CONTEXT).is_err());
    assert_eq!(
        write(&checked, 1, 0, &one, identity, CONTEXT),
        Err(Error::WriteDenied),
        "constant"
    );
    let other = IdentityEvidence::Epk(&EPK[..31]);
    assert_eq!(
        write(&checked, 0, 0, &one, other, CONTEXT),
        Err(Error::DynamicDaqIdentityRequired)
    );
    let disarmed = TxContext {
        armed: false,
        ..CONTEXT
    };
    assert_eq!(
        write(&checked, 0, 0, &one, identity, disarmed),
        Err(Error::NotArmed)
    );
    // Without an identity check the block can be read, but never written.
    let unchecked = plan(ALL, DaqIdentity::Unverified, &blocks);
    assert_eq!(
        unchecked.block(0).unwrap().write(),
        Err(WriteBlock::IdentityUnchecked)
    );
    let accepted = IdentityEvidence::UnverifiedAcknowledged;
    assert!(write(&unchecked, 0, 0, &one, accepted, CONTEXT).is_err());
    assert!(unchecked
        .read_block(&mut session, 0, 0, 1, accepted)
        .is_ok());
}
