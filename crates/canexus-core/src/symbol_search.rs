//! Offline symbol queries. Compile once per worker request, then check
//! cancellation between records. No addresses are resolved by the matcher.

pub mod a2l;

use regex::{Regex, RegexBuilder};
use std::ops::Range;

pub const MAX_QUERY_BYTES: usize = 512;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Fuzzy,
    Literal,
    Word,
    Regex,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub case_sensitive: bool,
    pub types: bool,
    pub units: bool,
    pub addresses: bool,
    pub descriptions: bool,
}

/// Providers supply bounded catalog strings, with the qualified path ending
/// in the leaf name. Addresses must come from the inspected generation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Fields<'a> {
    pub leaf: &'a str,
    pub path: &'a str,
    pub ty: &'a str,
    pub unit: &'a str,
    pub address: &'a str,
    pub description: &'a str,
    pub aliases: &'a [String],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hit {
    /// Lower is better. Break ties with the exact qualified identity.
    pub rank: u32,
    /// Non-overlapping UTF-8 byte ranges within the qualified path.
    pub spans: Vec<Range<usize>>,
    pub evidence: String,
}

#[derive(Debug)]
pub struct Query {
    options: Options,
    pattern: Option<Regex>,
    terms: Vec<Regex>,
    subsequence: Vec<char>,
}

