//! Measurement lists of an ECU (`canexus/measurements/*.toml`,
//! REQ-XCP-UX-013, DEV-DEC-156).
//!
//! A list names variables of one ECU that are measured together, whether a
//! widget shows them or not. Several lists can be on at the same time. Which
//! ones are on is a default of the project that every person can change for
//! this computer (`canexus/local/measurements.toml`). It only decides what is
//! read, so it has no meaning for safety.
//!
//! `[signals]` has one line per variable: its path and `true`, or a table with
//! the source file if several files define the name. `alias:<name> = true`
//! stands for the variable of an alias (`canexus/symbols`).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

use canexus_core::xcp::metadata::{StoredSymbol, SymbolKey};
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::{
    discovery::Kind,
    objects::{Catalog, ObjectId},
    page_storage::directory,
    personal_files::{existing_file, local_folder, write, LOCAL},
    read_project_text, valid_page_name, LoadError,
};

/// Longest display name of a list in bytes.
pub const MAX_LIST_NAME_BYTES: usize = 128;

/// One measurement list of the project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MeasurementList {
    /// Stable ID and file stem.
    pub id: String,
    /// Display name, or the ID when the file has none.
    pub name: String,
    pub ecu: String,
    /// Whether the list is on for everybody who did not choose otherwise.
    pub active: bool,
    /// Variables by their path or alias. An alias that no file defines is
    /// left out; the reference check reports it.
    pub signals: BTreeMap<String, SymbolKey>,
}

const ALIAS: &str = "alias:";

/// Whether this is a line of `[signals]`.
pub(crate) fn is_entry(path: &str, value: &Value) -> bool {
    match path.strip_prefix(ALIAS) {
        Some(alias) => !alias.is_empty() && value.as_bool() == Some(true),
        None => variable(path, value).is_some(),
    }
}

/// The variable of one line of `[signals]` that names one directly.
pub fn variable(path: &str, value: &Value) -> Option<SymbolKey> {
    let stored = match value {
        Value::Boolean(true) => StoredSymbol {
            signal: Some(path.to_owned()),
            ..StoredSymbol::default()
        },
        Value::Table(table) => {
            let mut stored: StoredSymbol = Value::Table(table.clone()).try_into().ok()?;
            if stored.signal.is_some() {
                return None;
            }
            if stored.root.is_none() {
                stored.signal = Some(path.to_owned());
            }
            stored
        }
        _ => return None,
    };
    let key = SymbolKey::try_from(stored).ok()?;
    (key.path() == path).then_some(key)
}

/// What stands behind the path of a variable in `[signals]`.
pub fn entry(key: &SymbolKey) -> Result<Value, &'static str> {
    let mut stored = StoredSymbol::from(key);
    stored.signal = None;
    if stored == StoredSymbol::default() {
        return Ok(Value::Boolean(true));
    }
    Value::try_from(stored).map_err(|_| "This variable cannot be stored")
}

/// Every measurement list of a project, by name.
#[must_use]
pub fn read(catalog: &Catalog) -> Vec<MeasurementList> {
    let aliases = aliases(catalog);
    let mut lists: Vec<_> = catalog
        .files()
        .iter()
        .filter(|(id, _)| id.0 == Kind::Measurements)
        .filter_map(|(id, file)| {
            let table = parse(&file.text)?;
            let name = table.get("name").and_then(Value::as_str).map(str::trim);
            let ecu = table.get("ecu")?.as_str()?.to_owned();
            let own = aliases.get(&ecu);
            Some(MeasurementList {
                id: id.1.clone(),
                name: name
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&id.1)
                    .to_owned(),
                ecu,
                active: table
                    .get("active")
                    .and_then(Value::as_bool)
                    .unwrap_or_default(),
                signals: table
                    .get("signals")?
                    .as_table()?
                    .iter()
                    .filter_map(|(path, value)| {
                        let variable = match path.strip_prefix(ALIAS) {
                            Some(alias) => own?.get(alias)?.clone(),
                            None => variable(path, value)?,
                        };
                        Some((path.clone(), variable))
                    })
                    .collect(),
            })
        })
        .collect();
    lists.sort_by(|a, b| (a.name.to_lowercase(), &a.id).cmp(&(b.name.to_lowercase(), &b.id)));
    lists
}

