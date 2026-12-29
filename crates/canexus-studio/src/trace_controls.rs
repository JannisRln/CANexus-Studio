use std::ops::RangeInclusive;

use canexus_core::{
    can::{CanFormat, CanFrame},
    plugin_host::trace_view,
};
use serde::{Deserialize, Serialize};

use canexus_core::event::{EventDirection, Observed};

use crate::dbc_library::DbcSlot;
use crate::trace_filter_groups::{Compiled, FilterGroups};
use crate::trace_format::{flags_bits, NumberBase, TimeMode, ViewContext};
use crate::trace_observers;
use crate::trace_pins::{self, SignalPin};
use crate::trace_profile::{self, SummaryChoice, SummaryPolicy, TraceProfile};
use crate::trace_projection::{TraceMode, TraceRow};
use crate::trace_signal_filter::{self, SignalFilter, SIGNAL_FILTER_MAX};
use crate::trace_style::{self, ColoredMessage};
use crate::xcp_names::XcpNames;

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
    /// Time since the previous frame with the same ID on the same channel.
    Delta,
    /// Direction (Rx/Tx).
    Dir,
    /// Message name from the loaded DBC.
    Name,
    /// On-wire data length code.
    Dlc,
    /// Payload bytes, shown where they differ from the DLC.
    Length,
    /// FD, BRS, ESI and RTR flags.
    Flags,
    /// Decoded signal preview of the Semantic profile (REQ-TRACE-062/063);
    /// presentation only, neither sortable nor filterable.
    Interpretation,
    /// Fixed, plugin views only: time since the row's newest frame, against the
    /// newest drawn frame of the same clock. Built-in profiles show the age in
    /// the Time column (`ViewDisplay::age`).
    Age,
    /// Fixed Semantic: message timing state from a configured timeout
    /// (DEV-032); never inferred from measured cycles alone.
    Status,
    /// Fixed: what changed since the previous compatible occurrence of the
    /// row's message (REQ-TRACE-069); presentation only.
    Change,
    /// Comparison of the row's frame with the view's pinned comparison
    /// reference (REQ-TRACE-069); drawn only while a reference is set.
    Reference,
    /// Typed column the active plugin view computes (REQ-TRACE-067):
    /// position among the view's plugin columns. Never part of a saved
    /// layout; neither sortable nor filterable.
    #[serde(skip)]
    Plugin {
        index: u8,
        numeric: bool,
    },
}

impl Column {
    /// Whether the column exists in `mode`: Count and Cycle summarize Fixed
    /// rows, the same-ID Delta describes individual chronological frames.
    pub(crate) fn applies_in(self, mode: TraceMode) -> bool {
        match self {
            Self::Count | Self::Cycle | Self::Age | Self::Status => mode == TraceMode::Fixed,
            Self::Delta => mode == TraceMode::Chronological,
            _ => true,
        }
    }

    /// Whether a view filter exists for the column.
    pub(crate) fn filterable(self) -> bool {
        !matches!(
            self,
            Self::Delta
                | Self::Length
                | Self::Flags
                | Self::Interpretation
                | Self::Age
                | Self::Status
                | Self::Change
                | Self::Reference
                | Self::Plugin { .. }
        )
    }

    /// Whether the column can order rows. The interpretation is derived per
    /// drawn row and has no total order over the history.
    pub(crate) fn sortable(self) -> bool {
        !matches!(
            self,
            Self::Interpretation
                | Self::Age
                | Self::Status
                | Self::Change
                | Self::Reference
                | Self::Plugin { .. }
        )
    }
}

/// View-level (not per mode) Trace presentation: time mode and radix.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ViewDisplay {
    pub(crate) time_mode: TimeMode,
    /// Fixed rows show their age in the Time column instead of the time.
    pub(crate) age: bool,
    pub(crate) base: NumberBase,
    /// Absolute time in UTC instead of the host's local zone.
    pub(crate) utc: bool,
    /// Presentation profile; shared by both modes of the view (REQ-TRACE-061).
    pub(crate) profile: TraceProfile,
    /// Collapsed-row summary of the Interpretation column (REQ-TRACE-063).
    pub(crate) summary: SummaryPolicy,
}

#[derive(Default)]
pub(crate) struct TraceControls {
    chronological: ModeControls,
    fixed: ModeControls,
    pub(crate) display: ViewDisplay,
    /// Plugin Trace View selected instead of a built-in profile
    /// (REQ-TRACE-067). Kept verbatim while its provider is unavailable.
    pub(crate) provider: Option<trace_view::Binding>,
    /// Pinned signal rows of Fixed semantic views (REQ-TRACE-065).
    pub(crate) pins: Vec<SignalPin>,
    /// Per-message summary signals of this view (REQ-TRACE-063).
    pub(crate) choices: Vec<SummaryChoice>,
    /// Messages the user gave a row color in this view (REQ-TRACE-016).
    pub(crate) colors: Vec<ColoredMessage>,
    /// Hidden columns of the fixed-column profiles (REQ-TRACE-072).
    pub(crate) layouts: Vec<trace_profile::ProfileLayout>,
    /// Fixed rows whose newest frame changed are tinted for this many
    /// milliseconds of presentation time after the change is first shown
    /// (REQ-TRACE-069); `None` turns highlighting off.
    pub(crate) highlight_ms: Option<u16>,
    /// Fixed view keeps only rows whose newest frame changed from the
    /// previous occurrence on the page (REQ-TRACE-069). View-only: never
    /// affects acquisition, recording or other views.
    pub(crate) changed_only: bool,
    /// Changed only also keeps rows whose comparison is Unknown, as an
    /// explicit category instead of hiding them.
    pub(crate) changed_unknown: bool,
}

/// Offered change-highlight durations in milliseconds of presentation time
/// (visual contract: Off/250/750/1500 ms); any other value is dropped.
pub(crate) const HIGHLIGHT_MS: [u16; 3] = [250, 750, 1500];

/// Duration that replaces a highlight saved by an earlier version in
/// measurement seconds.
const LEGACY_HIGHLIGHT_MS: u16 = 750;

/// A bounded, personal snapshot of view controls. Follow and selection are live view state.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TracePreferences {
    pub(crate) chronological: ModePreferences,
    pub(crate) fixed: ModePreferences,
    pub(crate) time_mode: TimeMode,
    /// Age instead of time in Fixed rows; absent when off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) time_age: bool,
    pub(crate) number_base: NumberBase,
    /// Absolute time in UTC (default: host local zone).
    pub(crate) time_utc: bool,
    /// 0 for files saved when `time_ms` counted raw clock milliseconds; 1 for
    /// milliseconds since the first frame. Old expressions are dropped on load.
    pub(crate) time_filter_version: u8,
    #[serde(
        skip_serializing_if = "FilterGroups::is_starter",
        deserialize_with = "crate::trace_filter_groups::deserialize_or_starter"
    )]
    pub(crate) groups: FilterGroups,
    /// Presentation profile. Files saved before profiles existed had an
    /// explicit column layout and open as Classic (REQ-TRACE-061).
    #[serde(default = "legacy_profile")]
    pub(crate) profile: TraceProfile,
    /// Collapsed-row signal preview.
    pub(crate) summary: SummaryPolicy,
    /// Selected plugin Trace View; absent for the built-in profiles.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<trace_view::Binding>,
    /// Pinned signal bindings, in user order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) pins: Vec<SignalPin>,
    /// Per-message summary signal choices.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) summary_signals: Vec<SummaryChoice>,
    /// Row colors of messages.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) message_colors: Vec<ColoredMessage>,
    /// Per-profile column layouts of Semantic, Combined and Raw.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) profile_columns: Vec<trace_profile::ProfileLayout>,
    /// Highlight in measurement seconds of an earlier version; read only,
    /// replaced by `change_highlight_ms`.
    #[serde(skip_serializing)]
    pub(crate) change_highlight_s: Option<u8>,
    /// Change highlight duration of Fixed rows; absent when off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) change_highlight_ms: Option<u16>,
    /// Fixed Changed-only filter; absent when off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) changed_only: bool,
    /// Changed only keeps the Unknown category too; absent when off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) changed_unknown: bool,
    /// XCP frames of project ECUs are left out; absent when they are shown.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) hide_xcp: bool,
    /// Observer settings; absent for all observers in their default order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) observers: Vec<trace_observers::Setting>,
}

