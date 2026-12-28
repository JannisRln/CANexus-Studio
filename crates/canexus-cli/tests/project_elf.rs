//! Portable CLI acceptance for project-local offline ELF inspection.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "canexus-project-elf-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn project(&self, bytes: &[u8]) -> PathBuf {
        let path = self.0.join("canexus.toml");
        fs::write(
            &path,
            "schema_version = 1\n[project]\nname = \"same-ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
        )
        .unwrap();
        fs::write(self.0.join("firmware.elf"), bytes).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run(cwd: &Path, path: &Path, sub: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .current_dir(cwd)
        .args(["project", sub])
        .arg(path)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn success(output: &Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(output),
        stderr(output)
    );
    stdout(output)
}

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

fn dwarf_fixture(address: u32) -> Vec<u8> {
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

fn symbol_fixture() -> Vec<u8> {
    let mut bytes = elf_header(5, 1);
    append_section(
        &mut bytes,
        1,
        1,
        3,
        b"\0.shstrtab\0.data\0.strtab\0.symtab\0",
    );
    append_section(&mut bytes, 2, 11, 1, &[0; 16]);
    put(&mut bytes, 52 + 2 * 40 + 8, 3, 4);
    put(&mut bytes, 52 + 2 * 40 + 12, 0x3000, 4);
    append_section(&mut bytes, 3, 17, 3, b"\0counter\0\xffraw\0");
    let mut table = [0; 48];
    for (entry, name, address) in [(1, 1, 0x3000), (2, 9, 0x3004)] {
        let at = entry * 16;
        put(&mut table, at, name, 4);
        put(&mut table, at + 4, address, 4);
        put(&mut table, at + 8, 4, 4);
        table[at + 12] = 0x11;
        put(&mut table, at + 14, 2, 2);
    }
    append_section(&mut bytes, 4, 25, 2, &table);
    put(&mut bytes, 52 + 4 * 40 + 24, 3, 4);
    put(&mut bytes, 52 + 4 * 40 + 36, 16, 4);
    bytes
}

#[test]
fn dwarf_listing_filters_pages_and_keeps_unavailable_and_duplicate_entries() {
    let dir = Dir::new();
    let path = dir.project(&dwarf_fixture(0x2000));
    let full = success(&run(&dir.0, &path, "elf-list", &["0"]));
    assert!(full.contains("name=\"motor\" unit=\"motor.c\" scope=[]"));
    assert!(full.contains("name=\"register_only\""));
    assert!(full.contains("DynamicOrUnsupported"));
    assert!(full.contains("summary: matched=6 shown=6 offset=0"));
    let first = success(&run(
        &dir.0,
        &path,
        "elf-list",
        &["0", "--filter", "duplicate", "--limit", "1"],
    ));
    let second = success(&run(
        &dir.0,
        &path,
        "elf-list",
        &[
            "0",
            "--filter",
            "duplicate",
            "--limit",
            "1",
            "--offset",
            "1",
        ],
    ));
    assert!(first.contains("summary: matched=2 shown=1 offset=0"));
    assert!(second.contains("summary: matched=2 shown=1 offset=1"));
    assert!(first.contains("StaticCandidate(8200)"));
    assert!(second.contains("StaticCandidate(8204)"));
    let empty = success(&run(&dir.0, &path, "elf-list", &["0", "--offset", "99"]));
    assert!(empty.contains("summary: matched=6 shown=0 offset=99"));
}

#[test]
fn build_information_names_what_the_firmware_states() {
    let dir = Dir::new();
    let path = dir.project(&dwarf_fixture(0x2000));
    let info = success(&run(&dir.0, &path, "elf-info", &["0"]));
    assert!(info.contains("target=Machine 0x0 · 32 bit · little endian machine=0 flags=0x0"));
    assert!(info.contains("compiler=Compiler not named · DWARF"));
    assert!(info.contains("note: 1 unit does not name its compiler."));
    assert!(info.contains("summary: units=1 groups=1"));
    assert_eq!(
        run(&dir.0, &path, "elf-info", &["0", "--all"])
            .status
            .code(),
        Some(2)
    );
    let demo = dir.project(include_bytes!(
        "../../canexus-studio/assets/demo-firmware/demo_ecu.elf"
    ));
    let info = success(&run(&dir.0, &demo, "elf-info", &["0"]));
    assert!(info.contains("target=TriCore · 32 bit · little endian machine=44"));
    assert!(info.contains("compiler=Clang 18.1.3 · DWARF 2 · 1 unit address-size=4"));
    let field = ["0", "fault_list", "--member", "severity"];
    assert_eq!(
        run(&dir.0, &demo, "elf-resolve", &field).status.code(),
        Some(1)
    );
    let field = [
        "0",
        "fault_memory",
        "--element",
        "1",
        "--member",
        "severity",
    ];
    let resolved = success(&run(&dir.0, &demo, "elf-resolve", &field));
    assert!(resolved.contains(" first-bit=1 bit-size=3"), "{resolved}");
}

#[test]
fn exact_member_resolution_and_independent_worktrees() {
    let a = Dir::new();
    let b = Dir::new();
    let unrelated = Dir::new();
    let pa = a.project(&dwarf_fixture(0x2000));
    let pb = b.project(&dwarf_fixture(0x4000));
    let args = [
        "0",
        "motor",
        "--unit",
        "motor.c",
        "--root-scope",
        "--member",
        "speed",
    ];
    let left = success(&run(&unrelated.0, &pa, "elf-resolve", &args));
    let right = success(&run(&unrelated.0, &pb, "elf-resolve", &args));
    assert!(left.contains("address-candidate=0x2004 size=4 type=BaseType"));
    assert!(right.contains("address-candidate=0x4004 size=4 type=BaseType"));
    assert!(!left.contains("0x4004"));
    assert!(left.contains("not XCP bindings"));
    assert_eq!(fs::read_dir(&a.0).unwrap().count(), 2);
    assert_eq!(fs::read_dir(&b.0).unwrap().count(), 2);
}

#[test]
fn compilation_unit_scope_and_packed_array_selectors_are_exact() {
    let dir = Dir::new();
    let (mut info, abbreviations) = dwarf_unit(0x2000, b"motor.c");
    let (other, _) = dwarf_unit(0x4000, b"other.c");
    info.extend_from_slice(&other);
    let path = dir.project(&dwarf_elf(&info, &abbreviations));
    let ambiguous = run(&dir.0, &path, "elf-resolve", &["0", "motor"]);
    assert_eq!(ambiguous.status.code(), Some(1));
    assert!(stderr(&ambiguous).contains("AmbiguousVariable"));
    let root = success(&run(
        &dir.0,
        &path,
        "elf-resolve",
        &[
            "0",
            "motor",
            "--unit",
            "other.c",
            "--root-scope",
            "--member",
            "speed",
        ],
    ));
    assert!(root.contains("address-candidate=0x4004 size=4"));
    let scoped = success(&run(
        &dir.0,
        &path,
        "elf-resolve",
        &[
            "0", "motor", "--unit", "motor.c", "--scope", "control", "--member", "speed",
        ],
    ));
    assert!(scoped.contains("scope=[\"control\"]"));
    assert!(scoped.contains("address-candidate=0x2034 size=4"));
    let array = success(&run(
        &dir.0,
        &path,
        "elf-resolve",
        &["0", "table", "--unit", "motor.c", "--element", "1,2"],
    ));
    assert!(array.contains("address-candidate=0x2024 size=4"));
    let outside = run(
        &dir.0,
        &path,
        "elf-resolve",
        &["0", "table", "--unit", "motor.c", "--element", "2,0"],
    );
    assert_eq!(outside.status.code(), Some(1));
    assert!(stderr(&outside).contains("InvalidBounds"));
    assert!(outside.stdout.is_empty());
}

#[test]
fn ambiguous_missing_and_unavailable_symbols_fail_without_a_candidate() {
    let dir = Dir::new();
    let path = dir.project(&dwarf_fixture(0x2000));
    for (root, expected) in [
        ("duplicate", "AmbiguousVariable"),
        ("missing", "MissingVariable"),
        ("register_only", "UnavailableLocation"),
    ] {
        let result = run(&dir.0, &path, "elf-resolve", &["0", root]);
        assert_eq!(result.status.code(), Some(1), "{}", stderr(&result));
        assert!(stderr(&result).contains(expected));
        assert!(result.stdout.is_empty());
    }
}

#[test]
fn stripped_elf_symbol_table_and_raw_names_are_explicit() {
    let dir = Dir::new();
    let path = dir.project(&symbol_fixture());
    let dwarf = success(&run(&dir.0, &path, "elf-list", &["0"]));
    assert!(dwarf.contains("DWARF unavailable or empty"));
    let symbols = success(&run(&dir.0, &path, "elf-list", &["0", "--table", "elf"]));
    assert!(symbols.contains("table=elf source=Static"));
    assert!(symbols.contains("name=\"counter\""));
    assert!(symbols.contains("name=\"\\xffraw\""));
    assert!(symbols.contains("type=unavailable"));
    assert!(symbols.contains("summary: matched=2 shown=2 offset=0"));
}

#[test]
fn invalid_options_missing_resources_and_malformed_elf_fail_cleanly() {
    let dir = Dir::new();
    let path = dir.project(&dwarf_fixture(0x2000));
    for args in [
        vec!["0", "--limit", "0"],
        vec!["0", "--limit", "1001"],
        vec!["0", "--offset"],
        vec!["0", "--table", "auto"],
        vec!["0", "--filter", "x", "--filter", "y"],
        vec!["not-an-index"],
    ] {
        let output = run(&dir.0, &path, "elf-list", &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
    }
    let missing = run(&dir.0, &path, "elf-list", &["1"]);
    assert_eq!(missing.status.code(), Some(1));
    fs::write(dir.0.join("firmware.elf"), b"broken").unwrap();
    let broken = run(&dir.0, &path, "elf-list", &["0"]);
    assert_eq!(broken.status.code(), Some(1));
    assert!(broken.stdout.is_empty());
    fs::remove_file(dir.0.join("firmware.elf")).unwrap();
    let missing = run(&dir.0, &path, "elf-list", &["0"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
}

#[cfg(unix)]
#[test]
fn linked_elf_is_read_through_the_link() {
    let dir = Dir::new();
    let foreign = Dir::new();
    let path = dir.project(&dwarf_fixture(0x2000));
    foreign.project(&dwarf_fixture(0x4000));
    fs::remove_file(dir.0.join("firmware.elf")).unwrap();
    std::os::unix::fs::symlink(foreign.0.join("firmware.elf"), dir.0.join("firmware.elf")).unwrap();
    let result = run(&dir.0, &path, "elf-list", &["0"]);
    assert_eq!(result.status.code(), Some(0));
    assert!(!result.stdout.is_empty());
}

fn compare_run(
    cwd: &Path,
    before: &Path,
    before_index: &str,
    after: &Path,
    after_index: &str,
    selector: &[&str],
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_canexus-cli"))
        .current_dir(cwd)
        .args(["project", "elf-compare"])
        .arg(before)
        .arg(before_index)
        .arg(after)
        .arg(after_index)
        .args(selector)
        .output()
        .unwrap()
}

fn typed_fixture(address: u32, encoding: u8) -> Vec<u8> {
    let (mut info, abbreviations) = dwarf_unit(address, b"motor.c");
    let base_name = b"uint32_t\0";
    let at = info
        .windows(base_name.len())
        .position(|window| window == base_name)
        .unwrap();
    info[at + base_name.len() + 1] = encoding;
    dwarf_elf(&info, &abbreviations)
}

#[test]
fn compare_two_worktrees_reports_relocation_and_changed_representation() {
    let a = Dir::new();
    let b = Dir::new();
    let cwd = Dir::new();
    let pa = a.project(&dwarf_fixture(0x2000));
    let pb = b.project(&dwarf_fixture(0x4000));
    let selector = [
        "motor",
        "--unit",
        "motor.c",
        "--root-scope",
        "--member",
        "speed",
    ];
    let report = success(&compare_run(&cwd.0, &pa, "0", &pb, "0", &selector));
    assert!(report.contains("before address-candidate=0x2004"));
    assert!(report.contains("after address-candidate=0x4004"));
    assert!(report.contains("outcome=AddressOnly"));
    assert!(report.contains("not XCP bindings"));
    let same = success(&compare_run(&cwd.0, &pa, "0", &pa, "0", &selector));
    assert!(same.contains("outcome=Unchanged"));
    fs::write(b.0.join("firmware.elf"), typed_fixture(0x4000, 5)).unwrap();
    let changed = compare_run(&cwd.0, &pa, "0", &pb, "0", &selector);
    assert_eq!(changed.status.code(), Some(1));
    assert!(stdout(&changed).contains("outcome=TypeOrLayoutChanged"));
    assert_eq!(fs::read_dir(&a.0).unwrap().count(), 2);
    assert_eq!(fs::read_dir(&b.0).unwrap().count(), 2);
}

#[test]
fn compare_explicit_indices_and_independent_resolution_failures() {
    let dir = Dir::new();
    let path = dir.project(&dwarf_fixture(0x2000));
    fs::write(
        &path,
        "schema_version = 1\n[project]\nname = \"same-ecu\"\n[resources]\nelf = [\"firmware.elf\", \"second.elf\"]\n",
    )
    .unwrap();
    fs::write(dir.0.join("second.elf"), dwarf_fixture(0x3000)).unwrap();
    let report = success(&compare_run(
        &dir.0,
        &path,
        "0",
        &path,
        "1",
        &["table", "--element", "1,2"],
    ));
    assert!(report.contains("after elf-index=1"));
    assert!(report.contains("outcome=AddressOnly"));
    let unresolved = compare_run(&dir.0, &path, "0", &path, "1", &["duplicate"]);
    assert_eq!(unresolved.status.code(), Some(1));
    let report = stdout(&unresolved);
    assert!(report.contains("before resolution-error=AmbiguousVariable"));
    assert!(report.contains("after resolution-error=AmbiguousVariable"));
    assert!(report.contains("outcome=Unresolved"));
    fs::write(dir.0.join("second.elf"), symbol_fixture()).unwrap();
    let one_sided = compare_run(&dir.0, &path, "0", &path, "1", &["table"]);
    assert_eq!(one_sided.status.code(), Some(1));
    let report = stdout(&one_sided);
    assert!(report.contains("before address-candidate=0x2010"));
    assert!(report.contains("after resolution-error=MissingVariable"));
    assert!(report.contains("outcome=Unresolved"));
}

#[test]
fn compare_invalid_second_input_never_emits_a_partial_report() {
    let a = Dir::new();
    let b = Dir::new();
    let pa = a.project(&dwarf_fixture(0x2000));
    let pb = b.project(b"malformed");
    let result = compare_run(&a.0, &pa, "0", &pb, "0", &["table"]);
    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty());
    assert!(stderr(&result).contains("after DWARF catalog"));
    let absent = compare_run(&a.0, &pa, "0", &pb, "1", &["table"]);
    assert_eq!(absent.status.code(), Some(1));
    assert!(absent.stdout.is_empty());
    assert!(stderr(&absent).contains("after: resources.elf[1]"));
    let invalid = compare_run(&a.0, &pa, "0", &pb, "0", &["table", "--element"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
}
