//! Selectors that lead through pointers, and the types behind a pointer.
//!
//! The ELF knows the layout of what a pointer refers to but not where it is:
//! only the running ECU has that address. A path through pointers therefore
//! resolves into its pointers and the place of the value inside the last
//! object ([`resolve_path`]), never into an address. [`selector::resolve`]
//! refuses such a selector, so nothing mistakes an offset for an address.

use crate::dwarf::{is_declaration, Catalog, DieId, Fact, Kind, Node};
use crate::selector::{Cursor, ResolutionError, Resolved, Step, SymbolKey};
use crate::types::TypeGraph;

#[cfg(doc)]
use crate::selector;

/// Most pointers in one path.
pub const MAX_HOPS: usize = 8;
/// Deepest nesting looked at for the alignment and the first member.
const MAX_NESTING: usize = 16;
/// `DW_TAG_inheritance`.
const INHERITANCE: Kind = Kind::Other(0x1c);

/// One pointer on the way to a value.
#[derive(Debug)]
pub struct Link<'catalog, 'elf> {
    /// The pointer itself. For all but the first one its address candidate
    /// is the offset inside the object of the pointer before.
    pub pointer: Resolved<'catalog, 'elf>,
    /// Size of the object it refers to.
    pub target_size: u64,
    /// Alignment of that object, as far as its layout proves one.
    pub alignment: u64,
}

/// A value and the pointers that lead to it.
#[derive(Debug)]
pub struct Path<'catalog, 'elf> {
    pub links: Vec<Link<'catalog, 'elf>>,
    /// The value. Behind a pointer its address candidate is the offset inside
    /// the last object, otherwise it is the address as of [`selector::resolve`].
    pub value: Resolved<'catalog, 'elf>,
}

/// Why the object behind a pointer has no known layout.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Opaque {
    /// `void *`.
    Void,
    Function,
    /// Only declared in this part of the firmware.
    Incomplete,
    Unsupported,
}

impl std::fmt::Display for Opaque {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Void => "The firmware does not say what a void pointer refers to",
            Self::Function => "This pointer refers to a function, not to data",
            Self::Incomplete => "The firmware only declares the type behind this pointer",
            Self::Unsupported => "The type behind this pointer has no supported layout",
        })
    }
}

/// Resolves a selector that may lead through pointers.
pub fn resolve_path<'catalog, 'elf>(
    catalog: &'catalog Catalog<'elf>,
    selector: &SymbolKey,
) -> Result<Path<'catalog, 'elf>, ResolutionError> {
    let mut cursor = Cursor::for_selector(catalog, selector)?;
    let mut links = Vec::new();
    for step in &selector.steps {
        cursor = if let Step::Target { as_type } = step {
            let (link, target) = cursor.follow(catalog, as_type.as_deref())?;
            links.push(link);
            target
        } else {
            cursor.step(catalog, step)?
        };
    }
    Ok(Path {
        links,
        value: cursor.place(catalog)?,
    })
}

impl<'catalog, 'elf> Cursor<'catalog, 'elf> {
    /// Goes to the object that the pointer at this cursor refers to, seen as
    /// its declared type or as the type named `as_type`.
    pub fn follow(
        &self,
        catalog: &'catalog Catalog<'elf>,
        as_type: Option<&str>,
    ) -> Result<(Link<'catalog, 'elf>, Self), ResolutionError> {
        let pointer = self.place(catalog)?;
        if !is_plain(catalog, pointer.selected_type()) {
            return Err(ResolutionError::NotAPointer);
        }
        let target = match as_type {
            Some(name) => named_type(catalog, pointer.ty(), name)?,
            None => pointee(catalog, pointer.ty()).map_err(ResolutionError::Opaque)?,
        };
        let cursor = self.behind(catalog, target)?;
        let link = Link {
            target_size: cursor.size(),
            alignment: alignment(catalog, target, 0),
            pointer,
        };
        Ok((link, cursor))
    }
}

