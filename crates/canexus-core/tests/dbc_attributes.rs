//! DEV-011 / DEV-032: typed DBC attributes (`BA_DEF_`, `BA_DEF_DEF_`, `BA_`)
//! and the `GenMsgCycleTime` expected period. All DBC text is fabricated.

use std::time::Duration;

use canexus_core::{
    can::CanId,
    dbc::{
        attributes::{
            cycle_time, DbcAttributeKind, DbcAttributeScope, DbcAttributeValue,
            MAX_ATTRIBUTE_DEFINITIONS, MAX_CYCLE_TIME_MS,
        },
        import::{import_dbc, parse_dbc_source, DbcDiagnosticKind, DbcImport, DbcSeverity},
        DbcSourceId,
    },
};

fn import(text: &str) -> DbcImport {
    import_dbc(DbcSourceId::new(1), true, text).unwrap()
}

fn std_id(id: u16) -> CanId {
    CanId::standard(id).unwrap()
}

fn kinds(import: &DbcImport) -> Vec<DbcDiagnosticKind> {
    import.diagnostics.iter().map(|d| d.kind).collect()
}

const BASE: &str = r#"VERSION ""

NS_ :
	BA_DEF_
	BA_
	BA_DEF_DEF_

BS_:

BU_: ECU

BO_ 256 Fast: 8 ECU
 SG_ A : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 512 Slow: 8 ECU
 SG_ B : 0|8@1+ (1,0) [0|255] "" ECU

BO_ 2147484416 Ext: 8 ECU
 SG_ C : 0|8@1+ (1,0) [0|255] "" ECU

"#;

const ATTRIBUTES: &str = r#"BA_DEF_ BO_  "GenMsgCycleTime" INT 0 65535;
BA_DEF_ BO_ "GenMsgSendType" ENUM  "Cyclic","Spontaneous", "IfActive";
BA_DEF_ BO_ "VFrameFormat" ENUM "StandardCAN","ExtendedCAN","StandardCAN_FD","ExtendedCAN_FD";
BA_DEF_ SG_ "GenSigStartValue" FLOAT 0 0;
BA_DEF_ BU_ "NodeLayerModules" STRING ;
BA_DEF_ "BusType" STRING ;
BA_DEF_ BO_ "GenMsgDelay" HEX 0 0xFFFF;
BA_DEF_DEF_ "GenMsgCycleTime" 0;
BA_DEF_DEF_ "GenMsgSendType" "Spontaneous";
BA_DEF_DEF_ "BusType" "CAN";
BA_ "BusType" "CAN FD";
BA_ "GenMsgCycleTime" BO_ 256 10;
BA_ "GenMsgSendType" BO_ 256 0;
BA_ "VFrameFormat" BO_ 2147484416 "ExtendedCAN";
BA_ "GenMsgCycleTime" BO_ 2147484416 1000;
BA_ "GenMsgDelay" BO_ 512 0x20;
BA_ "GenSigStartValue" SG_ 256 A 3.5;
BA_ "NodeLayerModules" BU_ ECU "CANoeILNVector.dll";
"#;

