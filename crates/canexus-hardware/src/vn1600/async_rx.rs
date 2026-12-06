//! Bounded reusable asynchronous bulk receive queue; no raw USB pointers.

use std::{
    ops::Deref,
    time::{Duration, Instant},
};

use super::bench::{AsyncError, DrainReport, TransportError};

pub(super) const DEPTH: usize = 4;
pub(super) const TRANSFER_BYTES: usize = 16 * 1024;
pub(super) const WAIT: Duration = Duration::from_millis(50);
pub(super) const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) struct Completion<B> {
    pub buffer: B,
    pub status: Result<(), AsyncError>,
}

pub(super) trait Queue {
    type Buffer: Deref<Target = [u8]>;

    fn pending(&self) -> usize;
    fn allocate(&self, size: usize) -> Self::Buffer;
    fn submit(&mut self, buffer: Self::Buffer);
    fn wait(&mut self, timeout: Duration) -> Option<Completion<Self::Buffer>>;
    fn cancel(&mut self);
    fn reset(buffer: &mut Self::Buffer);
}

pub(super) struct Stream<Q: Queue> {
    queue: Q,
    active: bool,
    report: DrainReport,
}

impl<Q: Queue> Stream<Q> {
    pub fn new(queue: Q) -> Self {
        Self {
            queue,
            active: false,
            report: DrainReport::default(),
        }
    }

    pub fn begin(&mut self) -> Result<(), TransportError> {
        if self.active || self.queue.pending() != 0 {
            return Err(TransportError::Async(AsyncError::PendingTransfer));
        }
        self.active = true;
        for _ in 0..DEPTH {
            self.queue.submit(self.queue.allocate(TRANSFER_BYTES));
        }
        Ok(())
    }

    fn discarded(&mut self, bytes: usize, failed: bool) {
        self.report.discarded_bytes = self.report.discarded_bytes.saturating_add(bytes as u64);
        self.report.failed_completions = self
            .report
            .failed_completions
            .saturating_add(u64::from(failed));
    }

    pub fn read(&mut self, output: &mut [u8]) -> Result<usize, TransportError> {
        if !self.active {
            if self.queue.pending() != 0 {
                return Err(TransportError::Async(AsyncError::PendingTransfer));
            }
            // One bounded readiness read during initialization, before streaming.
            self.queue.submit(self.queue.allocate(output.len()));
            let completion = match self.queue.wait(WAIT) {
                Some(completion) => completion,
                None => {
                    self.queue.cancel();
                    self.queue
                        .wait(DRAIN_TIMEOUT)
                        .ok_or(TransportError::Async(AsyncError::UnreapedTransfer))?
                }
            };
            let count = completion.buffer.len();
            match completion.status {
                Ok(()) | Err(AsyncError::Cancelled) if count <= output.len() => {
                    output[..count].copy_from_slice(&completion.buffer);
                    return Ok(count);
                }
                Ok(()) | Err(AsyncError::Cancelled) => {
                    self.discarded(count, true);
                    return Err(TransportError::ShortTransfer);
                }
                Err(error) => {
                    self.discarded(count, true);
                    return Err(TransportError::Async(error));
                }
            }
        }

        if output.len() != TRANSFER_BYTES || self.queue.pending() == 0 {
            return Err(TransportError::ShortTransfer);
        }
        // A host wait timeout is not a USB transfer cancellation. Keep all
        // four requests pending and consume the oldest completion next time.
        let Some(mut completion) = self.queue.wait(WAIT) else {
            return Ok(0);
        };
        let count = completion.buffer.len();
        if let Err(error) = completion.status {
            self.discarded(count, true);
            return Err(TransportError::Async(error));
        }
        if count > output.len() {
            self.discarded(count, true);
            return Err(TransportError::ShortTransfer);
        }
        output[..count].copy_from_slice(&completion.buffer);
        Q::reset(&mut completion.buffer);
        self.queue.submit(completion.buffer);
        Ok(count)
    }

    /// Stop with a bounded wait. The endpoint owner will drop any remaining
    /// nusb transfers; their cancellation stays memory-safe in nusb.
    pub fn finish(&mut self) -> DrainReport {
        self.active = false;
        if self.queue.pending() != 0 {
            self.queue.cancel();
            let start = Instant::now();
            while self.queue.pending() != 0 {
                let remaining = DRAIN_TIMEOUT.saturating_sub(start.elapsed());
                if remaining.is_zero() {
                    break;
                }
                let Some(completion) = self.queue.wait(remaining) else {
                    break;
                };
                self.discarded(
                    completion.buffer.len(),
                    !matches!(completion.status, Ok(()) | Err(AsyncError::Cancelled)),
                );
            }
        }
        self.report.unreaped_transfers = self.queue.pending();
        self.report
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::VecDeque};

