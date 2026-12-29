//! Signals behind pointers against the demo firmware and the simulated ECU
//! (REQ-ELF-006/007, REQ-XCP-ELF-009).

use canexus_core::xcp::{
    calibration::{
        CalibrationSession, Config, Error, MemoryMap, PointerFault, Pointers, PreparedDaq,
        TxContext, WriteBlock,
    },
    daq::ListSpec,
    dwarf::{Catalog, Limits},
    dynamic_daq::Signal,
    identity::{DaqIdentity, IdentityEvidence},
    metadata::{Definitions, Step, SymbolKey, SymbolRef},
    scalar::{ElementMap, RawValue, ScalarType, Width},
    sim_ecu::{SimConfig, SimEcu, SimRegion},
    AddressGranularity, ByteOrder, Padding, Response, Session,
};
use canexus_firmware_debug::{
    pointer::{resolve_path, target_types, Opaque},
    selector::{resolve, ResolutionError},
};
use canexus_signal_engine::fixture::{Fixture, Ty};

/// One address for every use: the catalog is bound to these exact bytes.
static ELF: &[u8] = include_bytes!("../../canexus-studio/assets/demo-firmware/demo_ecu.elf");
const EPK: IdentityEvidence<'static> =
    IdentityEvidence::Epk(b"CANEXUS-DEMO-TC3XX 1.0.0\0\0\0\0\0\0\0\0");
const RAM: u32 = 0x7000_0000;
const RAM_LEN: u64 = 0x104;
const FAULT_MEMORY: u32 = RAM + 0xa0;
const FAULT_LIST: u32 = RAM + 0xc4;
const GEAR_TABLE: u32 = RAM + 0xc8;
const ACTIVE_GEAR: u32 = RAM + 0xf8;

/// `fault_list->next->code` as root and steps: `>` follows a pointer,
/// `>type` as another type, `.name` selects a member and `[n]` an element.
fn key(root: &str, steps: &[&str]) -> SymbolKey {
    let steps = steps
        .iter()
        .map(|step| match step.split_at(1) {
            (">", ty) => Step::Target {
                as_type: (!ty.is_empty()).then(|| ty.to_owned()),
            },
            (".", name) => Step::Member { name: name.into() },
            (_, index) => Step::Element {
                ordinals: vec![index.trim_end_matches(']').parse().unwrap()],
            },
        })
        .collect();
    SymbolKey {
        root: root.into(),
        unit: None,
        scope: None,
        steps,
    }
}

fn prepare(
    elf: &[u8],
    ranges: &[ElementMap],
    identity: DaqIdentity,
    max_cto: u8,
    signals: &[SymbolKey],
) -> Result<PreparedDaq, Error> {
    prepare_with(true, elf, ranges, identity, max_cto, signals)
}

fn prepare_with(
    writable: bool,
    elf: &[u8],
    ranges: &[ElementMap],
    identity: DaqIdentity,
    max_cto: u8,
    signals: &[SymbolKey],
) -> Result<PreparedDaq, Error> {
    let catalog = Catalog::parse(elf, Limits::default()).unwrap();
    let maps: Vec<_> = ranges
        .iter()
        .map(|&mapping| MemoryMap {
            mapping,
            readable: true,
            writable,
        })
        .collect();
    let session = CalibrationSession::new_prepared(
        elf,
        &catalog,
        Definitions::default(),
        Config {
            endpoint: 1,
            maps: &maps,
            identity_contract: None,
            max_cto,
            max_dto: 8,
            padding: Padding::AllowTrailing,
            dwarf_limits: Limits::default(),
            ieee754_and_canonical_bool: true,
        },
    )
    .unwrap();
    let symbols: Vec<_> = signals
        .iter()
        .map(|selector| SymbolRef::Direct {
            selector: selector.clone(),
        })
        .collect();
    let signals: Vec<_> = symbols
        .iter()
        .zip(1..)
        .map(|(symbol, id)| Signal { id, symbol })
        .collect();
    session.prepare_daq_with(&signals, identity, elf)
}

