//! Changes of diagnostic messages in the Trace: a frame is compared with the
//! same place in the last such request or answer, not with the frame before it,
//! which carries something else (REQ-TRACE-069).

use std::sync::Arc;

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::Observed,
};
use canexus_plugin_isotp::{decode, Addressing, Pci};
use canexus_plugin_uds::{Exchange, Route};

use crate::j1939_transport::TransferLog;

/// Data lengths of CAN FD frames above those of classic CAN.
const FD_LENGTHS: [usize; 7] = [12, 16, 20, 24, 32, 48, 64];

/// Whether the frame transports a diagnostic message. A single frame counts
/// only if it belongs to a request with an answer, because the identifiers may
/// also carry other data.
pub(crate) fn transports_diagnostics(
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> bool {
    let Some(log) = transfers else {
        return false;
    };
    let id = event.value.id();
    let diagnostic = Route::usual(event.channel, id).is_some()
        || log.uds.custom().is_some_and(|route| {
            route.channel == event.channel && [route.request, route.response].contains(&id)
        });
    diagnostic
        && match decode(&event.value, Addressing::Normal) {
            Ok(Pci::Single(_)) => log.uds.exchange(event).is_some(),
            Ok(_) => true,
            Err(_) => false,
        }
}

/// The request that `event` ends and the same request to this ECU before it.
/// `None` for another frame.
pub(crate) fn completed(
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> Option<(Arc<Exchange>, Option<Arc<Exchange>>)> {
    let log = transfers?;
    let exchange = log.uds.exchange(event)?;
    (exchange.frames.last() == Some(&event.id)).then_some(())?;
    let previous = log
        .uds
        .previous(&exchange, |before| same_request(before, &exchange));
    Some((exchange, previous))
}

fn same_request(before: &Exchange, after: &Exchange) -> bool {
    match (&before.messages, &after.messages) {
        (Some(before), Some(after)) => before.request == after.request,
        _ => false,
    }
}

/// The bytes of a frame that differ from the same place in the
/// message before, one bit per byte of the frame. An answer is compared with
/// the last one to the same request, a request with the last one of its kind.
/// `None` if there is nothing to compare with.
pub(crate) fn changed_bytes(
    transfers: Option<&TransferLog>,
    event: &Observed<CanFrame>,
) -> Option<u64> {
    let log = transfers?;
    let exchange = log.uds.exchange(event)?;
    let messages = exchange.messages.as_ref()?;
    if event.value.id() == exchange.route.request {
        let previous = log.uds.previous(&exchange, |before| {
            before.request == exchange.request && before.messages.is_some()
        })?;
        let before = &previous.messages.as_ref()?.request;
        return compare(&messages.request, before, &event.value);
    }
    let answer = |exchange: &Exchange| exchange.messages.as_ref()?.response.clone();
    let previous = log.uds.previous(&exchange, |before| {
        same_request(before, &exchange)
            && before
                .messages
                .as_ref()
                .is_some_and(|m| m.response.is_some())
    })?;
    compare(&answer(&exchange)?, &answer(&previous)?, &event.value)
}

/// Compares a part of `message` with the same place in `before`. The number in
/// a consecutive frame repeats after 16, so its place also follows from its
/// bytes. If several places have these bytes and different changes, nothing is
/// known.
fn compare(message: &[u8], before: &[u8], frame: &CanFrame) -> Option<u64> {
    let length = frame.data().len();
    let (number, data) = match decode(frame, Addressing::Normal).ok()? {
        Pci::Single(data) => {
            let header = if length > 8 { 2 } else { 1 };
            return (message == data).then(|| differences(data, before, 0, header));
        }
        Pci::First { data, .. } => {
            let part = message.get(..data.len())?;
            return (part == data).then(|| differences(part, before, 0, length - data.len()));
        }
        Pci::Consecutive { sequence, data } => (usize::from(sequence), data),
        Pci::FlowControl(_) => return None,
    };
    // Length of the full frames of this message.
    let full: Vec<usize> = if frame.flags().format == CanFormat::Fd {
        let lengths = [8].into_iter().chain(FD_LENGTHS);
        lengths.filter(|&full| full >= length).collect()
    } else {
        vec![8]
    };
    let header = if message.len() > 4095 { 6 } else { 2 };
    let mut found = None;
    for full in full {
        let start = |index: usize| full - header + (index - 1) * (full - 1);
        // The first consecutive frame has the number 1.
        let first = if number == 0 { 16 } else { number };
        let places = (first..)
            .step_by(16)
            .map(start)
            .take_while(|&start| start < message.len());
        for start in places {
            let end = message.len().min(start + full - 1);
            let part = &message[start..end];
            // Only the last frame may be shorter than the others.
            if data.get(..part.len()) != Some(part) || (length < full && end < message.len()) {
                continue;
            }
            let changed = differences(part, before, start, 1);
            if found.is_some_and(|found| found != changed) {
                return None;
            }
            found = Some(changed);
        }
    }
    found
}

/// Bytes of `part`, at `start` of its message, that `before` does not have
/// there. The part begins after `header` bytes of the frame.
fn differences(part: &[u8], before: &[u8], start: usize, header: usize) -> u64 {
    let differs = |&(index, byte): &(usize, &u8)| before.get(start + index) != Some(byte);
    let places = part.iter().enumerate().filter(differs);
    places.fold(0, |changed, (index, _)| changed | 1 << (header + index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::can::{payload_len_from_dlc, CanFrameFlags, CanId};

    fn frame(data: &[u8]) -> CanFrame {
        let id = CanId::standard(0x7e8).unwrap();
        let (flags, length) = if data.len() > 8 {
            (
                CanFrameFlags::FD,
                (9..16)
                    .find(|&dlc| {
                        let length = payload_len_from_dlc(CanFormat::Fd, dlc).unwrap();
                        usize::from(length) == data.len()
                    })
                    .unwrap(),
            )
        } else {
            (CanFrameFlags::CLASSIC, u8::try_from(data.len()).unwrap())
        };
        CanFrame::new(id, flags, length, data).unwrap()
    }

    #[test]
    fn a_part_is_found_by_its_number_and_its_bytes() {
        let before: Vec<u8> = (0..200u8).collect();
        let mut message = before.clone();
        message[7] = 0xff;
        message[6 + 16 * 7] = 0xfe;
        let part = |number: usize| {
            let start = 6 + (number - 1) * 7;
            let mut data = vec![0x20 | u8::try_from(number % 16).unwrap()];
            data.extend(&message[start..(start + 7).min(message.len())]);
            compare(&message, &before, &frame(&data))
        };
        let first = [0x10, 200, 0, 1, 2, 3, 4, 5];
        assert_eq!(compare(&message, &before, &frame(&first)), Some(0));
        assert_eq!(part(1), Some(0b100));
        assert_eq!(part(17), Some(0b10), "the number 1 again");
        assert_eq!(part(16), Some(0));
        // The last frame has two bytes; filling is not compared.
        let last = (200 - 6) / 7 + 1;
        assert_eq!(part(last), Some(0));
        let filled = [0x20 | 12, 195, 196, 197, 198, 199, 0xaa, 0xaa];
        assert_eq!(compare(&message, &before, &frame(&filled)), Some(0));
        // A shorter message before has no such place.
        let data = [0x21, 6, 0xff, 8, 9, 10, 11, 12];
        assert_eq!(
            compare(&message, &before[..9], &frame(&data)),
            Some(0b1111_0100)
        );
        // Bytes that are not in the message.
        assert_eq!(compare(&message, &before, &frame(&[0x21, 9, 9, 9])), None);
    }

    #[test]
    fn places_that_cannot_be_told_apart_are_not_compared() {
        let message = [7; 200];
        let mut before = message;
        let part = frame(&[0x21, 7, 7, 7, 7, 7, 7, 7]);
        assert_eq!(compare(&message, &before, &part), Some(0));
        before[6] = 0;
        assert_eq!(compare(&message, &before, &part), None);
    }

    #[test]
    fn long_frames_have_their_own_places() {
        let before: Vec<u8> = (0..100u8).collect();
        let mut message = before.clone();
        message[70] = 0xff;
        let mut data = vec![0x21];
        data.extend(&message[62..]);
        // 38 bytes and filling up to the next possible length.
        data.resize(48, 0xcc);
        assert_eq!(compare(&message, &before, &frame(&data)), Some(1 << 9));
    }
}
