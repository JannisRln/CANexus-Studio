//! Read-only CiA 306-style EDS/DCF text import and explicit PDO compilation.
//!
//! The input resource and node identity are supplied by the caller. No file
//! mentioned in the resource is opened, no live configuration is inferred,
//! and no device writes are performed.

use super::{
    dictionary::{Access, Address, DataType, Dictionary, Entry, PdoAccess, Value, ValueError},
    pdo::{Kind, Mapping, MappingError, Number, Route},
    NodeId,
};
use crate::{
    can::CanId,
    event::ChannelId,
    project_path::{ProjectPathContext, ProjectPathError},
    SourceId,
};
use std::{collections::BTreeMap, io::Read, path::PathBuf};

/// Resource kind is explicit; a DCF's configured values override defaults.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    /// Electronic Data Sheet, describing device defaults.
    Eds,
    /// Device Configuration File, describing a particular configuration.
    Dcf,
}

/// Limits enforced before expanding or storing object descriptions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
    /// Maximum UTF-8 input bytes.
    pub bytes: usize,
    /// Maximum INI sections.
    pub sections: usize,
    /// Maximum key/value pairs.
    pub properties: usize,
    /// Maximum expanded scalar or unsupported leaf objects.
    pub objects: usize,
    /// Maximum total UTF-8 bytes retained in expanded object metadata.
    pub expanded_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 4 * 1024 * 1024,
            sections: 32_768,
            properties: 262_144,
            objects: 32_768,
            expanded_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Failure category with a source line where one exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Problem {
    /// Input or expansion limit exceeded.
    Limit,
    /// Text is not UTF-8 or contains an embedded NUL.
    Encoding,
    /// Invalid INI syntax or property outside a section.
    Syntax,
    /// Case-insensitive duplicate section or key.
    Duplicate,
    /// Missing required object property.
    Missing,
    /// Malformed value or out-of-range numeric field.
    InvalidValue,
    /// Inconsistent object/subobject definition.
    InvalidObject,
    /// Selected profile cannot expand this representation.
    Unsupported,
    /// Object value lies outside the declared limits.
    OutOfRange,
    /// Lower limit exceeds upper limit.
    InvertedLimits,
    /// Inconsistent object list or compact override count.
    InvalidList,
    /// Commissioned node does not match the caller's node.
    NodeMismatch,
    /// A PDO value is not available in the selected description.
    MissingPdoValue(Address),
    /// A PDO communication/mapping value is invalid.
    InvalidPdoValue(Address),
    /// Compiled PDO mapping is invalid.
    Mapping(MappingError),
}

/// Located diagnostic; line zero indicates a missing source field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Error {
    /// One-based source line, or zero for an absent field.
    pub line: usize,
    /// Failure category.
    pub problem: Problem,
}

fn error(line: usize, problem: Problem) -> Error {
    Error { line, problem }
}

/// Resource reading is explicitly separated from path authorization.
#[derive(Debug)]
pub enum ReadError {
    /// I/O error from the caller-authorized reader.
    Io(std::io::Error),
    /// Invalid or oversized device description.
    Parse(Error),
}

/// Resolves a literal resource against the opened project file's directory.
///
/// This does not open files or establish filesystem containment/authorization.
pub fn resolve_resource(
    project: &ProjectPathContext,
    reference: &str,
) -> Result<PathBuf, ProjectPathError> {
    project.resolve_literal(reference)
}

/// Original property value and source location.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Property {
    /// Uninterpreted trimmed value.
    pub value: String,
    /// One-based source line.
    pub line: usize,
}

/// INI section retaining even properties not interpreted by this profile.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Section {
    /// Section header line.
    pub line: usize,
    properties: BTreeMap<String, Property>,
}

impl Section {
    /// Case-insensitive key lookup.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Property> {
        self.properties.get(&key.to_ascii_lowercase())
    }

    /// All properties in normalized key order.
    pub fn properties(&self) -> impl Iterator<Item = (&str, &Property)> {
        self.properties
            .iter()
            .map(|(key, value)| (key.as_str(), value))
    }
}

