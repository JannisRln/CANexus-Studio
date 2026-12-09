//! Configuration comparison distinguishes candidates from unresolved changes.

use canexus_plugin_canopen::canopen::{
    dictionary::{Address, Value},
    eds::{Description, Format, Limits},
    tools::compare::{rows, Error, Kind, Selected},
    NodeId,
};

const BASE: &str = "[2000]\nParameterName=Position\nDataType=0x10\nAccessType=rw\nDefaultValue=10\nLowLimit=0\nHighLimit=100\n";

fn parse(text: &str, format: Format, node: u8) -> Description {
    Description::parse(
        text.as_bytes(),
        format,
        NodeId::new(node),
        Limits::default(),
    )
    .unwrap()
}

#[test]
fn valid_dcf_override_is_candidate_not_a_live_change() {
    let base = parse(BASE, Format::Eds, 3);
    let target = parse(&format!("{BASE}ParameterValue=42\n"), Format::Dcf, 3);
    let row = rows(&base, &target).unwrap().next().unwrap();
    assert_eq!(row.address, Address::new(0x2000, 0));
    assert_eq!(row.kind, Kind::Candidate);
    assert_eq!(row.base, Some(Selected::Value(Value::Signed(10))));
    assert_eq!(row.target, Some(Selected::Value(Value::Signed(42))));
    assert_eq!(row.base_line, Some(1));
    assert_eq!(row.target_line, Some(1));
}

#[test]
fn changed_access_type_limits_and_communication_are_blocked() {
    let base = parse(BASE, Format::Eds, 3);
    for (text, kind) in [
        (
            BASE.replace("AccessType=rw", "AccessType=ro"),
            Kind::MetadataMismatch,
        ),
        (
            BASE.replace("DataType=0x10", "DataType=3"),
            Kind::MetadataMismatch,
        ),
        (
            BASE.replace("DefaultValue=10", "DefaultValue=101"),
            Kind::Unresolved,
        ),
        (
            BASE.replace("HighLimit=100", "HighLimit=200")
                .replace("DefaultValue=10", "DefaultValue=150"),
            Kind::Unresolved,
        ),
    ] {
        let target = parse(&text, Format::Eds, 3);
        assert_eq!(rows(&base, &target).unwrap().next().unwrap().kind, kind);
    }
    let base = parse(&BASE.replace("[2000]", "[1010]"), Format::Eds, 3);
    let target = parse(
        &BASE
            .replace("[2000]", "[1010]")
            .replace("DefaultValue=10", "DefaultValue=42"),
        Format::Eds,
        3,
    );
    assert_eq!(
        rows(&base, &target).unwrap().next().unwrap().kind,
        Kind::Communication
    );
    let base = parse(
        &BASE.replace("AccessType=rw", "AccessType=ro"),
        Format::Eds,
        3,
    );
    let target = parse(
        &BASE
            .replace("AccessType=rw", "AccessType=ro")
            .replace("DefaultValue=10", "DefaultValue=42"),
        Format::Eds,
        3,
    );
    assert_eq!(
        rows(&base, &target).unwrap().next().unwrap().kind,
        Kind::ReadOnly
    );
}

#[test]
fn merge_walk_is_sorted_and_preserves_added_removed_and_unresolved() {
    let base = parse(
        &format!("{}{}", BASE.replace("[2000]", "[2002]"), BASE),
        Format::Eds,
        3,
    );
    let target = parse(
        &format!(
            "{}{}",
            BASE.replace("[2000]", "[2001]"),
            BASE.replace("DefaultValue=10\n", "")
        ),
        Format::Eds,
        3,
    );
    let result: Vec<_> = rows(&base, &target)
        .unwrap()
        .map(|r| (r.address.index, r.kind))
        .collect();
    assert_eq!(
        result,
        [
            (0x2000, Kind::Unresolved),
            (0x2001, Kind::Added),
            (0x2002, Kind::Removed)
        ]
    );
    assert_eq!(
        rows(&base, &parse(BASE, Format::Eds, 4)).err(),
        Some(Error::NodeMismatch)
    );
    assert_eq!(
        rows(&base, &parse(BASE, Format::Eds, 0)).err(),
        Some(Error::MissingNode)
    );
}

#[test]
fn equal_wire_values_are_not_changes_and_unknown_types_remain_visible() {
    let base = parse(BASE, Format::Eds, 3);
    let target = parse(
        &BASE.replace("DefaultValue=10", "DefaultValue=0xA"),
        Format::Eds,
        3,
    );
    assert_eq!(
        rows(&base, &target).unwrap().next().unwrap().kind,
        Kind::Equal
    );
    let text = BASE.replace("DataType=0x10", "DataType=9");
    let base = parse(&text, Format::Eds, 3);
    assert_eq!(
        rows(&base, &base).unwrap().next().unwrap().kind,
        Kind::Unresolved
    );
}
