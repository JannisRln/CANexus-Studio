//! EDS-backed SDO workflow tests use the same public API as the CLI.

use canexus_plugin_canopen::canopen::{
    dictionary::{Address, Value},
    eds::{Description, Format, Limits, Problem},
    sdo::client,
    tools::{simulate_scalar, Error, Fault},
    NodeId,
};

const EDS: &str = include_str!("fixtures/virtual_canopen.eds");

fn parse(text: &str, format: Format, node: Option<NodeId>) -> Description {
    Description::parse(text.as_bytes(), format, node, Limits::default()).unwrap()
}

fn description() -> Description {
    parse(EDS, Format::Eds, NodeId::new(3))
}

#[test]
fn signed_scalar_write_and_readback_are_typed() {
    let description = description();
    let address = Address::new(0x2000, 0);
    let read = simulate_scalar(&description, address, None, Fault::None).unwrap();
    assert_eq!(read.before, Value::Signed(-2));
    assert_eq!(read.verified, read.before);
    assert_eq!(read.requested, None);
    let write = simulate_scalar(&description, address, Some("100"), Fault::None).unwrap();
    assert_eq!(write.before, Value::Signed(-2));
    assert_eq!(write.requested, Some(Value::Signed(100)));
    assert_eq!(write.verified, Value::Signed(100));
    // Each invocation is a fresh virtual node, not a modified description.
    assert_eq!(description.value(address).unwrap(), Some(Value::Signed(-2)));
}

#[test]
fn segmented_scalar_and_boolean_roundtrip() {
    let description = description();
    let long = Address::new(0x2002, 0);
    let report =
        simulate_scalar(&description, long, Some("0xffffffffffffffff"), Fault::None).unwrap();
    assert_eq!(report.before, Value::Unsigned(0x1234_5678_9abc_def0));
    assert_eq!(report.verified, Value::Unsigned(u64::MAX));
    let report = simulate_scalar(
        &description,
        Address::new(0x2001, 0),
        Some("0"),
        Fault::None,
    )
    .unwrap();
    assert_eq!(report.before, Value::Boolean(true));
    assert_eq!(report.verified, Value::Boolean(false));
}

#[test]
fn declared_limits_and_invalid_bounds_fail_closed() {
    let address = Address::new(0x2000, 0);
    for value in ["101", "-101"] {
        let Err(Error::Description(error)) =
            simulate_scalar(&description(), address, Some(value), Fault::None)
        else {
            panic!("expected range error");
        };
        assert_eq!(error.problem, Problem::OutOfRange);
    }
    for (text, problem) in [
        (
            EDS.replace("HighLimit=100", "HighLimit=bad"),
            Problem::InvalidValue,
        ),
        (
            EDS.replace("HighLimit=100", "HighLimit=-101"),
            Problem::InvertedLimits,
        ),
        (
            EDS.replace("DefaultValue=-2", "DefaultValue=200"),
            Problem::OutOfRange,
        ),
    ] {
        let description = parse(&text, Format::Eds, NodeId::new(3));
        let Err(Error::Description(error)) =
            simulate_scalar(&description, address, Some("0"), Fault::None)
        else {
            panic!("expected invalid description");
        };
        assert_eq!(error.problem, problem);
    }
}

#[test]
fn access_missing_values_and_unsupported_types_are_distinct() {
    let description = description();
    for (index, expected) in [
        (0x2003, Error::AccessDenied(Address::new(0x2003, 0))),
        (0x2004, Error::AccessDenied(Address::new(0x2004, 0))),
        (0x2005, Error::MissingValue(Address::new(0x2005, 0))),
        (0x2006, Error::UnsupportedType(Address::new(0x2006, 0))),
        (0x9999, Error::MissingObject(Address::new(0x9999, 0))),
    ] {
        assert_eq!(
            simulate_scalar(&description, Address::new(index, 0), Some("1"), Fault::None),
            Err(expected)
        );
    }
    assert_eq!(
        simulate_scalar(&description, Address::new(0x2003, 0), None, Fault::None)
            .unwrap()
            .verified,
        Value::Unsigned(7)
    );
    assert_eq!(
        simulate_scalar(&description, Address::new(0x2004, 0), None, Fault::None),
        Err(Error::AccessDenied(Address::new(0x2004, 0)))
    );
}

#[test]
fn fault_modes_never_report_success_for_expedited_or_segmented_writes() {
    let description = description();
    for index in [0x2000, 0x2002] {
        let address = Address::new(index, 0);
        assert_eq!(
            simulate_scalar(&description, address, Some("1"), Fault::Disconnect),
            Err(Error::Transfer(client::Error::Cancelled))
        );
        assert_eq!(
            simulate_scalar(&description, address, Some("1"), Fault::LostAck),
            Err(Error::Transfer(client::Error::ResponseTimeout))
        );
        assert_eq!(
            simulate_scalar(&description, address, None, Fault::LostAck),
            Err(Error::FaultWithoutWrite)
        );
    }
}

#[test]
fn dcf_precedence_and_explicit_node_identity() {
    let text = format!("{EDS}\n[DeviceComissioning]\nNodeID=5\n");
    let description = parse(&text, Format::Dcf, None);
    let address = Address::new(0x2000, 0);
    assert_eq!(description.node(), NodeId::new(5));
    assert_eq!(
        simulate_scalar(&description, address, None, Fault::None)
            .unwrap()
            .before,
        Value::Signed(42)
    );
    let unbound = parse(EDS, Format::Eds, None);
    assert_eq!(
        simulate_scalar(&unbound, address, None, Fault::None),
        Err(Error::MissingNode)
    );
}