const fn legacy_profile() -> TraceProfile {
    TraceProfile::Classic
}

impl Default for TracePreferences {
    fn default() -> Self {
        Self {
            chronological: ModePreferences::default(),
            fixed: ModePreferences::default(),
            time_mode: TimeMode::default(),
            time_age: false,
            number_base: NumberBase::default(),
            time_utc: false,
            // Missing version in older files still means the old time grammar.
            time_filter_version: 0,
            groups: FilterGroups::starter(),
            profile: TraceProfile::default(),
            summary: SummaryPolicy::default(),
            provider: None,
            pins: Vec::new(),
            summary_signals: Vec::new(),
            message_colors: Vec::new(),
            profile_columns: Vec::new(),
            change_highlight_s: None,
            change_highlight_ms: None,
            changed_only: false,
            changed_unknown: false,
            hide_xcp: false,
            observers: Vec::new(),
        }
    }
}

/// Current meaning of the saved Time filter.
const TIME_FILTER_VERSION: u8 = 1;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ModePreferences {
    pub(crate) sequence: String,
    pub(crate) time_ms: String,
    pub(crate) channel: String,
    pub(crate) id: String,
    pub(crate) format: Option<TraceFormat>,
    pub(crate) data: String,
    pub(crate) count: String,
    pub(crate) cycle_ms: String,
    pub(crate) dir: Option<TraceDirection>,
    pub(crate) name: String,
    pub(crate) dlc: String,
    /// Signal-value filter, `[Message.]Signal <op> <value>` (DEV-008).
    pub(crate) signal: String,
    pub(crate) sort: Column,
    pub(crate) descending: bool,
    /// Further sort columns; absent when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) then: Vec<SortLevel>,
    /// See [`ModeControls::related`]; absent when off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) related: bool,
}

/// Most columns a view sorts by at once (REQ-TRACE-007).
pub(crate) const MAX_SORT_COLUMNS: usize = 3;

/// A further sort column: it orders the rows that are equal in those before.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SortLevel {
    pub(crate) column: Column,
    #[serde(default)]
    pub(crate) descending: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TraceFormat {
    Classic,
    Fd,
}

/// Saved form of the direction filter.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TraceDirection {
    Rx,
    Tx,
}

impl From<TraceDirection> for EventDirection {
    fn from(direction: TraceDirection) -> Self {
        match direction {
            TraceDirection::Rx => Self::Rx,
            TraceDirection::Tx => Self::Tx,
        }
    }
}

impl From<EventDirection> for TraceDirection {
    fn from(direction: EventDirection) -> Self {
        match direction {
            EventDirection::Rx => Self::Rx,
            EventDirection::Tx => Self::Tx,
        }
    }
}

impl Default for ModePreferences {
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
            dir: None,
            name: String::new(),
            dlc: String::new(),
            signal: String::new(),
            sort: Column::Sequence,
            descending: false,
            then: Vec::new(),
            related: false,
        }
    }
}

impl TraceControls {
    /// Publishes the XCP routes of the project to both modes of this view.
    pub(crate) fn set_xcp_names(&mut self, names: &XcpNames) {
        for controls in [&mut self.chronological, &mut self.fixed] {
            if controls.xcp != *names {
                controls.xcp = names.clone();
            }
        }
    }

    /// Leaves the XCP frames of project ECUs out of both modes of this view.
    pub(crate) fn set_hide_xcp(&mut self, hide: bool) {
        self.chronological.hide_xcp = hide;
        self.fixed.hide_xcp = hide;
    }

    /// Uses these observers in both modes of this view.
    pub(crate) fn set_observers(&mut self, observers: trace_observers::Settings) {
        self.fixed.observers = observers.clone();
        self.chronological.observers = observers;
    }

    pub(crate) fn preferences(&self) -> TracePreferences {
        TracePreferences {
            chronological: ModePreferences::from(self.get(TraceMode::Chronological)),
            fixed: ModePreferences::from(self.get(TraceMode::Fixed)),
            time_mode: self.display.time_mode,
            time_age: self.display.age,
            number_base: self.display.base,
            time_utc: self.display.utc,
            time_filter_version: TIME_FILTER_VERSION,
            groups: self.chronological.groups.clone(),
            profile: self.display.profile,
            summary: self.display.summary,
            provider: self.provider.clone(),
            pins: self.pins.clone(),
            summary_signals: self.choices.clone(),
            message_colors: self.colors.clone(),
            profile_columns: self.layouts.clone(),
            change_highlight_s: None,
            change_highlight_ms: self.highlight_ms,
            changed_only: self.changed_only,
            changed_unknown: self.changed_unknown,
            hide_xcp: self.chronological.hide_xcp,
            observers: self.chronological.observers.to_vec(),
        }
    }

    pub(crate) fn restore_preferences(&mut self, mut preferences: TracePreferences) {
        if preferences.time_filter_version < TIME_FILTER_VERSION {
            // The old expression meant raw clock milliseconds; it would now
            // select different frames, so it is cleared instead of reinterpreted.
            preferences.chronological.time_ms.clear();
            preferences.fixed.time_ms.clear();
        }
        preferences
            .chronological
            .restore_into(self.get_mut(TraceMode::Chronological));
        preferences
            .fixed
            .restore_into(self.get_mut(TraceMode::Fixed));
        self.set_groups(preferences.groups);
        self.display = ViewDisplay {
            time_mode: preferences.time_mode,
            age: preferences.time_age,
            base: preferences.number_base,
            utc: preferences.time_utc,
            profile: preferences.profile,
            summary: preferences.summary,
        };
        // An invalid binding cannot be resolved or saved again; drop it.
        self.provider = preferences
            .provider
            .filter(|binding| binding.validate().is_ok());
        self.pins = trace_pins::sanitize(preferences.pins);
        self.choices = trace_profile::sanitize_choices(preferences.summary_signals);
        self.colors = trace_style::sanitize_colors(preferences.message_colors);
        self.layouts = trace_profile::sanitize_layouts(preferences.profile_columns);
        self.highlight_ms = preferences
            .change_highlight_ms
            .filter(|ms| HIGHLIGHT_MS.contains(ms))
            .or_else(|| {
                // An earlier measurement-time highlight stays on.
                preferences
                    .change_highlight_s
                    .is_some()
                    .then_some(LEGACY_HIGHLIGHT_MS)
            });
        self.changed_only = preferences.changed_only;
        self.changed_unknown = preferences.changed_unknown;
        self.set_hide_xcp(preferences.hide_xcp);
        self.set_observers(trace_observers::Settings::restore(preferences.observers));
    }

