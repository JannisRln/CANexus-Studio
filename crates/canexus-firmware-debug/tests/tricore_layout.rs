//! HighTec-like TriCore image: EM_TRICORE, DWARF 2 block forms, DSPR/PFLASH
//! addresses and no GNU build ID (bundled synthetic demo firmware).

use canexus_firmware_debug::dwarf::{Catalog, Limits, Location};
use canexus_firmware_debug::elf::{elf_build_id, elf_read_only_bytes, elf_writable_ranges};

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

#[test]
fn writable_ranges_cover_ram_variables_but_not_flash() {
    let ranges = elf_writable_ranges(ELF).unwrap();
    let covered = |address: u64| {
        ranges
            .iter()
            .any(|(start, length)| (*start..start + length).contains(&address))
    };
    assert!(covered(0x7000_0000) && covered(0x7000_0014), "{ranges:x?}");
    assert!(!covered(0x8000_0014), "{ranges:x?}");
    assert!(ranges.windows(2).all(|w| w[0].0 + w[0].1 < w[1].0));
    assert!(elf_writable_ranges(b"no elf").is_err());
}

fn u16_at(image: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([image[at], image[at + 1]]))
}

fn u32_at(image: &[u8], at: usize) -> usize {
    u32::from_le_bytes(image[at..at + 4].try_into().unwrap()) as usize
}

/// Sets `PF_W` on every `PT_LOAD` segment, as TriCore linkers do when they
/// merge flash constants into RW/RWE segments.
fn mark_every_load_segment_writable(image: &mut [u8]) {
    let (offset, size, count) = (u32_at(image, 28), u16_at(image, 42), u16_at(image, 44));
    for index in 0..count {
        let entry = offset + index * size;
        if u32_at(image, entry) == 1 {
            image[entry + 24] |= 2;
        }
    }
}

#[test]
fn section_flags_decide_read_only_memory_when_segments_are_writable() {
    let mut image = ELF.to_vec();
    mark_every_load_segment_writable(&mut image);
    // The EPK section is SHF_ALLOC without SHF_WRITE: still an identity source.
    let epk = elf_read_only_bytes(&image, 0x8000_0014, 24)
        .unwrap()
        .unwrap();
    assert_eq!(epk, b"CANEXUS-DEMO-TC3XX 1.0.0");
    // RAM sections are SHF_WRITE and stay excluded.
    assert_eq!(elf_read_only_bytes(&image, 0x7000_0000, 4), Ok(None));
}

#[test]
fn segment_flags_are_the_fallback_without_section_headers() {
    let mut image = ELF.to_vec();
    image[32..36].copy_from_slice(&0u32.to_le_bytes()); // e_shoff = 0
    image[48..50].copy_from_slice(&0u16.to_le_bytes()); // e_shnum = 0
    image[50..52].copy_from_slice(&0u16.to_le_bytes()); // e_shstrndx = 0
    let epk = elf_read_only_bytes(&image, 0x8000_0014, 24)
        .unwrap()
        .unwrap();
    assert_eq!(epk, b"CANEXUS-DEMO-TC3XX 1.0.0");
    mark_every_load_segment_writable(&mut image);
    assert_eq!(elf_read_only_bytes(&image, 0x8000_0014, 24), Ok(None));
}
