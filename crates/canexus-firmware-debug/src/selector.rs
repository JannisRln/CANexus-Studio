//! Logical, build-independent selectors and their static resolution.
//!
//! A resolved address is an artifact-local ELF byte-address candidate, never
//! an XCP wire address, session binding or write authorization.

use crate::dwarf::{Catalog, DieId, Fact, Kind, Location, Node, ResolveError};
use crate::pointer::{Opaque, MAX_HOPS};
use crate::types::{BitSlice, TypeGraph};
use crate::ByteOrder;
use serde::{Deserialize, Serialize};

/// Maximum UTF-8 bytes of one selector name.
pub const MAX_NAME: usize = 512;
/// Maximum scope entries and selector steps.
pub const MAX_STEPS: usize = 32;
/// Maximum dimensions of one element step.
pub const MAX_DIMENSIONS: usize = 32;

/// True for nonempty text within `max` bytes without control characters.
#[must_use]
pub fn text_valid(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

/// A logical, build-independent selector. Names are exact UTF-8 bytes;
/// no dotted-path splitting, demangling, case folding or implicit pointer
/// traversal: following a pointer is a step of its own ([`Step::Target`]).
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct SymbolKey {
    pub root: String,
    /// DWARF name of the compilation unit or its last path components, such as
    /// `src/main.c`; not a filesystem lookup. The components before them depend
    /// on where the firmware was built. Omitted if one unit defines the name.
    #[serde(default)]
    pub unit: Option<String>,
    /// Exact named ancestor path, excluding the compilation unit.
    /// Omitted means any scope; an empty list selects unit-level variables.
    #[serde(default)]
    pub scope: Option<Vec<String>>,
    #[serde(default)]
    pub steps: Vec<Step>,
}

/// Static member or packed array navigation. Ordinals are zero-based.
#[derive(Clone, Debug, Deserialize, serde::Serialize, Hash, Eq, Ord, PartialEq, PartialOrd)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Member {
        name: String,
    },
    Element {
        ordinals: Vec<u64>,
    },
    /// What a pointer refers to. `as_type` names the type of that object if
    /// it is another one than the declared type, for example a derived one.
    Target {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_type: Option<String>,
    },
}

/// C notation of a path, such as `list->next->value` or
/// `((can_fault *)list)->id`. For display and unique within one scope. Only
/// [`StoredSymbol`] reads it back, and only where that is exact.
#[must_use]
pub fn path_text(scope: &[String], root: &str, steps: &[Step]) -> String {
    use std::fmt::Write as _;
    // `*` binds weaker than the operators that follow a name.
    let operand = |path: &str| {
        if path.starts_with('*') {
            format!("({path})")
        } else {
            path.to_owned()
        }
    };
    let mut path = String::new();
    for name in scope {
        path.push_str(name);
        path.push_str("::");
    }
    path.push_str(root);
    let mut followed = false;
    for step in steps {
        if followed && !matches!(step, Step::Member { .. }) {
            path = format!("*{path}");
        }
        match step {
            Step::Member { name } => {
                path = operand(&path);
                path.push_str(if followed { "->" } else { "." });
                path.push_str(name);
            }
            Step::Element { ordinals } => {
                path = operand(&path);
                for index in ordinals {
                    let _ = write!(path, "[{index}]");
                }
            }
            Step::Target { as_type } => {
                if let Some(name) = as_type {
                    path = format!("(({name} *){path})");
                }
            }
        }
        followed = matches!(step, Step::Target { .. });
    }
    if followed {
        path = format!("*{path}");
    }
    path
}

impl SymbolKey {
    /// [`path_text`] of this selector.
    #[must_use]
    pub fn path(&self) -> String {
        let scope = self.scope.as_deref().unwrap_or_default();
        path_text(scope, &self.root, &self.steps)
    }

    /// This selector with as little of the compilation unit as tells the
    /// variable apart, so that the place of the build does not matter:
    /// nothing if only one unit defines it, otherwise its last components.
    #[must_use]
    pub fn portable(mut self, catalog: &Catalog<'_>) -> Self {
        let Some(unit) = self.unit.clone() else {
            return self;
        };
        let Ok(variable) = unique(catalog, &self).map(|node| node.id) else {
            return self;
        };
        let mut same = |unit: Option<String>| {
            self.unit = unit;
            unique(catalog, &self).is_ok_and(|node| node.id == variable)
        };
        if same(None) {
            return self;
        }
        let parts: Vec<_> = unit_components(&unit).collect();
        for count in 1..parts.len() {
            let mut short = parts[..count].to_vec();
            short.reverse();
            if same(Some(short.join("/"))) {
                return self;
            }
        }
        self.unit = Some(unit);
        self
    }

