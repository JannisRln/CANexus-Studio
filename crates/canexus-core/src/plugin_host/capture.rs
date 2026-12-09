//! Typed, nonblocking plugin capture delivery over the existing session queues.
//!
//! Internal API only. The owner drives callbacks on a worker, never on a
//! capture producer or GUI thread. Plugins cannot obtain receiver handles.

use super::{
    matches_measurement, Diagnostic, Error, Event, Handle, Host, LifecycleState, NEXT_HANDLE,
};
use crate::{
    app_service::{AppService, ErrorKind, Permission, SessionHandle},
    can::CanFrame,
    event::Observed,
    ingest::BudgetedBytes,
    session::{provider::StartedProvider, EthernetSubscription, Subscription, SubscriptionStatus},
    SourceId,
};
use std::{
    sync::{atomic::Ordering, mpsc::RecvTimeoutError},
    time::Duration,
};

/// Additional host limit; session queue and consumer limits also apply.
pub const MAX_FEEDS_PER_INSTANCE: usize = 8;

/// Non-reused identity of a host-owned subscription.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FeedId(u64);

/// A transport-typed view of the existing immutable capture batch.
/// No frame serialization or per-observation allocation is performed.
pub enum Batch<'a> {
    Can(&'a [Observed<CanFrame>]),
    Ethernet(&'a [Observed<BudgetedBytes>]),
}

impl Batch<'_> {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Can(events) => events.len(),
            Self::Ethernet(events) => events.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One callback carries generation, source and cumulative queue loss counters.
pub struct Delivery<'a> {
    pub session: SessionHandle,
    pub source: SourceId,
    pub status: SubscriptionStatus,
    pub batch: Batch<'a>,
}

/// Poll result; empty queues do not block and do not call the runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Poll {
    Empty,
    Delivered { events: usize },
}

enum Receiver {
    Can(Subscription),
    Ethernet(EthernetSubscription),
}

impl Receiver {
    fn status(&self) -> Option<SubscriptionStatus> {
        match self {
            Self::Can(receiver) => receiver.status(),
            Self::Ethernet(receiver) => receiver.status(),
        }
    }
}

pub(super) struct Feed {
    pub(super) session: SessionHandle,
    pub(super) source: SourceId,
    receiver: Receiver,
}

