//! EDS/DCF import, resource bounds and end-to-end PDO interpretation.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    event::{ChannelId, EventDirection, Observed, RawEventId},
    project_path::{ProjectPathContext, ProjectPathError},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use canexus_plugin_canopen::canopen::{
    dictionary::{Access, Address, DataType, PdoAccess, Value, Width},
    eds::{resolve_resource, Description, Error, Format, Limits, Problem, ReadError},
    pdo::{Kind, MappingError, Number},
    NodeId,
};
use std::time::Duration;

const EDS: &str = r#"
[FileInfo]
FileName=fixture.eds
EDSVersion=4.0
[DeviceInfo]
VendorName=Example
ProductName=Virtual sensor

[2000]
ParameterName=Position
ObjectType=0x7
DataType=0x10
AccessType=rwr
PDOMapping=1
DefaultValue=0xFFFFFE
LowLimit=-8388608
HighLimit=8388607

[2001]
ParameterName=Status
DataType=1
AccessType=rw
PDOMapping=1
DefaultValue=1

[2002]
ParameterName=Label
DataType=9
AccessType=ro
DefaultValue=Example sensor

[1800]
ParameterName=TPDO communication
ObjectType=9
SubNumber=2

[1800sub0]
ParameterName=Highest subindex
DataType=5
AccessType=ro
DefaultValue=1

[1800sub1]
ParameterName=COB-ID
DataType=7
AccessType=rw
DefaultValue=$NODEID+0x180
ParameterValue=0x20000123

[1A00]
ParameterName=TPDO mapping
ObjectType=9
SubNumber=3

[1A00sub0]
ParameterName=Mapped count
DataType=5
AccessType=rw
DefaultValue=2

[1A00sub1]
ParameterName=Position mapping
DataType=7
AccessType=rw
DefaultValue=0x20000018

[1A00sub2]
ParameterName=Status mapping
DataType=7
AccessType=rw
DefaultValue=0x20010008
"#;

const COMPACT: &str = r#"
[3000]
ParameterName=Inputs
ObjectType=8
CompactSubObj=3
CompactSub0Name=Count
DataType=6
AccessType=rwr
PDOMapping=1
DefaultValue=010

[3000Name]
NrOfEntries=1
2=Second input

[3000Value]
NrOfEntries=1
3=0x1234
"#;

fn node(raw: u8) -> NodeId {
    NodeId::new(raw).unwrap()
}

fn parse(text: &str, format: Format, node: Option<NodeId>) -> Description {
    Description::parse(text.as_bytes(), format, node, Limits::default()).unwrap()
}

fn problem(text: &str) -> Error {
    Description::parse(text.as_bytes(), Format::Eds, None, Limits::default())
        .err()
        .unwrap()
}

fn mapping(
    description: &Description,
) -> Result<Option<canexus_plugin_canopen::canopen::pdo::Mapping>, Error> {
    description.compile_pdo(
        SourceId::new(1),
        ChannelId::new(2),
        Kind::Transmit,
        Number::new(1).unwrap(),
        42,
    )
}

#[test]
fn explicit_objects_and_unsupported_types_are_retained() {
    let description = parse(EDS, Format::Eds, Some(node(3)));
    assert_eq!(description.objects().count(), 8);
    assert_eq!(description.dictionary().entries().len(), 7);
    let position = description.object(Address::new(0x2000, 0)).unwrap();
    assert_eq!(position.name, "Position");
    assert_eq!(position.access, Access::ReadWrite);
    assert_eq!(position.pdo, PdoAccess::Transmit);
    assert_eq!(
        position.entry().unwrap().data_type,
        DataType::Signed(Width::Bits24)
    );
    assert_eq!(
        description.value(position.address).unwrap(),
        Some(Value::Signed(-2))
    );
    assert_eq!(
        position
            .evaluate(position.low_limit.as_ref().unwrap(), description.node())
            .unwrap(),
        Value::Signed(-8_388_608)
    );
    let label = description.object(Address::new(0x2002, 0)).unwrap();
    assert!(label.entry().is_none());
    assert_eq!(label.default.as_ref().unwrap().value, "Example sensor");
    assert_eq!(
        description.value(label.address).unwrap_err().problem,
        Problem::Unsupported
    );
    let info = description.section("DEVICEINFO").unwrap();
    assert_eq!(info.get("vendorname").unwrap().value, "Example");
}