/// Variables of the aliases, by ECU and name.
fn aliases(catalog: &Catalog) -> BTreeMap<String, BTreeMap<String, SymbolKey>> {
    let mut found: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for (id, file) in catalog.files() {
        if id.0 != Kind::Symbols {
            continue;
        }
        let Some(table) = parse(&file.text) else {
            continue;
        };
        let ecu = table.get("ecu").and_then(Value::as_str);
        let names = table.get("aliases").and_then(Value::as_table);
        let (Some(ecu), Some(names)) = (ecu, names) else {
            continue;
        };
        let own = found.entry(ecu.to_owned()).or_default();
        for (name, target) in names {
            let target = target.as_str();
            if let Some(key) = target.and_then(|path| variable(path, &Value::Boolean(true))) {
                own.insert(name.clone(), key);
            }
        }
    }
    found
}

fn parse(text: &str) -> Option<Table> {
    text.trim_start_matches('\u{feff}').parse().ok()
}

fn checked_name(name: &str) -> Result<String, &'static str> {
    let name = name.trim();
    if name.is_empty() || name.len() > MAX_LIST_NAME_BYTES || name.chars().any(char::is_control) {
        return Err("Enter a name of at most 128 characters");
    }
    Ok(name.to_owned())
}

/// File name for a new list: from its display name, and not used yet.
fn free_id(catalog: &Catalog, name: &str) -> String {
    let mut base = String::new();
    for letter in name.to_lowercase().chars() {
        match letter {
            'a'..='z' | '0'..='9' => base.push(letter),
            'ä' => base.push_str("ae"),
            'ö' => base.push_str("oe"),
            'ü' => base.push_str("ue"),
            'ß' => base.push_str("ss"),
            _ if base.ends_with('-') => {}
            _ => base.push('-'),
        }
    }
    let base: String = base.trim_matches('-').chars().take(48).collect();
    let base = base.trim_end_matches('-');
    let used = |id: &str| {
        !valid_page_name(id)
            || catalog
                .files()
                .contains_key(&ObjectId(Kind::Measurements, id.to_owned()))
    };
    let base = if valid_page_name(base) {
        base.to_owned()
    } else {
        format!("list-{base}").trim_end_matches('-').to_owned()
    };
    if !used(&base) {
        return base;
    }
    (2..)
        .map(|number| format!("{base}-{number}"))
        .find(|id| !used(id))
        .unwrap_or(base)
}

/// Content of a new, empty list.
pub fn create(catalog: &Catalog, name: &str, ecu: &str) -> Result<(ObjectId, Table), &'static str> {
    let name = checked_name(name)?;
    let id = free_id(catalog, &name);
    let mut table = Table::new();
    table.insert("schema_version".into(), Value::Integer(1));
    table.insert("id".into(), Value::String(id.clone()));
    table.insert("name".into(), Value::String(name));
    table.insert("ecu".into(), Value::String(ecu.to_owned()));
    table.insert("signals".into(), Value::Table(Table::new()));
    Ok((ObjectId(Kind::Measurements, id), table))
}

/// The stored content of the list `id`.
pub fn stored(catalog: &Catalog, id: &str) -> Result<(ObjectId, Table), &'static str> {
    let key = ObjectId(Kind::Measurements, id.to_owned());
    let table = catalog.files().get(&key).and_then(|file| parse(&file.text));
    Ok((
        key,
        table.ok_or("The measurement list does not exist any more")?,
    ))
}

/// A second list with the variables of `id`. It is off by default.
pub fn duplicate(
    catalog: &Catalog,
    id: &str,
    name: &str,
) -> Result<(ObjectId, Table), &'static str> {
    let (_, mut table) = stored(catalog, id)?;
    let name = checked_name(name)?;
    let new_id = free_id(catalog, &name);
    table.insert("id".into(), Value::String(new_id.clone()));
    table.insert("name".into(), Value::String(name));
    table.remove("active");
    Ok((ObjectId(Kind::Measurements, new_id), table))
}

/// Changes the display name. The file keeps its name, so nothing that refers
/// to the list changes.
pub fn rename(table: &mut Table, name: &str) -> Result<(), &'static str> {
    table.insert("name".into(), Value::String(checked_name(name)?));
    Ok(())
}

/// Sets whether the list is on for everybody who did not choose otherwise.
pub fn set_active(table: &mut Table, active: bool) {
    if active {
        table.insert("active".into(), Value::Boolean(true));
    } else {
        table.remove("active");
    }
}

