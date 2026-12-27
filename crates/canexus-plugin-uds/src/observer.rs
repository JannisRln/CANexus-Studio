//! UDS and ISO-TP frames for the Trace, through the same contract as every
//! other protocol.
use crate::{
    capture::Completions,
    names::{self, Label},
    Exchange, Uds,
};
use canexus_core::{
    can::CanFrame,
    event::Observed,
    observer::{Info, Meaning, Name, Observer, Role, Status},
    protocol_plugin::ProtocolPlugin,
};

/// Negative response code of an ECU that needs more time for its answer.
const RESPONSE_PENDING: u8 = 0x78;

/// Names single frames by their conventional diagnostic ID. With the
/// completions of a capture it also knows finished multi-frame messages,
/// configured routes and the exchange a frame belongs to.
pub struct UdsObserver<'a>(pub Option<&'a Completions>);

impl UdsObserver<'_> {
    fn label(&self, event: &Observed<CanFrame>) -> Option<Label> {
        let hint = names::name(&event.value);
        let Some(completions) = self.0 else {
            return hint;
        };
        let known = completions.routed()
            || (physical(event) && matches!(hint, Some(Label::Consecutive(_))));
        if known {
            completions.get(event).or(hint)
        } else {
            hint
        }
    }
}

impl<'a> Observer<'a> for UdsObserver<'_> {
    fn info(&self) -> Info<'a> {
        Info {
            id: Uds::MANIFEST.id,
            title: "UDS and ISO-TP",
            description: "Diagnostic requests and answers on the usual diagnostic IDs and on \
                          configured routes.",
        }
    }

    fn observe(&self, event: &Observed<CanFrame>) -> Option<Meaning<'a>> {
        let label = self.label(event)?;
        let (role, status) = match label {
            Label::Flow(_) | Label::Consecutive(_) => (Role::Transport, Status::Neutral),
            Label::Service { response: true, .. } => (Role::Response, Status::Good),
            Label::Service { .. } => (Role::Request, Status::Neutral),
            Label::Negative(_, RESPONSE_PENDING) => (Role::Response, Status::Caution),
            Label::Negative(..) => (Role::Response, Status::Bad),
        };
        Some(Meaning {
            name: Name::format(format_args!("{label}")),
            role,
            status,
        })
    }

    fn detail(&self, event: &Observed<CanFrame>, defined: bool) -> Option<String> {
        let completions = self.0.filter(|_| !defined)?;
        (physical(event) || completions.routed())
            .then(|| completions.exchange(event))
            .flatten()
            .map(|exchange| summary(&exchange))
    }
}

fn physical(event: &Observed<CanFrame>) -> bool {
    let id = event.value.id();
    !id.is_extended() && (0x7e0..=0x7ef).contains(&id.raw())
}

/// One line on an exchange: ECU, result, value and timing.
#[must_use]
pub fn summary(exchange: &Exchange) -> String {
    let mut text = format!(
        "ECU 0x{:X} · {}",
        exchange.route.response.raw(),
        exchange.result
    );
    if let Some(value) = &exchange.value {
        text.push_str(" · ");
        text.push_str(value);
    }
    text.push_str(&format!(
        " · {} · {} pending",
        duration(exchange.elapsed_ns),
        exchange.pending
    ));
    text
}

/// Milliseconds of a measured duration.
#[must_use]
pub fn duration(ns: Option<u64>) -> String {
    ns.map_or_else(
        || "Unavailable".into(),
        |ns| format!("{:.3} ms", ns as f64 / 1e6),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{observer::MAX_FORMATTED_NAME, uds::codec::sid};

    /// The longest texts must reach the Trace uncut.
    #[test]
    fn every_label_fits_a_name() {
        for service in [
            sid::SESSION_CONTROL,
            sid::ECU_RESET,
            sid::CLEAR_DTC,
            sid::READ_DTC,
            sid::READ_DID,
            sid::WRITE_DID,
            sid::SECURITY_ACCESS,
            sid::ROUTINE_CONTROL,
            sid::TESTER_PRESENT,
        ] {
            for code in 0..=u8::MAX {
                let answer = [0x7f, service, code];
                if let Some(label) = names::payload(&answer, true, names::Stage::Single) {
                    let text = label.to_string();
                    assert!(text.len() <= MAX_FORMATTED_NAME, "{text}");
                }
            }
        }
        let long = Label::Service {
            name: "ClearDiagnosticInformation",
            response: true,
            stage: names::Stage::Complete,
            did: Some(0xffff),
        };
        assert!(long.to_string().len() <= MAX_FORMATTED_NAME);
    }
}
