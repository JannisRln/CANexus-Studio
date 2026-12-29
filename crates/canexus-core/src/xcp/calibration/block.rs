//! Arrays and data blocks of a prepared ELF plan.
//!
//! A block is one variable that is read and written element by element with
//! SHORT_UPLOAD and DOWNLOAD, next to the measured signals of the same
//! session. It follows the rules of a single value: the ELF decides the
//! element type, address and memory, the plan's identity evidence is required
//! for every command, and nothing is rounded, clipped or repeated. Elements
//! are read one after the other, so a block the ECU changes meanwhile is not
//! a snapshot of one instant.

use std::sync::Arc;

use super::{
    identity, CalibrationSession, CodecError, Command, Compatibility, Error, IdentityEvidence,
    MappedScalar, PreparedDaq, PreparedIdentity, RawValue, Session, SymbolRef, TxContext,
    WriteBlock, MAX_CLASSIC_WRITE,
};
use crate::xcp::{
    dwarf::Kind,
    metadata::{self, Step, SymbolKey},
    scalar::{Codec, ScalarType, Width},
    ByteOrder,
};

/// Most elements of one block; a larger variable is refused, never cut off.
pub const MAX_BLOCK_ELEMENTS: usize = 16_384;
/// Most blocks of one plan.
pub const MAX_BLOCKS: usize = 16;
/// Deepest nesting of array dimensions.
const MAX_RANK: usize = 8;

/// Why a variable cannot be used as a block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockError {
    /// Not found, ambiguous, or without a fixed address in the ELF.
    Unresolved,
    /// No configured address range covers the complete variable.
    NotMapped,
    /// More than [`MAX_BLOCK_ELEMENTS`] elements.
    TooLarge(u64),
    /// One element does not fit into one Classic CAN response.
    ElementTooLarge,
    /// An array without a fixed length or a contiguous layout.
    UnsupportedLayout,
}

impl std::fmt::Display for BlockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unresolved => {
                f.write_str("The firmware has no unique variable with this name and a fixed address")
            }
            Self::NotMapped => f.write_str("Outside the ECU's configured address ranges"),
            Self::TooLarge(elements) => write!(
                f,
                "{elements} elements; at most {MAX_BLOCK_ELEMENTS} can be shown. Choose a part of the variable."
            ),
            Self::ElementTooLarge => {
                f.write_str("8-byte elements cannot be read in one piece on Classic CAN")
            }
            Self::UnsupportedLayout => {
                f.write_str("The array has no fixed length or its elements are not contiguous")
            }
        }
    }
}

/// One resolved block. Like [`PreparedDaq`] it grants no permission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PreparedBlock {
    first: MappedScalar,
    count: usize,
    dimensions: Arc<[u32]>,
    write: Result<(), WriteBlock>,
    raw: bool,
}

impl PreparedBlock {
    /// Type of one element.
    #[must_use]
    pub const fn kind(&self) -> ScalarType {
        self.first.codec().kind()
    }

    /// Number of elements in all dimensions.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.count
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Lengths of the dimensions, outermost first. The last index runs
    /// fastest in memory.
    #[must_use]
    pub fn dimensions(&self) -> &Arc<[u32]> {
        &self.dimensions
    }

    /// ECU address of the first element.
    #[must_use]
    pub const fn address(&self) -> u32 {
        self.first.address()
    }

    /// The variable's own type has no supported encoding, for example a
    /// structure: its bytes are shown and cannot be written.
    #[must_use]
    pub const fn raw(&self) -> bool {
        self.raw
    }

    /// Why the elements cannot be written, if so. `Ok` grants no permission:
    /// ECU protection and the live session decide.
    pub const fn write(&self) -> Result<(), WriteBlock> {
        self.write
    }

    /// Whole elements one response of `max_cto` bytes carries.
    #[must_use]
    pub fn read_chunk(&self, max_cto: usize) -> usize {
        max_cto.saturating_sub(1) / self.kind().bytes()
    }

    /// Whole elements one DOWNLOAD on Classic CAN carries.
    #[must_use]
    pub fn write_chunk(&self) -> usize {
        MAX_CLASSIC_WRITE / self.kind().bytes()
    }

