//! Portable workspace definitions, independent of the desktop toolkit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use toml::{Table, Value};

use crate::{definition::quote, LoadError};

/// Version of the optional project workspace section.
pub const WORKSPACE_SCHEMA_VERSION: u32 = 1;
/// Bound on the number of pages in one project.
pub const MAX_WORKSPACE_PAGES: usize = 32;
/// Bound on the total number of widget instances in one project.
pub const MAX_WORKSPACE_WIDGETS: usize = 256;
const MAX_NODES: usize = 512;
const MAX_DEPTH: usize = 16;
const MAX_CONFIG_BYTES: usize = 16_384;
const MAX_TOTAL_CONFIG_BYTES: usize = 262_144;

/// A registered widget instance. Unknown widget kinds remain portable data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WidgetInstance {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub configuration_version: u32,
    /// Provider-owned portable configuration; never execute it during parsing.
    pub configuration: String,
}

/// Axis of a two-child docking split.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DockAxis {
    Horizontal,
    Vertical,
}

/// One named node of a portable docking forest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DockNode {
    Tabs {
        id: String,
        widgets: Vec<String>,
        active: usize,
    },
    Split {
        id: String,
        axis: DockAxis,
        ratio_per_mille: u16,
        first: String,
        second: String,
    },
}

impl DockNode {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Tabs { id, .. } | Self::Split { id, .. } => id,
        }
    }
}

/// A detached dock tree with portable logical dimensions, not monitor IDs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FloatingGroup {
    pub root: String,
    pub width: u32,
    pub height: u32,
}

/// A named, ordered workspace page, with its own dock tree and widgets.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspacePage {
    /// User-defined portable file stem; stable across display-title changes.
    pub id: String,
    pub name: String,
    pub floating: bool,
    pub root: Option<String>,
    pub widgets: Vec<WidgetInstance>,
    pub nodes: Vec<DockNode>,
    pub floating_groups: Vec<FloatingGroup>,
    /// Widgets parked in the page toolbar, in toolbar order. A widget is
    /// either docked exactly once or minimized; it keeps its identity and
    /// configuration until explicitly removed.
    pub minimized: Vec<String>,
}

/// Validated project workspace. Replace it transactionally via `new`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceDefinition {
    pub(super) active_page: String,
    pub(super) pages: Vec<WorkspacePage>,
    // Draft-only rename provenance, newest source first; never serialized.
    pub(crate) page_renames: BTreeMap<String, Vec<String>>,
}

