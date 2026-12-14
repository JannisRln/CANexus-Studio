//! `[dbc_channels]`: per-DBC logical channel scope in schema v1.

use canexus_project::{parse_definition, ProjectDbc, Severity};

const BASE: &str = "schema_version = 1\n[project]\nname = 'ECU'\n[resources]\ndbc = ['a.dbc', 'b.dbc']\n[channels.CAN1]\ntype = 'can'\nbitrate = 500000\n";

fn dbc(path: &str, channel: Option<&str>) -> ProjectDbc {
    ProjectDbc {
        path: path.into(),
        channel: channel.map(Into::into),
    }
}

#[test]
fn scopes_follow_the_resource_priority_order() {
    let text = format!("{BASE}[dbc_channels]\n'b.dbc' = 'CAN1'\n");
    let (definition, diagnostics) = parse_definition(&text).unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert_eq!(
        definition.dbcs(),
        [dbc("a.dbc", None), dbc("b.dbc", Some("CAN1"))]
    );
    // The canonical serialization round-trips the scope.
    let (again, _) = parse_definition(&definition.to_toml_string()).unwrap();
    assert_eq!(again.dbcs(), definition.dbcs());
}

#[test]
fn dangling_or_invalid_scopes_are_reported_and_ignored() {
    let text =
        format!("{BASE}[dbc_channels]\n'gone.dbc' = 'CAN1'\n'a.dbc' = 'CAN7'\n'b.dbc' = 3\n");
    let (definition, diagnostics) = parse_definition(&text).unwrap();
    assert_eq!(definition.dbcs(), [dbc("a.dbc", None), dbc("b.dbc", None)]);
    let paths: Vec<_> = diagnostics.iter().map(|d| d.key_path.as_str()).collect();
    assert!(paths.contains(&"dbc_channels.gone.dbc"));
    assert!(paths.contains(&"dbc_channels.a.dbc"));
    assert!(paths.contains(&"dbc_channels.b.dbc"));
    assert!(diagnostics
        .iter()
        .any(|d| d.key_path == "dbc_channels.gone.dbc" && d.severity == Severity::Warning));

    let (definition, diagnostics) = parse_definition(&format!("dbc_channels = 1\n{BASE}")).unwrap();
    assert!(definition.dbc_channels.is_empty());
    assert!(diagnostics.iter().any(|d| d.key_path == "dbc_channels"));
}