    pub(crate) fn set_groups(&mut self, mut groups: FilterGroups) {
        groups.settle();
        self.chronological.groups = groups.clone();
        self.fixed.groups = groups;
    }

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

impl From<&ModeControls> for ModePreferences {
    fn from(controls: &ModeControls) -> Self {
        Self {
            sequence: controls.sequence.clone(),
            time_ms: controls.time_ms.clone(),
            channel: controls.channel.clone(),
            id: controls.id.clone(),
            format: controls.format.map(|format| match format {
                CanFormat::Classic => TraceFormat::Classic,
                CanFormat::Fd => TraceFormat::Fd,
            }),
            data: controls.data.clone(),
            count: controls.count.clone(),
            cycle_ms: controls.cycle_ms.clone(),
            dir: controls.dir.map(TraceDirection::from),
            name: controls.name.clone(),
            dlc: controls.dlc.clone(),
            signal: controls.signal.clone(),
            sort: controls.sort,
            descending: controls.descending,
            then: controls.then.clone(),
            related: controls.related,
        }
    }
}

impl ModePreferences {
    fn restore_into(self, controls: &mut ModeControls) {
        let follow = controls.follow;
        let xcp = std::mem::take(&mut controls.xcp);
        *controls = ModeControls {
            sequence: self.sequence,
            time_ms: self.time_ms,
            channel: self.channel,
            id: self.id,
            format: self.format.map(|format| match format {
                TraceFormat::Classic => CanFormat::Classic,
                TraceFormat::Fd => CanFormat::Fd,
            }),
            data: self.data,
            count: self.count,
            cycle_ms: self.cycle_ms,
            dir: self.dir.map(EventDirection::from),
            name: self.name,
            dlc: self.dlc,
            signal: self.signal,
            sort: self.sort,
            descending: self.descending,
            then: self.then,
            related: self.related,
            // Follow is transient and intentionally remains as the user currently set it.
            follow,
            groups: FilterGroups::default(),
            xcp,
            // One choice for both modes; the view restores them.
            hide_xcp: false,
            observers: Default::default(),
        };
        // A file can hold what the header never makes.
        for level in std::mem::take(&mut controls.then) {
            controls.append_sort(level);
        }
    }
}

impl ModePreferences {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        // Existing expression grammar allows 64 values per numeric list, with u64 decimal
        // values at most 20 bytes each. ID atoms allow 0x plus eight hex digits. Payloads
        // allow 64 byte pairs. Caps are byte based to bound serialized input as well.
        const NUMBER_EXPRESSION_MAX: usize = 64 * 20 + 63 + 1;
        const ID_EXPRESSION_MAX: usize = 64 * 10 + 63 + 1;
        // A 64-byte value plus 64-byte mask may each use spaced pairs (191 bytes),
        // separated by `/`, with room for a prefix and moderate extra whitespace.
        const DATA_EXPRESSION_MAX: usize = 512;
        for value in [
            &self.sequence,
            &self.time_ms,
            &self.channel,
            &self.count,
            &self.cycle_ms,
            &self.dlc,
        ] {
            if value.len() > NUMBER_EXPRESSION_MAX {
                return Err("Trace numeric filter is too long");
            }
        }
        if self.id.len() > ID_EXPRESSION_MAX {
            return Err("Trace ID filter is too long");
        }
        if self.name.chars().count() > NAME_FILTER_MAX {
            return Err("Trace name filter is too long");
        }
        if self.data.len() > DATA_EXPRESSION_MAX {
            return Err("Trace payload filter is too long");
        }
        if self.signal.chars().count() > SIGNAL_FILTER_MAX {
            return Err("Trace signal filter is too long");
        }
        Ok(())
    }
}

/// Longest saved message-name filter in characters (the editor limit).
pub(crate) const NAME_FILTER_MAX: usize = 128;

pub(crate) struct ModeControls {
    pub(crate) sequence: String,
    pub(crate) time_ms: String,
    pub(crate) channel: String,
    pub(crate) id: String,
    pub(crate) format: Option<CanFormat>,
    pub(crate) data: String,
    pub(crate) count: String,
    pub(crate) cycle_ms: String,
    pub(crate) dir: Option<EventDirection>,
    /// Case-insensitive substring of the frame name.
    pub(crate) name: String,
    pub(crate) dlc: String,
    /// Signal-value filter text, `[Message.]Signal <op> <value>` (DEV-008).
    pub(crate) signal: String,
    pub(crate) sort: Column,
    pub(crate) descending: bool,
    /// Further sort columns. None while sorted by the sequence, which leaves
    /// no equal rows; no column twice.
    pub(crate) then: Vec<SortLevel>,
    /// Also list the other frames of a message or diagnostic exchange when
    /// one of its frames matches. Chronological mode only.
    pub(crate) related: bool,
    pub(crate) follow: bool,
    pub(crate) groups: FilterGroups,
    /// XCP routes that name frames; set by the host, never saved.
    pub(crate) xcp: XcpNames,
    /// Leave out the frames on these XCP routes. Same in both modes.
    pub(crate) hide_xcp: bool,
    /// Observers that name and explain frames. Same in both modes.
    pub(crate) observers: trace_observers::Settings,
}

const SEQUENCE_FILTER_ERROR: &str =
    "Enter a sequence number, range (10..20), list (1,2), or ! to exclude.";
const TIME_FILTER_ERROR: &str =
    "Enter whole milliseconds since start, a range, a list, or ! to exclude.";
const DLC_FILTER_ERROR: &str = "Enter a DLC, range (8..15), list, or ! to exclude.";
const CHANNEL_FILTER_ERROR: &str = "Enter a channel number, range, list, or ! to exclude.";
const COUNT_FILTER_ERROR: &str = "Enter a message count, range, list, or ! to exclude.";
const CYCLE_FILTER_ERROR: &str = "Enter cycle milliseconds, a range, a list, or ! to exclude.";

fn parse_channel_number(value: &str) -> Option<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|channel| (1..=u64::from(u32::MAX) + 1).contains(channel))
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
            dir: None,
            name: String::new(),
            dlc: String::new(),
            signal: String::new(),
            sort: Column::Sequence,
            descending: false,
            then: Vec::new(),
            related: false,
            follow: true,
            groups: FilterGroups::starter(),
            xcp: XcpNames::default(),
            hide_xcp: false,
            observers: Default::default(),
        }
    }
}

impl ModeControls {
    /// Sorts by one column alone.
    pub(crate) fn sort_only(&mut self, column: Column, descending: bool) {
        self.sort = column;
        self.descending = descending;
        self.then.clear();
    }

