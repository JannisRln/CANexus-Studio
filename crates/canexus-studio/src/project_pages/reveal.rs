//! Brings a widget into view wherever it is in the main window, so that a
//! Trace and a plot on different pages can show each other's frames.

use canexus_project::{DockNode, WidgetInstance, WorkspaceCommand, WorkspacePage};
use craft_ui::docking::Layout;

use super::{decode_plot, read_view, Panel, ProjectPages, View, Views};
use crate::{extra_trace::ExtraTrace, plot::SignalBinding, Trace};

impl ProjectPages {
    /// Shows a widget: selects its page, docks it if it was minimized and
    /// brings its tab to the front.
    pub(crate) fn reveal(&mut self, widget: &str) -> Result<(Layout<Panel>, Views), String> {
        let page = self
            .reachable_pages()
            .find(|page| page.widgets.iter().any(|instance| instance.id == widget))
            .ok_or("The widget is not in the main window")?
            .id
            .clone();
        let mut model = self.model.clone();
        for command in [
            // Does nothing for a widget that is not minimized.
            WorkspaceCommand::RestoreWidget {
                widget: widget.to_owned(),
            },
            WorkspaceCommand::SelectPage { page: page.clone() },
        ] {
            model.apply(command).map_err(|error| error.to_string())?;
        }
        let (active, mut pages) = model.clone().into_parts();
        for page in &mut pages {
            bring_to_front(page, widget);
        }
        let model = model
            .replace_layout(active, pages)
            .map_err(|error| error.to_string())?;
        self.install_model(model, self.windows.clone(), false)
    }

    /// Pages of the main window, the shown one first.
    fn reachable_pages(&self) -> impl Iterator<Item = &WorkspacePage> {
        let active = self.model.active_page();
        let pages = self.model.pages().iter().filter(|page| !page.floating);
        let (shown, others): (Vec<_>, Vec<_>) = pages.partition(|page| page.id == active);
        shown.into_iter().chain(others)
    }

    fn reachable_widgets<'a>(
        &'a self,
        kind: &'a str,
    ) -> impl Iterator<Item = &'a WidgetInstance> + 'a {
        self.reachable_pages()
            .flat_map(|page| &page.widgets)
            .filter(move |widget| widget.kind == kind)
    }

    /// First Trace of the main window that can go to any frame: chronological
    /// and without filters. `open` gives the Trace of a widget that was shown
    /// before; the others count as saved.
    pub(crate) fn trace_for_frame<'a>(
        &self,
        open: impl Fn(Panel) -> Option<&'a ExtraTrace>,
    ) -> Option<String> {
        self.reachable_widgets("builtin.trace")
            .find(|widget| {
                let panel = self.slots.ids.get(&widget.id);
                let shown = panel.and_then(|&slot| open(Panel::ProjectWidget(slot)));
                shown.map_or_else(
                    || match read_view(widget, &self.home, None) {
                        Ok(View::Trace(view)) => {
                            let mut trace = Trace::default();
                            view.restore(&mut trace, false);
                            crate::extra_trace::shows_every_frame(&trace)
                        }
                        _ => false,
                    },
                    ExtraTrace::can_page_for_plot,
                )
            })
            .map(|widget| widget.id.clone())
    }

    /// First plot of the main window that shows one of the `wanted` signals.
    pub(crate) fn plot_with(&self, wanted: impl Fn(&SignalBinding) -> bool) -> Option<String> {
        self.reachable_widgets("builtin.graphics")
            .find(|widget| {
                decode_plot(&widget.configuration, &self.home)
                    .is_ok_and(|view| view.bindings.iter().any(&wanted))
            })
            .map(|widget| widget.id.clone())
    }

    /// Bus Statistics of the main window, on any page.
    pub(crate) fn statistics_widget(&self) -> Option<String> {
        let mut widgets = self.reachable_widgets("builtin.bus_statistics");
        widgets.next().map(|widget| widget.id.clone())
    }

    pub(crate) fn panel_of(&self, widget: &str) -> Option<Panel> {
        let slot = self.slots.ids.get(widget)?;
        Some(Panel::ProjectWidget(*slot))
    }

    pub(crate) fn widget_of(&self, panel: Panel) -> Option<&str> {
        let Panel::ProjectWidget(wanted) = panel else {
            return None;
        };
        let mut ids = self.slots.ids.iter();
        ids.find_map(|(id, &slot)| (slot == wanted).then_some(id.as_str()))
    }
}

/// Selects the tab of `widget` in its group.
pub(super) fn bring_to_front(page: &mut WorkspacePage, widget: &str) {
    for node in &mut page.nodes {
        if let DockNode::Tabs {
            widgets, active, ..
        } = node
        {
            if let Some(index) = widgets.iter().position(|id| id == widget) {
                *active = index;
            }
        }
    }
}