fn number(text: &str) -> Option<u64> {
    let text = text.trim();
    // `from_str_radix` and `parse` accept a leading sign; CiA 306 digits never
    // carry one, so reject it here (callers handle signs explicitly).
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    if digits.starts_with(['+', '-']) {
        return None;
    }
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).ok()
    } else if text.len() > 1 && text.starts_with('0') {
        u64::from_str_radix(text, 8).ok()
    } else {
        text.parse().ok()
    }
}

fn integer(text: &str, node: Option<NodeId>) -> Option<i128> {
    let text = text.trim();
    if text.starts_with('$') {
        let mut terms = text.split('+');
        if !terms.next()?.trim().eq_ignore_ascii_case("$NODEID") {
            return None;
        }
        let mut sum = i128::from(node?.get());
        for term in terms {
            sum = sum.checked_add(i128::from(number(term)?))?;
        }
        Some(sum)
    } else if let Some(rest) = text.strip_prefix('-') {
        Some(-i128::from(number(rest)?))
    } else {
        Some(i128::from(number(text.strip_prefix('+').unwrap_or(text))?))
    }
}

fn unsigned(property: &Property) -> Result<u64, Error> {
    number(&property.value).ok_or_else(|| error(property.line, Problem::InvalidValue))
}

fn required<'a>(section: &'a Section, key: &str) -> Result<&'a Property, Error> {
    section
        .get(key)
        .ok_or_else(|| error(section.line, Problem::Missing))
}

fn property_number(section: &Section, key: &str, fallback: u64) -> Result<u64, Error> {
    section
        .get(key)
        .map(unsigned)
        .transpose()
        .map(|v| v.unwrap_or(fallback))
}

fn parse_sections(text: &str, limits: Limits) -> Result<BTreeMap<String, Section>, Error> {
    let mut sections = BTreeMap::new();
    let mut current: Option<String> = None;
    let mut properties = 0;
    for (index, original) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = index + 1;
        let text = original.trim();
        if text.is_empty() || text.starts_with(';') {
            continue;
        }
        if let Some(name) = text.strip_prefix('[') {
            let name = name
                .strip_suffix(']')
                .ok_or_else(|| error(line, Problem::Syntax))?;
            if name.trim().is_empty() || name.contains(['[', ']']) {
                return Err(error(line, Problem::Syntax));
            }
            if sections.len() >= limits.sections {
                return Err(error(line, Problem::Limit));
            }
            let name = name.trim().to_ascii_lowercase();
            match sections.entry(name.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(Section {
                        line,
                        properties: BTreeMap::new(),
                    });
                    current = Some(name);
                }
                std::collections::btree_map::Entry::Occupied(_) => {
                    return Err(error(line, Problem::Duplicate));
                }
            }
        } else {
            let section = current
                .as_ref()
                .and_then(|name| sections.get_mut(name))
                .ok_or_else(|| error(line, Problem::Syntax))?;
            let (key, value) = text
                .split_once('=')
                .ok_or_else(|| error(line, Problem::Syntax))?;
            let key = key.trim();
            if key.is_empty() {
                return Err(error(line, Problem::Syntax));
            }
            if properties >= limits.properties {
                return Err(error(line, Problem::Limit));
            }
            properties += 1;
            let property = Property {
                value: value.trim().to_owned(),
                line,
            };
            if section
                .properties
                .insert(key.to_ascii_lowercase(), property)
                .is_some()
            {
                return Err(error(line, Problem::Duplicate));
            }
        }
    }
    Ok(sections)
}

fn index_name(name: &str) -> Option<u16> {
    if name.len() == 4 && name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        u16::from_str_radix(name, 16).ok()
    } else {
        None
    }
}

fn sub_name(name: &str) -> Option<Address> {
    let (index, sub) = name.split_once("sub")?;
    if sub.is_empty() || sub.len() > 2 || !sub.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(Address::new(
        index_name(index)?,
        u8::from_str_radix(sub, 16).ok()?,
    ))
}

