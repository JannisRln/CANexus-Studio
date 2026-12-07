use canexus_core::xcp::identity::elf_build_id;
use canexus_core::xcp::symbols::{
    Catalog, CatalogError, Limits, Location, LookupError, SymbolKind, TableKind,
};
use canexus_core::xcp::virtual_ecu::{
    Config, Delivery, MemoryRegion, ReadAccess, VirtualEcu, VirtualLink,
};
use canexus_core::xcp::{AddressGranularity, ByteOrder, Response};
use std::time::Duration;

const SHOFF: usize = 128;
const STRINGS: usize = 1024;
const SYMTAB: usize = 1536;
const DYNSYM: usize = 2560;

#[derive(Clone, Copy, Default)]
struct Section {
    kind: u64,
    flags: u64,
    address: u64,
    offset: u64,
    size: u64,
    link: u64,
    entry_size: u64,
}

#[derive(Clone, Copy)]
struct Entry {
    name: &'static [u8],
    info: u8,
    section: u16,
    value: u64,
    size: u64,
}

struct Fixture {
    bytes: Vec<u8>,
    wide: bool,
    big: bool,
    next_name: usize,
}

impl Fixture {
    fn new(wide: bool, big: bool, file_type: u16) -> Self {
        let mut f = Self {
            bytes: vec![0; 4096],
            wide,
            big,
            next_name: 1,
        };
        f.bytes[..4].copy_from_slice(b"\x7fELF");
        f.bytes[4] = if wide { 2 } else { 1 };
        f.bytes[5] = if big { 2 } else { 1 };
        f.bytes[6] = 1;
        f.put(16, 2, u64::from(file_type));
        f.put(20, 4, 1);
        let (shoff, ehsize, phsize, shsize, shnum, header, phent, shent) = if wide {
            (40, 52, 54, 58, 60, 64, 56, 64)
        } else {
            (32, 40, 42, 46, 48, 52, 32, 40)
        };
        f.put(shoff, f.width(), SHOFF as u64);
        f.put(ehsize, 2, header);
        f.put(phsize, 2, phent);
        f.put(shsize, 2, shent);
        f.put(shnum, 2, 8);
        f.section(
            1,
            Section {
                kind: 1,
                flags: 3,
                address: 0x2000,
                offset: 704,
                size: 64,
                ..Section::default()
            },
        );
        f.section(
            2,
            Section {
                kind: 8,
                flags: 3,
                address: 0x2100,
                size: 64,
                ..Section::default()
            },
        );
        f.section(
            6,
            Section {
                kind: 1,
                address: 0,
                offset: 800,
                size: 64,
                ..Section::default()
            },
        );
        f.section(
            7,
            Section {
                kind: 8,
                flags: 0x403,
                address: 0x2200,
                size: 64,
                ..Section::default()
            },
        );
        f
    }

    fn width(&self) -> usize {
        if self.wide {
            8
        } else {
            4
        }
    }

    fn shent(&self) -> usize {
        if self.wide {
            64
        } else {
            40
        }
    }

    fn syment(&self) -> usize {
        if self.wide {
            24
        } else {
            16
        }
    }

    fn put(&mut self, at: usize, size: usize, value: u64) {
        let encoded = if self.big {
            value.to_be_bytes()
        } else {
            value.to_le_bytes()
        };
        let source = if self.big {
            &encoded[8 - size..]
        } else {
            &encoded[..size]
        };
        self.bytes[at..at + size].copy_from_slice(source);
    }

    fn section(&mut self, index: usize, s: Section) {
        let at = SHOFF + index * self.shent();
        let width = self.width();
        let (flags, address, offset, size, link, entry_size) = if self.wide {
            (8, 16, 24, 32, 40, 56)
        } else {
            (8, 12, 16, 20, 24, 36)
        };
        self.put(at + 4, 4, s.kind);
        self.put(at + flags, width, s.flags);
        self.put(at + address, width, s.address);
        self.put(at + offset, width, s.offset);
        self.put(at + size, width, s.size);
        self.put(at + link, 4, s.link);
        self.put(at + entry_size, width, s.entry_size);
    }

    fn entry(&mut self, at: usize, entry: Entry) {
        let name = if entry.name.is_empty() {
            0
        } else {
            let start = self.next_name;
            self.bytes[STRINGS + start..STRINGS + start + entry.name.len()]
                .copy_from_slice(entry.name);
            self.next_name += entry.name.len() + 1;
            start
        };
        let (info, other, shndx, value, size) = if self.wide {
            (4, 5, 6, 8, 16)
        } else {
            (12, 13, 14, 4, 8)
        };
        self.put(at, 4, name as u64);
        self.bytes[at + info] = entry.info;
        self.bytes[at + other] = 2;
        self.put(at + shndx, 2, u64::from(entry.section));
        let width = self.width();
        self.put(at + value, width, entry.value);
        self.put(at + size, width, entry.size);
    }

