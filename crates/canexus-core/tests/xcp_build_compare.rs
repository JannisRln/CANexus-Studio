//! Independent DWARF wire fixtures for semantic comparison across builds.

use canexus_core::xcp::{
    dwarf::{
        compare::{compare, LayoutError, Limits, Outcome, MAX_NODES},
        Catalog, Limits as ParseLimits,
    },
    metadata::{ResolutionError, Step, SymbolKey},
};

#[derive(Clone, Copy)]
struct Build {
    address: u32,
    encoding: u8,
    member_offset: u8,
    dims: [u8; 2],
    lower: u8,
    order: u8,
    unit: &'static [u8],
    reverse_members: bool,
    extra_type: bool,
    duplicate: bool,
    include_motor: bool,
    bitfield: bool,
    big_endian: bool,
}

impl Default for Build {
    fn default() -> Self {
        Self {
            address: 0x2000,
            encoding: 7,
            member_offset: 4,
            dims: [2, 3],
            lower: 0,
            order: 0,
            unit: b"motor.c",
            reverse_members: false,
            extra_type: false,
            duplicate: false,
            include_motor: true,
            bitfield: false,
            big_endian: false,
        }
    }
}

fn put(out: &mut [u8], at: usize, value: u64, width: usize, big: bool) {
    let encoded = if big {
        value.to_be_bytes()
    } else {
        value.to_le_bytes()
    };
    let source = if big {
        &encoded[8 - width..]
    } else {
        &encoded[..width]
    };
    out[at..at + width].copy_from_slice(source);
}

fn push(out: &mut Vec<u8>, value: u64, width: usize, big: bool) {
    let at = out.len();
    out.resize(at + width, 0);
    put(out, at, value, width, big);
}

fn string(out: &mut Vec<u8>, text: &[u8]) {
    out.extend_from_slice(text);
    out.push(0);
}

fn variable(out: &mut Vec<u8>, name: &[u8], ty: u64, address: u32, big: bool) {
    out.push(5);
    string(out, name);
    push(out, ty, 4, big);
    out.extend_from_slice(&[5, 3]); // DW_OP_addr
    push(out, u64::from(address), 4, big);
}

