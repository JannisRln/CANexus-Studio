//! ELF build identity and explicit ECU comparison, independent of file schema.
//!
//! A GNU build ID is an identifier supplied by a linker, not a signature or
//! proof of the complete running firmware. The ECU must implement an agreed
//! vendor-specific GET_ID contract to expose the same identifier.

pub use canexus_firmware_debug::elf::{elf_build_id, ElfIdentityError, MAX_BUILD_ID_BYTES};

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
