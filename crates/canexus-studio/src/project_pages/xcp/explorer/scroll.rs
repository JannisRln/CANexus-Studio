//! The result list of the Symbol Explorer scrolls through all entries. Only a
//! window around the visible ones is loaded; another one follows while the
//! list moves. The list keeps its place while entries are opened, filtered,
//! searched and loaded.
use super::{components, egui, is_behind, Actions, Explorer, Measuring, Page};
use crate::project_pages::xcp::symbol_index::{Access, MAX_ENTRIES, WINDOW};
use std::ops::Range;

/// Entries loaded beyond the visible ones before the next window is needed.
const MARGIN: usize = 48;

/// Where the list goes with the next results. A height is the distance of a
/// row from the top of the list, in points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(in super::super) enum Go {
    Top,
    /// The same entries. A changed search text decides itself.
    #[default]
    Stay,
    /// Other entries: the variable chosen by the user stays in place if it is
    /// visible, otherwise the first visible one.
    Keep,
    /// A certain row, in the middle if no height is given.
    Row(usize, Option<f32>),
}

/// First visible row.
#[derive(Clone, Copy, Debug)]
struct Top {
    id: usize,
    line: usize,
    y: f32,
}

/// The list as last drawn.
#[derive(Debug, Default)]
struct Seen {
    scroll: f32,
    top: Option<Top>,
    /// Height of the selected row, if it is visible.
    selected: Option<f32>,
    entries: Range<usize>,
}

/// The browser before a search.
#[derive(Debug, Default)]
struct Before {
    place: Go,
    tree: Option<bool>,
    focus: Option<usize>,
    picked: bool,
}

#[derive(Debug, Default)]
pub(super) struct Position {
    seen: Seen,
    /// Where the list goes when the running request is done.
    next: Go,
    /// The selection stays although the next page may not list it.
    hold: bool,
    /// Selection to restore with the next page, which can still list the row
    /// when the current one does not.
    restore: Option<(Option<usize>, bool)>,
    /// Line to scroll to and its height.
    line: Option<(usize, Option<f32>)>,
    before: Option<Before>,
    /// Where the list was drawn: a maximized or resized widget has another
    /// scroll area.
    area: Option<egui::Id>,
}

impl Position {
    /// Rows behind pointers belong to the index that made them; the pointer
    /// takes their place.
    pub fn release_behind(&mut self, page: Option<&Page>) {
        if let Some(top) = &mut self.seen.top {
            match page {
                Some(page) => top.id = page.index.indexed(top.id),
                None if is_behind(top.id) => self.seen.top = None,
                None => {}
            }
        }
        if let Some(before) = &mut self.before {
            before.focus = before.focus.filter(|&id| !is_behind(id));
            if matches!(before.place, Go::Row(id, _) if is_behind(id)) {
                before.place = Go::Top;
            }
        }
    }
}

/// Entries the list scrolls through.
fn entries(page: &Page) -> usize {
    let loaded = page.request.offset + page.loaded();
    page.total.min(MAX_ENTRIES.max(loaded))
}

fn covers(page: &Page, visible: &Range<usize>) -> bool {
    let start = page.request.offset;
    let end = start + page.loaded();
    (start == 0 || visible.start >= start + MARGIN)
        && (end >= entries(page) || visible.end + MARGIN <= end)
}

/// First entry of the window for the visible entries.
fn window(page: &Page, visible: &Range<usize>) -> usize {
    if covers(page, visible) {
        page.request.offset
    } else {
        ((visible.start + visible.end) / 2).saturating_sub(WINDOW / 2)
    }
}

impl Explorer {
    /// The place that stays when other entries are listed.
    fn kept(&self) -> Go {
        let seen = &self.position.seen;
        match (self.focus.filter(|_| self.picked), seen.selected, seen.top) {
            (Some(id), Some(y), _) => Go::Row(id, Some(y)),
            (_, _, Some(top)) if seen.scroll > 0.0 => Go::Row(top.id, Some(top.y)),
            _ => Go::Top,
        }
    }

