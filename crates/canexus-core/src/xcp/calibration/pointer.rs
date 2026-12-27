//! Signals behind pointers.
//!
//! The ELF gives the way to such a signal: the pointers and the offsets
//! between them. The addresses exist only in the running ECU, so a session
//! reads the pointers before it configures DAQ and again while it measures
//! ([`Pointers`]). A pointer is used only while it leads to a complete object
//! of its type inside the configured address ranges. When one changes, the
//! addresses behind it are no longer available until it was read again; the
//! host must then stop using values of the old address (REQ-XCP-ELF-009).
//!
//! A pointer holds an address of the program, like the ELF, so the same
//! ranges translate it into an XCP address.

use std::sync::Arc;

use canexus_firmware_debug::pointer::{is_plain, resolve_path};

use super::{
    super::{
        dwarf::Kind,
        dynamic_daq::{ListRequest, Signal, Target},
        metadata::{Metadata, SymbolRef},
        scalar::{ElementMap, MapError, MappedScalar, ScalarType, Width},
    },
    CalibrationSession, Codec, Command, Compatibility, Error, IdentityEvidence, PreparedDaq,
    RawValue, Session,
};

/// Most different pointers of one plan.
pub const MAX_POINTERS: usize = 64;

/// One byte of target memory.
const BYTE: Codec = Codec::new(
    ScalarType::Unsigned(Width::One),
    super::super::ByteOrder::LittleEndian,
);

/// Where a pointer or value is.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Fixed(MappedScalar),
    Behind {
        /// Position of the pointer in [`Chains::pointers`].
        pointer: usize,
        /// Offset inside the object it refers to.
        offset: u64,
        codec: Codec,
    },
}

/// One pointer to read.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pointer {
    place: Place,
    target_size: u64,
    alignment: u64,
}

/// A signal behind a pointer.
#[derive(Clone, Copy, Debug)]
struct Indirect {
    id: u64,
    pointer: usize,
    offset: u64,
    codec: Codec,
    conversion: super::super::metadata::Conversion,
}

/// Pointers of a plan, each after the one that leads to it, and the signals
/// behind them. Signals that share a way share its pointers.
#[derive(Debug, Default)]
pub(super) struct Chains {
    pointers: Vec<Pointer>,
    signals: Vec<Indirect>,
    /// Ranges of the ECU that may be read.
    ranges: Vec<ElementMap>,
}

/// Why a signal behind a pointer has no address now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerFault {
    /// Not read yet, or not since a pointer before it changed.
    Unread,
    Null,
    Misaligned(u64),
    /// No configured range covers the complete object.
    OutsideRanges,
    /// XCP error code of the ECU.
    Refused(u8),
}

impl std::fmt::Display for PointerFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unread => f.write_str("the pointer was not read yet"),
            Self::Null => f.write_str("the pointer is null"),
            Self::Misaligned(alignment) => write!(
                f,
                "the pointer is invalid: not a multiple of {alignment}, which its type needs"
            ),
            Self::OutsideRanges => {
                f.write_str("the pointer leads outside the ECU's configured address ranges")
            }
            Self::Refused(code) => {
                write!(
                    f,
                    "the ECU refused to read the pointer (error 0x{code:02X})"
                )
            }
        }
    }
}

/// Values of a plan's pointers as last read in one session. It is never kept
/// for another session.
#[derive(Clone, Debug)]
pub struct Pointers {
    chains: Arc<Chains>,
    values: Vec<Result<u64, PointerFault>>,
}

impl Pointers {
    /// How many pointers there are to read, one after the other.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Takes what the ECU answered for a pointer: its bytes, or the error
    /// code. Returns whether anything behind this pointer moved.
    pub fn accept(&mut self, pointer: usize, answer: Result<&[u8], u8>) -> Result<bool, Error> {
        let codec = match self.chains.pointers.get(pointer) {
            Some(Pointer {
                place: Place::Fixed(mapped),
                ..
            }) => mapped.codec(),
            Some(Pointer {
                place: Place::Behind { codec, .. },
                ..
            }) => *codec,
            None => return Err(Error::UnexpectedResponse),
        };
        let value = match answer {
            Ok(bytes) => match codec.decode(bytes)? {
                RawValue::Unsigned(value) => Ok(value),
                _ => return Err(Error::UnexpectedResponse),
            },
            Err(code) => Err(PointerFault::Refused(code)),
        };
        if self.values[pointer] == value {
            return Ok(false);
        }
        self.values[pointer] = value;
        // Pointers inside the object must be read again at its new address.
        let mut moved = vec![false; self.values.len()];
        moved[pointer] = true;
        for (at, next) in self.chains.pointers.iter().enumerate().skip(pointer + 1) {
            if matches!(next.place, Place::Behind { pointer, .. } if moved[pointer]) {
                moved[at] = true;
                self.values[at] = Err(PointerFault::Unread);
            }
        }
        Ok(true)
    }