    fn table(&mut self, index: usize, kind: u64, offset: usize, entries: &[Entry]) {
        let stride = self.syment();
        self.section(
            index,
            Section {
                kind,
                offset: offset as u64,
                size: ((entries.len() + 1) * stride) as u64,
                link: 3,
                entry_size: stride as u64,
                ..Section::default()
            },
        );
        for (i, &entry) in entries.iter().enumerate() {
            self.entry(offset + (i + 1) * stride, entry);
        }
        self.section(
            3,
            Section {
                kind: 3,
                offset: STRINGS as u64,
                size: self.next_name as u64,
                ..Section::default()
            },
        );
    }
}

fn object(name: &'static [u8], section: u16, value: u64, size: u64) -> Entry {
    Entry {
        name,
        info: 0x11,
        section,
        value,
        size,
    }
}

fn static_fixture(wide: bool, big: bool, file_type: u16) -> Fixture {
    let mut f = Fixture::new(wide, big, file_type);
    f.table(
        4,
        2,
        SYMTAB,
        &[
            object(b"motor_speed", 1, 0x2004, 4),
            object(b"counter", 2, 0x2100, 4),
            Entry {
                info: 1,
                ..object(b"duplicate", 1, 0x2000, 2)
            },
            Entry {
                info: 1,
                ..object(b"duplicate", 1, 0x2010, 2)
            },
            Entry {
                info: 0x12,
                ..object(b"function", 1, 0x2000, 4)
            },
            object(b"external", 0, 0, 4),
            object(b"constant", 0xfff1, 0x10, 4),
            Entry {
                info: 0x16,
                ..object(b"tls", 7, 0, 4)
            },
            object(b"debug", 6, 0, 4),
            object(b"zero", 1, 0x2000, 0),
            object(b"outside", 1, 0x203f, 2),
            object(b"\xffraw", 1, 0x2018, 2),
            object(b"", 1, 0x2018, 2),
        ],
    );
    f
}

#[test]
fn indexes_four_elf_formats_without_a2l_and_preserves_raw_names() {
    for wide in [false, true] {
        for big in [false, true] {
            let f = static_fixture(wide, big, 2);
            let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
            assert_eq!(catalog.table_kind(), TableKind::Static);
            assert_eq!(
                catalog.byte_order(),
                if big {
                    ByteOrder::BigEndian
                } else {
                    ByteOrder::LittleEndian
                }
            );
            assert_eq!(catalog.symbols().len(), 12);
            let speed = catalog.resolve(b"motor_speed").unwrap();
            assert_eq!(speed.kind, SymbolKind::Object);
            assert_eq!(speed.binding, 1);
            assert_eq!(speed.visibility, 2);
            assert_eq!(
                speed.location,
                Location::StaticObject {
                    address: 0x2004,
                    size: 4,
                }
            );
            assert_eq!(
                catalog.resolve(b"counter").unwrap().location,
                Location::StaticObject {
                    address: 0x2100,
                    size: 4,
                }
            );
            assert_eq!(catalog.resolve(b"\xffraw").unwrap().name, b"\xffraw");
            assert_eq!(catalog.resolve(b"missing"), Err(LookupError::Missing));
            assert_eq!(elf_build_id(&f.bytes), Ok(None));
        }
    }
}

#[test]
fn duplicate_names_are_never_resolved_by_table_order() {
    let f = static_fixture(true, false, 2);
    let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
    let matches = catalog.find(b"duplicate");
    assert_eq!(matches.len(), 2);
    assert_ne!(matches[0].id, matches[1].id);
    assert_eq!(matches[0].binding, 0);
    assert_eq!(matches[0].value, 0x2000);
    assert_eq!(matches[1].value, 0x2010);
    assert_eq!(
        catalog.resolve(b"duplicate"),
        Err(LookupError::Ambiguous { count: 2 })
    );
    assert!(catalog.find(b"duplicat").is_empty());
}

#[test]
fn unsuitable_symbols_are_visible_but_not_static_address_candidates() {
    let f = static_fixture(false, false, 2);
    let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
    for (name, location) in [
        (&b"function"[..], Location::NotObject),
        (&b"external"[..], Location::Undefined),
        (&b"constant"[..], Location::SpecialSection),
        (&b"tls"[..], Location::ThreadLocal),
        (&b"debug"[..], Location::NotAllocated),
        (&b"zero"[..], Location::UnknownSize),
        (&b"outside"[..], Location::OutsideSection),
    ] {
        assert_eq!(catalog.resolve(name).unwrap().location, location);
    }
    for file_type in [1, 3] {
        let f = static_fixture(true, false, file_type);
        let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
        assert_eq!(
            catalog.resolve(b"motor_speed").unwrap().location,
            Location::RelocationRequired
        );
    }
}

