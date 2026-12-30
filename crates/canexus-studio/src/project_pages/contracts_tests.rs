use canexus_project::contract::Scope;
use canexus_project::interactive_generator::{GeneratorConfig, MessageConfig};
use canexus_project::merge_test::{self, json, Change, Report};
use serde_json::{json, Value};

use super::super::{View, CATALOG};
use super::*;
use crate::channel_names::ChannelNames;

type Apply = Box<dyn Fn(&str) -> String>;

fn widget(kind: &str, configuration: impl ToString) -> WidgetInstance {
    WidgetInstance {
        id: "w".into(),
        kind: kind.into(),
        title: "Widget".into(),
        configuration_version: 1,
        configuration: configuration.to_string(),
    }
}

fn home(channels: &[&str]) -> Home {
    Home {
        directory: std::env::temp_dir().join("canexus-contract-test"),
        channels: ChannelNames::new(channels.iter().map(|&name| name.to_owned())),
    }
}

fn set(path: &'static str, value: Value) -> (String, Apply) {
    let pointer = format!("/{}", path.replace('.', "/"));
    let change = json(move |all| {
        let (parent, name) = pointer.rsplit_once('/').unwrap();
        all.pointer_mut(parent).unwrap()[name] = value.clone();
    });
    (path.into(), Box::new(change))
}

fn list(all: &mut Value, path: &str) -> Vec<Value> {
    let pointer = format!("/{}", path.replace('.', "/"));
    let list = all.pointer(&pointer).and_then(Value::as_array).cloned();
    list.unwrap_or_default()
}

/// Adds an entry at the end, as the widgets do.
fn add(path: &'static str, name: &str, entry: Value) -> (String, Apply) {
    let change = json(move |all| {
        let mut entries = list(all, path);
        entries.push(entry.clone());
        *all.pointer_mut(&format!("/{}", path.replace('.', "/")))
            .unwrap() = entries.into();
    });
    (format!("{path}/add {name}"), Box::new(change))
}

/// Removes the entry that has all fields of `entry`.
fn remove(path: &'static str, name: &str, entry: Value) -> (String, Apply) {
    let change = json(move |all| {
        let mut entries = list(all, path);
        let count = entries.len();
        entries.retain(|other| {
            let mut fields = entry.as_object().unwrap().iter();
            fields.any(|(name, value)| other[name] != *value)
        });
        assert_eq!(entries.len() + 1, count, "{path}");
        *all.pointer_mut(&format!("/{}", path.replace('.', "/")))
            .unwrap() = entries.into();
    });
    (format!("{path}/remove {name}"), Box::new(change))
}

