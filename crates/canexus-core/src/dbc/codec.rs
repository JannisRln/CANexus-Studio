//! Message-level decoding and encoding of imported DBC messages.
//!
//! Decoding selects only the signals active for the frame's multiplexor
//! values and attaches value-table labels. Encoding builds a payload from
//! physical values, inverting the scaling, and sets multiplexors itself.

use crate::{
    can::{payload_len_from_dlc, CanFrame, CanFrameError, CanFrameFlags, CanId},
    dbc::{
        import::{DbcMessage, DbcSignal},
        signal::{DbcDecodeError, DbcEncodeError, DbcRawValue, DbcSignalRaw},
    },
};

/// One decoded signal borrowed from its message definition.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DbcDecodedSignal<'a> {
    /// Definition that produced this value.
    pub signal: &'a DbcSignal,
    /// Exact integer or float extraction.
    pub raw: DbcSignalRaw,
    /// `raw * factor + offset`.
    pub physical: f64,
    /// Value-table label for the raw integer, when one is defined.
    pub label: Option<&'a str>,
}

/// Value of one successfully decoded signal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DbcDecodedValue<'a> {
    /// Exact integer or float extraction.
    pub raw: DbcSignalRaw,
    /// `raw * factor + offset`.
    pub physical: f64,
    /// Value-table label for the raw integer, when one is defined.
    pub label: Option<&'a str>,
}

/// Per-signal decode result from [`DbcMessage::decode_signals`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DbcSignalOutcome<'a> {
    /// Definition that was decoded.
    pub signal: &'a DbcSignal,
    /// Decoded value or the reason this signal is unavailable.
    pub result: Result<DbcDecodedValue<'a>, DbcDecodeError>,
}

/// Failure while encoding physical values into a payload.
#[non_exhaustive]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DbcMessageEncodeError {
    /// A supplied name matches no signal of the message.
    UnknownSignal(String),
    /// The same signal was supplied more than once.
    DuplicateSignal(String),
    /// A supplied value cannot be represented by its signal.
    Signal {
        /// Offending signal.
        signal: String,
        /// Why conversion or insertion failed.
        error: DbcEncodeError,
    },
    /// The supplied signals need incompatible values of one multiplexor.
    MultiplexConflict {
        /// Multiplexor whose value cannot satisfy all supplied signals.
        multiplexor: String,
    },
    /// The message length has no CAN DLC in the requested frame format.
    UnrepresentableLength(u16),
    /// The resulting frame was rejected by the CAN frame model.
    Frame(CanFrameError),
}

impl DbcSignal {
    /// Returns the value-table label for an integer raw value, if defined.
    ///
    /// Float signals and raw values outside `i64` have no label.
    #[must_use]
    pub fn label(&self, raw: DbcSignalRaw) -> Option<&str> {
        let key = match raw {
            DbcSignalRaw::Integer(DbcRawValue::Signed(value)) => value,
            DbcSignalRaw::Integer(DbcRawValue::Unsigned(value)) => i64::try_from(value).ok()?,
            DbcSignalRaw::Float(_) => return None,
        };
        self.value_table
            .binary_search_by_key(&key, |entry| entry.raw)
            .ok()
            .map(|index| self.value_table[index].label.as_str())
    }
}

fn multiplexor_value(signal: &DbcSignal, data: &[u8]) -> Result<Option<u64>, DbcDecodeError> {
    Ok(match signal.layout.decode_payload(data)? {
        DbcRawValue::Unsigned(value) => Some(value),
        DbcRawValue::Signed(value) => u64::try_from(value).ok(),
    })
}

fn intersect(a: &[(u64, u64)], b: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for x in a {
        for y in b {
            let (low, high) = (x.0.max(y.0), x.1.min(y.1));
            if low <= high {
                out.push((low, high));
            }
        }
    }
    out
}

