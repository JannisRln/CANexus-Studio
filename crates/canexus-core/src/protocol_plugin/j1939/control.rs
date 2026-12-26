//! Meaning of single control and diagnostic parameter groups.
//!
//! Interpretation is stateless: it reads one frame or one reassembled payload
//! and never relates a request to its answer. Reserved and unknown codes stay
//! numbers. A payload that breaks the format is an error, not a guess.

use super::{
    diagnostic_list, name_bytes, read_pgn, request_pgn, Dm1, Dtc, Error, Name, Pgn, ADDRESS_CLAIM,
    DM1, DM2, REQUEST, TP_CM, TP_DT,
};

const ACKNOWLEDGEMENT: u32 = 0xe800;
const DM22: u32 = 0xc300;
const COMMANDED_ADDRESS: u32 = 0xfed8;
const NO_ADDRESS: u8 = 0xff;

impl Pgn {
    /// Common name of a parameter group that J1939 itself defines for control,
    /// diagnostics or identification, or that is usually sent on request only.
    /// Other application groups need a DBC.
    pub const fn standard_name(self) -> Option<&'static str> {
        Some(match self.0 {
            ACKNOWLEDGEMENT => "Acknowledgement",
            REQUEST => "PGN request",
            TP_DT => "TP.DT",
            TP_CM => "TP.CM",
            ADDRESS_CLAIM => "Address claimed",
            COMMANDED_ADDRESS => "Commanded address",
            DM1 => "DM1 active faults",
            DM2 => "DM2 previous faults",
            0xfecc => "DM3 clear previous faults",
            0xfed3 => "DM11 clear active faults",
            DM22 => "DM22 clear single fault",
            0xfece => "DM5 diagnostic readiness",
            0xfecf => "DM6 pending faults",
            0xfed4 => "DM12 emission-related faults",
            0xfdc5 => "ECU identification",
            0xfeda => "Software identification",
            0xfeeb => "Component identification",
            0xfeec => "Vehicle identification",
            0xfee0 => "Vehicle distance",
            0xfee5 => "Engine hours",
            0xfee6 => "Time and date",
            0xfee9 => "Fuel consumption",
            _ => return None,
        })
    }
}

/// Answer to a request, a command or a DM22 operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    Positive,
    Negative,
    /// The security of the ECU does not allow it now.
    AccessDenied,
    /// The ECU is busy.
    CannotRespond,
}

/// List that a DM22 frame refers to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FaultList {
    Active,
    PreviouslyActive,
}

/// Decoded control or diagnostic parameter group.
#[derive(Debug, Eq, PartialEq)]
pub enum Control<'a> {
    /// Asks the destination to send a group. Requests for DM3 and DM11 clear
    /// faults; seeing one does not mean that anything was cleared.
    Request(Pgn),
    Acknowledgement {
        answer: Answer,
        pgn: Pgn,
        /// Sender of the acknowledged request; `None` if not reported.
        requester: Option<u8>,
    },
    AddressClaimed(Name),
    /// Claim from the null address: the ECU has no address.
    CannotClaim(Name),
    /// The ECU with this NAME is told to use the address.
    CommandedAddress {
        name: Name,
        address: u8,
    },
    ActiveFaults(Dm1<'a>),
    PreviousFaults(Dm1<'a>),
    /// Request to clear one fault.
    ClearFault {
        list: FaultList,
        fault: Dtc,
    },
    /// Answer to [`ClearFault`](Self::ClearFault). `reason` is the reported
    /// code of a negative answer.
    ClearFaultAnswer {
        list: FaultList,
        fault: Dtc,
        reason: Option<u8>,
    },
    /// Start of a broadcast (BAM) or directed (RTS) transfer.
    Announcement {
        directed: bool,
        pgn: Pgn,
        length: u16,
        packets: u8,
    },
    /// Permission to send `packets` packets starting at `next`; no packets
    /// mean that the sender has to wait.
    ClearToSend {
        pgn: Pgn,
        packets: u8,
        next: u8,
    },
    EndOfMessage {
        pgn: Pgn,
        length: u16,
        packets: u8,
    },
    Abort {
        pgn: Pgn,
        reason: u8,
    },
    /// Data packet with its number.
    Data(u8),
}

/// Decodes a control or diagnostic group sent by `source`. `reassembled` tells a payload of the
/// transport protocol from the data of a single frame. `None` for every other
/// group, including those that only have a [standard name](Pgn::standard_name).
pub fn interpret(
    pgn: Pgn,
    source: u8,
    payload: &[u8],
    reassembled: bool,
) -> Option<Result<Control<'_>, Error>> {
    Some(match pgn.raw() {
        REQUEST => request_pgn(payload).map(Control::Request),
        ACKNOWLEDGEMENT => acknowledgement(payload),
        ADDRESS_CLAIM => name_bytes(payload).map(|name| match source {
            254 => Control::CannotClaim(name),
            _ => Control::AddressClaimed(name),
        }),
        COMMANDED_ADDRESS => commanded_address(payload),
        DM1 => diagnostic_list(payload, !reassembled).map(Control::ActiveFaults),
        DM2 => diagnostic_list(payload, !reassembled).map(Control::PreviousFaults),
        DM22 => clear_fault(payload),
        TP_CM => connection(payload),
        TP_DT => match payload {
            [packet, ..] if *packet != 0 && payload.len() == 8 => Ok(Control::Data(*packet)),
            _ => Err(Error::InvalidTransport),
        },
        _ => return None,
    })
}