#[test]
fn eds_defaults_compile_and_decode_real_frame() {
    let description = parse(EDS, Format::Eds, Some(node(3)));
    let mapping = mapping(&description).unwrap().unwrap();
    assert_eq!(mapping.route().id, CanId::standard(0x183).unwrap());
    assert_eq!(mapping.route().node, node(3));
    assert_eq!(mapping.payload_len(), 4);
    let observation = Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: 7,
        },
        channel: ChannelId::new(2),
        timestamp: EventTimestamp::new(
            7,
            ClockDomainId::new(9),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            mapping.route().id,
            CanFrameFlags::CLASSIC,
            4,
            &[0xfe, 0xff, 0xff, 1],
        )
        .unwrap(),
    };
    let decoded = mapping
        .decode(&observation, Duration::ZERO)
        .unwrap()
        .unwrap();
    let values: Vec<_> = decoded.samples().map(|sample| sample.value).collect();
    assert_eq!(values, [Value::Signed(-2), Value::Boolean(true)]);
    assert_eq!(decoded.evidence.event, observation.id);
    assert_eq!(decoded.evidence.timestamp, observation.timestamp);
    assert_eq!(decoded.revision, 42);

    let mut activity = canexus_plugin_canopen::monitor::PdoActivity::default();
    activity.observe(&observation, Duration::from_millis(10));
    let decoded = activity.decode_latest(&mapping).unwrap().unwrap();
    let values: Vec<_> = decoded.samples().map(|sample| sample.value).collect();
    assert_eq!(values, [Value::Signed(-2), Value::Boolean(true)]);
    assert_eq!(decoded.evidence.event, observation.id);
    assert_eq!(decoded.evidence.observed_at, Duration::from_millis(10));
}

#[test]
fn dcf_overrides_default_cob_id_and_node_is_checked() {
    let text = format!("{EDS}\n[DeviceComissioning]\nNodeID=5\n");
    let description = parse(&text, Format::Dcf, None);
    assert_eq!(description.node(), Some(node(5)));
    let mapping = mapping(&description).unwrap().unwrap();
    assert_eq!(mapping.route().id, CanId::extended(0x123).unwrap());
    let mismatch = Description::parse(
        text.as_bytes(),
        Format::Dcf,
        Some(node(6)),
        Limits::default(),
    )
    .err()
    .unwrap();
    assert_eq!(mismatch.problem, Problem::NodeMismatch);
    let invalid = text.replace("NodeID=5", "NodeID=128");
    assert_eq!(
        Description::parse(invalid.as_bytes(), Format::Dcf, None, Limits::default())
            .err()
            .unwrap()
            .problem,
        Problem::InvalidValue
    );
}

#[test]
fn invalid_configured_value_never_falls_back_to_default() {
    let text = EDS.replace("ParameterValue=0x20000123", "ParameterValue=bad");
    let eds = parse(&text, Format::Eds, Some(node(1)));
    assert!(mapping(&eds).unwrap().is_some());
    let dcf = parse(&text, Format::Dcf, Some(node(1)));
    assert_eq!(mapping(&dcf).err().unwrap().problem, Problem::InvalidValue);
    let absent_node = parse(EDS, Format::Eds, None);
    assert_eq!(
        mapping(&absent_node).err().unwrap().problem,
        Problem::Missing
    );
    assert_eq!(
        absent_node
            .value(Address::new(0x1800, 1))
            .unwrap_err()
            .problem,
        Problem::InvalidValue
    );
}

