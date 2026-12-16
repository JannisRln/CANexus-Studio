//! DWARF4 wire fixture adapted from the existing CLI ELF acceptance tests.

fn put(out: &mut [u8], at: usize, value: u64, width: usize) {
    out[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
}

fn string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(value);
    out.push(0);
}

// A small independent DWARF4 wire fixture: one CU, unsigned base type,
// a structure with a member at offset 4, two duplicate variables and a
// register-only variable. No compiler or platform tool is required.
fn dwarf_unit(address: u32, unit: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let abbreviations = vec![
        1, 0x11, 1, 3, 8, 0x13, 5, 0, 0, // compilation unit with name and C language
        2, 0x24, 0, 3, 8, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // base type
        3, 0x13, 1, 3, 8, 0x0b, 0x0b, 0, 0, // structure
        4, 0x0d, 0, 3, 8, 0x49, 0x13, 0x38, 0x0f, 0, 0, // member
        5, 0x34, 0, 3, 8, 0x49, 0x13, 2, 0x18, 0, 0, // variable
        6, 0x01, 1, 0x49, 0x13, 0x0b, 0x0b, 0, 0, // array type
        7, 0x21, 0, 0x37, 0x0f, 0, 0, // subrange count
        8, 0x39, 1, 3, 8, 0, 0, // namespace
        0,
    ];
    let mut info = vec![0; 11];
    put(&mut info, 4, 4, 2);
    info[10] = 4;
    info.push(1);
    string(&mut info, unit);
    info.extend_from_slice(&[2, 0]); // DW_LANG_C
    let base = info.len() as u32;
    info.push(2);
    string(&mut info, b"uint32_t");
    info.extend_from_slice(&[4, 7]);
    let structure = info.len() as u32;
    info.push(3);
    string(&mut info, b"Motor");
    info.push(8);
    info.push(4);
    string(&mut info, b"speed");
    info.extend_from_slice(&base.to_le_bytes());
    info.push(4);
    info.push(0);
    let array = info.len() as u32;
    info.push(6);
    info.extend_from_slice(&base.to_le_bytes());
    info.extend_from_slice(&[24, 7, 2, 7, 3, 0]); // packed [2][3]
    for (name, ty, location) in [
        (&b"motor"[..], structure, address),
        (&b"speed"[..], base, address + 56),
        (&b"duplicate"[..], base, address + 8),
        (&b"duplicate"[..], base, address + 12),
        (&b"table"[..], array, address + 16),
    ] {
        info.push(5);
        string(&mut info, name);
        info.extend_from_slice(&ty.to_le_bytes());
        info.extend_from_slice(&[5, 3]);
        info.extend_from_slice(&location.to_le_bytes());
    }
    info.push(5);
    string(&mut info, b"register_only");
    info.extend_from_slice(&base.to_le_bytes());
    info.extend_from_slice(&[1, 0x50]);
    info.push(8);
    string(&mut info, b"control");
    info.push(5);
    string(&mut info, b"motor");
    info.extend_from_slice(&structure.to_le_bytes());
    info.extend_from_slice(&[5, 3]);
    info.extend_from_slice(&(address + 48).to_le_bytes());
    info.extend_from_slice(&[0, 0]); // namespace and CU terminators
    let length = info.len() as u64 - 4;
    put(&mut info, 0, length, 4);
    (info, abbreviations)
}

pub(crate) fn dwarf_fixture(address: u32) -> Vec<u8> {
    let (info, abbreviations) = dwarf_unit(address, b"motor.c");
    dwarf_elf(&info, &abbreviations)
}

fn dwarf_elf(info: &[u8], abbreviations: &[u8]) -> Vec<u8> {
    let names = b"\0.shstrtab\0.debug_info\0.debug_abbrev\0";
    let mut bytes = elf_header(4, 1);
    for (index, name, kind, section) in [
        (1, 1, 3, &names[..]),
        (2, 11, 1, info),
        (3, 23, 1, abbreviations),
    ] {
        append_section(&mut bytes, index, name, kind, section);
    }
    bytes
}

