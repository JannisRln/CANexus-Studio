//! Logical, build-independent selectors and their static resolution.
//!
//! A resolved address is an artifact-local ELF byte-address candidate, never
//! an XCP wire address, session binding or write authorization.

use crate::dwarf::{Catalog, DieId, Fact, Kind, Location, Node, ResolveError};
use crate::pointer::{Opaque, MAX_HOPS};
use crate::types::{BitSlice, TypeGraph};
use crate::ByteOrder;
use serde::Deserialize;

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
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct SymbolKey {
    pub root: String,
    /// Exact DWARF compilation-unit name, not a filesystem lookup.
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
/// `((can_fault *)list)->id`. For display and unique within one scope, but
/// never parsed back into a selector.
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
                && selector
                    .unit
                    .as_ref()
                    .is_none_or(|unit| ancestor.name == Some(unit.as_bytes()))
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
        let mut candidates = catalog
            .variables(selector.root.as_bytes())
            .filter(|node| matches_context(catalog, node, selector));
        let root = candidates.next().ok_or(ResolutionError::MissingVariable)?;
        if candidates.next().is_some() {
            return Err(ResolutionError::AmbiguousVariable);
        }
        Self::root(catalog, root)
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
