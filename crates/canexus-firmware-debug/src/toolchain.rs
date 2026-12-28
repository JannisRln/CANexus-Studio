//! Compiler and target evidence of an artifact, per compilation unit.
//!
//! Everything here is what the ELF header and the units say about
//! themselves. It is information for people and a key to group units by; no
//! layout is derived from a compiler name or an option. The layout of a type
//! always comes from the DWARF of the unit that defines it.

use crate::dwarf::{ArtifactContext, Catalog, CompilationContext, DieId, Fact};
use std::collections::BTreeMap;
use std::fmt;

/// Compiler families whose producer text is understood.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Family {
    /// GCC and the GNU assembler, also as part of a vendor toolchain.
    Gnu,
    /// Clang, also as part of a vendor toolchain.
    Clang,
    /// Any other compiler. Its text is shown as it is.
    Other,
}

/// What the producer text of a unit says.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Compiler<'a> {
    /// The unchanged text.
    pub text: &'a str,
    pub family: Family,
    /// Version as written, for example `13.3.0`.
    pub version: Option<&'a str>,
    /// Language or tool GCC names, for example `C17` or `AS`.
    pub language: Option<&'a str>,
    /// Recorded command line options; empty if the compiler recorded none.
    options: &'a str,
}

/// Options that change the size, signedness or place of data.
const LAYOUT_OPTIONS: [&str; 26] = [
    "-fshort-enums",
    "-fno-short-enums",
    "-fpack-struct",
    "-fno-pack-struct",
    "-fshort-wchar",
    "-fno-short-wchar",
    "-fsigned-char",
    "-fno-signed-char",
    "-funsigned-char",
    "-fno-unsigned-char",
    "-fsigned-bitfields",
    "-funsigned-bitfields",
    "-fshort-double",
    "-fms-extensions",
    "-mms-bitfields",
    "-mno-ms-bitfields",
    "-malign-double",
    "-mabi",
    "-mfloat-abi",
    "-mdouble",
    "-mlong-double",
    "-mstructure-size-boundary",
    "-m16",
    "-m32",
    "-m64",
    "-mx32",
];

impl<'a> Compiler<'a> {
    /// Reads a producer text. Unknown texts are kept, never guessed at.
    #[must_use]
    pub fn parse(text: &'a str) -> Self {
        let text = text.trim();
        let starts_with_digit = |word: &&str| word.starts_with(|c: char| c.is_ascii_digit());
        let mut compiler = Self {
            text,
            family: Family::Other,
            version: None,
            language: None,
            options: "",
        };
        let rest = if let Some(rest) = text.strip_prefix("GNU ") {
            compiler.family = Family::Gnu;
            // "GNU C17 13.3.0 -O2", "GNU AS 2.42".
            compiler.language = rest
                .split_whitespace()
                .next()
                .filter(|word| !starts_with_digit(word));
            compiler.version = rest.split_whitespace().find(starts_with_digit);
            rest
        } else if let Some((_, rest)) = text.split_once("clang version ") {
            compiler.family = Family::Clang;
            compiler.version = rest.split_whitespace().next().filter(starts_with_digit);
            rest
        } else {
            return compiler;
        };
        compiler.options = rest.find(" -").map_or("", |at| &rest[at + 1..]);
        compiler
    }

    /// Recorded options that change the size, signedness or place of data, in
    /// the order of the command line.
    pub fn layout_options(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        self.options.split_whitespace().filter(|option| {
            let name = option.split_once('=').map_or(*option, |(name, _)| name);
            LAYOUT_OPTIONS.contains(&name)
        })
    }

    /// True for hand written assembler code, which defines no data types.
    #[must_use]
    pub fn is_assembler(&self) -> bool {
        self.family == Family::Gnu && self.language == Some("AS")
    }
}

impl fmt::Display for Compiler<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.family {
            Family::Gnu if self.is_assembler() => "GNU assembler",
            Family::Gnu => "GCC",
            Family::Clang => "Clang",
            Family::Other => return f.write_str(self.text),
        };
        f.write_str(name)?;
        if let Some(version) = self.version {
            write!(f, " {version}")?;
        }
        match self.language {
            Some(language) if !self.is_assembler() => write!(f, " ({language})"),
            _ => Ok(()),
        }
    }
}

