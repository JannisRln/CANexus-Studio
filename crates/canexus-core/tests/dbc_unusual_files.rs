//! One declaration that cannot be used must not cost the rest of the file
//! (REQ-DBC-004).

use canexus_core::{
    can::{CanFrameFlags, CanId},
    dbc::{
        codec::DbcMessageEncodeError,
        import::{
            import_dbc, DbcDiagnosticKind, DbcImport, DbcImportErrorKind, DbcMessage, DbcSeverity,
        },
        signal::DbcValueType,
        DbcSourceId,
    },
};

const GOOD: &str = "BO_ 1 Good: 8 ECU\n SG_ X : 0|8@1+ (1,0) [0|0] \"\" ECU\n";

fn import(text: &str) -> DbcImport {
    import_dbc(DbcSourceId::new(1), true, text).unwrap()
}

fn message(import: &DbcImport, id: u16) -> &DbcMessage {
    import.source.message(CanId::standard(id).unwrap()).unwrap()
}

fn names(message: &DbcMessage) -> Vec<&str> {
    message.signals.iter().map(|s| s.name.as_str()).collect()
}

fn findings(import: &DbcImport) -> Vec<(usize, DbcDiagnosticKind, DbcSeverity)> {
    let found = import.diagnostics.iter();
    found.map(|d| (d.line, d.kind, d.severity)).collect()
}

#[test]
fn a_message_that_cannot_be_used_costs_only_itself() {
    use DbcDiagnosticKind::{DuplicateMessage, InvalidMessage};
    let signal = " SG_ Y : 0|8@1+ (1,0) [0|0] \"\" ECU\n";
    for (header, kind) in [
        ("BO_ 2048 TooLargeId: 8 ECU", InvalidMessage),
        ("BO_ 3221225473 NoCanId: 8 ECU", InvalidMessage),
        ("BO_ 2 TooLong: 1786 ECU", InvalidMessage),
        ("BO_ 2 NoLength ECU", InvalidMessage),
        ("BO_ 1 Again: 8 ECU", DuplicateMessage),
    ] {
        let last = "BO_ 3 Last: 8 ECU\n";
        let import = import(&format!("{GOOD}{header}\n{signal}{last}{signal}"));
        assert_eq!(import.source.len(), 2, "{header}");
        assert_eq!(names(message(&import, 1)), ["X"], "{header}");
        assert_eq!(names(message(&import, 3)), ["Y"], "{header}");
        assert_eq!(findings(&import), [(3, kind, DbcSeverity::Error)]);
    }
}

#[test]
fn a_signal_that_cannot_be_used_costs_only_itself() {
    use DbcDiagnosticKind::{InvalidMultiplex, InvalidSignal, InvalidValueType, SignalTooWide};
    for (signal, statement, line, kind) in [
        ("Y : 8|128@1+ (1,0) [0|0]", "", 3, SignalTooWide),
        ("Y : 8|0@1+ (1,0) [0|0]", "", 3, InvalidSignal),
        ("Y mX : 8|8@1+ (1,0) [0|0]", "", 3, InvalidSignal),
        // Read as an integer the value would be wrong.
        (
            "Y : 8|32@1- (1,0) [0|0]",
            "SIG_VALTYPE_ 1 Y : 7;",
            4,
            InvalidValueType,
        ),
        (
            "Y : 8|32@1- (1,0) [0|0]",
            "SIG_VALTYPE_ 1 Y : 1",
            4,
            InvalidValueType,
        ),
        // Shown always the value would be wrong.
        (
            "Y m1 : 8|8@1+ (1,0) [0|0]",
            "SG_MUL_VAL_ 1 Y M 5;",
            4,
            InvalidMultiplex,
        ),
        (
            "Y m1 : 8|8@1+ (1,0) [0|0]",
            "SG_MUL_VAL_ 1 Y;",
            4,
            InvalidMultiplex,
        ),
    ] {
        // Statements about the signal still find it.
        let text = format!(
            "{GOOD} SG_ {signal} \"\" ECU\n{statement}\n\
             VAL_ 1 Y 0 \"off\" ;\nCM_ SG_ 1 Y \"why\";\n"
        );
        let import = import(&text);
        assert_eq!(names(message(&import, 1)), ["X"], "{text}");
        assert_eq!(
            findings(&import),
            [(line, kind, DbcSeverity::Error)],
            "{text}"
        );
    }
    // Signals selected by an unusable multiplexor cannot be used either.
    let import = import(&format!(
        "{GOOD} SG_ M M : 8|80@1+ (1,0) [0|0] \"\" ECU\n SG_ Y m1 : 8|8@1+ (1,0) [0|0] \"\" ECU\n"
    ));
    assert_eq!(names(message(&import, 1)), ["X"]);
}

