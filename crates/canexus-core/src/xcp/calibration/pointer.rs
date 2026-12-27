//! Pointer variables of a prepared ELF plan and the objects they point to.
//!
//! The ELF decides which types a pointer can lead to; preparing this sends
//! nothing. Reading the value of a pointer and reading the object behind it
//! are separate, explicit requests (REQ-ELF-007). A value read from the ECU
//! is never kept as an address: every request starts at the variable again,
//! checks each pointer on the way before the next read, and reads the
//! pointers once more after the object. If one of them changed meanwhile, the
//! object is not reported. Nothing is followed by itself and nothing is
//! written or added to a DAQ list (REQ-XCP-ELF-009).
//!
//! A pointer holds an address of the program, like the ELF, so the ECU's
//! configured address ranges translate it into an XCP address.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

use super::{
    CalibrationSession, Command, Compatibility, ElementMap, Error, IdentityEvidence, MappedScalar,
    PreparedDaq, RawValue, Session,
};
use crate::{
    dbc::import::DbcValueEntry,
    xcp::{
        dwarf::{is_declaration, Catalog, DieId, Fact, Kind, Node},
        metadata::{self, SymbolKey},
        scalar::{type_labels, Codec, ScalarType, Width},
        symbols, ByteOrder,
    },
};
use canexus_firmware_debug::types::{
    BitfieldLayout, IntegerValue, MemberStorage, TypeGraph, TypeShape,
};

/// Most pointers of one plan.
pub const MAX_POINTERS: usize = 16;
/// Most pointers followed after the variable itself.
pub const MAX_HOPS: usize = 16;
/// Most different types behind one pointer variable.
const MAX_OBJECTS: usize = 64;
/// Most values shown of one object.
pub const MAX_FIELDS: usize = 256;
/// Most values of all types behind one pointer variable.
const MAX_TOTAL_FIELDS: usize = 4_096;
/// Deepest nesting of structures and arrays inside one object.
const MAX_NESTING: usize = 16;
/// Most types and elements visited, also those without a value to show.
const MAX_VISITS: usize = 65_536;
/// Bounds of the symbol names an address is shown with.
const NAME_LIMITS: symbols::Limits = symbols::Limits {
    max_entries: 1_000_000,
    max_name_bytes: 4_096,
    max_total_name_bytes: 64 << 20,
};

/// One byte of target memory.
const BYTE: Codec = Codec::new(ScalarType::Unsigned(Width::One), ByteOrder::LittleEndian);

/// Why a variable cannot be read as a pointer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerError {
    /// Not found, ambiguous, or without a fixed address in the ELF.
    Unresolved,
    /// The variable is of another type.
    NotAPointer,
    /// A near, far or tagged pointer whose value is not a plain address.
    UnsupportedRepresentation,
    /// The pointer does not fit into one response, so it could be torn.
    TooLarge(u64),
    /// No configured address range covers the variable.
    NotMapped,
    /// More than [`MAX_POINTERS`] pointers.
    TooMany,
}

impl std::fmt::Display for PointerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unresolved => f.write_str(
                "The firmware has no unique variable with this name and a fixed address",
            ),
            Self::NotAPointer => f.write_str("This variable is not a pointer"),
            Self::UnsupportedRepresentation => {
                f.write_str("The firmware does not describe this pointer as a plain address")
            }
            Self::TooLarge(bytes) => write!(
                f,
                "{bytes}-byte pointers cannot be read in one piece on Classic CAN"
            ),
            Self::NotMapped => f.write_str("Outside the ECU's configured address ranges"),
            Self::TooMany => write!(f, "At most {MAX_POINTERS} pointers of one ECU are read"),
        }
    }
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
    /// More types than [`PreparedPointer`] keeps.
    Limit,
}

impl std::fmt::Display for Opaque {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Void => "void: the firmware does not say what is there",
            Self::Function => "a function, not data",
            Self::Incomplete => "a type the firmware only declares here",
            Self::Unsupported => "a type without a supported layout",
            Self::Limit => "one type too many behind this pointer",
        })
    }
}

/// What a pointer refers to by its declaration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pointee {
    /// Position in [`PreparedPointer::objects`].
    Object(usize),
    Opaque(Opaque),
}

