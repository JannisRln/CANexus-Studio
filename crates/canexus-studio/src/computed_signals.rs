//! Computed signals of the open project (REQ-SIG-013).
//!
//! The project files are the source: this module follows them, says which
//! formulas cannot be used and why, and hands every edit back as an unsaved
//! change of a file. The decoder computes the values, see
//! [`canexus_core::measurement::runtime::computed`].

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use canexus_core::measurement::{
    runtime::computed::{ComputedSet, ComputedSignal},
    ComputedSignalKey, MeasurementObjectKey as SignalKey,
};
use canexus_project::{
    channel_ref::CanopenReference,
    computed_definition::{ComputedDefinition, ComputedInput, DbcInput},
    LoadedProject,
};

use crate::{
    plot::{ComputedBinding, DbcSignalBinding, SignalBinding},
    project_pages::{portable_path, Home},
    signal_store::SeriesMeta,
};

pub(crate) mod editor;

/// A change of a file; `None` deletes it.
pub(crate) type Change = (String, Option<toml::Table>);

/// Finds what the open project knows about a signal, with its unit.
pub(crate) type Resolve<'a> = &'a dyn Fn(&SignalBinding) -> Option<SeriesMeta>;

/// Whether a formula can be used.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Check {
    /// Why there is no value.
    pub(crate) error: Option<String>,
    /// The error is in the formula itself, not in a signal it needs.
    pub(crate) wrong: bool,
    pub(crate) warning: Option<String>,
}

#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) definition: ComputedDefinition,
    pub(crate) check: Check,
}

impl Entry {
    pub(crate) fn binding(&self) -> SignalBinding {
        binding(&self.definition.id)
    }

    /// How the value comes about, for lists.
    pub(crate) fn origin(&self) -> String {
        match self.definition.script {
            true => "Set by a script".to_owned(),
            false => format!("= {}", self.definition.formula.replace('\n', " ")),
        }
    }

    pub(crate) fn meta(&self) -> SeriesMeta {
        meta(&self.definition.id, &self.definition.unit)
    }
}

fn binding(id: &str) -> SignalBinding {
    SignalBinding::Computed(ComputedBinding {
        computed: id.to_owned(),
    })
}

pub(crate) fn meta(id: &str, unit: &str) -> SeriesMeta {
    SeriesMeta {
        key: SignalKey::Computed(ComputedSignalKey { id: id.to_owned() }),
        message_name: "Computed".into(),
        unit: unit.to_owned(),
        labels: Vec::new(),
        color: 0,
    }
}

/// The computed signals of the open project and what the user changed.
#[derive(Default)]
pub(crate) struct ComputedSignals {
    home: Home,
    /// Text of each file last taken over; `None` without a project.
    seen: Option<BTreeMap<String, String>>,
    /// Sorted by name.
    entries: Vec<Entry>,
    /// Changes the project has not accepted yet, already part of `entries`.
    changes: BTreeMap<String, Option<ComputedDefinition>>,
    /// Why the project does not accept them.
    pub(crate) error: Option<String>,
    set: Arc<ComputedSet>,
}

impl ComputedSignals {
    pub(crate) fn project_open(&self) -> bool {
        self.seen.is_some()
    }

    pub(crate) fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// Folder and channels of the open project, for [`Self::take_over`].
    pub(crate) fn home_of(&self, project: &LoadedProject) -> Home {
        if self.home.is_of(project) {
            self.home.clone()
        } else {
            Home::of(project)
        }
    }

    pub(crate) fn set(&self) -> &Arc<ComputedSet> {
        &self.set
    }

