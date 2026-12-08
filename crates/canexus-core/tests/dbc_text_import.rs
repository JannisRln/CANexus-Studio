use std::time::Duration;

use canexus_core::{
    can::{CanFrame, CanId},
    dbc::{
        import::{
            import_dbc, parse_dbc_source, DbcDiagnosticKind, DbcImportErrorKind, MAX_DIAGNOSTICS,
        },
        DbcCatalog, DbcChannel, DbcSourceId,
    },
    ingest::{BatchBudget, BoundedIngest, IngestConfig},
    session::{CaptureSession, FlushClock, SessionConfig},
    time::{ClockDomainId, TimestampResolution},
    virtual_can::{fixtures, VirtualCanAdapter},
    SourceId,
};

const DBC: &str = r#"
VERSION ""
NS_ :
    NS_DESC_
    CM_
    SIG_VALTYPE_
    SIGTYPE_VALTYPE_
BS_:
BU_: ECU

// BO_ 999 FakeInComment: 1 ECU
BO_ 291 Engine: 8 ECU
 SG_ Speed : 0|16@1+ (0.1,-40) [0|1000] "km h" ECU
 SG_ SignedTemp : 16|8@1- (1,0) [-128|127] "degC" ECU
"#;

fn parse(
    text: &str,
) -> Result<
    canexus_core::dbc::DbcSource<canexus_core::dbc::import::DbcMessage>,
    canexus_core::dbc::import::DbcImportError,
> {
    parse_dbc_source(DbcSourceId::new(1), true, text)
}

#[test]
fn imports_integer_message_and_decodes_a_virtual_capture() {
    let source = SourceId::new(3);
    let dbc = parse(DBC).unwrap();
    assert_eq!(dbc.len(), 1);
    let fixture_script = fixtures::mixed_classic_fd();
    let fixture = fixture_script[0];
    let mut adapter = VirtualCanAdapter::new(
        source,
        ClockDomainId::new(1),
        TimestampResolution::new(1_000, 1).unwrap(),
        &fixture_script[..1],
    )
    .unwrap();
    adapter.start().unwrap();

    let config = SessionConfig {
        ingest: IngestConfig::new(1, 2, 1).unwrap(),
        flush_after: Duration::from_millis(20),
        stop_grace: Duration::from_millis(20),
        clock: FlushClock::Manual,
    };
    let budget = BatchBudget::new(BoundedIngest::<CanFrame>::batch_bytes(config.ingest).unwrap());
    let session = CaptureSession::start(config, budget, &[source]).unwrap();
    let receiver = session.subscribe(source, 1).unwrap();
    let input = session.input();
    assert!(input
        .poll_virtual(input.generation(), &mut adapter, fixture.at_tick)
        .unwrap());
    let delivery = receiver.recv_timeout(Duration::from_secs(2)).unwrap();
    let observed = &delivery.batch.events()[0];

    let catalog = DbcCatalog::new(
        DbcChannel {
            source,
            channel: fixture.channel,
        },
        vec![dbc],
    )
    .unwrap();
    let interpretation = catalog.default_interpretation(observed).unwrap();
    assert_eq!(interpretation.can_id, fixture.frame.id());
    let speed = &interpretation.definition.signals[0];
    assert_eq!(speed.name, "Speed");
    assert_eq!(speed.unit, "km h");
    let raw = speed.layout.decode(&observed.value).unwrap();
    assert_eq!(
        raw,
        canexus_core::dbc::signal::DbcRawValue::Unsigned(0x3412)
    );
    assert_eq!(speed.conversion.convert(raw).unwrap().physical, 1293.0);
    let signed = &interpretation.definition.signals[1];
    assert_eq!(signed.layout.required_bytes(), 3);
    assert_eq!(session.stop().sources[0].ingest.accepted_events, 1);
}

#[test]
fn extended_and_standard_ids_with_equal_bits_remain_distinct() {
    let text = concat!(
        "BO_ 291 Standard: 1 ECU\n",
        "BO_ 2147483939 Extended: 1 ECU\n"
    );
    let source = parse(text).unwrap();
    assert_eq!(source.len(), 2);
}