/// Type of one value inside an object.
#[derive(Clone, Debug, PartialEq)]
pub enum Content {
    Value(Codec),
    Bits(BitfieldLayout),
    Pointer(Pointee),
    /// Listed but not read, with the reason.
    Unsupported(&'static str),
}

/// One value inside an object.
#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    /// Path from the object, such as `limits[2].max`; empty if the object
    /// itself is this value.
    pub path: String,
    pub type_name: String,
    pub content: Content,
    /// Enumerator names, ascending by raw value.
    pub labels: Arc<[DbcValueEntry]>,
    offset: u32,
    size: u32,
}

/// Layout of one type a pointer can lead to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ObjectType {
    pub name: String,
    pub byte_size: u64,
    /// Smallest alignment the firmware gives this type.
    pub alignment: u64,
    pub fields: Vec<Field>,
    /// Values beyond [`MAX_FIELDS`] are left out.
    pub truncated: bool,
    /// Offset and length of each read; no value is split between two.
    pieces: Vec<(u32, u8)>,
}

/// Names of functions and variables by address, for display only.
#[derive(Debug, Default)]
struct Names(Vec<(u64, u64, Box<str>)>);

impl Names {
    fn load(artifact: &[u8]) -> Self {
        let Ok(catalog) = symbols::Catalog::parse(artifact, NAME_LIMITS) else {
            return Self::default();
        };
        let mut names: Vec<_> = catalog
            .symbols()
            .iter()
            .filter(|symbol| {
                matches!(
                    symbol.kind,
                    symbols::SymbolKind::Object | symbols::SymbolKind::Function
                ) && symbol.section_index != 0
                    && symbol.value != 0
            })
            .map(|symbol| {
                let name = String::from_utf8_lossy(symbol.name).into();
                (symbol.value, symbol.size, name)
            })
            .collect();
        names.sort_unstable();
        Self(names)
    }

    fn at(&self, address: u64) -> Option<(&str, u64)> {
        let after = self.0.partition_point(|(start, ..)| *start <= address);
        let (start, size, name) = self.0[..after].last()?;
        let offset = address - start;
        (offset < (*size).max(1)).then_some((name, offset))
    }
}

/// One pointer variable and every type that can be reached through it. Like
/// [`PreparedDaq`] it grants no permission.
#[derive(Clone, Debug)]
pub struct PreparedPointer {
    root: MappedScalar,
    target: Pointee,
    type_name: String,
    objects: Vec<ObjectType>,
    /// Ranges of the ECU that may be read.
    ranges: Arc<[ElementMap]>,
    names: Arc<Names>,
}

/// What is wrong with the value of a pointer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerFault {
    Null,
    /// The firmware does not describe an object to read there.
    Opaque(Opaque),
    Misaligned(u64),
    /// No configured range covers the complete object.
    OutsideRanges,
    /// A pointer changed while the object was read; nothing of it is shown.
    Changed,
}

impl std::fmt::Display for PointerFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Null => f.write_str("Null: points to nothing"),
            Self::Opaque(opaque) => write!(f, "Points to {opaque}"),
            Self::Misaligned(alignment) => write!(
                f,
                "Invalid: not a multiple of {alignment}, which this type needs"
            ),
            Self::OutsideRanges => f.write_str("Outside the ECU's configured address ranges"),
            Self::Changed => f.write_str("The pointer changed during the read: read again"),
        }
    }
}

/// Result of one completed request.
#[derive(Clone, Debug, PartialEq)]
pub struct PointerResult {
    /// Values of the pointers on the way, the variable first. It ends at the
    /// first pointer that cannot be followed.
    pub values: Vec<u64>,
    /// Why the last of `values` does not lead to an object.
    pub fault: Option<PointerFault>,
    /// Values of the object in the order of [`ObjectType::fields`], if it was
    /// requested and read. `None` for a value that cannot be shown.
    pub object: Option<Vec<Option<RawValue>>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    /// Reading the pointers on the way.
    Walk,
    /// Reading this piece of the object.
    Object(usize),
    /// Reading the pointer of this level again.
    Verify(usize),
}

/// Progress of one request. It never outlives the request, so no address is
/// used again.
#[derive(Clone, Debug)]
pub struct PointerRead {
    /// Field of each object that is followed.
    path: Vec<u32>,
    object: bool,
    values: Vec<u64>,
    bytes: Vec<u8>,
    /// Why the way ends at the last of `values`.
    fault: Option<PointerFault>,
    stage: Stage,
}

/// Where and how many bytes to read next.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Span {
    /// First byte, or the complete pointer.
    at: MappedScalar,
    bytes: u8,
}

impl PreparedPointer {
    /// What the variable points to by its declaration.
    #[must_use]
    pub const fn target(&self) -> Pointee {
        self.target
    }

