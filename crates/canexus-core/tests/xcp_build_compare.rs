//! Independent DWARF wire fixtures for semantic comparison across builds.

use canexus_core::xcp::{
    dwarf::{
        compare::{
            catalog::{Change, Diff, DiffError, DiffLimits, Unkeyed},
            compare, LayoutError, Limits, Outcome, MAX_NODES,
        },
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
    extra_variable: Option<&'static [u8]>,
    extra_scope: Option<&'static [u8]>,
    bitfield: bool,
    bit_offset: u8,
    bit_width: u8,
    legacy_bitfield: bool,
    enum_value: u8,
    enum_encoding: u8,
    enum_missing_base: bool,
    recursive: bool,
    by_value_cycle: bool,
    missing_pointee: bool,
    volatile_value: bool,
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
            extra_variable: None,
            extra_scope: None,
            bitfield: false,
            bit_offset: 64,
            bit_width: 3,
            legacy_bitfield: false,
            enum_value: 2,
            enum_encoding: 5,
            enum_missing_base: false,
            recursive: false,
            by_value_cycle: false,
            missing_pointee: false,
            volatile_value: false,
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
        12, 0x04, 1, 3, 8, 0x0b, 0x0b, 0x49, 0x13, 0, 0, // explicit enum base
        13, 0x28, 0, 3, 8, 0x1c, 0x0d, 0, 0, // signed enumerator
        14, 0x04, 1, 3, 8, 0x0b, 0x0b, 0, 0, // enum missing base
        15, 0x0d, 0, 3, 8, 0x49, 0x13, 0x0d, 0x0b, 0x0c, 0x0b, 0, 0, // legacy bit offset
        16, 0x0f, 0, 0, 0, // missing pointee
        17, 0x35, 0, 0x49, 0x13, 0, 0, // volatile
        18, 0x39, 1, 3, 8, 0, 0, // namespace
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
    let mut members = [(&b"speed"[..], config.member_offset), (&b"counter"[..], 12)];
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
        info.push(if config.legacy_bitfield { 15 } else { 10 });
        string(&mut info, b"flags");
        push(&mut info, base, 4, big);
        info.extend_from_slice(&[config.bit_width, config.bit_offset]);
    }
    let next_ref = if config.recursive || config.by_value_cycle {
        info.push(4);
        string(&mut info, b"next");
        let at = info.len();
        push(&mut info, structure, 4, big);
        info.push(0);
        Some(at)
    } else {
        None
    };
    info.push(0);
    let array = info.len() as u64;
    info.push(6);
    push(&mut info, alias, 4, big);
    info.extend_from_slice(&[config.dims[0] * config.dims[1] * 4, config.order]);
    for count in config.dims {
        info.extend_from_slice(&[7, count, config.lower]);
    }
    info.push(0);
    let pointer = info.len() as u64;
    if config.missing_pointee {
        info.push(16);
    } else {
        info.push(9);
        push(&mut info, structure, 4, big);
    }
    if let Some(at) = next_ref {
        if !config.by_value_cycle {
            put(&mut info, at, pointer, 4, big);
        }
    }
    let enum_base = info.len() as u64;
    info.push(2);
    string(&mut info, b"enum_word");
    info.extend_from_slice(&[4, config.enum_encoding]);
    let enumeration = info.len() as u64;
    info.push(if config.enum_missing_base { 14 } else { 12 });
    string(&mut info, b"Mode");
    info.push(4);
    if !config.enum_missing_base {
        push(&mut info, enum_base, 4, big);
    }
    let mut values = [
        (b"Fault".as_slice(), 0x7f),
        (b"Run".as_slice(), config.enum_value),
    ];
    if config.reverse_members {
        values.reverse();
    }
    for (name, value) in values {
        info.push(13);
        string(&mut info, name);
        info.push(value);
    }
    info.push(0);
    let volatile = info.len() as u64;
    info.push(17);
    push(&mut info, alias, 4, big);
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
        (
            &b"value"[..],
            if config.volatile_value {
                volatile
            } else {
                alias
            },
            16,
        ),
        (&b"table"[..], array, 24),
        (&b"active"[..], pointer, 64),
        (&b"constant"[..], constant, 72),
        (&b"mode"[..], enumeration, 80),
    ] {
        variable(&mut info, name, ty, config.address + offset, big);
    }
    info.push(5);
    string(&mut info, b"dynamic");
    push(&mut info, base, 4, big);
    info.extend_from_slice(&[1, 0x50]); // DW_OP_reg0
    if let Some(name) = config.extra_variable {
        if let Some(scope) = config.extra_scope {
            info.push(18);
            string(&mut info, scope);
        }
        variable(&mut info, name, alias, config.address + 96, big);
        if config.extra_scope.is_some() {
            info.push(0);
        }
    }
    info.push(0); // CU end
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
    let signed = Build { encoding: 5, ..a };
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
        legacy_bitfield: true,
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
        compare_builds(
            Build {
                missing_pointee: true,
                ..a
            },
            Build {
                missing_pointee: true,
                ..a
            },
            &key("active"),
            Limits::default(),
        )
        .outcome,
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

