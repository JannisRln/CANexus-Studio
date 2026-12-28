//! Lean, headless ELF and DWARF readers for firmware debug information.
//!
//! This crate contains only bounded, safe parsers: ELF headers and GNU
//! build-ID notes ([`elf`]), ELF symbol tables ([`symbols`]), the DWARF DIE
//! catalog ([`dwarf`]), static resolution of logical selectors
//! ([`selector`]), paths through pointers ([`pointer`]) and compiler
//! evidence ([`toolchain`]). It performs no file I/O, device access or transport work,
//! so both `canexus-core` and `canexus-signal-engine` share one parser
//! implementation without GUI, hardware or XCP transport dependencies.

pub mod dwarf;
pub mod elf;
pub mod pointer;
pub mod selector;
pub mod symbols;
pub mod toolchain;
pub mod types;

/// Target byte order of an artifact or ECU.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ByteOrder {
    LittleEndian,
    BigEndian,
}