#[test]
fn static_table_is_preferred_and_dynamic_table_is_a_valid_fallback() {
    let mut f = static_fixture(true, false, 2);
    f.table(5, 11, DYNSYM, &[object(b"dynamic", 1, 0x2000, 4)]);
    let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
    assert_eq!(catalog.table_kind(), TableKind::Static);
    assert!(catalog.find(b"dynamic").is_empty());
    let mut f = Fixture::new(true, false, 3);
    f.table(5, 11, DYNSYM, &[object(b"dynamic", 1, 0x2000, 4)]);
    let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
    assert_eq!(catalog.table_kind(), TableKind::Dynamic);
    assert_eq!(
        catalog.resolve(b"dynamic").unwrap().location,
        Location::RelocationRequired
    );
    let f = Fixture::new(false, true, 2);
    let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
    assert_eq!(catalog.table_kind(), TableKind::None);
    assert!(catalog.symbols().is_empty());
}

#[test]
fn invalid_tables_and_strings_cannot_return_a_partial_index() {
    let mut f = static_fixture(false, false, 2);
    let at = SHOFF + 4 * f.shent();
    f.put(at + 36, 4, 0);
    assert_eq!(
        Catalog::parse(&f.bytes, Limits::default()).unwrap_err(),
        CatalogError::InvalidSymbolTable
    );
    let mut f = static_fixture(true, false, 2);
    let at = SHOFF + 4 * f.shent();
    f.put(at + 40, 4, 1);
    assert_eq!(
        Catalog::parse(&f.bytes, Limits::default()).unwrap_err(),
        CatalogError::InvalidStringTable
    );
    let mut f = static_fixture(true, false, 2);
    let stride = f.syment();
    f.put(SYMTAB + stride, 4, u64::from(u32::MAX));
    assert_eq!(
        Catalog::parse(&f.bytes, Limits::default()).unwrap_err(),
        CatalogError::InvalidName
    );
    let mut f = static_fixture(true, false, 2);
    f.bytes[STRINGS + f.next_name - 1] = 1;
    assert_eq!(
        Catalog::parse(&f.bytes, Limits::default()).unwrap_err(),
        CatalogError::InvalidStringTable
    );
}

#[test]
fn invalid_section_indices_are_rejected() {
    let mut f = static_fixture(true, false, 2);
    let at = SYMTAB + f.syment() + 6;
    f.put(at, 2, 8);
    assert_eq!(
        Catalog::parse(&f.bytes, Limits::default()).unwrap_err(),
        CatalogError::InvalidSectionIndex
    );
    f.put(at, 2, 0xffff);
    assert_eq!(
        Catalog::parse(&f.bytes, Limits::default()).unwrap_err(),
        CatalogError::UnsupportedExtendedSectionIndex
    );
}

#[test]
fn limits_include_unnamed_entries_and_repeated_names() {
    let f = static_fixture(false, false, 2);
    for limits in [
        Limits {
            max_entries: 13,
            ..Limits::default()
        },
        Limits {
            max_name_bytes: 4,
            ..Limits::default()
        },
        Limits {
            max_total_name_bytes: 8,
            ..Limits::default()
        },
    ] {
        assert_eq!(
            Catalog::parse(&f.bytes, limits).unwrap_err(),
            CatalogError::LimitExceeded
        );
    }
    let catalog = Catalog::parse(
        &f.bytes,
        Limits {
            max_entries: 14,
            ..Limits::default()
        },
    )
    .unwrap();
    assert_eq!(catalog.symbols().len(), 12);
}

#[test]
fn address_width_overflow_never_becomes_a_static_candidate() {
    let mut f = Fixture::new(false, false, 2);
    f.section(
        1,
        Section {
            kind: 8,
            flags: 3,
            address: u64::from(u32::MAX),
            size: 2,
            ..Section::default()
        },
    );
    f.table(
        4,
        2,
        SYMTAB,
        &[object(b"overflow", 1, u64::from(u32::MAX), 2)],
    );
    let catalog = Catalog::parse(&f.bytes, Limits::default()).unwrap();
    assert_eq!(
        catalog.resolve(b"overflow").unwrap().location,
        Location::OutsideSection
    );
}

#[test]
fn rebuilt_addresses_resolve_by_name_without_metadata_changes() {
    let first = static_fixture(true, false, 2);
    let mut second = static_fixture(true, false, 2);
    let at = SYMTAB + second.syment() + 8;
    second.put(at, 8, 0x2020);
    let before = Catalog::parse(&first.bytes, Limits::default()).unwrap();
    let after = Catalog::parse(&second.bytes, Limits::default()).unwrap();
    assert_eq!(
        before.resolve(b"motor_speed").unwrap().location,
        Location::StaticObject {
            address: 0x2004,
            size: 4,
        }
    );
    assert_eq!(
        after.resolve(b"motor_speed").unwrap().location,
        Location::StaticObject {
            address: 0x2020,
            size: 4,
        }
    );
}

