//! Estimate of the bus time that a measurement needs.
//!
//! It is made from the rates, the sizes in the firmware and the bit rate of
//! the project, before anything is sent. The frames count with their longest
//! form (all stuff bits), like in Bus Statistics.

use std::collections::BTreeMap;

use canexus_core::xcp::metadata::SymbolKey;
use canexus_project::xcp_ecu::DaqSettings;

use super::{size, Size};
use crate::project_ui::ProjectUi;

/// Data bytes of a DAQ packet on Classic CAN, next to its packet number.
const PACKET: usize = 7;
/// Assumed for a variable whose firmware is not loaded.
const USUAL_SIZE: usize = 4;
/// Longest timestamp an ECU puts into the first packet of a list.
const TIMESTAMP: usize = 4;
/// Shortest time between two reads of a polled signal.
const POLL_SECONDS: f64 = 0.1;
/// Usual time of one polled read with its answer.
const EXCHANGE_SECONDS: f64 = 0.001;

/// More than this leaves other frames too little room.
pub(in super::super) const HIGH_PERCENT: f64 = 70.0;

/// CAN channel of an ECU.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(in super::super) struct Bus {
    pub(in super::super) bitrate: u32,
    /// Bits of a frame with eight data bytes.
    pub(in super::super) frame: u32,
}

/// The bus that the project defines for an ECU.
pub(in super::super) fn bus(project: &ProjectUi, ecu: &str) -> Option<Bus> {
    let definition = super::super::signal_list::staged(project, ecu)?;
    let transport = definition.transport?;
    let channels = &project.open_project()?.definition.channels;
    let bitrate = channels.get(&transport.channel)?.bitrate;
    let frame = if transport.extended { 160 } else { 135 };
    (bitrate > 0).then_some(Bus { bitrate, frame })
}

/// What a set of signals costs.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(in super::super) struct Load {
    pub(in super::super) signals: usize,
    pub(in super::super) polled: usize,
    /// Variables that the firmware does not have.
    pub(in super::super) missing: usize,
    /// Different rates.
    pub(in super::super) rates: usize,
    /// Signals whose rate has no known time.
    pub(in super::super) unknown: usize,
    /// Share of the bus; `None` without a bus.
    pub(in super::super) percent: Option<f64>,
}

impl Load {
    pub(in super::super) fn high(&self) -> bool {
        self.percent.is_some_and(|percent| percent > HIGH_PERCENT)
    }

    /// `about 4 %`; empty if nothing is known.
    pub(in super::super) fn percent_text(&self) -> String {
        match self.percent {
            Some(_) if self.unknown > 0 && self.unknown + self.missing == self.signals => {
                String::new()
            }
            Some(percent) if percent > 0.0 && percent < 1.0 => "< 1 %".into(),
            Some(percent) => format!("{percent:.0} %"),
            None => String::new(),
        }
    }
}

/// Time between two events from the name of a rate: `10 ms`, `100ms sync`,
/// `500 us`, `1 s`. ECUs without such names have no estimate.
pub(in super::super) fn period_seconds(name: &str) -> Option<f64> {
    let mut rest = name;
    while let Some(start) = rest.find(|letter: char| letter.is_ascii_digit()) {
        rest = &rest[start..];
        let end = rest
            .find(|letter: char| !letter.is_ascii_digit() && letter != '.')
            .unwrap_or(rest.len());
        if let Some(seconds) = seconds(&rest[..end], &rest[end..]) {
            return Some(seconds);
        }
        rest = &rest[end..];
    }
    None
}

fn seconds(number: &str, unit: &str) -> Option<f64> {
    let number: f64 = number.trim_end_matches('.').parse().ok()?;
    let unit = unit.trim_start();
    let length = unit
        .find(|letter: char| !letter.is_alphabetic())
        .unwrap_or(unit.len());
    let factor = match &unit[..length] {
        "s" | "sec" => 1.0,
        "ms" | "msec" => 1e-3,
        "us" | "usec" | "µs" | "μs" => 1e-6,
        _ => return None,
    };
    Some(number * factor).filter(|seconds| *seconds > 0.0)
}

/// Packets for variables of these sizes, the largest first and each into the
/// first packet with room, as the measurement packs them.
fn packets(mut sizes: Vec<usize>, timestamp: bool) -> usize {
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let mut free = vec![PACKET - if timestamp { TIMESTAMP } else { 0 }];
    for size in sizes {
        match free.iter_mut().find(|free| **free >= size) {
            Some(free) => *free -= size,
            None => free.push(PACKET.saturating_sub(size)),
        }
    }
    free.len()
}

