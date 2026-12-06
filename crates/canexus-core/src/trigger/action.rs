//! Typed trigger actions. The engine only emits them; the caller dispatches.

/// Identifier of a logging target (recorder, filter scope) chosen by the host.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LoggingTargetId(pub u32);

/// Host-assigned reference to a configured TX job or sequence.
///
/// This is a configuration reference, not a scheduler `JobId`: the scheduler
/// allocates job ids only when a job starts.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TxJobRef(pub u32);

/// Host-assigned identifier of a permitted script entry point.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ScriptId(pub u32);

/// Authorization a dispatcher must verify before performing an action.
///
/// The engine never grants or checks these; it states them so that a
/// dispatcher cannot execute a gated action without consulting policy.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum RequiredAuthorization {
    /// Starting transmission needs a `transmit::TxAuthorization` covering the
    /// job's channels (and physical-bus confirmation where applicable).
    TxStart,
    /// Running a script needs an explicit script permission.
    ScriptInvocation,
}

/// One action requested by a firing trigger.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TriggerAction {
    /// Add a bookmark with the given label at the firing time.
    Bookmark {
        /// Bookmark label.
        label: String,
    },
    /// Show a notification.
    Notify {
        /// Notification text.
        text: String,
    },
    /// Start logging to the target.
    StartLogging {
        /// Logging target.
        target: LoggingTargetId,
    },
    /// Stop logging to the target.
    StopLogging {
        /// Logging target.
        target: LoggingTargetId,
    },
    /// Start a TX job; gated by [`RequiredAuthorization::TxStart`].
    StartTx {
        /// Job reference.
        job: TxJobRef,
        /// Always [`RequiredAuthorization::TxStart`].
        requires: RequiredAuthorization,
    },
    /// Stop a TX job. Stopping is never gated.
    StopTx {
        /// Job reference.
        job: TxJobRef,
    },
    /// Invoke a permitted script; gated by
    /// [`RequiredAuthorization::ScriptInvocation`].
    InvokeScript {
        /// Script entry point.
        id: ScriptId,
        /// Always [`RequiredAuthorization::ScriptInvocation`].
        requires: RequiredAuthorization,
    },
}

impl TriggerAction {
    /// Creates a bookmark action.
    #[must_use]
    pub fn bookmark(label: impl Into<String>) -> Self {
        Self::Bookmark {
            label: label.into(),
        }
    }

    /// Creates a notification action.
    #[must_use]
    pub fn notify(text: impl Into<String>) -> Self {
        Self::Notify { text: text.into() }
    }

    /// Creates a start-TX action that carries its authorization requirement.
    #[must_use]
    pub const fn start_tx(job: TxJobRef) -> Self {
        Self::StartTx {
            job,
            requires: RequiredAuthorization::TxStart,
        }
    }

    /// Creates a script invocation that carries its authorization requirement.
    #[must_use]
    pub const fn invoke_script(id: ScriptId) -> Self {
        Self::InvokeScript {
            id,
            requires: RequiredAuthorization::ScriptInvocation,
        }
    }

    /// Returns the authorization the dispatcher must verify, if any.
    #[must_use]
    pub const fn required_authorization(&self) -> Option<RequiredAuthorization> {
        match self {
            Self::StartTx { requires, .. } | Self::InvokeScript { requires, .. } => Some(*requires),
            _ => None,
        }
    }

    pub(crate) fn text_len(&self) -> usize {
        match self {
            Self::Bookmark { label } => label.len(),
            Self::Notify { text } => text.len(),
            _ => 0,
        }
    }

    /// Reports whether a gated action carries the requirement for its kind.
    pub(crate) fn requirement_consistent(&self) -> bool {
        match self {
            Self::StartTx { requires, .. } => *requires == RequiredAuthorization::TxStart,
            Self::InvokeScript { requires, .. } => {
                *requires == RequiredAuthorization::ScriptInvocation
            }
            _ => true,
        }
    }
}
