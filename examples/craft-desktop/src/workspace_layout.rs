//! Machine-local persistence for the preview's built-in workspace panes.

use std::{
    env,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use craft_ui::{
    docking::{Layout, Node},
    layout::{SplitAxis, SplitSize},
};
use serde::{Deserialize, Serialize};

use crate::Panel;

const VERSION: u32 = 1;
const MAX_BYTES: u64 = 16 * 1024;
const MAX_DEPTH: usize = 8;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SavedLayout {
    version: u32,
    // An explicitly null root means the user closed every pane.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    root: Option<SavedNode>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum SavedNode {
    Split {
        axis: Axis,
        size: Size,
        first: Box<SavedNode>,
        second: Box<SavedNode>,
    },
    Tabs {
        panels: Vec<PanelId>,
        active: PanelId,
    },
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PanelId {
    Trace,
    ComparisonTrace,
    Inspector,
}

impl From<Panel> for PanelId {
    fn from(value: Panel) -> Self {
        match value {
            Panel::Trace => Self::Trace,
            Panel::ComparisonTrace => Self::ComparisonTrace,
            Panel::Inspector => Self::Inspector,
        }
    }
}

impl From<PanelId> for Panel {
    fn from(value: PanelId) -> Self {
        match value {
            PanelId::Trace => Self::Trace,
            PanelId::ComparisonTrace => Self::ComparisonTrace,
            PanelId::Inspector => Self::Inspector,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Size {
    Ratio(f32),
    FixedFirst(f32),
    FixedSecond(f32),
}

impl SavedNode {
    fn from_node(node: &Node<Panel>, depth: usize) -> io::Result<Self> {
        check_depth(depth)?;
        match node {
            Node::Split {
                axis,
                size,
                first,
                second,
            } => Ok(Self::Split {
                axis: match axis {
                    SplitAxis::Horizontal => Axis::Horizontal,
                    SplitAxis::Vertical => Axis::Vertical,
                },
                size: match size {
                    SplitSize::Ratio(value) => Size::Ratio(*value),
                    SplitSize::FixedFirst(value) => Size::FixedFirst(*value),
                    SplitSize::FixedSecond(value) => Size::FixedSecond(*value),
                },
                first: Box::new(Self::from_node(first, depth + 1)?),
                second: Box::new(Self::from_node(second, depth + 1)?),
            }),
            Node::Tabs { panels, active } => {
                let active = *panels
                    .get(*active)
                    .ok_or_else(|| invalid("Pane group has no valid active pane"))?;
                Ok(Self::Tabs {
                    panels: panels.iter().copied().map(PanelId::from).collect(),
                    active: active.into(),
                })
            }
            _ => Err(invalid(
                "Workspace persistence supports split and tab panes",
            )),
        }
    }

    fn into_node(self, depth: usize) -> io::Result<Node<Panel>> {
        check_depth(depth)?;
        match self {
            Self::Split {
                axis,
                size,
                first,
                second,
            } => Ok(Node::Split {
                axis: match axis {
                    Axis::Horizontal => SplitAxis::Horizontal,
                    Axis::Vertical => SplitAxis::Vertical,
                },
                size: match size {
                    Size::Ratio(value) => SplitSize::Ratio(value),
                    Size::FixedFirst(value) => SplitSize::FixedFirst(value),
                    Size::FixedSecond(value) => SplitSize::FixedSecond(value),
                },
                first: Box::new(first.into_node(depth + 1)?),
                second: Box::new(second.into_node(depth + 1)?),
            }),
            Self::Tabs { panels, active } => {
                let active = panels
                    .iter()
                    .position(|&id| id == active)
                    .ok_or_else(|| invalid("Pane group has no valid active pane"))?;
                Ok(Node::Tabs {
                    panels: panels.into_iter().map(Panel::from).collect(),
                    active,
                })
            }
        }
    }
}

fn check_depth(depth: usize) -> io::Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("Workspace pane nesting limit exceeded"));
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn validate(layout: &Layout<Panel>) -> io::Result<()> {
    layout
        .validate()
        .map_err(|error| invalid(format!("Invalid pane layout: {error}")))
}

fn absolute_env(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

pub(crate) fn default_path() -> Option<PathBuf> {
    let directory = if cfg!(windows) {
        absolute_env("LOCALAPPDATA")?.join("CANexus Studio")
    } else {
        absolute_env("XDG_STATE_HOME")
            .or_else(|| absolute_env("HOME").map(|home| home.join(".local/state")))?
            .join("canexus-studio")
    };
    Some(directory.join("workspace-layout.json"))
}

pub(crate) fn load(path: &Path) -> io::Result<Option<Layout<Panel>>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid("Workspace layout file is too large"));
    }
    let saved: SavedLayout =
        serde_json::from_slice(&bytes).map_err(|error| invalid(error.to_string()))?;
    if saved.version != VERSION {
        return Err(invalid(format!(
            "Unsupported workspace layout version {}",
            saved.version
        )));
    }
    let layout = Layout {
        root: saved.root.map(|node| node.into_node(1)).transpose()?,
        floating: Vec::new(),
    };
    validate(&layout)?;
    Ok(Some(layout))
}

pub(crate) fn save(path: &Path, layout: &Layout<Panel>) -> io::Result<()> {
    validate(layout)?;
    if !layout.floating.is_empty() {
        return Err(invalid("Dock floating panes before saving the workspace"));
    }
    let saved = SavedLayout {
        version: VERSION,
        root: layout
            .root
            .as_ref()
            .map(|node| SavedNode::from_node(node, 1))
            .transpose()?,
    };
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| invalid("Workspace layout needs a parent directory"))?;
    fs::create_dir_all(directory)?;
    let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer_pretty(&mut temporary, &saved).map_err(|error| {
        io::Error::new(
            error.io_error_kind().unwrap_or(io::ErrorKind::InvalidData),
            error,
        )
    })?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_tabs_and_closed_panes_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state").join("layout.json");
        assert_eq!(load(&path).unwrap(), None);

        let split = crate::default_layout();
        save(&path, &split).unwrap();
        assert_eq!(load(&path).unwrap(), Some(split));

        for root in [
            Some(Node::Split {
                axis: SplitAxis::Horizontal,
                size: SplitSize::Ratio(0.5),
                first: Box::new(Node::Tabs {
                    panels: vec![Panel::Trace],
                    active: 0,
                }),
                second: Box::new(Node::Tabs {
                    panels: vec![Panel::ComparisonTrace],
                    active: 0,
                }),
            }),
            Some(Node::Tabs {
                panels: vec![Panel::Trace, Panel::Inspector],
                active: 1,
            }),
            Some(Node::Tabs {
                panels: vec![Panel::Inspector],
                active: 0,
            }),
            None,
        ] {
            let layout = Layout {
                root,
                floating: vec![],
            };
            save(&path, &layout).unwrap();
            assert_eq!(load(&path).unwrap(), Some(layout));
        }
    }

    #[test]
    fn loads_version_one_layouts_that_only_name_the_original_trace_panel() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        fs::write(
            &path,
            r#"{"version":1,"root":{"kind":"tabs","panels":["trace","inspector"],"active":"trace"}}"#,
        )
        .unwrap();
        assert_eq!(
            load(&path).unwrap(),
            Some(Layout {
                root: Some(Node::Tabs {
                    panels: vec![Panel::Trace, Panel::Inspector],
                    active: 0,
                }),
                floating: vec![],
            })
        );
    }

    #[test]
    fn rejects_invalid_state_without_replacing_valid_layout() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("layout.json");
        let layout = crate::default_layout();
        save(&path, &layout).unwrap();
        let malformed = Layout {
            root: Some(Node::Tabs {
                panels: vec![Panel::Trace, Panel::Trace],
                active: 0,
            }),
            floating: vec![],
        };
        assert_eq!(
            save(&path, &malformed).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(load(&path).unwrap(), Some(layout));

        for input in [
            r#"{"version":1}"#,
            r#"{"version":2,"root":null}"#,
            r#"{"version":1,"root":{"kind":"tabs","panels":["trace"],"active":"inspector"}}"#,
            r#"{"version":1,"root":{"kind":"tabs","panels":["trace","trace"],"active":"trace"}}"#,
            r#"{"version":1,"root":{"kind":"tabs","panels":["other"],"active":"other"}}"#,
            r#"{"version":1,"root":{"kind":"split","axis":"horizontal","size":{"ratio":2},"first":{"kind":"tabs","panels":["trace"],"active":"trace"},"second":{"kind":"tabs","panels":["inspector"],"active":"inspector"}}}"#,
        ] {
            fs::write(&path, input).unwrap();
            assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        }

        fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert_eq!(load(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
