//! Deterministic synthetic firmware: a small DWARF 4 / ELF64 writer and
//! reproducible dataset generators for tests, benchmarks and the CLI.
//!
//! The writer emits a linked (`ET_EXEC`) little-endian ELF with
//! `.debug_abbrev`, `.debug_info`, `.debug_str`, a GNU build-ID note, an
//! allocated `.bss` section and a `.symtab`. Types live in the first
//! compilation unit and are referenced with `DW_FORM_ref_addr`, so any
//! number of units can share them.

use std::collections::HashMap;

/// Abbreviation code, tag, children flag and (attribute, form) pairs.
type Abbrev = (u8, u8, bool, &'static [(u8, u8)]);
/// ELF section header fields (name, type, flags, addr, offset, size, link, info, align, entsize).
type SectionHeader = (u32, u32, u64, u64, u64, u64, u32, u32, u64, u64);

/// Index of a type in a [`Fixture`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TypeId(pub usize);

/// One record member.
#[derive(Clone, Debug)]
pub struct Member {
    pub name: Option<String>,
    pub ty: TypeId,
    pub offset: u64,
    /// First bit from the start of the record and width of a bitfield, which
    /// has no byte offset.
    pub bits: Option<(u64, u64)>,
}

/// Supported DWARF type shapes.
#[derive(Clone, Debug)]
pub enum Ty {
    Base {
        name: String,
        size: u8,
        encoding: u8,
    },
    Struct {
        name: Option<String>,
        size: u64,
        members: Vec<Member>,
    },
    Union {
        name: Option<String>,
        size: u64,
        members: Vec<Member>,
    },
    Array {
        element: TypeId,
        dims: Vec<u64>,
    },
    Typedef {
        name: String,
        target: TypeId,
    },
    Const(TypeId),
    Volatile(TypeId),
    Pointer(TypeId),
    /// Unnamed enum without an underlying type, as in DWARF 2.
    Enum {
        size: u8,
        variants: Vec<(String, u64)>,
    },
}

/// A variable or a scope in a compilation unit.
#[derive(Clone, Debug)]
pub enum Item {
    Variable {
        name: String,
        ty: TypeId,
        address: Option<u64>,
    },
    /// An `extern` declaration, and with an address also its separate,
    /// unnamed definition as emitted by GCC and Clang.
    Extern {
        name: String,
        ty: TypeId,
        address: Option<u64>,
    },
    Namespace {
        name: String,
        items: Vec<Item>,
    },
    /// A function with its local variables.
    Function {
        name: String,
        items: Vec<Item>,
    },
    /// An unnamed lexical block inside a function.
    Block {
        items: Vec<Item>,
    },
}

/// A compilation unit.
#[derive(Clone, Debug)]
pub struct Unit {
    pub name: String,
    pub items: Vec<Item>,
}

/// A synthetic firmware description.
#[derive(Clone, Debug, Default)]
pub struct Fixture {
    pub types: Vec<Ty>,
    pub units: Vec<Unit>,
}

/// DWARF base type encodings.
pub mod encoding {
    pub const BOOLEAN: u8 = 0x02;
    pub const FLOAT: u8 = 0x04;
    pub const SIGNED: u8 = 0x05;
    pub const UNSIGNED: u8 = 0x08;
}

impl Fixture {
    /// Adds a type and returns its id.
    pub fn add(&mut self, ty: Ty) -> TypeId {
        self.types.push(ty);
        TypeId(self.types.len() - 1)
    }

    /// Adds a base type.
    pub fn base(&mut self, name: &str, size: u8, encoding: u8) -> TypeId {
        self.add(Ty::Base {
            name: name.into(),
            size,
            encoding,
        })
    }

    /// Byte size of a type (pointers are eight bytes).
    #[must_use]
    pub fn size_of(&self, ty: TypeId) -> u64 {
        match &self.types[ty.0] {
            Ty::Base { size, .. } | Ty::Enum { size, .. } => u64::from(*size),
            Ty::Struct { size, .. } | Ty::Union { size, .. } => *size,
            Ty::Array { element, dims } => self.size_of(*element) * dims.iter().product::<u64>(),
            Ty::Typedef { target, .. } | Ty::Const(target) | Ty::Volatile(target) => {
                self.size_of(*target)
            }
            Ty::Pointer(_) => 8,
        }
    }

    /// Adds a packed structure with sequential member offsets.
    pub fn record(&mut self, name: &str, members: &[(&str, TypeId)]) -> TypeId {
        let mut offset = 0;
        let members = members
            .iter()
            .map(|&(member, ty)| {
                let m = Member {
                    name: Some(member.into()),
                    ty,
                    offset,
                    bits: None,
                };
                offset += self.size_of(ty);
                m
            })
            .collect();
        self.add(Ty::Struct {
            name: Some(name.into()),
            size: offset.max(1),
            members,
        })
    }

    /// Adds an array type.
    pub fn array(&mut self, element: TypeId, dims: &[u64]) -> TypeId {
        self.add(Ty::Array {
            element,
            dims: dims.to_vec(),
        })
    }

    /// Adds a unit and returns its index.
    pub fn unit(&mut self, name: &str) -> usize {
        self.units.push(Unit {
            name: name.into(),
            items: Vec::new(),
        });
        self.units.len() - 1
    }

    /// Adds a variable to a unit.
    pub fn variable(&mut self, unit: usize, name: &str, ty: TypeId, address: Option<u64>) {
        self.units[unit].items.push(Item::Variable {
            name: name.into(),
            ty,
            address,
        });
    }

    /// Serializes the fixture into ELF bytes.
    #[must_use]
    pub fn elf(&self) -> Vec<u8> {
        Writer::default().write(self)
    }
}

fn uleb(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

// Abbreviation codes.
const A_CU: u8 = 1;
const A_BASE: u8 = 2;
const A_STRUCT: u8 = 3;
const A_STRUCT_ANON: u8 = 4;
const A_MEMBER: u8 = 5;
const A_MEMBER_ANON: u8 = 6;
const A_ARRAY: u8 = 7;
const A_SUBRANGE: u8 = 8;
const A_VAR: u8 = 9;
const A_VAR_NOLOC: u8 = 10;
const A_TYPEDEF: u8 = 11;
const A_CONST: u8 = 12;
const A_VOLATILE: u8 = 13;
const A_POINTER: u8 = 14;
const A_NAMESPACE: u8 = 15;
const A_UNION: u8 = 16;
const A_UNION_ANON: u8 = 17;
const A_FUNCTION: u8 = 18;
const A_BLOCK: u8 = 19;
const A_ENUM: u8 = 20;
const A_ENUMERATOR: u8 = 21;
const A_VAR_DECLARATION: u8 = 22;
const A_VAR_DEFINITION: u8 = 23;
const A_MEMBER_BITS: u8 = 24;

fn abbrevs() -> Vec<u8> {
    const STRP: u8 = 0x0e;
    const DATA1: u8 = 0x0b;
    const DATA2: u8 = 0x05;
    const UDATA: u8 = 0x0f;
    const REF_ADDR: u8 = 0x10;
    const EXPRLOC: u8 = 0x18;
    const NAME: u8 = 0x03;
    const TYPE: u8 = 0x49;
    const SIZE: u8 = 0x0b;
    let table: &[Abbrev] = &[
        (A_CU, 0x11, true, &[(NAME, STRP), (0x13, DATA2)]),
        (
            A_BASE,
            0x24,
            false,
            &[(NAME, STRP), (SIZE, DATA1), (0x3e, DATA1)],
        ),
        (A_STRUCT, 0x13, true, &[(NAME, STRP), (SIZE, UDATA)]),
        (A_STRUCT_ANON, 0x13, true, &[(SIZE, UDATA)]),
        (
            A_MEMBER,
            0x0d,
            false,
            &[(NAME, STRP), (TYPE, REF_ADDR), (0x38, UDATA)],
        ),
        (
            A_MEMBER_BITS,
            0x0d,
            false,
            &[(NAME, STRP), (TYPE, REF_ADDR), (0x6b, UDATA), (0x0d, UDATA)],
        ),
        (
            A_MEMBER_ANON,
            0x0d,
            false,
            &[(TYPE, REF_ADDR), (0x38, UDATA)],
        ),
        (A_ARRAY, 0x01, true, &[(TYPE, REF_ADDR)]),
        (A_SUBRANGE, 0x21, false, &[(0x37, UDATA)]),
        (
            A_VAR,
            0x34,
            false,
            &[(NAME, STRP), (TYPE, REF_ADDR), (0x02, EXPRLOC)],
        ),
        (A_VAR_NOLOC, 0x34, false, &[(NAME, STRP), (TYPE, REF_ADDR)]),
        (A_TYPEDEF, 0x16, false, &[(NAME, STRP), (TYPE, REF_ADDR)]),
        (A_CONST, 0x26, false, &[(TYPE, REF_ADDR)]),
        (A_VOLATILE, 0x35, false, &[(TYPE, REF_ADDR)]),
        (A_POINTER, 0x0f, false, &[(TYPE, REF_ADDR), (SIZE, DATA1)]),
        (A_NAMESPACE, 0x39, true, &[(NAME, STRP)]),
        (A_UNION, 0x17, true, &[(NAME, STRP), (SIZE, UDATA)]),
        (A_UNION_ANON, 0x17, true, &[(SIZE, UDATA)]),
        (A_FUNCTION, 0x2e, true, &[(NAME, STRP)]),
        (A_BLOCK, 0x0b, true, &[]),
        (A_ENUM, 0x04, true, &[(SIZE, DATA1)]),
        (A_ENUMERATOR, 0x28, false, &[(NAME, STRP), (0x1c, UDATA)]),
        (
            A_VAR_DECLARATION,
            0x34,
            false,
            &[(NAME, STRP), (TYPE, REF_ADDR), (0x3c, 0x19)],
        ),
        (
            A_VAR_DEFINITION,
            0x34,
            false,
            &[(0x47, REF_ADDR), (0x02, EXPRLOC)],
        ),
    ];
    let mut out = Vec::new();
    for &(code, tag, children, attributes) in table {
        uleb(&mut out, u64::from(code));
        uleb(&mut out, u64::from(tag));
        out.push(u8::from(children));
        for &(attribute, form) in attributes {
            uleb(&mut out, u64::from(attribute));
            uleb(&mut out, u64::from(form));
        }
        out.extend_from_slice(&[0, 0]);
    }
    out.push(0);
    out
}

#[derive(Default)]
struct Writer {
    info: Vec<u8>,
    strings: Vec<u8>,
    string_offsets: HashMap<String, u32>,
    type_offsets: Vec<u32>,
    patches: Vec<(usize, TypeId)>,
    symbols: Vec<(String, u64, u64)>,
}

impl Writer {
    fn strp(&mut self, value: &str) {
        let offset = match self.string_offsets.get(value) {
            Some(&offset) => offset,
            None => {
                let offset = self.strings.len() as u32;
                self.strings.extend_from_slice(value.as_bytes());
                self.strings.push(0);
                self.string_offsets.insert(value.to_owned(), offset);
                offset
            }
        };
        self.info.extend_from_slice(&offset.to_le_bytes());
    }

    fn type_ref(&mut self, ty: TypeId) {
        self.patches.push((self.info.len(), ty));
        self.info.extend_from_slice(&[0; 4]);
    }

    fn members(&mut self, members: &[Member]) {
        for member in members {
            match &member.name {
                Some(name) => {
                    self.info.push(if member.bits.is_some() {
                        A_MEMBER_BITS
                    } else {
                        A_MEMBER
                    });
                    self.strp(name);
                }
                None => self.info.push(A_MEMBER_ANON),
            }
            self.type_ref(member.ty);
            if let (Some(_), Some((first, width))) = (&member.name, member.bits) {
                uleb(&mut self.info, first);
                uleb(&mut self.info, width);
            } else {
                uleb(&mut self.info, member.offset);
            }
        }
        self.info.push(0);
    }

    fn types(&mut self, fixture: &Fixture) {
        for ty in &fixture.types {
            self.type_offsets.push(self.info.len() as u32);
            match ty {
                Ty::Base {
                    name,
                    size,
                    encoding,
                } => {
                    self.info.push(A_BASE);
                    self.strp(name);
                    self.info.push(*size);
                    self.info.push(*encoding);
                }
                Ty::Struct {
                    name,
                    size,
                    members,
                }
                | Ty::Union {
                    name,
                    size,
                    members,
                } => {
                    let union = matches!(ty, Ty::Union { .. });
                    match (name, union) {
                        (Some(name), false) => {
                            self.info.push(A_STRUCT);
                            self.strp(name);
                        }
                        (None, false) => self.info.push(A_STRUCT_ANON),
                        (Some(name), true) => {
                            self.info.push(A_UNION);
                            self.strp(name);
                        }
                        (None, true) => self.info.push(A_UNION_ANON),
                    }
                    uleb(&mut self.info, *size);
                    self.members(members);
                }
                Ty::Array { element, dims } => {
                    self.info.push(A_ARRAY);
                    self.type_ref(*element);
                    for &dim in dims {
                        self.info.push(A_SUBRANGE);
                        uleb(&mut self.info, dim);
                    }
                    self.info.push(0);
                }
                Ty::Typedef { name, target } => {
                    self.info.push(A_TYPEDEF);
                    self.strp(name);
                    self.type_ref(*target);
                }
                Ty::Const(target) => {
                    self.info.push(A_CONST);
                    self.type_ref(*target);
                }
                Ty::Volatile(target) => {
                    self.info.push(A_VOLATILE);
                    self.type_ref(*target);
                }
                Ty::Enum { size, variants } => {
                    self.info.push(A_ENUM);
                    self.info.push(*size);
                    for (name, value) in variants {
                        self.info.push(A_ENUMERATOR);
                        self.strp(name);
                        uleb(&mut self.info, *value);
                    }
                    self.info.push(0);
                }
                Ty::Pointer(target) => {
                    self.info.push(A_POINTER);
                    self.type_ref(*target);
                    self.info.push(8);
                }
            }
        }
    }

    fn items(&mut self, fixture: &Fixture, items: &[Item]) {
        for item in items {
            match item {
                Item::Variable { name, ty, address } => match address {
                    Some(address) => {
                        self.info.push(A_VAR);
                        self.strp(name);
                        self.type_ref(*ty);
                        self.info.push(9);
                        self.info.push(0x03);
                        self.info.extend_from_slice(&address.to_le_bytes());
                        self.symbols
                            .push((name.clone(), *address, fixture.size_of(*ty)));
                    }
                    None => {
                        self.info.push(A_VAR_NOLOC);
                        self.strp(name);
                        self.type_ref(*ty);
                    }
                },
                Item::Extern { name, ty, address } => {
                    let declaration = self.info.len() as u32;
                    self.info.push(A_VAR_DECLARATION);
                    self.strp(name);
                    self.type_ref(*ty);
                    if let Some(address) = address {
                        self.info.push(A_VAR_DEFINITION);
                        self.info.extend_from_slice(&declaration.to_le_bytes());
                        self.info.push(9);
                        self.info.push(0x03);
                        self.info.extend_from_slice(&address.to_le_bytes());
                        self.symbols
                            .push((name.clone(), *address, fixture.size_of(*ty)));
                    }
                }
                Item::Namespace { name, items } => {
                    self.info.push(A_NAMESPACE);
                    self.strp(name);
                    self.items(fixture, items);
                    self.info.push(0);
                }
                Item::Function { name, items } => {
                    self.info.push(A_FUNCTION);
                    self.strp(name);
                    self.items(fixture, items);
                    self.info.push(0);
                }
                Item::Block { items } => {
                    self.info.push(A_BLOCK);
                    self.items(fixture, items);
                    self.info.push(0);
                }
            }
        }
    }

    fn write(mut self, fixture: &Fixture) -> Vec<u8> {
        let units: Vec<Unit> = if fixture.units.is_empty() {
            vec![Unit {
                name: "empty.c".into(),
                items: Vec::new(),
            }]
        } else {
            fixture.units.clone()
        };
        for (i, unit) in units.iter().enumerate() {
            let start = self.info.len();
            self.info.extend_from_slice(&[0; 4]);
            self.info.extend_from_slice(&4u16.to_le_bytes());
            self.info.extend_from_slice(&0u32.to_le_bytes());
            self.info.push(8);
            self.info.push(A_CU);
            self.strp(&unit.name);
            self.info.extend_from_slice(&0x0cu16.to_le_bytes());
            if i == 0 {
                self.types(fixture);
            }
            self.items(fixture, &unit.items);
            self.info.push(0);
            let length = (self.info.len() - start - 4) as u32;
            self.info[start..start + 4].copy_from_slice(&length.to_le_bytes());
        }
        for (at, ty) in std::mem::take(&mut self.patches) {
            let offset = self.type_offsets[ty.0];
            self.info[at..at + 4].copy_from_slice(&offset.to_le_bytes());
        }
        self.elf()
    }

    fn elf(self) -> Vec<u8> {
        let abbrev = abbrevs();
        let mut note = Vec::new();
        note.extend_from_slice(&4u32.to_le_bytes());
        note.extend_from_slice(&20u32.to_le_bytes());
        note.extend_from_slice(&3u32.to_le_bytes());
        note.extend_from_slice(b"GNU\0");
        let digest = crate::strings::hash_str(&String::from_utf8_lossy(&self.info));
        for i in 0..20u64 {
            note.push((digest.rotate_left((i * 7) as u32) & 0xff) as u8);
        }
        let (bss_start, bss_end) = self.symbols.iter().fold((u64::MAX, 0u64), |(lo, hi), s| {
            (lo.min(s.1), hi.max(s.1.saturating_add(s.2)))
        });
        let (bss_start, bss_size) = if bss_start == u64::MAX {
            (0x1000, 0)
        } else {
            (bss_start, bss_end - bss_start)
        };
        let mut strtab = vec![0u8];
        let mut symtab = vec![0u8; 24];
        for (name, address, size) in &self.symbols {
            let name_offset = strtab.len() as u32;
            strtab.extend_from_slice(name.as_bytes());
            strtab.push(0);
            symtab.extend_from_slice(&name_offset.to_le_bytes());
            symtab.push(0x11); // STB_GLOBAL, STT_OBJECT
            symtab.push(0);
            symtab.extend_from_slice(&5u16.to_le_bytes()); // .bss
            symtab.extend_from_slice(&address.to_le_bytes());
            symtab.extend_from_slice(&size.to_le_bytes());
        }
        let names = b"\0.debug_abbrev\0.debug_info\0.debug_str\0.note.gnu.build-id\0.bss\0.symtab\0.strtab\0.shstrtab\0";
        let name_at = |needle: &str| -> u32 {
            let needle = format!("\0{needle}\0");
            names
                .windows(needle.len())
                .position(|w| w == needle.as_bytes())
                .map_or(0, |p| p as u32 + 1)
        };
        let mut out = vec![0u8; 64];
        let place = |out: &mut Vec<u8>, data: &[u8]| -> (u64, u64) {
            while !out.len().is_multiple_of(8) {
                out.push(0);
            }
            let offset = out.len() as u64;
            out.extend_from_slice(data);
            (offset, data.len() as u64)
        };
        let abbrev_at = place(&mut out, &abbrev);
        let info_at = place(&mut out, &self.info);
        let str_at = place(&mut out, &self.strings);
        let note_at = place(&mut out, &note);
        let symtab_at = place(&mut out, &symtab);
        let strtab_at = place(&mut out, &strtab);
        let names_at = place(&mut out, names);
        while !out.len().is_multiple_of(8) {
            out.push(0);
        }
        let section_offset = out.len() as u64;
        // (name, type, flags, addr, offset, size, link, info, align, entsize)
        let sections: [SectionHeader; 9] = [
            (0, 0, 0, 0, 0, 0, 0, 0, 0, 0),
            (
                name_at(".debug_abbrev"),
                1,
                0,
                0,
                abbrev_at.0,
                abbrev_at.1,
                0,
                0,
                1,
                0,
            ),
            (
                name_at(".debug_info"),
                1,
                0,
                0,
                info_at.0,
                info_at.1,
                0,
                0,
                1,
                0,
            ),
            (
                name_at(".debug_str"),
                1,
                0x30,
                0,
                str_at.0,
                str_at.1,
                0,
                0,
                1,
                1,
            ),
            (
                name_at(".note.gnu.build-id"),
                7,
                2,
                0,
                note_at.0,
                note_at.1,
                0,
                0,
                4,
                0,
            ),
            (name_at(".bss"), 8, 3, bss_start, 0, bss_size, 0, 0, 8, 0),
            (
                name_at(".symtab"),
                2,
                0,
                0,
                symtab_at.0,
                symtab_at.1,
                7,
                1,
                8,
                24,
            ),
            (
                name_at(".strtab"),
                3,
                0,
                0,
                strtab_at.0,
                strtab_at.1,
                0,
                0,
                1,
                0,
            ),
            (
                name_at(".shstrtab"),
                3,
                0,
                0,
                names_at.0,
                names_at.1,
                0,
                0,
                1,
                0,
            ),
        ];
        for (name, kind, flags, addr, offset, size, link, info, align, entsize) in sections {
            out.extend_from_slice(&name.to_le_bytes());
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&flags.to_le_bytes());
            out.extend_from_slice(&addr.to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&link.to_le_bytes());
            out.extend_from_slice(&info.to_le_bytes());
            out.extend_from_slice(&align.to_le_bytes());
            out.extend_from_slice(&entsize.to_le_bytes());
        }
        let header = &mut out[..64];
        header[..16].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        header[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
        header[18..20].copy_from_slice(&0x3eu16.to_le_bytes());
        header[20..24].copy_from_slice(&1u32.to_le_bytes());
        header[40..48].copy_from_slice(&section_offset.to_le_bytes());
        header[52..54].copy_from_slice(&64u16.to_le_bytes());
        header[54..56].copy_from_slice(&56u16.to_le_bytes());
        header[58..60].copy_from_slice(&64u16.to_le_bytes());
        header[60..62].copy_from_slice(&9u16.to_le_bytes());
        header[62..64].copy_from_slice(&8u16.to_le_bytes());
        out
    }
}

/// Small deterministic xorshift generator.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    /// Creates a generator; a zero seed is replaced.
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    /// Next pseudo-random value.
    pub fn next_u64(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// Uniform value below `bound` (`bound > 0`).
    pub fn below(&mut self, bound: u64) -> u64 {
        self.next_u64() % bound.max(1)
    }
}

const NOUNS: &[&str] = &[
    "engine", "motor", "wheel", "brake", "battery", "inverter", "sensor", "pump", "valve", "fan",
    "gearbox", "clutch", "throttle", "injector", "turbo", "coolant", "lambda", "torque",
    "steering", "door",
];
const FIELDS: &[&str] = &[
    "rpm",
    "speed",
    "targetRpm",
    "temperature",
    "pressure",
    "voltage",
    "current",
    "torque",
    "position",
    "status",
    "mode",
    "counter",
    "setpoint",
    "actual",
    "filtered",
    "raw",
    "offset",
    "gain",
    "limitMax",
    "limitMin",
    "enable",
    "fault",
    "timestamp",
    "duty",
];

/// Shape of a generated dataset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shape {
    /// Explicit nested records; every signal is a distinct template.
    Flat,
    /// Records with large arrays; most signals are virtual elements.
    Arrays,
}

impl Shape {
    /// Stable lowercase name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Arrays => "arrays",
        }
    }
}

