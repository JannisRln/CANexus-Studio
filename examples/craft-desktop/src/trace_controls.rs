use std::ops::RangeInclusive;

use canexus_core::can::CanFormat;
use serde::{Deserialize, Serialize};

use crate::trace_projection::{TraceMode, TraceRow};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Column {
    Sequence,
    Time,
    Channel,
    Id,
    Format,
    Data,
    Count,
    Cycle,
}

#[derive(Default)]
pub(crate) struct TraceControls {
    chronological: ModeControls,
    fixed: ModeControls,
}

impl TraceControls {
    pub(crate) fn get(&self, mode: TraceMode) -> &ModeControls {
        match mode {
            TraceMode::Chronological => &self.chronological,
            TraceMode::Fixed => &self.fixed,
        }
    }

    pub(crate) fn get_mut(&mut self, mode: TraceMode) -> &mut ModeControls {
        match mode {
            TraceMode::Chronological => &mut self.chronological,
            TraceMode::Fixed => &mut self.fixed,
        }
    }
}

pub(crate) struct ModeControls {
    pub(crate) sequence: String,
    pub(crate) time_ms: String,
    pub(crate) channel: String,
    pub(crate) id: String,
    pub(crate) format: Option<CanFormat>,
    pub(crate) data: String,
    pub(crate) count: String,
    pub(crate) cycle_ms: String,
    pub(crate) sort: Column,
    pub(crate) descending: bool,
    pub(crate) follow: bool,
}

impl Default for ModeControls {
    fn default() -> Self {
        Self {
            sequence: String::new(),
            time_ms: String::new(),
            channel: String::new(),
            id: String::new(),
            format: None,
            data: String::new(),
            count: String::new(),
            cycle_ms: String::new(),
            sort: Column::Sequence,
            descending: false,
            follow: true,
        }
    }
}

impl ModeControls {
    pub(crate) fn clear_filters(&mut self) {
        self.sequence.clear();
        self.time_ms.clear();
        self.channel.clear();
        self.id.clear();
        self.format = None;
        self.data.clear();
        self.count.clear();
        self.cycle_ms.clear();
    }

    pub(crate) fn parse_filters(&self) -> Result<TraceFilters, &'static str> {
        Ok(TraceFilters {
            sequence: parse_range(&self.sequence, |value| value.parse::<u64>().ok())
                .ok_or("Enter a sequence number or an inclusive range, such as 10..20.")?,
            time_ms: parse_range(&self.time_ms, |value| value.parse::<u64>().ok())
                .ok_or("Enter whole milliseconds or an inclusive range, such as 10..20.")?,
            channel: parse_range(&self.channel, |value| {
                value
                    .parse::<u64>()
                    .ok()
                    .filter(|channel| (1..=u64::from(u32::MAX) + 1).contains(channel))
            })
            .ok_or("Enter a channel number or an inclusive range, such as 1..2.")?,
            id: parse_id_filter(&self.id).ok_or(ID_FILTER_ERROR)?,
            format: self.format,
            data: parse_data(&self.data)
                .ok_or("Enter up to 64 hexadecimal byte pairs, such as 12AB or 12 AB.")?,
            count: parse_range(&self.count, |value| value.parse::<u64>().ok())
                .ok_or("Enter a message count or an inclusive range, such as 2..10.")?,
            cycle_ms: parse_range(&self.cycle_ms, |value| value.parse::<u64>().ok())
                .ok_or("Enter whole cycle milliseconds or an inclusive range, such as 10..20.")?,
        })
    }
}

pub(crate) struct TraceFilters {
    sequence: Option<RangeInclusive<u64>>,
    time_ms: Option<RangeInclusive<u64>>,
    channel: Option<RangeInclusive<u64>>,
    id: Option<IdFilter>,
    format: Option<CanFormat>,
    data: Option<Vec<u8>>,
    count: Option<RangeInclusive<u64>>,
    cycle_ms: Option<RangeInclusive<u64>>,
}

