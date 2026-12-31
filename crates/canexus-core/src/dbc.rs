//! Read-only selection of competing, already-loaded DBC definitions.
//!
//! A catalog is scoped to one runtime source/channel pair. The ordered
//! resources own their definitions; lookups borrow them without decoding,
//! copying payloads, allocating, or modifying the captured observation.
//! Import, resource revision management and signal decoding are separate.

pub mod attributes;
pub mod codec;
pub mod import;
pub mod signal;

use std::collections::{HashMap, HashSet};

use crate::{
    can::{CanFrame, CanId},
    event::{ChannelId, Observed, RawEventId},
    SourceId,
};

/// Identifies a DBC resource within its channel catalog, independent of order.
///
/// The caller assigns this identity; it is not a persistent project schema.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct DbcSourceId(u64);

impl DbcSourceId {
    /// Creates a caller-assigned resource identity.
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Returns the caller-assigned value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Runtime channel scope, including the source that owns the channel ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DbcChannel {
    /// Runtime capture source.
    pub source: SourceId,
    /// Channel local to that source.
    pub channel: ChannelId,
}

/// Invalid resource or catalog configuration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DbcCatalogError {
    /// A resource contains more than one definition for the same typed CAN ID.
    DuplicateMessage(CanId),
    /// A catalog contains the same resource identity more than once.
    DuplicateSource(DbcSourceId),
    /// The requested resource does not belong to the catalog.
    UnknownSource(DbcSourceId),
    /// The requested zero-based priority is outside the catalog.
    InvalidPriority(usize),
}

/// One read-only, indexed DBC resource with caller-provided definitions.
#[derive(Debug)]
pub struct DbcSource<T> {
    id: DbcSourceId,
    enabled: bool,
    messages: HashMap<CanId, T>,
}

impl<T> DbcSource<T> {
    /// Builds the resource index, rejecting ambiguous duplicate message IDs.
    ///
    /// Standard and extended IDs with equal numeric values are distinct keys.
    /// Allocation and validation occur at construction, not during lookup.
    pub fn new(
        id: DbcSourceId,
        enabled: bool,
        messages: impl IntoIterator<Item = (CanId, T)>,
    ) -> Result<Self, DbcCatalogError> {
        let mut index = HashMap::new();
        for (can_id, definition) in messages {
            if index.insert(can_id, definition).is_some() {
                return Err(DbcCatalogError::DuplicateMessage(can_id));
            }
        }
        Ok(Self {
            id,
            enabled,
            messages: index,
        })
    }

    /// Returns the resource identity, which is not affected by reordering.
    #[must_use]
    pub const fn id(&self) -> DbcSourceId {
        self.id
    }

    /// Reports whether this resource participates in interpretation.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Looks up a definition by its exact typed CAN identifier, without
    /// selecting an interpretation for an observation.
    #[must_use]
    pub fn message(&self, id: CanId) -> Option<&T> {
        self.messages.get(&id)
    }

    /// Enumerates imported definitions in unspecified order for resource
    /// browsers. No frames are fabricated and no definitions are cloned.
    pub fn messages(&self) -> impl Iterator<Item = (CanId, &T)> {
        self.messages
            .iter()
            .map(|(&id, definition)| (id, definition))
    }

    /// Transfers the imported definitions to a resource browser without
    /// cloning. Enumeration order is unspecified.
    pub fn into_messages(self) -> impl Iterator<Item = (CanId, T)> {
        self.messages.into_iter()
    }

    /// Returns the number of indexed messages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Reports whether this resource has no message definitions.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

/// A selected definition with its original observation and resource identity.
///
/// The definition is borrowed from the catalog. No decoded value is implied.
#[derive(Debug, PartialEq, Eq)]
pub struct DbcInterpretation<'a, T> {
    /// Source and sequence of the unmodified raw event.
    pub event: RawEventId,
    /// Channel scope used for selection.
    pub channel: DbcChannel,
    /// Standard or extended message identifier.
    pub can_id: CanId,
    /// DBC resource that supplied this definition.
    pub dbc_source: DbcSourceId,
    /// Immutable reference to the resource's message definition.
    pub definition: &'a T,
}

/// Priority-ordered, channel-scoped DBC resource catalog.
///
/// The first enabled resource defining a message wins by default. Other
/// enabled resources remain available in the same order, for lazy decoding.
/// Disabled or unrelated resources never participate in a lookup.
#[derive(Debug)]
pub struct DbcCatalog<T> {
    channel: DbcChannel,
    sources: Vec<DbcSource<T>>,
}

impl<T> DbcCatalog<T> {
    /// Creates a catalog in the supplied highest-to-lowest priority order.
    ///
    /// Duplicate resource identities are rejected, even when disabled.
    pub fn new(channel: DbcChannel, sources: Vec<DbcSource<T>>) -> Result<Self, DbcCatalogError> {
        let mut identities = HashSet::with_capacity(sources.len());
        for source in &sources {
            if !identities.insert(source.id) {
                return Err(DbcCatalogError::DuplicateSource(source.id));
            }
        }
        Ok(Self { channel, sources })
    }

