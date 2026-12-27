//! Simulated J1939 ECU, frame by frame (REQ-SIM-003).
//!
//! It only answers requests: its address claim, fault lists, vehicle and
//! component identification. It refuses other groups. The host supplies time,
//! delivers the frames of the bus and sends what [`SimulatedEcu::poll`]
//! returns. It never opens a device.

use super::{
    control::{interpret, Control},
    request::GLOBAL_ADDRESS,
    Header, Name, Pgn, ADDRESS_CLAIM, CONTROL_TIMEOUT, DM1, DM2, REQUEST, TP_CM, TP_DT,
};
use crate::can::{CanFrame, CanFrameFlags};
use std::{collections::VecDeque, time::Duration};

const ACKNOWLEDGEMENT: u32 = 0xe800;
const VEHICLE_IDENTIFICATION: u32 = 0xfeec;
const COMPONENT_IDENTIFICATION: u32 = 0xfeeb;
/// Time from a request to its answer.
const LATENCY: Duration = Duration::from_millis(5);
/// Time between packets of a directed and of a broadcast answer.
const PACKET_GAP: Duration = Duration::from_millis(1);
const BROADCAST_GAP: Duration = Duration::from_millis(50);
/// Frames waiting to be sent. Later requests are ignored meanwhile.
const QUEUE_LIMIT: usize = 64;

struct Sending {
    peer: u8,
    pgn: Pgn,
    payload: Vec<u8>,
    last: Duration,
}

/// See the module documentation.
pub struct SimulatedEcu {
    address: u8,
    name: Name,
    queue: VecDeque<(Duration, CanFrame)>,
    /// Directed multi-frame answer.
    sending: Option<Sending>,
}

fn packet(payload: &[u8], number: u8) -> Option<[u8; 8]> {
    let chunk = payload.chunks(7).nth(usize::from(number).checked_sub(1)?)?;
    let mut data = [0xff; 8];
    data[0] = number;
    data[1..=chunk.len()].copy_from_slice(chunk);
    Some(data)
}

impl SimulatedEcu {
    #[must_use]
    pub fn new(address: u8, name: Name) -> Self {
        Self {
            address,
            name,
            queue: VecDeque::new(),
            sending: None,
        }
    }

    fn answer(&self, pgn: Pgn) -> Option<Vec<u8>> {
        Some(match pgn.raw() {
            ADDRESS_CLAIM => self.name.0.to_le_bytes().to_vec(),
            // Amber lamp, SPN 100, FMI 1, five occurrences.
            DM1 => vec![0x04, 0xff, 100, 0, 1, 5, 0xff, 0xff],
            // SPN 190, FMI 2 and SPN 520192, FMI 3.
            DM2 => vec![0, 0xff, 190, 0, 2, 1, 0, 0xf0, 0xe3, 2],
            VEHICLE_IDENTIFICATION => b"WCNX0DEMO00000001*".to_vec(),
            COMPONENT_IDENTIFICATION => b"CNX*DEMO ECU*0001**".to_vec(),
            _ => return None,
        })
    }

    fn push(&mut self, due: Duration, pgn: u32, destination: u8, data: [u8; 8]) {
        let pgn = Pgn(pgn);
        let id = Header {
            priority: if matches!(pgn.raw(), TP_CM | TP_DT) {
                7
            } else {
                6
            },
            pgn,
            source: self.address,
            destination: pgn.is_pdu1().then_some(destination),
        }
        .encode();
        let frame = id.and_then(|id| CanFrame::new(id, CanFrameFlags::CLASSIC, 8, &data).ok());
        self.queue.extend(frame.map(|frame| (due, frame)));
    }

    /// Delivers one frame of the ECU's channel.
    pub fn on_frame(&mut self, frame: &CanFrame, now: Duration) {
        let Some(header) = Header::decode(frame.id()) else {
            return;
        };
        let directed = header.destination == Some(self.address);
        if header.source == self.address
            || !(directed || header.destination == Some(GLOBAL_ADDRESS))
            || self.queue.len() >= QUEUE_LIMIT
        {
            return;
        }
        match interpret(header.pgn, header.source, frame.data(), false) {
            Some(Ok(Control::Request(pgn))) if header.pgn.raw() == REQUEST => {
                self.request(pgn, header.source, directed, now);
            }
            Some(Ok(Control::ClearToSend { pgn, packets, next })) if directed => {
                self.send_block(header.source, pgn, packets, next, now);
            }
            Some(Ok(Control::EndOfMessage { pgn, .. } | Control::Abort { pgn, .. }))
                if directed && self.is_sending(header.source, pgn) =>
            {
                self.sending = None;
            }
            _ => {}
        }
    }

    fn is_sending(&self, peer: u8, pgn: Pgn) -> bool {
        self.sending
            .as_ref()
            .is_some_and(|sending| sending.peer == peer && sending.pgn == pgn)
    }

    fn request(&mut self, pgn: Pgn, peer: u8, directed: bool, now: Duration) {
        let due = now + LATENCY;
        let [low, middle, high, _] = pgn.raw().to_le_bytes();
        let Some(payload) = self.answer(pgn) else {
            // A request to all ECUs is never refused.
            if directed {
                let refusal = [1, 0xff, 0xff, 0xff, peer, low, middle, high];
                self.push(due, ACKNOWLEDGEMENT, GLOBAL_ADDRESS, refusal);
            }
            return;
        };
        if let Ok(data) = <[u8; 8]>::try_from(&payload[..]) {
            self.push(due, pgn.raw(), GLOBAL_ADDRESS, data);
            return;
        }
        let packets = payload.len().div_ceil(7) as u8;
        let [length, length_high] = (payload.len() as u16).to_le_bytes();
        let kind = if directed { 0x10 } else { 0x20 };
        let start = [kind, length, length_high, packets, 0xff, low, middle, high];
        if directed {
            self.push(due, TP_CM, peer, start);
            self.sending = Some(Sending {
                peer,
                pgn,
                payload,
                last: now,
            });
            return;
        }
        self.push(due, TP_CM, GLOBAL_ADDRESS, start);
        for number in 1..=packets {
            if let Some(data) = packet(&payload, number) {
                let due = due + BROADCAST_GAP * u32::from(number);
                self.push(due, TP_DT, GLOBAL_ADDRESS, data);
            }
        }
    }

    fn send_block(&mut self, peer: u8, pgn: Pgn, packets: u8, next: u8, now: Duration) {
        if !self.is_sending(peer, pgn) {
            return;
        }
        let Some(sending) = self.sending.as_mut() else {
            return;
        };
        sending.last = now;
        let block: Vec<_> = (0..packets)
            .map_while(|index| packet(&sending.payload, next.checked_add(index)?))
            .collect();
        for (index, data) in (1..).zip(block) {
            self.push(now + PACKET_GAP * index, TP_DT, peer, data);
        }
    }

    /// The next frame the ECU sends at `now`. Call until it returns `None`.
    pub fn poll(&mut self, now: Duration) -> Option<CanFrame> {
        if self
            .sending
            .as_ref()
            .is_some_and(|sending| now.saturating_sub(sending.last) >= CONTROL_TIMEOUT)
        {
            self.sending = None;
        }
        if self.queue.front()?.0 > now {
            return None;
        }
        self.queue.pop_front().map(|(_, frame)| frame)
    }

    /// Whether a frame waits for its time.
    #[must_use]
    pub fn busy(&self) -> bool {
        !self.queue.is_empty()
    }
}