fn range(start: u64, length: u64, extension: u8, address: u32) -> ElementMap {
    ElementMap::new(start, length, extension, address, AddressGranularity::Byte).unwrap()
}

const EPK_CHECK: DaqIdentity = DaqIdentity::Epk {
    address: 0x8000_0014,
    extension: 0,
    length: 32,
};

fn plan(signals: &[SymbolKey]) -> PreparedDaq {
    let ram = range(RAM.into(), RAM_LEN, 0, RAM);
    prepare(ELF, &[ram], EPK_CHECK, 8, signals).unwrap()
}

/// A connected session with a RAM the test fills.
struct Bench {
    session: Session,
    ecu: SimEcu,
    extension: u8,
    /// Address and length of every read since the last call of `read`.
    reads: Vec<(u32, u8)>,
}

impl Bench {
    fn new(extension: u8, base: u32, length: usize, max_cto: u8) -> Self {
        let ecu = SimEcu::new(
            SimConfig {
                byte_order: ByteOrder::LittleEndian,
                max_cto,
                max_dto: 8,
                event_periods_ms: &[10],
                max_odts: 252,
            },
            vec![SimRegion {
                extension,
                base,
                data: vec![0; length],
                writable: true,
            }],
        )
        .unwrap();
        let mut bench = Self {
            session: Session::new(max_cto, 8, Padding::AllowTrailing).unwrap(),
            ecu,
            extension,
            reads: Vec::new(),
        };
        let connect = bench.session.connect().unwrap();
        let reply = bench.ecu.process(connect.as_bytes(), 0).unwrap();
        bench.session.receive(&reply).unwrap();
        bench
    }

    fn demo() -> Self {
        let mut bench = Self::new(0, RAM, RAM_LEN as usize, 8);
        for (index, next) in [FAULT_MEMORY + 12, FAULT_MEMORY + 24, 0].iter().enumerate() {
            let at = FAULT_MEMORY + 12 * index as u32;
            bench.put(at, &(0x100 + index as u16).to_le_bytes());
            // active = 1, severity = 5
            bench.put(at + 2, &[index as u8 + 1, 0b1011]);
            bench.put(at + 4, &(index as f32 + 0.5).to_le_bytes());
            bench.put(at + 8, &next.to_le_bytes());
        }
        bench.put(FAULT_LIST, &FAULT_MEMORY.to_le_bytes());
        bench
    }

    fn put(&mut self, address: u32, bytes: &[u8]) {
        assert!(self.ecu.write(self.extension, address, bytes));
    }

    /// Reads every pointer once, like the start of a measurement.
    fn read(&mut self, plan: &PreparedDaq, pointers: &mut Pointers) -> Vec<usize> {
        self.reads.clear();
        let mut changed = Vec::new();
        for pointer in 0..pointers.len() {
            let command = plan
                .read_pointer(&mut self.session, pointers, pointer, EPK)
                .unwrap();
            let Some(command) = command else { continue };
            let answer = self.answer(command.as_bytes());
            let answer = answer.as_deref().map_err(|code| *code);
            if pointers.accept(pointer, answer).unwrap() {
                changed.push(pointer);
            }
        }
        changed
    }

    /// The bytes the ECU answers to one SHORT_UPLOAD, or its error.
    fn answer(&mut self, command: &[u8]) -> Result<Vec<u8>, u8> {
        assert_eq!(command[0], 0xf4, "only SHORT_UPLOAD");
        let address = u32::from_le_bytes(command[4..8].try_into().unwrap());
        self.reads.push((address, command[1]));
        let reply = self.ecu.process(command, 0).unwrap();
        match self.session.receive(&reply).unwrap() {
            Response::Read(data) => Ok(data.to_vec()),
            Response::Rejected { code, .. } => Err(code),
            other => panic!("{other:?}"),
        }
    }