    /// Takes over files that changed outside. Returns whether the signals have
    /// to be checked again.
    pub(crate) fn take_over<'a>(
        &mut self,
        project: Option<Home>,
        files: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> bool {
        let Some(home) = project else {
            let open = self.seen.is_some();
            if open {
                *self = Self::default();
            }
            return open;
        };
        let moved = self.seen.is_none() || self.home.directory != home.directory;
        // The channels of the signals can have other numbers now.
        let counted = !moved && self.home != home;
        if counted {
            self.home.clone_from(&home);
        }
        if moved {
            *self = Self {
                home,
                seen: Some(BTreeMap::new()),
                ..Self::default()
            };
        }
        let files: BTreeMap<&str, &str> = files.collect();
        let seen = self.seen.get_or_insert_with(BTreeMap::new);
        let same = seen.len() == files.len()
            && files
                .iter()
                .all(|(id, text)| seen.get(*id).is_some_and(|seen| seen == text));
        if same {
            return moved || counted;
        }
        *seen = files
            .iter()
            .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
            .collect();
        // An edit made here wins until the project has taken it.
        let changed = self.changes.values().flatten().cloned();
        let mut definitions: Vec<_> = changed.collect();
        definitions.extend(
            files
                .iter()
                .filter(|(id, _)| !self.changes.contains_key(**id))
                // The project was checked when it was opened.
                .filter_map(|(id, text)| ComputedDefinition::decode(id, text).ok()),
        );
        self.replace(definitions);
        true
    }

    fn replace(&mut self, mut definitions: Vec<ComputedDefinition>) {
        definitions.sort_by_cached_key(|definition| {
            (definition.name.to_lowercase(), definition.id.clone())
        });
        self.entries = definitions
            .into_iter()
            .map(|definition| Entry {
                definition,
                check: Check::default(),
            })
            .collect();
    }

    /// Changes for the project. Report each with [`Self::accepted`]; one that
    /// is not accepted is returned again.
    pub(crate) fn changes(&self) -> Vec<Change> {
        let table = |definition: &Option<ComputedDefinition>| match definition {
            Some(definition) => definition.table().ok().map(Some),
            None => Some(None),
        };
        self.changes
            .iter()
            .filter_map(|(id, definition)| Some((id.clone(), table(definition)?)))
            .collect()
    }

    /// Whether the project took over a change, or why not.
    pub(crate) fn accepted(&mut self, id: &str, result: Result<(), String>) {
        self.error = result.as_ref().err().cloned();
        if result.is_ok() {
            self.changes.remove(id);
            // Compare the file next time, also if the change is discarded
            // before it was seen here.
            if let Some(seen) = &mut self.seen {
                seen.insert(id.to_owned(), String::new());
            }
        }
    }

    /// Adds or replaces a signal. The caller checks the signals again.
    fn put(&mut self, definition: ComputedDefinition) {
        let mut definitions = self.others(&definition.id);
        self.changes
            .insert(definition.id.clone(), Some(definition.clone()));
        definitions.push(definition);
        self.replace(definitions);
    }

    /// Deletes a signal. The caller checks the signals again.
    fn delete(&mut self, id: &str) {
        self.changes.insert(id.to_owned(), None);
        let definitions = self.others(id);
        self.replace(definitions);
    }

    fn others(&self, id: &str) -> Vec<ComputedDefinition> {
        self.entries
            .iter()
            .filter(|entry| entry.definition.id != id)
            .map(|entry| entry.definition.clone())
            .collect()
    }

    /// Checks every signal and prepares the usable ones for the decoder.
    pub(crate) fn check(&mut self, resolve: Resolve<'_>) {
        let definitions: Vec<_> = self.entries.iter().map(|e| &e.definition).collect();
        let (set, checks) = check(&definitions, &self.home, resolve);
        self.set = Arc::new(set);
        for (entry, check) in self.entries.iter_mut().zip(checks) {
            entry.check = check;
        }
    }

    /// Checks one signal as if it were part of the project.
    fn check_one(&self, definition: &ComputedDefinition, resolve: Resolve<'_>) -> Check {
        let mut definitions: Vec<_> = self
            .entries
            .iter()
            .map(|entry| &entry.definition)
            .filter(|other| other.id != definition.id)
            .collect();
        definitions.push(definition);
        let (_, checks) = check(&definitions, &self.home, resolve);
        checks.into_iter().next_back().unwrap_or_default()
    }