impl TraceFilters {
    pub(crate) fn matches(&self, row: &TraceRow<'_>) -> bool {
        let event = row.event;
        self.sequence
            .as_ref()
            .is_none_or(|range| range.contains(&row.first_sequence))
            && self
                .time_ms
                .as_ref()
                .is_none_or(|range| range.contains(&event.timestamp.ticks))
            && self
                .channel
                .as_ref()
                .is_none_or(|range| range.contains(&(u64::from(event.channel.get()) + 1)))
            && self
                .id
                .as_ref()
                .is_none_or(|filter| filter.matches(event.value.id().raw()))
            && self
                .format
                .is_none_or(|format| format == event.value.flags().format)
            && self.data.as_deref().is_none_or(|pattern| {
                event
                    .value
                    .data()
                    .windows(pattern.len())
                    .any(|bytes| bytes == pattern)
            })
            && self
                .count
                .as_ref()
                .is_none_or(|range| range.contains(&row.count))
            && self
                .cycle_ms
                .as_ref()
                .is_none_or(|range| row.cycle_ticks.is_some_and(|cycle| range.contains(&cycle)))
    }
}

const MAX_ID_LIST: usize = 64;
const ID_FILTER_ERROR: &str =
    "Enter a hex ID, range (100..1FF), mask (120/7F0), list (123,456), or prefix ! to exclude.";

#[derive(Debug, PartialEq, Eq)]
enum IdMatch {
    Range(RangeInclusive<u32>),
    Mask { value: u32, mask: u32 },
    List(Vec<u32>),
}

#[derive(Debug, PartialEq, Eq)]
struct IdFilter {
    matcher: IdMatch,
    exclude: bool,
}

impl IdFilter {
    fn matches(&self, id: u32) -> bool {
        let matched = match &self.matcher {
            IdMatch::Range(range) => range.contains(&id),
            IdMatch::Mask { value, mask } => id & *mask == *value,
            IdMatch::List(ids) => ids.binary_search(&id).is_ok(),
        };
        matched != self.exclude
    }
}

/// Parses one numeric CAN ID expression, optionally negated.
/// Mask bits set to one must match; unset bits are ignored.
fn parse_id_filter(query: &str) -> Option<Option<IdFilter>> {
    let query = query.trim();
    if query.is_empty() {
        return Some(None);
    }
    let (query, exclude) = match query.strip_prefix('!') {
        Some(query) => (query.trim(), true),
        None => (query, false),
    };
    let matcher = if let Some((value, mask)) = query.split_once('/') {
        let value = parse_hex_id(value.trim())?;
        let mask = parse_hex_id(mask.trim())?;
        IdMatch::Mask {
            value: value & mask,
            mask,
        }
    } else if query.contains(',') {
        let mut ids = Vec::new();
        for value in query.split(',') {
            if ids.len() == MAX_ID_LIST {
                return None;
            }
            ids.push(parse_hex_id(value.trim())?);
        }
        ids.sort_unstable();
        ids.dedup();
        IdMatch::List(ids)
    } else {
        IdMatch::Range(parse_range(query, parse_hex_id)??)
    };
    Some(Some(IdFilter { matcher, exclude }))
}

fn parse_hex_id(value: &str) -> Option<u32> {
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16)
        .ok()
        .filter(|id| *id <= 0x1fff_ffff)
}

fn parse_data(query: &str) -> Option<Option<Vec<u8>>> {
    let mut words = query.split_whitespace();
    let Some(first) = words.next() else {
        return Some(None);
    };
    let bytes: Vec<u8> = if let Some(second) = words.next() {
        let mut bytes = Vec::new();
        for word in [first, second].into_iter().chain(words) {
            if bytes.len() == 64 || word.len() != 2 {
                return None;
            }
            bytes.push(parse_byte(word.as_bytes())?);
        }
        bytes
    } else {
        if first.len() > 128 || !first.len().is_multiple_of(2) {
            return None;
        }
        first
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| parse_byte(pair))
            .collect::<Option<_>>()?
    };
    Some(Some(bytes))
}

fn parse_byte(pair: &[u8]) -> Option<u8> {
    let nibble = |byte| char::from(byte).to_digit(16).map(|digit| digit as u8);
    Some((nibble(pair[0])? << 4) | nibble(pair[1])?)
}