    /// Whether the selected value is behind a pointer.
    #[must_use]
    pub fn follows_pointers(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step, Step::Target { .. }))
    }

    /// Validates a selector constructed outside JSON parsing.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        text_valid(&self.root, MAX_NAME)
            && self
                .unit
                .as_ref()
                .is_none_or(|unit| text_valid(unit, MAX_NAME))
            && self.scope.as_ref().is_none_or(|scope| {
                scope.len() <= MAX_STEPS && scope.iter().all(|name| text_valid(name, MAX_NAME))
            })
            && self.steps.len() <= MAX_STEPS
            && self.steps.iter().all(|step| match step {
                Step::Member { name } => text_valid(name, MAX_NAME),
                Step::Element { ordinals } => {
                    !ordinals.is_empty() && ordinals.len() <= MAX_DIMENSIONS
                }
                Step::Target { as_type } => as_type
                    .as_ref()
                    .is_none_or(|name| text_valid(name, MAX_NAME)),
            })
            && self
                .steps
                .iter()
                .filter(|step| matches!(step, Step::Target { .. }))
                .count()
                <= MAX_HOPS
    }
}

/// Reads the plain form of [`path_text`]: names, members, `->` and elements.
fn parse_path(text: &str) -> Option<SymbolKey> {
    let end = |rest: &str| {
        let arrow = rest.find("->");
        let plain = rest.find(['.', '[']);
        arrow.into_iter().chain(plain).min().unwrap_or(rest.len())
    };
    let (head, mut rest) = text.split_at(end(text));
    if head.contains(['*', '(', ')']) {
        return None;
    }
    let mut scope: Vec<String> = head.split("::").map(str::to_owned).collect();
    let root = scope.pop()?;
    let mut steps = Vec::new();
    while !rest.is_empty() {
        if let Some(index) = rest.strip_prefix('[') {
            let (number, after) = index.split_once(']')?;
            let ordinal = number.parse().ok()?;
            if let Some(Step::Element { ordinals }) = steps.last_mut() {
                ordinals.push(ordinal);
            } else {
                let ordinals = vec![ordinal];
                steps.push(Step::Element { ordinals });
            }
            rest = after;
            continue;
        }
        let member = if let Some(member) = rest.strip_prefix("->") {
            steps.push(Step::Target { as_type: None });
            member
        } else {
            rest.strip_prefix('.')?
        };
        let (name, after) = member.split_at(end(member));
        steps.push(Step::Member { name: name.into() });
        rest = after;
    }
    let key = SymbolKey {
        root,
        unit: None,
        scope: Some(scope),
        steps,
    };
    (key.is_valid() && key.path() == text).then_some(key)
}

/// Form in which files name a variable: `signal` is its C notation. A name
/// that this notation does not express exactly, for example of a C++ template,
/// is written with `root`, `scope` and `steps` instead.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StoredSymbol {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scope: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// See [`SymbolKey::unit`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl From<&SymbolKey> for StoredSymbol {
    fn from(key: &SymbolKey) -> Self {
        let path = key.path();
        let exact = parse_path(&path).is_some_and(|parsed| {
            parsed.root == key.root && parsed.scope == key.scope && parsed.steps == key.steps
        });
        let unit = key.unit.clone();
        if exact {
            return Self {
                signal: Some(path),
                unit,
                ..Self::default()
            };
        }
        Self {
            signal: None,
            root: Some(key.root.clone()),
            scope: key.scope.clone().unwrap_or_default(),
            steps: key.steps.clone(),
            unit,
        }
    }
}

impl TryFrom<StoredSymbol> for SymbolKey {
    type Error = &'static str;

