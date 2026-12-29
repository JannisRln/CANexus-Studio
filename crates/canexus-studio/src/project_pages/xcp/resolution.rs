//! Project-owned uses, independent of display names and transient search hits.
use super::{
    symbol_index::{Index, Row},
    LoadedProject, ProjectUi, Selection,
};
use canexus_core::{symbol_search::a2l, xcp::metadata::SymbolKey};
use canexus_project::{discovery::Kind, measurement_lists, objects::ObjectId, RevisionedInput};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub(super) struct Extra {
    pub unit: String,
    pub description: String,
    pub conversion: String,
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Binding {
    pub owner: ObjectId,
    pub file: String,
    pub ecu: String,
    pub key: String,
    pub path: String,
    pub alias: bool,
    /// The variable, if the file says more than its path.
    pub symbol: Option<SymbolKey>,
    pub uses: std::sync::Arc<[Binding]>,
    pub evidence: Evidence,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Evidence {
    pub path: String,
    pub unit: Option<String>,
    pub expected: Option<super::ScalarFacts>,
    pub expected_type: Option<String>,
    pub expected_unit: Option<String>,
    pub conversion: Option<String>,
}

impl Evidence {
    /// Nothing but the name must stay the same.
    fn is_name_only(&self) -> bool {
        self.expected.is_none()
            && self.expected_type.is_none()
            && self.expected_unit.is_none()
            && self.conversion.is_none()
    }

    fn check(
        &self,
        row: &Row,
        extra: &Extra,
        facts: &super::ScalarFacts,
    ) -> Result<(), &'static str> {
        if self
            .expected_type
            .as_ref()
            .is_some_and(|ty| ty != &row.ty && ty != &facts.representation)
            || self.expected.as_ref().is_some_and(|old| old != facts)
        {
            return Err("Type or layout changed");
        }
        if self
            .expected_unit
            .as_ref()
            .is_some_and(|u| u != &extra.unit)
        {
            return Err("Unit changed or unavailable");
        }
        if self
            .conversion
            .as_ref()
            .is_some_and(|c| c != &extra.conversion)
        {
            return Err("Conversion changed or unavailable");
        }
        if self
            .unit
            .as_ref()
            .is_some_and(|cu| row.selection.as_ref().is_none_or(|s| s.other_unit(cu)))
        {
            return Err("Different compilation unit");
        }
        Ok(())
    }

    pub fn score(&self, row: &Row, extra: &Extra) -> usize {
        let mut cost = distance(&self.path, row);
        if let Ok(facts) = &row.facts {
            if self.check(row, extra, facts).is_err() {
                cost += 2000;
            }
            if self
                .unit
                .as_ref()
                .is_some_and(|cu| row.selection.as_ref().is_some_and(|s| s.other_unit(cu)))
            {
                cost += 128;
            }
        }
        cost
    }
}

impl Binding {
    pub fn compatible(&self, index: &Index, row: &Row) -> Result<(), String> {
        if !index.complete {
            return Err("Incomplete catalog. Cannot prove a unique shared target.".into());
        }
        match index.find(&row.name).len() {
            1 => {}
            0 => return Err("Missing selector".into()),
            _ => return Err("Ambiguous qualified path".into()),
        }
        let facts = row.facts.as_ref().map_err(Clone::clone)?;
        let extra = index.owners.fields(Some(&self.ecu), &row.name);
        for usage in std::iter::once(self).chain(self.uses.iter()) {
            usage
                .evidence
                .check(row, extra, facts)
                .map_err(|reason| format!("{} · {reason}", usage.file))?;
        }
        Ok(())
    }

    pub fn status(&self, index: &Index) -> Result<(), String> {
        // Exact, also behind a pointer, which the hierarchy does not list.
        let known = self
            .symbol
            .clone()
            .and_then(|symbol| Selection::from_key(symbol, Some(self.ecu.clone())))
            .is_some_and(|selection| index.validate(&selection).is_ok());
        if known && self.evidence.is_name_only() {
            return Ok(());
        }
        let row = index
            .find(&self.path)
            .first()
            .and_then(|&id| index.row(id))
            .ok_or_else(|| {
                if index.complete {
                    "Missing"
                } else {
                    "Incomplete index"
                }
                .to_owned()
            })?;
        self.compatible(index, &row)
    }

    pub fn proposed(
        &self,
        project: &ProjectUi,
        index: &Index,
        row: &Row,
    ) -> Result<toml::Table, String> {
        self.compatible(index, row)?;
        if self.path == row.name {
            return Err("Choose a different target".into());
        }
        let catalog = project.symbol_catalog().ok_or("Project unavailable")?;
        let mut table = read(catalog, &self.owner)?;
        if table.get("ecu").and_then(toml::Value::as_str) != Some(&self.ecu) {
            return Err("Owner ECU changed".into());
        }
        let payload = match self.owner.0 {
            Kind::Symbols => "aliases",
            Kind::Calibration => "values",
            Kind::Measurements => "signals",
            _ => return Err("Unsupported owner".into()),
        };
        let entries = table
            .get_mut(payload)
            .and_then(toml::Value::as_table_mut)
            .ok_or("Missing owner payload")?;
        if self.alias {
            let target = entries
                .get_mut(&self.key)
                .ok_or("Alias no longer present")?;
            if target.as_str() != Some(&self.path) {
                return Err("Alias changed since inspection".into());
            }
            *target = toml::Value::String(row.name.clone());
        } else {
            rename(entries, &self.key, &row.name)?;
            if self.owner.0 == Kind::Measurements {
                let target = row.selection.as_ref().ok_or("Unavailable selector")?;
                entries.insert(row.name.clone(), measurement_lists::entry(&target.key())?);
            }
            let contract = if self.owner.0 == Kind::Measurements {
                "signal_contracts"
            } else {
                "contracts"
            };
            if let Some(contracts) = table.get_mut(contract) {
                let contracts = contracts.as_table_mut().ok_or("Malformed contracts")?;
                if contracts.contains_key(&self.key) {
                    rename(contracts, &self.key, &row.name)?;
                }
            }
        }
        Ok(table)
    }
}

fn rename(entries: &mut toml::Table, from: &str, to: &str) -> Result<(), String> {
    if entries.contains_key(to) {
        return Err("Destination already exists".into());
    }
    let value = entries.remove(from).ok_or("Binding no longer present")?;
    entries.insert(to.into(), value);
    Ok(())
}

#[derive(Default, Debug)]
pub(super) struct Owners {
    pub ecus: BTreeSet<String>,
    fields: BTreeMap<String, BTreeMap<String, Extra>>,
    pub bindings: Vec<Binding>,
    empty: Extra,
}

fn read(catalog: &canexus_project::objects::Catalog, id: &ObjectId) -> Result<toml::Table, String> {
    catalog
        .files()
        .get(id)
        .ok_or("Missing project object")?
        .text
        .trim_start_matches('\u{feff}')
        .parse()
        .map_err(|e: toml::de::Error| e.to_string())
}

pub(super) fn check_ecu(
    project: &LoadedProject,
    artifact: &str,
    selection: &Selection,
) -> Result<(), String> {
    if let Some(ecu) = &selection.ecu {
        let table = read(&project.objects, &ObjectId(Kind::Ecus, ecu.clone()))?;
        if table.get("elf").and_then(toml::Value::as_str) != Some(artifact) {
            return Err("Symbol belongs to another ECU or firmware".into());
        }
    }
    Ok(())
}

impl Owners {
    /// Every annotated path per ECU, for the signal engine's annotations.
    pub fn annotations(&self) -> impl Iterator<Item = (&str, &str, &Extra)> {
        self.fields.iter().flat_map(|(ecu, paths)| {
            paths
                .iter()
                .map(move |(path, extra)| (ecu.as_str(), path.as_str(), extra))
        })
    }

    pub fn fields(&self, ecu: Option<&str>, path: &str) -> &Extra {
        ecu.and_then(|id| self.fields.get(id))
            .and_then(|m| m.get(path))
            .unwrap_or(&self.empty)
    }

    pub fn load(project: &LoadedProject, artifact: &str) -> Result<Self, String> {
        let mut result = Self::default();
        for id in project
            .objects
            .files()
            .keys()
            .filter(|id| id.0 == Kind::Ecus)
        {
            if read(&project.objects, id)?
                .get("elf")
                .and_then(toml::Value::as_str)
                == Some(artifact)
            {
                result.ecus.insert(id.1.clone());
            }
        }
        let mut dependencies: BTreeMap<(String, String), Vec<Binding>> = BTreeMap::new();
        let mut count = 0usize;
        for (id, file) in project.objects.files() {
            let payload = match id.0 {
                Kind::Symbols => "aliases",
                Kind::Metadata => "metadata",
                Kind::Measurements => "signals",
                Kind::Calibration => "values",
                _ => continue,
            };
            let table = read(&project.objects, id)?;
            let Some(ecu) = table
                .get("ecu")
                .and_then(toml::Value::as_str)
                .filter(|ecu| result.ecus.contains(*ecu))
            else {
                continue;
            };
            let path = format!("{}/{}.toml", file.root, id.1);
            let fields = result.fields.entry(ecu.into()).or_default();
            let entries = table
                .get(payload)
                .and_then(toml::Value::as_table)
                .ok_or("Invalid symbol entries")?;
            for (key, value) in entries {
                count += 1;
                if count > 100_000 {
                    return Err("Project symbol entry budget exceeded".into());
                }
                if id.0 == Kind::Metadata {
                    let extra = fields.entry(key.clone()).or_default();
                    extra.unit = value
                        .get("unit")
                        .and_then(toml::Value::as_str)
                        .unwrap_or_default()
                        .into();
                    extra.conversion = value
                        .get("conversion_id")
                        .and_then(toml::Value::as_str)
                        .unwrap_or_default()
                        .into();
                    extra.description = value
                        .get("description")
                        .and_then(toml::Value::as_str)
                        .unwrap_or_default()
                        .into();
                    continue;
                }
                let alias = id.0 == Kind::Symbols;
                let selector = if alias {
                    let selector = value.as_str().ok_or("Invalid alias")?;
                    fields
                        .entry(selector.into())
                        .or_default()
                        .aliases
                        .push(key.clone());
                    selector
                } else {
                    key
                };
                let contracts = if id.0 == Kind::Measurements {
                    "signal_contracts"
                } else {
                    "contracts"
                };
                let expected = |field: &str| {
                    table
                        .get(contracts)?
                        .get(key)?
                        .get(field)?
                        .as_str()
                        .map(String::from)
                };
                let symbol = (id.0 == Kind::Measurements)
                    .then(|| measurement_lists::variable(key, value))
                    .flatten();
                let binding = Binding {
                    owner: id.clone(),
                    file: path.clone(),
                    ecu: ecu.into(),
                    key: key.clone(),
                    path: selector.into(),
                    alias,
                    symbol: symbol.clone(),
                    uses: Default::default(),
                    evidence: Evidence {
                        path: selector.into(),
                        expected_type: expected("type"),
                        expected_unit: expected("unit"),
                        conversion: expected("conversion_id"),
                        unit: symbol
                            .as_ref()
                            .and_then(|symbol| symbol.unit.clone())
                            .or_else(|| expected("compile_unit")),
                        expected: None,
                    },
                };
                if !alias {
                    if let Some(name) = key.strip_prefix("alias:") {
                        dependencies
                            .entry((ecu.into(), name.into()))
                            .or_default()
                            .push(binding);
                        continue;
                    }
                }
                result.bindings.push(binding);
            }
        }
        for binding in &mut result.bindings {
            if binding.alias {
                binding.uses = dependencies
                    .remove(&(binding.ecu.clone(), binding.key.clone()))
                    .unwrap_or_default()
                    .into();
            }
        }
        // An absent alias definition still leaves its consumers available
        // for explicit, individual repair.
        result.bindings.extend(dependencies.into_values().flatten());
        Ok(result)
    }
}

/// Rank evidence only, never choose a target. Prefer equal leaves and paths
/// with more common namespace components over unrelated suggestions.
pub(super) fn distance(path: &str, row: &Row) -> usize {
    name_distance(path, &row.name, &row.leaf) + if row.facts.is_err() { 1000 } else { 0 }
}

/// Cost added to candidates whose leaf does not even contain the saved leaf.
/// They rank behind every evaluated candidate without decoding their layout.
pub(super) const UNRELATED: usize = 10_000;

/// Allocation-free part of [`distance`] from the catalog's path and leaf.
/// It is a lower bound of the full score, so it can rank the millions of
/// unrelated entries of a large ELF without materializing their rows.
pub(super) fn name_distance(path: &str, name: &str, leaf_name: &str) -> usize {
    let leaf = path.rsplit(['.', ':']).next().unwrap_or(path);
    let common = path
        .bytes()
        .zip(name.bytes())
        .take_while(|(a, b)| a.eq_ignore_ascii_case(b))
        .count();
    let mut cost = path.len().saturating_sub(common).min(256);
    if !leaf.eq_ignore_ascii_case(leaf_name) {
        cost += if contains_ignore_case(leaf_name, leaf) {
            300
        } else {
            600
        };
    }
    cost
}

/// Whether `needle` occurs in `haystack`, ignoring ASCII case.
pub(super) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

impl Evidence {
    /// Secondary search score for one catalog entry. Entries whose leaf is
    /// unrelated are ranked by their name alone; only plausible candidates
    /// pay for full row facts (type, layout and compilation-unit checks).
    pub fn quick_score(&self, path: &str, leaf: &str, full: impl FnOnce() -> usize) -> usize {
        let leaf_saved = self.path.rsplit(['.', ':']).next().unwrap_or(&self.path);
        if !contains_ignore_case(leaf, leaf_saved) {
            return UNRELATED + name_distance(&self.path, path, leaf);
        }
        full()
    }
}

/// Only read the selected ECU's explicit, revision-pinned A2L input.
/// Long identifiers are searchable display text, never an address source.
/// The file must keep its load-time revision while the parser reads it.
/// The A2L file of the project with the content it had when it was loaded.
pub(super) fn a2l_input(project: &LoadedProject, path: &str) -> Result<RevisionedInput, String> {
    let resource = project
        .resources
        .iter()
        .find(|r| r.kind == canexus_project::ResourceKind::A2l && r.expression == path)
        .ok_or("Missing A2L resource")?;
    Ok(project
        .instance
        .input(path)
        .map_err(|_| "Invalid A2L path")?
        .at_revision(resource.revision)
        .ok_or("Unavailable A2L revision")?)
}

/// Reads an A2L file; an error if it changed since the project was loaded.
pub(super) fn read_a2l(input: &RevisionedInput) -> Result<a2l::A2l, String> {
    let file = input.open().map_err(|e| e.to_string())?;
    let parsed = a2l::load(input.path())?;
    input.verify(&file).map_err(|e| e.to_string())?;
    Ok(parsed)
}

impl Owners {
    pub fn a2l(&mut self, project: &LoadedProject) -> Result<Vec<(String, String)>, String> {
        let mut names = BTreeSet::new();
        let mut budget =
            usize::try_from(canexus_core::symbol_search::a2l::MAX_BYTES).unwrap_or(usize::MAX);
        for ecu in &self.ecus {
            let table = read(&project.objects, &ObjectId(Kind::Ecus, ecu.clone()))?;
            let Some(path) = table.get("a2l").and_then(toml::Value::as_str) else {
                continue;
            };
            let fields = self.fields.entry(ecu.clone()).or_default();
            for (name, description) in read_a2l(&a2l_input(project, path)?)?.descriptions {
                budget = budget
                    .checked_sub(name.len() + description.len() + 128)
                    .ok_or("A2L text budget exceeded")?;
                let extra = fields.entry(name.clone()).or_default();
                if extra.description.len() + description.len() < 8192 {
                    if !extra.description.is_empty() {
                        extra.description.push_str(" · ")
                    }
                    extra.description.push_str(&description);
                }
                names.insert((ecu.clone(), name));
            }
        }
        Ok(names.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence(path: &str) -> Evidence {
        Evidence {
            path: path.into(),
            ..Default::default()
        }
    }

    #[test]
    fn unrelated_leaves_skip_row_evaluation_and_rank_last() {
        let saved = evidence("engine.engine_speed_rpm");
        let unrelated = saved.quick_score("EnvT_t_Sq", "EnvT_t_Sq", || {
            panic!("an unrelated entry must not materialize its row")
        });
        assert!(unrelated >= UNRELATED);
        // Candidates whose leaf contains the saved leaf, case-insensitively,
        // are evaluated with full facts and rank ahead of unrelated ones.
        let related = saved.quick_score("Eng.Engine_Speed_RPM", "Engine_Speed_RPM", || 42);
        assert_eq!(related, 42);
        assert!(related < unrelated);
    }

    #[test]
    fn name_distance_matches_the_row_distance_without_facts() {
        assert_eq!(name_distance("a.speed", "a.speed", "speed"), 0);
        assert_eq!(name_distance("a.speed", "a.speed_raw", "speed_raw"), 300);
        assert_eq!(name_distance("a.speed", "b.load", "load"), 7 + 600);
        assert!(contains_ignore_case("Speed_RAW", "speed"));
        assert!(!contains_ignore_case("load", "speed"));
    }
}
