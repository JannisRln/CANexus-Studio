//! External-adapter authentication and per-client resource limits.

use std::time::{Duration, Instant};

use super::{ErrorKind, Origin};

/// Largest credential blob accepted by [`super::AppService::connect_authenticated`].
pub const MAX_CREDENTIAL_BYTES: usize = 4096;
/// Hard ceiling for a client's in-flight asynchronous operations.
pub const MAX_IN_FLIGHT_HARD: usize = 64;
/// Hard ceiling for a client's commands per rate window.
pub const MAX_COMMANDS_HARD: u32 = 10_000;
const MIN_WINDOW: Duration = Duration::from_millis(10);
const MAX_WINDOW: Duration = Duration::from_secs(60);

/// A credential check failed. Carries no detail so nothing leaks to the client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuthDenied;

/// Host-supplied authentication of external adapter clients (MCP, assistant).
///
/// The service never inspects credentials itself. Without an installed
/// authenticator every external client is denied. The credential bytes are
/// opaque, bounded by [`MAX_CREDENTIAL_BYTES`] and never stored.
pub trait Authenticator: Send {
    /// Accepts or denies one connection attempt of an external client kind.
    fn authenticate(&mut self, origin: Origin, credentials: &[u8]) -> Result<(), AuthDenied>;
}

impl Origin {
    /// Whether this client kind is an external adapter that must authenticate.
    #[must_use]
    pub const fn is_external(self) -> bool {
        matches!(self, Self::Mcp | Self::Assistant)
    }

    /// Whether this client kind may ever hold an active-operation approval in
    /// v1. Plugins and MCP/assistant clients never may (DEV-DEC-021).
    #[must_use]
    pub const fn may_hold_active_approval(self) -> bool {
        matches!(self, Self::Gui | Self::Cli | Self::Script | Self::Macro)
    }
}

/// Per-client resource limits. Owner-set; a client cannot change its own.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientLimits {
    /// Maximum pending or running asynchronous operations.
    pub max_in_flight: usize,
    /// Maximum rate-limited commands per [`Self::window`].
    pub max_commands: u32,
    /// Length of the fixed rate window (10 ms to 60 s).
    pub window: Duration,
}

impl ClientLimits {
    /// Conservative defaults by client kind; external adapters are stricter.
    #[must_use]
    pub const fn for_origin(origin: Origin) -> Self {
        if origin.is_external() {
            Self {
                max_in_flight: 4,
                max_commands: 60,
                window: Duration::from_secs(1),
            }
        } else {
            Self {
                max_in_flight: 8,
                max_commands: 200,
                window: Duration::from_secs(1),
            }
        }
    }

    pub(super) fn validate(self) -> Result<(), ErrorKind> {
        if self.max_in_flight == 0
            || self.max_in_flight > MAX_IN_FLIGHT_HARD
            || self.max_commands == 0
            || self.max_commands > MAX_COMMANDS_HARD
            || self.window < MIN_WINDOW
            || self.window > MAX_WINDOW
        {
            return Err(ErrorKind::LimitReached);
        }
        Ok(())
    }
}

/// Fixed-window command counter; bounded state of two words.
#[derive(Clone, Copy, Debug)]
pub(super) struct RateWindow {
    start: Instant,
    used: u32,
}

impl RateWindow {
    pub(super) const fn new(now: Instant) -> Self {
        Self {
            start: now,
            used: 0,
        }
    }

    /// Counts one command; refuses once the window budget is exhausted.
    pub(super) fn take(&mut self, limits: ClientLimits, now: Instant) -> Result<(), ErrorKind> {
        if now.saturating_duration_since(self.start) >= limits.window {
            self.start = now;
            self.used = 0;
        }
        if self.used >= limits.max_commands {
            return Err(ErrorKind::RateLimited);
        }
        self.used += 1;
        Ok(())
    }
}
