//! Explicit, route-scoped J1939 DBC selection by canonical PGN.
//!
//! The ordinary DBC catalog continues to match exact CAN identifiers. Only
//! resources explicitly supplied to this catalog are interpreted as J1939.

use super::{Header, Message, Pgn, Provenance};
use crate::{
    can::CanId,
    dbc::{codec::DbcSignalOutcome, import::DbcMessage, DbcChannel, DbcSource, DbcSourceId},
};
use std::collections::{HashMap, HashSet};

/// Configuration or message-level interpretation failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    UnsupportedIdentifier(CanId),
    DuplicatePgn { resource: DbcSourceId, pgn: Pgn },
    DuplicateResource(DbcSourceId),
    UnknownResource(DbcSourceId),
    InvalidPriority(usize),
    PayloadLength { expected: u8, actual: usize },
}

struct Source {
    id: DbcSourceId,
    enabled: bool,
    messages: HashMap<Pgn, (CanId, DbcMessage)>,
}

/// Priority-ordered, explicitly selected J1939 definition resources.
pub struct Catalog {
    route: DbcChannel,
    sources: Vec<Source>,
}

/// One borrowed interpretation, retaining the original definition ID and
/// observed J1939 endpoints. A reassembled payload is not a CAN frame.
pub struct Interpretation<'a> {
    pub resource: DbcSourceId,
    pub definition_id: CanId,
    pub definition: &'a DbcMessage,
    pub pgn: Pgn,
    pub source: u8,
    pub destination: Option<u8>,
    pub first: Provenance,
    pub last: Provenance,
    payload: &'a [u8],
}

impl Interpretation<'_> {
    /// Decodes the selected DBC's scaling, multiplexing and labels.
    ///
    /// J1939-specific SPN error/not-available encodings are not inferred from
    /// arbitrary DBC signals. A definition must explicitly describe them.
    pub fn decode(&self) -> Result<Vec<DbcSignalOutcome<'_>>, Error> {
        if self.payload.len() != usize::from(self.definition.length) {
            return Err(Error::PayloadLength {
                expected: self.definition.length,
                actual: self.payload.len(),
            });
        }
        Ok(self.definition.decode_payload_signals(self.payload))
    }
}

impl Catalog {
    /// Consumes ordered resources, rejecting PGN collisions within one file.
    /// Priority, source address and PDU1 destination do not affect lookup.
    /// Standard identifiers and extended data pages are outside this profile.
    pub fn new(
        route: DbcChannel,
        sources: Vec<DbcSource<DbcMessage>>,
    ) -> Result<Self, Error> {
        let mut identities = HashSet::with_capacity(sources.len());
        let mut indexed = Vec::with_capacity(sources.len());
        for source in sources {
            let id = source.id();
            if !identities.insert(id) {
                return Err(Error::DuplicateResource(id));
            }
            let enabled = source.is_enabled();
            let mut messages = HashMap::with_capacity(source.len());
            for (can_id, definition) in source.into_messages() {
                let header = Header::decode(can_id)
                    .filter(|header| header.pgn.raw() & 0x20000 == 0)
                    .ok_or(Error::UnsupportedIdentifier(can_id))?;
                if messages.insert(header.pgn, (can_id, definition)).is_some() {
                    return Err(Error::DuplicatePgn {
                        resource: id,
                        pgn: header.pgn,
                    });
                }
            }
            indexed.push(Source {
                id,
                enabled,
                messages,
            });
        }
        Ok(Self {
            route,
            sources: indexed,
        })
    }

    fn source_index(&self, id: DbcSourceId) -> Result<usize, Error> {
        self.sources
            .iter()
            .position(|source| source.id == id)
            .ok_or(Error::UnknownResource(id))
    }

    /// Enables or disables a resource without altering its priority.
    pub fn set_enabled(&mut self, id: DbcSourceId, enabled: bool) -> Result<(), Error> {
        let index = self.source_index(id)?;
        self.sources[index].enabled = enabled;
        Ok(())
    }

    /// Reorders a resource within the full priority list.
    pub fn move_source(&mut self, id: DbcSourceId, priority: usize) -> Result<(), Error> {
        let index = self.source_index(id)?;
        if priority >= self.sources.len() {
            return Err(Error::InvalidPriority(priority));
        }
        let source = self.sources.remove(index);
        self.sources.insert(priority, source);
        Ok(())
    }

    /// Returns all enabled matching definitions in priority order, without
    /// allocating or copying payload bytes. Foreign capture routes yield none.
    pub fn interpretations<'a>(
        &'a self,
        message: &'a Message<'_>,
    ) -> impl Iterator<Item = Interpretation<'a>> + 'a {
        let applicable = message.first.id.source == self.route.source
            && message.last.id.source == self.route.source
            && message.channel == self.route.channel;
        self.sources
            .iter()
            .filter(move |source| applicable && source.enabled)
            .filter_map(move |source| {
                source
                    .messages
                    .get(&message.pgn)
                    .map(|(id, definition)| Interpretation {
                        resource: source.id,
                        definition_id: *id,
                        definition,
                        pgn: message.pgn,
                        source: message.source,
                        destination: message.destination,
                        first: message.first,
                        last: message.last,
                        payload: message.payload.as_ref(),
                    })
            })
    }

    /// Returns the highest-priority enabled interpretation.
    pub fn default_interpretation<'a>(
        &'a self,
        message: &'a Message<'_>,
    ) -> Option<Interpretation<'a>> {
        self.interpretations(message).next()
    }
}