    /// The signal of an input as displays name it.
    pub(crate) fn binding_of(&self, input: &ComputedInput) -> SignalBinding {
        binding_of(input, &self.home)
    }

    /// The input for a signal, or why a formula of the project cannot use it.
    pub(crate) fn input_of(&self, binding: &SignalBinding) -> Result<ComputedInput, String> {
        Ok(match binding {
            SignalBinding::Dbc(dbc) => {
                let path = dbc.path.as_deref();
                let path = path.and_then(|path| path.strip_prefix(&self.home.directory).ok());
                let path = path.ok_or("The DBC file is not part of the project")?;
                ComputedInput::Dbc(DbcInput {
                    path: portable_path(path)?.to_string_lossy().into_owned(),
                    channel: dbc
                        .channel
                        .map(|channel| self.home.channels.reference(channel)),
                    can_id: dbc.message,
                    extended: dbc.extended,
                    signal: dbc.signal.clone(),
                })
            }
            SignalBinding::Uds(_) => {
                return Err("On-demand UDS reads cannot be used in a formula or trigger.".into())
            }
            SignalBinding::Xcp(xcp) => ComputedInput::Xcp(xcp.clone()),
            SignalBinding::Canopen(signal) => ComputedInput::Canopen(CanopenReference::new(
                signal,
                self.home.channels.reference(signal.channel),
            )),
            SignalBinding::Computed(computed) => ComputedInput::Computed {
                id: computed.computed.clone(),
            },
        })
    }

    /// Name of a computed signal.
    pub(crate) fn name(&self, id: &str) -> Option<&str> {
        let mut entries = self.entries.iter();
        let entry = entries.find(|entry| entry.definition.id == id)?;
        Some(&entry.definition.name)
    }

    /// An unused file name for a new signal.
    fn free_id(&self, name: &str) -> String {
        let taken: BTreeSet<&str> = self
            .entries
            .iter()
            .map(|entry| entry.definition.id.as_str())
            .chain(self.seen.iter().flatten().map(|(id, _)| id.as_str()))
            .chain(self.changes.keys().map(String::as_str))
            .collect();
        crate::trigger_panel::project::file_id(name, "signal", &taken)
    }
}

fn binding_of(input: &ComputedInput, home: &Home) -> SignalBinding {
    match input {
        ComputedInput::Dbc(dbc) => SignalBinding::Dbc(DbcSignalBinding {
            path: Some(home.directory.join(&dbc.path)),
            channel: dbc
                .channel
                .as_ref()
                .map(|channel| home.channels.number(channel)),
            message: dbc.can_id,
            extended: dbc.extended,
            signal: dbc.signal.clone(),
        }),
        ComputedInput::Xcp(xcp) => SignalBinding::Xcp(xcp.clone()),
        ComputedInput::Canopen(signal) => {
            SignalBinding::Canopen(signal.on(home.channels.number(&signal.channel)))
        }
        ComputedInput::Computed { id } => binding(id),
    }
}

/// Name of a signal without its place.
pub(crate) fn short_name(input: &ComputedInput) -> String {
    match input {
        ComputedInput::Dbc(dbc) => dbc.signal.clone(),
        ComputedInput::Xcp(xcp) => xcp.symbol().path(),
        ComputedInput::Canopen(signal) => signal.name.clone(),
        ComputedInput::Computed { id } => id.clone(),
    }
}