fn eight(payload: &[u8]) -> Result<&[u8; 8], Error> {
    payload.try_into().map_err(|_| Error::InvalidPayload)
}

fn acknowledgement(payload: &[u8]) -> Result<Control<'static>, Error> {
    let data = eight(payload)?;
    Ok(Control::Acknowledgement {
        answer: match data[0] {
            0 => Answer::Positive,
            1 => Answer::Negative,
            2 => Answer::AccessDenied,
            3 => Answer::CannotRespond,
            _ => return Err(Error::InvalidControl),
        },
        pgn: read_pgn(&data[5..])?,
        requester: (data[4] != NO_ADDRESS).then_some(data[4]),
    })
}

fn commanded_address(payload: &[u8]) -> Result<Control<'static>, Error> {
    let (name, address) = payload.split_at_checked(8).ok_or(Error::InvalidPayload)?;
    let [address] = *address else {
        return Err(Error::InvalidPayload);
    };
    Ok(Control::CommandedAddress {
        name: name_bytes(name)?,
        address,
    })
}

fn clear_fault(payload: &[u8]) -> Result<Control<'static>, Error> {
    let data = eight(payload)?;
    let list = match data[0] >> 4 {
        0 => FaultList::PreviouslyActive,
        1 => FaultList::Active,
        _ => return Err(Error::InvalidControl),
    };
    // DM22 carries no occurrence count.
    let fault = Dtc {
        occurrence_count: None,
        ..Dtc::decode([data[5], data[6], data[7], 0])
    };
    match data[0] & 0x0f {
        1 => Ok(Control::ClearFault { list, fault }),
        2 => Ok(Control::ClearFaultAnswer {
            list,
            fault,
            reason: None,
        }),
        3 => Ok(Control::ClearFaultAnswer {
            list,
            fault,
            reason: Some(data[1]),
        }),
        _ => Err(Error::InvalidControl),
    }
}

fn connection(payload: &[u8]) -> Result<Control<'static>, Error> {
    let data = eight(payload).map_err(|_| Error::InvalidTransport)?;
    let pgn = read_pgn(&data[5..])?;
    let length = u16::from_le_bytes([data[1], data[2]]);
    Ok(match data[0] {
        command @ (0x10 | 0x20) => Control::Announcement {
            directed: command == 0x10,
            pgn,
            length,
            packets: data[3],
        },
        0x11 => Control::ClearToSend {
            pgn,
            packets: data[1],
            next: data[2],
        },
        0x13 => Control::EndOfMessage {
            pgn,
            length,
            packets: data[3],
        },
        0xff => Control::Abort {
            pgn,
            reason: data[1],
        },
        _ => return Err(Error::UnsupportedTransport),
    })
}
