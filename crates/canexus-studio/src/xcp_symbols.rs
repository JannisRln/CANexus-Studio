//! Variables behind the addresses of XCP commands.
//!
//! The firmware of an ECU is large and is read in the background. That starts
//! only when a view has an address to name ([`Symbols::take_wanted`]).

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use canexus_project::xcp_ecu::DaqRange;
use canexus_signal_engine::AddressMap;

/// Names for the addresses of one ECU, shared by views and background work.
#[derive(Clone, Debug, Default)]
pub(crate) struct Symbols(Option<Arc<Source>>);

#[derive(Debug)]
struct Source {
    /// Where the ECU has the addresses of the firmware file.
    ranges: Vec<DaqRange>,
    /// `None` until the firmware is read.
    map: Option<Arc<AddressMap>>,
    wanted: AtomicBool,
}

/// The same source, not one with equal content.
impl PartialEq for Symbols {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl Eq for Symbols {}

impl Symbols {
    #[cfg(test)]
    pub(crate) const NONE: Self = Self(None);

    pub(crate) fn new(ranges: Vec<DaqRange>, map: Option<Arc<AddressMap>>) -> Self {
        Self(Some(Arc::new(Source {
            ranges,
            map,
            wanted: AtomicBool::new(false),
        })))
    }

    pub(crate) fn has_map(&self) -> bool {
        self.0.as_ref().is_some_and(|source| source.map.is_some())
    }

    /// Whether a name was asked for since the last call.
    pub(crate) fn take_wanted(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|source| source.wanted.swap(false, Ordering::Relaxed))
    }

    /// The variable at `count` bytes from an ECU address. It is the one of the
    /// firmware file the ECU has now, also for older recordings.
    pub(crate) fn name(&self, extension: u8, address: u32, count: u8) -> Option<String> {
        let source = self.0.as_ref()?;
        source.wanted.store(true, Ordering::Relaxed);
        let map = source.map.as_ref()?;
        let found = map.find(
            firmware_address(&source.ranges, extension, address)?,
            count.into(),
        )?;
        let path = map.index().path(found.id).ok()?;
        Some(match (found.offset, found.beyond) {
            (0, false) => path,
            (0, true) => format!("{path} and beyond"),
            (offset, false) => format!("{path} + {offset}"),
            (offset, true) => format!("{path} + {offset} and beyond"),
        })
    }
}

/// The address in the firmware file. Outside the ranges of the ECU both are
/// the same, unless a range says that the ECU has this place elsewhere.
fn firmware_address(ranges: &[DaqRange], extension: u8, address: u32) -> Option<u64> {
    let address = u64::from(address);
    let start = |range: &DaqRange| range.ecu_start.map_or(range.elf_start, u64::from);
    let inside = |offset: Option<u64>, range: &DaqRange| offset.filter(|at| *at < range.length);
    let mapped = ranges
        .iter()
        .filter(|range| range.extension == extension)
        .find_map(|range| {
            let offset = inside(address.checked_sub(start(range)), range)?;
            range.elf_start.checked_add(offset)
        });
    let elsewhere = || {
        ranges
            .iter()
            .any(|range| inside(address.checked_sub(range.elf_start), range).is_some())
    };
    mapped.or_else(|| (extension == 0 && !elsewhere()).then_some(address))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use canexus_signal_engine::{fixture, BuildOptions, ElfArtifact};

    fn range(elf_start: u64, length: u64, extension: u8, ecu_start: Option<u32>) -> DaqRange {
        DaqRange {
            elf_start,
            length,
            extension,
            ecu_start,
        }
    }

    /// The variables of the test firmware: `car` at 0x1000, `engineRpm` with
    /// two bytes at 0x2000.
    pub(crate) fn symbols(ranges: Vec<DaqRange>) -> Symbols {
        let index = ElfArtifact::from_bytes(fixture::rich().elf())
            .build_index(&BuildOptions::default())
            .unwrap();
        Symbols::new(ranges, Some(Arc::new(AddressMap::new(Arc::new(index)))))
    }

    #[test]
    fn ranges_lead_back_to_the_firmware_address() {
        let ranges = [
            range(0x2000, 0x100, 0, Some(0x9000)),
            range(0x3000, 16, 2, None),
        ];
        for (extension, address, expected) in [
            (0, 0x9000, Some(0x2000)),
            (0, 0x90ff, Some(0x20ff)),
            (0, 0x9100, Some(0x9100)),
            (2, 0x300f, Some(0x300f)),
            (2, 0x3010, None),
            // The ECU has these variables at another place.
            (0, 0x2000, None),
            (0, 0x3000, None),
            (0, 0x1000, Some(0x1000)),
            (1, 0x1000, None),
        ] {
            assert_eq!(
                firmware_address(&ranges, extension, address),
                expected,
                "{extension} {address:X}"
            );
        }
        assert_eq!(firmware_address(&[], 0, 0x1000), Some(0x1000));
    }

    #[test]
    fn names_say_where_in_the_variable_an_address_is() {
        let symbols = symbols(Vec::new());
        assert!(!symbols.take_wanted());
        let name = |address, count| symbols.name(0, address, count);
        assert_eq!(name(0x2000, 2).as_deref(), Some("engineRpm"));
        assert_eq!(name(0x2001, 1).as_deref(), Some("engineRpm + 1"));
        assert_eq!(name(0x2000, 4).as_deref(), Some("engineRpm and beyond"));
        assert_eq!(name(0x1014, 4).as_deref(), Some("car.wheels[2].speed"));
        assert_eq!(name(0x9000, 4), None);
        assert!(symbols.take_wanted());
        assert!(!symbols.take_wanted());
        // Without the firmware there is no name, but it is asked for.
        let empty = Symbols::new(Vec::new(), None);
        assert_eq!(empty.name(0, 0x2000, 2), None);
        assert!(empty.take_wanted());
        assert_eq!(Symbols::default().name(0, 0x2000, 2), None);
    }
}