/// Compiler of a unit: missing if it is not named, unsupported if the text
/// cannot be read.
#[must_use]
pub fn compiler<'a>(unit: &CompilationContext<'a>) -> Fact<Compiler<'a>> {
    match unit.producer {
        Fact::Missing => Fact::Missing,
        Fact::Unsupported => Fact::Unsupported,
        Fact::Value(raw) => match std::str::from_utf8(raw) {
            Ok(text) if text.trim().is_empty() => Fact::Missing,
            Ok(text) => Fact::Value(Compiler::parse(text)),
            Err(_) => Fact::Unsupported,
        },
    }
}

/// Units that were built alike.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Group<'a> {
    /// Compiler of the first unit. Options without influence on the layout
    /// may differ inside the group.
    pub compiler: Fact<Compiler<'a>>,
    pub layout_options: Vec<&'a str>,
    pub dwarf_version: u16,
    pub address_size: u8,
    pub units: usize,
    /// First unit of the group.
    pub first: DieId,
}

impl Group<'_> {
    /// One line for people: compiler, layout options, DWARF version.
    #[must_use]
    pub fn label(&self) -> String {
        use std::fmt::Write as _;
        let mut text = match self.compiler {
            Fact::Value(compiler) => compiler.to_string(),
            Fact::Missing => "Compiler not named".into(),
            Fact::Unsupported => "Compiler name not readable".into(),
        };
        for option in &self.layout_options {
            text.push(' ');
            text.push_str(option);
        }
        let _ = write!(
            text,
            " · DWARF {} · {} {}",
            self.dwarf_version,
            self.units,
            if self.units == 1 { "unit" } else { "units" }
        );
        text
    }
}

/// Something about the build a person should know.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Finding {
    /// Units that do not name their compiler.
    UnknownCompiler { units: usize },
    /// Units compiled with different compilers or versions.
    MixedCompilers,
    /// Units compiled with different options that change the data layout.
    MixedLayoutOptions,
    /// Units with different address widths.
    MixedAddressSizes,
    /// Units with wider addresses than the ELF file can have.
    AddressTooWide { units: usize },
}

impl Finding {
    /// True if two facts exclude each other; the others are only notes.
    #[must_use]
    pub const fn is_conflict(self) -> bool {
        matches!(self, Self::AddressTooWide { .. })
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownCompiler { units: 1 } => f.write_str("1 unit does not name its compiler."),
            Self::UnknownCompiler { units } => {
                write!(f, "{units} units do not name their compiler.")
            }
            Self::MixedCompilers => {
                f.write_str("The units come from different compilers or versions.")
            }
            Self::MixedLayoutOptions => f.write_str(
                "The units use different options for the data layout. Each type is read as its own unit describes it.",
            ),
            Self::MixedAddressSizes => f.write_str("The units have different address widths."),
            Self::AddressTooWide { units: 1 } => {
                f.write_str("1 unit has wider addresses than this ELF file can have.")
            }
            Self::AddressTooWide { units } => write!(
                f,
                "{units} units have wider addresses than this ELF file can have."
            ),
        }
    }
}

/// Target and compilers of one artifact.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Toolchain<'a> {
    pub target: ArtifactContext,
    /// Largest group first.
    pub groups: Vec<Group<'a>>,
    pub findings: Vec<Finding>,
}

type Key<'a> = (
    // Missing, unreadable, or family with its texts.
    u8,
    Option<(Family, Option<&'a str>, Option<&'a str>, &'a str)>,
    Vec<&'a str>,
    u16,
    u8,
);