#[test]
fn disabled_unmapped_and_invalid_pdos_are_distinct() {
    let disabled = EDS.replace("$NODEID+0x180", "0x80000183");
    assert!(mapping(&parse(&disabled, Format::Eds, Some(node(3))))
        .unwrap()
        .is_none());
    let empty = EDS.replace(
        "DefaultValue=2\n\n[1A00sub1]",
        "DefaultValue=0\n\n[1A00sub1]",
    );
    assert!(mapping(&parse(&empty, Format::Eds, Some(node(3))))
        .unwrap()
        .is_none());
    let invalid = EDS.replace("$NODEID+0x180", "0x1000");
    assert_eq!(
        mapping(&parse(&invalid, Format::Eds, Some(node(3))))
            .err()
            .unwrap()
            .problem,
        Problem::InvalidPdoValue(Address::new(0x1800, 1))
    );
    let missing = EDS.replace("DefaultValue=0x20010008", "VendorValue=0x20010008");
    assert_eq!(
        mapping(&parse(&missing, Format::Eds, Some(node(3))))
            .err()
            .unwrap()
            .problem,
        Problem::MissingPdoValue(Address::new(0x1a00, 2))
    );
    let bad_size = EDS.replace("0x20000018", "0x20000010");
    assert_eq!(
        mapping(&parse(&bad_size, Format::Eds, Some(node(3))))
            .err()
            .unwrap()
            .problem,
        Problem::Mapping(MappingError::SizeMismatch(Address::new(0x2000, 0)))
    );
}

#[test]
fn compact_arrays_expand_count_names_and_configured_values() {
    let eds = parse(COMPACT, Format::Eds, None);
    let dcf = parse(COMPACT, Format::Dcf, None);
    assert_eq!(dcf.objects().count(), 4);
    let count = dcf.object(Address::new(0x3000, 0)).unwrap();
    assert_eq!(count.name, "Count");
    assert_eq!(count.access, Access::ReadOnly);
    assert_eq!(count.pdo, PdoAccess::None);
    assert_eq!(dcf.value(count.address).unwrap(), Some(Value::Unsigned(3)));
    assert_eq!(
        dcf.object(Address::new(0x3000, 1)).unwrap().name,
        "Inputs_1"
    );
    assert_eq!(
        dcf.object(Address::new(0x3000, 2)).unwrap().name,
        "Second input"
    );
    assert_eq!(
        eds.value(Address::new(0x3000, 3)).unwrap(),
        Some(Value::Unsigned(8))
    );
    assert_eq!(
        dcf.value(Address::new(0x3000, 3)).unwrap(),
        Some(Value::Unsigned(0x1234))
    );
}

#[test]
fn duplicate_sections_keys_and_semantic_addresses_are_rejected() {
    assert_eq!(problem("[2000]\n[2000]\n").problem, Problem::Duplicate);
    assert_eq!(
        problem("[Info]\nName=a\nNAME=b\n"),
        Error {
            line: 3,
            problem: Problem::Duplicate,
        }
    );
    let duplicate =
        format!("{EDS}\n[1a00sub02]\nParameterName=Duplicate\nDataType=7\nAccessType=rw\n");
    assert_eq!(problem(&duplicate).problem, Problem::Duplicate);
    assert_eq!(problem("key=value\n").problem, Problem::Syntax);
    assert_eq!(problem("[bad\n").problem, Problem::Syntax);
}

