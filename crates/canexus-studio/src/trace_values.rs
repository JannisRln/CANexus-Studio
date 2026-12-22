//! Values of plugin-computed Trace columns (REQ-TRACE-067).
//!
//! The plugin worker computes values for displayed frames only; this bounded
//! store keeps them for drawing. A value always belongs to one exact frame.
//! An earlier value of a Fixed row is offered separately and marked, so copy
//! and search never pair it with newer data.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, VecDeque},
    rc::Rc,
};

use canexus_core::{
    can::{CanFormat, CanFrame},
    event::{EventDirection, Observed},
    plugin_host::trace_view::{Value, ValueColumn, ValueKind, View},
};

/// Frames kept per provider view; far more than fit on screen.
const MAX_FRAMES: usize = 4096;
/// Consecutive failed requests after which a provider is no longer asked.
const MAX_FAILURES: u8 = 3;
/// Cell text of a value that is not computed yet.
pub(crate) const PENDING: &str = "\u{2026}";
const NONE: &str = "\u{2014}";

pub(crate) type SharedValues = Rc<RefCell<ValueStore>>;
/// Values of one frame, or why the plugin delivered none.
type Outcome = Result<Rc<[Value]>, Rc<str>>;
type FrameKey = (u64, u64);
/// Source, channel, identifier, extended, FD and transmit direction.
type RowKey = (u64, u32, u32, bool, bool, bool);

fn frame_key(event: &Observed<CanFrame>) -> FrameKey {
    (event.id.source.get(), event.id.sequence)
}

fn row_key(event: &Observed<CanFrame>) -> RowKey {
    (
        event.id.source.get(),
        event.channel.get(),
        event.value.id().raw(),
        event.value.id().is_extended(),
        event.value.flags().format == CanFormat::Fd,
        event.direction == EventDirection::Tx,
    )
}

#[derive(Default)]
struct ViewValues {
    /// The frame is compared on lookup, so a reused sequence number of
    /// another capture never shows a foreign value.
    frames: HashMap<FrameKey, (Observed<CanFrame>, Outcome)>,
    order: VecDeque<FrameKey>,
    latest: HashMap<RowKey, Rc<[Value]>>,
}

impl ViewValues {
    fn insert(&mut self, event: Observed<CanFrame>, cells: Result<Rc<[Value]>, Rc<str>>) {
        if let Ok(cells) = &cells {
            if self.latest.len() >= MAX_FRAMES {
                self.latest.clear();
            }
            self.latest.insert(row_key(&event), Rc::clone(cells));
        }
        let key = frame_key(&event);
        if self.frames.insert(key, (event, cells)).is_none() {
            self.order.push_back(key);
        }
        while self.order.len() > MAX_FRAMES {
            if let Some(old) = self.order.pop_front() {
                self.frames.remove(&old);
            }
        }
    }
}

struct Provider {
    access: bool,
    failures: u8,
    stopped: Option<Rc<str>>,
    views: BTreeMap<String, ViewValues>,
}

/// Values of every active provider.
#[derive(Default)]
pub(crate) struct ValueStore {
    providers: BTreeMap<String, Provider>,
    revision: u64,
}

impl ValueStore {
    /// Start an activation; `access` is the user's consent to read frames.
    pub(crate) fn open(&mut self, plugin: &str, access: bool) {
        self.revision += 1;
        self.providers.insert(
            plugin.to_owned(),
            Provider {
                access,
                failures: 0,
                stopped: None,
                views: BTreeMap::new(),
            },
        );
    }

    pub(crate) fn close(&mut self, plugin: &str) {
        self.revision += 1;
        self.providers.remove(plugin);
    }

    pub(crate) fn close_all(&mut self) {
        self.revision += 1;
        self.providers.clear();
    }

    /// Forget computed values and failures after another plugin command,
    /// which may have changed how the plugin computes them.
    pub(crate) fn invalidate(&mut self, plugin: &str) {
        self.revision += 1;
        if let Some(provider) = self.providers.get_mut(plugin) {
            provider.failures = 0;
            provider.stopped = None;
            provider.views.clear();
        }
    }

    pub(crate) fn insert(
        &mut self,
        plugin: &str,
        view: &str,
        rows: Vec<Observed<CanFrame>>,
        cells: Vec<Vec<Value>>,
    ) {
        self.revision += 1;
        if let Some(provider) = self.providers.get_mut(plugin) {
            provider.failures = 0;
            let values = provider.views.entry(view.to_owned()).or_default();
            for (row, cells) in rows.into_iter().zip(cells) {
                values.insert(row, Ok(cells.into()));
            }
        }
    }