    /// Decodes the bytes of consecutive elements.
    pub fn decode(&self, bytes: &[u8]) -> Result<Vec<RawValue>, Error> {
        let size = self.kind().bytes();
        if !bytes.len().is_multiple_of(size) {
            return Err(CodecError::WrongLength {
                expected: size,
                actual: bytes.len(),
            }
            .into());
        }
        bytes
            .chunks_exact(size)
            .map(|element| Ok(self.first.codec().decode(element)?))
            .collect()
    }

    /// ECU address of `count` elements from `first`, if they all exist.
    fn span(&self, first: usize, count: usize) -> Result<u32, Error> {
        if count == 0 || first.checked_add(count).is_none_or(|end| end > self.count) {
            return Err(Error::UnexpectedResponse);
        }
        // Preparation proved that the whole block fits the address range.
        u32::try_from(first * self.kind().bytes())
            .ok()
            .and_then(|offset| self.first.address().checked_add(offset))
            .ok_or(Error::UnexpectedResponse)
    }
}

impl CalibrationSession<'_> {
    /// Resolves one array, or any other variable as its bytes, while the ELF
    /// snapshot is borrowed. `artifact` must be the exact bytes this session
    /// was created from.
    pub fn prepare_block(
        &self,
        selector: &SymbolKey,
        artifact: &[u8],
    ) -> Result<PreparedBlock, BlockError> {
        let catalog = self.catalog.get();
        if !catalog.matches_source(artifact, self.config.dwarf_limits) {
            return Err(BlockError::Unresolved);
        }
        let resolve =
            |key: &SymbolKey| metadata::resolve(catalog, key).map_err(|_| BlockError::Unresolved);
        let whole = resolve(selector)?;
        let start = whole.address_candidate();
        // Follow nested arrays to the first and the last element.
        let (mut first, mut last) = (selector.clone(), selector.clone());
        let mut dimensions = Vec::new();
        loop {
            let ty = resolve(&first)?.ty();
            if ty.kind != Kind::Array {
                break;
            }
            let extents = catalog
                .array_extents(ty.id)
                .map_err(|_| BlockError::UnsupportedLayout)?;
            if extents.is_empty() || extents.contains(&0) {
                return Err(BlockError::UnsupportedLayout);
            }
            for &extent in &extents {
                dimensions.push(u32::try_from(extent).map_err(|_| BlockError::TooLarge(extent))?);
            }
            if dimensions.len() > MAX_RANK {
                return Err(BlockError::UnsupportedLayout);
            }
            first.steps.push(Step::Element {
                ordinals: vec![0; extents.len()],
            });
            last.steps.push(Step::Element {
                ordinals: extents.iter().map(|extent| extent - 1).collect(),
            });
        }
        let first = SymbolRef::Direct { selector: first };
        let count = dimensions
            .iter()
            .try_fold(1_u64, |total, &extent| total.checked_mul(u64::from(extent)))
            .ok_or(BlockError::TooLarge(u64::MAX))?;
        let (codec, count, raw) = match self.target(&first, false) {
            Ok(target) => {
                let codec = target.mapped.codec();
                let size = codec.kind().bytes() as u64;
                let end = resolve(&last)?.address_candidate();
                if count
                    .checked_mul(size)
                    .and_then(|bytes| start.checked_add(bytes))
                    != end.checked_add(size)
                {
                    return Err(BlockError::UnsupportedLayout);
                }
                (codec, count, false)
            }
            Err(Error::UnsupportedType) => {
                let bytes = whole.byte_size();
                dimensions = vec![u32::try_from(bytes).map_err(|_| BlockError::TooLarge(bytes))?];
                let codec = Codec::new(ScalarType::Unsigned(Width::One), ByteOrder::LittleEndian);
                (codec, bytes, true)
            }
            Err(_) => return Err(BlockError::NotMapped),
        };
        if count > MAX_BLOCK_ELEMENTS as u64 {
            return Err(BlockError::TooLarge(count));
        }
        if count == 0 {
            return Err(BlockError::UnsupportedLayout);
        }
        let size = codec.kind().bytes() as u64;
        if size > MAX_CLASSIC_WRITE as u64 {
            return Err(BlockError::ElementTooLarge);
        }
        // `count` and `size` are small now, so only the address can overflow.
        let end = start
            .checked_add(count * size)
            .ok_or(BlockError::NotMapped)?;
        // One range must hold the first and the last element, so that every
        // address between them is a configured one.
        let (mapped, map) = self
            .config
            .maps
            .iter()
            .filter(|map| map.readable)
            .find_map(|map| {
                map.mapping.map(end - size, codec).ok()?;
                Some((map.mapping.map(start, codec).ok()?, map))
            })
            .ok_or(BlockError::NotMapped)?;
        // Blocks are addressed byte by byte.
        if usize::from(mapped.elements()) != codec.kind().bytes() {
            return Err(BlockError::UnsupportedLayout);
        }
        let write = if raw {
            Err(WriteBlock::UnsupportedType)
        } else if !map.writable {
            Err(if self.declared_constant(&first) {
                WriteBlock::ReadOnly
            } else {
                WriteBlock::MeasureOnly
            })
        } else {
            let writable = identity::elf_writable_ranges(artifact).unwrap_or_default();
            self.write_target(&first, &writable).and_then(|_| {
                writable
                    .iter()
                    .any(|&(base, length)| {
                        start >= base && base.checked_add(length).is_some_and(|limit| end <= limit)
                    })
                    .then_some(())
                    .ok_or(WriteBlock::ReadOnly)
            })
        };
        Ok(PreparedBlock {
            first: mapped,
            count: count as usize,
            dimensions: dimensions.into(),
            write,
            raw,
        })
    }
}

