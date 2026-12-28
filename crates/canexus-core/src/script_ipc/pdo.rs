//! Values of CANopen objects in PDOs for scripts (REQ-SCR-005, DEV-DEC-115).
//!
//! The project's device descriptions give the layouts. A script names the
//! objects it listens to; from then on the CAN frames it receives anyway carry
//! the values of their PDO. Nothing is decoded for scripts that do not ask.

use super::{values::scalar, Binding, ScriptStatus};
use crate::can::{CanFrame, CanId};
use crate::event::{ChannelId, Observed};
use crate::measurement::frame_source::{CanopenSignal, FrameSource, FrameSources};
use crate::measurement::MeasurementObjectKey;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex, PoisonError};

/// Encoded bytes of one answer, below the response limit.
const ANSWER_BYTES: usize = 48 * 1024;
/// Limits of one CAN identifier, so that its frames keep their size limit.
const MAX_SOURCES: usize = 16;
const MAX_VALUES: usize = 64;

/// Layouts of the measurement, replaced when a script starts.
#[derive(Debug, Default)]
pub(super) struct Layouts(Mutex<FrameSources>);

impl ScriptStatus {
    /// Sets the PDO layouts for scripts that name their objects from now on.
    pub fn set_frame_sources(&self, sources: FrameSources) {
        *self
            .layouts
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sources;
    }
}

/// Objects a script asks for; what is left out matches everything.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WatchParams {
    node: Option<u8>,
    index: Option<u16>,
    subindex: Option<u8>,
    channel: Option<String>,
    /// Forget the objects of an earlier event loop.
    first: bool,
}

impl WatchParams {
    fn matches(&self, signal: &CanopenSignal) -> bool {
        self.node.is_none_or(|node| node == signal.node)
            && self.index.is_none_or(|index| index == signal.index)
            && self.subindex.is_none_or(|sub| sub == signal.subindex)
    }
}

/// Position of `source` among the watched ones of its channel.
fn watch(
    watched: &mut Vec<Arc<dyn FrameSource>>,
    source: &Arc<dyn FrameSource>,
) -> Result<usize, &'static str> {
    if let Some(known) = watched.iter().position(|known| Arc::ptr_eq(known, source)) {
        return Ok(known);
    }
    let same = || {
        let id = source.can_id();
        watched.iter().filter(move |known| known.can_id() == id)
    };
    let values: usize = same().map(|known| known.signals().len()).sum();
    if same().count() >= MAX_SOURCES || values + source.signals().len() > MAX_VALUES {
        return Err("too_many_objects");
    }
    watched.push(Arc::clone(source));
    Ok(watched.len() - 1)
}

/// The values of a frame: for each watched PDO its number and all values in
/// the order of the layout, `null` if the frame does not fit the layout.
pub(super) fn values(watched: &[Arc<dyn FrameSource>], frame: &CanFrame) -> Option<Value> {
    let id: CanId = frame.id();
    if frame.flags().remote {
        return None;
    }
    let pdos: Vec<_> = (0..)
        .zip(watched)
        .filter(|(_, source)| source.can_id() == id)
        .filter_map(|(number, source): (usize, _)| {
            let mut values = vec![Value::Null; source.signals().len()];
            let mut decoded = false;
            source.decode(frame, &mut |signal, reading| {
                decoded = true;
                values[signal] = reading.physical().map_or(Value::Null, scalar);
            });
            decoded.then(|| json!([number, values]))
        })
        .collect();
    (!pdos.is_empty()).then_some(Value::Array(pdos))
}

/// The frame of a page with the values the script listens to.
pub(super) fn frame_json(watched: &[Arc<dyn FrameSource>], frame: &Observed<CanFrame>) -> Value {
    let mut value = super::can_json(frame);
    if let Some(pdos) = values(watched, &frame.value) {
        value["pdo"] = pdos;
    }
    value
}