    fn try_from(stored: StoredSymbol) -> Result<Self, Self::Error> {
        let mut key = match (stored.signal, stored.root) {
            (Some(path), None) if stored.scope.is_empty() && stored.steps.is_empty() => {
                parse_path(&path).ok_or("`signal` is no variable name")?
            }
            (None, Some(root)) => Self {
                root,
                unit: None,
                scope: Some(stored.scope),
                steps: stored.steps,
            },
            _ => return Err("name the variable with either `signal` or `root`"),
        };
        key.unit = stored.unit;
        if !key.is_valid() {
            return Err("invalid variable name");
        }
        Ok(key)
    }
}

/// A failed resolution is never replaced with an address from a previous build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolutionError {
    InvalidSelector,
    MissingAlias,
    MissingVariable,
    AmbiguousVariable,
    UnavailableLocation,
    MissingType,
    Layout(ResolveError),
    AddressOverflow,
    ExpectedTypeMismatch,
    /// The value is behind a pointer, so the ELF has no address for it.
    BehindPointer,
    /// Only a pointer with a plain address can be followed.
    NotAPointer,
    /// The type behind the pointer is not known.
    Opaque(Opaque),
    /// Several different types have the name to read a pointer as.
    AmbiguousType,
}

impl From<ResolveError> for ResolutionError {
    fn from(value: ResolveError) -> Self {
        Self::Layout(value)
    }
}

/// Borrowed artifact-local result, not a session binding or authorization.
/// The address is an ELF byte-address candidate, not an XCP wire address.
#[derive(Debug)]
pub struct Resolved<'catalog, 'elf> {
    root: &'catalog Node<'elf>,
    ty: &'catalog Node<'elf>,
    selected_type: DieId,
    address: u64,
    byte_size: u64,
    byte_order: ByteOrder,
    read_only: bool,
    bits: Option<BitSlice>,
}

impl<'catalog, 'elf> Resolved<'catalog, 'elf> {
    #[must_use]
    pub const fn root(&self) -> &'catalog Node<'elf> {
        self.root
    }

    #[must_use]
    pub const fn ty(&self) -> &'catalog Node<'elf> {
        self.ty
    }

    /// Original selected type before stripping typedefs and qualifiers.
    pub const fn selected_type(&self) -> DieId {
        self.selected_type
    }

    #[must_use]
    pub const fn address_candidate(&self) -> u64 {
        self.address
    }

    /// Bytes at the address: the size of the type, or for a bitfield the
    /// unit that is read to get its value.
    #[must_use]
    pub const fn byte_size(&self) -> u64 {
        self.byte_size
    }

    /// Place of a bitfield in its bytes; `None` for a whole object.
    #[must_use]
    pub const fn bits(&self) -> Option<BitSlice> {
        self.bits
    }

    #[must_use]
    pub const fn byte_order(&self) -> ByteOrder {
        self.byte_order
    }

    /// True if the selected object or an enclosing object has a const qualifier.
    #[must_use]
    pub const fn read_only(&self) -> bool {
        self.read_only
    }
}

/// Path components of a compilation unit from the last one, as every compiler
/// and operating system writes them.
fn unit_components(unit: &str) -> impl Iterator<Item = &str> {
    unit.rsplit(['/', '\\'])
}

/// Whether `unit` is the `name` of a compilation unit or its last components.
#[must_use]
pub fn names_unit(name: &str, unit: &str) -> bool {
    let mut components = unit_components(name);
    name == unit || unit_components(unit).all(|part| components.next() == Some(part))
}

/// The only variable a selector names. Declarations of a variable that is
/// defined elsewhere do not count, and an exact unit name wins over one that
/// only ends like it.
fn unique<'catalog, 'elf>(
    catalog: &'catalog Catalog<'elf>,
    selector: &SymbolKey,
) -> Result<&'catalog Node<'elf>, ResolutionError> {
    let candidates = || {
        catalog
            .variables(selector.root.as_bytes())
            .filter(|node| matches_context(catalog, node, selector))
    };
    let only = |mut found: Box<dyn Iterator<Item = &'catalog Node<'elf>> + '_>| {
        let first = found.next()?;
        found.next().is_none().then_some(first)
    };
    if candidates().next().is_none() {
        return Err(ResolutionError::MissingVariable);
    }
    let defined = |node: &&Node<'elf>| node.declaration != Fact::Value(true);
    let exact = |node: &&'catalog Node<'elf>| {
        selector.unit.as_ref().is_some_and(|unit| {
            let found = catalog
                .unit_of(node.id)
                .and_then(|found| catalog.get(found.root));
            found.and_then(|found| found.name) == Some(unit.as_bytes())
        })
    };
    only(Box::new(candidates()))
        .or_else(|| only(Box::new(candidates().filter(defined))))
        .or_else(|| only(Box::new(candidates().filter(exact))))
        .or_else(|| only(Box::new(candidates().filter(exact).filter(defined))))
        .ok_or(ResolutionError::AmbiguousVariable)
}