    fn send(&mut self, command: &[u8]) -> Response<'static> {
        let reply = self.ecu.process(command, 0).unwrap();
        match self.session.receive(&reply).unwrap() {
            Response::WritePrepared => Response::WritePrepared,
            Response::Written => Response::Written,
            other => panic!("{other:?}"),
        }
    }

    /// Reads one signal at its address now.
    fn value(&mut self, plan: &PreparedDaq, pointers: &Pointers, id: u64) -> RawValue {
        let command = plan.poll(&mut self.session, id, pointers, EPK).unwrap();
        let bytes = self.answer(command.as_bytes()).unwrap();
        plan.decode_poll(id, &bytes).unwrap().raw.unwrap()
    }
}

fn address(pointers: &Pointers, id: u64) -> Result<u32, PointerFault> {
    pointers
        .address(id)
        .expect("a signal behind a pointer")
        .map(|mapped| mapped.address())
}

const SPEC: ListSpec = ListSpec {
    list: 0,
    event: 1,
    prescaler: 1,
    timestamp: false,
};

#[test]
fn paths_read_like_c() {
    for (key, text) in [
        (key("list", &[]), "list"),
        (key("list", &[">"]), "*list"),
        (key("list", &[">", ".value"]), "list->value"),
        (
            key("list", &[">", ".next", ">", ".value"]),
            "list->next->value",
        ),
        (key("map", &[">", "[3]"]), "(*map)[3]"),
        (key("table", &["[2]", ">", ".x", "[1]"]), "table[2]->x[1]"),
        (key("pp", &[">", ">"]), "**pp"),
        (key("pp", &[">", ">", ".x"]), "(*pp)->x"),
        (
            key("list", &[">can_fault", ".id"]),
            "((can_fault *)list)->id",
        ),
        (key("list", &[">can_fault"]), "*((can_fault *)list)"),
    ] {
        assert_eq!(key.path(), text);
        assert!(key.is_valid());
    }
    let hops = |count| key("p", &vec![">"; count]);
    assert!(hops(8).is_valid());
    assert!(!hops(9).is_valid());
}

#[test]
fn an_offset_behind_a_pointer_is_never_an_address() {
    let catalog = Catalog::parse(ELF, Limits::default()).unwrap();
    let value = key("fault_list", &[">", ".next", ">", ".value"]);
    assert_eq!(
        resolve(&catalog, &value).unwrap_err(),
        ResolutionError::BehindPointer
    );
    let path = resolve_path(&catalog, &value).unwrap();
    let places: Vec<_> = path
        .links
        .iter()
        .map(|link| {
            (
                link.pointer.address_candidate(),
                link.target_size,
                link.alignment,
            )
        })
        .collect();
    assert_eq!(places, [(FAULT_LIST.into(), 12, 4), (8, 12, 4)]);
    assert_eq!(path.value.address_candidate(), 4);

    let error = |root, steps: &[&str]| resolve_path(&catalog, &key(root, steps)).unwrap_err();
    assert_eq!(
        error("idle_hook", &[">"]),
        ResolutionError::Opaque(Opaque::Function)
    );
    assert_eq!(error("engine", &[">"]), ResolutionError::NotAPointer);
    assert_eq!(
        error("fault_list", &[">missing_type"]),
        ResolutionError::MissingType
    );
}

