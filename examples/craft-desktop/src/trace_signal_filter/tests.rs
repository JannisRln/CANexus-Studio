use super::*;
use crate::dbc_library::{import_text, ChannelScope};
use canexus_core::{
    can::{CanFrameFlags, CanId},
    dbc::DbcSourceId,
    event::{ChannelId, EventDirection, RawEventId},
    time::{ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution},
    SourceId,
};
use std::sync::Arc;

const FIXTURE: &str = "VERSION \"t\"\n\nNS_ :\n\nBS_:\n\nBU_: ECU\n\n\
BO_ 256 Engine: 8 ECU\n \
SG_ EngineSpeed : 0|16@1+ (1,0) [0|8000] \"rpm\" ECU\n \
SG_ Gear : 16|8@1+ (1,0) [0|3] \"\" ECU\n \
SG_ Shared : 24|8@1+ (1,0) [0|255] \"\" ECU\n\n\
BO_ 257 Motor: 8 ECU\n \
SG_ Temp : 0|8@1+ (0.5,-10) [-10|100] \"degC\" ECU\n \
SG_ Shared : 8|8@1+ (1,0) [0|255] \"\" ECU\n\n\
BO_ 512 Muxed: 4 ECU\n \
SG_ Sel M : 0|8@1+ (1,0) [0|255] \"\" ECU\n \
SG_ A m0 : 8|8@1+ (1,0) [0|255] \"\" ECU\n \
SG_ B m1 : 8|8@1+ (2,0) [0|255] \"\" ECU\n\n\
VAL_ 256 Gear 0 \"Park\" 1 \"Drive\" 2 \"Not Available\" ;\n";

fn slots() -> Vec<DbcSlot> {
    let entry = import_text(
        DbcSourceId::new(1),
        "fixture.dbc".into(),
        None,
        FIXTURE,
        false,
    )
    .expect("fixture imports");
    vec![DbcSlot {
        entry: Arc::new(entry),
        scope: ChannelScope::All,
        enabled: true,
    }]
}

fn frame_event(id: u16, flags: CanFrameFlags, data: &[u8]) -> Observed<CanFrame> {
    Observed {
        id: RawEventId {
            source: SourceId::new(1),
            sequence: 1,
        },
        channel: ChannelId::new(0),
        timestamp: EventTimestamp::new(
            0,
            ClockDomainId::new(0),
            TimestampResolution::new(1, 1).unwrap(),
            TimestampOrigin::Synthetic,
            TimestampQuality::Uncorrelated,
        ),
        direction: EventDirection::Rx,
        value: CanFrame::new(
            CanId::standard(id).unwrap(),
            flags,
            // DLC 9 is the 12-byte FD length; classic lengths are their own code.
            if data.len() == 12 {
                9
            } else {
                u8::try_from(data.len()).unwrap()
            },
            data,
        )
        .unwrap(),
    }
}

fn engine(rpm: u16, gear: u8) -> Observed<CanFrame> {
    let [lo, hi] = rpm.to_le_bytes();
    frame_event(256, CanFrameFlags::CLASSIC, &[lo, hi, gear, 5, 0, 0, 0, 0])
}

fn compile(text: &str) -> SignalFilter {
    parse(text, &slots()).unwrap().expect("non-empty filter")
}

fn syntax(text: &str) -> Syntax {
    parse_syntax(text).unwrap().expect("non-empty filter")
}

#[test]
fn empty_text_is_no_filter() {
    assert_eq!(parse_syntax("").unwrap(), None);
    assert_eq!(parse_syntax("   ").unwrap(), None);
    assert!(parse("", &slots()).unwrap().is_none());
}

#[test]
fn every_operator_parses() {
    for (text, op) in [
        ("EngineSpeed = 5", Op::Eq),
        ("EngineSpeed != 5", Op::Ne),
        ("EngineSpeed < 5", Op::Lt),
        ("EngineSpeed <= 5", Op::Le),
        ("EngineSpeed > 5", Op::Gt),
        ("EngineSpeed >= 5", Op::Ge),
        ("EngineSpeed>=5", Op::Ge),
    ] {
        let parsed = syntax(text);
        assert_eq!(parsed.signal, "EngineSpeed", "{text}");
        assert_eq!(parsed.message, None);
        assert_eq!(parsed.condition, Condition::Compare(op, 5.0), "{text}");
    }
}

#[test]
fn ranges_qualified_names_and_numbers() {
    let parsed = syntax("Motor.Temp 20..80");
    assert_eq!(parsed.message.as_deref(), Some("Motor"));
    assert_eq!(parsed.signal, "Temp");
    assert_eq!(parsed.condition, Condition::Range(20.0, 80.0));
    assert_eq!(
        syntax("Temp = -5.5..2.5e1").condition,
        Condition::Range(-5.5, 25.0)
    );
    assert_eq!(
        syntax("Temp >= -3").condition,
        Condition::Compare(Op::Ge, -3.0)
    );
    assert_eq!(
        syntax("  Temp   <   .5 ").condition,
        Condition::Compare(Op::Lt, 0.5)
    );
}