    /// Without a filter, a tree lists a row only below opened parents.
    fn needs_parents(&self, search: &str) -> bool {
        search.is_empty()
            && self.view.tree(search)
            && self.view.only.is_none()
            && self.view.access == Access::All
    }

    /// Changes between tree and list.
    pub(super) fn switch(&mut self, page: Option<&Page>, search: &str, tree: bool) -> Go {
        self.view.tree = Some(tree);
        match (self.kept(), page) {
            (Go::Row(id, y), Some(page)) if self.needs_parents(search) => {
                let parents = page.index.ancestors(id);
                if self.picked && self.focus == Some(id) {
                    self.view.expanded.extend(parents);
                    Go::Row(id, y)
                } else {
                    // Scrolling alone opens nothing.
                    Go::Row(parents.last().copied().unwrap_or(id), y)
                }
            }
            (go, _) => go,
        }
    }

    /// Back to the browser after a search: to the variable chosen in the
    /// results, or to where the browser was.
    fn leave_search(&mut self, page: Option<&Page>) -> Go {
        let before = self.position.before.take().unwrap_or_default();
        self.view.collapsed.clear();
        self.view.tree = before.tree;
        let chosen = self
            .focus
            .filter(|_| self.picked && self.focus != before.focus);
        if let (Some(id), Some(page)) = (chosen, page) {
            if self.needs_parents("") {
                self.view.expanded.extend(page.index.ancestors(id));
            }
            return Go::Row(id, self.position.seen.selected);
        }
        self.position.restore = Some((before.focus, before.picked));
        self.position.hold = true;
        match before.place {
            Go::Stay => Go::Top,
            place => place,
        }
    }

    fn resolve(&mut self, page: Option<&Page>, search: &str, go: Go) -> Go {
        if matches!(go, Go::Top | Go::Row(..)) {
            if search.is_empty() {
                self.position.before = None;
            }
            return go;
        }
        let shown = page.map(|page| page.request.filter.as_str());
        if search.is_empty()
            && (self.position.before.is_some() || shown.is_some_and(|shown| !shown.is_empty()))
        {
            return self.leave_search(page);
        }
        match shown {
            Some("") if !search.is_empty() && self.position.before.is_none() => {
                self.position.before = Some(Before {
                    place: self.kept_scroll(),
                    tree: self.view.tree.take(),
                    focus: self.focus,
                    picked: self.picked,
                });
                self.view.collapsed.clear();
                Go::Top
            }
            // Less text finds more; the place stays. Other text shows its best
            // matches.
            Some(shown) if shown != search => {
                if search.len() < shown.len() && shown.contains(search) {
                    self.kept()
                } else {
                    Go::Top
                }
            }
            // The entries are gone, for example after Save Project.
            None => self.kept_scroll(),
            Some(_) if go == Go::Keep => self.kept(),
            Some(_) => Go::Stay,
        }
    }

    /// The place given by scrolling alone.
    fn kept_scroll(&self) -> Go {
        match self.position.seen.top {
            Some(top) if self.position.seen.scroll > 0.0 => Go::Row(top.id, Some(top.y)),
            _ => Go::Top,
        }
    }

    /// First entry to request and the row to find for a change of the list.
    pub(in super::super) fn request(
        &mut self,
        page: Option<&Page>,
        search: &str,
        go: Go,
    ) -> (usize, Option<usize>) {
        self.position.hold = go == Go::Stay;
        self.position.restore = None;
        let go = self.resolve(page, search, go);
        self.position.next = go;
        match (go, page) {
            (Go::Stay, Some(page)) => (window(page, &self.position.seen.entries), None),
            (Go::Row(id, _), Some(page)) => (0, Some(page.index.indexed(id))),
            (Go::Row(id, _), None) => (0, Some(id)),
            _ => (0, None),
        }
    }