impl Host<'_> {
    /// Owner-only: attach a bounded consumer to a previously granted source.
    /// The runtime receives only borrowed observations when poll_capture runs.
    pub fn subscribe_capture(
        &mut self,
        service: &AppService,
        instance: Handle,
        session: SessionHandle,
        source: SourceId,
        queue_batches: usize,
    ) -> Result<FeedId, Error> {
        let item = self
            .instances
            .get_mut(&instance)
            .ok_or(Error::StaleHandle)?;
        if !matches_measurement(item.measurement, session) {
            return Err(Error::Service(ErrorKind::PermissionDenied));
        }
        let registration = self
            .plugins
            .get(item.plugin_id)
            .ok_or(Error::MissingPlugin)?;
        if !registration
            .manifest
            .capabilities
            .allows(Permission::ReceiveCapture(source))
        {
            return Err(Error::UndeclaredCapability);
        }
        service
            .authorize_plugin_receive(item.client, session, source)
            .map_err(Error::Service)?;
        if item
            .feeds
            .values()
            .any(|feed| feed.session == session && feed.source == source)
        {
            return Err(Error::DuplicateSubscription);
        }
        if item.feeds.len() >= MAX_FEEDS_PER_INSTANCE {
            return Err(Error::SubscriptionLimit);
        }
        let receiver = match service.capture(session).ok_or(Error::SubscriptionClosed)? {
            StartedProvider::Can(session) => Receiver::Can(
                session
                    .subscribe(source, queue_batches)
                    .map_err(|_| Error::SubscriptionFailed)?,
            ),
            StartedProvider::Ethernet(session) => Receiver::Ethernet(
                session
                    .subscribe(source, queue_batches)
                    .map_err(|_| Error::SubscriptionFailed)?,
            ),
        };
        let id = FeedId(
            NEXT_HANDLE
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| Error::HandleExhausted)?,
        );
        item.feeds.insert(
            id,
            Feed {
                session,
                source,
                receiver,
            },
        );
        Ok(id)
    }

    /// Owner-side diagnostic counters; no observation data is returned.
    pub fn capture_status(
        &self,
        instance: Handle,
        feed: FeedId,
    ) -> Result<SubscriptionStatus, Error> {
        self.instances
            .get(&instance)
            .ok_or(Error::StaleHandle)?
            .feeds
            .get(&feed)
            .ok_or(Error::UnknownSubscription)?
            .receiver
            .status()
            .ok_or(Error::SubscriptionClosed)
    }

    /// Owner-only: detach and discard this receiver's pending observations.
    pub fn unsubscribe_capture(&mut self, instance: Handle, feed: FeedId) -> Result<(), Error> {
        self.instances
            .get_mut(&instance)
            .ok_or(Error::StaleHandle)?
            .feeds
            .remove(&feed)
            .ok_or(Error::UnknownSubscription)?;
        Ok(())
    }

    /// Detach invalid feeds even when no batch is polled. Call from the
    /// owner worker regularly, including after external revocation or stop.
    pub fn prune_capture(&mut self, service: &AppService) -> usize {
        let mut removed = 0;
        for instance in self.instances.values_mut() {
            let client = instance.client;
            instance.feeds.retain(|_, feed| {
                let allowed = service
                    .authorize_plugin_receive(client, feed.session, feed.source)
                    .is_ok();
                if !allowed {
                    removed += 1;
                }
                allowed
            });
        }
        removed
    }

    /// Deliver at most one batch, checking the live source grant before
    /// dequeue. On authorization or callback failure detach this feed;
    /// other feeds and the capture session remain independent.
    pub fn poll_capture(
        &mut self,
        service: &AppService,
        handle: Handle,
        id: FeedId,
    ) -> Result<Poll, Error> {
        let instance = self.instances.get_mut(&handle).ok_or(Error::StaleHandle)?;
        let feed = instance.feeds.get(&id).ok_or(Error::UnknownSubscription)?;
        let mut result = service
            .authorize_plugin_receive(instance.client, feed.session, feed.source)
            .map_err(Error::Service)
            .and_then(|()| deliver(feed, instance.runtime.as_mut()));
        if let Some(fault) = instance.runtime.terminal_fault() {
            // The read-only service borrow cannot disconnect the client, but
            // dropping its owner lease fences every subsequent service call.
            // Owner-worker reap removes the retired service entry.
            instance.fence_fault(fault);
            result = Err(Error::Plugin(fault));
        }
        if let Err(error) = result {
            instance.feeds.remove(&id);
            if let Some(registration) = self.plugins.get_mut(instance.plugin_id) {
                if instance.terminal_fault.is_some() {
                    registration.transition(
                        self.limits.diagnostics_per_plugin,
                        Some(handle),
                        LifecycleState::Faulted,
                        Some(error),
                    );
                }
                registration.record(
                    self.limits.diagnostics_per_plugin,
                    Diagnostic {
                        handle: Some(handle),
                        event: Event::CaptureFailed(error),
                    },
                );
            }
        }
        result
    }
}

fn deliver(feed: &Feed, runtime: &mut dyn super::Runtime) -> Result<Poll, Error> {
    // Match once per batch, not once per observation.
    macro_rules! receive {
        ($receiver:expr, $variant:ident) => {
            match $receiver.recv_timeout(Duration::ZERO) {
                Ok(delivery) => {
                    let status = $receiver.status().ok_or(Error::SubscriptionClosed)?;
                    let batch = Batch::$variant(delivery.batch.events());
                    let events = batch.len();
                    runtime
                        .on_capture(Delivery {
                            session: feed.session,
                            source: feed.source,
                            status,
                            batch,
                        })
                        .map_err(Error::Plugin)?;
                    Ok(Poll::Delivered { events })
                }
                Err(RecvTimeoutError::Timeout) => Ok(Poll::Empty),
                Err(RecvTimeoutError::Disconnected) => Err(Error::SubscriptionClosed),
            }
        };
    }
    match &feed.receiver {
        Receiver::Can(receiver) => receive!(receiver, Can),
        Receiver::Ethernet(receiver) => receive!(receiver, Ethernet),
    }
}
