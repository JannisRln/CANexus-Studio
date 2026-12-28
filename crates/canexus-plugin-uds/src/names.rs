//! Passive hints for conventional diagnostic IDs. A trace page may be
//! filtered or sorted, so never associate adjacent rows with a transfer.
use canexus_core::{
    can::CanFrame,
    uds::codec::{parse_negative, sid, Nrc},
};
use canexus_plugin_isotp::{decode, Addressing, FlowStatus, Pci};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Stage {
    Single,
    Start,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Label {
    Service {
        name: &'static str,
        response: bool,
        stage: Stage,
        did: Option<u16>,
    },
    Negative(&'static str, u8),
    Consecutive(u8),
    Flow(&'static str),
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Service {
                name,
                response,
                stage,
                did,
            } => {
                let role = if response { "response" } else { "request" };
                write!(f, "UDS {name} {role}")?;
                if let Some(id) = did {
                    write!(f, " DID 0x{id:04X}")?;
                }
                if stage == Stage::Start {
                    f.write_str(" (ISO-TP FF)")?;
                }
                if stage == Stage::Complete {
                    f.write_str(" (ISO-TP complete)")?;
                }
                Ok(())
            }
            Self::Negative(name, code) => {
                write!(f, "UDS {name} NRC 0x{code:02X} {:?}", Nrc::from_code(code))
            }
            Self::Consecutive(sn) => write!(f, "ISO-TP CF #{sn}"),
            Self::Flow(status) => write!(f, "ISO-TP FC {status}"),
        }
    }
}

fn service(id: u8) -> Option<&'static str> {
    Some(match id {
        sid::SESSION_CONTROL => "DiagnosticSessionControl",
        sid::ECU_RESET => "ECUReset",
        sid::CLEAR_DTC => "ClearDiagnosticInformation",
        sid::READ_DTC => "ReadDTCInformation",
        sid::READ_DID => "ReadDataByIdentifier",
        sid::WRITE_DID => "WriteDataByIdentifier",
        sid::SECURITY_ACCESS => "SecurityAccess",
        sid::ROUTINE_CONTROL => "RoutineControl",
        sid::TESTER_PRESENT => "TesterPresent",
        sid::READ_MEMORY => "ReadMemoryByAddress",
        sid::READ_SCALING => "ReadScalingDataByIdentifier",
        sid::COMMUNICATION_CONTROL => "CommunicationControl",
        sid::AUTHENTICATION => "Authentication",
        sid::READ_PERIODIC => "ReadDataByPeriodicIdentifier",
        sid::DEFINE_DID => "DynamicallyDefineDataIdentifier",
        sid::IO_CONTROL => "InputOutputControlByIdentifier",
        sid::REQUEST_DOWNLOAD => "RequestDownload",
        sid::REQUEST_UPLOAD => "RequestUpload",
        sid::TRANSFER_DATA => "TransferData",
        sid::TRANSFER_EXIT => "RequestTransferExit",
        sid::FILE_TRANSFER => "RequestFileTransfer",
        sid::WRITE_MEMORY => "WriteMemoryByAddress",
        sid::SECURED_DATA => "SecuredDataTransmission",
        sid::DTC_SETTING => "ControlDTCSetting",
        sid::RESPONSE_ON_EVENT => "ResponseOnEvent",
        sid::LINK_CONTROL => "LinkControl",
        _ => return None,
    })
}

