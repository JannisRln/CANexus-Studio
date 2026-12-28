//! Index construction from a DWARF catalog.
//!
//! Discovery follows exactly the rules of the former `xcp::hierarchy::walk`:
//! the same roots, members, array shapes, recursion and depth fences, type
//! labels, selector validity and address-eligibility heuristics. The only
//! difference is representation: array elements are recorded once as an
//! element template instead of being expanded.

use super::*;
use crate::mask;
use crate::sync::CancellationToken;
use canexus_firmware_debug::dwarf::{dimension_length, Catalog, DieId, Fact, Kind, Location, Node};
use canexus_firmware_debug::selector::{self, Cursor, Resolved, Step, SymbolKey};
use canexus_firmware_debug::ByteOrder;
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::Instant;

/// Maximum selector steps (and hierarchy depth below a root).
const MAX_STEPS: usize = 32;
/// Approximate retained bytes per template, used for early budget checks.
const TEMPLATE_BYTES: usize = 96;

/// Optional caller-imposed resource ceilings. The default admits complete
/// local firmware artifacts; a limit that would be exceeded fails the build
/// without returning a partial index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexLimits {
    /// Template nodes (variables, members and element templates).
    pub max_templates: usize,
    /// Concrete signals including virtual array elements.
    pub max_signals: u64,
    /// Estimated index heap bytes.
    pub max_memory_bytes: usize,
}

impl Default for IndexLimits {
    fn default() -> Self {
        Self {
            max_templates: u32::MAX as usize - 1,
            max_signals: u64::MAX >> 1,
            max_memory_bytes: usize::MAX,
        }
    }
}

/// Facts of one template offered to a [`BuildOptions::classify`] hook. The
/// selector uses zero ordinals for every array step; all elements of one
/// template share type, layout and access facts.
pub struct TemplateFacts<'c, 'e> {
    pub catalog: &'c Catalog<'e>,
    /// The root variable, present only if `key` selects it uniquely and it
    /// has a static location.
    pub root: Option<&'c Node<'e>>,
    pub key: Option<&'c SymbolKey>,
    pub address: Option<u64>,
    pub depth: usize,
    pub expandable: bool,
    /// Legacy eligibility for root-level scalar facts without an address:
    /// at most 64 variables share the root name.
    pub few_root_duplicates: bool,
}

/// Access classification of a template, used by access filters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TemplateClass {
    pub scalar: bool,
    pub read_only: bool,
}

/// Index construction options.
#[derive(Default)]
pub struct BuildOptions<'a> {
    pub limits: IndexLimits,
    pub cancel: Option<CancellationToken>,
    /// Optional access classifier. Without it a template is scalar if it
    /// has a static address and a DWARF base type with an encoding and a
    /// 1, 2, 4 or 8 byte size; read-only follows const qualification.
    #[allow(clippy::type_complexity)]
    pub classify: Option<&'a (dyn Fn(&TemplateFacts<'_, '_>) -> TemplateClass + Sync)>,
    /// Optional progress counter, updated with the number of discovered
    /// templates every 1024 templates (for UI progress display).
    pub progress: Option<&'a std::sync::atomic::AtomicUsize>,
}

impl std::fmt::Debug for BuildOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildOptions")
            .field("limits", &self.limits)
            .field("classify", &self.classify.is_some())
            .finish_non_exhaustive()
    }
}

fn utf8<'a>(node: &Node<'a>) -> Option<&'a str> {
    std::str::from_utf8(node.name?).ok()
}

fn root_key(catalog: &Catalog<'_>, root: &Node<'_>) -> Option<SymbolKey> {
    let mut parent = root.parent;
    let mut scope = Vec::new();
    for _ in 0..=MAX_STEPS {
        let node = catalog.get(parent?)?;
        let label = utf8(node)?;
        if node.kind == Kind::CompilationUnit {
            scope.reverse();
            let key = SymbolKey {
                root: utf8(root)?.into(),
                unit: Some(label.into()),
                scope: Some(scope),
                steps: Vec::new(),
            };
            return (node.parent.is_none() && key.is_valid()).then_some(key);
        }
        scope.push(label.into());
        parent = node.parent;
    }
    None
}