#[test]
fn explicit_enum_values_and_representation_are_compared_semantically() {
    let a = Build::default();
    let relocated = Build {
        address: 0x4000,
        extra_type: true,
        reverse_members: true,
        ..a
    };
    assert_eq!(
        compare_builds(a, relocated, &key("mode"), Limits::default()).outcome,
        Outcome::AddressOnly
    );
    let changed = Build { enum_value: 3, ..a };
    assert_eq!(
        compare_builds(a, changed, &key("mode"), Limits::default()).outcome,
        Outcome::TypeOrLayoutChanged
    );
    let missing = Build {
        enum_missing_base: true,
        ..a
    };
    assert_eq!(
        compare_builds(a, missing, &key("mode"), Limits::default()).outcome,
        Outcome::Indeterminate {
            before: None,
            after: Some(LayoutError::Unsupported),
        }
    );
    // The fixture contains -1, invalid for this explicitly unsigned base.
    let invalid = Build {
        enum_encoding: 7,
        ..a
    };
    assert_eq!(
        compare_builds(a, invalid, &key("mode"), Limits::default()).outcome,
        Outcome::Indeterminate {
            before: None,
            after: Some(LayoutError::InvalidLayout),
        }
    );
}

#[test]
fn modern_bitfields_compare_offsets_and_widths() {
    let a = Build {
        bitfield: true,
        ..Build::default()
    };
    let relocated = Build {
        address: 0x4000,
        extra_type: true,
        ..a
    };
    assert_eq!(
        compare_builds(a, relocated, &key("motor"), Limits::default()).outcome,
        Outcome::AddressOnly
    );
    for b in [
        Build {
            bit_offset: 65,
            ..a
        },
        Build { bit_width: 4, ..a },
    ] {
        assert_eq!(
            compare_builds(a, b, &key("motor"), Limits::default()).outcome,
            Outcome::TypeOrLayoutChanged
        );
    }
    for b in [
        Build {
            bit_offset: 127,
            ..a
        },
        Build { bit_width: 0, ..a },
        Build { bit_width: 33, ..a },
    ] {
        assert_eq!(
            compare_builds(a, b, &key("motor"), Limits::default()).outcome,
            Outcome::Indeterminate {
                before: None,
                after: Some(LayoutError::InvalidLayout),
            }
        );
    }
    let mut flags = key("motor");
    flags.steps.push(Step::Member {
        name: "flags".into(),
    });
    // The same holds for a selected bitfield.
    for (b, outcome) in [
        (a, Outcome::Unchanged),
        (relocated, Outcome::AddressOnly),
        (
            Build {
                bit_offset: 65,
                ..a
            },
            Outcome::TypeOrLayoutChanged,
        ),
        (Build { bit_width: 4, ..a }, Outcome::TypeOrLayoutChanged),
        (Build { bit_width: 33, ..a }, Outcome::Unresolved),
    ] {
        assert_eq!(
            compare_builds(a, b, &flags, Limits::default()).outcome,
            outcome
        );
    }
}