fn access(property: &Property) -> Result<(Access, PdoAccess), Error> {
    match property.value.to_ascii_lowercase().as_str() {
        "ro" => Ok((Access::ReadOnly, PdoAccess::Transmit)),
        "wo" => Ok((Access::WriteOnly, PdoAccess::Receive)),
        "rw" => Ok((Access::ReadWrite, PdoAccess::Both)),
        "rwr" => Ok((Access::ReadWrite, PdoAccess::Transmit)),
        "rww" => Ok((Access::ReadWrite, PdoAccess::Receive)),
        "const" => Ok((Access::Constant, PdoAccess::Transmit)),
        _ => Err(error(property.line, Problem::InvalidValue)),
    }
}

/// Imported leaf metadata, including unsupported data type codes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Object {
    /// Exact Object Dictionary address.
    pub address: Address,
    /// Parameter name (or compact name override).
    pub name: String,
    /// Header line of the defining section.
    pub line: usize,
    /// Original CANopen datatype number.
    pub type_code: u16,
    /// Descriptive access.
    pub access: Access,
    /// Directional PDO eligibility.
    pub pdo: PdoAccess,
    /// Factory default expression, if specified.
    pub default: Option<Property>,
    /// Configured DCF expression, if specified.
    pub parameter: Option<Property>,
    /// Lower limit expression, if specified.
    pub low_limit: Option<Property>,
    /// Upper limit expression, if specified.
    pub high_limit: Option<Property>,
}

impl Object {
    /// Returns supported scalar metadata, without guessing unsupported types.
    #[must_use]
    pub fn entry(&self) -> Option<Entry> {
        Some(Entry {
            address: self.address,
            data_type: DataType::from_code(self.type_code)?,
            access: self.access,
            pdo: self.pdo,
        })
    }

    /// Effective expression for the requested resource kind.
    #[must_use]
    pub fn effective(&self, format: Format) -> Option<&Property> {
        match format {
            Format::Eds => self.default.as_ref(),
            Format::Dcf => self.parameter.as_ref().or(self.default.as_ref()),
        }
    }

    /// Evaluates a property as a supported scalar; no truncation or substitution
    /// occurs without an explicit valid node. Unsupported types stay raw.
    pub fn evaluate(&self, property: &Property, node: Option<NodeId>) -> Result<Value, Error> {
        let data_type = DataType::from_code(self.type_code)
            .ok_or_else(|| error(property.line, Problem::Unsupported))?;
        let invalid = || error(property.line, Problem::InvalidValue);
        let value = match data_type {
            DataType::Real32 => {
                let value: f32 = property.value.parse().map_err(|_| invalid())?;
                if !value.is_finite() {
                    return Err(invalid());
                }
                Value::Real32Bits(value.to_bits())
            }
            DataType::Real64 => {
                let value: f64 = property.value.parse().map_err(|_| invalid())?;
                if !value.is_finite() {
                    return Err(invalid());
                }
                Value::Real64Bits(value.to_bits())
            }
            DataType::Boolean => match integer(&property.value, node).ok_or_else(invalid)? {
                0 => Value::Boolean(false),
                1 => Value::Boolean(true),
                _ => return Err(invalid()),
            },
            DataType::Unsigned(_) => Value::Unsigned(
                u64::try_from(integer(&property.value, node).ok_or_else(invalid)?)
                    .map_err(|_| invalid())?,
            ),
            DataType::Signed(width) => {
                let raw = integer(&property.value, node).ok_or_else(invalid)?;
                let text = property.value.trim();
                let signed = if text.starts_with("0x") || text.starts_with("0X") {
                    let bits = u64::try_from(raw).map_err(|_| invalid())?;
                    let shift = 64 - width.bits();
                    if (bits << shift) >> shift != bits {
                        return Err(invalid());
                    }
                    ((bits << shift) as i64) >> shift
                } else {
                    i64::try_from(raw).map_err(|_| invalid())?
                };
                Value::Signed(signed)
            }
        };
        data_type.encode(value).map_err(|_: ValueError| invalid())?;
        Ok(value)
    }