    #[must_use]
    pub fn type_name(&self) -> &str {
        &self.type_name
    }

    /// ECU address of the variable.
    #[must_use]
    pub const fn address(&self) -> u32 {
        self.root.address()
    }

    /// Bytes of an address on the target.
    #[must_use]
    pub const fn width(&self) -> usize {
        self.root.codec().kind().bytes()
    }

    #[must_use]
    pub fn objects(&self) -> &[ObjectType] {
        &self.objects
    }

    /// Declared target after following `path`, or `None` for an invalid path.
    #[must_use]
    pub fn follow(&self, path: &[u32]) -> Option<Pointee> {
        if path.len() > MAX_HOPS {
            return None;
        }
        path.iter().try_fold(self.target, |target, &field| {
            let field = self.object(target)?.fields.get(field as usize)?;
            match field.content {
                Content::Pointer(next) => Some(next),
                _ => None,
            }
        })
    }

    /// Layout behind a pointer, if the firmware describes one.
    #[must_use]
    pub fn object(&self, target: Pointee) -> Option<&ObjectType> {
        match target {
            Pointee::Object(index) => self.objects.get(index),
            Pointee::Opaque(_) => None,
        }
    }

    /// Function or variable at an address and the offset inside it.
    #[must_use]
    pub fn name_at(&self, address: u64) -> Option<(&str, u64)> {
        self.names.at(address)
    }

    /// Checks a pointer value against its declared target.
    pub fn check(&self, target: Pointee, value: u64) -> Result<(), PointerFault> {
        self.locate(target, value).map(|_| ())
    }

    fn locate(
        &self,
        target: Pointee,
        value: u64,
    ) -> Result<(&ObjectType, ElementMap), PointerFault> {
        if value == 0 {
            return Err(PointerFault::Null);
        }
        let object = match target {
            Pointee::Object(index) => self
                .objects
                .get(index)
                .ok_or(PointerFault::Opaque(Opaque::Unsupported))?,
            Pointee::Opaque(opaque) => return Err(PointerFault::Opaque(opaque)),
        };
        if !value.is_multiple_of(object.alignment.max(1)) {
            return Err(PointerFault::Misaligned(object.alignment));
        }
        // One range must hold the first and the last byte, so that every
        // address between them is a configured one.
        value
            .checked_add(object.byte_size.saturating_sub(1))
            .and_then(|last| {
                self.ranges
                    .iter()
                    .find(|range| range.map(value, BYTE).is_ok() && range.map(last, BYTE).is_ok())
            })
            .map(|range| (object, *range))
            .ok_or(PointerFault::OutsideRanges)
    }

    /// Starts one request: the value of the pointer at the end of `path`, or
    /// with `object` what it points to. `None` for an invalid path.
    #[must_use]
    pub fn begin(&self, path: &[u32], object: bool) -> Option<PointerRead> {
        self.follow(path)?;
        Some(PointerRead {
            path: path.to_vec(),
            object,
            values: Vec::with_capacity(path.len() + 1),
            bytes: Vec::new(),
            fault: None,
            stage: Stage::Walk,
        })
    }

    /// Place of the pointer of one level: the variable, or the followed field
    /// of the object the previous pointer refers to.
    fn pointer_at(&self, read: &PointerRead, level: usize) -> Result<Span, Error> {
        let bytes = self.width() as u8;
        let Some(previous) = level.checked_sub(1) else {
            return Ok(Span {
                at: self.root,
                bytes,
            });
        };
        let target = self
            .follow(&read.path[..previous])
            .ok_or(Error::ReadDenied)?;
        let value = *read.values.get(previous).ok_or(Error::ReadDenied)?;
        let (object, range) = self.locate(target, value).map_err(|_| Error::ReadDenied)?;
        let field = object
            .fields
            .get(read.path[previous] as usize)
            .ok_or(Error::ReadDenied)?;
        let at = range.map(value + u64::from(field.offset), self.root.codec())?;
        Ok(Span { at, bytes })
    }

    fn next(&self, read: &PointerRead) -> Result<Span, Error> {
        match read.stage {
            Stage::Walk => self.pointer_at(read, read.values.len()),
            Stage::Verify(level) => self.pointer_at(read, level),
            Stage::Object(piece) => {
                let target = self.follow(&read.path).ok_or(Error::ReadDenied)?;
                let value = *read.values.last().ok_or(Error::ReadDenied)?;
                let (object, range) = self.locate(target, value).map_err(|_| Error::ReadDenied)?;
                let &(offset, bytes) = object.pieces.get(piece).ok_or(Error::ReadDenied)?;
                let at = range.map(value + u64::from(offset), BYTE)?;
                Ok(Span { at, bytes })
            }
        }
    }