#[test]
fn message_attributes_are_typed_and_defaults_resolve() {
    let import = import(&format!("{BASE}{ATTRIBUTES}"));
    assert!(import.diagnostics.is_empty(), "{:?}", import.diagnostics);
    assert!(import.first_error.is_none());
    let fast = &import.metadata[&std_id(0x100)];
    assert_eq!(fast.cycle_time, Some(Duration::from_millis(10)));
    assert_eq!(
        fast.attributes["GenMsgSendType"],
        DbcAttributeValue::Enum {
            index: 0,
            label: "Cyclic".into()
        }
    );
    // Slow: no explicit cycle time, default 0 means "not cyclic".
    let slow = &import.metadata[&std_id(0x200)];
    assert_eq!(slow.cycle_time, None);
    assert_eq!(
        import.message_attribute(std_id(0x200), "GenMsgSendType"),
        Some(&DbcAttributeValue::Enum {
            index: 1,
            label: "Spontaneous".into()
        })
    );
    assert_eq!(
        import.message_attribute(std_id(0x200), "GenMsgDelay"),
        Some(&DbcAttributeValue::Int(0x20))
    );
    assert!(!slow.attributes.contains_key("GenMsgCycleTime"));
    let ext = CanId::extended(0x300).unwrap();
    assert_eq!(
        import.metadata[&ext].cycle_time,
        Some(Duration::from_secs(1))
    );
    assert_eq!(
        import.message_attribute(ext, "VFrameFormat"),
        Some(&DbcAttributeValue::Enum {
            index: 1,
            label: "ExtendedCAN".into()
        })
    );
    // No default and no assignment.
    assert_eq!(
        import.message_attribute(std_id(0x100), "VFrameFormat"),
        None
    );
    assert_eq!(import.message_attribute(std_id(0x100), "Unknown"), None);

    let scopes: Vec<_> = import
        .attribute_definitions
        .iter()
        .map(|d| (d.name.as_str(), d.scope))
        .collect();
    assert_eq!(scopes.len(), 7);
    assert!(scopes.contains(&("GenSigStartValue", DbcAttributeScope::Signal)));
    assert!(scopes.contains(&("NodeLayerModules", DbcAttributeScope::Node)));
    assert!(scopes.contains(&("BusType", DbcAttributeScope::Network)));
    let send = &import.attribute_definitions[1];
    assert_eq!(
        send.kind,
        DbcAttributeKind::Enum(vec![
            "Cyclic".into(),
            "Spontaneous".into(),
            "IfActive".into()
        ])
    );
    // Signals still decode exactly as before.
    let source =
        parse_dbc_source(DbcSourceId::new(1), true, &format!("{BASE}{ATTRIBUTES}")).unwrap();
    assert_eq!(source.message(std_id(0x100)).unwrap().signals.len(), 1);
}

#[test]
fn order_of_definitions_defaults_and_assignments_does_not_matter() {
    let reversed: String = ATTRIBUTES.lines().rev().map(|l| format!("{l}\n")).collect();
    let import = import(&format!("{reversed}{BASE}"));
    assert!(import.diagnostics.is_empty(), "{:?}", import.diagnostics);
    assert_eq!(
        import.metadata[&std_id(0x100)].cycle_time,
        Some(Duration::from_millis(10))
    );
}

#[test]
fn cycle_time_default_applies_and_bounds_are_enforced() {
    let text = format!(
        "{BASE}BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 0;\n\
         BA_DEF_DEF_ \"GenMsgCycleTime\" 100;\n\
         BA_ \"GenMsgCycleTime\" BO_ 512 {};\n\
         BA_ \"GenMsgCycleTime\" BO_ 2147484416 -5;\n",
        MAX_CYCLE_TIME_MS + 1
    );
    let import = import(&text);
    assert!(import.diagnostics.is_empty(), "{:?}", import.diagnostics);
    // Default applies where nothing is assigned.
    assert_eq!(
        import.metadata[&std_id(0x100)].cycle_time,
        Some(Duration::from_millis(100))
    );
    // Typed values outside the expected-period bounds give no period.
    assert_eq!(import.metadata[&std_id(0x200)].cycle_time, None);
    let ext = CanId::extended(0x300).unwrap();
    assert_eq!(import.metadata[&ext].cycle_time, None);
    assert_eq!(
        import.metadata[&ext].attributes["GenMsgCycleTime"],
        DbcAttributeValue::Int(-5)
    );
    assert_eq!(cycle_time(&DbcAttributeValue::Float(10.0)), None);
    assert_eq!(
        cycle_time(&DbcAttributeValue::Int(1)),
        Some(Duration::from_millis(1))
    );
}