    /// Address of a signal behind a pointer; `None` for every other signal.
    #[must_use]
    pub fn address(&self, id: u64) -> Option<Result<MappedScalar, PointerFault>> {
        let signal = self.chains.signal(id)?;
        Some(self.locate(signal.pointer, signal.offset, signal.codec))
    }

    /// Place behind a pointer, if that pointer can be followed now.
    fn locate(
        &self,
        pointer: usize,
        offset: u64,
        codec: Codec,
    ) -> Result<MappedScalar, PointerFault> {
        let Pointer {
            place,
            target_size,
            alignment,
        } = self.chains.pointers[pointer];
        if let Place::Behind { pointer, .. } = place {
            // The way to this pointer must be valid as well.
            self.locate(pointer, 0, BYTE)?;
        }
        let value = self.values[pointer]?;
        if value == 0 {
            return Err(PointerFault::Null);
        }
        if !value.is_multiple_of(alignment.max(1)) {
            return Err(PointerFault::Misaligned(alignment));
        }
        // One range must hold the first and the last byte, so that every
        // address between them is a configured one.
        value
            .checked_add(target_size.saturating_sub(1))
            .and_then(|last| {
                self.chains
                    .ranges
                    .iter()
                    .find(|range| range.map(value, BYTE).is_ok() && range.map(last, BYTE).is_ok())
            })
            .and_then(|range| range.map(value.checked_add(offset)?, codec).ok())
            .ok_or(PointerFault::OutsideRanges)
    }
}

impl Chains {
    fn signal(&self, id: u64) -> Option<&Indirect> {
        self.signals.iter().find(|signal| signal.id == id)
    }

    /// Position of a pointer, added if no other signal needs it.
    fn pointer(&mut self, pointer: Pointer) -> Result<usize, Error> {
        if let Some(at) = self.pointers.iter().position(|known| *known == pointer) {
            return Ok(at);
        }
        if self.pointers.len() == MAX_POINTERS {
            return Err(Error::TooManyPointers);
        }
        self.pointers.push(pointer);
        Ok(self.pointers.len() - 1)
    }
}

impl CalibrationSession<'_> {
    /// Splits signals into those with a fixed address and those behind
    /// pointers.
    pub(super) fn chains<'s>(
        &self,
        signals: &[Signal<'s>],
    ) -> Result<(Vec<Signal<'s>>, Chains), Error> {
        let mut chains = Chains {
            ranges: self
                .config
                .maps
                .iter()
                .filter(|map| map.readable)
                .map(|map| map.mapping)
                .collect(),
            ..Chains::default()
        };
        let mut fixed = Vec::new();
        for signal in signals {
            if !self.follow(signal, &mut chains)? {
                fixed.push(*signal);
            }
        }
        Ok((fixed, chains))
    }

    /// Adds a signal behind a pointer. `false` for every other signal.
    fn follow(&self, signal: &Signal<'_>, chains: &mut Chains) -> Result<bool, Error> {
        let SymbolRef::Direct { selector } = signal.symbol else {
            return Ok(false);
        };
        if !selector.follows_pointers() {
            return Ok(false);
        }
        let path = resolve_path(self.catalog.get(), selector).map_err(Error::Resolve)?;
        let mut before = None;
        for link in &path.links {
            let codec = self.codec(&link.pointer, true)?;
            let at = link.pointer.address_candidate();
            let place = match before {
                None => Place::Fixed(self.map(at, codec, false)?),
                Some(pointer) => Place::Behind {
                    pointer,
                    offset: at,
                    codec,
                },
            };
            before = Some(chains.pointer(Pointer {
                place,
                target_size: link.target_size,
                alignment: link.alignment,
            })?);
        }
        let metadata: Metadata = self.semantics(signal.symbol)?;
        chains.signals.push(Indirect {
            id: signal.id,
            pointer: before.ok_or(Error::UnsupportedType)?,
            offset: path.value.address_candidate(),
            codec: self.codec(&path.value, true)?,
            conversion: metadata.conversion,
        });
        Ok(true)
    }

    /// Encoding of a plain pointer that is read in one piece.
    pub(super) fn pointer_codec(
        &self,
        resolved: &super::super::metadata::Resolved<'_, '_>,
    ) -> Result<Codec, Error> {
        let catalog = self.catalog.get();
        if resolved.ty().kind != Kind::Pointer || !is_plain(catalog, resolved.selected_type()) {
            return Err(Error::UnsupportedType);
        }
        let codec = Codec::for_address(catalog, resolved.byte_size())?;
        let requested = codec.kind().bytes();
        let maximum = usize::from(self.config.max_cto).saturating_sub(1);
        if requested > maximum {
            return Err(super::super::Error::ReadTooLarge { requested, maximum }.into());
        }
        Ok(codec)
    }
}

