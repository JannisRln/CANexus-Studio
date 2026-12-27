//! DEV-046: J1939 markers of a DBC and parameter-group matching of received
//! frames. All DBC text is fabricated.

use canexus_core::{
    can::CanId,
    dbc::{import::import_dbc, DbcSourceId},
    event::ChannelId,
    measurement::runtime::catalog::{
        build_catalog, import_text, shadowed_by, ChannelScope, DbcEntry, DbcSlot, FrameMatch,
    },
    SourceId,
};
use std::sync::Arc;

const FORMAT: &str =
    "BA_DEF_ BO_ \"VFrameFormat\" ENUM \"StandardCAN\",\"ExtendedCAN\",\"reserved\",\"J1939PG\";\n";

fn ext(id: u32) -> CanId {
    CanId::extended(id).unwrap()
}

fn message(id: u32, name: &str) -> String {
    format!(
        "BO_ {} {name}: 8 ECU\n SG_ Value : 0|8@1+ (1,0) [0|255] \"\" ECU\n\n",
        id | 0x8000_0000
    )
}

fn marked(ids: &[(u32, &str)]) -> String {
    let mut text: String = ids.iter().map(|(id, name)| message(*id, name)).collect();
    text.push_str(FORMAT);
    text.push_str("BA_DEF_DEF_ \"VFrameFormat\" \"J1939PG\";\n");
    text
}

fn entry(id: u64, text: &str) -> DbcEntry {
    let entry = import_text(DbcSourceId::new(id), format!("{id}.dbc"), None, text, false).unwrap();
    assert!(entry.diagnostics.is_empty(), "{:?}", entry.diagnostics);
    entry
}

fn slot(id: u64, text: &str) -> DbcSlot {
    DbcSlot {
        entry: Arc::new(entry(id, text)),
        scope: ChannelScope::All,
        enabled: true,
    }
}

fn name(entry: &DbcEntry, id: u32) -> Option<&str> {
    entry
        .frame_message(ext(id))
        .map(|found| found.message.name.as_str())
}

#[test]
fn the_message_attribute_decides_before_the_network_protocol() {
    let j1939 = |attributes: &str| {
        let text = format!("{}{attributes}", message(0x18F0_0400, "Eec1"));
        let import = import_dbc(DbcSourceId::new(1), true, &text).unwrap();
        import.metadata[&ext(0x18F0_0400)].j1939
    };
    let id = 0x18F0_0400_u32 | 0x8000_0000;
    let network = "BA_DEF_ \"ProtocolType\" STRING ;\n";
    assert!(!j1939(""));
    assert!(!j1939(FORMAT));
    assert!(j1939(&format!(
        "{FORMAT}BA_ \"VFrameFormat\" BO_ {id} 3;\n"
    )));
    assert!(j1939(&format!(
        "{FORMAT}BA_DEF_DEF_ \"VFrameFormat\" \"J1939PG\";\n"
    )));
    assert!(j1939(&format!(
        "{network}BA_ \"ProtocolType\" \"J1939\";\n"
    )));
    assert!(j1939(&format!(
        "{network}BA_DEF_DEF_ \"ProtocolType\" \"J1939\";\n"
    )));
    // An explicit network value replaces the default.
    assert!(!j1939(&format!(
        "{network}BA_DEF_DEF_ \"ProtocolType\" \"J1939\";\nBA_ \"ProtocolType\" \"CAN\";\n"
    )));
    // A proprietary message in a J1939 network stays exact.
    assert!(!j1939(&format!(
        "{network}{FORMAT}BA_ \"ProtocolType\" \"J1939\";\nBA_ \"VFrameFormat\" BO_ {id} 1;\n"
    )));
}

#[test]
fn an_11_bit_message_is_never_a_parameter_group() {
    let text = format!(
        "BO_ 256 Short: 8 ECU\n SG_ Value : 0|8@1+ (1,0) [0|255] \"\" ECU\n\n{FORMAT}\
         BA_DEF_DEF_ \"VFrameFormat\" \"J1939PG\";\n"
    );
    assert_eq!(entry(1, &text).messages[0].pgn, None);
}

