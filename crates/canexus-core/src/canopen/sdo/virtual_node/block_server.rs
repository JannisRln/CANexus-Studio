//! Optional block SDO state for the deterministic virtual node.

use super::{
    Access, Error, Node, Object, COMMAND, MEMORY, READ_DENIED, SIZE, TIMEOUT, WRITE_DENIED,
};
use crate::{
    can::CanFrame,
    canopen::sdo::{
        block::{
            decode_control, decode_segment, BlockSize, Control, Error as BlockError, Received,
            Receiver, Sender,
        },
        Side,
    },
};
use std::time::Duration;

/// Explicit block protocol options. A separate bounded receiver is allocated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Options {
    /// Download receive window, up to 127 seven-byte segments.
    pub block_size: BlockSize,
    /// Support optional negotiated CRC.
    pub crc: bool,
    /// Total partial sub-block retry limit.
    pub max_retries: u32,
}

#[derive(Clone, Copy)]
enum Step {
    DownloadData,
    DownloadEnd,
    UploadStart,
    UploadData,
    UploadAck,
    UploadEnd,
    UploadEndAck,
}

#[derive(Clone, Copy)]
struct Active {
    entry: usize,
    step: Step,
    last: Duration,
}

pub(super) struct Server {
    options: Options,
    receiver: Receiver,
    sender: Option<Sender>,
    active: Option<Active>,
}

impl Server {
    pub(super) fn new(capacity: usize, options: Options) -> Result<Self, Error> {
        Ok(Self {
            options,
            receiver: Receiver::new(capacity).map_err(|error| match error {
                BlockError::Allocation => Error::AllocationFailed,
                _ => Error::CapacityExceeded,
            })?,
            sender: None,
            active: None,
        })
    }