#[test]
fn invalid_object_structure_does_not_create_phantom_entries() {
    let orphan = "[2000sub1]\nParameterName=Orphan\nDataType=5\nAccessType=rw\n";
    assert_eq!(problem(orphan).problem, Problem::InvalidObject);
    assert_eq!(
        problem(&EDS.replace("SubNumber=3", "SubNumber=4")).problem,
        Problem::InvalidObject
    );
    assert_eq!(
        problem(&EDS.replace("AccessType=rwr", "AccessType=unknown")).problem,
        Problem::InvalidValue
    );
    assert_eq!(
        problem(&EDS.replace("PDOMapping=1", "PDOMapping=2")).problem,
        Problem::InvalidValue
    );
    let ambiguous =
        format!("{COMPACT}\n[3000sub1]\nParameterName=Duplicate\nDataType=6\nAccessType=rw\n");
    assert_eq!(problem(&ambiguous).problem, Problem::InvalidObject);
}

#[test]
fn parser_and_reader_enforce_all_resource_limits() {
    for limits in [
        Limits {
            bytes: EDS.len() - 1,
            ..Limits::default()
        },
        Limits {
            sections: 1,
            ..Limits::default()
        },
        Limits {
            properties: 1,
            ..Limits::default()
        },
        Limits {
            objects: 2,
            ..Limits::default()
        },
    ] {
        assert_eq!(
            Description::parse(EDS.as_bytes(), Format::Eds, None, limits)
                .err()
                .unwrap()
                .problem,
            Problem::Limit
        );
    }
    let limits = Limits {
        objects: 3,
        ..Limits::default()
    };
    assert_eq!(
        Description::parse(COMPACT.as_bytes(), Format::Eds, None, limits)
            .err()
            .unwrap()
            .problem,
        Problem::Limit
    );
    let limits = Limits {
        bytes: 8,
        ..Limits::default()
    };
    assert!(matches!(
        Description::read(EDS.as_bytes(), Format::Eds, None, limits),
        Err(ReadError::Parse(Error {
            problem: Problem::Limit,
            ..
        }))
    ));
}

#[test]
fn encoding_bom_crlf_comments_and_unknown_properties() {
    let text = format!("\u{feff};comment\r\n{}", EDS.replace('\n', "\r\n"));
    let description = Description::read(
        text.as_bytes(),
        Format::Eds,
        Some(node(3)),
        Limits::default(),
    )
    .unwrap();
    assert_eq!(description.objects().count(), 8);
    for bytes in [&[0xff][..], b"[x]\0\n"] {
        assert_eq!(
            Description::parse(bytes, Format::Eds, None, Limits::default())
                .err()
                .unwrap()
                .problem,
            Problem::Encoding
        );
    }
    let extra = format!("{EDS}\n[VendorCustom]\nFile=C:/never-opened.bin\n");
    let description = parse(&extra, Format::Eds, None);
    assert_eq!(
        description
            .section("vendorcustom")
            .unwrap()
            .get("file")
            .unwrap()
            .value,
        "C:/never-opened.bin"
    );
}

#[test]
fn scalar_expressions_check_ranges_and_node_offsets() {
    let text = EDS.replace("DefaultValue=0xFFFFFE", "DefaultValue=8388608");
    let description = parse(&text, Format::Eds, Some(node(1)));
    assert_eq!(
        description
            .value(Address::new(0x2000, 0))
            .unwrap_err()
            .problem,
        Problem::InvalidValue
    );
    let text = EDS.replace("$NODEID+0x180", "$nodeid + 0x100 + 0200");
    let description = parse(&text, Format::Eds, Some(node(5)));
    assert_eq!(
        description.value(Address::new(0x1800, 1)).unwrap(),
        Some(Value::Unsigned(0x185))
    );
    let text = EDS.replace("$NODEID+0x180", "$NODEID+0xffffffff");
    let description = parse(&text, Format::Eds, Some(node(1)));
    assert_eq!(
        description
            .value(Address::new(0x1800, 1))
            .unwrap_err()
            .problem,
        Problem::InvalidValue
    );
}

