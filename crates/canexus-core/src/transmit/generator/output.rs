//! Transport-independent output preparation (REQ-GEN-008/009).
//!
//! A prepared value is data only. It never grants permission to dispatch.
//! Session-bound providers must carry the binding into each output and
//! revalidate it against the live session at authorized dispatch.

use super::{
    GeneratorError, GeneratorTarget, SignalWaveform, MAX_GENERATOR_SIGNALS, MAX_GENERATOR_SLOTS,
};
use crate::can::CanFrame;

/// A resolved destination that converts a slot of named physical values
/// (in the destination's declared units) to an immutable request, without I/O.
pub trait OutputTarget {
    /// Prepared output, such as a CAN frame or a session-bound parameter value.
    type Output;
    /// Target-specific validation or encoding error.
    type Error;

    /// Validate the complete slot before returning any request.
    fn prepare(&self, values: &[(&str, f64)]) -> Result<Self::Output, Self::Error>;
}

impl OutputTarget for GeneratorTarget<'_> {
    type Output = CanFrame;
    type Error = crate::dbc::codec::DbcMessageEncodeError;

    fn prepare(&self, values: &[(&str, f64)]) -> Result<Self::Output, Self::Error> {
        self.message.encode_frame(self.id, self.flags, values)
    }
}

/// A bounded set of validated waveforms. The caller supplies the slot clock.
/// Preparation is for offline compilation, never scheduler polling.
#[derive(Debug)]
pub struct WaveformCycle<'a> {
    waves: &'a [SignalWaveform],
    slots: u32,
}

impl<'a> WaveformCycle<'a> {
    /// Validate all waveform definitions once, before sampling.
    pub fn new(waves: &'a [SignalWaveform], slots: u32) -> Result<Self, GeneratorError> {
        if slots == 0 || slots > MAX_GENERATOR_SLOTS {
            return Err(GeneratorError::InvalidSlotCount);
        }
        if waves.is_empty() || waves.len() > MAX_GENERATOR_SIGNALS {
            return Err(GeneratorError::InvalidSignalCount);
        }
        for (index, wave) in waves.iter().enumerate() {
            if waves[..index].iter().any(|other| other.name == wave.name) {
                return Err(GeneratorError::DuplicateSignal(wave.name.clone()));
            }
            if !wave.waveform.valid(slots) || wave.phase_slots >= slots {
                return Err(GeneratorError::InvalidWaveform(wave.name.clone()));
            }
        }
        Ok(Self { waves, slots })
    }

    /// Evaluate physical values in input order, reusing caller-owned storage.
    /// No partial sample remains in the buffer on failure.
    pub fn sample(
        &self,
        slot: u32,
        inputs: &mut Vec<(&'a str, f64)>,
    ) -> Result<(), GeneratorError> {
        inputs.clear();
        if slot >= self.slots {
            return Err(GeneratorError::InvalidSlotCount);
        }
        for wave in self.waves {
            let value = wave.value_at(slot, self.slots);
            if !value.is_finite() {
                inputs.clear();
                return Err(GeneratorError::OutOfRange {
                    slot,
                    signal: wave.name.clone(),
                });
            }
            inputs.push((&wave.name, value));
        }
        Ok(())
    }
}

impl SignalWaveform {
    pub(super) fn value_at(&self, slot: u32, slots: u32) -> f64 {
        self.waveform
            .sample((slot + self.phase_slots) % slots, slots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transmit::generator::Waveform;
    use crate::xcp::connection_policy::{
        Action, ConnectionSupervisor, Eligibility, Generation, State,
    };
    use std::time::Duration;

    // One ECU route. Generation numbers are local to its supervisor.
    struct Parameter(Generation);

    struct Request {
        generation: Generation,
        volts: f64,
    }

    impl OutputTarget for Parameter {
        type Output = Request;
        type Error = &'static str;

        fn prepare(&self, values: &[(&str, f64)]) -> Result<Request, Self::Error> {
            match values {
                [("bias", volts)] if (0.0..=5.0).contains(volts) => Ok(Request {
                    generation: self.0,
                    volts: *volts,
                }),
                _ => Err("expected one eligible bias parameter in volts"),
            }
        }
    }

    fn connect(session: &mut ConnectionSupervisor) -> Parameter {
        let gates = Eligibility {
            measurement_running: true,
            tx_authorized: true,
            endpoint_owned: true,
            route_healthy: true,
            listen_only: false,
        };
        let Action::Connect(generation) = session.request_connect(Duration::ZERO, &gates).unwrap()
        else {
            panic!("expected a new session");
        };
        session
            .connect_succeeded(generation, Duration::ZERO, false)
            .unwrap();
        Parameter(generation)
    }

    fn mock_dispatch(session: &ConnectionSupervisor, request: &Request, writes: &mut Vec<f64>) {
        let status = session.status();
        if status.state == State::Connected && status.generation == Some(request.generation) {
            writes.push(request.volts);
        }
    }

    #[test]
    fn queued_parameter_samples_cannot_cross_disconnect_or_replacement() {
        let waves = [SignalWaveform {
            name: "bias".into(),
            waveform: Waveform::Ramp {
                start: 1.0,
                end: 3.0,
            },
            phase_slots: 1,
        }];
        let cycle = WaveformCycle::new(&waves, 3).unwrap();
        let mut session = ConnectionSupervisor::new(Default::default()).unwrap();
        let old = connect(&mut session);
        let mut writes = Vec::new();
        let mut inputs = Vec::new();
        cycle.sample(0, &mut inputs).unwrap();
        mock_dispatch(&session, &old.prepare(&inputs).unwrap(), &mut writes);
        assert_eq!(writes, [2.0]);

        cycle.sample(1, &mut inputs).unwrap();
        let queued = old.prepare(&inputs).unwrap();
        session.request_disconnect(Duration::ZERO).unwrap();
        mock_dispatch(&session, &queued, &mut writes);
        let new = connect(&mut session);
        mock_dispatch(&session, &queued, &mut writes);
        mock_dispatch(&session, &old.prepare(&inputs).unwrap(), &mut writes);
        assert_eq!(writes, [2.0]);
        mock_dispatch(&session, &new.prepare(&inputs).unwrap(), &mut writes);
        assert_eq!(writes, [2.0, 3.0]);
        assert!(cycle.sample(3, &mut inputs).is_err());
        assert!(inputs.is_empty());
    }
}