fn invalid(message: impl Into<String>) -> LoadError {
    LoadError::Schema {
        key_path: "workspace".to_owned(),
        message: message.into(),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 96
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// Validates a user-chosen page file stem for Windows, Linux and Git.
///
/// Names use 1–64 lowercase ASCII letters, digits, hyphens or underscores,
/// start with a letter, and exclude Windows device names. They are never
/// generated from a counter or UUID.
#[must_use]
pub fn valid_page_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > 64
        || !name.as_bytes()[0].is_ascii_lowercase()
        || !name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
    {
        return false;
    }
    portable_stem(name)
}

pub(crate) fn portable_stem(name: &str) -> bool {
    if matches!(name, "con" | "prn" | "aux" | "nul") {
        return false;
    }
    for prefix in ["com", "lpt"] {
        if let Some(suffix) = name.strip_prefix(prefix) {
            if suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit() {
                return false;
            }
        }
    }
    true
}

fn valid_label(label: &str) -> bool {
    !label.trim().is_empty() && label.len() <= 256 && !label.chars().any(char::is_control)
}

impl WorkspaceDefinition {
    /// Validates identities, resource bounds, and exactly-once placement of
    /// every widget, either in a dock tree or in the minimized toolbar.
    pub fn new(active_page: String, pages: Vec<WorkspacePage>) -> Result<Self, LoadError> {
        if pages.is_empty() || pages.len() > MAX_WORKSPACE_PAGES {
            return Err(invalid("workspace must contain 1 to 32 pages"));
        }
        let mut page_ids = BTreeSet::new();
        let mut widget_ids = BTreeSet::new();
        let mut total_config = 0usize;
        for page in &pages {
            if !valid_page_name(&page.id)
                || !page_ids.insert(page.id.as_str())
                || !valid_label(&page.name)
            {
                return Err(invalid("invalid or duplicate page identity/name"));
            }
            if page.widgets.len() > MAX_WORKSPACE_WIDGETS
                || page.nodes.len() > MAX_NODES
                || page.floating_groups.len() > MAX_WORKSPACE_WIDGETS
            {
                return Err(invalid("page exceeds workspace limits"));
            }
            for widget in &page.widgets {
                if !valid_id(&widget.id)
                    || !widget_ids.insert(widget.id.as_str())
                    || !valid_id(&widget.kind)
                    || !valid_label(&widget.title)
                    || widget.configuration_version == 0
                    || widget.configuration.len() > MAX_CONFIG_BYTES
                {
                    return Err(invalid("invalid or duplicate widget instance"));
                }
                total_config += widget.configuration.len();
                if widget_ids.len() > MAX_WORKSPACE_WIDGETS || total_config > MAX_TOTAL_CONFIG_BYTES
                {
                    return Err(invalid("workspace exceeds aggregate widget limits"));
                }
            }
            validate_page(page)?;
        }
        if !page_ids.contains(active_page.as_str()) {
            return Err(invalid("active_page does not refer to an existing page"));
        }
        Ok(Self {
            active_page,
            pages,
            page_renames: BTreeMap::new(),
        })
    }

    #[must_use]
    pub fn active_page(&self) -> &str {
        &self.active_page
    }

    #[must_use]
    pub fn pages(&self) -> &[WorkspacePage] {
        &self.pages
    }

    /// Converts the model to editable parts for a subsequent validated update.
    #[must_use]
    pub fn into_parts(self) -> (String, Vec<WorkspacePage>) {
        (self.active_page, self.pages)
    }

    /// Replaces the validated layout while retaining pending file renames.
    pub fn replace_layout(
        &self,
        active_page: String,
        pages: Vec<WorkspacePage>,
    ) -> Result<Self, LoadError> {
        let mut updated = Self::new(active_page, pages)?;
        updated.page_renames = self.page_renames.clone();
        updated
            .page_renames
            .retain(|id, _| updated.pages.iter().any(|page| &page.id == id));
        Ok(updated)
    }

    /// Compares the portable layout without current page or tab selection.
    #[must_use]
    pub fn same_portable_layout(&self, other: &Self) -> bool {
        self.pages.len() == other.pages.len()
            && self.pages.iter().zip(&other.pages).all(|(a, b)| {
                let mut a = a.clone();
                let mut b = b.clone();
                clear_tab_selection(&mut a);
                clear_tab_selection(&mut b);
                a == b
            })
    }
}

/// Normalizes transient tab selection for portable storage.
pub(crate) fn clear_tab_selection(page: &mut WorkspacePage) {
    for node in &mut page.nodes {
        if let DockNode::Tabs { active, .. } = node {
            *active = 0;
        }
    }
}

pub(crate) fn write_page_toml(page: &WorkspacePage, order: Option<i64>) -> String {
    let mut output = String::new();
    let out = &mut output;
    let _ = writeln!(out, "schema_version = {WORKSPACE_SCHEMA_VERSION}");
    if let Some(order) = order {
        let _ = writeln!(out, "order = {order}");
    }
    out.push_str("\n[page]\n");
    string_field(out, "id", &page.id);
    string_field(out, "name", &page.name);
    let _ = writeln!(out, "floating = {}", page.floating);
    if let Some(root) = &page.root {
        string_field(out, "root", root);
    }
    if !page.minimized.is_empty() {
        out.push_str("minimized = [");
        for (index, widget) in page.minimized.iter().enumerate() {
            if index != 0 {
                out.push_str(", ");
            }
            quote(out, widget);
        }
        out.push_str("]\n");
    }
    for widget in &page.widgets {
        out.push_str("\n[[page.widgets]]\n");
        string_field(out, "id", &widget.id);
        string_field(out, "type", &widget.kind);
        string_field(out, "title", &widget.title);
        let _ = writeln!(
            out,
            "configuration_version = {}",
            widget.configuration_version
        );
        if widget.kind == crate::interactive_generator::WIDGET_KIND
            && widget.configuration.contains('\n')
        {
            out.push_str("configuration = \"\"\"\n");
            for (index, line) in widget.configuration.split('\n').enumerate() {
                if index != 0 {
                    out.push('\n');
                }
                let mut quoted = String::new();
                quote(&mut quoted, line);
                out.push_str(&quoted[1..quoted.len() - 1]);
            }
            out.push_str("\"\"\"\n");
        } else {
            string_field(out, "configuration", &widget.configuration);
        }
    }
    for node in &page.nodes {
        out.push_str("\n[[page.nodes]]\n");
        string_field(out, "id", node.id());
        match node {
            DockNode::Tabs { widgets, .. } => {
                string_field(out, "kind", "tabs");
                out.push_str("widgets = [");
                for (index, widget) in widgets.iter().enumerate() {
                    if index != 0 {
                        out.push_str(", ");
                    }
                    quote(out, widget);
                }
                out.push_str("]\n");
            }
            DockNode::Split {
                axis,
                ratio_per_mille,
                first,
                second,
                ..
            } => {
                string_field(out, "kind", "split");
                string_field(
                    out,
                    "axis",
                    match axis {
                        DockAxis::Horizontal => "horizontal",
                        DockAxis::Vertical => "vertical",
                    },
                );
                let _ = writeln!(out, "ratio_per_mille = {ratio_per_mille}");
                string_field(out, "first", first);
                string_field(out, "second", second);
            }
        }
    }
    for group in &page.floating_groups {
        out.push_str("\n[[page.floating_groups]]\n");
        string_field(out, "root", &group.root);
        let _ = writeln!(out, "width = {}\nheight = {}", group.width, group.height);
    }
    output
}

fn string_field(out: &mut String, key: &str, value: &str) {
    let _ = write!(out, "{key} = ");
    quote(out, value);
    out.push('\n');
}

fn validate_page(page: &WorkspacePage) -> Result<(), LoadError> {
    let mut nodes = BTreeMap::new();
    for node in &page.nodes {
        if !valid_id(node.id()) || nodes.insert(node.id(), node).is_some() {
            return Err(invalid("invalid or duplicate dock node ID"));
        }
    }
    let widgets: BTreeSet<&str> = page.widgets.iter().map(|w| w.id.as_str()).collect();
    let mut visited = BTreeSet::new();
    let mut placed = BTreeSet::new();
    if let Some(root) = &page.root {
        visit(root, &nodes, &widgets, &mut visited, &mut placed, 1)?;
    }
    for group in &page.floating_groups {
        if !(64..=16_384).contains(&group.width) || !(64..=16_384).contains(&group.height) {
            return Err(invalid(
                "floating dimensions outside supported logical range",
            ));
        }
        visit(&group.root, &nodes, &widgets, &mut visited, &mut placed, 1)?;
    }
    if page.minimized.len() > MAX_WORKSPACE_WIDGETS {
        return Err(invalid("page exceeds workspace limits"));
    }
    for widget in &page.minimized {
        if !widgets.contains(widget.as_str()) || !placed.insert(widget.as_str()) {
            return Err(invalid("unknown or multiply placed minimized widget"));
        }
    }
    if visited.len() != nodes.len() || placed.len() != widgets.len() {
        return Err(invalid("orphaned dock nodes or unplaced widgets"));
    }
    Ok(())
}

fn visit<'a>(
    id: &'a str,
    nodes: &BTreeMap<&'a str, &'a DockNode>,
    widgets: &BTreeSet<&'a str>,
    visited: &mut BTreeSet<&'a str>,
    placed: &mut BTreeSet<&'a str>,
    depth: usize,
) -> Result<(), LoadError> {
    if depth > MAX_DEPTH || !visited.insert(id) {
        return Err(invalid("dock cycle, shared node or excessive depth"));
    }
    let node = *nodes
        .get(id)
        .ok_or_else(|| invalid("unknown dock node reference"))?;
    match node {
        DockNode::Tabs {
            widgets: tabs,
            active,
            ..
        } => {
            if *active >= tabs.len() {
                return Err(invalid("invalid active tab"));
            }
            for widget in tabs {
                if !widgets.contains(widget.as_str()) || !placed.insert(widget.as_str()) {
                    return Err(invalid("unknown or multiply placed widget"));
                }
            }
        }
        DockNode::Split {
            ratio_per_mille,
            first,
            second,
            ..
        } => {
            if !(1..=999).contains(ratio_per_mille) {
                return Err(invalid("split ratio must be 1..=999 per mille"));
            }
            visit(first, nodes, widgets, visited, placed, depth + 1)?;
            visit(second, nodes, widgets, visited, placed, depth + 1)?;
        }
    }
    Ok(())
}