fn firmware(config: Build) -> Vec<u8> {
    let big = config.big_endian;
    let abbreviations = [
        1, 0x11, 1, 3, 8, 0x13, 5, 0, 0, // CU name and language
        2, 0x24, 0, 3, 8, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // base type
        3, 0x13, 1, 3, 8, 0x0b, 0x0b, 0, 0, // struct
        4, 0x0d, 0, 3, 8, 0x49, 0x13, 0x38, 0x0f, 0, 0, // member
        5, 0x34, 0, 3, 8, 0x49, 0x13, 2, 0x18, 0, 0, // variable
        6, 0x01, 1, 0x49, 0x13, 0x0b, 0x0b, 0x09, 0x0b, 0, 0, // array
        7, 0x21, 0, 0x37, 0x0f, 0x22, 0x0f, 0, 0, // count/lower
        8, 0x16, 0, 3, 8, 0x49, 0x13, 0, 0, // typedef
        9, 0x0f, 0, 0x49, 0x13, 0, 0, // pointer
        10, 0x0d, 0, 3, 8, 0x49, 0x13, 0x0d, 0x0b, 0x6b, 0x0b, 0, 0, // bitfield
        11, 0x26, 0, 0x49, 0x13, 0, 0, // const qualifier
        0,
    ];
    let mut info = vec![0; 11];
    put(&mut info, 4, 4, 2, big);
    info[10] = 4;
    info.push(1);
    string(&mut info, config.unit);
    push(&mut info, 2, 2, big);
    if config.extra_type {
        // Shift every following DIE offset without changing selected types.
        info.push(2);
        string(&mut info, b"unrelated");
        info.extend_from_slice(&[1, 7]);
    }
    let base = info.len() as u64;
    info.push(2);
    string(&mut info, b"word");
    info.extend_from_slice(&[4, config.encoding]);
    let alias = info.len() as u64;
    info.push(8);
    string(
        &mut info,
        if config.extra_type {
            b"RenamedAlias"
        } else {
            b"WordAlias"
        },
    );
    push(&mut info, base, 4, big);
    let structure = info.len() as u64;
    info.push(3);
    string(&mut info, b"Motor");
    info.push(16);
    let mut members = [
        (&b"speed"[..], config.member_offset),
        (&b"counter"[..], 12),
    ];
    if config.reverse_members {
        members.reverse();
    }
    for (name, offset) in members {
        info.push(4);
        string(&mut info, name);
        push(&mut info, alias, 4, big);
        info.push(offset);
    }
    if config.bitfield {
        info.push(10);
        string(&mut info, b"flags");
        push(&mut info, base, 4, big);
        info.extend_from_slice(&[3, 64]);
    }
    info.push(0);
    let array = info.len() as u64;
    info.push(6);
    push(&mut info, alias, 4, big);
    info.extend_from_slice(&[
        config.dims[0] * config.dims[1] * 4,
        config.order,
    ]);
    for count in config.dims {
        info.extend_from_slice(&[7, count, config.lower]);
    }
    info.push(0);
    let pointer = info.len() as u64;
    info.push(9);
    push(&mut info, structure, 4, big);
    let constant = info.len() as u64;
    info.push(11);
    push(&mut info, alias, 4, big);
    if config.include_motor {
        variable(&mut info, b"motor", structure, config.address, big);
    }
    if config.duplicate {
        variable(&mut info, b"motor", structure, config.address + 64, big);
    }
    for (name, ty, offset) in [
        (&b"value"[..], alias, 16),
        (&b"table"[..], array, 24),
        (&b"active"[..], pointer, 64),
        (&b"constant"[..], constant, 72),
    ] {
        variable(&mut info, name, ty, config.address + offset, big);
    }
    info.push(5);
    string(&mut info, b"dynamic");
    push(&mut info, base, 4, big);
    info.extend_from_slice(&[1, 0x50, 0]); // DW_OP_reg0, CU end
    let length = info.len() as u64 - 4;
    put(&mut info, 0, length, 4, big);

    let mut bytes = vec![0; 52 + 4 * 40];
    bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    bytes[5] = if big { 2 } else { 1 };
    put(&mut bytes, 16, 2, 2, big);
    put(&mut bytes, 20, 1, 4, big);
    put(&mut bytes, 32, 52, 4, big);
    put(&mut bytes, 40, 52, 2, big);
    put(&mut bytes, 42, 32, 2, big);
    put(&mut bytes, 46, 40, 2, big);
    put(&mut bytes, 48, 4, 2, big);
    put(&mut bytes, 50, 1, 2, big);
    let names = b"\0.shstrtab\0.debug_info\0.debug_abbrev\0";
    for (index, name, kind, section) in [
        (1, 1, 3, &names[..]),
        (2, 11, 1, &info[..]),
        (3, 23, 1, &abbreviations[..]),
    ] {
        let start = bytes.len() as u64;
        let at = 52 + index * 40;
        put(&mut bytes, at, name, 4, big);
        put(&mut bytes, at + 4, kind, 4, big);
        put(&mut bytes, at + 16, start, 4, big);
        put(&mut bytes, at + 20, section.len() as u64, 4, big);
        bytes.extend_from_slice(section);
    }
    bytes
}

fn key(root: &str) -> SymbolKey {
    SymbolKey {
        root: root.into(),
        unit: None,
        scope: None,
        steps: Vec::new(),
    }
}

fn compare_builds(
    left: Build,
    right: Build,
    key: &SymbolKey,
    limits: Limits,
) -> canexus_core::xcp::dwarf::compare::Comparison {
    let left = firmware(left);
    let right = firmware(right);
    let a = Catalog::parse(&left, ParseLimits::default()).unwrap();
    let b = Catalog::parse(&right, ParseLimits::default()).unwrap();
    compare(&a, &b, key, limits)
}

#[test]
fn relocation_is_not_confused_with_die_offset_or_debug_member_order() {
    let original = Build::default();
    let rebuilt = Build {
        address: 0x4000,
        extra_type: true,
        reverse_members: true,
        ..original
    };
    for root in ["motor", "value", "table", "constant"] {
        let result = compare_builds(original, rebuilt, &key(root), Limits::default());
        assert_eq!(result.outcome, Outcome::AddressOnly, "{root}: {result:?}");
        let a = result.before.unwrap();
        let b = result.after.unwrap();
        assert_eq!(b.address_candidate - a.address_candidate, 0x2000);
        assert_eq!(a.root_offset(), b.root_offset());
    }
    let same_address = Build {
        address: original.address,
        ..rebuilt
    };
    assert_eq!(
        compare_builds(original, same_address, &key("motor"), Limits::default()).outcome,
        Outcome::Unchanged
    );
}

#[test]
fn signedness_byte_order_and_nested_member_representation_changes_are_detected() {
    let a = Build::default();
    let signed = Build {
        encoding: 5,
        ..a
    };
    for root in ["value", "motor", "table"] {
        assert_eq!(
            compare_builds(a, signed, &key(root), Limits::default()).outcome,
            Outcome::TypeOrLayoutChanged
        );
    }
    let big = Build {
        big_endian: true,
        ..a
    };
    assert_eq!(
        compare_builds(a, big, &key("value"), Limits::default()).outcome,
        Outcome::TypeOrLayoutChanged
    );
}

