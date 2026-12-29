//! Per-view search over the Trace rows currently loaded (REQ-TRACE-013).
//!
//! The search runs over the view's current rows (the filtered snapshot page),
//! never over the whole retained or disk history. Two query kinds exist:
//!
//! * **Text**: case-insensitive substring of any visible column's cell text.
//! * **Hex**: a contiguous byte pattern in the frame payload; `??` is a
//!   one-byte wildcard (`DE AD ?? EF`, or `DEAD??EF`).
//!
//! Matches are recomputed only when the query, the displayed rows or the
//! display formatting change (a signature check each frame, no allocation),
//! so an idle view costs O(rows) hashing and nothing else.

use std::hash::{Hash, Hasher};

use crate::{
    replay_find::Text, trace_controls::Column, trace_format::ViewContext,
    trace_projection::TraceRow,
};

/// Longest accepted query in characters.
pub(crate) const MAX_QUERY_CHARS: usize = 128;
/// Longest hex pattern in bytes.
pub(crate) const MAX_HEX_BYTES: usize = 64;
/// Matches kept; further matches are counted but not navigable.
pub(crate) const MAX_MATCHES: usize = 100_000;

/// What the query text means.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SearchMode {
    /// Substring of the visible cell texts.
    #[default]
    Text,
    /// Byte pattern in the payload.
    Hex,
}

/// Parses a hex byte pattern; `None` entries are `??` wildcards.
pub(crate) fn parse_hex_pattern(text: &str) -> Result<Vec<Option<u8>>, &'static str> {
    let compact: Vec<u8> = text
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if compact.is_empty() {
        return Ok(Vec::new());
    }
    if !compact.len().is_multiple_of(2) {
        return Err("Hex bytes need two digits each (use ?? as wildcard)");
    }
    if compact.len() / 2 > MAX_HEX_BYTES {
        return Err("Hex pattern is too long");
    }
    compact
        .chunks(2)
        .map(|pair| match (pair[0], pair[1]) {
            (b'?', b'?') => Ok(None),
            (high, low) => match (hex_digit(high), hex_digit(low)) {
                (Some(high), Some(low)) => Ok(Some(high << 4 | low)),
                _ => Err("Not a hex byte pattern"),
            },
        })
        .collect()
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Whether `pattern` occurs contiguously in `data`.
pub(crate) fn hex_matches(pattern: &[Option<u8>], data: &[u8]) -> bool {
    if pattern.is_empty() || pattern.len() > data.len() {
        return false;
    }
    data.windows(pattern.len()).any(|window| {
        window
            .iter()
            .zip(pattern)
            .all(|(byte, expected)| expected.is_none_or(|expected| expected == *byte))
    })
}

/// Case-insensitive substring test without allocating a lowered copy of
/// `haystack`; `needle` must already be lowercase.
pub(crate) fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let (haystack, needle) = (haystack.as_bytes(), needle.as_bytes());
        return haystack.len() >= needle.len()
            && haystack
                .windows(needle.len())
                .any(|window| window.eq_ignore_ascii_case(needle));
    }
    haystack.to_lowercase().contains(needle)
}

/// Row-change recomputation interval while capturing (about 4 Hz).
pub(crate) const REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Search box state of one Trace view.
pub(crate) struct SearchState {
    /// Whether the search bar is shown.
    pub(crate) open: bool,
    /// Asks the query field to take focus on the next draw.
    pub(crate) focus_request: bool,
    pub(crate) query: String,
    pub(crate) mode: SearchMode,
    /// Row keys (first sequence) of all matches in display order.
    matches: Vec<u64>,
    /// The same keys sorted, for O(log n) highlight lookups.
    sorted: Vec<u64>,
    /// Matches beyond [`MAX_MATCHES`], counted only.
    overflow: usize,
    current: Option<usize>,
    error: Option<&'static str>,
    /// Stable row key to scroll into view, never an index into mutable matches.
    scroll_to: Option<u64>,
    signature: Option<u64>,
    /// Hash of query, mode, columns and formatting only (no rows).
    config_signature: Option<u64>,
    /// When the matches were last recomputed.
    refreshed: Option<std::time::Instant>,
    /// Shortest time between recomputations caused by row changes alone;
    /// query, mode and column changes always apply at once.
    pub(crate) min_interval: std::time::Duration,
    /// Lowercased text query, reused between refreshes.
    needle: String,
    hex: Vec<Option<u8>>,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            open: false,
            focus_request: false,
            query: String::new(),
            mode: SearchMode::Text,
            matches: Vec::new(),
            sorted: Vec::new(),
            overflow: 0,
            current: None,
            error: None,
            scroll_to: None,
            signature: None,
            config_signature: None,
            refreshed: None,
            min_interval: REFRESH_INTERVAL,
            needle: String::new(),
            hex: Vec::new(),
        }
    }
}