    /// All sort columns, the most important one first.
    pub(crate) fn sort_columns(&self) -> impl Iterator<Item = SortLevel> + '_ {
        let first = SortLevel {
            column: self.sort,
            descending: self.descending,
        };
        std::iter::once(first).chain(self.then.iter().copied())
    }

    /// Place of the column among the sort columns from 0, and whether it
    /// sorts descending.
    pub(crate) fn sort_place(&self, column: Column) -> Option<(usize, bool)> {
        let mut columns = self.sort_columns().enumerate();
        let (place, level) = columns.find(|(_, level)| level.column == column)?;
        Some((place, level.descending))
    }

    /// Adds a further sort column if it can order equal rows.
    fn append_sort(&mut self, level: SortLevel) {
        let full = 1 + self.then.len() >= MAX_SORT_COLUMNS;
        let ordered = self
            .sort_columns()
            .any(|before| before.column == Column::Sequence);
        if !full && !ordered && level.column.sortable() && self.sort_place(level.column).is_none() {
            self.then.push(level);
        }
    }

    /// Adds the column as a further one, then turns it around, then takes it
    /// out again. The capture order is no sort column that one can add to.
    pub(crate) fn cycle_sort(&mut self, column: Column) {
        match self.sort_place(column) {
            None if self.sort == Column::Sequence => self.sort_only(column, false),
            None => self.append_sort(SortLevel {
                column,
                descending: false,
            }),
            Some((0, false)) => self.descending = true,
            Some((place, false)) => self.then[place - 1].descending = true,
            Some((0, true)) => {
                if self.then.is_empty() {
                    self.sort_only(Column::Sequence, false);
                } else {
                    let next = self.then.remove(0);
                    self.sort = next.column;
                    self.descending = next.descending;
                }
            }
            Some((place, true)) => {
                self.then.remove(place - 1);
            }
        }
    }

    pub(crate) fn clear_filters(&mut self) {
        self.sequence.clear();
        self.time_ms.clear();
        self.channel.clear();
        self.id.clear();
        self.format = None;
        self.data.clear();
        self.count.clear();
        self.cycle_ms.clear();
        self.dir = None;
        self.name.clear();
        self.dlc.clear();
        self.signal.clear();
    }

    /// Replace only the selected column's filter using its projected row value.
    /// Missing cycle times have no numeric value to filter on.
    pub(crate) fn filter_row(
        &mut self,
        column: Column,
        row: &TraceRow<'_>,
        exclude: bool,
        ctx: &ViewContext<'_>,
    ) {
        let prefix = if exclude { "!" } else { "" };
        let event = row.event;
        match column {
            Column::Sequence => self.sequence = format!("{prefix}{}", row.first_sequence),
            Column::Time => {
                if let Some(ms) = ctx.relative_ms(&event.timestamp) {
                    self.time_ms = format!("{prefix}{ms}");
                }
            }
            Column::Channel => {
                self.channel = format!("{prefix}{}", u64::from(event.channel.get()) + 1);
            }
            Column::Id => self.id = format!("{prefix}{:X}", event.value.id().raw()),
            Column::Format => {
                let format = event.value.flags().format;
                self.format = Some(if exclude {
                    match format {
                        CanFormat::Classic => CanFormat::Fd,
                        CanFormat::Fd => CanFormat::Classic,
                    }
                } else {
                    format
                });
            }
            Column::Data => {
                use std::fmt::Write;
                self.data = format!("{prefix}=");
                for byte in event.value.data() {
                    write!(self.data, "{byte:02X}").expect("string write");
                }
            }
            Column::Count => self.count = format!("{prefix}{}", row.count),
            Column::Cycle => {
                if let Some(cycle) = row.cycle_ticks {
                    self.cycle_ms = format!("{prefix}{cycle}");
                }
            }
            Column::Dir => {
                self.dir = Some(match (event.direction, exclude) {
                    (EventDirection::Rx, false) | (EventDirection::Tx, true) => EventDirection::Rx,
                    (EventDirection::Tx, false) | (EventDirection::Rx, true) => EventDirection::Tx,
                });
            }
            Column::Dlc => self.dlc = format!("{prefix}{}", event.value.dlc()),
            Column::Name => {
                // Substring filter: only "contains this name" can be expressed.
                if let Some(name) = ctx.frame_name(event) {
                    if !exclude {
                        self.name = name.to_string().chars().take(NAME_FILTER_MAX).collect();
                    }
                }
            }
            Column::Delta
            | Column::Length
            | Column::Flags
            | Column::Interpretation
            | Column::Age
            | Column::Status
            | Column::Change
            | Column::Reference
            | Column::Plugin { .. } => {}
        }
        self.follow = false;
    }

    pub(crate) fn clear_column_filter(&mut self, column: Column) {
        match column {
            Column::Sequence => self.sequence.clear(),
            Column::Time => self.time_ms.clear(),
            Column::Channel => self.channel.clear(),
            Column::Id => self.id.clear(),
            Column::Format => self.format = None,
            Column::Data => self.data.clear(),
            Column::Count => self.count.clear(),
            Column::Cycle => self.cycle_ms.clear(),
            Column::Dir => self.dir = None,
            Column::Name => self.name.clear(),
            Column::Dlc => self.dlc.clear(),
            Column::Delta
            | Column::Length
            | Column::Flags
            | Column::Interpretation
            | Column::Age
            | Column::Status
            | Column::Change
            | Column::Reference
            | Column::Plugin { .. } => {}
        }
    }

    pub(crate) fn column_filter_active(&self, column: Column) -> bool {
        let text = match column {
            Column::Sequence => &self.sequence,
            Column::Time => &self.time_ms,
            Column::Channel => &self.channel,
            Column::Id => &self.id,
            Column::Format => return self.format.is_some(),
            Column::Data => &self.data,
            Column::Count => &self.count,
            Column::Cycle => &self.cycle_ms,
            Column::Dir => return self.dir.is_some(),
            Column::Name => &self.name,
            Column::Dlc => &self.dlc,
            Column::Delta
            | Column::Length
            | Column::Flags
            | Column::Interpretation
            | Column::Age
            | Column::Status
            | Column::Change
            | Column::Reference
            | Column::Plugin { .. } => return false,
        };
        !text.trim().is_empty()
    }

    /// Whether any filter narrows this mode's rows, including columns whose
    /// filter row is hidden in the mode. Backs the unseen-count upper-bound label.
    pub(crate) fn any_filter_active(&self) -> bool {
        [
            Column::Sequence,
            Column::Time,
            Column::Channel,
            Column::Id,
            Column::Format,
            Column::Data,
            Column::Count,
            Column::Cycle,
            Column::Dir,
            Column::Name,
            Column::Dlc,
        ]
        .into_iter()
        .any(|column| self.column_filter_active(column))
            || self.signal_filter_active()
            || self.groups.active()
            || self.leaves_out_xcp()
    }

    /// Whether frames can be missing because XCP is hidden. Without an ECU in
    /// the project the choice has no effect.
    pub(crate) fn leaves_out_xcp(&self) -> bool {
        self.hide_xcp && !self.xcp.is_empty()
    }

    /// Whether a signal-value filter text is set (valid or not).
    pub(crate) fn signal_filter_active(&self) -> bool {
        !self.signal.trim().is_empty()
    }

    /// Inline error of the signal filter against the loaded DBC, if any. A
    /// filter with an error does not filter.
    pub(crate) fn signal_filter_error(&self, dbc: &[DbcSlot]) -> Option<String> {
        trace_signal_filter::check(&self.signal, dbc).0
    }

    /// Advisory note of the signal filter (e.g. its message is shadowed).
    pub(crate) fn signal_filter_note(&self, dbc: &[DbcSlot]) -> Option<String> {
        trace_signal_filter::check(&self.signal, dbc).1
    }

    pub(crate) fn column_filter_text_mut(&mut self, column: Column) -> Option<&mut String> {
        Some(match column {
            Column::Sequence => &mut self.sequence,
            Column::Time => &mut self.time_ms,
            Column::Channel => &mut self.channel,
            Column::Id => &mut self.id,
            Column::Format => return None,
            Column::Data => &mut self.data,
            Column::Count => &mut self.count,
            Column::Cycle => &mut self.cycle_ms,
            Column::Name => &mut self.name,
            Column::Dlc => &mut self.dlc,
            Column::Dir
            | Column::Delta
            | Column::Length
            | Column::Flags
            | Column::Interpretation
            | Column::Age
            | Column::Status
            | Column::Change
            | Column::Reference
            | Column::Plugin { .. } => return None,
        })
    }

    /// Return the existing parser error for one column without changing its filter state.
    pub(crate) fn column_filter_error(&self, column: Column) -> Option<&'static str> {
        match column {
            Column::Sequence => {
                parse_number_filter(&self.sequence, |value| value.parse::<u64>().ok())
                    .is_none()
                    .then_some(SEQUENCE_FILTER_ERROR)
            }
            Column::Time => parse_number_filter(&self.time_ms, |value| value.parse::<u64>().ok())
                .is_none()
                .then_some(TIME_FILTER_ERROR),
            Column::Channel => parse_number_filter(&self.channel, parse_channel_number)
                .is_none()
                .then_some(CHANNEL_FILTER_ERROR),
            Column::Id => parse_id_filter(&self.id)
                .is_none()
                .then_some(ID_FILTER_ERROR),
            Column::Format => None,
            Column::Data => parse_data(&self.data)
                .is_none()
                .then_some(DATA_FILTER_ERROR),
            Column::Count => parse_number_filter(&self.count, |value| value.parse::<u64>().ok())
                .is_none()
                .then_some(COUNT_FILTER_ERROR),
            Column::Cycle => parse_number_filter(&self.cycle_ms, |value| value.parse::<u64>().ok())
                .is_none()
                .then_some(CYCLE_FILTER_ERROR),
            Column::Dlc => parse_number_filter(&self.dlc, |value| value.parse::<u64>().ok())
                .is_none()
                .then_some(DLC_FILTER_ERROR),
            Column::Dir
            | Column::Name
            | Column::Delta
            | Column::Length
            | Column::Flags
            | Column::Interpretation
            | Column::Age
            | Column::Status
            | Column::Change
            | Column::Reference
            | Column::Plugin { .. } => None,
        }
    }

    /// Bus events have a channel and direction, but no message ID, payload
    /// or decoded signal. Compile the shared applicable column filters once.
    pub(crate) fn bus_event_predicate(&self) -> impl Fn(u32, EventDirection) -> bool {
        let channels = parse_number_filter(&self.channel, parse_channel_number);
        let direction = self.dir;
        move |channel, dir| {
            channels.as_ref().is_some_and(|filter| {
                filter
                    .as_ref()
                    .is_none_or(|filter| filter.matches(u64::from(channel) + 1))
            }) && direction.is_none_or(|direction| direction == dir)
        }
    }

    /// Parses every column filter without a DBC; the signal filter is not
    /// bound (it needs the DBC, see [`Self::parse_filters_with`]).
    pub(crate) fn parse_filters(&self) -> Result<TraceFilters, &'static str> {
        self.parse_filters_with(&[])
    }

    /// Parses every filter; the signal filter is bound to `dbc`. A signal
    /// filter that does not parse or resolve is left out (the view is not
    /// filtered by it); [`Self::signal_filter_error`] reports why.
    pub(crate) fn parse_filters_with(&self, dbc: &[DbcSlot]) -> Result<TraceFilters, &'static str> {
        Ok(TraceFilters {
            xcp: self.xcp.clone(),
            hide_xcp: self.hide_xcp,
            observers: self.observers.clone(),
            groups: self.groups.compile(dbc),
            signal: trace_signal_filter::parse(&self.signal, dbc).ok().flatten(),
            sequence: parse_number_filter(&self.sequence, |value| value.parse::<u64>().ok())
                .ok_or(SEQUENCE_FILTER_ERROR)?,
            time_ms: parse_number_filter(&self.time_ms, |value| value.parse::<u64>().ok())
                .ok_or(TIME_FILTER_ERROR)?,
            channel: parse_number_filter(&self.channel, parse_channel_number)
                .ok_or(CHANNEL_FILTER_ERROR)?,
            id: parse_id_filter(&self.id).ok_or(ID_FILTER_ERROR)?,
            format: self.format,
            data: parse_data(&self.data).ok_or(DATA_FILTER_ERROR)?,
            count: parse_number_filter(&self.count, |value| value.parse::<u64>().ok())
                .ok_or(COUNT_FILTER_ERROR)?,
            cycle_ms: parse_number_filter(&self.cycle_ms, |value| value.parse::<u64>().ok())
                .ok_or(CYCLE_FILTER_ERROR)?,
            dir: self.dir,
            name: {
                let name = self.name.trim();
                (!name.is_empty()).then(|| name.to_lowercase())
            },
            dlc: parse_number_filter(&self.dlc, |value| value.parse::<u64>().ok())
                .ok_or(DLC_FILTER_ERROR)?,
        })
    }
}