#[test]
fn a_moved_member_is_not_an_address_only_change_even_with_equal_selected_addresses() {
    let a = Build::default();
    let b = Build {
        address: 0x1ffc,
        member_offset: 8,
        ..a
    };
    let mut speed = key("motor");
    speed.steps.push(Step::Member {
        name: "speed".into(),
    });
    let result = compare_builds(a, b, &speed, Limits::default());
    assert_eq!(result.outcome, Outcome::TypeOrLayoutChanged);
    let before = result.before.unwrap();
    let after = result.after.unwrap();
    assert_eq!(before.address_candidate, after.address_candidate);
    assert_eq!((before.root_offset(), after.root_offset()), (4, 8));
    assert_eq!(
        compare_builds(a, b, &key("motor"), Limits::default()).outcome,
        Outcome::TypeOrLayoutChanged
    );
}

#[test]
fn same_size_arrays_with_different_dimensions_bounds_or_order_are_changed() {
    let a = Build::default();
    for b in [
        Build { dims: [3, 2], ..a },
        Build { lower: 1, ..a },
        Build { order: 1, ..a },
    ] {
        let result = compare_builds(a, b, &key("table"), Limits::default());
        assert_eq!(result.outcome, Outcome::TypeOrLayoutChanged);
        assert_eq!(
            result.before.unwrap().byte_size,
            result.after.unwrap().byte_size
        );
    }
}

#[test]
fn missing_ambiguous_and_dynamic_symbols_retain_independent_errors() {
    let a = Build::default();
    for (b, error) in [
        (
            Build {
                include_motor: false,
                ..a
            },
            ResolutionError::MissingVariable,
        ),
        (
            Build {
                duplicate: true,
                ..a
            },
            ResolutionError::AmbiguousVariable,
        ),
    ] {
        let result = compare_builds(a, b, &key("motor"), Limits::default());
        assert_eq!(result.outcome, Outcome::Unresolved);
        assert!(result.before.is_ok());
        assert_eq!(result.after, Err(error));
    }
    let result = compare_builds(a, a, &key("dynamic"), Limits::default());
    assert_eq!(result.outcome, Outcome::Unresolved);
    assert_eq!(result.before, Err(ResolutionError::UnavailableLocation));
    assert_eq!(result.after, Err(ResolutionError::UnavailableLocation));
}

#[test]
fn identical_names_in_different_compilation_units_are_not_equivalent() {
    let a = Build::default();
    let b = Build {
        unit: b"other.c",
        ..a
    };
    assert_eq!(
        compare_builds(a, b, &key("motor"), Limits::default()).outcome,
        Outcome::ContextChanged
    );
    let mut qualified = key("motor");
    qualified.unit = Some("motor.c".into());
    let result = compare_builds(a, b, &qualified, Limits::default());
    assert_eq!(result.outcome, Outcome::Unresolved);
    assert_eq!(result.after, Err(ResolutionError::MissingVariable));
}

#[test]
fn unsupported_types_and_invalid_budgets_are_never_reported_as_equal() {
    let a = Build::default();
    let bitfield = Build {
        bitfield: true,
        ..a
    };
    assert_eq!(
        compare_builds(a, bitfield, &key("motor"), Limits::default()).outcome,
        Outcome::Indeterminate {
            before: None,
            after: Some(LayoutError::Unsupported),
        }
    );
    assert_eq!(
        compare_builds(a, a, &key("active"), Limits::default()).outcome,
        Outcome::Indeterminate {
            before: Some(LayoutError::Unsupported),
            after: Some(LayoutError::Unsupported),
        }
    );
    for limits in [
        Limits {
            max_nodes: 1,
            max_depth: 32,
        },
        Limits {
            max_nodes: 100,
            max_depth: 0,
        },
    ] {
        assert_eq!(
            compare_builds(a, a, &key("motor"), limits).outcome,
            Outcome::Indeterminate {
                before: Some(LayoutError::LimitExceeded),
                after: Some(LayoutError::LimitExceeded),
            }
        );
    }
    assert_eq!(
        compare_builds(
            a,
            a,
            &key("motor"),
            Limits {
                max_nodes: MAX_NODES + 1,
                max_depth: 32,
            },
        )
        .outcome,
        Outcome::Indeterminate {
            before: Some(LayoutError::InvalidBudget),
            after: Some(LayoutError::InvalidBudget),
        }
    );
}