    /// Evaluates a scalar expression and enforces the declared inclusive limits.
    ///
    /// An invalid or inverted limit is a failure, never an omitted constraint.
    /// The caller still owns SDO access and live transmission authorization.
    pub fn checked_value(&self, property: &Property, node: Option<NodeId>) -> Result<Value, Error> {
        use std::cmp::Ordering::{Greater, Less};

        let value = self.evaluate(property, node)?;
        let low = self
            .low_limit
            .as_ref()
            .map(|p| self.evaluate(p, node))
            .transpose()?;
        let high = self
            .high_limit
            .as_ref()
            .map(|p| self.evaluate(p, node))
            .transpose()?;
        if let (Some(low), Some(high)) = (low, high) {
            if compare_values(low, high) == Some(Greater) {
                return Err(error(
                    self.high_limit.as_ref().map_or(self.line, |p| p.line),
                    Problem::InvertedLimits,
                ));
            }
        }
        if low.is_some_and(|low| compare_values(value, low) == Some(Less))
            || high.is_some_and(|high| compare_values(value, high) == Some(Greater))
        {
            return Err(error(property.line, Problem::OutOfRange));
        }
        Ok(value)
    }

    /// Evaluates the selected value, preserving absence versus invalid data.
    pub fn value(&self, format: Format, node: Option<NodeId>) -> Result<Option<Value>, Error> {
        self.effective(format)
            .map(|p| self.evaluate(p, node))
            .transpose()
    }
}

fn leaf(address: Address, section: &Section) -> Result<Object, Error> {
    let type_code = match section.get("DataType") {
        Some(property) => u16::try_from(unsigned(property)?)
            .map_err(|_| error(property.line, Problem::InvalidValue))?,
        None if property_number(section, "ObjectType", 7)? == 2 => 0x0f,
        None => return Err(error(section.line, Problem::Missing)),
    };
    let (access, eligibility) = access(required(section, "AccessType")?)?;
    let pdo = match property_number(section, "PDOMapping", 0)? {
        0 => PdoAccess::None,
        1 => eligibility,
        _ => return Err(error(section.line, Problem::InvalidValue)),
    };
    Ok(Object {
        address,
        name: required(section, "ParameterName")?.value.clone(),
        line: section.line,
        type_code,
        access,
        pdo,
        default: section.get("DefaultValue").cloned(),
        parameter: section.get("ParameterValue").cloned(),
        low_limit: section.get("LowLimit").cloned(),
        high_limit: section.get("HighLimit").cloned(),
    })
}

fn insert(
    objects: &mut BTreeMap<Address, Object>,
    object: Object,
    limits: Limits,
    expanded_bytes: &mut usize,
) -> Result<(), Error> {
    let line = object.line;
    let bytes = [
        object.default.as_ref(),
        object.parameter.as_ref(),
        object.low_limit.as_ref(),
        object.high_limit.as_ref(),
    ]
    .into_iter()
    .flatten()
    .fold(object.name.len(), |sum, property| {
        sum.saturating_add(property.value.len())
    });
    if objects.len() >= limits.objects
        || bytes > limits.expanded_bytes.saturating_sub(*expanded_bytes)
    {
        return Err(error(line, Problem::Limit));
    }
    *expanded_bytes += bytes;
    if objects.insert(object.address, object).is_some() {
        return Err(error(line, Problem::Duplicate));
    }
    Ok(())
}

fn compact_count(section: &Section) -> Result<u8, Error> {
    let count = property_number(section, "CompactSubObj", 0)?;
    u8::try_from(count).map_err(|_| error(section.line, Problem::InvalidValue))
}

fn compact_overrides(
    section: Option<&Section>,
    count: u8,
) -> Result<BTreeMap<u8, &Property>, Error> {
    let mut entries = BTreeMap::new();
    let Some(section) = section else {
        return Ok(entries);
    };
    for (key, property) in section.properties() {
        if key == "nrofentries" {
            continue;
        }
        let sub = key
            .parse::<u8>()
            .map_err(|_| error(property.line, Problem::InvalidList))?;
        if sub == 0 || sub > count || entries.insert(sub, property).is_some() {
            return Err(error(property.line, Problem::InvalidList));
        }
    }
    if property_number(section, "NrOfEntries", entries.len() as u64)? != entries.len() as u64 {
        return Err(error(section.line, Problem::InvalidList));
    }
    Ok(entries)
}