    /// Takes the bytes of the last command. `None` while more must be read.
    pub fn accept(
        &self,
        read: &mut PointerRead,
        bytes: &[u8],
    ) -> Result<Option<PointerResult>, Error> {
        if bytes.len() != usize::from(self.next(read)?.bytes) {
            return Err(Error::UnexpectedResponse);
        }
        let pointer = |bytes| match self.root.codec().decode(bytes)? {
            RawValue::Unsigned(value) => Ok(value),
            _ => Err(Error::UnexpectedResponse),
        };
        match read.stage {
            Stage::Walk => {
                let level = read.values.len();
                let value = pointer(bytes)?;
                read.values.push(value);
                let target = self
                    .follow(&read.path[..level])
                    .ok_or(Error::UnexpectedResponse)?;
                read.stage = match self.locate(target, value) {
                    Ok(_) if level < read.path.len() => Stage::Walk,
                    Ok((object, _)) if read.object && !object.pieces.is_empty() => Stage::Object(0),
                    Ok(_) => Stage::Verify(0),
                    // The way ends here, unless a pointer before it changed.
                    Err(fault) => {
                        read.fault = Some(fault);
                        Stage::Verify(0)
                    }
                };
            }
            Stage::Object(piece) => {
                read.bytes.extend_from_slice(bytes);
                let object = self.selected(read).ok_or(Error::UnexpectedResponse)?;
                read.stage = if piece + 1 < object.pieces.len() {
                    Stage::Object(piece + 1)
                } else {
                    Stage::Verify(0)
                };
            }
            Stage::Verify(level) => {
                if pointer(bytes)? != read.values[level] {
                    return Ok(Some(PointerResult {
                        values: std::mem::take(&mut read.values),
                        fault: Some(PointerFault::Changed),
                        object: None,
                    }));
                }
                read.stage = Stage::Verify(level + 1);
            }
        }
        if read.stage != Stage::Verify(read.verified()) {
            return Ok(None);
        }
        let object = if read.object && read.fault.is_none() {
            let object = self.selected(read).ok_or(Error::UnexpectedResponse)?;
            Some(object.decode(self.root.codec(), &read.bytes))
        } else {
            None
        };
        Ok(Some(PointerResult {
            values: std::mem::take(&mut read.values),
            fault: read.fault,
            object,
        }))
    }

    fn selected(&self, read: &PointerRead) -> Option<&ObjectType> {
        self.object(self.follow(&read.path)?)
    }

    /// Commands a request still needs at most, for its progress.
    #[must_use]
    pub fn progress(&self, read: &PointerRead) -> (usize, usize) {
        let pieces = if read.object {
            self.selected(read).map_or(0, |object| object.pieces.len())
        } else {
            0
        };
        let walk = read.path.len() + 1;
        let verify = read.path.len() + usize::from(read.object);
        let done = match read.stage {
            Stage::Walk => read.values.len(),
            Stage::Object(piece) => walk + piece,
            Stage::Verify(level) => walk + pieces + level,
        };
        (done, walk + pieces + verify)
    }
}

impl PointerRead {
    /// Values read so far, the variable first.
    #[must_use]
    pub fn values(&self) -> &[u64] {
        &self.values
    }

    /// How many pointers are read twice. The last one needs it only if its
    /// object was read afterwards.
    fn verified(&self) -> usize {
        self.values.len() - usize::from(!self.object || self.fault.is_some())
    }
}

impl Field {
    const fn end(&self) -> u32 {
        self.offset + self.size
    }

    const fn readable(&self) -> bool {
        !matches!(self.content, Content::Unsupported(_))
    }
}

impl ObjectType {
    /// Values of all fields from the bytes of all pieces in their order.
    fn decode(&self, pointer: Codec, bytes: &[u8]) -> Vec<Option<RawValue>> {
        self.fields
            .iter()
            .map(|field| {
                let mut start = 0;
                let part = self.pieces.iter().find_map(|&(offset, length)| {
                    let length = u32::from(length);
                    let inside = field.offset >= offset && field.end() <= offset + length;
                    let at = start + field.offset.saturating_sub(offset) as usize;
                    start += length as usize;
                    inside.then(|| bytes.get(at..at + field.size as usize))?
                })?;
                match &field.content {
                    Content::Value(codec) => codec.decode(part).ok(),
                    Content::Bits(layout) => layout.decode(part).ok().map(raw),
                    Content::Pointer(_) => pointer.decode(part).ok(),
                    Content::Unsupported(_) => None,
                }
            })
            .collect()
    }
}