/// Whether the value of a pointer type is a plain address of the target.
#[must_use]
pub fn is_plain(catalog: &Catalog<'_>, id: DieId) -> bool {
    catalog.underlying_type(id).is_ok_and(|ty| {
        ty.kind == Kind::Pointer
            && ty.address_size >= 2
            // The layout check refuses address classes and foreign byte orders.
            && TypeGraph::new(catalog)
                .layout(id)
                .is_ok_and(|layout| layout.byte_size == u64::from(ty.address_size))
    })
}

/// Declared type behind a pointer type without aliases and qualifiers.
pub fn pointee(catalog: &Catalog<'_>, pointer: &Node<'_>) -> Result<DieId, Opaque> {
    let id = match pointer.type_ref {
        Fact::Value(id) => id,
        Fact::Missing => return Err(Opaque::Void),
        Fact::Unsupported => return Err(Opaque::Unsupported),
    };
    // `const void` has a qualifier but no type.
    let mut inner = Fact::Value(id);
    for _ in 0..4 {
        match inner {
            Fact::Value(at) => match catalog.get(at) {
                Some(node) if matches!(node.kind, Kind::Const | Kind::Volatile) => {
                    inner = node.type_ref;
                }
                _ => break,
            },
            _ => break,
        }
    }
    if inner == Fact::Missing {
        return Err(Opaque::Void);
    }
    let ty = catalog
        .underlying_type(id)
        .map_err(|_| Opaque::Unsupported)?;
    if ty.kind == Kind::SUBROUTINE {
        Err(Opaque::Function)
    } else if is_declaration(ty) {
        Err(Opaque::Incomplete)
    } else if catalog.type_byte_size(ty.id).is_err() {
        Err(Opaque::Unsupported)
    } else {
        Ok(id)
    }
}

/// The type a name stands for, seen from the pointer that is followed. A
/// type of the same file goes first; the same type of several files is one.
fn named_type(
    catalog: &Catalog<'_>,
    from: &Node<'_>,
    name: &str,
) -> Result<DieId, ResolutionError> {
    let home = unit(catalog, from);
    let mut near = Vec::new();
    let mut far = Vec::new();
    for node in catalog.types(name.as_bytes()) {
        let Ok(ty) = catalog.underlying_type(node.id) else {
            continue;
        };
        if is_declaration(ty) || catalog.type_byte_size(ty.id).is_err() {
            continue;
        }
        let list = if unit(catalog, node) == home {
            &mut near
        } else {
            &mut far
        };
        if !list.iter().any(|(_, known)| *known == ty.id) {
            list.push((node.id, ty.id));
        }
    }
    let list = if near.is_empty() { far } else { near };
    let (first, ty) = *list.first().ok_or(ResolutionError::MissingType)?;
    if list[1..]
        .iter()
        .all(|(_, other)| same_layout(catalog, ty, *other))
    {
        Ok(first)
    } else {
        Err(ResolutionError::AmbiguousType)
    }
}

/// The compilation unit of an entry.
fn unit(catalog: &Catalog<'_>, node: &Node<'_>) -> Option<DieId> {
    let mut at = node;
    while let Some(parent) = at.parent {
        at = catalog.get(parent)?;
    }
    Some(at.id)
}

/// Whether two types have the same size and the same direct members.
fn same_layout(catalog: &Catalog<'_>, a: DieId, b: DieId) -> bool {
    let members = |id| {
        catalog
            .children(id)
            .filter(|node| node.kind == Kind::Member)
            .map(|node| {
                (
                    node.name,
                    node.member_offset,
                    catalog.type_label(node.type_ref),
                )
            })
    };
    catalog.type_byte_size(a) == catalog.type_byte_size(b) && members(a).eq(members(b))
}

