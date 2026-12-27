//! REQ-DBC-002 / REQ-DBC-004 fixtures: float signals, multiplexing, value
//! tables, encoding and diagnostics. All DBC text is fabricated.

use canexus_core::{
    can::{CanFrame, CanFrameFlags, CanId},
    dbc::{
        codec::DbcMessageEncodeError,
        import::{
            import_dbc, parse_dbc_source, DbcDiagnosticKind, DbcImport, DbcImportErrorKind,
            DbcMessage, DbcSeverity, MAX_LABEL_BYTES, MAX_MULTIPLEX_RANGES, MAX_VALUE_ENTRIES,
        },
        signal::{DbcDecodeError, DbcEncodeError, DbcRawValue, DbcSignalRaw},
        DbcCatalog, DbcChannel, DbcSourceId,
    },
    event::{ChannelId, EventDirection, Observed, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};

fn import(text: &str) -> DbcImport {
    import_dbc(DbcSourceId::new(1), true, text).unwrap()
}

/// Looks up a message by standard ID through a one-source catalog.
fn message(text: &str, id: u16) -> DbcMessage {
    let import = import(text);
    let source = import.source;
    let channel = DbcChannel {
        source: SourceId::new(1),
        channel: ChannelId::new(0),
    };
    let catalog = DbcCatalog::new(channel, vec![source]).unwrap();
    let observed = Observed {
        id: RawEventId {
            source: channel.source,
            sequence: 0,
        },
        channel: channel.channel,
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(1),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(CanId::standard(id).unwrap(), CanFrameFlags::CLASSIC, 0, &[]).unwrap(),
    };
    catalog
        .default_interpretation(&observed)
        .unwrap()
        .definition
        .clone()
}

fn frame(id: u16, data: &[u8]) -> CanFrame {
    let (flags, dlc) = if data.len() <= 8 {
        (CanFrameFlags::CLASSIC, data.len() as u8)
    } else {
        let dlc = (9..=15u8)
            .find(|&dlc| {
                canexus_core::can::payload_len_from_dlc(canexus_core::can::CanFormat::Fd, dlc)
                    == Some(data.len() as u8)
            })
            .unwrap();
        (CanFrameFlags::FD, dlc)
    };
    CanFrame::new(CanId::standard(id).unwrap(), flags, dlc, data).unwrap()
}

fn kinds(import: &DbcImport) -> Vec<(DbcDiagnosticKind, Option<&str>)> {
    import
        .diagnostics
        .iter()
        .map(|d| (d.kind, d.signal.as_deref()))
        .collect()
}

fn physical(message: &DbcMessage, frame: &CanFrame, name: &str) -> Option<f64> {
    message
        .decode(frame)
        .unwrap()
        .into_iter()
        .find(|v| v.signal.name == name)
        .map(|v| v.physical)
}

const FLOATS: &str = r#"
BO_ 100 Floats: 16 ECU
 SG_ F32le : 0|32@1- (1,0) [0|0] "" ECU
 SG_ F32be : 39|32@0+ (2,1) [0|0] "" ECU
 SG_ F64le : 64|64@1+ (1,0) [0|0] "" ECU
BO_ 101 Wide: 8 ECU
 SG_ F64be : 7|64@0- (0.5,0) [0|0] "m" ECU
SIG_VALTYPE_ 100 F32le : 1;
SIG_VALTYPE_ 100 F32be : 1;
SIG_VALTYPE_ 100 F64le : 2;
SIG_VALTYPE_ 101 F64be : 2;
"#;

#[test]
fn float_little_and_big_endian_decode_and_encode() {
    let report = import(FLOATS);
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    let floats = message(FLOATS, 100);

    let mut data = [0u8; 16];
    data[0..4].copy_from_slice(&1.5f32.to_le_bytes());
    data[4..8].copy_from_slice(&(-2.25f32).to_be_bytes());
    data[8..16].copy_from_slice(&1.0e100f64.to_le_bytes());
    let decoded = floats.decode(&frame(100, &data)).unwrap();
    assert_eq!(decoded.len(), 3);
    assert_eq!(decoded[0].raw, DbcSignalRaw::Float(1.5));
    assert_eq!(decoded[0].physical, 1.5);
    assert_eq!(decoded[1].raw, DbcSignalRaw::Float(-2.25));
    assert_eq!(decoded[1].physical, -2.25 * 2.0 + 1.0);
    assert_eq!(decoded[2].physical, 1.0e100);
    assert_eq!(decoded[0].label, None);

    let payload = floats
        .encode_payload(&[("F32le", 1.5), ("F32be", -3.5), ("F64le", 1.0e100)])
        .unwrap();
    assert_eq!(&payload[0..4], &1.5f32.to_le_bytes());
    assert_eq!(&payload[4..8], &(-2.25f32).to_be_bytes());
    assert_eq!(&payload[8..16], &1.0e100f64.to_le_bytes());

    let wide = message(FLOATS, 101);
    let payload = wide.encode_payload(&[("F64be", 3.25)]).unwrap();
    assert_eq!(payload, 6.5f64.to_be_bytes());
    assert_eq!(physical(&wide, &frame(101, &payload), "F64be"), Some(3.25));
}

#[test]
fn float_non_finite_payloads_and_values_are_typed_errors() {
    let floats = message(FLOATS, 100);
    let mut data = [0u8; 16];
    data[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert_eq!(
        floats.decode(&frame(100, &data)).unwrap_err(),
        DbcDecodeError::NonFiniteResult
    );
    data[0..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert_eq!(
        floats.decode(&frame(100, &data)).unwrap_err(),
        DbcDecodeError::NonFiniteResult
    );
    let error = floats.encode_payload(&[("F32le", 1.0e300)]).unwrap_err();
    assert_eq!(
        error,
        DbcMessageEncodeError::Signal {
            signal: "F32le".into(),
            error: DbcEncodeError::OutOfRange
        }
    );
    assert!(matches!(
        floats.encode_payload(&[("F32le", f64::NAN)]),
        Err(DbcMessageEncodeError::Signal {
            error: DbcEncodeError::NonFiniteValue,
            ..
        })
    ));
}

#[test]
fn float_width_mismatch_is_reported_and_isolated() {
    let text = concat!(
        "BO_ 1 Bad: 8 ECU\n",
        " SG_ Short : 0|16@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Fine : 16|8@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 2 Good: 4 ECU\n",
        " SG_ Ok : 0|32@1+ (1,0) [0|0] \"\" ECU\n",
        "SIG_VALTYPE_ 1 Short : 1;\n",
        "SIG_VALTYPE_ 2 Ok : 1;\n",
        "SIG_VALTYPE_ 2 Ok : 2;\n"
    );
    let report = import(text);
    assert_eq!(
        kinds(&report),
        vec![
            (DbcDiagnosticKind::ConflictingValueType, Some("Ok")),
            (DbcDiagnosticKind::InvalidFloatLength, Some("Short")),
        ]
    );
    assert_eq!(message(text, 1).signals.len(), 1);
    assert_eq!(message(text, 2).signals.len(), 1);
}

const MUX: &str = r#"
BO_ 200 Muxed: 8 ECU
 SG_ Sel M : 0|8@1+ (1,0) [0|0] "" ECU
 SG_ A m0 : 8|8@1+ (1,0) [0|0] "" ECU
 SG_ B m1 : 8|8@1- (0.5,0) [0|0] "" ECU
 SG_ C : 16|8@1+ (1,0) [0|0] "" ECU
 SG_ D m1 : 24|8@1+ (1,0) [0|0] "" ECU
"#;

#[test]
fn simple_multiplexing_selects_only_active_signals() {
    let report = import(MUX);
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    let muxed = message(MUX, 200);
    let names = |data: &[u8]| -> Vec<String> {
        muxed
            .decode(&frame(200, data))
            .unwrap()
            .iter()
            .map(|v| v.signal.name.clone())
            .collect()
    };
    assert_eq!(names(&[0, 7, 9, 11, 0, 0, 0, 0]), ["Sel", "A", "C"]);
    assert_eq!(names(&[1, 0xfe, 9, 11, 0, 0, 0, 0]), ["Sel", "B", "C", "D"]);
    assert_eq!(names(&[2, 7, 9, 11, 0, 0, 0, 0]), ["Sel", "C"]);
    assert_eq!(
        physical(&muxed, &frame(200, &[1, 0xfe, 0, 0, 0, 0, 0, 0]), "B"),
        Some(-1.0)
    );
    assert!(muxed.signals[0].is_multiplexor);
    assert!(muxed.signals[1].multiplex.is_some());
    assert!(muxed.signals[3].multiplex.is_none());
}

#[test]
fn encoding_sets_the_multiplexor_automatically_and_detects_conflicts() {
    let muxed = message(MUX, 200);
    let payload = muxed.encode_payload(&[("B", -1.0), ("C", 9.0)]).unwrap();
    assert_eq!(payload, [1, 0xfe, 9, 0, 0, 0, 0, 0]);
    let payload = muxed.encode_payload(&[("A", 5.0)]).unwrap();
    assert_eq!(payload[0], 0);
    // Explicit multiplexor values must agree with the selected signals.
    assert!(muxed.encode_payload(&[("Sel", 1.0), ("B", 1.0)]).is_ok());
    for values in [vec![("A", 1.0), ("B", 1.0)], vec![("Sel", 0.0), ("B", 1.0)]] {
        assert_eq!(
            muxed.encode_payload(&values).unwrap_err(),
            DbcMessageEncodeError::MultiplexConflict {
                multiplexor: "Sel".into()
            }
        );
    }
    // Signals sharing a multiplexor value coexist.
    assert!(muxed.encode_payload(&[("B", 1.0), ("D", 2.0)]).is_ok());
}

const EXTENDED: &str = r#"
BO_ 300 Ext: 8 ECU
 SG_ Sel M : 0|8@1+ (1,0) [0|0] "" ECU
 SG_ Sub m1M : 8|8@1+ (1,0) [0|0] "" ECU
 SG_ X m0 : 16|8@1+ (1,0) [0|0] "" ECU
 SG_ Y m0 : 16|8@1+ (1,0) [0|0] "" ECU
SG_MUL_VAL_ 300 Sub Sel 1-2;
SG_MUL_VAL_ 300 X Sub 3-4, 7-7;
SG_MUL_VAL_ 300 Y Sub 5-6;
"#;

#[test]
fn extended_multiplexing_supports_ranges_and_nesting() {
    let report = import(EXTENDED);
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    let ext = message(EXTENDED, 300);
    let names = |sel: u8, sub: u8| -> Vec<String> {
        ext.decode(&frame(300, &[sel, sub, 42, 0, 0, 0, 0, 0]))
            .unwrap()
            .iter()
            .map(|v| v.signal.name.clone())
            .collect()
    };
    assert_eq!(names(1, 3), ["Sel", "Sub", "X"]);
    assert_eq!(names(2, 4), ["Sel", "Sub", "X"]);
    assert_eq!(names(2, 7), ["Sel", "Sub", "X"]);
    assert_eq!(names(1, 5), ["Sel", "Sub", "Y"]);
    assert_eq!(names(1, 8), ["Sel", "Sub"]);
    // Sub is inactive unless Sel is 1 or 2, which hides its dependants too.
    assert_eq!(names(0, 3), ["Sel"]);
    assert_eq!(names(3, 3), ["Sel"]);

    let payload = ext.encode_payload(&[("Y", 9.0)]).unwrap();
    assert_eq!(payload, [1, 5, 9, 0, 0, 0, 0, 0]);
    let payload = ext.encode_payload(&[("X", 9.0), ("Sub", 7.0)]).unwrap();
    assert_eq!(payload, [1, 7, 9, 0, 0, 0, 0, 0]);
    assert!(matches!(
        ext.encode_payload(&[("X", 1.0), ("Y", 1.0)]),
        Err(DbcMessageEncodeError::MultiplexConflict { .. })
    ));
}

#[test]
fn multiplex_definition_errors_are_reported_per_message() {
    let text = concat!(
        "BO_ 1 NoMux: 8 ECU\n",
        " SG_ Orphan m0 : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Plain : 8|8@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 2 TwoMux: 8 ECU\n",
        " SG_ M1 M : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ M2 M : 8|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Ok m0 : 16|8@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 3 Cycle: 8 ECU\n",
        " SG_ P m0M : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Q m0M : 8|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Leaf m0 : 16|8@1+ (1,0) [0|0] \"\" ECU\n",
        "SG_MUL_VAL_ 3 P Q 0-0;\n",
        "SG_MUL_VAL_ 3 Q P 0-0;\n",
        "SG_MUL_VAL_ 3 Leaf Q 0-0;\n",
        "BO_ 4 Misc: 8 ECU\n",
        " SG_ Sel M : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Flt m0M : 8|32@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Kid m0 : 40|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Lost m1 : 48|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Plain : 56|8@1+ (1,0) [0|0] \"\" ECU\n",
        "SIG_VALTYPE_ 4 Flt : 1;\n",
        "SG_MUL_VAL_ 4 Kid Flt 0-0;\n",
        "SG_MUL_VAL_ 4 Lost Nope 0-0;\n",
        "SG_MUL_VAL_ 4 Plain Sel 0-0;\n",
        "SG_MUL_VAL_ 4 Kid Sel 0-0;\n",
        "SG_MUL_VAL_ 4 Missing Sel 0-0;\n",
        "SG_MUL_VAL_ 99 Missing Sel 0-0;\n",
        "BO_ 5 Self: 8 ECU\n",
        " SG_ Me m0M : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        "SG_MUL_VAL_ 5 Me Me 0-0;\n"
    );
    let report = import(text);
    let find = |kind, signal: &str| {
        report
            .diagnostics
            .iter()
            .any(|d| d.kind == kind && d.signal.as_deref() == Some(signal))
    };
    assert!(find(
        DbcDiagnosticKind::MultiplexedWithoutMultiplexor,
        "Orphan"
    ));
    assert!(find(DbcDiagnosticKind::MultipleMultiplexors, "M2"));
    assert!(find(DbcDiagnosticKind::MultiplexCycle, "P"));
    assert!(find(DbcDiagnosticKind::MultiplexCycle, "Q"));
    assert!(find(DbcDiagnosticKind::MultiplexCycle, "Leaf"));
    assert!(find(DbcDiagnosticKind::InvalidMultiplexor, "Kid"));
    assert!(find(DbcDiagnosticKind::UnknownMultiplexor, "Lost"));
    assert!(find(
        DbcDiagnosticKind::ExtendedMultiplexOnPlainSignal,
        "Plain"
    ));
    assert!(find(DbcDiagnosticKind::DuplicateExtendedMultiplex, "Kid"));
    assert!(find(DbcDiagnosticKind::UnknownMultiplexSignal, "Missing"));
    assert!(find(DbcDiagnosticKind::MultiplexCycle, "Me"));
    assert_eq!(report.source.len(), 5);

    let names = |id| -> Vec<String> {
        message(text, id)
            .signals
            .iter()
            .map(|s| s.name.clone())
            .collect()
    };
    assert_eq!(names(1), ["Plain"]);
    assert_eq!(names(2), ["M1", "Ok"]);
    assert!(names(3).is_empty());
    assert_eq!(names(4), ["Sel", "Flt", "Plain"]);
    assert!(names(5).is_empty());
    for d in &report.diagnostics {
        assert!(d.line > 0);
        assert!(d.message.is_some());
    }
}

const TABLES: &str = r#"
VAL_TABLE_ OnOff 1 "On" 0 "Off" ;
VAL_TABLE_ Gear 0 "N" 1 "Say \"one\"" -1 "R" 0 "Dup";
BO_ 400 Tabs: 8 ECU
 SG_ State : 0|2@1+ (1,0) [0|3] "" ECU
 SG_ Dir : 8|8@1- (1,0) [-128|127] "" ECU
 SG_ Plain : 16|8@1+ (1,0) [0|255] "" ECU
BO_ 401 Other: 1 ECU
 SG_ Z : 0|8@1+ (1,0) [0|255] "" ECU
VAL_ 400 State 0 "Off" 1 "On"
  2 "Err" 3 "n/a" ;
VAL_ 400 Dir -1 "Reverse" 0 "Neutral" 1 "Forward" ;
VAL_ 400 Dir 5 "Late" ;
VAL_ 400 Plain 7 "Seven" 7 "Again" ;
VAL_ 400 Ghost 1 "x" ;
VAL_ 999 Z 1 "x" ;
VAL_ EnvVar 1 "ignored" ;
"#;

#[test]
fn value_tables_label_raw_values() {
    let report = import(TABLES);
    assert_eq!(
        kinds(&report),
        vec![
            (DbcDiagnosticKind::DuplicateSignalValueTable, Some("Dir")),
            (DbcDiagnosticKind::DuplicateValueEntry, Some("Plain")),
            (DbcDiagnosticKind::UnknownValueTableSignal, Some("Ghost")),
            (DbcDiagnosticKind::UnknownValueTableSignal, Some("Z")),
            (DbcDiagnosticKind::DuplicateValueEntry, Some("Gear")),
        ]
    );
    // Reporting on one message does not remove the others.
    assert_eq!(report.source.len(), 2);
    assert_eq!(report.value_tables.len(), 2);
    let gear = &report.value_tables[1];
    assert_eq!(gear.name, "Gear");
    assert_eq!(
        gear.entries
            .iter()
            .map(|e| (e.raw, e.label.as_str()))
            .collect::<Vec<_>>(),
        vec![(-1, "R"), (0, "N"), (1, "Say \"one\"")]
    );

    let tabs = message(TABLES, 400);
    let decoded = tabs
        .decode(&frame(400, &[2, 0xff, 7, 0, 0, 0, 0, 0]))
        .unwrap();
    assert_eq!(decoded[0].label, Some("Err"));
    assert_eq!(decoded[1].label, Some("Reverse"));
    assert_eq!(decoded[1].physical, -1.0);
    assert_eq!(decoded[2].label, Some("Seven"));
    let decoded = tabs.decode(&frame(400, &[1, 9, 0, 0, 0, 0, 0, 0])).unwrap();
    assert_eq!(decoded[0].label, Some("On"));
    assert_eq!(decoded[1].label, None);
    assert_eq!(
        tabs.signals[0].label(DbcSignalRaw::Integer(DbcRawValue::Unsigned(u64::MAX))),
        None
    );
}

#[test]
fn encode_decode_round_trip_over_all_values() {
    let text = concat!(
        "BO_ 500 Rt: 8 ECU\n",
        " SG_ U11 : 3|11@1+ (0.5,-10) [0|0] \"\" ECU\n",
        " SG_ S12 : 30|12@0- (0.25,-10) [0|0] \"\" ECU\n",
        " SG_ S5 : 40|5@1- (3,7) [0|0] \"\" ECU\n",
        " SG_ U8 : 55|8@0+ (1,0) [0|0] \"\" ECU\n"
    );
    let msg = message(text, 500);
    assert_eq!(msg.signals.len(), 4);
    for raw in 0..2048i64 {
        let value = raw as f64 * 0.5 - 10.0;
        let payload = msg.encode_payload(&[("U11", value)]).unwrap();
        let decoded = msg.decode(&frame(500, &payload)).unwrap();
        assert_eq!(
            decoded[0].raw,
            DbcSignalRaw::Integer(DbcRawValue::Unsigned(raw as u64))
        );
        assert_eq!(decoded[0].physical, value);
    }
    for raw in -2048..2048i64 {
        let value = raw as f64 * 0.25 - 10.0;
        let payload = msg.encode_payload(&[("S12", value)]).unwrap();
        let decoded = msg.decode(&frame(500, &payload)).unwrap();
        assert_eq!(
            decoded[1].raw,
            DbcSignalRaw::Integer(DbcRawValue::Signed(raw))
        );
        assert_eq!(decoded[1].physical, value);
        // Neighbouring signals stay at raw zero.
        assert_eq!(
            decoded[0].raw,
            DbcSignalRaw::Integer(DbcRawValue::Unsigned(0))
        );
    }
    for raw in -16..16i64 {
        let value = raw as f64 * 3.0 + 7.0;
        let payload = msg.encode_payload(&[("S5", value)]).unwrap();
        let decoded = msg.decode(&frame(500, &payload)).unwrap();
        assert_eq!(
            decoded[2].raw,
            DbcSignalRaw::Integer(DbcRawValue::Signed(raw))
        );
    }
    for raw in 0..256u64 {
        let payload = msg.encode_payload(&[("U8", raw as f64)]).unwrap();
        assert_eq!(payload[6], raw as u8);
        let decoded = msg.decode(&frame(500, &payload)).unwrap();
        assert_eq!(
            decoded[3].raw,
            DbcSignalRaw::Integer(DbcRawValue::Unsigned(raw))
        );
    }
    // Rounding is to nearest; ties go away from zero.
    let payload = msg.encode_payload(&[("U8", 3.4)]).unwrap();
    assert_eq!(payload[6], 3);
    let payload = msg.encode_payload(&[("U8", 3.5)]).unwrap();
    assert_eq!(payload[6], 4);
}

#[test]
fn round_trip_across_many_geometries_leaves_other_bits_clear() {
    let mut checked = 0;
    for start in 0..64u16 {
        for length in [1u8, 2, 5, 8, 11, 16, 24, 31, 32, 33, 48, 63, 64] {
            for (order, sign) in [(1, '+'), (1, '-'), (0, '+'), (0, '-')] {
                let text = format!(
                    "BO_ 600 G: 8 ECU\n SG_ V : {start}|{length}@{order}{sign} (1,0) [0|0] \"\" ECU\n"
                );
                let msg = message(&text, 600);
                let Some(signal) = msg.signals.first() else {
                    continue; // does not fit into eight bytes
                };
                let bits = u32::from(length);
                let (low, high) = if sign == '+' {
                    (0i128, (1i128 << bits) - 1)
                } else {
                    (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
                };
                // f64 holds integers exactly only up to 2^53.
                let (low, high) = (low.max(-(1 << 52)), high.min(1 << 52));
                let span = high - low;
                for step in 0..=16i128 {
                    let value = low + span * step / 16;
                    let payload = msg.encode_payload(&[("V", value as f64)]).unwrap();
                    let decoded = msg.decode(&frame(600, &payload)).unwrap();
                    let expected = if sign == '+' {
                        DbcRawValue::Unsigned(value as u64)
                    } else {
                        DbcRawValue::Signed(value as i64)
                    };
                    assert_eq!(
                        decoded[0].raw,
                        DbcSignalRaw::Integer(expected),
                        "{text} value {value}"
                    );
                    let occupied = signal.layout.occupied_bits();
                    for (index, byte) in payload.iter().enumerate() {
                        let mask = (0..8)
                            .filter(|bit| occupied[0] >> (index * 8 + bit) & 1 == 1)
                            .fold(0u8, |acc, bit| acc | 1 << bit);
                        assert_eq!(byte & !mask, 0, "{text} leaked outside signal");
                    }
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 5000);
}

#[test]
fn encoding_rejects_unrepresentable_inputs() {
    let text = concat!(
        "BO_ 700 E: 8 ECU\n",
        " SG_ U8 : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ S8 : 8|8@1- (1,0) [0|0] \"\" ECU\n",
        " SG_ Fixed : 16|8@1+ (0,5) [0|0] \"\" ECU\n",
        " SG_ Big : 24|64@1+ (1,0) [0|0] \"\" ECU\n"
    );
    // Big does not fit in eight bytes and is dropped with a diagnostic.
    assert_eq!(
        kinds(&import(text)),
        vec![(DbcDiagnosticKind::SignalOutOfMessage, Some("Big"))]
    );
    let msg = message(text, 700);
    let out_of_range = |name: &str, value: f64| {
        assert_eq!(
            msg.encode_payload(&[(name, value)]).unwrap_err(),
            DbcMessageEncodeError::Signal {
                signal: name.into(),
                error: DbcEncodeError::OutOfRange
            },
            "{name} {value}"
        );
    };
    out_of_range("U8", -1.0);
    out_of_range("U8", 255.6);
    out_of_range("U8", 256.0);
    out_of_range("S8", 128.0);
    out_of_range("S8", -129.0);
    out_of_range("U8", 1.0e300);
    assert!(msg.encode_payload(&[("U8", 255.4)]).is_ok());
    assert!(msg.encode_payload(&[("S8", -128.0)]).is_ok());
    assert!(msg.encode_payload(&[("S8", 127.4)]).is_ok());
    assert!(matches!(
        msg.encode_payload(&[("Fixed", 5.0)]),
        Err(DbcMessageEncodeError::Signal {
            error: DbcEncodeError::ZeroFactor,
            ..
        })
    ));
    assert!(matches!(
        msg.encode_payload(&[("U8", f64::INFINITY)]),
        Err(DbcMessageEncodeError::Signal {
            error: DbcEncodeError::NonFiniteValue,
            ..
        })
    ));
    assert_eq!(
        msg.encode_payload(&[("Nope", 1.0)]).unwrap_err(),
        DbcMessageEncodeError::UnknownSignal("Nope".into())
    );
    assert_eq!(
        msg.encode_payload(&[("U8", 1.0), ("U8", 2.0)]).unwrap_err(),
        DbcMessageEncodeError::DuplicateSignal("U8".into())
    );
    assert_eq!(msg.encode_payload(&[]).unwrap(), vec![0; 8]);
}

#[test]
fn can_fd_message_with_64_bytes_round_trips() {
    let text = concat!(
        "BO_ 800 Fd: 64 ECU\n",
        " SG_ First : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Last : 504|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ LastBe : 455|16@0+ (1,0) [0|0] \"\" ECU\n",
        " SG_ F : 256|32@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 801 Nine: 9 ECU\n",
        " SG_ A : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 802 Twelve: 12 ECU\n",
        " SG_ A : 88|8@1+ (1,0) [0|0] \"\" ECU\n",
        "SIG_VALTYPE_ 800 F : 1;\n"
    );
    assert!(import(text).diagnostics.is_empty());
    let msg = message(text, 800);
    let id = CanId::standard(800).unwrap();
    let frame = msg
        .encode_frame(
            id,
            CanFrameFlags::FD,
            &[
                ("First", 17.0),
                ("Last", 99.0),
                ("LastBe", 0x1234 as f64),
                ("F", 0.5),
            ],
        )
        .unwrap();
    assert_eq!(frame.data_len(), 64);
    assert_eq!(frame.dlc(), 15);
    assert_eq!(frame.data()[63], 99);
    assert_eq!(&frame.data()[56..58], &[0x12, 0x34]);
    let decoded = msg.decode(&frame).unwrap();
    assert_eq!(decoded.len(), 4);
    assert_eq!(decoded[1].physical, 99.0);
    assert_eq!(decoded[2].physical, f64::from(0x1234));
    assert_eq!(decoded[3].physical, 0.5);

    // 64 bytes have no Classic DLC; 9 bytes have no FD DLC; 12 bytes do.
    assert_eq!(
        msg.encode_frame(id, CanFrameFlags::CLASSIC, &[])
            .unwrap_err(),
        DbcMessageEncodeError::UnrepresentableLength(64)
    );
    let nine = message(text, 801);
    assert_eq!(
        nine.encode_frame(id, CanFrameFlags::FD, &[]).unwrap_err(),
        DbcMessageEncodeError::UnrepresentableLength(9)
    );
    let twelve = message(text, 802);
    let f = twelve
        .encode_frame(id, CanFrameFlags::FD, &[("A", 3.0)])
        .unwrap();
    assert_eq!((f.dlc(), f.data()[11]), (9, 3));
    // A short observation is a typed error, not a silent zero.
    let short = CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &[0; 8]).unwrap();
    assert_eq!(
        msg.decode(&short).unwrap_err(),
        DbcDecodeError::TruncatedPayload {
            required: 64,
            actual: 8
        }
    );
}

#[test]
fn overlap_and_dlc_diagnostics_do_not_block_other_messages() {
    let text = concat!(
        "BO_ 1 Overlap: 4 ECU\n",
        " SG_ A : 0|12@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ B : 8|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ C : 20|4@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 2 TooLong: 2 ECU\n",
        " SG_ A : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ B : 8|16@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 3 MuxShare: 3 ECU\n",
        " SG_ Sel M : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ A m0 : 8|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ B m1 : 8|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ C m1 : 12|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ D : 8|4@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 4 Clean: 1 ECU\n",
        " SG_ Z : 7|8@0+ (1,0) [0|0] \"\" ECU\n"
    );
    let report = import(text);
    assert_eq!(report.source.len(), 4);
    let for_message = |id: u16| -> Vec<_> {
        report
            .diagnostics
            .iter()
            .filter(|d| d.message == CanId::standard(id))
            .map(|d| {
                (
                    d.kind,
                    d.severity,
                    d.signal.clone(),
                    d.related_signal.clone(),
                )
            })
            .collect()
    };
    assert_eq!(
        for_message(1),
        vec![(
            DbcDiagnosticKind::OverlappingSignals,
            DbcSeverity::Warning,
            Some("A".into()),
            Some("B".into())
        )]
    );
    assert_eq!(
        for_message(2),
        vec![(
            DbcDiagnosticKind::SignalOutOfMessage,
            DbcSeverity::Error,
            Some("B".into()),
            None
        )]
    );
    // A/B exclusive; B/C overlap in one mux group; D overlaps A and B.
    let mux = for_message(3);
    let pairs: Vec<_> = mux
        .iter()
        .map(|(_, _, a, b)| (a.clone().unwrap(), b.clone().unwrap()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("A".into(), "D".into()),
            ("B".into(), "C".into()),
            ("B".into(), "D".into()),
        ]
    );
    assert!(for_message(4).is_empty());

    // The compatibility entry point keeps its strict DLC behaviour.
    let strict = parse_dbc_source(DbcSourceId::new(1), true, text).unwrap_err();
    assert_eq!(strict.kind, DbcImportErrorKind::SignalOutOfMessage);
    assert_eq!(strict.line, 7);
}

#[test]
fn unknown_references_are_reported_per_directive() {
    let text = concat!(
        "BO_ 1 M: 2 ECU\n",
        " SG_ X : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        "SIG_VALTYPE_ 1 Nope : 1;\n",
        "SIG_VALTYPE_ 2 X : 1;\n",
        "VAL_ 2 X 1 \"a\";\n",
        "SG_MUL_VAL_ 2 X Y 1-1;\n"
    );
    let report = import(text);
    assert_eq!(
        kinds(&report),
        vec![
            (DbcDiagnosticKind::UnknownValueTypeSignal, Some("Nope")),
            (DbcDiagnosticKind::UnknownValueTypeSignal, Some("X")),
            (DbcDiagnosticKind::UnknownValueTableSignal, Some("X")),
            (DbcDiagnosticKind::UnknownMultiplexSignal, Some("X")),
        ]
    );
    assert_eq!(report.diagnostics[0].line, 3);
    assert_eq!(report.diagnostics[0].message, CanId::standard(1));
    assert_eq!(report.diagnostics[1].message, CanId::standard(2));
}

#[test]
fn malformed_inputs_are_typed_errors_with_lines() {
    let signal = " SG_ X : 0|8@1+ (1,0) [0|0] \"\" ECU\n";
    let cases: Vec<(String, usize, DbcImportErrorKind)> = vec![
        (
            format!("BO_ 1 M: 1 ECU\n{signal}VAL_ 1 X 1 \"a\" 2;\n"),
            3,
            DbcImportErrorKind::InvalidValueTable,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}VAL_ 1 X one \"a\";\n"),
            3,
            DbcImportErrorKind::InvalidValueTable,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}VAL_ 1 X 1 a;\n"),
            3,
            DbcImportErrorKind::InvalidValueTable,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}VAL_ 1 X 1 \"a\"\nBO_ 2 N: 1 ECU\n"),
            3,
            DbcImportErrorKind::UnterminatedStatement,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}VAL_ 1 X 1 \"a\"\n"),
            3,
            DbcImportErrorKind::UnterminatedStatement,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}VAL_ 1 X 1 \"a;\n"),
            3,
            DbcImportErrorKind::UnterminatedStatement,
        ),
        (
            "VAL_TABLE_ T 1 \"a\" garbage;\n".into(),
            1,
            DbcImportErrorKind::InvalidValueTable,
        ),
        (
            "VAL_TABLE_ ;\n".into(),
            1,
            DbcImportErrorKind::InvalidValueTable,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}SG_MUL_VAL_ 1 X M 5-2;\n"),
            3,
            DbcImportErrorKind::InvalidMultiplex,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}SG_MUL_VAL_ 1 X M 5;\n"),
            3,
            DbcImportErrorKind::InvalidMultiplex,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}SG_MUL_VAL_ 1 X;\n"),
            3,
            DbcImportErrorKind::InvalidMultiplex,
        ),
        (
            "BO_ 1 M: 1 ECU\n SG_ X mX : 0|8@1+ (1,0) [0|0] \"\" ECU\n".into(),
            2,
            DbcImportErrorKind::InvalidSignal,
        ),
        (
            "BO_ 1 M: 1 ECU\n SG_ X m : 0|8@1+ (1,0) [0|0] \"\" ECU\n".into(),
            2,
            DbcImportErrorKind::InvalidSignal,
        ),
        (
            "BO_ 1 M: 1 ECU\n SG_ X m99999999999999999999 : 0|8@1+ (1,0) [0|0] \"\" ECU\n".into(),
            2,
            DbcImportErrorKind::InvalidSignal,
        ),
        (
            format!("BO_ 1 M: 1 ECU\n{signal}SIG_VALTYPE_ 1 X : 3;\n"),
            3,
            DbcImportErrorKind::InvalidSignal,
        ),
        (
            "SIG_VALTYPE_ 1 X : 1\n".into(),
            1,
            DbcImportErrorKind::InvalidSignal,
        ),
    ];
    for (text, line, kind) in cases {
        let error = import_dbc(DbcSourceId::new(1), true, &text).unwrap_err();
        assert_eq!((error.line, error.kind), (line, kind), "{text}");
    }
}

