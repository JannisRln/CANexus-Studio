//! Artifact-scoped typed calibration over an exclusively routed XCP session.
//!
//! The owner supplies immutable artifact bytes, definitions, mappings and a
//! live transport authorization context. This module performs no I/O, never
//! exposes persistent addresses as identities, and does not retry writes.

use super::dwarf::{self, Catalog, Fact, Kind};
use super::identity::{
    self, BuildIdContract, Compatibility, CompleteIdentity, DaqIdentity, IdentityEvidence,
    UnknownReason,
};
use super::metadata::{ConversionError, Definitions, Metadata, ResolutionError, SymbolRef};
use super::scalar::{Codec, CodecError, ElementMap, MapError, MappedScalar, RawValue};
use super::{
    Command, CommandKind, ConnectionInfo, Identification, Padding, Response, Session, State,
    Status, UnsolicitedKind, WriteAccess, MAX_IDENTITY_BYTES,
};

mod block;
mod pointer;
pub use block::{BlockError, PreparedBlock, MAX_BLOCKS, MAX_BLOCK_ELEMENTS};
pub use pointer::{PointerFault, Pointers, MAX_POINTERS};

const MAX_MAPS: usize = 256;
/// Bounds the memory of one plan, far above what a CAN bus can carry.
const MAX_PREPARED: usize = 65_536;

/// Explicit project/target mapping policy, independent of ECU protection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryMap {
    pub mapping: ElementMap,
    pub readable: bool,
    pub writable: bool,
}

/// Live host authorization for one exclusively routed logical endpoint.
/// The host must still enforce its TX scheduler and physical-channel consent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxContext {
    pub endpoint: u64,
    pub revision: u64,
    pub armed: bool,
}

/// Immutable session configuration. Replacing an artifact or map requires
/// a fresh owner after establishing the appropriate transport boundary.
#[derive(Clone, Copy, Debug)]
pub struct Config<'a> {
    pub endpoint: u64,
    pub maps: &'a [MemoryMap],
    pub identity_contract: Option<BuildIdContract>,
    pub max_cto: u8,
    pub max_dto: u16,
    pub padding: Padding,
    pub dwarf_limits: dwarf::Limits,
    /// Target ABI profile explicitly permits IEEE-754 floats and 0/1 bools.
    /// If false, only supported signed/unsigned integers are accessible.
    pub ieee754_and_canonical_bool: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Dwarf(dwarf::Error),
    /// A supplied catalog belongs to different bytes or a different policy.
    PreparedCatalogMismatch,
    Identity(identity::ElfIdentityError),
    Resolve(ResolutionError),
    Mapping(MapError),
    Codec(CodecError),
    Conversion(ConversionError),
    Protocol(super::Error),
    WrongEndpoint,
    NotArmed,
    InvalidMaps,
    NoIdentityContract,
    IdentityTransferPending,
    NoIdentityTransfer,
    UnexpectedResponse,
    UnsupportedType,
    ReadDenied,
    WriteDenied,
    MismatchNotPresent,
    /// Dynamic DAQ may alter the complete ECU allocation; explicit exclusive
    /// ownership and matching firmware identity are mandatory in this profile.
    DynamicDaqConsentRequired,
    DynamicDaqIdentityRequired,
    /// The EPK range is not initialized read-only data of the ELF.
    EpkNotInArtifact,
    PhysicalLimit,
    /// An element of a curve or map has conflicting declarations.
    AmbiguousMetadata,
    /// More than [`MAX_POINTERS`] pointers lead to the signals of one plan.
    TooManyPointers,
    /// The pointers do not lead to a target now.
    Pointer(PointerFault),
    /// The pointers lead to memory that is not writable.
    TargetReadOnly,
}

impl From<super::Error> for Error {
    fn from(value: super::Error) -> Self {
        Self::Protocol(value)
    }
}

impl From<CodecError> for Error {
    fn from(value: CodecError) -> Self {
        Self::Codec(value)
    }
}

impl From<MapError> for Error {
    fn from(value: MapError) -> Self {
        Self::Mapping(value)
    }
}

impl From<ConversionError> for Error {
    fn from(value: ConversionError) -> Self {
        Self::Conversion(value)
    }
}

/// A typed observation retains raw bytes' representation even when converting
/// that representation into a finite physical number is impossible.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Observation {
    pub raw: RawValue,
    pub physical: Result<f64, Error>,
    pub compatibility: Compatibility,
}

#[derive(Debug, PartialEq)]
pub enum Event<'a> {
    Connected(ConnectionInfo),
    Disconnected,
    Status(Status),
    IdentityProgress {
        remaining: usize,
    },
    IdentityComplete(Compatibility),
    Read(Observation),
    WritePrepared,
    Written,
    Daq(super::daq::Reply),
    Rejected {
        command: CommandKind,
        code: u8,
    },
    Unsolicited {
        kind: UnsolicitedKind,
        packet: &'a [u8],
    },
}

#[derive(Debug)]
struct IdentityTransfer {
    bytes: [u8; MAX_IDENTITY_BYTES],
    received: usize,
    expected: usize,
}

impl IdentityTransfer {
    fn new(expected: usize) -> Self {
        Self {
            bytes: [0; MAX_IDENTITY_BYTES],
            received: 0,
            expected,
        }
    }

    fn append(&mut self, data: &[u8], remaining: usize) -> Result<(), Error> {
        let end = self
            .received
            .checked_add(data.len())
            .ok_or(Error::UnexpectedResponse)?;
        if data.is_empty() || end.checked_add(remaining) != Some(self.expected) {
            return Err(Error::UnexpectedResponse);
        }
        let target = self
            .bytes
            .get_mut(self.received..end)
            .ok_or(Error::UnexpectedResponse)?;
        target.copy_from_slice(data);
        self.received = end;
        Ok(())
    }
}

#[derive(Debug)]
struct ReadPlan {
    codec: Codec,
    // Copy only numeric policy; no strings or symbolic paths on the wire path.
    metadata: Metadata,
}

#[derive(Debug)]
struct Target {
    mapped: MappedScalar,
    metadata: Metadata,
}

/// Sealed selection for transfer from an ELF worker to a transport owner.
/// The host must bind it to its original endpoint and revoke it on project,
/// artifact or mapping changes. This object carries no transmit permission.
pub struct PreparedDaq {
    endpoint: u64,
    identity: PreparedIdentity,
    targets: Vec<super::dynamic_daq::Target>,
    /// Write facts of each target, in the order of `targets`.
    writes: Vec<Result<Target, WriteBlock>>,
    /// Targets read with SHORT_UPLOAD instead of being assigned to a list.
    polled: Vec<u64>,
    /// Arrays and data blocks read and written next to the targets.
    blocks: Vec<Result<PreparedBlock, BlockError>>,
    /// Signals behind pointers, whose addresses each session reads.
    chains: std::sync::Arc<pointer::Chains>,
    /// Every signal in preparation order.
    ids: Vec<u64>,
    token: std::sync::Arc<()>,
}

/// Why a prepared target cannot be written, independent of the ECU's state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteBlock {
    /// Declared constant, or outside the ELF's writable memory.
    ReadOnly,
    /// No write range covers the address, or its access is not permitted.
    NotMapped,
    /// Enumerations, bit fields and other types without a checked encoding.
    UnsupportedType,
    /// The value does not fit into one DOWNLOAD of a Classic CAN session.
    TooLarge,
    /// The plan was prepared without an identity check of the ECU.
    IdentityUnchecked,
    /// The address map only permits measuring ([`MemoryMap::writable`]).
    MeasureOnly,
}

impl std::fmt::Display for WriteBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ReadOnly => "Constant or in read-only memory",
            Self::NotMapped => "Outside the ECU's configured address ranges",
            Self::UnsupportedType => "Writing this type is not supported",
            Self::TooLarge => "Larger than one XCP write on Classic CAN (6 bytes)",
            Self::IdentityUnchecked => {
                "The ECU setup has no firmware identity check, which writing requires"
            }
            Self::MeasureOnly => {
                "Measured only: writing needs an address range entered in the ECU setup"
            }
        })
    }
}