impl Binding {
    /// Listens to objects of the PDO layouts. Each entry of the answer tells
    /// the channel, the identifier, where its value is in the frames, and what
    /// a handler gets besides the value.
    pub(super) fn watch_canopen(&self, params: &WatchParams) -> Result<Value, &'static str> {
        self.session.ok_or("no_measurement")?;
        let status = self.status.as_ref().ok_or("no_measurement")?;
        let names = self.readable_channels()?;
        let wanted = params.channel.as_deref();
        if wanted.is_some_and(|wanted| !names.values().any(|name| name == wanted)) {
            return Err("unknown_channel");
        }
        let layouts = status.layouts.0.lock();
        let layouts = Arc::clone(&layouts.unwrap_or_else(PoisonError::into_inner));
        let mut events = self.events.lock().map_err(|_| "unavailable")?;
        if params.first {
            for state in events.iter_mut() {
                state.pdos.clear();
            }
        }
        let mut objects = Vec::new();
        let mut bytes = 0;
        for source in layouts.iter() {
            let channel: ChannelId = source.channel();
            let name = names.get(&channel);
            let Some(name) = name.filter(|name| wanted.is_none_or(|wanted| wanted == *name)) else {
                continue;
            };
            for (position, signal) in source.signals().iter().enumerate() {
                let MeasurementObjectKey::Canopen(key) = &signal.key else {
                    continue;
                };
                let object = key.signal();
                if !params.matches(object) {
                    continue;
                }
                let state = events
                    .iter_mut()
                    .find(|state| state.channel.channel == channel)
                    .ok_or("stale_handle")?;
                let number = watch(&mut state.pdos, source)?;
                let entry = json!([
                    name,
                    source.can_id().raw(),
                    source.can_id().is_extended(),
                    number,
                    position,
                    {
                        "node": object.node,
                        "index": object.index,
                        "subindex": object.subindex,
                        "name": object.name,
                        "pdo": key.pdo_label(),
                        "channel": name,
                    },
                ]);
                bytes += serde_json::to_vec(&entry).map_or(ANSWER_BYTES, |entry| entry.len() + 1);
                if bytes > ANSWER_BYTES {
                    return Err("too_many_objects");
                }
                objects.push(entry);
            }
        }
        if objects.is_empty() {
            return Err("unknown_object");
        }
        Ok(json!({"objects": objects}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::can::CanFrameFlags;
    use crate::measurement::frame_source::{CanopenSignalKey, PdoDirection};
    use crate::measurement::runtime::SeriesMeta;
    use crate::measurement::{MeasurementReading, MeasurementScalar};

    /// Every byte of the frame is one object.
    #[derive(Debug)]
    struct Bytes(CanId, Vec<SeriesMeta>);

    fn bytes(id: u16, node: u8, count: u16) -> Arc<dyn FrameSource> {
        let signals = (0..count).map(|position| SeriesMeta {
            key: CanopenSignalKey::new(CanopenSignal {
                resource: "a.eds".into(),
                channel: 0,
                node,
                direction: PdoDirection::Transmit,
                pdo: 1,
                index: 0x2000 + position,
                subindex: 0,
                name: "Object".into(),
            })
            .unwrap()
            .into_object(),
            message_name: String::new(),
            unit: String::new(),
            labels: Vec::new(),
            color: 0,
        });
        Arc::new(Bytes(CanId::standard(id).unwrap(), signals.collect()))
    }

    impl FrameSource for Bytes {
        fn channel(&self) -> ChannelId {
            ChannelId::new(0)
        }

        fn can_id(&self) -> CanId {
            self.0
        }

        fn signals(&self) -> &[SeriesMeta] {
            &self.1
        }

        fn decode(&self, frame: &CanFrame, emit: &mut dyn FnMut(usize, MeasurementReading)) {
            for signal in 0..self.1.len() {
                let reading =
                    frame
                        .data()
                        .get(signal)
                        .map_or(MeasurementReading::Invalid, |byte| {
                            MeasurementReading::Valid {
                                raw: None,
                                physical: MeasurementScalar::Unsigned(u64::from(*byte)),
                            }
                        });
                emit(signal, reading);
            }
        }
    }

    #[test]
    fn a_frame_carries_the_values_of_every_watched_pdo_with_its_identifier() {
        let watched = [bytes(0x185, 5, 2), bytes(0x186, 6, 1), bytes(0x185, 7, 3)];
        let frame = |id, data: &[u8]| {
            CanFrame::new(
                CanId::standard(id).unwrap(),
                CanFrameFlags::CLASSIC,
                data.len() as u8,
                data,
            )
            .unwrap()
        };
        assert_eq!(
            values(&watched, &frame(0x185, &[1, 2])),
            Some(json!([[0, [1, 2]], [2, [1, 2, null]]]))
        );
        assert_eq!(values(&watched, &frame(0x187, &[1, 2])), None);
        assert_eq!(values(&[], &frame(0x185, &[1, 2])), None);
    }

    #[test]
    fn the_pdos_of_one_identifier_are_limited() {
        let mut watched = Vec::new();
        let first = bytes(0x185, 1, 60);
        assert_eq!(watch(&mut watched, &first), Ok(0));
        assert_eq!(watch(&mut watched, &first), Ok(0));
        assert_eq!(watch(&mut watched, &bytes(0x186, 1, 60)), Ok(1));
        assert_eq!(
            watch(&mut watched, &bytes(0x185, 2, 5)),
            Err("too_many_objects")
        );
        for node in 2..=5 {
            assert!(watch(&mut watched, &bytes(0x185, node, 1)).is_ok());
        }
        let mut watched = Vec::new();
        for node in 1..=16 {
            assert!(watch(&mut watched, &bytes(0x185, node, 1)).is_ok());
        }
        assert_eq!(
            watch(&mut watched, &bytes(0x185, 17, 1)),
            Err("too_many_objects")
        );
    }

    /// The largest frame with values still keeps the limit of its page.
    #[test]
    fn values_fit_into_the_size_of_a_frame() {
        // The longest text of a value byte is a BOOLEAN.
        let entry = json!([99_999, vec![json!(false); 4]]);
        let largest = json!(vec![entry; MAX_SOURCES]);
        let size = serde_json::to_vec(&largest).unwrap().len();
        assert!(size + 700 < super::super::RAW_FRAME_JSON_BYTES, "{size}");
    }
}
