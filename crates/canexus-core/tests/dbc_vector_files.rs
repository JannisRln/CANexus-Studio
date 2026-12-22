//! DEV-011: constructs that Vector tools write and accept (fabricated text).

use canexus_core::{
    can::CanId,
    dbc::{
        import::{decode_dbc_text, import_dbc, DbcDiagnosticKind, DbcImport, DbcSeverity},
        DbcSourceId,
    },
};

fn import(text: &str) -> DbcImport {
    import_dbc(DbcSourceId::new(1), true, text).unwrap()
}

#[test]
fn signals_without_a_message_are_skipped_with_all_their_statements() {
    let imported = import(
        "BO_ 3221225472 VECTOR__INDEPENDENT_SIG_MSG: 0 Vector__XXX\r\n\
         \x20SG_ Unused : 0|16@1+ (1,0) [0|0] \"\" Vector__XXX\r\n\
         \x20SG_ Unused : 0|8@1+ (1,0) [0|0] \"\" Vector__XXX\r\n\
         \r\n\
         BO_ 265 Real: 8 ECU\r\n\
         \x20SG_ Position : 0|32@1+ (0.1,0) [0|0] \"mm\" ECU\r\n\
         CM_ BO_ 3221225472 \"Not used signals\";\r\n\
         CM_ SG_ 3221225472 Unused \"text\";\r\n\
         BA_DEF_ BO_ \"GenMsgCycleTime\" INT 0 5000;\r\n\
         BA_DEF_ SG_ \"SPN\" INT 0 524287;\r\n\
         BA_ \"GenMsgCycleTime\" BO_ 3221225472 10;\r\n\
         BA_ \"SPN\" SG_ 3221225472 Unused 5;\r\n\
         VAL_ 3221225472 Unused 1 \"on\" 0 \"off\" ;\r\n\
         SIG_VALTYPE_ 3221225472 Unused : 0;\r\n\
         SG_MUL_VAL_ 3221225472 Unused Unused 0-1;\r\n",
    );
    assert!(
        imported.diagnostics.is_empty(),
        "{:?}",
        imported.diagnostics
    );
    assert_eq!(imported.source.len(), 1);
    let real = imported
        .source
        .message(CanId::standard(265).unwrap())
        .unwrap();
    assert_eq!(real.signals.len(), 1);
}

#[test]
fn the_pseudo_message_id_is_still_invalid_for_other_messages() {
    let text = "BO_ 3221225472 Other: 0 X\n";
    assert!(import_dbc(DbcSourceId::new(1), true, text).is_err());
}

#[test]
fn an_empty_enum_default_means_no_default() {
    let imported = import(
        "BO_ 1 M: 8 ECU\n\
         BA_DEF_ BO_ \"GenMsgSendType\" ENUM \"Cyclic\",\"Other\";\n\
         BA_DEF_DEF_ \"GenMsgSendType\" \"\";\n",
    );
    assert!(
        imported.diagnostics.is_empty(),
        "{:?}",
        imported.diagnostics
    );
    assert_eq!(imported.attribute_definitions[0].default, None);
}

#[test]
fn repeated_signal_names_keep_every_signal() {
    let imported = import(
        "BO_ 1 M: 8 ECU\n\
         \x20SG_ Temp : 53|5@1+ (1,0) [0|31] \"\" ECU\n\
         \x20SG_ Temp : 16|16@1+ (0.03125,-273) [0|0] \"deg C\" ECU\n\
         \x20SG_ Temp : 16|8@1+ (1,0) [0|0] \"\" ECU\n\
         CM_ SG_ 1 Temp \"first\";\n",
    );
    let id = CanId::standard(1).unwrap();
    let names: Vec<_> = imported
        .source
        .message(id)
        .unwrap()
        .signals
        .iter()
        .map(|signal| (signal.name.as_str(), signal.unit.as_str()))
        .collect();
    assert_eq!(
        names,
        [("Temp", ""), ("Temp_bit16", "deg C"), ("Temp_bit16_", "")]
    );
    let renamed: Vec<_> = imported
        .diagnostics
        .iter()
        .filter(|found| found.kind == DbcDiagnosticKind::DuplicateSignalName)
        .map(|found| (found.line, found.related_signal.as_deref()))
        .collect();
    assert_eq!(renamed, [(3, Some("Temp_bit16")), (4, Some("Temp_bit16_"))]);
    let signals = &imported.metadata[&id].signals;
    assert_eq!(signals["Temp"].description.as_deref(), Some("first"));
    assert_eq!(signals["Temp_bit16"].line, 3);
}

#[test]
fn a_signal_beyond_any_can_payload_does_not_block_the_file() {
    let imported = import(
        "BO_ 1 Long: 8 ECU\n\
         \x20SG_ Far : 1584|16@1+ (0.1,0) [0|0] \"ohm\" ECU\n\
         \x20SG_ Near : 0|16@1+ (0.1,0) [0|0] \"ohm\" ECU\n\
         BO_ 2 Next: 1 ECU\n\
         \x20SG_ Value : 0|8@1+ (1,0) [0|0] \"\" ECU\n\
         VAL_ 1 Far 0 \"open\" ;\n",
    );
    let [found] = imported.diagnostics.as_slice() else {
        panic!("{:?}", imported.diagnostics);
    };
    assert_eq!(found.kind, DbcDiagnosticKind::SignalOutOfMessage);
    assert_eq!(found.severity, DbcSeverity::Error);
    assert_eq!(found.signal.as_deref(), Some("Far"));
    let long = imported
        .source
        .message(CanId::standard(1).unwrap())
        .unwrap();
    assert_eq!(long.signals.len(), 1);
    assert_eq!(long.signals[0].name, "Near");
    assert_eq!(imported.source.len(), 2);
}

#[test]
fn text_is_decoded_as_utf8_or_windows_1252() {
    let decode = |bytes: &[u8]| decode_dbc_text(bytes.to_vec());
    assert_eq!(decode("grün °C".as_bytes()), ("grün °C".to_owned(), false));
    assert_eq!(
        decode(b"gr\xfcn \xb0C m/s\xb2"),
        ("grün °C m/s²".into(), false)
    );
    assert_eq!(decode(b"\x80 \x93x\x94 \x9f"), ("€ “x” Ÿ".into(), false));
    // 0x81 has no Windows-1252 character: the encoding is unknown.
    assert_eq!(decode(b"a\x81b"), ("a\u{fffd}b".into(), true));
}
