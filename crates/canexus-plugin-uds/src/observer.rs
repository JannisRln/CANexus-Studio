//! UDS and ISO-TP frames for the Trace, through the same contract as every
//! other protocol.
use crate::{
    capture::Completions,
    names::{self, Label},
    Exchange, Route, Uds,
};
use canexus_core::{
    can::CanFrame,
    event::Observed,
    observer::{Info, Meaning, Name, Observer, Role, Status, Symbol},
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
            symbol: symbol(label),
        })
    }

    fn detail(&self, event: &Observed<CanFrame>) -> Option<String> {
        let completions = self.0?;
        let id = event.value.id();
        let everyone =
            Route::all_ecus(event.channel, id.is_extended()).is_some_and(|all| all.request == id);
        (physical(event) || everyone || completions.routed())
            .then(|| completions.exchange(event))
            .flatten()
            // Each ECU that answered shows its own on the frames it sent.
            .filter(|exchange| !everyone || exchange.route.is_functional())
            .map(|exchange| summary(&exchange))
    }
}

/// Services that are easier to find by a symbol of their own.
fn symbol(label: Label) -> Option<Symbol> {
    let (Label::Service { name, .. } | Label::Negative(name, _)) = label else {
        return None;
    };
    match name {
        "SecurityAccess" | "Authentication" => Some(Symbol::Key),
        "RequestDownload"
        | "RequestUpload"
        | "TransferData"
        | "RequestTransferExit"
        | "RequestFileTransfer"
        | "ReadMemoryByAddress"
        | "WriteMemoryByAddress" => Some(Symbol::Memory),
        "TesterPresent" => Some(Symbol::Pulse),
        "ECUReset" => Some(Symbol::Power),
        _ => None,
    }
}

fn physical(event: &Observed<CanFrame>) -> bool {
    Route::usual(event.channel, event.value.id()).is_some()
}

/// Who a request went to: one ECU by the identifier it answers on, or all.
#[must_use]
pub fn ecu(route: Route) -> String {
    if route.is_functional() {
        "All ECUs".into()
    } else {
        format!("ECU 0x{:X}", route.response.raw())
    }
}

/// One line on an exchange: ECU, result, value and timing.
#[must_use]
pub fn summary(exchange: &Exchange) -> String {
    let mut text = match exchange.result {
        Some(result) => format!("{} · {result}", ecu(exchange.route)),
        None if exchange.pending == 0 => return format!("{} · No answer", ecu(exchange.route)),
        None => {
            return format!(
                "{} · No final answer · {} pending",
                ecu(exchange.route),
                exchange.pending
            )
        }
    };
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
        for service in 0..=u8::MAX {
            for code in 0..=u8::MAX {
                let answer = [0x7f, service, code];
                if let Some(label) = names::payload(&answer, true, names::Stage::Single) {
                    let text = label.to_string();
                    assert!(text.len() <= MAX_FORMATTED_NAME, "{text}");
                }
            }
        }
        let long = Label::Service {
            name: "DynamicallyDefineDataIdentifier",
            response: true,
            stage: names::Stage::Complete,
            did: Some(0xffff),
            about: None,
        };
        assert!(long.to_string().len() <= MAX_FORMATTED_NAME);
        for service in 0..=u8::MAX {
            for sub in 0..=u8::MAX {
                let message = [&[service, sub, 0x88][..], &[0xff; 17]].concat();
                for response in [false, true] {
                    if let Some(label) = names::payload(&message, response, names::Stage::Complete)
                    {
                        let text = label.to_string();
                        assert!(text.len() <= MAX_FORMATTED_NAME, "{text}");
                    }
                }
            }
        }
    }

    #[test]
    fn some_services_have_their_own_symbol() {
        let of = |payload: &[u8], response| {
            symbol(names::payload(payload, response, names::Stage::Single).unwrap())
        };
        for (service, params, expected) in [
            (sid::SECURITY_ACCESS, &[1][..], Some(Symbol::Key)),
            (sid::TESTER_PRESENT, &[0], Some(Symbol::Pulse)),
            (sid::ECU_RESET, &[1], Some(Symbol::Power)),
            (sid::TRANSFER_DATA, &[1], Some(Symbol::Memory)),
            (sid::SESSION_CONTROL, &[3], None),
        ] {
            let message = |first| [&[first], params].concat();
            assert_eq!(of(&message(service), false), expected);
            assert_eq!(of(&message(service + 0x40), true), expected);
            assert_eq!(of(&[0x7f, service, 0x31], true), expected);
        }
    }
}