#[test]
fn invalid_attributes_are_warnings_and_never_abort_the_import() {
    let text = format!(
        "{BASE}BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 65535;\n\
         BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 10;\n\
         BA_DEF_ BO_ \"Kind\" ENUM \"a\",\"b\";\n\
         BA_DEF_ BO_ \"Bad\" BOOL;\n\
         BA_DEF_ BO_ \"Range\" INT 5 1;\n\
         BA_DEF_DEF_ \"Missing\" 1;\n\
         BA_DEF_DEF_ \"Kind\" \"c\";\n\
         BA_ \"GenMsgCycleTime\" BO_ 256 70000;\n\
         BA_ \"GenMsgCycleTime\" BO_ 256 20;\n\
         BA_ \"GenMsgCycleTime\" BO_ 256 30;\n\
         BA_ \"GenMsgCycleTime\" BO_ 999 20;\n\
         BA_ \"GenMsgCycleTime\" 20;\n\
         BA_ \"Kind\" BO_ 512 2;\n\
         BA_ \"Nope\" BO_ 512 1;\n\
         BA_ \"GenMsgCycleTime\" BO_ 512 abc;\n\
         BA_ \"GenMsgCycleTime\" BO_ 512 10\n\
         BA_ \"Unterminated BO_ 512 1;\n\
         BA_DEF_REL_ BU_SG_REL_ \"Rel\" INT 0 1;\n\
         BA_REL_ \"Rel\" BU_SG_REL_ ECU SG_ 256 A 1;\n"
    );
    let import = import_dbc(DbcSourceId::new(1), true, &text).expect("never aborts");
    assert!(import.first_error.is_none());
    assert!(import
        .diagnostics
        .iter()
        .all(|d| d.severity == DbcSeverity::Warning));
    let found = kinds(&import);
    let count = |kind| found.iter().filter(|k| **k == kind).count();
    // Duplicate definition, duplicate assignment on 0x100.
    assert_eq!(count(DbcDiagnosticKind::DuplicateAttribute), 2, "{found:?}");
    // BOOL type, inverted range, bad enum default, 70000 > max, enum index 2,
    // "abc", missing semicolon, unterminated quote.
    assert_eq!(count(DbcDiagnosticKind::InvalidAttribute), 8, "{found:?}");
    // Default of an undefined name, network-scope use of a message attribute,
    // assignment of an undefined name.
    assert_eq!(count(DbcDiagnosticKind::UndefinedAttribute), 3, "{found:?}");
    assert_eq!(
        count(DbcDiagnosticKind::UnknownAttributeTarget),
        1,
        "{found:?}"
    );
    // The first valid assignment wins.
    assert_eq!(
        import.metadata[&std_id(0x100)].cycle_time,
        Some(Duration::from_millis(20))
    );
    assert!(import.metadata[&std_id(0x200)].attributes.is_empty());
    // The rejected default leaves the definition without one.
    let kind = import
        .attribute_definitions
        .iter()
        .find(|d| d.name == "Kind")
        .unwrap();
    assert_eq!(kind.default, None);
    // Signals are unaffected.
    assert!(parse_dbc_source(DbcSourceId::new(1), true, &text).is_ok());
}

#[test]
fn attribute_definitions_are_bounded() {
    let mut text = String::from(BASE);
    for index in 0..=MAX_ATTRIBUTE_DEFINITIONS {
        text.push_str(&format!("BA_DEF_ BO_ \"A{index}\" INT 0 0;\n"));
    }
    let import = import(&text);
    assert_eq!(
        import.attribute_definitions.len(),
        MAX_ATTRIBUTE_DEFINITIONS
    );
    assert_eq!(
        kinds(&import),
        vec![DbcDiagnosticKind::StatementLimitExceeded]
    );
}

#[test]
fn quoted_semicolons_and_escapes_stay_inside_string_values() {
    let text = format!(
        "{BASE}BA_DEF_ BO_ \"Note\" STRING ;\n\
         BA_ \"Note\" BO_ 256 \"a;b \\\"c\\\"\";\n"
    );
    let import = import(&text);
    assert!(import.diagnostics.is_empty(), "{:?}", import.diagnostics);
    assert_eq!(
        import.metadata[&std_id(0x100)].attributes["Note"],
        DbcAttributeValue::Text("a;b \"c\"".into())
    );
}

