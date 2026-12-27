//! Pointers of a prepared plan against the demo firmware and the simulated
//! ECU (REQ-ELF-006/007, REQ-XCP-ELF-009).

use std::sync::Arc;

use canexus_core::xcp::{
    calibration::{
        CalibrationSession, Config, Content, MemoryMap, ObjectType, Opaque, Pointee, PointerError,
        PointerFault, PointerResult, PreparedDaq, PreparedPointer, MAX_HOPS, MAX_POINTERS,
    },
    dwarf::{Catalog, Limits},
    identity::{DaqIdentity, IdentityEvidence},
    metadata::{Definitions, SymbolKey},
    scalar::{ElementMap, RawValue},
    sim_ecu::{SimConfig, SimEcu, SimRegion},
    AddressGranularity, ByteOrder, Padding, Response, Session,
};
use canexus_signal_engine::fixture::{Fixture, Member, Ty};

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
const IDLE_HOOK: u32 = RAM + 0x100;

fn variable(root: &str) -> SymbolKey {
    SymbolKey {
        root: root.into(),
        unit: None,
        scope: None,
        steps: Vec::new(),
    }
}

fn prepare(
    elf: &[u8],
    ranges: &[ElementMap],
    identity: DaqIdentity,
    max_cto: u8,
    pointers: &[SymbolKey],
) -> PreparedDaq {
    let catalog = Catalog::parse(elf, Limits::default()).unwrap();
    let maps: Vec<_> = ranges
        .iter()
        .map(|&mapping| MemoryMap {
            mapping,
            readable: true,
            writable: true,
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
    session
        .prepare_daq_with(&[], identity, elf)
        .unwrap()
        .with_pointers(session.prepare_pointers(pointers, elf))
}

fn range(start: u64, length: u64, extension: u8, address: u32) -> ElementMap {
    ElementMap::new(start, length, extension, address, AddressGranularity::Byte).unwrap()
}

const EPK_CHECK: DaqIdentity = DaqIdentity::Epk {
    address: 0x8000_0014,
    extension: 0,
    length: 32,
};

fn plan(pointers: &[&str]) -> PreparedDaq {
    let keys: Vec<_> = pointers.iter().map(|name| variable(name)).collect();
    let ram = range(RAM.into(), RAM_LEN, 0, RAM);
    prepare(ELF, &[ram], EPK_CHECK, 8, &keys)
}

/// A connected session with a RAM the test fills.
struct Bench {
    session: Session,
    ecu: SimEcu,
    extension: u8,
    /// Address and length of every read of the current request.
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

    /// Runs one request; `between` changes the ECU before each read.
    fn run(
        &mut self,
        plan: &PreparedDaq,
        path: &[u32],
        object: bool,
        mut between: impl FnMut(usize, &mut SimEcu),
    ) -> PointerResult {
        self.reads.clear();
        let pointer = plan.pointer(0).unwrap();
        let mut read = pointer.begin(path, object).unwrap();
        loop {
            let (done, total) = pointer.progress(&read);
            assert!(done < total, "{done} of {total}");
            let command = plan
                .read_pointer(&mut self.session, 0, &read, EPK)
                .expect("a checked address");
            let bytes = command.as_bytes();
            assert_eq!(bytes[0], 0xf4, "only SHORT_UPLOAD");
            let address = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
            between(self.reads.len(), &mut self.ecu);
            self.reads.push((address, bytes[1]));
            let reply = self.ecu.process(bytes, 0).unwrap();
            let Response::Read(data) = self.session.receive(&reply).unwrap() else {
                panic!("not readable: {address:#x}");
            };
            if let Some(result) = pointer.accept(&mut read, data).unwrap() {
                return result;
            }
        }
    }
}

fn field(object: &ObjectType, path: &str) -> u32 {
    let index = object.fields.iter().position(|field| field.path == path);
    index.unwrap_or_else(|| panic!("no {path}")) as u32
}

fn target(pointer: &PreparedPointer) -> &ObjectType {
    pointer.object(pointer.target()).unwrap()
}

#[test]
fn the_firmware_alone_describes_what_pointers_lead_to() {
    let plan = plan(&[
        "fault_list",
        "active_gear",
        "knock_map",
        "idle_hook",
        "engine",
        "missing",
    ]);
    let list = plan.pointer(0).unwrap();
    assert_eq!((list.address(), list.width()), (FAULT_LIST, 4));
    assert_eq!(list.type_name(), "fault_entry_t *");
    let entry = target(list);
    assert_eq!(
        (entry.name.as_str(), entry.byte_size, entry.alignment),
        ("fault_entry_t", 12, 4)
    );
    let paths: Vec<_> = entry.fields.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        ["code", "count", "active", "severity", "value", "next"]
    );
    assert!(matches!(entry.fields[3].content, Content::Bits(_)));
    // The list refers to itself: one type, and any number of steps through it.
    assert_eq!(list.objects().len(), 1);
    let next = field(entry, "next");
    assert_eq!(entry.fields[next as usize].type_name, "fault_entry *");
    assert_eq!(list.follow(&[next, next, next]), Some(list.target()));
    assert!(list.begin(&[next; MAX_HOPS], true).is_some());
    assert!(list.begin(&[next; MAX_HOPS + 1], true).is_none());
    // Only pointers can be followed.
    assert!(list.begin(&[0], false).is_none());
    assert!(list.begin(&[99], false).is_none());

    let map = plan.pointer(2).unwrap();
    assert_eq!(map.type_name(), "uint16_t *");
    assert_eq!(target(map).fields.len(), 1);
    assert_eq!(target(map).fields[0].path, "");
    let hook = plan.pointer(3).unwrap();
    assert_eq!(hook.target(), Pointee::Opaque(Opaque::Function));
    assert_eq!(hook.type_name(), "function *");
    assert_eq!(hook.name_at(0x8000_0001), Some(("_start", 0)));
    assert_eq!(hook.name_at(GEAR_TABLE.into()), Some(("gear_table", 0)));
    assert_eq!(
        hook.name_at(u64::from(GEAR_TABLE) + 9),
        Some(("gear_table", 9))
    );
    assert_eq!(hook.name_at(0x1234), None);
    // One unusable pointer does not affect the others.
    let error = |index: usize| plan.pointers()[index].as_ref().unwrap_err();
    assert_eq!(*error(4), PointerError::NotAPointer);
    assert_eq!(*error(5), PointerError::Unresolved);
}

#[test]
fn reading_the_pointer_does_not_touch_its_target() {
    let plan = plan(&["fault_list"]);
    let mut bench = Bench::demo();
    let result = bench.run(&plan, &[], false, |_, _| {});
    assert_eq!(bench.reads, [(FAULT_LIST, 4)]);
    assert_eq!(result.values, [u64::from(FAULT_MEMORY)]);
    assert_eq!((result.fault, result.object), (None, None));
}

#[test]
fn the_object_is_read_in_whole_values_and_the_pointer_checked_again() {
    let plan = plan(&["fault_list"]);
    let mut bench = Bench::demo();
    let result = bench.run(&plan, &[], true, |_, _| {});
    assert_eq!(
        bench.reads,
        [
            (FAULT_LIST, 4),
            (FAULT_MEMORY, 4),
            (FAULT_MEMORY + 4, 4),
            (FAULT_MEMORY + 8, 4),
            (FAULT_LIST, 4)
        ]
    );
    assert_eq!(
        result.object.unwrap(),
        [
            RawValue::Unsigned(0x100),
            RawValue::Unsigned(1),
            RawValue::Unsigned(1),
            RawValue::Unsigned(5),
            RawValue::Float32Bits(0.5_f32.to_bits()),
            RawValue::Unsigned(u64::from(FAULT_MEMORY) + 12),
        ]
        .map(Some)
    );
}

#[test]
fn every_step_starts_at_the_variable_again() {
    let plan = plan(&["fault_list"]);
    let next = field(target(plan.pointer(0).unwrap()), "next");
    let mut bench = Bench::demo();
    let result = bench.run(&plan, &[next, next], true, |_, _| {});
    let memory = u64::from(FAULT_MEMORY);
    assert_eq!(result.values, [memory, memory + 12, memory + 24]);
    assert_eq!(result.object.unwrap()[0], Some(RawValue::Unsigned(0x102)));
    // The end of the list is known without reading behind it.
    let result = bench.run(&plan, &[next, next, next], true, |_, _| {});
    assert_eq!(result.values.last(), Some(&0));
    assert_eq!(result.fault, Some(PointerFault::Null));
    assert_eq!(result.object, None);

    // The list was changed: nothing of the way before is used.
    bench.put(FAULT_LIST, &(FAULT_MEMORY + 24).to_le_bytes());
    let result = bench.run(&plan, &[next, next], true, |_, _| {});
    assert_eq!(result.values, [memory + 24, 0]);
    assert_eq!(result.fault, Some(PointerFault::Null));
}

#[test]
fn a_pointer_that_changes_during_the_read_gives_no_values() {
    let plan = plan(&["fault_list"]);
    let next = field(target(plan.pointer(0).unwrap()), "next");
    let other = (FAULT_MEMORY + 12).to_le_bytes();
    for (path, object, at) in [
        (&[][..], true, 1),
        (&[][..], true, 4),
        (&[next][..], true, 2),
        (&[next][..], false, 1),
    ] {
        let mut bench = Bench::demo();
        let result = bench.run(&plan, path, object, |read, ecu| {
            if read == at {
                ecu.write(0, FAULT_LIST, &other);
            }
        });
        assert_eq!(result.fault, Some(PointerFault::Changed), "{path:?} {at}");
        assert_eq!(result.object, None);
    }
    // A wrong value behind a changed pointer is not blamed on the ECU.
    let mut bench = Bench::demo();
    let result = bench.run(&plan, &[next], true, |read, ecu| {
        if read == 1 {
            ecu.write(0, FAULT_LIST, &other);
            ecu.write(0, FAULT_MEMORY + 8, &[0xff; 4]);
        }
    });
    assert_eq!(result.fault, Some(PointerFault::Changed));
}

#[test]
fn invalid_values_are_never_read() {
    let plan = plan(&["active_gear"]);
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
        for object in [false, true] {
            let result = bench.run(&plan, &[], object, |_, _| {});
            assert_eq!(result.fault, Some(fault), "{value:#x}");
            assert_eq!(result.values, [u64::from(value)]);
            assert_eq!(bench.reads, [(ACTIVE_GEAR, 4)], "{value:#x}");
        }
    }
    bench.put(ACTIVE_GEAR, &(end - 8).to_le_bytes());
    assert_eq!(bench.run(&plan, &[], true, |_, _| {}).fault, None);
}

