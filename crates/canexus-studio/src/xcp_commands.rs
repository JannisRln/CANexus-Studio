//! Parameters of XCP commands in the Trace (DEV-025).
//!
//! Only the answer to CONNECT says in which byte order an ECU sends addresses
//! and list numbers. The capture or replay worker sees every frame and keeps
//! that answer; a Trace page alone may not contain it. Without the answer the
//! bytes are shown as they are.

use std::sync::{Arc, Mutex, PoisonError};

use canexus_core::{
    can::{CanFrame, CanId},
    event::{ChannelId, Observed},
    SourceId,
};

use crate::xcp_names::Route;

/// Most CONNECT requests that wait for an answer.
const MAX_REQUESTS: usize = 16;
/// Most answers kept; an equal one of the same ECU is not kept again.
const MAX_ANSWERS: usize = 256;

/// What an ECU said about its messages in its answer to CONNECT.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Layout {
    big_endian: bool,
    /// Address granularity: 1, 2 or 4 bytes per element.
    element: u8,
}

#[derive(Clone, Copy, Debug)]
struct Answer {
    source: SourceId,
    channel: ChannelId,
    master: CanId,
    slave: CanId,
    /// Sequence of the first frame it applies to.
    from: u64,
    layout: Layout,
}

/// Answers to CONNECT of one capture or replay, shared by its worker and
/// views. Which IDs carry XCP is decided by the view, so a definition that is
/// added later also applies to earlier frames.
#[derive(Clone, Debug, Default)]
pub(crate) struct Connections(Arc<Mutex<Vec<Answer>>>);

impl Connections {
    fn latest(answers: &[Answer], of: &Answer) -> Option<Layout> {
        answers
            .iter()
            .filter(|known| {
                (known.source, known.channel) == (of.source, of.channel)
                    && (known.master, known.slave) == (of.master, of.slave)
                    && known.from <= of.from
            })
            .max_by_key(|known| known.from)
            .map(|known| known.layout)
    }

    fn add(&self, answer: Answer) {
        let mut answers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if Self::latest(&answers, &answer) == Some(answer.layout) {
            return;
        }
        if answers.len() == MAX_ANSWERS {
            answers.remove(0);
        }
        answers.push(answer);
    }

    /// The layout that `route` uses at `event`, if its CONNECT was seen.
    pub(crate) fn layout(&self, route: &Route, event: &Observed<CanFrame>) -> Option<Layout> {
        let answers = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = Answer {
            source: event.id.source,
            channel: event.channel,
            master: route.master,
            slave: route.slave,
            from: event.id.sequence,
            layout: Layout {
                big_endian: false,
                element: 1,
            },
        };
        Self::latest(&answers, &at)
    }
}

/// Finds the answers to CONNECT in ordered frames. Other traffic can look the
/// same; it only matters on the IDs of a project ECU.
#[derive(Debug, Default)]
pub(crate) struct Collector {
    requests: Vec<(SourceId, ChannelId, CanId)>,
}

impl Collector {
    pub(crate) fn observe(&mut self, log: &Connections, events: &[Observed<CanFrame>]) {
        for event in events {
            let data = event.value.data();
            let sender = (event.id.source, event.channel, event.value.id());
            // The next command ends the wait. Later answers of the ECU can
            // contain data that looks like an answer to CONNECT.
            self.requests.retain(|request| *request != sender);
            if data.first() != Some(&0xff) {
                continue;
            }
            if let Some(layout) = connect_answer(data) {
                let (source, channel, slave) = sender;
                for &(_, _, master) in self
                    .requests
                    .iter()
                    .filter(|request| (request.0, request.1) == (source, channel))
                {
                    log.add(Answer {
                        source,
                        channel,
                        master,
                        slave,
                        from: event.id.sequence,
                        layout,
                    });
                }
            } else if connect_request(data) {
                if self.requests.len() == MAX_REQUESTS {
                    self.requests.remove(0);
                }
                self.requests.push(sender);
            }
        }
    }

    /// The answers to earlier requests may be missing.
    pub(crate) fn interrupt(&mut self) {
        self.requests.clear();
    }
}

/// CONNECT in one of its two modes; the unused bytes have one value.
fn connect_request(data: &[u8]) -> bool {
    let [0xff, 0 | 1, fill @ ..] = data else {
        return false;
    };
    fill.windows(2).all(|two| two[0] == two[1])
}

/// Layout in a positive answer to CONNECT of XCP 1.x on CAN.
fn connect_answer(data: &[u8]) -> Option<Layout> {
    let &[0xff, resources, mode, max_cto, dto0, dto1, 1, 1] = data else {
        return None;
    };
    let big_endian = mode & 1 != 0;
    let max_dto = word(big_endian, dto0, dto1);
    let element = match (mode >> 1) & 3 {
        0 => 1,
        1 => 2,
        2 => 4,
        _ => return None,
    };
    (resources & !0x1d == 0 && max_cto >= 8 && max_dto >= 8).then_some(Layout {
        big_endian,
        element,
    })
}