fn fixed_address(node: &Node<'_>) -> bool {
    matches!(
        node.location,
        Location::StaticCandidate(_) | Location::RelocationRequired(_)
    )
}

/// Declared directly in its compilation unit, not in a function or namespace.
fn in_unit(catalog: &Catalog<'_>, node: &Node<'_>) -> bool {
    node.parent
        .and_then(|id| catalog.get(id))
        .is_some_and(|parent| parent.kind == Kind::CompilationUnit)
}

fn selector_hash(key: &SymbolKey) -> u64 {
    let mut hasher = DefaultHasher::new();
    (&key.root, &key.unit, &key.scope).hash(&mut hasher);
    hasher.finish()
}

/// How often each exact selector occurs among all variables of one name, in
/// one pass. A hash collision can only make a selector look ambiguous.
fn selector_counts(catalog: &Catalog<'_>, name: &[u8]) -> HashMap<u64, u32> {
    let mut counts = HashMap::new();
    for node in catalog.variables(name) {
        if let Some(key) = root_key(catalog, node) {
            *counts.entry(selector_hash(&key)).or_insert(0) += 1;
        }
    }
    counts
}

/// True if the variable is declared inside a function, at any block depth,
/// and has no fixed address. `static` function variables live as long as
/// global ones and are treated like them.
/// Independent of [`root_key`]: lexical blocks usually have no name.
fn function_local(catalog: &Catalog<'_>, root: &Node<'_>) -> bool {
    const LEXICAL_BLOCK: u16 = 0x0b;
    const INLINED_SUBROUTINE: u16 = 0x1d;
    const SUBPROGRAM: u16 = 0x2e;
    if fixed_address(root) {
        return false;
    }
    let mut parent = root.parent;
    while let Some(node) = parent.and_then(|id| catalog.get(id)) {
        if matches!(
            node.kind,
            Kind::Other(LEXICAL_BLOCK | INLINED_SUBROUTINE | SUBPROGRAM)
        ) {
            return true;
        }
        parent = node.parent;
    }
    false
}

// type_byte_size recursively inspects array subranges. Bound its work even
// when malformed input shares a huge set of children across many roots.
fn bounded_layout<'a, 'b>(catalog: &'a Catalog<'b>, mut ty: Option<&'a Node<'b>>) -> bool {
    for _ in 0..=MAX_STEPS {
        let Some(node) = ty else { return false };
        if node.kind != Kind::Array {
            return true;
        }
        if catalog.children(node.id).nth(64).is_some() {
            return false;
        }
        let Fact::Value(id) = node.type_ref else {
            return false;
        };
        let Ok(next) = catalog.underlying_type(id) else {
            return false;
        };
        if next.kind != Kind::Array {
            return true;
        }
        ty = Some(next);
    }
    false
}

pub(super) const fn kind_code(kind: Kind) -> u8 {
    match kind {
        Kind::BaseType => 1,
        Kind::Structure => 2,
        Kind::Class => 3,
        Kind::Union => 4,
        Kind::Array => 5,
        Kind::Enumeration => 6,
        Kind::Pointer => TYPE_POINTER,
        Kind::Reference => 8,
        _ => 0,
    }
}

struct Item<'c, 'e> {
    /// True if [`Walk::key`] holds this item's selector.
    keyed: bool,
    /// Incremental resolution of `key`, present while addresses resolve.
    cursor: Option<Cursor<'c, 'e>>,
    reference: Fact<DieId>,
    resolve_address: bool,
    kind: u8,
    name: Sym,
    parent: u32,
    depth: usize,
    few_root_duplicates: bool,
    scope: Option<(Sym, Sym, Vec<Sym>)>,
}

struct Walk<'c, 'e, 'o> {
    catalog: &'c Catalog<'e>,
    options: &'o BuildOptions<'o>,
    ix: SignalIndex,
    type_lookup: std::collections::HashMap<(Sym, u8, u16, u64), u32>,
    ancestors: Vec<DieId>,
    /// The current root is a function variable without a fixed address.
    local: bool,
    shape_scratch: Vec<u64>,
    root: Option<&'c Node<'e>>,
    /// Selector of the current item, extended and truncated in walk order
    /// so that no per-node selector clone is needed.
    key: SymbolKey,
}