// ELF32 little-endian linked executable, with section headers at byte 52.
fn elf_header(sections: usize, shstrndx: u16) -> Vec<u8> {
    let mut bytes = vec![0; 52 + sections * 40];
    bytes[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    put(&mut bytes, 16, 2, 2);
    put(&mut bytes, 20, 1, 4);
    put(&mut bytes, 32, 52, 4);
    put(&mut bytes, 40, 52, 2);
    put(&mut bytes, 42, 32, 2);
    put(&mut bytes, 46, 40, 2);
    put(&mut bytes, 48, sections as u64, 2);
    put(&mut bytes, 50, u64::from(shstrndx), 2);
    bytes
}

fn append_section(bytes: &mut Vec<u8>, index: usize, name: u64, kind: u64, data: &[u8]) {
    let at = 52 + index * 40;
    let offset = bytes.len() as u64;
    put(bytes, at, name, 4);
    put(bytes, at + 4, kind, 4);
    put(bytes, at + 16, offset, 4);
    put(bytes, at + 20, data.len() as u64, 4);
    bytes.extend_from_slice(data);
}

pub(crate) fn identified_fixture(address: u32) -> Vec<u8> {
    let mut elf = dwarf_fixture(address);
    // Add an ELF32 PT_NOTE with a two-byte GNU build ID and alignment padding.
    let header = elf.len();
    elf[28..32].copy_from_slice(&(header as u32).to_le_bytes());
    elf[44..46].copy_from_slice(&1u16.to_le_bytes());
    for word in [4, header as u32 + 32, 0, 0, 20, 20, 0, 4, 4, 2, 3] {
        elf.extend_from_slice(&word.to_le_bytes());
    }
    elf.extend_from_slice(b"GNU\0\xab\xcd\0\0");
    elf
}

/// ELF32/DWARF2 with a vendor textual SHT_NOTE, not a GNU build-ID note.
/// The synthetic payload contains no production firmware or compiler metadata.
pub(crate) fn vendor_note_fixture(address: u32) -> Vec<u8> {
    let abbreviations = [
        1, 0x11, 1, 3, 8, 0x13, 5, 0, 0, // compilation unit
        2, 0x24, 0, 3, 8, 0x0b, 0x0b, 0x3e, 0x0b, 0, 0, // base type
        3, 0x34, 0, 3, 8, 0x49, 0x13, 2, 0x0a, 0, 0, // variable, DW_FORM_block1
        0,
    ];
    let mut info = vec![0; 11];
    put(&mut info, 4, 2, 2);
    info[10] = 4;
    info.push(1);
    string(&mut info, b"motor.c");
    info.extend_from_slice(&[2, 0]);
    let base = info.len() as u32;
    info.push(2);
    string(&mut info, b"uint32_t");
    info.extend_from_slice(&[4, 7]);
    info.push(3);
    string(&mut info, b"speed");
    info.extend_from_slice(&base.to_le_bytes());
    info.extend_from_slice(&[5, 3]); // expression length and DW_OP_addr
    info.extend_from_slice(&address.to_le_bytes());
    info.push(0);
    let length = info.len() as u64 - 4;
    put(&mut info, 0, length, 4);

    let names = b"\0.shstrtab\0.debug_info\0.debug_abbrev\0.version_info\0";
    let mut bytes = elf_header(5, 1);
    put(&mut bytes, 18, 44, 2); // EM_TRICORE
    for (index, name, kind, section) in [
        (1, 1, 3, &names[..]),
        (2, 11, 1, &info[..]),
        (3, 23, 1, &abbreviations[..]),
        (4, 37, 7, &b"Synthetic vendor version text"[..]),
    ] {
        append_section(&mut bytes, index, name, kind, section);
    }
    put(&mut bytes, 52 + 4 * 40 + 32, 1, 4);
    bytes
}