fn matches_context(catalog: &Catalog<'_>, node: &Node<'_>, selector: &SymbolKey) -> bool {
    if selector.unit.is_none() && selector.scope.is_none() {
        return true;
    }
    let mut parent = node.parent;
    let mut scope = selector.scope.as_deref().map(|scope| scope.iter().rev());
    for _ in 0..=128 {
        let Some(id) = parent else {
            return false;
        };
        let Some(ancestor) = catalog.get(id) else {
            return false;
        };
        if ancestor.kind == Kind::CompilationUnit {
            return ancestor.parent.is_none()
                && selector.unit.as_ref().is_none_or(|unit| {
                    let name = ancestor.name.and_then(|n| std::str::from_utf8(n).ok());
                    name.is_some_and(|name| names_unit(name, unit))
                })
                && scope.as_mut().is_none_or(|scope| scope.next().is_none());
        }
        if let Some(scope) = &mut scope {
            if !scope
                .next()
                .is_some_and(|name| ancestor.name == Some(name.as_bytes()))
            {
                return false;
            }
        }
        parent = ancestor.parent;
    }
    false
}

fn reference(node: &Node<'_>) -> Result<DieId, ResolutionError> {
    match node.type_ref {
        Fact::Value(id) => Ok(id),
        _ => Err(ResolutionError::MissingType),
    }
}

fn const_qualified(catalog: &Catalog<'_>, mut id: DieId) -> Result<bool, ResolutionError> {
    let mut read_only = false;
    for _ in 0..64 {
        let node = catalog.get(id).ok_or(ResolveError::Missing)?;
        if node.address_class != Fact::Missing || node.endianity != Fact::Missing {
            return Err(ResolutionError::UnavailableLocation);
        }
        match node.kind {
            Kind::Const => {
                read_only = true;
                id = reference(node)?;
            }
            Kind::Typedef | Kind::Volatile | Kind::Restrict => id = reference(node)?,
            _ => return Ok(read_only),
        }
    }
    Err(ResolveError::ReferenceCycleOrLimit.into())
}

/// Direct selection is available without any JSON or A2L file.
pub fn resolve<'catalog, 'elf>(
    catalog: &'catalog Catalog<'elf>,
    selector: &SymbolKey,
) -> Result<Resolved<'catalog, 'elf>, ResolutionError> {
    let mut cursor = Cursor::for_selector(catalog, selector)?;
    for step in &selector.steps {
        cursor = cursor.step(catalog, step)?;
    }
    cursor.resolved(catalog)
}

/// Resolve an already uniquely identified variable from the same catalog.
/// Callers must establish identity and reject duplicates before using this.
pub fn resolve_root<'catalog, 'elf>(
    catalog: &'catalog Catalog<'elf>,
    root: &'catalog Node<'elf>,
    steps: &[Step],
) -> Result<Resolved<'catalog, 'elf>, ResolutionError> {
    let mut cursor = Cursor::root(catalog, root)?;
    for step in steps {
        cursor = cursor.step(catalog, step)?;
    }
    cursor.resolved(catalog)
}

/// Incremental static resolution state after a prefix of selector steps.
///
/// Applying the steps of a selector one by one yields exactly the result of
/// [`resolve_root`]; hierarchy walkers use it to resolve every node of a
/// tree with one layout lookup per edge instead of one full resolution per
/// node.
#[derive(Clone, Copy, Debug)]
pub struct Cursor<'catalog, 'elf> {
    root: &'catalog Node<'elf>,
    base: u64,
    id: DieId,
    offset: u64,
    size: u64,
    read_only: bool,
    /// Behind a pointer: `base` is 0 and `offset` starts at that object.
    behind: bool,
    /// At a bitfield: its place in the `size` bytes at `offset`.
    bits: Option<BitSlice>,
}