impl<'a> Toolchain<'a> {
    #[must_use]
    pub fn of(catalog: &Catalog<'a>) -> Self {
        let target = catalog.artifact_context();
        let mut groups: BTreeMap<Key<'a>, Group<'a>> = BTreeMap::new();
        for unit in catalog.units() {
            let compiler = compiler(unit);
            let (state, name, layout_options) = match compiler {
                Fact::Missing => (0, None, Vec::new()),
                Fact::Unsupported => (1, None, Vec::new()),
                Fact::Value(c) => (
                    2,
                    Some((
                        c.family,
                        c.version,
                        c.language,
                        if c.family == Family::Other {
                            c.text
                        } else {
                            ""
                        },
                    )),
                    c.layout_options().collect(),
                ),
            };
            groups
                .entry((
                    state,
                    name,
                    layout_options.clone(),
                    unit.dwarf_version,
                    unit.address_size,
                ))
                .or_insert(Group {
                    compiler,
                    layout_options,
                    dwarf_version: unit.dwarf_version,
                    address_size: unit.address_size,
                    units: 0,
                    first: unit.root,
                })
                .units += 1;
        }
        let mut groups: Vec<_> = groups.into_values().collect();
        groups.sort_by_key(|group| (std::cmp::Reverse(group.units), group.first));
        let findings = findings(&groups, target);
        Self {
            target,
            groups,
            findings,
        }
    }

    /// Target as the ELF header names it, for example
    /// `TriCore · 32 bit · little endian`.
    #[must_use]
    pub fn target_label(&self) -> String {
        let machine = machine_name(self.target.machine).map_or_else(
            || format!("Machine 0x{:X}", self.target.machine),
            str::to_owned,
        );
        let order = match self.target.byte_order {
            crate::ByteOrder::LittleEndian => "little endian",
            crate::ByteOrder::BigEndian => "big endian",
        };
        let bits = u16::from(self.target.elf_address_bytes) * 8;
        format!("{machine} · {bits} bit · {order}")
    }
}