#[test]
fn rejects_duplicate_message_and_signal_definitions() {
    let duplicate_message = concat!("BO_ 291 One: 1 ECU\n", "BO_ 291 Two: 1 ECU\n");
    assert_eq!(
        parse(duplicate_message).unwrap_err().kind,
        DbcImportErrorKind::DuplicateMessage
    );

    let duplicate_signal = concat!(
        "BO_ 291 One: 1 ECU\n",
        " SG_ X : 0|1@1+ (1,0) [0|1] \"\" ECU\n",
        " SG_ X : 1|1@1+ (1,0) [0|1] \"\" ECU\n"
    );
    assert_eq!(
        parse(duplicate_signal).unwrap_err().kind,
        DbcImportErrorKind::DuplicateSignal
    );
}

#[test]
fn rejects_invalid_geometry_scaling_and_payload_bounds() {
    for (text, expected) in [
        (
            "BO_ 291 M: 1 ECU\n SG_ X : 0|0@1+ (1,0) [0|1] \"\" ECU\n",
            DbcImportErrorKind::InvalidSignal,
        ),
        (
            "BO_ 291 M: 1 ECU\n SG_ X : 8|8@1+ (1,0) [0|1] \"\" ECU\n",
            DbcImportErrorKind::SignalOutOfMessage,
        ),
        (
            "BO_ 291 M: 1 ECU\n SG_ X : 0|1@1+ (NaN,0) [0|1] \"\" ECU\n",
            DbcImportErrorKind::InvalidSignal,
        ),
        (
            "BO_ 291 M: 1 ECU\n SG_ X : 0|1@1+ (1,0) [0|1] \"unterminated ECU\n",
            DbcImportErrorKind::UnterminatedString,
        ),
    ] {
        let error = parse(text).unwrap_err();
        assert_eq!(error.kind, expected, "{text}");
        assert!(error.line > 0);
    }
}

#[test]
fn accepts_multiplexed_and_explicit_float_signals() {
    let multiplexed = concat!(
        "BO_ 291 M: 1 ECU\n",
        " SG_ S M : 0|1@1+ (1,0) [0|1] \"\" ECU\n",
        " SG_ X m0 : 1|1@1+ (1,0) [0|1] \"\" ECU\n"
    );
    assert_eq!(parse(multiplexed).unwrap().len(), 1);

    let floating = concat!(
        "BO_ 291 M: 8 ECU\n",
        " SG_ X : 0|32@1+ (1,0) [0|1] \"\" ECU\n",
        "SIG_VALTYPE_ 291 X : 1;\n"
    );
    assert_eq!(parse(floating).unwrap().len(), 1);
}

#[test]
fn comments_and_unrelated_directives_do_not_create_messages() {
    let source = parse("// BO_ 291 Ignored: 8 ECU\nCM_ BO_ 1;\n").unwrap();
    assert!(source.is_empty());
}

#[test]
fn ignores_frames_mentioned_inside_multiline_comments_and_similar_directives() {
    let text = concat!(
        "CM_ BO_ 1 \"A comment mentions; BO_ 292 Fake: 8 ECU\n",
        "SG_ Ghost : 0|1@1+ (1,0) [0|1] \"\" ECU\n",
        "still comment\";\n",
        "BO_TX_BU_ 291 ECU;\n",
        "BO_ 291 Real: 1 ECU\n",
        "SG_MUL_VAL_ 291 X M 0-1;\n",
        "SG_ X : 0|1@1+ (1,0) [0|1] \"\" ECU\n"
    );
    let source = parse(text).unwrap();
    assert_eq!(source.len(), 1);
}

#[test]
fn rejects_unterminated_multiline_comment_at_its_opening_line() {
    let error = parse("BO_ 291 M: 1 ECU\nCM_ BO_ 291 \"never closed\n").unwrap_err();
    assert_eq!(error.line, 2);
    assert_eq!(error.kind, DbcImportErrorKind::UnterminatedComment);
}

#[test]
fn validates_all_value_type_ids_and_signal_references() {
    let invalid_packed_id = concat!(
        "BO_ 291 M: 1 ECU\n",
        " SG_ X : 0|1@1+ (1,0) [0|1] \"\" ECU\n",
        "SIG_VALTYPE_ 2684354560 X : 0;\n"
    );
    assert_eq!(
        parse(invalid_packed_id).unwrap_err().kind,
        DbcImportErrorKind::InvalidMessage
    );

    let unknown_type_zero = concat!(
        "BO_ 291 M: 1 ECU\n",
        " SG_ X : 0|1@1+ (1,0) [0|1] \"\" ECU\n",
        "SIG_VALTYPE_ 291 Missing : 0;\n"
    );
    assert_eq!(
        parse(unknown_type_zero).unwrap_err().kind,
        DbcImportErrorKind::UnknownValueTypeSignal
    );
}