#[test]
fn pointers_are_read_once_and_in_order() {
    let plan = plan(&[
        key("fault_list", &[">", ".code"]),
        key("fault_list", &[">", ".next", ">", ".value"]),
        key("fault_list", &[">", ".next", ">", ".code"]),
        key("fault_list", &[]),
        key("active_gear", &[">", ".ratio"]),
    ]);
    let mut bench = Bench::demo();
    let gear = GEAR_TABLE + 16;
    bench.put(ACTIVE_GEAR, &gear.to_le_bytes());
    let mut pointers = plan.pointers();
    // Three pointers for four signals; the variable itself needs none.
    assert_eq!(pointers.len(), 3);
    assert_eq!(address(&pointers, 1), Err(PointerFault::Unread));
    assert!(pointers.address(4).is_none());
    assert_eq!(bench.read(&plan, &mut pointers), [0, 1, 2]);
    assert_eq!(
        bench.reads,
        [(FAULT_LIST, 4), (FAULT_MEMORY + 8, 4), (ACTIVE_GEAR, 4)]
    );
    assert_eq!(address(&pointers, 1), Ok(FAULT_MEMORY));
    assert_eq!(address(&pointers, 2), Ok(FAULT_MEMORY + 16));
    assert_eq!(address(&pointers, 3), Ok(FAULT_MEMORY + 12));
    assert_eq!(address(&pointers, 5), Ok(gear));
    assert_eq!(
        bench.value(&plan, &pointers, 2),
        RawValue::Float32Bits(1.5_f32.to_bits())
    );
    // Nothing changed, so nothing moves.
    assert!(bench.read(&plan, &mut pointers).is_empty());
}

#[test]
fn a_changed_pointer_takes_everything_behind_it_along() {
    let plan = plan(&[
        key("fault_list", &[">", ".code"]),
        key("fault_list", &[">", ".next", ">", ".code"]),
    ]);
    let mut bench = Bench::demo();
    let mut pointers = plan.pointers();
    bench.read(&plan, &mut pointers);
    // The list now starts at its second entry.
    let second = (FAULT_MEMORY + 12).to_le_bytes();
    assert!(pointers.accept(0, Ok(&second)).unwrap());
    assert_eq!(address(&pointers, 1), Ok(FAULT_MEMORY + 12));
    // The next entry is unknown until its pointer was read at the new place.
    assert_eq!(address(&pointers, 2), Err(PointerFault::Unread));
    bench.put(FAULT_LIST, &second);
    assert_eq!(bench.read(&plan, &mut pointers), [1]);
    assert_eq!(address(&pointers, 2), Ok(FAULT_MEMORY + 24));

    // The start becomes null: the way behind it must not be used either.
    bench.put(FAULT_LIST, &[0; 4]);
    assert_eq!(bench.read(&plan, &mut pointers), [0]);
    assert_eq!(bench.reads, [(FAULT_LIST, 4)]);
    assert_eq!(address(&pointers, 1), Err(PointerFault::Null));
    assert_eq!(address(&pointers, 2), Err(PointerFault::Null));
}

#[test]
fn invalid_pointers_lead_to_no_address() {
    let plan = plan(&[key("active_gear", &[">", ".ratio"])]);
    let mut bench = Bench::demo();
    let end = RAM + RAM_LEN as u32;
    for (value, fault) in [
        (0, PointerFault::Null),
        (GEAR_TABLE + 2, PointerFault::Misaligned(4)),
        (RAM - 4, PointerFault::OutsideRanges),
        // The object starts inside and ends outside.
        (end - 4, PointerFault::OutsideRanges),
        (u32::MAX - 3, PointerFault::OutsideRanges),
        (0x8000_0010, PointerFault::OutsideRanges),
    ] {
        bench.put(ACTIVE_GEAR, &value.to_le_bytes());
        let mut pointers = plan.pointers();
        bench.read(&plan, &mut pointers);
        assert_eq!(address(&pointers, 1), Err(fault), "{value:#x}");
        assert!(plan.poll(&mut bench.session, 1, &pointers, EPK).is_err());
        assert_eq!(bench.reads, [(ACTIVE_GEAR, 4)], "{value:#x}");
    }
    let mut pointers = plan.pointers();
    pointers.accept(0, Err(0x24)).unwrap();
    assert_eq!(address(&pointers, 1), Err(PointerFault::Refused(0x24)));
    // An answer of another length is not a pointer.
    assert!(pointers.accept(0, Ok(&[1, 2, 3])).is_err());
    assert!(pointers.accept(1, Ok(&[0; 4])).is_err());
}

