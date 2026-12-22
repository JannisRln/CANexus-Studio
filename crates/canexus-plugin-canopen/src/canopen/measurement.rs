//! CANopen PDOs as passive sources of the central measurement engine.
//!
//! An EDS/DCF describes a layout; it is not evidence that the device uses it.
//! These sources only interpret observed frames and never access a device.

use std::{sync::Arc, time::Duration};

use canexus_core::measurement::{
    frame_source::{CanopenSignal, CanopenSignalKey, FrameSource, PdoDirection, MAX_CANOPEN_TEXT},
    runtime::SeriesMeta,
    MeasurementReading, MeasurementScalar,
};

use super::{
    dictionary::{Address, Value},
    eds::{Description, Error},
    pdo::{Kind, Mapping, Number},
    NodeId,
};
use crate::{
    can::{CanFrame, CanId},
    event::ChannelId,
    SourceId,
};

/// Largest number of PDOs per direction.
const PDOS: u16 = 512;

/// One compiled PDO of a device description.
pub struct PdoSource {
    mapping: Mapping,
    signals: Vec<SeriesMeta>,
    /// Signal position per mapping slot; `None` for dummies and repetitions.
    slots: Vec<Option<usize>>,
    period: Option<Duration>,
}

impl std::fmt::Debug for PdoSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdoSource")
            .field("route", &self.mapping.route())
            .field("signals", &self.signals.len())
            .field("period", &self.period)
            .finish_non_exhaustive()
    }
}

/// A PDO that is described but cannot be decoded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PdoProblem {
    /// PDO direction.
    pub kind: Kind,
    /// PDO ordinal.
    pub number: Number,
    /// Reason reported by the description.
    pub error: Error,
}

/// Sources of one device and the PDOs that had to be left out.
#[derive(Debug, Default)]
pub struct DeviceSources {
    /// Decodable, enabled PDOs with at least one mapped object.
    pub sources: Vec<Arc<dyn FrameSource>>,
    /// Described PDOs without a usable layout.
    pub problems: Vec<PdoProblem>,
}

/// Compiles every PDO that `description` maps for its node on `channel`.
///
/// `resource` is the portable reference of the description and part of each
/// signal identity. Disabled PDOs and empty mappings yield nothing. Returns
/// `None` without an explicit node ID or with an unusable resource reference.
#[must_use]
pub fn device_sources(
    description: &Description,
    resource: &str,
    channel: ChannelId,
) -> Option<DeviceSources> {
    let node = description.node()?;
    if resource.is_empty()
        || resource.len() > MAX_CANOPEN_TEXT
        || resource.chars().any(char::is_control)
    {
        return None;
    }
    let mut device = DeviceSources::default();
    for kind in [Kind::Transmit, Kind::Receive] {
        for number in (1..=PDOS).filter_map(Number::new) {
            let count = Address::new(number.mapping_index(kind), 0);
            if description.object(count).is_none() {
                continue;
            }
            // The runtime qualifies the acquisition source; the mapping's own
            // source is only used by the observation-based decoder.
            match description.compile_pdo(SourceId::new(0), channel, kind, number, 0) {
                Ok(Some(mapping)) => {
                    let source = PdoSource::new(description, resource, node, mapping);
                    if !source.signals.is_empty() {
                        device.sources.push(Arc::new(source));
                    }
                }
                Ok(None) => {}
                Err(error) => device.problems.push(PdoProblem {
                    kind,
                    number,
                    error,
                }),
            }
        }
    }
    Some(device)
}