#[test]
fn quoted_and_bare_text_values() {
    let text = |text: &str, negate| Condition::Text {
        text: text.to_owned(),
        negate,
    };
    assert_eq!(syntax("Gear = \"Drive\"").condition, text("Drive", false));
    assert_eq!(syntax("Gear != 'Drive'").condition, text("Drive", true));
    assert_eq!(syntax("Gear = Drive").condition, text("Drive", false));
    assert_eq!(
        syntax("Gear = \"Not Available\"").condition,
        text("Not Available", false)
    );
    assert_eq!(
        syntax("Gear = Not Available").condition,
        text("Not Available", false)
    );
    assert_eq!(
        syntax(r#"Gear = "a\"b\\c""#).condition,
        text("a\"b\\c", false)
    );
    // A quoted number is text, not a number.
    assert_eq!(syntax("Gear = \"1\"").condition, text("1", false));
}

#[test]
fn syntax_errors_are_reported() {
    for text in [
        "1abc > 3",
        ".Temp > 3",
        "Motor. > 3",
        "Temp",
        "Temp >",
        "Temp 5",
        "Temp > abc",
        "Temp < \"Drive\"",
        "Temp >= \"Drive\"",
        "Temp > 1..5",
        "Temp != 1..5",
        "Temp 9..1",
        "Temp a..b",
        "Temp 1..",
        "Temp = \"open",
        "Temp = \"a\" tail",
        r#"Temp = "a\q""#,
        "Temp > inf",
        "Temp > NaN",
    ] {
        assert!(parse_syntax(text).is_err(), "{text:?} should not parse");
    }
    let long = format!("Temp > {}", "1".repeat(SIGNAL_FILTER_MAX));
    assert!(parse_syntax(&long).unwrap_err().contains("too long"));
}

#[test]
fn unknown_signal_and_message_are_errors() {
    let slots = slots();
    let error = parse("Nope > 1", &slots).unwrap_err();
    assert!(error.contains("Unknown signal 'Nope'"), "{error}");
    let error = parse("Missing.Temp > 1", &slots).unwrap_err();
    assert!(error.contains("Unknown message 'Missing'"), "{error}");
    let error = parse("Engine.Temp > 1", &slots).unwrap_err();
    assert!(error.contains("Unknown signal 'Engine.Temp'"), "{error}");
    let mut disabled = slots.clone();
    disabled[0].enabled = false;
    let error = parse("Temp > 1", &disabled).unwrap_err();
    assert!(error.contains("no enabled DBC"), "{error}");
    assert!(parse("Temp > 1", &[]).is_err());
}

#[test]
fn ambiguous_signal_lists_candidates_and_qualification_resolves_it() {
    let slots = slots();
    let error = parse("Shared > 1", &slots).unwrap_err();
    assert!(
        error.contains("ambiguous")
            && error.contains("Engine.Shared")
            && error.contains("Motor.Shared"),
        "{error}"
    );
    assert!(parse("Engine.Shared > 1", &slots).unwrap().is_some());
    assert!(parse("Motor.Shared > 1", &slots).unwrap().is_some());
}

#[test]
fn names_resolve_case_insensitively_only_without_an_exact_match() {
    let filter = compile("enginespeed > 1000");
    assert!(filter.matches(&slots(), &engine(2000, 0)));
    assert_eq!(filter.signal, "EngineSpeed");
}

#[test]
fn enum_text_must_exist_in_the_value_table() {
    let error = parse("Gear = \"Reverse\"", &slots()).unwrap_err();
    assert!(error.contains("no value text 'Reverse'"), "{error}");
    let error = parse("Temp = \"Hot\"", &slots()).unwrap_err();
    assert!(error.contains("no value text"), "{error}");
}

#[test]
fn numeric_comparisons_use_physical_values() {
    let slots = slots();
    let check = |text: &str, rpm: u16| compile(text).matches(&slots, &engine(rpm, 0));
    assert!(check("EngineSpeed > 1000", 1001));
    assert!(!check("EngineSpeed > 1000", 1000));
    assert!(check("EngineSpeed >= 1000", 1000));
    assert!(check("EngineSpeed < 1000", 999));
    assert!(!check("EngineSpeed <= 1000", 1001));
    assert!(check("EngineSpeed = 1000", 1000));
    assert!(!check("EngineSpeed = 1000", 1001));
    assert!(check("EngineSpeed != 1000", 1001));
    assert!(check("EngineSpeed 100..200", 100));
    assert!(check("EngineSpeed 100..200", 200));
    assert!(!check("EngineSpeed 100..200", 201));
    // Temp raw 100 -> 100 * 0.5 - 10 = 40; scaling and offset apply.
    let motor = frame_event(257, CanFrameFlags::CLASSIC, &[100, 0, 0, 0, 0, 0, 0, 0]);
    assert!(compile("Motor.Temp 20..80").matches(&slots, &motor));
    assert!(compile("Temp = 40").matches(&slots, &motor));
    assert!(!compile("Temp > 40").matches(&slots, &motor));
}

#[test]
fn enum_text_matches_value_table_labels() {
    let slots = slots();
    let drive = engine(0, 1);
    let park = engine(0, 0);
    let unlabeled = engine(0, 3);
    assert!(compile("Gear = \"Drive\"").matches(&slots, &drive));
    assert!(compile("Gear = drive").matches(&slots, &drive));
    assert!(!compile("Gear = \"Drive\"").matches(&slots, &park));
    assert!(compile("Gear != \"Drive\"").matches(&slots, &park));
    assert!(compile("Gear != \"Drive\"").matches(&slots, &unlabeled));
    assert!(!compile("Gear = \"Drive\"").matches(&slots, &unlabeled));
    assert!(compile("Gear = \"Not Available\"").matches(&slots, &engine(0, 2)));
    // The numeric value of an enum signal compares as well.
    assert!(compile("Gear = 1").matches(&slots, &drive));
}

#[test]
fn rows_of_other_messages_or_unknown_ids_do_not_match() {
    let slots = slots();
    let filter = compile("EngineSpeed >= 0");
    let motor = frame_event(257, CanFrameFlags::CLASSIC, &[0; 8]);
    let unknown = frame_event(999, CanFrameFlags::CLASSIC, &[0; 8]);
    assert!(!filter.matches(&slots, &motor));
    assert!(!filter.matches(&slots, &unknown));
    // `!=` does not turn a missing signal into a match either.
    assert!(!compile("EngineSpeed != 5").matches(&slots, &motor));
    assert_eq!(filter.undecodable(), 0, "other messages are not errors");
    // A disabled DBC or a channel outside its scope finds no message.
    let mut disabled = slots.clone();
    disabled[0].enabled = false;
    assert!(!filter.matches(&disabled, &engine(1, 0)));
    let mut scoped = slots.clone();
    scoped[0].scope = ChannelScope::Channel(3);
    assert!(!filter.matches(&scoped, &engine(1, 0)));
}

#[test]
fn classic_and_fd_frames_decode_alike() {
    let slots = slots();
    let filter = compile("EngineSpeed > 1000");
    let mut payload = vec![0xD0, 0x07, 0, 0, 0, 0, 0, 0];
    payload.extend([0; 4]);
    let fd = frame_event(256, CanFrameFlags::FD, &payload);
    assert!(
        filter.matches(&slots, &fd),
        "2000 rpm in a 12-byte FD frame"
    );
    assert!(filter.matches(&slots, &engine(2000, 0)));
    assert!(!filter.matches(&slots, &engine(500, 0)));
    assert_eq!(filter.undecodable(), 0);
}

#[test]
fn multiplexed_signals_match_only_while_active() {
    let slots = slots();
    let a = compile("Muxed.A = 7");
    let b = compile("B = 14");
    let sel0 = frame_event(512, CanFrameFlags::CLASSIC, &[0, 7, 0, 0]);
    let sel1 = frame_event(512, CanFrameFlags::CLASSIC, &[1, 7, 0, 0]);
    assert!(a.matches(&slots, &sel0));
    assert!(!a.matches(&slots, &sel1), "A is inactive when Sel = 1");
    assert!(b.matches(&slots, &sel1));
    assert!(!b.matches(&slots, &sel0));
    assert_eq!(
        a.undecodable() + b.undecodable(),
        0,
        "inactive is not an error"
    );
}

#[test]
fn decode_errors_do_not_match_and_are_counted() {
    let slots = slots();
    let filter = compile("Gear != \"Park\"");
    // Gear lies at byte 2: a 2-byte payload cannot carry it.
    let short = frame_event(256, CanFrameFlags::CLASSIC, &[1, 0]);
    assert!(!filter.matches(&slots, &short));
    assert_eq!(filter.undecodable(), 1);
    // Remote frames fail as a whole.
    let remote = frame_event(
        256,
        CanFrameFlags {
            remote: true,
            ..CanFrameFlags::CLASSIC
        },
        &[],
    );
    assert!(!filter.matches(&slots, &remote));
    assert_eq!(filter.undecodable(), 2);
    // Good rows still match and do not add to the count.
    assert!(filter.matches(&slots, &engine(0, 1)));
    assert_eq!(filter.undecodable(), 2);
}

#[test]
fn undecodable_note_wording() {
    assert_eq!(undecodable_note(0), None);
    assert_eq!(
        undecodable_note(1).unwrap(),
        "1 row could not be decoded for the signal filter."
    );
    assert_eq!(
        undecodable_note(12).unwrap(),
        "12 rows could not be decoded for the signal filter."
    );
}