#[test]
fn only_reachable_signals_are_configured() {
    let plan = plan(&[
        key("knock_map", &[">"]),
        key("fault_list", &[">", ".code"]),
        key("fault_list", &[]),
    ]);
    let mut lists = plan.single_list(SPEC);
    lists[0].signals = vec![1];
    lists.push(lists[0].clone());
    lists[1].spec.list = 1;
    lists[1].signals = vec![1, 2, 3];
    let mut bench = Bench::demo();
    let mut pointers = plan.pointers();
    let fixed_only = plan.reachable(&lists, &pointers);
    assert_eq!(fixed_only[0].signals, [3]);
    bench.read(&plan, &mut pointers);
    let reachable = plan.reachable(&lists, &pointers);
    // The list of the null pointer is gone and the other one moved up.
    assert_eq!(reachable.len(), 1);
    assert_eq!((reachable[0].spec.list, reachable[0].spec.event), (0, 1));
    assert_eq!(reachable[0].signals, [2, 3]);
    assert_eq!(plan.indirect().collect::<Vec<_>>(), [1, 2]);
}

const TX: TxContext = TxContext {
    endpoint: 1,
    revision: 1,
    armed: true,
};

#[test]
fn a_value_is_written_at_the_address_its_pointers_have_now() {
    let signals = [
        key("fault_list", &[">", ".next", ">", ".code"]),
        key("fault_list", &[">", ".next"]),
        key("engine", &[".engine_speed_rpm"]),
        key("fault_list", &[">", ".severity"]),
    ];
    let plan = plan(&signals);
    // Writing a bitfield would overwrite its neighbours; reading leaves them out.
    assert_eq!(plan.write_type(4), Some(Err(WriteBlock::UnsupportedType)));
    let severity = plan.decode_poll(4, &[0b1111_1011]).unwrap();
    assert_eq!(severity.raw, Ok(RawValue::Unsigned(0b101)));
    let word = Some(Ok(ScalarType::Unsigned(Width::Two)));
    assert_eq!(plan.write_type(1), word);
    // A pointer itself is never written.
    assert_eq!(plan.write_type(2), Some(Err(WriteBlock::UnsupportedType)));
    assert_eq!(plan.write_type(3), word);
    assert_eq!((plan.way(1), plan.way(2)), (vec![0, 1], vec![0]));
    assert!(plan.way(3).is_empty() && plan.way(9).is_empty());

    let mut bench = Bench::demo();
    let mut pointers = plan.pointers();
    let value = RawValue::Unsigned(0xbeef);
    let refused = plan.prepare_write(&mut bench.session, 1, value, &pointers, EPK, TX);
    assert_eq!(refused, Err(Error::Pointer(PointerFault::Unread)));
    for start in [FAULT_MEMORY, FAULT_MEMORY + 12] {
        bench.put(FAULT_LIST, &start.to_le_bytes());
        bench.read(&plan, &mut pointers);
        let before = bench.ecu.read(0, RAM, RAM_LEN as usize).unwrap().to_vec();
        let command = plan
            .prepare_write(&mut bench.session, 1, value, &pointers, EPK, TX)
            .unwrap();
        let at = start + 12;
        assert_eq!(command.as_bytes()[4..], at.to_le_bytes());
        assert_eq!(bench.send(command.as_bytes()), Response::WritePrepared);
        let command = plan.commit_write(&mut bench.session, EPK, TX).unwrap();
        assert_eq!(bench.send(command.as_bytes()), Response::Written);
        let command = plan.read_back(&mut bench.session, 1, &pointers).unwrap();
        let bytes = bench.answer(command.as_bytes()).unwrap();
        assert_eq!(plan.decode_read_back(1, &bytes), Ok(value));
        // Exactly the two bytes of the value changed.
        let mut expected = before;
        let offset = (at - RAM) as usize;
        expected[offset..offset + 2].copy_from_slice(&[0xef, 0xbe]);
        assert_eq!(bench.ecu.read(0, RAM, RAM_LEN as usize).unwrap(), expected);
    }
    // Null, a pointer, another type and missing permission send nothing.
    let session = &mut bench.session;
    for (id, value) in [(2, RawValue::Unsigned(0)), (1, RawValue::Signed(1))] {
        assert!(plan
            .prepare_write(session, id, value, &pointers, EPK, TX)
            .is_err());
    }
    let off = TxContext { armed: false, ..TX };
    assert_eq!(
        plan.prepare_write(session, 1, value, &pointers, EPK, off),
        Err(Error::NotArmed)
    );
    pointers.accept(0, Ok(&[0; 4])).unwrap();
    assert_eq!(
        plan.prepare_write(session, 1, value, &pointers, EPK, TX),
        Err(Error::Pointer(PointerFault::Null))
    );
    assert!(session.pending_command().is_none());
}