fn raw(value: IntegerValue) -> RawValue {
    match value {
        IntegerValue::Signed(value) => RawValue::Signed(value),
        IntegerValue::Unsigned(value) => RawValue::Unsigned(value),
    }
}

/// Collects the types that a pointer can lead to, each once.
struct Types<'a, 'e> {
    catalog: &'a Catalog<'e>,
    /// Encoding of every plain pointer of this target.
    pointer: Codec,
    /// Most bytes of one read.
    chunk: u32,
    ieee: bool,
    known: HashMap<DieId, usize>,
    waiting: VecDeque<DieId>,
    labels: HashMap<DieId, Arc<[DbcValueEntry]>>,
    fields_left: usize,
    visits_left: usize,
}

const EIGHT_BYTES: &str = "Cannot be read in one piece on Classic CAN";
const NO_LAYOUT: &str = "The firmware describes no supported layout";

impl Types<'_, '_> {
    /// Target of a pointer type without following further pointers.
    fn pointee(&mut self, reference: Fact<DieId>) -> Pointee {
        let id = match reference {
            Fact::Value(id) => id,
            Fact::Missing => return Pointee::Opaque(Opaque::Void),
            Fact::Unsupported => return Pointee::Opaque(Opaque::Unsupported),
        };
        let mut reference = Fact::Value(id);
        // `const void` has a qualifier but no type.
        for _ in 0..4 {
            reference = match reference {
                Fact::Value(id) => match self.catalog.get(id) {
                    Some(node) if matches!(node.kind, Kind::Const | Kind::Volatile) => {
                        node.type_ref
                    }
                    _ => break,
                },
                _ => break,
            };
        }
        if reference == Fact::Missing {
            return Pointee::Opaque(Opaque::Void);
        }
        let Ok(ty) = self.catalog.underlying_type(id) else {
            return Pointee::Opaque(Opaque::Unsupported);
        };
        if ty.kind == Kind::SUBROUTINE {
            return Pointee::Opaque(Opaque::Function);
        }
        if is_declaration(ty) {
            return Pointee::Opaque(Opaque::Incomplete);
        }
        if self.catalog.type_byte_size(ty.id).is_err() {
            return Pointee::Opaque(Opaque::Unsupported);
        }
        if let Some(&index) = self.known.get(&ty.id) {
            return Pointee::Object(index);
        }
        if self.known.len() >= MAX_OBJECTS {
            return Pointee::Opaque(Opaque::Limit);
        }
        let index = self.known.len();
        self.known.insert(ty.id, index);
        // Keep the selected type: its name can be that of a typedef.
        self.waiting.push_back(id);
        Pointee::Object(index)
    }

    fn collect(mut self) -> Vec<ObjectType> {
        let mut objects = Vec::new();
        while let Some(id) = self.waiting.pop_front() {
            objects.push(self.object(id));
        }
        objects
    }

    fn object(&mut self, id: DieId) -> ObjectType {
        let mut object = ObjectType {
            name: self.catalog.type_label(Fact::Value(id)),
            byte_size: self.catalog.type_byte_size(id).unwrap_or_default(),
            ..ObjectType::default()
        };
        self.fields(&mut object, id, 0, String::new(), 0);
        self.fields_left -= object.fields.len();
        let explicit = self
            .catalog
            .underlying_type(id)
            .ok()
            .and_then(|ty| match ty.alignment {
                Fact::Value(value) => value.nonnegative(),
                _ => None,
            });
        object.alignment = explicit
            .filter(|value| value.is_power_of_two())
            .unwrap_or_else(|| self.alignment(&object));
        object.pieces = pieces(&object.fields, self.chunk);
        object
    }

    /// Alignment that the layout itself proves: that of the largest value, if
    /// the compiler aligned all of them, and none for a packed type.
    fn alignment(&self, object: &ObjectType) -> u64 {
        let word = self.pointer.kind().bytes() as u32;
        let sizes = object.fields.iter().filter_map(|field| {
            let whole = matches!(field.content, Content::Value(_) | Content::Pointer(_))
                || field.content == Content::Unsupported(EIGHT_BYTES);
            whole.then_some((field.offset, field.size.min(word)))
        });
        let mut alignment = 1;
        for (offset, size) in sizes {
            if !size.is_power_of_two() || !offset.is_multiple_of(size) {
                return 1;
            }
            alignment = alignment.max(size);
        }
        if object.byte_size.is_multiple_of(alignment.into()) {
            alignment.into()
        } else {
            1
        }
    }

