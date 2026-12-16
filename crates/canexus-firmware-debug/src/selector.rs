//! Logical, build-independent selectors and their static resolution.
//!
//! A resolved address is an artifact-local ELF byte-address candidate, never
//! an XCP wire address, session binding or write authorization.

use crate::dwarf::{Catalog, DieId, Fact, Kind, Location, Node, ResolveError};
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
/// no dotted-path splitting, demangling, case folding or pointer traversal.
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
    Member { name: String },
    Element { ordinals: Vec<u64> },
}

impl SymbolKey {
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
            })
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

    #[must_use]
    pub const fn byte_size(&self) -> u64 {
        self.byte_size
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
        })
    }

    /// Applies one member or element step.
    pub fn step(
        &self,
        catalog: &'catalog Catalog<'elf>,
        step: &Step,
    ) -> Result<Self, ResolutionError> {
        let (next, relative, next_size) = match step {
            Step::Member { name } => {
                let layout = catalog.member_layout(self.id, name.as_bytes())?;
                (layout.type_id, layout.byte_offset, layout.byte_size)
            }
            Step::Element { ordinals } => {
                let layout = catalog.array_element_layout(self.id, ordinals)?;
                (layout.type_id, layout.byte_offset, layout.byte_size)
            }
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
        })
    }

    /// Completes the resolution at the current step.
    pub fn resolved(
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
        })
    }
}