#[test]
fn only_writable_memory_is_written_through_pointers() {
    // Constant data of the ELF that the ECU setup also covers.
    let signals = [key("active_gear", &[">", ".ratio"])];
    let ranges = [
        range(RAM.into(), RAM_LEN, 0, RAM),
        range(0x8000_0000, 0x40, 0, 0x8000_0000),
    ];
    let plan = prepare(ELF, &ranges, EPK_CHECK, 8, &signals).unwrap();
    let mut bench = Bench::demo();
    let mut pointers = plan.pointers();
    let value = RawValue::Float32Bits(1.5_f32.to_bits());
    pointers
        .accept(0, Ok(&0x8000_0010_u32.to_le_bytes()))
        .unwrap();
    assert_eq!(address(&pointers, 1), Ok(0x8000_0010), "it can be read");
    assert_eq!(
        plan.prepare_write(&mut bench.session, 1, value, &pointers, EPK, TX),
        Err(Error::TargetReadOnly)
    );
    pointers.accept(0, Ok(&GEAR_TABLE.to_le_bytes())).unwrap();
    plan.prepare_write(&mut bench.session, 1, value, &pointers, EPK, TX)
        .unwrap();

    // Neither is memory that only permits measuring.
    let plan = prepare_with(false, ELF, &ranges, EPK_CHECK, 8, &signals).unwrap();
    assert_eq!(plan.write_type(1), Some(Err(WriteBlock::MeasureOnly)));
    let mut measured = plan.pointers();
    measured.accept(0, Ok(&GEAR_TABLE.to_le_bytes())).unwrap();
    assert!(address(&measured, 1).is_ok());
    assert_eq!(
        plan.prepare_write(&mut bench.session, 1, value, &measured, EPK, TX),
        Err(Error::TargetReadOnly)
    );

    // Without an identity check nothing is written.
    let plan = prepare(ELF, &ranges, DaqIdentity::Unverified, 8, &signals).unwrap();
    assert_eq!(plan.write_type(1), Some(Err(WriteBlock::IdentityUnchecked)));

    // A pointer to const promises that nobody writes through it.
    let mut f = Fixture::default();
    let word = f.base("u32", 4, 7);
    let fixed = f.add(Ty::Const(word));
    let pointer = f.add(Ty::Pointer(fixed));
    let unit = f.unit("a.c");
    f.variable(unit, "limit", pointer, Some(RAM.into()));
    let elf = f.elf();
    let ram = range(RAM.into(), RAM_LEN, 0, RAM);
    let signals = [key("limit", &[">"])];
    let plan = prepare(&elf, &[ram], DaqIdentity::Unverified, 16, &signals).unwrap();
    assert_eq!(plan.write_type(1), Some(Err(WriteBlock::ReadOnly)));
}