impl Query {
    pub fn new(input: &str, options: &Options) -> Result<Self, String> {
        if input.len() > MAX_QUERY_BYTES {
            return Err(format!("Search exceeds {MAX_QUERY_BYTES} UTF-8 bytes"));
        }
        let compile = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(!options.case_sensitive)
                .size_limit(1024 * 1024)
                .dfa_size_limit(1024 * 1024)
                .nest_limit(48)
                .build()
                .map_err(|error| error.to_string())
        };
        let mut terms = Vec::new();
        let mut subsequence = Vec::new();
        let input = if options.mode == Mode::Fuzzy {
            input.trim()
        } else {
            input
        };
        let pattern = if input.is_empty() {
            None
        } else if options.mode == Mode::Regex {
            Some(compile(input)?)
        } else {
            if options.mode == Mode::Fuzzy {
                let words: Vec<_> = input.split_whitespace().collect();
                if words.len() > 16 {
                    return Err("Use at most 16 fuzzy terms".into());
                }
                if words.len() > 1 {
                    for word in &words {
                        terms.push(compile(&regex::escape(word))?);
                    }
                }
                subsequence.extend(words.into_iter().flat_map(str::chars));
            }
            Some(compile(&regex::escape(input))?)
        };
        Ok(Self {
            options: options.clone(),
            pattern,
            terms,
            subsequence,
        })
    }

    fn direct(&self, value: &str) -> Option<Range<usize>> {
        let pattern = self.pattern.as_ref()?;
        if self.options.mode != Mode::Word {
            return pattern.find(value).map(|m| m.range());
        }
        // Advance one character on a rejected match to preserve overlaps.
        let mut offset = 0;
        while let Some(m) = pattern.find_at(value, offset) {
            if boundary(value, m.start()) && boundary(value, m.end()) {
                return Some(m.range());
            }
            offset = m.start() + value[m.start()..].chars().next()?.len_utf8();
        }
        None
    }

    fn fuzzy(&self, value: &str, details: bool) -> Option<(u32, Vec<Range<usize>>)> {
        if self.subsequence.is_empty() {
            return None;
        }
        if !self.terms.is_empty() {
            let mut cursor = 0;
            let mut spans = Vec::new();
            let mut matched = 0;
            let mut matched_bytes = 0;
            for term in &self.terms {
                let Some(m) = term.find_at(value, cursor) else {
                    break;
                };
                cursor = m.end();
                matched += 1;
                matched_bytes += m.len();
                if details {
                    spans.push(m.range());
                }
            }
            if matched == self.terms.len() {
                let gap = cursor - matched_bytes;
                return Some((4 + gap.min(4096) as u32, spans));
            }
        }
        let mut chars = value.char_indices();
        let mut spans: Vec<Range<usize>> = Vec::new();
        let mut gap = 0usize;
        let mut previous_end = None;
        for &wanted in &self.subsequence {
            let (at, ch) = chars.find(|&(_, ch)| {
                ch == wanted
                    || (!self.options.case_sensitive
                        && (ch.eq_ignore_ascii_case(&wanted)
                            || (!ch.is_ascii() && ch.to_lowercase().eq(wanted.to_lowercase()))))
            })?;
            let end = at + ch.len_utf8();
            if let Some(previous) = previous_end {
                gap += at - previous;
            }
            if details {
                if let Some(last) = spans.last_mut().filter(|last| at == last.end) {
                    last.end = end;
                } else {
                    spans.push(at..end);
                }
            }
            previous_end = Some(end);
        }
        Some((10 + gap.min(4096) as u32, spans))
    }

    /// Match and collect display evidence for a visible result.
    pub fn matches(&self, fields: &Fields<'_>) -> Option<Hit> {
        self.match_inner(fields, true)
    }

    /// Return the same rank without allocating highlight spans or evidence.
    pub fn rank(&self, fields: &Fields<'_>) -> Option<u32> {
        self.match_inner(fields, false).map(|hit| hit.rank)
    }

    fn match_inner(&self, fields: &Fields<'_>, details: bool) -> Option<Hit> {
        if self.pattern.is_none() {
            return Some(Hit {
                rank: 0,
                spans: vec![],
                evidence: String::new(),
            });
        }
        let mut best = None;
        if let Some(range) = self.direct(fields.leaf) {
            let exact = range.len() == fields.leaf.len();
            let spans = if details {
                fields
                    .path
                    .strip_suffix(fields.leaf)
                    .map(|prefix| {
                        std::iter::once(prefix.len() + range.start..prefix.len() + range.end)
                            .collect()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            best = Some(Hit {
                rank: if exact { 0 } else { 1 },
                spans,
                evidence: if details {
                    if exact { "Exact leaf" } else { "Leaf" }.into()
                } else {
                    String::new()
                },
            });
        } else if let Some(range) = self.direct(fields.path) {
            best = Some(Hit {
                rank: 2,
                spans: if details { vec![range] } else { Vec::new() },
                evidence: if details {
                    "Path".into()
                } else {
                    String::new()
                },
            });
        } else if let Some((rank, spans)) = self.fuzzy(fields.path, details) {
            best = Some(Hit {
                rank,
                spans,
                evidence: if details {
                    "Fuzzy path".into()
                } else {
                    String::new()
                },
            });
        }
        if best.as_ref().is_some_and(|hit| hit.rank <= 2) {
            return best;
        }
        let extra = [
            (self.options.types, "Type", fields.ty),
            (self.options.units, "Unit", fields.unit),
            (self.options.addresses, "Address", fields.address),
            (self.options.descriptions, "Description", fields.description),
        ];
        for (label, value) in fields
            .aliases
            .iter()
            .map(|name| ("Alias", name.as_str()))
            .chain(
                extra
                    .into_iter()
                    .filter(|(on, _, _)| *on)
                    .map(|(_, label, value)| (label, value)),
            )
        {
            if value.is_empty() {
                continue;
            }
            let rank = if self.direct(value).is_some() {
                3
            } else if let Some((score, _)) = self.fuzzy(value, false) {
                score + 1
            } else {
                continue;
            };
            if best.as_ref().is_none_or(|hit| rank < hit.rank) {
                best = Some(Hit {
                    rank,
                    spans: vec![],
                    evidence: if details {
                        format!("{label}: {value}")
                    } else {
                        String::new()
                    },
                });
            }
        }
        best
    }
}

fn boundary(value: &str, at: usize) -> bool {
    let (left, right) = value.split_at(at);
    let Some(a) = left.chars().next_back() else {
        return true;
    };
    let mut next = right.chars();
    let Some(b) = next.next() else { return true };
    !a.is_alphanumeric()
        || !b.is_alphanumeric()
        || a.is_numeric() != b.is_numeric()
        || (a.is_lowercase() && b.is_uppercase())
        || (a.is_uppercase() && b.is_uppercase() && next.next().is_some_and(char::is_lowercase))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn find(mode: Mode, text: &str, path: &str) -> Option<Hit> {
        Query::new(
            text,
            &Options {
                mode,
                ..Default::default()
            },
        )
        .unwrap()
        .matches(&Fields {
            path,
            leaf: path.rsplit('.').next().unwrap(),
            ..Default::default()
        })
    }

    #[test]
    fn rank_only_matches_full_evidence() {
        let aliases = ["motor speed".to_string()];
        for mode in [Mode::Literal, Mode::Word, Mode::Regex, Mode::Fuzzy] {
            for case_sensitive in [false, true] {
                for input in [
                    "",
                    "rpm",
                    "eng rpm",
                    "tgtRpm",
                    "Éng",
                    "motor",
                    "float",
                    r"\d+",
                    "not found",
                ] {
                    let query = Query::new(
                        input,
                        &Options {
                            mode,
                            case_sensitive,
                            types: true,
                            units: true,
                            descriptions: true,
                            addresses: true,
                        },
                    )
                    .unwrap();
                    for path in [
                        "Éngine::engine[4].targetRPM",
                        "motor.rpm",
                        "rpm.target",
                        "other",
                    ] {
                        let fields = Fields {
                            path,
                            leaf: path.rsplit('.').next().unwrap(),
                            aliases: &aliases,
                            ty: "float32",
                            unit: "rpm",
                            address: "0x1234",
                            description: "Speed",
                        };
                        assert_eq!(query.rank(&fields), query.matches(&fields).map(|h| h.rank));
                    }
                }
            }
        }
    }

    /// Local release-mode comparison; no machine-dependent timing assertion.
    #[test]
    #[ignore = "manual release-mode benchmark"]
    fn benchmark_rank_only() {
        use std::{hint::black_box, time::Instant};

        let paths: Vec<_> = (0..100_000)
            .map(|i| {
                let leaf = if i % 10 == 0 {
                    "targetRPM"
                } else {
                    "temperature"
                };
                format!("engine[{i}].{leaf}")
            })
            .collect();
        for (mode, input) in [
            (Mode::Fuzzy, "rpm"),
            (Mode::Fuzzy, "eng rpm"),
            (Mode::Fuzzy, "tgtRpm"),
            (Mode::Regex, r"^engine\[\d+\]\.targetRPM$"),
        ] {
            let query = Query::new(
                input,
                &Options {
                    mode,
                    ..Default::default()
                },
            )
            .unwrap();
            let scan = |details: bool| {
                let start = Instant::now();
                let mut checksum = (0usize, 0u64);
                for path in &paths {
                    let fields = Fields {
                        path: black_box(path.as_str()),
                        leaf: path.rsplit('.').next().unwrap(),
                        ..Default::default()
                    };
                    let rank = if details {
                        query.matches(&fields).map(|hit| hit.rank)
                    } else {
                        query.rank(&fields)
                    };
                    if let Some(rank) = black_box(rank) {
                        checksum.0 += 1;
                        checksum.1 += u64::from(rank);
                    }
                }
                (start.elapsed(), checksum)
            };
            assert_eq!(scan(true).1, scan(false).1);
            let mut detailed = Vec::new();
            let mut ranks = Vec::new();
            for _ in 0..20 {
                let (elapsed, expected) = scan(true);
                let (rank_elapsed, actual) = scan(false);
                assert_eq!(actual, expected);
                detailed.push(elapsed);
                ranks.push(rank_elapsed);
            }
            detailed.sort_unstable();
            ranks.sort_unstable();
            eprintln!(
                "{mode:?} {input:?}: full p95={:?}; rank p95={:?}",
                detailed[18], ranks[18]
            );
        }
    }

    #[test]
    fn ranking_and_path_spans() {
        let ranks = ["engine.rpm", "engine.targetRPM", "rpm.target", "rapidMotor"]
            .map(|p| find(Mode::Fuzzy, "rpm", p).unwrap().rank);
        assert!(ranks.windows(2).all(|w| w[0] < w[1]));
        let path = "Éngine::engine[4].targetRPM";
        for (q, expected) in [("eng rpm", "engRPM"), ("tgtRpm", "tgtRPM"), ("RPM", "RPM")] {
            let hit = find(Mode::Fuzzy, q, path).unwrap();
            assert_eq!(
                hit.spans.into_iter().map(|r| &path[r]).collect::<String>(),
                expected
            );
        }
    }

    #[test]
    fn word_boundaries_and_case() {
        for name in ["targetRPM", "RPMValue", "x_rpm_1", "rpm42", "Motor::RPM[1]"] {
            assert!(find(Mode::Word, "rpm", name).is_some());
        }
        assert!(find(Mode::Word, "rpm", "xrpmvalue").is_none());
        for mode in [Mode::Literal, Mode::Word, Mode::Regex, Mode::Fuzzy] {
            let q = Query::new(
                "rpm",
                &Options {
                    mode,
                    case_sensitive: true,
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(q
                .matches(&Fields {
                    leaf: "RPM",
                    path: "RPM",
                    ..Default::default()
                })
                .is_none())
        }
    }

    #[test]
    fn bounded_regex_and_literal() {
        let options = Options {
            mode: Mode::Regex,
            ..Default::default()
        };
        for invalid in ["[", "a{999999999}", "(?=x)"] {
            assert!(Query::new(invalid, &options).is_err())
        }
        assert!(Query::new(&"a".repeat(MAX_QUERY_BYTES + 1), &options).is_err());
        assert!(find(Mode::Regex, r"^sensor\[\d+\]\.rpm$", "sensor[12].RPM").is_some());
        assert!(find(Mode::Literal, ".*", "abc").is_none());
        assert!(find(Mode::Literal, ".*", "abc.*").is_some());
    }

    #[test]
    fn aliases_and_opt_in_fields() {
        let fields = Fields {
            leaf: "x",
            path: "obj.x",
            aliases: &["motor".into()],
            description: "Speed",
            ty: "uint32",
            unit: "rpm",
            address: "0xAB",
        };
        let options = Options::default();
        assert_eq!(
            Query::new("motor", &options)
                .unwrap()
                .matches(&fields)
                .unwrap()
                .evidence,
            "Alias: motor"
        );
        for term in ["speed", "uint32", "rpm", "0xab"] {
            assert!(Query::new(term, &options)
                .unwrap()
                .matches(&fields)
                .is_none());
            assert!(Query::new(
                term,
                &Options {
                    types: true,
                    units: true,
                    addresses: true,
                    descriptions: true,
                    ..Default::default()
                }
            )
            .unwrap()
            .matches(&fields)
            .is_some());
        }
    }
}