    /// Adds the values of one type at `offset`. Pointers are not followed.
    fn fields(
        &mut self,
        object: &mut ObjectType,
        id: DieId,
        offset: u64,
        path: String,
        depth: usize,
    ) {
        self.visits_left = self.visits_left.saturating_sub(1);
        object.truncated |= self.visits_left == 0;
        if object.truncated {
            return;
        }
        let (Ok(ty), Ok(size)) = (
            self.catalog.underlying_type(id),
            self.catalog.type_byte_size(id),
        ) else {
            self.push(
                object,
                id,
                (offset, 0),
                path,
                Content::Unsupported(NO_LAYOUT),
            );
            return;
        };
        let place = (offset, size);
        if depth >= MAX_NESTING {
            self.push(
                object,
                id,
                place,
                path,
                Content::Unsupported("Nested too deeply"),
            );
            return;
        }
        match ty.kind {
            Kind::Structure | Kind::Class | Kind::Union => {
                self.members(object, ty, offset, &path, depth);
            }
            Kind::Array => {
                let Ok(extents) = self.catalog.array_extents(ty.id) else {
                    self.push(object, id, place, path, Content::Unsupported(NO_LAYOUT));
                    return;
                };
                let mut ordinals = vec![0; extents.len()];
                loop {
                    let Ok(element) = self.catalog.array_element_layout(ty.id, &ordinals) else {
                        return;
                    };
                    let mut name = path.clone();
                    for ordinal in &ordinals {
                        name.push_str(&format!("[{ordinal}]"));
                    }
                    let at = offset + element.byte_offset;
                    self.fields(object, element.type_id, at, name, depth + 1);
                    // The last index runs fastest.
                    let Some(next) = (0..extents.len())
                        .rev()
                        .find(|&at| ordinals[at] + 1 < extents[at])
                    else {
                        return;
                    };
                    ordinals[next] += 1;
                    ordinals[next + 1..].fill(0);
                    if object.truncated {
                        return;
                    }
                }
            }
            _ => {
                let content = self.scalar(id, ty, size);
                self.push(object, id, place, path, content);
            }
        }
    }

    fn members(
        &mut self,
        object: &mut ObjectType,
        owner: &Node<'_>,
        offset: u64,
        path: &str,
        depth: usize,
    ) {
        let catalog = self.catalog;
        for member in catalog.children(owner.id) {
            // Static members of a class are variables of their own.
            if object.truncated || member.kind != Kind::Member || is_declaration(member) {
                continue;
            }
            // Members of an unnamed struct or union belong to its owner.
            let name = match member.name.map(String::from_utf8_lossy) {
                Some(name) if path.is_empty() => name.into_owned(),
                Some(name) => format!("{path}.{name}"),
                None => path.to_owned(),
            };
            match TypeGraph::new(catalog).member_by_id(owner.id, member.id) {
                Ok(MemberStorage::Bytes(layout)) => {
                    let at = offset + layout.byte_offset;
                    self.fields(object, layout.type_id, at, name, depth + 1);
                }
                Ok(MemberStorage::Bits {
                    type_id, layout, ..
                }) => {
                    let place = (offset + layout.byte_offset(), layout.byte_size() as u64);
                    self.push(object, type_id, place, name, Content::Bits(layout));
                }
                Err(_) => {
                    let content = Content::Unsupported(NO_LAYOUT);
                    if let Fact::Value(id) = member.type_ref {
                        self.push(object, id, (offset, 0), name, content);
                    }
                }
            }
        }
    }

    fn scalar(&mut self, id: DieId, ty: &Node<'_>, size: u64) -> Content {
        match ty.kind {
            Kind::Pointer => {
                let plain = plain_pointer(self.catalog, id) == Ok(self.pointer);
                if plain {
                    Content::Pointer(self.pointee(ty.type_ref))
                } else {
                    Content::Unsupported("Not a plain address")
                }
            }
            Kind::BaseType | Kind::Enumeration => {
                let graph = TypeGraph::new(self.catalog);
                let supported = match graph.layout(id).map(|layout| layout.shape) {
                    Ok(TypeShape::Base { .. }) => self.ieee,
                    Ok(_) => true,
                    Err(_) => ty.kind == Kind::Enumeration && graph.readable_enum(id).is_ok(),
                };
                match Codec::for_type(self.catalog, ty, size) {
                    Ok(codec) if supported => Content::Value(codec),
                    _ => Content::Unsupported("Reading this type is not supported"),
                }
            }
            _ => Content::Unsupported("Reading this type is not supported"),
        }
    }