#[test]
fn malformed_geometry_with_empty_or_unicode_byte_order_is_rejected_without_panicking() {
    for geometry in ["0|1@+", "0|1@λ+"] {
        let text = format!("BO_ 291 M: 1 ECU\n SG_ X : {geometry} (1,0) [0|1] \"\" ECU\n");
        assert_eq!(
            parse(&text).unwrap_err().kind,
            DbcImportErrorKind::InvalidSignal
        );
    }
}

#[test]
fn global_and_whitespace_separated_multiline_comments_cannot_create_definitions() {
    for opener in [
        "CM_ \"global",
        "CM_\tBO_ 291 \"message",
        "CM_  SG_ 291 X \"signal",
    ] {
        let text = format!(
            "NS_ :\n    CM_\n{opener}\nBO_ 292 Ghost: 8 ECU\n\
             SG_ Ghost : 0|1@1+ (1,0) [0|1] \"\" ECU\n\
             end\";\nBO_ 291 Real: 1 ECU\n"
        );
        let source = parse(&text).unwrap();
        assert_eq!(source.len(), 1, "{opener}");
    }
}

#[test]
fn unterminated_global_comment_reports_its_opening_line() {
    let error = parse("NS_ :\n    CM_\nCM_\t\"unterminated\nBO_ 292 Ghost: 8 ECU\n").unwrap_err();
    assert_eq!(error.line, 3);
    assert_eq!(error.kind, DbcImportErrorKind::UnterminatedComment);
}

#[test]
fn namespace_symbols_are_not_value_type_declarations() {
    let text = concat!(
        "NS_ :\n",
        "    SIG_VALTYPE_\n",
        "    SIGTYPE_VALTYPE_\n",
        "BS_:\n",
        "BU_: ECU\n",
        "BO_ 291 M: 1 ECU\n",
        " SG_ X : 0|1@1+ (1,0) [0|1] \"\" ECU\n",
        "SIG_VALTYPE_ 291 X : 0;\n"
    );
    assert_eq!(parse(text).unwrap().len(), 1);

    let malformed = "NS_ :\n    SIG_VALTYPE_\nBS_:\nSIG_VALTYPE_\n";
    let error = parse(malformed).unwrap_err();
    assert_eq!(error.line, 4);
    assert_eq!(error.kind, DbcImportErrorKind::InvalidSignal);
}

#[test]
fn message_and_signal_metadata_preserves_declared_locations_and_comments() {
    let text = concat!(
        "CM_ SG_ 291 Value \"Before declaration\";\n",
        "BO_ 291 Primary: 1 ECU\n",
        " SG_ Value : 0|8@1+ (1,0) [0|255] \"\" ECU\n",
        "BO_ 2147483939 Extended: 1 ECU\n",
        " SG_ Value : 0|8@1+ (1,0) [0|255] \"\" ECU\n",
        "CM_ BO_ 291 \"First line; with \\\"quote\\\"\n",
        "BO_ 999 Still inside comment\n",
        "last line\";\n",
        "CM_ BO_ 2147483939 \"Extended only\";\n",
        "CM_ SG_ 2147483939 Value \"Extended value\";\n",
        "CM_ SG_ 291 Value \"Duplicate\";\n",
        "CM_ SG_ 291 Missing \"No definition\";\n",
        "CM_ BO_ 291;\n"
    );
    let report = import_dbc(DbcSourceId::new(1), true, text).unwrap();
    assert_eq!(report.source.len(), 2);
    let primary = &report.metadata[&CanId::standard(291).unwrap()];
    assert_eq!(primary.line, 2);
    assert_eq!(
        primary.description.as_deref(),
        Some("First line; with \"quote\"\nBO_ 999 Still inside comment\nlast line")
    );
    let signal = &primary.signals["Value"];
    assert_eq!(signal.line, 3);
    assert_eq!(signal.description.as_deref(), Some("Before declaration"));
    let extended = &report.metadata[&CanId::extended(291).unwrap()];
    assert_eq!(extended.line, 4);
    assert_eq!(extended.description.as_deref(), Some("Extended only"));
    assert_eq!(
        extended.signals["Value"].description.as_deref(),
        Some("Extended value")
    );
    assert_eq!(extended.signals["Value"].line, 5);
    assert_eq!(
        report
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.kind)
            .collect::<Vec<_>>(),
        [
            DbcDiagnosticKind::DuplicateComment,
            DbcDiagnosticKind::UnknownCommentTarget,
            DbcDiagnosticKind::InvalidComment,
        ]
    );
    assert!(report.first_error.is_none());
}