/// One view with signals, groups and colors, and the changes users make.
fn trace() -> (Value, Vec<(String, Apply)>) {
    let pin = |id: u32, signal: &str| json!({"channel": "can1", "id": id, "extended": false, "message": "M", "signal": signal});
    let color = |id: u32, color: &str| json!({"channel": "can1", "id": id, "extended": false, "color": color});
    let group = |name: &str, first: u32| {
        let rules = |ids: std::ops::Range<u32>| -> Vec<Value> {
            ids.map(|id| json!({"id": format!("0x{:X}", first + 16 * id)}))
                .collect()
        };
        json!({"name": name, "channel": "can1", "pass": rules(0..6), "stop": rules(8..9)})
    };
    let rule = |path: &'static str, name: &str, id: &str| {
        let (label, _) = add(path, name, json!({}));
        let id = id.to_owned();
        let change = json(move |all| {
            let mut rules = list(all, path);
            rules.push(json!({"id": id}));
            rules.sort_by_key(|rule| rule["id"].as_str().map(str::to_owned));
            let pointer = format!("/{}", path.replace('.', "/"));
            *all.pointer_mut(&pointer).unwrap() = rules.into();
        });
        let change: Apply = Box::new(change);
        (label, change)
    };
    let base = json!({
        "preferences": {
            "pins": [pin(1, "a"), pin(2, "b"), pin(3, "c")],
            "message_colors": [color(1, "blue"), color(2, "green"), color(3, "amber")],
            "groups": {"on": {"brake-2": true}},
            "time_filter_version": 1
        },
        "objects": {"filters": {"engine-1": group("Engine", 0x100), "brake-2": group("Brake", 0x200)}}
    });
    let changes = vec![
        set("fixed", json!(true)),
        set("objects.filters.engine-1.name", json!("Motor")),
        rule("objects.filters.engine-1.pass", "0x105", "0x105"),
        rule("objects.filters.engine-1.pass", "0x135", "0x135"),
        rule("objects.filters.engine-1.stop", "0x7DF", "0x7DF"),
        rule("objects.filters.brake-2.pass", "0x205", "0x205"),
        set("objects.filters.gear-3", group("Gear", 0x300)),
        set("objects.filters.gear-4", group("Gear", 0x300)),
        remove("preferences.pins", "a", json!({"signal": "a"})),
        remove("preferences.pins", "c", json!({"signal": "c"})),
        add("preferences.pins", "d", pin(4, "d")),
        remove("preferences.message_colors", "1", json!({"id": 1})),
        add("preferences.message_colors", "4", color(4, "cyan")),
        // The personal view.
        set("preferences.groups.on.engine-1", json!(true)),
        set("preferences.groups.on.brake-2", json!(false)),
        set("preferences.groups.bypass", json!(true)),
        set("columns.width_time", json!(120.0)),
        set("columns.name", json!(true)),
        set("side_tools", json!(true)),
        set("preferences.fixed.sort", json!("id")),
        set("preferences.fixed.id", json!("0x100")),
        set("preferences.chronological.descending", json!(true)),
        set("preferences.time_mode", json!("absolute")),
        set("preferences.number_base", json!("dec")),
        set("preferences.profile", json!("raw")),
        set("preferences.hide_xcp", json!(true)),
        set("preferences.changed_only", json!(true)),
    ];
    (base, changes)
}

fn plot() -> (Value, Vec<(String, Apply)>) {
    let signal = |message: u32, signal: &str| json!({"path": "db/a.dbc", "channel": "can1", "message": message, "extended": false, "signal": signal});
    let base = json!({
        "lanes": "overlay", "follow": true, "follow_window": 30.0,
        "bindings": [signal(1, "a"), signal(2, "b"), signal(3, "c"), signal(4, "d")]
    });
    let changes = vec![
        set("lanes", json!("lanes")),
        set(
            "bindings.0.display",
            json!({"hidden": true, "scale": {"from": 0.0, "to": 9.0, "warning_above": 7.0}}),
        ),
        set("bindings.2.display", json!({"y_range": [0.0, 5.0]})),
        remove("bindings", "d", json!({"signal": "d"})),
        add("bindings", "e", signal(5, "e")),
        set("follow", json!(false)),
        set("follow_window", json!(5.0)),
        set("legend", json!("right")),
        set("legend_columns", json!(["mean"])),
        set("overview", json!(false)),
        set("bars", json!(true)),
    ];
    (base, changes)
}

fn xy() -> (Value, Vec<(String, Apply)>) {
    let (base, mut changes) = plot();
    changes.extend([
        set("xy_max_gap_ms", json!(50)),
        set("xy_pairing", json!("hold")),
        set("xy_line", json!(false)),
    ]);
    (base, changes)
}

fn xcp() -> (Value, Vec<(String, Apply)>) {
    let symbol = |root: &str| json!({"signal": root, "unit": "a.c"});
    let base = json!({
        "request_id": "7F0", "response_id": "7F1",
        "selected": [symbol("a"), symbol("b"), symbol("c")]
    });
    let changes = vec![
        set("channel", json!("can2")),
        set("response_id", json!("7F2")),
        set("prescaler", json!(2)),
        remove("selected", "a", json!({"signal": "a"})),
        remove("selected", "c", json!({"signal": "c"})),
        add("selected", "d", symbol("d")),
    ];
    (base, changes)
}