pub(crate) struct TraceFilters {
    sequence: Option<NumberFilter<u64>>,
    time_ms: Option<NumberFilter<u64>>,
    channel: Option<NumberFilter<u64>>,
    id: Option<IdFilter>,
    format: Option<CanFormat>,
    data: Option<DataFilter>,
    count: Option<NumberFilter<u64>>,
    cycle_ms: Option<NumberFilter<u64>>,
    dir: Option<EventDirection>,
    /// Lower-cased substring of the frame name.
    name: Option<String>,
    dlc: Option<NumberFilter<u64>>,
    /// Signal-value filter bound to the DBC set it was parsed with.
    signal: Option<SignalFilter>,
    groups: Result<Compiled, String>,
    /// Names the Name filter and sort compare besides the DBC messages.
    pub(crate) xcp: XcpNames,
    pub(crate) observers: trace_observers::Settings,
    hide_xcp: bool,
}

impl TraceFilters {
    pub(crate) fn group_error(&self) -> Option<&str> {
        self.groups.as_ref().err().map(String::as_str)
    }

    /// Rows the signal filter could not decode so far.
    pub(crate) fn signal_undecodable(&self) -> u64 {
        self.signal
            .as_ref()
            .map_or(0, SignalFilter::undecodable)
            .saturating_add(self.groups.as_ref().map_or(0, Compiled::undecodable))
    }

    /// Whether `event` may be listed for the sake of a related frame. What the
    /// view leaves out on purpose stays out.
    pub(crate) fn may_accompany(&self, event: &Observed<CanFrame>, ctx: &ViewContext<'_>) -> bool {
        let transfer = crate::j1939_transport::completed_transfer(ctx.transfers, event);
        !(self.hide_xcp && crate::xcp_names::carries_xcp(&self.xcp, event))
            && self
                .groups
                .as_ref()
                .is_ok_and(|groups| !groups.stops(ctx.dbc, transfer.as_deref(), event))
    }

    pub(crate) fn matches(&self, row: &TraceRow<'_>, ctx: &ViewContext<'_>) -> bool {
        let event = row.event;
        let joined = self.signal.is_some() || self.groups.as_ref().is_ok_and(Compiled::has_groups);
        let transfer = joined
            .then(|| crate::j1939_transport::completed_transfer(ctx.transfers, event))
            .flatten();
        let transfer = transfer.as_deref();
        !(self.hide_xcp && crate::xcp_names::carries_xcp(&self.xcp, event))
            && self
                .groups
                .as_ref()
                .is_ok_and(|groups| groups.matches(ctx.dbc, transfer, event))
            && self
                .sequence
                .as_ref()
                .is_none_or(|filter| filter.matches(row.first_sequence))
            && self.time_ms.as_ref().is_none_or(|filter| {
                ctx.relative_ms(&event.timestamp)
                    .is_some_and(|ms| filter.matches(ms))
            })
            && self
                .channel
                .as_ref()
                .is_none_or(|filter| filter.matches(u64::from(event.channel.get()) + 1))
            && self
                .id
                .as_ref()
                .is_none_or(|filter| filter.matches(event.value.id().raw()))
            && self
                .format
                .is_none_or(|format| format == event.value.flags().format)
            && self
                .data
                .as_ref()
                .is_none_or(|filter| filter.matches(event.value.data()))
            && self
                .count
                .as_ref()
                .is_none_or(|filter| filter.matches(row.count))
            && self
                .cycle_ms
                .as_ref()
                .is_none_or(|filter| row.cycle_ticks.is_some_and(|cycle| filter.matches(cycle)))
            && self.dir.is_none_or(|dir| dir == event.direction)
            && self
                .dlc
                .as_ref()
                .is_none_or(|filter| filter.matches(u64::from(event.value.dlc())))
            && self
                .signal
                .as_ref()
                .is_none_or(|filter| filter.matches(ctx.dbc, transfer, event))
            && self.name.as_ref().is_none_or(|needle| {
                // Looked up per candidate row of the bounded page, and only
                // while a Name filter is set.
                ctx.frame_name(event).is_some_and(|name| {
                    contains_ignore_ascii_case(&name.to_string(), needle.as_bytes())
                })
            })
    }
}

/// Numeric sort key of `column` for a row, or `None` where the row has no value
/// (and for the columns sorted as byte slices or names).
pub(crate) fn numeric_sort_key(column: Column, row: &TraceRow<'_>) -> Option<u64> {
    let event = row.event;
    match column {
        Column::Sequence => Some(event.id.sequence),
        Column::Time => Some(event.timestamp.ticks),
        Column::Channel => Some(u64::from(event.channel.get())),
        Column::Id => Some(u64::from(event.value.id().raw())),
        Column::Format => Some(u64::from(
            event.value.flags().format == canexus_core::can::CanFormat::Fd,
        )),
        Column::Count => Some(row.count),
        Column::Cycle => row.cycle_ticks,
        Column::Delta => row.delta_ns,
        Column::Dir => Some(u64::from(event.direction == EventDirection::Tx)),
        Column::Dlc => Some(u64::from(event.value.dlc())),
        Column::Length => Some(u64::from(event.value.data_len())),
        Column::Flags => Some(flags_bits(event.value.flags())),
        Column::Data | Column::Name => None,
        // Never offered for sorting; a stale value keeps source order.
        Column::Interpretation
        | Column::Age
        | Column::Status
        | Column::Change
        | Column::Reference
        | Column::Plugin { .. } => Some(event.id.sequence),
    }
}