/// Adds variables. One that is in the list already stays as it is.
pub fn add<'a>(
    table: &mut Table,
    variables: impl IntoIterator<Item = &'a SymbolKey>,
) -> Result<(), &'static str> {
    let signals = signals(table)?;
    for key in variables {
        let path = key.path();
        let new = entry(key)?;
        match signals.get(&path) {
            Some(known) if *known == new => {}
            Some(_) => {
                return Err("The list already has a variable with this name of another source file")
            }
            None => {
                signals.insert(path, new);
            }
        }
    }
    Ok(())
}

/// Removes variables by path.
pub fn remove(table: &mut Table, paths: &BTreeSet<String>) -> Result<(), &'static str> {
    signals(table)?.retain(|path, _| !paths.contains(path));
    Ok(())
}

fn signals(table: &mut Table) -> Result<&mut Table, &'static str> {
    table
        .get_mut("signals")
        .and_then(Value::as_table_mut)
        .ok_or("The measurement list is unreadable")
}

const FILE: &str = "measurements.toml";
/// The file, as problems name it.
const NAME: &str = "canexus/local/measurements.toml";
const SCHEMA_VERSION: u32 = 1;
const HEADER: &str = "# Measurement lists this computer has on or off. Not in Git; without an entry\n# the default of the project is used.\n";
const MAX_ENTRIES: usize = 4096;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    lists: BTreeMap<String, bool>,
    /// The shown signals of an ECU, by its ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    shown: BTreeMap<String, bool>,
}

/// What this computer has on or off, where that differs from the project.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ActiveLists {
    lists: BTreeMap<String, bool>,
    shown: BTreeMap<String, bool>,
}

fn decode(text: &str) -> Result<ActiveLists, String> {
    let file: File = toml::from_str(text).map_err(|error| error.message().to_owned())?;
    if file.schema_version != SCHEMA_VERSION {
        return Err("unsupported version".into());
    }
    if file.lists.len() + file.shown.len() > MAX_ENTRIES {
        return Err("too many entries".into());
    }
    Ok(ActiveLists {
        lists: file.lists,
        shown: file.shown,
    })
}

impl ActiveLists {
    /// Reads the choice of this computer.
    ///
    /// # Errors
    /// If the file cannot be used. The defaults of the project apply then.
    pub fn load(project: &Path) -> Result<Self, String> {
        let read = || -> Result<Self, String> {
            let folder = directory(project, LOCAL, false).map_err(|error| error.to_string())?;
            let Some(folder) = folder else {
                return Ok(Self::default());
            };
            let path = folder.join(FILE);
            if !existing_file(&path).map_err(|error| error.to_string())? {
                return Ok(Self::default());
            }
            decode(&read_project_text(&path).map_err(|error| error.to_string())?)
        };
        read()
    }

    /// Whether `list` is on.
    #[must_use]
    pub fn list(&self, list: &MeasurementList) -> bool {
        self.lists.get(&list.id).copied().unwrap_or(list.active)
    }

    /// Whether the signals that plots and value displays show are measured.
    #[must_use]
    pub fn shown(&self, ecu: &str, default: bool) -> bool {
        self.shown.get(ecu).copied().unwrap_or(default)
    }

    /// Switches a list on or off for this computer.
    pub fn set_list(&mut self, list: &MeasurementList, on: bool) {
        set(&mut self.lists, &list.id, on, list.active);
    }

    /// Forgets the choice for a list that is deleted.
    pub fn forget(&mut self, id: &str) {
        self.lists.remove(id);
    }

    /// Switches the shown signals of an ECU on or off for this computer.
    pub fn set_shown(&mut self, ecu: &str, on: bool, default: bool) {
        set(&mut self.shown, ecu, on, default);
    }

    /// Writes the choice of this computer. Changes no project file.
    ///
    /// # Errors
    /// If the existing file is not one of ours: it is never overwritten.
    pub fn save(&self, project: &Path) -> Result<(), LoadError> {
        let invalid = |message: String| LoadError::Schema {
            key_path: NAME.into(),
            message,
        };
        let known = Self::load(project)
            .map_err(|error| invalid(format!("not overwritten, correct or delete it: {error}")))?;
        if known == *self {
            return Ok(());
        }
        let target = local_folder(project)?.join(FILE);
        if self.lists.is_empty() && self.shown.is_empty() {
            return match fs::remove_file(&target) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => Err(LoadError::Io {
                    kind: error.kind(),
                    message: format!("{}: {error}", target.display()),
                }),
                _ => Ok(()),
            };
        }
        let text = toml::to_string(&File {
            schema_version: SCHEMA_VERSION,
            lists: self.lists.clone(),
            shown: self.shown.clone(),
        })
        .map_err(|error| invalid(error.to_string()))?;
        write(&target, &format!("{HEADER}{text}"))
    }
}