#[test]
fn resolved_elf_object_can_be_read_through_explicit_virtual_mapping_without_a2l() {
    let elf = static_fixture(false, false, 2);
    let catalog = Catalog::parse(&elf.bytes, Limits::default()).unwrap();
    let symbol = catalog.resolve(b"motor_speed").unwrap();
    let Location::StaticObject { address, size } = symbol.location else {
        panic!("expected an addressable ELF object");
    };
    // This fixture explicitly maps ELF byte addresses into extension 0.
    // Production targets require their own validated address mapping.
    let address = u32::try_from(address).unwrap();
    let count = u8::try_from(size).unwrap();
    let bytes = 1234u32.to_le_bytes();
    let regions = [MemoryRegion {
        extension: 0,
        base: address,
        data: &bytes,
        access: ReadAccess::Allowed,
    }];
    let ecu = VirtualEcu::new(
        Config {
            byte_order: catalog.byte_order(),
            granularity: AddressGranularity::Byte,
            max_cto: 8,
            max_dto: 8,
            calibration_locked: false,
        },
        &regions,
    )
    .unwrap();
    let mut link = VirtualLink::new(ecu);
    let immediate = Delivery::ReplyAfter(Duration::ZERO);
    let timeout = Duration::from_millis(10);
    link.connect(immediate, timeout).unwrap();
    assert_eq!(
        link.short_upload(address, 0, count, immediate, timeout),
        Ok(Response::Read(&bytes))
    );
}

#[cfg(target_os = "linux")]
#[test]
fn indexes_real_rust_test_executable_without_assuming_load_bias() {
    let bytes = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let catalog = Catalog::parse(&bytes, Limits::default()).unwrap();
    assert_ne!(catalog.table_kind(), TableKind::None);
    assert!(catalog
        .symbols()
        .iter()
        .any(|symbol| symbol.kind == SymbolKind::Function));
}

#[test]
fn resolved_elf_object_can_be_calibrated_with_explicit_type_and_mapping_without_a2l() {
    use canexus_core::xcp::identity::{Compatibility, UnknownReason};
    use canexus_core::xcp::scalar::{Codec, ElementMap, RawValue, ScalarType, Width};
    use canexus_core::xcp::WriteAccess;

    let elf = static_fixture(false, true, 2);
    let catalog = Catalog::parse(&elf.bytes, Limits::default()).unwrap();
    let Location::StaticObject { address, size } =
        catalog.resolve(b"motor_speed").unwrap().location
    else {
        panic!("expected addressable object");
    };
    // A symbol-table size alone is not a type. This fixture explicitly declares
    // an unsigned 32-bit target representation; DWARF will supply that fact
    // for the production resolver.
    assert_eq!(size, 4);
    let codec = Codec::new(ScalarType::Unsigned(Width::Four), catalog.byte_order());
    let bytes = 1234u32.to_be_bytes();
    let mapping = ElementMap::new(address, size, 2, 0x100, AddressGranularity::Byte).unwrap();
    let mapped = mapping.map(address, codec).unwrap();
    let regions = [MemoryRegion {
        extension: 2,
        base: 0x100,
        data: &bytes,
        access: ReadAccess::Allowed,
    }];
    let ecu = VirtualEcu::new(
        Config {
            byte_order: ByteOrder::LittleEndian,
            granularity: AddressGranularity::Byte,
            max_cto: 8,
            max_dto: 8,
            calibration_locked: false,
        },
        &regions,
    )
    .unwrap()
    .with_writable_regions(&[0], 4)
    .unwrap();
    let mut link = VirtualLink::new(ecu);
    let immediate = Delivery::ReplyAfter(Duration::ZERO);
    let timeout = Duration::from_millis(10);
    // This fixture has no ECU identity evidence; preserve the unknown state.
    let access = WriteAccess {
        transmit_armed: true,
        context_revision: 1,
        compatibility: Compatibility::Unknown(UnknownReason::MissingEcuIdentity),
        mismatch_acknowledged: false,
    };
    link.connect(immediate, timeout).unwrap();
    assert_eq!(
        link.read_scalar(mapped, immediate, timeout),
        Ok(RawValue::Unsigned(1234))
    );
    link.prepare_scalar_write(mapped, RawValue::Unsigned(4321), access, immediate, timeout)
        .unwrap();
    link.commit_scalar_write(access, immediate, timeout)
        .unwrap();
    assert_eq!(
        link.read_scalar(mapped, immediate, timeout),
        Ok(RawValue::Unsigned(4321))
    );
    assert_eq!(bytes, 1234u32.to_be_bytes());
}
