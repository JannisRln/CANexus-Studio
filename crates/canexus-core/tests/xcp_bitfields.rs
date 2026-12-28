//! Bitfields of real compiler output, read like an XCP measurement
//! (REQ-FW-005/008). The program itself prints its memory and the values.
#![cfg(target_os = "linux")]

use canexus_core::xcp::{
    dwarf::{Catalog, Limits},
    metadata::{resolve, Step, SymbolKey},
    scalar::{enum_labels, Codec, CodecError, RawValue},
};
use std::{fs, process::Command};

const SOURCE: &str = r#"
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
typedef enum { STANDBY, READY, FAULT, LIMP } State;
typedef struct {
    uint32_t low : 3;
    int32_t trim : 5;
    uint32_t middle : 11;
    uint32_t high : 13;
    bool active : 1;
    State state : 3;
    uint8_t whole : 8;
    uint16_t plain;
    const uint16_t fixed : 9;
    uint64_t wide : 40;
    int64_t offset : 21;
} Flags;
typedef struct __attribute__((packed)) {
    uint8_t before;
    uint32_t a : 7;
    int32_t b : 18;
    uint32_t c : 30;
    uint8_t after;
} Packed;
typedef union { uint8_t raw; struct { uint8_t bit0 : 1; uint8_t rest : 7; } part; } Status;
typedef struct __attribute__((packed)) { uint32_t one : 1; uint32_t rest : 7; } Tiny;
Flags flags[2];
Packed packed;
Status status;
Tiny tiny;
#define SHOW(name, value) printf("%s %lld\n", name, (long long)(value))
int main(void) {
    FILE *random = fopen("/dev/urandom", "rb");
    for (int round = 0; round < 24; round++) {
        if (!random || !fread(flags, sizeof flags, 1, random)
            || !fread(&packed, sizeof packed, 1, random) || !fread(&status, sizeof status, 1, random)
            || !fread(&tiny, sizeof tiny, 1, random))
            return 1;
        for (int i = 0; i < 2; i++) flags[i].active = round & 1;
        const void *data[] = {flags, &packed, &status, &tiny};
        const size_t size[] = {sizeof flags, sizeof packed, sizeof status, sizeof tiny};
        const char *name[] = {"flags", "packed", "status", "tiny"};
        for (int i = 0; i < 4; i++) {
            printf("@%s %llx ", name[i], (unsigned long long)(uintptr_t)data[i]);
            for (size_t k = 0; k < size[i]; k++) printf("%02x", ((const uint8_t *)data[i])[k]);
            printf("\n");
        }
        SHOW("flags[1].low", flags[1].low);
        SHOW("flags[1].trim", flags[1].trim);
        SHOW("flags[1].middle", flags[1].middle);
        SHOW("flags[1].high", flags[1].high);
        SHOW("flags[1].active", flags[1].active);
        SHOW("flags[1].state", flags[1].state);
        SHOW("flags[1].whole", flags[1].whole);
        SHOW("flags[1].plain", flags[1].plain);
        SHOW("flags[1].fixed", flags[1].fixed);
        SHOW("flags[1].wide", flags[1].wide);
        SHOW("flags[1].offset", flags[1].offset);
        SHOW("packed.a", packed.a);
        SHOW("packed.b", packed.b);
        SHOW("packed.c", packed.c);
        SHOW("status.part.bit0", status.part.bit0);
        SHOW("status.part.rest", status.part.rest);
        SHOW("tiny.one", tiny.one);
        SHOW("tiny.rest", tiny.rest);
    }
    return 0;
}
"#;

fn key(path: &str) -> SymbolKey {
    let (root, rest) = path.split_at(path.find(['[', '.']).unwrap());
    let mut steps = Vec::new();
    for part in rest.split('.') {
        match part.strip_prefix('[') {
            Some(index) => steps.push(Step::Element {
                ordinals: vec![index.trim_end_matches(']').parse().unwrap()],
            }),
            None if part.is_empty() => {}
            None => steps.push(Step::Member { name: part.into() }),
        }
    }
    SymbolKey {
        root: root.into(),
        unit: None,
        scope: None,
        steps,
    }
}