#[test]
fn resource_limits_are_enforced() {
    let entries = |count: usize| {
        (0..count)
            .map(|i| format!("{i} \"v\""))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let at_limit = format!("VAL_TABLE_ T {};\n", entries(MAX_VALUE_ENTRIES));
    assert_eq!(
        import(&at_limit).value_tables[0].entries.len(),
        MAX_VALUE_ENTRIES
    );
    // Oversized statements are skipped with a per-statement diagnostic.
    let limit_kinds = |text: &str| {
        let report = import(text);
        assert!(report.value_tables.is_empty());
        kinds(&report)
            .into_iter()
            .map(|(kind, _)| kind)
            .collect::<Vec<_>>()
    };
    let over = format!("VAL_TABLE_ T {};\n", entries(MAX_VALUE_ENTRIES + 1));
    assert_eq!(
        limit_kinds(&over),
        [DbcDiagnosticKind::StatementLimitExceeded]
    );
    let label = "x".repeat(MAX_LABEL_BYTES + 1);
    assert_eq!(
        limit_kinds(&format!("VAL_TABLE_ T 1 \"{label}\";\n")),
        [DbcDiagnosticKind::StatementLimitExceeded]
    );
    let ranges = (0..=MAX_MULTIPLEX_RANGES)
        .map(|i| format!("{}-{}", i * 2, i * 2))
        .collect::<Vec<_>>()
        .join(",");
    let text = format!(
        "BO_ 1 M: 1 ECU\n SG_ X : 0|8@1+ (1,0) [0|0] \"\" ECU\nSG_MUL_VAL_ 1 X M {ranges};\n"
    );
    assert_eq!(
        limit_kinds(&text),
        [DbcDiagnosticKind::StatementLimitExceeded]
    );
    // Invalid packed message IDs are per-statement diagnostics as well.
    assert_eq!(
        limit_kinds("VAL_ 2684354560 X 1 \"a\";\nSG_MUL_VAL_ 2684354560 X M 0-1;\n"),
        [
            DbcDiagnosticKind::InvalidMessageId,
            DbcDiagnosticKind::InvalidMessageId
        ]
    );
    let mut many = String::from("BO_ 1 M: 64 ECU\n");
    for i in 0..513 {
        many.push_str(&format!(" SG_ S{i} : 0|1@1+ (1,0) [0|0] \"\" ECU\n"));
    }
    let error = import_dbc(DbcSourceId::new(1), true, &many).unwrap_err();
    assert_eq!(error.kind, DbcImportErrorKind::LimitExceeded);
    assert_eq!(error.line, 514);
    let huge = " ".repeat(16 * 1024 * 1024 + 1);
    assert_eq!(
        import_dbc(DbcSourceId::new(1), true, &huge)
            .unwrap_err()
            .kind,
        DbcImportErrorKind::LimitExceeded
    );
}

#[test]
fn diagnostics_are_bounded() {
    let mut text = String::new();
    for i in 0..1500 {
        text.push_str(&format!("VAL_ {} X 1 \"a\";\n", i + 1));
    }
    let report = import(&text);
    assert_eq!(report.diagnostics.len(), 1024);
    assert!(report.diagnostics_truncated);
}

#[test]
fn namespace_symbols_and_remote_frames_are_not_declarations() {
    let text = concat!(
        "NS_ :\n    VAL_TABLE_\n    SG_MUL_VAL_\n    VAL_\n    CM_\nBS_:\n",
        "BO_ 1 M: 1 ECU\n SG_ X : 0|8@1+ (1,0) [0|0] \"\" ECU\n"
    );
    let report = import(text);
    assert!(report.diagnostics.is_empty());
    assert_eq!(report.source.len(), 1);
    let msg = message(text, 1);
    let remote = CanFrame::new(
        CanId::standard(1).unwrap(),
        CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        },
        1,
        &[],
    )
    .unwrap();
    assert_eq!(
        msg.decode(&remote).unwrap_err(),
        DbcDecodeError::RemoteFrame
    );
}