impl PdoSource {
    fn new(description: &Description, resource: &str, node: NodeId, mapping: Mapping) -> Self {
        let route = mapping.route();
        let mut signals: Vec<SeriesMeta> = Vec::new();
        let slots = mapping
            .fields()
            .map(|field| {
                let address = field.entry?.address;
                let key = CanopenSignalKey::new(CanopenSignal {
                    resource: resource.to_owned(),
                    channel: route.channel.get(),
                    node: node.get(),
                    direction: match route.kind {
                        Kind::Transmit => PdoDirection::Transmit,
                        Kind::Receive => PdoDirection::Receive,
                    },
                    pdo: route.number.get(),
                    index: address.index,
                    subindex: address.subindex,
                    name: object_name(description, address),
                })?;
                let message_name = format!("Node {} {}", node.get(), key.pdo_label());
                let key = key.into_object();
                // An object mapped twice is one signal, read from its first slot.
                if signals.iter().any(|signal| signal.key == key) {
                    return None;
                }
                signals.push(SeriesMeta {
                    key,
                    message_name,
                    unit: String::new(),
                    labels: Vec::new(),
                    color: 0,
                });
                Some(signals.len() - 1)
            })
            .collect();
        let period = event_timer(description, route.kind, route.number);
        Self {
            mapping,
            signals,
            slots,
            period,
        }
    }
}

/// The described name, or the address when the name is not usable as text.
fn object_name(description: &Description, address: Address) -> String {
    description
        .object(address)
        .map(|object| object.name.trim())
        .filter(|name| {
            !name.is_empty()
                && name.len() <= MAX_CANOPEN_TEXT
                && !name.chars().any(char::is_control)
        })
        .map_or_else(
            || format!("{:04X}:{:02X}", address.index, address.subindex),
            str::to_owned,
        )
}

/// The event timer of an event-driven TPDO is its longest silent interval.
/// Synchronous PDOs follow SYNC and RPDOs their producer, so neither has a
/// deadline of its own here.
fn event_timer(description: &Description, kind: Kind, number: Number) -> Option<Duration> {
    if kind != Kind::Transmit {
        return None;
    }
    let communication = number.mapping_index(kind) - 0x200;
    let unsigned = |subindex| match description.value(Address::new(communication, subindex)) {
        Ok(Some(Value::Unsigned(value))) => Some(value),
        _ => None,
    };
    if !matches!(unsigned(2)?, 0xfe | 0xff) {
        return None;
    }
    unsigned(5)
        .filter(|&milliseconds| milliseconds != 0)
        .map(Duration::from_millis)
}

fn reading(value: Value) -> MeasurementReading {
    let (raw, physical) = match value {
        Value::Boolean(value) => (
            MeasurementScalar::Bool(value),
            MeasurementScalar::Bool(value),
        ),
        Value::Signed(value) => (
            MeasurementScalar::Signed(value),
            MeasurementScalar::Signed(value),
        ),
        Value::Unsigned(value) => (
            MeasurementScalar::Unsigned(value),
            MeasurementScalar::Unsigned(value),
        ),
        Value::Real32Bits(bits) => (
            MeasurementScalar::Float32Bits(bits),
            MeasurementScalar::Float(f64::from(f32::from_bits(bits))),
        ),
        Value::Real64Bits(bits) => (
            MeasurementScalar::Float64Bits(bits),
            MeasurementScalar::Float(f64::from_bits(bits)),
        ),
    };
    if physical.as_f64().is_finite() {
        MeasurementReading::Valid {
            raw: Some(raw),
            physical,
        }
    } else {
        MeasurementReading::InvalidRaw(raw)
    }
}

impl FrameSource for PdoSource {
    fn channel(&self) -> ChannelId {
        self.mapping.route().channel
    }

    fn can_id(&self) -> CanId {
        self.mapping.route().id
    }

    fn signals(&self) -> &[SeriesMeta] {
        &self.signals
    }

    fn period(&self) -> Option<Duration> {
        self.period
    }

    fn decode(&self, frame: &CanFrame, emit: &mut dyn FnMut(usize, MeasurementReading)) {
        match self.mapping.decode_frame(frame) {
            Ok(Some(samples)) => {
                for sample in samples {
                    let slot = usize::from(sample.slot) - 1;
                    if let Some(signal) = self.slots[slot] {
                        emit(signal, reading(sample.value));
                    }
                }
            }
            Ok(None) => {}
            // A PDO is valid as a whole or not at all.
            Err(_) => {
                for signal in 0..self.signals.len() {
                    emit(signal, MeasurementReading::Invalid);
                }
            }
        }
    }
}