fn start_values(attributes: &str) -> Vec<(String, Option<f64>)> {
    let text = format!(
        "VERSION \"\"\n\nBU_: ECU\n\n\
         BO_ 256 Climate: 24 ECU\n\
         \x20SG_ Temperature : 0|8@1+ (0.5,-40) [-40|87] \"C\" ECU\n\
         \x20SG_ Torque : 8|16@1- (2,0) [0|0] \"Nm\" ECU\n\
         \x20SG_ Flag : 24|1@1+ (1,0) [0|1] \"\" ECU\n\
         \x20SG_ Ratio : 32|32@1- (1,0) [0|0] \"\" ECU\n\
         \x20SG_ Fixed : 64|8@1+ (0,3) [0|0] \"\" ECU\n\n\
         SIG_VALTYPE_ 256 Ratio : 1;\n{attributes}"
    );
    let import = import(&text);
    assert!(import.diagnostics.is_empty(), "{:?}", import.diagnostics);
    let message = import.source.message(std_id(0x100)).unwrap();
    let signals = message.signals.iter();
    signals.map(|s| (s.name.clone(), s.start_value)).collect()
}

#[test]
fn start_values_are_raw_and_become_physical() {
    let values = |attributes: &str| -> Vec<Option<f64>> {
        let values = start_values(attributes);
        values.into_iter().map(|(_, value)| value).collect()
    };
    let assigned = "BA_ \"GenSigStartValue\" SG_ 256 Temperature 120;\n\
        BA_ \"GenSigStartValue\" SG_ 256 Temperature 1;\n\
        BA_ \"GenSigStartValue\" SG_ 256 Torque -3;\n\
        BA_ \"GenSigStartValue\" SG_ 256 Flag 2;\n\
        BA_ \"GenSigStartValue\" SG_ 256 Ratio 1.5;\n\
        BA_ \"GenSigStartValue\" SG_ 256 Fixed 1;\n\
        BA_ \"GenSigStartValue\" SG_ 512 Torque 9;\n\
        BA_ \"GenSigStartValue\" SG_ 3221225472 Torque 9;\n";
    let float = "BA_DEF_ SG_ \"GenSigStartValue\" FLOAT 0 0;\n";
    // The first assignment counts. A flag cannot be 2 and a zero factor
    // cannot be encoded, so neither has a start value.
    assert_eq!(
        values(&format!("{float}{assigned}")),
        [Some(20.0), Some(-6.0), None, Some(1.5), None]
    );
    // The default holds for signals without an assignment, in any order.
    assert_eq!(
        values(
            "BA_ \"GenSigStartValue\" SG_ 256 Torque 7;\n\
             BA_DEF_DEF_ \"GenSigStartValue\" 1;\n\
             BA_DEF_ SG_ \"GenSigStartValue\" INT 0 100;\n"
        ),
        [Some(-39.5), Some(14.0), Some(1.0), Some(1.0), None]
    );
    // An integer signal has no fractional raw value.
    assert_eq!(
        values(&format!("{float}BA_DEF_DEF_ \"GenSigStartValue\" 0.5;\n")),
        [None, None, None, Some(0.5), None]
    );
    // Another attribute, another object or text gives no start value.
    let text = "BA_DEF_ SG_ \"GenSigStartValue\" STRING ;\n\
        BA_ \"GenSigStartValue\" SG_ 256 Torque \"7\";\n";
    let message = "BA_DEF_ BO_ \"GenSigStartValue\" INT 0 0;\n\
        BA_ \"GenSigStartValue\" BO_ 256 7;\n";
    let other = "BA_DEF_ SG_ \"GenSigInactiveValue\" INT 0 0;\n\
        BA_ \"GenSigInactiveValue\" SG_ 256 Torque 7;\n";
    for attributes in ["", text, message, other] {
        assert_eq!(values(attributes), [None; 5], "{attributes}");
    }
}

#[test]
fn integer_attributes_do_not_round_fractional_cycle_times() {
    let source = format!(
        r#"{BASE}BA_DEF_ BO_ "GenMsgCycleTime" INT 0 65535;
BA_ "GenMsgCycleTime" BO_ 256 10.0000000000000001;
BA_ "GenMsgCycleTime" BO_ 512 1250e-2;
BA_ "GenMsgCycleTime" BO_ 512 1250e-1;
"#
    );
    let parsed = import(&source);
    assert_eq!(kinds(&parsed), vec![DbcDiagnosticKind::InvalidAttribute; 2]);
    assert!(!parsed.metadata[&std_id(256)]
        .attributes
        .contains_key("GenMsgCycleTime"));
    assert_eq!(
        parsed.metadata[&std_id(512)].attributes["GenMsgCycleTime"],
        DbcAttributeValue::Int(125)
    );
}