#[test]
fn labels_that_cannot_be_read_cost_only_labels() {
    use DbcDiagnosticKind::{InvalidValueTable, UnsupportedValue};
    for (statement, labels, kind) in [
        (
            "VAL_ 1 X 0.0 \"off\" 1e0 \"on\" ;",
            vec![(0, "off"), (1, "on")],
            None,
        ),
        (
            "VAL_ 1 X 0 \"off\" 18446744073709551615 \"n/a\" ;",
            vec![(0, "off")],
            Some((UnsupportedValue, DbcSeverity::Warning)),
        ),
        (
            "VAL_ 1 X 0 \"off\" 0.5 \"half\" ;",
            vec![(0, "off")],
            Some((UnsupportedValue, DbcSeverity::Warning)),
        ),
        (
            "VAL_ 1 X 0 \"off\" on ;",
            vec![],
            Some((InvalidValueTable, DbcSeverity::Error)),
        ),
        (
            "VAL_ 1 X 0 \"off\"",
            vec![],
            Some((InvalidValueTable, DbcSeverity::Error)),
        ),
    ] {
        let import = import(&format!(
            "{GOOD}{statement}\nBO_ 2 Next: 8 ECU\n SG_ Y : 0|8@1+ (1,0) [0|0] \"\" ECU\n"
        ));
        let table = &message(&import, 1).signals[0].value_table;
        let found: Vec<_> = table.iter().map(|e| (e.raw, e.label.as_str())).collect();
        assert_eq!(found, labels, "{statement}");
        let expected: Vec<_> = kind
            .map(|(kind, severity)| (3, kind, severity))
            .into_iter()
            .collect();
        assert_eq!(findings(&import), expected, "{statement}");
        assert_eq!(names(message(&import, 2)), ["Y"], "{statement}");
    }
}

#[test]
fn a_value_type_needs_no_colon_and_a_byte_order_mark_is_ignored() {
    for statement in [
        "SIG_VALTYPE_ 2 F 1;",
        "SIG_VALTYPE_ 2 F : 1;",
        "SIG_VALTYPE_ 2 F :1 ;",
    ] {
        let import = import(&format!(
            "\u{feff}BO_ 2 M: 8 ECU\n SG_ F : 0|32@1- (1,0) [0|0] \"\" ECU\n{statement}\n"
        ));
        assert!(import.diagnostics.is_empty(), "{statement}");
        let layout = message(&import, 2).signals[0].layout;
        assert_eq!(layout.value_type(), DbcValueType::Float32, "{statement}");
    }
}

#[test]
fn a_transport_message_is_decoded_but_never_sent_as_one_frame() {
    let import = import(
        "BO_ 2566834709 DM1: 1785 ECU\n SG_ Last : 14272|8@1+ (1,0) [0|0] \"\" ECU\n \
         SG_ Beyond : 14280|8@1+ (1,0) [0|0] \"\" ECU\n",
    );
    let id = CanId::extended(2_566_834_709 & 0x1fff_ffff).unwrap();
    let message = import.source.message(id).unwrap();
    assert_eq!(message.length, 1785);
    assert_eq!(names(message), ["Last"]);
    let mut payload = vec![0; 1785];
    payload[1784] = 42;
    let decoded = message.decode_payload_signals(&payload);
    assert_eq!(decoded[0].result.as_ref().unwrap().physical, 42.0);
    for flags in [CanFrameFlags::CLASSIC, CanFrameFlags::FD] {
        assert_eq!(
            message
                .encode_frame(id, flags, &[("Last", 1.0)])
                .unwrap_err(),
            DbcMessageEncodeError::UnrepresentableLength(1785)
        );
    }
}