fn expand_compact(
    index: u16,
    section: &Section,
    sections: &BTreeMap<String, Section>,
    objects: &mut BTreeMap<Address, Object>,
    limits: Limits,
    count: u8,
    expanded_bytes: &mut usize,
) -> Result<(), Error> {
    let base = leaf(Address::new(index, 1), section)?;
    let names = compact_overrides(sections.get(&format!("{index:04x}name")), count)?;
    let values = compact_overrides(sections.get(&format!("{index:04x}value")), count)?;
    let count_value = Property {
        value: count.to_string(),
        line: section.line,
    };
    insert(
        objects,
        Object {
            address: Address::new(index, 0),
            name: section
                .get("CompactSub0Name")
                .map_or_else(|| "Number of entries".to_owned(), |p| p.value.clone()),
            line: section.line,
            type_code: 5,
            access: Access::ReadOnly,
            pdo: PdoAccess::None,
            default: Some(count_value),
            parameter: None,
            low_limit: None,
            high_limit: None,
        },
        limits,
        expanded_bytes,
    )?;
    for sub in 1..=count {
        let mut object = base.clone();
        object.address.subindex = sub;
        object.name = names
            .get(&sub)
            .map_or_else(|| format!("{}_{sub:x}", base.name), |p| p.value.clone());
        if let Some(value) = values.get(&sub) {
            object.parameter = Some((*value).clone());
        }
        insert(objects, object, limits, expanded_bytes)?;
    }
    Ok(())
}

/// A semantic validation diagnostic. Unsupported data types are reported,
/// not interpreted as valid scalar values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Diagnostic {
    /// Object address when applicable.
    pub address: Option<Address>,
    /// Located problem.
    pub error: Error,
}

fn compare_values(left: Value, right: Value) -> Option<std::cmp::Ordering> {
    match (left, right) {
        (Value::Boolean(a), Value::Boolean(b)) => Some(a.cmp(&b)),
        (Value::Signed(a), Value::Signed(b)) => Some(a.cmp(&b)),
        (Value::Unsigned(a), Value::Unsigned(b)) => Some(a.cmp(&b)),
        (Value::Real32Bits(a), Value::Real32Bits(b)) => {
            f32::from_bits(a).partial_cmp(&f32::from_bits(b))
        }
        (Value::Real64Bits(a), Value::Real64Bits(b)) => {
            f64::from_bits(a).partial_cmp(&f64::from_bits(b))
        }
        _ => None,
    }
}

/// Imported device description; unknown sections and unsupported leaf types
/// remain available for inspection rather than being silently reinterpreted.
pub struct Description {
    format: Format,
    node: Option<NodeId>,
    sections: BTreeMap<String, Section>,
    objects: BTreeMap<Address, Object>,
    dictionary: Dictionary,
}