const fn word(big_endian: bool, a: u8, b: u8) -> u16 {
    if big_endian {
        u16::from_be_bytes([a, b])
    } else {
        u16::from_le_bytes([a, b])
    }
}

/// Parameters of a command in one line; `None` without any, or if the frame is
/// too short for its command.
pub(crate) fn parameters(data: &[u8], layout: Option<Layout>) -> Option<String> {
    let word = |a: u8, b: u8| match layout {
        Some(layout) => word(layout.big_endian, a, b).to_string(),
        None => format!("[{a:02X} {b:02X}]"),
    };
    let long = |bytes: [u8; 4]| match layout {
        Some(layout) if layout.big_endian => format!("0x{:08X}", u32::from_be_bytes(bytes)),
        Some(_) => format!("0x{:08X}", u32::from_le_bytes(bytes)),
        None => {
            let [a, b, c, d] = bytes;
            format!("[{a:02X} {b:02X} {c:02X} {d:02X}]")
        }
    };
    let address = |extension: u8, bytes: [u8; 4]| match extension {
        0 => long(bytes),
        _ => format!("{}, extension {extension}", long(bytes)),
    };
    let amount = |count: u8| match layout.map(|layout| layout.element) {
        Some(1) if count == 1 => "1 byte".to_owned(),
        Some(1) => format!("{count} bytes"),
        _ if count == 1 => "1 element".to_owned(),
        _ => format!("{count} elements"),
    };
    // The sent values from byte `start`; `None` if the size of an element is
    // unknown.
    let values = |count: u8, start: usize| {
        let element = usize::from(layout?.element);
        // Elements start at a multiple of their size.
        let values = data.get(start.next_multiple_of(element)..)?;
        let length = (usize::from(count) * element).min(values.len());
        (length > 0).then(|| format!(": {}", hex(&values[..length])))
    };
    let mask = |a: u8, b: u8| match layout {
        Some(layout) => format!("0x{:04X}", self::word(layout.big_endian, a, b)),
        None => format!("[{a:02X} {b:02X}]"),
    };
    Some(match *data {
        [0xff, 0, ..] => "Normal mode".to_owned(),
        [0xff, 1, ..] => "User-defined mode".to_owned(),
        [0xff, mode, ..] => format!("Mode {mode}"),
        [0xfa, kind, ..] => format!("Identification type {kind}"),
        [0xf9, mode, ..] => flags(
            mode,
            &[
                (0x01, "store calibration"),
                (0x04, "store DAQ lists"),
                (0x08, "clear stored DAQ lists"),
            ],
            "No request",
        ),
        [0xf8, 0, resource, ..] => format!("For {}", self::resource(resource)),
        [0xf8, _, ..] => "Rest of the seed".to_owned(),
        [0xf7, left, ..] => format!("{left} key bytes"),
        [0xf6, _, _, extension, a, b, c, d, ..] => {
            format!("To {}", address(extension, [a, b, c, d]))
        }
        [0xf5, count, ..] => amount(count),
        [0xf4, count, _, extension, a, b, c, d, ..] => {
            format!(
                "{} from {}",
                amount(count),
                address(extension, [a, b, c, d])
            )
        }
        [0xf3, _, _, _, a, b, c, d, ..] => format!("Block size {}", long([a, b, c, d])),
        [0xf2 | 0xf1, sub, ..] => format!("Subcommand 0x{sub:02X}"),
        [0xf0 | 0xd0, count, ..] => amount(count) + &values(count, 2).unwrap_or_default(),
        [0xef | 0xca, count, ..] => {
            format!("{} left", amount(count)) + &values(count, 2).unwrap_or_default()
        }
        [0xee | 0xc9, ref rest @ ..] if !rest.is_empty() => hex(rest),
        [0xed, count, _, extension, a, b, c, d, ..] => {
            let to = address(extension, [a, b, c, d]);
            format!("{} to {to}", amount(count)) + &values(count, 8).unwrap_or_default()
        }
        [0xec, shift, a, b, c, d, ..] => {
            let (and, xor) = (mask(a, b), mask(c, d));
            format!("AND {and}, XOR {xor}, shifted by {shift}")
        }
        [0xeb, mode, segment, page, ..] => {
            let access = flags(mode & 3, &[(1, "ECU"), (2, "XCP")], "no access");
            match mode & 0x80 {
                0 => format!("Segment {segment} to page {page} for {access}"),
                _ => format!("All segments to page {page} for {access}"),
            }
        }
        [0xea, 1, segment, ..] => format!("Segment {segment} for ECU"),
        [0xea, 2, segment, ..] => format!("Segment {segment} for XCP"),
        [0xe4, from, from_page, to, to_page, ..] => {
            format!("Segment {from} page {from_page} to segment {to} page {to_page}")
        }
        [0xe3 | 0xdf | 0xd8, _, a, b, ..] => format!("DAQ list {}", word(a, b)),
        [0xe2, _, a, b, odt, entry, ..] => {
            format!("DAQ list {}, ODT {odt}, entry {entry}", word(a, b))
        }
        [0xe1, bit, count, extension, a, b, c, d, ..] => {
            let bit = match bit {
                0xff => String::new(),
                bit => format!(", bit {bit}"),
            };
            let from = address(extension, [a, b, c, d]);
            format!("{} from {from}{bit}", amount(count))
        }
        [0xe0, mode, a, b, c, d, prescaler, priority, ..] => {
            let direction = if mode & 2 == 0 { "" } else { ", to ECU" };
            let time = if mode & 0x10 == 0 { "" } else { ", timestamp" };
            format!(
                "DAQ list {}, event {}, prescaler {prescaler}, priority {priority}{direction}{time}",
                word(a, b),
                word(c, d)
            )
        }
        [0xde, mode @ 0..=2, a, b, ..] => {
            let action = ["Stop", "Start", "Select"][usize::from(mode)];
            format!("{action} DAQ list {}", word(a, b))
        }
        [0xdd, mode @ 0..=2, ..] => {
            ["Stop all", "Start selected", "Stop selected"][usize::from(mode)].to_owned()
        }
        [0xd7, _, a, b, ..] => format!("Event {}", word(a, b)),
        [0xd5, _, a, b, ..] => format!("{} DAQ lists", word(a, b)),
        [0xd4, _, a, b, count, ..] => format!("DAQ list {}, {count} ODTs", word(a, b)),
        [0xd3, _, a, b, odt, count, ..] => {
            format!("DAQ list {}, ODT {odt}, {count} entries", word(a, b))
        }
        [0xd1, 0, _, _, a, b, c, d, ..] => format!("Range {}", long([a, b, c, d])),
        _ => return None,
    })
}

