//! Compiler evidence of really compiled units (REQ-FW-002).
#![cfg(target_os = "linux")]

use canexus_firmware_debug::{
    dwarf::{Catalog, Limits},
    toolchain::{Finding, Toolchain},
};
use std::{fs, path::Path, process::Command};

fn run(dir: &Path, program: &str, arguments: &[&str]) {
    let output = Command::new(program)
        .current_dir(dir)
        .args(arguments)
        .output()
        .unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{program} {arguments:?}: {errors}");
}

#[test]
fn units_of_one_program_keep_their_own_compiler_options() {
    let dir = std::env::temp_dir().join(format!("canexus-toolchain-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = |name: &str| {
        format!("enum {name}_state {{ {name}_OFF, {name}_ON }}; enum {name}_state {name};\n")
    };
    fs::write(dir.join("a.c"), source("a")).unwrap();
    fs::write(
        dir.join("b.c"),
        source("b") + "int main(void) { return 0; }\n",
    )
    .unwrap();
    fs::write(dir.join("c.s"), ".globl idle\nidle:\n nop\n").unwrap();
    run(
        &dir,
        "cc",
        &["-g", "-gdwarf-4", "-fshort-enums", "-c", "a.c"],
    );
    run(&dir, "cc", &["-g", "-gdwarf-5", "-c", "b.c"]);
    run(&dir, "cc", &["-g", "-c", "c.s"]);
    run(&dir, "cc", &["-no-pie", "-o", "all", "a.o", "b.o", "c.o"]);
    let bytes = fs::read(dir.join("all")).unwrap();
    let catalog = Catalog::parse(&bytes, Limits::default()).unwrap();
    let toolchain = Toolchain::of(&catalog);
    let labels: Vec<_> = toolchain.groups.iter().map(|g| g.label()).collect();
    assert_eq!(labels.len(), 3, "{labels:?}");
    assert!(labels[0].contains(" -fshort-enums · DWARF 4 · 1 unit"));
    assert!(labels[1].starts_with("GCC ") && labels[1].contains(") · DWARF 5 · 1 unit"));
    assert!(labels[2].starts_with("GNU assembler "));
    assert_eq!(toolchain.findings, [Finding::MixedLayoutOptions]);
    // The option of one unit does not change the types of the other.
    for (name, size, option) in [("a", 1, true), ("b", 4, false)] {
        let variable = catalog.variables(name.as_bytes()).next().unwrap();
        let canexus_firmware_debug::dwarf::Fact::Value(ty) = variable.type_ref else {
            panic!("no type");
        };
        assert_eq!(catalog.type_byte_size(ty), Ok(size));
        let unit = catalog.unit_of(ty).unwrap();
        let canexus_firmware_debug::dwarf::Fact::Value(compiler) =
            canexus_firmware_debug::toolchain::compiler(unit)
        else {
            panic!("no compiler");
        };
        assert_eq!(compiler.layout_options().count(), usize::from(option));
    }
    fs::remove_dir_all(dir).unwrap();
}