#[test]
fn recursive_pointer_graphs_are_structurally_compared_without_dereferencing() {
    let a = Build {
        recursive: true,
        ..Build::default()
    };
    let b = Build {
        address: 0x4000,
        extra_type: true,
        reverse_members: true,
        ..a
    };
    for root in ["motor", "active"] {
        assert_eq!(
            compare_builds(a, b, &key(root), Limits::default()).outcome,
            Outcome::AddressOnly
        );
        let changed = Build {
            member_offset: 8,
            ..a
        };
        assert_eq!(
            compare_builds(a, changed, &key(root), Limits::default()).outcome,
            Outcome::TypeOrLayoutChanged
        );
    }
    let invalid = Build {
        by_value_cycle: true,
        ..a
    };
    assert_eq!(
        compare_builds(a, invalid, &key("motor"), Limits::default()).outcome,
        Outcome::Indeterminate {
            before: None,
            after: Some(LayoutError::InvalidLayout),
        }
    );
    let mut implicit_deref = key("active");
    implicit_deref.steps.push(Step::Member {
        name: "speed".into(),
    });
    assert_eq!(
        compare_builds(a, b, &implicit_deref, Limits::default()).outcome,
        Outcome::Unresolved
    );
}

#[test]
fn selected_type_qualifiers_are_not_discarded_by_comparison() {
    let a = Build::default();
    let b = Build {
        volatile_value: true,
        ..a
    };
    assert_eq!(
        compare_builds(a, b, &key("value"), Limits::default()).outcome,
        Outcome::TypeOrLayoutChanged
    );
    assert_eq!(
        compare_builds(b, b, &key("value"), Limits::default()).outcome,
        Outcome::Unchanged
    );
}

#[test]
fn catalog_diff_streams_added_removed_changed_ambiguous_and_unresolved_keys() {
    let a = firmware(Build {
        extra_variable: Some(b"old"),
        ..Build::default()
    });
    let b = firmware(Build {
        address: 0x4000,
        extra_variable: Some(b"new"),
        duplicate: true,
        enum_value: 3,
        ..Build::default()
    });
    let a = Catalog::parse(&a, ParseLimits::default()).unwrap();
    let b = Catalog::parse(&b, ParseLimits::default()).unwrap();
    let diff = Diff::new(&a, &b, DiffLimits::default()).unwrap();
    assert_eq!(diff.unkeyed(), Unkeyed::default());
    let rows: Vec<_> = diff.collect();
    assert_eq!(rows.len(), 9);
    assert!(rows.windows(2).all(|pair| pair[0].key < pair[1].key));
    for (name, change, counts) in [
        (
            b"active".as_slice(),
            Change::Compared(Outcome::AddressOnly),
            (1, 1),
        ),
        (
            b"dynamic".as_slice(),
            Change::Compared(Outcome::Unresolved),
            (1, 1),
        ),
        (
            b"mode".as_slice(),
            Change::Compared(Outcome::TypeOrLayoutChanged),
            (1, 1),
        ),
        (b"motor".as_slice(), Change::Ambiguous, (1, 2)),
        (b"new".as_slice(), Change::Added, (0, 1)),
        (b"old".as_slice(), Change::Removed, (1, 0)),
    ] {
        let row = rows.iter().find(|row| row.key.root == name).unwrap();
        assert_eq!(row.change, change, "{row:?}");
        assert_eq!((row.before_count, row.after_count), counts);
        assert_eq!(
            row.comparison.is_some(),
            matches!(change, Change::Compared(_))
        );
    }
    let dynamic = rows.iter().find(|row| row.key.root == b"dynamic").unwrap();
    assert_eq!(
        dynamic.comparison.unwrap().before,
        Err(ResolutionError::UnavailableLocation)
    );
}

