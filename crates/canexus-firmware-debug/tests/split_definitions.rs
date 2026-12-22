//! Real compiler output for header globals and enums.
#![cfg(target_os = "linux")]

use canexus_firmware_debug::dwarf::{Catalog, Fact, Limits, Location};
use canexus_firmware_debug::selector::{resolve, Step, SymbolKey};
use canexus_firmware_debug::types::{IntegerValue, TypeGraph};
use std::{fs, process::Command};

const SOURCE: &str = r#"
#include <stdint.h>
#include <stdio.h>
typedef enum { OFF, ON, MANY = 200 } State;
typedef struct { State e_State; unsigned short u16_Rpm; } Engine;
extern Engine t_Global;
extern unsigned short table[];
extern int only_declared;
Engine t_Global;
unsigned short table[7];
static Engine t_Engine;
int main(int argc, char **argv) {
    printf("%llx %llx %llx\n", (unsigned long long)(uintptr_t)&t_Global,
        (unsigned long long)(uintptr_t)table, (unsigned long long)(uintptr_t)&t_Engine);
    t_Engine.u16_Rpm = argc;
    return argc > 100 ? only_declared : 0;
}
"#;

#[test]
fn compiled_header_globals_and_enums_resolve() {
    let dir = std::env::temp_dir().join(format!("canexus-split-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.c");
    let other = dir.join("other.c");
    fs::write(&source, SOURCE).unwrap();
    fs::write(&other, "int only_declared;\n").unwrap();
    // `-gstrict-dwarf` with version 2 omits the underlying type of enums,
    // like older embedded compilers.
    for flags in [
        &["-gdwarf-2", "-gstrict-dwarf"][..],
        &["-gdwarf-4"],
        &["-gdwarf-5"],
    ] {
        let binary = dir.join("firmware");
        let output = Command::new("cc")
            .args(["-g", "-O0", "-fno-pie", "-no-pie"])
            .args(flags)
            .args([&source, &other])
            .arg("-o")
            .arg(&binary)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let printed = Command::new(&binary).output().unwrap().stdout;
        let expected: Vec<u64> = String::from_utf8(printed)
            .unwrap()
            .split_whitespace()
            .map(|text| u64::from_str_radix(text, 16).unwrap())
            .collect();

        let bytes = fs::read(&binary).unwrap();
        let catalog = Catalog::parse(&bytes, Limits::default()).unwrap();
        let key = |root: &str, steps: Vec<Step>| SymbolKey {
            root: root.into(),
            unit: Some(source.to_str().unwrap().into()),
            scope: Some(vec![]),
            steps,
        };
        let address = |root| {
            resolve(&catalog, &key(root, vec![]))
                .unwrap_or_else(|error| panic!("{flags:?} {root}: {error:?}"))
                .address_candidate()
        };
        assert_eq!(address("t_Global"), expected[0]);
        assert_eq!(address("table"), expected[1]);
        assert_eq!(address("t_Engine"), expected[2]);
        // The complete type comes from the definition.
        let table = resolve(&catalog, &key("table", vec![])).unwrap();
        assert_eq!(table.byte_size(), 14);
        // A mere declaration gets no address from another file.
        let declared = catalog
            .variables(b"only_declared")
            .find(|node| node.declaration == Fact::Value(true))
            .unwrap();
        assert_eq!(declared.location, Location::Missing);

        let member = Step::Member {
            name: "e_State".into(),
        };
        let state = resolve(&catalog, &key("t_Global", vec![member])).unwrap();
        let layout = TypeGraph::new(&catalog)
            .readable_enum(state.ty().id)
            .unwrap();
        assert_eq!(layout.storage.bytes(), 4);
        let on = layout.storage.decode(&[1, 0, 0, 0]).unwrap();
        assert_eq!(layout.labels(on).next(), Some(&b"ON"[..]));
        assert_eq!(on, IntegerValue::Unsigned(1), "{flags:?}");
    }
    fs::remove_dir_all(dir).unwrap();
}