impl DbcMessage {
    /// Decodes every signal that is active for `frame`, failing on the first
    /// per-signal error. Use [`Self::decode_signals`] to keep other signals.
    pub fn decode(&self, frame: &CanFrame) -> Result<Vec<DbcDecodedSignal<'_>>, DbcDecodeError> {
        self.decode_signals(frame)?
            .into_iter()
            .map(|outcome| {
                outcome.result.map(|value| DbcDecodedSignal {
                    signal: outcome.signal,
                    raw: value.raw,
                    physical: value.physical,
                    label: value.label,
                })
            })
            .collect()
    }

    /// Decodes every signal that is active for `frame`, reporting failures
    /// per signal.
    ///
    /// A signal with a multiplex condition is included only when its
    /// multiplexor chain is active and each multiplexor value lies in the
    /// selecting ranges. A truncated payload, non-finite float or overflow
    /// affects only the signals that depend on it; others still decode.
    /// Signals appear in definition order. Only a remote frame is a
    /// frame-level error.
    pub fn decode_signals(
        &self,
        frame: &CanFrame,
    ) -> Result<Vec<DbcSignalOutcome<'_>>, DbcDecodeError> {
        if frame.flags().remote {
            return Err(DbcDecodeError::RemoteFrame);
        }
        Ok(self.decode_payload_signals(frame.data()))
    }

    /// Decodes logical message bytes without inventing a CAN frame or DLC.
    /// Existing DBC layout limits still apply (at most 64 addressable bytes).
    pub fn decode_payload_signals(&self, data: &[u8]) -> Vec<DbcSignalOutcome<'_>> {
        let mut values: Vec<Option<Result<Option<u64>, DbcDecodeError>>> =
            vec![None; self.signals.len()];
        let mut outcomes = Vec::new();
        for (index, signal) in self.signals.iter().enumerate() {
            let result = match self.is_active(index, data, &mut values) {
                Ok(false) => continue,
                Ok(true) => Self::decode_one(signal, data),
                Err(error) => Err(error),
            };
            outcomes.push(DbcSignalOutcome { signal, result });
        }
        outcomes
    }

    fn decode_one<'a>(
        signal: &'a DbcSignal,
        data: &[u8],
    ) -> Result<DbcDecodedValue<'a>, DbcDecodeError> {
        let raw = signal.layout.decode_signal_payload(data)?;
        let physical = match raw {
            DbcSignalRaw::Integer(raw) => signal.conversion.convert(raw)?.physical,
            DbcSignalRaw::Float(value) => {
                let physical = signal.conversion.convert_float(value);
                if !physical.is_finite() {
                    return Err(DbcDecodeError::NonFiniteResult);
                }
                physical
            }
        };
        Ok(DbcDecodedValue {
            raw,
            physical,
            label: signal.label(raw),
        })
    }

    fn is_active(
        &self,
        index: usize,
        data: &[u8],
        values: &mut [Option<Result<Option<u64>, DbcDecodeError>>],
    ) -> Result<bool, DbcDecodeError> {
        let mut current = index;
        // Import guarantees an acyclic chain; the bound is defensive.
        for _ in 0..=self.signals.len() {
            let Some(condition) = &self.signals[current].multiplex else {
                return Ok(true);
            };
            let parent = condition.multiplexor;
            let value = match values[parent] {
                Some(value) => value,
                None => {
                    let value = multiplexor_value(&self.signals[parent], data);
                    values[parent] = Some(value);
                    value
                }
            }?;
            let Some(value) = value else {
                return Ok(false);
            };
            if !condition
                .ranges
                .iter()
                .any(|&(low, high)| low <= value && value <= high)
            {
                return Ok(false);
            }
            current = parent;
        }
        Ok(false)
    }

    /// Encodes physical values into a payload of the message's length.
    ///
    /// Each value is inverse-scaled and rounded to nearest; integers must fit
    /// the signal width and signedness, floats must be finite in their type.
    /// Bits not covered by a supplied signal or a multiplexor stay zero.
    /// Multiplexors needed by the supplied signals are set to the smallest
    /// value that selects all of them; an explicitly supplied multiplexor
    /// must satisfy them, otherwise `MultiplexConflict` is returned.
    pub fn encode_payload(&self, values: &[(&str, f64)]) -> Result<Vec<u8>, DbcMessageEncodeError> {
        let count = self.signals.len();
        let mut converted: Vec<Option<DbcSignalRaw>> = vec![None; count];
        for &(name, physical) in values {
            let index = self
                .signals
                .iter()
                .position(|signal| signal.name == name)
                .ok_or_else(|| DbcMessageEncodeError::UnknownSignal(name.to_owned()))?;
            if converted[index].is_some() {
                return Err(DbcMessageEncodeError::DuplicateSignal(name.to_owned()));
            }
            let signal = &self.signals[index];
            converted[index] = Some(
                signal
                    .layout
                    .physical_to_raw(signal.conversion, physical)
                    .map_err(|error| DbcMessageEncodeError::Signal {
                        signal: name.to_owned(),
                        error,
                    })?,
            );
        }

        // Collect the selector ranges every needed multiplexor must satisfy.
        let mut needed: Vec<bool> = converted.iter().map(Option::is_some).collect();
        let mut allowed: Vec<Option<Vec<(u64, u64)>>> = vec![None; count];
        let mut pending: Vec<usize> = (0..count).filter(|&i| needed[i]).collect();
        while let Some(index) = pending.pop() {
            let Some(condition) = &self.signals[index].multiplex else {
                continue;
            };
            let parent = condition.multiplexor;
            let ranges = match allowed[parent].take() {
                Some(existing) => intersect(&existing, &condition.ranges),
                None => condition.ranges.clone(),
            };
            if ranges.is_empty() {
                return Err(DbcMessageEncodeError::MultiplexConflict {
                    multiplexor: self.signals[parent].name.clone(),
                });
            }
            allowed[parent] = Some(ranges);
            if !needed[parent] {
                needed[parent] = true;
                pending.push(parent);
            }
        }
        for (parent, ranges) in allowed.iter().enumerate() {
            let Some(ranges) = ranges else { continue };
            let selected = match converted[parent] {
                Some(DbcSignalRaw::Integer(DbcRawValue::Unsigned(value))) => Some(value),
                Some(DbcSignalRaw::Integer(DbcRawValue::Signed(value))) => {
                    u64::try_from(value).ok()
                }
                Some(DbcSignalRaw::Float(_)) => None,
                None => ranges.iter().map(|range| range.0).min(),
            };
            let satisfied = selected.is_some_and(|value| {
                ranges
                    .iter()
                    .any(|&(low, high)| low <= value && value <= high)
            });
            if !satisfied {
                return Err(DbcMessageEncodeError::MultiplexConflict {
                    multiplexor: self.signals[parent].name.clone(),
                });
            }
            if converted[parent].is_none() {
                converted[parent] =
                    selected.map(|v| DbcSignalRaw::Integer(DbcRawValue::Unsigned(v)));
            }
        }

        let mut payload = vec![0u8; usize::from(self.length)];
        for (signal, raw) in self.signals.iter().zip(&converted) {
            if let Some(raw) = *raw {
                signal.layout.write(&mut payload, raw).map_err(|error| {
                    DbcMessageEncodeError::Signal {
                        signal: signal.name.clone(),
                        error,
                    }
                })?;
            }
        }
        Ok(payload)
    }

    /// Whether each signal is selected by the multiplexor values in `physical`
    /// (by signal index). Signals without a multiplexor are always active.
    #[must_use]
    pub fn active_signals(&self, physical: impl Fn(usize) -> Option<f64>) -> Vec<bool> {
        let count = self.signals.len();
        let selectors: Vec<Option<u64>> = self
            .signals
            .iter()
            .enumerate()
            .map(|(index, signal)| {
                let raw = signal
                    .layout
                    .physical_to_raw(signal.conversion, physical(index)?);
                match raw {
                    Ok(DbcSignalRaw::Integer(DbcRawValue::Unsigned(value))) => Some(value),
                    Ok(DbcSignalRaw::Integer(DbcRawValue::Signed(value))) => {
                        u64::try_from(value).ok()
                    }
                    _ => None,
                }
            })
            .collect();
        (0..count)
            .map(|start| {
                let mut current = start;
                // The chain is acyclic; the bound is defensive.
                for _ in 0..=count {
                    let Some(condition) = &self.signals[current].multiplex else {
                        return true;
                    };
                    let selected = selectors.get(condition.multiplexor).copied().flatten();
                    let hit = selected.is_some_and(|value| {
                        condition
                            .ranges
                            .iter()
                            .any(|&(low, high)| low <= value && value <= high)
                    });
                    if !hit {
                        return false;
                    }
                    current = condition.multiplexor;
                }
                false
            })
            .collect()
    }

    /// Encodes physical values into a validated Classic CAN or CAN FD frame.
    ///
    /// The DLC is derived from the message length for `flags.format`; lengths
    /// without a DLC (for example 9 bytes) return `UnrepresentableLength`.
    pub fn encode_frame(
        &self,
        id: CanId,
        flags: CanFrameFlags,
        values: &[(&str, f64)],
    ) -> Result<CanFrame, DbcMessageEncodeError> {
        let payload = self.encode_payload(values)?;
        let dlc = (0..=15u8)
            .find(|&dlc| {
                payload_len_from_dlc(flags.format, dlc).map(u16::from) == Some(self.length)
            })
            .ok_or(DbcMessageEncodeError::UnrepresentableLength(self.length))?;
        CanFrame::new(id, flags, dlc, &payload).map_err(DbcMessageEncodeError::Frame)
    }
}