fn canopen() -> (Value, Vec<(String, Apply)>) {
    let device =
        |node: u8| json!({"channel": "can1", "node": node, "path": format!("eds/{node}.eds")});
    let base = json!({"bindings": [device(1), device(2), device(3)]});
    let changes = vec![
        set("timeout_ms", json!(500)),
        remove("bindings", "1", json!({"node": 1})),
        remove("bindings", "3", json!({"node": 3})),
        add("bindings", "4", device(4)),
        set("node", json!(5)),
        set("index", json!(0x1018)),
        set("subindex", json!(1)),
        set("filter", json!("heartbeat")),
        set("live", json!(false)),
    ];
    (base, changes)
}

fn j1939() -> (Value, Vec<(String, Apply)>) {
    let changes = vec![
        set("channel", json!("can2")),
        set("own_address", json!(10)),
        set("ecu", json!(3)),
        set("previous", json!(true)),
        set("search", json!("engine")),
        set("conflicts", json!(true)),
    ];
    (json!({}), changes)
}

/// An axis or an input of the XCP Array.
fn variable(root: &str) -> Value {
    json!({"signal": root, "unit": "a.c"})
}

fn array() -> (Value, Vec<(String, Apply)>) {
    // An input can only be chosen for an axis.
    let base = json!({
        "column_axis": variable("speed"),
        "array": variable("map"),
        "row_axis": variable("load"),
    });
    let changes = vec![
        set("live", json!(true)),
        set("array.signal", json!("other")),
        set("column_axis.signal", json!("speed_2")),
        set("row_axis.signal", json!("load_2")),
        set("column_input", variable("speed_now")),
        set("row_input", variable("load_now")),
        set("columns", json!(8)),
        set("hex", json!(true)),
        set("stored", json!(true)),
        set("heat", json!(true)),
        set("chart", json!(true)),
        set("follow", json!(true)),
    ];
    (base, changes)
}

/// The generator stores its definition as TOML.
fn generator() -> (String, Vec<(String, Apply)>) {
    let message = |id: &str| {
        let text = json!({
            "id": id, "name": id, "group": null, "enabled": false, "channel": "can1",
            "can_id": 256, "extended": false, "fd": false, "brs": false,
            "payload": [0, 0], "mode": "cyclic", "period_ms": 100, "delay_ms": 0,
            "repetitions": 0, "dbc": null, "waveform": null
        });
        serde_json::from_value(text).unwrap()
    };
    let mut base = GeneratorConfig::default();
    base.messages = ["a", "b", "c"].map(message).into();
    let change = |name: &str, change: fn(&mut GeneratorConfig)| -> (String, Apply) {
        let apply = move |text: &str| {
            let mut config = GeneratorConfig::decode(text).unwrap();
            change(&mut config);
            config.encode().unwrap()
        };
        (format!("messages/{name}"), Box::new(apply))
    };
    fn at<'a>(config: &'a mut GeneratorConfig, id: &str) -> &'a mut MessageConfig {
        let mut messages = config.messages.iter_mut();
        messages.find(|message| message.id == id).unwrap()
    }
    let changes = vec![
        change("a period", |config| at(config, "a").period_ms = 20),
        change("a name", |config| at(config, "a").name = "A".into()),
        change("remove b", |config| {
            config.messages.retain(|message| message.id != "b");
        }),
        change("c", |config| at(config, "c").can_id = 0x200),
        change("add", |config| {
            let mut message = at(config, "a").clone();
            message.id = "d".into();
            message.name = "d".into();
            message.period_ms = 100;
            config.messages.push(message);
        }),
    ];
    (base.encode().unwrap(), changes)
}

fn report(kind: &str, base: &str, changes: &[(String, Apply)]) -> Report {
    let changes: Vec<_> = changes
        .iter()
        .map(|(object, apply)| Change { object, apply })
        .collect();
    let home = home(&["can1", "can2"]);
    let contracts = Contracts { home: &home };
    merge_test::run(&contracts, &widget(kind, base), &changes)
        .unwrap_or_else(|error| panic!("{kind}: {error}"))
}