#[test]
fn hostile_overlap_and_range_input_completes_quickly() {
    // One multiplexor, 511 signals on the same bits, each selected by 256
    // ranges that overlap every other signal's ranges.
    let mut text =
        String::from("BO_ 1 Hostile: 64 ECU\n SG_ Sel M : 0|8@1+ (1,0) [0|0] \"\" ECU\n");
    for i in 0..511 {
        text.push_str(&format!(" SG_ S{i} m0 : 8|8@1+ (1,0) [0|0] \"\" ECU\n"));
    }
    for i in 0..511 {
        let ranges = (0..256)
            .map(|k| format!("{}-{}", k * 4, k * 4 + 2 + i % 2))
            .collect::<Vec<_>>()
            .join(", ");
        text.push_str(&format!("SG_MUL_VAL_ 1 S{i} Sel {ranges};\n"));
    }
    let started = std::time::Instant::now();
    let report = import(&text);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(report.diagnostics.len(), 1024);
    assert!(report.diagnostics_truncated);
    // Disjoint 256-range selectors on shared bits are analysed and accepted.
    let mut text = String::from("BO_ 1 Calm: 64 ECU\n SG_ Sel M : 0|8@1+ (1,0) [0|0] \"\" ECU\n");
    for i in 0..2 {
        text.push_str(&format!(" SG_ S{i} m0 : 8|8@1+ (1,0) [0|0] \"\" ECU\n"));
    }
    for i in 0..2 {
        let ranges = (0..128)
            .map(|k| format!("{}-{}", k * 2 + i, k * 2 + i))
            .collect::<Vec<_>>()
            .join(",");
        text.push_str(&format!("SG_MUL_VAL_ 1 S{i} Sel {ranges};\n"));
    }
    assert!(import(&text).diagnostics.is_empty());
}