#[test]
fn a_function_pointer_is_read_but_not_followed() {
    let plan = plan(&["idle_hook"]);
    let mut bench = Bench::demo();
    bench.put(IDLE_HOOK, &0x8000_0001_u32.to_le_bytes());
    let result = bench.run(&plan, &[], true, |_, _| {});
    assert_eq!(result.values, [0x8000_0001]);
    assert_eq!(result.fault, Some(PointerFault::Opaque(Opaque::Function)));
    assert_eq!(bench.reads.len(), 1);
}

#[test]
fn ranges_translate_program_addresses_into_ecu_addresses() {
    let moved = range(RAM.into(), RAM_LEN, 3, 0x1000);
    let plan = prepare(ELF, &[moved], EPK_CHECK, 8, &[variable("active_gear")]);
    let mut bench = Bench::new(3, 0x1000, RAM_LEN as usize, 8);
    // The pointer holds the address the program uses.
    bench.put(0x1000 + 0xf8, &(GEAR_TABLE + 16).to_le_bytes());
    bench.put(0x1000 + 0xd8, &2.2_f32.to_le_bytes());
    let result = bench.run(&plan, &[], true, |_, _| {});
    assert_eq!(bench.reads[1].0, 0x1000 + 0xd8);
    assert_eq!(
        result.object.unwrap()[0],
        Some(RawValue::Float32Bits(2.2_f32.to_bits()))
    );
    // The variable itself must be inside a range too.
    let part = range(RAM.into(), 0xf8, 0, RAM);
    let plan = prepare(ELF, &[part], EPK_CHECK, 8, &[variable("active_gear")]);
    assert_eq!(
        *plan.pointers()[0].as_ref().unwrap_err(),
        PointerError::NotMapped
    );
}