/// Largest value one DOWNLOAD carries with a byte-addressed MAX_CTO of 8.
const MAX_CLASSIC_WRITE: usize = 6;

impl std::fmt::Debug for PreparedDaq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedDaq")
            .field("endpoint", &self.endpoint)
            .field("signals", &self.ids.len())
            .finish_non_exhaustive()
    }
}

/// The expected identity captured from the ELF when the plan was prepared.
#[derive(Clone, Debug, Eq, PartialEq)]
enum PreparedIdentity {
    BuildId {
        contract: BuildIdContract,
        artifact_id: Box<[u8]>,
    },
    Epk {
        address: u32,
        extension: u8,
        expected: Box<[u8]>,
    },
    Unverified,
}

impl PreparedDaq {
    /// The ECU read the host must perform to obtain EPK evidence, if any:
    /// `(address, extension, length)`.
    #[must_use]
    pub fn epk_request(&self) -> Option<(u32, u8, usize)> {
        match &self.identity {
            PreparedIdentity::Epk {
                address,
                extension,
                expected,
            } => Some((*address, *extension, expected.len())),
            _ => None,
        }
    }

    /// The EPK bytes captured from the ELF, if this plan compares an EPK.
    #[must_use]
    pub fn expected_epk(&self) -> Option<&[u8]> {
        match &self.identity {
            PreparedIdentity::Epk { expected, .. } => Some(expected),
            _ => None,
        }
    }

    /// Compares session evidence with the identity captured from the ELF.
    #[must_use]
    pub fn compare(&self, evidence: IdentityEvidence<'_>) -> Compatibility {
        match (&self.identity, evidence) {
            (
                PreparedIdentity::BuildId {
                    contract,
                    artifact_id,
                },
                IdentityEvidence::GetId(identity),
            ) => contract.compare(Some(artifact_id), Some(identity)),
            (PreparedIdentity::Epk { expected, .. }, IdentityEvidence::Epk(bytes)) => {
                identity::compare_epk(Some(expected), Some(bytes))
            }
            (PreparedIdentity::Unverified, IdentityEvidence::UnverifiedAcknowledged) => {
                Compatibility::Match
            }
            _ => Compatibility::Unknown(UnknownReason::DifferentIdentityKind),
        }
    }

    /// Verify the worker handoff against the capture generation and ordered UI slots.
    #[must_use]
    pub fn matches_selection(&self, endpoint: u64, count: usize) -> bool {
        self.endpoint == endpoint
            && self.ids.len() == count
            && self.ids.iter().copied().eq(1..=count as u64)
    }

    /// Start only after receiving the complete identity on this exact session.
    /// The caller owns live authorization, transport isolation and revocation.
    /// `lists` come from [`Self::reachable`] if the plan has pointers.
    pub fn begin(
        &self,
        session: &mut Session,
        lists: &[super::dynamic_daq::ListRequest],
        pointers: &Pointers,
        identity: IdentityEvidence<'_>,
        exclusive: bool,
    ) -> Result<Command, Error> {
        if !exclusive {
            return Err(Error::DynamicDaqConsentRequired);
        }
        if self.compare(identity) != Compatibility::Match {
            return Err(Error::DynamicDaqIdentityRequired);
        }
        for target in &self.targets {
            target.mapped.check_session(session)?;
        }
        let listed = self.listed(lists, pointers, identity)?;
        let command = session.begin_dynamic_daq(lists, &listed)?;
        let transaction = session
            .dynamic_daq
            .as_mut()
            .ok_or(super::Error::DaqConfigurationUnverified)?;
        transaction.owner = Some(self.token.clone());
        Ok(command)
    }

    /// The part of `lists` for which the ECU of `session` has room, as far as
    /// it said so. The session must have asked for its DAQ capabilities. The
    /// other signals can be read with [`Self::poll`]. Use the result for
    /// [`Self::begin`]; call it again after the ECU refused an allocation.
    pub fn fit(
        &self,
        session: &Session,
        lists: &[super::dynamic_daq::ListRequest],
        pointers: &Pointers,
        identity: IdentityEvidence<'_>,
    ) -> Result<super::dynamic_daq::Fitted, Error> {
        let listed = self.listed(lists, pointers, identity)?;
        Ok(session.fit_dynamic_daq(lists, &listed)?)
    }

    /// Targets of the signals in `lists` at their addresses now.
    fn listed(
        &self,
        lists: &[super::dynamic_daq::ListRequest],
        pointers: &Pointers,
        identity: IdentityEvidence<'_>,
    ) -> Result<Vec<super::dynamic_daq::Target>, Error> {
        let wanted: std::collections::HashSet<u64> = lists
            .iter()
            .flat_map(|list| list.signals.iter().copied())
            .collect();
        let fixed = self
            .targets
            .iter()
            .filter(|target| wanted.contains(&target.id))
            .cloned();
        Ok(fixed
            .chain(self.followed(lists, pointers, identity)?)
            .collect())
    }

    /// Reads these targets with SHORT_UPLOAD instead of measuring them in a
    /// DAQ list. Refuses unknown IDs and values larger than one response of
    /// `max_cto` bytes: such a value could tear between two reads.
    pub fn with_polled(mut self, polled: Vec<u64>, max_cto: usize) -> Result<Self, Error> {
        for id in &polled {
            let entry = self.entry(*id).ok_or(Error::UnexpectedResponse)?;
            let requested = entry.codec.kind().bytes();
            let maximum = max_cto.saturating_sub(1);
            if requested > maximum {
                return Err(super::Error::ReadTooLarge { requested, maximum }.into());
            }
        }
        self.polled = polled;
        Ok(self)
    }

    /// Target IDs read by polling.
    #[must_use]
    pub fn polled(&self) -> &[u64] {
        &self.polled
    }

    fn entry(&self, id: u64) -> Option<super::daq::Entry> {
        let fixed = self.targets.iter().find(|target| target.id == id);
        fixed
            .map(|target| super::daq::Entry {
                signal: id,
                codec: target.mapped.codec(),
                conversion: target.conversion.clone(),
            })
            .or_else(|| self.indirect_entry(id))
    }

    /// Begins the read of one target, or of a signal behind a pointer at its
    /// address now. Like [`Self::begin`], this needs
    /// matching identity evidence of the exact session; it changes nothing in
    /// the ECU and does not touch a running DAQ list.
    pub fn poll(
        &self,
        session: &mut Session,
        id: u64,
        pointers: &Pointers,
        identity: IdentityEvidence<'_>,
    ) -> Result<Command, Error> {
        if self.compare(identity) != Compatibility::Match {
            return Err(Error::DynamicDaqIdentityRequired);
        }
        let mapped = match pointers.address(id) {
            Some(address) => address.map_err(|_| Error::ReadDenied)?,
            None => self.fixed(id).ok_or(Error::UnexpectedResponse)?.mapped,
        };
        Ok(mapped.read(session)?)
    }

    /// Decodes the bytes of a completed [`Self::poll`] read.
    pub fn decode_poll(&self, id: u64, bytes: &[u8]) -> Result<super::daq::Sample, Error> {
        Ok(self
            .entry(id)
            .ok_or(Error::UnexpectedResponse)?
            .decode_sample(bytes))
    }

    /// Every signal that a session may read with [`Self::poll`], with its
    /// address and extension unless it is behind a pointer. `left` are the
    /// signals that [`Self::fit`] left out of the lists.
    #[must_use]
    pub fn polls(&self, left: &[u64]) -> Vec<(super::daq::Entry, Option<(u32, u8)>)> {
        let fixed = self.polled.iter().chain(left).filter_map(|&id| {
            let mapped = self.fixed(id)?.mapped;
            Some((id, Some((mapped.address(), mapped.extension()))))
        });
        fixed
            .chain(self.indirect().map(|id| (id, None)))
            .filter_map(|(id, address)| Some((self.entry(id)?, address)))
            .collect()
    }

