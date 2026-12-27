//! Simulated UDS ECU on a CAN route, frame by frame (REQ-SIM-003).
//!
//! It joins the headless [`VirtualServer`] with real ISO-TP state machines.
//! The host supplies time, delivers the frames of the bus and sends what
//! [`SimulatedEcu::poll`] returns. It never opens a device. It also answers
//! functional requests to all ECUs.

use crate::Route;
use canexus_core::{
    can::{CanFormat, CanFrame, CanFrameFlags},
    uds::{SessionType, VirtualServer, DEFAULT_MAX_PAYLOAD},
};
use canexus_plugin_isotp::{
    decode,
    receive::{FlowPoll, ReceiveTransfer, RxConfig, RxEvent},
    transmit::{Padding, Poll, SendTransfer, Status, TxConfig, TxLink},
    Addressing, Pci, SeparationTime,
};
use std::{collections::VecDeque, time::Duration};

/// Time from a request to its first answer.
const LATENCY: Duration = Duration::from_millis(10);
/// Time from an NRC 0x78 to the next answer.
const PENDING_LATENCY: Duration = Duration::from_millis(200);
/// A session without a request for this time ends (S3 of ISO 14229-2).
pub const SESSION_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(1);
/// Answers waiting to be sent. Later requests are ignored meanwhile.
const REPLY_LIMIT: usize = 16;

/// See the module documentation.
pub struct SimulatedEcu {
    route: Route,
    flags: CanFrameFlags,
    link: TxLink,
    server: VirtualServer,
    rx: ReceiveTransfer<Vec<u8>>,
    tx: Option<SendTransfer<Vec<u8>>>,
    replies: VecDeque<(Duration, Vec<u8>)>,
    last_request: Duration,
}

/// Answers have the format of the request.
fn link(route: Route, flags: CanFrameFlags) -> Option<TxLink> {
    let max_dlc = if flags.format == CanFormat::Fd { 15 } else { 8 };
    TxLink::new(
        route.response,
        Addressing::Normal,
        flags,
        max_dlc,
        Padding::Eight(0xaa),
    )
    .ok()
}

fn receiver(route: Route, link: TxLink, now: Duration) -> Option<ReceiveTransfer<Vec<u8>>> {
    ReceiveTransfer::new(
        RxConfig {
            data_id: route.request,
            data_addressing: Addressing::Normal,
            flow_link: link,
            block_size: 0,
            separation_time: SeparationTime::Milliseconds(0),
            flow_timeout: TIMEOUT,
            consecutive_timeout: TIMEOUT,
        },
        vec![0; DEFAULT_MAX_PAYLOAD],
        now,
    )
    .ok()
}

impl SimulatedEcu {
    /// An ECU that receives on `route.request` and answers on
    /// `route.response`. `None` for an unusable route.
    #[must_use]
    pub fn new(route: Route, server: VirtualServer) -> Option<Self> {
        if route.request == route.response {
            return None;
        }
        let flags = CanFrameFlags::CLASSIC;
        let link = link(route, flags)?;
        Some(Self {
            route,
            flags,
            link,
            server,
            rx: receiver(route, link, Duration::ZERO)?,
            tx: None,
            replies: VecDeque::new(),
            last_request: Duration::ZERO,
        })
    }

    /// The ECU behind the transport.
    #[must_use]
    pub fn server(&self) -> &VirtualServer {
        &self.server
    }

    fn reset_receiver(&mut self, now: Duration) {
        if let Some(rx) = receiver(self.route, self.link, now) {
            self.rx = rx;
        }
    }