/// Comment of message 1.
fn comment_of(import: &DbcImport) -> Option<String> {
    import.metadata[&CanId::standard(1).unwrap()]
        .description
        .clone()
}

#[test]
fn a_backslash_is_a_character_unless_it_escapes() {
    let description = |comment: &str, next: &str| {
        let text = format!("{GOOD}CM_ BO_ 1 {comment}\n{next}BO_ 2 Next: 8 ECU\n");
        let import = import(&text);
        assert_eq!(findings(&import), [], "{comment}");
        assert!(import.source.message(CanId::standard(2).unwrap()).is_some());
        comment_of(&import).unwrap()
    };
    for (comment, expected) in [
        (r#""C:\";"#, r"C:\"),
        (r#""C:\" ; "#, r"C:\"),
        (r#""C:\temp\new";"#, r"C:\temp\new"),
        (r#""C:\\temp\\";"#, r"C:\temp\"),
        (r#""say \"hi\"";"#, r#"say "hi""#),
        (r#""say \"hi\"; ok";"#, r#"say "hi"; ok"#),
        // The text goes on in the next line.
        ("\"first \\\";\nsecond\";", "first \";\nsecond"),
    ] {
        assert_eq!(description(comment, ""), expected, "{comment}");
        let more = "// \"note\n\nBA_DEF_ BO_ \"A\" STRING ;\n";
        assert_eq!(description(comment, more), expected, "{comment}");
    }
    // At the end of the file.
    let import = import(&format!("{GOOD}CM_ BO_ 1 \"D:\\\";"));
    assert_eq!(comment_of(&import).as_deref(), Some("D:\\"));
}

#[test]
fn what_makes_the_rest_unreadable_still_aborts() {
    // Nothing is left of this file.
    let error = import_dbc(DbcSourceId::new(1), true, "BO_ invalid\n").unwrap_err();
    assert_eq!(
        (error.line, error.kind),
        (1, DbcImportErrorKind::InvalidMessage)
    );
    for (statement, kind) in [
        ("CM_ \"open", DbcImportErrorKind::UnterminatedComment),
        (
            "VAL_ 1 X 0 \"open ;",
            DbcImportErrorKind::UnterminatedStatement,
        ),
        ("SIG_VALTYPE_ one X : 1;", DbcImportErrorKind::InvalidSignal),
        (
            "SG_MUL_VAL_ one X M 1-1;",
            DbcImportErrorKind::InvalidMultiplex,
        ),
    ] {
        let text = format!("{GOOD}{statement}\nBO_ 2 Next: 8 ECU\n");
        let error = import_dbc(DbcSourceId::new(1), true, &text).unwrap_err();
        assert_eq!((error.line, error.kind), (3, kind), "{statement}");
    }
}

#[test]
fn exact_integer_labels_do_not_round_or_underflow() {
    let parsed = import(&format!(
        r#"{GOOD}VAL_ 1 X 1.0000000000000001 "wrong" 1e-9999 "underflow" 2.50e1 "valid" ;
"#
    ));
    let table = &message(&parsed, 1).signals[0].value_table;
    assert_eq!(
        table
            .iter()
            .map(|e| (e.raw, e.label.as_str()))
            .collect::<Vec<_>>(),
        [(25, "valid")]
    );
    assert!(parsed
        .diagnostics
        .iter()
        .any(|d| d.kind == DbcDiagnosticKind::UnsupportedValue));
}
