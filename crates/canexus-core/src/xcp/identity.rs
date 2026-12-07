//! ELF build identity and explicit ECU comparison, independent of file schema.
//!
//! A GNU build ID is an identifier supplied by a linker, not a signature or
//! proof of the complete running firmware. The ECU must implement an agreed
//! vendor-specific GET_ID contract to expose the same identifier.

use super::{ByteOrder, MAX_IDENTITY_BYTES};

const MAX_HEADERS: u64 = 65_535;
const MAX_NOTES: usize = 65_536;
const MAX_BUILD_ID_BYTES: usize = MAX_IDENTITY_BYTES / 2;

/// Failure to extract a trustworthy ELF build-ID note.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElfIdentityError {
    NotElf,
    UnsupportedClass(u8),
    UnsupportedByteOrder(u8),
    InvalidVersion,
    InvalidHeader,
    UnsupportedExtendedNumbering,
    InvalidTable,
    InvalidNote,
    LimitExceeded,
    ConflictingBuildIds,
}

#[derive(Clone, Copy)]
pub(super) enum Class {
    Elf32,
    Elf64,
}

pub(super) struct Reader<'a> {
    bytes: &'a [u8],
    pub(super) order: ByteOrder,
    pub(super) class: Class,
}

impl<'a> Reader<'a> {
    pub(super) fn range(&self, offset: u64, size: u64) -> Result<&'a [u8], ElfIdentityError> {
        let start = usize::try_from(offset).map_err(|_| ElfIdentityError::InvalidTable)?;
        let size = usize::try_from(size).map_err(|_| ElfIdentityError::InvalidTable)?;
        self.bytes
            .get(
                start
                    ..start
                        .checked_add(size)
                        .ok_or(ElfIdentityError::InvalidTable)?,
            )
            .ok_or(ElfIdentityError::InvalidTable)
    }

    pub(super) fn u16(&self, offset: u64) -> Result<u16, ElfIdentityError> {
        let bytes = self.range(offset, 2)?.try_into().unwrap();
        Ok(match self.order {
            ByteOrder::LittleEndian => u16::from_le_bytes(bytes),
            ByteOrder::BigEndian => u16::from_be_bytes(bytes),
        })
    }

    pub(super) fn u32(&self, offset: u64) -> Result<u32, ElfIdentityError> {
        let bytes = self.range(offset, 4)?.try_into().unwrap();
        Ok(match self.order {
            ByteOrder::LittleEndian => u32::from_le_bytes(bytes),
            ByteOrder::BigEndian => u32::from_be_bytes(bytes),
        })
    }

    pub(super) fn word(&self, offset: u64) -> Result<u64, ElfIdentityError> {
        match self.class {
            Class::Elf32 => self.u32(offset).map(u64::from),
            Class::Elf64 => {
                let bytes = self.range(offset, 8)?.try_into().unwrap();
                Ok(match self.order {
                    ByteOrder::LittleEndian => u64::from_le_bytes(bytes),
                    ByteOrder::BigEndian => u64::from_be_bytes(bytes),
                })
            }
        }
    }

    fn table(
        &self,
        offset: u64,
        entry_size: u64,
        count: u64,
        minimum: u64,
    ) -> Result<(), ElfIdentityError> {
        if count == 0 {
            return Ok(());
        }
        if count > MAX_HEADERS {
            return Err(ElfIdentityError::LimitExceeded);
        }
        if offset == 0 || entry_size < minimum {
            return Err(ElfIdentityError::InvalidTable);
        }
        let size = entry_size
            .checked_mul(count)
            .ok_or(ElfIdentityError::InvalidTable)?;
        self.range(offset, size)?;
        Ok(())
    }

    fn notes(
        &self,
        offset: u64,
        size: u64,
        alignment: u64,
        result: &mut Option<&'a [u8]>,
        budget: &mut usize,
    ) -> Result<(), ElfIdentityError> {
        let area = self.range(offset, size)?;
        // GNU notes use four-byte alignment; some ELF64 note areas use eight.
        let alignment = match alignment {
            0 | 1 | 2 | 4 => 4,
            8 => 8,
            _ => return Err(ElfIdentityError::InvalidNote),
        };
        let reader = Reader {
            bytes: area,
            order: self.order,
            class: self.class,
        };
        let mut cursor = 0u64;
        while cursor < size {
            *budget = budget
                .checked_sub(1)
                .ok_or(ElfIdentityError::LimitExceeded)?;
            if size - cursor < 12 {
                return Err(ElfIdentityError::InvalidNote);
            }
            let name_size = u64::from(reader.u32(cursor)?);
            let desc_size = u64::from(reader.u32(cursor + 4)?);
            let kind = reader.u32(cursor + 8)?;
            let name_start = cursor + 12;
            let name_end = name_start
                .checked_add(name_size)
                .ok_or(ElfIdentityError::InvalidNote)?;
            let desc_start = align(name_end, alignment)?;
            let desc_end = desc_start
                .checked_add(desc_size)
                .ok_or(ElfIdentityError::InvalidNote)?;
            let next = align(desc_end, alignment)?;
            if next > size {
                return Err(ElfIdentityError::InvalidNote);
            }
            let name = reader.range(name_start, name_size)?;
            if kind == 3 && name == b"GNU\0" {
                let id = reader.range(desc_start, desc_size)?;
                if id.is_empty() || id.len() > MAX_BUILD_ID_BYTES {
                    return Err(ElfIdentityError::InvalidNote);
                }
                if result.is_some_and(|previous| previous != id) {
                    return Err(ElfIdentityError::ConflictingBuildIds);
                }
                *result = Some(id);
            }
            cursor = next;
        }
        Ok(())
    }
}