#[test]
fn reading_needs_the_verified_firmware_and_a_session() {
    let plan = plan(&["fault_list"]);
    let mut bench = Bench::demo();
    let read = plan.pointer(0).unwrap().begin(&[], false).unwrap();
    for wrong in [
        IdentityEvidence::Epk(b"another firmware"),
        IdentityEvidence::UnverifiedAcknowledged,
    ] {
        assert!(plan
            .read_pointer(&mut bench.session, 0, &read, wrong)
            .is_err());
    }
    assert!(plan
        .read_pointer(&mut bench.session, 1, &read, EPK)
        .is_err());
    let mut offline = Session::new(8, 8, Padding::AllowTrailing).unwrap();
    assert!(plan.read_pointer(&mut offline, 0, &read, EPK).is_err());
    // An answer of another length is not a pointer.
    let pointer = plan.pointer(0).unwrap();
    assert!(pointer.accept(&mut read.clone(), &[1, 2, 3]).is_err());
}

#[test]
fn a_plan_holds_a_limited_number_of_pointers() {
    let plan = plan(&["fault_list"; MAX_POINTERS + 1]);
    assert!(plan.pointer(MAX_POINTERS - 1).is_some());
    assert_eq!(
        *plan.pointers()[MAX_POINTERS].as_ref().unwrap_err(),
        PointerError::TooMany
    );
}

