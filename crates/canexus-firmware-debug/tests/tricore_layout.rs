//! HighTec-like TriCore image: EM_TRICORE, DWARF 2 block forms, DSPR/PFLASH
//! addresses and no GNU build ID (bundled synthetic demo firmware).

use canexus_firmware_debug::dwarf::{Catalog, Limits, Location};
use canexus_firmware_debug::elf::{elf_build_id, elf_read_only_bytes};

const ELF: &[u8] = include_bytes!("../../canexus-studio/assets/demo-firmware/demo_ecu.elf");

#[test]
fn dwarf2_variables_members_and_dspr_addresses_resolve() {
    assert_eq!(u16::from_le_bytes([ELF[18], ELF[19]]), 44, "EM_TRICORE");
    let catalog = Catalog::parse(ELF, Limits::default()).expect("DWARF 2 parses");
    let engine = catalog
        .variables(b"engine")
        .next()
        .expect("engine variable");
    assert_eq!(engine.location, Location::StaticCandidate(0x7000_0000));
    let ty = engine.type_ref;
    let canexus_firmware_debug::dwarf::Fact::Value(ty) = ty else {
        panic!("engine type: {ty:?}");
    };
    let coolant = catalog.member_layout(ty, b"coolant_temp_dc").unwrap();
    assert_eq!((coolant.byte_offset, coolant.byte_size), (2, 2));
    let speed = catalog.variables(b"vehicle_speed_kmh").next().unwrap();
    assert_eq!(speed.location, Location::StaticCandidate(0x7000_0014));
}

#[test]
fn epk_is_read_from_read_only_flash_only() {
    assert_eq!(elf_build_id(ELF), Ok(None));
    let epk = elf_read_only_bytes(ELF, 0x8000_0014, 24).unwrap().unwrap();
    assert_eq!(epk, b"CANEXUS-DEMO-TC3XX 1.0.0");
    // Initialized RAM data is writable and never an identity source.
    assert_eq!(elf_read_only_bytes(ELF, 0x7000_0000, 4), Ok(None));
    // Ranges leaving the segment or of zero length are not identities.
    assert_eq!(elf_read_only_bytes(ELF, 0x8000_0030, 64), Ok(None));
    assert_eq!(elf_read_only_bytes(ELF, 0x8000_0014, 0), Ok(None));
}