/// Fewest and most parameters after the service identifier (ISO 14229-1) of
/// the services without further checks in [`payload`].
fn parameters(id: u8, response: bool) -> Option<(usize, usize)> {
    const MANY: usize = usize::MAX;
    let (request, answer) = match id {
        sid::READ_MEMORY => ((3, MANY), (1, MANY)),
        sid::READ_SCALING => ((2, 2), (3, MANY)),
        sid::COMMUNICATION_CONTROL => ((2, 4), (1, 1)),
        sid::AUTHENTICATION => ((1, MANY), (2, MANY)),
        sid::READ_PERIODIC => ((1, MANY), (0, 0)),
        sid::DEFINE_DID => ((1, MANY), (1, 3)),
        sid::IO_CONTROL => ((3, MANY), (3, MANY)),
        sid::REQUEST_DOWNLOAD | sid::REQUEST_UPLOAD => ((4, MANY), (2, MANY)),
        sid::TRANSFER_DATA => ((1, MANY), (1, MANY)),
        sid::TRANSFER_EXIT => ((0, MANY), (0, MANY)),
        sid::FILE_TRANSFER => ((4, MANY), (1, MANY)),
        sid::WRITE_MEMORY => ((4, MANY), (3, MANY)),
        sid::SECURED_DATA => ((1, MANY), (1, MANY)),
        sid::DTC_SETTING => ((1, MANY), (1, 1)),
        sid::RESPONSE_ON_EVENT => ((2, MANY), (1, MANY)),
        sid::LINK_CONTROL => ((1, 4), (1, 1)),
        _ => return None,
    };
    Some(if response { answer } else { request })
}

/// Whether `request` asks for no answer if it succeeds.
pub(crate) fn suppressed(request: &[u8]) -> bool {
    let [service, sub, ..] = request else {
        return false;
    };
    let sub_function = matches!(
        *service,
        sid::SESSION_CONTROL
            | sid::ECU_RESET
            | sid::READ_DTC
            | sid::SECURITY_ACCESS
            | sid::COMMUNICATION_CONTROL
            | sid::AUTHENTICATION
            | sid::DEFINE_DID
            | sid::ROUTINE_CONTROL
            | sid::TESTER_PRESENT
            | sid::DTC_SETTING
            | sid::RESPONSE_ON_EVENT
            | sid::LINK_CONTROL
    );
    sub_function && sub & canexus_core::uds::codec::SUPPRESS_POSITIVE_RESPONSE != 0
}

/// What a positive answer repeats of `request` after its service identifier.
/// `None` if the request says too little to recognize its answer.
pub(crate) fn echo(request: &[u8]) -> Option<Vec<u8>> {
    Some(match request {
        [sid::READ_DID, hi, lo]
        | [sid::WRITE_DID | sid::READ_SCALING | sid::IO_CONTROL, hi, lo, ..] => vec![*hi, *lo],
        [sid::READ_DID, ..] => return None,
        [sid::ROUTINE_CONTROL, sub, a, b, ..] => vec![sub & 0x7f, *a, *b],
        [sid::CLEAR_DTC
        | sid::READ_MEMORY
        | sid::READ_PERIODIC
        | sid::REQUEST_DOWNLOAD
        | sid::REQUEST_UPLOAD
        | sid::TRANSFER_EXIT
        | sid::SECURED_DATA, ..] => vec![],
        // A counter, a mode and a format: no sub-functions, so all eight bits.
        [sid::TRANSFER_DATA | sid::FILE_TRANSFER | sid::WRITE_MEMORY, first, ..] => vec![*first],
        [_, sub, ..] => vec![sub & 0x7f],
        _ => return None,
    })
}

pub fn name(frame: &CanFrame) -> Option<Label> {
    // Capture direction is relative to the adapter. A passive sniffer
    // receives both sides as RX. Infer the role only from the wire ID.
    let response = match (frame.id().is_extended(), frame.id().raw()) {
        (false, 0x7df..=0x7e7) => false,
        (false, 0x7e8..=0x7ef) => true,
        (true, 0x18db33f1) => false,
        (true, id) if id & 0x1fffff00 == 0x18daf100 => true,
        (true, id) if id & 0x1fff00ff == 0x18da00f1 => false,
        _ => return None,
    };
    let pci = decode(frame, Addressing::Normal).ok()?;
    if matches!(frame.id().raw(), 0x7df | 0x18db33f1) && !matches!(pci, Pci::Single(_)) {
        return None;
    }
    let (bytes, first) = match pci {
        Pci::Single(data) => (data, false),
        Pci::First { data, .. } => (data, true),
        Pci::Consecutive { sequence, .. } => return Some(Label::Consecutive(sequence)),
        Pci::FlowControl(fc) => {
            return Some(Label::Flow(match fc.status {
                FlowStatus::ContinueToSend => "CTS",
                FlowStatus::Wait => "Wait",
                FlowStatus::Overflow => "Overflow",
            }))
        }
    };
    payload(
        bytes,
        response,
        if first { Stage::Start } else { Stage::Single },
    )
}

