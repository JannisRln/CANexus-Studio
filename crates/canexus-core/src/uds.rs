//! Headless, sans-IO UDS (ISO 14229-1) service framework.
//!
//! The modules here encode and decode diagnostic messages, drive a bounded
//! single-outstanding-request client state machine and provide a virtual
//! server for tests and simulation. Nothing performs I/O, spawns threads or
//! reads a clock: the owner supplies monotonic time and moves complete UDS
//! messages over a transport such as ISO-TP.
//!
//! Transmission requires an explicit [`Authorization`]; see REQ-DIAG-006.

pub mod client;
pub mod codec;
pub mod keepalive;
pub mod server;

pub use client::{
    Authorization, Client, ClientConfig, Completed, Proposal, Status, Tick, UdsError,
};
pub use codec::{
    CodecError, DataRecord, DtcRecord, DtcReport, Nrc, ReadDtc, Request, ResetType, Response,
    SessionType,
};
pub use keepalive::{KeepAlive, KeepAliveAction};
pub use server::{DidAccess, DidEntry, ServerConfig, VirtualServer};

/// Default maximum UDS message size, matching the classic ISO-TP limit.
pub const DEFAULT_MAX_PAYLOAD: usize = 4095;