    /// Returns the runtime channel covered by this catalog.
    #[must_use]
    pub const fn channel(&self) -> DbcChannel {
        self.channel
    }

    /// Lists resources in priority order, including disabled resources.
    #[must_use]
    pub fn sources(&self) -> &[DbcSource<T>] {
        &self.sources
    }

    /// Changes participation without changing priority or resource identity.
    pub fn set_enabled(&mut self, id: DbcSourceId, enabled: bool) -> Result<(), DbcCatalogError> {
        let index = self.source_index(id)?;
        self.sources[index].enabled = enabled;
        Ok(())
    }

    /// Moves a resource to a zero-based priority in the full resource list.
    ///
    /// Other resources keep their relative order; an invalid move leaves the
    /// catalog unchanged. The final index includes disabled resources.
    pub fn move_source(&mut self, id: DbcSourceId, priority: usize) -> Result<(), DbcCatalogError> {
        let old_index = self.source_index(id)?;
        if priority >= self.sources.len() {
            return Err(DbcCatalogError::InvalidPriority(priority));
        }
        if old_index != priority {
            let source = self.sources.remove(old_index);
            self.sources.insert(priority, source);
        }
        Ok(())
    }

    /// Returns the highest-priority enabled matching definition, if any.
    #[must_use]
    pub fn default_interpretation(
        &self,
        observed: &Observed<CanFrame>,
    ) -> Option<DbcInterpretation<'_, T>> {
        self.interpretations(observed).next()
    }

    /// Lazily iterates all enabled matching definitions in priority order.
    ///
    /// Each visited resource requires at most one hash lookup. The iterator
    /// allocates no storage and copies no message definition or payload.
    /// Observations from other sources/channels and remote frames yield no
    /// interpretations. The raw event is never modified.
    pub fn interpretations<'a>(
        &'a self,
        observed: &Observed<CanFrame>,
    ) -> impl Iterator<Item = DbcInterpretation<'a, T>> + 'a {
        let event = observed.id;
        let channel = self.channel;
        let can_id = observed.value.id();
        let applicable = event.source == channel.source
            && observed.channel == channel.channel
            && !observed.value.flags().remote;
        self.sources
            .iter()
            .filter(move |source| applicable && source.enabled)
            .filter_map(move |source| {
                source
                    .messages
                    .get(&can_id)
                    .map(|definition| DbcInterpretation {
                        event,
                        channel,
                        can_id,
                        dbc_source: source.id,
                        definition,
                    })
            })
    }

    fn source_index(&self, id: DbcSourceId) -> Result<usize, DbcCatalogError> {
        self.sources
            .iter()
            .position(|source| source.id == id)
            .ok_or(DbcCatalogError::UnknownSource(id))
    }
}

/// Parse integer-valued decimal and scientific notation without rounding a
/// fraction to a neighbouring raw value. Work is bounded by the token length.
fn decimal_integer(token: &str) -> Option<i64> {
    if let Ok(value) = token.parse::<i64>() {
        return Some(value);
    }
    let negative = token.starts_with('-');
    let unsigned = token.strip_prefix(['+', '-']).unwrap_or(token);
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((base, power)) => (base, power.parse::<i64>().ok()?),
        None => (unsigned, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = whole.bytes().chain(fraction.bytes());
    let len = whole.len() + fraction.len();
    if len == 0 || !digits.clone().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    if digits.clone().all(|digit| digit == b'0') {
        return Some(0);
    }
    // A shifted decimal point may discard only trailing zeroes.
    let point = usize::try_from((whole.len() as i64).checked_add(exponent)?).ok()?;
    if digits.clone().skip(point).any(|digit| digit != b'0') {
        return None;
    }
    let zeros = u32::try_from(point.saturating_sub(len)).ok()?;
    let scale = 10_i64.checked_pow(zeros)?;
    // Accumulate with the original sign so i64::MIN is representable.
    let mut value = 0_i64;
    for digit in digits.take(point) {
        let n = i64::from(digit - b'0');
        value = value
            .checked_mul(10)?
            .checked_add(if negative { -n } else { n })?;
    }
    value.checked_mul(scale)
}

#[test]
fn decimal_integer_checks_exact_boundaries_and_exponents() {
    for (text, expected) in [
        ("9223372036854775807.0", Some(i64::MAX)),
        ("-92233720368547758080e-1", Some(i64::MIN)),
        ("9223372036854775808.0", None),
        ("-9223372036854775809.0", None),
        ("9007199254740993.0", Some(9007199254740993)),
        ("+.25E+2", Some(25)),
        ("-0.00e-123", Some(0)),
        ("1e1000000000", None),
        ("1e-1000000000", None),
        ("1.1.0", None),
        ("--1", None),
        (".", None),
    ] {
        assert_eq!(decimal_integer(text), expected, "{text}");
    }
}