fn hex(bytes: &[u8]) -> String {
    let bytes: Vec<_> = bytes.iter().map(|byte| format!("{byte:02X}")).collect();
    bytes.join(" ")
}

fn flags(value: u8, names: &[(u8, &str)], none: &str) -> String {
    let set: Vec<_> = names
        .iter()
        .filter(|(bit, _)| value & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    if set.is_empty() {
        none.to_owned()
    } else {
        set.join(" and ")
    }
}

fn resource(resource: u8) -> String {
    match resource {
        0x01 => "calibration".to_owned(),
        0x04 => "DAQ".to_owned(),
        0x08 => "stimulation".to_owned(),
        0x10 => "programming".to_owned(),
        other => format!("resource 0x{other:02X}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        j1939_transport::TransferCollector,
        trace_format::ViewContext,
        trace_observers::detail,
        xcp_names::tests::{frame, routes},
    };

    const LITTLE: Option<Layout> = Some(Layout {
        big_endian: false,
        element: 1,
    });
    const BIG_WORDS: Option<Layout> = Some(Layout {
        big_endian: true,
        element: 2,
    });

    #[test]
    fn commands_say_what_they_ask_for() {
        for (data, layout, expected) in [
            (
                &[0xf4, 4, 0, 0, 0x34, 0x12, 0, 0x70][..],
                LITTLE,
                "4 bytes from 0x70001234",
            ),
            (
                &[0xf4, 4, 0, 0, 0x34, 0x12, 0, 0x70],
                BIG_WORDS,
                "4 elements from 0x34120070",
            ),
            (
                &[0xf4, 1, 0, 0, 0x34, 0x12, 0, 0x70],
                None,
                "1 element from [34 12 00 70]",
            ),
            (
                &[0xf6, 0, 0, 2, 0, 0, 0, 0x80],
                LITTLE,
                "To 0x80000000, extension 2",
            ),
            (&[0xf0, 2, 0xaa, 0xbb, 0, 0, 0, 0], LITTLE, "2 bytes: AA BB"),
            (
                &[0xf0, 2, 1, 2, 3, 4, 0, 0],
                BIG_WORDS,
                "2 elements: 01 02 03 04",
            ),
            (&[0xf0, 2, 0xaa, 0xbb], None, "2 elements"),
            (&[0xe2, 0, 1, 0, 2, 3], LITTLE, "DAQ list 1, ODT 2, entry 3"),
            (
                &[0xe1, 0xff, 4, 0, 0, 1, 0, 0],
                LITTLE,
                "4 bytes from 0x00000100",
            ),
            (
                &[0xe0, 0x10, 1, 0, 2, 0, 1, 5],
                LITTLE,
                "DAQ list 1, event 2, prescaler 1, priority 5, timestamp",
            ),
            (&[0xde, 2, 0, 3], BIG_WORDS, "Select DAQ list 3"),
            (&[0xdd, 1], LITTLE, "Start selected"),
            (
                &[0xd3, 0, 1, 0, 0, 7],
                LITTLE,
                "DAQ list 1, ODT 0, 7 entries",
            ),
            (
                &[0xeb, 3, 0, 1],
                LITTLE,
                "Segment 0 to page 1 for ECU and XCP",
            ),
            (
                &[0xec, 4, 0xff, 0, 1, 0],
                LITTLE,
                "AND 0x00FF, XOR 0x0001, shifted by 4",
            ),
            (&[0xf8, 0, 4], None, "For DAQ"),
        ] {
            let found = parameters(data, layout);
            assert_eq!(found.as_deref(), Some(expected), "{data:02X?}");
        }
        // Without parameters, too short, and STIM data.
        for data in [
            &[0xfe][..],
            &[],
            &[0xf4, 4, 0, 0, 1],
            &[0xdd, 9],
            &[0x01, 2, 3],
        ] {
            assert_eq!(parameters(data, LITTLE), None, "{data:02X?}");
        }
    }

    /// Every length of every command, which may come from a damaged recording.
    #[test]
    fn no_frame_panics() {
        for pid in 0..=u8::MAX {
            for length in 1..=64 {
                for fill in [0, 1, 4, 0x7f, 0xff] {
                    let mut data = vec![fill; length];
                    data[0] = pid;
                    for element in [1, 2, 4] {
                        let layout = Layout {
                            big_endian: false,
                            element,
                        };
                        parameters(&data, Some(layout));
                    }
                    parameters(&data, None);
                }
            }
        }
    }

    const CONNECT: [u8; 8] = [0xff, 0, 0, 0, 0, 0, 0, 0];
    /// Motorola byte order, 8 bytes per message.
    const ANSWER: [u8; 8] = [0xff, 0x05, 0x01, 8, 0, 8, 1, 1];
    const UPLOAD: [u8; 8] = [0xf4, 4, 0, 0, 0x70, 0, 0x12, 0x34];

    #[test]
    fn the_answer_to_connect_gives_the_byte_order_from_then_on() {
        let routes = routes();
        let mut collector = TransferCollector::default();
        let frames = [
            frame(0x7f0, &UPLOAD, 1),
            frame(0x7f0, &CONNECT, 2),
            frame(0x123, &[1, 2, 3], 3),
            frame(0x7f1, &ANSWER, 4),
            frame(0x7f0, &UPLOAD, 5),
            // Memory that looks like an answer for the other byte order.
            frame(0x7f1, &[0xff, 0x05, 0x00, 8, 8, 0, 1, 1], 6),
            frame(0x7f0, &UPLOAD, 7),
        ];
        for event in &frames {
            collector.observe(std::slice::from_ref(event));
        }
        let log = collector.log().clone();
        let view = ViewContext {
            xcp: &routes,
            transfers: Some(&log),
            ..ViewContext::default()
        };
        let text = |index: usize| detail(&view, &frames[index]).unwrap();
        assert_eq!(text(0), "4 elements from [70 00 12 34]", "before CONNECT");
        assert_eq!(text(1), "Normal mode");
        assert_eq!(text(4), "4 bytes from 0x70001234");
        assert_eq!(text(6), "4 bytes from 0x70001234");
        assert_eq!(detail(&view, &frames[3]), None);

        // The same frames again, as in a replay loop, add nothing.
        collector.restart();
        collector.observe(&frames);
        assert_eq!(log.xcp.0.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_answer_after_a_gap_or_on_another_channel_is_not_assigned() {
        let log = Connections::default();
        let mut collector = Collector::default();
        collector.observe(&log, &[frame(0x7f0, &CONNECT, 1)]);
        let mut other = frame(0x7f1, &ANSWER, 2);
        other.channel = ChannelId::new(1);
        collector.observe(&log, &[other]);
        collector.interrupt();
        collector.observe(&log, &[frame(0x7f1, &ANSWER, 3)]);
        assert!(log.0.lock().unwrap().is_empty());
    }

    #[test]
    fn look_alikes_do_not_grow_the_lists() {
        let log = Connections::default();
        let mut collector = Collector::default();
        for round in 0..400_u16 {
            let sequence = u64::from(round) * 2;
            collector.observe(
                &log,
                &[
                    frame(round, &CONNECT, sequence),
                    frame(0x7f1, &ANSWER, sequence + 1),
                ],
            );
        }
        assert_eq!(collector.requests.len(), MAX_REQUESTS);
        assert_eq!(log.0.lock().unwrap().len(), MAX_ANSWERS);
    }
}