impl<'c, 'e> Walk<'c, 'e, '_> {
    fn intern(&mut self, text: &str) -> Result<Sym> {
        self.ix
            .strings
            .intern(text)
            .map_err(|_| EngineError::LimitExceeded("string pool"))
    }

    /// `reference` is the declared type that leads to `ty`.
    fn intern_type(&mut self, ty: Option<&Node<'_>>, reference: Fact<DieId>) -> Result<u32> {
        let (label, kind, encoding, byte_size) = match ty {
            None => ("Unknown".to_owned(), 0, 0, 0),
            Some(node) => (
                utf8(node).map_or_else(
                    || match node.kind {
                        Kind::Pointer | Kind::Reference | Kind::Array => {
                            self.catalog.type_label(Fact::Value(node.id))
                        }
                        // A structure can have its name from a typedef only.
                        _ => self.catalog.type_label(reference),
                    },
                    str::to_owned,
                ),
                kind_code(node.kind),
                match node.encoding {
                    Fact::Value(value) => value,
                    _ => 0,
                },
                match node.byte_size {
                    Fact::Value(value) => value.nonnegative().unwrap_or(0),
                    // Arrays have dimensions instead.
                    _ => self.catalog.type_byte_size(node.id).unwrap_or(0),
                },
            ),
        };
        let name = self.intern(&label)?;
        let key = (name, kind, encoding, byte_size);
        if let Some(&id) = self.type_lookup.get(&key) {
            return Ok(id);
        }
        let id =
            u32::try_from(self.ix.types.len()).map_err(|_| EngineError::LimitExceeded("types"))?;
        self.ix.types.push(TypeInfo {
            name,
            kind,
            encoding,
            byte_size,
            mask: mask::text_mask(&label),
        });
        self.type_lookup.insert(key, id);
        Ok(id)
    }

    fn admit(&self) -> Result<()> {
        let count = self.ix.parent.len();
        let limits = &self.options.limits;
        if count >= limits.max_templates || count >= NONE as usize - 1 {
            return Err(EngineError::LimitExceeded("templates"));
        }
        if count
            .saturating_mul(TEMPLATE_BYTES)
            .saturating_add(self.ix.strings.byte_len())
            > limits.max_memory_bytes
        {
            return Err(EngineError::LimitExceeded("index memory"));
        }
        if count.is_multiple_of(1024) {
            if let Some(progress) = self.options.progress {
                progress.store(count, std::sync::atomic::Ordering::Relaxed);
            }
            if self
                .options
                .cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(EngineError::Cancelled);
            }
        }
        Ok(())
    }

    fn classify(
        &self,
        key: Option<&SymbolKey>,
        resolved: Option<&Resolved<'_, '_>>,
        depth: usize,
        expandable: bool,
        few_root_duplicates: bool,
    ) -> TemplateClass {
        if let Some(classify) = self.options.classify {
            return classify(&TemplateFacts {
                catalog: self.catalog,
                root: self.root,
                key,
                address: resolved.map(Resolved::address_candidate),
                depth,
                expandable,
                few_root_duplicates,
            });
        }
        let Some(resolved) = resolved else {
            return TemplateClass::default();
        };
        let ty = resolved.ty();
        TemplateClass {
            scalar: (ty.kind == Kind::Enumeration
                || ty.kind == Kind::BaseType && matches!(ty.encoding, Fact::Value(_)))
                && matches!(resolved.byte_size(), 1 | 2 | 4 | 8),
            read_only: resolved.read_only() || resolved.bits().is_some(),
        }
    }

    fn descend(&mut self, mut item: Item<'c, 'e>) -> Result<u32> {
        self.admit()?;
        let catalog = self.catalog;
        let ty = match item.reference {
            Fact::Value(id) => match catalog.underlying_type(id) {
                Ok(ty) => Some(ty),
                Err(_) => {
                    self.ix.complete = false;
                    None
                }
            },
            _ => None,
        };
        let expandable = ty.is_some_and(|t| {
            matches!(
                t.kind,
                Kind::Structure | Kind::Class | Kind::Union | Kind::Array
            )
        });
        item.resolve_address &= bounded_layout(catalog, ty);
        if !item.resolve_address || !item.keyed {
            item.cursor = None;
        }
        let resolved = item.cursor.and_then(|cursor| cursor.resolved(catalog).ok());
        let address = resolved.as_ref().map(Resolved::address_candidate);
        let class = self.classify(
            item.keyed.then_some(&self.key),
            resolved.as_ref(),
            item.depth,
            expandable,
            item.few_root_duplicates,
        );
        let type_id = self.intern_type(ty, item.reference)?;
        let template = self.ix.parent.len() as u32;
        if let Some((scope, unit, parts)) = item.scope.take() {
            let parts_start = u32::try_from(self.ix.scope_parts.len())
                .map_err(|_| EngineError::LimitExceeded("scopes"))?;
            self.ix.root_info.push(RootInfo {
                scope,
                unit,
                parts_start,
                parts_len: parts.len() as u32,
            });
            self.ix.scope_parts.extend(parts);
            self.ix.roots.push(template);
        }
        let mut flags = 0;
        if expandable {
            flags |= FLAG_EXPANDABLE;
        }
        if item.keyed {
            flags |= FLAG_KEY;
        }
        if address.is_some() {
            flags |= FLAG_ADDRESS;
        }
        if class.scalar {
            flags |= FLAG_SCALAR;
        }
        if class.read_only {
            flags |= FLAG_READ_ONLY;
        }
        if self.local {
            flags |= FLAG_LOCAL;
        }
        self.ix.parent.push(item.parent);
        self.ix.name.push(item.name);
        self.ix.kind.push(item.kind);
        self.ix.flags.push(flags);
        self.ix.depth.push(item.depth as u8);
        self.ix.ty.push(type_id);
        self.ix.end.push(0);
        self.ix.address.push(address.unwrap_or(0));
        self.ix.shape.push(NONE);
        if item.kind == KIND_ELEMENT {
            let rank = self.shape_scratch.len();
            let start = u32::try_from(self.ix.dims.len())
                .map_err(|_| EngineError::LimitExceeded("array dimensions"))?;
            let mut count = 1u64;
            for &length in &self.shape_scratch {
                count = count
                    .checked_mul(length)
                    .ok_or(EngineError::LimitExceeded("array elements"))?;
            }
            self.ix.dims.extend_from_slice(&self.shape_scratch);
            // Strides are linear in the ordinals for row- and column-major
            // layouts, so each unit vector yields its dimension's stride.
            let array = self.ancestors.last().copied();
            for k in 0..rank {
                let stride = match (address, array) {
                    (Some(_), Some(array)) => {
                        let mut unit = [0u64; MAX_STEPS];
                        unit[k] = 1;
                        if self.shape_scratch[k] > 1 {
                            catalog
                                .array_element_layout(array, &unit[..rank])
                                .map_or(0, |layout| layout.byte_offset)
                        } else {
                            0
                        }
                    }
                    _ => 0,
                };
                self.ix.strides.push(stride);
            }
            self.ix.shape[template as usize] = self.ix.shapes.len() as u32;
            self.ix.shapes.push(Shape {
                start,
                rank: rank as u8,
                count,
            });
        }
        if let Some(ty) = ty.filter(|_| expandable) {
            if self.ancestors.contains(&ty.id) || item.depth == MAX_STEPS {
                self.ix.complete = false;
            } else {
                self.ancestors.push(ty.id);
                let result = if ty.kind == Kind::Array {
                    self.array(ty, &item, template)
                } else {
                    self.members(ty, &item, template)
                };
                self.ancestors.pop();
                result?;
            }
        }
        self.ix.end[template as usize] = self.ix.parent.len() as u32;
        Ok(template)
    }

    fn members(&mut self, ty: &Node<'_>, item: &Item<'c, 'e>, template: u32) -> Result<()> {
        let catalog = self.catalog;
        // member_layout checks duplicate names by scanning siblings. Avoid
        // repeated scans for unusually wide records during bulk discovery.
        let resolve_address = item.resolve_address && catalog.children(ty.id).nth(128).is_none();
        for member in catalog.children(ty.id) {
            if member.kind != Kind::Member {
                continue;
            }
            let Some(label) = utf8(member).filter(|s| !s.is_empty()) else {
                self.ix.complete = false;
                continue;
            };
            // Equivalent to validating the extended selector: the parent's
            // selector is valid, so only the new step and count can fail.
            let keyed = item.keyed
                && self.key.steps.len() < MAX_STEPS
                && selector::text_valid(label, selector::MAX_NAME);
            if keyed {
                self.key.steps.push(Step::Member { name: label.into() });
            }
            let cursor = match (keyed, item.cursor) {
                (true, Some(cursor)) if resolve_address => self
                    .key
                    .steps
                    .last()
                    .and_then(|step| cursor.step(catalog, step).ok()),
                _ => None,
            };
            let name = self.intern(label)?;
            let result = self.descend(Item {
                keyed,
                cursor,
                reference: member.type_ref,
                resolve_address,
                kind: KIND_MEMBER,
                name,
                parent: template,
                depth: item.depth + 1,
                few_root_duplicates: false,
                scope: None,
            });
            if keyed {
                self.key.steps.pop();
            }
            result?;
        }
        Ok(())
    }

    fn array(&mut self, ty: &Node<'_>, item: &Item<'c, 'e>, template: u32) -> Result<()> {
        let catalog = self.catalog;
        let mut lengths = Vec::new();
        let c = catalog.c_language(ty).unwrap_or(false);
        for dimension in catalog.children(ty.id) {
            if dimension.kind != Kind::Subrange {
                continue;
            }
            let Ok(length) = dimension_length(dimension, c) else {
                self.ix.complete = false;
                return Ok(());
            };
            if lengths.len() == 32 || length == 0 {
                self.ix.complete = false;
                return Ok(());
            }
            lengths.push(length);
        }
        if lengths.is_empty() {
            self.ix.complete = false;
            return Ok(());
        }
        // A declared object cannot exceed the target address space. Keep the
        // array definition visible, but do not invent elements from impossible
        // bounds (e.g. a 32-bit all-ones upper bound on a multi-byte element).
        if matches!(ty.address_size, 1 | 2 | 4 | 8)
            && catalog
                .type_byte_size(ty.id)
                .is_ok_and(|bytes| u128::from(bytes) > (1u128 << (u32::from(ty.address_size) * 8)))
        {
            self.ix.complete = false;
            return Ok(());
        }
        if item.keyed {
            self.key.steps.push(Step::Element {
                ordinals: vec![0; lengths.len()],
            });
        }
        self.shape_scratch = lengths;
        let cursor = match item.cursor {
            Some(cursor)
                if item.keyed && item.resolve_address && self.key.steps.len() <= MAX_STEPS =>
            {
                self.key
                    .steps
                    .last()
                    .and_then(|step| cursor.step(catalog, step).ok())
            }
            _ => None,
        };
        let result = self.descend(Item {
            keyed: item.keyed,
            cursor,
            reference: ty.type_ref,
            resolve_address: item.resolve_address,
            kind: KIND_ELEMENT,
            name: Sym::NONE,
            parent: template,
            depth: item.depth + 1,
            few_root_duplicates: false,
            scope: None,
        });
        if item.keyed {
            self.key.steps.pop();
        }
        result.map(drop)
    }
}

