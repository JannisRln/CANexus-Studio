//! Explicit channel-owned DBC priority lists in schema v1.

use canexus_project::parse_definition;

const BASE: &str = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\ndbc = ['a.dbc', 'b.dbc', 'unused.dbc']\n[channels.CAN1]\ntype = 'can'\nbitrate = 500000\n";

#[test]
fn independent_channel_lists_round_trip_without_implicit_assignment() {
    let text = format!("{BASE}dbc = ['a.dbc', 'b.dbc']\n[channels.CAN2]\ntype = 'can'\nbitrate = 500000\ndbc = ['b.dbc', 'a.dbc']\n[channels.CAN3]\ntype = 'can'\nbitrate = 500000\n");
    let (definition, diagnostics) = parse_definition(&text).unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    let dbcs = definition.dbcs();
    assert_eq!(dbcs.library, ["a.dbc", "b.dbc", "unused.dbc"]);
    assert_eq!(dbcs.assignments["CAN1"], ["a.dbc", "b.dbc"]);
    assert_eq!(dbcs.assignments["CAN2"], ["b.dbc", "a.dbc"]);
    assert!(!dbcs.assignments.contains_key("CAN3"));
    let (again, _) = parse_definition(&definition.to_toml_string()).unwrap();
    assert_eq!(again.dbcs(), dbcs);
}

#[test]
fn invalid_references_are_diagnosed_without_expanding_scope() {
    let text = format!("{BASE}dbc = ['a.dbc', 'a.dbc', 'gone.dbc', 3]\n");
    let (definition, diagnostics) = parse_definition(&text).unwrap();
    assert_eq!(definition.dbc_assignments["CAN1"], ["a.dbc"]);
    assert_eq!(diagnostics.len(), 3);
    assert!(diagnostics
        .iter()
        .all(|d| d.key_path.starts_with("channels.CAN1.dbc[")));
    assert!(parse_definition(&format!("{BASE}[dbc_channels]\n'a.dbc' = 'CAN1'\n")).is_err());
}