fn table<'a>(value: &'a Value, keys: &[&str]) -> Result<&'a Table, LoadError> {
    let table = value
        .as_table()
        .ok_or_else(|| invalid("expected workspace table"))?;
    if let Some(key) = table.keys().find(|key| !keys.contains(&key.as_str())) {
        return Err(invalid(format!("unsupported workspace key: {key}")));
    }
    Ok(table)
}

fn string(table: &Table, key: &str) -> Result<String, LoadError> {
    table
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid(format!("missing or invalid string: {key}")))
}

fn optional_string(table: &Table, key: &str) -> Result<Option<String>, LoadError> {
    table.get(key).map(|_| string(table, key)).transpose()
}

fn integer<T: TryFrom<i64>>(table: &Table, key: &str) -> Result<T, LoadError> {
    table
        .get(key)
        .and_then(Value::as_integer)
        .and_then(|value| T::try_from(value).ok())
        .ok_or_else(|| invalid(format!("missing or invalid integer: {key}")))
}

fn array<'a>(table: &'a Table, key: &str, max: usize) -> Result<&'a [Value], LoadError> {
    match table.get(key) {
        None => Ok(&[]),
        Some(Value::Array(values)) if values.len() <= max => Ok(values),
        _ => Err(invalid(format!("invalid or oversized array: {key}"))),
    }
}