/// REQ-GIT-016, REQ-GIT-020, REQ-GIT-021. A lower limit is welcome, a higher
/// one needs a reason: it is what users have to resolve by hand.
#[test]
fn changes_of_the_built_in_widgets_merge() {
    let json = |(base, changes): (Value, Vec<(String, Apply)>)| (base.to_string(), changes);
    for entry in CATALOG {
        // Allowed conflicts. All are changes of neighbouring lines, mostly at
        // the end of a list.
        let ((base, changes), limit) = match entry.kind {
            "builtin.trace" => (json(trace()), 2),
            "builtin.graphics" | "builtin.numeric" | "builtin.xcp.calibration" => (json(plot()), 3),
            // Both rules for the pairs of an XY Plot are one decision.
            XY_KIND => (json(xy()), 4),
            "builtin.canopen" => (json(canopen()), 2),
            NETWORK_KIND | DIAGNOSTICS_KIND => (json(j1939()), 1),
            // Periodic reading and the input of the rows both follow the row axis.
            "builtin.xcp.array" => (json(array()), 1),
            GENERATOR_KIND => (generator(), 0),
            kind if kind.starts_with("builtin.xcp.") => (json(xcp()), 2),
            // The other widgets save no settings.
            _ => ((String::new(), Vec::new()), 0),
        };
        let report = report(entry.kind, &base, &changes);
        assert!(report.wrong.is_empty(), "{}: {report:?}", entry.kind);
        assert!(
            report.conflicts.len() <= limit,
            "{}: {report:?}",
            entry.kind
        );
        let settings = Contracts {
            home: &home(&["can1"]),
        }
        .contract(entry.kind)
        .settings
        .len();
        assert_eq!(settings == 0, changes.is_empty(), "{}", entry.kind);
    }
}

/// All settings that name a channel, and the names of `value` itself.
fn channels(value: &Value, found: &mut Vec<Value>) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                // A Trace also has a column and a text filter of this name.
                let names = matches!(name.as_str(), "channel" | "dbc_channel");
                if names && !value.is_boolean() && value != "" {
                    found.push(value.clone());
                }
                channels(value, found);
            }
        }
        Value::Array(entries) => entries.iter().for_each(|entry| channels(entry, found)),
        _ => {}
    }
}