/// Only a difference to the project is stored, so that a later change of the
/// default reaches everybody who agreed with the old one.
fn set(entries: &mut BTreeMap<String, bool>, id: &str, on: bool, default: bool) {
    if on == default {
        entries.remove(id);
    } else {
        entries.insert(id.to_owned(), on);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::ObjectEdit;
    use std::path::PathBuf;

    const ECU: &str = "schema_version = 1\nid = 'motor'\n";

    fn project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("canexus.toml");
        fs::write(&file, "schema_version = 1\n[project]\nname = 'ECU'\n").unwrap();
        fs::create_dir_all(dir.path().join("canexus/ecus")).unwrap();
        fs::write(dir.path().join("canexus/ecus/motor.toml"), ECU).unwrap();
        (dir, file)
    }

    fn named(path: &str) -> SymbolKey {
        variable(path, &Value::Boolean(true)).unwrap()
    }

    #[test]
    fn a_list_has_one_sorted_line_per_variable() {
        let (dir, file) = project();
        let mut session = ObjectEdit::shared(&file).unwrap();
        let (id, mut table) =
            create(&session.preview().unwrap(), "Ladedruck Nr. 1", "motor").unwrap();
        assert_eq!(id.1, "ladedruck-nr-1");
        let counter = SymbolKey {
            unit: Some("src/can.c".into()),
            ..named("rx_count")
        };
        // A name that the C notation does not express.
        let template = SymbolKey {
            root: "table<a.b>".into(),
            ..named("x")
        };
        let mut keys = vec![counter, named("engine.wheels[2].speed"), template];
        add(&mut table, &keys).unwrap();
        session.stage(id.clone(), Some(table)).unwrap();
        session.save().unwrap();
        let path = dir.path().join("canexus/measurements/ladedruck-nr-1.toml");
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "ecu = \"motor\"\nid = \"ladedruck-nr-1\"\nname = \"Ladedruck Nr. 1\"\nschema_version = 1\n\n\
             [signals]\n\"engine.wheels[2].speed\" = true\nrx_count = { unit = \"src/can.c\" }\n\
             \"table<a.b>\" = { root = \"table<a.b>\" }\n",
        );

        // A later variable is one new line at its place.
        let mut session = ObjectEdit::shared(&file).unwrap();
        let (id, mut table) = stored(&session.preview().unwrap(), &id.1).unwrap();
        keys.push(named("oil"));
        add(&mut table, &keys).unwrap();
        set_active(&mut table, true);
        session.stage(id, Some(table)).unwrap();
        session.save().unwrap();
        let changed = fs::read_to_string(&path).unwrap();
        let new: Vec<_> = changed
            .lines()
            .filter(|line| !text.lines().any(|old| old == *line))
            .collect();
        assert_eq!(new, ["active = true", "oil = true"]);
        assert!(
            changed.contains("speed\" = true\noil = true\nrx_count"),
            "{changed}"
        );

        let lists = read(&crate::load(&file).unwrap().objects);
        assert_eq!(lists.len(), 1);
        assert!(lists[0].active);
        keys.sort_by_key(SymbolKey::path);
        assert_eq!(lists[0].signals.values().cloned().collect::<Vec<_>>(), keys);
    }

    #[test]
    fn an_alias_stands_for_its_variable() {
        let (dir, file) = project();
        for (folder, name, content) in [
            ("symbols", "names", "[aliases]\nrpm = 'engine.speed'"),
            (
                "measurements",
                "idle",
                "[signals]\n'alias:rpm' = true\n'alias:lost' = true",
            ),
        ] {
            let folder = dir.path().join("canexus").join(folder);
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join(format!("{name}.toml")),
                format!("schema_version = 1\nid = '{name}'\necu = 'motor'\n{content}\n"),
            )
            .unwrap();
        }
        let lists = read(&crate::load(&file).unwrap().objects);
        let expected = BTreeMap::from([("alias:rpm".to_owned(), named("engine.speed"))]);
        assert_eq!(lists[0].signals, expected);
    }

    #[test]
    fn invalid_lists_are_refused() {
        let (dir, file) = project();
        let folder = dir.path().join("canexus/measurements");
        fs::create_dir_all(&folder).unwrap();
        for content in [
            "ecu = 'motor'\n[signals]\nspeed = 10",
            "ecu = 'motor'\n[signals]\nspeed = false",
            "ecu = 'motor'\n[signals]\n'alias:rpm' = 50",
            "ecu = 'motor'\n[signals]\n'' = true",
            "ecu = 'motor'\n[signals]\nspeed = { unit = 1 }",
            "ecu = 'motor'\n[signals]\nspeed = { root = 'other' }",
            "ecu = 'motor'\n[signals]\nspeed = { signal = 'speed' }",
            "ecu = 'motor'\nactive = 1\n[signals]\nspeed = true",
            "ecu = 'other'\n[signals]\nspeed = true",
            "ecu = 'motor'",
        ] {
            let text = format!("schema_version = 1\nid = 'idle'\n{content}\n");
            fs::write(folder.join("idle.toml"), text).unwrap();
            assert!(crate::load(&file).is_err(), "{content}");
        }
    }

    #[test]
    fn names_make_free_file_names() {
        let (_dir, file) = project();
        let mut session = ObjectEdit::shared(&file).unwrap();
        for (name, id) in [
            ("Leerlauf", "leerlauf"),
            ("leerlauf", "leerlauf-2"),
            ("Öl & Kühlung", "oel-kuehlung"),
            ("10 ms", "list-10-ms"),
            ("測定", "list"),
        ] {
            let (key, table) = create(&session.preview().unwrap(), name, "motor").unwrap();
            assert_eq!(key.1, id);
            session.stage(key, Some(table)).unwrap();
        }
        let catalog = session.preview().unwrap();
        for wrong in ["", "  ", "a\nb"] {
            assert!(create(&catalog, wrong, "motor").is_err());
        }
        let (copy, table) = duplicate(&catalog, "leerlauf", "Leerlauf").unwrap();
        assert_eq!(copy.1, "leerlauf-3");
        assert_eq!(table["id"].as_str(), Some("leerlauf-3"));
    }

    #[test]
    fn one_name_stands_for_one_variable() {
        let mut table: Table = "[signals]\nrx_count = { unit = 'a.c' }".parse().unwrap();
        let other = SymbolKey {
            unit: Some("b.c".into()),
            ..named("rx_count")
        };
        assert!(add(&mut table, [&other]).is_err());
        remove(&mut table, &["rx_count".to_owned()].into()).unwrap();
        add(&mut table, [&other]).unwrap();
    }

    #[test]
    fn a_computer_stores_only_what_differs_from_the_project() {
        let (_dir, file) = project();
        let list = |id: &str, active| MeasurementList {
            id: id.into(),
            name: id.into(),
            ecu: "motor".into(),
            active,
            signals: BTreeMap::new(),
        };
        let (idle, boost) = (list("idle", true), list("boost", false));
        let mut own = ActiveLists::load(&file).unwrap();
        assert!(own.list(&idle) && !own.list(&boost));
        assert!(own.shown("motor", true) && !own.shown("motor", false));
        own.set_list(&idle, true);
        own.save(&file).unwrap();
        let local = file.with_file_name(NAME);
        assert!(!local.exists(), "nothing differs");
        own.set_list(&idle, false);
        own.set_list(&boost, true);
        own.set_shown("motor", false, true);
        own.save(&file).unwrap();
        let text = fs::read_to_string(&local).unwrap();
        assert!(
            text.ends_with("[lists]\nboost = true\nidle = false\n\n[shown]\nmotor = false\n"),
            "{text}"
        );
        assert!(local.with_file_name(".gitignore").exists());
        let mut again = ActiveLists::load(&file).unwrap();
        assert_eq!(again, own);
        assert!(!again.list(&idle) && again.list(&boost));
        again.set_list(&idle, true);
        again.set_list(&boost, false);
        again.set_shown("motor", true, true);
        again.save(&file).unwrap();
        assert!(!local.exists());

        fs::write(&local, "schema_version = 2\n").unwrap();
        assert!(ActiveLists::load(&file).is_err());
        let loaded = crate::load(&file).unwrap();
        assert_eq!(loaded.active_lists, ActiveLists::default());
        assert_eq!(
            loaded.diagnostics[0].code,
            crate::DiagnosticCode::LocalMeasurements
        );
        assert!(own.save(&file).is_err());
        assert_eq!(fs::read_to_string(&local).unwrap(), "schema_version = 2\n");
    }
}