impl<'catalog, 'elf> Cursor<'catalog, 'elf> {
    /// Cursor at the unique variable selected by `selector` (its steps are
    /// not applied). Fails like [`resolve`] for invalid, missing or
    /// ambiguous selectors.
    pub fn for_selector(
        catalog: &'catalog Catalog<'elf>,
        selector: &SymbolKey,
    ) -> Result<Self, ResolutionError> {
        if !selector.is_valid() {
            return Err(ResolutionError::InvalidSelector);
        }
        Self::root(catalog, unique(catalog, selector)?)
    }

    /// Cursor at an already uniquely identified variable.
    pub fn root(
        catalog: &'catalog Catalog<'elf>,
        root: &'catalog Node<'elf>,
    ) -> Result<Self, ResolutionError> {
        if root.kind != Kind::Variable {
            return Err(ResolutionError::InvalidSelector);
        }
        if matches!(root.declaration, Fact::Value(true) | Fact::Unsupported)
            || root.address_class != Fact::Missing
            || root.endianity != Fact::Missing
            || root.bit_size != Fact::Missing
            || root.data_bit_offset != Fact::Missing
            || root.legacy_bit_offset != Fact::Missing
        {
            return Err(ResolutionError::UnavailableLocation);
        }
        let Location::StaticCandidate(base) = root.location else {
            return Err(ResolutionError::UnavailableLocation);
        };
        let max_address = match root.address_size {
            1 => u64::from(u8::MAX),
            2 => u64::from(u16::MAX),
            4 => u64::from(u32::MAX),
            8 => u64::MAX,
            _ => return Err(ResolutionError::UnavailableLocation),
        };
        let id = reference(root)?;
        let read_only = const_qualified(catalog, id)?;
        let root_size = catalog.type_byte_size(id)?;
        if !base
            .checked_add(root_size - 1)
            .is_some_and(|end| end <= max_address)
        {
            return Err(ResolutionError::AddressOverflow);
        }
        Ok(Self {
            root,
            base,
            id,
            offset: 0,
            size: root_size,
            read_only,
            behind: false,
            bits: None,
        })
    }

    /// The variable this cursor started at.
    #[must_use]
    pub const fn variable(&self) -> &'catalog Node<'elf> {
        self.root
    }

    /// Bytes of the object at this cursor.
    pub(crate) const fn size(&self) -> u64 {
        self.size
    }

    /// Cursor at an object of type `id` whose address only the ECU knows.
    pub(crate) fn behind(
        &self,
        catalog: &'catalog Catalog<'elf>,
        id: DieId,
    ) -> Result<Self, ResolutionError> {
        Ok(Self {
            root: self.root,
            base: 0,
            id,
            offset: 0,
            size: catalog.type_byte_size(id)?,
            read_only: const_qualified(catalog, id)?,
            behind: true,
            bits: None,
        })
    }

    /// Applies one member or element step. A pointer is followed with
    /// [`Self::follow`].
    pub fn step(
        &self,
        catalog: &'catalog Catalog<'elf>,
        step: &Step,
    ) -> Result<Self, ResolutionError> {
        let (next, relative, next_size, bits) = match step {
            Step::Member { name } => match catalog.member_layout(self.id, name.as_bytes()) {
                Ok(layout) => (layout.type_id, layout.byte_offset, layout.byte_size, None),
                Err(error) => {
                    let (type_id, unit) = TypeGraph::new(catalog)
                        .readable_bits(self.id, name.as_bytes())
                        .ok_or(error)?;
                    (type_id, unit.byte_offset, unit.byte_size, Some(unit.bits))
                }
            },
            Step::Element { ordinals } => {
                let layout = catalog.array_element_layout(self.id, ordinals)?;
                (layout.type_id, layout.byte_offset, layout.byte_size, None)
            }
            Step::Target { .. } => return Err(ResolutionError::BehindPointer),
        };
        if !relative
            .checked_add(next_size)
            .is_some_and(|end| end <= self.size)
        {
            return Err(ResolutionError::AddressOverflow);
        }
        Ok(Self {
            root: self.root,
            base: self.base,
            id: next,
            offset: self
                .offset
                .checked_add(relative)
                .ok_or(ResolutionError::AddressOverflow)?,
            size: next_size,
            read_only: self.read_only | const_qualified(catalog, next)?,
            behind: self.behind,
            bits,
        })
    }