#[test]
fn compatibility_parser_fails_closed_on_every_error_diagnostic() {
    for text in [
        // Dropped signal: float width mismatch.
        "BO_ 1 M: 8 ECU\n SG_ X : 0|16@1+ (1,0) [0|0] \"\" ECU\nSIG_VALTYPE_ 1 X : 1;\n",
        // Orphan multiplexed signal.
        "BO_ 1 M: 8 ECU\n SG_ X m0 : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        // Unknown VAL_ target.
        "BO_ 1 M: 8 ECU\n SG_ X : 0|8@1+ (1,0) [0|0] \"\" ECU\nVAL_ 1 Y 1 \"a\";\n",
    ] {
        let error = parse_dbc_source(DbcSourceId::new(1), true, text).unwrap_err();
        assert!(error.line > 0, "{text}");
        assert!(import_dbc(DbcSourceId::new(1), true, text).is_ok());
    }
    // Warnings alone are accepted.
    let overlap = "BO_ 1 M: 8 ECU\n SG_ A : 0|8@1+ (1,0) [0|0] \"\" ECU\n SG_ B : 4|8@1+ (1,0) [0|0] \"\" ECU\n";
    assert!(parse_dbc_source(DbcSourceId::new(1), true, overlap).is_ok());
}

#[test]
fn decode_reports_failures_per_signal_without_losing_others() {
    let msg = message(FLOATS, 100);
    let mut data = [0u8; 16];
    data[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
    data[4..8].copy_from_slice(&1.0f32.to_be_bytes());
    let outcomes = msg.decode_signals(&frame(100, &data)).unwrap();
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].result, Err(DbcDecodeError::NonFiniteResult));
    assert_eq!(outcomes[1].result.unwrap().physical, 3.0);
    assert_eq!(outcomes[2].result.unwrap().physical, 0.0);

    // A short payload fails only the signals that do not fit.
    let outcomes = msg.decode_signals(&frame(100, &[0; 8])).unwrap();
    assert!(outcomes[0].result.is_ok() && outcomes[1].result.is_ok());
    assert!(matches!(
        outcomes[2].result,
        Err(DbcDecodeError::TruncatedPayload { .. })
    ));
    // The strict wrapper still reports the first failure.
    assert!(msg.decode(&frame(100, &[0; 8])).is_err());

    // A truncated multiplexor makes its dependants unavailable too.
    let mux = message(MUX, 200);
    let outcomes = mux.decode_signals(&frame(200, &[])).unwrap();
    assert!(outcomes.iter().all(|o| o.result.is_err()));
}