fn parse_widget(value: &Value) -> Result<WidgetInstance, LoadError> {
    let t = table(
        value,
        &[
            "id",
            "type",
            "title",
            "configuration_version",
            "configuration",
        ],
    )?;
    Ok(WidgetInstance {
        id: string(t, "id")?,
        kind: string(t, "type")?,
        title: string(t, "title")?,
        configuration_version: integer(t, "configuration_version")?,
        configuration: optional_string(t, "configuration")?.unwrap_or_default(),
    })
}

fn parse_node(value: &Value) -> Result<DockNode, LoadError> {
    let kind = value
        .as_table()
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str);
    match kind {
        Some("tabs") => {
            let t = table(value, &["id", "kind", "widgets", "active"])?;
            let widgets = array(t, "widgets", MAX_WORKSPACE_WIDGETS)?
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| invalid("tab widget ID must be a string"))
                })
                .collect::<Result<_, _>>()?;
            Ok(DockNode::Tabs {
                id: string(t, "id")?,
                widgets,
                active: if t.contains_key("active") {
                    integer(t, "active")?
                } else {
                    0
                },
            })
        }
        Some("split") => {
            let t = table(
                value,
                &["id", "kind", "axis", "ratio_per_mille", "first", "second"],
            )?;
            let axis = match string(t, "axis")?.as_str() {
                "horizontal" => DockAxis::Horizontal,
                "vertical" => DockAxis::Vertical,
                _ => return Err(invalid("unknown split axis")),
            };
            Ok(DockNode::Split {
                id: string(t, "id")?,
                axis,
                ratio_per_mille: integer(t, "ratio_per_mille")?,
                first: string(t, "first")?,
                second: string(t, "second")?,
            })
        }
        _ => Err(invalid("unknown dock node kind")),
    }
}

fn parse_group(value: &Value) -> Result<FloatingGroup, LoadError> {
    let t = table(value, &["root", "width", "height"])?;
    Ok(FloatingGroup {
        root: string(t, "root")?,
        width: integer(t, "width")?,
        height: integer(t, "height")?,
    })
}

pub(crate) fn parse_page(value: &Value) -> Result<WorkspacePage, LoadError> {
    let t = table(
        value,
        &[
            "id",
            "name",
            "floating",
            "root",
            "widgets",
            "nodes",
            "floating_groups",
            "minimized",
        ],
    )?;
    let floating = match t.get("floating") {
        None => false,
        Some(Value::Boolean(value)) => *value,
        _ => return Err(invalid("page floating must be a boolean")),
    };
    Ok(WorkspacePage {
        id: string(t, "id")?,
        name: string(t, "name")?,
        floating,
        root: optional_string(t, "root")?,
        minimized: match t.get("minimized") {
            None => Vec::new(),
            Some(Value::Array(values)) if values.len() <= MAX_WORKSPACE_WIDGETS => values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| invalid("minimized entries must be widget IDs"))
                })
                .collect::<Result<_, _>>()?,
            _ => return Err(invalid("page minimized must be a bounded array")),
        },
        widgets: array(t, "widgets", MAX_WORKSPACE_WIDGETS)?
            .iter()
            .map(parse_widget)
            .collect::<Result<_, _>>()?,
        nodes: array(t, "nodes", MAX_NODES)?
            .iter()
            .map(parse_node)
            .collect::<Result<_, _>>()?,
        floating_groups: array(t, "floating_groups", MAX_WORKSPACE_WIDGETS)?
            .iter()
            .map(parse_group)
            .collect::<Result<_, _>>()?,
    })
}
