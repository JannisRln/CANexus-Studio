//! REQ-XCP-UX-009: curve and map declarations are explicit project metadata
//! and are checked against the real DWARF extents of a compiled artifact.
#![cfg(target_os = "linux")]

use std::{fs, process::Command};

use canexus_core::xcp::{
    characteristic::{AxisName, MapOrder, Shape, ShapeError},
    dwarf::{Catalog, Limits},
    metadata::{Definitions, ErrorKind, FileKind, Input, Limits as MetadataLimits, SymbolRef},
};

fn compile(tag: &str, source: &str) -> Vec<u8> {
    let dir = std::env::temp_dir().join(format!("canexus-char-{tag}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let c = dir.join("fixture.c");
    let elf = dir.join("fixture.elf");
    fs::write(&c, source).unwrap();
    let output = Command::new("cc")
        .args(["-g", "-gdwarf-4", "-O0", "-fno-pie", "-no-pie"])
        .arg(&c)
        .arg("-o")
        .arg(&elf)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = fs::read(&elf).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    bytes
}

const FIRMWARE: &str = r#"
#include <stdint.h>
volatile uint16_t idle_curve[4];
volatile float idle_axis[4];
volatile int16_t spark_map[3][5];
volatile float load_axis[3];
volatile float speed_axis[5];
volatile float wrong_axis[2][2];
volatile uint8_t plain_array[8];
int main(void) { return idle_curve[0] + spark_map[0][0] + plain_array[0]; }
"#;

fn definitions(metadata: &str) -> Result<Definitions, ErrorKind> {
    Definitions::load(
        &[Input {
            source: "metadata.json",
            kind: FileKind::Metadata,
            bytes: metadata.as_bytes(),
        }],
        MetadataLimits::default(),
    )
    .map_err(|error| error.kind)
}

fn direct(root: &str) -> String {
    format!(r#"{{"kind":"direct","selector":{{"root":"{root}"}}}}"#)
}

fn record(root: &str, characteristic: &str) -> String {
    format!(
        r#"{{"symbol":{},"metadata":{{"unit":"deg","characteristic":{characteristic}}}}}"#,
        direct(root)
    )
}

fn file(records: &[String]) -> String {
    format!(
        r#"{{"schema_version":1,"symbols":[{}]}}"#,
        records.join(",")
    )
}

fn symbol(root: &str) -> SymbolRef {
    serde_json::from_str(&direct(root)).unwrap()
}

fn shape(defs: &Definitions, cat: &Catalog<'_>, root: &str) -> Result<Shape, ShapeError> {
    let symbol = symbol(root);
    defs.metadata(&symbol)
        .and_then(|semantic| semantic.metadata.characteristic.as_ref())
        .expect("declared characteristic")
        .resolve_shape(defs, cat, &symbol)
}

#[test]
fn declared_curves_and_maps_match_the_compiled_extents() {
    let bytes = compile("ok", FIRMWARE);
    let cat = Catalog::parse(&bytes, Limits::default()).unwrap();
    let defs = definitions(&file(&[
        record(
            "idle_curve",
            &format!(r#"{{"kind":"curve","x":{{"kind":"symbol","symbol":{}}}}}"#, direct("idle_axis")),
        ),
        record(
            "spark_map",
            &format!(
                r#"{{"kind":"map","order":"y_major","x":{{"kind":"symbol","symbol":{}}},"y":{{"kind":"fixed","points":[10,50,90],"unit":"%"}}}}"#,
                direct("speed_axis")
            ),
        ),
    ]))
    .unwrap();
    assert_eq!(
        shape(&defs, &cat, "idle_curve"),
        Ok(Shape {
            x: 4,
            y: None,
            order: None
        })
    );
    let map = shape(&defs, &cat, "spark_map").unwrap();
    assert_eq!(
        map,
        Shape {
            x: 5,
            y: Some(3),
            order: Some(MapOrder::YMajor)
        }
    );
    // values[y][x]: breakpoint (x=4, y=2) is the last stored element.
    assert_eq!(map.ordinals(4, 2), Some(vec![2, 4]));
    // An undeclared array stays an ordinary array.
    assert!(defs.metadata(&symbol("plain_array")).is_none());
}

#[test]
fn mismatched_declarations_fail_closed_instead_of_being_reshaped() {
    let bytes = compile("bad", FIRMWARE);
    let cat = Catalog::parse(&bytes, Limits::default()).unwrap();
    let defs = definitions(&file(&[
        // Wrong order: x has 5 points but the first dimension has 3.
        record(
            "spark_map",
            &format!(
                r#"{{"kind":"map","order":"x_major","x":{{"kind":"symbol","symbol":{}}},"y":{{"kind":"symbol","symbol":{}}}}}"#,
                direct("speed_axis"),
                direct("load_axis")
            ),
        ),
        // A map array declared as a curve.
        record(
            "plain_array",
            r#"{"kind":"map","order":"y_major","x":{"kind":"fixed","points":[0,1]},"y":{"kind":"fixed","points":[0,1]}}"#,
        ),
        // Axis of the wrong length and a two-dimensional axis symbol.
        record(
            "idle_curve",
            r#"{"kind":"curve","x":{"kind":"fixed","points":[0,1,2]}}"#,
        ),
        record(
            "idle_axis",
            &format!(r#"{{"kind":"curve","x":{{"kind":"symbol","symbol":{}}}}}"#, direct("wrong_axis")),
        ),
        record(
            "load_axis",
            &format!(r#"{{"kind":"curve","x":{{"kind":"symbol","symbol":{}}}}}"#, direct("missing_axis")),
        ),
    ]))
    .unwrap();
    assert_eq!(
        shape(&defs, &cat, "spark_map"),
        Err(ShapeError::LengthMismatch {
            axis: AxisName::X,
            axis_points: 5,
            dimension: 3
        })
    );
    assert_eq!(
        shape(&defs, &cat, "plain_array"),
        Err(ShapeError::ValueRank {
            expected: 2,
            actual: 1
        })
    );
    assert_eq!(
        shape(&defs, &cat, "idle_curve"),
        Err(ShapeError::LengthMismatch {
            axis: AxisName::X,
            axis_points: 3,
            dimension: 4
        })
    );
    assert_eq!(
        shape(&defs, &cat, "idle_axis"),
        Err(ShapeError::AxisRank {
            axis: AxisName::X,
            actual: 2
        })
    );
    assert!(matches!(
        shape(&defs, &cat, "load_axis"),
        Err(ShapeError::AxisSymbol {
            axis: AxisName::X,
            ..
        })
    ));
}

#[test]
fn invalid_declarations_are_rejected_when_loading() {
    for characteristic in [
        // Not strictly increasing.
        r#"{"kind":"curve","x":{"kind":"fixed","points":[0,2,1]}}"#.to_owned(),
        // Self-referencing axis.
        format!(
            r#"{{"kind":"curve","x":{{"kind":"symbol","symbol":{}}}}}"#,
            direct("idle_curve")
        ),
        // Map without a declared order.
        r#"{"kind":"map","x":{"kind":"fixed","points":[0,1]},"y":{"kind":"fixed","points":[0,1]}}"#
            .to_owned(),
        // Unknown field.
        r#"{"kind":"curve","x":{"kind":"fixed","points":[0,1]},"guess":true}"#.to_owned(),
    ] {
        let result = definitions(&file(&[record("idle_curve", &characteristic)]));
        assert!(
            matches!(
                result,
                Err(ErrorKind::InvalidMetadata | ErrorKind::Json { .. })
            ),
            "{characteristic}: {result:?}"
        );
    }
}