    /// Completes the resolution at the current step. A value behind a
    /// pointer has no address in the ELF.
    pub fn resolved(
        &self,
        catalog: &'catalog Catalog<'elf>,
    ) -> Result<Resolved<'catalog, 'elf>, ResolutionError> {
        if self.behind {
            return Err(ResolutionError::BehindPointer);
        }
        self.place(catalog)
    }

    /// Like [`Self::resolved`], but behind a pointer the address candidate is
    /// the offset inside the object it refers to.
    pub fn place(
        &self,
        catalog: &'catalog Catalog<'elf>,
    ) -> Result<Resolved<'catalog, 'elf>, ResolutionError> {
        let ty = catalog.underlying_type(self.id)?;
        Ok(Resolved {
            root: self.root,
            ty,
            selected_type: self.id,
            address: self
                .base
                .checked_add(self.offset)
                .ok_or(ResolutionError::AddressOverflow)?,
            byte_size: self.size,
            byte_order: catalog.byte_order(),
            read_only: self.read_only,
            bits: self.bits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(name: &str) -> Step {
        Step::Member { name: name.into() }
    }

    fn key(scope: &[&str], root: &str, steps: Vec<Step>) -> SymbolKey {
        SymbolKey {
            root: root.into(),
            unit: None,
            scope: Some(scope.iter().map(|&name| name.to_owned()).collect()),
            steps,
        }
    }

    #[test]
    fn a_stored_symbol_is_the_c_notation_only_where_that_is_exact() {
        let target = || Step::Target { as_type: None };
        let element = |ordinals: &[u64]| Step::Element {
            ordinals: ordinals.to_vec(),
        };
        let plain = [
            (key(&[], "speed", vec![]), "speed"),
            (key(&["ns", "f"], "speed", vec![]), "ns::f::speed"),
            (
                key(&[], "e", vec![member("w"), element(&[1, 2]), member("v")]),
                "e.w[1][2].v",
            ),
            (
                key(
                    &[],
                    "list",
                    vec![target(), member("next"), target(), member("v")],
                ),
                "list->next->v",
            ),
        ];
        for (key, text) in plain {
            let stored = StoredSymbol::from(&key);
            assert_eq!(stored.signal.as_deref(), Some(text));
            assert_eq!((stored.root.as_ref(), stored.steps.len()), (None, 0));
            assert_eq!(SymbolKey::try_from(stored), Ok(key));
        }
        // The C notation of these would be read as something else.
        for key in [
            key(&[], "map<a::b>", vec![]),
            key(&[], "a.b", vec![]),
            key(&[], "p", vec![target()]),
            key(&[], "grid", vec![element(&[1]), element(&[2])]),
            key(
                &[],
                "p",
                vec![
                    Step::Target {
                        as_type: Some("t".into()),
                    },
                    member("v"),
                ],
            ),
        ] {
            let stored = StoredSymbol::from(&key);
            assert_eq!(stored.signal, None, "{key:?}");
            assert_eq!(SymbolKey::try_from(stored), Ok(key));
        }
    }

    #[test]
    fn a_stored_symbol_needs_exactly_one_readable_name() {
        let signal = |text: &str| StoredSymbol {
            signal: Some(text.into()),
            ..StoredSymbol::default()
        };
        for text in [
            "", "a.", ".a", "a[", "a[x]", "a[1", "a->", "*a", "a..b", "::a",
        ] {
            assert!(SymbolKey::try_from(signal(text)).is_err(), "{text}");
        }
        assert!(SymbolKey::try_from(StoredSymbol::default()).is_err());
        let both = StoredSymbol {
            root: Some("a".into()),
            ..signal("a")
        };
        assert!(SymbolKey::try_from(both).is_err());
    }

    #[test]
    fn a_unit_is_named_by_its_last_components() {
        let unix = "/home/anna/ecu/src/main.c";
        for unit in [unix, "src/main.c", "main.c", "src\\main.c"] {
            assert!(names_unit(unix, unit), "{unit}");
        }
        assert!(names_unit("C:\\ecu\\src\\main.c", "src/main.c"));
        for unit in [
            "ain.c",
            "lib/main.c",
            "main.cpp",
            "x/home/anna/ecu/src/main.c",
        ] {
            assert!(!names_unit(unix, unit), "{unit}");
        }
    }
}