/// Firmware of a 64-bit target with one `root` pointer to `ty`.
fn synthetic(
    build: impl FnOnce(&mut Fixture) -> canexus_signal_engine::fixture::TypeId,
) -> Vec<u8> {
    let mut fixture = Fixture::default();
    let ty = build(&mut fixture);
    let pointer = fixture.add(Ty::Pointer(ty));
    let unit = fixture.unit("a.c");
    fixture.variable(unit, "root", pointer, Some(0x1000));
    fixture.elf()
}

fn synthetic_plan(elf: &[u8], max_cto: u8) -> PreparedDaq {
    let all = range(0x1000, 0x1000_0000, 0, 0x1000);
    let identity = DaqIdentity::Unverified;
    prepare(elf, &[all], identity, max_cto, &[variable("root")])
}

#[test]
fn a_pointer_that_needs_two_reads_is_refused() {
    let elf = synthetic(|f| f.base("int", 4, 5));
    let plan = synthetic_plan(&elf, 8);
    assert_eq!(
        *plan.pointers()[0].as_ref().unwrap_err(),
        PointerError::TooLarge(8)
    );
    let plan = synthetic_plan(&elf, 16);
    assert_eq!(plan.pointer(0).unwrap().width(), 8);
}

#[test]
fn nested_values_unions_and_packed_types_keep_their_place() {
    let elf = synthetic(|f| {
        let byte = f.base("u8", 1, 8);
        let word = f.base("u32", 4, 7);
        let words = f.array(word, &[2, 2]);
        let inner = f.record("inner", &[("flag", byte), ("table", words)]);
        let either = f.add(Ty::Union {
            name: None,
            size: 4,
            members: [("raw", word), ("low", byte)]
                .map(|(name, ty)| Member {
                    name: Some(name.into()),
                    ty,
                    offset: 0,
                })
                .into(),
        });
        f.add(Ty::Struct {
            name: Some("outer".into()),
            size: 21,
            members: vec![
                Member {
                    name: None,
                    ty: either,
                    offset: 0,
                },
                Member {
                    name: Some("inner".into()),
                    ty: inner,
                    offset: 4,
                },
            ],
        })
    });
    let plan = synthetic_plan(&elf, 16);
    let object = target(plan.pointer(0).unwrap()).clone();
    let paths: Vec<_> = object.fields.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "raw",
            "low",
            "inner.flag",
            "inner.table[0][0]",
            "inner.table[0][1]",
            "inner.table[1][0]",
            "inner.table[1][1]"
        ]
    );
    // Values at odd offsets prove a packed type: any address is possible.
    assert_eq!((object.alignment, object.truncated), (1, false));
}

#[test]
fn huge_and_deep_types_stay_bounded() {
    let elf = synthetic(|f| {
        let byte = f.base("u8", 1, 8);
        f.array(byte, &[100_000])
    });
    let plan = synthetic_plan(&elf, 16);
    let object = target(plan.pointer(0).unwrap());
    assert_eq!((object.fields.len(), object.truncated), (256, true));
    // Elements without any value must not be visited one by one.
    let elf = synthetic(|f| {
        let empty = f.add(Ty::Struct {
            name: Some("empty".into()),
            size: 1,
            members: Vec::new(),
        });
        f.array(empty, &[u32::MAX.into()])
    });
    let plan = synthetic_plan(&elf, 16);
    let object = target(plan.pointer(0).unwrap());
    assert_eq!((object.fields.len(), object.truncated), (0, true));
    // A long chain of different types ends at a limit.
    let elf = synthetic(|f| {
        let mut ty = f.base("u8", 1, 8);
        for level in 0..100 {
            let pointer = f.add(Ty::Pointer(ty));
            ty = f.record(&format!("s{level}"), &[("next", pointer)]);
        }
        ty
    });
    let plan = synthetic_plan(&elf, 16);
    let pointer: &Arc<PreparedPointer> = plan.pointer(0).unwrap();
    assert_eq!(pointer.objects().len(), 64);
    assert_eq!(
        pointer.objects()[63].fields[0].content,
        Content::Pointer(Pointee::Opaque(Opaque::Limit))
    );
}
