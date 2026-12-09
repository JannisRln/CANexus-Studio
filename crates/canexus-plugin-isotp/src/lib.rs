//! Standalone ISO-TP protocol plugin for CAN Classic and CAN FD.
//!
//! The crate owns PCI decoding, passive reassembly, active transfer state
//! machines and the built-in registry factory. It never opens hardware or
//! authorizes bus transmission. Hosts supply routing, capture-gap
//! notification, monotonic clocks and confirmed transmission.

pub mod codec;
pub mod monitor;
pub mod plugin;
pub mod reassembly;
pub mod runtime;
pub mod receive;
pub mod transmit;
pub mod virtual_link;

pub use codec::{decode, Addressing, FlowControl, FlowStatus, ParseError, Pci, SeparationTime};
pub use reassembly::{Outcome, Progress, Reassembler, ReceiveError, Receiver};