fn parse_range<T: Copy + Ord>(
    query: &str,
    parse_value: impl Fn(&str) -> Option<T>,
) -> Option<Option<RangeInclusive<T>>> {
    let query = query.trim();
    if query.is_empty() {
        return Some(None);
    }
    let (start, end) = match query.split_once("..") {
        Some((start, end)) => (parse_value(start.trim())?, parse_value(end.trim())?),
        None => {
            let value = parse_value(query)?;
            (value, value)
        }
    };
    (start <= end).then_some(Some(start..=end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace_projection::project_rows;
    use canexus_core::{
        can::{CanFrame, CanFrameFlags, CanId},
        event::{ChannelId, EventDirection, Observed, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    #[test]
    fn parses_inclusive_decimal_and_hex_ranges() {
        let controls = ModeControls {
            sequence: u64::MAX.to_string(),
            time_ms: " 20 .. 30 ".into(),
            channel: "1..4294967296".into(),
            id: "0x100..0X1ff".into(),
            format: Some(CanFormat::Fd),
            ..ModeControls::default()
        };
        let filters = controls.parse_filters().unwrap();
        assert_eq!(filters.sequence, Some(u64::MAX..=u64::MAX));
        assert_eq!(filters.time_ms, Some(20..=30));
        assert_eq!(filters.channel, Some(1..=u64::from(u32::MAX) + 1));
        assert_eq!(
            filters.id,
            Some(IdFilter {
                matcher: IdMatch::Range(0x100..=0x1ff),
                exclude: false,
            })
        );
        assert_eq!(filters.format, Some(CanFormat::Fd));
    }

    #[test]
    fn rejects_malformed_reversed_and_out_of_bounds_filters() {
        let parse_decimal = |value: &str| value.parse::<u64>().ok();
        assert_eq!(parse_range(" ", parse_decimal), Some(None));
        for query in ["20..10", "5..", "..20", "1..2..3", "1.5", "-1"] {
            assert_eq!(parse_range(query, parse_decimal), None, "{query}");
        }
        assert_eq!(
            parse_range("1FFFFFFF", parse_hex_id),
            Some(Some(0x1fff_ffff..=0x1fff_ffff))
        );
        assert_eq!(parse_range("100..20000000", parse_hex_id), None);
        assert_eq!(parse_range("0x", parse_hex_id), None);
        for channel in ["0", "4294967297"] {
            let controls = ModeControls {
                channel: channel.into(),
                ..ModeControls::default()
            };
            assert!(controls.parse_filters().is_err());
        }
    }

    #[test]
    fn id_masks_compare_only_selected_bits_and_support_29_bit_ids() {
        let filter = parse_id_filter(" 0x123 / 0X7F0 ").unwrap().unwrap();
        assert!(filter.matches(0x120));
        assert!(filter.matches(0x12f));
        assert!(!filter.matches(0x130));
        // Numeric ID matching does not distinguish standard and extended IDs.
        assert!(filter.matches(0x8123));
        let extended = parse_id_filter("1ABCDE00/1FFFFF00").unwrap().unwrap();
        assert!(extended.matches(0x1abc_deff));
        assert!(!extended.matches(0x1abc_dfff));
        let wildcard = parse_id_filter("123/0").unwrap().unwrap();
        assert!(wildcard.matches(0x1fff_ffff));
        let exact = parse_id_filter("1FFFFFFF/1FFFFFFF").unwrap().unwrap();
        assert!(exact.matches(0x1fff_ffff));
        assert!(!exact.matches(0x1fff_fffe));
    }

    #[test]
    fn id_lists_and_negation_preserve_numeric_filter_semantics() {
        let list = parse_id_filter("456, 0x123,456").unwrap().unwrap();
        assert_eq!(list.matcher, IdMatch::List(vec![0x123, 0x456]));
        assert!(list.matches(0x123));
        assert!(list.matches(0x456));
        assert!(!list.matches(0x124));
        for query in ["!123", "!120..12F", "!120/7F0", "!123,456"] {
            let filter = parse_id_filter(query).unwrap().unwrap();
            assert!(!filter.matches(0x123), "{query}");
            assert!(filter.matches(0x777), "{query}");
        }
        assert!(!parse_id_filter("!0/0").unwrap().unwrap().matches(0));
    }

    #[test]
    fn id_filter_rejects_mixed_incomplete_and_oversized_expressions() {
        assert_eq!(parse_id_filter(" "), Some(None));
        for query in [
            "!",
            "!!123",
            "123/",
            "/7F0",
            "123/7F0/1",
            "123/20000000",
            "20000000/0",
            "123,",
            ",123",
            "123,,456",
            "123,100..1FF",
            "123,456/7FF",
            "1..2/7FF",
            "1FF..100",
            "+123",
            "0x",
            "0xG",
        ] {
            assert_eq!(parse_id_filter(query), None, "{query}");
        }
        let max = vec!["123"; MAX_ID_LIST].join(",");
        assert!(parse_id_filter(&max).is_some());
        assert_eq!(parse_id_filter(&format!("{max},123")), None);
    }

    #[test]
    fn payload_filter_parses_only_complete_pairs_within_can_fd_capacity() {
        assert_eq!(parse_data(" "), Some(None));
        assert_eq!(parse_data("12ab"), Some(Some(vec![0x12, 0xab])));
        assert_eq!(parse_data("12\tAB"), Some(Some(vec![0x12, 0xab])));
        assert_eq!(parse_data(&"a5".repeat(64)), Some(Some(vec![0xa5; 64])));
        assert_eq!(parse_data(&"a5 ".repeat(64)), Some(Some(vec![0xa5; 64])));
        assert_eq!(parse_data(&"a5".repeat(65)), None);
        assert_eq!(parse_data(&"a5 ".repeat(65)), None);
        for invalid in ["1", "1 2", "0x12", "12AB 34", "12 GG", "+1", "é"] {
            assert_eq!(parse_data(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn modes_keep_independent_controls_and_filter_reset_keeps_sort() {
        let mut controls = TraceControls::default();
        let chronological = controls.get_mut(TraceMode::Chronological);
        chronological.id = "123".into();
        chronological.follow = false;
        let fixed = controls.get_mut(TraceMode::Fixed);
        assert!(fixed.id.is_empty());
        assert!(fixed.follow);
        fixed.id = "7FF".into();
        fixed.format = Some(CanFormat::Classic);
        fixed.data = "FE".into();
        fixed.count = "2".into();
        fixed.cycle_ms = "3".into();
        fixed.sort = Column::Id;
        fixed.descending = true;
        fixed.clear_filters();
        assert!(fixed.id.is_empty());
        assert!(fixed.format.is_none());
        assert!(fixed.data.is_empty());
        assert!(fixed.count.is_empty());
        assert!(fixed.cycle_ms.is_empty());
        assert!(fixed.sort == Column::Id);
        assert!(fixed.descending);
        let chronological = controls.get(TraceMode::Chronological);
        assert_eq!(chronological.id, "123");
        assert!(!chronological.follow);
    }

    #[test]
    fn fixed_filter_matches_displayed_first_sequence_and_latest_time() {
        let first = Observed {
            id: RawEventId {
                source: SourceId::new(0),
                sequence: 10,
            },
            channel: ChannelId::new(1),
            direction: EventDirection::Rx,
            timestamp: EventTimestamp::new(
                10,
                ClockDomainId::new(0),
                TimestampResolution::new(1_000_000, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            value: CanFrame::new(
                CanId::standard(0x123).unwrap(),
                CanFrameFlags::CLASSIC,
                4,
                &[0, 0x12, 0xab, 0xff],
            )
            .unwrap(),
        };
        let mut latest = first;
        latest.id.sequence = 12;
        latest.timestamp.ticks = 25;
        let events = [first, latest];
        let controls = ModeControls {
            sequence: "10".into(),
            time_ms: "20..30".into(),
            channel: "2".into(),
            id: "100..1ff".into(),
            format: Some(CanFormat::Classic),
            data: "12 AB".into(),
            count: "2..3".into(),
            cycle_ms: "15..16".into(),
            ..ModeControls::default()
        };
        let filters = controls.parse_filters().unwrap();
        let mut fixed = project_rows(&events, TraceMode::Fixed);
        fixed.retain(|row| filters.matches(row));
        assert_eq!(fixed.len(), 1);
        assert_eq!(fixed[0].count, 2);
        let mut controls = controls;
        controls.data = "12 FF".into();
        assert!(!controls.parse_filters().unwrap().matches(&fixed[0]));
        controls.data.clear();
        controls.count = "3".into();
        assert!(!controls.parse_filters().unwrap().matches(&fixed[0]));
        controls.count.clear();
        fixed[0].cycle_ticks = None;
        assert!(!controls.parse_filters().unwrap().matches(&fixed[0]));
        controls.cycle_ms.clear();
        assert!(controls.parse_filters().unwrap().matches(&fixed[0]));
        assert!(project_rows(&events, TraceMode::Chronological)
            .iter()
            .all(|row| !filters.matches(row)));
    }
}