#[test]
fn strict_import_rejects_errors_even_after_diagnostic_storage_is_full() {
    use std::fmt::Write as _;

    let mut text = String::from("BO_ 291 M: 1 ECU\n SG_ Value : 0|8@1+ (1,0) [0|255] \"\" ECU\n");
    // Duplicate value table declarations are warnings, filling the report
    // before finish_message discovers the out-of-payload signal below.
    for _ in 0..=MAX_DIAGNOSTICS {
        writeln!(text, "VAL_ 291 Value 1 \"One\";").unwrap();
    }
    text.push_str("BO_ 292 Bad: 1 ECU\n SG_ Bad : 8|8@1+ (1,0) [0|255] \"\" ECU\n");
    let report = import_dbc(DbcSourceId::new(1), true, &text).unwrap();
    assert!(report.diagnostics_truncated);
    assert_eq!(report.diagnostics.len(), MAX_DIAGNOSTICS);
    let error = report.first_error.unwrap();
    assert_eq!(error.kind, DbcImportErrorKind::SignalOutOfMessage);
    assert_eq!(error.line, text.lines().count());
    assert_eq!(parse(&text).unwrap_err(), error);
    let bad = &report.metadata[&CanId::standard(292).unwrap()];
    assert_eq!(bad.signals["Bad"].line, error.line);
}

#[test]
fn accepts_whitespace_around_dbc_punctuation_and_escaped_units() {
    let text = concat!(
        "BO_ 291 Primary :2 ECU\n",
        " SG_ Value: 0 | 8 @ 1 + ( 2.5 , -1 ) [ -1 | 636.5 ] \"m\\\"s\" ECU\n",
        "BO_ 2147483939 Extended:4 ECU\n",
        " SG_ Float:0|32@1+(1,0)[0|1]\"\" ECU\n",
        "SIG_VALTYPE_ 2147483939 Float: 1 ;\n"
    );
    let report = import_dbc(DbcSourceId::new(1), true, text).unwrap();
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    let primary = report
        .source
        .message(CanId::standard(291).unwrap())
        .unwrap();
    assert_eq!(primary.signals[0].unit, "m\"s");
    assert_eq!(primary.signals[0].minimum, -1.0);
    assert_eq!(primary.signals[0].maximum, 636.5);
    let ext = report
        .source
        .message(CanId::extended(291).unwrap())
        .unwrap();
    assert_eq!(
        ext.signals[0].layout.value_type(),
        canexus_core::dbc::signal::DbcValueType::Float32
    );
    assert_eq!(report.source.messages().count(), 2);
    assert_eq!(report.source.into_messages().count(), 2);
}

#[test]
fn malformed_signal_ranges_are_not_silently_replaced_by_zeroes() {
    for range in ["[oops|9]", "[NaN|9]", "[0|inf]", "[0 9]"] {
        let text = format!("BO_ 1 M: 1 ECU\n SG_ X:0|8@1+(1,0){range}\"\" ECU\n");
        assert_eq!(
            parse(&text).unwrap_err().kind,
            DbcImportErrorKind::InvalidSignal
        );
    }
}

#[test]
fn quoted_multiline_value_label_cannot_start_a_new_dbc_declaration() {
    let text = concat!(
        "BO_ 291 M: 1 ECU\n",
        " SG_ X : 0|8@1+ (1,0) [0|255] \"\" ECU\n",
        "VAL_ 291 X 1 \"First line\n",
        "BO_ 292 inside the label\n",
        "\n",
        "// still part of the label\";\n"
    );
    let report = import_dbc(DbcSourceId::new(1), true, text).unwrap();
    assert!(report.diagnostics.is_empty());
    assert_eq!(report.source.len(), 1);
    let message = report
        .source
        .message(CanId::standard(291).unwrap())
        .unwrap();
    assert_eq!(
        message.signals[0].value_table[0].label,
        "First line\nBO_ 292 inside the label\n\n// still part of the label"
    );
}
