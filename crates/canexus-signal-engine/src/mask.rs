//! Character-presence masks: a sound, allocation-free candidate prefilter.
//!
//! Every searchable text has a 64-bit mask of folded character classes. A
//! query yields a *required* mask: bits that every matching text must have.
//! A record is skipped only if `text_mask & required != required`, which is
//! never true for a record the reference matcher would accept (no false
//! negatives). Non-ASCII characters whose case variants or simple case folds
//! are ASCII (for example U+212A KELVIN SIGN) set the bits of those ASCII
//! letters, so case-insensitive Unicode matching stays sound.

use crate::matcher::{Mode, Options};
use regex_syntax::hir::{Class, Hir, HirKind};

const DIGIT0: u32 = 26;
const UNDERSCORE: u32 = 36;
const DOT: u32 = 37;
const COLON: u32 = 38;
const OPEN: u32 = 39;
const CLOSE: u32 = 40;
const SPACE: u32 = 41;
const DASH: u32 = 42;
const NON_ASCII: u32 = 43;
const OTHER: u32 = 44;

/// Mask with the bits of all ten decimal digits.
pub const DIGITS: u64 = 0x3ff << DIGIT0;
/// Superset mask of any formatted array index suffix such as `[12][3]`.
pub const INDEX_SUFFIX: u64 = DIGITS | (1 << OPEN) | (1 << CLOSE) | (1 << OTHER);
/// Superset mask of any `0x…` uppercase hexadecimal address text.
pub const ADDRESS: u64 =
    DIGITS | (1 << (b'x' - b'a')) | 0b11_1111 /* a-f */;

fn ascii_bit(byte: u8) -> u32 {
    match byte {
        b'a'..=b'z' => u32::from(byte - b'a'),
        b'A'..=b'Z' => u32::from(byte - b'A'),
        b'0'..=b'9' => DIGIT0 + u32::from(byte - b'0'),
        b'_' => UNDERSCORE,
        b'.' => DOT,
        b':' => COLON,
        b'[' => OPEN,
        b']' => CLOSE,
        b' ' => SPACE,
        b'-' => DASH,
        _ => OTHER,
    }
}

/// Bits a text containing `ch` contributes (text side).
#[must_use]
pub fn char_bits(ch: char) -> u64 {
    if ch.is_ascii() {
        return 1 << ascii_bit(ch as u8);
    }
    let mut bits = 1 << NON_ASCII;
    for variant in ch
        .to_lowercase()
        .chain(ch.to_uppercase())
        .chain(simple_fold(ch))
    {
        if variant.is_ascii() {
            bits |= 1 << ascii_bit(variant as u8);
        }
    }
    bits
}

/// Non-ASCII characters whose simple case fold is an ASCII letter but whose
/// `to_lowercase` / `to_uppercase` does not cover the relation.
fn simple_fold(ch: char) -> Option<char> {
    match ch {
        '\u{17F}' => Some('s'),
        '\u{212A}' => Some('k'),
        _ => None,
    }
}

/// Bits a query character requires (query side). Returns zero when the
/// character could be matched by text whose mask does not contain its bit.
#[must_use]
pub fn required_char(ch: char) -> u64 {
    if ch.is_ascii() {
        return 1 << ascii_bit(ch as u8);
    }
    let ascii_variant = ch
        .to_lowercase()
        .chain(ch.to_uppercase())
        .chain(simple_fold(ch))
        .any(|variant| variant.is_ascii());
    if ascii_variant {
        0
    } else {
        1 << NON_ASCII
    }
}

/// Mask of a whole text.
#[must_use]
pub fn text_mask(text: &str) -> u64 {
    if text.is_ascii() {
        return text
            .bytes()
            .fold(0, |mask, byte| mask | 1 << ascii_bit(byte));
    }
    text.chars().fold(0, |mask, ch| mask | char_bits(ch))
}

/// Required mask of literal query text.
#[must_use]
pub fn required_text(text: &str) -> u64 {
    text.chars().fold(0, |mask, ch| mask | required_char(ch))
}

/// Required mask of a compiled query: every matching leaf, path or opted-in
/// field contains at least these character classes.
#[must_use]
pub fn required(input: &str, options: &Options) -> u64 {
    match options.mode {
        Mode::Fuzzy => required_text(&input.split_whitespace().collect::<String>()),
        Mode::Literal | Mode::Word | Mode::Exact | Mode::Prefix => required_text(input),
        Mode::Regex => regex_syntax::ParserBuilder::new()
            .case_insensitive(!options.case_sensitive)
            .nest_limit(48)
            .build()
            .parse(input)
            .map_or(0, |hir| required_hir(&hir)),
    }
}

