//! Shared fixtures for integration tests.
#![allow(dead_code)]

use canexus_signal_engine::fixture::{encoding, Fixture, Item, Member, Ty};
use canexus_signal_engine::{BuildOptions, ElfArtifact, SignalIndex};

/// A hand-written firmware covering namespaces, duplicates, typedefs,
/// qualifiers, unions, anonymous members, nested and multi-dimensional
/// arrays, pointers and variables without static locations.
pub fn rich_fixture() -> Fixture {
    let mut f = Fixture::default();
    let u8t = f.base("uint8_t", 1, encoding::UNSIGNED);
    let u16t = f.base("uint16_t", 2, encoding::UNSIGNED);
    let f32t = f.base("float", 4, encoding::FLOAT);
    let cf32 = f.add(Ty::Const(f32t));
    let vu16 = f.add(Ty::Volatile(u16t));
    let wheel = f.record(
        "Wheel",
        &[("speed", f32t), ("pressure", vu16), ("limit", cf32)],
    );
    let wheels = f.array(wheel, &[4]);
    let grid = f.array(u16t, &[2, 3]);
    let inner = f.array(u8t, &[3]);
    let nested = f.array(inner, &[2]);
    let anon = f.add(Ty::Struct {
        name: None,
        size: 2,
        members: vec![
            Member {
                name: Some("lo".into()),
                ty: u8t,
                offset: 0,
            },
            Member {
                name: Some("hi".into()),
                ty: u8t,
                offset: 1,
            },
        ],
    });
    let raw = f.add(Ty::Union {
        name: Some("Raw".into()),
        size: 2,
        members: vec![
            Member {
                name: Some("word".into()),
                ty: u16t,
                offset: 0,
            },
            Member {
                name: Some("bytes".into()),
                ty: anon,
                offset: 0,
            },
            Member {
                name: None,
                ty: u8t,
                offset: 0,
            },
        ],
    });
    let car = f.record(
        "Car",
        &[
            ("wheels", wheels),
            ("grid", grid),
            ("nested", nested),
            ("raw", raw),
            ("rpm", u16t),
        ],
    );
    let car_t = f.add(Ty::Typedef {
        name: "car_t".into(),
        target: car,
    });
    let ptr = f.add(Ty::Pointer(car));
    let big = f.array(wheel, &[300]);
    let a = f.unit("a.c");
    f.variable(a, "car", car_t, Some(0x1000));
    f.variable(a, "engineRpm", u16t, Some(0x2000));
    f.variable(a, "active", ptr, Some(0x2010));
    f.variable(a, "fleet", big, Some(0x3000));
    f.variable(a, "noLocation", f32t, None);
    f.units[a].items.push(Item::Namespace {
        name: "ctrl".into(),
        items: vec![Item::Variable {
            name: "engineRpm".into(),
            ty: u16t,
            address: Some(0x2100),
        }],
    });
    let b = f.unit("b.c");
    // Duplicate qualified path in another unit: ambiguous by path.
    f.variable(b, "engineRpm", u16t, Some(0x2200));
    f.variable(b, "\u{dc}n\u{ef}code_\u{212A}elvin", f32t, Some(0x2300));
    f
}

pub fn build(fixture: &Fixture) -> SignalIndex {
    ElfArtifact::from_bytes(fixture.elf())
        .build_index(&BuildOptions::default())
        .expect("index")
}