#[test]
fn project_resource_resolution_is_relative_and_independent() {
    let base = std::env::current_dir().unwrap().join("eds-fixture");
    let a = ProjectPathContext::new(&base.join("a").join("canexus.toml")).unwrap();
    let b = ProjectPathContext::new(&base.join("b").join("canexus.toml")).unwrap();
    let reference = "network/device.eds";
    assert_eq!(
        resolve_resource(&a, reference).unwrap(),
        base.join("a").join("network").join("device.eds")
    );
    assert_ne!(
        resolve_resource(&a, reference).unwrap(),
        resolve_resource(&b, reference).unwrap()
    );
    assert_eq!(
        resolve_resource(&a, "../device.eds"),
        Err(ProjectPathError::EscapesProject)
    );
}

#[test]
fn compact_expansion_cannot_amplify_text_past_budget() {
    let limits = Limits {
        expanded_bytes: 12,
        ..Limits::default()
    };
    assert_eq!(
        Description::parse(COMPACT.as_bytes(), Format::Eds, None, limits)
            .err()
            .unwrap()
            .problem,
        Problem::Limit
    );
    let invalid = COMPACT.replace("3=0x1234", "4=0x1234");
    assert_eq!(problem(&invalid).problem, Problem::InvalidList);
    let invalid = COMPACT.replace("NrOfEntries=1", "NrOfEntries=2");
    assert_eq!(problem(&invalid).problem, Problem::InvalidList);
}

#[test]
fn validation_reports_invalid_values_limits_and_object_lists() {
    let text = EDS.replace("LowLimit=-8388608", "LowLimit=0");
    let text = text.replace("HighLimit=8388607", "HighLimit=1");
    let text = format!("{text}\n[OptionalObjects]\nSupportedObjects=2\n1=0x2000\n3=0x9999\n");
    let description = parse(&text, Format::Eds, Some(node(3)));
    let diagnostics = description.validate();
    assert!(diagnostics
        .iter()
        .any(|d| d.error.problem == Problem::OutOfRange
            && d.address == Some(Address::new(0x2000, 0))));
    assert!(diagnostics
        .iter()
        .any(|d| d.error.problem == Problem::Unsupported
            && d.address == Some(Address::new(0x2002, 0))));
    assert!(diagnostics
        .iter()
        .any(|d| d.error.problem == Problem::InvalidList));
    let text = EDS
        .replace("LowLimit=-8388608", "LowLimit=10")
        .replace("HighLimit=8388607", "HighLimit=1");
    let description = parse(&text, Format::Eds, Some(node(3)));
    assert!(description
        .validate()
        .iter()
        .any(|d| d.error.problem == Problem::InvertedLimits));
    let text = EDS.replace("DefaultValue=0xFFFFFE", "DefaultValue=99999999");
    assert!(parse(&text, Format::Eds, Some(node(3)))
        .validate()
        .iter()
        .any(|d| d.error.problem == Problem::InvalidValue));
}

#[test]
fn eds_granularity_selects_bit_mapping_and_static_layouts_are_decodable() {
    for granularity in [0, 1] {
        let text = EDS
            .replace(
                "[DeviceInfo]",
                &format!("[DeviceInfo]\nGranularity={granularity}"),
            )
            .replace("0x20010008", "0x20010001");
        let description = parse(&text, Format::Eds, Some(node(3)));
        let mapping = mapping(&description).unwrap().unwrap();
        assert_eq!(mapping.payload_bits(), 25);
        assert_eq!(mapping.payload_len(), 4);
        assert_eq!(
            mapping
                .encode(&[Value::Signed(-2), Value::Boolean(true)])
                .unwrap()
                .bytes(),
            &[0xfe, 0xff, 0xff, 1]
        );
    }
    let text = EDS.replace("0x20010008", "0x20010001");
    assert_eq!(
        mapping(&parse(&text, Format::Eds, Some(node(3))))
            .err()
            .unwrap()
            .problem,
        Problem::Mapping(MappingError::InvalidBitLength(2))
    );
}