/// Everything that is wrong with a formula by itself, else the signal.
fn prepare(
    definition: &ComputedDefinition,
    units: &HashMap<&str, &str>,
    home: &Home,
    resolve: Resolve<'_>,
) -> Result<(ComputedSignal, Option<String>), Check> {
    let wrong = |error: String| Check {
        error: Some(error),
        wrong: true,
        warning: None,
    };
    definition.validate().map_err(wrong)?;
    if definition.script {
        let signal = ComputedSignal {
            meta: meta(&definition.id, &definition.unit),
            name: definition.name.clone(),
            formula: None,
            inputs: Vec::new(),
        };
        return Ok((signal, None));
    }
    let formula = definition.parsed().map_err(wrong)?;
    let mut inputs = Vec::new();
    for name in formula.inputs() {
        let Some(input) = definition.inputs.get(name) else {
            return Err(wrong(format!("{name} is not one of the inputs")));
        };
        let found = match input {
            ComputedInput::Computed { id } => units.get(id.as_str()).map(|unit| meta(id, unit)),
            other => resolve(&binding_of(other, home)),
        };
        inputs.push(found.ok_or_else(|| Check {
            error: Some(match input {
                ComputedInput::Dbc(dbc) => format!(
                    "{name}: {} is not in an assigned DBC file ({})",
                    dbc.signal, dbc.path
                ),
                other => format!("{name}: {} does not exist", short_name(other)),
            }),
            ..Check::default()
        })?);
    }
    let input_units: Vec<&str> = inputs.iter().map(|input| input.unit.as_str()).collect();
    let warning = formula.unit_conflict(&input_units).map(|(a, b)| {
        let named = |index: usize| format!("{} [{}]", formula.inputs()[index], input_units[index]);
        format!("Different units: {} and {}", named(a), named(b))
    });
    let signal = ComputedSignal {
        meta: meta(&definition.id, &definition.unit),
        name: definition.name.clone(),
        formula: Some(formula),
        inputs,
    };
    Ok((signal, warning))
}

fn check(
    definitions: &[&ComputedDefinition],
    home: &Home,
    resolve: Resolve<'_>,
) -> (ComputedSet, Vec<Check>) {
    let units = definitions
        .iter()
        .map(|definition| (definition.id.as_str(), definition.unit.as_str()))
        .collect();
    let mut signals = Vec::new();
    let mut checks: Vec<Check> = definitions
        .iter()
        .map(
            |definition| match prepare(definition, &units, home, resolve) {
                Ok((signal, warning)) => {
                    signals.push(signal);
                    Check {
                        warning,
                        ..Check::default()
                    }
                }
                Err(check) => check,
            },
        )
        .collect();
    let mut names: HashMap<&str, usize> = HashMap::new();
    for definition in definitions {
        *names.entry(&definition.name).or_default() += 1;
    }
    for (definition, check) in definitions.iter().zip(&mut checks) {
        if definition.script && names.get(definition.name.as_str()) > Some(&1) {
            check.warning = Some("Another signal has this name, so no script can set it".into());
        }
    }
    let (set, left) = ComputedSet::new(signals);
    let left: HashSet<&str> = left.iter().map(|key| key.id.as_str()).collect();
    let names: HashMap<&str, &str> = definitions
        .iter()
        .map(|definition| (definition.id.as_str(), definition.name.as_str()))
        .collect();
    // Which computed signals each one uses, as far as they are left out.
    let uses: HashMap<&str, Vec<&str>> = definitions
        .iter()
        .filter(|definition| left.contains(definition.id.as_str()))
        .map(|definition| {
            let formula = definition.parsed().ok();
            let used = formula.iter().flat_map(|formula| formula.inputs());
            let used = used.filter_map(|name| match definition.inputs.get(name)? {
                ComputedInput::Computed { id } => Some(id.as_str()),
                _ => None,
            });
            (definition.id.as_str(), used.collect())
        })
        .collect();
    let broken: Vec<&str> = definitions
        .iter()
        .zip(&checks)
        .filter(|(_, check)| check.error.is_some())
        .map(|(definition, _)| definition.id.as_str())
        .collect();
    for (definition, check) in definitions.iter().zip(&mut checks) {
        let id = definition.id.as_str();
        if !left.contains(id) {
            continue;
        }
        let name = |id: &str| names.get(id).copied().unwrap_or(id).to_owned();
        if let Some(path) = way_back(id, &uses) {
            let path: Vec<_> = path.into_iter().map(name).collect();
            check.error = Some(format!("Needs its own value: {}", path.join(" → ")));
            check.wrong = true;
        } else {
            let mut inputs = uses.get(id).into_iter().flatten();
            let bad = inputs.find(|input| broken.contains(*input) || left.contains(*input));
            check.error = Some(match bad {
                Some(bad) => format!("{} has no value", name(bad)),
                None => "Needs too many signals".to_owned(),
            });
        }
    }
    (set, checks)
}