#[test]
fn transitively_dropped_dependants_and_dropped_base_are_diagnosed() {
    let text = concat!(
        "BO_ 1 M: 2 ECU\n",
        " SG_ Sel M : 8|16@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Kid m0 : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Other M : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        "BO_ 2 N: 8 ECU\n",
        " SG_ P m0M : 0|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Q m0M : 8|8@1+ (1,0) [0|0] \"\" ECU\n",
        " SG_ Leaf m0 : 16|8@1+ (1,0) [0|0] \"\" ECU\n",
        "SG_MUL_VAL_ 2 P Q 0-0;\n",
        "SG_MUL_VAL_ 2 Q P 0-0;\n",
        "SG_MUL_VAL_ 2 Leaf Q 0-0;\n"
    );
    let report = import(text);
    let on = |id: u16| -> Vec<_> {
        report
            .diagnostics
            .iter()
            .filter(|d| d.message == CanId::standard(id))
            .map(|d| (d.kind, d.signal.clone().unwrap()))
            .collect()
    };
    // Sel is the base but exceeds the DLC; its dependant and the second `M`
    // are diagnosed instead of silently adopting `Other` as the multiplexor.
    let first = on(1);
    assert!(first.contains(&(DbcDiagnosticKind::SignalOutOfMessage, "Sel".into())));
    assert!(first.contains(&(DbcDiagnosticKind::MultipleMultiplexors, "Other".into())));
    assert!(first.contains(&(DbcDiagnosticKind::InvalidMultiplexor, "Kid".into())));
    assert!(message(text, 1).signals.is_empty());
}