impl SignalIndex {
    /// Builds an index from a parsed DWARF catalog.
    ///
    /// `source` identifies the exact ELF bytes the catalog was parsed from;
    /// it binds persistent caches and is reported in metadata.
    pub fn build(
        catalog: &Catalog<'_>,
        source: SourceIdentity,
        options: &BuildOptions<'_>,
    ) -> Result<Self> {
        let started = Instant::now();
        let mut walk = Walk {
            catalog,
            options,
            ix: SignalIndex::empty(source, catalog.byte_order() == ByteOrder::BigEndian),
            type_lookup: std::collections::HashMap::new(),
            ancestors: Vec::new(),
            local: false,
            root: None,
            shape_scratch: Vec::new(),
            key: SymbolKey {
                root: String::new(),
                unit: None,
                scope: None,
                steps: Vec::new(),
            },
        };
        let defined: HashSet<&[u8]> = catalog
            .named_variables()
            .filter(|node| fixed_address(node) && in_unit(catalog, node))
            .filter_map(|node| node.name)
            .collect();
        let mut frequent = HashMap::new();
        for node in catalog.nodes().iter().filter(|n| n.kind == Kind::Variable) {
            let Some(raw) = node.name else { continue };
            // Every file using an `extern` variable repeats its declaration.
            // List the variable once, where it is defined.
            if node.declaration == Fact::Value(true)
                && !fixed_address(node)
                && in_unit(catalog, node)
                && defined.contains(raw)
            {
                continue;
            }
            let key = root_key(catalog, node);
            walk.local = function_local(catalog, node);
            let leaf = String::from_utf8_lossy(raw);
            let name = walk.intern(&leaf)?;
            let (scope, unit, parts) = match key.as_ref() {
                Some(k) => {
                    let parts = k
                        .scope
                        .iter()
                        .flatten()
                        .map(|part| walk.intern(part))
                        .collect::<Result<Vec<_>>>()?;
                    let scope = match k.scope.as_ref() {
                        Some(scope) if !scope.is_empty() => walk.intern(&scope.join("::"))?,
                        _ => Sym::NONE,
                    };
                    let unit = match k.unit.as_deref() {
                        Some(unit) => walk.intern(unit)?,
                        None => Sym::NONE,
                    };
                    (scope, unit, parts)
                }
                None => (Sym::NONE, Sym::NONE, Vec::new()),
            };
            let few = catalog.variables(raw).nth(64).is_none();
            // Most variables of one name are function locals. Only the ones
            // with a fixed address need the uniqueness check.
            let cursor = key.as_ref().filter(|_| fixed_address(node)).and_then(|k| {
                if few {
                    Cursor::for_selector(catalog, k).ok()
                } else {
                    let counts = frequent
                        .entry(raw)
                        .or_insert_with(|| selector_counts(catalog, raw));
                    (counts.get(&selector_hash(k)) == Some(&1))
                        .then(|| Cursor::root(catalog, node).ok())
                        .flatten()
                }
            });
            walk.root = cursor.is_some().then_some(node);
            let keyed = key.is_some();
            walk.key = key.unwrap_or_else(|| SymbolKey {
                root: String::new(),
                unit: None,
                scope: None,
                steps: Vec::new(),
            });
            walk.descend(Item {
                keyed,
                cursor,
                reference: node.type_ref,
                resolve_address: few || cursor.is_some(),
                kind: KIND_ROOT,
                name,
                parent: NONE,
                depth: 0,
                few_root_duplicates: few,
                scope: Some((scope, unit, parts)),
            })?;
        }
        let mut ix = walk.ix;
        ix.timings.walk = started.elapsed();
        let finalize = Instant::now();
        ix.finalize(options.limits)?;
        ix.timings.finalize = finalize.elapsed();
        Ok(ix)
    }

