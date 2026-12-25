//! Transmit queue of approved scripts (DEV-042, REQ-SCR-011).
//!
//! `canexus.send` only enqueues here. The capture worker takes a bounded
//! number of frames per pass, checks the script's own service approval again
//! and starts ordinary one-shot jobs of the shared transmit engine. Scripts
//! have their own queue, so a flooding script never blocks the Send panel.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Mutex, PoisonError,
    },
};

use canexus_core::script_ipc::{ScriptTransmit, ScriptTxRefusal, ScriptTxRequest};

use crate::send_engine::TxCommand;

/// Frames all scripts together may have waiting for the capture worker.
pub const SCRIPT_TX_QUEUE: usize = 256;

/// The queue between the script IPC threads and the capture worker.
pub struct ScriptTxQueue {
    frames: Mutex<VecDeque<ScriptTxRequest>>,
    closed: AtomicBool,
    /// Wakes the worker out of its command wait.
    wake: mpsc::SyncSender<TxCommand>,
}

impl ScriptTxQueue {
    #[must_use]
    pub fn new(wake: mpsc::SyncSender<TxCommand>) -> Self {
        Self {
            frames: Mutex::new(VecDeque::new()),
            closed: AtomicBool::new(false),
            wake,
        }
    }

    /// Takes up to `limit` frames in submission order.
    pub fn take(&self, limit: usize) -> Vec<ScriptTxRequest> {
        let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
        let count = limit.min(frames.len());
        frames.drain(..count).collect()
    }

    /// Whether nothing waits.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// Discards every waiting frame (Stop all, disarm).
    pub fn clear(&self) {
        self.frames
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Refuses further frames; the measurement ended.
    pub fn close(&self) {
        let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
        self.closed.store(true, Ordering::Release);
        frames.clear();
    }
}

impl ScriptTransmit for ScriptTxQueue {
    fn submit(&self, request: ScriptTxRequest) -> Result<(), ScriptTxRefusal> {
        let was_empty = {
            let mut frames = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
            if self.closed.load(Ordering::Acquire) {
                return Err(ScriptTxRefusal::Closed);
            }
            if frames.len() >= SCRIPT_TX_QUEUE {
                return Err(ScriptTxRefusal::QueueFull);
            }
            frames.push_back(request);
            frames.len() == 1
        };
        if was_empty {
            // A full command queue keeps the worker awake anyway.
            let _ = self.wake.try_send(TxCommand::ScriptWake);
        }
        Ok(())
    }
}