impl Description {
    /// Reads at most the configured byte limit plus one detection byte.
    ///
    /// The caller opens the resource after applying its access policy.
    pub fn read(
        reader: impl Read,
        format: Format,
        node: Option<NodeId>,
        limits: Limits,
    ) -> Result<Self, ReadError> {
        let mut bytes = Vec::new();
        let limit = u64::try_from(limits.bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        reader
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(ReadError::Io)?;
        Self::parse(&bytes, format, node, limits).map_err(ReadError::Parse)
    }

    /// Parses explicit VAR, ARRAY, RECORD and compact ARRAY descriptions.
    ///
    /// Text must be UTF-8 (ASCII is a subset); non-UTF-8 inputs need explicit
    /// transcoding by the resource owner. Unknown sections are preserved.
    pub fn parse(
        bytes: &[u8],
        format: Format,
        selected_node: Option<NodeId>,
        limits: Limits,
    ) -> Result<Self, Error> {
        if bytes.len() > limits.bytes {
            return Err(error(0, Problem::Limit));
        }
        let text = std::str::from_utf8(bytes).map_err(|_| error(0, Problem::Encoding))?;
        if text.contains('\0') {
            return Err(error(0, Problem::Encoding));
        }
        let sections = parse_sections(text, limits)?;
        let commissioned = if format == Format::Dcf {
            sections
                .get("devicecomissioning")
                .or_else(|| sections.get("devicecommissioning"))
                .and_then(|s| s.get("NodeID"))
                .map(|p| {
                    let raw = u8::try_from(unsigned(p)?)
                        .map_err(|_| error(p.line, Problem::InvalidValue))?;
                    NodeId::new(raw).ok_or_else(|| error(p.line, Problem::InvalidValue))
                })
                .transpose()?
        } else {
            None
        };
        if let (Some(a), Some(b)) = (commissioned, selected_node) {
            if a != b {
                return Err(error(0, Problem::NodeMismatch));
            }
        }
        let node = selected_node.or(commissioned);
        let mut objects = BTreeMap::new();
        let mut expanded_bytes = 0;
        for (name, section) in &sections {
            if let Some(index) = index_name(name) {
                if index == 0 {
                    return Err(error(section.line, Problem::InvalidObject));
                }
                let object_type = property_number(section, "ObjectType", 7)?;
                let compact = compact_count(section)?;
                match object_type {
                    7 if compact == 0 => insert(
                        &mut objects,
                        leaf(Address::new(index, 0), section)?,
                        limits,
                        &mut expanded_bytes,
                    )?,
                    8 if compact > 0 => expand_compact(
                        index,
                        section,
                        &sections,
                        &mut objects,
                        limits,
                        compact,
                        &mut expanded_bytes,
                    )?,
                    8 | 9 if compact == 0 => {}
                    // DOMAIN metadata is preserved without inventing a scalar.
                    2 if compact == 0 => insert(
                        &mut objects,
                        leaf(Address::new(index, 0), section)?,
                        limits,
                        &mut expanded_bytes,
                    )?,
                    _ => return Err(error(section.line, Problem::Unsupported)),
                }
            } else if let Some(address) = sub_name(name) {
                let parent_name = format!("{:04x}", address.index);
                let parent = sections
                    .get(&parent_name)
                    .ok_or_else(|| error(section.line, Problem::InvalidObject))?;
                if !matches!(property_number(parent, "ObjectType", 7)?, 8 | 9)
                    || compact_count(parent)? != 0
                    || property_number(section, "ObjectType", 7)? != 7
                {
                    return Err(error(section.line, Problem::InvalidObject));
                }
                insert(
                    &mut objects,
                    leaf(address, section)?,
                    limits,
                    &mut expanded_bytes,
                )?;
            }
        }
        for (name, section) in &sections {
            if let Some(index) = index_name(name) {
                if matches!(property_number(section, "ObjectType", 7)?, 8 | 9)
                    && compact_count(section)? == 0
                {
                    let count = objects
                        .range(Address::new(index, 0)..=Address::new(index, 255))
                        .count();
                    if count == 0
                        || !objects.contains_key(&Address::new(index, 0))
                        || section
                            .get("SubNumber")
                            .map(unsigned)
                            .transpose()?
                            .is_some_and(|declared| declared != count as u64)
                    {
                        return Err(error(section.line, Problem::InvalidObject));
                    }
                }
            }
        }
        let entries = objects.values().filter_map(Object::entry).collect();
        let dictionary = Dictionary::new(entries, limits.objects)
            .map_err(|_| error(0, Problem::InvalidObject))?;
        Ok(Self {
            format,
            node,
            sections,
            objects,
            dictionary,
        })
    }

    /// Selected resource kind.
    #[must_use]
    pub const fn format(&self) -> Format {
        self.format
    }

    /// Configured node, if available.
    #[must_use]
    pub const fn node(&self) -> Option<NodeId> {
        self.node
    }

    /// Looks up a raw section case-insensitively.
    #[must_use]
    pub fn section(&self, name: &str) -> Option<&Section> {
        self.sections.get(&name.to_ascii_lowercase())
    }

    /// Exact object lookup, including unsupported leaf types.
    #[must_use]
    pub fn object(&self, address: Address) -> Option<&Object> {
        self.objects.get(&address)
    }

    /// All imported leaves in stable index/subindex order.
    pub fn objects(&self) -> impl Iterator<Item = &Object> {
        self.objects.values()
    }

    /// Supported immutable scalar dictionary.
    #[must_use]
    pub const fn dictionary(&self) -> &Dictionary {
        &self.dictionary
    }

    /// Resolves the selected value for one object.
    pub fn value(&self, address: Address) -> Result<Option<Value>, Error> {
        self.object(address)
            .map(|o| o.value(self.format, self.node))
            .transpose()
            .map(Option::flatten)
    }

    /// Validates all supported scalar defaults, configured values and limits,
    /// plus explicitly supplied object lists. Unsupported leaf types remain
    /// visible and produce diagnostics instead of being silently dropped.
    ///
    /// This is a semantic check of the selected profile, not full CiA
    /// conformance. Missing lists are permitted; a node is required to
    /// evaluate a node-dependent expression.
    pub fn validate(&self) -> Vec<Diagnostic> {
        use std::cmp::Ordering::{Greater, Less};
        let mut diagnostics = Vec::new();
        for object in self.objects() {
            let mut report = |error| {
                diagnostics.push(Diagnostic {
                    address: Some(object.address),
                    error,
                });
            };
            if object.entry().is_none() {
                report(error(object.line, Problem::Unsupported));
                continue;
            }
            let mut evaluate = |property: Option<&Property>| {
                property.and_then(|property| match object.evaluate(property, self.node) {
                    Ok(value) => Some((property.line, value)),
                    Err(error) => {
                        report(error);
                        None
                    }
                })
            };
            let low = evaluate(object.low_limit.as_ref());
            let high = evaluate(object.high_limit.as_ref());
            let default = evaluate(object.default.as_ref());
            let parameter = evaluate(object.parameter.as_ref());
            if let (Some((_, low)), Some((line, high))) = (low, high) {
                if compare_values(low, high) == Some(Greater) {
                    report(error(line, Problem::InvertedLimits));
                    continue;
                }
            }
            for (line, value) in [default, parameter].into_iter().flatten() {
                if low.is_some_and(|(_, low)| compare_values(value, low) == Some(Less))
                    || high.is_some_and(|(_, high)| compare_values(value, high) == Some(Greater))
                {
                    report(error(line, Problem::OutOfRange));
                }
            }
        }
        let mut listed = std::collections::BTreeSet::new();
        for name in ["mandatoryobjects", "optionalobjects", "manufacturerobjects"] {
            let Some(section) = self.section(name) else {
                continue;
            };
            let mut positions = std::collections::BTreeSet::new();
            for (key, property) in section.properties() {
                if key == "supportedobjects" {
                    continue;
                }
                let index = unsigned(property).ok().and_then(|v| u16::try_from(v).ok());
                let position = key.parse::<usize>().ok();
                let valid = position.is_some_and(|v| v != 0 && positions.insert(v))
                    && index.is_some_and(|v| {
                        listed.insert(v) && self.sections.contains_key(&format!("{v:04x}"))
                    });
                if !valid {
                    diagnostics.push(Diagnostic {
                        address: index.map(|index| Address::new(index, 0)),
                        error: error(property.line, Problem::InvalidList),
                    });
                }
            }
            let count = section
                .get("SupportedObjects")
                .and_then(|p| unsigned(p).ok());
            if count != Some(positions.len() as u64)
                || positions.iter().copied().ne(1..=positions.len())
            {
                diagnostics.push(Diagnostic {
                    address: None,
                    error: error(section.line, Problem::InvalidList),
                });
            }
        }
        diagnostics
    }

    fn pdo_unsigned(&self, address: Address, expected_type: u16) -> Result<u64, Error> {
        let object = self
            .object(address)
            .ok_or_else(|| error(0, Problem::MissingPdoValue(address)))?;
        if object.type_code != expected_type {
            return Err(error(object.line, Problem::InvalidPdoValue(address)));
        }
        match object.value(self.format, self.node)? {
            Some(Value::Unsigned(value)) => Ok(value),
            None => Err(error(object.line, Problem::MissingPdoValue(address))),
            _ => Err(error(object.line, Problem::InvalidPdoValue(address))),
        }
    }

    /// Compiles one explicitly described PDO. Disabled PDOs and zero-count
    /// maps are not active decoders; missing or invalid values are errors.
    /// EDS defaults are not evidence of live ECU configuration.
    pub fn compile_pdo(
        &self,
        source: SourceId,
        channel: ChannelId,
        kind: Kind,
        number: Number,
        revision: u64,
    ) -> Result<Option<Mapping>, Error> {
        let node = self.node.ok_or_else(|| error(0, Problem::Missing))?;
        let map_index = number.mapping_index(kind);
        let comm = Address::new(map_index - 0x200, 1);
        let compact = self
            .section("DeviceInfo")
            .map(|s| property_number(s, "CompactPDO", 0))
            .transpose()?
            .unwrap_or(0);
        if compact != 0 && self.object(comm).is_none() {
            return Err(error(0, Problem::Unsupported));
        }
        let cob_id = self.pdo_unsigned(comm, 7)? as u32;
        if cob_id & 0x8000_0000 != 0 {
            return Ok(None);
        }
        let raw_id = cob_id & 0x1fff_ffff;
        let id = if cob_id & 0x2000_0000 != 0 {
            CanId::extended(raw_id)
        } else if raw_id <= 0x7ff {
            CanId::standard(raw_id as u16)
        } else {
            None
        }
        .ok_or_else(|| {
            error(
                self.object(comm).map_or(0, |o| o.line),
                Problem::InvalidPdoValue(comm),
            )
        })?;
        let count_address = Address::new(map_index, 0);
        let count = self.pdo_unsigned(count_address, 5)?;
        if count == 0 {
            return Ok(None);
        }
        if count > 64 {
            return Err(error(
                self.object(count_address).map_or(0, |o| o.line),
                Problem::Mapping(MappingError::TooManyEntries),
            ));
        }
        let mut words = [0; 64];
        for sub in 1..=count as u8 {
            words[usize::from(sub - 1)] =
                self.pdo_unsigned(Address::new(map_index, sub), 7)? as u32;
        }
        let route = Route {
            source,
            channel,
            node,
            kind,
            number,
            id,
            enabled: true,
        };
        // Granularity zero means mapping is not configurable, not that an
        // explicitly described static layout is undecodable.
        let granularity = self
            .section("DeviceInfo")
            .map(|s| property_number(s, "Granularity", 8))
            .transpose()?
            .unwrap_or(8);
        let granularity = if granularity == 0 { 1 } else { granularity };
        let granularity = u8::try_from(granularity)
            .map_err(|_| error(0, Problem::Mapping(MappingError::InvalidGranularity)))?;
        Mapping::compile_with_granularity(
            route,
            revision,
            &self.dictionary,
            &words[..count as usize],
            granularity,
        )
        .map(Some)
        .map_err(|problem| {
            error(
                self.object(count_address).map_or(0, |o| o.line),
                Problem::Mapping(problem),
            )
        })
    }
}

#[cfg(test)]
mod number_tests {
    //! Pins the CiA 306 number notation: `0x` prefix is hexadecimal, a
    //! leading zero on a multi-digit value is octal, everything else is
    //! decimal. Invalid octal digits are rejected rather than reinterpreted.