fn align(value: u64, alignment: u64) -> Result<u64, ElfIdentityError> {
    value
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
        .ok_or(ElfIdentityError::InvalidNote)
}

pub(super) struct ElfHeader<'a> {
    pub(super) reader: Reader<'a>,
    pub(super) file_type: u16,
    ph_offset: u64,
    ph_size: u64,
    ph_count: u64,
    pub(super) sh_offset: u64,
    pub(super) sh_size: u64,
    pub(super) sh_count: u64,
}

pub(super) fn parse_elf(bytes: &[u8]) -> Result<ElfHeader<'_>, ElfIdentityError> {
    if !bytes.starts_with(b"\x7fELF") {
        return Err(ElfIdentityError::NotElf);
    }
    let ident = bytes.get(..16).ok_or(ElfIdentityError::InvalidHeader)?;
    let class = match ident[4] {
        1 => Class::Elf32,
        2 => Class::Elf64,
        value => return Err(ElfIdentityError::UnsupportedClass(value)),
    };
    let order = match ident[5] {
        1 => ByteOrder::LittleEndian,
        2 => ByteOrder::BigEndian,
        value => return Err(ElfIdentityError::UnsupportedByteOrder(value)),
    };
    if ident[6] != 1 {
        return Err(ElfIdentityError::InvalidVersion);
    }
    let reader = Reader {
        bytes,
        order,
        class,
    };
    let (header, ph_offset, sh_offset, ph_size, sh_size, ph_min, sh_min) = match class {
        Class::Elf32 => (52, 28, 32, 42, 46, 32, 40),
        Class::Elf64 => (64, 32, 40, 54, 58, 56, 64),
    };
    if bytes.len() < header || usize::from(reader.u16(ph_size - 2)?) != header {
        return Err(ElfIdentityError::InvalidHeader);
    }
    if reader.u32(20)? != 1 {
        return Err(ElfIdentityError::InvalidVersion);
    }
    let ph_offset = reader.word(ph_offset)?;
    let sh_offset = reader.word(sh_offset)?;
    let ph_size = u64::from(reader.u16(ph_size)?);
    let sh_size = u64::from(reader.u16(sh_size)?);
    let (ph_count, sh_count) = match class {
        Class::Elf32 => (reader.u16(44)?, reader.u16(48)?),
        Class::Elf64 => (reader.u16(56)?, reader.u16(60)?),
    };
    if ph_count == u16::MAX || (sh_count == 0 && sh_offset != 0) {
        return Err(ElfIdentityError::UnsupportedExtendedNumbering);
    }
    let ph_count = u64::from(ph_count);
    let sh_count = u64::from(sh_count);
    reader.table(ph_offset, ph_size, ph_count, ph_min)?;
    reader.table(sh_offset, sh_size, sh_count, sh_min)?;
    Ok(ElfHeader {
        file_type: reader.u16(16)?,
        reader,
        ph_offset,
        ph_size,
        ph_count,
        sh_offset,
        sh_size,
        sh_count,
    })
}