    use super::*;

    #[derive(Default)]
    struct Fake {
        pending: VecDeque<Vec<u8>>,
        replies: VecDeque<Option<Completion<Vec<u8>>>>,
        allocated: Cell<usize>,
        cancelled: usize,
        submitted: usize,
        stall_cancellation: bool,
    }

    impl Queue for Fake {
        type Buffer = Vec<u8>;

        fn pending(&self) -> usize {
            self.pending.len()
        }

        fn allocate(&self, size: usize) -> Self::Buffer {
            self.allocated.set(self.allocated.get() + 1);
            Vec::with_capacity(size)
        }

        fn submit(&mut self, buffer: Self::Buffer) {
            self.submitted += 1;
            self.pending.push_back(buffer);
        }

        fn wait(&mut self, _: Duration) -> Option<Completion<Self::Buffer>> {
            let completion = match self.replies.pop_front() {
                Some(reply) => reply?,
                None if self.cancelled > 0 && !self.stall_cancellation => Completion {
                    buffer: Vec::new(),
                    status: Err(AsyncError::Cancelled),
                },
                None => return None,
            };
            let mut original = self.pending.pop_front().unwrap();
            original.extend_from_slice(&completion.buffer);
            Some(Completion {
                buffer: original,
                status: completion.status,
            })
        }

        fn cancel(&mut self) {
            self.cancelled += 1;
        }

        fn reset(buffer: &mut Self::Buffer) {
            buffer.clear();
        }
    }

    fn ok(data: &[u8]) -> Option<Completion<Vec<u8>>> {
        Some(Completion {
            buffer: data.to_vec(),
            status: Ok(()),
        })
    }

    #[test]
    fn prequeues_reuses_and_does_not_cancel_on_wait_timeout() {
        let queue = Fake {
            replies: [None, ok(&[1, 2]), ok(&[3, 4])].into(),
            ..Fake::default()
        };
        let mut stream = Stream::new(queue);
        stream.begin().unwrap();
        assert_eq!(stream.queue.pending(), DEPTH);
        let mut output = [0; TRANSFER_BYTES];
        assert_eq!(stream.read(&mut output).unwrap(), 0);
        assert_eq!(stream.queue.cancelled, 0);
        assert_eq!(stream.read(&mut output).unwrap(), 2);
        assert_eq!(&output[..2], &[1, 2]);
        assert_eq!(stream.read(&mut output).unwrap(), 2);
        assert_eq!(&output[..2], &[3, 4]);
        assert_eq!(stream.queue.pending(), DEPTH);
        assert_eq!(stream.queue.allocated.get(), DEPTH);
        assert_eq!(stream.queue.submitted, DEPTH + 2);
        assert_eq!(stream.finish(), DrainReport::default());
        assert_eq!(stream.queue.cancelled, 1);
        assert_eq!(stream.queue.pending(), 0);
    }

    #[test]
    fn disconnect_and_unreaped_transfers_report_discarded_bytes() {
        let queue = Fake {
            replies: [
                Some(Completion {
                    buffer: vec![1, 2, 3],
                    status: Err(AsyncError::Disconnected),
                }),
                ok(&[4, 5]),
            ]
            .into(),
            stall_cancellation: true,
            ..Fake::default()
        };
        let mut stream = Stream::new(queue);
        stream.begin().unwrap();
        assert_eq!(
            stream.read(&mut [0; TRANSFER_BYTES]),
            Err(TransportError::Async(AsyncError::Disconnected))
        );
        let report = stream.finish();
        assert_eq!(report.discarded_bytes, 5);
        assert_eq!(report.failed_completions, 1);
        assert_eq!(report.unreaped_transfers, DEPTH - 2);
    }

    #[test]
    fn startup_timeout_preserves_partial_cancelled_bytes() {
        let queue = Fake {
            replies: [
                None,
                Some(Completion {
                    buffer: vec![7, 8],
                    status: Err(AsyncError::Cancelled),
                }),
            ]
            .into(),
            ..Fake::default()
        };
        let mut stream = Stream::new(queue);
        let mut output = [0; 4096];
        assert_eq!(stream.read(&mut output).unwrap(), 2);
        assert_eq!(&output[..2], &[7, 8]);
        assert_eq!(stream.queue.pending(), 0);
        stream.begin().unwrap();
        assert_eq!(stream.queue.pending(), DEPTH);
        stream.finish();
    }
}
