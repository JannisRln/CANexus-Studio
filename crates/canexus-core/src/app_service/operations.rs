//! Bounded registry of asynchronous operations.
//!
//! An operation is bound to one client, one exact scope (and therefore one
//! project or session generation) and one permission. Results carry that scope
//! as a tag. The registry itself holds no authorization logic; the service
//! re-checks the grant at dispatch and at delivery.

use std::collections::VecDeque;

use super::{next_id, ClientHandle, ErrorKind, Permission, Scope, ServiceError};

/// Maximum retained operation records (in flight and finished).
pub const MAX_OPERATIONS: usize = 256;
/// Most records (in flight and finished) one client may hold, so a few
/// clients cannot exhaust the registry.
pub const MAX_RECORDS_PER_CLIENT: usize = 16;
/// Largest result payload one operation may deliver.
pub const MAX_RESULT_BYTES: usize = 16 * 1024;

/// Process-local, never reused operation identity.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct OperationId(u64);

impl OperationId {
    /// Numeric value for logs and external correlation.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Lifecycle of an asynchronous operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationState {
    /// Accepted, not yet dispatched to a worker.
    Pending,
    /// Dispatched; authorization was re-checked.
    Running,
    /// Finished with a delivered result.
    Done,
    /// Finished with an error.
    Failed(ErrorKind),
    /// Cancelled by the client, a revocation or a stale generation.
    Cancelled,
}

impl OperationState {
    /// Whether the operation can no longer change state.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed(_) | Self::Cancelled)
    }
}

/// A delivered result, tagged with the scope (and thus generation) it ran in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationResult {
    /// Exact scope the operation was started in.
    pub scope: Scope,
    /// Bounded host-defined payload.
    pub bytes: Vec<u8>,
}

/// Snapshot of one operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperationStatus {
    pub id: OperationId,
    pub client: ClientHandle,
    pub scope: Scope,
    pub permission: Permission,
    pub state: OperationState,
    pub result: Option<OperationResult>,
}

#[derive(Default)]
pub(super) struct OperationRegistry {
    records: VecDeque<OperationStatus>,
}

impl OperationRegistry {
    pub(super) fn in_flight(&self, client: ClientHandle) -> usize {
        self.records
            .iter()
            .filter(|op| op.client == client && !op.state.is_terminal())
            .count()
    }

    pub(super) fn begin(
        &mut self,
        client: ClientHandle,
        scope: Scope,
        permission: Permission,
        max_in_flight: usize,
    ) -> Result<OperationId, ServiceError> {
        if self.in_flight(client) >= max_in_flight {
            return Err(ErrorKind::LimitReached.into());
        }
        let own = self.records.iter().filter(|op| op.client == client).count();
        if own >= MAX_RECORDS_PER_CLIENT {
            // Prefer evicting this client's own finished results.
            let Some(index) = self
                .records
                .iter()
                .position(|op| op.client == client && op.state.is_terminal())
            else {
                return Err(ErrorKind::LimitReached.into());
            };
            self.records.remove(index);
        }
        if self.records.len() >= MAX_OPERATIONS {
            // Evict the oldest finished record; never an in-flight one.
            let Some(index) = self.records.iter().position(|op| op.state.is_terminal()) else {
                return Err(ErrorKind::LimitReached.into());
            };
            self.records.remove(index);
        }
        let id = OperationId(next_id()?);
        self.records.push_back(OperationStatus {
            id,
            client,
            scope,
            permission,
            state: OperationState::Pending,
            result: None,
        });
        Ok(id)
    }

    pub(super) fn get(&self, id: OperationId) -> Option<&OperationStatus> {
        self.records.iter().find(|op| op.id == id)
    }

    pub(super) fn get_mut(&mut self, id: OperationId) -> Option<&mut OperationStatus> {
        self.records.iter_mut().find(|op| op.id == id)
    }

    /// Cancels every non-terminal operation matching the predicate.
    pub(super) fn cancel_matching(&mut self, matches: impl Fn(&OperationStatus) -> bool) -> usize {
        let mut count = 0;
        for op in &mut self.records {
            if !op.state.is_terminal() && matches(op) {
                op.state = OperationState::Cancelled;
                op.result = None;
                count += 1;
            }
        }
        count
    }

    /// Drops stored results of finished operations matching the predicate.
    pub(super) fn clear_results(&mut self, matches: impl Fn(&OperationStatus) -> bool) {
        for op in &mut self.records {
            if matches(op) {
                op.result = None;
            }
        }
    }

    pub(super) fn forget_matching(&mut self, matches: impl Fn(&OperationStatus) -> bool) {
        self.records.retain(|op| !matches(op));
    }

    pub(super) fn len(&self) -> usize {
        self.records.len()
    }
}