impl PreparedDaq {
    /// Adds blocks to the plan. A block that cannot be used keeps its place
    /// and reason and does not affect the others.
    #[must_use]
    pub fn with_blocks(mut self, mut blocks: Vec<Result<PreparedBlock, BlockError>>) -> Self {
        if self.identity == PreparedIdentity::Unverified {
            for block in blocks.iter_mut().flatten() {
                block.write = block.write.and(Err(WriteBlock::IdentityUnchecked));
            }
        }
        self.blocks = blocks;
        self
    }

    /// The plan's blocks in the order they were added.
    #[must_use]
    pub fn blocks(&self) -> &[Result<PreparedBlock, BlockError>] {
        &self.blocks
    }

    /// One usable block by its position.
    #[must_use]
    pub fn block(&self, block: usize) -> Option<&PreparedBlock> {
        self.blocks.get(block)?.as_ref().ok()
    }

    /// Begins the read of `count` consecutive elements from `first`, at most
    /// [`PreparedBlock::read_chunk`]. Like [`Self::poll`] it needs matching
    /// identity evidence of the exact session and changes nothing in the ECU.
    pub fn read_block(
        &self,
        session: &mut Session,
        block: usize,
        first: usize,
        count: usize,
        identity: IdentityEvidence<'_>,
    ) -> Result<Command, Error> {
        if self.compare(identity) != Compatibility::Match {
            return Err(Error::DynamicDaqIdentityRequired);
        }
        let block = self.block(block).ok_or(Error::ReadDenied)?;
        block.first.check_session(session)?;
        let address = block.span(first, count)?;
        let bytes =
            u8::try_from(count * block.kind().bytes()).map_err(|_| Error::UnexpectedResponse)?;
        Ok(session.short_upload(address, block.first.extension(), bytes)?)
    }

    /// Stages exact values for consecutive elements from `first`, at most
    /// [`PreparedBlock::write_chunk`]. [`Self::commit_write`] sends them.
    pub fn prepare_block_write(
        &self,
        session: &mut Session,
        block: usize,
        first: usize,
        values: &[RawValue],
        identity: IdentityEvidence<'_>,
        context: TxContext,
    ) -> Result<Command, Error> {
        let access = self.write_access(identity, context)?;
        let block = self.block(block).ok_or(Error::WriteDenied)?;
        block.write.map_err(|_| Error::WriteDenied)?;
        session.discard_prepared_write()?;
        block.first.check_session(session)?;
        let address = block.span(first, values.len())?;
        let mut bytes = Vec::with_capacity(values.len() * block.kind().bytes());
        for &value in values {
            let finite = match value {
                RawValue::Float32Bits(bits) => f32::from_bits(bits).is_finite(),
                RawValue::Float64Bits(bits) => f64::from_bits(bits).is_finite(),
                _ => true,
            };
            if !finite {
                return Err(CodecError::NonFinite.into());
            }
            bytes.extend_from_slice(block.first.codec().encode(value)?.as_bytes());
        }
        if bytes.len() > MAX_CLASSIC_WRITE {
            return Err(Error::WriteDenied);
        }
        Ok(session.prepare_write(address, block.first.extension(), &bytes, access)?)
    }
}