    pub(crate) fn fail(
        &mut self,
        plugin: &str,
        view: &str,
        rows: Vec<Observed<CanFrame>>,
        reason: &str,
    ) {
        self.revision += 1;
        if let Some(provider) = self.providers.get_mut(plugin) {
            let reason: Rc<str> = reason.into();
            provider.failures = provider.failures.saturating_add(1);
            if provider.failures >= MAX_FAILURES {
                provider.stopped = Some(Rc::clone(&reason));
            }
            let values = provider.views.entry(view.to_owned()).or_default();
            for row in rows {
                values.insert(row, Err(Rc::clone(&reason)));
            }
        }
    }

    /// Why a view shows no plugin values, if that affects the whole view.
    pub(crate) fn problem(&self, plugin: &str) -> Option<String> {
        let provider = self.providers.get(plugin)?;
        if !provider.access {
            return Some(
                "This plugin was activated without access to Trace frames, so its own columns \
                 stay empty. Deactivate it in the Plugin Manager and allow frame access."
                    .to_owned(),
            );
        }
        provider.stopped.as_ref().map(|reason| {
            format!(
                "The plugin failed {MAX_FAILURES} times in a row and is no longer asked for \
                 values until its next command or activation. Last error: {reason}"
            )
        })
    }

    pub(crate) fn cells<'a>(&'a self, plugin: &str, view: &'a View) -> PluginCells<'a> {
        let provider = self.providers.get(plugin);
        PluginCells {
            view,
            values: provider.and_then(|provider| provider.views.get(&view.id)),
            askable: provider.is_some_and(|provider| provider.access && provider.stopped.is_none()),
            revision: self.revision,
        }
    }
}

/// Plugin columns of one drawn view.
#[derive(Clone, Copy)]
pub(crate) struct PluginCells<'a> {
    view: &'a View,
    values: Option<&'a ViewValues>,
    askable: bool,
    /// Changes whenever any cell text may have changed.
    pub(crate) revision: u64,
}

impl<'a> PluginCells<'a> {
    fn exact(&self, event: &Observed<CanFrame>) -> Option<&'a Result<Rc<[Value]>, Rc<str>>> {
        self.values?
            .frames
            .get(&frame_key(event))
            .filter(|(frame, _)| frame == event)
            .map(|(_, cells)| cells)
    }

    /// Whether the plugin still has to be asked about `event`.
    pub(crate) fn wanted(&self, event: &Observed<CanFrame>) -> bool {
        self.askable && self.exact(event).is_none()
    }

    fn format(&self, index: u8, cells: &[Value]) -> String {
        let index = usize::from(index);
        match (self.view.value_columns().nth(index), cells.get(index)) {
            (Some(column), Some(value)) => value_text(column, value),
            _ => NONE.to_owned(),
        }
    }

    /// Text of exactly this frame's value; never one of another frame.
    pub(crate) fn text(&self, index: u8, event: &Observed<CanFrame>) -> String {
        match self.exact(event) {
            Some(Ok(cells)) => self.format(index, cells),
            Some(Err(_)) => "Error".to_owned(),
            None if self.askable => PENDING.to_owned(),
            None => NONE.to_owned(),
        }
    }

    /// Value of an earlier frame of the same Fixed row while this frame's
    /// own value is outstanding. Callers must mark it as such.
    pub(crate) fn earlier(&self, index: u8, event: &Observed<CanFrame>) -> Option<String> {
        if !self.wanted(event) {
            return None;
        }
        let cells = self.values?.latest.get(&row_key(event))?;
        Some(self.format(index, cells))
    }

    /// Reason of a failed cell.
    pub(crate) fn error(&self, event: &Observed<CanFrame>) -> Option<&'a str> {
        self.exact(event)?.as_ref().err().map(AsRef::as_ref)
    }
}

/// Header text of a plugin column; the unit stands here, not in every cell.
pub(crate) fn header(column: &ValueColumn, title: Option<&str>) -> String {
    let title = title.unwrap_or(&column.id);
    match &column.unit {
        Some(unit) => format!("{title} ({unit})"),
        None => title.to_owned(),
    }
}

