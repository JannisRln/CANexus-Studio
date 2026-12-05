//! Client-side SecurityAccess (0x27) driver and key provider contract.
//!
//! The caller supplies a [`SecurityProvider`] (REQ-DIAG-005). Secrets such as
//! algorithms or keys belong to that provider and must never be stored in
//! versioned project files. This module keeps no seed or key after use.
//! Protection is limited to: `Debug` redaction (`SecretBytes`, `Request`,
//! `Response`, `Proposal`, `Completed` for SID 0x27) and a best-effort wipe of
//! `SecretBytes` on drop. `Proposal` and `Completed` raw byte buffers are
//! kept for the audit trail (REQ-DIAG-004) and are not wiped.

use std::time::Duration;

use super::client::{Authorization, Client, Completed, Proposal, UdsError};
use super::codec::{Nrc, Request, Response, SecretBytes};

/// Provider failure. Variants carry no secret material.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderError {
    /// Provider cannot be reached or is not authorized right now.
    Unavailable,
    /// Provider has no algorithm for the level.
    UnsupportedLevel,
    /// Key computation failed.
    Failed,
}

/// Computes a key from a seed. Implemented by the caller.
///
/// `level` is the requestSeed level (odd). Implementations must not log the
/// seed or the key. Closures `Fn(u8, &[u8]) -> Result<SecretBytes, ProviderError>`
/// implement the trait. A custom `Debug` should never print secrets.
pub trait SecurityProvider {
    /// Returns the key for `seed` at `level`.
    fn key_for_seed(&self, level: u8, seed: &[u8]) -> Result<SecretBytes, ProviderError>;
}

impl<F> SecurityProvider for F
where
    F: Fn(u8, &[u8]) -> Result<SecretBytes, ProviderError>,
{
    fn key_for_seed(&self, level: u8, seed: &[u8]) -> Result<SecretBytes, ProviderError> {
        self(level, seed)
    }
}

/// Which step of the exchange failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SecurityStage {
    RequestSeed,
    SendKey,
}

/// SecurityAccess failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityError {
    /// Level is not an odd requestSeed level (0x01..=0x7D).
    InvalidLevel,
    /// The underlying request failed.
    Uds(UdsError),
    /// Provider failed; no sendKey was produced.
    Provider(ProviderError),
    /// The server answered with a negative response, for example 0x35
    /// invalidKey, 0x36 exceededNumberOfAttempts or 0x37
    /// requiredTimeDelayNotExpired.
    Rejected { stage: SecurityStage, nrc: Nrc },
    /// Response does not fit the current stage.
    UnexpectedResponse,
}

impl From<UdsError> for SecurityError {
    fn from(error: UdsError) -> Self {
        Self::Uds(error)
    }
}

/// Outcome of feeding one completed request to [`SecurityAccess`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SecurityStep {
    /// Transmit this sendKey proposal, then feed its completion.
    SendKey(Proposal),
    /// Level unlocked. `already_unlocked` is true for an all-zero seed.
    Unlocked { already_unlocked: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    AwaitSeed,
    AwaitKey,
    Finished,
}

/// Drives requestSeed, provider and sendKey as two authorized requests.
///
/// The owner transmits each [`Proposal`] and passes the resulting
/// [`Completed`] to [`SecurityAccess::on_completed`]. Security access is
/// state-changing, so the authorization must include `with_state_changing`.
/// The seed is not stored. `Debug` shows only level and stage.
#[derive(Debug)]
pub struct SecurityAccess {
    level: u8,
    stage: Stage,
}

impl SecurityAccess {
    /// Starts with requestSeed for `level` (odd).
    pub fn start(
        client: &mut Client,
        authorization: &Authorization,
        level: u8,
        now: Duration,
    ) -> Result<(Self, Proposal), SecurityError> {
        if level.is_multiple_of(2) || level > 0x7d {
            return Err(SecurityError::InvalidLevel);
        }
        let proposal = client.begin(
            authorization,
            Request::SecurityAccessRequestSeed {
                level,
                data: Vec::new(),
            },
            now,
        )?;
        Ok((
            Self {
                level,
                stage: Stage::AwaitSeed,
            },
            proposal,
        ))
    }

    /// Requested seed level.
    #[must_use]
    pub fn level(&self) -> u8 {
        self.level
    }

    /// Consumes the completion of the previous proposal.
    ///
    /// After requestSeed the provider is asked for the key and the sendKey
    /// request is begun. After any error the helper is finished.
    pub fn on_completed(
        &mut self,
        completed: &Completed,
        provider: &dyn SecurityProvider,
        client: &mut Client,
        authorization: &Authorization,
        now: Duration,
    ) -> Result<SecurityStep, SecurityError> {
        let stage = self.stage;
        self.stage = Stage::Finished;
        let step = match stage {
            Stage::AwaitSeed => SecurityStage::RequestSeed,
            Stage::AwaitKey => SecurityStage::SendKey,
            Stage::Finished => return Err(SecurityError::UnexpectedResponse),
        };
        match &completed.response {
            Some(Response::Negative { nrc, .. }) => Err(SecurityError::Rejected {
                stage: step,
                nrc: *nrc,
            }),
            Some(Response::SecurityAccessSeed { level, seed })
                if step == SecurityStage::RequestSeed && *level == self.level =>
            {
                if seed.expose().iter().all(|b| *b == 0) {
                    return Ok(SecurityStep::Unlocked {
                        already_unlocked: true,
                    });
                }
                let key = provider
                    .key_for_seed(self.level, seed.expose())
                    .map_err(SecurityError::Provider)?;
                let proposal = client.begin(
                    authorization,
                    Request::SecurityAccessSendKey {
                        level: self.level + 1,
                        key,
                    },
                    now,
                )?;
                self.stage = Stage::AwaitKey;
                Ok(SecurityStep::SendKey(proposal))
            }
            Some(Response::SecurityAccessKeyAccepted { level })
                if step == SecurityStage::SendKey && *level == self.level + 1 =>
            {
                Ok(SecurityStep::Unlocked {
                    already_unlocked: false,
                })
            }
            _ => Err(SecurityError::UnexpectedResponse),
        }
    }
}