impl SearchState {
    /// Shows the bar and focuses the query field (Ctrl+F).
    pub(crate) fn open(&mut self) {
        self.open = true;
        self.focus_request = true;
    }

    /// Hides the bar and drops all highlights.
    pub(crate) fn close(&mut self) {
        self.open = false;
        self.focus_request = false;
        self.matches.clear();
        self.sorted.clear();
        self.overflow = 0;
        self.current = None;
        self.scroll_to = None;
        self.signature = None;
        self.config_signature = None;
        self.refreshed = None;
        self.error = None;
    }

    /// Error of the current query, if it cannot be interpreted.
    #[cfg(test)]
    pub(crate) fn error(&self) -> Option<&'static str> {
        self.error
    }

    /// Whether `key` is a match.
    pub(crate) fn is_match(&self, key: u64) -> bool {
        self.sorted.binary_search(&key).is_ok()
    }

    /// Whether `key` is the match the user navigated to.
    pub(crate) fn is_current(&self, key: u64) -> bool {
        self.current
            .and_then(|index| self.matches.get(index))
            .is_some_and(|current| *current == key)
    }

    /// Navigable match count (excludes counted overflow).
    #[cfg(test)]
    pub(crate) fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// Label such as `3 of 12 matches in loaded rows`.
    pub(crate) fn count_label(&self) -> String {
        if self.query.trim().is_empty() {
            return "in loaded rows".to_owned();
        }
        if let Some(error) = self.error {
            return error.to_owned();
        }
        let total = self.matches.len() + self.overflow;
        match (self.current, total) {
            (_, 0) => "No matches in loaded rows".to_owned(),
            (Some(index), _) => format!("{} of {total} matches in loaded rows", index + 1),
            (None, _) => format!("{total} matches in loaded rows"),
        }
    }

    /// The query for a search in a whole recording; `None` if it is empty.
    pub(crate) fn recording_text(
        &self,
        columns: &[(Column, &str, f32)],
    ) -> Result<Option<Text>, &'static str> {
        let query = self.query.trim();
        if query.is_empty() {
            return Ok(None);
        }
        Ok(Some(match self.mode {
            SearchMode::Hex => Text::Bytes(parse_hex_pattern(query)?),
            SearchMode::Text => Text::Cells {
                needle: query.to_lowercase(),
                columns: columns.iter().map(|&(column, _, _)| column).collect(),
            },
        }))
    }

    /// Row key of the match the user navigated to.
    pub(crate) fn current_key(&self) -> Option<u64> {
        self.matches.get(self.current?).copied()
    }

    /// Moves to the next or previous match, wrapping around. Returns whether
    /// there was a match to move to.
    pub(crate) fn step(&mut self, forward: bool) -> bool {
        let count = self.matches.len();
        if count == 0 {
            return false;
        }
        let next = match (self.current, forward) {
            (None, true) => 0,
            (None, false) => count - 1,
            (Some(index), true) => (index + 1) % count,
            (Some(index), false) => (index + count - 1) % count,
        };
        self.current = Some(next);
        self.scroll_to = self.matches.get(next).copied();
        true
    }

    /// Takes the pending scroll request as the frame's display index.
    pub(crate) fn take_scroll(&mut self, rows: &[TraceRow<'_>]) -> Option<usize> {
        let key = self.scroll_to.take()?;
        if !self.is_match(key) {
            return None;
        }
        rows.iter().position(|row| row.first_sequence == key)
    }

    /// Recomputes the matches if the query, rows or formatting changed.
    /// Row-only changes are throttled to [`Self::min_interval`]; returns
    /// `true` when a recomputation is pending and the caller should repaint
    /// later.
    ///
    /// `format_key` must change whenever cell texts change for the same rows
    /// (time mode, number base, loaded DBC set).
    pub(crate) fn refresh(
        &mut self,
        rows: &[TraceRow<'_>],
        columns: &[(Column, &str, f32)],
        view: &ViewContext<'_>,
        format_key: u64,
    ) -> bool {
        if !self.open {
            return false;
        }
        let signature = self.signature_of(rows, columns, format_key);
        if self.signature == Some(signature) {
            return false;
        }
        let config = self.config_of(columns, format_key);
        if self.config_signature == Some(config) {
            if let Some(at) = self.refreshed {
                if at.elapsed() < self.min_interval {
                    // Only the rows changed (live capture): try again later.
                    return true;
                }
            }
        }
        if self.config_signature != Some(config) {
            self.reset_position();
        }
        self.config_signature = Some(config);
        self.refreshed = Some(std::time::Instant::now());
        self.signature = Some(signature);
        let previous = self
            .current
            .and_then(|index| self.matches.get(index))
            .copied();
        self.matches.clear();
        self.overflow = 0;
        self.error = None;
        let query = self.query.trim();
        if query.is_empty() {
            self.sorted.clear();
            self.current = None;
            return false;
        }
        match self.mode {
            SearchMode::Hex => match parse_hex_pattern(query) {
                Ok(pattern) => self.hex = pattern,
                Err(error) => {
                    self.error = Some(error);
                    self.sorted.clear();
                    self.current = None;
                    return false;
                }
            },
            SearchMode::Text => {
                self.needle.clear();
                self.needle
                    .extend(query.chars().flat_map(char::to_lowercase));
            }
        }
        let mut scratch = String::new();
        for (index, row) in rows.iter().enumerate() {
            let hit = match self.mode {
                SearchMode::Hex => hex_matches(&self.hex, row.event.value.data()),
                SearchMode::Text => {
                    let view = ViewContext {
                        previous: index
                            .checked_sub(1)
                            .map(|previous| rows[previous].event.timestamp),
                        ..*view
                    };
                    columns.iter().any(|&(column, _, _)| {
                        scratch.clear();
                        scratch.push_str(&crate::trace_cell(row, column, &view));
                        contains_ignore_case(&scratch, &self.needle)
                    })
                }
            };
            if hit {
                if self.matches.len() < MAX_MATCHES {
                    self.matches.push(row.first_sequence);
                } else {
                    self.overflow += 1;
                }
            }
        }
        self.sorted.clear();
        self.sorted.extend_from_slice(&self.matches);
        self.sorted.sort_unstable();
        // Keep the user's position when the same row still matches.
        self.current = previous.and_then(|key| self.matches.iter().position(|k| *k == key));
        false
    }

    fn config_of(&self, columns: &[(Column, &str, f32)], format_key: u64) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.query.trim().hash(&mut hasher);
        self.mode.hash_into(&mut hasher);
        format_key.hash(&mut hasher);
        for (column, _, _) in columns {
            std::mem::discriminant(column).hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Forgets the position so the next [`Self::step`] starts at an end.
    pub(crate) fn reset_position(&mut self) {
        self.current = None;
        self.scroll_to = None;
    }

    /// Bypasses the row-only throttle for explicit next/previous navigation.
    /// Idle live search remains rate-limited.
    pub(crate) fn prioritize_navigation(&mut self) {
        self.refreshed = None;
    }

    fn signature_of(
        &self,
        rows: &[TraceRow<'_>],
        columns: &[(Column, &str, f32)],
        format_key: u64,
    ) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        self.query.trim().hash(&mut hasher);
        self.mode.hash_into(&mut hasher);
        format_key.hash(&mut hasher);
        for (column, _, _) in columns {
            std::mem::discriminant(column).hash(&mut hasher);
        }
        rows.len().hash(&mut hasher);
        for row in rows {
            row.first_sequence.hash(&mut hasher);
            row.event.id.source.get().hash(&mut hasher);
            row.event.id.sequence.hash(&mut hasher);
            row.count.hash(&mut hasher);
        }
        hasher.finish()
    }
}

impl SearchMode {
    fn hash_into(self, hasher: &mut impl Hasher) {
        (self == Self::Hex).hash(hasher);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        recording_fixtures::frame,
        trace_projection::{project_rows, TraceMode},
        visible_columns,
    };

    fn rows_of(
        events: &[canexus_core::event::Observed<canexus_core::can::CanFrame>],
    ) -> Vec<TraceRow<'_>> {
        project_rows(events.iter(), TraceMode::Chronological)
    }

    fn open_state(query: &str, mode: SearchMode) -> SearchState {
        let mut state = SearchState {
            min_interval: std::time::Duration::ZERO,
            ..SearchState::default()
        };
        state.open();
        state.query = query.to_owned();
        state.mode = mode;
        state
    }

    fn refresh(state: &mut SearchState, rows: &[TraceRow<'_>]) {
        let columns = visible_columns(
            TraceMode::Chronological,
            &crate::workspace_layout::TraceColumns::default(),
        );
        state.refresh(rows, &columns, &ViewContext::default(), 0);
    }

    #[test]
    fn hex_patterns_parse_wildcards_and_reject_garbage() {
        assert_eq!(
            parse_hex_pattern("DE ad ?? 01").unwrap(),
            vec![Some(0xDE), Some(0xAD), None, Some(0x01)]
        );
        assert_eq!(parse_hex_pattern("DEAD").unwrap().len(), 2);
        assert!(parse_hex_pattern("").unwrap().is_empty());
        assert!(parse_hex_pattern("ABC").is_err());
        assert!(parse_hex_pattern("ZZ").is_err());
        assert!(parse_hex_pattern(&"00".repeat(MAX_HEX_BYTES + 1)).is_err());
        let data = [1, 2, 3, 4];
        assert!(hex_matches(&parse_hex_pattern("02 03").unwrap(), &data));
        assert!(hex_matches(&parse_hex_pattern("01 ?? 03").unwrap(), &data));
        assert!(!hex_matches(&parse_hex_pattern("03 02").unwrap(), &data));
        assert!(!hex_matches(
            &parse_hex_pattern("01 02 03 04 05").unwrap(),
            &data
        ));
    }

    #[test]
    fn hex_search_counts_matches_and_wraps_in_both_directions() {
        // Payload is [i, 2, 3]; "02 03" is in every frame, "05 02" only in i=5.
        let events: Vec<_> = (0..20).map(frame).collect();
        let rows = rows_of(&events);
        let mut state = open_state("02 03", SearchMode::Hex);
        refresh(&mut state, &rows);
        assert_eq!(state.match_count(), 20);
        assert_eq!(state.count_label(), "20 matches in loaded rows");

        // Forward from nothing selects the first match; the last wraps to it.
        assert!(state.step(true));
        assert!(state.is_current(0));
        for _ in 0..19 {
            state.step(true);
        }
        assert!(state.is_current(19));
        state.step(true);
        assert!(state.is_current(0), "next wraps from last to first");
        state.step(false);
        assert!(state.is_current(19), "previous wraps from first to last");
        assert_eq!(state.count_label(), "20 of 20 matches in loaded rows");

        let mut single = open_state("05 02", SearchMode::Hex);
        refresh(&mut single, &rows);
        assert_eq!(single.match_count(), 1);
        single.step(false);
        assert!(single.is_current(5));
        single.step(true);
        assert!(single.is_current(5), "one match wraps onto itself");
        assert!(single.is_match(5) && !single.is_match(6));
    }

    #[test]
    fn text_search_covers_visible_columns_only_and_ignores_case() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let rows = rows_of(&events);
        // ID 0x103 is shown in the ID column.
        let mut state = open_state("103", SearchMode::Text);
        refresh(&mut state, &rows);
        assert_eq!(state.match_count(), 1);
        // "CAN 2" is the channel text of odd frames.
        let mut channel = open_state("can 2", SearchMode::Text);
        refresh(&mut channel, &rows);
        assert_eq!(channel.match_count(), 5);
        // A column that is not visible is not searched.
        let columns: Vec<_> = visible_columns(
            TraceMode::Chronological,
            &crate::workspace_layout::TraceColumns::default(),
        )
        .into_iter()
        .filter(|(column, _, _)| *column != Column::Channel)
        .collect();
        let mut hidden = open_state("can 2", SearchMode::Text);
        hidden.refresh(&rows, &columns, &ViewContext::default(), 0);
        assert_eq!(hidden.match_count(), 0);
        assert_eq!(hidden.count_label(), "No matches in loaded rows");
    }

    #[test]
    fn matches_follow_changing_rows_and_keep_the_current_position() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let mut state = open_state("02 03", SearchMode::Hex);
        refresh(&mut state, &rows_of(&events[..5]));
        state.step(true);
        state.step(true);
        assert!(state.is_current(1));
        // New rows arrive: the same row stays current, the count grows.
        refresh(&mut state, &rows_of(&events));
        assert_eq!(state.match_count(), 10);
        assert!(state.is_current(1));
        // An invalid hex query reports an error and no matches.
        state.query = "xyz".to_owned();
        refresh(&mut state, &rows_of(&events));
        assert_eq!(state.match_count(), 0);
        assert!(state.error().is_some());
        // Closing drops highlights.
        state.close();
        assert!(!state.is_match(1));
    }

    #[test]
    fn scroll_request_maps_the_match_to_its_display_row() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let mut rows = rows_of(&events);
        rows.reverse();
        let mut state = open_state("07 02", SearchMode::Hex);
        refresh(&mut state, &rows);
        state.step(true);
        assert_eq!(state.take_scroll(&rows), Some(2), "row 7 of 0..10 reversed");
        assert_eq!(state.take_scroll(&rows), None, "request is consumed");
    }

    #[test]
    fn pending_scroll_tracks_identity_across_reordering_and_eviction() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let mut state = open_state("02 03", SearchMode::Hex);
        let mut rows = rows_of(&events);
        refresh(&mut state, &rows);
        assert!(state.step(true));
        assert!(state.step(true));
        rows.reverse();
        refresh(&mut state, &rows);
        assert!(state.is_current(1));
        assert_eq!(state.take_scroll(&rows), Some(8));

        assert!(state.step(false));
        assert!(state.is_current(2));
        let retained = rows_of(&events[3..]);
        refresh(&mut state, &retained);
        assert_eq!(state.take_scroll(&retained), None);
    }

    #[test]
    fn changing_query_cancels_pending_navigation() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let rows = rows_of(&events);
        let mut state = open_state("02 03", SearchMode::Hex);
        refresh(&mut state, &rows);
        assert!(state.step(true));
        state.query = "05 02".into();
        refresh(&mut state, &rows);
        assert_eq!(state.take_scroll(&rows), None);
        assert!(state.step(true));
        assert_eq!(state.take_scroll(&rows), Some(5));
    }

    #[test]
    fn explicit_navigation_refreshes_live_rows_without_waiting_for_throttle() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let mut state = open_state("02 03", SearchMode::Hex);
        state.min_interval = std::time::Duration::from_secs(3600);
        refresh(&mut state, &rows_of(&events[..5]));
        assert!(state.step(true));
        let rows = rows_of(&events[5..]);
        refresh(&mut state, &rows);
        assert!(state.is_match(0));

        state.prioritize_navigation();
        refresh(&mut state, &rows);
        assert!(!state.is_match(0));
        assert!(state.step(true));
        assert!(state.is_current(5));
        assert_eq!(state.take_scroll(&rows), Some(0));
    }

    #[test]
    fn row_only_changes_are_throttled_but_query_changes_are_not() {
        let events: Vec<_> = (0..10).map(frame).collect();
        let mut state = open_state("02 03", SearchMode::Hex);
        state.min_interval = std::time::Duration::from_secs(3600);
        let columns = visible_columns(
            TraceMode::Chronological,
            &crate::workspace_layout::TraceColumns::default(),
        );
        let view = ViewContext::default();
        assert!(!state.refresh(&rows_of(&events[..5]), &columns, &view, 0));
        assert_eq!(state.match_count(), 5);
        // More rows arrive: deferred, matches stay as computed.
        assert!(state.refresh(&rows_of(&events), &columns, &view, 0));
        assert_eq!(state.match_count(), 5);
        // A new query applies at once.
        state.query = "09 02".into();
        assert!(!state.refresh(&rows_of(&events), &columns, &view, 0));
        assert_eq!(state.match_count(), 1);
    }
}
