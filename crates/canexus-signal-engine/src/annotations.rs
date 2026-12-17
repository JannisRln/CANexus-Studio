//! Context-scoped descriptive annotations (units, descriptions, aliases)
//! and description-only entries, bound to one index generation.
//!
//! Annotations are supplied by the application, for example from A2L files
//! of the ECUs that own an artifact. A context is an opaque name (an ECU);
//! a search selects at most one context. Annotations never create selectors,
//! addresses or access facts.

use crate::index::SignalIndex;
use crate::mask;
use crate::sync::IndexGeneration;
use std::collections::{BTreeMap, HashMap};

/// Display facts attached to a signal path within one context.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Annotation {
    pub unit: String,
    pub description: String,
    pub aliases: Vec<String>,
}

/// Dense identity of a context within one [`Annotations`] set.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ContextId(pub u32);

#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) annotation: Annotation,
    pub(crate) mask: u64,
}

#[derive(Debug)]
pub(crate) struct Context {
    pub(crate) name: String,
    pub(crate) by_ordinal: HashMap<u64, u32>,
    /// Bit per template: the template has an annotated instance.
    pub(crate) templates: Vec<u64>,
    /// Bit per template: the template's subtree has an annotated instance.
    pub(crate) subtree: Vec<u64>,
}

/// A description-only entry without a DWARF selector.
#[derive(Debug)]
pub struct Descriptive {
    pub context: ContextId,
    pub name: String,
    pub(crate) entry: Option<u32>,
    pub(crate) mask: u64,
}

/// Immutable annotation layer for one index generation.
#[derive(Debug)]
pub struct Annotations {
    pub(crate) generation: IndexGeneration,
    pub(crate) contexts: Vec<Context>,
    pub(crate) entries: Vec<Entry>,
    pub(crate) descriptive: Vec<Descriptive>,
    pub(crate) base: u64,
}

/// Collects annotations before binding them to an index.
#[derive(Debug, Default)]
pub struct AnnotationsBuilder {
    contexts: BTreeMap<String, Vec<(String, Annotation)>>,
    descriptive: Vec<(String, String)>,
}

pub(crate) fn bit(set: &[u64], index: u32) -> bool {
    set.get(index as usize / 64)
        .is_some_and(|word| word & (1 << (index % 64)) != 0)
}

fn set_bit(set: &mut [u64], index: u32) {
    if let Some(word) = set.get_mut(index as usize / 64) {
        *word |= 1 << (index % 64);
    }
}

impl AnnotationsBuilder {
    /// Creates an empty builder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares a context even if it has no annotations.
    pub fn context(&mut self, context: &str) -> &mut Self {
        self.contexts.entry(context.to_owned()).or_default();
        self
    }

    /// Attaches display facts to every signal with exactly this path.
    pub fn annotate(&mut self, context: &str, path: &str, annotation: Annotation) -> &mut Self {
        self.contexts
            .entry(context.to_owned())
            .or_default()
            .push((path.to_owned(), annotation));
        self
    }

    /// Adds a description-only entry for `name` in `context`. It is
    /// skipped if `name` is the path of a discovered signal. Entries keep
    /// insertion order; their identities follow all discovered signals.
    pub fn descriptive(&mut self, context: &str, name: &str) -> &mut Self {
        self.context(context);
        self.descriptive.push((context.to_owned(), name.to_owned()));
        self
    }

    /// Binds the annotations to `index`, resolving paths exactly.
    #[must_use]
    pub fn build(self, index: &SignalIndex) -> Annotations {
        let words = index.template_count().div_ceil(64);
        let mut entries = Vec::new();
        let mut contexts = Vec::new();
        let mut paths: BTreeMap<String, HashMap<String, u32>> = BTreeMap::new();
        let mut chain = Vec::new();
        for (name, items) in self.contexts {
            let mut context = Context {
                name: name.clone(),
                by_ordinal: HashMap::new(),
                templates: vec![0; words],
                subtree: vec![0; words],
            };
            let by_path = paths.entry(name).or_default();
            for (path, annotation) in items {
                let entry = entries.len() as u32;
                let mask = annotation
                    .aliases
                    .iter()
                    .map(String::as_str)
                    .chain([annotation.unit.as_str(), annotation.description.as_str()])
                    .fold(0, |m, text| m | mask::text_mask(text));
                entries.push(Entry { annotation, mask });
                by_path.insert(path.clone(), entry);
                for id in index.find_path(&path) {
                    context.by_ordinal.insert(id.ordinal, entry);
                    if index.decode(id.ordinal, &mut chain).is_ok() {
                        if let Some(last) = chain.last() {
                            set_bit(&mut context.templates, last.template);
                        }
                        for step in &chain {
                            set_bit(&mut context.subtree, step.template);
                        }
                    }
                }
            }
            contexts.push(context);
        }
        let mut descriptive = Vec::new();
        for (context, name) in self.descriptive {
            if !index.find_path(&name).is_empty() {
                continue;
            }
            let Some(position) = contexts.iter().position(|c| c.name == context) else {
                continue;
            };
            let entry = paths.get(&context).and_then(|m| m.get(&name)).copied();
            let mask = mask::text_mask(&name)
                | entry.map_or(0, |e| entries[e as usize].mask)
                | mask::text_mask("A2L");
            descriptive.push(Descriptive {
                context: ContextId(position as u32),
                name,
                entry,
                mask,
            });
        }
        Annotations {
            generation: index.generation(),
            contexts,
            entries,
            descriptive,
            base: index.signal_count(),
        }
    }
}

impl Annotations {
    /// Generation of the index these annotations are bound to.
    #[must_use]
    pub const fn generation(&self) -> IndexGeneration {
        self.generation
    }

    /// Context by name.
    #[must_use]
    pub fn context(&self, name: &str) -> Option<ContextId> {
        self.contexts
            .iter()
            .position(|c| c.name == name)
            .map(|i| ContextId(i as u32))
    }

    /// Context names in identity order.
    pub fn contexts(&self) -> impl Iterator<Item = (ContextId, &str)> {
        self.contexts
            .iter()
            .enumerate()
            .map(|(i, c)| (ContextId(i as u32), c.name.as_str()))
    }

    /// Annotation of a signal ordinal in a context.
    #[must_use]
    pub fn get(&self, context: ContextId, ordinal: u64) -> Option<&Annotation> {
        let context = self.contexts.get(context.0 as usize)?;
        let entry = *context.by_ordinal.get(&ordinal)?;
        Some(&self.entries[entry as usize].annotation)
    }

    /// Description-only entries; entry `k` has ordinal `signal_count + k`.
    #[must_use]
    pub fn descriptive_entries(&self) -> &[Descriptive] {
        &self.descriptive
    }

    /// The description-only entry with this ordinal, if any.
    #[must_use]
    pub fn descriptive(&self, ordinal: u64) -> Option<&Descriptive> {
        let k = ordinal.checked_sub(self.base)?;
        self.descriptive.get(usize::try_from(k).ok()?)
    }

    /// Annotation of a description-only entry.
    #[must_use]
    pub fn descriptive_annotation(&self, entry: &Descriptive) -> Option<&Annotation> {
        entry.entry.map(|e| &self.entries[e as usize].annotation)
    }

    pub(crate) fn entry_mask(&self, context: Option<ContextId>, ordinal: u64) -> u64 {
        context
            .and_then(|c| self.contexts.get(c.0 as usize))
            .and_then(|c| c.by_ordinal.get(&ordinal))
            .map_or(0, |&e| self.entries[e as usize].mask)
    }
}