fn value_text(column: &ValueColumn, value: &Value) -> String {
    match value {
        Value::Missing => NONE.to_owned(),
        Value::Boolean(value) => if *value { "Yes" } else { "No" }.to_owned(),
        Value::Integer(value) => value.to_string(),
        Value::Number(value) => match column.decimals {
            Some(decimals) if column.kind == ValueKind::Number => {
                format!("{value:.*}", usize::from(decimals))
            }
            _ => value.to_string(),
        },
        Value::Text(text) => text.clone(),
        Value::Invalid(reason) => format!("Invalid: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canexus_core::{
        can::{CanFrameFlags, CanId},
        event::{ChannelId, RawEventId},
        time::{
            ClockDomainId, EventTimestamp, TimestampOrigin, TimestampQuality, TimestampResolution,
        },
        SourceId,
    };

    const PLUGIN: &str = "example.values";

    fn frame(sequence: u64, data: &[u8]) -> Observed<CanFrame> {
        Observed {
            id: RawEventId {
                source: SourceId::new(1),
                sequence,
            },
            channel: ChannelId::new(0),
            timestamp: EventTimestamp::new(
                sequence,
                ClockDomainId::new(1),
                TimestampResolution::new(1, 1).unwrap(),
                TimestampOrigin::Synthetic,
                TimestampQuality::Uncorrelated,
            ),
            direction: EventDirection::Rx,
            value: CanFrame::new(
                CanId::standard(0x100).unwrap(),
                CanFrameFlags::CLASSIC,
                data.len() as u8,
                data,
            )
            .unwrap(),
        }
    }

    fn view() -> View {
        serde_json::from_str(
            r#"{"id":"v","title":"V","settings_version":1,"modes":["fixed"],"columns":[
                {"field":"id"},
                {"value":{"id":"speed","kind":"number","unit":"km/h","decimals":1},"title":"Speed"},
                {"value":{"id":"ok","kind":"boolean"},"title":"OK"}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn values_belong_to_one_exact_frame_and_earlier_ones_are_separate() {
        let view = view();
        let mut store = ValueStore::default();
        store.open(PLUGIN, true);
        let first = frame(1, &[1]);
        assert!(store.cells(PLUGIN, &view).wanted(&first));
        assert_eq!(store.cells(PLUGIN, &view).text(0, &first), PENDING);
        store.insert(
            PLUGIN,
            "v",
            vec![first],
            vec![vec![Value::Number(12.34), Value::Boolean(false)]],
        );
        let cells = store.cells(PLUGIN, &view);
        assert_eq!(cells.text(0, &first), "12.3");
        assert_eq!(cells.text(1, &first), "No");
        assert!(!cells.wanted(&first));
        // The next frame of the row is pending; its predecessor is explicit.
        let next = frame(2, &[2]);
        assert_eq!(cells.text(0, &next), PENDING);
        assert_eq!(cells.earlier(0, &next).as_deref(), Some("12.3"));
        assert_eq!(cells.earlier(0, &first), None);
        // Another capture may reuse the sequence number, not the value.
        assert_eq!(cells.text(0, &frame(1, &[9])), PENDING);
        // Another plugin command may change the results.
        store.invalidate(PLUGIN);
        assert!(store.cells(PLUGIN, &view).wanted(&first));
    }

    #[test]
    fn missing_consent_and_repeated_failures_stop_requests_with_a_reason() {
        let view = view();
        let mut store = ValueStore::default();
        store.open(PLUGIN, false);
        let row = frame(1, &[1]);
        assert!(!store.cells(PLUGIN, &view).wanted(&row));
        assert_eq!(store.cells(PLUGIN, &view).text(0, &row), NONE);
        assert!(store.problem(PLUGIN).unwrap().contains("without access"));

        store.open(PLUGIN, true);
        for sequence in 1..=u64::from(MAX_FAILURES) {
            assert!(store.problem(PLUGIN).is_none());
            store.fail(PLUGIN, "v", vec![frame(sequence, &[1])], "bad reply");
        }
        assert!(store.problem(PLUGIN).unwrap().contains("bad reply"));
        let cells = store.cells(PLUGIN, &view);
        assert_eq!(cells.text(0, &row), "Error");
        assert_eq!(cells.error(&row), Some("bad reply"));
        assert!(!cells.wanted(&frame(99, &[1])));
        store.invalidate(PLUGIN);
        assert!(store.problem(PLUGIN).is_none());
        store.close(PLUGIN);
        assert!(!store.cells(PLUGIN, &view).wanted(&row));
    }

    #[test]
    fn the_store_is_bounded() {
        let mut values = ViewValues::default();
        for sequence in 0..(MAX_FRAMES as u64 + 10) {
            values.insert(frame(sequence, &[1]), Ok(Rc::from(vec![Value::Missing])));
        }
        assert_eq!(values.frames.len(), MAX_FRAMES);
        assert_eq!(values.order.len(), MAX_FRAMES);
        assert!(!values.frames.contains_key(&(1, 9)));
        assert!(values.frames.contains_key(&(1, 10)));
    }
}