/// Somebody else adds a channel that the application counts first. No widget
/// changes, and each one still means the same channel.
#[test]
fn another_channel_changes_no_widget() {
    let (old, new) = (home(&["can1", "can2"]), home(&["aux", "can1", "can2"]));
    let canopen_signal = json!({
        "resource": "a.eds", "channel": "can2", "node": 1, "direction": "transmit",
        "pdo": 1, "index": 0x6041, "subindex": 0, "name": "Status"
    });
    let mut plot = plot().0;
    let bindings = plot["bindings"].as_array_mut().unwrap();
    bindings[0]["channel"] = Value::Null;
    bindings.push(canopen_signal);
    let mut trace = trace().0;
    trace["preferences"]["summary_signals"] =
        json!([{"channel": "can2", "id": 1, "extended": false, "message": "M", "signals": ["a"]}]);
    trace["objects"]["filters"]["engine-1"]["pass"][1]["channel"] = json!("all");
    trace["objects"]["filters"]["engine-1"]["pass"][2]["channel"] = json!("can2");
    let j1939 = json!({"channel": "can2"});
    for (kind, value, count) in [
        ("builtin.trace", trace, 11),
        ("builtin.graphics", plot.clone(), 5),
        ("builtin.xcp.calibration", plot, 5),
        ("builtin.canopen", canopen().0, 3),
        (NETWORK_KIND, j1939.clone(), 1),
        (DIAGNOSTICS_KIND, j1939.clone(), 1),
        ("builtin.xcp.session", j1939, 1),
    ] {
        let saved = |home, text: &str| Contracts { home }.complete(&widget(kind, text)).unwrap();
        let text = saved(&old, &value.to_string());
        let mut names = Vec::new();
        channels(&serde_json::from_str(&text).unwrap(), &mut names);
        assert_eq!(names.len(), count, "{kind}: {text}");
        assert!(names.iter().all(|name| !name.is_number()), "{kind}: {text}");
        assert!(names.contains(&json!("can1")) || count == 1, "{kind}");
        assert_eq!(saved(&new, &text), text, "{kind}");
        // Without the channels the names stay, too.
        assert_eq!(saved(&home(&[]), &text), text, "{kind}");
    }
    let shown = |home| {
        let widget = widget(NETWORK_KIND, r#"{"channel":"can2"}"#);
        let Ok(View::J1939(view)) = read_view(&widget, home, None) else {
            panic!("no J1939 view");
        };
        view.view.channel
    };
    assert_eq!((shown(&old), shown(&new)), (1, 2));
}

/// One user adds the axis of the columns, another one that of the rows.
#[test]
fn new_axes_of_an_array_merge() {
    let base = json!({ "array": variable("map") });
    let changes = [
        set("column_axis", variable("speed")),
        set("row_axis", variable("load")),
    ];
    let report = report("builtin.xcp.array", &base.to_string(), &changes);
    assert!(report.wrong.is_empty() && report.conflicts.is_empty());
}

/// Field names that a widget reads at `path`, from its own error message.
fn fields(kind: &str, path: &str) -> Vec<String> {
    let home = home(&["can1", "can2"]);
    let contracts = Contracts { home: &home };
    let complete = contracts.complete(&widget(kind, "")).unwrap();
    let mut value: Value = serde_json::from_str(&complete).unwrap();
    value.pointer_mut(path).unwrap()["__probe"] = Value::Null;
    let error = read_view(&widget(kind, value), &home, Some(Panel::Canopen))
        .err()
        .unwrap();
    let names = error.split_once("expected").unwrap().1;
    names
        .split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// A new setting has to be declared (REQ-GIT-016).
#[test]
fn every_setting_of_the_built_in_widgets_is_declared() {
    let home = home(&["can1", "can2"]);
    let contracts = Contracts { home: &home };
    for entry in CATALOG {
        let contract = contracts.contract(entry.kind);
        if contract.settings.is_empty() || entry.kind == GENERATOR_KIND {
            continue;
        }
        let nested: &[&str] = if entry.kind == "builtin.trace" {
            &["preferences"]
        } else {
            &[]
        };
        let mut paths = fields(entry.kind, "");
        assert!(paths.len() > 3, "{}: {paths:?}", entry.kind);
        for parent in nested {
            paths.retain(|path| path != parent);
            let names = fields(entry.kind, &format!("/{parent}"));
            assert!(names.len() > 15, "{names:?}");
            paths.extend(names.iter().map(|name| format!("{parent}.{name}")));
        }
        if entry.kind == "builtin.trace" {
            // The groups are files; beside them is only what a person chose.
            paths.retain(|path| path != "objects" && path != "preferences.groups");
            for path in [
                "objects.filters",
                "preferences.groups.on",
                "preferences.groups.bypass",
            ] {
                paths.push(path.into());
            }
        }
        for path in &paths {
            assert!(contract.setting(path).is_some(), "{} {path}", entry.kind);
        }
        for setting in contract.settings {
            let known = |path: &String| {
                setting.path == path || setting.path.starts_with(&format!("{path}."))
            };
            assert!(paths.iter().any(known), "{} {}", entry.kind, setting.path);
        }
    }
}

/// What is sent, read from an ECU or measured never comes from a personal
/// file (REQ-GIT-016).
#[test]
fn routes_and_messages_are_never_personal() {
    let home = home(&["can1", "can2"]);
    let contracts = Contracts { home: &home };
    for (kinds, settings) in [
        (&["builtin.xcp.array"][..], &["array", "live"][..]),
        (&["builtin.canopen"], &["bindings", "timeout_ms"]),
        (
            &[NETWORK_KIND, DIAGNOSTICS_KIND],
            &["channel", "ecu", "own_address"],
        ),
        (&[GENERATOR_KIND], &["groups", "messages", "sequences"]),
        (
            &["builtin.graphics", "builtin.xcp.calibration"],
            &["bindings"],
        ),
        (
            &[
                "builtin.xcp.session",
                "builtin.xcp.daq",
                "builtin.xcp.virtual_ecu",
            ],
            &[
                "channel",
                "request_id",
                "response_id",
                "extended",
                "selected",
                "event",
            ],
        ),
    ] {
        for kind in kinds {
            let contract = contracts.contract(kind);
            for name in settings {
                let setting = contract.setting(name).unwrap();
                assert_eq!(setting.scope, Scope::Project, "{kind} {name}");
            }
        }
    }
}