    /// The type a target is written as, or why it cannot be written. This
    /// grants no permission: ECU protection and the live session decide.
    pub fn write_type(&self, id: u64) -> Option<Result<super::scalar::ScalarType, WriteBlock>> {
        if let Some(behind) = self.indirect_write_type(id) {
            return Some(behind);
        }
        Some(
            self.write_entry(id)?
                .as_ref()
                .map(|target| target.mapped.codec().kind())
                .map_err(|block| *block),
        )
    }

    /// Stages one exact raw value with SET_MTA. The data is sent only by
    /// [`Self::commit_write`] after the ECU acknowledged the address. Needs
    /// verified identity evidence of the exact session; a running DAQ list is
    /// not touched. Nothing is rounded, clipped or retried. A target behind
    /// pointers is written at its address in `pointers`, which the caller
    /// reads again right before.
    pub fn prepare_write(
        &self,
        session: &mut Session,
        id: u64,
        raw: RawValue,
        pointers: &Pointers,
        identity: IdentityEvidence<'_>,
        context: TxContext,
    ) -> Result<Command, Error> {
        let access = self.write_access(identity, context)?;
        let mapped = if let Some(metadata) = self.indirect_metadata(id) {
            self.check(pointers, identity)?;
            let mapped = pointers.writable(id).ok_or(Error::UnexpectedResponse)??;
            validate_raw(mapped.codec(), metadata, raw)?;
            mapped
        } else {
            let target = self
                .write_entry(id)
                .ok_or(Error::UnexpectedResponse)?
                .as_ref()
                .map_err(|_| Error::WriteDenied)?;
            validate_raw(target.mapped.codec(), &target.metadata, raw)?;
            target.mapped
        };
        Ok(mapped.prepare_write(session, raw, access)?)
    }

    /// Sends the staged DOWNLOAD with current authorization, never a retry.
    pub fn commit_write(
        &self,
        session: &mut Session,
        identity: IdentityEvidence<'_>,
        context: TxContext,
    ) -> Result<Command, Error> {
        match self.write_access(identity, context) {
            Ok(access) => Ok(session.download_prepared(access)?),
            Err(error) => {
                session.discard_prepared_write()?;
                Err(error)
            }
        }
    }

    /// Reads a writable target back, whether it is polled or in a DAQ list.
    /// `pointers` are those of the write.
    pub fn read_back(
        &self,
        session: &mut Session,
        id: u64,
        pointers: &Pointers,
    ) -> Result<Command, Error> {
        Ok(self.written(id, pointers)?.read(session)?)
    }

    /// Decodes the bytes of a completed [`Self::read_back`].
    pub fn decode_read_back(&self, id: u64, bytes: &[u8]) -> Result<RawValue, Error> {
        let codec = self.entry(id).ok_or(Error::UnexpectedResponse)?.codec;
        Ok(codec.decode(bytes)?)
    }

    fn written(&self, id: u64, pointers: &Pointers) -> Result<MappedScalar, Error> {
        if let Some(mapped) = pointers.writable(id) {
            return mapped;
        }
        self.write_entry(id)
            .ok_or(Error::UnexpectedResponse)?
            .as_ref()
            .map(|target| target.mapped)
            .map_err(|_| Error::ReadDenied)
    }

    fn write_entry(&self, id: u64) -> Option<&Result<Target, WriteBlock>> {
        let index = self.targets.iter().position(|target| target.id == id)?;
        self.writes.get(index)
    }

    fn write_access(
        &self,
        identity: IdentityEvidence<'_>,
        context: TxContext,
    ) -> Result<WriteAccess, Error> {
        if context.endpoint != self.endpoint {
            return Err(Error::WrongEndpoint);
        }
        if !context.armed {
            return Err(Error::NotArmed);
        }
        // Measuring without an identity check never permits a write.
        if self.identity == PreparedIdentity::Unverified
            || self.compare(identity) != Compatibility::Match
        {
            return Err(Error::DynamicDaqIdentityRequired);
        }
        Ok(WriteAccess {
            transmit_armed: true,
            context_revision: context.revision,
            compatibility: Compatibility::Match,
            mismatch_acknowledged: false,
        })
    }

    /// A target whose address does not depend on a pointer.
    fn fixed(&self, id: u64) -> Option<&super::dynamic_daq::Target> {
        self.targets.iter().find(|target| target.id == id)
    }

    /// One list with every prepared signal, in preparation order.
    #[must_use]
    pub fn single_list(&self, spec: super::daq::ListSpec) -> Vec<super::dynamic_daq::ListRequest> {
        vec![super::dynamic_daq::ListRequest {
            spec,
            signals: self.ids.clone(),
        }]
    }

    /// Target IDs of this plan, in preparation order.
    #[must_use]
    pub fn signal_ids(&self) -> Vec<u64> {
        self.ids.clone()
    }

    fn transaction<'s>(&self, session: &'s Session) -> Option<&'s super::dynamic_daq::Transaction> {
        let plan = session.dynamic_daq.as_ref()?;
        std::sync::Arc::ptr_eq(plan.owner.as_ref()?, &self.token).then_some(plan)
    }

    /// Issue the next command after a positive acknowledgement. None means
    /// that every configuration command has been acknowledged.
    pub fn advance(&self, session: &mut Session) -> Result<Option<Command>, Error> {
        let transaction = self
            .transaction(session)
            .ok_or(super::Error::DaqConfigurationUnverified)?;
        if session.pending_command().is_some() {
            return Err(super::Error::Busy.into());
        }
        if transaction.pending_step().is_none() {
            return Ok(None);
        }
        Ok(Some(session.continue_dynamic_daq()?))
    }

    /// Obtain the acknowledged layout before starting acquisition.
    #[must_use]
    pub fn layout(
        &self,
        session: &Session,
        route: super::can_transport::CanEndpoint,
    ) -> Option<super::dynamic_daq::Layout> {
        self.transaction(session)?.layout(self.endpoint, route)
    }
}

#[derive(Debug)]
enum CatalogStorage<'a> {
    Owned(Catalog<'a>),
    Borrowed(&'a Catalog<'a>),
}

impl<'a> CatalogStorage<'a> {
    fn get(&self) -> &Catalog<'a> {
        match self {
            Self::Owned(catalog) => catalog,
            Self::Borrowed(catalog) => catalog,
        }
    }
}

/// An exclusive calibration owner. Logical references are re-resolved for
/// every operation; no externally reusable bound address is returned.
#[derive(Debug)]
pub struct CalibrationSession<'a> {
    config: Config<'a>,
    catalog: CatalogStorage<'a>,
    definitions: Definitions,
    artifact_id: Option<&'a [u8]>,
    compatibility: Compatibility,
    mismatch_acknowledged: bool,
    identity_transfer: Option<IdentityTransfer>,
    read_plan: Option<ReadPlan>,
    session: Session,
}

impl<'a> CalibrationSession<'a> {
    pub fn new(
        artifact: &'a [u8],
        definitions: Definitions,
        config: Config<'a>,
    ) -> Result<Self, Error> {
        Self::validate_maps(&config)?;
        let artifact_id = Self::artifact_id(artifact, &config)?;
        let catalog = Catalog::parse(artifact, config.dwarf_limits).map_err(Error::Dwarf)?;
        Self::from_catalog(
            artifact_id,
            CatalogStorage::Owned(catalog),
            definitions,
            config,
        )
    }