    pub(super) fn active(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn reset(&mut self) {
        self.active = None;
        self.sender = None;
        self.receiver.reset();
    }

    fn send(node: &Node, control: Control) -> Result<Option<CanFrame>, Error> {
        control
            .encode(node.id(), Side::Server)
            .map(Some)
            .map_err(|_| Error::Encode)
    }

    fn abort(&mut self, node: &Node, object: Object, code: u32) -> Result<Option<CanFrame>, Error> {
        self.reset();
        Self::send(node, Control::Abort(object, code))
    }

    fn protocol_error(
        &mut self,
        node: &Node,
        object: Object,
        error: BlockError,
    ) -> Result<Option<CanFrame>, Error> {
        let code = match error {
            BlockError::InvalidBlockSize(_) => 0x0504_0002,
            BlockError::Sequence(_) => 0x0504_0003,
            BlockError::Crc { .. } | BlockError::UnexpectedCrc => 0x0504_0004,
            BlockError::Capacity | BlockError::Allocation => MEMORY,
            BlockError::Padding(_) | BlockError::Size => SIZE,
            BlockError::RetryLimit => TIMEOUT,
            _ => COMMAND,
        };
        self.abort(node, object, code)
    }

    fn advance(&mut self, entry: usize, step: Step, now: Duration) {
        self.active = Some(Active {
            entry,
            step,
            last: now,
        });
    }

    fn download_ack(
        &mut self,
        node: &Node,
        active: Active,
        now: Duration,
    ) -> Result<Option<CanFrame>, Error> {
        let object = node.entries[active.entry].object;
        let result = self
            .receiver
            .prepare_ack(self.options.block_size)
            .and_then(|ack| {
                self.receiver.confirm_ack(ack)?;
                Ok(ack)
            });
        let ack = match result {
            Ok(ack) => ack,
            Err(error) => return self.protocol_error(node, object, error),
        };
        let next = if self.receiver.waiting_end() {
            Step::DownloadEnd
        } else {
            Step::DownloadData
        };
        self.advance(active.entry, next, now);
        Self::send(node, Control::Ack(ack))
    }

    fn initiate(
        &mut self,
        node: &mut Node,
        control: Control,
        now: Duration,
    ) -> Result<Option<CanFrame>, Error> {
        match control {
            Control::DownloadRequest { object, size, crc } => {
                let entry = match node.find(object) {
                    Ok(entry) => entry,
                    Err(code) => return self.abort(node, object, code),
                };
                if node.entries[entry].access == Access::ReadOnly {
                    return self.abort(node, object, WRITE_DENIED);
                }
                if let Some(code) =
                    size.and_then(|len| node.entries[entry].size_error(len as usize))
                {
                    return self.abort(node, object, code);
                }
                let crc = crc && self.options.crc;
                if let Err(error) = self.receiver.start(
                    self.options.block_size,
                    size,
                    crc,
                    self.options.max_retries,
                ) {
                    return self.protocol_error(node, object, error);
                }
                self.advance(entry, Step::DownloadData, now);
                Self::send(
                    node,
                    Control::DownloadResponse {
                        object,
                        block_size: self.options.block_size,
                        crc,
                    },
                )
            }
            Control::UploadRequest {
                object,
                block_size,
                crc,
                ..
            } => {
                let entry = match node.find(object) {
                    Ok(entry) => entry,
                    Err(code) => return self.abort(node, object, code),
                };
                if node.entries[entry].access == Access::WriteOnly {
                    return self.abort(node, object, READ_DENIED);
                }
                let bytes = &node.entries[entry].value;
                let crc = crc && self.options.crc;
                let sender = match Sender::new(
                    bytes,
                    node.config.max_transfer,
                    block_size,
                    crc,
                    self.options.max_retries,
                ) {
                    Ok(sender) => sender,
                    Err(error) => return self.protocol_error(node, object, error),
                };
                self.sender = Some(sender);
                self.advance(entry, Step::UploadStart, now);
                Self::send(
                    node,
                    Control::UploadResponse {
                        object,
                        size: Some(bytes.len() as u32),
                        crc,
                    },
                )
            }
            Control::Abort(_, _) => Ok(None),
            _ => self.abort(
                node,
                Object {
                    index: 0,
                    subindex: 0,
                },
                COMMAND,
            ),
        }
    }

    pub(super) fn receive(
        &mut self,
        node: &mut Node,
        frame: &CanFrame,
        now: Duration,
    ) -> Result<Option<CanFrame>, Error> {
        let Some(active) = self.active else {
            return match decode_control(frame) {
                Ok(Some((_, _, control))) => self.initiate(node, control, now),
                Ok(None) => Ok(None),
                Err(error) => self.protocol_error(
                    node,
                    Object {
                        index: 0,
                        subindex: 0,
                    },
                    error,
                ),
            };
        };
        let object = node.entries[active.entry].object;
        if now - active.last >= node.config.sdo_timeout {
            return if matches!(active.step, Step::DownloadData) {
                self.download_ack(node, active, now)
            } else {
                self.abort(node, object, TIMEOUT)
            };
        }
        if matches!(active.step, Step::DownloadData) && frame.data().first() != Some(&0x80) {
            let segment = match decode_segment(frame) {
                Ok(Some((_, _, segment))) => segment,
                Ok(None) => return Ok(None),
                Err(error) => return self.protocol_error(node, object, error),
            };
            return match self.receiver.push(segment) {
                Ok(Received::Boundary) => self.download_ack(node, active, now),
                Ok(_) => {
                    self.advance(active.entry, Step::DownloadData, now);
                    Ok(None)
                }
                Err(error) => self.protocol_error(node, object, error),
            };
        }
        let control = match decode_control(frame) {
            Ok(Some((_, _, control))) => control,
            Ok(None) => return Ok(None),
            Err(error) => return self.protocol_error(node, object, error),
        };
        if let Control::Abort(address, _) = control {
            if address == object {
                self.reset();
            }
            return Ok(None);
        }
        match (active.step, control) {
            (Step::DownloadEnd, Control::End(end)) => {
                if let Err(error) = self.receiver.finish(end) {
                    return self.protocol_error(node, object, error);
                }
                let data = self.receiver.completed().ok_or(Error::Encode)?;
                let stored = &mut node.entries[active.entry];
                if let Some(code) = stored.size_error(data.len()) {
                    return self.abort(node, object, code);
                }
                stored.value.clear();
                stored.value.extend_from_slice(data);
                self.reset();
                Self::send(node, Control::EndAck)
            }
            (Step::UploadStart, Control::UploadStart) => {
                self.advance(active.entry, Step::UploadData, now);
                Ok(None)
            }
            (Step::UploadAck, Control::Ack(ack)) => {
                let sender = self.sender.as_mut().ok_or(Error::Encode)?;
                if let Err(error) = sender.acknowledge(ack) {
                    return self.protocol_error(node, object, error);
                }
                let step = if sender.end().is_some() {
                    Step::UploadEnd
                } else {
                    Step::UploadData
                };
                self.advance(active.entry, step, now);
                Ok(None)
            }
            (Step::UploadEndAck, Control::EndAck) => {
                self.reset();
                Ok(None)
            }
            _ => self.abort(node, object, COMMAND),
        }
    }

    pub(super) fn poll(&mut self, node: &Node, now: Duration) -> Result<Option<CanFrame>, Error> {
        let Some(active) = self.active else {
            return Ok(None);
        };
        let object = node.entries[active.entry].object;
        if now - active.last >= node.config.sdo_timeout {
            return if matches!(active.step, Step::DownloadData) {
                self.download_ack(node, active, now)
            } else {
                self.abort(node, object, TIMEOUT)
            };
        }
        match active.step {
            Step::UploadData => {
                let sender = self.sender.as_mut().ok_or(Error::Encode)?;
                let segment = match sender.propose(&node.entries[active.entry].value) {
                    Ok(Some(segment)) => segment,
                    Ok(None) => return Ok(None),
                    Err(error) => return self.protocol_error(node, object, error),
                };
                let frame = segment
                    .encode(node.id(), Side::Server)
                    .map_err(|_| Error::Encode)?;
                if let Err(error) = sender.confirm(segment.sequence) {
                    return self.protocol_error(node, object, error);
                }
                let step = if sender.waiting_ack() {
                    Step::UploadAck
                } else {
                    Step::UploadData
                };
                self.advance(active.entry, step, now);
                Ok(Some(frame))
            }
            Step::UploadEnd => {
                let end = self
                    .sender
                    .as_ref()
                    .and_then(Sender::end)
                    .ok_or(Error::Encode)?;
                self.advance(active.entry, Step::UploadEndAck, now);
                Self::send(node, Control::End(end))
            }
            _ => Ok(None),
        }
    }
}
