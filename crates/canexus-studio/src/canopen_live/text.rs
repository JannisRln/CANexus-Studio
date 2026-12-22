//! Operator wording for CANopen observations; never Rust debug output.

use canexus_plugin_canopen::canopen::{sdo, Heartbeat, NmtCommand, NmtTarget};

pub(crate) const fn heartbeat(state: Heartbeat) -> &'static str {
    match state {
        Heartbeat::BootUp => "Boot-up",
        Heartbeat::Stopped => "Stopped",
        Heartbeat::Operational => "Operational",
        Heartbeat::PreOperational => "Pre-operational",
    }
}

pub(crate) const fn command(command: NmtCommand) -> &'static str {
    match command {
        NmtCommand::Start => "Start",
        NmtCommand::Stop => "Stop",
        NmtCommand::EnterPreOperational => "Enter pre-operational",
        NmtCommand::ResetNode => "Reset node",
        NmtCommand::ResetCommunication => "Reset communication",
    }
}

pub(crate) fn target(target: NmtTarget) -> String {
    match target {
        NmtTarget::All => "All nodes".into(),
        NmtTarget::Node(node) => format!("Node {}", node.get()),
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn object(object: sdo::Object) -> String {
    format!("{:04X}:{:02X}", object.index, object.subindex)
}

fn mode(mode: sdo::Mode) -> String {
    match mode {
        sdo::Mode::Expedited { bytes, size } => match size {
            Some(size) => hex(&bytes[..usize::from(size).min(bytes.len())]),
            None => format!("{} (length not indicated)", hex(&bytes)),
        },
        sdo::Mode::Segmented(Some(size)) => format!("segmented, {size} bytes"),
        sdo::Mode::Segmented(None) => "segmented".into(),
    }
}

/// One SDO frame in client terms: upload is a read, download is a write.
pub(crate) fn sdo_message(message: sdo::Message) -> String {
    use sdo::Message;
    match message {
        Message::UploadRequest(o) => format!("Read request {}", object(o)),
        Message::DownloadRequest(o, m) => format!("Write request {} · {}", object(o), mode(m)),
        Message::UploadResponse(o, m) => format!("Read response {} · {}", object(o), mode(m)),
        Message::DownloadResponse(o) => format!("Write acknowledged {}", object(o)),
        Message::UploadSegmentRequest(_) => "Next read segment requested".into(),
        Message::DownloadSegmentResponse(_) => "Write segment acknowledged".into(),
        Message::Segment {
            last, bytes, size, ..
        } => format!(
            "{} · {}",
            if last { "Last segment" } else { "Segment" },
            hex(&bytes[..usize::from(size).min(bytes.len())])
        ),
        Message::Abort(o, code) => format!(
            "Abort {} · 0x{code:08X}: {}",
            object(o),
            sdo::abort_description(code).unwrap_or("Unknown abort code")
        ),
        Message::Unsupported(command) => {
            format!("Block or unsupported command 0x{command:02X}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdo_frames_read_as_operations_with_only_meaningful_bytes() {
        let object = sdo::Object {
            index: 0x1017,
            subindex: 0,
        };
        let expedited = |size| sdo::Mode::Expedited {
            bytes: [0xF4, 0x01, 0xAA, 0xBB],
            size,
        };
        assert_eq!(
            sdo_message(sdo::Message::UploadResponse(object, expedited(Some(2)))),
            "Read response 1017:00 · F4 01"
        );
        assert_eq!(
            sdo_message(sdo::Message::DownloadRequest(object, expedited(None))),
            "Write request 1017:00 · F4 01 AA BB (length not indicated)"
        );
        assert_eq!(
            sdo_message(sdo::Message::Abort(object, 0x0609_0011)),
            "Abort 1017:00 · 0x06090011: Subindex does not exist"
        );
    }
}