#[test]
fn pointers_need_the_verified_firmware_and_their_own_plan() {
    let signals = [key("fault_list", &[">", ".code"])];
    let (first, other) = (plan(&signals), plan(&signals));
    let mut bench = Bench::demo();
    for (pointers, identity) in [
        (first.pointers(), IdentityEvidence::Epk(b"another firmware")),
        (first.pointers(), IdentityEvidence::UnverifiedAcknowledged),
        (other.pointers(), EPK),
    ] {
        assert!(first
            .read_pointer(&mut bench.session, &pointers, 0, identity)
            .is_err());
    }
    assert!(first
        .read_pointer(&mut bench.session, &first.pointers(), 1, EPK)
        .is_err());
}

#[test]
fn ranges_translate_program_addresses_into_ecu_addresses() {
    let moved = range(RAM.into(), RAM_LEN, 3, 0x1000);
    let signals = [key("active_gear", &[">", ".ratio"])];
    let plan = prepare(ELF, &[moved], EPK_CHECK, 8, &signals).unwrap();
    let mut bench = Bench::new(3, 0x1000, RAM_LEN as usize, 8);
    // The pointer holds the address the program uses.
    bench.put(0x1000 + 0xf8, &(GEAR_TABLE + 16).to_le_bytes());
    bench.put(0x1000 + 0xd8, &2.2_f32.to_le_bytes());
    let mut pointers = plan.pointers();
    bench.read(&plan, &mut pointers);
    assert_eq!(address(&pointers, 1), Ok(0x1000 + 0xd8));
    assert_eq!(
        bench.value(&plan, &pointers, 1),
        RawValue::Float32Bits(2.2_f32.to_bits())
    );
    // The pointer itself must be inside a range too.
    let part = range(RAM.into(), 0xf8, 0, RAM);
    assert!(prepare(ELF, &[part], EPK_CHECK, 8, &signals).is_err());
}

/// 64-bit firmware with `root`, a pointer to `base`, and other types.
fn derived_types() -> Vec<u8> {
    let mut f = Fixture::default();
    let byte = f.base("u8", 1, 8);
    let word = f.base("u32", 4, 7);
    let base = f.record("base", &[("kind", word)]);
    let derived = f.record("derived", &[("base", base), ("extra", word)]);
    let other = f.record("another", &[("flag", byte)]);
    let pointer = f.add(Ty::Pointer(base));
    let unit = f.unit("a.c");
    f.variable(unit, "root", pointer, Some(0x1000));
    f.variable(unit, "d", derived, Some(0x2000));
    f.variable(unit, "o", other, Some(0x3000));
    f.elf()
}

#[test]
fn a_pointer_can_be_read_as_another_type() {
    let elf = derived_types();
    let catalog = Catalog::parse(&elf, Limits::default()).unwrap();
    let root = resolve(&catalog, &key("root", &[])).unwrap();
    let types = target_types(&catalog, root.selected_type(), |_| true, 10);
    let types: Vec<_> = types
        .iter()
        .map(|ty| (ty.name.as_str(), ty.byte_size, ty.derived))
        .collect();
    assert_eq!(types, [("derived", 8, true), ("another", 1, false)]);
    let extra = key("root", &[">derived", ".extra"]);
    let path = resolve_path(&catalog, &extra).unwrap();
    assert_eq!(
        (path.links[0].target_size, path.value.address_candidate()),
        (8, 4)
    );
    // Without the other type there is no such member.
    assert!(resolve_path(&catalog, &key("root", &[">", ".extra"])).is_err());

    let all = range(0x1000, 0x10_0000, 0, 0x1000);
    let prepare = |max_cto| {
        prepare(
            &elf,
            &[all],
            DaqIdentity::Unverified,
            max_cto,
            std::slice::from_ref(&extra),
        )
    };
    // An 8-byte pointer cannot be read in one piece on Classic CAN.
    assert!(prepare(8).is_err());
    let mut pointers = prepare(16).unwrap().pointers();
    pointers.accept(0, Ok(&0x2000_u64.to_le_bytes())).unwrap();
    assert_eq!(address(&pointers, 1), Ok(0x2004));
}