    /// The ELF build ID. A malformed note (for example a compiler version
    /// note that is not a valid ELF note) only fails sessions that configure
    /// a build-ID contract; EPK and unverified sessions do not use it.
    fn artifact_id(artifact: &'a [u8], config: &Config<'a>) -> Result<Option<&'a [u8]>, Error> {
        match identity::elf_build_id(artifact) {
            Ok(id) => Ok(id),
            Err(error) if config.identity_contract.is_some() => Err(Error::Identity(error)),
            Err(_) => Ok(None),
        }
    }

    /// Reuse a prepared catalog without copying or reparsing it. The catalog
    /// must borrow the exact same immutable bytes and parser policy.
    pub fn new_prepared(
        artifact: &'a [u8],
        catalog: &'a Catalog<'a>,
        definitions: Definitions,
        config: Config<'a>,
    ) -> Result<Self, Error> {
        Self::validate_maps(&config)?;
        if !catalog.matches_source(artifact, config.dwarf_limits) {
            return Err(Error::PreparedCatalogMismatch);
        }
        let artifact_id = Self::artifact_id(artifact, &config)?;
        Self::from_catalog(
            artifact_id,
            CatalogStorage::Borrowed(catalog),
            definitions,
            config,
        )
    }

    fn validate_maps(config: &Config<'_>) -> Result<(), Error> {
        if config.maps.len() > MAX_MAPS
            || config.maps.iter().enumerate().any(|(i, map)| {
                (!map.readable && !map.writable)
                    || config.maps[..i]
                        .iter()
                        .any(|other| map.mapping.overlaps(other.mapping))
            })
        {
            return Err(Error::InvalidMaps);
        }
        Ok(())
    }

    fn from_catalog(
        artifact_id: Option<&'a [u8]>,
        catalog: CatalogStorage<'a>,
        definitions: Definitions,
        config: Config<'a>,
    ) -> Result<Self, Error> {
        let session = Session::new(config.max_cto, config.max_dto, config.padding)?;
        let mut owner = Self {
            config,
            catalog,
            definitions,
            artifact_id,
            compatibility: Compatibility::Unknown(UnknownReason::MissingEcuIdentity),
            mismatch_acknowledged: false,
            identity_transfer: None,
            read_plan: None,
            session,
        };
        owner.reset_identity();
        Ok(owner)
    }

    #[must_use]
    pub const fn state(&self) -> State {
        self.session.state()
    }

    #[must_use]
    pub const fn compatibility(&self) -> Compatibility {
        self.compatibility
    }

    #[must_use]
    pub fn pending_command(&self) -> Option<CommandKind> {
        self.session.pending_command()
    }

    fn reset_identity(&mut self) {
        self.identity_transfer = None;
        self.mismatch_acknowledged = false;
        self.compatibility = Compatibility::Unknown(if self.artifact_id.is_none() {
            UnknownReason::MissingArtifactIdentity
        } else {
            UnknownReason::MissingEcuIdentity
        });
    }

    fn begin_identity_refresh(&mut self) {
        let mismatch = self.compatibility == Compatibility::Mismatch;
        self.reset_identity();
        if mismatch {
            self.compatibility = Compatibility::Mismatch;
        }
    }

    fn complete_identity(&mut self, kind: u8, data: &[u8]) -> Compatibility {
        let observed = self.compare_identity(kind, data);
        // A failed refresh must not erase a known mismatch in this connection.
        if self.compatibility != Compatibility::Mismatch
            || !matches!(observed, Compatibility::Unknown(_))
        {
            self.compatibility = observed;
        }
        self.compatibility
    }

    fn authorize(&self, context: TxContext) -> Result<(), Error> {
        if context.endpoint != self.config.endpoint {
            return Err(Error::WrongEndpoint);
        }
        if !context.armed {
            return Err(Error::NotArmed);
        }
        Ok(())
    }

    fn ensure_no_identity(&self) -> Result<(), Error> {
        if self.identity_transfer.is_some() {
            return Err(Error::IdentityTransferPending);
        }
        Ok(())
    }

    fn write_access(&self, context: TxContext) -> WriteAccess {
        WriteAccess {
            transmit_armed: context.armed,
            context_revision: context.revision,
            compatibility: self.compatibility,
            mismatch_acknowledged: self.mismatch_acknowledged,
        }
    }

    /// Begin CONNECT after the caller validates live TX authorization.
    pub fn connect(&mut self, context: TxContext) -> Result<Command, Error> {
        self.authorize(context)?;
        let command = self.session.connect()?;
        self.reset_identity();
        Ok(command)
    }

    /// Obtain the configured build identity from the current ECU. The caller
    /// drives GET_ID/UPLOAD using the reported remaining count. Only a
    /// complete transfer can change compatibility to Match or Mismatch.
    pub fn identify(&mut self, context: TxContext) -> Result<Command, Error> {
        self.authorize(context)?;
        self.ensure_no_identity()?;
        let contract = self
            .config
            .identity_contract
            .ok_or(Error::NoIdentityContract)?;
        let command = self.session.get_id(contract.kind())?;
        self.begin_identity_refresh();
        Ok(command)
    }

    pub fn continue_identity(&mut self, context: TxContext) -> Result<Command, Error> {
        self.authorize(context)?;
        if self.identity_transfer.is_none() {
            return Err(Error::NoIdentityTransfer);
        }
        Ok(self.session.upload_identity_chunk()?)
    }

    /// Explicit acknowledgement is valid only for a currently confirmed
    /// mismatch. It never grants TX or ECU memory permission.
    pub fn acknowledge_mismatch(&mut self) -> Result<(), Error> {
        self.ensure_no_identity()?;
        if self.session.pending_command().is_some() {
            return Err(super::Error::Busy.into());
        }
        if !matches!(self.session.state(), State::Connected(_))
            || self.compatibility != Compatibility::Mismatch
        {
            return Err(Error::MismatchNotPresent);
        }
        self.mismatch_acknowledged = true;
        Ok(())
    }

    pub fn get_status(&mut self, context: TxContext) -> Result<Command, Error> {
        self.authorize(context)?;
        self.ensure_no_identity()?;
        Ok(self.session.get_status()?)
    }

    /// DAQ uses the same exclusive endpoint, arm context and single CTO slot
    /// as calibration. The host must authorize the actual dispatch as well.
    pub fn daq_control(
        &mut self,
        control: super::daq::Control,
        context: TxContext,
    ) -> Result<Command, Error> {
        self.authorize(context)?;
        self.ensure_no_identity()?;
        Ok(self.session.daq_control(control)?)
    }

    fn split<'s>(
        &self,
        signals: &[super::dynamic_daq::Signal<'s>],
    ) -> Result<(Vec<super::dynamic_daq::Signal<'s>>, pointer::Chains), Error> {
        if signals.is_empty() || signals.len() > MAX_PREPARED {
            return Err(super::Error::DynamicDaq(super::daq::Error::InvalidLayout).into());
        }
        self.chains(signals)
    }

    /// Resolve readable symbols while the ELF snapshot is borrowed.
    /// The returned plan owns all facts needed for later session checks.
    pub fn prepare_daq(
        &self,
        signals: &[super::dynamic_daq::Signal<'_>],
    ) -> Result<PreparedDaq, Error> {
        let contract = self
            .config
            .identity_contract
            .ok_or(Error::NoIdentityContract)?;
        let artifact_id = self.artifact_id.ok_or(Error::DynamicDaqIdentityRequired)?;
        let (fixed, chains) = self.split(signals)?;
        Ok(PreparedDaq {
            endpoint: self.config.endpoint,
            identity: PreparedIdentity::BuildId {
                contract,
                artifact_id: artifact_id.into(),
            },
            // Without the artifact bytes, writable memory is unknown.
            writes: fixed.iter().map(|_| Err(WriteBlock::NotMapped)).collect(),
            targets: self.daq_targets(&fixed, None)?,
            polled: Vec::new(),
            blocks: Vec::new(),
            chains: std::sync::Arc::new(chains),
            ids: signals.iter().map(|signal| signal.id).collect(),
            token: std::sync::Arc::new(()),
        })
    }

    /// Like [`Self::prepare_daq`] with an explicit identity mode. `artifact`
    /// must be the exact bytes this session was created from; an EPK is
    /// captured from its read-only loadable segments. Without signals the plan
    /// serves only its blocks ([`PreparedDaq::with_blocks`]).
    pub fn prepare_daq_with(
        &self,
        signals: &[super::dynamic_daq::Signal<'_>],
        identity: DaqIdentity,
        artifact: &[u8],
    ) -> Result<PreparedDaq, Error> {
        if !self
            .catalog
            .get()
            .matches_source(artifact, self.config.dwarf_limits)
        {
            return Err(Error::PreparedCatalogMismatch);
        }
        let identity = match identity {
            DaqIdentity::BuildId(contract) => PreparedIdentity::BuildId {
                contract,
                artifact_id: self
                    .artifact_id
                    .ok_or(Error::DynamicDaqIdentityRequired)?
                    .into(),
            },
            DaqIdentity::Epk {
                address,
                extension,
                length,
            } => {
                let length = usize::from(length);
                if length == 0 || length > identity::MAX_EPK_BYTES {
                    return Err(Error::EpkNotInArtifact);
                }
                let expected = identity::elf_read_only_bytes(artifact, u64::from(address), length)
                    .map_err(Error::Identity)?
                    .ok_or(Error::EpkNotInArtifact)?;
                PreparedIdentity::Epk {
                    address,
                    extension,
                    expected: expected.into(),
                }
            }
            DaqIdentity::Unverified => PreparedIdentity::Unverified,
        };
        let (fixed, mut chains) = if signals.is_empty() {
            Default::default()
        } else {
            self.split(signals)?
        };
        let targets = self.daq_targets(&fixed, None)?;
        let writes = if identity == PreparedIdentity::Unverified {
            fixed
                .iter()
                .map(|_| Err(WriteBlock::IdentityUnchecked))
                .collect()
        } else {
            let writable = identity::elf_writable_ranges(artifact).map_err(Error::Identity)?;
            let writes = fixed
                .iter()
                .map(|signal| self.write_target(signal.symbol, &writable))
                .collect();
            chains.writable = writable;
            writes
        };
        Ok(PreparedDaq {
            endpoint: self.config.endpoint,
            identity,
            targets,
            writes,
            polled: Vec::new(),
            blocks: Vec::new(),
            chains: std::sync::Arc::new(chains),
            ids: signals.iter().map(|signal| signal.id).collect(),
            token: std::sync::Arc::new(()),
        })
    }

    /// Write facts of one symbol. The ELF must place the whole value in
    /// writable memory, in addition to the type and address range checks.
    fn write_target(
        &self,
        symbol: &SymbolRef,
        writable: &[(u64, u64)],
    ) -> Result<Target, WriteBlock> {
        let target = self.target(symbol, true).map_err(|error| match error {
            Error::WriteDenied if self.declared_constant(symbol) => WriteBlock::ReadOnly,
            Error::WriteDenied => WriteBlock::MeasureOnly,
            Error::UnsupportedType | Error::Codec(_) => WriteBlock::UnsupportedType,
            _ => WriteBlock::NotMapped,
        })?;
        let size = target.mapped.codec().kind().bytes();
        let start = self
            .definitions
            .resolve(self.catalog.get(), symbol)
            .map_err(|_| WriteBlock::NotMapped)?
            .address_candidate();
        let end = start
            .checked_add(size as u64)
            .ok_or(WriteBlock::NotMapped)?;
        if !writable.iter().any(|&(base, length)| {
            start >= base && base.checked_add(length).is_some_and(|limit| end <= limit)
        }) {
            return Err(WriteBlock::ReadOnly);
        }
        if size > MAX_CLASSIC_WRITE {
            return Err(WriteBlock::TooLarge);
        }
        Ok(target)
    }

    fn declared_constant(&self, symbol: &SymbolRef) -> bool {
        self.definitions
            .resolve(self.catalog.get(), symbol)
            .is_ok_and(|resolved| resolved.read_only())
    }

    /// Whether one symbol can be measured with the configured address maps,
    /// so a caller can leave out single symbols instead of the whole plan.
    pub fn check_readable(&self, symbol: &SymbolRef) -> Result<(), Error> {
        let signal = super::dynamic_daq::Signal { id: 0, symbol };
        if self.split(&[signal])?.0.is_empty() {
            return Ok(());
        }
        self.signal_target(symbol).map(|_| ())
    }

    fn daq_targets(
        &self,
        signals: &[super::dynamic_daq::Signal<'_>],
        session: Option<&Session>,
    ) -> Result<Vec<super::dynamic_daq::Target>, Error> {
        let mut targets = Vec::with_capacity(signals.len());
        for signal in signals {
            let target = self.signal_target(signal.symbol)?;
            if let Some(session) = session {
                target.mapped.check_session(session)?;
            }
            targets.push(super::dynamic_daq::Target {
                id: signal.id,
                mapped: target.mapped,
                conversion: target.metadata.conversion.clone(),
            });
        }
        Ok(targets)
    }

    /// Begin a single-list dynamic setup from exact, readable logical symbols.
    /// Exclusive consent covers FREE_DAQ; it never grants TX or memory access.
    pub fn begin_dynamic_daq(
        &mut self,
        spec: super::daq::ListSpec,
        signals: &[super::dynamic_daq::Signal<'_>],
        exclusive: bool,
        context: TxContext,
    ) -> Result<Command, Error> {
        self.authorize(context)?;
        self.ensure_no_identity()?;
        if !exclusive {
            return Err(Error::DynamicDaqConsentRequired);
        }
        if self.compatibility != Compatibility::Match {
            return Err(Error::DynamicDaqIdentityRequired);
        }
        if signals.is_empty() || signals.len() > MAX_PREPARED {
            return Err(super::Error::DynamicDaq(super::daq::Error::InvalidLayout).into());
        }
        let targets = self.daq_targets(signals, Some(&self.session))?;
        let lists = [super::dynamic_daq::ListRequest {
            spec,
            signals: targets.iter().map(|target| target.id).collect(),
        }];
        Ok(self.session.begin_dynamic_daq(&lists, &targets)?)
    }

    /// Advance only the acknowledged transaction; arbitrary wire steps are refused.
    pub fn continue_dynamic_daq(&mut self, context: TxContext) -> Result<Command, Error> {
        self.authorize(context)?;
        self.ensure_no_identity()?;
        Ok(self.session.continue_dynamic_daq()?)
    }

    pub(super) fn dynamic_layout(
        &self,
        route: super::can_transport::CanEndpoint,
    ) -> Option<super::dynamic_daq::Layout> {
        self.session
            .dynamic_daq
            .as_ref()?
            .layout(self.config.endpoint, route)
    }

    fn target(&self, symbol: &SymbolRef, write: bool) -> Result<Target, Error> {
        let resolved = self
            .definitions
            .resolve(self.catalog.get(), symbol)
            .map_err(Error::Resolve)?;
        if write && resolved.read_only() {
            return Err(Error::WriteDenied);
        }
        // Enum writes need a check of the written value, and a written
        // bitfield would overwrite its neighbours (REQ-FW-009).
        if write && (resolved.ty().kind == Kind::Enumeration || resolved.bits().is_some()) {
            return Err(Error::UnsupportedType);
        }
        let codec = self.codec(&resolved, false)?;
        Ok(Target {
            mapped: self.map(resolved.address_candidate(), codec, write)?,
            metadata: self.semantics(symbol)?,
        })
    }

    /// Like [`Self::target`] for measuring, which also reads the value of a
    /// pointer.
    fn signal_target(&self, symbol: &SymbolRef) -> Result<Target, Error> {
        let resolved = self
            .definitions
            .resolve(self.catalog.get(), symbol)
            .map_err(Error::Resolve)?;
        let codec = self.codec(&resolved, true)?;
        Ok(Target {
            mapped: self.map(resolved.address_candidate(), codec, false)?,
            metadata: self.semantics(symbol)?,
        })
    }

    /// Encoding of a value, if this profile can read it. A pointer is an
    /// address and only read where `pointers` permits it.
    fn codec(
        &self,
        resolved: &super::metadata::Resolved<'_, '_>,
        pointers: bool,
    ) -> Result<Codec, Error> {
        let ty = resolved.ty();
        if pointers && ty.kind == Kind::Pointer {
            return self.pointer_codec(resolved);
        }
        if !matches!(ty.kind, Kind::BaseType | Kind::Enumeration)
            || ty.address_class != Fact::Missing
            || ty.bit_size != Fact::Missing
            || ty.data_bit_offset != Fact::Missing
            || ty.legacy_bit_offset != Fact::Missing
            || ty.endianity != Fact::Missing
        {
            return Err(Error::UnsupportedType);
        }
        if ty.kind == Kind::BaseType {
            let Fact::Value(encoding) = ty.encoding else {
                return Err(Error::UnsupportedType);
            };
            // IEEE float/canonical bool support is an explicit initial target
            // profile, not a generic inference for arbitrary processor ABIs.
            if !self.config.ieee754_and_canonical_bool && matches!(encoding, 2 | 4) {
                return Err(Error::UnsupportedType);
            }
        }
        Ok(Codec::for_reading(self.catalog.get(), resolved)?)
    }

    /// Place of an ELF address in the configured ranges.
    fn map(&self, address: u64, codec: Codec, write: bool) -> Result<MappedScalar, Error> {
        let mut last_error = MapError::OutsideRange;
        for map in self.config.maps {
            match map.mapping.map(address, codec) {
                Ok(_) if write && !map.writable => return Err(Error::WriteDenied),
                Ok(_) if !write && !map.readable => return Err(Error::ReadDenied),
                Ok(mapped) => return Ok(mapped),
                Err(MapError::OutsideRange) => {}
                Err(error) => last_error = error,
            }
        }
        Err(last_error.into())
    }

    /// Conversion and limits of a value.
    fn semantics(&self, symbol: &SymbolRef) -> Result<Metadata, Error> {
        Ok(self
            .definitions
            .effective_metadata(symbol)
            .map_err(|_| Error::AmbiguousMetadata)?
            .map_or_else(Metadata::default, |semantic| Metadata {
                min: semantic.metadata.min,
                max: semantic.metadata.max,
                conversion: semantic.metadata.conversion.clone(),
                ..Metadata::default()
            }))
    }

    pub fn read(&mut self, symbol: &SymbolRef, context: TxContext) -> Result<Command, Error> {
        self.authorize(context)?;
        self.ensure_no_identity()?;
        let target = self.target(symbol, false)?;
        let command = target.mapped.read(&mut self.session)?;
        self.read_plan = Some(ReadPlan {
            codec: target.mapped.codec(),
            metadata: target.metadata,
        });
        Ok(command)
    }

    /// Stage a raw write, preserving exact integers. For a finite physical
    /// limit, a raw value must be representable and satisfy that limit.
    /// Nonfinite float writes are not supported in this profile.
    pub fn prepare_raw_write(
        &mut self,
        symbol: &SymbolRef,
        raw: RawValue,
        context: TxContext,
    ) -> Result<Command, Error> {
        self.session.discard_prepared_write()?;
        self.authorize(context)?;
        self.ensure_no_identity()?;
        let target = self.target(symbol, true)?;
        validate_raw(target.mapped.codec(), &target.metadata, raw)?;
        let access = self.write_access(context);
        Ok(target
            .mapped
            .prepare_write(&mut self.session, raw, access)?)
    }

    /// Stage an exact physical write. No implicit rounding or clipping.
    pub fn prepare_physical_write(
        &mut self,
        symbol: &SymbolRef,
        physical: f64,
        context: TxContext,
    ) -> Result<Command, Error> {
        self.session.discard_prepared_write()?;
        self.authorize(context)?;
        self.ensure_no_identity()?;
        let target = self.target(symbol, true)?;
        let raw_number = target.metadata.raw(physical)?;
        let codec = target.mapped.codec();
        let raw = codec.from_exact_number(raw_number)?;
        validate_raw(target.mapped.codec(), &target.metadata, raw)?;
        if target.metadata.physical(codec.exact_number(raw)?)? != physical {
            return Err(CodecError::Inexact.into());
        }
        let access = self.write_access(context);
        Ok(target
            .mapped
            .prepare_write(&mut self.session, raw, access)?)
    }

    /// Complete SET_MTA/DOWNLOAD with current authorization, never a retry.
    pub fn commit_write(&mut self, context: TxContext) -> Result<Command, Error> {
        if let Err(error) = self.authorize(context) {
            self.session.discard_prepared_write()?;
            return Err(error);
        }
        let access = self.write_access(context);
        Ok(self.session.download_prepared(access)?)
    }

    pub fn discard_write(&mut self) -> Result<(), Error> {
        Ok(self.session.discard_prepared_write()?)
    }

    /// Disconnection abandons all identity evidence after acknowledgement.
    /// An interrupted identity transfer may be disconnected explicitly.
    pub fn disconnect(&mut self, context: TxContext) -> Result<Command, Error> {
        self.authorize(context)?;
        let command = self.session.disconnect()?;
        self.identity_transfer = None;
        Ok(command)
    }

    /// Uncertain delivery, a lost transport or cancellation with outstanding
    /// CTO invalidates the owner permanently. Rebuild only after a fresh
    /// synchronized transport boundary.
    pub fn invalidate(&mut self) {
        self.session.invalidate();
        self.read_plan = None;
        self.reset_identity();
    }

    fn compare_identity(&self, kind: u8, data: &[u8]) -> Compatibility {
        self.config.identity_contract.map_or(
            Compatibility::Unknown(UnknownReason::DifferentIdentityKind),
            |contract| {
                contract.compare(
                    self.artifact_id,
                    Some(CompleteIdentity { kind, bytes: data }),
                )
            },
        )
    }

    /// Receive a packet from the routed endpoint. A wrong endpoint does not
    /// consume the pending command. Malformed/correlation failures invalidate
    /// this owner; unsolicited data never completes a transaction.
    pub fn receive<'p>(&mut self, endpoint: u64, packet: &'p [u8]) -> Result<Event<'p>, Error> {
        if endpoint != self.config.endpoint {
            return Err(Error::WrongEndpoint);
        }
        let response = match self.session.receive(packet) {
            Ok(response) => response,
            Err(error) => {
                self.invalidate();
                return Err(error.into());
            }
        };
        let event = self.handle(response);
        if self.session.state() == State::RecoveryRequired
            || matches!(event, Err(Error::UnexpectedResponse))
        {
            self.invalidate();
        }
        event
    }

    fn handle<'p>(&mut self, response: Response<'p>) -> Result<Event<'p>, Error> {
        Ok(match response {
            Response::Connected(info) => Event::Connected(info),
            Response::Disconnected => {
                self.reset_identity();
                Event::Disconnected
            }
            Response::Status(status) => Event::Status(status),
            Response::Identification {
                kind,
                data: Identification::Inline(data),
            } => Event::IdentityComplete(self.complete_identity(kind, data)),
            Response::Identification {
                kind,
                data: Identification::Deferred { bytes },
            } => {
                if bytes == 0 {
                    Event::IdentityComplete(self.complete_identity(kind, &[]))
                } else {
                    self.identity_transfer = Some(IdentityTransfer::new(bytes));
                    Event::IdentityProgress { remaining: bytes }
                }
            }
            Response::IdentityChunk { data, remaining } => {
                let mut transfer = self
                    .identity_transfer
                    .take()
                    .ok_or(Error::UnexpectedResponse)?;
                transfer.append(data, remaining)?;
                if remaining == 0 {
                    let kind = self
                        .config
                        .identity_contract
                        .ok_or(Error::UnexpectedResponse)?
                        .kind();
                    Event::IdentityComplete(
                        self.complete_identity(kind, &transfer.bytes[..transfer.received]),
                    )
                } else {
                    self.identity_transfer = Some(transfer);
                    Event::IdentityProgress { remaining }
                }
            }
            Response::Read(data) => {
                let plan = self.read_plan.take().ok_or(Error::UnexpectedResponse)?;
                let raw = plan.codec.decode(data)?;
                let physical = plan
                    .codec
                    .exact_number(raw)
                    .map_err(Error::Codec)
                    .and_then(|value| plan.metadata.physical(value).map_err(Error::Conversion));
                Event::Read(Observation {
                    raw,
                    physical,
                    compatibility: self.compatibility,
                })
            }
            Response::WritePrepared => Event::WritePrepared,
            Response::Written => Event::Written,
            Response::Daq(reply) => Event::Daq(reply),
            Response::Rejected { command, code } => {
                self.read_plan = None;
                if matches!(command, CommandKind::GetId | CommandKind::IdentityUpload) {
                    self.begin_identity_refresh();
                }
                Event::Rejected { command, code }
            }
            Response::Unsolicited { kind, packet } => Event::Unsolicited { kind, packet },
        })
    }
}