/// Estimates the cost of measuring these variables together.
pub(in super::super) fn load<'a>(
    ecu: &str,
    daq: &DaqSettings,
    bus: Option<Bus>,
    variables: impl IntoIterator<Item = &'a SymbolKey>,
) -> Load {
    let mut result = Load::default();
    let mut rates: BTreeMap<u16, Vec<usize>> = BTreeMap::new();
    for variable in variables {
        result.signals += 1;
        let bytes = match size(ecu, variable) {
            Size::Missing => {
                result.missing += 1;
                continue;
            }
            Size::Unknown => USUAL_SIZE,
            Size::Bytes(bytes) => bytes,
        };
        match daq.event_of(&variable.path()) {
            None => result.polled += 1,
            // Such a variable fits into no packet and is left out.
            Some(_) if bytes > PACKET => {}
            Some(event) => rates.entry(event).or_default().push(bytes),
        }
    }
    result.rates = rates.len();
    let Some(bus) = bus else {
        return result;
    };
    let mut frames = 0.0;
    for (event, sizes) in rates {
        let named = daq.events.iter().find(|known| known.id == event);
        match named.and_then(|event| period_seconds(&event.name)) {
            Some(period) => {
                frames += packets(sizes, daq.timestamp) as f64
                    / (period * f64::from(daq.prescaler.max(1)));
            }
            None => result.unknown += sizes.len(),
        }
    }
    if result.polled > 0 {
        let polled = result.polled as f64;
        frames += 2.0 * polled / POLL_SECONDS.max(polled * EXCHANGE_SECONDS);
    }
    result.percent = Some(frames * f64::from(bus.frame) / f64::from(bus.bitrate) * 100.0);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_project::xcp_ecu::DaqEvent;

    #[test]
    fn a_rate_is_timed_by_its_name() {
        let cases = [
            ("10 ms", Some(0.01)),
            ("100ms time synchronous", Some(0.1)),
            ("Task 500 us", Some(0.0005)),
            ("Core1 task 2 (5 ms)", Some(0.005)),
            ("2.5 ms", Some(0.0025)),
            ("1 s", Some(1.0)),
            ("Segment 10", None),
            ("10 steps", None),
            ("0 ms", None),
            ("Crank", None),
        ];
        for (name, seconds) in cases {
            match (period_seconds(name), seconds) {
                (Some(found), Some(seconds)) => {
                    assert!((found - seconds).abs() < 1e-9, "{name}: {found}");
                }
                (found, expected) => assert_eq!(found, expected, "{name}"),
            }
        }
    }

    #[test]
    fn the_load_follows_from_packets_rates_and_bit_rate() {
        assert_eq!(packets(vec![4, 4, 2, 1, 1], false), 2);
        assert_eq!(packets(vec![4, 2], true), 2, "4 bytes for the time");
        let variable = |name: &str| {
            canexus_project::measurement_lists::variable(name, &toml::Value::Boolean(true)).unwrap()
        };
        let event = |id, name: &str| DaqEvent {
            id,
            name: name.into(),
        };
        let mut daq = DaqSettings {
            event: Some(1),
            events: vec![event(1, "10 ms"), event(2, "Crank")],
            ..DaqSettings::default()
        };
        let variables: Vec<_> = (0..20).map(|n| variable(&format!("v{n}"))).collect();
        let bus = Some(Bus {
            bitrate: 500_000,
            frame: 135,
        });
        // 20 packets with 4 bytes each, 100 times per second.
        let all = load("motor", &daq, bus, &variables);
        assert_eq!((all.signals, all.rates, all.polled), (20, 1, 0));
        assert!((all.percent.unwrap() - 54.0).abs() < 0.1, "{all:?}");
        assert!(!all.high());
        assert_eq!(all.percent_text(), "54 %");
        daq.prescaler = 2;
        let half = load("motor", &daq, bus, &variables).percent.unwrap();
        assert!((half - 27.0).abs() < 0.1);
        // Without a known time there is no number, and polling limits itself.
        daq.event = Some(2);
        let unknown = load("motor", &daq, bus, &variables);
        assert_eq!(
            (unknown.unknown, unknown.percent_text()),
            (20, String::new())
        );
        daq.event = None;
        let polled = load("motor", &daq, bus, &variables);
        assert_eq!((polled.polled, polled.rates), (20, 0));
        assert!((polled.percent.unwrap() - 10.8).abs() < 0.1, "{polled:?}");
        assert_eq!(load("motor", &daq, None, &variables).percent_text(), "");
    }
}
