//! Independent wire fixtures for canonical target types (no host ABI oracle).

use canexus_firmware_debug::dwarf::{Catalog, Fact, Limits};
use canexus_firmware_debug::selector::{Step, SymbolKey};
use canexus_firmware_debug::types::{
    IntegerValue, LayoutError, MemberStorage, TypeGraph, TypeShape,
};

fn push(out: &mut Vec<u8>, value: u64, width: usize, big: bool) {
    let encoded = if big {
        value.to_be_bytes()
    } else {
        value.to_le_bytes()
    };
    if big {
        out.extend_from_slice(&encoded[8 - width..]);
    } else {
        out.extend_from_slice(&encoded[..width]);
    }
}

fn put(out: &mut [u8], at: usize, value: u64, width: usize, big: bool) {
    let mut encoded = Vec::new();
    push(&mut encoded, value, width, big);
    out[at..at + width].copy_from_slice(&encoded);
}

fn string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(value);
    out.push(0);
}

fn abbrev(out: &mut Vec<u8>, code: u8, tag: u8, children: bool, attrs: &[(u8, u8)]) {
    out.extend_from_slice(&[code, tag, u8::from(children)]);
    for &(attr, form) in attrs {
        out.extend_from_slice(&[attr, form]);
    }
    out.extend_from_slice(&[0, 0]);
}

fn elf(info: &[u8], ab: &[u8], wide: bool, big: bool, file_type: u16) -> Vec<u8> {
    let header = if wide { 64 } else { 52 };
    let stride = if wide { 64 } else { 40 };
    let names = b"\0.shstrtab\0.debug_info\0.debug_abbrev\0";
    let mut bytes = vec![0; header + stride * 4];
    bytes[..4].copy_from_slice(b"\x7fELF");
    bytes[4] = if wide { 2 } else { 1 };
    bytes[5] = if big { 2 } else { 1 };
    bytes[6] = 1;
    put(&mut bytes, 16, u64::from(file_type), 2, big);
    put(&mut bytes, 20, 1, 4, big);
    let (shoff, ehsize, phentsize, shentsize, shnum, shstrndx, width) = if wide {
        (40, 52, 54, 58, 60, 62, 8)
    } else {
        (32, 40, 42, 46, 48, 50, 4)
    };
    put(&mut bytes, shoff, header as u64, width, big);
    put(&mut bytes, ehsize, header as u64, 2, big);
    put(&mut bytes, phentsize, if wide { 56 } else { 32 }, 2, big);
    put(&mut bytes, shentsize, stride as u64, 2, big);
    put(&mut bytes, shnum, 4, 2, big);
    put(&mut bytes, shstrndx, 1, 2, big);
    for (index, name, kind, section) in [(1, 1, 3, &names[..]), (2, 11, 1, info), (3, 23, 1, ab)] {
        let start = bytes.len() as u64;
        let at = header + stride * index;
        put(&mut bytes, at, name, 4, big);
        put(&mut bytes, at + 4, kind, 4, big);
        let (offset, size) = if wide { (24, 32) } else { (16, 20) };
        put(&mut bytes, at + offset, start, width, big);
        put(&mut bytes, at + size, section.len() as u64, width, big);
        bytes.extend_from_slice(section);
    }
    bytes
}

