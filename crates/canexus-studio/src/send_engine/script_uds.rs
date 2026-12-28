//! Reading diagnostic requests of scripts on the shared transmit scheduler.
//!
//! The protocol is that of the Diagnostics panel ([`Conversation`]); what
//! differs is the owner. A request lives as long as its script may send, and
//! only the reading services are authorized here, whatever the script asks.

use super::{uds::start, ScriptOwner};
use canexus_core::{
    can::CanFrame,
    event::Observed,
    script_ipc::{ScriptUds, UdsReply},
    transmit::{JobId, TxEvent, TxEventKind, TxScheduler},
    uds::Authorization,
};
use canexus_plugin_uds::{conversation::Conversation, session::Format, Route};
use std::time::Duration;

/// Requests of all scripts together; each script has at most one.
pub(super) const MAX_REQUESTS: usize = 8;

struct Run {
    owner: ScriptOwner,
    conversation: Conversation,
    /// The unconfirmed frame.
    job: Option<JobId>,
    reply: UdsReply,
}

#[derive(Default)]
pub(super) struct Controller(Vec<Run>);

impl Controller {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether a script waits for an answer to a request with this route.
    pub(super) fn uses(&self, route: Route) -> bool {
        self.0.iter().any(|run| {
            let used = run.conversation.route();
            (used.channel, used.request) == (route.channel, route.request)
        })
    }

    pub(super) fn begin(
        &mut self,
        owner: ScriptOwner,
        route: Route,
        request: ScriptUds,
        now: Duration,
    ) {
        if self.0.len() >= MAX_REQUESTS {
            request.reply.fail("Too many scripts wait for ECUs".into());
            return;
        }
        let format = if request.fd {
            Format::Fd {
                bit_rate_switch: false,
            }
        } else {
            Format::Classic
        };
        match Conversation::begin(
            route,
            format,
            request.request,
            &Authorization::read_only(),
            request.timeout,
            Vec::new(),
            now,
        ) {
            Ok(conversation) => self.0.push(Run {
                owner,
                conversation,
                job: None,
                reply: request.reply,
            }),
            Err(failure) => request
                .reply
                .fail(crate::diagnostics::failure_text(&failure)),
        }
    }

    pub(super) fn tick(&mut self, scheduler: &mut TxScheduler, physical: bool, now: Duration) {
        for run in &mut self.0 {
            if let Some(frame) = run.conversation.poll(now) {
                match start(scheduler, run.conversation.route(), frame, physical, now) {
                    Ok(job) => run.job = Some(job),
                    Err(reason) => run.conversation.send_failed(&reason),
                }
            }
        }
        self.settle(scheduler);
    }

    pub(super) fn observe(
        &mut self,
        frames: &[Observed<CanFrame>],
        scheduler: &mut TxScheduler,
        now: Duration,
    ) {
        if self.0.is_empty() {
            return;
        }
        for run in &mut self.0 {
            for frame in frames {
                run.conversation.observe(frame, now);
            }
        }
        self.settle(scheduler);
    }

    pub(super) fn event(&mut self, event: &TxEvent, now: Duration) {
        let (job, result) = match &event.kind {
            TxEventKind::Confirmed { job, .. } => (*job, Ok(())),
            TxEventKind::Failed { job, error, .. } => (*job, Err(format!("{error:?}"))),
            TxEventKind::Cancelled { job, .. } => (*job, Err("cancelled".into())),
            _ => return,
        };
        if let Some(run) = self.0.iter_mut().find(|run| run.job == Some(job)) {
            run.job = None;
            match result {
                Ok(()) => run.conversation.confirm(now),
                Err(reason) => run.conversation.send_failed(&reason),
            }
        }
    }

    /// The event log of the scheduler is bounded; its pending set is not.
    pub(super) fn reconcile(&mut self, scheduler: &mut TxScheduler) {
        for run in &mut self.0 {
            if run.job.is_some_and(|job| !scheduler.has_job_work(job)) {
                run.job = None;
                run.conversation.send_failed("no report from the adapter");
            }
        }
        self.settle(scheduler);
    }

    /// Hands the results of finished requests to their scripts.
    fn settle(&mut self, scheduler: &mut TxScheduler) {
        for run in self.0.extract_if(.., |run| run.conversation.finished()) {
            if let Some(job) = run.job {
                scheduler.withdraw_job(job);
            }
            // The routes of scripts are physical, so there is one report.
            let Some(report) = run.conversation.into_reports().pop() else {
                continue;
            };
            match report.result {
                Err(failure) if !matches!(report.response_bytes[..], [0x7f, _, _]) => {
                    run.reply.fail(crate::diagnostics::failure_text(&failure));
                }
                _ => run.reply.answer(report.response_bytes),
            }
        }
    }

    /// Ends the requests whose script may no longer send; returns whether
    /// there were any.
    pub(super) fn withdraw(
        &mut self,
        scheduler: &mut TxScheduler,
        approved: impl Fn(ScriptOwner) -> bool,
    ) -> bool {
        let before = self.0.len();
        self.0.retain(|run| {
            let keep = approved(run.owner);
            if let Some(job) = run.job.filter(|_| !keep) {
                scheduler.withdraw_job(job);
            }
            keep
        });
        self.0.len() != before
    }
}