/// Alignment that a layout proves: that of its largest value, if the
/// compiler aligned all of them, and none for a packed type.
fn alignment(catalog: &Catalog<'_>, id: DieId, depth: usize) -> u64 {
    let (Ok(ty), Ok(size)) = (catalog.underlying_type(id), catalog.type_byte_size(id)) else {
        return 1;
    };
    if let Fact::Value(explicit) = ty.alignment {
        if let Some(value) = explicit.nonnegative().filter(|v| v.is_power_of_two()) {
            return value;
        }
    }
    if depth >= MAX_NESTING {
        return 1;
    }
    match ty.kind {
        Kind::Structure | Kind::Class | Kind::Union => {
            let mut largest = 1;
            for member in catalog.children(ty.id) {
                if member.kind != Kind::Member || is_declaration(member) {
                    continue;
                }
                // Bit fields and unsupported members prove nothing.
                let Ok(layout) = catalog.member_layout_by_id(ty.id, member.id) else {
                    continue;
                };
                let own = alignment(catalog, layout.type_id, depth + 1);
                if !layout.byte_offset.is_multiple_of(own) {
                    return 1;
                }
                largest = largest.max(own);
            }
            if size.is_multiple_of(largest) {
                largest
            } else {
                1
            }
        }
        Kind::Array => match ty.type_ref {
            Fact::Value(element) => alignment(catalog, element, depth + 1),
            _ => 1,
        },
        _ if size.is_power_of_two() => size.min(u64::from(ty.address_size.max(1))),
        _ => 1,
    }
}

/// A type that a pointer can be read as instead of its declared one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetType {
    pub name: String,
    pub byte_size: u64,
    /// The declared type is the first member or base of this type, as in the
    /// usual implementation of a derived type.
    pub derived: bool,
}

/// Named structures the object behind a pointer could be, derived ones
/// first. At most `limit` are listed; `matches` selects by name.
#[must_use]
pub fn target_types(
    catalog: &Catalog<'_>,
    pointer: DieId,
    matches: impl Fn(&str) -> bool,
    limit: usize,
) -> Vec<TargetType> {
    let declared = catalog
        .underlying_type(pointer)
        .ok()
        .and_then(|ty| pointee(catalog, ty).ok())
        .and_then(|id| catalog.underlying_type(id).ok());
    let mut found: Vec<TargetType> = Vec::new();
    for node in catalog.named_types() {
        let name = String::from_utf8_lossy(node.name.unwrap_or_default());
        if found.last().is_some_and(|last| last.name == name) || !matches(&name) {
            continue;
        }
        let Ok(ty) = catalog.underlying_type(node.id) else {
            continue;
        };
        let aggregate = matches!(ty.kind, Kind::Structure | Kind::Class | Kind::Union);
        if !aggregate || is_declaration(ty) || declared.is_some_and(|d| d.id == ty.id) {
            continue;
        }
        let Ok(byte_size) = catalog.type_byte_size(ty.id) else {
            continue;
        };
        found.push(TargetType {
            name: name.into_owned(),
            byte_size,
            derived: declared.is_some_and(|base| starts_with(catalog, ty, base)),
        });
    }
    found.sort_by(|a, b| b.derived.cmp(&a.derived).then_with(|| a.name.cmp(&b.name)));
    found.truncate(limit);
    found
}

/// Whether an object of type `ty` begins with one of type `base`.
fn starts_with(catalog: &Catalog<'_>, ty: &Node<'_>, base: &Node<'_>) -> bool {
    let mut at = ty.id;
    for _ in 0..MAX_NESTING {
        let first = catalog.children(at).find(|node| {
            matches!(node.kind, Kind::Member | INHERITANCE)
                && !is_declaration(node)
                && matches!(node.member_offset, Fact::Value(v) if v.nonnegative() == Some(0))
        });
        let Some(Ok(first)) = first.map(|node| match node.type_ref {
            Fact::Value(id) => catalog.underlying_type(id),
            _ => Err(crate::dwarf::ResolveError::Missing),
        }) else {
            return false;
        };
        if first.id == base.id || first.name.is_some() && first.name == base.name {
            return true;
        }
        at = first.id;
    }
    false
}
