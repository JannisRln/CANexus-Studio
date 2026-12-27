//! Standalone CANopen CC protocol plugin for CANexus-Studio.
//!
//! The protocol implementation owns no hardware or GUI. The host supplies
//! observations, clock, authorization and confirmed transmission.

pub(crate) use canexus_core::{can, event, project_path, time, transmit, SourceId};

pub mod canopen;
pub mod monitor;
pub mod observer;
pub mod plugin;
pub mod runtime;