#[test]
fn layout_reports_the_declared_start_bit_and_byte_order() {
    use canexus_core::dbc::signal::{DbcByteOrder, DbcSignalLayout, DbcSignedness};

    for order in [DbcByteOrder::Intel, DbcByteOrder::Motorola] {
        for start in 0..512 {
            let layout = DbcSignalLayout::new(start, 1, order, DbcSignedness::Unsigned).unwrap();
            assert_eq!(layout.start_bit(), start);
            assert_eq!(layout.byte_order(), order);
        }
    }
}

#[test]
fn a_definition_id_changes_with_the_sent_bytes_and_their_meaning_only() {
    const TEXT: &str = "VERSION \"\"\nBU_: E\nBO_ 100 M: 8 E\n \
        SG_ Sel M : 0|8@1+ (1,0) [0|1] \"\" E\n \
        SG_ Speed m0 : 8|16@1+ (0.1,0) [0|255] \"km/h\" E\n \
        SG_ Load m1 : 8|32@1- (1,0) [0|255] \"\" E\n";
    let id = |text: &str| message(text, 100).definition_id();
    let original = id(TEXT);
    // Saved in projects: a different value here locks every saved DBC row.
    assert_eq!(original, "7be25461899ca41d");
    for (from, to) in [
        ("[0|255] \"km/h\"", "[0|100] \"km/h\""),
        (
            "Load m1 : 8|32@1- (1,0) [0|255]",
            "Load m1 : 8|32@1- (1,0) [5|9]",
        ),
    ] {
        assert_eq!(id(&TEXT.replace(from, to)), original, "{to}");
    }
    let mut lines: Vec<_> = TEXT.lines().collect();
    lines.swap(3, 5);
    assert_eq!(id(&lines.join("\n")), original, "order of the signals");
    let mut seen = vec![original];
    for (from, to) in [
        ("M: 8 E", "M: 7 E"),
        ("Speed", "Pace"),
        ("km/h", "mph"),
        ("(0.1,0)", "(0.10000000000000002,0)"),
        ("(0.1,0)", "(0.1,1)"),
        ("8|16@1+", "9|16@1+"),
        ("8|16@1+", "8|15@1+"),
        ("8|16@1+", "8|16@1-"),
        ("8|16@1+", "8|16@0+"),
        ("Speed m0", "Speed m2"),
        ("Speed m0", "Speed"),
    ] {
        let text = TEXT.replace(from, to);
        let changed = id(&text);
        assert!(!seen.contains(&changed), "{from} to {to}");
        seen.push(changed);
    }
    let float = format!("{TEXT}SIG_VALTYPE_ 100 Load : 1;\n");
    assert!(!seen.contains(&id(&float)));
}