fn type_fixture(version: u16, big: bool) -> Vec<u8> {
    let mut ab = Vec::new();
    abbrev(&mut ab, 1, 0x11, true, &[(0x25, 8)]);
    abbrev(
        &mut ab,
        2,
        0x24,
        false,
        &[(3, 8), (0x0b, 0x0b), (0x3e, 0x0b)],
    );
    abbrev(
        &mut ab,
        3,
        0x04,
        true,
        &[(3, 8), (0x0b, 0x0b), (0x49, 0x13)],
    );
    abbrev(&mut ab, 4, 0x28, false, &[(3, 8), (0x1c, 0x0b)]);
    abbrev(&mut ab, 5, 0x28, false, &[(3, 8), (0x1c, 0x07)]);
    abbrev(&mut ab, 6, 0x13, true, &[(3, 8), (0x0b, 0x0b)]);
    abbrev(
        &mut ab,
        7,
        0x0d,
        false,
        &[(3, 8), (0x49, 0x13), (0x0d, 0x0b), (0x6b, 0x0b)],
    );
    abbrev(
        &mut ab,
        8,
        0x0d,
        false,
        &[
            (3, 8),
            (0x49, 0x13),
            (0x0b, 0x0b),
            (0x0d, 0x0b),
            (0x0c, 0x0b),
            (0x38, 0x0a),
        ],
    );
    abbrev(&mut ab, 9, 0x04, true, &[(3, 8), (0x0b, 0x0b)]);
    abbrev(
        &mut ab,
        10,
        0x04,
        true,
        &[(3, 8), (0x0b, 0x0b), (0x49, 0x13), (0x3e, 0x0b)],
    );
    abbrev(
        &mut ab,
        11,
        0x34,
        false,
        &[
            (3, 8),
            (0x49, 0x13),
            (2, if version >= 4 { 0x18 } else { 0x0a }),
        ],
    );
    ab.push(0);

    let mut info = vec![0; 4];
    push(&mut info, u64::from(version), 2, big);
    if version == 5 {
        info.extend_from_slice(&[1, 4]);
        push(&mut info, 0, 4, big);
    } else {
        push(&mut info, 0, 4, big);
        info.push(4);
    }
    info.push(1);
    string(&mut info, b"Independent fixture compiler");
    let mut base = |name: &[u8], size: u8, encoding: u8| {
        let id = info.len() as u64;
        info.push(2);
        string(&mut info, name);
        info.extend_from_slice(&[size, encoding]);
        id
    };
    let i8_id = base(b"int8", 1, 5);
    let i16_id = base(b"int16", 2, 5);
    let u16_id = base(b"uint16", 2, 7);
    let u64_id = base(b"uint64", 8, 7);
    info.push(3);
    string(&mut info, b"Mode");
    info.push(1);
    push(&mut info, i8_id, 4, big);
    for name in [b"Fault".as_slice(), b"Alias".as_slice()] {
        info.push(4);
        string(&mut info, name);
        info.push(0xfe);
    }
    info.push(0);
    info.push(3);
    string(&mut info, b"Wide");
    info.push(8);
    push(&mut info, u64_id, 4, big);
    info.push(5);
    string(&mut info, b"Max");
    push(&mut info, u64::MAX, 8, big);
    info.push(0);
    info.push(9);
    string(&mut info, b"Unknown");
    info.push(1);
    info.push(4);
    string(&mut info, b"Value");
    info.push(1);
    info.push(0);
    info.push(10);
    string(&mut info, b"Conflict");
    info.push(1);
    push(&mut info, i8_id, 4, big);
    info.extend_from_slice(&[7, 0]); // conflicts with signed underlying type
    let flags_id = info.len() as u64;
    info.push(6);
    string(&mut info, b"Flags");
    info.push(4);
    if version >= 4 {
        info.push(7);
        string(&mut info, b"cross");
        push(&mut info, u16_id, 4, big);
        info.extend_from_slice(&[5, 6]);
        info.push(7);
        string(&mut info, b"outside");
        push(&mut info, u16_id, 4, big);
        info.extend_from_slice(&[5, 30]);
    }
    info.push(8);
    string(&mut info, b"legacy");
    push(&mut info, i16_id, 4, big);
    info.extend_from_slice(&[2, 5, 3, 2, 0x23, 2]);
    info.push(0);
    info.push(11);
    string(&mut info, b"flags");
    push(&mut info, flags_id, 4, big);
    info.extend_from_slice(&[5, 3]);
    push(&mut info, 0x2000, 4, big);
    info.push(0);
    let length = info.len() as u64 - 4;
    put(&mut info, 0, length, 4, big);
    let mut bytes = elf(&info, &ab, false, big, 2);
    put(&mut bytes, 18, 44, 2, big);
    put(&mut bytes, 36, 0x1234, 4, big);
    bytes
}