/// Sound required-character analysis of a regex: concatenations require the
/// union of their parts, alternations the intersection, optional parts and
/// broad classes nothing.
fn required_hir(hir: &Hir) -> u64 {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => 0,
        HirKind::Literal(literal) => std::str::from_utf8(&literal.0).map_or(0, required_text),
        HirKind::Class(class) => required_class(class),
        HirKind::Repetition(repetition) if repetition.min >= 1 => required_hir(&repetition.sub),
        HirKind::Repetition(_) => 0,
        HirKind::Capture(capture) => required_hir(&capture.sub),
        HirKind::Concat(parts) => parts.iter().fold(0, |mask, part| mask | required_hir(part)),
        HirKind::Alternation(parts) => parts
            .iter()
            .map(required_hir)
            .reduce(|a, b| a & b)
            .unwrap_or(0),
    }
}

fn required_class(class: &Class) -> u64 {
    const MAX_CHARS: u32 = 64;
    let mut common = u64::MAX;
    let mut count = 0u32;
    match class {
        Class::Unicode(class) => {
            for range in class.iter() {
                let (start, end) = (u32::from(range.start()), u32::from(range.end()));
                count = count.saturating_add(end - start + 1);
                if count > MAX_CHARS {
                    return 0;
                }
                for value in start..=end {
                    let Some(ch) = char::from_u32(value) else {
                        return 0;
                    };
                    common &= char_bits(ch);
                }
            }
        }
        Class::Bytes(class) => {
            for range in class.iter() {
                count = count.saturating_add(u32::from(range.end() - range.start()) + 1);
                if count > MAX_CHARS {
                    return 0;
                }
                for byte in range.start()..=range.end() {
                    if !byte.is_ascii() {
                        return 0;
                    }
                    common &= 1 << ascii_bit(byte);
                }
            }
        }
    }
    if count == 0 {
        0
    } else {
        common
    }
}

/// True if a text with `mask` may satisfy `required`.
#[inline]
#[must_use]
pub const fn admits(mask: u64, required: u64) -> bool {
    mask & required == required
}

/// Filters a slice of masks into candidate positions. Processes eight masks
/// per step in a branch-free form that the compiler auto-vectorizes; used by
/// the flat candidate scan and the SIMD-versus-scalar benchmark.
pub fn admit_chunks(masks: &[u64], required: u64, out: &mut Vec<u32>) {
    let mut base = 0u32;
    let (chunks, remainder) = masks.as_chunks::<8>();
    for chunk in chunks {
        let mut bits = 0u8;
        for (lane, &mask) in chunk.iter().enumerate() {
            bits |= u8::from(mask & required == required) << lane;
        }
        while bits != 0 {
            let lane = bits.trailing_zeros();
            out.push(base + lane);
            bits &= bits - 1;
        }
        base += 8;
    }
    for (lane, &mask) in remainder.iter().enumerate() {
        if mask & required == required {
            out.push(base + lane as u32);
        }
    }
}

/// Scalar reference of [`admit_chunks`].
pub fn admit_scalar(masks: &[u64], required: u64, out: &mut Vec<u32>) {
    for (index, &mask) in masks.iter().enumerate() {
        if mask & required == required {
            out.push(index as u32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher::{Fields, Query};

    fn options(mode: Mode, case_sensitive: bool) -> Options {
        Options {
            mode,
            case_sensitive,
            ..Default::default()
        }
    }

    #[test]
    fn required_mask_never_rejects_a_reference_match() {
        let texts = [
            "engine.rpm",
            "Éngine::engine[4].targetRPM",
            "wheels[3].speed",
            "tgt\u{212A}elvin",
            "ſensor",
            "a-b c",
            "x_y:z",
            "日本語.値",
        ];
        let queries = [
            "rpm",
            "eng rpm",
            "kelvin",
            "sensor",
            r"wheels\[\d+\]\.speed$",
            r"(spe|rp)",
            r"e.?n",
            "a-b",
            "x_y:z",
            "値",
            r"[Kk]",
            r"\w+",
            "É",
        ];
        for mode in Mode::ALL {
            for case_sensitive in [false, true] {
                let opts = options(mode, case_sensitive);
                for query_text in queries {
                    let Ok(query) = Query::new(query_text, &opts) else {
                        continue;
                    };
                    let required = required(query_text, &opts);
                    for text in texts {
                        let fields = Fields {
                            path: text,
                            leaf: text,
                            ..Default::default()
                        };
                        if query.rank(&fields).is_some() {
                            assert!(
                                admits(text_mask(text), required),
                                "{mode:?} {case_sensitive} {query_text:?} rejected {text:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn regex_requirements_are_useful() {
        let opts = options(Mode::Regex, false);
        let r = required(r"wheels\[\d+\]\.speed$", &opts);
        assert!(!admits(text_mask("engine.rpm"), r));
        assert!(admits(text_mask("car.wheels[1].speed"), r));
        assert_eq!(required(r"a|b", &opts), 0);
        assert_eq!(required(r"x*", &opts), 0);
    }

    #[test]
    fn chunked_filter_equals_scalar() {
        let masks: Vec<u64> = (0..1003u64)
            .map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15))
            .collect();
        for required in [0, 1, 3, 0xff, 1 << 40] {
            let (mut a, mut b) = (Vec::new(), Vec::new());
            admit_chunks(&masks, required, &mut a);
            admit_scalar(&masks, required, &mut b);
            assert_eq!(a, b);
        }
    }
}