#[test]
fn catalog_diff_preserves_raw_names_and_exact_named_scope() {
    let a = firmware(Build {
        extra_variable: Some(b"\xffraw"),
        extra_scope: Some(b"control"),
        ..Build::default()
    });
    let b = firmware(Build {
        extra_variable: Some(b"\xffraw"),
        extra_scope: Some(b"other"),
        ..Build::default()
    });
    let a = Catalog::parse(&a, ParseLimits::default()).unwrap();
    let b = Catalog::parse(&b, ParseLimits::default()).unwrap();
    let rows: Vec<_> = Diff::new(&a, &b, DiffLimits::default()).unwrap().collect();
    let raw: Vec<_> = rows
        .iter()
        .filter(|row| row.key.root == b"\xffraw")
        .collect();
    assert_eq!(raw.len(), 2);
    assert_eq!(raw[0].key.scope, vec![b"control".as_slice()]);
    assert_eq!(raw[0].change, Change::Removed);
    assert_eq!(raw[1].key.scope, vec![b"other".as_slice()]);
    assert_eq!(raw[1].change, Change::Added);
    let same: Vec<_> = Diff::new(&a, &a, DiffLimits::default()).unwrap().collect();
    assert_eq!(
        same.iter()
            .find(|row| row.key.root == b"\xffraw")
            .unwrap()
            .change,
        Change::Compared(Outcome::Unchanged)
    );
}

#[test]
fn catalog_diff_reports_unkeyed_and_never_treats_stripped_dwarf_as_removed() {
    let a = firmware(Build {
        extra_variable: Some(b"hidden"),
        extra_scope: Some(b""),
        ..Build::default()
    });
    let b = firmware(Build::default());
    let a = Catalog::parse(&a, ParseLimits::default()).unwrap();
    let b_catalog = Catalog::parse(&b, ParseLimits::default()).unwrap();
    let diff = Diff::new(&a, &b_catalog, DiffLimits::default()).unwrap();
    assert_eq!(
        diff.unkeyed(),
        Unkeyed {
            before: 1,
            after: 0
        }
    );
    assert!(diff.into_iter().all(|row| row.key.root != b"hidden"));
    // Rename .debug_info without disturbing the ELF section table.
    let mut stripped = b;
    let at = stripped
        .windows(b".debug_info".len())
        .position(|w| w == b".debug_info")
        .unwrap();
    stripped[at + 1] = b'x';
    let stripped = Catalog::parse(&stripped, ParseLimits::default()).unwrap();
    assert!(matches!(
        Diff::new(&a, &stripped, DiffLimits::default()),
        Err(DiffError::MissingDwarf {
            before: false,
            after: true
        })
    ));
}

#[test]
fn catalog_diff_bounds_index_and_aggregate_walk_without_silent_truncation() {
    let bytes = firmware(Build {
        extra_variable: Some(b"scoped"),
        extra_scope: Some(b"control"),
        ..Build::default()
    });
    let a = Catalog::parse(&bytes, ParseLimits::default()).unwrap();
    for limits in [
        DiffLimits {
            max_variables: 1,
            ..DiffLimits::default()
        },
        DiffLimits {
            max_scope_parts: 1,
            ..DiffLimits::default()
        },
    ] {
        assert!(matches!(
            Diff::new(&a, &a, limits),
            Err(DiffError::LimitExceeded)
        ));
    }
    let mut diff = Diff::new(
        &a,
        &a,
        DiffLimits {
            max_layout_work: 1,
            ..DiffLimits::default()
        },
    )
    .unwrap();
    let first = diff.next().unwrap();
    assert!(matches!(
        first.change,
        Change::Compared(Outcome::Indeterminate { .. })
    ));
    assert_eq!(diff.remaining_layout_work(), 0);
    let rest: Vec<_> = diff.collect();
    assert_eq!(rest.len(), 7);
    for row in rest {
        assert!(matches!(
            row.change,
            Change::Compared(Outcome::Indeterminate { .. })
        ));
        assert!(row.comparison.is_none());
    }
}