    pub(in super::super) fn accept(&mut self, page: &mut Page) {
        self.view.ecu.clone_from(&page.request.view.ecu);
        let line = |id| {
            let at = page.candidates.iter().position(|c| c.id == id)?;
            Some(page.request.offset + at)
        };
        let top = Some((0, Some(0.0)));
        self.position.line = match std::mem::take(&mut self.position.next) {
            // Rows behind pointers count only while they are loaded, so the
            // same row can be on another line now.
            Go::Stay => self.position.seen.top.and_then(|top| {
                line(top.id)
                    .filter(|&line| line != top.line)
                    .map(|line| (line, Some(top.y)))
            }),
            Go::Row(id, y) => line(id).map(|line| (line, y)).or(top),
            Go::Top | Go::Keep => top,
        };
        let hold = std::mem::take(&mut self.position.hold);
        if let Some((focus, picked)) = self.position.restore.take() {
            self.focus = focus;
            self.picked = picked;
        }
        let stays = self.focus.is_some_and(|id| {
            page.candidates.iter().any(|c| c.id == id) || (hold && page.retain(id))
        });
        if !stays {
            self.focus = page.candidates.first().map(|c| c.id);
            self.picked = false;
        }
        self.forget_stale_values(page);
        self.preview = None;
    }

    /// The scrolled results.
    pub(super) fn results(
        &mut self,
        ui: &mut egui::Ui,
        page: &Page,
        tree: bool,
        height: f32,
        measuring: &Measuring,
        actions: &mut Actions,
    ) {
        let row = ui.spacing().interact_size.y;
        let gap = ui.spacing().item_spacing.y;
        let step = row + gap;
        let offset = page.request.offset;
        let loaded = page.loaded();
        let after = offset + page.candidates.len();
        let lines = after + entries(page).saturating_sub(offset + loaded);
        let content = (lines as f32 * step - gap).max(0.0);
        let mut area = egui::ScrollArea::vertical()
            .id_salt("symbol-results")
            .max_height(height)
            .auto_shrink(false);
        if let Some((line, y)) = self.position.line.take() {
            let y = y.unwrap_or((height - row) / 2.0);
            let end = (content - height).max(0.0);
            area = area.vertical_scroll_offset((line as f32 * step - y).clamp(0.0, end));
        } else if self.position.area != Some(ui.scope_id()) {
            area = area.vertical_scroll_offset(self.position.seen.scroll);
        }
        self.position.area = Some(ui.scope_id());
        area.show_viewport(ui, |ui, viewport| {
            ui.set_height(content);
            if lines == 0 {
                self.nothing_found(ui, page, actions);
            }
            let origin = ui.max_rect().min;
            let width = ui.available_width();
            let visible = (viewport.min.y / step) as usize
                ..((viewport.max.y / step).ceil() as usize).min(lines);
            let mut seen = Seen {
                scroll: viewport.min.y,
                ..Seen::default()
            };
            // One row more on both sides, so that Tab reaches the next one.
            for line in visible.start.saturating_sub(1)..(visible.end + 1).min(lines) {
                let y = line as f32 * step;
                let rect =
                    egui::Rect::from_min_size(origin + egui::vec2(0.0, y), egui::vec2(width, row));
                if line % 2 == 0 {
                    ui.painter()
                        .rect_filled(rect, 0.0, ui.visuals().faint_bg_color);
                }
                let c = line
                    .checked_sub(offset)
                    .and_then(|at| page.candidates.get(at));
                let y = y - viewport.min.y;
                if visible.contains(&line) {
                    if let Some(c) = c {
                        seen.top.get_or_insert(Top { id: c.id, line, y });
                        if self.focus == Some(c.id) {
                            seen.selected = Some(y);
                        }
                    }
                }
                // The identity follows the variable, not the line.
                let id = match c {
                    Some(c) => ui.scope_id().with(("row", c.id)),
                    None => ui.scope_id().with(("line", line)),
                };
                let builder = egui::UiBuilder::new().scope_id(id).max_rect(rect);
                ui.scope_builder(builder, |ui| match c {
                    Some(c) => self.result_row(ui, page, c, tree, measuring, actions),
                    None => {
                        ui.weak("…");
                    }
                });
            }
            let entry = |line: usize| {
                if line <= offset {
                    line
                } else if line >= after {
                    line - after + offset + loaded
                } else {
                    let behind = page.candidates[..line - offset]
                        .iter()
                        .filter(|c| is_behind(c.id));
                    line - behind.count()
                }
            };
            seen.entries = entry(visible.start.min(lines))..entry(visible.end);
            actions.load = !covers(page, &seen.entries) && window(page, &seen.entries) != offset;
            self.position.seen = seen;
        });
    }

