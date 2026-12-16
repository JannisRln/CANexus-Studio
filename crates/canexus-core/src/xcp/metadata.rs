//! Versioned, address-free symbol aliases and semantic metadata.
//!
//! JSON documents are explicitly supplied by a project resource owner. This
//! module performs no file I/O, path expansion, generation or ECU access.
//! ELF/DWARF remains authoritative for structural facts.

use super::dwarf::{Catalog, DieId, Fact, Kind, Location, Node, ResolveError};
use super::ByteOrder;
use serde::Deserialize;
use std::collections::BTreeMap;

const MAX_TEXT: usize = 4096;
const MAX_NAME: usize = 512;
const MAX_STEPS: usize = 32;
const MAX_DIMENSIONS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    pub max_files: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
    pub max_entries: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_files: 128,
            max_file_bytes: 1024 * 1024,
            max_total_bytes: 8 * 1024 * 1024,
            max_entries: 16_384,
        }
    }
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

/// A logical identity, never an address or artifact-local DIE offset.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SymbolRef {
    Alias { id: String },
    Direct { selector: SymbolKey },
}

/// Optional structural expectation, not a replacement for target facts.
/// Encoding is the numeric DWARF base-type encoding, if supplied.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExpectedType {
    pub byte_size: u64,
    #[serde(default)]
    pub encoding: Option<u16>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct AliasRecord {
    id: String,
    selector: SymbolKey,
    #[serde(default)]
    expected: Option<ExpectedType>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AliasFile {
    schema_version: u32,
    namespace: String,
    symbols: Vec<AliasRecord>,
}

/// Physical = raw * scale + offset. No quantization or write authorization.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Conversion {
    Identity {},
    Linear { scale: f64, offset: f64 },
}

impl Default for Conversion {
    fn default() -> Self {
        Self::Identity {}
    }
}

/// Optional semantic facts; structural properties and access rights are absent.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Metadata {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub unit: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Limits are in physical units, not raw representation.
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub conversion: Conversion,
    /// Explicit curve or map declaration. Without it an array stays an
    /// ordinary array; no characteristic is inferred.
    #[serde(default)]
    pub characteristic: Option<super::characteristic::Characteristic>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct MetadataRecord {
    symbol: SymbolRef,
    metadata: Metadata,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MetadataFile {
    schema_version: u32,
    symbols: Vec<MetadataRecord>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileKind {
    Aliases,
    Metadata,
}

/// Caller-resolved file identity and untouched source bytes.
/// The source is diagnostic provenance; it is not opened by this module.
#[derive(Clone, Copy, Debug)]
pub struct Input<'a> {
    pub source: &'a str,
    pub kind: FileKind,
    pub bytes: &'a [u8],
}

/// Exact source and zero-based record position in its symbols array.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Origin {
    pub source: String,
    pub record: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    LimitExceeded,
    InvalidSource,
    DuplicateSource,
    Json {
        line: usize,
        column: usize,
        message: String,
    },
    UnsupportedVersion(u32),
    InvalidNamespace,
    InvalidAlias,
    InvalidSelector,
    InvalidExpectedType,
    InvalidMetadata,
    DuplicateAlias {
        id: String,
        previous: Origin,
    },
    DuplicateMetadata {
        previous: Origin,
    },
}

/// Two declarations of the same curve or map disagree, so an element
/// access has no single governing conversion and limit set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AmbiguousMetadata;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadError {
    pub source: String,
    pub record: Option<usize>,
    pub kind: ErrorKind,
}

fn error(source: &str, record: Option<usize>, kind: ErrorKind) -> LoadError {
    LoadError {
        source: source.to_owned(),
        record,
        kind,
    }
}

fn parse<'a, T: Deserialize<'a>>(input: Input<'a>) -> Result<T, LoadError> {
    serde_json::from_slice(input.bytes).map_err(|cause| {
        error(
            input.source,
            None,
            ErrorKind::Json {
                line: cause.line(),
                column: cause.column(),
                message: cause.to_string(),
            },
        )
    })
}