pub fn payload(bytes: &[u8], response: bool, stage: Stage) -> Option<Label> {
    let first = stage == Stage::Start;
    if response && !first {
        if let Some(result) = parse_negative(bytes) {
            let (id, nrc) = result.ok()?;
            return Some(Label::Negative(service(id)?, nrc.code()));
        }
    }
    let (&wire, params) = bytes.split_first()?;
    let id = if response {
        wire.checked_sub(sid::POSITIVE_OFFSET)?
    } else {
        wire
    };
    let name = service(id)?;
    if let Some((fewest, most)) = parameters(id, response) {
        // The first frame holds only a part of them.
        if !first && !(fewest..=most).contains(&params.len()) {
            return None;
        }
    }
    let did = match id {
        sid::WRITE_DID if response && params.len() != 2 => return None,
        sid::WRITE_DID if !response && params.len() < 3 => return None,
        sid::READ_DID if response && params.len() < 3 => return None,
        sid::READ_DID | sid::WRITE_DID => {
            if id == sid::READ_DID && !response && !first && !params.len().is_multiple_of(2) {
                return None;
            }
            Some(u16::from_be_bytes(params.get(..2)?.try_into().ok()?))
        }
        sid::CLEAR_DTC if response && params.is_empty() => None,
        sid::CLEAR_DTC if !response && matches!(params.len(), 3 | 4) => None,
        sid::CLEAR_DTC => return None,
        sid::ROUTINE_CONTROL if params.len() < 3 => return None,
        sid::TESTER_PRESENT if params.len() != 1 || params[0] & 0x7f != 0 => return None,
        sid::SESSION_CONTROL | sid::ECU_RESET if !response && params.len() != 1 => return None,
        sid::READ_SCALING | sid::IO_CONTROL => {
            Some(u16::from_be_bytes(params.get(..2)?.try_into().ok()?))
        }
        _ if parameters(id, response).is_some() => None,
        _ if params.is_empty() => return None,
        _ => None,
    };
    Some(Label::Service {
        name,
        response,
        stage,
        did,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::can::{CanFrameFlags, CanId};

    fn label(id: u16, data: &[u8]) -> Option<String> {
        let frame = CanFrame::new(
            CanId::standard(id).unwrap(),
            CanFrameFlags::CLASSIC,
            data.len() as u8,
            data,
        )
        .unwrap();
        name(&frame).map(|label| label.to_string())
    }

    #[test]
    fn functional_requests_and_suppressed_tester_present() {
        assert_eq!(
            label(0x7df, &[2, 0x3e, 0x80]).as_deref(),
            Some("UDS TesterPresent request")
        );
        assert_eq!(label(0x7df, &[0x21, 0x22]), None);
        assert_eq!(label(0x7e8, &[3, 0x62, 0xf1, 0x90]), None);
        assert_eq!(label(0x7e0, &[3, 0x2e, 0xf1, 0x90]), None);
        assert_eq!(
            label(0x7e8, &[1, 0x54]).as_deref(),
            Some("UDS ClearDiagnosticInformation response")
        );
    }

    #[test]
    fn padded_request_and_negative_reply() {
        assert_eq!(
            label(0x7e0, &[3, 0x22, 0xf1, 0x90, 0xaa, 0xaa, 0xaa, 0xaa]).as_deref(),
            Some("UDS ReadDataByIdentifier request DID 0xF190")
        );
        assert_eq!(
            label(0x7e8, &[3, 0x7f, 0x22, 0x78]).as_deref(),
            Some("UDS ReadDataByIdentifier NRC 0x78 ResponsePending")
        );
    }

    #[test]
    fn normal_fixed_fd_reply() {
        let frame = CanFrame::new(
            CanId::extended(0x18daf110).unwrap(),
            CanFrameFlags::FD,
            9,
            &[0, 8, 0x62, 0x12, 0x34, 1, 2, 3, 4, 5, 0, 0],
        )
        .unwrap();
        assert_eq!(
            name(&frame).unwrap().to_string(),
            "UDS ReadDataByIdentifier response DID 0x1234"
        );
    }

    #[test]
    fn fragments_do_not_claim_completion() {
        assert_eq!(
            label(0x7e8, &[0x10, 20, 0x62, 0xf1, 0x90, 1, 2, 3]).as_deref(),
            Some("UDS ReadDataByIdentifier response DID 0xF190 (ISO-TP FF)")
        );
        assert_eq!(
            label(0x7e8, &[0x21, 0x7f, 0x22, 0x78]).as_deref(),
            Some("ISO-TP CF #1")
        );
        assert_eq!(
            label(0x7e0, &[0x30, 0, 0]).as_deref(),
            Some("ISO-TP FC CTS")
        );
    }

    #[test]
    fn programming_and_control_services_are_named() {
        for (id, data, expected) in [
            (0x7e0, &[2, 0x85, 2][..], "UDS ControlDTCSetting request"),
            (0x7e8, &[2, 0xc5, 2], "UDS ControlDTCSetting response"),
            (0x7e0, &[3, 0x28, 3, 1], "UDS CommunicationControl request"),
            (
                0x7e0,
                &[0x10, 11, 0x34, 0, 0x44, 8, 0, 0],
                "UDS RequestDownload request (ISO-TP FF)",
            ),
            (
                0x7e8,
                &[4, 0x74, 0x20, 0x0f, 0xff],
                "UDS RequestDownload response",
            ),
            (0x7e8, &[2, 0x76, 1], "UDS TransferData response"),
            (0x7e0, &[1, 0x37], "UDS RequestTransferExit request"),
            (0x7e8, &[1, 0x77], "UDS RequestTransferExit response"),
            (
                0x7e0,
                &[5, 0x2f, 0xd0, 1, 3, 1],
                "UDS InputOutputControlByIdentifier request DID 0xD001",
            ),
            (
                0x7e8,
                &[3, 0x7f, 0x36, 0x73],
                "UDS TransferData NRC 0x73 WrongBlockSequenceCounter",
            ),
        ] {
            assert_eq!(label(id, data).as_deref(), Some(expected));
        }
        // Too short, too long, or the wrong direction.
        for (id, data) in [
            (0x7e0, &[2, 0x34, 0][..]),
            (0x7e0, &[2, 0x28, 3]),
            (0x7e8, &[3, 0xc5, 2, 0]),
            (0x7e8, &[1, 0x76]),
            (0x7e8, &[2, 0x36, 1]),
        ] {
            assert_eq!(label(id, data), None, "{data:02x?}");
        }
    }

    #[test]
    fn reject_unrelated_wrong_role_or_truncated_frames() {
        for id in [0x123, 0x7e8] {
            assert_eq!(label(id, &[3, 0x22, 0xf1, 0x90]), None);
        }
        assert_eq!(label(0x7e8, &[2, 0x7f, 0x22]), None);
        assert_eq!(label(0x7e0, &[3, 0x22, 0xf1]), None);
        assert_eq!(label(0x7e0, &[2, 0x22, 0xf1]), None);
    }
}