    fn push(
        &mut self,
        object: &mut ObjectType,
        id: DieId,
        (offset, size): (u64, u64),
        path: String,
        mut content: Content,
    ) {
        let (Ok(offset), Ok(size)) = (u32::try_from(offset), u32::try_from(size)) else {
            object.truncated = true;
            return;
        };
        if object.fields.len() >= MAX_FIELDS.min(self.fields_left)
            || offset.checked_add(size).is_none()
        {
            object.truncated = true;
            return;
        }
        if !matches!(content, Content::Unsupported(_)) && size > self.chunk {
            content = Content::Unsupported(EIGHT_BYTES);
        }
        let catalog = self.catalog;
        let labels = match catalog.underlying_type(id) {
            Ok(ty) if ty.kind == Kind::Enumeration => self
                .labels
                .entry(ty.id)
                .or_insert_with(|| type_labels(catalog, ty).into())
                .clone(),
            _ => Arc::default(),
        };
        object.fields.push(Field {
            path,
            type_name: catalog.type_label(Fact::Value(id)),
            content,
            labels,
            offset,
            size,
        });
    }
}

/// Reads that cover every value of an object, each value in one of them.
fn pieces(fields: &[Field], chunk: u32) -> Vec<(u32, u8)> {
    let mut spans: Vec<_> = fields
        .iter()
        .filter(|field| field.readable())
        .map(|field| (field.offset, field.end()))
        .collect();
    spans.sort_unstable();
    let mut pieces: Vec<(u32, u32)> = Vec::new();
    for (start, end) in spans {
        match pieces.last_mut() {
            Some((first, last)) if end.max(*last) - *first <= chunk => *last = end.max(*last),
            _ => pieces.push((start, end)),
        }
    }
    pieces
        .into_iter()
        .map(|(start, end)| (start, (end - start) as u8))
        .collect()
}

/// Encoding of a pointer that is a plain address of the target.
fn plain_pointer(catalog: &Catalog<'_>, id: DieId) -> Result<Codec, PointerError> {
    let unsupported = PointerError::UnsupportedRepresentation;
    let ty = catalog.underlying_type(id).map_err(|_| unsupported)?;
    if ty.kind != Kind::Pointer {
        return Err(PointerError::NotAPointer);
    }
    // The layout check refuses address classes and foreign byte orders.
    let layout = TypeGraph::new(catalog)
        .layout(id)
        .map_err(|_| unsupported)?;
    if layout.byte_size != u64::from(ty.address_size) || layout.byte_size < 2 {
        return Err(unsupported);
    }
    let width = Width::from_bytes(layout.byte_size).map_err(|_| unsupported)?;
    Ok(Codec::new(
        ScalarType::Unsigned(width),
        catalog.byte_order(),
    ))
}