#[test]
fn another_priority_sender_or_destination_uses_the_group_definition() {
    let entry = entry(1, &marked(&[(0x0CF0_0400, "Eec1"), (0x0C00_0B00, "Tsc1")]));
    assert!(matches!(
        entry.frame_match(ext(0x0CF0_0400)),
        FrameMatch::Exact(_)
    ));
    // PDU2: priority and sender differ.
    assert!(matches!(
        entry.frame_match(ext(0x18F0_0421)),
        FrameMatch::Pgn(_)
    ));
    assert_eq!(name(&entry, 0x18F0_0421), Some("Eec1"));
    // The group extension of PDU2 is part of the group.
    assert_eq!(name(&entry, 0x18F0_0500), None);
    // PDU1: the destination is not part of the group.
    assert_eq!(name(&entry, 0x0C00_2A17), Some("Tsc1"));
    // The data page is part of the group; the extended data page is not J1939.
    assert_eq!(name(&entry, 0x0DF0_0400), None);
    assert_eq!(name(&entry, 0x0EF0_0400), None);
    assert!(entry
        .frame_message(CanId::standard(0x400).unwrap())
        .is_none());
}

#[test]
fn unmarked_29_bit_messages_match_only_their_identifier() {
    let entry = entry(1, &message(0x18F0_0400, "Plain"));
    assert_eq!(name(&entry, 0x18F0_0400), Some("Plain"));
    assert_eq!(name(&entry, 0x18F0_0401), None);
}

#[test]
fn several_definitions_of_a_group_are_chosen_by_sender_only() {
    let entry = entry(
        1,
        &marked(&[
            (0x18F0_0400, "Engine"),
            (0x18F0_040F, "Retarder"),
            (0x1CF0_040F, "RetarderSlow"),
        ]),
    );
    assert_eq!(name(&entry, 0x0CF0_0400), Some("Engine"));
    assert_eq!(name(&entry, 0x1CF0_040F), Some("RetarderSlow"));
    for undecided in [0x0CF0_040F, 0x18F0_0421] {
        assert!(matches!(
            entry.frame_match(ext(undecided)),
            FrameMatch::AmbiguousPgn(pgn, 3) if pgn.raw() == 0xF004
        ));
    }
}

#[test]
fn a_higher_priority_group_definition_hides_an_exact_one() {
    let mut slots = vec![
        slot(1, &marked(&[(0x18F0_0400, "Group")])),
        slot(2, &message(0x18F0_0421, "Exact")),
    ];
    let id = ext(0x18F0_0421);
    let catalog = |slots: &[DbcSlot]| {
        let catalog = build_catalog(
            slots,
            SourceId::new(1),
            ChannelId::new(0),
            std::iter::once(id),
        );
        format!("{:?}", catalog.unwrap())
    };
    // The measurement catalog knows the winning definition as well.
    assert_eq!(shadowed_by(&slots, 1, id), Some(0));
    assert!(catalog(&slots).contains("Group"));
    slots[0].enabled = false;
    assert_eq!(shadowed_by(&slots, 1, id), None);
    slots[0].enabled = true;
    slots.swap(0, 1);
    // The exact message hides only its own identifier of the group.
    assert_eq!(shadowed_by(&slots, 1, id), Some(0));
    assert_eq!(shadowed_by(&slots, 1, ext(0x18F0_0400)), None);
}

#[test]
fn a_condition_on_a_message_accepts_the_frames_it_describes() {
    let groups = marked(&[
        (0x0CF0_0400, "Eec1"),
        (0x0C00_0B00, "Tsc1"),
        (0x18FE_CA00, "EngineDm1"),
        (0x18FE_CA0B, "BrakeDm1"),
        (0x18FE_EE00, "Temperature"),
        (0x10FE_EE00, "TemperatureFast"),
    ]);
    let ids = [
        0x0CF0_0400,
        0x18F0_0421,
        0x18F0_0500,
        0x0DF0_0400,
        0x0EF0_0400,
        0x0C00_0B00,
        0x0C00_2A17,
        0x18FE_CA00,
        0x0CFE_CA0B,
        0x18FE_CA17,
        0x18FE_EE00,
        0x10FE_EE00,
        0x14FE_EE00,
    ];
    for text in [groups, message(0x18F0_0400, "Plain")] {
        let entry = entry(1, &text);
        for message in entry.messages.iter() {
            let condition = entry.id_match(message);
            for id in ids {
                assert_eq!(
                    condition.matches(ext(id)),
                    name(&entry, id) == Some(message.message.name.as_str()),
                    "{} and {id:X}",
                    message.message.name
                );
            }
        }
    }
}