    fn nothing_found(&mut self, ui: &mut egui::Ui, page: &Page, actions: &mut Actions) {
        if page.hidden_locals == 0 {
            let only = page.request.view.only.as_ref();
            ui.label(if only.is_some_and(|names| names.is_empty()) {
                "No favorites yet. The menu of a variable adds it."
            } else if page.index.complete {
                "No matches. Check the search mode and filters."
            } else {
                "No matches in the discoverable hierarchy. Check the qualified path and array indices."
            });
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label(if page.hidden_locals == 1 {
                "1 match is a hidden function local.".to_owned()
            } else {
                format!("{} matches are hidden function locals.", page.hidden_locals)
            });
            if components::button(
                ui,
                components::ButtonKind::Secondary,
                "Show function locals",
                true,
            )
            .clicked()
            {
                actions.locals = true;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_pages::xcp::symbol_index::{inspect, Request, View};
    use crate::project_pages::xcp::{ProjectUi, Tab, XcpView, WORKERS_BUSY};
    use crate::toolbar_icons::ToolbarIcon;
    use canexus_signal_engine::fixture::{encoding, Fixture, Member, Ty};
    use std::time::{Duration, Instant};

    /// 1000 variables and a structure in the middle, shown in a widget.
    struct Demo {
        ctx: egui::Context,
        project: ProjectUi,
        view: XcpView,
        time: f64,
        size: egui::Vec2,
        events: Vec<egui::Event>,
        texts: Vec<String>,
        _dir: tempfile::TempDir,
    }

    impl Demo {
        fn new() -> Self {
            let mut firmware = Fixture::default();
            let word = firmware.base("uint16_t", 2, encoding::UNSIGNED);
            let inner = firmware.record("Inner", &[("speed", word), ("load", word)]);
            let engine = firmware.record("Engine", &[("id", word), ("inner", inner)]);
            let unit = firmware.unit("car.c");
            for i in 0..1000 {
                if i == 500 {
                    firmware.variable(unit, "sig_499e", engine, Some(0x8000));
                }
                let name = format!("sig_{i:03}");
                firmware.variable(unit, &name, word, Some(0x1000 + i * 2));
            }
            Self::with(&firmware)
        }

        fn with(firmware: &Fixture) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let manifest = dir.path().join("canexus.toml");
            std::fs::write(
                &manifest,
                "schema_version = 1\n[project]\nname = \"ecu\"\n[resources]\nelf = [\"firmware.elf\"]\n",
            )
            .unwrap();
            std::fs::write(dir.path().join("firmware.elf"), firmware.elf()).unwrap();
            let mut project = ProjectUi::with_store_path(None);
            project.request_open(&manifest.display().to_string());
            let deadline = Instant::now() + Duration::from_secs(10);
            while project.is_loading() {
                let _ = project.poll();
                assert!(Instant::now() < deadline, "project load timed out");
                std::thread::sleep(Duration::from_millis(2));
            }
            let view = XcpView {
                artifact: Some("firmware.elf".into()),
                ..Default::default()
            };
            view.runtime.borrow_mut().tab = Tab::Symbols;
            let mut demo = Self {
                ctx: egui::Context::default(),
                project,
                view,
                time: 0.0,
                size: egui::vec2(560.0, 640.0),
                events: Vec::new(),
                texts: Vec::new(),
                _dir: dir,
            };
            demo.settle();
            demo
        }

        fn frame(&mut self) {
            self.time += 0.1;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
                time: Some(self.time),
                events: std::mem::take(&mut self.events),
                ..Default::default()
            };
            let (view, project) = (&mut self.view, &mut self.project);
            let mut output = self.ctx.run_ui(input, |ui| {
                view.show(ui, "page", &Default::default(), project, None);
            });
            output.textures_delta.clear();
            self.texts = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect();
        }

        /// Draws until nothing is loaded or scrolled any more.
        fn settle(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut quiet = 0;
            let mut last = 0.0;
            while quiet < 4 {
                self.frame();
                let state = self.view.runtime.borrow();
                // Cancelled searches may still run.
                let message = state.message.as_deref();
                assert!(message.is_none_or(|m| m == WORKERS_BUSY), "{message:?}");
                let scroll = state.explorer.position.seen.scroll;
                let busy = state.job.is_some()
                    || state.page.is_none()
                    || state.explorer.pending.is_some()
                    || scroll != last;
                last = scroll;
                drop(state);
                quiet = if busy { 0 } else { quiet + 1 };
                if busy {
                    std::thread::sleep(Duration::from_millis(1));
                }
                assert!(Instant::now() < deadline, "the list does not settle");
            }
        }

        fn wheel(&mut self, points: f32) {
            self.events = Self::wheel_events(points);
            self.settle();
        }

        fn wheel_events(points: f32) -> Vec<egui::Event> {
            vec![
                egui::Event::PointerMoved(egui::pos2(120.0, 300.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -points),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: Default::default(),
                },
            ]
        }

        fn search(&mut self, text: &str) {
            {
                let state = &mut *self.view.runtime.borrow_mut();
                state.search = text.into();
                state.explorer.pending = Some((0.0, Go::Keep));
            }
            self.settle();
        }

        fn explorer<R>(&self, read: impl FnOnce(&mut Explorer, &Page) -> R) -> R {
            let state = &mut *self.view.runtime.borrow_mut();
            read(&mut state.explorer, state.page.as_ref().unwrap())
        }

        fn pick(&mut self, name: &str) {
            self.explorer(|explorer, page| {
                let found = page.candidates.iter().find(|c| c.name == name).unwrap();
                explorer.pick(found.id);
            });
            self.settle();
        }

        /// Name and height of the first visible row.
        fn top(&self) -> (String, f32) {
            self.explorer(|explorer, page| {
                let top = explorer.position.seen.top.unwrap();
                (page.rows[top.id].name.clone(), top.y)
            })
        }

        /// Height of the chosen row.
        fn chosen(&self) -> Option<f32> {
            self.explorer(|explorer, _| explorer.position.seen.selected)
        }

        fn scroll(&self) -> f32 {
            self.explorer(|explorer, _| explorer.position.seen.scroll)
        }

        /// Variables drawn in the list.
        fn names(&self) -> Vec<String> {
            let names = self.texts.iter().filter(|t| t.starts_with("sig_"));
            names.cloned().collect()
        }

        fn shows(&self, text: &str) -> bool {
            self.texts.iter().any(|t| t == text)
        }
    }

    #[test]
    fn one_list_scrolls_through_every_entry() {
        let mut demo = Demo::new();
        assert_eq!(demo.top().0, "sig_000");
        assert!(demo.shows("1001 entries"), "{:?}", demo.texts);
        let mut last = 0.0;
        // Far beyond the first window, then in steps across its borders.
        for points in [9000.0, 500.0, 500.0, 500.0, -700.0, -700.0] {
            demo.wheel(points);
            let scroll = demo.scroll();
            assert!((scroll - last - points).abs() < 1.0, "{last} {scroll}");
            last = scroll;
            assert!(!demo.shows("…"), "not loaded: {:?}", demo.texts);
        }
        demo.wheel(100_000.0);
        assert!(demo.shows("sig_999"), "{:?}", demo.texts);
        demo.wheel(-100_000.0);
        assert_eq!(demo.top(), ("sig_000".into(), 0.0));
    }

    #[test]
    fn another_size_of_the_widget_keeps_the_place() {
        let mut demo = Demo::new();
        demo.wheel(6000.0);
        let top = demo.top();
        for width in [1200.0, 560.0] {
            demo.size.x = width;
            demo.settle();
            assert_eq!(demo.top(), top);
        }
        // Scrolling goes on from there.
        demo.size.x = 1200.0;
        demo.wheel(100.0);
        assert!((demo.scroll() - 6100.0).abs() < 1.0);
    }

    #[test]
    fn results_stay_visible_while_the_next_ones_load() {
        let mut demo = Demo::new();
        demo.wheel(3000.0);
        let (top, texts) = (demo.top(), demo.names());
        assert!(texts.len() > 5);
        {
            let state = &mut *demo.view.runtime.borrow_mut();
            state.search = "inner".into();
            state.explorer.pending = Some((0.0, Go::Keep));
        }
        // Other tests may use all workers; the list stays until one is free.
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            demo.frame();
            assert_eq!((demo.top(), demo.names()), (top.clone(), texts.clone()));
            if demo.view.runtime.borrow().job.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "the search does not start");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn clearing_a_search_returns_to_the_same_place() {
        let mut demo = Demo::new();
        demo.wheel(7000.0);
        let top = demo.top();
        // Letter by letter in both directions; best matches come first.
        for text in ["i", "in", "inner"] {
            demo.search(text);
            assert_eq!(demo.scroll(), 0.0);
        }
        demo.search("in");
        demo.search("");
        assert_eq!(demo.top(), top);

        // The same with a search that was never shown.
        demo.view.runtime.borrow_mut().search = "sig".into();
        demo.explorer(|explorer, _| explorer.pending = Some((0.0, Go::Keep)));
        demo.frame();
        demo.search("");
        assert_eq!(demo.top(), top);
    }

    #[test]
    fn a_variable_chosen_in_the_results_stays_in_place() {
        let mut demo = Demo::new();
        demo.wheel(2000.0);
        demo.search("inner");
        demo.pick("sig_499e.inner.speed");
        let height = demo.chosen().unwrap();
        // Less text lists more, with other ranks.
        demo.search("e");
        assert!((demo.chosen().unwrap() - height).abs() < 1.0);
        demo.search("");
        assert!((demo.chosen().unwrap() - height).abs() < 1.0);
        demo.explorer(|explorer, page| {
            assert!(explorer.view.tree(""));
            let id = explorer.focus.unwrap();
            assert_eq!(page.rows[id].name, "sig_499e.inner.speed");
        });
        // It has neighbours again, in the tree with their last name only.
        assert!(
            demo.shows("load") && demo.shows("sig_500"),
            "{:?}",
            demo.texts
        );
    }

    #[test]
    fn deleting_text_keeps_the_scrolled_results() {
        let mut demo = Demo::new();
        demo.search("sig_");
        demo.wheel(5000.0);
        let top = demo.top();
        demo.search("sig");
        assert_eq!(demo.top(), top);
    }

    #[test]
    fn opening_and_filtering_do_not_move_the_list() {
        let mut demo = Demo::new();
        demo.explorer(|explorer, _| explorer.position.line = Some((495, Some(-7.0))));
        demo.settle();
        let top = demo.top();
        let toggle = |demo: &mut Demo| {
            demo.explorer(|explorer, page| {
                let id = page.index.find("sig_499e")[0];
                if !explorer.view.expanded.remove(&id) {
                    explorer.view.expanded.insert(id);
                }
                explorer.pending = Some((0.0, Go::Stay));
            });
            demo.settle();
        };
        toggle(&mut demo);
        assert_eq!(demo.top(), top);
        assert!(demo.shows("inner"), "{top:?} {:?}", demo.texts);
        toggle(&mut demo);
        assert_eq!(demo.top(), top);
        for access in [Access::Scalar, Access::All] {
            demo.explorer(|explorer, _| {
                explorer.view.access = access;
                explorer.pending = Some((0.0, Go::Keep));
            });
            demo.settle();
            let now = demo.top();
            assert_eq!(now.0, top.0);
            assert!((now.1 - top.1).abs() < 1.0);
        }
    }

    #[test]
    fn a_list_shows_whole_names_and_no_tree() {
        let mut demo = Demo::new();
        demo.wheel(3000.0);
        let top = demo.top();
        let switch = |demo: &mut Demo, tree| {
            {
                let state = &mut *demo.view.runtime.borrow_mut();
                let go = state
                    .explorer
                    .switch(state.page.as_ref(), &state.search, tree);
                state.explorer.pending = Some((0.0, go));
            }
            demo.settle();
        };
        switch(&mut demo, false);
        assert_eq!(demo.top().0, top.0);
        demo.wheel(100_000.0);
        for name in ["sig_499e.id", "sig_499e.inner.speed"] {
            assert!(demo.shows(name), "{:?}", demo.texts);
        }
        assert!(!demo.texts.iter().any(|t| t.contains("tree")));
        // The choice of the list survives a search.
        demo.search("load");
        assert!(demo.shows("sig_499e.inner.load"));
        demo.search("");
        assert_eq!(demo.explorer(|explorer, _| explorer.view.tree), Some(false));
        assert!(demo.shows("sig_499e.inner.load"));
        // The tree finds a listed member below its closed parents.
        demo.pick("sig_499e.inner.load");
        switch(&mut demo, true);
        assert!(demo.chosen().is_some());
        assert!(demo.shows("load") && demo.shows("inner"));
    }

    #[test]
    fn rows_show_the_kind_and_size_of_a_variable() {
        let mut firmware = Fixture::default();
        let word = firmware.base("uint16_t", 2, encoding::UNSIGNED);
        let member = |name: &str, ty, offset, bits| Member {
            name: Some(name.into()),
            ty,
            offset,
            bits,
        };
        let values = firmware.array(word, &[4]);
        let state = firmware.add(Ty::Struct {
            name: Some("State".into()),
            size: 10,
            members: vec![
                member("ready", word, 0, Some((3, 2))),
                member("values", values, 2, None),
            ],
        });
        let pointer = firmware.add(Ty::Pointer(state));
        let unit = firmware.unit("car.c");
        firmware.variable(unit, "state", state, Some(0x1000));
        firmware.variable(unit, "active", pointer, Some(0x2000));
        let mut demo = Demo::with(&firmware);
        // The same members, also behind the pointer.
        let open = demo.explorer(|_, page| {
            let ids: Vec<_> = page.candidates.iter().map(|c| c.id).collect();
            assert_eq!(ids.len(), 2);
            ids
        });
        demo.view
            .runtime
            .borrow_mut()
            .explorer
            .view
            .expanded
            .extend(open);
        demo.view.runtime.borrow_mut().explorer.pending = Some((0.0, Go::Keep));
        demo.settle();
        let rows = demo.explorer(|_, page| {
            page.candidates
                .iter()
                .map(|c| {
                    let row = &page.rows[c.id];
                    let (icon, name) = super::super::symbol(row);
                    (row.leaf.clone(), icon, name, super::super::size_label(row))
                })
                .collect::<Vec<_>>()
        });
        let row = |leaf: &str, icon, name, size: &str| (leaf.to_owned(), icon, name, size.into());
        let members = [
            row("ready", ToolbarIcon::Bitfield, "Bitfield", "2 bit"),
            row("values", ToolbarIcon::Array, "Array", "8 B"),
        ];
        let mut expected = vec![row("state", ToolbarIcon::Structure, "Structure", "10 B")];
        expected.extend(members.clone());
        let size = format!("{} B", firmware.size_of(pointer));
        expected.push(row("active", ToolbarIcon::Pointer, "Pointer", &size));
        expected.extend(members);
        assert_eq!(rows, expected);
        assert!(demo.texts.iter().any(|text| text == "uint16_t[4]"));
    }

    /// Times with a large firmware, for DEV-045. Run it in release mode.
    #[test]
    #[ignore = "measurement; run in release mode with --nocapture"]
    fn times_with_a_large_firmware() {
        let mut firmware = Fixture::default();
        let word = firmware.base("uint16_t", 2, encoding::UNSIGNED);
        let names: Vec<String> = (0..20).map(|i| format!("member_{i:02}")).collect();
        let members: Vec<_> = names.iter().map(|name| (name.as_str(), word)).collect();
        let record = firmware.record("State", &members);
        let unit = firmware.unit("car.c");
        for i in 0..200_000 {
            firmware.variable(unit, &format!("sig_{i:06}"), word, Some(0x1000 + i * 2));
        }
        for i in 0..10_000 {
            let address = 0x100_0000 + i * 64;
            firmware.variable(unit, &format!("state_{i:05}"), record, Some(address));
        }
        let mut demo = Demo::with(&firmware);
        let index = demo.explorer(|_, page| page.index.clone());
        let request = |filter: &str, tree, offset, limit, around: Option<usize>| {
            let request = Request {
                artifact: "firmware.elf".into(),
                filter: filter.into(),
                view: View {
                    tree: Some(tree),
                    ..Default::default()
                },
                offset,
                limit,
                around,
                selected: Vec::new(),
            };
            inspect(None, request, Some(index.clone()), &Default::default()).unwrap()
        };
        let time = |name: &str, run: &mut dyn FnMut(usize)| {
            let mut times: Vec<_> = (0..20)
                .map(|i| {
                    let start = Instant::now();
                    run(i);
                    start.elapsed().as_secs_f64() * 1e3
                })
                .collect();
            times.sort_by(f64::total_cmp);
            println!(
                "{name}: median {:.2} ms, worst {:.2} ms",
                times[10], times[19]
            );
        };
        println!("{} entries in the index", index.scanned);
        let middle = index.find("sig_100000")[0];
        // Every offset differs, so that no page comes from the cache.
        time("tree, 64 rows", &mut |i| {
            drop(request("", true, 90_000 + i, 64, None))
        });
        time("tree, window", &mut |i| {
            drop(request("", true, 90_000 + i, WINDOW, None))
        });
        time("tree, around a row", &mut |i| {
            drop(request("", true, 0, WINDOW, Some(middle + i)));
        });
        time("list, first window", &mut |i| {
            drop(request("", false, i, WINDOW, None))
        });
        time("list, entry 100,000", &mut |i| {
            drop(request("", false, 100_000 + i, WINDOW, None));
        });
        time("list, around a row", &mut |i| {
            drop(request("", false, 0, WINDOW, Some(middle + i)));
        });
        time("search, first window", &mut |i| {
            drop(request(&format!("member {i}"), false, 0, WINDOW, None));
        });
        time("frame at rest", &mut |_| demo.frame());
        demo.wheel(2_000_000.0);
        time("frame while scrolling", &mut |_| {
            demo.events = Demo::wheel_events(300.0);
            demo.frame();
        });
    }
}