fn validate_raw(codec: Codec, metadata: &Metadata, raw: RawValue) -> Result<(), Error> {
    codec.encode(raw)?;
    if matches!(raw, RawValue::Float32Bits(bits) if !f32::from_bits(bits).is_finite())
        || matches!(raw, RawValue::Float64Bits(bits) if !f64::from_bits(bits).is_finite())
    {
        return Err(CodecError::NonFinite.into());
    }
    if metadata.min.is_some() || metadata.max.is_some() {
        let physical = metadata.physical(codec.exact_number(raw)?)?;
        if metadata.min.is_some_and(|min| physical < min)
            || metadata.max.is_some_and(|max| physical > max)
        {
            return Err(Error::PhysicalLimit);
        }
    }
    Ok(())
}

#[cfg(test)]
mod prepared_tests {
    use super::*;
    use crate::{
        can::{CanFormat, CanId},
        event::ChannelId,
        xcp::{
            can_transport::{CanEndpoint, Config as Route, TxPadding},
            daq::{Control, ListSpec},
            scalar::{ScalarType, Width},
            AddressGranularity, ByteOrder,
        },
        SourceId,
    };

    const SPEC: ListSpec = ListSpec {
        list: 0,
        event: 3,
        prescaler: 1,
        timestamp: false,
    };
    const ID: IdentityEvidence<'static> = IdentityEvidence::GetId(CompleteIdentity {
        kind: 128,
        bytes: b"abcd",
    });
    const GET_ID: CompleteIdentity<'static> = CompleteIdentity {
        kind: 128,
        bytes: b"abcd",
    };

    fn prepared() -> PreparedDaq {
        let map = ElementMap::new(0x1000, 4, 2, 0x104, AddressGranularity::Byte).unwrap();
        let codec = Codec::new(ScalarType::Unsigned(Width::Four), ByteOrder::LittleEndian);
        PreparedDaq {
            endpoint: 4,
            identity: PreparedIdentity::BuildId {
                contract: BuildIdContract::new(128).unwrap(),
                artifact_id: Box::new([0xab, 0xcd]),
            },
            targets: vec![super::super::dynamic_daq::Target {
                id: 8,
                mapped: map.map(0x1000, codec).unwrap(),
                conversion: Default::default(),
            }],
            writes: vec![Ok(Target {
                mapped: map.map(0x1000, codec).unwrap(),
                metadata: Metadata::default(),
            })],
            polled: Vec::new(),
            blocks: Vec::new(),
            chains: std::sync::Arc::default(),
            ids: vec![8],
            token: std::sync::Arc::new(()),
        }
    }

    fn session() -> Session {
        let mut session = Session::new(8, 8, Padding::Exact).unwrap();
        session.connect().unwrap();
        session.receive(&[0xff, 5, 0, 8, 8, 0, 1, 1]).unwrap();
        session.daq_control(Control::ProcessorInfo).unwrap();
        session.receive(&[0xff, 0x11, 0, 0, 4, 0, 0, 0]).unwrap();
        session.daq_control(Control::ResolutionInfo).unwrap();
        session.receive(&[0xff, 1, 4, 0, 0, 0x32, 1, 0]).unwrap();
        session.daq_control(Control::EventInfo(3)).unwrap();
        session.receive(&[0xff, 4, 1, 0, 10, 6, 0]).unwrap();
        session.get_status().unwrap();
        session.receive(&[0xff, 0, 0, 0, 0, 0]).unwrap();
        session
    }

    #[test]
    fn polled_targets_need_one_response_and_matching_identity() {
        assert!(prepared().with_polled(vec![9], 8).is_err(), "unknown ID");
        // Four bytes do not fit in one response of four bytes with its PID.
        assert!(prepared().with_polled(vec![8], 4).is_err());
        let plan = prepared().with_polled(vec![8], 8).unwrap();
        let mut session = session();
        assert!(plan
            .poll(
                &mut session,
                8,
                &plan.pointers(),
                IdentityEvidence::Epk(b"abcd")
            )
            .is_err());
        let command = plan.poll(&mut session, 8, &plan.pointers(), ID).unwrap();
        assert_eq!(command.as_bytes(), &[0xf4, 4, 0, 2, 4, 1, 0, 0]);
        let sample = plan.decode_poll(8, &[1, 0, 0, 0]).unwrap();
        assert_eq!(sample.signal, 8);
        assert!(sample.physical.is_ok());
        // One of a list can be read too, for an ECU without room for it.
        let listed = prepared();
        assert!(listed.polls(&[]).is_empty());
        assert_eq!(listed.polls(&[8])[0].1, Some((0x104, 2)));
        assert!(listed
            .poll(&mut self::session(), 8, &listed.pointers(), ID)
            .is_ok());
        assert!(listed
            .poll(&mut self::session(), 9, &listed.pointers(), ID)
            .is_err());
    }

    #[test]
    fn writes_need_verified_identity_authorization_and_an_acknowledged_address() {
        let context = TxContext {
            endpoint: 4,
            revision: 1,
            armed: true,
        };
        let value = RawValue::Unsigned(0x0102_0304);
        let plan = prepared();
        let mut session = session();
        for (identity, context) in [
            (IdentityEvidence::Epk(b"abcd"), context),
            (IdentityEvidence::UnverifiedAcknowledged, context),
            (
                ID,
                TxContext {
                    armed: false,
                    ..context
                },
            ),
            (
                ID,
                TxContext {
                    endpoint: 5,
                    ..context
                },
            ),
        ] {
            assert!(plan
                .prepare_write(&mut session, 8, value, &plan.pointers(), identity, context)
                .is_err());
            assert!(session.pending_command().is_none(), "nothing was sent");
        }
        // Out of range values, wrong types and unknown targets send nothing.
        for (id, value) in [
            (8, RawValue::Unsigned(1 << 32)),
            (8, RawValue::Signed(1)),
            (9, value),
        ] {
            assert!(plan
                .prepare_write(&mut session, id, value, &plan.pointers(), ID, context)
                .is_err());
            assert!(session.pending_command().is_none());
        }
        let command = plan
            .prepare_write(&mut session, 8, value, &plan.pointers(), ID, context)
            .unwrap();
        assert_eq!(command.as_bytes(), &[0xf6, 0, 0, 2, 4, 1, 0, 0]);
        session.receive(&[0xff]).unwrap();
        let command = plan.commit_write(&mut session, ID, context).unwrap();
        assert_eq!(command.as_bytes(), &[0xf0, 4, 4, 3, 2, 1]);
        session.receive(&[0xff]).unwrap();
        // One DOWNLOAD per acknowledged address.
        assert!(plan.commit_write(&mut session, ID, context).is_err());
        let command = plan.read_back(&mut session, 8, &plan.pointers()).unwrap();
        assert_eq!(command.as_bytes(), &[0xf4, 4, 0, 2, 4, 1, 0, 0]);
        assert_eq!(plan.decode_read_back(8, &[4, 3, 2, 1]), Ok(value));

        // Permission lost between both steps: the value is discarded.
        let mut revoked = self::session();
        plan.prepare_write(&mut revoked, 8, value, &plan.pointers(), ID, context)
            .unwrap();
        revoked.receive(&[0xff]).unwrap();
        let off = TxContext {
            armed: false,
            ..context
        };
        assert_eq!(
            plan.commit_write(&mut revoked, ID, off).unwrap_err(),
            Error::NotArmed
        );
        assert!(plan.commit_write(&mut revoked, ID, context).is_err());

        let mut unverified = prepared();
        unverified.identity = PreparedIdentity::Unverified;
        assert_eq!(
            unverified
                .prepare_write(
                    &mut self::session(),
                    8,
                    value,
                    &unverified.pointers(),
                    IdentityEvidence::UnverifiedAcknowledged,
                    context
                )
                .unwrap_err(),
            Error::DynamicDaqIdentityRequired
        );
    }

    #[test]
    fn prepared_daq_requires_consent_and_matching_identity_before_free() {
        let plan = prepared();
        let mut session = session();
        assert_eq!(
            plan.begin(
                &mut session,
                &plan.single_list(SPEC),
                &plan.pointers(),
                ID,
                false
            )
            .unwrap_err(),
            Error::DynamicDaqConsentRequired
        );
        for id in [
            IdentityEvidence::GetId(CompleteIdentity {
                kind: 129,
                ..GET_ID
            }),
            IdentityEvidence::GetId(CompleteIdentity {
                bytes: b"abcd00",
                ..GET_ID
            }),
            IdentityEvidence::GetId(CompleteIdentity {
                bytes: b"zzzz",
                ..GET_ID
            }),
            IdentityEvidence::Epk(b"abcd"),
            IdentityEvidence::UnverifiedAcknowledged,
        ] {
            assert_eq!(
                plan.begin(
                    &mut session,
                    &plan.single_list(SPEC),
                    &plan.pointers(),
                    id,
                    true
                )
                .unwrap_err(),
                Error::DynamicDaqIdentityRequired
            );
            assert!(session.pending_command().is_none());
        }
        assert!(plan.advance(&mut session).is_err());
    }

    #[test]
    fn epk_and_unverified_plans_accept_only_their_own_evidence() {
        let mut epk = prepared();
        epk.identity = PreparedIdentity::Epk {
            address: 0x8000_0014,
            extension: 0,
            expected: Box::new(*b"EPK1"),
        };
        assert_eq!(epk.epk_request(), Some((0x8000_0014, 0, 4)));
        let mut epk_session = session();
        for wrong in [
            IdentityEvidence::Epk(b"EPK2"),
            IdentityEvidence::Epk(b"EPK"),
            IdentityEvidence::UnverifiedAcknowledged,
            ID,
        ] {
            assert_eq!(
                epk.begin(
                    &mut epk_session,
                    &epk.single_list(SPEC),
                    &epk.pointers(),
                    wrong,
                    true
                )
                .unwrap_err(),
                Error::DynamicDaqIdentityRequired
            );
        }
        assert!(epk
            .begin(
                &mut epk_session,
                &epk.single_list(SPEC),
                &epk.pointers(),
                IdentityEvidence::Epk(b"EPK1"),
                true
            )
            .is_ok());

        let mut unverified = prepared();
        unverified.identity = PreparedIdentity::Unverified;
        assert_eq!(unverified.epk_request(), None);
        let mut session = session();
        assert_eq!(
            unverified
                .begin(
                    &mut session,
                    &unverified.single_list(SPEC),
                    &unverified.pointers(),
                    IdentityEvidence::UnverifiedAcknowledged,
                    false
                )
                .unwrap_err(),
            Error::DynamicDaqConsentRequired
        );
        assert_eq!(
            unverified
                .begin(
                    &mut session,
                    &unverified.single_list(SPEC),
                    &unverified.pointers(),
                    ID,
                    true
                )
                .unwrap_err(),
            Error::DynamicDaqIdentityRequired
        );
        assert!(unverified
            .begin(
                &mut session,
                &unverified.single_list(SPEC),
                &unverified.pointers(),
                IdentityEvidence::UnverifiedAcknowledged,
                true
            )
            .is_ok());
    }

    #[test]
    fn prepared_daq_owns_transaction_and_requires_all_acknowledgements() {
        let route = CanEndpoint::new(Route {
            source: SourceId::new(1),
            channel: ChannelId::new(2),
            request_id: CanId::standard(0x700).unwrap(),
            response_id: CanId::standard(0x701).unwrap(),
            format: CanFormat::Classic,
            bit_rate_switch: false,
            max_dlc: 8,
            padding: TxPadding::Minimal { byte: 0 },
        })
        .unwrap();
        let plan = prepared();
        let other = prepared();
        let mut session = session();
        let mut command = Some(
            plan.begin(
                &mut session,
                &plan.single_list(SPEC),
                &plan.pointers(),
                ID,
                true,
            )
            .unwrap(),
        );
        for opcode in [0xd6, 0xd5, 0xd4, 0xd3, 0xe2, 0xe1, 0xe0] {
            assert_eq!(command.unwrap().as_bytes()[0], opcode);
            assert!(plan.layout(&session, route).is_none());
            assert!(plan.advance(&mut session).is_err());
            session.receive(&[0xff]).unwrap();
            assert!(other.advance(&mut session).is_err());
            command = plan.advance(&mut session).unwrap();
        }
        assert!(command.is_none());
        assert_eq!(plan.layout(&session, route).unwrap().lists()[0].spec, SPEC);
        assert!(other.layout(&session, route).is_none());
        session.invalidate();
        assert!(plan.layout(&session, route).is_none());
        assert!(plan.advance(&mut session).is_err());
    }

    #[test]
    fn prepared_daq_allocates_one_list_per_request() {
        let map = ElementMap::new(0x2000, 4, 2, 0x204, AddressGranularity::Byte).unwrap();
        let codec = Codec::new(ScalarType::Unsigned(Width::Four), ByteOrder::LittleEndian);
        let mut plan = prepared();
        plan.targets.push(super::super::dynamic_daq::Target {
            id: 9,
            mapped: map.map(0x2000, codec).unwrap(),
            conversion: Default::default(),
        });
        let route = CanEndpoint::new(Route {
            source: SourceId::new(1),
            channel: ChannelId::new(2),
            request_id: CanId::standard(0x700).unwrap(),
            response_id: CanId::standard(0x701).unwrap(),
            format: CanFormat::Classic,
            bit_rate_switch: false,
            max_dlc: 8,
            padding: TxPadding::Minimal { byte: 0 },
        })
        .unwrap();
        let mut session = session();
        session.daq_control(Control::EventInfo(2)).unwrap();
        session.receive(&[0xff, 4, 1, 0, 100, 6, 0]).unwrap();
        session.get_status().unwrap();
        session.receive(&[0xff, 0, 0, 0, 0, 0]).unwrap();
        use super::super::dynamic_daq::ListRequest;
        let fast = ListRequest {
            spec: SPEC,
            signals: vec![8],
        };
        let slow = ListRequest {
            spec: ListSpec {
                list: 1,
                event: 2,
                prescaler: 1,
                timestamp: false,
            },
            signals: vec![9],
        };
        // GET_DAQ_EVENT_INFO reported one list for the fast event. A
        // rejected plan must leave the session ready for a valid allocation.
        let mut excess = slow.clone();
        excess.spec.event = fast.spec.event;
        let overbooked = [fast.clone(), excess];
        let fitted = plan
            .fit(&session, &overbooked, &plan.pointers(), ID)
            .unwrap();
        assert_eq!(fitted.left, [9]);
        assert_eq!(fitted.lists.len(), 1);
        assert!(plan
            .begin(&mut session, &overbooked, &plan.pointers(), ID, true)
            .is_err());

        // No target twice, lists numbered in order, known events.
        for invalid in [
            vec![slow.clone(), fast.clone()],
            vec![
                fast.clone(),
                ListRequest {
                    signals: vec![8],
                    ..slow.clone()
                },
            ],
            vec![
                fast.clone(),
                ListRequest {
                    signals: vec![8, 9],
                    ..slow.clone()
                },
            ],
            vec![
                fast.clone(),
                ListRequest {
                    spec: ListSpec {
                        event: 6,
                        ..slow.spec
                    },
                    ..slow.clone()
                },
            ],
        ] {
            assert!(plan
                .begin(&mut session, &invalid, &plan.pointers(), ID, true)
                .is_err());
        }
        let mut command = Some(
            plan.begin(
                &mut session,
                &[fast, slow.clone()],
                &plan.pointers(),
                ID,
                true,
            )
            .unwrap(),
        );
        for opcode in [
            0xd6, 0xd5, 0xd4, 0xd4, 0xd3, 0xd3, 0xe2, 0xe1, 0xe2, 0xe1, 0xe0, 0xe0,
        ] {
            let bytes = command.unwrap();
            assert_eq!(bytes.as_bytes()[0], opcode);
            session.receive(&[0xff]).unwrap();
            command = plan.advance(&mut session).unwrap();
        }
        assert!(command.is_none());
        let layout = plan.layout(&session, route).unwrap();
        assert_eq!(layout.lists().len(), 2);
        assert_eq!(layout.lists()[1].spec, slow.spec);
        assert_eq!(layout.lists()[1].event.cycle, 100);
    }
}
