//! Offline traversal of logical variable paths, independent of tree expansion.
//! Addresses are optional, generation-local evidence and never selector input.
use super::dwarf::{dimension_length, Catalog, DieId, Fact, Kind, Node};
use super::metadata::{self, Step, SymbolKey};
use std::fmt::Write;

const MAX_ROWS: usize = 250_000;
const MAX_PATH: usize = 4096;
const MAX_STEPS: usize = 32;
const MAX_CHILD_VISITS: usize = 2_000_000;

#[derive(Debug)]
pub struct Entry {
    pub key: Option<SymbolKey>,
    pub path: String,
    pub leaf: String,
    pub ty: String,
    pub depth: usize,
    pub expandable: bool,
    pub address: Option<u64>,
}

fn name<'a>(node: &Node<'a>) -> Option<&'a str> {
    std::str::from_utf8(node.name?).ok()
}

fn root_key(catalog: &Catalog<'_>, root: &Node<'_>) -> Option<SymbolKey> {
    let mut parent = root.parent;
    let mut scope = Vec::new();
    for _ in 0..=MAX_STEPS {
        let node = catalog.get(parent?)?;
        let label = name(node)?;
        if node.kind == Kind::CompilationUnit {
            scope.reverse();
            let key = SymbolKey {
                root: name(root)?.into(),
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

struct Walker<F> {
    visit: F,
    rows: usize,
    children: usize,
    complete: bool,
    ancestors: Vec<DieId>,
}

struct Path {
    key: Option<SymbolKey>,
    path: String,
    leaf: String,
    reference: Fact<DieId>,
    resolve_address: bool,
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

impl<F: FnMut(Entry) -> bool> Walker<F> {
    fn descend(&mut self, catalog: &Catalog<'_>, mut item: Path) -> bool {
        if self.rows >= MAX_ROWS {
            return false;
        }
        // Charge even unrepresentable paths, including very large array suffixes.
        self.rows += 1;
        let depth = self.ancestors.len();
        if item.path.len() > MAX_PATH || depth > MAX_STEPS {
            return false;
        }
        let ty = match item.reference {
            Fact::Value(id) => match catalog.underlying_type(id) {
                Ok(ty) => Some(ty),
                Err(_) => {
                    self.complete = false;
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
        let address = item
            .key
            .as_ref()
            .filter(|_| item.resolve_address)
            .and_then(|key| metadata::resolve(catalog, key).ok())
            .map(|r| r.address_candidate());
        let entry = Entry {
            key: item.key.clone(),
            path: item.path.clone(),
            leaf: item.leaf.clone(),
            depth,
            expandable,
            address,
            ty: ty.map_or_else(
                || "Unknown".into(),
                |t| name(t).map_or_else(|| format!("{:?}", t.kind), String::from),
            ),
        };
        if !(self.visit)(entry) {
            return false;
        }
        let Some(ty) = ty.filter(|_| expandable) else {
            return true;
        };
        if self.ancestors.contains(&ty.id) || depth == MAX_STEPS {
            self.complete = false;
            return true;
        }
        self.ancestors.push(ty.id);
        let done = if ty.kind == Kind::Array {
            self.array(catalog, ty, &item)
        } else {
            self.members(catalog, ty, &item)
        };
        self.ancestors.pop();
        done
    }

    fn members(&mut self, catalog: &Catalog<'_>, ty: &Node<'_>, item: &Path) -> bool {
        // member_layout checks duplicate names by scanning siblings. Avoid
        // repeated scans for unusually wide records during bulk discovery.
        let resolve_address = item.resolve_address && catalog.children(ty.id).nth(128).is_none();
        for member in catalog.children(ty.id) {
            self.children += 1;
            if self.children > MAX_CHILD_VISITS {
                return false;
            }
            if member.kind != Kind::Member {
                continue;
            }
            let Some(label) = name(member).filter(|s| !s.is_empty()) else {
                self.complete = false;
                continue;
            };
            let mut key = item.key.clone();
            if let Some(k) = key.as_mut() {
                k.steps.push(Step::Member { name: label.into() })
            }
            let child = Path {
                key: key.filter(SymbolKey::is_valid),
                path: format!("{}.{label}", item.path),
                leaf: label.into(),
                reference: member.type_ref,
                resolve_address,
            };
            if !self.descend(catalog, child) {
                return false;
            }
        }
        true
    }

    fn array(&mut self, catalog: &Catalog<'_>, ty: &Node<'_>, item: &Path) -> bool {
        let mut lengths = Vec::new();
        let c = catalog.c_language(ty).unwrap_or(false);
        for dimension in catalog.children(ty.id) {
            self.children += 1;
            if self.children > MAX_CHILD_VISITS {
                return false;
            }
            if dimension.kind != Kind::Subrange {
                continue;
            }
            let Ok(length) = dimension_length(dimension, c) else {
                self.complete = false;
                return true;
            };
            if lengths.len() == 32 {
                self.complete = false;
                return true;
            }
            if length == 0 {
                self.complete = false;
                return true;
            }
            lengths.push(length);
        }
        if lengths.is_empty() {
            self.complete = false;
            return true;
        }
        // Mixed-radix increment keeps the live cursor proportional to rank,
        // even for an array whose element count exceeds host address space.
        let mut ordinals = vec![0; lengths.len()];
        loop {
            let mut suffix = String::new();
            for index in &ordinals {
                let _ = write!(suffix, "[{index}]");
            }
            let mut key = item.key.clone();
            if let Some(k) = key.as_mut() {
                k.steps.push(Step::Element {
                    ordinals: ordinals.clone(),
                })
            }
            let child = Path {
                key,
                path: format!("{}{suffix}", item.path),
                leaf: format!("{}{suffix}", item.leaf),
                reference: ty.type_ref,
                resolve_address: item.resolve_address,
            };
            if !self.descend(catalog, child) {
                return false;
            }
            let mut carried = true;
            for (index, length) in ordinals.iter_mut().zip(&lengths).rev() {
                *index += 1;
                if *index < *length {
                    carried = false;
                    break;
                }
                *index = 0;
            }
            if carried {
                return true;
            }
        }
    }
}

/// Visits each named root and its discoverable static children in preorder.
/// Returns false on cancellation, unsupported bounds or truncated traversal.
/// Callers must resolve a chosen key again against the current generation.
pub fn walk(catalog: &Catalog<'_>, visit: impl FnMut(Entry) -> bool) -> bool {
    let mut walker = Walker {
        visit,
        rows: 0,
        children: 0,
        complete: true,
        ancestors: Vec::new(),
    };
    for node in catalog.nodes().iter().filter(|n| n.kind == Kind::Variable) {
        let Some(raw) = node.name else { continue };
        let key = root_key(catalog, node);
        let leaf = String::from_utf8_lossy(raw).into_owned();
        let path = match key.as_ref().and_then(|k| k.scope.as_ref()) {
            Some(scope) if !scope.is_empty() => format!("{}::{leaf}", scope.join("::")),
            _ => leaf.clone(),
        };
        let resolve_address = catalog.variables(raw).nth(64).is_none();
        if !walker.descend(
            catalog,
            Path {
                key,
                path,
                leaf,
                reference: node.type_ref,
                resolve_address,
            },
        ) {
            return false;
        }
    }
    walker.complete
}