impl PreparedDaq {
    /// The pointers of this plan for a new session, none of them read.
    #[must_use]
    pub fn pointers(&self) -> Pointers {
        Pointers {
            values: vec![Err(PointerFault::Unread); self.chains.pointers.len()],
            chains: Arc::clone(&self.chains),
        }
    }

    /// Begins the read of one pointer. Like [`Self::poll`], this needs
    /// matching identity evidence of the exact session. `None` if the pointers
    /// before it lead nowhere.
    pub fn read_pointer(
        &self,
        session: &mut Session,
        pointers: &Pointers,
        pointer: usize,
        identity: IdentityEvidence<'_>,
    ) -> Result<Option<Command>, Error> {
        self.check(pointers, identity)?;
        let place = self
            .chains
            .pointers
            .get(pointer)
            .ok_or(Error::UnexpectedResponse)?
            .place;
        let mapped = match place {
            Place::Fixed(mapped) => mapped,
            Place::Behind {
                pointer,
                offset,
                codec,
            } => match pointers.locate(pointer, offset, codec) {
                Ok(mapped) => mapped,
                Err(_) => return Ok(None),
            },
        };
        Ok(Some(mapped.read(session)?))
    }

    /// The lists that can be configured now: signals without an address are
    /// left out, and so are lists that would be empty.
    #[must_use]
    pub fn reachable(&self, lists: &[ListRequest], pointers: &Pointers) -> Vec<ListRequest> {
        lists
            .iter()
            .map(|list| ListRequest {
                spec: list.spec,
                signals: list
                    .signals
                    .iter()
                    .copied()
                    .filter(|&id| pointers.address(id).is_none_or(|address| address.is_ok()))
                    .collect(),
            })
            .filter(|list| !list.signals.is_empty())
            .zip(0..)
            .map(|(mut list, number)| {
                list.spec.list = number;
                list
            })
            .collect()
    }

    /// Signals behind pointers in preparation order.
    pub fn indirect(&self) -> impl Iterator<Item = u64> + '_ {
        self.chains.signals.iter().map(|signal| signal.id)
    }

    /// Refuses pointer values of another plan or without the ECU's identity.
    fn check(&self, pointers: &Pointers, identity: IdentityEvidence<'_>) -> Result<(), Error> {
        if !Arc::ptr_eq(&self.chains, &pointers.chains) {
            return Err(Error::UnexpectedResponse);
        }
        if self.compare(identity) != Compatibility::Match {
            return Err(Error::DynamicDaqIdentityRequired);
        }
        Ok(())
    }

    /// Targets of the listed signals behind pointers at their addresses now.
    pub(super) fn followed(
        &self,
        lists: &[ListRequest],
        pointers: &Pointers,
        identity: IdentityEvidence<'_>,
    ) -> Result<Vec<Target>, Error> {
        self.check(pointers, identity)?;
        self.chains
            .signals
            .iter()
            .filter(|signal| lists.iter().any(|list| list.signals.contains(&signal.id)))
            .map(|signal| {
                Ok(Target {
                    id: signal.id,
                    mapped: pointers
                        .locate(signal.pointer, signal.offset, signal.codec)
                        .map_err(|_| Error::Mapping(MapError::OutsideRange))?,
                    conversion: signal.conversion,
                })
            })
            .collect()
    }

    /// Encoding and conversion of a signal behind a pointer.
    pub(super) fn indirect_entry(&self, id: u64) -> Option<super::super::daq::Entry> {
        self.chains
            .signal(id)
            .map(|signal| super::super::daq::Entry {
                signal: id,
                codec: signal.codec,
                conversion: signal.conversion,
            })
    }
}