    fn empty(source: SourceIdentity, big_endian: bool) -> Self {
        Self {
            generation: IndexGeneration::next(),
            source,
            strings: StringPool::new(),
            types: Vec::new(),
            parent: Vec::new(),
            name: Vec::new(),
            kind: Vec::new(),
            flags: Vec::new(),
            depth: Vec::new(),
            ty: Vec::new(),
            end: Vec::new(),
            size: Vec::new(),
            rel: Vec::new(),
            address: Vec::new(),
            shape: Vec::new(),
            mask: Vec::new(),
            subtree_mask: Vec::new(),
            subtree_type_mask: Vec::new(),
            subtree_flags: Vec::new(),
            child_start: Vec::new(),
            child_list: Vec::new(),
            roots: Vec::new(),
            root_info: Vec::new(),
            scope_parts: Vec::new(),
            shapes: Vec::new(),
            dims: Vec::new(),
            strides: Vec::new(),
            sorted_roots: Vec::new(),
            total: 0,
            complete: true,
            big_endian,
            timings: BuildTimings::default(),
            from_cache: false,
        }
    }

    /// Derives child tables, concrete sizes, ordinal offsets and masks from
    /// the primary template vectors. Also used after loading a cache file.
    pub(crate) fn finalize(&mut self, limits: IndexLimits) -> Result<()> {
        let n = self.parent.len();
        // Children in preorder (CSR).
        let mut counts = vec![0u32; n + 1];
        for &parent in &self.parent {
            if parent != NONE {
                counts[parent as usize + 1] += 1;
            }
        }
        for i in 0..n {
            counts[i + 1] += counts[i];
        }
        let mut fill = counts.clone();
        let mut child_list = vec![0u32; counts[n] as usize];
        for (t, &parent) in self.parent.iter().enumerate() {
            if parent != NONE {
                let slot = &mut fill[parent as usize];
                child_list[*slot as usize] = t as u32;
                *slot += 1;
            }
        }
        self.child_start = counts;
        self.child_list = child_list;
        // Concrete subtree sizes, bottom-up.
        self.size = vec![0u64; n];
        for t in (0..n).rev() {
            let mut size = 1u64;
            if let Some(element) = self.element_child(t as u32) {
                let (shape, _, _) = self.shape_of(element);
                size = shape
                    .count
                    .checked_mul(self.size[element as usize])
                    .and_then(|s| s.checked_add(1))
                    .ok_or(EngineError::LimitExceeded("signals"))?;
            } else {
                for &child in self.children_of(t as u32) {
                    size = size
                        .checked_add(self.size[child as usize])
                        .ok_or(EngineError::LimitExceeded("signals"))?;
                }
            }
            self.size[t] = size;
        }
        // Ordinal offsets relative to the parent instance; roots absolute.
        self.rel = vec![0u64; n];
        let mut total = 0u64;
        for &root in &self.roots {
            self.rel[root as usize] = total;
            total = total
                .checked_add(self.size[root as usize])
                .ok_or(EngineError::LimitExceeded("signals"))?;
        }
        if total > limits.max_signals {
            return Err(EngineError::LimitExceeded("signals"));
        }
        self.total = total;
        for t in 0..n {
            let mut running = 1u64;
            let start = self.child_start[t] as usize;
            let end = self.child_start[t + 1] as usize;
            for i in start..end {
                let child = self.child_list[i] as usize;
                self.rel[child] = running;
                running += self.size[child];
            }
        }
        // Path masks, ASCII and array flags top-down; subtree masks bottom-up.
        self.mask = vec![0u64; n];
        let mut path = String::new();
        for t in 0..n {
            let parent = self.parent[t];
            let (mask, ascii, array) = if parent == NONE {
                path.clear();
                self.write_root_path(t as u32, &mut path);
                (mask::text_mask(&path), path.is_ascii(), false)
            } else {
                let p = parent as usize;
                let parent_ascii = self.flags[p] & FLAG_ASCII != 0;
                let parent_array = self.flags[p] & FLAG_ARRAY != 0;
                if self.kind[t] == KIND_ELEMENT {
                    (self.mask[p] | mask::INDEX_SUFFIX, parent_ascii, true)
                } else {
                    let name = self.strings.get(self.name[t]);
                    (
                        self.mask[p] | mask::text_mask(name) | mask::text_mask("."),
                        parent_ascii && name.is_ascii(),
                        parent_array,
                    )
                }
            };
            self.mask[t] = mask;
            self.flags[t] &= !(FLAG_ASCII | FLAG_ARRAY);
            if ascii {
                self.flags[t] |= FLAG_ASCII;
            }
            if array {
                self.flags[t] |= FLAG_ARRAY;
            }
        }
        self.subtree_mask = self.mask.clone();
        self.subtree_type_mask = self
            .ty
            .iter()
            .map(|&ty| self.types.get(ty as usize).map_or(0, |info| info.mask))
            .collect();
        self.subtree_flags = self.flags.clone();
        for t in (0..n).rev() {
            let parent = self.parent[t];
            if parent != NONE {
                let p = parent as usize;
                self.subtree_mask[p] |= self.subtree_mask[t];
                self.subtree_type_mask[p] |= self.subtree_type_mask[t];
                self.subtree_flags[p] |= self.subtree_flags[t];
            }
        }
        // Roots sorted by qualified path for exact/prefix candidate lookup.
        let mut keyed: Vec<(String, u32)> = (0..self.roots.len())
            .map(|r| {
                let mut path = String::new();
                self.write_root_path(self.roots[r], &mut path);
                (path, r as u32)
            })
            .collect();
        keyed.sort();
        self.sorted_roots = keyed.into_iter().map(|(_, r)| r).collect();
        self.strings.shrink();
        for v in [
            &mut self.size,
            &mut self.rel,
            &mut self.address,
            &mut self.mask,
        ] {
            v.shrink_to_fit();
        }
        if self.statistics().total_bytes > limits.max_memory_bytes {
            return Err(EngineError::LimitExceeded("index memory"));
        }
        Ok(())
    }
}