fn text_valid(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn segment_valid(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn alias_valid(id: &str) -> bool {
    id.len() <= MAX_NAME && id.split('.').all(segment_valid)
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

impl SymbolRef {
    pub(crate) fn is_valid(&self) -> bool {
        match self {
            Self::Alias { id } => alias_valid(id),
            Self::Direct { selector } => selector.is_valid(),
        }
    }
}

impl ExpectedType {
    fn is_valid(&self) -> bool {
        self.byte_size != 0 && self.encoding.is_none_or(|value| value != 0)
    }
}

/// Numeric conversion failure. No implicit clipping, rounding or saturation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConversionError {
    InvalidMetadata,
    NonFinite,
    OutsidePhysicalLimits,
}

impl Metadata {
    /// Can be called for manually constructed metadata as well as parsed data.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.display_name
            .as_ref()
            .is_none_or(|value| text_valid(value, MAX_NAME))
            && self
                .unit
                .as_ref()
                .is_none_or(|value| text_valid(value, MAX_NAME))
            && self.description.as_ref().is_none_or(|value| {
                !value.is_empty()
                    && value.len() <= MAX_TEXT
                    && !value
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t')
            })
            && self.min.is_none_or(f64::is_finite)
            && self.max.is_none_or(f64::is_finite)
            && self.min.zip(self.max).is_none_or(|(min, max)| min <= max)
            && match self.conversion {
                Conversion::Identity {} => true,
                Conversion::Linear { scale, offset } => {
                    scale.is_finite() && scale != 0.0 && offset.is_finite()
                }
            }
    }

    /// Converts a numeric observation. Out-of-limit readings remain visible.
    pub fn physical(&self, raw: f64) -> Result<f64, ConversionError> {
        if !self.is_valid() {
            return Err(ConversionError::InvalidMetadata);
        }
        if !raw.is_finite() {
            return Err(ConversionError::NonFinite);
        }
        let value = match self.conversion {
            Conversion::Identity {} => raw,
            Conversion::Linear { scale, offset } => raw * scale + offset,
        };
        if !value.is_finite() {
            return Err(ConversionError::NonFinite);
        }
        Ok(value)
    }

    /// Computes a candidate raw number, after validating physical limits.
    /// A target codec must still enforce exact representation/rounding policy.
    pub fn raw(&self, physical: f64) -> Result<f64, ConversionError> {
        if !self.is_valid() {
            return Err(ConversionError::InvalidMetadata);
        }
        if !physical.is_finite() {
            return Err(ConversionError::NonFinite);
        }
        if self.min.is_some_and(|min| physical < min) || self.max.is_some_and(|max| physical > max)
        {
            return Err(ConversionError::OutsidePhysicalLimits);
        }
        let value = match self.conversion {
            Conversion::Identity {} => physical,
            Conversion::Linear { scale, offset } => (physical - offset) / scale,
        };
        if !value.is_finite() {
            return Err(ConversionError::NonFinite);
        }
        Ok(value)
    }
}

/// Immutable resolved alias definition, including provenance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Alias {
    pub selector: SymbolKey,
    pub expected: Option<ExpectedType>,
    pub origin: Origin,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Semantic {
    pub metadata: Metadata,
    pub origin: Origin,
}

/// One project definition set. No static/shared state and no address cache.
/// Ordering is independent of the order in which the caller supplies files.
#[derive(Clone, Debug, Default)]
pub struct Definitions {
    aliases: BTreeMap<String, Alias>,
    metadata: BTreeMap<SymbolRef, Semantic>,
}

impl Definitions {
    /// All-or-nothing parse and validation. Missing targets are not deleted:
    /// resolution happens against the selected artifact at use time.
    pub fn load(inputs: &[Input<'_>], limits: Limits) -> Result<Self, LoadError> {
        if inputs.len() > limits.max_files {
            return Err(error("", None, ErrorKind::LimitExceeded));
        }
        if inputs
            .iter()
            .any(|input| !text_valid(input.source, MAX_TEXT))
        {
            return Err(error("", None, ErrorKind::InvalidSource));
        }
        let mut ordered = inputs.to_vec();
        ordered.sort_unstable_by_key(|input| input.source);
        for pair in ordered.windows(2) {
            if pair[0].source == pair[1].source {
                return Err(error(pair[0].source, None, ErrorKind::DuplicateSource));
            }
        }
        let mut remaining = limits.max_total_bytes;
        for input in &ordered {
            if input.bytes.len() > limits.max_file_bytes {
                return Err(error(input.source, None, ErrorKind::LimitExceeded));
            }
            remaining = remaining
                .checked_sub(input.bytes.len())
                .ok_or_else(|| error(input.source, None, ErrorKind::LimitExceeded))?;
        }
        let mut result = Self::default();
        let mut entries = limits.max_entries;
        for input in ordered {
            match input.kind {
                FileKind::Aliases => {
                    let file: AliasFile = parse(input)?;
                    check_version(input.source, file.schema_version)?;
                    if !alias_valid(&file.namespace) {
                        return Err(error(input.source, None, ErrorKind::InvalidNamespace));
                    }
                    consume(input.source, &mut entries, file.symbols.len())?;
                    for (record, alias) in file.symbols.into_iter().enumerate() {
                        let id = format!("{}.{}", file.namespace, alias.id);
                        let bad = if !segment_valid(&alias.id) || !alias_valid(&id) {
                            Some(ErrorKind::InvalidAlias)
                        } else if !alias.selector.is_valid() {
                            Some(ErrorKind::InvalidSelector)
                        } else if alias
                            .expected
                            .as_ref()
                            .is_some_and(|expected| !expected.is_valid())
                        {
                            Some(ErrorKind::InvalidExpectedType)
                        } else {
                            None
                        };
                        if let Some(kind) = bad {
                            return Err(error(input.source, Some(record), kind));
                        }
                        if let Some(previous) = result.aliases.get(&id) {
                            return Err(error(
                                input.source,
                                Some(record),
                                ErrorKind::DuplicateAlias {
                                    id,
                                    previous: previous.origin.clone(),
                                },
                            ));
                        }
                        result.aliases.insert(
                            id,
                            Alias {
                                selector: alias.selector,
                                expected: alias.expected,
                                origin: Origin {
                                    source: input.source.to_owned(),
                                    record,
                                },
                            },
                        );
                    }
                }
                FileKind::Metadata => {
                    let file: MetadataFile = parse(input)?;
                    check_version(input.source, file.schema_version)?;
                    consume(input.source, &mut entries, file.symbols.len())?;
                    for (record, entry) in file.symbols.into_iter().enumerate() {
                        if !entry.symbol.is_valid()
                            || !entry.metadata.is_valid()
                            || entry
                                .metadata
                                .characteristic
                                .as_ref()
                                .is_some_and(|c| !c.is_valid_for(&entry.symbol))
                        {
                            return Err(error(
                                input.source,
                                Some(record),
                                ErrorKind::InvalidMetadata,
                            ));
                        }
                        if let Some(previous) = result.metadata.get(&entry.symbol) {
                            return Err(error(
                                input.source,
                                Some(record),
                                ErrorKind::DuplicateMetadata {
                                    previous: previous.origin.clone(),
                                },
                            ));
                        }
                        result.metadata.insert(
                            entry.symbol,
                            Semantic {
                                metadata: entry.metadata,
                                origin: Origin {
                                    source: input.source.to_owned(),
                                    record,
                                },
                            },
                        );
                    }
                }
            }
        }
        Ok(result)
    }

    #[must_use]
    pub fn alias(&self, id: &str) -> Option<&Alias> {
        self.aliases.get(id)
    }

    pub fn aliases(&self) -> impl Iterator<Item = (&str, &Alias)> {
        self.aliases.iter().map(|(id, alias)| (id.as_str(), alias))
    }

    /// Metadata is keyed by exact logical identity. Distinct aliases can have
    /// distinct semantics even if they select the same underlying object.
    #[must_use]
    pub fn metadata(&self, symbol: &SymbolRef) -> Option<&Semantic> {
        self.metadata.get(symbol)
    }

    pub fn metadata_entries(&self) -> impl Iterator<Item = (&SymbolRef, &Semantic)> {
        self.metadata.iter()
    }

    /// Semantics governing one access. An exact record always wins. A
    /// direct element selector (`…[i]` or `…[y, x]`) without its own record
    /// inherits the record of a declared curve or map it addresses, so an
    /// element write keeps that characteristic's conversion and limits. The
    /// characteristic may be declared on the direct parent selector or on
    /// aliases of it; differing declarations are ambiguous and refused.
    pub fn effective_metadata(
        &self,
        symbol: &SymbolRef,
    ) -> Result<Option<&Semantic>, AmbiguousMetadata> {
        if let Some(exact) = self.metadata.get(symbol) {
            return Ok(Some(exact));
        }
        let SymbolRef::Direct { selector } = symbol else {
            return Ok(None);
        };
        let Some((Step::Element { .. }, parent_steps)) = selector.steps.split_last() else {
            return Ok(None);
        };
        let parent = SymbolKey {
            steps: parent_steps.to_vec(),
            ..selector.clone()
        };
        let direct = SymbolRef::Direct {
            selector: parent.clone(),
        };
        let aliases = self
            .aliases
            .iter()
            .filter(|(_, alias)| alias.selector == parent)
            .map(|(id, _)| SymbolRef::Alias { id: id.clone() });
        let mut found: Option<&Semantic> = None;
        for candidate in std::iter::once(direct).chain(aliases) {
            let Some(semantic) = self.metadata.get(&candidate) else {
                continue;
            };
            if semantic.metadata.characteristic.is_none() {
                continue;
            }
            match found {
                Some(previous) if previous.metadata != semantic.metadata => {
                    return Err(AmbiguousMetadata);
                }
                Some(_) => {}
                None => found = Some(semantic),
            }
        }
        Ok(found)
    }

    /// Direct selector of one value of a characteristic: the symbol's
    /// selector (an alias is expanded) followed by one element step with the
    /// given DWARF ordinals. Nothing is resolved here.
    pub fn element(&self, symbol: &SymbolRef, ordinals: Vec<u64>) -> Option<SymbolRef> {
        let mut selector = match symbol {
            SymbolRef::Direct { selector } => selector.clone(),
            SymbolRef::Alias { id } => self.alias(id)?.selector.clone(),
        };
        selector.steps.push(Step::Element { ordinals });
        let element = SymbolRef::Direct { selector };
        element.is_valid().then_some(element)
    }

    /// Resolves anew against this artifact; no prior-build address is reused.
    pub fn resolve<'catalog, 'elf>(
        &self,
        catalog: &'catalog Catalog<'elf>,
        symbol: &SymbolRef,
    ) -> Result<Resolved<'catalog, 'elf>, ResolutionError> {
        match symbol {
            SymbolRef::Alias { id } => {
                let alias = self.alias(id).ok_or(ResolutionError::MissingAlias)?;
                let resolved = resolve(catalog, &alias.selector)?;
                if alias.expected.as_ref().is_some_and(|expected| {
                    resolved.byte_size != expected.byte_size
                        || expected.encoding.is_some_and(|value| {
                            resolved.ty.kind != Kind::BaseType
                                || resolved.ty.encoding != Fact::Value(value)
                        })
                }) {
                    return Err(ResolutionError::ExpectedTypeMismatch);
                }
                Ok(resolved)
            }
            SymbolRef::Direct { selector } => resolve(catalog, selector),
        }
    }
}

fn check_version(source: &str, version: u32) -> Result<(), LoadError> {
    if version != 1 {
        return Err(error(source, None, ErrorKind::UnsupportedVersion(version)));
    }
    Ok(())
}

fn consume(source: &str, remaining: &mut usize, entries: usize) -> Result<(), LoadError> {
    *remaining = remaining
        .checked_sub(entries)
        .ok_or_else(|| error(source, None, ErrorKind::LimitExceeded))?;
    Ok(())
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
    pub(crate) const fn selected_type(&self) -> DieId {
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
    resolve_root(catalog, root, &selector.steps)
}

/// Resolve an already uniquely identified variable from the same catalog.
/// Callers must establish identity and reject duplicates before using this.
pub(crate) fn resolve_root<'catalog, 'elf>(
    catalog: &'catalog Catalog<'elf>,
    root: &'catalog Node<'elf>,
    steps: &[Step],
) -> Result<Resolved<'catalog, 'elf>, ResolutionError> {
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
    let mut id = reference(root)?;
    let mut read_only = const_qualified(catalog, id)?;
    let root_size = catalog.type_byte_size(id)?;
    if !base
        .checked_add(root_size - 1)
        .is_some_and(|end| end <= max_address)
    {
        return Err(ResolutionError::AddressOverflow);
    }
    let mut offset = 0u64;
    let mut size = root_size;
    for step in steps {
        let (next, relative, next_size) = match step {
            Step::Member { name } => {
                let layout = catalog.member_layout(id, name.as_bytes())?;
                (layout.type_id, layout.byte_offset, layout.byte_size)
            }
            Step::Element { ordinals } => {
                let layout = catalog.array_element_layout(id, ordinals)?;
                (layout.type_id, layout.byte_offset, layout.byte_size)
            }
        };
        if !relative
            .checked_add(next_size)
            .is_some_and(|end| end <= size)
        {
            return Err(ResolutionError::AddressOverflow);
        }
        offset = offset
            .checked_add(relative)
            .ok_or(ResolutionError::AddressOverflow)?;
        id = next;
        read_only |= const_qualified(catalog, id)?;
        size = next_size;
    }
    let ty = catalog.underlying_type(id)?;
    Ok(Resolved {
        root,
        ty,
        selected_type: id,
        address: base
            .checked_add(offset)
            .ok_or(ResolutionError::AddressOverflow)?,
        byte_size: size,
        byte_order: catalog.byte_order(),
        read_only,
    })
}
