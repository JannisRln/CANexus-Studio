//! ELF build identity and explicit ECU comparison, independent of file schema.
//!
//! A GNU build ID is an identifier supplied by a linker, not a signature or
//! proof of the complete running firmware. The ECU must implement an agreed
//! vendor-specific GET_ID contract to expose the same identifier.

pub use canexus_firmware_debug::elf::{
    elf_build_id, elf_read_only_bytes, elf_writable_ranges, ElfIdentityError, MAX_BUILD_ID_BYTES,
};

use super::MAX_IDENTITY_BYTES;

// The build-ID ceiling of the shared reader must match the XCP identity limit.
const _: () = assert!(MAX_BUILD_ID_BYTES == MAX_IDENTITY_BYTES / 2);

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

/// Longest EPK compared byte for byte. Bosch/ETAS memory-layout EPK objects
/// (`MemLay_EpkCode`) are 100 bytes; ASAM EPK strings are usually shorter.
pub const MAX_EPK_BYTES: usize = 128;

/// How a dynamic DAQ plan establishes that the ECU runs the inspected ELF.
///
/// Every mode is explicit; none is inferred from the artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DaqIdentity {
    /// GET_ID of a vendor type returns the GNU build ID of the ELF.
    BuildId(BuildIdContract),
    /// The ECU program identifier (EPK) read with SHORT_UPLOAD at `address`
    /// equals the ELF's read-only (flash) content at the same address. The
    /// address is both the ELF and the XCP address (identity mapping, as on
    /// TriCore and most 32-bit MCUs with a flat address space).
    Epk {
        address: u32,
        extension: u8,
        length: u8,
    },
    /// No identity proof. The operator explicitly accepted that measured
    /// values may be wrong when the ECU runs another build. Measurement only.
    Unverified,
}

/// Identity evidence received from the ECU on the current session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdentityEvidence<'a> {
    GetId(CompleteIdentity<'a>),
    /// Bytes read from the ECU at the configured EPK address.
    Epk(&'a [u8]),
    /// The operator acknowledged measurement without identity proof.
    UnverifiedAcknowledged,
}

/// Byte-exact EPK comparison; empty or oversized values are inconclusive.
#[must_use]
pub fn compare_epk(elf: Option<&[u8]>, ecu: Option<&[u8]>) -> Compatibility {
    let Some(elf) = elf.filter(|epk| !epk.is_empty() && epk.len() <= MAX_EPK_BYTES) else {
        return Compatibility::Unknown(UnknownReason::MissingArtifactIdentity);
    };
    let Some(ecu) = ecu else {
        return Compatibility::Unknown(UnknownReason::MissingEcuIdentity);
    };
    if ecu.len() != elf.len() {
        return Compatibility::Unknown(UnknownReason::MalformedEcuIdentity);
    }
    if ecu == elf {
        Compatibility::Match
    } else {
        Compatibility::Mismatch
    }
}

/// An EPK-like read-only data object found in the ELF symbol table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EpkCandidate {
    pub name: String,
    pub address: u32,
    /// The bytes the ELF holds at `address` (1..=[`MAX_EPK_BYTES`]).
    pub bytes: Vec<u8>,
}

/// Suggests an EPK location: a sized data object whose name contains "epk"
/// (case-insensitive) and that lies wholly inside read-only ELF memory
/// (see [`elf_read_only_bytes`](canexus_firmware_debug::elf::elf_read_only_bytes)).
///
/// This is only a proposal for the operator; [`automatic_epk`] is the
/// stricter rule for a check without a confirmed address. Shorter names win, then lower addresses, so `epk`
/// is preferred over `epk_backup`. Malformed symbol tables yield `None`.
#[must_use]
pub fn find_epk_candidate(elf: &[u8]) -> Option<EpkCandidate> {
    epk_candidates(elf)
        .into_iter()
        .min_by_key(|candidate| (candidate.name.len(), candidate.address))
}

/// Shortest text that identifies a firmware without a confirmed address.
const MIN_AUTOMATIC_EPK_TEXT: usize = 8;

impl EpkCandidate {
    /// Whether the bytes are a text that can tell firmwares apart: printable
    /// ASCII with at least [`MIN_AUTOMATIC_EPK_TEXT`] characters, padded with
    /// zeros or blanks. A constant such as `epk_length` is not one.
    fn is_text(&self) -> bool {
        let end = self
            .bytes
            .iter()
            .rposition(|byte| !matches!(byte, 0 | b' '))
            .map_or(0, |last| last + 1);
        end >= MIN_AUTOMATIC_EPK_TEXT
            && self.bytes[..end]
                .iter()
                .all(|byte| matches!(byte, b' '..=b'~'))
    }
}

/// Why the ELF does not tell where its EPK is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EpkUnclear {
    /// No read-only text whose name contains "epk".
    Missing,
    /// Several texts are equally likely.
    Ambiguous(Vec<String>),
}

impl std::fmt::Display for EpkUnclear {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(
                f,
                "The ELF has no read-only text of at least {MIN_AUTOMATIC_EPK_TEXT} characters \
                 with \"epk\" in its name"
            ),
            Self::Ambiguous(names) => write!(
                f,
                "The ELF has several texts that may be the EPK: {}",
                names.join(", ")
            ),
        }
    }
}