/// Generates a reproducible firmware fixture with at least `signals`
/// concrete signal paths (overshoot is bounded by one non-array variable).
#[must_use]
pub fn dataset(shape: Shape, signals: u64, seed: u64) -> Fixture {
    let mut rng = Rng::new(seed);
    let mut f = Fixture::default();
    let u8t = f.base("uint8_t", 1, encoding::UNSIGNED);
    let u16t = f.base("uint16_t", 2, encoding::UNSIGNED);
    let u32t = f.base("uint32_t", 4, encoding::UNSIGNED);
    let i16t = f.base("int16_t", 2, encoding::SIGNED);
    let f32t = f.base("float", 4, encoding::FLOAT);
    let boolean = f.base("_Bool", 1, encoding::BOOLEAN);
    let scalars = [u8t, u16t, u32t, i16t, f32t, boolean];
    let const_f32 = f.add(Ty::Const(f32t));
    // Leaf records: 6-12 scalar members (one const calibration value).
    let mut records = Vec::new();
    for r in 0..24 {
        let count = 6 + rng.below(7) as usize;
        let mut members: Vec<(String, TypeId)> = Vec::new();
        for m in 0..count {
            let ty = if m == 0 {
                const_f32
            } else {
                scalars[rng.below(6) as usize]
            };
            members.push((
                format!(
                    "{}{}",
                    FIELDS[(r * 7 + m) % FIELDS.len()],
                    if m >= FIELDS.len() { m } else { 0 }
                ),
                ty,
            ));
        }
        members.sort_by(|a, b| a.0.cmp(&b.0));
        members.dedup_by(|a, b| a.0 == b.0);
        let refs: Vec<(&str, TypeId)> = members.iter().map(|(n, t)| (n.as_str(), *t)).collect();
        records.push(f.record(&format!("{}Data{r}_t", NOUNS[r % NOUNS.len()]), &refs));
    }
    // Composite records nest leaf records and, for the array shape, arrays.
    let mut composites = Vec::new();
    for c in 0..12 {
        let a = records[rng.below(24) as usize];
        let b = records[rng.below(24) as usize];
        let mut members = vec![
            ("input".to_owned(), a),
            ("output".to_owned(), b),
            ("state".to_owned(), u8t),
        ];
        if shape == Shape::Arrays {
            let n = [4u64, 8, 16, 32, 64][rng.below(5) as usize];
            let channels = f.array(records[rng.below(24) as usize], &[n]);
            let grid = f.array(u16t, &[8, 16]);
            members.push(("channels".to_owned(), channels));
            members.push(("map".to_owned(), grid));
        }
        let refs: Vec<(&str, TypeId)> = members.iter().map(|(n, t)| (n.as_str(), *t)).collect();
        composites.push(f.record(&format!("{}Ctrl{c}_t", NOUNS[c % NOUNS.len()]), &refs));
    }
    let mut big = Vec::new();
    if shape == Shape::Arrays {
        for (i, &n) in [256u64, 1024, 4096].iter().enumerate() {
            big.push(f.array(composites[i], &[n]));
        }
    }
    let typedef = f.add(Ty::Typedef {
        name: "ctrl_t".into(),
        target: composites[0],
    });
    let mut total = 0u64;
    let mut address = 0x2000_0000u64;
    let mut index = 0usize;
    let mut sizes = HashMap::new();
    let mut unit = f.unit("module_0.c");
    while total < signals {
        if index % 4096 == 4095 {
            unit = f.unit(&format!("module_{}.c", index / 4096 + 1));
        }
        let pick = rng.below(100);
        let ty = if shape == Shape::Arrays && pick < 2 {
            big[rng.below(big.len() as u64) as usize]
        } else if pick < 10 {
            typedef
        } else if pick < 70 {
            composites[rng.below(12) as usize]
        } else if pick < 95 {
            records[rng.below(24) as usize]
        } else {
            scalars[rng.below(6) as usize]
        };
        let mut count = *sizes.entry(ty.0).or_insert_with(|| count_signals(&f, ty));
        // Keep large arrays within the requested size so that dataset
        // labels stay meaningful.
        let ty = if count > signals - total && big.contains(&ty) {
            let fallback = composites[rng.below(12) as usize];
            count = *sizes
                .entry(fallback.0)
                .or_insert_with(|| count_signals(&f, fallback));
            fallback
        } else {
            ty
        };
        let noun = NOUNS[index % NOUNS.len()];
        let name = format!(
            "{noun}_{}_{}",
            FIELDS[(index / NOUNS.len()) % FIELDS.len()],
            index
        );
        let size = f.size_of(ty);
        f.variable(unit, &name, ty, Some(address));
        address += size.next_multiple_of(8);
        total += count;
        index += 1;
    }
    f
}