impl CalibrationSession<'_> {
    /// Resolves pointer variables and the types behind them while the ELF
    /// snapshot is borrowed. `artifact` must be the exact bytes this session
    /// was created from. A pointer that cannot be used keeps its place and
    /// reason and does not affect the others.
    #[must_use]
    pub fn prepare_pointers(
        &self,
        selectors: &[SymbolKey],
        artifact: &[u8],
    ) -> Vec<Result<Arc<PreparedPointer>, PointerError>> {
        if selectors.is_empty() {
            return Vec::new();
        }
        if !self
            .catalog
            .get()
            .matches_source(artifact, self.config.dwarf_limits)
        {
            return vec![Err(PointerError::Unresolved); selectors.len()];
        }
        let names = Arc::new(Names::load(artifact));
        let ranges: Arc<[ElementMap]> = self
            .config
            .maps
            .iter()
            .filter(|map| map.readable)
            .map(|map| map.mapping)
            .collect();
        selectors
            .iter()
            .enumerate()
            .map(|(index, selector)| {
                if index >= MAX_POINTERS {
                    return Err(PointerError::TooMany);
                }
                self.prepare_pointer(selector, &ranges, &names)
                    .map(Arc::new)
            })
            .collect()
    }

    fn prepare_pointer(
        &self,
        selector: &SymbolKey,
        ranges: &Arc<[ElementMap]>,
        names: &Arc<Names>,
    ) -> Result<PreparedPointer, PointerError> {
        let catalog = self.catalog.get();
        let resolved =
            metadata::resolve(catalog, selector).map_err(|_| PointerError::Unresolved)?;
        let codec = plain_pointer(catalog, resolved.selected_type())?;
        let chunk = u32::from(self.config.max_cto.saturating_sub(1));
        let width = codec.kind().bytes();
        if width as u32 > chunk {
            return Err(PointerError::TooLarge(width as u64));
        }
        let root = ranges
            .iter()
            .find_map(|range| range.map(resolved.address_candidate(), codec).ok())
            // Objects are addressed byte by byte.
            .filter(|root| usize::from(root.elements()) == width)
            .ok_or(PointerError::NotMapped)?;
        let mut types = Types {
            catalog,
            pointer: codec,
            chunk,
            ieee: self.config.ieee754_and_canonical_bool,
            known: HashMap::new(),
            waiting: VecDeque::new(),
            labels: HashMap::new(),
            fields_left: MAX_TOTAL_FIELDS,
            visits_left: MAX_VISITS,
        };
        let target = types.pointee(resolved.ty().type_ref);
        Ok(PreparedPointer {
            root,
            target,
            type_name: catalog.type_label(Fact::Value(resolved.selected_type())),
            objects: types.collect(),
            ranges: Arc::clone(ranges),
            names: Arc::clone(names),
        })
    }
}

impl PreparedDaq {
    /// Adds pointers to the plan.
    #[must_use]
    pub fn with_pointers(
        mut self,
        pointers: Vec<Result<Arc<PreparedPointer>, PointerError>>,
    ) -> Self {
        self.pointers = pointers;
        self
    }

    /// The plan's pointers in the order they were added.
    #[must_use]
    pub fn pointers(&self) -> &[Result<Arc<PreparedPointer>, PointerError>] {
        &self.pointers
    }

    /// One usable pointer by its position.
    #[must_use]
    pub fn pointer(&self, pointer: usize) -> Option<&Arc<PreparedPointer>> {
        self.pointers.get(pointer)?.as_ref().ok()
    }

    /// Begins the next read of a request. Like [`Self::poll`] it needs
    /// matching identity evidence of the exact session and changes nothing in
    /// the ECU. [`PreparedPointer::accept`] takes the answer.
    pub fn read_pointer(
        &self,
        session: &mut Session,
        pointer: usize,
        read: &PointerRead,
        identity: IdentityEvidence<'_>,
    ) -> Result<Command, Error> {
        if self.compare(identity) != Compatibility::Match {
            return Err(Error::DynamicDaqIdentityRequired);
        }
        let pointer = self.pointer(pointer).ok_or(Error::ReadDenied)?;
        let span = pointer.next(read)?;
        span.at.check_session(session)?;
        Ok(session.short_upload(span.at.address(), span.at.extension(), span.bytes)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xcp::AddressGranularity;

    #[test]
    fn a_big_endian_target_keeps_its_byte_order() {
        let codec = Codec::new(ScalarType::Unsigned(Width::Four), ByteOrder::BigEndian);
        let range = ElementMap::new(0x100, 0x100, 0, 0x100, AddressGranularity::Byte).unwrap();
        let mut entry = ObjectType {
            byte_size: 4,
            alignment: 4,
            fields: vec![Field {
                path: String::new(),
                type_name: "entry *".into(),
                content: Content::Pointer(Pointee::Object(0)),
                labels: Arc::default(),
                offset: 0,
                size: 4,
            }],
            ..ObjectType::default()
        };
        entry.pieces = pieces(&entry.fields, 7);
        let pointer = PreparedPointer {
            root: range.map(0x100, codec).unwrap(),
            target: Pointee::Object(0),
            type_name: "entry **".into(),
            objects: vec![entry],
            ranges: [range].into(),
            names: Arc::default(),
        };
        let mut read = pointer.begin(&[], true).unwrap();
        let mut result = None;
        for bytes in [[0, 0, 1, 0x40], [0, 0, 1, 0x80], [0, 0, 1, 0x40]] {
            assert!(result.is_none());
            result = pointer.accept(&mut read, &bytes).unwrap();
        }
        let result = result.unwrap();
        assert_eq!((result.values, result.fault), (vec![0x140], None));
        assert_eq!(result.object, Some(vec![Some(RawValue::Unsigned(0x180))]));
    }
}