/// Whether `haystack` contains the already lower-cased `needle`, ignoring ASCII
/// case, without allocating. Non-ASCII characters compare exactly.
fn contains_ignore_ascii_case(haystack: &str, needle: &[u8]) -> bool {
    needle.is_empty()
        || haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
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

fn parse_hex_bytes(query: &str) -> Option<Vec<(u8, u8)>> {
    let mut words = query.split_whitespace();
    let Some(first) = words.next() else {
        return Some(Vec::new());
    };
    let bytes: Vec<(u8, u8)> = if let Some(second) = words.next() {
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
    Some(bytes)
}

fn parse_byte(pair: &[u8]) -> Option<(u8, u8)> {
    let nibble = |byte| match byte {
        b'?' => Some((0, 0)),
        byte => char::from(byte).to_digit(16).map(|digit| (digit as u8, 15)),
    };
    let (high, high_mask) = nibble(pair[0])?;
    let (low, low_mask) = nibble(pair[1])?;
    Some(((high << 4) | low, (high_mask << 4) | low_mask))
}

const DATA_FILTER_ERROR: &str =
    "Enter up to 64 hex byte pairs (12 AB), wildcard nibbles (A? ??), or value/mask. Use = for exact length and ! to exclude.";

#[derive(Debug, PartialEq, Eq)]
struct DataFilter {
    bytes: Vec<(u8, u8)>,
    exact: bool,
    exclude: bool,
}

impl DataFilter {
    fn matches(&self, data: &[u8]) -> bool {
        let matches_bytes = |window: &[u8]| {
            window
                .iter()
                .zip(&self.bytes)
                .all(|(&byte, &(value, mask))| byte & mask == value)
        };
        let matched = if self.exact {
            data.len() == self.bytes.len() && matches_bytes(data)
        } else {
            data.windows(self.bytes.len()).any(matches_bytes)
        };
        matched != self.exclude
    }
}

/// A payload expression matches contiguous bytes unless prefixed with '='.
/// A leading '!' negates the expression. Exact empty data is written '='.
fn parse_data(query: &str) -> Option<Option<DataFilter>> {
    let query = query.trim();
    if query.is_empty() {
        return Some(None);
    }
    let (query, exclude) = match query.strip_prefix('!') {
        Some(query) => (query.trim(), true),
        None => (query, false),
    };
    let (query, exact) = match query.strip_prefix('=') {
        Some(query) => (query.trim(), true),
        None => (query, false),
    };
    let bytes = if let Some((value, mask)) = query.split_once('/') {
        let mut value = parse_hex_bytes(value)?;
        let mask = parse_hex_bytes(mask)?;
        if value.is_empty() || value.len() != mask.len() {
            return None;
        }
        for ((byte, wildcard_mask), (mask, mask_bits)) in value.iter_mut().zip(mask) {
            if *wildcard_mask != 0xff || mask_bits != 0xff {
                return None;
            }
            *byte &= mask;
            *wildcard_mask = mask;
        }
        value
    } else {
        parse_hex_bytes(query)?
    };
    if bytes.is_empty() && !exact {
        return None;
    }
    Some(Some(DataFilter {
        bytes,
        exact,
        exclude,
    }))
}

#[derive(Debug, PartialEq, Eq)]
enum NumberMatch<T> {
    Range(RangeInclusive<T>),
    List(Vec<T>),
}

#[derive(Debug, PartialEq, Eq)]
struct NumberFilter<T> {
    matcher: NumberMatch<T>,
    exclude: bool,
}

impl<T: Ord> NumberFilter<T> {
    fn matches(&self, value: T) -> bool {
        let matched = match &self.matcher {
            NumberMatch::Range(range) => range.contains(&value),
            NumberMatch::List(values) => values.binary_search(&value).is_ok(),
        };
        matched != self.exclude
    }
}

fn parse_number_filter<T: Copy + Ord>(
    query: &str,
    parse_value: impl Fn(&str) -> Option<T>,
) -> Option<Option<NumberFilter<T>>> {
    let query = query.trim();
    if query.is_empty() {
        return Some(None);
    }
    let (query, exclude) = match query.strip_prefix('!') {
        Some(query) => (query.trim(), true),
        None => (query, false),
    };
    let matcher = if query.contains(',') {
        let mut values = Vec::new();
        for value in query.split(',') {
            if values.len() == MAX_ID_LIST {
                return None;
            }
            values.push(parse_value(value.trim())?);
        }
        values.sort_unstable();
        values.dedup();
        NumberMatch::List(values)
    } else {
        NumberMatch::Range(parse_range(query, parse_value)??)
    };
    Some(Some(NumberFilter { matcher, exclude }))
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

    #[test]
    fn time_column_converts_hardware_nanosecond_ticks_to_milliseconds() {
        use canexus_core::time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        };
        let stamp = |ticks, res| {
            EventTimestamp::new(
                ticks,
                ClockDomainId::new(1),
                res,
                TimestampOrigin::Hardware,
                TimestampQuality::Uncorrelated,
            )
        };
        let ms = TimestampResolution::new(1_000_000, 1).unwrap();
        let ns = TimestampResolution::new(1, 1).unwrap();
        let mut origins = crate::trace_format::TimeOrigins::default();
        let frame = |ticks, res| {
            let mut event = crate::trace_projection::test_event(0);
            event.timestamp = stamp(ticks, res);
            event
        };
        origins.record_first(&[frame(0, ms), frame(0, ns)]);
        let ctx = ViewContext {
            origins: Some(&origins),
            ..ViewContext::default()
        };
        assert_eq!(ctx.relative_ms(&stamp(25, ms)), Some(25));
        assert_eq!(ctx.relative_ms(&stamp(25_900_000, ns)), Some(25));
    }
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
        assert_eq!(
            filters.sequence,
            Some(NumberFilter {
                matcher: NumberMatch::Range(u64::MAX..=u64::MAX),
                exclude: false,
            })
        );
        assert_eq!(
            filters.time_ms,
            Some(NumberFilter {
                matcher: NumberMatch::Range(20..=30),
                exclude: false,
            })
        );
        assert_eq!(
            filters.channel,
            Some(NumberFilter {
                matcher: NumberMatch::Range(1..=u64::from(u32::MAX) + 1),
                exclude: false,
            })
        );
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
        for query in ["12ab", "12\tAB"] {
            let filter = parse_data(query).unwrap().unwrap();
            assert!(filter.matches(&[0x12, 0xab]));
            assert!(filter.matches(&[0, 0x12, 0xab, 0]));
            assert!(!filter.matches(&[0x12]));
        }
        for query in ["a5".repeat(64), "a5 ".repeat(64)] {
            let filter = parse_data(&query).unwrap().unwrap();
            assert!(filter.matches(&[0xa5; 64]));
            assert!(!filter.matches(&[0xa5; 63]));
        }
        assert_eq!(parse_data(&"a5".repeat(65)), None);
        assert_eq!(parse_data(&"a5 ".repeat(65)), None);
        for invalid in ["1", "1 2", "0x12", "12AB 34", "12 GG", "+1", "é"] {
            assert_eq!(parse_data(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn payload_masks_exact_length_and_exclusions() {
        for query in ["A? ?? 12", "A0 00 12/F0 00 FF"] {
            let filter = parse_data(query).unwrap().unwrap();
            assert!(filter.matches(&[0, 0xaf, 0xff, 0x12]));
            assert!(!filter.matches(&[0xbf, 0xff, 0x12]));
            assert!(!filter.matches(&[0xaf, 0x12]));
        }
        let filter = parse_data("=12 A?").unwrap().unwrap();
        assert!(filter.matches(&[0x12, 0xab]));
        assert!(!filter.matches(&[0, 0x12, 0xab]));
        assert!(parse_data("=").unwrap().unwrap().matches(&[]));
        assert!(!parse_data("=").unwrap().unwrap().matches(&[0]));
        assert!(parse_data("!=").unwrap().unwrap().matches(&[0]));
        assert!(!parse_data("!=").unwrap().unwrap().matches(&[]));
        assert!(!parse_data("!A?").unwrap().unwrap().matches(&[0xab]));
        for invalid in ["!", "!!12", "12/", "12/FFFF", "??/FF", "12/?F", "= /"] {
            assert_eq!(parse_data(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn numeric_lists_and_exclusions_are_bounded_and_preserve_ranges() {
        let parse = |value: &str| value.parse::<u64>().ok();
        let filter = parse_number_filter("! 1, 3, 3", parse).unwrap().unwrap();
        assert!(filter.matches(2));
        assert!(!filter.matches(1));
        assert!(!filter.matches(3));
        let filter = parse_number_filter("!2..4", parse).unwrap().unwrap();
        assert!(!filter.matches(2));
        assert!(!filter.matches(4));
        assert!(filter.matches(5));
        for invalid in ["!", "1,", "1,2..3", "3..1", "1,,2"] {
            assert_eq!(parse_number_filter(invalid, parse), None, "{invalid}");
        }
        let oversized = vec!["1"; MAX_ID_LIST + 1].join(",");
        assert_eq!(parse_number_filter(&oversized, parse), None);
        let controls = ModeControls {
            channel: "!1,0".into(),
            ..ModeControls::default()
        };
        assert!(controls.parse_filters().is_err());
    }

    #[test]
    fn column_filter_editor_and_clear_share_the_same_state() {
        let mut controls = ModeControls::default();
        for column in [
            Column::Sequence,
            Column::Time,
            Column::Channel,
            Column::Id,
            Column::Data,
            Column::Count,
            Column::Cycle,
        ] {
            assert!(!controls.column_filter_active(column));
            *controls.column_filter_text_mut(column).unwrap() = "1".into();
            assert!(controls.column_filter_active(column));
            controls.clear_column_filter(column);
            assert!(!controls.column_filter_active(column));
        }
        assert!(controls.column_filter_text_mut(Column::Format).is_none());
        controls.format = Some(CanFormat::Fd);
        assert!(controls.column_filter_active(Column::Format));
        controls.clear_column_filter(Column::Format);
        assert!(!controls.column_filter_active(Column::Format));
        controls.id = " ".into();
        assert!(!controls.column_filter_active(Column::Id));
    }

    #[test]
    fn column_filter_error_matches_the_existing_parser_for_each_column() {
        let mut controls = ModeControls::default();
        for (column, invalid) in [
            (Column::Sequence, "nope"),
            (Column::Time, "nope"),
            (Column::Channel, "0"),
            (Column::Id, "123/"),
            (Column::Data, "GG"),
            (Column::Count, "nope"),
            (Column::Cycle, "nope"),
        ] {
            *controls.column_filter_text_mut(column).unwrap() = invalid.into();
            assert_eq!(
                controls.column_filter_error(column),
                controls.parse_filters().err(),
                "{column:?} should expose the same error as the parser",
            );
            controls.clear_column_filter(column);
            assert_eq!(controls.column_filter_error(column), None);
        }
        assert_eq!(controls.column_filter_error(Column::Format), None);
    }

    #[test]
    fn several_sort_columns_are_saved_and_a_wrong_list_is_reduced() {
        let mut controls = ModeControls::default();
        let saved = |controls: &ModeControls| {
            serde_json::to_value(ModePreferences::from(controls)).unwrap()
        };
        assert!(saved(&controls).get("then").is_none());
        controls.sort_only(Column::Id, true);
        controls.cycle_sort(Column::Data);
        controls.cycle_sort(Column::Data);
        let mut value = saved(&controls);
        assert_eq!(
            value["then"],
            serde_json::json!([{"column": "data", "descending": true}])
        );
        let load = |value: &serde_json::Value| {
            let preferences: ModePreferences = serde_json::from_value(value.clone()).unwrap();
            let mut restored = ModeControls::default();
            preferences.restore_into(&mut restored);
            restored
        };
        assert_eq!(load(&value).then, controls.then);
        // Twice the same column, one without an order, and one too many.
        value["then"] = serde_json::json!([
            {"column": "id"}, {"column": "status"}, {"column": "dlc"},
            {"column": "name"}, {"column": "data"}
        ]);
        let columns = load(&value);
        let columns: Vec<_> = columns.sort_columns().map(|level| level.column).collect();
        assert_eq!(columns, [Column::Id, Column::Dlc, Column::Name]);
        // The sequence alone already orders every row.
        value["sort"] = "sequence".into();
        assert!(load(&value).then.is_empty());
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
    fn preference_snapshot_keeps_each_mode_and_leaves_follow_untouched() {
        let mut controls = TraceControls::default();
        let chronological = controls.get_mut(TraceMode::Chronological);
        chronological.id = "12G".into();
        chronological.sort = Column::Id;
        chronological.descending = true;
        chronological.follow = false;
        let fixed = controls.get_mut(TraceMode::Fixed);
        fixed.data = "=12 A?".into();
        fixed.sort = Column::Data;
        fixed.follow = false;

        let saved = controls.preferences();
        let mut restored = TraceControls::default();
        restored.restore_preferences(saved);
        assert_eq!(restored.get(TraceMode::Chronological).id, "12G");
        assert_eq!(restored.get(TraceMode::Chronological).sort, Column::Id);
        assert!(restored.get(TraceMode::Chronological).descending);
        assert_eq!(restored.get(TraceMode::Fixed).data, "=12 A?");
        assert_eq!(restored.get(TraceMode::Fixed).sort, Column::Data);
        assert!(restored.get(TraceMode::Chronological).follow);
        assert!(restored.get(TraceMode::Fixed).follow);

        restored.get_mut(TraceMode::Chronological).follow = false;
        restored.get_mut(TraceMode::Fixed).follow = false;
        restored.restore_preferences(controls.preferences());
        assert!(!restored.get(TraceMode::Chronological).follow);
        assert!(!restored.get(TraceMode::Fixed).follow);
    }

    #[test]
    fn full_length_spaced_payload_mask_is_within_the_saved_expression_bound() {
        let value = vec!["12"; 64].join(" ");
        let mask = vec!["F0"; 64].join(" ");
        let expression = format!("!{value}/{mask}");
        assert!(parse_data(&expression).is_some());

        let mut preferences = TracePreferences::default();
        preferences.chronological.data = expression;
        assert!(preferences.chronological.validate().is_ok());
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
        let mut origins = crate::trace_format::TimeOrigins::default();
        origins.record_first(&events);
        let ctx = ViewContext {
            origins: Some(&origins),
            ..ViewContext::default()
        };
        let controls = ModeControls {
            sequence: "10".into(),
            time_ms: "10..20".into(),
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
        fixed.retain(|row| filters.matches(row, &ctx));
        assert_eq!(fixed.len(), 1);
        assert_eq!(fixed[0].count, 2);
        let mut controls = controls;
        controls.data = "12 FF".into();
        assert!(!controls.parse_filters().unwrap().matches(&fixed[0], &ctx));
        controls.data.clear();
        controls.count = "3".into();
        assert!(!controls.parse_filters().unwrap().matches(&fixed[0], &ctx));
        controls.count.clear();
        fixed[0].cycle_ticks = None;
        assert!(!controls.parse_filters().unwrap().matches(&fixed[0], &ctx));
        controls.cycle_ms.clear();
        assert!(controls.parse_filters().unwrap().matches(&fixed[0], &ctx));
        assert!(project_rows(&events, TraceMode::Chronological)
            .iter()
            .all(|row| !filters.matches(row, &ctx)));
    }

    #[test]
    fn time_filter_never_matches_without_an_origin() {
        let events = [crate::trace_projection::test_event(3)];
        let rows = project_rows(&events, TraceMode::Chronological);
        let controls = ModeControls {
            time_ms: "0..1000000".into(),
            ..ModeControls::default()
        };
        let filters = controls.parse_filters().unwrap();
        assert!(!filters.matches(&rows[0], &ViewContext::default()));
    }

    #[test]
    fn old_time_filters_are_dropped_and_new_ones_kept() {
        let old: TracePreferences = serde_json::from_str(
            r#"{"chronological":{"time_ms":"10..20","id":"123"},"fixed":{"time_ms":"5"}}"#,
        )
        .unwrap();
        assert_eq!(old.time_filter_version, 0);
        let mut controls = TraceControls::default();
        controls.restore_preferences(old);
        assert!(controls.get(TraceMode::Chronological).time_ms.is_empty());
        assert!(controls.get(TraceMode::Fixed).time_ms.is_empty());
        assert_eq!(controls.get(TraceMode::Chronological).id, "123");
        controls.get_mut(TraceMode::Fixed).time_ms = "5".into();
        let saved = controls.preferences();
        assert_eq!(saved.time_filter_version, 1);
        let mut again = TraceControls::default();
        again.restore_preferences(saved);
        assert_eq!(again.get(TraceMode::Fixed).time_ms, "5");
    }

    #[test]
    fn name_matching_ignores_ascii_case_without_allocating() {
        assert!(contains_ignore_ascii_case("EngineStatus", b"gines"));
        assert!(contains_ignore_ascii_case("EngineStatus", b""));
        assert!(!contains_ignore_ascii_case("Eng", b"engine"));
    }

    #[test]
    fn the_signal_filter_is_per_mode_saved_validated_and_cleared() {
        let mut controls = TraceControls::default();
        controls.get_mut(TraceMode::Chronological).signal = "EngineSpeed > 1000".into();
        assert!(controls
            .get(TraceMode::Chronological)
            .signal_filter_active());
        assert!(controls.get(TraceMode::Chronological).any_filter_active());
        assert!(!controls.get(TraceMode::Fixed).any_filter_active());
        let saved = controls.preferences();
        assert!(saved.chronological.validate().is_ok());
        let json = serde_json::to_string(&saved).unwrap();
        let loaded: TracePreferences = serde_json::from_str(&json).unwrap();
        let mut again = TraceControls::default();
        again.restore_preferences(loaded);
        assert_eq!(
            again.get(TraceMode::Chronological).signal,
            "EngineSpeed > 1000"
        );
        assert!(again.get(TraceMode::Fixed).signal.is_empty());
        // Files saved before the filter existed load with it empty.
        let old: TracePreferences =
            serde_json::from_str(r#"{"chronological":{"id":"123"}}"#).unwrap();
        assert!(old.chronological.signal.is_empty());
        let mut long = saved.chronological.clone();
        long.signal = "x".repeat(SIGNAL_FILTER_MAX + 1);
        assert!(long.validate().is_err());
        again.get_mut(TraceMode::Chronological).clear_filters();
        assert!(again.get(TraceMode::Chronological).signal.is_empty());
    }

    #[test]
    fn a_signal_filter_that_does_not_resolve_leaves_rows_unfiltered() {
        let controls = ModeControls {
            signal: "Nope > 1".into(),
            ..ModeControls::default()
        };
        // Parsing the column filters still succeeds; the error is separate.
        let filters = controls.parse_filters_with(&[]).unwrap();
        let events = [crate::trace_query::tests::traffic(3)];
        let rows = project_rows(&events, TraceMode::Chronological);
        assert!(filters.matches(&rows[0], &ViewContext::default()));
        assert!(controls
            .signal_filter_error(&[])
            .is_some_and(|error| error.contains("Unknown signal")));
        assert_eq!(filters.signal_undecodable(), 0);
    }

    #[test]
    fn non_ascii_filters_at_the_character_limit_save_and_reload() {
        // 128 two-byte characters are 256 bytes: within the editor limit.
        let signal = "é".repeat(SIGNAL_FILTER_MAX);
        let name = "ü".repeat(NAME_FILTER_MAX);
        let mut controls = TraceControls::default();
        controls.get_mut(TraceMode::Chronological).signal = signal.clone();
        controls.get_mut(TraceMode::Chronological).name = name.clone();
        let saved = controls.preferences();
        assert!(saved.chronological.validate().is_ok());
        let json = serde_json::to_string(&saved).unwrap();
        let loaded: TracePreferences = serde_json::from_str(&json).unwrap();
        assert!(loaded.chronological.validate().is_ok());
        let mut again = TraceControls::default();
        again.restore_preferences(loaded);
        assert_eq!(again.get(TraceMode::Chronological).signal, signal);
        assert_eq!(again.get(TraceMode::Chronological).name, name);
        let mut over = saved.chronological.clone();
        over.signal.push('é');
        assert!(over.validate().is_err());
    }

    #[test]
    fn profile_and_summary_persist_and_older_files_open_as_classic() {
        let mut controls = TraceControls::default();
        assert_eq!(controls.display.profile, TraceProfile::Classic);
        controls.display.profile = TraceProfile::Semantic;
        controls.display.summary = SummaryPolicy::All;
        let json = serde_json::to_string(&controls.preferences()).unwrap();
        assert!(json.contains(r#""profile":"semantic""#), "{json}");
        let loaded: TracePreferences = serde_json::from_str(&json).unwrap();
        let mut restored = TraceControls::default();
        restored.restore_preferences(loaded);
        assert_eq!(restored.display.profile, TraceProfile::Semantic);
        assert_eq!(restored.display.summary, SummaryPolicy::All);
        // A file from before profiles had an explicit layout: Classic, with
        // the default summary.
        let old: TracePreferences =
            serde_json::from_str(r#"{"chronological":{"id":"123"}}"#).unwrap();
        assert_eq!(old.profile, TraceProfile::Classic);
        assert_eq!(old.summary, SummaryPolicy::Selected);
        assert!(serde_json::from_str::<TracePreferences>(r#"{"profile":"fancy"}"#).is_err());
        // The profile column is presentation only.
        assert!(!Column::Interpretation.filterable());
        assert!(!Column::Interpretation.sortable());
        assert!(Column::Name.sortable());
        // A plugin view binding is optional, saved verbatim and dropped only
        // when it is itself invalid (REQ-TRACE-067/068).
        assert!(old.provider.is_none());
        assert!(!json.contains("provider"), "{json}");
        let bound: TracePreferences = serde_json::from_str(
            r#"{"provider":{"plugin_id":"example.views","view_id":"latest","settings_version":2,"settings":[1,2]}}"#,
        )
        .unwrap();
        let mut restored = TraceControls::default();
        restored.restore_preferences(bound.clone());
        assert_eq!(restored.provider, bound.provider);
        assert_eq!(restored.preferences().provider, bound.provider);
        let invalid: TracePreferences = serde_json::from_str(
            r#"{"provider":{"plugin_id":"Bad Id","view_id":"latest","settings_version":2}}"#,
        )
        .unwrap();
        restored.restore_preferences(invalid);
        assert!(restored.provider.is_none());
        // Per-message summary choices persist per view and are validated.
        let chosen: TracePreferences = serde_json::from_str(
            r#"{"summary_signals":[{"channel":0,"id":256,"extended":false,"message":"Engine","signals":["Mode"]},{"channel":0,"id":257,"extended":false,"message":"Empty","signals":[]}]}"#,
        )
        .unwrap();
        restored.restore_preferences(chosen);
        assert_eq!(restored.choices.len(), 1);
        assert_eq!(restored.preferences().summary_signals, restored.choices);
        // Row colors persist per view, one per message.
        let colored: TracePreferences = serde_json::from_str(
            r#"{"message_colors":[{"channel":0,"id":256,"extended":false,"color":"amber"},{"channel":0,"id":256,"extended":false,"color":"cyan"}]}"#,
        )
        .unwrap();
        restored.restore_preferences(colored);
        assert_eq!(restored.colors.len(), 1);
        assert_eq!(restored.preferences().message_colors, restored.colors);
        // Per-profile column layouts persist per view and are validated;
        // files without them keep their saved form.
        assert!(
            !serde_json::to_string(&TraceControls::default().preferences())
                .unwrap()
                .contains("profile_columns")
        );
        let layouts: TracePreferences = serde_json::from_str(
            r#"{"profile_columns":[{"profile":"raw","fixed":["data","sequence"]},{"profile":"classic","fixed":["id"]}]}"#,
        )
        .unwrap();
        restored.restore_preferences(layouts);
        assert_eq!(restored.layouts.len(), 1);
        assert_eq!(restored.layouts[0].fixed, [Column::Data]);
        assert_eq!(restored.preferences().profile_columns, restored.layouts);
        // Change highlighting persists per view; unknown durations are dropped.
        let highlight: TracePreferences =
            serde_json::from_str(r#"{"change_highlight_ms":250}"#).unwrap();
        restored.restore_preferences(highlight);
        assert_eq!(restored.highlight_ms, Some(250));
        assert_eq!(restored.preferences().change_highlight_ms, Some(250));
        let odd: TracePreferences = serde_json::from_str(r#"{"change_highlight_ms":700}"#).unwrap();
        restored.restore_preferences(odd);
        assert_eq!(restored.highlight_ms, None);
        // An earlier seconds value opens with the default duration and is
        // saved in the new form only.
        let legacy: TracePreferences = serde_json::from_str(r#"{"change_highlight_s":3}"#).unwrap();
        restored.restore_preferences(legacy);
        assert_eq!(restored.highlight_ms, Some(LEGACY_HIGHLIGHT_MS));
        let saved = serde_json::to_string(&restored.preferences()).unwrap();
        assert!(saved.contains("\"change_highlight_ms\":750"), "{saved}");
        assert!(!saved.contains("change_highlight_s\""), "{saved}");
        // Changed only with the Unknown category round-trips.
        restored.changed_only = true;
        restored.changed_unknown = true;
        let mut reopened = TraceControls::default();
        reopened.restore_preferences(restored.preferences());
        assert!(reopened.changed_only && reopened.changed_unknown);
    }
}