#[test]
fn compiled_bitfields_have_the_values_the_program_prints() {
    let dir = std::env::temp_dir().join(format!("canexus-bitfields-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let source = dir.join("main.c");
    fs::write(&source, SOURCE).unwrap();
    // Version 2 and 4 count from the high end of a container, version 5 from
    // the start of the structure.
    let clang = Command::new("clang").arg("--version").output().is_ok();
    let compilers = [Some("cc"), clang.then_some("clang")];
    let runs = compilers
        .into_iter()
        .flatten()
        .flat_map(|cc| ["-gdwarf-2", "-gdwarf-4", "-gdwarf-5"].map(|flag| (cc, flag)));
    for (compiler, flag) in runs {
        let binary = dir.join("firmware");
        let output = Command::new(compiler)
            .args(["-g", flag, "-O0", "-fno-pie", "-no-pie", "-o"])
            .args([&binary, &source])
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{errors}");
        let printed = Command::new(&binary).output().unwrap();
        assert!(printed.status.success());
        let printed = String::from_utf8(printed.stdout).unwrap();
        let bytes = fs::read(&binary).unwrap();
        let catalog = Catalog::parse(&bytes, Limits::default()).unwrap();
        let mut memory: Vec<(&str, u64, Vec<u8>)> = Vec::new();
        let mut checked = 0;
        for line in printed.lines() {
            let fields: Vec<_> = line.split(' ').collect();
            if let Some(name) = fields[0].strip_prefix('@') {
                let data: Vec<u8> = (0..fields[2].len() / 2)
                    .map(|i| u8::from_str_radix(&fields[2][i * 2..i * 2 + 2], 16).unwrap())
                    .collect();
                let address = u64::from_str_radix(fields[1], 16).unwrap();
                memory.retain(|(old, ..)| *old != name);
                memory.push((name, address, data));
                continue;
            }
            let key = key(fields[0]);
            let resolved = resolve(&catalog, &key)
                .unwrap_or_else(|error| panic!("{compiler} {flag} {}: {error:?}", fields[0]));
            let codec = Codec::for_reading(&catalog, &resolved).unwrap();
            let (_, base, data) = memory.iter().find(|(name, ..)| *name == key.root).unwrap();
            let start = usize::try_from(resolved.address_candidate() - base).unwrap();
            // Reading never leaves the variable.
            let value = codec
                .decode(&data[start..start + codec.kind().bytes()])
                .unwrap();
            let expected: i64 = fields[1].parse().unwrap();
            let number = match value {
                RawValue::Unsigned(value) => i64::try_from(value).unwrap(),
                RawValue::Signed(value) => value,
                other => panic!("{other:?}"),
            };
            assert_eq!(number, expected, "{compiler} {flag} {line}");
            assert_eq!(codec.exact_number(value).unwrap(), expected as f64);
            let bitfield = !fields[0].ends_with("plain");
            assert_eq!(codec.bits().is_some(), bitfield, "{line}");
            if bitfield {
                assert_eq!(
                    codec.encode(value).unwrap_err(),
                    CodecError::UnsupportedRepresentation
                );
            }
            checked += 1;
        }
        assert_eq!(checked, 24 * 18);
        assert!(resolve(&catalog, &key("flags[1].fixed"))
            .unwrap()
            .read_only());
        let state = resolve(&catalog, &key("flags[1].state")).unwrap();
        let labels = enum_labels(&catalog, &state);
        let labels: Vec<_> = labels.iter().map(|l| (l.raw, l.label.as_str())).collect();
        assert_eq!(
            labels,
            [(0, "STANDBY"), (1, "READY"), (2, "FAULT"), (3, "LIMP")]
        );
        // Three bits at the start of a word need one byte.
        let low = resolve(&catalog, &key("flags[1].low")).unwrap();
        assert_eq!(low.byte_size(), 1);
    }
    fs::remove_dir_all(dir).unwrap();
}