/// Number of concrete signals of one variable of `ty` (itself included).
#[must_use]
pub fn count_signals(f: &Fixture, ty: TypeId) -> u64 {
    match &f.types[ty.0] {
        Ty::Base { .. } | Ty::Pointer(_) | Ty::Enum { .. } => 1,
        Ty::Struct { members, .. } | Ty::Union { members, .. } => {
            1 + members
                .iter()
                .filter(|m| m.name.is_some())
                .map(|m| count_signals(f, m.ty))
                .sum::<u64>()
        }
        Ty::Array { element, dims } => {
            1 + dims.iter().product::<u64>() * count_signals(f, *element)
        }
        Ty::Typedef { target, .. } | Ty::Const(target) | Ty::Volatile(target) => {
            count_signals(f, *target)
        }
    }
}

/// A hand-written firmware covering namespaces, duplicates, typedefs,
/// qualifiers, unions, anonymous members, nested and multi-dimensional
/// arrays, pointers and variables without static locations.
#[must_use]
pub fn rich() -> Fixture {
    let mut f = Fixture::default();
    let u8t = f.base("uint8_t", 1, encoding::UNSIGNED);
    let u16t = f.base("uint16_t", 2, encoding::UNSIGNED);
    let f32t = f.base("float", 4, encoding::FLOAT);
    let cf32 = f.add(Ty::Const(f32t));
    let vu16 = f.add(Ty::Volatile(u16t));
    let wheel = f.record(
        "Wheel",
        &[("speed", f32t), ("pressure", vu16), ("limit", cf32)],
    );
    let wheels = f.array(wheel, &[4]);
    let grid = f.array(u16t, &[2, 3]);
    let inner = f.array(u8t, &[3]);
    let nested = f.array(inner, &[2]);
    let anon = f.add(Ty::Struct {
        name: None,
        size: 2,
        members: vec![
            Member {
                name: Some("lo".into()),
                ty: u8t,
                offset: 0,
                bits: None,
            },
            Member {
                name: Some("hi".into()),
                ty: u8t,
                offset: 1,
                bits: None,
            },
        ],
    });
    let raw = f.add(Ty::Union {
        name: Some("Raw".into()),
        size: 2,
        members: vec![
            Member {
                name: Some("word".into()),
                ty: u16t,
                offset: 0,
                bits: None,
            },
            Member {
                name: Some("bytes".into()),
                ty: anon,
                offset: 0,
                bits: None,
            },
            Member {
                name: None,
                ty: u8t,
                offset: 0,
                bits: None,
            },
        ],
    });
    let car = f.record(
        "Car",
        &[
            ("wheels", wheels),
            ("grid", grid),
            ("nested", nested),
            ("raw", raw),
            ("rpm", u16t),
        ],
    );
    let car_t = f.add(Ty::Typedef {
        name: "car_t".into(),
        target: car,
    });
    let ptr = f.add(Ty::Pointer(car));
    let big = f.array(wheel, &[300]);
    let a = f.unit("a.c");
    f.variable(a, "car", car_t, Some(0x1000));
    f.variable(a, "engineRpm", u16t, Some(0x2000));
    f.variable(a, "active", ptr, Some(0x2010));
    f.variable(a, "fleet", big, Some(0x3000));
    f.variable(a, "noLocation", f32t, None);
    f.units[a].items.push(Item::Namespace {
        name: "ctrl".into(),
        items: vec![Item::Variable {
            name: "engineRpm".into(),
            ty: u16t,
            address: Some(0x2100),
        }],
    });
    let b = f.unit("b.c");
    // Duplicate qualified path in another unit: ambiguous by path.
    f.variable(b, "engineRpm", u16t, Some(0x2200));
    f.variable(b, "\u{dc}n\u{ef}code_\u{212A}elvin", f32t, Some(0x2300));
    f
}