/// The EPK of an ELF for an identity check whose address nobody entered.
///
/// The check protects writing into an ECU, so nothing is guessed here: the
/// EPK must be a text ([`EpkCandidate::is_text`]), and one name must be
/// shorter than all others.
///
/// # Errors
/// If the ELF has no such text or several.
pub fn automatic_epk(elf: &[u8]) -> Result<EpkCandidate, EpkUnclear> {
    only_epk(epk_candidates(elf))
}

fn only_epk(mut candidates: Vec<EpkCandidate>) -> Result<EpkCandidate, EpkUnclear> {
    candidates.retain(EpkCandidate::is_text);
    // One object can have several symbols, for example an alias.
    candidates.sort_by_key(|candidate| (candidate.name.len(), candidate.address));
    candidates.dedup_by_key(|candidate| (candidate.address, candidate.bytes.len()));
    let shortest = candidates.first().ok_or(EpkUnclear::Missing)?.name.len();
    candidates.retain(|candidate| candidate.name.len() == shortest);
    match candidates.pop() {
        Some(only) if candidates.is_empty() => Ok(only),
        last => Err(EpkUnclear::Ambiguous(
            candidates
                .into_iter()
                .chain(last)
                .map(|candidate| format!("{} at 0x{:08X}", candidate.name, candidate.address))
                .collect(),
        )),
    }
}

/// All sized data objects with "epk" in their name in read-only memory.
fn epk_candidates(elf: &[u8]) -> Vec<EpkCandidate> {
    use canexus_firmware_debug::symbols::{Catalog, Limits, Location, SymbolKind};
    let Ok(catalog) = Catalog::parse(
        elf,
        Limits {
            max_entries: 1 << 20,
            max_name_bytes: 256,
            max_total_name_bytes: 64 << 20,
        },
    ) else {
        return Vec::new();
    };
    catalog
        .symbols()
        .iter()
        .filter(|symbol| symbol.kind == SymbolKind::Object)
        .filter_map(|symbol| {
            let name = std::str::from_utf8(symbol.name).ok()?;
            if !name.to_ascii_lowercase().contains("epk") {
                return None;
            }
            let Location::StaticObject { address, size } = symbol.location else {
                return None;
            };
            let length = usize::try_from(size).ok()?;
            if !(1..=MAX_EPK_BYTES).contains(&length) {
                return None;
            }
            let bytes = elf_read_only_bytes(elf, address, length).ok()??;
            Some(EpkCandidate {
                name: name.to_owned(),
                address: u32::try_from(address).ok()?,
                bytes: bytes.to_vec(),
            })
        })
        .collect()
}

#[cfg(test)]
mod epk_tests {
    use super::*;

    #[test]
    fn an_automatic_epk_is_the_only_text_with_the_shortest_name() {
        let object = |name: &str, address, bytes: &[u8]| EpkCandidate {
            name: name.into(),
            address,
            bytes: bytes.to_vec(),
        };
        let epk = object("epk", 0x100, b"MOTOR 1.0.0\0\0");
        let choose = |all: &[&EpkCandidate]| only_epk(all.iter().copied().cloned().collect());
        assert_eq!(choose(&[]), Err(EpkUnclear::Missing));
        assert_eq!(choose(&[&epk]), Ok(epk.clone()));
        let backup = object("epk_backup", 0x80, b"MOTOR 1.0.0");
        assert_eq!(choose(&[&backup, &epk]), Ok(epk.clone()));
        // Neither a number nor an empty or short text tells builds apart.
        for bytes in [
            &[32, 0, 0, 0][..],
            &[0; 32],
            b"        ",
            b"V1",
            &[0xff; 32],
        ] {
            let other = object("epk", 0x200, bytes);
            assert_eq!(choose(&[&other]), Err(EpkUnclear::Missing), "{bytes:?}");
            assert_eq!(choose(&[&other, &epk]), Ok(epk.clone()));
        }
        // Two names for one object are one EPK, two objects are not.
        let alias = object("EPK", 0x100, b"MOTOR 1.0.0\0\0");
        assert!(choose(&[&epk, &alias]).is_ok());
        let boot = object("Epk", 0x300, b"BOOTLOADER 2");
        let unclear = choose(&[&epk, &boot, &backup]).unwrap_err();
        assert!(matches!(&unclear, EpkUnclear::Ambiguous(names) if names.len() == 2));
        assert!(unclear.to_string().contains("Epk at 0x00000300"));
    }

    #[test]
    fn epk_comparison_is_exact_and_bounded() {
        assert_eq!(compare_epk(Some(b"V1"), Some(b"V1")), Compatibility::Match);
        assert_eq!(
            compare_epk(Some(b"V1"), Some(b"V2")),
            Compatibility::Mismatch
        );
        assert!(matches!(
            compare_epk(Some(b"V1"), Some(b"V10")),
            Compatibility::Unknown(UnknownReason::MalformedEcuIdentity)
        ));
        assert!(matches!(
            compare_epk(Some(b""), Some(b"")),
            Compatibility::Unknown(UnknownReason::MissingArtifactIdentity)
        ));
        assert!(matches!(
            compare_epk(Some(&[0; 129]), Some(&[0; 129])),
            Compatibility::Unknown(UnknownReason::MissingArtifactIdentity)
        ));
        assert!(matches!(
            compare_epk(Some(b"V1"), None),
            Compatibility::Unknown(UnknownReason::MissingEcuIdentity)
        ));
    }
}