    /// Delivers one frame of the ECU's channel.
    pub fn on_frame(&mut self, frame: &CanFrame, now: Duration) {
        let functional = Route::all_ecus(self.route.channel, self.route.request.is_extended());
        if functional.is_some_and(|all| all.request == frame.id()) {
            if let Ok(Pci::Single(request)) = decode(frame, Addressing::Normal) {
                if self.tx.is_none() {
                    self.follow_format(frame, now);
                }
                self.handle(request, true, now);
            }
            return;
        }
        if frame.id() != self.route.request {
            return;
        }
        if let Some(tx) = &mut self.tx {
            match tx.on_flow_control(frame, now) {
                Ok(true) => return,
                Ok(false) => {}
                Err(_) => self.tx = None,
            }
        }
        self.follow_format(frame, now);
        let request = match self.rx.on_frame(frame, now) {
            Ok(RxEvent::Complete(data)) => data.to_vec(),
            Ok(_) => return,
            Err(_) => {
                // A new request ends an unfinished one.
                self.reset_receiver(now);
                match self.rx.on_frame(frame, now) {
                    Ok(RxEvent::Complete(data)) => data.to_vec(),
                    Ok(_) => return,
                    Err(_) => return self.reset_receiver(now),
                }
            }
        };
        self.reset_receiver(now);
        self.handle(&request, false, now);
    }

    /// Answers go out in the format of `frame`.
    fn follow_format(&mut self, frame: &CanFrame, now: Duration) {
        let flags = CanFrameFlags {
            error_state_indicator: false,
            ..frame.flags()
        };
        if flags != self.flags {
            if let Some(link) = link(self.route, flags) {
                self.flags = flags;
                self.link = link;
                self.reset_receiver(now);
            }
        }
    }

    fn handle(&mut self, request: &[u8], functional: bool, now: Duration) {
        self.expire_session(now);
        self.last_request = now;
        if self.replies.len() >= REPLY_LIMIT {
            return;
        }
        let mut due = now + LATENCY;
        for reply in self.server.handle_at(request, now) {
            // An ECU stays silent if a request to all does not concern it.
            if functional && matches!(reply[..], [0x7f, _, 0x11 | 0x12 | 0x31 | 0x7e | 0x7f]) {
                continue;
            }
            let pending = matches!(reply[..], [0x7f, _, 0x78]);
            self.replies.push_back((due, reply));
            if pending {
                due += PENDING_LATENCY;
            }
        }
    }

    fn expire_session(&mut self, now: Duration) {
        if self.server.session() != SessionType::Default
            && self.tx.is_none()
            && self.replies.is_empty()
            && now.saturating_sub(self.last_request) >= SESSION_TIMEOUT
        {
            // Return to the default session as a request would, unanswered.
            let _ = self.server.handle_at(&[0x10, 0x81], now);
        }
    }

    /// The next frame the ECU sends at `now`. Call until it returns `None`.
    pub fn poll(&mut self, now: Duration) -> Option<CanFrame> {
        self.expire_session(now);
        match self.rx.poll_flow(now) {
            Ok(FlowPoll::Frame { index, frame }) => {
                if self.rx.confirm_flow(index, now).is_err() {
                    self.reset_receiver(now);
                }
                return Some(frame);
            }
            Ok(_) => {}
            Err(_) => self.reset_receiver(now),
        }
        if self.tx.is_none() && self.replies.front().is_some_and(|(due, _)| *due <= now) {
            let (_, reply) = self.replies.pop_front()?;
            self.tx = SendTransfer::new(
                TxConfig {
                    link: self.link,
                    flow_id: self.route.request,
                    flow_addressing: Addressing::Normal,
                    max_payload: DEFAULT_MAX_PAYLOAD,
                    flow_timeout: TIMEOUT,
                    confirmation_timeout: TIMEOUT,
                    max_wait_frames: 8,
                },
                reply,
                now,
            )
            .ok();
        }
        let tx = self.tx.as_mut()?;
        match tx.poll(now) {
            Ok(Poll::Frame { index, frame }) => {
                let sent = tx.confirm_sent(index, now).is_ok();
                if !sent || tx.status() == Status::Complete {
                    self.tx = None;
                }
                Some(frame)
            }
            Ok(_) => None,
            Err(_) => {
                self.tx = None;
                None
            }
        }
    }

    /// Whether an answer waits for its time or is being sent.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.tx.is_some() || !self.replies.is_empty()
    }
}
