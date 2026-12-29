//! How far the scripts of one session are behind.
//!
//! A measurement never waits for a script. A replay can: its host asks here
//! before it hands over more (REQ-SCR-014).

use super::ScriptStatus;
use crate::app_service::ClientHandle;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Positions up to which scripts have read one list.
#[derive(Debug, Default)]
pub(super) struct Readers(Mutex<HashMap<ClientHandle, u64>>);

impl Readers {
    fn lock(&self) -> MutexGuard<'_, HashMap<ClientHandle, u64>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The script has everything before `position`.
    pub(super) fn note(&self, client: ClientHandle, position: u64) {
        self.lock().insert(client, position);
    }

    pub(super) fn forget(&self, client: ClientHandle) {
        self.lock().remove(&client);
    }

    fn backlogs(&self, list: ScriptList, next: u64) -> Vec<ScriptBacklog> {
        let entries = self.lock();
        entries
            .iter()
            .map(|(&client, &position)| ScriptBacklog {
                client,
                list,
                position,
                waiting: next.saturating_sub(position),
            })
            .collect()
    }
}

/// A list scripts read at their own pace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ScriptList {
    /// Events of protocol modules.
    Events,
    /// Measured values.
    Values,
    /// Changes of the channel and recording state.
    States,
    /// Values of computed signals.
    Computed,
}

/// What one script has not read yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScriptBacklog {
    pub client: ClientHandle,
    pub list: ScriptList,
    /// Grows whenever the script reads.
    pub position: u64,
    /// Entries behind `position`.
    pub waiting: u64,
}

impl ScriptStatus {
    /// Backlog of every script that reads events or measured values.
    #[must_use]
    pub fn backlogs(&self) -> Vec<ScriptBacklog> {
        let mut all = self
            .modules
            .readers
            .backlogs(ScriptList::Events, self.modules.next());
        all.extend(
            self.values
                .readers
                .backlogs(ScriptList::Values, self.values.next()),
        );
        all.extend(
            self.readers
                .backlogs(ScriptList::States, self.next_change()),
        );
        all.extend(self.signals.backlogs());
        all
    }

    pub(super) fn forget_reader(&self, client: ClientHandle) {
        self.modules.readers.forget(client);
        self.values.readers.forget(client);
        self.readers.forget(client);
    }
}