fn findings(groups: &[Group<'_>], target: ArtifactContext) -> Vec<Finding> {
    let units = |matches: &dyn Fn(&Group<'_>) -> bool| -> usize {
        groups
            .iter()
            .filter(|group| matches(group))
            .map(|group| group.units)
            .sum()
    };
    let mut found = Vec::new();
    let wide = units(&|group| group.address_size > target.elf_address_bytes);
    if wide > 0 {
        found.push(Finding::AddressTooWide { units: wide });
    }
    let unknown = units(&|group| !matches!(group.compiler, Fact::Value(_)));
    if unknown > 0 {
        found.push(Finding::UnknownCompiler { units: unknown });
    }
    let differ = |same: &dyn Fn(&Group<'_>, &Group<'_>) -> bool| {
        // Assembler units define no data types.
        let mut compiled = groups
            .iter()
            .filter(|group| matches!(group.compiler, Fact::Value(c) if !c.is_assembler()));
        compiled
            .next()
            .is_some_and(|first| compiled.any(|group| !same(first, group)))
    };
    if differ(&|a, b| match (a.compiler, b.compiler) {
        (Fact::Value(a), Fact::Value(b)) => {
            a.family == b.family
                && a.version == b.version
                && (a.family != Family::Other || a.text == b.text)
        }
        _ => true,
    }) {
        found.push(Finding::MixedCompilers);
    }
    if differ(&|a, b| a.layout_options == b.layout_options) {
        found.push(Finding::MixedLayoutOptions);
    }
    if groups
        .iter()
        .any(|group| group.address_size != groups[0].address_size)
    {
        found.push(Finding::MixedAddressSizes);
    }
    found
}

/// Name of an ELF machine number (`e_machine`), if it is a known target.
#[must_use]
pub const fn machine_name(machine: u16) -> Option<&'static str> {
    Some(match machine {
        3 => "x86",
        4 => "Motorola 68000",
        8 => "MIPS",
        20 => "PowerPC",
        21 => "PowerPC 64",
        36 | 87 => "V850/RH850",
        40 => "Arm",
        42 => "SuperH",
        44 => "TriCore",
        62 => "x86-64",
        83 => "AVR",
        94 => "Xtensa",
        105 => "MSP430",
        116 => "C166",
        117 => "M16C",
        120 => "M32C",
        140 => "TI C6000",
        141 => "TI C2000",
        173 => "RX",
        183 => "Arm 64",
        197 => "RL78",
        243 => "RISC-V",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(text: &str) -> Vec<&str> {
        Compiler::parse(text).layout_options().collect()
    }

    #[test]
    fn producer_texts_are_read_as_written() {
        let gcc = "GNU C17 13.3.0 -mtune=generic -march=x86-64 -g -fshort-enums -funsigned-char -fcf-protection";
        let compiler = Compiler::parse(gcc);
        assert_eq!(compiler.to_string(), "GCC 13.3.0 (C17)");
        assert_eq!(options(gcc), ["-fshort-enums", "-funsigned-char"]);
        let vendor = "GNU C 4.9.4 build on 2019-06-07 -mcpu=tc27xx -fpack-struct=2 -mabi=eabi";
        assert_eq!(Compiler::parse(vendor).to_string(), "GCC 4.9.4 (C)");
        assert_eq!(options(vendor), ["-fpack-struct=2", "-mabi=eabi"]);
        let assembler = Compiler::parse("GNU AS 2.42");
        assert!(assembler.is_assembler());
        assert_eq!(assembler.to_string(), "GNU assembler 2.42");
        let clang = "Ubuntu clang version 18.1.3 (1ubuntu1) /usr/lib/llvm-18/bin/clang -grecord-command-line -fshort-enums -g";
        assert_eq!(Compiler::parse(clang).to_string(), "Clang 18.1.3");
        assert_eq!(options(clang), ["-fshort-enums"]);
        // An unknown compiler is shown, but nothing is concluded from it.
        let other = Compiler::parse("Example C compiler v6.3r1 -fshort-enums");
        assert_eq!(other.family, Family::Other);
        assert_eq!(other.version, None);
        assert_eq!(other.to_string(), "Example C compiler v6.3r1 -fshort-enums");
        assert_eq!(other.layout_options().count(), 0);
        for incomplete in ["GNU ", "GNU C", "clang version ", "clang version trunk", ""] {
            assert_eq!(Compiler::parse(incomplete).version, None, "{incomplete}");
        }
    }

    fn group(text: Option<&'static str>, address_size: u8, units: usize) -> Group<'static> {
        let compiler = text.map_or(Fact::Missing, |text| Fact::Value(Compiler::parse(text)));
        Group {
            compiler,
            layout_options: match compiler {
                Fact::Value(compiler) => compiler.layout_options().collect(),
                _ => Vec::new(),
            },
            dwarf_version: 4,
            address_size,
            units,
            first: DieId(0),
        }
    }

    #[test]
    fn only_real_differences_are_reported() {
        let target = ArtifactContext {
            elf_address_bytes: 4,
            machine: 44,
            flags: 0,
            byte_order: crate::ByteOrder::LittleEndian,
        };
        let c = || group(Some("GNU C17 13.3.0 -O2"), 4, 5);
        // The language and the assembler do not make a mixed build.
        let cpp = group(Some("GNU C++17 13.3.0 -O0"), 4, 1);
        let assembler = group(Some("GNU AS 2.42"), 4, 1);
        assert_eq!(findings(&[c(), cpp, assembler], target), []);
        assert_eq!(findings(&[], target), []);
        let short = group(Some("GNU C17 13.3.0 -fshort-enums"), 4, 1);
        assert_eq!(
            findings(&[c(), short], target),
            [Finding::MixedLayoutOptions]
        );
        let older = group(Some("GNU C11 9.4.0"), 4, 1);
        assert_eq!(findings(&[c(), older], target), [Finding::MixedCompilers]);
        let found = findings(&[c(), group(None, 8, 2)], target);
        assert_eq!(
            found,
            [
                Finding::AddressTooWide { units: 2 },
                Finding::UnknownCompiler { units: 2 },
                Finding::MixedAddressSizes,
            ]
        );
        assert!(found[0].is_conflict() && !found[1].is_conflict());
        // 16 bit addresses in a 32 bit file are usual on small targets.
        assert_eq!(findings(&[group(Some("GNU C 9.4.0"), 2, 1)], target), []);
    }
}