/// The shortest way from a signal back to itself.
fn way_back<'a>(id: &'a str, uses: &HashMap<&'a str, Vec<&'a str>>) -> Option<Vec<&'a str>> {
    let mut from: HashMap<&str, &str> = HashMap::new();
    let mut next = vec![id];
    while !next.is_empty() {
        let mut later = Vec::new();
        for at in next {
            for used in uses.get(at).into_iter().flatten() {
                if *used == id {
                    let mut path = vec![id, at];
                    let mut step = at;
                    while let Some(before) = from.get(step) {
                        path.push(before);
                        step = before;
                    }
                    path.reverse();
                    return Some(path);
                }
                if !from.contains_key(used) {
                    from.insert(used, at);
                    later.push(*used);
                }
            }
        }
        next = later;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dbc(signal: &str) -> ComputedInput {
        ComputedInput::Dbc(DbcInput {
            path: "dbc/engine.dbc".into(),
            channel: None,
            can_id: 0x10,
            extended: false,
            signal: signal.into(),
        })
    }

    fn definition(id: &str, formula: &str) -> ComputedDefinition {
        let inputs = ["speed", "wheel", "missing"].map(|name| (name.to_owned(), dbc(name)));
        let computed = ["a", "b", "c", "d"].map(|id| {
            let input = ComputedInput::Computed { id: id.into() };
            (id.to_owned(), input)
        });
        ComputedDefinition {
            formula: formula.into(),
            inputs: inputs.into_iter().chain(computed).collect(),
            ..ComputedDefinition::new(id, id.to_uppercase())
        }
    }

    /// Knows the speed and the wheel.
    fn resolve(binding: &SignalBinding) -> Option<SeriesMeta> {
        let SignalBinding::Dbc(dbc) = binding else {
            return None;
        };
        assert_eq!(
            dbc.path.as_deref(),
            Some(std::path::Path::new("/p/dbc/engine.dbc"))
        );
        let unit = match dbc.signal.as_str() {
            "speed" => "km/h",
            "wheel" => "m/s",
            _ => return None,
        };
        let id = canexus_core::can::CanId::standard(0x10)?;
        let mut meta = meta("", unit);
        meta.key = SignalKey::dbc(
            canexus_core::dbc::DbcSourceId::new(1),
            id,
            dbc.signal.clone(),
        );
        Some(meta)
    }

    fn checks(formulas: &[(&str, &str)]) -> Vec<Check> {
        let definitions: Vec<_> = formulas
            .iter()
            .map(|(id, formula)| definition(id, formula))
            .collect();
        let definitions: Vec<_> = definitions.iter().collect();
        check(&definitions, &"/p".into(), &resolve).1
    }

    #[test]
    fn a_problem_is_named_at_the_signal_that_has_it() {
        let found = checks(&[("a", "speed * 2"), ("b", "missing + a"), ("c", "b + a")]);
        assert_eq!(found[0], Check::default());
        assert_eq!(
            found[1].error.as_deref(),
            Some("missing: missing is not in an assigned DBC file (dbc/engine.dbc)")
        );
        assert_eq!(found[2].error.as_deref(), Some("B has no value"));
        assert!(found.iter().all(|check| !check.wrong));
        let found = checks(&[("a", "speed *"), ("b", "d + 1")]);
        assert!(found[0].wrong);
        assert_eq!(found[1].error.as_deref(), Some("d: d does not exist"));
    }

    #[test]
    fn a_signal_of_a_script_needs_no_formula_but_its_own_name() {
        let script = |id: &str, name: &str| ComputedDefinition {
            script: true,
            ..ComputedDefinition::new(id, name)
        };
        let (one, other) = (script("a", "Power"), script("b", "power"));
        let formula = definition("c", "a + speed");
        let found = check(&[&one, &other, &formula], &"/p".into(), &resolve);
        assert_eq!(found.1, vec![Check::default(); 3]);
        assert_eq!(found.0.signals().count(), 3);
        let same = script("d", "Power");
        let found = check(&[&one, &same], &"/p".into(), &resolve).1;
        for check in found {
            assert_eq!(check.error, None);
            assert!(check.warning.unwrap().contains("this name"));
        }
    }

    #[test]
    fn a_cycle_is_shown_with_its_way() {
        let found = checks(&[
            ("a", "b + speed"),
            ("b", "c * 2"),
            ("c", "a - 1"),
            ("d", "a"),
        ]);
        let errors: Vec<_> = found.iter().map(|c| c.error.as_deref().unwrap()).collect();
        assert_eq!(
            errors,
            [
                "Needs its own value: A → B → C → A",
                "Needs its own value: B → C → A → B",
                "Needs its own value: C → A → B → C",
                "A has no value",
            ]
        );
        assert!(found[0].wrong && !found[3].wrong);
        let found = checks(&[("a", "a + speed")]);
        assert_eq!(
            found[0].error.as_deref(),
            Some("Needs its own value: A → A")
        );
    }

    #[test]
    fn different_units_give_a_warning_and_a_value() {
        let found = checks(&[("a", "speed + wheel"), ("b", "speed / 3.6 + wheel")]);
        assert_eq!(
            found[0].warning.as_deref(),
            Some("Different units: speed [km/h] and wheel [m/s]")
        );
        assert_eq!(found[0].error, None);
        assert_eq!(found[1], Check::default());
    }

    #[test]
    fn edits_wait_for_the_project_and_foreign_changes_are_taken_over() {
        let text = |definition: &ComputedDefinition| {
            toml::to_string(&definition.table().unwrap()).unwrap()
        };
        let project = Some(Home::from("/p"));
        let first = text(&definition("first", "speed"));
        let files = [("first", first.as_str())];
        let mut signals = ComputedSignals::default();
        assert!(!signals.project_open());
        assert!(signals.take_over(project.clone(), files.into_iter()));
        assert!(!signals.take_over(project.clone(), files.into_iter()));
        assert_eq!(signals.name("first"), Some("FIRST"));
        assert_eq!(signals.free_id("First"), "first-2");
        assert_eq!(signals.free_id("Öl"), "l");

        let changed = definition("first", "speed * 2");
        signals.put(changed.clone());
        assert_eq!(signals.changes().len(), 1);
        signals.accepted("first", Err("busy".into()));
        assert_eq!(signals.error.as_deref(), Some("busy"));
        // Still the edited one, although the project has the old text.
        let other = text(&definition("second", "speed"));
        let files = [("first", first.as_str()), ("second", other.as_str())];
        assert!(signals.take_over(project.clone(), files.into_iter()));
        assert_eq!(signals.entries()[0].definition, changed);
        assert_eq!(signals.changes().len(), 1);
        signals.accepted("first", Ok(()));
        assert!(signals.changes().is_empty() && signals.error.is_none());
        // The project discarded the edit before it was seen here.
        assert!(signals.take_over(project.clone(), files.into_iter()));
        assert_eq!(signals.entries()[0].definition.formula, "speed");

        signals.delete("second");
        assert_eq!(signals.changes(), [("second".to_owned(), None)]);
        assert_eq!(signals.entries().len(), 1);
        assert!(signals.take_over(None, [].into_iter()));
        assert!(!signals.project_open() && signals.entries().is_empty());
    }

    #[test]
    fn a_dbc_outside_the_project_cannot_be_used() {
        let mut signals = ComputedSignals::default();
        signals.take_over(Some("/p".into()), [].into_iter());
        let input = dbc("speed");
        let mut binding = signals.binding_of(&input);
        assert_eq!(signals.input_of(&binding), Ok(input));
        if let SignalBinding::Dbc(dbc) = &mut binding {
            dbc.path = Some("/other/engine.dbc".into());
        }
        assert!(signals.input_of(&binding).is_err());
    }
}
