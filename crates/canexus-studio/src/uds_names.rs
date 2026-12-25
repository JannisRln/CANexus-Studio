//! Passive hints for conventional diagnostic IDs. A trace page may be
//! filtered or sorted, so never associate adjacent rows with a transfer.
use canexus_core::{
    can::CanFrame,
    uds::codec::{parse_negative, sid, Nrc},
};
use canexus_plugin_isotp::{decode, Addressing, FlowStatus, Pci};
use std::fmt;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Stage {
    Single,
    Start,
    Complete,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Label {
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
        _ => return None,
    })
}

pub(crate) fn name(frame: &CanFrame) -> Option<Label> {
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

pub(crate) fn payload(bytes: &[u8], response: bool, stage: Stage) -> Option<Label> {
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
    fn reject_unrelated_wrong_role_or_truncated_frames() {
        for id in [0x123, 0x7e8] {
            assert_eq!(label(id, &[3, 0x22, 0xf1, 0x90]), None);
        }
        assert_eq!(label(0x7e8, &[2, 0x7f, 0x22]), None);
        assert_eq!(label(0x7e0, &[3, 0x22, 0xf1]), None);
        assert_eq!(label(0x7e0, &[2, 0x22, 0xf1]), None);
    }
}