#[test]
fn raw_dwarf_forms_drive_enum_and_bitfield_decoding() {
    for version in [2, 3, 4, 5] {
        for big in [false, true] {
            let bytes = type_fixture(version, big);
            let catalog = Catalog::parse(&bytes, Limits::default()).unwrap();
            let graph = TypeGraph::new(&catalog);
            let id = |name: &[u8]| {
                catalog
                    .nodes()
                    .iter()
                    .find(|node| node.name == Some(name))
                    .unwrap()
                    .id
            };
            let layout = graph.layout(id(b"Mode")).unwrap();
            assert_eq!(layout.compilation_unit.dwarf_version, version);
            assert_eq!(
                layout.compilation_unit.producer,
                Fact::Value(b"Independent fixture compiler".as_slice())
            );
            assert_eq!(layout.compilation_unit.address_size, 4);
            assert_eq!(layout.artifact.machine, 44);
            assert_eq!(layout.artifact.flags, 0x1234);
            assert_eq!(layout.byte_size, 1);
            let TypeShape::Enumeration(mode) = layout.shape else {
                panic!("expected enum");
            };
            let raw = mode.storage.decode(&[0xfe]).unwrap();
            assert_eq!(raw, IntegerValue::Signed(-2));
            assert_eq!(
                mode.labels(raw).collect::<Vec<_>>(),
                vec![b"Fault".as_slice(), b"Alias".as_slice()]
            );
            assert_eq!(mode.labels(IntegerValue::Signed(0)).count(), 0);
            let TypeShape::Enumeration(wide) = graph.layout(id(b"Wide")).unwrap().shape else {
                panic!("expected enum");
            };
            assert_eq!(wide.variants[0].value, IntegerValue::Unsigned(u64::MAX));
            assert_eq!(
                graph.layout(id(b"Unknown")),
                Err(LayoutError::MissingEvidence)
            );
            assert_eq!(graph.layout(id(b"Conflict")), Err(LayoutError::Conflict));
            let flags = id(b"Flags");
            assert_eq!(graph.validate(flags).is_ok(), version < 4);
            assert_eq!(graph.validate(id(b"Mode")), Ok(()));
            let MemberStorage::Bits { layout: legacy, .. } =
                graph.member(flags, b"legacy").unwrap()
            else {
                panic!("expected bitfield");
            };
            assert_eq!(legacy.byte_offset(), if big { 2 } else { 3 });
            assert_eq!(legacy.decode(&[0x1e]), Ok(IntegerValue::Signed(-2)));
            assert!(catalog.member_layout(flags, b"legacy").is_err());
            let selector = SymbolKey {
                root: "flags".into(),
                unit: None,
                scope: None,
                steps: vec![Step::Member {
                    name: "legacy".into(),
                }],
            };
            let resolved = graph.resolve_symbol(&selector).unwrap();
            assert_eq!(
                resolved.address_candidate,
                if big { 0x2002 } else { 0x2003 }
            );
            assert_eq!(resolved.byte_size, 1);
            assert_eq!(resolved.bitfield, Some(legacy));
            assert!(resolved.member.is_some());
            if version >= 4 {
                let MemberStorage::Bits { layout: cross, .. } =
                    graph.member(flags, b"cross").unwrap()
                else {
                    panic!("expected bitfield");
                };
                assert_eq!(cross.byte_offset(), 0);
                assert_eq!(cross.byte_size(), 2);
                assert_eq!(
                    cross.decode(if big { &[0x02, 0xa0] } else { &[0x40, 0x05] }),
                    Ok(IntegerValue::Unsigned(21))
                );
                assert_eq!(
                    graph.member(flags, b"outside"),
                    Err(LayoutError::OutOfRange)
                );
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn compiled_c_memory_oracle_matches_canonical_types() {
    use std::{fs, process::Command};

    let dir = std::env::temp_dir().join(format!("canexus-canonical-types-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("fixture.c");
    let binary = dir.join("fixture.elf");
    fs::write(
        &source,
        r#"
#include <stdint.h>
#include <stddef.h>
#include <stdio.h>
enum Mode { Fault = -2, Idle = 0, Run = 5 };
struct Flags { unsigned int ready:3; signed int error:5; unsigned int state:6; };
struct Packet { uint8_t prefix; enum Mode mode; struct Flags flags; uint16_t grid[2][3]; };
struct Packet packet = {
    .prefix = 0x5a, .mode = Fault,
    .flags = { .ready = 5, .error = -7, .state = 42 },
    .grid = {{1, 2, 3}, {4, 5, 0xabcd}}
};
int main(void) {
    unsigned char *p = (unsigned char *)&packet;
    printf("%zu %zu %zu %zu %zu %llx\n", sizeof packet, sizeof(enum Mode),
        offsetof(struct Packet, mode), offsetof(struct Packet, flags),
        offsetof(struct Packet, grid), (unsigned long long)(uintptr_t)&packet);
    for (size_t i = 0; i < sizeof packet; ++i) printf("%02x", p[i]);
    puts("");
    return 0;
}
"#,
    )
    .unwrap();
    for version in [2, 3, 4, 5] {
        let output = Command::new("cc")
            .args([
                "-std=c11",
                "-g",
                "-fshort-enums",
                "-O0",
                "-fno-pie",
                "-no-pie",
            ])
            .arg(format!("-gdwarf-{version}"))
            .arg(&source)
            .arg("-o")
            .arg(&binary)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = Command::new(&binary).output().unwrap();
        assert!(output.status.success());
        let oracle = String::from_utf8(output.stdout).unwrap();
        let mut lines = oracle.lines();
        let mut facts = lines.next().unwrap().split_whitespace();
        let size = facts.next().unwrap().parse::<u64>().unwrap();
        let enum_size = facts.next().unwrap().parse::<u64>().unwrap();
        let mode_offset = facts.next().unwrap().parse::<u64>().unwrap();
        let flags_offset = facts.next().unwrap().parse::<u64>().unwrap();
        let grid_offset = facts.next().unwrap().parse::<u64>().unwrap();
        let address = u64::from_str_radix(facts.next().unwrap(), 16).unwrap();
        let hex = lines.next().unwrap();
        let memory: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).unwrap())
            .collect();
        let bytes = fs::read(&binary).unwrap();
        let catalog = Catalog::parse(&bytes, Limits::default()).unwrap();
        let graph = TypeGraph::new(&catalog);
        let mut key = SymbolKey {
            root: "packet".into(),
            unit: None,
            scope: Some(vec![]),
            steps: vec![],
        };
        let root = graph.resolve_symbol(&key).unwrap();
        assert_eq!((root.address_candidate, root.byte_size), (address, size));
        assert_eq!(memory.len() as u64, size);
        graph.validate(root.ty.selected).unwrap();

        let member = |name: &str| Step::Member { name: name.into() };
        key.steps = vec![member("mode")];
        let mode = graph.resolve_symbol(&key).unwrap();
        assert_eq!(mode.address_candidate, address + mode_offset);
        assert_eq!(mode.byte_size, enum_size);
        let TypeShape::Enumeration(mode) = mode.ty.shape else {
            panic!("expected enum");
        };
        let raw = mode
            .storage
            .decode(&memory[mode_offset as usize..(mode_offset + enum_size) as usize])
            .unwrap();
        assert_eq!(raw, IntegerValue::Signed(-2));
        assert_eq!(mode.labels(raw).next(), Some(b"Fault".as_slice()));

        key.steps = vec![member("flags")];
        let flags = graph.resolve_symbol(&key).unwrap();
        assert_eq!(flags.address_candidate, address + flags_offset);
        for (name, expected) in [
            ("ready", IntegerValue::Unsigned(5)),
            ("error", IntegerValue::Signed(-7)),
            ("state", IntegerValue::Unsigned(42)),
        ] {
            key.steps = vec![member("flags"), member(name)];
            let field = graph.resolve_symbol(&key).unwrap();
            let start = (field.address_candidate - address) as usize;
            let end = start + field.byte_size as usize;
            assert_eq!(
                field.bitfield.unwrap().decode(&memory[start..end]),
                Ok(expected)
            );
        }
        key.steps = vec![
            member("grid"),
            Step::Element {
                ordinals: vec![1, 2],
            },
        ];
        let grid = graph.resolve_symbol(&key).unwrap();
        assert_eq!(grid.address_candidate, address + grid_offset + 10);
        let TypeShape::Integer(integer) = grid.ty.shape else {
            panic!("expected integer");
        };
        let start = (grid.address_candidate - address) as usize;
        assert_eq!(
            integer.decode(&memory[start..start + 2]),
            Ok(IntegerValue::Unsigned(0xabcd))
        );
    }
    fs::remove_dir_all(&dir).unwrap();
}