/// Extracts the GNU build-ID bytes from ELF32/ELF64 section or program notes.
///
/// Both byte orders are supported. Identical duplicate notes are accepted;
/// contradictory notes, truncated tables and extended table numbering are
/// rejected explicitly. No file I/O, allocation, section-name lookup or DWARF
/// parsing is performed. A valid ELF without a GNU build ID returns `None`.
pub fn elf_build_id(bytes: &[u8]) -> Result<Option<&[u8]>, ElfIdentityError> {
    let ElfHeader {
        reader,
        ph_offset,
        ph_size,
        ph_count,
        sh_offset,
        sh_size,
        sh_count,
        ..
    } = parse_elf(bytes)?;
    let class = reader.class;
    let mut result = None;
    let mut budget = MAX_NOTES;
    for index in 0..ph_count {
        let entry = ph_offset + index * ph_size;
        if reader.u32(entry)? == 4 {
            let (offset, size, alignment) = match class {
                Class::Elf32 => (4, 16, 28),
                Class::Elf64 => (8, 32, 48),
            };
            reader.notes(
                reader.word(entry + offset)?,
                reader.word(entry + size)?,
                reader.word(entry + alignment)?,
                &mut result,
                &mut budget,
            )?;
        }
    }
    for index in 0..sh_count {
        let entry = sh_offset + index * sh_size;
        if reader.u32(entry + 4)? == 7 {
            let (offset, size, alignment) = match class {
                Class::Elf32 => (16, 20, 32),
                Class::Elf64 => (24, 32, 48),
            };
            reader.notes(
                reader.word(entry + offset)?,
                reader.word(entry + size)?,
                reader.word(entry + alignment)?,
                &mut result,
                &mut budget,
            )?;
        }
    }
    Ok(result)
}

/// Explicit vendor-specific contract: the ECU reports the GNU build ID as
/// hexadecimal ASCII without a prefix, terminator or whitespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildIdContract {
    kind: u8,
}

impl BuildIdContract {
    /// Descriptive ID 0 and reserved/A2L types cannot establish this contract.
    #[must_use]
    pub const fn new(kind: u8) -> Option<Self> {
        if kind >= 128 {
            Some(Self { kind })
        } else {
            None
        }
    }

    /// The configured GET_ID type to request.
    #[must_use]
    pub const fn kind(self) -> u8 {
        self.kind
    }

    /// Compares the ELF note to a complete, correctly routed ECU identity.
    ///
    /// The caller must pass only a completed transfer from the current ECU
    /// session. Partial/failed transfers must be passed as unavailable.
    /// No match grants write authorization or proves code authenticity.
    #[must_use]
    pub fn compare(
        self,
        elf_id: Option<&[u8]>,
        ecu: Option<CompleteIdentity<'_>>,
    ) -> Compatibility {
        let Some(expected) = elf_id.filter(|id| !id.is_empty() && id.len() <= MAX_BUILD_ID_BYTES)
        else {
            return Compatibility::Unknown(UnknownReason::MissingArtifactIdentity);
        };
        let Some(ecu) = ecu else {
            return Compatibility::Unknown(UnknownReason::MissingEcuIdentity);
        };
        if ecu.kind != self.kind {
            return Compatibility::Unknown(UnknownReason::DifferentIdentityKind);
        }
        if ecu.bytes.is_empty()
            || ecu.bytes.len() > MAX_IDENTITY_BYTES
            || !ecu.bytes.len().is_multiple_of(2)
            || !ecu.bytes.iter().all(u8::is_ascii_hexdigit)
        {
            return Compatibility::Unknown(UnknownReason::MalformedEcuIdentity);
        }
        if ecu.bytes.len() != expected.len() * 2 {
            return Compatibility::Mismatch;
        }
        if ecu
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .zip(expected)
            .all(|(pair, expected)| (hex(pair[0]) << 4 | hex(pair[1])) == *expected)
        {
            Compatibility::Match
        } else {
            Compatibility::Mismatch
        }
    }
}

fn hex(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        b'A'..=b'F' => byte - b'A' + 10,
        _ => unreachable!("hexadecimal input was validated"),
    }
}

/// A complete identity received from one current, exclusively routed session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompleteIdentity<'a> {
    pub kind: u8,
    pub bytes: &'a [u8],
}

/// Compatibility of the explicitly selected build identity, not of all
/// calibration addresses or ECU capabilities.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Compatibility {
    Match,
    Mismatch,
    Unknown(UnknownReason),
}

/// Why available observations cannot establish build compatibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnknownReason {
    MissingArtifactIdentity,
    MissingEcuIdentity,
    DifferentIdentityKind,
    MalformedEcuIdentity,
}