    use super::{integer, number};
    use crate::canopen::NodeId;

    #[test]
    fn decimal_hex_and_single_zero() {
        assert_eq!(number("0"), Some(0));
        assert_eq!(number("10"), Some(10));
        assert_eq!(number("0x1F"), Some(31));
        assert_eq!(number("0X1f"), Some(31));
        assert_eq!(number("  42  "), Some(42));
    }

    #[test]
    fn leading_zero_is_octal() {
        assert_eq!(number("010"), Some(8));
        assert_eq!(number("0777"), Some(511));
        assert_eq!(number("00"), Some(0));
    }

    #[test]
    fn invalid_octal_digits_are_rejected() {
        assert_eq!(number("08"), None);
        assert_eq!(number("0129"), None);
    }

    #[test]
    fn sign_inside_digits_is_rejected() {
        assert_eq!(number("0x+1F"), None);
        assert_eq!(number("+5"), None);
        assert_eq!(integer("-+5", None), None);
        assert_eq!(integer("+010", None), Some(8));
        assert_eq!(integer("-0", None), Some(0));
    }

    #[test]
    fn node_id_expression_uses_octal_terms() {
        let node = NodeId::new(5);
        assert_eq!(integer("$NODEID+010", node), Some(13));
        assert_eq!(integer("$NODEID+0x10", node), Some(21));
        assert_eq!(integer("$NODEID+09", node), None);
        assert_eq!(integer("-010", None), Some(-8));
    }
}
